//! USB-Topologie über libusb (rusb): Geräte, Hubs, Geschwindigkeit, deklarierter Strom (bMaxPower),
//! Isochron-Alt-Settings der Kameras. Unter Linux zusätzlich sysfs: aktives Alt-Setting (= tatsächlich
//! reservierte Bandbreite), Port-Zustand, Überstrom-Zähler, Autosuspend.
//! Dazu `UsbMonitor`: pollt die Geräteliste und meldet Trennungen, Neu-Erkennungen, Speed-Fallback.

#[cfg(target_os = "windows")]
use regex::Regex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusb::{Direction, TransferType};

use crate::diag::Sink;

#[derive(Clone, Debug, Default)]
pub struct AltSetting {
    pub iface: u8,
    pub alt: u8,
    pub bytes_per_interval: u32,
    pub interval_units: u32, // High-Speed: Mikroframes (125 µs), Full-Speed: Frames (1 ms)
    pub high_speed: bool,
}

impl AltSetting {
    pub fn bits_per_s(&self) -> f64 {
        let per_s = if self.high_speed { 8000.0 } else { 1000.0 } / self.interval_units.max(1) as f64;
        self.bytes_per_interval as f64 * 8.0 * per_s
    }
    pub fn describe(&self) -> String {
        format!("Alt {} = {} B/{} = {:.1} Mbit/s", self.alt, self.bytes_per_interval,
                if self.high_speed { "125µs" } else { "1ms" }, self.bits_per_s() / 1e6)
    }
}

#[derive(Clone, Debug, Default)]
pub struct UsbDev {
    pub key: String, // "3-2.1" (Bus-Port.Port), Root-Hub "usb3"
    pub bus: u8,
    pub address: u8,
    pub ports: Vec<u8>,
    pub parent_key: Option<String>,
    pub vid: u16,
    pub pid: u16,
    pub is_hub: bool,
    pub is_video: bool,
    pub speed_mbit: u32,
    pub product: String,
    pub manufacturer: String,
    pub serial: String,
    pub bcd: String,
    pub max_power_ma: u16,
    pub self_powered: bool,
    pub alts: Vec<AltSetting>,
    pub video_ifaces: Vec<u8>,
}

impl UsbDev {
    pub fn vidpid(&self) -> String {
        format!("{:04x}:{:04x}", self.vid, self.pid)
    }
    pub fn is_root(&self) -> bool {
        self.ports.is_empty()
    }
    pub fn max_alt(&self) -> Option<&AltSetting> {
        self.alts.iter().max_by(|a, b| a.bits_per_s().partial_cmp(&b.bits_per_s()).unwrap())
    }
    /// Tatsächlich reservierte Isochron-Bandbreite (bit/s); nur Linux kennt das aktive Alt-Setting.
    pub fn reserved_bits(&self) -> Option<f64> {
        #[cfg(target_os = "linux")]
        {
            let mut total = 0.0;
            let mut any = false;
            for iface in &self.video_ifaces {
                if let Some(alt) = linux::active_alt(&self.key, *iface) {
                    any = true;
                    if let Some(a) = self.alts.iter().find(|a| a.iface == *iface && a.alt == alt) {
                        total += a.bits_per_s();
                    }
                }
            }
            if any {
                return Some(total);
            }
            return None;
        }
        #[allow(unreachable_code)]
        None
    }
    pub fn active_alt_label(&self) -> String {
        #[cfg(target_os = "linux")]
        {
            let v: Vec<String> = self.video_ifaces.iter()
                .filter_map(|i| linux::active_alt(&self.key, *i).map(|a| format!("If {} Alt {}", i, a)))
                .collect();
            if !v.is_empty() {
                return v.join(", ");
            }
        }
        String::new()
    }
}

pub fn key_for(bus: u8, ports: &[u8]) -> String {
    if ports.is_empty() {
        format!("usb{}", bus)
    } else {
        format!("{}-{}", bus, ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join("."))
    }
}

pub fn speed_mbit(s: rusb::Speed) -> u32 {
    match s {
        rusb::Speed::Low => 1,
        rusb::Speed::Full => 12,
        rusb::Speed::High => 480,
        rusb::Speed::Super => 5000,
        rusb::Speed::SuperPlus => 10000,
        _ => 0,
    }
}

pub fn speed_name(mbit: u32) -> &'static str {
    match mbit {
        1 => "Low-Speed 1,5 Mbit/s",
        12 => "Full-Speed 12 Mbit/s",
        480 => "High-Speed 480 Mbit/s",
        5000 => "SuperSpeed 5 Gbit/s",
        10000 => "SuperSpeed+ 10 Gbit/s",
        _ => "unbekannte Geschwindigkeit",
    }
}

pub fn enumerate() -> Vec<UsbDev> {
    let list = match rusb::devices() {
        Ok(l) => l,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for dev in list.iter() {
        let desc = match dev.device_descriptor() {
            Ok(d) => d,
            Err(_) => continue,
        };
        let ports = dev.port_numbers().unwrap_or_default();
        let bus = dev.bus_number();
        let parent_key = dev.get_parent().map(|p| key_for(p.bus_number(), &p.port_numbers().unwrap_or_default()));
        let v = desc.device_version();
        let mut d = UsbDev {
            key: key_for(bus, &ports),
            bus,
            address: dev.address(),
            ports,
            parent_key,
            vid: desc.vendor_id(),
            pid: desc.product_id(),
            is_hub: desc.class_code() == 9,
            speed_mbit: speed_mbit(dev.speed()),
            bcd: format!("{}.{}{}", v.major(), v.minor(), v.sub_minor()),
            ..Default::default()
        };
        let cfg = dev.active_config_descriptor().or_else(|_| dev.config_descriptor(0));
        if let Ok(cfg) = cfg {
            d.max_power_ma = cfg.max_power();
            d.self_powered = cfg.self_powered();
            for iface in cfg.interfaces() {
                for alt in iface.descriptors() {
                    if alt.class_code() == 0x0e {
                        d.is_video = true;
                        if alt.sub_class_code() == 2 && !d.video_ifaces.contains(&alt.interface_number()) {
                            d.video_ifaces.push(alt.interface_number());
                        }
                    }
                    if alt.class_code() == 9 {
                        d.is_hub = true;
                    }
                    let mut bytes = 0u32;
                    let mut interval = 1u32;
                    for ep in alt.endpoint_descriptors() {
                        if ep.transfer_type() == TransferType::Isochronous && ep.direction() == Direction::In {
                            let mps = ep.max_packet_size();
                            let base = (mps & 0x7ff) as u32;
                            let mult = ((mps >> 11) & 3) as u32 + 1;
                            bytes += base * mult;
                            let bi = ep.interval().max(1) as u32;
                            interval = if d.speed_mbit >= 480 { 1u32 << (bi - 1).min(15) } else { bi };
                        }
                    }
                    if bytes > 0 {
                        d.alts.push(AltSetting {
                            iface: alt.interface_number(),
                            alt: alt.setting_number(),
                            bytes_per_interval: bytes,
                            interval_units: interval,
                            high_speed: d.speed_mbit >= 480,
                        });
                    }
                }
            }
        }
        if let Ok(h) = dev.open() {
            d.product = h.read_product_string_ascii(&desc).unwrap_or_default();
            d.manufacturer = h.read_manufacturer_string_ascii(&desc).unwrap_or_default();
            d.serial = h.read_serial_number_string_ascii(&desc).unwrap_or_default();
        }
        #[cfg(target_os = "linux")]
        linux::fill_strings(&mut d);
        if d.product.is_empty() {
            d.product = if d.is_hub { "USB-Hub".to_string() } else { format!("USB-Gerät {}", d.vidpid()) };
        }
        out.push(d);
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

/// Alle Hubs zwischen Root-Hub und Gerät (ohne Root-Hub), vom Gerät aus gesehen nach oben.
pub fn hub_chain(devs: &[UsbDev], key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = devs.iter().find(|d| d.key == key).and_then(|d| d.parent_key.clone());
    let mut guard = 0;
    while let Some(k) = cur {
        guard += 1;
        if guard > 8 || k.starts_with("usb") {
            break;
        }
        out.push(k.clone());
        cur = devs.iter().find(|d| d.key == k).and_then(|d| d.parent_key.clone());
    }
    out
}

// ---------------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
pub mod linux {
    use super::UsbDev;

    pub fn sysdir(key: &str) -> String {
        format!("/sys/bus/usb/devices/{}", key)
    }
    pub fn read(path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
    }
    pub fn fill_strings(d: &mut UsbDev) {
        let p = sysdir(&d.key);
        if d.product.is_empty() {
            d.product = read(&format!("{}/product", p)).unwrap_or_default();
        }
        if d.manufacturer.is_empty() {
            d.manufacturer = read(&format!("{}/manufacturer", p)).unwrap_or_default();
        }
        if d.serial.is_empty() {
            d.serial = read(&format!("{}/serial", p)).unwrap_or_default();
        }
    }
    pub fn active_alt(key: &str, iface: u8) -> Option<u8> {
        read(&format!("{}/{}:1.{}/bAlternateSetting", sysdir(key), key, iface))?.parse().ok()
    }
    /// sysfs-Verzeichnis des Hub-Ports, an dem `key` hängt.
    pub fn port_dir(parent_key: &str, port: u8) -> String {
        if let Some(bus) = parent_key.strip_prefix("usb") {
            format!("/sys/bus/usb/devices/usb{bus}/{bus}-0:1.0/usb{bus}-port{port}")
        } else {
            format!("/sys/bus/usb/devices/{parent_key}/{parent_key}:1.0/{parent_key}-port{port}")
        }
    }
    pub fn port_state(parent_key: &str, port: u8) -> (String, u32, String) {
        let pd = port_dir(parent_key, port);
        (
            read(&format!("{}/state", pd)).unwrap_or_else(|| "?".into()),
            read(&format!("{}/over_current_count", pd)).and_then(|s| s.parse().ok()).unwrap_or(0),
            read(&format!("{}/connect_type", pd)).unwrap_or_else(|| "?".into()),
        )
    }
    pub fn power_info(key: &str) -> (String, String, String) {
        let p = sysdir(key);
        (
            read(&format!("{}/power/control", p)).unwrap_or_else(|| "?".into()),
            read(&format!("{}/power/autosuspend_delay_ms", p)).unwrap_or_else(|| "?".into()),
            read(&format!("{}/power/runtime_status", p)).unwrap_or_else(|| "?".into()),
        )
    }
    pub fn controller_name(bus: u8) -> String {
        let pci = std::fs::canonicalize(format!("/sys/bus/usb/devices/usb{}/..", bus))
            .map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let slot = pci.rsplit('/').next().unwrap_or("").to_string();
        let ven = read(&format!("{}/vendor", pci)).unwrap_or_default();
        let dev = read(&format!("{}/device", pci)).unwrap_or_default();
        let name = std::process::Command::new("lspci").args(["-nn", "-s", &slot]).output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .and_then(|s| s.split_once(": ").map(|x| x.1.to_string()))
            .unwrap_or_default();
        format!("{} [{}:{}]", if name.is_empty() { slot } else { name }, ven, dev)
    }
}

// ---------------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default)]
pub struct DevState {
    pub present: bool,
    pub ident: String,
    pub speed: u32,
    pub product: String,
    pub port_state: String,
    pub over_current: u32,
    pub power_control: String,
    pub self_powered: bool,
}

#[derive(Clone, Debug)]
pub struct MonEvent {
    pub at: chrono::DateTime<chrono::Local>,
    pub kind: String,
    pub key: String,
    pub text: String,
}

struct MonInner {
    devs: Vec<UsbDev>,
    states: HashMap<String, DevState>,
    counts: HashMap<String, u64>,
    events: VecDeque<MonEvent>,
    meta: HashMap<String, (Option<String>, u8)>, // key -> (parent_key, port) für Port-Infos auch bei Abwesenheit
    poll_errors: u64,
}

pub struct UsbMonitor {
    hubs_w: Mutex<Vec<String>>,
    cams_w: Mutex<Vec<String>>,
    pub started: Instant,
    inner: Mutex<MonInner>,
    sink: Sink,
    stop: AtomicBool,
}

/// Windows: Gerätestatus aller USB-Geräte aus dem PnP-Manager (Status OK/Error/Unknown, Problemcode,
/// Instanz-ID). Erkennt außerdem doppelte Seriennummern: Windows benutzt die Seriennummer als Instanz-ID;
/// taucht dieselbe VID/PID einmal mit Seriennummer und sonst mit Portpfad (`6&...&0&2`) auf, hat Windows
/// die Seriennummer als Duplikat verworfen (usbflags IgnoreHWSerNum).
#[cfg(target_os = "windows")]
pub fn windows_pnp_lines() -> Vec<String> {
    let script = r#"$ErrorActionPreference='SilentlyContinue'
$cs = Get-CimInstance Win32_ComputerSystem; $bb = Get-CimInstance Win32_BaseBoard; $bios = Get-CimInstance Win32_BIOS
"PC|$($cs.Manufacturer) $($cs.Model) | Board $($bb.Manufacturer) $($bb.Product) | BIOS $($bios.SMBIOSBIOSVersion) $($bios.ReleaseDate.ToString('yyyy-MM-dd'))"
Get-CimInstance Win32_USBController | ForEach-Object { "CTL|$($_.Name)|$($_.DeviceID)|$($_.Status)" }
Get-PnpDevice -PresentOnly | Where-Object { $_.InstanceId -like 'USB\VID_*' } | Sort-Object InstanceId | ForEach-Object { "DEV|$($_.Status)|$($_.Problem)|$($_.InstanceId)|$($_.FriendlyName)" }"#;
    let Some(out) = crate::syslog::powershell(script, Duration::from_secs(40)) else {
        return vec!["Windows PnP-Status: nicht abfragbar (PowerShell)".into()];
    };
    let mut lines = Vec::new();
    for l in out.lines() {
        if let Some(r) = l.strip_prefix("PC|") {
            lines.push(format!("Rechner: {}", r.trim()));
        } else if let Some(r) = l.strip_prefix("CTL|") {
            let f: Vec<&str> = r.splitn(3, '|').collect();
            if f.len() == 3 {
                // PCI\VEN_8086&DEV_51ED&SUBSYS_...  ->  Chip 8086:51ed
                let rx = Regex::new(r"(?i)VEN_([0-9A-F]{4})&DEV_([0-9A-F]{4})").unwrap();
                let chip = rx.captures(f[1]).map(|c| format!(" [Chip {}:{}]", c[1].to_lowercase(), c[2].to_lowercase())).unwrap_or_default();
                lines.push(format!("USB-Controller: {}{} Status {}", f[0].trim(), chip, f[2].trim()));
            }
        }
    }
    lines.push("Windows PnP-Status (Status | Problemcode | Instanz-ID | Name):".to_string());
    let mut per_vidpid: HashMap<String, (bool, bool)> = HashMap::new(); // (seriell, portpfad)
    let mut problems = 0;
    for l in out.lines() {
        let Some(l) = l.strip_prefix("DEV|") else { continue };
        let f: Vec<&str> = l.splitn(4, '|').collect();
        if f.len() < 4 { continue; }
        let (status, problem, inst, name) = (f[0].trim(), f[1].trim(), f[2].trim(), f[3].trim());
        if status != "OK" { problems += 1; }
        if let Some(rest) = inst.strip_prefix("USB\\") {
            let mut it = rest.splitn(2, '\\');
            let hw = it.next().unwrap_or("").to_uppercase();
            let id = it.next().unwrap_or("");
            if !hw.contains("&MI_") {
                let vp = hw.split('&').take(2).collect::<Vec<_>>().join("&");
                let e = per_vidpid.entry(vp).or_insert((false, false));
                if id.contains('&') { e.1 = true } else { e.0 = true }
            }
        }
        lines.push(format!("  {:8} {:>3} {} {}", status, problem, inst, name));
    }
    if problems > 0 {
        lines.push(format!("  !! {} USB-Gerät(e) mit Status ungleich OK (Problemcode = Geräte-Manager-Code, z. B. 43 = Gerät gemeldet Fehler, 10 = Start fehlgeschlagen, 28 = kein Treiber)", problems));
    }
    for (vp, (ser, port)) in per_vidpid {
        if ser && port {
            lines.push(format!("  !! {}: mehrere Geräte mit identischer Seriennummer – Windows hat die Seriennummer verworfen und nutzt den Portpfad (usbflags IgnoreHWSerNum). Gleiche Kameras mit gleicher S/N sind unter Windows eine bekannte Ursache für wechselndes Erkennen.", vp.replace("VID_", "").replace("&PID_", ":").to_lowercase()));
        }
    }
    lines
}

impl UsbMonitor {
    pub fn start(devs: Vec<UsbDev>, hubs: Vec<String>, cams: Vec<String>, sink: Sink, interval: Duration) -> Arc<Self> {
        let mut meta = HashMap::new();
        for d in &devs {
            meta.insert(d.key.clone(), (d.parent_key.clone(), *d.ports.last().unwrap_or(&0)));
        }
        let watched: Vec<String> = hubs.iter().chain(cams.iter()).cloned().collect();
        let states = Self::states_for(&devs, &watched, &meta);
        let mon = Arc::new(UsbMonitor {
            hubs_w: Mutex::new(hubs),
            cams_w: Mutex::new(cams),
            started: Instant::now(),
            inner: Mutex::new(MonInner { devs, states, counts: HashMap::new(), events: VecDeque::new(), meta, poll_errors: 0 }),
            sink,
            stop: AtomicBool::new(false),
        });
        {
            let inner = mon.inner.lock().unwrap();
            let slow: Vec<(String, u32)> = inner.states.iter()
                .filter(|(_, s)| s.present && s.speed > 0 && s.speed < 480).map(|(k, s)| (k.clone(), s.speed)).collect();
            drop(inner);
            for (k, sp) in slow {
                mon.bump(&format!("speed:{}", k));
                mon.event("WARNUNG", &k, &format!("läuft nur mit {} Mbit/s (kein High-Speed) – Leitung/Stecker prüfen", sp));
            }
        }
        let m2 = mon.clone();
        std::thread::Builder::new().name("usb-monitor".into()).spawn(move || m2.run(interval)).ok();
        mon
    }

    fn states_for(devs: &[UsbDev], watched: &[String], meta: &HashMap<String, (Option<String>, u8)>) -> HashMap<String, DevState> {
        let mut out = HashMap::new();
        for k in watched {
            let mut st = DevState::default();
            if let Some(d) = devs.iter().find(|d| &d.key == k) {
                st.present = true;
                st.ident = format!("Nr. {}", d.address);
                st.speed = d.speed_mbit;
                st.product = d.product.clone();
                st.self_powered = d.self_powered;
            }
            #[cfg(target_os = "linux")]
            {
                if let Some((Some(parent), port)) = meta.get(k) {
                    let (state, oc, _) = linux::port_state(parent, *port);
                    st.port_state = state;
                    st.over_current = oc;
                }
                if st.present {
                    st.power_control = linux::power_info(k).0;
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = meta;
                st.port_state = if st.present { "OK".into() } else { "fehlt".into() };
            }
            out.insert(k.clone(), st);
        }
        out
    }

    /// Überwachte Hub-Positionen (zur Laufzeit erweiterbar, Hot-Plug).
    pub fn hubs(&self) -> Vec<String> {
        self.hubs_w.lock().unwrap().clone()
    }
    /// Überwachte Kamera-Positionen.
    pub fn cams(&self) -> Vec<String> {
        self.cams_w.lock().unwrap().clone()
    }
    /// Weitere Hubs/Kameras in die Überwachung aufnehmen (nach Hot-Plug).
    pub fn add_watch(&self, hubs: &[String], cams: &[String]) {
        {
            let mut h = self.hubs_w.lock().unwrap();
            for k in hubs { if !h.contains(k) { h.push(k.clone()); } }
            h.sort();
            let mut c = self.cams_w.lock().unwrap();
            for k in cams { if !c.contains(k) { c.push(k.clone()); } }
        }
        let mut inner = self.inner.lock().unwrap();
        let devs = inner.devs.clone();
        for d in &devs {
            inner.meta.entry(d.key.clone()).or_insert((d.parent_key.clone(), *d.ports.last().unwrap_or(&0)));
        }
        let meta = inner.meta.clone();
        let new_keys: Vec<String> = hubs.iter().chain(cams.iter()).cloned().collect();
        for (k, st) in Self::states_for(&devs, &new_keys, &meta) {
            inner.states.entry(k).or_insert(st);
        }
    }

    fn run(self: Arc<Self>, interval: Duration) {
        while !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(interval);
            let watched: Vec<String> = self.hubs().into_iter().chain(self.cams()).collect();
            let devs = enumerate();
            if devs.is_empty() {
                let mut inner = self.inner.lock().unwrap();
                inner.poll_errors += 1;
                continue;
            }
            let (old_states, meta) = {
                let inner = self.inner.lock().unwrap();
                (inner.states.clone(), inner.meta.clone())
            };
            let new_states = Self::states_for(&devs, &watched, &meta);
            let mut pending: Vec<(String, String, String, String)> = Vec::new(); // (kind, key, text, counter)
            // Alle Hubs und Videogeräte vergleichen, auch solche, die beim Start noch nicht da waren
            // (Kunde steckt den Hub erst später an, Hub taucht kurz auf und verschwindet wieder).
            {
                let old_devs = self.inner.lock().unwrap().devs.clone();
                let interesting = |d: &UsbDev| (d.is_hub && !d.is_root()) || d.is_video;
                for d in devs.iter().filter(|d| interesting(d)) {
                    let was = old_devs.iter().find(|o| o.key == d.key && o.address == d.address).is_some();
                    if !was && !watched.contains(&d.key) {
                        pending.push(("ERSCHIENEN".into(), d.key.clone(),
                                      format!("{} [{}] {}, Nr. {}{}", if d.product.is_empty() { "USB-Gerät".into() } else { d.product.clone() }, d.vidpid(),
                                              speed_name(d.speed_mbit), d.address, if d.is_hub { ", Hub" } else { ", Video" }),
                                      format!("appear:{}", d.key)));
                    }
                }
                for o in old_devs.iter().filter(|d| interesting(d)) {
                    let still = devs.iter().any(|d| d.key == o.key && d.address == o.address);
                    if !still && !watched.contains(&o.key) {
                        pending.push(("VERSCHWUNDEN".into(), o.key.clone(),
                                      format!("{} [{}] Nr. {}{}", if o.product.is_empty() { "USB-Gerät".into() } else { o.product.clone() }, o.vidpid(), o.address,
                                              if o.is_hub { ", Hub – samt allen Geräten dahinter" } else { "" }),
                                      format!("vanish:{}", o.key)));
                    }
                }
            }
            for k in &watched {
                let o = old_states.get(k).cloned().unwrap_or_default();
                let n = new_states.get(k).cloned().unwrap_or_default();
                if o.present && !n.present {
                    pending.push(("TRENNUNG".into(), k.clone(), format!("{} ({}) ist weg, Zustand {}", o.product, o.ident, n.port_state), format!("disconnect:{}", k)));
                } else if !o.present && n.present {
                    pending.push(("NEU ERKANNT".into(), k.clone(), format!("{} ({}), {} Mbit/s", n.product, n.ident, n.speed), format!("reconnect:{}", k)));
                    if n.speed > 0 && n.speed < 480 {
                        pending.push(("SPEED-FALLBACK".into(), k.clone(), format!("nur {} Mbit/s – High-Speed-Handshake gescheitert", n.speed), format!("speed:{}", k)));
                    }
                } else if o.present && n.present {
                    if o.ident != n.ident {
                        pending.push(("NEU ERKANNT".into(), k.clone(), format!("neu aufgezählt ({} -> {}), {} Mbit/s", o.ident, n.ident, n.speed), format!("disconnect:{}", k)));
                        pending.push((String::new(), k.clone(), String::new(), format!("reconnect:{}", k)));
                    }
                    if o.speed != n.speed {
                        let c = if n.speed > 0 && n.speed < 480 { format!("speed:{}", k) } else { String::new() };
                        pending.push(("SPEED".into(), k.clone(), format!("{} -> {} Mbit/s", o.speed, n.speed), c));
                    }
                }
                if n.over_current != o.over_current {
                    pending.push(("ÜBERSTROM".into(), k.clone(), format!("Überstrom-Zähler {} -> {}", o.over_current, n.over_current), format!("overcurrent:{}", k)));
                }
                if n.port_state != o.port_state && !["configured", "suspended", "OK", "?"].contains(&n.port_state.as_str()) {
                    pending.push(("ZUSTAND".into(), k.clone(), format!("{} -> {}", o.port_state, n.port_state), String::new()));
                }
            }
            {
                let mut inner = self.inner.lock().unwrap();
                inner.devs = devs;
                inner.states = new_states;
            }
            for (kind, key, text, counter) in pending {
                if !counter.is_empty() {
                    self.bump(&counter);
                }
                if !kind.is_empty() {
                    self.event(&kind, &key, &text);
                }
            }
        }
    }

    fn bump(&self, counter: &str) {
        let mut inner = self.inner.lock().unwrap();
        *inner.counts.entry(counter.to_string()).or_insert(0) += 1;
    }

    fn event(&self, kind: &str, key: &str, text: &str) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.events.push_back(MonEvent { at: chrono::Local::now(), kind: kind.into(), key: key.into(), text: text.into() });
            if inner.events.len() > 300 {
                inner.events.pop_front();
            }
        }
        (self.sink)(&format!("USB {} {}: {}", kind, key, text));
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    pub fn devs(&self) -> Vec<UsbDev> {
        self.inner.lock().unwrap().devs.clone()
    }
    pub fn state(&self, key: &str) -> DevState {
        self.inner.lock().unwrap().states.get(key).cloned().unwrap_or_default()
    }
    pub fn present(&self, key: &str) -> bool {
        self.state(key).present
    }
    pub fn count(&self, kind: &str, keys: &[String]) -> u64 {
        let inner = self.inner.lock().unwrap();
        keys.iter().map(|k| *inner.counts.get(&format!("{}:{}", kind, k)).unwrap_or(&0)).sum()
    }
    pub fn total(&self, kind: &str) -> u64 {
        let inner = self.inner.lock().unwrap();
        inner.counts.iter().filter(|(k, _)| k.starts_with(&format!("{}:", kind))).map(|(_, v)| *v).sum()
    }
    pub fn poll_errors(&self) -> u64 {
        self.inner.lock().unwrap().poll_errors
    }
    pub fn events(&self) -> Vec<MonEvent> {
        self.inner.lock().unwrap().events.iter().cloned().collect()
    }
    pub fn any_problem(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.counts.iter().any(|(k, v)| *v > 0 && !k.starts_with("appear:"))
    }

    pub fn simultaneous_losses(&self, window: Duration) -> u64 {
        let cam_keys = self.cams();
        let cams: HashSet<&String> = cam_keys.iter().collect();
        let evs = self.events();
        let mut ts: Vec<(chrono::DateTime<chrono::Local>, String)> = evs.iter()
            .filter(|e| e.kind == "TRENNUNG" && cams.contains(&e.key)).map(|e| (e.at, e.key.clone())).collect();
        ts.sort_by_key(|x| x.0);
        let mut clusters = 0;
        let mut i = 0;
        while i < ts.len() {
            let mut j = i;
            let mut devs: HashSet<String> = HashSet::new();
            devs.insert(ts[i].1.clone());
            while j + 1 < ts.len() && (ts[j + 1].0 - ts[i].0).to_std().unwrap_or_default() <= window {
                j += 1;
                devs.insert(ts[j].1.clone());
            }
            if devs.len() >= 2 {
                clusters += 1;
            }
            i = j + 1;
        }
        clusters
    }

    pub fn verdict(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let (hubs, cams) = (self.hubs(), self.cams());
        let hub_dc = self.count("disconnect", &hubs);
        let sim = self.simultaneous_losses(Duration::from_secs(2));
        let singles: Vec<String> = cams.iter()
            .filter_map(|c| { let n = self.count("disconnect", std::slice::from_ref(c)); if n > 0 { Some(format!("{} {}x", c, n)) } else { None } })
            .collect();
        let slow: Vec<String> = cams.iter().chain(hubs.iter())
            .filter(|k| { let s = self.state(k); s.present && s.speed > 0 && s.speed < 480 }).cloned().collect();
        let oc = self.total("overcurrent");
        if hub_dc > 0 {
            lines.push(format!("Der Hub selbst wurde {}x getrennt/neu erkannt -> Fehler liegt VOR dem Hub: Verlängerungskabel, PC-Port oder Hub-Netzteil – nicht die Kameras.", hub_dc));
        }
        if sim > 0 && hub_dc == 0 {
            lines.push(format!("{}x fielen mehrere Kameras innerhalb von 2 s gemeinsam aus -> gemeinsame Ursache: Hub-Versorgung oder Upstream-Strecke des Hubs.", sim));
        }
        if !singles.is_empty() && sim == 0 && hub_dc == 0 {
            lines.push(format!("Nur einzelne Kameras fallen aus ({}) -> Kamerakabel/-stecker, Hub-Port oder die Kamera selbst.", singles.join(", ")));
        }
        if !slow.is_empty() {
            lines.push(format!("Nur Full-Speed erkannt: {} -> High-Speed-Handshake scheitert, typisch für zu lange oder schlechte Leitung.", slow.join(", ")));
        }
        if oc > 0 {
            lines.push(format!("{} Überstrom-Ereignis(se) -> Versorgung/Kurzschluss am Hub prüfen.", oc));
        }
        if lines.is_empty() {
            lines.push(format!("Keine Trennung seit Start der Überwachung ({}).", crate::diag::fmt_dur(self.started.elapsed())));
        }
        lines
    }
}
