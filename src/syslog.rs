//! System-/Kernel-Log-Auswertung: Linux journalctl (seit Boot + live), Windows Kernel-PnP-Ereignisprotokoll
//! (PowerShell, gepollt), macOS `log show`/`log stream`. Zählt USB-Trennungen, Enumerationsfehler, Resets,
//! Überstrom, Fehlercodes.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
#[cfg(target_os = "windows")]
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;

use crate::diag::Sink;

#[derive(Clone, Debug)]
pub struct LogEvent {
    pub ts: String,
    pub cats: Vec<String>,
    pub dev: Option<String>,
    pub msg: String,
}

#[derive(Default)]
struct Inner {
    source: Option<String>,
    counts_boot: HashMap<String, u64>,
    counts_live: HashMap<String, u64>,
    dev_boot: HashMap<(String, String), u64>,
    dev_live: HashMap<(String, String), u64>,
    errnos_boot: HashMap<i32, u64>,
    errnos_live: HashMap<i32, u64>,
    recent_boot: VecDeque<LogEvent>,
    events: VecDeque<LogEvent>,
    history_done: bool,
    note: String,
}

pub struct SysLog {
    inner: Mutex<Inner>,
    watched: Vec<String>, // USB-Positionen (Hubs + Kameras); Speed-Fallback wird nur für diese gezählt
    sink: Sink,
    stop: AtomicBool,
    child: Mutex<Option<std::process::Child>>,
}

pub fn errno_hint(err: i32) -> &'static str {
    match err {
        71 => "EPROTO: Protokoll-/Bitfehler auf der Leitung (Signalqualität, Kabel, EMI)",
        110 => "ETIMEDOUT: Gerät antwortet nicht (Strom bricht ein, Kabel, Hub)",
        75 => "EOVERFLOW/Babble: Paketfehler (Signalqualität)",
        121 => "EREMOTEIO: unvollständige Antwort (Signalqualität)",
        32 => "EPIPE: Endpoint-Stall (Firmware/Protokoll)",
        19 => "ENODEV: Gerät ist mitten im Betrieb verschwunden",
        62 => "ETIME: Timeout",
        104 => "ECONNRESET: Übertragung abgebrochen",
        108 => "ESHUTDOWN: Port/Controller wurde abgeschaltet",
        28 => "ENOSPC: USB-Bandbreite erschöpft",
        16 => "EBUSY: Kamera von anderem Programm belegt",
        13 => "EACCES: keine Rechte",
        5 => "EIO: E/A-Fehler (Kabel/Hub?)",
        22 => "EINVAL: ungültiger Parameter",
        _ => "unbekannter Fehlercode",
    }
}

impl SysLog {
    pub fn start(sink: Sink, watched: Vec<String>) -> Arc<Self> {
        let s = Arc::new(SysLog { inner: Mutex::new(Inner::default()), watched, sink, stop: AtomicBool::new(false), child: Mutex::new(None) });
        let s2 = s.clone();
        std::thread::Builder::new().name("system-log".into()).spawn(move || {
            s2.load_history();
            s2.inner.lock().unwrap().history_done = true;
            s2.live();
        }).ok();
        s
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
        }
    }

    fn record(&self, ts: &str, cats: Vec<String>, dev: Option<String>, msg: &str, err: Option<i32>, live: bool) {
        let ev = LogEvent { ts: ts.to_string(), cats: cats.clone(), dev: dev.clone(), msg: msg.chars().take(200).collect() };
        {
            let mut guard = self.inner.lock().unwrap();
            let i: &mut Inner = &mut guard;
            let (counts, devc, errs, q) = if live {
                (&mut i.counts_live, &mut i.dev_live, &mut i.errnos_live, &mut i.events)
            } else {
                (&mut i.counts_boot, &mut i.dev_boot, &mut i.errnos_boot, &mut i.recent_boot)
            };
            for c in &cats {
                *counts.entry(c.clone()).or_insert(0) += 1;
                if let Some(d) = &dev {
                    *devc.entry((c.clone(), d.clone())).or_insert(0) += 1;
                }
            }
            if let Some(e) = err {
                *errs.entry(e).or_insert(0) += 1;
            }
            q.push_back(ev);
            let cap = if live { 300 } else { 60 };
            while q.len() > cap {
                q.pop_front();
            }
        }
        if live {
            (self.sink)(&format!("SYSTEMLOG [{}] {}", cats.join("/"), msg.chars().take(200).collect::<String>()));
        }
    }

    // ---- Abfragen --------------------------------------------------------------------------
    pub fn source(&self) -> String {
        let i = self.inner.lock().unwrap();
        match &i.source {
            Some(s) if i.history_done => s.clone(),
            Some(s) => format!("{} (Historie wird geladen …)", s),
            None if !i.history_done => "wird geprüft …".into(),
            None => format!("nicht verfügbar{}", if i.note.is_empty() { String::new() } else { format!(" ({})", i.note) }),
        }
    }
    pub fn count(&self, cat: &str, live: bool) -> u64 {
        let i = self.inner.lock().unwrap();
        *(if live { &i.counts_live } else { &i.counts_boot }).get(cat).unwrap_or(&0)
    }
    pub fn dev_count(&self, cat: &str, devs: &[String], live: bool) -> u64 {
        let i = self.inner.lock().unwrap();
        let m = if live { &i.dev_live } else { &i.dev_boot };
        devs.iter().map(|d| *m.get(&(cat.to_string(), d.clone())).unwrap_or(&0)).sum()
    }
    pub fn errno_summary(&self, live: bool) -> String {
        let i = self.inner.lock().unwrap();
        let m = if live { &i.errnos_live } else { &i.errnos_boot };
        if m.is_empty() {
            return "keine".into();
        }
        let mut v: Vec<(&i32, &u64)> = m.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        v.iter().take(5).map(|(e, n)| format!("-{} ({}) {}x", e, errno_hint(**e).split(':').next().unwrap_or(""), n)).collect::<Vec<_>>().join(", ")
    }
    pub fn events(&self) -> Vec<LogEvent> {
        self.inner.lock().unwrap().events.iter().cloned().collect()
    }
    pub fn recent_boot(&self) -> Vec<LogEvent> {
        self.inner.lock().unwrap().recent_boot.iter().cloned().collect()
    }
    pub fn any_live_problem(&self) -> bool {
        let i = self.inner.lock().unwrap();
        ["trennung", "enum_fehler", "reset", "emi", "ueberstrom", "xhci"].iter().any(|c| i.counts_live.get(*c).copied().unwrap_or(0) > 0)
    }

    // ---- Plattformen -----------------------------------------------------------------------
    #[cfg(target_os = "linux")]
    fn load_history(&self) {
        let out = Command::new("journalctl").args(["-k", "-b", "-q", "--no-pager", "-o", "short-iso"]).output();
        if let Ok(o) = out {
            if o.status.success() && !o.stdout.is_empty() {
                self.inner.lock().unwrap().source = Some("journalctl (seit Boot + live)".into());
                for line in String::from_utf8_lossy(&o.stdout).lines() {
                    self.ingest_linux(line, false);
                }
                return;
            }
        }
        for path in ["/var/log/kern.log", "/var/log/messages", "/var/log/syslog"] {
            if let Ok(f) = std::fs::File::open(path) {
                self.inner.lock().unwrap().source = Some(format!("{} (Datei)", path));
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    self.ingest_linux(&line, false);
                }
                return;
            }
        }
        let mut i = self.inner.lock().unwrap();
        i.source = None;
        i.note = "keine Leserechte auf Kernel-Log: Benutzer zur Gruppe adm/systemd-journal hinzufügen oder mit sudo starten".into();
    }

    #[cfg(target_os = "linux")]
    fn live(&self) {
        let src = self.inner.lock().unwrap().source.clone();
        match src.as_deref() {
            Some(s) if s.starts_with("journalctl") => {
                let child = Command::new("journalctl").args(["-k", "-f", "-n", "0", "-q", "-o", "short-iso"])
                    .stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
                if let Ok(mut c) = child {
                    let stdout = c.stdout.take();
                    *self.child.lock().unwrap() = Some(c);
                    if let Some(so) = stdout {
                        for line in BufReader::new(so).lines().map_while(Result::ok) {
                            if self.stop.load(Ordering::Relaxed) {
                                break;
                            }
                            self.ingest_linux(&line, true);
                        }
                    }
                }
            }
            Some(s) => {
                let path = s.split(' ').next().unwrap_or("").to_string();
                if let Ok(mut f) = std::fs::File::open(&path) {
                    use std::io::{Seek, SeekFrom};
                    let _ = f.seek(SeekFrom::End(0));
                    let mut r = BufReader::new(f);
                    let mut line = String::new();
                    while !self.stop.load(Ordering::Relaxed) {
                        line.clear();
                        match r.read_line(&mut line) {
                            Ok(0) => std::thread::sleep(Duration::from_millis(500)),
                            Ok(_) => self.ingest_linux(&line, true),
                            Err(_) => break,
                        }
                    }
                }
            }
            None => {}
        }
    }

    #[cfg(target_os = "linux")]
    fn ingest_linux(&self, line: &str, live: bool) {
        thread_local! {
            static RX: (Regex, Vec<(&'static str, Regex)>, Regex, Regex) = (
                Regex::new(r"(\busb \d|\busb usb\d|\bhub \d|uvcvideo|xhci_hcd|usb\d+-port|\d-\d[\d.]*-port)").unwrap(),
                vec![
                    ("trennung", Regex::new(r"usb (\S+): USB disconnect").unwrap()),
                    ("neu", Regex::new(r"usb (\S+): new (\w+)-speed USB device number (\d+)").unwrap()),
                    ("reset", Regex::new(r"usb (\S+): reset (\w+)-speed USB device").unwrap()),
                    ("enum_fehler", Regex::new(r"device descriptor read/\d+, error|device not accepting address|unable to enumerate USB device|Cannot enable\. Maybe the USB cable is bad|hub_ext_port_status failed|Device not responding to setup address|cannot (?:reset|disable)|connect-debounce failed|port \d+ not reset yet|string descriptor \d+ read error").unwrap()),
                    ("emi", Regex::new(r"disabled by hub \(EMI\?\)").unwrap()),
                    ("ueberstrom", Regex::new(r"(?i)over-current").unwrap()),
                    ("uvc_fehler", Regex::new(r"(?i)uvcvideo.*(?:Failed|Non-zero status|No streaming interface|invalid|error)").unwrap()),
                    ("bandbreite", Regex::new(r"Not enough bandwidth").unwrap()),
                    ("xhci", Regex::new(r"xhci_hcd.*(?:WARN|ERROR|error|timeout|Timeout|halted|not responding|died|Abort)").unwrap()),
                ],
                Regex::new(r"kernel: (?:\[\s*[\d.]+\] )?(.*)$").unwrap(),
                Regex::new(r"error (-\d+)|\((-\d+)\)").unwrap(),
            );
        }
        RX.with(|(filter, pats, split, errx)| {
            let msg = split.captures(line).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()).unwrap_or_else(|| line.trim().to_string());
            if !filter.is_match(&msg) {
                return;
            }
            let ts = if line.len() > 19 && line.as_bytes()[10] == b'T' { line[11..19].to_string() } else { line.split_whitespace().take(3).collect::<Vec<_>>().join(" ") };
            let mut cats = Vec::new();
            let mut dev = None;
            for (cat, rx) in pats {
                if let Some(c) = rx.captures(&msg) {
                    cats.push(cat.to_string());
                    if ["trennung", "neu", "reset"].contains(cat) {
                        dev = c.get(1).map(|m| m.as_str().to_string());
                    }
                    if *cat == "neu" && c.get(2).map(|m| m.as_str()) != Some("high") {
                        let d = c.get(1).map(|m| m.as_str()).unwrap_or("");
                        if self.watched.is_empty() || self.watched.iter().any(|w| w == d) {
                            cats.push("speed_fallback".into());
                        }
                    }
                }
            }
            if cats.is_empty() {
                return;
            }
            let err = errx.captures(&msg).and_then(|c| c.get(1).or(c.get(2))).and_then(|m| m.as_str().parse::<i32>().ok()).map(|e| e.abs());
            self.record(&ts, cats, dev, &msg, err, live);
        });
    }

    #[cfg(target_os = "windows")]
    fn load_history(&self) {
        let script = r#"$ErrorActionPreference='SilentlyContinue'
$boot=(Get-CimInstance Win32_OperatingSystem).LastBootUpTime
Get-WinEvent -FilterHashtable @{LogName='Microsoft-Windows-Kernel-PnP/Configuration'; StartTime=$boot} -MaxEvents 2000 | Sort-Object TimeCreated | ForEach-Object { "$($_.TimeCreated.ToString('yyyy-MM-dd HH:mm:ss'))|$($_.Id)|$($_.Message -replace '\r?\n',' ')" }"#;
        match powershell(script, Duration::from_secs(90)) {
            Some(out) => {
                self.inner.lock().unwrap().source = Some("Windows-Ereignisprotokoll Kernel-PnP (seit Boot, alle 10 s)".into());
                for line in out.lines() {
                    self.ingest_windows(line, false);
                }
            }
            None => {
                let mut i = self.inner.lock().unwrap();
                i.source = None;
                i.note = "PowerShell/Get-WinEvent nicht verfügbar".into();
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn live(&self) {
        if self.inner.lock().unwrap().source.is_none() {
            return;
        }
        let mut last = chrono::Local::now();
        while !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(10));
            let since = last.format("%Y-%m-%d %H:%M:%S").to_string();
            last = chrono::Local::now();
            let script = format!(r#"$ErrorActionPreference='SilentlyContinue'
Get-WinEvent -FilterHashtable @{{LogName='Microsoft-Windows-Kernel-PnP/Configuration'; StartTime=[datetime]'{since}'}} -MaxEvents 200 | Sort-Object TimeCreated | ForEach-Object {{ "$($_.TimeCreated.ToString('yyyy-MM-dd HH:mm:ss'))|$($_.Id)|$($_.Message -replace '\r?\n',' ')" }}"#);
            if let Some(out) = powershell(&script, Duration::from_secs(60)) {
                for line in out.lines() {
                    self.ingest_windows(line, true);
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn ingest_windows(&self, line: &str, live: bool) {
        let mut parts = line.splitn(3, '|');
        let (ts, id, msg) = match (parts.next(), parts.next(), parts.next()) {
            (Some(t), Some(i), Some(m)) => (t.trim(), i.trim(), m.trim()),
            _ => return,
        };
        if !msg.contains("USB\\") && !msg.contains("USB#") {
            return;
        }
        let cat = match id {
            "410" => "neu",
            "420" => "trennung",
            "411" | "412" | "430" | "441" | "442" => "enum_fehler",
            _ => return,
        };
        let rx = Regex::new(r"(?i)USB\\VID_([0-9A-F]{4})&PID_([0-9A-F]{4})[^ ]*").unwrap();
        let dev = rx.find(msg).map(|m| m.as_str().to_string());
        let ts_short = if ts.len() >= 19 { ts[11..19].to_string() } else { ts.to_string() };
        self.record(&ts_short, vec![cat.to_string()], dev, msg, None, live);
    }

    #[cfg(target_os = "macos")]
    fn load_history(&self) {
        let pred = "(process == \"kernel\") AND (eventMessage CONTAINS[c] \"usb\")";
        let out = Command::new("log").args(["show", "--last", "1h", "--style", "compact", "--predicate", pred]).output();
        match out {
            Ok(o) if o.status.success() => {
                self.inner.lock().unwrap().source = Some("macOS log (letzte Stunde + live, Kernel/USB)".into());
                for line in String::from_utf8_lossy(&o.stdout).lines() {
                    self.ingest_mac(line, false);
                }
            }
            _ => {
                let mut i = self.inner.lock().unwrap();
                i.source = None;
                i.note = "'log show' fehlgeschlagen".into();
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn live(&self) {
        if self.inner.lock().unwrap().source.is_none() {
            return;
        }
        let pred = "(process == \"kernel\") AND (eventMessage CONTAINS[c] \"usb\")";
        let child = Command::new("log").args(["stream", "--style", "compact", "--predicate", pred])
            .stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
        if let Ok(mut c) = child {
            let stdout = c.stdout.take();
            *self.child.lock().unwrap() = Some(c);
            if let Some(so) = stdout {
                for line in BufReader::new(so).lines().map_while(Result::ok) {
                    if self.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    self.ingest_mac(&line, true);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn ingest_mac(&self, line: &str, live: bool) {
        if line.len() < 20 || !line.as_bytes()[4] == b'-' {
            return;
        }
        let ts = line[11..19].to_string();
        let msg = line.splitn(2, "kernel").nth(1).unwrap_or(line).trim_start_matches(|c: char| c == ':' || c == '[' || c == ']' || c.is_ascii_digit() || c == ' ').to_string();
        let lower = msg.to_lowercase();
        let mut cats = Vec::new();
        if lower.contains("disconnect") || lower.contains("terminat") || lower.contains("removed") || lower.contains("detach") {
            cats.push("trennung".to_string());
        }
        if lower.contains("enumerat") || lower.contains("attached") || lower.contains("new device") {
            cats.push("neu".to_string());
        }
        if lower.contains("fail") || lower.contains("error") || lower.contains("timeout") || lower.contains("not responding") || lower.contains("reset") {
            cats.push("enum_fehler".to_string());
        }
        if lower.contains("too much power") || lower.contains("overcurrent") || lower.contains("over-current") {
            cats.push("ueberstrom".to_string());
        }
        if cats.is_empty() {
            return;
        }
        self.record(&ts, cats, None, &msg, None, live);
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    fn load_history(&self) {
        let mut i = self.inner.lock().unwrap();
        i.source = None;
        i.note = "Plattform nicht unterstützt".into();
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    fn live(&self) {}
}

/// PowerShell-Skript über stdin ausführen (keine Quoting-Probleme), stdout als Text.
#[cfg(target_os = "windows")]
pub fn powershell(script: &str, timeout: Duration) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let exe = if which("pwsh") { "pwsh" } else { "powershell" };
    let mut child = Command::new(exe)
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", "-"])
        .creation_flags(0x0800_0000)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    {
        let mut stdin = child.stdin.take()?;
        let _ = stdin.write_all(script.as_bytes());
        let _ = stdin.write_all(b"\n");
    }
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => return None,
        }
    }
    let out = child.wait_with_output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(target_os = "windows")]
fn which(name: &str) -> bool {
    Command::new("where.exe").arg(name).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub fn powershell(_script: &str, _timeout: Duration) -> Option<String> {
    None
}
