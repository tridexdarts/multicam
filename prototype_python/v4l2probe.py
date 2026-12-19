"""
v4l2probe.py – kleine V4L2-Hilfen ohne Fremdbibliotheken (nur ioctl):
  * query_cap(dev)                 -> (driver, card, caps)  / Capture-Knoten erkennen
  * enum_formats(dev)              -> {fourcc: {(w,h): [fps, ...]}}
  * try_stream(dev, fourcc, w, h)  -> errno (0 = Stream-Start möglich), z.B.
        16 EBUSY  = anderes Programm nutzt die Kamera
        28 ENOSPC = USB-(Isochron-)Bandbreite des Busses erschöpft
"""
import errno
import fcntl
import os
import struct

V4L2_BUF_TYPE_VIDEO_CAPTURE = 1
V4L2_MEMORY_MMAP = 1
V4L2_FRMSIZE_TYPE_DISCRETE = 1
V4L2_FRMIVAL_TYPE_DISCRETE = 1
V4L2_CAP_VIDEO_CAPTURE = 0x00000001
V4L2_CAP_DEVICE_CAPS = 0x80000000

VIDIOC_QUERYCAP = 0x80685600
VIDIOC_ENUM_FMT = 0xC0405602
VIDIOC_S_FMT = 0xC0D05605
VIDIOC_REQBUFS = 0xC0145608
VIDIOC_QBUF = 0xC058560F
VIDIOC_STREAMON = 0x40045612
VIDIOC_STREAMOFF = 0x40045613
VIDIOC_ENUM_FRAMESIZES = 0xC02C564A
VIDIOC_ENUM_FRAMEINTERVALS = 0xC034564B


def fourcc_int(s: str) -> int:
    return sum(ord(c) << (8 * i) for i, c in enumerate(s))


def fourcc_str(v: int) -> str:
    return "".join(chr((v >> (8 * i)) & 0xFF) for i in range(4))


def _ioctl(fd, req, buf):
    try:
        fcntl.ioctl(fd, req, buf)
        return 0
    except OSError as e:
        return e.errno


def query_cap(dev: str):
    fd = os.open(dev, os.O_RDWR | os.O_NONBLOCK)
    try:
        buf = bytearray(104)
        if _ioctl(fd, VIDIOC_QUERYCAP, buf):
            return None
        driver = bytes(buf[0:16]).split(b"\0")[0].decode(errors="replace")
        card = bytes(buf[16:48]).split(b"\0")[0].decode(errors="replace")
        caps, dev_caps = struct.unpack_from("<II", buf, 84)
        return driver, card, (dev_caps if caps & V4L2_CAP_DEVICE_CAPS else caps)
    finally:
        os.close(fd)


def is_capture(dev: str) -> bool:
    try:
        qc = query_cap(dev)
    except OSError:
        return False
    return bool(qc and qc[2] & V4L2_CAP_VIDEO_CAPTURE)


def enum_formats(dev: str):
    out = {}
    fd = os.open(dev, os.O_RDWR | os.O_NONBLOCK)
    try:
        i = 0
        while True:
            buf = bytearray(64)
            struct.pack_into("<II", buf, 0, i, V4L2_BUF_TYPE_VIDEO_CAPTURE)
            if _ioctl(fd, VIDIOC_ENUM_FMT, buf):
                break
            pix = struct.unpack_from("<I", buf, 44)[0]
            sizes = {}
            j = 0
            while True:
                sb = bytearray(44)
                struct.pack_into("<II", sb, 0, j, pix)
                if _ioctl(fd, VIDIOC_ENUM_FRAMESIZES, sb):
                    break
                typ, w, h = struct.unpack_from("<III", sb, 8)
                if typ == V4L2_FRMSIZE_TYPE_DISCRETE:
                    fps_list = []
                    k = 0
                    while True:
                        ib = bytearray(52)
                        struct.pack_into("<IIII", ib, 0, k, pix, w, h)
                        if _ioctl(fd, VIDIOC_ENUM_FRAMEINTERVALS, ib):
                            break
                        ityp, num, den = struct.unpack_from("<III", ib, 16)
                        if ityp == V4L2_FRMIVAL_TYPE_DISCRETE and num:
                            fps_list.append(round(den / num, 1))
                        k += 1
                    sizes[(w, h)] = fps_list
                j += 1
            out[fourcc_str(pix)] = sizes
            i += 1
    finally:
        os.close(fd)
    return out


def try_stream(dev: str, fourcc: str = "MJPG", width: int = 640, height: int = 480) -> int:
    """Versucht einen echten Stream-Start und gibt errno zurück (0 = ok)."""
    try:
        fd = os.open(dev, os.O_RDWR | os.O_NONBLOCK)
    except OSError as e:
        return e.errno
    try:
        fmt = bytearray(208)
        struct.pack_into("<I", fmt, 0, V4L2_BUF_TYPE_VIDEO_CAPTURE)
        struct.pack_into("<IIII", fmt, 8, width, height, fourcc_int(fourcc), 1)
        err = _ioctl(fd, VIDIOC_S_FMT, fmt)
        if err:
            return err
        req = bytearray(20)
        struct.pack_into("<III", req, 0, 2, V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_MEMORY_MMAP)
        err = _ioctl(fd, VIDIOC_REQBUFS, req)
        if err:
            return err
        qb = bytearray(88)
        struct.pack_into("<I", qb, 0, 0)                               # index
        struct.pack_into("<I", qb, 4, V4L2_BUF_TYPE_VIDEO_CAPTURE)     # type
        struct.pack_into("<I", qb, 60, V4L2_MEMORY_MMAP)               # memory
        _ioctl(fd, VIDIOC_QBUF, qb)
        err = _ioctl(fd, VIDIOC_STREAMON, struct.pack("<i", V4L2_BUF_TYPE_VIDEO_CAPTURE))
        _ioctl(fd, VIDIOC_STREAMOFF, struct.pack("<i", V4L2_BUF_TYPE_VIDEO_CAPTURE))
        struct.pack_into("<III", req, 0, 0, V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_MEMORY_MMAP)
        _ioctl(fd, VIDIOC_REQBUFS, req)
        return err
    finally:
        os.close(fd)


def errno_text(err: int) -> str:
    if err == 0:
        return "ok"
    name = errno.errorcode.get(err, str(err))
    hint = {
        errno.EBUSY: "Kamera von anderem Programm belegt",
        errno.ENOSPC: "USB-Bandbreite des Busses erschöpft",
        errno.ENODEV: "Gerät verschwunden",
        errno.EACCES: "keine Rechte (Gruppe video?)",
        errno.EIO: "E/A-Fehler (Kabel/Hub?)",
    }.get(err, os.strerror(err))
    return f"{name}: {hint}"


if __name__ == "__main__":
    import sys
    for d in sys.argv[1:] or ["/dev/video0"]:
        print(d, query_cap(d))
        for fcc, sizes in enum_formats(d).items():
            for (w, h), fps in sizes.items():
                print(f"  {fcc} {w}x{h} @ {fps}")
        print("  Stream-Test:", errno_text(try_stream(d)))
