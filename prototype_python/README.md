# USB-Kamera-Test (mehrere Kameras gleichzeitig)

Zeigt die Bilder aller angeschlossenen USB-Kameras gleichzeitig an und blendet
darunter die USB-Bus-Bandbreite sowie die Stromdaten des Hubs ein.

## Start

```bash
python3 multicam.py                       # alle USB-Kameras außer der internen Laptop-Kamera
python3 multicam.py --width 1280 --height 720
python3 multicam.py --devices /dev/video4 /dev/video6 /dev/video8
python3 multicam.py --include-all         # interne Kamera (30c9:0050) mit anzeigen
sudo -E python3 multicam.py               # zusätzlich echte Bus-Messung per usbmon
```

Beenden mit `q` oder `Esc`. Für Tests: `--duration 10 --snapshot bild.png`.

Benötigt: Python 3, OpenCV (`cv2`), Pillow, Tkinter. Keine weiteren Pakete.

## Dateien

| Datei | Zweck |
|---|---|
| `multicam.py` | GUI, ein Thread pro Kamera, MJPEG wird erzwungen und roh gelesen (echte Datenrate) |
| `v4l2probe.py` | Kleine V4L2-ioctl-Hilfen: Capture-Knoten erkennen, Formate auflisten, Stream-Start testen (liefert errno: EBUSY = belegt, ENOSPC = Bandbreite) |
| `usbdesc.py` | Liest rohe USB-Deskriptoren aus sysfs und berechnet die reservierte Isochron-Bandbreite (ohne Root) |

## Was angezeigt wird, und wie belastbar es ist

* **Bild-Datenrate je Kamera**: gemessen (Bytes der MJPEG-Frames).
* **Reservierte Isochron-Bandbreite**: aus dem aktiven USB-Alt-Setting berechnet. Das ist
  der Wert, der beim Stream-Start knapp wird, nicht die Bilddatenrate.
* **Strom**: Linux kann den tatsächlichen Strom eines USB-Hubs nicht messen. Angezeigt werden
  der deklarierte Maximalstrom je Gerät (`bMaxPower`), die Summe je Hub, ob der Hub
  selbstversorgt ist, und der Überstrom-Zähler je Port. Für echte Werte ein
  USB-Strommessgerät zwischen Host und Hub stecken.

## Befund dieses Aufbaus (19.12.2026)

* 3x `0c45:64ab Integrated Camera` am Hub `3-2` (214b:7260, selbstversorgt), Bus 3 = USB 2.0.
* Jede Kamera verlangt beim Stream-Start, auch bei MJPEG, Alt-Setting 3 = 3x1020 Byte je
  125 µs = **195,8 Mbit/s**. Zwei Kameras passen in das Isochron-Budget (80 % von 480 Mbit/s),
  die dritte scheitert mit `ENOSPC` („Not enough bandwidth for altsetting 3“ im Kernel-Log).
* Die Kameras bieten nur MJPG 640x480/1280x720 @ 60 fps und YUYV 640x480 @ 30 / 1280x720 @ 10
  an; fps-Vorgaben werden ignoriert. Tatsächlich geliefert werden ~17 fps.
* Der uvcvideo-Quirk `FIX_BANDWIDTH` (0x80) hilft nicht: Er greift im Kernel 6.8 nur bei
  unkomprimierten Formaten, und auch dort landet VGA@30 wieder bei Alt-Setting 3.
* Abhilfe: eine Kamera an einen Port des zweiten USB-Controllers (Bus 1) stecken, mit
  `lsusb -t` prüfen. Ein USB-3.0-Hub hilft nicht, USB-2.0-Geräte laufen weiter über den
  USB-2.0-Teil desselben Controllers.
* Wenn eine Kamera „belegt“ ist, obwohl kein Programm läuft: pipewire hält manchmal einen
  Kameraknoten im Fehlerzustand offen. `systemctl --user restart wireplumber pipewire pipewire-pulse`
  gibt ihn frei.
