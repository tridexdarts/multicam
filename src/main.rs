//! multicam – zeigt alle angeschlossenen USB-Kameras gleichzeitig (MJPEG) und blendet USB-Bandbreite,
//! deklarierten Strom der Hubs und eine Verbindungs-Diagnose ein. Linux, Windows, macOS.

mod camera;
mod diag;
mod gui;
mod syslog;
mod usb;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "multicam", version, about = "Alle USB-Kameras gleichzeitig anzeigen + USB-Diagnose (Bandbreite, Strom, Stabilität)")]
struct Args {
    /// Nur diese Kameras (Linux: /dev/video4 …, Windows/macOS: Index 0 1 2)
    #[arg(long, num_args = 1..)]
    devices: Vec<String>,
    /// Auszublendende Kameras als VID:PID (Standard: interne Laptop-Kamera 30c9:0050)
    #[arg(long, num_args = 0.., default_values_t = vec!["30c9:0050".to_string()])]
    exclude: Vec<String>,
    /// Ausschlussliste ignorieren und auch Nicht-USB-Kameras zeigen
    #[arg(long)]
    include_all: bool,
    #[arg(long, default_value_t = 640)]
    width: u32,
    #[arg(long, default_value_t = 480)]
    height: u32,
    #[arg(long, default_value_t = 30)]
    fps: u32,
    /// Anzeigebreite je Kamera in Pixel
    #[arg(long, default_value_t = 480)]
    tile_width: u32,
    /// Nach N Sekunden automatisch beenden
    #[arg(long, default_value_t = 0.0)]
    duration: f64,
    /// Protokolldatei (Standard: multicam_<Datum>_<Uhrzeit>.log neben der ausführbaren Datei).
    /// Enthält alles: Geräte, Umgebung, Ereignisse, Statuszeilen und den Abschlussbericht.
    #[arg(long)]
    log: Option<PathBuf>,
    /// Keine Protokolldatei schreiben
    #[arg(long)]
    no_log: bool,
    /// Abschlussbericht zusätzlich als eigene Datei schreiben (steht ohnehin am Ende des Protokolls)
    #[arg(long)]
    report: Option<PathBuf>,
    /// Ohne Fenster laufen (Langzeit-Überwachung beim Kunden)
    #[arg(long)]
    headless: bool,
    /// Nur Kameras und USB-Geräte auflisten und beenden
    #[arg(long)]
    list: bool,
    /// Ereignisse auch auf stdout ausgeben
    #[arg(long)]
    verbose: bool,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("Fehler: {:#}", e);
        // Windows per Doppelklick: Konsolenfenster offen halten, sonst ist die Meldung sofort weg.
        #[cfg(windows)]
        {
            eprintln!("Eingabetaste zum Beenden …");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let args = Args::parse();

    #[cfg(target_os = "macos")]
    {
        nokhwa::nokhwa_initialize(|ok| if !ok { eprintln!("Kamerazugriff wurde nicht erlaubt (Systemeinstellungen -> Datenschutz -> Kamera)."); });
        let t0 = Instant::now();
        while !nokhwa::nokhwa_check() && t0.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    let candidates = if args.list || args.no_log {
        Vec::new()
    } else if let Some(p) = &args.log {
        vec![p.clone()]
    } else {
        diag::default_log_candidates()
    };
    let log = diag::EventLog::new(candidates, args.headless || args.verbose);
    log.raw(&format!("multicam {} – {} – Aufruf: {}", env!("CARGO_PKG_VERSION"), diag::os_description(),
                     std::env::args().skip(1).collect::<Vec<_>>().join(" ")));
    if let Some(p) = &log.path {
        println!("Protokoll: {}", p.display());
    } else if !args.list {
        println!("Protokoll: nur Konsole");
    }

    let devs = usb::enumerate();
    log.raw(&format!("USB-Geräte ({}):", devs.len()));
    for d in &devs {
        if d.is_root() { continue; }
        log.raw(&format!("  {:10} {:40} [{}] {}{}{}", d.key, d.product.chars().take(40).collect::<String>(), d.vidpid(), usb::speed_name(d.speed_mbit),
                 if d.is_hub { ", Hub" } else { "" }, if d.is_video { ", Video" } else { "" }));
    }
    let exclude: HashSet<String> = if args.include_all { HashSet::new() } else { args.exclude.iter().map(|s| s.to_lowercase()).collect() };
    let specs = camera::list_cameras(&devs, &exclude, args.include_all, &args.devices, false)?;
    log.raw(&format!("Kameras ({}):", specs.len()));
    for s in &specs {
        log.raw(&format!("  {:14} {:35} USB {} [{}] {}", s.id, s.name.chars().take(35).collect::<String>(), s.usb_key.clone().unwrap_or_else(|| "?".into()), s.vidpid, s.note));
    }
    if args.list {
        return Ok(());
    }

    let sink = log.sink();
    let cams: Vec<Arc<camera::CamShared>> = specs.into_iter().map(camera::CamShared::new).collect();
    let cam_keys: Vec<String> = cams.iter().filter_map(|c| c.spec.usb_key.clone()).collect();
    let mut hubs: Vec<String> = cam_keys.iter().flat_map(|k| usb::hub_chain(&devs, k)).collect();
    hubs.sort();
    hubs.dedup();
    log.write(&format!("START Überwachung: Hubs [{}] Kameras [{}]", hubs.join(", "), cam_keys.join(", ")));
    let interval = Duration::from_secs(1);
    let mon = usb::UsbMonitor::start(devs, hubs, cam_keys, sink.clone(), interval);
    let syslog = syslog::SysLog::start(sink.clone(), mon.hubs().into_iter().chain(mon.cams()).collect());
    let ctx = Arc::new(diag::Ctx { cams: Mutex::new(cams.clone()), mon: mon.clone(), syslog: syslog.clone(), log: log.clone(), started: Instant::now() });

    log.raw("\nUmgebung:");
    for l in ctx.environment(&mon.devs()) {
        log.raw(&format!("  {}", l));
    }
    log.flush();

    let open_lock = Arc::new(Mutex::new(()));
    let handles: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(
        cams.iter().map(|c| camera::spawn_capture(c.clone(), (args.width, args.height, args.fps), open_lock.clone(), Some(mon.clone()), sink.clone())).collect()));

    // Hot-Plug: regelmäßig nach neuen Kameras suchen (Kunde steckt Hub/Kameras erst später an oder
    // Kameras kommen nach einem Abriss unter neuem Namen zurück) und sie live aufnehmen.
    let hotplug_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (ctx, mon, syslog, log, handles, open_lock, stop) = (ctx.clone(), mon.clone(), syslog.clone(), log.clone(), handles.clone(), open_lock.clone(), hotplug_stop.clone());
        let (exclude, include_all, explicit, req) = (exclude.clone(), args.include_all, args.devices.clone(), (args.width, args.height, args.fps));
        let sink = sink.clone();
        std::thread::Builder::new().name("hotplug".into()).spawn(move || {
            let every = if cfg!(target_os = "linux") { Duration::from_secs(2) } else { Duration::from_secs(3) };
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(every);
                let devs = mon.devs();
                let found = {
                    let _g = open_lock.lock().unwrap(); // nicht parallel zu einem Kamera-Open abfragen
                    camera::list_cameras(&devs, &exclude, include_all, &explicit, true)
                };
                let Ok(specs) = found else { continue };
                let known: HashSet<String> = ctx.cams().iter().map(|c| c.spec.id.clone()).collect();
                for spec in specs.into_iter().filter(|s| !known.contains(&s.id)) {
                    let key = spec.usb_key.clone();
                    let hubs: Vec<String> = key.as_ref().map(|k| usb::hub_chain(&devs, k)).unwrap_or_default();
                    log.write(&format!("KAMERA NEU {} \"{}\" an USB {} [{}] – wird aufgenommen{}", spec.id, spec.name, key.clone().unwrap_or_else(|| "?".into()), spec.vidpid,
                                       if hubs.is_empty() { String::new() } else { format!(", Hub(s) {}", hubs.join(", ")) }));
                    let keys: Vec<String> = key.into_iter().collect();
                    mon.add_watch(&hubs, &keys);
                    syslog.add_watched(&hubs.iter().chain(keys.iter()).cloned().collect::<Vec<_>>());
                    let shared = camera::CamShared::new(spec);
                    ctx.add_cam(shared.clone());
                    handles.lock().unwrap().push(camera::spawn_capture(shared, req, open_lock.clone(), Some(mon.clone()), sink.clone()));
                }
            }
        }).ok();
    }

    if args.headless {
        let t0 = Instant::now();
        println!("Headless-Modus: Statuszeile alle 5 s, Strg+C beendet.");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let s = stop.clone();
            let _ = ctrlc_handler(move || s.store(true, std::sync::atomic::Ordering::Relaxed));
        }
        while !stop.load(std::sync::atomic::Ordering::Relaxed) && (args.duration <= 0.0 || t0.elapsed().as_secs_f64() < args.duration) {
            std::thread::sleep(Duration::from_secs(5));
            log.write(&format!("STATUS {}", ctx.status_line()));
        }
        let devs = mon.devs();
        for l in ctx.bus_lines(&devs).iter().chain(ctx.power_lines(&devs).iter()).chain(ctx.diag_lines(&devs, 10).iter()) {
            log.raw(l);
        }
    } else {
        gui::run(ctx.clone(), args.tile_width, args.duration)?;
    }

    // ---- Abschluss
    log.write(&format!("ENDE {}", ctx.status_line()));
    hotplug_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    log.raw("\nZusammenfassung:");
    for c in &ctx.cams() {
        let s = c.stats();
        log.raw(&format!("  {:14} {:<28} {}x{} {} {:5.1} fps {} defekt {} Neustarts {}", c.spec.id, s.status.chars().take(28).collect::<String>(), s.width, s.height, s.fourcc, s.fps, diag::mbit(s.bytes_per_s), s.frames_bad, s.reopen));
    }
    for l in ctx.diag_lines(&mon.devs(), 5) {
        log.raw(&format!("  {}", l));
    }
    let report = ctx.report();
    if let Some(p) = &args.report {
        match std::fs::write(p, &report) {
            Ok(_) => println!("Diagnosebericht geschrieben: {}", p.display()),
            Err(e) => eprintln!("Bericht nicht schreibbar: {}", e),
        }
    }
    // Der vollständige Bericht wandert ans Ende der Protokolldatei (eine Datei für den Kunden).
    if let Some(p) = &log.path {
        log.raw(&format!("\n{}\n", "=".repeat(72)));
        log.raw(&report);
        log.flush();
        println!("\nAlles in einer Datei – bitte diese schicken: {}", p.display());
    }
    for c in &ctx.cams() {
        c.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    mon.stop();
    syslog.stop();
    let hs: Vec<_> = std::mem::take(&mut *handles.lock().unwrap());
    for h in hs {
        let _ = h.join();
    }
    Ok(())
}

/// Minimaler Strg+C-Handler ohne Zusatz-Crate: unter Unix via signal(2), unter Windows via SetConsoleCtrlHandler.
fn ctrlc_handler<F: Fn() + Send + Sync + 'static>(f: F) -> bool {
    static HANDLER: Mutex<Option<Box<dyn Fn() + Send + Sync>>> = Mutex::new(None);
    *HANDLER.lock().unwrap() = Some(Box::new(f));
    #[cfg(unix)]
    {
        extern "C" fn on_sig(_: i32) {
            if let Ok(h) = HANDLER.try_lock() {
                if let Some(f) = h.as_ref() { f(); }
            }
        }
        extern "C" { fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize; }
        unsafe { signal(2, on_sig); }
        true
    }
    #[cfg(windows)]
    {
        extern "system" fn on_ctrl(_: u32) -> i32 {
            if let Ok(h) = HANDLER.try_lock() {
                if let Some(f) = h.as_ref() { f(); }
            }
            1
        }
        extern "system" { fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32; }
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) != 0 }
    }
    #[cfg(not(any(unix, windows)))]
    { false }
}
