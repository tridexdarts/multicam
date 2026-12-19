#!/usr/bin/env python3
"""
usbdiag.py – Diagnosedaten für instabile USB-Kameraverbindungen (lange Verlängerungskabel,
Hub-Stromversorgung, EMI, Autosuspend). Nur Standardbibliothek, kein Root nötig; das
Kernel-Log braucht Leserechte (Gruppe adm oder systemd-journal), sonst entfällt nur dieser Teil.

Bausteine:
  * device_state(devpath)  – Momentaufnahme eines USB-Geräts aus sysfs: Gerätenummer, Geschwindigkeit,
                             Port-Zustand, Überstrom-Zähler, Autosuspend, Versorgung
  * StabilityMonitor       – erkennt Trennungen, Neu-Erkennungen (Gerätenummer wechselt), Speed-Fallback
                             (nur 12 Mbit/s statt 480), Überstrom – per sysfs-Abfrage jede Sekunde
  * KernelLogMonitor       – zählt und sammelt USB/UVC/xHCI-Meldungen des Kernels, seit Boot und live
  * environment_report()   – Kernel, USB-Controller, Modulparameter, Geräte-Details (Vergleich PC <-> Kunde)
  * EventLog               – Protokolldatei mit Zeitstempeln für Langzeitbeobachtung
"""
import collections
import glob
import os
import platform
import re
import shutil
import subprocess
import threading
import time
from typing import Callable, Dict, List, Optional

SYS = "/sys/bus/usb/devices"


def read_sys(path: str, default: str = "") -> str:
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return default


def ancestors(devpath: str) -> List[str]:
    """Hubs zwischen Root-Hub und Gerät: '3-2.1' -> ['3-2'], '3-2.1.4' -> ['3-2', '3-2.1']."""
    if "-" not in devpath:
        return []
    bus, rest = devpath.split("-", 1)
    parts = rest.split(".")
    out, cur = [], f"{bus}-{parts[0]}"
    for p in parts[1:]:
        out.append(cur)
        cur += "." + p
    return out


def port_dir(devpath: str) -> str:
    """sysfs-Verzeichnis des Hub-Ports, an dem das Gerät hängt (auch am Root-Hub)."""
    bus = devpath.split("-")[0]
    anc = ancestors(devpath)
    if not anc:
        portnum = devpath.split("-")[1]
        return f"{SYS}/usb{bus}/{bus}-0:1.0/usb{bus}-port{portnum}"
    parent = anc[-1]
    portnum = devpath.rsplit(".", 1)[1]
    return f"{SYS}/{parent}/{parent}:1.0/{parent}-port{portnum}"


def device_state(devpath: str) -> dict:
    d = f"{SYS}/{devpath}"
    pd = port_dir(devpath)
    st = {
        "devpath": devpath,
        "present": os.path.isdir(d),
        "port_state": read_sys(pd + "/state", "?"),
        "over_current": int(read_sys(pd + "/over_current_count", "0") or 0),
        "connect_type": read_sys(pd + "/connect_type", "?"),
        "port_dir": pd,
    }
    if not st["present"]:
        return st
    attrs = int(read_sys(d + "/bmAttributes", "0") or "0", 16)
    st.update(
        devnum=int(read_sys(d + "/devnum", "0") or 0),
        speed=int(float(read_sys(d + "/speed", "0") or 0)),
        product=read_sys(d + "/product", "?"),
        manufacturer=read_sys(d + "/manufacturer", ""),
        vid=read_sys(d + "/idVendor"), pid=read_sys(d + "/idProduct"),
        serial=read_sys(d + "/serial"), bcd=read_sys(d + "/bcdDevice"),
        self_powered=bool(attrs & 0x40),
        max_power_ma=int(re.sub(r"\D", "", read_sys(d + "/bMaxPower", "0")) or 0),
        power_control=read_sys(d + "/power/control", "?"),
        runtime=read_sys(d + "/power/runtime_status", "?"),
        autosuspend_ms=read_sys(d + "/power/autosuspend_delay_ms", "?"),
        is_hub=read_sys(d + "/bDeviceClass") == "09",
    )
    return st


def fmt_dur(sec: float) -> str:
    sec = int(sec)
    if sec < 90:
        return f"{sec} s"
    if sec < 5400:
        return f"{sec // 60} min {sec % 60} s"
    return f"{sec // 3600} h {sec % 3600 // 60} min"


# ----------------------------------------------------------------------------
class EventLog:
    """Zeilen mit Zeitstempel in eine Datei (und optional auf stdout) schreiben."""

    def __init__(self, path: Optional[str] = None, echo: bool = False):
        self.path, self.echo = path, echo
        self.lock = threading.Lock()

    def write(self, line: str):
        s = f"{time.strftime('%Y-%m-%d %H:%M:%S')} {line}"
        with self.lock:
            if self.echo:
                print(s, flush=True)
            if self.path:
                try:
                    with open(self.path, "a") as f:
                        f.write(s + "\n")
                except OSError as e:
                    print(f"Protokoll nicht schreibbar: {e}", flush=True)
                    self.path = None


# ----------------------------------------------------------------------------
class StabilityMonitor(threading.Thread):
    """Überwacht USB-Geräte per sysfs: Trennung, Neu-Erkennung, Speed-Fallback, Überstrom, Port-Zustand."""

    def __init__(self, devpaths: List[str], on_event: Optional[Callable[[str], None]] = None, interval: float = 1.0):
        super().__init__(daemon=True, name="usb-stability")
        self.devpaths = list(dict.fromkeys(devpaths))
        self.on_event = on_event
        self.interval = interval
        self.lock = threading.Lock()
        self.states: Dict[str, dict] = {d: device_state(d) for d in self.devpaths}
        self.counts = collections.Counter()
        self.events = collections.deque(maxlen=300)   # (t, kind, devpath, text)
        self.started = time.time()
        self.last_change: Optional[float] = None
        self.stop_evt = threading.Event()
        for d, st in self.states.items():
            if st["present"] and st.get("speed", 480) < 480:
                self.counts["speed:" + d] += 1
                self._event("WARNUNG", d, f"läuft nur mit {st['speed']} Mbit/s (kein High-Speed) – Leitung/Stecker prüfen")

    def _event(self, kind: str, dev: str, text: str):
        with self.lock:
            self.events.append((time.time(), kind, dev, text))
            self.last_change = time.time()
        if self.on_event:
            self.on_event(f"USB {kind} {dev}: {text}")

    def run(self):
        while not self.stop_evt.wait(self.interval):
            for d in self.devpaths:
                old, new = self.states[d], device_state(d)
                if old["present"] and not new["present"]:
                    self.counts["disconnect:" + d] += 1
                    self._event("TRENNUNG", d, f"{old.get('product', '?')} (Gerät Nr. {old.get('devnum')}) ist weg, "
                                               f"Port-Zustand {new['port_state']}")
                elif not old["present"] and new["present"]:
                    self.counts["reconnect:" + d] += 1
                    self._event("NEU ERKANNT", d, f"{new['product']} als Gerät Nr. {new['devnum']}, {new['speed']} Mbit/s")
                    if new["speed"] < 480:
                        self.counts["speed:" + d] += 1
                        self._event("SPEED-FALLBACK", d, f"nur {new['speed']} Mbit/s – High-Speed-Handshake gescheitert")
                elif old["present"] and new["present"]:
                    if old["devnum"] != new["devnum"]:
                        self.counts["disconnect:" + d] += 1
                        self.counts["reconnect:" + d] += 1
                        self._event("NEU ERKANNT", d, f"neu aufgezählt (Gerät Nr. {old['devnum']} -> {new['devnum']}), "
                                                      f"{new['speed']} Mbit/s")
                    if old["speed"] != new["speed"]:
                        if new["speed"] < 480:
                            self.counts["speed:" + d] += 1
                        self._event("SPEED", d, f"{old['speed']} -> {new['speed']} Mbit/s")
                if new["over_current"] != old["over_current"]:
                    self.counts["overcurrent:" + d] += 1
                    self._event("ÜBERSTROM", d, f"Überstrom-Zähler des Ports {old['over_current']} -> {new['over_current']}")
                if new["port_state"] != old["port_state"] and new["port_state"] not in ("configured", "suspended"):
                    self._event("PORT", d, f"Port-Zustand {old['port_state']} -> {new['port_state']}")
                self.states[d] = new

    def stop(self):
        self.stop_evt.set()

    def count(self, kind: str, devs: List[str]) -> int:
        return sum(self.counts[f"{kind}:{d}"] for d in devs)

    def simultaneous_losses(self, cams: List[str], window: float = 2.0) -> int:
        """Anzahl Ereignis-Cluster, in denen >= 2 Kameras innerhalb von `window` Sekunden getrennt wurden."""
        with self.lock:
            ts = sorted((t, d) for t, k, d, _ in self.events if k == "TRENNUNG" and d in cams)
        clusters, i = 0, 0
        while i < len(ts):
            j = i
            devs = {ts[i][1]}
            while j + 1 < len(ts) and ts[j + 1][0] - ts[i][0] <= window:
                j += 1
                devs.add(ts[j][1])
            if len(devs) >= 2:
                clusters += 1
            i = j + 1
        return clusters

    def verdict(self, hubs: List[str], cams: List[str]) -> List[str]:
        lines = []
        hub_dc = self.count("disconnect", hubs)
        sim = self.simultaneous_losses(cams)
        singles = [f"{c} {self.counts['disconnect:' + c]}x" for c in cams if self.counts["disconnect:" + c]]
        slow = [c for c in cams + hubs if self.states[c].get("present") and self.states[c].get("speed", 480) < 480]
        oc = sum(v for k, v in self.counts.items() if k.startswith("overcurrent:"))
        if hub_dc:
            lines.append(f"Der Hub selbst wurde {hub_dc}x getrennt/neu erkannt -> Fehler liegt VOR dem Hub: "
                         "Verlängerungskabel, PC-Port oder Hub-Netzteil – nicht die Kameras.")
        if sim and not hub_dc:
            lines.append(f"{sim}x fielen mehrere Kameras innerhalb von 2 s gemeinsam aus -> gemeinsame Ursache: "
                         "Hub-Versorgung oder Upstream-Strecke des Hubs.")
        if singles and not sim and not hub_dc:
            lines.append("Nur einzelne Kameras fallen aus (" + ", ".join(singles) + ") -> Kamerakabel/-stecker, "
                         "Hub-Port oder die Kamera selbst.")
        if slow:
            lines.append("Nur Full-Speed erkannt: " + ", ".join(slow) + " -> High-Speed-Handshake scheitert, "
                         "typisch für zu lange oder schlechte Leitung.")
        if oc:
            lines.append(f"{oc} Überstrom-Ereignis(se) -> Versorgung/Kurzschluss am Hub prüfen.")
        if not lines:
            lines.append(f"Keine Trennung seit Start der Überwachung ({fmt_dur(time.time() - self.started)}).")
        return lines


# ----------------------------------------------------------------------------
LINE_FILTER = re.compile(r"(\busb \d|\busb usb\d|\bhub \d|uvcvideo|xhci_hcd|usb\d+-port|\d-\d[\d.]*-port)")
PATTERNS = [
    ("trennung", re.compile(r"usb (\S+): USB disconnect")),
    ("neu", re.compile(r"usb (\S+): new (\w+)-speed USB device number (\d+)")),
    ("reset", re.compile(r"usb (\S+): reset (\w+)-speed USB device")),
    ("enum_fehler", re.compile(r"device descriptor read/\d+, error|device not accepting address|"
                               r"unable to enumerate USB device|Cannot enable\. Maybe the USB cable is bad|"
                               r"hub_ext_port_status failed|Device not responding to setup address|"
                               r"cannot (?:reset|disable)|connect-debounce failed|"
                               r"port \d+ not reset yet|string descriptor \d+ read error")),
    ("emi", re.compile(r"disabled by hub \(EMI\?\)")),
    ("ueberstrom", re.compile(r"over-current", re.I)),
    ("uvc_fehler", re.compile(r"uvcvideo.*(?:Failed|failed|Non-zero status|No streaming interface|invalid|error)", re.I)),
    ("bandbreite", re.compile(r"Not enough bandwidth")),
    ("xhci", re.compile(r"xhci_hcd.*(?:WARN|ERROR|error|timeout|Timeout|halted|not responding|died|Abort)")),
]
ERRNO_HINT = {
    -71: "EPROTO: Protokoll-/Bitfehler auf der Leitung (Signalqualität, Kabel, EMI)",
    -110: "ETIMEDOUT: Gerät antwortet nicht (Strom bricht ein, Kabel, Hub)",
    -75: "EOVERFLOW/Babble: Paketfehler (Signalqualität)",
    -121: "EREMOTEIO: unvollständige Antwort (Signalqualität)",
    -32: "EPIPE: Endpoint-Stall (Firmware/Protokoll)",
    -19: "ENODEV: Gerät ist mitten im Betrieb verschwunden",
    -62: "ETIME: Timeout",
    -104: "ECONNRESET: Übertragung abgebrochen",
    -108: "ESHUTDOWN: Port/Controller wurde abgeschaltet",
    -22: "EINVAL: ungültiger Parameter",
    -28: "ENOSPC: USB-Bandbreite erschöpft",
}


class KernelLogMonitor(threading.Thread):
    """Zählt USB-/UVC-/xHCI-Meldungen des Kernels: Historie seit Boot plus Live-Verfolgung."""

    def __init__(self, on_event: Optional[Callable[[str], None]] = None):
        super().__init__(daemon=True, name="kernel-log")
        self.on_event = on_event
        self.source: Optional[str] = None
        self.counts_boot = collections.Counter()
        self.counts_live = collections.Counter()
        self.errnos_boot = collections.Counter()
        self.errnos_live = collections.Counter()
        self.recent_boot = collections.deque(maxlen=60)   # (ts, cats, dev, msg)
        self.events = collections.deque(maxlen=300)
        self.lock = threading.Lock()
        self.proc = None
        self.stop_evt = threading.Event()

    @staticmethod
    def _split(line: str):
        m = re.search(r"kernel: (?:\[\s*[\d.]+\] )?(.*)$", line)
        msg = m.group(1) if m else line.strip()
        if re.match(r"\d{4}-\d\d-\d\dT", line):
            ts = line[11:19]
        else:
            ts = " ".join(line.split()[:3])[-8:]
        return ts, msg

    def _ingest(self, line: str, live: bool):
        ts, msg = self._split(line)
        if not LINE_FILTER.search(msg):
            return
        cats, dev = [], None
        for cat, rx in PATTERNS:
            mm = rx.search(msg)
            if not mm:
                continue
            cats.append(cat)
            if cat in ("trennung", "neu", "reset"):
                dev = mm.group(1)
            if cat == "neu" and mm.group(2) != "high":
                cats.append("speed_fallback")
        if not cats:
            return
        e = re.search(r"error (-\d+)|\((-\d+)\)", msg)
        err = int(e.group(1) or e.group(2)) if e else None
        counts = self.counts_live if live else self.counts_boot
        errnos = self.errnos_live if live else self.errnos_boot
        with self.lock:
            for c in cats:
                counts[c] += 1
                if dev:
                    counts[(c, dev)] += 1
            if err is not None:
                errnos[err] += 1
            (self.events if live else self.recent_boot).append((ts, cats, dev, msg[:160]))
        if live and self.on_event:
            self.on_event(f"KERNEL [{'/'.join(cats)}] {msg[:200]}")

    def load_history(self):
        if shutil.which("journalctl"):
            try:
                r = subprocess.run(["journalctl", "-k", "-b", "-q", "--no-pager", "-o", "short-iso"],
                                   capture_output=True, text=True, timeout=30)
                if r.returncode == 0 and r.stdout.strip():
                    self.source = "journalctl"
                    for line in r.stdout.splitlines():
                        self._ingest(line, live=False)
                    return
            except (OSError, subprocess.SubprocessError):
                pass
        for path in ("/var/log/kern.log", "/var/log/messages", "/var/log/syslog"):
            if os.access(path, os.R_OK):
                self.source = path
                try:
                    with open(path, errors="replace") as f:
                        for line in f:
                            self._ingest(line, live=False)
                except OSError:
                    pass
                return
        self.source = None

    def run(self):
        if self.source == "journalctl":
            try:
                self.proc = subprocess.Popen(["journalctl", "-k", "-f", "-n", "0", "-q", "-o", "short-iso"],
                                             stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
                for line in self.proc.stdout:
                    if self.stop_evt.is_set():
                        break
                    self._ingest(line, live=True)
            except OSError:
                pass
        elif self.source:
            try:
                with open(self.source, errors="replace") as f:
                    f.seek(0, os.SEEK_END)
                    while not self.stop_evt.is_set():
                        line = f.readline()
                        if line:
                            self._ingest(line, live=True)
                        else:
                            time.sleep(0.5)
            except OSError:
                pass

    def stop(self):
        self.stop_evt.set()
        if self.proc:
            try:
                self.proc.terminate()
            except OSError:
                pass

    def dev_count(self, cat: str, devs: List[str], live: bool) -> int:
        c = self.counts_live if live else self.counts_boot
        return sum(c[(cat, d)] for d in devs)

    def errno_summary(self, live: bool) -> str:
        errs = self.errnos_live if live else self.errnos_boot
        if not errs:
            return "keine"
        return ", ".join(f"{e} ({ERRNO_HINT.get(e, '?').split(':')[0]}) {n}x" for e, n in errs.most_common(5))


# ----------------------------------------------------------------------------
def by_path_links(node: str) -> List[str]:
    """Stabile Gerätenamen (/dev/v4l/by-path, /dev/v4l/by-id) für einen /dev/videoX-Knoten."""
    real = os.path.realpath(node)
    out = []
    for link in glob.glob("/dev/v4l/by-path/*") + glob.glob("/dev/v4l/by-id/*"):
        if os.path.realpath(link) == real:
            out.append(link)
    return out


def environment_report(devpaths: List[str]) -> List[str]:
    lines = []
    osr = {}
    for ln in read_sys("/etc/os-release").splitlines():
        if "=" in ln:
            k, v = ln.split("=", 1)
            osr[k] = v.strip('"')
    lines.append(f"System: {osr.get('PRETTY_NAME', '?')}, Kernel {platform.release()}, {platform.machine()}, "
                 f"Rechner {platform.node()}")
    for b in sorted({d.split('-')[0] for d in devpaths}):
        pci = os.path.realpath(f"{SYS}/usb{b}/..")
        ven, dev = read_sys(pci + "/vendor"), read_sys(pci + "/device")
        name = ""
        if shutil.which("lspci"):
            try:
                r = subprocess.run(["lspci", "-nn", "-s", os.path.basename(pci)], capture_output=True, text=True, timeout=5)
                name = r.stdout.strip().split(": ", 1)[-1]
            except (OSError, subprocess.SubprocessError):
                pass
        lines.append(f"USB-Bus {b}: Controller {name or os.path.basename(pci)} [{ven}:{dev}], "
                     f"Root-Hub {read_sys(f'{SYS}/usb{b}/speed', '?')} Mbit/s")
    lines.append(f"Modulparameter: usbcore.autosuspend={read_sys('/sys/module/usbcore/parameters/autosuspend', '?')} s, "
                 f"uvcvideo quirks={read_sys('/sys/module/uvcvideo/parameters/quirks', '?')} "
                 f"timeout={read_sys('/sys/module/uvcvideo/parameters/timeout', '?')} ms "
                 f"nodrop={read_sys('/sys/module/uvcvideo/parameters/nodrop', '?')}")
    for d in devpaths:
        st = device_state(d)
        if st["present"]:
            lines.append(
                f"{d}: {st['manufacturer'] + ' ' if st['manufacturer'] else ''}{st['product']} [{st['vid']}:{st['pid']}] "
                f"FW {st['bcd']} S/N {st['serial'] or '-'} | {st['speed']} Mbit/s, Gerät Nr. {st['devnum']}, "
                f"{'selbstversorgt' if st['self_powered'] else 'busversorgt'}, max. {st['max_power_ma']} mA | "
                f"Port {st['port_state']} ({st['connect_type']}), Überstrom {st['over_current']}, "
                f"Autosuspend {st['power_control']}/{st['autosuspend_ms']} ms, derzeit {st['runtime']}")
        else:
            lines.append(f"{d}: NICHT VORHANDEN (Port {st['port_state']})")
    return lines


CHECKLIST = [
    "Hub-Netzteil angeschlossen? Ohne Netzteil ziehen 3 Kameras bis 1,5 A über die Verlängerung; der Spannungsabfall "
    "lässt Kameras abstürzen (Symptom: Trennung/Neu-Erkennung, Fehler -110/-71, oft alle Kameras zugleich).",
    "Leitungslänge bis zum Hub: Verlängerung + Hub-eigenes Kabel + interne PC-Verkabelung (Frontanschlüsse!) zusammen "
    "unter 5 m halten, besser < 3 m. Ab 3 m aktive Verlängerung (Repeater) oder Hub mit langem Netzteil-Standort.",
    "Kabelqualität: 'USB 2.0 High-Speed' zertifiziert, geschirmt, dicke Adern (AWG 24/28), keine Flachband- oder "
    "Ladekabel. Jeder zusätzliche Stecker/Kupplung ist ein Reflexionspunkt.",
    "PC-Port: hinteren Mainboard-Port statt Frontanschluss/Dockingstation; anderer USB-Controller (lsusb -t) testen.",
    "Autosuspend abschalten (echo on > /sys/bus/usb/devices/<pfad>/power/control, dauerhaft per udev-Regel), "
    "wenn Trennungen nach Leerlaufphasen auftreten.",
    "EMI: Kabel nicht parallel zu Motor-/Netzleitungen, Frequenzumrichtern, Schaltnetzteilen; Ferrit auf die Verlängerung.",
    "Kameras ohne Seriennummer wechseln ihre /dev/videoN-Nummer bei jeder Neu-Erkennung: Software auf "
    "/dev/v4l/by-path/… umstellen, sonst sieht es nach 'Kamera nicht erkannt' aus.",
    "Unterschiede PC <-> Kunde im Report vergleichen: Controller (Vendor:Device), Kernel, Firmware der Kameras (FW), "
    "Hub-Modell, Versorgung (selbst-/busversorgt).",
]
