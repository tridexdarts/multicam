"""
usbdesc.py – liest die rohen USB-Deskriptoren eines Geräts aus sysfs (ohne Root)
und berechnet die aktuell reservierte periodische (Isochron-/Interrupt-)Bandbreite.
sysfs' ep_XX/wMaxPacketSize verschweigt den High-Speed-Multiplikator (Bits 12:11),
die rohen Deskriptoren nicht.
"""
import glob
import os
import struct
from typing import Dict, List, Tuple

USB_DT_INTERFACE = 4
USB_DT_ENDPOINT = 5


def parse_descriptors(dev_sys_dir: str) -> Dict[Tuple[int, int], List[dict]]:
    """{(bInterfaceNumber, bAlternateSetting): [endpoint-dicts]} aus <sysfs>/descriptors."""
    try:
        with open(os.path.join(dev_sys_dir, "descriptors"), "rb") as f:
            raw = f.read()
    except OSError:
        return {}
    out: Dict[Tuple[int, int], List[dict]] = {}
    key = None
    i = 0
    while i + 2 <= len(raw):
        blen, btype = raw[i], raw[i + 1]
        if blen < 2:
            break
        d = raw[i:i + blen]
        if btype == USB_DT_INTERFACE and blen >= 4:
            key = (d[2], d[3])
            out.setdefault(key, [])
        elif btype == USB_DT_ENDPOINT and blen >= 7 and key is not None:
            mps = struct.unpack_from("<H", d, 4)[0]
            out[key].append({
                "addr": d[2],
                "type": ("Control", "Isoc", "Bulk", "Interrupt")[d[3] & 3],
                "base": mps & 0x7FF,
                "mult": ((mps >> 11) & 3) + 1,
                "bInterval": d[6],
            })
        i += blen
    return out


def reserved_periodic_bps(dev_sys_dir: str, speed_mbit: int) -> Tuple[float, List[str]]:
    """Reservierte periodische Bandbreite (bit/s) der aktiven Alt-Settings + Detailzeilen."""
    descs = parse_descriptors(dev_sys_dir)
    devname = os.path.basename(dev_sys_dir)
    total = 0.0
    details = []
    for ifdir in sorted(glob.glob(os.path.join(dev_sys_dir, f"{devname}:*"))):
        try:
            ifnum = int(open(os.path.join(ifdir, "bInterfaceNumber")).read().strip(), 16)
            alt = int(open(os.path.join(ifdir, "bAlternateSetting")).read().strip())
        except (OSError, ValueError):
            continue
        for ep in descs.get((ifnum, alt), []):
            if ep["type"] not in ("Isoc", "Interrupt"):
                continue
            if speed_mbit >= 480:
                # High-/SuperSpeed: bInterval = 2^(n-1) Mikroframes à 125 µs
                per_s = 8000.0 / (2 ** max(ep["bInterval"] - 1, 0))
            else:
                per_s = 1000.0 / max(ep["bInterval"], 1)
            nbytes = ep["base"] * ep["mult"]
            bps = nbytes * 8 * per_s
            if ep["type"] == "Isoc":          # Interrupt-EPs (Hubs, UVC-Status) sind vernachlässigbar
                total += bps
                details.append(f"If {ifnum} Alt {alt}: EP 0x{ep['addr']:02x} Isoc {ep['mult']}x{ep['base']} B "
                               f"alle {1e6 / per_s:.0f} µs = {bps / 1e6:.1f} Mbit/s")
    return total, details


if __name__ == "__main__":
    import sys
    for d in sys.argv[1:]:
        p = f"/sys/bus/usb/devices/{d}"
        spd = int(float(open(p + "/speed").read()))
        tot, det = reserved_periodic_bps(p, spd)
        print(d, f"{tot / 1e6:.1f} Mbit/s reserviert", det)
        for (ifn, alt), eps in sorted(parse_descriptors(p).items()):
            iso = [e for e in eps if e["type"] == "Isoc"]
            if iso:
                print(f"   If {ifn} Alt {alt}: " + ", ".join(f"{e['mult']}x{e['base']}B bInterval={e['bInterval']}" for e in iso))
