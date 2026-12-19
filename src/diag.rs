//! Ereignisprotokoll, Textpanels (Bus/Bandbreite, Strom, Diagnose), Umgebungsbericht, Diagnosebericht.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::camera::CamShared;
use crate::syslog::SysLog;
use crate::usb::{self, UsbDev, UsbMonitor};

pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;

pub struct EventLog {
    pub path: Option<PathBuf>,
    echo: bool,
    file: Mutex<Option<File>>,
}

impl EventLog {
    /// Öffnet die erste beschreibbare Datei aus `candidates` (anhängend). Leere Liste = nur Konsole.
    pub fn new(candidates: Vec<PathBuf>, echo: bool) -> Arc<Self> {
        let mut file = None;
        let mut path = None;
        let mut errors = Vec::new();
        for c in candidates {
            match OpenOptions::new().create(true).append(true).open(&c) {
                Ok(f) => {
                    file = Some(f);
                    path = Some(c);
                    break;
                }
                Err(e) => errors.push(format!("{}: {}", c.display(), e)),
            }
        }
        if file.is_none() {
            for e in &errors {
                eprintln!("Protokoll nicht schreibbar: {}", e);
            }
        }
        Arc::new(EventLog { path, echo, file: Mutex::new(file) })
    }
    /// Zeitgestempelte Ereigniszeile; auf der Konsole nur bei `echo`.
    pub fn write(&self, line: &str) {
        let s = format!("{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), line);
        if self.echo {
            println!("{}", s);
        }
        if let Some(f) = self.file.lock().unwrap().as_mut() {
            let _ = writeln!(f, "{}", s);
        }
    }
    /// Zeile ohne Zeitstempel: immer auf die Konsole und in die Datei (Gerätelisten, Bericht).
    pub fn raw(&self, line: &str) {
        println!("{}", line);
        if let Some(f) = self.file.lock().unwrap().as_mut() {
            let _ = writeln!(f, "{}", line);
        }
    }
    pub fn flush(&self) {
        if let Some(f) = self.file.lock().unwrap().as_mut() {
            let _ = f.flush();
        }
    }
    pub fn sink(self: &Arc<Self>) -> Sink {
        let me = self.clone();
        Arc::new(move |s: &str| me.write(s))
    }
}

/// Standard-Logdatei `multicam_<Datum>_<Uhrzeit>.log`: zuerst neben der ausführbaren Datei, sonst
/// Arbeitsverzeichnis, Benutzerordner, Temp-Verzeichnis (macOS-Translokation, Program Files ohne Schreibrecht).
pub fn default_log_candidates() -> Vec<PathBuf> {
    let name = format!("multicam_{}.log", chrono::Local::now().format("%Y-%m-%d_%H-%M-%S"));
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
        dirs.push(d);
    }
    if let Ok(d) = std::env::current_dir() {
        dirs.push(d);
    }
    if let Some(h) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        dirs.push(PathBuf::from(h));
    }
    dirs.push(std::env::temp_dir());
    dirs.dedup();
    dirs.into_iter().map(|d| d.join(&name)).collect()
}

pub fn fmt_dur(d: Duration) -> String {
    let s = d.as_secs();
    if s < 90 {
        format!("{} s", s)
    } else if s < 5400 {
        format!("{} min {} s", s / 60, s % 60)
    } else {
        format!("{} h {} min", s / 3600, s % 3600 / 60)
    }
}

pub fn mbit(bytes_per_s: f64) -> String {
    format!("{:6.1} Mbit/s", bytes_per_s * 8.0 / 1e6)
}

pub const CHECKLIST: &[&str] = &[
    "Hub-Netzteil angeschlossen? Ohne Netzteil ziehen 3 Kameras bis 1,5 A über die Verlängerung; der Spannungsabfall lässt Kameras abstürzen (Symptom: Trennung/Neu-Erkennung, Fehler -110/-71, oft alle Kameras zugleich).",
    "Leitungslänge bis zum Hub: Verlängerung + Hub-eigenes Kabel + interne PC-Verkabelung (Frontanschlüsse!) zusammen unter 5 m halten, besser < 3 m. Ab 3 m aktive Verlängerung (Repeater) nehmen.",
    "Kabelqualität: 'USB 2.0 High-Speed' zertifiziert, geschirmt, dicke Adern (AWG 24/28), keine Flachband- oder Ladekabel. Jede zusätzliche Kupplung ist ein Reflexionspunkt.",
    "Kabel mit Multimeter prüfen (Wareneingang): Steckerhülse zu Buchsenhülse < 1 Ohm (Schirm vorhanden – ungeschirmte Kabel sind nur für Low-Speed zugelassen); jede Ader Pin zu Pin über 3 m < 0,4 Ohm (1 Ohm und mehr = 30 AWG, Spannung bricht unter Last ein); Pin 1 gegen Pin 4 am losen Kabel > 1 MOhm (kein Leck). Stecker muss bis zum Anschlag in die PC-Buchse gehen: dicke Zierhülsen stoßen an Gehäuseblenden oder Nachbarsteckern an, dann liegen nur die (längeren) Stromkontakte auf, die Datenkontakte nicht – Gerät erscheint und verschwindet bei jeder Berührung.",
    "PC-Port: hinteren Mainboard-Port statt Frontanschluss/Dockingstation; anderen USB-Controller testen.",
    "Energiesparen/Autosuspend für Hub und Kameras abschalten (Linux: power/control=on; Windows: Geräte-Manager -> USB-Root-Hub -> Energieverwaltung).",
    "EMI: Kabel nicht parallel zu Motor-/Netzleitungen, Frequenzumrichtern, Schaltnetzteilen; Ferrit auf die Verlängerung.",
    "Kameras ohne eindeutige Seriennummer wechseln ihre Gerätenummer bei jeder Neu-Erkennung: Software auf stabile Namen (USB-Position) umstellen.",
    "Unterschiede PC <-> Kunde im Bericht vergleichen: USB-Controller, Betriebssystem, Kamera-Firmware (FW), Hub-Modell, Versorgung (selbst-/busversorgt).",
];

pub struct Ctx {
    pub cams: Mutex<Vec<Arc<CamShared>>>,
    pub mon: Arc<UsbMonitor>,
    pub syslog: Arc<SysLog>,
    pub log: Arc<EventLog>,
    pub started: Instant,
}

impl Ctx {
    /// Momentaufnahme der Kameras (Liste wächst bei Hot-Plug).
    pub fn cams(&self) -> Vec<Arc<CamShared>> {
        self.cams.lock().unwrap().clone()
    }
    pub fn add_cam(&self, c: Arc<CamShared>) {
        self.cams.lock().unwrap().push(c);
    }

    fn dev<'a>(devs: &'a [UsbDev], key: &str) -> Option<&'a UsbDev> {
        devs.iter().find(|d| d.key == key)
    }

    pub fn cam_lines(&self, cam: &CamShared, devs: &[UsbDev]) -> Vec<String> {
        let st = cam.stats();
        let payload = if st.payload_known { format!("{} (gemessen)", mbit(st.bytes_per_s)) } else { "Datenrate n/a (Backend liefert dekodiert)".to_string() };
        let mut v = vec![format!("{:<28} {}x{} {}  {:5.1} fps  {}", st.status, st.width, st.height, st.fourcc, st.fps, payload)];
        match cam.spec.usb_key.as_ref().and_then(|k| Self::dev(devs, k)) {
            Some(d) => {
                let reserved = match d.reserved_bits() {
                    Some(b) if b > 0.0 => format!("reserviert (isochron, {}): {:.1} Mbit/s", d.active_alt_label(), b / 1e6),
                    Some(_) => "reserviert (isochron): 0 Mbit/s (kein Stream aktiv)".to_string(),
                    None => match d.max_alt() { Some(a) => format!("max. Reservierung lt. Deskriptor: {}", a.describe()), None => String::new() },
                };
                v.push(format!("USB {} {} S/N {} | {}", d.key, usb::speed_name(d.speed_mbit), if d.serial.is_empty() { "-" } else { &d.serial }, reserved));
            }
            None => v.push(format!("USB-Position unbekannt {}", cam.spec.note)),
        }
        v
    }

    pub fn bus_lines(&self, devs: &[UsbDev]) -> Vec<String> {
        let mut out = Vec::new();
        let mut buses: Vec<u8> = self.cams().iter().filter_map(|c| c.spec.usb_key.as_ref()).filter_map(|k| Self::dev(devs, k)).map(|d| d.bus).collect();
        buses.sort();
        buses.dedup();
        for bus in buses {
            let on_bus: Vec<&UsbDev> = devs.iter().filter(|d| d.bus == bus && !d.is_root()).collect();
            let speed = on_bus.iter().filter(|d| d.is_video).map(|d| d.speed_mbit).max().unwrap_or(480).max(12);
            let payload: f64 = self.cams().iter().filter(|c| c.spec.usb_key.as_ref().and_then(|k| Self::dev(devs, k)).map(|d| d.bus == bus).unwrap_or(false)).map(|c| c.stats().bytes_per_s).sum();
            let budget = speed as f64 * 0.8 * 1e6;
            let reserved: Vec<(String, f64)> = on_bus.iter().filter_map(|d| d.reserved_bits().filter(|b| *b > 0.0).map(|b| (d.key.clone(), b))).collect();
            let has_linux = on_bus.iter().any(|d| d.reserved_bits().is_some());
            out.push(format!("Bus {} ({}, Isochron-Budget 80 % = {:.0} Mbit/s)", bus, usb::speed_name(speed), budget / 1e6));
            if has_linux {
                let sum: f64 = reserved.iter().map(|r| r.1).sum();
                out.push(format!("  reserviert für Isochron-Streams: {:6.1} Mbit/s ({:3.0} % des Budgets)   [je Gerät in Mbit/s: {}]",
                                 sum / 1e6, sum / budget * 100.0,
                                 if reserved.is_empty() { "-".to_string() } else { reserved.iter().map(|(k, b)| format!("{} {:.0}", k, b / 1e6)).collect::<Vec<_>>().join(", ") }));
            } else {
                let maxes: Vec<String> = on_bus.iter().filter(|d| d.is_video).filter_map(|d| d.max_alt().map(|a| format!("{} max. {:.0}", d.key, a.bits_per_s() / 1e6))).collect();
                let sum: f64 = on_bus.iter().filter(|d| d.is_video).filter_map(|d| d.max_alt().map(|a| a.bits_per_s())).sum();
                out.push(format!("  Reservierung laut Deskriptor (Maximum je Kamera, aktives Alt-Setting nur unter Linux auslesbar): {}  | Summe wenn alle Maximum: {:.0} Mbit/s = {:.0} % des Budgets",
                                 if maxes.is_empty() { "-".to_string() } else { maxes.join(", ") }, sum / 1e6, sum / budget * 100.0));
            }
            out.push(format!("  tatsächliche Bild-Nutzdaten (MJPEG): {} = {:4.1} % des Busses", mbit(payload), payload * 8.0 / (speed as f64 * 1e6) * 100.0));
        }
        let starved: Vec<String> = self.cams().iter().filter(|c| c.stats().last_errno == 28).map(|c| c.spec.id.clone()).collect();
        if !starved.is_empty() {
            out.push(format!("ACHTUNG: {} bekommt keine USB-Bandbreite (ENOSPC). Die Kamera verlangt beim Stream-Start ein Isochron-Alt-Setting, das nicht mehr ins Budget des USB-2.0-Busses passt – auch bei MJPEG, denn die Kamera-Firmware meldet dwMaxPayloadTransferSize unabhängig vom Format.", starved.join(", ")));
            out.push("Abhilfe: (1) eine Kamera an einen Port eines anderen USB-Controllers stecken; (2) Kameras, die bei MJPEG eine kleinere Reservierung melden, oder USB-3.0-Kameras; (3) Linux: uvcvideo-Quirk 0x80 hilft nur bei YUYV.".to_string());
        }
        if out.is_empty() {
            out.push("Keine USB-Kamera zugeordnet – keine Busdaten.".to_string());
        }
        out
    }

    pub fn power_lines(&self, devs: &[UsbDev]) -> Vec<String> {
        let mut out = Vec::new();
        for hub in &self.mon.hubs() {
            match Self::dev(devs, hub) {
                None => out.push(format!("Hub {}: NICHT VORHANDEN (getrennt?)", hub)),
                Some(h) => {
                    let mut total = h.max_power_ma as u32;
                    out.push(format!("Hub {}  {}  ({}, {}, Eigenbedarf {} mA)", h.key, h.product, usb::speed_name(h.speed_mbit),
                                     if h.self_powered { "selbstversorgt/eigenes Netzteil" } else { "BUSVERSORGT – max. 500 mA gesamt vom Host!" }, h.max_power_ma));
                    let mut children: Vec<&UsbDev> = devs.iter().filter(|d| d.parent_key.as_deref() == Some(hub)).collect();
                    children.sort_by_key(|d| *d.ports.last().unwrap_or(&0));
                    for c in children {
                        total += c.max_power_ma as u32;
                        let cam = self.cams().iter().find(|x| x.spec.usb_key.as_deref() == Some(&c.key)).map(|x| format!(" -> {}", x.spec.id)).unwrap_or_default();
                        #[cfg(target_os = "linux")]
                        let extra = {
                            let (state, oc, _) = usb::linux::port_state(hub, *c.ports.last().unwrap_or(&0));
                            format!("  Zustand {}  Überstrom-Ereignisse {}", state, oc)
                        };
                        #[cfg(not(target_os = "linux"))]
                        let extra = String::new();
                        out.push(format!("  Port {}: {} [{}]{}  deklariert {} mA  {}{}", c.ports.last().unwrap_or(&0), c.product, c.vidpid(), cam, c.max_power_ma, usb::speed_name(c.speed_mbit), extra));
                    }
                    out.push(format!("  Summe deklarierter Maximalstrom (Hub + Geräte): {} mA = ca. {:.1} W bei 5 V", total, total as f64 * 5.0 / 1000.0));
                }
            }
        }
        if self.mon.hubs().is_empty() {
            out.push("Kameras hängen direkt am Root-Hub (kein externer Hub).".into());
        }
        out.push("Strom = vom Gerät deklarierter Maximalwert (bMaxPower). Kein Betriebssystem misst den real fließenden Strom eines USB-Hubs – dafür ein USB-Strommessgerät zwischen Host und Hub stecken.".into());
        out
    }

    pub fn chain_line(&self, devs: &[UsbDev]) -> String {
        let mut parts = Vec::new();
        for h in &self.mon.hubs() {
            let st = self.mon.state(h);
            match Self::dev(devs, h) {
                Some(d) if st.present => parts.push(format!("Hub {} \"{}\" {} Mbit/s, {}, {}", h, d.product, d.speed_mbit, if d.self_powered { "selbstversorgt" } else { "BUSVERSORGT" }, st.ident)),
                _ => parts.push(format!("Hub {} FEHLT", h)),
            }
        }
        let cams: Vec<String> = self.mon.cams().iter().map(|k| {
            let st = self.mon.state(k);
            if st.present { format!("{} ({} Mbit/s, {})", k, st.speed, st.ident) } else { format!("{} (FEHLT, {})", k, st.port_state) }
        }).collect();
        format!("Kette: PC -> {} -> Kameras {}", if parts.is_empty() { "Root-Hub".to_string() } else { parts.join(" -> ") }, cams.join(", "))
    }

    pub fn diag_lines(&self, devs: &[UsbDev], max_events: usize) -> Vec<String> {
        let m = &self.mon;
        let k = &self.syslog;
        let mut out = vec![
            format!("DIAGNOSE Verbindungsstabilität – läuft seit {} | System-Log: {} | Protokoll: {}", fmt_dur(self.started.elapsed()), k.source(),
                    self.log.path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "aus (--no-log)".into())),
            self.chain_line(devs),
            Self::present_line(devs),
            format!("Seit Start (USB-Poller{}): Hub getrennt {}x, Kameras getrennt {}x, Speed-Fallback {}, Überstrom {}, sonstige Hubs/Kameras erschienen {}x / verschwunden {}x   | System-Log live: Trennungen {}, Enum-Fehler {}, Resets {}, EMI {}, Fehlercodes: {}",
                    if m.poll_errors() > 0 { format!(", {} Abfragefehler", m.poll_errors()) } else { String::new() },
                    m.count("disconnect", &m.hubs()), m.count("disconnect", &m.cams()), m.total("speed"), m.total("overcurrent"), m.total("appear"), m.total("vanish"),
                    k.count("trennung", true), k.count("enum_fehler", true), k.count("reset", true), k.count("emi", true), k.errno_summary(true)),
            if cfg!(target_os = "linux") {
                format!("Seit Boot (System-Log): Hub getrennt {}x, Kameras getrennt {}x, Enum-Fehler {}, Resets {}, Speed-Fallback {}, EMI {}, Überstrom {}, Fehlercodes: {}",
                        k.dev_count("trennung", &m.hubs(), false), k.dev_count("trennung", &m.cams(), false), k.count("enum_fehler", false), k.count("reset", false),
                        k.count("speed_fallback", false), k.count("emi", false), k.count("ueberstrom", false), k.errno_summary(false))
            } else {
                format!("Seit Boot (System-Log): USB-Geräte entfernt {}x, neu gestartet {}x, Enum-Fehler {}, Resets {}, Überstrom {}, Treiber-Einrichtungsschritte {} (kein Fehler)",
                        k.count("trennung", false), k.count("neu", false), k.count("enum_fehler", false), k.count("reset", false),
                        k.count("ueberstrom", false), k.count("install", false))
            },
        ];
        let streams: Vec<String> = self.cams().iter().map(|c| {
            let s = c.stats();
            let tot = s.frames_ok + s.frames_bad;
            format!("{}: Frames {}, defekt {} ({:.1} %), Lesefehler {}, Neustarts {}, Lücken>0,5s {}, max. Lücke {:.2} s",
                    c.spec.id, s.frames_ok, s.frames_bad, if tot > 0 { s.frames_bad as f64 / tot as f64 * 100.0 } else { 0.0 }, s.read_fail, s.reopen, s.gaps_500, s.max_gap)
        }).collect();
        out.push(format!("Streams: {}", streams.join("  |  ")));
        let auto: Vec<String> = m.hubs().iter().chain(m.cams().iter()).filter(|k| { let s = m.state(k); s.present && s.power_control == "auto" }).cloned().collect();
        if !auto.is_empty() {
            out.push(format!("Autosuspend aktiv ('auto') bei {} -> bei Aussetzern testweise abschalten: for d in {}; do echo on | sudo tee /sys/bus/usb/devices/$d/power/control; done",
                             auto.join(", "), auto.join(" ")));
        }
        out.push(format!("Bewertung: {}", m.verdict().join(" ")));
        if max_events > 0 {
            let mut evs: Vec<(String, String)> = m.events().iter().map(|e| (e.at.format("%H:%M:%S").to_string(), format!("{} {}: {}", e.kind, e.key, e.text))).collect();
            evs.extend(k.events().iter().map(|e| (e.ts.clone(), format!("SYSTEMLOG [{}] {}", e.cats.join("/"), e.msg))));
            if !evs.is_empty() {
                let start = evs.len().saturating_sub(max_events);
                out.push(format!("Letzte Ereignisse: {}", evs[start..].iter().map(|(t, x)| format!("{} {}", t, x)).collect::<Vec<_>>().join(" || ")));
            }
        }
        out
    }

    /// Alle derzeit vorhandenen externen Hubs und Videogeräte – zeigt sofort, ob z. B. der Hub allein erkannt wird.
    pub fn present_line(devs: &[UsbDev]) -> String {
        let hubs: Vec<String> = devs.iter().filter(|d| d.is_hub && !d.is_root())
            .map(|d| format!("{} {} [{}] Nr. {}", d.key, if d.product.is_empty() { "Hub" } else { &d.product }, d.vidpid(), d.address)).collect();
        let vids: Vec<String> = devs.iter().filter(|d| d.is_video)
            .map(|d| format!("{} {} [{}] Nr. {}", d.key, if d.product.is_empty() { "Video" } else { &d.product }, d.vidpid(), d.address)).collect();
        format!("USB jetzt vorhanden: Hubs: {} | Videogeräte: {}",
                if hubs.is_empty() { "keine".to_string() } else { hubs.join("; ") },
                if vids.is_empty() { "keine".to_string() } else { vids.join("; ") })
    }

    pub fn has_problems(&self) -> bool {
        self.mon.any_problem() || self.syslog.any_live_problem() || self.cams().iter().any(|c| { let s = c.stats(); s.frames_bad > 0 || s.reopen > 0 })
    }

    pub fn status_line(&self) -> String {
        self.cams().iter().map(|c| { let s = c.stats(); format!("{} {} {:.1}fps {} bad={} re={}", c.spec.id, s.status, s.fps, mbit(s.bytes_per_s).trim(), s.frames_bad, s.reopen) }).collect::<Vec<_>>().join(" | ")
    }

    pub fn environment(&self, devs: &[UsbDev]) -> Vec<String> {
        let mut out = vec![format!("System: {} ({}), Programm multicam {}", os_description(), std::env::consts::ARCH, env!("CARGO_PKG_VERSION"))];
        let mut buses: Vec<u8> = self.mon.hubs().iter().chain(self.mon.cams().iter()).filter_map(|k| Self::dev(devs, k)).map(|d| d.bus).collect();
        buses.sort();
        buses.dedup();
        for b in buses {
            #[cfg(target_os = "linux")]
            out.push(format!("USB-Bus {}: Controller {}", b, usb::linux::controller_name(b)));
            #[cfg(not(target_os = "linux"))]
            out.push(format!("USB-Bus {}", b));
        }
        for k in self.mon.hubs().iter().chain(self.mon.cams().iter()) {
            match Self::dev(devs, k) {
                Some(d) => {
                    #[cfg(target_os = "linux")]
                    let extra = {
                        let (pc, delay, rt) = usb::linux::power_info(k);
                        let (state, oc, ct) = d.parent_key.as_ref().map(|p| usb::linux::port_state(p, *d.ports.last().unwrap_or(&0))).unwrap_or_default();
                        format!(" | Port {} ({}), Überstrom {}, Autosuspend {}/{} ms, derzeit {}", state, ct, oc, pc, delay, rt)
                    };
                    #[cfg(not(target_os = "linux"))]
                    let extra = String::new();
                    out.push(format!("{}: {}{} [{}] FW {} S/N {} | {}, Gerät Nr. {}, {}, max. {} mA{}", k,
                                     if d.manufacturer.is_empty() { String::new() } else { format!("{} ", d.manufacturer) }, d.product, d.vidpid(), d.bcd,
                                     if d.serial.is_empty() { "-" } else { &d.serial }, usb::speed_name(d.speed_mbit), d.address,
                                     if d.self_powered { "selbstversorgt" } else { "busversorgt" }, d.max_power_ma, extra));
                    if !d.alts.is_empty() {
                        out.push(format!("    Isochron-Alt-Settings: {}", d.alts.iter().map(|a| a.describe()).collect::<Vec<_>>().join("; ")));
                    }
                }
                None => out.push(format!("{}: NICHT VORHANDEN", k)),
            }
        }
        #[cfg(target_os = "windows")]
        out.extend(usb::windows_pnp_lines());
        for c in &self.cams() {
            let s = c.stats();
            out.push(format!("{} \"{}\" -> USB {} {} | Formate: {}", c.spec.id, c.spec.name, c.spec.usb_key.clone().unwrap_or_else(|| "?".into()), c.spec.note, if s.formats.is_empty() { "?" } else { &s.formats }));
        }
        out
    }

    pub fn report(&self) -> String {
        let devs = self.mon.devs();
        let mut l = vec![format!("USB-Kamera-Diagnosebericht  {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S")), "=".repeat(72), String::new(), "[Umgebung]".into()];
        l.extend(self.environment(&devs));
        l.push(String::new());
        l.push("[Bandbreite]".into());
        l.extend(self.bus_lines(&devs));
        l.push(String::new());
        l.push("[Strom]".into());
        l.extend(self.power_lines(&devs));
        l.push(String::new());
        l.push("[Status]".into());
        l.extend(self.diag_lines(&devs, 0));
        l.push(String::new());
        l.push("[Ereignisse seit Start]".into());
        let evs = self.mon.events();
        if evs.is_empty() { l.push("keine".into()); }
        l.extend(evs.iter().map(|e| format!("{} USB {} {}: {}", e.at.format("%H:%M:%S"), e.kind, e.key, e.text)));
        l.push(String::new());
        l.push("[System-Log live]".into());
        let sl = self.syslog.events();
        if sl.is_empty() { l.push("keine".into()); }
        l.extend(sl.iter().map(|e| format!("{} [{}] {}{}", e.ts, e.cats.join("/"), e.dev.as_ref().map(|d| format!("{{{}}} ", d)).unwrap_or_default(), e.msg)));
        l.push(String::new());
        l.push("[System-Log seit Boot, letzte 60]".into());
        let rb = self.syslog.recent_boot();
        if rb.is_empty() { l.push("keine".into()); }
        l.extend(rb.iter().map(|e| format!("{} [{}] {}", e.ts, e.cats.join("/"), e.msg)));
        l.push(String::new());
        l.push("[Checkliste Verlängerungskabel/Hub]".into());
        l.extend(CHECKLIST.iter().map(|c| format!("- {}", c)));
        l.join("\n") + "\n"
    }
}

pub fn os_description() -> String {
    #[cfg(target_os = "linux")]
    {
        let pretty = std::fs::read_to_string("/etc/os-release").ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string())))
            .unwrap_or_else(|| "Linux".into());
        let kernel = std::process::Command::new("uname").arg("-r").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        return format!("{}, Kernel {}", pretty, kernel);
    }
    #[cfg(target_os = "macos")]
    {
        let ver = std::process::Command::new("sw_vers").arg("-productVersion").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        let model = std::process::Command::new("sysctl").args(["-n", "hw.model"]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        return format!("macOS {} ({})", ver, model);
    }
    #[cfg(target_os = "windows")]
    {
        let ver = std::process::Command::new("cmd").args(["/c", "ver"]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        return if ver.is_empty() { "Windows".into() } else { ver };
    }
    #[allow(unreachable_code)]
    std::env::consts::OS.to_string()
}
