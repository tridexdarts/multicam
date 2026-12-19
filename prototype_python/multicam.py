#!/usr/bin/env python3
"""
multicam.py – Testanwendung: zeigt alle angeschlossenen USB-Kameras gleichzeitig
und blendet darunter die genutzte USB-Bus-Bandbreite sowie die Stromdaten der
beteiligten USB-Hubs ein.

Start:
    python3 multicam.py                 # alle USB-Kameras außer der Ausschlussliste
    python3 multicam.py --width 1280 --height 720
    python3 multicam.py --devices /dev/video4 /dev/video6 /dev/video8
    python3 multicam.py --include-all   # auch die interne Laptop-Kamera zeigen
    sudo -E python3 multicam.py         # zusätzlich echte Bus-Messung über usbmon
                                        # und reservierte Isochron-Bandbreite (debugfs)

    python3 multicam.py --log verlauf.log --report report.txt   # Diagnose protokollieren
    python3 multicam.py --headless --log verlauf.log            # ohne Fenster, z.B. beim Kunden über Nacht

Tasten: q / Esc beenden.

Diagnose (unten im Fenster, in --log und --report): Trennungen/Neu-Erkennungen von Hub und
Kameras (sysfs), Speed-Fallback, Überstrom, Autosuspend, Kernel-Meldungen (Enumerationsfehler,
Resets, EMI, Fehlercodes -71/-110/-19 …) seit Boot und live, Stream-Gesundheit (defekte
MJPEG-Frames, Bildlücken, Neustarts) und eine Bewertung, ob der Fehler vor oder hinter dem Hub liegt.

Was wird gemessen und was nicht (ehrlich):
  * Bild-Datenrate pro Kamera: gemessen (Bytes der MJPEG-Frames, die ankommen).
    Für unkomprimierte Formate (YUYV) wird Breite*Höhe*2*fps gerechnet.
  * Reservierte Isochron-Bandbreite: aus den USB-Deskriptoren (sysfs, ohne Root)
    und dem aktiven Alt-Setting jeder Kamera berechnet. DAS ist die Größe, die
    beim Stream-Start knapp wird (ENOSPC), nicht die Bild-Datenrate.
  * Bus-Bandbreite: Summe je Bus; mit Root zusätzlich die tatsächlich über den
    Bus gelaufenen Bytes (usbmon).
  * Strom: Linux kann den tatsächlich fließenden Strom eines USB-Hubs NICHT
    auslesen – dafür braucht es ein USB-Messgerät. Angezeigt wird der von jedem
    Gerät deklarierte Maximalstrom (bMaxPower), die Summe pro Hub, ob der Hub
    selbst- oder busversorgt ist, und der Überstrom-Zähler jedes Ports.
    Als Referenz läuft zusätzlich die Gesamtleistung des Laptops (Akku) mit.
"""
import argparse
import errno as errno_mod
import glob
import os
import re
import threading
import time
import tkinter as tk
from collections import defaultdict
from dataclasses import dataclass, field
from typing import Dict, List, Optional

os.environ.setdefault("OPENCV_LOG_LEVEL", "ERROR")
import cv2  # noqa: E402
from PIL import Image, ImageTk  # noqa: E402

sys_dir_self = os.path.dirname(os.path.abspath(__file__))
if sys_dir_self not in __import__("sys").path:
    __import__("sys").path.insert(0, sys_dir_self)
import v4l2probe  # noqa: E402  (eigene Datei im selben Ordner)
import usbdesc    # noqa: E402  (eigene Datei im selben Ordner)
import usbdiag    # noqa: E402  (eigene Datei im selben Ordner)

# Kameras, die standardmäßig NICHT angezeigt werden (idVendor:idProduct).
# 30c9:0050 = "Integrated RGB Camera" = interne Laptop-Kamera (inkl. IR-Knoten).
DEFAULT_EXCLUDE = {"30c9:0050"}

# Kameras werden nacheinander geöffnet (deterministische Bandbreiten-Vergabe).
OPEN_LOCK = threading.Lock()


# ----------------------------------------------------------------------------
# sysfs-Helfer
# ----------------------------------------------------------------------------
def read_sys(path: str, default: str = "") -> str:
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return default


def usb_device_dir(v4l_node: str) -> Optional[str]:
    """Geht von /sys/class/video4linux/videoX/device nach oben bis zum USB-Gerät."""
    p = os.path.realpath(os.path.join("/sys/class/video4linux", v4l_node, "device"))
    for _ in range(8):
        if os.path.exists(os.path.join(p, "idVendor")):
            return p
        p = os.path.dirname(p)
    return None


def is_capture_node(dev: str) -> bool:
    """VIDIOC_QUERYCAP ohne Stream-Start: filtert Metadaten-Knoten (videoX+1) heraus."""
    return v4l2probe.is_capture(dev)


def who_holds(dev: str) -> List[str]:
    """Prozesse, die den Gerätepfad offen haben (Ersatz für fuser)."""
    out = []
    real = os.path.realpath(dev)
    for fd in glob.glob("/proc/[0-9]*/fd/*"):
        try:
            if os.readlink(fd) == real:
                pid = fd.split("/")[2]
                comm = read_sys(f"/proc/{pid}/comm", "?")
                out.append(f"{comm}({pid})")
        except OSError:
            continue
    return sorted(set(out))


@dataclass
class UsbInfo:
    sys_path: str
    devpath: str        # z.B. 3-2.1
    busnum: int
    devnum: int
    vid: str
    pid: str
    product: str
    speed: int          # Mbit/s
    max_power_ma: int
    parent: str         # devpath des Hubs, z.B. 3-2
    port: int


def usb_info(sys_dir: str) -> UsbInfo:
    devpath = os.path.basename(sys_dir)
    mp = read_sys(os.path.join(sys_dir, "bMaxPower"), "0mA")
    parent = devpath.rsplit(".", 1)[0] if "." in devpath else "usb" + devpath.split("-")[0]
    port = int(devpath.rsplit(".", 1)[1]) if "." in devpath else int(devpath.split("-")[1])
    return UsbInfo(
        sys_path=sys_dir, devpath=devpath,
        busnum=int(read_sys(os.path.join(sys_dir, "busnum"), "0")),
        devnum=int(read_sys(os.path.join(sys_dir, "devnum"), "0")),
        vid=read_sys(os.path.join(sys_dir, "idVendor")),
        pid=read_sys(os.path.join(sys_dir, "idProduct")),
        product=read_sys(os.path.join(sys_dir, "product"), "USB-Gerät"),
        speed=int(float(read_sys(os.path.join(sys_dir, "speed"), "0"))),
        max_power_ma=int(re.sub(r"\D", "", mp) or 0),
        parent=parent, port=port,
    )


@dataclass
class CameraSpec:
    name: str
    nodes: List[str]            # Capture-Knoten dieser USB-Schnittstelle, bevorzugt zuerst
    usb: UsbInfo
    interface: str              # z.B. 3-2.1:1.0


def enumerate_cameras(exclude: set, explicit: Optional[List[str]]) -> List[CameraSpec]:
    groups: Dict[str, CameraSpec] = {}
    for node_dir in sorted(glob.glob("/sys/class/video4linux/video*"),
                           key=lambda s: int(re.sub(r"\D", "", os.path.basename(s)))):
        node = os.path.basename(node_dir)
        dev = "/dev/" + node
        if explicit and dev not in explicit:
            continue
        sys_dir = usb_device_dir(node)
        if not sys_dir:
            continue  # keine USB-Kamera (z.B. PCI/CSI)
        info = usb_info(sys_dir)
        if not explicit and f"{info.vid}:{info.pid}" in exclude:
            continue
        if not is_capture_node(dev):
            continue
        iface = os.path.basename(os.path.realpath(os.path.join(node_dir, "device")))
        key = iface
        if key not in groups:
            groups[key] = CameraSpec(name=read_sys(os.path.join(node_dir, "name"), node),
                                     nodes=[], usb=info, interface=iface)
        groups[key].nodes.append(dev)
    specs = list(groups.values())
    if explicit:
        specs.sort(key=lambda s: explicit.index(s.nodes[0]) if s.nodes[0] in explicit else 99)
    else:
        specs.sort(key=lambda s: s.usb.devpath)
    return specs


# ----------------------------------------------------------------------------
# Kamera-Thread
# ----------------------------------------------------------------------------
class RateMeter:
    """Zählt Ereignisse/Bytes und liefert gleitende 1-s-Raten."""

    def __init__(self):
        self.lock = threading.Lock()
        self.samples = []  # (t, bytes)

    def add(self, nbytes: int):
        now = time.monotonic()
        with self.lock:
            self.samples.append((now, nbytes))
            cutoff = now - 2.0
            while self.samples and self.samples[0][0] < cutoff:
                self.samples.pop(0)

    def rates(self):
        """(frames/s, bytes/s) über die letzten 2 s."""
        with self.lock:
            if len(self.samples) < 2:
                return 0.0, 0.0
            span = self.samples[-1][0] - self.samples[0][0]
            if span <= 0:
                return 0.0, 0.0
            return (len(self.samples) - 1) / span, sum(b for _, b in self.samples[1:]) / span


class Camera(threading.Thread):
    RETRY_S = 3.0

    def __init__(self, spec: CameraSpec, width: int, height: int, fps: int):
        super().__init__(daemon=True, name=spec.nodes[0])
        self.spec = spec
        self.req = (width, height, fps)
        self.frame = None           # BGR numpy
        self.frame_lock = threading.Lock()
        self.meter = RateMeter()
        self.status = "öffne …"
        self.fourcc = "?"
        self.size = (0, 0)
        self.active_node = spec.nodes[0]
        self.estimated = False      # True = Datenrate gerechnet statt gemessen
        self.last_errno = 0         # letzter Fehler der V4L2-Sonde (28 = ENOSPC)
        self.frames_ok = 0
        self.frames_bad = 0         # MJPEG nicht dekodierbar (Bitfehler auf der Leitung!)
        self.read_fail = 0
        self.reopen_count = 0
        self.max_gap = 0.0
        self.gaps_500 = 0           # Bildlücken > 0,5 s
        self.last_frame_t = 0.0
        self.on_event = None        # Callback(str) für das Ereignisprotokoll
        self.stop_evt = threading.Event()

    @staticmethod
    def _fourcc_str(v: float) -> str:
        v = int(v)
        return "".join(chr((v >> (8 * i)) & 0xFF) for i in range(4)).strip("\0")

    def _open(self):
        for node in self.spec.nodes:
            cap = cv2.VideoCapture(node, cv2.CAP_V4L2)
            if not cap.isOpened():
                cap.release()
                continue
            w, h, fps = self.req
            cap.set(cv2.CAP_PROP_FOURCC, cv2.VideoWriter_fourcc(*"MJPG"))
            cap.set(cv2.CAP_PROP_FRAME_WIDTH, w)
            cap.set(cv2.CAP_PROP_FRAME_HEIGHT, h)
            if fps:
                cap.set(cv2.CAP_PROP_FPS, fps)
            if hasattr(cv2, "CAP_PROP_READ_TIMEOUT_MSEC"):
                cap.set(cv2.CAP_PROP_READ_TIMEOUT_MSEC, 2000)   # verschwundenes Gerät schnell bemerken
            self.fourcc = self._fourcc_str(cap.get(cv2.CAP_PROP_FOURCC))
            if self.fourcc == "MJPG":
                cap.set(cv2.CAP_PROP_CONVERT_RGB, 0)   # Rohbytes -> echte Datenrate
                self.estimated = False
            else:
                self.estimated = True
            ok, _ = cap.read()
            if ok:
                self.active_node = node
                self.size = (int(cap.get(cv2.CAP_PROP_FRAME_WIDTH)),
                             int(cap.get(cv2.CAP_PROP_FRAME_HEIGHT)))
                return cap
            cap.release()
        return None

    def _emit(self, text: str):
        if self.on_event:
            self.on_event(f"KAMERA {self.spec.usb.devpath} {self.spec.nodes[0]}: {text}")

    def run(self):
        cap = None
        failures = 0
        while not self.stop_evt.is_set():
            if cap is None:
                with OPEN_LOCK:
                    # Erst die billige Sonde: liefert den echten errno des Stream-Starts.
                    w, h, _ = self.req
                    err = v4l2probe.try_stream(self.spec.nodes[0], "MJPG", w, h)
                    self.last_errno = err
                    cap = self._open() if err == 0 else None
                if cap is None:
                    if not os.path.exists(self.spec.nodes[0]):
                        new = "getrennt (USB-Gerät weg)"
                    elif err == errno_mod.EBUSY:
                        holders = who_holds(self.spec.nodes[0])
                        new = "belegt von " + (", ".join(holders) if holders else "anderem Prozess")
                    elif err == errno_mod.ENOSPC:
                        new = "USB-Bandbreite erschöpft"
                    elif err:
                        new = v4l2probe.errno_text(err)
                    else:
                        new = "Öffnen fehlgeschlagen"
                    if new != self.status:
                        self._emit(new)
                    self.status = new
                    self.stop_evt.wait(self.RETRY_S)
                    continue
                self.status = "läuft" if self.fourcc == "MJPG" else "läuft – KEIN MJPEG!"
                self.last_errno = 0
                failures = 0
                self.last_frame_t = 0.0
                self._emit(f"Stream gestartet ({self.size[0]}x{self.size[1]} {self.fourcc})")
            ok, raw = cap.read()
            if not ok or raw is None:
                failures += 1
                self.read_fail += 1
                gone = not os.path.exists(self.spec.nodes[0])
                if failures > 30 or gone:
                    self.status = "getrennt (USB-Gerät weg)" if gone else "keine Bilder – öffne neu"
                    self.reopen_count += 1
                    self._emit("Stream abgebrochen: " + ("USB-Gerät verschwunden" if gone else "30 Lesefehler in Folge"))
                    cap.release()
                    cap = None
                continue
            failures = 0
            now = time.monotonic()
            if self.last_frame_t:
                gap = now - self.last_frame_t
                self.max_gap = max(self.max_gap, gap)
                if gap > 0.5:
                    self.gaps_500 += 1
                    if gap > 1.0:
                        self._emit(f"{gap:.1f} s ohne Bild")
            self.last_frame_t = now
            if self.fourcc == "MJPG":
                nbytes = int(raw.nbytes)
                img = cv2.imdecode(raw.reshape(-1), cv2.IMREAD_COLOR)
                if img is None:
                    self.frames_bad += 1
                    if self.frames_bad in (1, 10, 100, 1000):
                        self._emit(f"{self.frames_bad}. defekter MJPEG-Frame (Bitfehler auf der USB-Leitung?)")
                    continue
            else:
                img = raw
                nbytes = img.shape[0] * img.shape[1] * 2   # YUYV: 2 Byte/Pixel
            self.frames_ok += 1
            self.meter.add(nbytes)
            with self.frame_lock:
                self.frame = img
        if cap is not None:
            cap.release()

    def stop(self):
        self.stop_evt.set()


# ----------------------------------------------------------------------------
# Optionale Root-Messungen: usbmon (echte Bytes) und debugfs (reservierte Bandbreite)
# ----------------------------------------------------------------------------
class UsbMon(threading.Thread):
    """Liest /sys/kernel/debug/usb/usbmon/<bus>u und summiert Bytes pro Gerät."""

    def __init__(self, bus: int):
        super().__init__(daemon=True)
        self.path = f"/sys/kernel/debug/usb/usbmon/{bus}u"
        self.available = os.access(self.path, os.R_OK)
        self.meters: Dict[int, RateMeter] = defaultdict(RateMeter)   # devnum -> meter
        self.total = RateMeter()
        self.stop_evt = threading.Event()

    def run(self):
        if not self.available:
            return
        try:
            with open(self.path) as f:
                while not self.stop_evt.is_set():
                    line = f.readline()
                    if not line:
                        break
                    t = line.split()
                    if len(t) < 6 or t[2] != "C":
                        continue       # nur abgeschlossene Transfers zählen
                    try:
                        devnum = int(t[3].split(":")[2])
                        idx = next(i for i in range(4, len(t)) if t[i] in ("=", "<", ">"))
                        n = int(t[idx - 1])
                    except (StopIteration, ValueError, IndexError):
                        continue
                    if n > 0:
                        self.meters[devnum].add(n)
                        self.total.add(n)
        except OSError:
            self.available = False


def reserved_iso_bandwidth(buses) -> Dict[str, dict]:
    """Reservierte periodische Bandbreite je USB-Gerät (devpath) auf den gegebenen Bussen.
    Quelle: rohe Deskriptoren + aktives Alt-Setting in sysfs – funktioniert ohne Root."""
    out: Dict[str, dict] = {}
    for bus in buses:
        for d in glob.glob(f"/sys/bus/usb/devices/{bus}-*"):
            name = os.path.basename(d)
            if ":" in name or not os.path.exists(os.path.join(d, "speed")):
                continue
            speed = int(float(read_sys(os.path.join(d, "speed"), "0")))
            bps, details = usbdesc.reserved_periodic_bps(d, speed)
            if bps > 0:
                out[name] = {"bus": bus, "bps": bps, "details": details,
                             "product": read_sys(os.path.join(d, "product"), name)}
    return out


# ----------------------------------------------------------------------------
# Strom / Hub-Informationen
# ----------------------------------------------------------------------------
def hub_report(hub_devpath: str, cameras: List[Camera]) -> List[str]:
    sys_dir = f"/sys/bus/usb/devices/{hub_devpath}"
    if not os.path.isdir(sys_dir):
        return [f"Hub {hub_devpath}: nicht gefunden"]
    attrs = int(read_sys(os.path.join(sys_dir, "bmAttributes"), "0"), 16)
    self_powered = bool(attrs & 0x40)
    product = read_sys(os.path.join(sys_dir, "product"), "Hub")
    hub_mp = int(re.sub(r"\D", "", read_sys(os.path.join(sys_dir, "bMaxPower"), "0")) or 0)
    speed = read_sys(os.path.join(sys_dir, "speed"), "?")
    lines = [f"Hub {hub_devpath}  {product}  ({speed} Mbit/s, "
             f"{'selbstversorgt/eigenes Netzteil' if self_powered else 'busversorgt (max. 500 mA gesamt vom Host)'}"
             f", Eigenbedarf {hub_mp} mA)"]
    total = hub_mp
    ports = sorted(glob.glob(os.path.join(sys_dir, f"{hub_devpath}:1.0", f"{hub_devpath}-port*")),
                   key=lambda p: int(p.rsplit("port", 1)[1]))
    for p in ports:
        pn = int(p.rsplit("port", 1)[1])
        state = read_sys(os.path.join(p, "state"), "?")
        oc = read_sys(os.path.join(p, "over_current_count"), "0")
        child = f"{hub_devpath}.{pn}"
        cdir = f"/sys/bus/usb/devices/{child}"
        if os.path.isdir(cdir):
            info = usb_info(cdir)
            total += info.max_power_ma
            cams = [c for c in cameras if c.spec.usb.devpath == child]
            tag = f" -> {cams[0].active_node}" if cams else ""
            lines.append(f"  Port {pn}: {info.product} [{info.vid}:{info.pid}]{tag}  "
                         f"deklariert {info.max_power_ma} mA  Zustand {state}  Überstrom-Ereignisse {oc}")
        else:
            lines.append(f"  Port {pn}: frei  Zustand {state}  Überstrom-Ereignisse {oc}")
    lines.append(f"  Summe deklarierter Maximalstrom (Hub + Geräte): {total} mA ≈ {total * 5 / 1000:.1f} W bei 5 V")
    return lines


def system_power_line() -> str:
    bat = "/sys/class/power_supply/BAT0"
    if not os.path.isdir(bat):
        return ""
    status = read_sys(f"{bat}/status", "?")
    pw = read_sys(f"{bat}/power_now")
    if pw and pw.isdigit() and int(pw) > 0:
        w = int(pw) / 1e6
        return f"Laptop gesamt (Akku, {status}): {w:.1f} W  –  nur als Referenz, nicht der Hub allein"
    return f"Laptop gesamt: Netzbetrieb ({status}), Akku-Leistungsmessung liefert 0 W"


# ----------------------------------------------------------------------------
# GUI
# ----------------------------------------------------------------------------
def fmt_mbit(bytes_per_s: float) -> str:
    return f"{bytes_per_s * 8 / 1e6:6.1f} Mbit/s"


class Diag:
    """Bündelt Stabilitäts- und Kernel-Log-Überwachung plus Protokoll."""

    def __init__(self, cams: List[Camera], log: usbdiag.EventLog):
        self.cams = cams
        self.log = log
        self.cam_paths = [c.spec.usb.devpath for c in cams]
        self.hubs = sorted({a for p in self.cam_paths for a in usbdiag.ancestors(p)})
        self.watched = self.hubs + self.cam_paths
        self.stab = usbdiag.StabilityMonitor(self.watched, on_event=log.write)
        self.klog = usbdiag.KernelLogMonitor(on_event=log.write)
        self.started = time.time()

    def start(self):
        self.klog.load_history()
        self.stab.start()
        self.klog.start()

    def stop(self):
        self.stab.stop()
        self.klog.stop()

    def has_problems(self) -> bool:
        return (any(v for k, v in self.stab.counts.items()) or any(c.frames_bad or c.reopen_count for c in self.cams)
                or any(self.klog.counts_live[k] for k in ("trennung", "enum_fehler", "reset", "emi", "ueberstrom", "xhci")))

    def chain_line(self) -> str:
        parts = []
        for h in self.hubs:
            st = self.stab.states[h]
            pd = os.path.basename(st["port_dir"])
            if st["present"]:
                parts.append(f"PC-Port {pd} ({st['connect_type']}) -> Hub {h} \"{st['product']}\" {st['speed']} Mbit/s, "
                             f"{'selbstversorgt' if st['self_powered'] else 'BUSVERSORGT'}, Gerät Nr. {st['devnum']}")
            else:
                parts.append(f"PC-Port {pd} -> Hub {h} FEHLT")
        cams = []
        for p in self.cam_paths:
            st = self.stab.states[p]
            cams.append(f"{p} ({st['speed']} Mbit/s, Nr. {st['devnum']})" if st["present"] else f"{p} (FEHLT, Port {st['port_state']})")
        return "Kette: " + " | ".join(parts) + " -> Kameras " + ", ".join(cams)

    def lines(self, max_events: int = 6) -> List[str]:
        sb, kl = self.stab, self.klog
        src = {"journalctl": "journalctl (seit Boot + live)", None: "NICHT LESBAR (Gruppe adm/systemd-journal fehlt)"}.get(
            kl.source, f"{kl.source} (Datei)")
        out = [f"DIAGNOSE Verbindungsstabilität – läuft seit {usbdiag.fmt_dur(time.time() - self.started)} | "
               f"Kernel-Log: {src} | Protokoll: {self.log.path or 'aus (--log DATEI)'}",
               self.chain_line(),
               f"Seit Start (sysfs): Hub getrennt {sb.count('disconnect', self.hubs)}x, Kameras getrennt "
               f"{sb.count('disconnect', self.cam_paths)}x, Speed-Fallback {sum(v for k, v in sb.counts.items() if k.startswith('speed:'))}, "
               f"Überstrom {sum(v for k, v in sb.counts.items() if k.startswith('overcurrent:'))}"
               f"   | Kernel live: Enum-Fehler {kl.counts_live['enum_fehler']}, Resets {kl.counts_live['reset']}, "
               f"UVC-Fehler {kl.counts_live['uvc_fehler']}, EMI {kl.counts_live['emi']}, xHCI {kl.counts_live['xhci']}, "
               f"Fehlercodes: {kl.errno_summary(True)}",
               f"Seit Boot (Kernel-Log): Hub getrennt {kl.dev_count('trennung', self.hubs, False)}x, Kameras getrennt "
               f"{kl.dev_count('trennung', self.cam_paths, False)}x, Enum-Fehler {kl.counts_boot['enum_fehler']}, "
               f"Resets {kl.counts_boot['reset']}, Speed-Fallback {kl.counts_boot['speed_fallback']}, EMI {kl.counts_boot['emi']}, "
               f"Überstrom {kl.counts_boot['ueberstrom']}, Fehlercodes: {kl.errno_summary(False)}"]
        streams = []
        for c in self.cams:
            tot = c.frames_ok + c.frames_bad
            bad = f"{c.frames_bad} ({c.frames_bad / tot * 100:.1f} %)" if tot else "0"
            streams.append(f"{c.active_node}: Frames {c.frames_ok}, defekt {bad}, Lesefehler {c.read_fail}, "
                           f"Neustarts {c.reopen_count}, Lücken>0,5s {c.gaps_500}, max. Lücke {c.max_gap:.2f} s")
        out.append("Streams: " + "  |  ".join(streams))
        auto = [d for d in self.watched if sb.states[d].get("present") and sb.states[d].get("power_control") == "auto"]
        if auto:
            out.append(f"Autosuspend aktiv ('auto') bei {', '.join(auto)} -> bei Aussetzern testweise abschalten: "
                       f"for d in {' '.join('/sys/bus/usb/devices/' + d for d in auto)}; do echo on | sudo tee $d/power/control; done")
        out.append("Bewertung: " + " ".join(sb.verdict(self.hubs, self.cam_paths)))
        evs = [(t, f"{k} {d}: {x}") for t, k, d, x in list(sb.events)]
        evs += [(time.time(), f"KERNEL {ts} [{'/'.join(cats)}] {msg}") for ts, cats, dev, msg in list(kl.events)]
        if evs:
            out.append("Letzte Ereignisse: " + " || ".join(
                f"{time.strftime('%H:%M:%S', time.localtime(t))} {x}" for t, x in evs[-max_events:]))
        return out

    def report(self) -> str:
        lines = [f"USB-Kamera-Diagnosebericht  {time.strftime('%Y-%m-%d %H:%M:%S')}", "=" * 72, "",
                 "[Umgebung]"] + usbdiag.environment_report(self.watched) + [""]
        for c in self.cams:
            links = usbdiag.by_path_links(c.spec.nodes[0])
            lines.append(f"{c.spec.usb.devpath} -> {c.spec.nodes[0]}  stabile Namen: {', '.join(links) or '-'}")
        lines += ["", "[Status]"] + self.lines(max_events=0) + ["", "[Ereignisse seit Start]"]
        evs = [(t, f"USB {k} {d}: {x}") for t, k, d, x in list(self.stab.events)]
        lines += [f"{time.strftime('%H:%M:%S', time.localtime(t))} {x}" for t, x in evs] or ["keine"]
        lines += ["", "[Kernel-Meldungen live]"] + [f"{ts} [{'/'.join(c)}] {m}" for ts, c, d, m in list(self.klog.events)] or ["keine"]
        lines += ["", "[Kernel-Meldungen seit Boot, letzte 60]"] + \
                 [f"{ts} [{'/'.join(c)}] {m}" for ts, c, d, m in list(self.klog.recent_boot)] or ["keine"]
        lines += ["", "[Checkliste Verlängerungskabel/Hub]"] + [f"- {x}" for x in usbdiag.CHECKLIST]
        return "\n".join(lines) + "\n"

    def status_line(self) -> str:
        return " | ".join(f"{c.active_node} {c.status} {c.meter.rates()[0]:.1f}fps bad={c.frames_bad} re={c.reopen_count}"
                          for c in self.cams)


class App:
    def __init__(self, root: tk.Tk, cams: List[Camera], tile_w: int, usbmons: Dict[int, UsbMon],
                 duration: float, snapshot: Optional[str], diag: Optional[Diag] = None,
                 report: Optional[str] = None):
        self.root = root
        self.diag = diag
        self.report = report
        self._tick = 0
        self.cams = cams
        self.tile_w = tile_w
        self.usbmons = usbmons
        self.snapshot = snapshot
        self.t0 = time.monotonic()
        self.duration = duration
        self.photos = [None] * len(cams)

        root.title("USB-Kamera-Test – alle Kameras gleichzeitig")
        root.configure(bg="#1e1e1e")
        root.bind("<Key-q>", lambda e: self.quit())
        root.bind("<Escape>", lambda e: self.quit())
        root.protocol("WM_DELETE_WINDOW", self.quit)

        grid = tk.Frame(root, bg="#1e1e1e")
        grid.pack(side=tk.TOP, fill=tk.BOTH, expand=True, padx=6, pady=6)
        cols = min(3, max(1, len(cams)))
        self.img_labels, self.cap_labels = [], []
        for i, cam in enumerate(cams):
            tile = tk.Frame(grid, bg="#2b2b2b", bd=1, relief=tk.SOLID)
            tile.grid(row=i // cols, column=i % cols, padx=4, pady=4, sticky="n")
            head = tk.Label(tile, text=f"{cam.spec.name}   USB {cam.spec.usb.devpath}   {cam.spec.nodes[0]}",
                            fg="#e8e8e8", bg="#2b2b2b", font=("DejaVu Sans", 10, "bold"))
            head.pack(fill=tk.X)
            placeholder = ImageTk.PhotoImage(Image.new("RGB", (tile_w, int(tile_w * 3 / 4)), (0, 0, 0)))
            self.photos[i] = placeholder
            img = tk.Label(tile, bg="black", image=placeholder)
            img.pack()
            cap = tk.Label(tile, text="", fg="#9fd3ff", bg="#2b2b2b", font=("DejaVu Sans Mono", 9),
                           justify=tk.LEFT, anchor="w")
            cap.pack(fill=tk.X)
            self.img_labels.append(img)
            self.cap_labels.append(cap)
        if not cams:
            tk.Label(grid, text="Keine passende USB-Kamera gefunden.", fg="white", bg="#1e1e1e",
                     font=("DejaVu Sans", 14)).pack(padx=40, pady=40)

        wrap = max(900, cols * (tile_w + 24))
        self.bus_label = tk.Label(root, text="", fg="#ffd27f", bg="#1e1e1e", justify=tk.LEFT, anchor="w",
                                  font=("DejaVu Sans Mono", 9), wraplength=wrap)
        self.bus_label.pack(fill=tk.X, padx=10)
        self.power_label = tk.Label(root, text="", fg="#b8f5b1", bg="#1e1e1e", justify=tk.LEFT, anchor="w",
                                    font=("DejaVu Sans Mono", 9), wraplength=wrap)
        self.power_label.pack(fill=tk.X, padx=10, pady=(4, 8))
        self.diag_label = tk.Label(root, text="", fg="#cfcfcf", bg="#1e1e1e", justify=tk.LEFT, anchor="w",
                                   font=("DejaVu Sans Mono", 9), wraplength=wrap)
        self.diag_label.pack(fill=tk.X, padx=10, pady=(0, 8))

        self.root.after(30, self.update_frames)
        self.root.after(500, self.update_stats)
        if duration > 0:
            self.root.after(int(duration * 1000), self.quit)

    def update_frames(self):
        for i, cam in enumerate(self.cams):
            with cam.frame_lock:
                frame = cam.frame
            if frame is None:
                continue
            h, w = frame.shape[:2]
            th = int(self.tile_w * h / w)
            small = cv2.resize(frame, (self.tile_w, th), interpolation=cv2.INTER_AREA)
            rgb = cv2.cvtColor(small, cv2.COLOR_BGR2RGB)
            photo = ImageTk.PhotoImage(Image.fromarray(rgb))
            self.photos[i] = photo
            self.img_labels[i].configure(image=photo, width=self.tile_w, height=th)
        self.root.after(30, self.update_frames)

    def update_stats(self):
        per_bus_payload: Dict[int, float] = defaultdict(float)
        buses = sorted({c.spec.usb.busnum for c in self.cams})
        reserved = reserved_iso_bandwidth(buses)
        for i, cam in enumerate(self.cams):
            fps, bps = cam.meter.rates()
            per_bus_payload[cam.spec.usb.busnum] += bps
            w, h = cam.size
            line = (f"{cam.status:<22} {w}x{h} {cam.fourcc}  {fps:5.1f} fps  "
                    f"{fmt_mbit(bps)} {'(gerechnet)' if cam.estimated else '(gemessen)'}")
            mon = self.usbmons.get(cam.spec.usb.busnum)
            if mon and mon.available:
                _, mbps = mon.meters[cam.spec.usb.devnum].rates()
                line += f"\nusbmon: {fmt_mbit(mbps)}"
            r = reserved.get(cam.spec.usb.devpath)
            if r:
                alt = r["details"][0].split(":")[0] if r["details"] else ""
                line += f"\nUSB reserviert (isochron, {alt}): {r['bps'] / 1e6:5.1f} Mbit/s"
            else:
                line += "\nUSB reserviert (isochron): 0 Mbit/s (kein Stream aktiv)"
            self.cap_labels[i].configure(text=line)

        bus_lines = []
        for bus in buses:
            speed = int(float(read_sys(f"/sys/bus/usb/devices/usb{bus}/speed", "0")))
            gen = {480: "USB 2.0 High-Speed", 5000: "USB 3.0", 10000: "USB 3.1 Gen2", 12: "USB 1.1"}.get(speed, "")
            payload = per_bus_payload[bus]
            pct = payload * 8 / (speed * 1e6) * 100 if speed else 0
            res_bus = sum(v["bps"] for v in reserved.values() if v["bus"] == bus)
            limit = speed * 0.8  # USB 2.0: max. 80 % eines Mikroframes für periodische Transfers
            devs = ", ".join(f"{k} {v['bps'] / 1e6:.0f}" for k, v in sorted(reserved.items()) if v["bus"] == bus)
            s_ = (f"Bus {bus} ({gen}, {speed} Mbit/s brutto)\n"
                  f"  reserviert für Isochron-Streams: {res_bus / 1e6:6.1f} Mbit/s von max. {limit:.0f} "
                  f"({res_bus / (limit * 1e6) * 100 if limit else 0:4.0f} % des Isochron-Budgets)"
                  f"   [je Gerät in Mbit/s: {devs or '-'}]\n"
                  f"  tatsächliche Bild-Nutzdaten (MJPEG): {fmt_mbit(payload)} = {pct:4.1f} % des Busses")
            mon = self.usbmons.get(bus)
            if mon and mon.available:
                _, tot = mon.total.rates()
                s_ += f"  |  usbmon alle Geräte: {fmt_mbit(tot)} ({tot * 8 / (speed * 1e6) * 100:4.1f} %)"
            bus_lines.append(s_)
        starved = [c for c in self.cams if c.last_errno == errno_mod.ENOSPC]
        if starved:
            bus_lines.append(
                f"ACHTUNG: {', '.join(c.active_node for c in starved)} bekommt keine USB-Bandbreite (ENOSPC, "
                "Kernel: 'Not enough bandwidth for altsetting 3'). Diese Kameras verlangen beim Stream-Start "
                "– auch bei MJPEG – Alt-Setting 3 = 3x1020 Byte je 125 µs = 195,8 Mbit/s; "
                "zwei davon füllen das Isochron-Budget eines USB-2.0-Busses.")
            bus_lines.append(
                "Abhilfe: (1) eine Kamera an einen Port des anderen USB-Controllers stecken (Bus 1 statt 3, "
                "mit 'lsusb -t' prüfen); (2) uvcvideo-Quirk 0x80 hilft hier NICHT (greift nur bei YUYV, "
                "und auch dort landet VGA@30 wieder bei Alt 3); (3) Kameras, die bei MJPEG ein kleineres "
                "dwMaxPayloadTransferSize melden, oder USB-3.0-Kameras.")
        if not any(m.available for m in self.usbmons.values()):
            bus_lines.append("Hinweis: die tatsächlich über den Bus gelaufenen Bytes (usbmon) gibt es nur mit Root: "
                             "sudo -E python3 multicam.py")
        self.bus_label.configure(text="\n".join(bus_lines))

        hubs = sorted({c.spec.usb.parent for c in self.cams})
        plines = []
        for hub in hubs:
            plines += hub_report(hub, self.cams)
        sp = system_power_line()
        if sp:
            plines.append(sp)
        plines.append("Strom = vom Gerät deklarierter Maximalwert (bMaxPower); Linux misst den realen "
                      "Strom nicht – dafür ein USB-Strommessgerät zwischen Host und Hub stecken.")
        self.power_label.configure(text="\n".join(plines))
        if self.diag:
            self.diag_label.configure(text="\n".join(self.diag.lines()),
                                      fg="#ffb3b3" if self.diag.has_problems() else "#cfcfcf")
            self._tick += 1
            if self._tick % 20 == 0:   # alle 10 s eine Statuszeile ins Protokoll
                self.diag.log.write("STATUS " + self.diag.status_line())
        self.root.after(500, self.update_stats)

    def quit(self):
        if getattr(self, "_quitting", False):
            return
        self._quitting = True
        if self.snapshot:
            self.save_snapshot()
        self.print_summary()
        finalize(self.diag, self.report)
        for cam in self.cams:
            cam.stop()
        for m in self.usbmons.values():
            m.stop_evt.set()
        for cam in self.cams:
            cam.join(timeout=5)
        self.root.destroy()

    def save_snapshot(self):
        tiles = []
        for cam in self.cams:
            with cam.frame_lock:
                f = cam.frame
            if f is None:
                import numpy as np
                f = np.zeros((240, 320, 3), dtype=np.uint8)
                cv2.putText(f, cam.status.encode("ascii", "replace").decode(), (10, 120),
                            cv2.FONT_HERSHEY_SIMPLEX, 0.6, (255, 255, 255), 1)
            f = cv2.resize(f, (self.tile_w, int(self.tile_w * f.shape[0] / f.shape[1])))
            cv2.putText(f, f"{cam.spec.usb.devpath} {cam.active_node}", (8, 22),
                        cv2.FONT_HERSHEY_SIMPLEX, 0.6, (0, 255, 255), 2)
            tiles.append(f)
        if tiles:
            h = max(t.shape[0] for t in tiles)
            tiles = [cv2.copyMakeBorder(t, 0, h - t.shape[0], 0, 0, cv2.BORDER_CONSTANT) for t in tiles]
            cv2.imwrite(self.snapshot, cv2.hconcat(tiles))

    def print_summary(self):
        print("\nZusammenfassung:")
        for cam in self.cams:
            fps, bps = cam.meter.rates()
            print(f"  {cam.spec.usb.devpath:8} {cam.active_node:12} {cam.status:<22} "
                  f"{cam.size[0]}x{cam.size[1]} {cam.fourcc} {fps:5.1f} fps {fmt_mbit(bps)}")
        for hub in sorted({c.spec.usb.parent for c in self.cams}):
            for ln in hub_report(hub, self.cams):
                print("  " + ln)


def main():
    ap = argparse.ArgumentParser(description="Alle USB-Kameras gleichzeitig anzeigen")
    ap.add_argument("--devices", nargs="+", help="explizite Geräte, z.B. /dev/video4 /dev/video6")
    ap.add_argument("--exclude", nargs="*", default=sorted(DEFAULT_EXCLUDE),
                    help="auszuschließende Kameras als VID:PID (Standard: interne Laptop-Kamera)")
    ap.add_argument("--include-all", action="store_true", help="Ausschlussliste ignorieren")
    ap.add_argument("--width", type=int, default=640)
    ap.add_argument("--height", type=int, default=480)
    ap.add_argument("--fps", type=int, default=30)
    ap.add_argument("--tile-width", type=int, default=480, help="Anzeigebreite je Kamera in Pixel")
    ap.add_argument("--duration", type=float, default=0, help="nach N Sekunden automatisch beenden (Test)")
    ap.add_argument("--snapshot", help="beim Beenden ein Übersichtsbild als PNG speichern")
    ap.add_argument("--log", help="Ereignisprotokoll (Trennungen, Kernel-Meldungen, Statuszeilen) anhängen")
    ap.add_argument("--report", help="beim Beenden einen Diagnosebericht (Text) schreiben")
    ap.add_argument("--headless", action="store_true", help="ohne Fenster laufen (Langzeit-Überwachung)")
    ap.add_argument("--verbose", action="store_true", help="Ereignisse auch auf stdout ausgeben")
    args = ap.parse_args()

    exclude = set() if args.include_all else set(args.exclude)
    specs = enumerate_cameras(exclude, args.devices)
    print("Gefundene Kameras:")
    for s in specs:
        print(f"  {s.usb.devpath:8} {s.name:35} {s.usb.vid}:{s.usb.pid}  Knoten {', '.join(s.nodes)}  "
              f"Hub {s.usb.parent}  bMaxPower {s.usb.max_power_ma} mA")
        try:
            fmts = v4l2probe.enum_formats(s.nodes[0])
            print("           Formate: " + "; ".join(
                f"{fcc} " + ", ".join(f"{w}x{h}@{'/'.join(str(int(x)) for x in fps)}" for (w, h), fps in sizes.items())
                for fcc, sizes in fmts.items()))
        except OSError:
            pass
    if not specs:
        print("  keine (Ausschlussliste:", ", ".join(sorted(exclude)) or "-", ")")

    cams = [Camera(s, args.width, args.height, args.fps) for s in specs]
    log = usbdiag.EventLog(args.log, echo=args.headless or args.verbose)
    diag = Diag(cams, log)
    for c in cams:
        c.on_event = log.write
    log.write("START Überwachung: " + ", ".join(diag.watched))
    print("\nUmgebung:")
    for ln in usbdiag.environment_report(diag.watched):
        print("  " + ln)
    diag.start()
    for c in cams:
        c.start()
    usbmons = {}
    for bus in {s.usb.busnum for s in specs}:
        m = UsbMon(bus)
        usbmons[bus] = m
        if m.available:
            m.start()
            print(f"usbmon aktiv für Bus {bus}")

    if args.headless:
        run_headless(cams, diag, args)
        return
    root = tk.Tk()
    App(root, cams, args.tile_width, usbmons, args.duration, args.snapshot, diag, args.report)
    root.mainloop()


def finalize(diag: Optional[Diag], report_path: Optional[str]):
    if not diag:
        return
    diag.log.write("ENDE " + diag.status_line())
    if report_path:
        try:
            with open(report_path, "w") as f:
                f.write(diag.report())
            print(f"Diagnosebericht geschrieben: {report_path}")
        except OSError as e:
            print(f"Bericht nicht schreibbar: {e}")
    diag.stop()


def run_headless(cams: List[Camera], diag: Diag, args):
    """Ohne Fenster: Statuszeile alle 5 s, Ereignisse sofort (stdout + --log), Bericht am Ende."""
    t0 = time.monotonic()
    try:
        while args.duration <= 0 or time.monotonic() - t0 < args.duration:
            time.sleep(5)
            diag.log.write("STATUS " + diag.status_line())
    except KeyboardInterrupt:
        pass
    print("\n".join(diag.lines()))
    finalize(diag, args.report)
    for c in cams:
        c.stop()
    for c in cams:
        c.join(timeout=5)


if __name__ == "__main__":
    main()
