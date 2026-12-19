//! Kamera-Erkennung (nokhwa), Zuordnung Kamera -> USB-Gerät je Plattform, und ein Aufnahme-Thread je
//! Kamera, der MJPEG anfordert, die Roh-Bytes zählt (echte Datenrate), dekodiert und Statistik führt.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nokhwa::pixel_format::RgbFormat;
use nokhwa::utils::{ApiBackend, CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution};
use nokhwa::Camera;

use crate::diag::Sink;
use crate::usb::{UsbDev, UsbMonitor};

#[derive(Clone, Debug)]
pub struct CamSpec {
    pub index: CameraIndex,
    pub id: String,       // Linux: /dev/videoN, sonst #N
    pub name: String,
    pub usb_key: Option<String>,
    pub vidpid: String,
    pub note: String,
}

pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub rgb: Vec<u8>,
    pub seq: u64,
}

#[derive(Clone, Debug, Default)]
pub struct CamStats {
    pub status: String,
    pub fourcc: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub bytes_per_s: f64,
    pub payload_known: bool,
    pub frames_ok: u64,
    pub frames_bad: u64,
    pub read_fail: u64,
    pub reopen: u64,
    pub max_gap: f64,
    pub gaps_500: u64,
    pub last_errno: i32,
    pub formats: String,
}

pub struct CamShared {
    pub spec: CamSpec,
    pub stats: Mutex<CamStats>,
    pub frame: Mutex<Option<Frame>>,
    pub stop: AtomicBool,
}

impl CamShared {
    pub fn new(spec: CamSpec) -> Arc<Self> {
        Arc::new(CamShared {
            spec,
            stats: Mutex::new(CamStats { status: "öffne …".into(), ..Default::default() }),
            frame: Mutex::new(None),
            stop: AtomicBool::new(false),
        })
    }
    pub fn stats(&self) -> CamStats {
        self.stats.lock().unwrap().clone()
    }
    pub fn label(&self) -> String {
        match &self.spec.usb_key {
            Some(k) => format!("{} ({})", self.spec.id, k),
            None => self.spec.id.clone(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
fn cam_id(info: &nokhwa::utils::CameraInfo) -> String {
    match info.index() {
        CameraIndex::Index(n) => {
            if cfg!(target_os = "linux") { format!("/dev/video{}", n) } else { format!("#{}", n) }
        }
        CameraIndex::String(s) => s.clone(),
    }
}

#[cfg(target_os = "linux")]
fn capture_nodes() -> Option<HashSet<String>> {
    let rd = std::fs::read_dir("/dev/v4l/by-path").ok()?;
    let mut set = HashSet::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with("video-index0") {
            if let Ok(p) = std::fs::canonicalize(e.path()) {
                set.insert(p.to_string_lossy().to_string());
            }
        }
    }
    Some(set)
}

#[cfg(target_os = "linux")]
fn usb_key_for_video(n: u32) -> Option<String> {
    let mut p = std::fs::canonicalize(format!("/sys/class/video4linux/video{}/device", n)).ok()?;
    for _ in 0..8 {
        if p.join("idVendor").exists() {
            return p.file_name().map(|s| s.to_string_lossy().to_string());
        }
        p = p.parent()?.to_path_buf();
    }
    None
}

fn match_usb(info: &nokhwa::utils::CameraInfo, devs: &[UsbDev], used: &mut HashSet<String>) -> (Option<String>, String) {
    #[cfg(target_os = "linux")]
    {
        let _ = devs;
        if let Ok(n) = info.index().as_index() {
            if let Some(k) = usb_key_for_video(n) {
                used.insert(k.clone());
                return (Some(k), String::new());
            }
        }
        return (None, "keine USB-Kamera (PCI/CSI)".into());
    }
    #[cfg(target_os = "macos")]
    {
        // uniqueID = "0x" + LocationID(8 hex) + VID(4 hex) + PID(4 hex)
        let misc = info.misc();
        if misc.starts_with("0x") && misc.len() >= 18 {
            if let (Ok(loc), Ok(vid), Ok(pid)) = (u32::from_str_radix(&misc[2..10], 16), u16::from_str_radix(&misc[10..14], 16), u16::from_str_radix(&misc[14..18], 16)) {
                let bus = (loc >> 24) as u8;
                let mut ports = Vec::new();
                let mut rest = loc & 0x00ff_ffff;
                let mut shift = 20i32;
                while shift >= 0 {
                    let nib = ((rest >> shift) & 0xf) as u8;
                    if nib == 0 { break; }
                    ports.push(nib);
                    shift -= 4;
                }
                rest = 0;
                let _ = rest;
                if let Some(d) = devs.iter().find(|d| d.bus == bus && d.ports == ports) {
                    used.insert(d.key.clone());
                    return (Some(d.key.clone()), String::new());
                }
                if let Some(d) = devs.iter().find(|d| d.vid == vid && d.pid == pid && d.is_video && !used.contains(&d.key)) {
                    used.insert(d.key.clone());
                    return (Some(d.key.clone()), "Zuordnung über VID/PID (Reihenfolge angenommen)".into());
                }
            }
        }
        return (None, "keine USB-Kamera oder nicht zuzuordnen".into());
    }
    #[cfg(target_os = "windows")]
    {
        let misc = info.misc().to_lowercase();
        let rx = regex::Regex::new(r"vid_([0-9a-f]{4})&pid_([0-9a-f]{4})").unwrap();
        if let Some(c) = rx.captures(&misc) {
            let vid = u16::from_str_radix(&c[1], 16).unwrap_or(0);
            let pid = u16::from_str_radix(&c[2], 16).unwrap_or(0);
            let cands: Vec<&UsbDev> = devs.iter().filter(|d| d.vid == vid && d.pid == pid && d.is_video).collect();
            if let Some(d) = cands.iter().find(|d| !d.serial.is_empty() && misc.contains(&format!("#{}#", d.serial.to_lowercase()))) {
                used.insert(d.key.clone());
                return (Some(d.key.clone()), String::new());
            }
            if let Some(d) = cands.iter().find(|d| !used.contains(&d.key)) {
                used.insert(d.key.clone());
                return (Some(d.key.clone()), if cands.len() > 1 { "Zuordnung über VID/PID (Reihenfolge angenommen)".into() } else { String::new() });
            }
        }
        return (None, "keine USB-Kamera oder nicht zuzuordnen".into());
    }
    #[allow(unreachable_code)]
    {
        let _ = (info, devs, used);
        (None, String::new())
    }
}

pub fn list_cameras(devs: &[UsbDev], exclude: &HashSet<String>, include_all: bool, explicit: &[String], quiet: bool) -> anyhow::Result<Vec<CamSpec>> {
    let infos = nokhwa::query(ApiBackend::Auto).map_err(|e| anyhow::anyhow!("Kameraabfrage fehlgeschlagen: {e}"))?;
    #[cfg(target_os = "linux")]
    let capture = capture_nodes();
    let mut used = HashSet::new();
    let mut specs = Vec::new();
    for info in infos {
        let id = cam_id(&info);
        if !explicit.is_empty() && !explicit.iter().any(|e| *e == id || *e == id.trim_start_matches('#')) {
            continue;
        }
        #[cfg(target_os = "linux")]
        if let Some(set) = &capture {
            if let Ok(real) = std::fs::canonicalize(&id) {
                if !set.contains(&real.to_string_lossy().to_string()) {
                    continue; // Metadaten-Knoten (videoN+1)
                }
            }
        }
        let (usb_key, note) = match_usb(&info, devs, &mut used);
        let vidpid = usb_key.as_ref().and_then(|k| devs.iter().find(|d| &d.key == k)).map(|d| d.vidpid()).unwrap_or_default();
        if explicit.is_empty() && !include_all {
            if usb_key.is_none() {
                if !quiet { println!("  übersprungen: {} ({}) – {}", id, info.human_name(), note); }
                continue;
            }
            if exclude.contains(&vidpid) {
                if !quiet { println!("  ausgeblendet: {} ({}) [{}] – Ausschlussliste", id, info.human_name(), vidpid); }
                continue;
            }
        }
        specs.push(CamSpec { index: info.index().clone(), id, name: info.human_name(), usb_key, vidpid, note });
    }
    Ok(specs)
}

// ---------------------------------------------------------------------------------------------
struct RateMeter {
    samples: VecDeque<(Instant, usize)>,
}

impl RateMeter {
    fn new() -> Self {
        RateMeter { samples: VecDeque::new() }
    }
    fn add(&mut self, n: usize) {
        let now = Instant::now();
        self.samples.push_back((now, n));
        while let Some((t, _)) = self.samples.front() {
            if now.duration_since(*t) > Duration::from_secs(2) {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }
    fn rates(&self) -> (f64, f64) {
        if self.samples.len() < 2 {
            return (0.0, 0.0);
        }
        let span = self.samples.back().unwrap().0.duration_since(self.samples.front().unwrap().0).as_secs_f64();
        if span <= 0.0 {
            return (0.0, 0.0);
        }
        let bytes: usize = self.samples.iter().skip(1).map(|s| s.1).sum();
        ((self.samples.len() - 1) as f64 / span, bytes as f64 / span)
    }
}

fn classify_error(e: &str) -> i32 {
    let l = e.to_lowercase();
    for (code, needles) in [
        // Windows Media Foundation: MF_E_HW_MFT_FAILED_START_STREAMING (0xC00D3704) – Stream-Start verweigert
        (1001, &["hardware mft", "0xc00d3704", "lack of hardware resources"][..]),
        // MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED / PREEMPTED – Gerät weg oder von anderer App übernommen
        (1002, &["0xc00d3ea2", "device invalidated", "0xc00d3ea3", "preempted"][..]),
        (28, &["os error 28", "no space left"][..]),
        (16, &["os error 16", "busy"][..]),
        (19, &["os error 19", "no such device"][..]),
        (13, &["os error 13", "permission", "access"][..]),
        (110, &["os error 110", "timed out"][..]),
    ] {
        if needles.iter().any(|n| l.contains(n)) {
            return code;
        }
    }
    0
}

/// Windows: Programme, die gerade eine Kamera benutzen (Registry CapabilityAccessManager/ConsentStore/webcam:
/// LastUsedTimeStop == 0 heißt "läuft noch"). Nennt Apps, nicht die konkrete Kamera; eigener Prozess ausgefiltert.
#[cfg(target_os = "windows")]
fn who_holds_windows() -> Vec<String> {
    let script = r#"$ErrorActionPreference='SilentlyContinue'
$base='HKCU:\Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam'
foreach ($p in @($base, "$base\NonPackaged")) { Get-ChildItem $p | ForEach-Object { $v = Get-ItemProperty $_.PSPath; if ($v.LastUsedTimeStart -and $v.LastUsedTimeStop -eq 0) { $_.PSChildName } } }"#;
    crate::syslog::powershell(script, Duration::from_secs(20)).map(|o| o.lines().map(|l| l.trim().replace('#', "\\")).filter(|l| !l.is_empty() && !l.to_lowercase().contains("multicam")).collect()).unwrap_or_default()
}

/// Erklärung für einen verweigerten Stream-Start unter Windows.
#[cfg(target_os = "windows")]
fn stream_start_hint() -> String {
    let apps = who_holds_windows();
    if apps.is_empty() {
        "Stream-Start verweigert (MF_E_HW_MFT_FAILED_START_STREAMING): keine andere App nutzt eine Kamera -> USB-Bandbreite erschöpft oder Kamera reagiert nicht (aus-/einstecken)".to_string()
    } else {
        format!("Stream-Start verweigert (MF_E_HW_MFT_FAILED_START_STREAMING): Kamera wird genutzt von {}", apps.join(", "))
    }
}
#[cfg(not(target_os = "windows"))]
fn stream_start_hint() -> String {
    "Stream-Start verweigert: Kamera belegt, Bandbreite erschöpft oder Gerät reagiert nicht".to_string()
}

#[cfg(target_os = "linux")]
fn who_holds(dev: &str) -> Vec<String> {
    let real = std::fs::canonicalize(dev).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| dev.to_string());
    let mut out = HashSet::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let pid = e.file_name().to_string_lossy().to_string();
            if !pid.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if let Ok(fds) = std::fs::read_dir(format!("/proc/{}/fd", pid)) {
                for fd in fds.flatten() {
                    if let Ok(t) = std::fs::read_link(fd.path()) {
                        if t.to_string_lossy() == real {
                            let comm = std::fs::read_to_string(format!("/proc/{}/comm", pid)).unwrap_or_default().trim().to_string();
                            out.insert(format!("{}({})", comm, pid));
                        }
                    }
                }
            }
        }
    }
    let mut v: Vec<String> = out.into_iter().collect();
    v.sort();
    v
}

/// Tatsächliche Länge eines MJPEG-Frames: bis zum letzten EOI-Marker (FF D9). Treiber liefern oft den
/// kompletten, mit Nullen aufgefüllten Puffer (sizeimage), was die Datenrate massiv überschätzen würde.
fn jpeg_used_len(d: &[u8]) -> usize {
    if d.len() < 4 {
        return d.len();
    }
    d.windows(2).rposition(|w| w == [0xFF, 0xD9]).map(|p| p + 2).unwrap_or(d.len())
}

fn yuyv_to_rgb(src: &[u8], w: u32, h: u32) -> Vec<u8> {
    let n = (w * h) as usize;
    let mut out = vec![0u8; n * 3];
    for i in 0..n / 2 {
        let (y0, u, y1, v) = (src[i * 4] as f32, src[i * 4 + 1] as f32 - 128.0, src[i * 4 + 2] as f32, src[i * 4 + 3] as f32 - 128.0);
        for (k, y) in [y0, y1].iter().enumerate() {
            let r = (y + 1.402 * v).clamp(0.0, 255.0) as u8;
            let g = (y - 0.344 * u - 0.714 * v).clamp(0.0, 255.0) as u8;
            let b = (y + 1.772 * u).clamp(0.0, 255.0) as u8;
            let o = (i * 2 + k) * 3;
            out[o] = r;
            out[o + 1] = g;
            out[o + 2] = b;
        }
    }
    out
}

pub fn spawn_capture(shared: Arc<CamShared>, req: (u32, u32, u32), open_lock: Arc<Mutex<()>>, mon: Option<Arc<UsbMonitor>>, sink: Sink) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new().name(format!("cam {}", shared.spec.id)).spawn(move || run_capture(shared, req, open_lock, mon, sink)).expect("thread")
}

fn set_status(shared: &CamShared, sink: &Sink, s: &str) {
    let mut st = shared.stats.lock().unwrap();
    if st.status != s {
        st.status = s.to_string();
        drop(st);
        sink(&format!("KAMERA {}: {}", shared.label(), s));
    }
}

fn run_capture(shared: Arc<CamShared>, req: (u32, u32, u32), open_lock: Arc<Mutex<()>>, mon: Option<Arc<UsbMonitor>>, sink: Sink) {
    let (w, h, fps) = req;
    let mut seq = 0u64;
    let mut fail_streak = 0u32; // Öffnen/Stream-Zyklen in Folge ohne ein einziges Bild
    let mut hint_cache = String::new();
    while !shared.stop.load(Ordering::Relaxed) {
        if fail_streak > 0 {
            // Backoff: 1 s, 2 s, ... max 10 s – statt im Sekundentakt zu hämmern und das Protokoll zu fluten
            let wait = Duration::from_secs(fail_streak.min(10) as u64);
            let t0 = Instant::now();
            while t0.elapsed() < wait {
                if shared.stop.load(Ordering::Relaxed) { return; }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        // ---- öffnen (nacheinander, damit die Bandbreitenvergabe deterministisch ist)
        let open_result = {
            let _g = open_lock.lock().unwrap();
            let fmt = RequestedFormat::new::<RgbFormat>(RequestedFormatType::Closest(CameraFormat::new(Resolution::new(w, h), FrameFormat::MJPEG, fps)));
            Camera::new(shared.spec.index.clone(), fmt).and_then(|mut c| c.open_stream().map(|_| c))
        };
        let mut cam = match open_result {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                let code = classify_error(&msg);
                let gone = mon.as_ref().zip(shared.spec.usb_key.as_ref()).map(|(m, k)| !m.present(k)).unwrap_or(false)
                    || (cfg!(target_os = "linux") && !std::path::Path::new(&shared.spec.id).exists());
                let status = if gone {
                    "getrennt (USB-Gerät weg)".to_string()
                } else {
                    match code {
                        28 => "USB-Bandbreite erschöpft".to_string(),
                        16 => {
                            #[cfg(target_os = "linux")]
                            { let h = who_holds(&shared.spec.id); format!("belegt von {}", if h.is_empty() { "anderem Prozess".to_string() } else { h.join(", ") }) }
                            #[cfg(not(target_os = "linux"))]
                            { "belegt von anderem Programm".to_string() }
                        }
                        0 => format!("Öffnen fehlgeschlagen: {}", msg.chars().take(80).collect::<String>()),
                        c => format!("{}", crate::syslog::errno_hint(c)),
                    }
                };
                {
                    let mut st = shared.stats.lock().unwrap();
                    st.last_errno = code;
                }
                set_status(&shared, &sink, &status);
                fail_streak += 1;
                continue;
            }
        };
        let cf = cam.camera_format();
        let formats = cam.compatible_camera_formats().map(|v| {
            let mut m: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
            for f in v {
                m.entry(f.format().to_string()).or_default().push(format!("{}x{}@{}", f.width(), f.height(), f.frame_rate()));
            }
            m.into_iter().map(|(k, mut v)| { v.sort(); v.dedup(); format!("{} {}", k, v.join(", ")) }).collect::<Vec<_>>().join("; ")
        }).unwrap_or_default();
        {
            let mut st = shared.stats.lock().unwrap();
            st.fourcc = cf.format().to_string();
            st.width = cf.width();
            st.height = cf.height();
            st.last_errno = 0;
            if st.formats.is_empty() { st.formats = formats; }
        }
        let ok_status = if cf.format() == FrameFormat::MJPEG { "läuft" } else { "läuft – KEIN MJPEG!" };
        let ok_label = format!("{} ({}x{} {})", ok_status, cf.width(), cf.height(), cf.format());
        if fail_streak == 0 {
            set_status(&shared, &sink, &ok_label);
        } else {
            // nach Fehlzyklen erst "läuft" melden, wenn wirklich ein Bild kommt
            shared.stats.lock().unwrap().status = format!("Stream offen – warte auf Bilder ({}. Versuch)", fail_streak + 1);
        }
        let mut meter = RateMeter::new();
        let mut failures = 0u32;
        let mut last_frame: Option<Instant> = None;
        let mut bad_notified = 0u64;
        let mut got_frame = false;
        // ---- Bilder lesen
        loop {
            if shared.stop.load(Ordering::Relaxed) {
                let _ = cam.stop_stream();
                return;
            }
            let buf = match cam.frame() {
                Ok(b) => b,
                Err(e) => {
                    failures += 1;
                    let msg = e.to_string();
                    let gone = classify_error(&msg) == 19 || (cfg!(target_os = "linux") && !std::path::Path::new(&shared.spec.id).exists());
                    let mut st = shared.stats.lock().unwrap();
                    st.read_fail += 1;
                    if failures > 30 || gone {
                        st.reopen += 1;
                        let code = classify_error(&msg);
                        st.last_errno = code;
                        drop(st);
                        fail_streak = if got_frame { 1 } else { fail_streak + 1 };
                        let status = if gone {
                            "getrennt (USB-Gerät weg)".to_string()
                        } else if code == 1001 || code == 1002 {
                            if hint_cache.is_empty() || fail_streak % 10 == 0 { hint_cache = stream_start_hint(); }
                            hint_cache.clone()
                        } else {
                            "keine Bilder – öffne neu".to_string()
                        };
                        set_status(&shared, &sink, &status);
                        // Meldung drosseln: 1., 2., 3., 5., 10. und dann jeder 10. Fehlzyklus
                        if fail_streak <= 3 || fail_streak == 5 || fail_streak % 10 == 0 {
                            sink(&format!("KAMERA {}: Stream abgebrochen ({}. Mal in Folge): {}", shared.label(), fail_streak,
                                          if gone { "USB-Gerät verschwunden".to_string() } else { format!("30 Lesefehler in Folge ({})", msg.chars().take(120).collect::<String>()) }));
                        }
                        let _ = cam.stop_stream();
                        break;
                    }
                    drop(st);
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
            };
            failures = 0;
            if !got_frame {
                got_frame = true;
                if fail_streak > 0 { fail_streak = 0; set_status(&shared, &sink, &ok_label); }
            }
            let now = Instant::now();
            if let Some(lf) = last_frame {
                let gap = now.duration_since(lf).as_secs_f64();
                let mut st = shared.stats.lock().unwrap();
                if gap > st.max_gap { st.max_gap = gap; }
                if gap > 0.5 {
                    st.gaps_500 += 1;
                    if gap > 1.0 { drop(st); sink(&format!("KAMERA {}: {:.1} s ohne Bild", shared.label(), gap)); }
                }
            }
            last_frame = Some(now);
            let res = buf.resolution();
            let (bw, bh) = (res.width(), res.height());
            let data = buf.buffer();
            let used = if buf.source_frame_format() == FrameFormat::MJPEG { jpeg_used_len(data) } else { data.len() };
            let (rgb, payload_known) = match buf.source_frame_format() {
                FrameFormat::MJPEG => {
                    match image::load_from_memory_with_format(&data[..used], image::ImageFormat::Jpeg) {
                        Ok(img) => (Some(img.to_rgb8()), true),
                        Err(_) => (None, true),
                    }
                }
                FrameFormat::YUYV if data.len() >= (bw * bh * 2) as usize => {
                    (Some(image::RgbImage::from_raw(bw, bh, yuyv_to_rgb(data, bw, bh)).unwrap()), true)
                }
                FrameFormat::RAWRGB if data.len() >= (bw * bh * 3) as usize => {
                    (image::RgbImage::from_raw(bw, bh, data[..(bw * bh * 3) as usize].to_vec()), false)
                }
                _ => (None, false),
            };
            meter.add(if payload_known { used } else { 0 });
            let (fps_m, bps) = meter.rates();
            let mut st = shared.stats.lock().unwrap();
            st.fps = fps_m;
            st.bytes_per_s = bps;
            st.payload_known = payload_known;
            match rgb {
                Some(img) => {
                    st.frames_ok += 1;
                    let (iw, ih) = img.dimensions();
                    drop(st);
                    seq += 1;
                    *shared.frame.lock().unwrap() = Some(Frame { w: iw, h: ih, rgb: img.into_raw(), seq });
                }
                None => {
                    st.frames_bad += 1;
                    let n = st.frames_bad;
                    drop(st);
                    if n == 1 || n == 10 || n == 100 || n == 1000 {
                        if n != bad_notified {
                            bad_notified = n;
                            sink(&format!("KAMERA {}: {}. defekter MJPEG-Frame (Bitfehler auf der USB-Leitung?)", shared.label(), n));
                        }
                    }
                }
            }
        }
    }
}
