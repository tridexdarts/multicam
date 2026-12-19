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
    /// Ereignisprotokoll (Trennungen, System-Log, Statuszeilen) anhängen
    #[arg(long)]
    log: Option<PathBuf>,
    /// Beim Beenden einen Diagnosebericht (Text) schreiben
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

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    #[cfg(target_os = "macos")]
    {
        nokhwa::nokhwa_initialize(|ok| if !ok { eprintln!("Kamerazugriff wurde nicht erlaubt (Systemeinstellungen -> Datenschutz -> Kamera)."); });
        let t0 = Instant::now();
        while !nokhwa::nokhwa_check() && t0.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    let devs = usb::enumerate();
    println!("USB-Geräte ({}):", devs.len());
    for d in &devs {
        if d.is_root() { continue; }
        println!("  {:10} {:40} [{}] {}{}{}", d.key, d.product.chars().take(40).collect::<String>(), d.vidpid(), usb::speed_name(d.speed_mbit),
                 if d.is_hub { ", Hub" } else { "" }, if d.is_video { ", Video" } else { "" });
    }
    let exclude: HashSet<String> = if args.include_all { HashSet::new() } else { args.exclude.iter().map(|s| s.to_lowercase()).collect() };
    let specs = camera::list_cameras(&devs, &exclude, args.include_all, &args.devices)?;
    println!("Kameras ({}):", specs.len());
    for s in &specs {
        println!("  {:14} {:35} USB {} [{}] {}", s.id, s.name.chars().take(35).collect::<String>(), s.usb_key.clone().unwrap_or_else(|| "?".into()), s.vidpid, s.note);
    }
    if args.list {
        return Ok(());
    }

    let log = diag::EventLog::new(args.log.clone(), args.headless || args.verbose);
    let sink = log.sink();
    let cams: Vec<Arc<camera::CamShared>> = specs.into_iter().map(camera::CamShared::new).collect();
    let cam_keys: Vec<String> = cams.iter().filter_map(|c| c.spec.usb_key.clone()).collect();
    let mut hubs: Vec<String> = cam_keys.iter().flat_map(|k| usb::hub_chain(&devs, k)).collect();
    hubs.sort();
    hubs.dedup();
    log.write(&format!("START Überwachung: Hubs [{}] Kameras [{}]", hubs.join(", "), cam_keys.join(", ")));
    let interval = if cfg!(target_os = "windows") { Duration::from_secs(2) } else { Duration::from_secs(1) };
    let mon = usb::UsbMonitor::start(devs, hubs, cam_keys, sink.clone(), interval);
    let syslog = syslog::SysLog::start(sink.clone(), mon.hubs.iter().chain(mon.cams.iter()).cloned().collect());
    let ctx = Arc::new(diag::Ctx { cams: cams.clone(), mon: mon.clone(), syslog: syslog.clone(), log: log.clone(), started: Instant::now() });

    println!("\nUmgebung:");
    for l in ctx.environment(&mon.devs()) {
        println!("  {}", l);
    }

    let open_lock = Arc::new(Mutex::new(()));
    let handles: Vec<_> = cams.iter().map(|c| camera::spawn_capture(c.clone(), (args.width, args.height, args.fps), open_lock.clone(), Some(mon.clone()), sink.clone())).collect();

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
            println!("{}", l);
        }
    } else {
        gui::run(ctx.clone(), args.tile_width, args.duration)?;
    }

    // ---- Abschluss
    log.write(&format!("ENDE {}", ctx.status_line()));
    println!("\nZusammenfassung:");
    for c in &cams {
        let s = c.stats();
        println!("  {:14} {:<28} {}x{} {} {:5.1} fps {} defekt {} Neustarts {}", c.spec.id, s.status.chars().take(28).collect::<String>(), s.width, s.height, s.fourcc, s.fps, diag::mbit(s.bytes_per_s), s.frames_bad, s.reopen);
    }
    for l in ctx.diag_lines(&mon.devs(), 5) {
        println!("  {}", l);
    }
    if let Some(p) = &args.report {
        match std::fs::write(p, ctx.report()) {
            Ok(_) => println!("Diagnosebericht geschrieben: {}", p.display()),
            Err(e) => eprintln!("Bericht nicht schreibbar: {}", e),
        }
    }
    for c in &cams {
        c.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    mon.stop();
    syslog.stop();
    for h in handles {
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
