# multicam – USB-Kamera-Test mit USB-Diagnose

Zeigt die Bilder aller angeschlossenen USB-Kameras gleichzeitig (MJPEG) und blendet darunter ein:

* **USB-Bandbreite**: je Kamera die reservierte Isochron-Bandbreite (Alt-Setting) und die tatsächlich
  gemessene Bilddatenrate, je Bus die Summe gegen das 80-%-Isochron-Budget.
* **Strom**: Hub-Typ (selbst-/busversorgt), deklarierter Maximalstrom (bMaxPower) je Gerät und Summe
  je Hub, unter Linux zusätzlich Port-Zustand und Überstrom-Zähler.
* **Verbindungs-Diagnose**: Trennungen und Neu-Erkennungen von Hub und Kameras, Speed-Fallback
  (nur 12 statt 480 Mbit/s), Kernel-/System-Log-Auswertung (Enumerationsfehler, Resets, EMI,
  Fehlercodes -71/-110/-19 …), Stream-Gesundheit (defekte MJPEG-Frames, Bildlücken, Neustarts) und
  eine Bewertung, ob der Fehler **vor** dem Hub (Verlängerung, PC-Port, Netzteil) oder **hinter**
  dem Hub (Kamerakabel, Port) liegt.

Ein einzelnes Binary (ca. 11 MB), Rust, keine Installation. Linux, Windows, macOS.

## Download

Jeder Push baut über GitHub Actions (`.github/workflows/build.yml`) Binaries für
Linux x86_64, Windows x86_64, macOS arm64 und macOS x86_64 (Reiter *Actions* -> Lauf -> *Artifacts*).
Ein Tag `v1.2.3` erzeugt zusätzlich ein GitHub-Release mit allen vier Dateien.

* **Linux**: `chmod +x multicam-linux-x86_64`. Kamera-Zugriff braucht die Gruppe `video`,
  Kernel-Log die Gruppe `adm` (oder `sudo`).
* **Windows**: `multicam-windows-x86_64.exe` per Doppelklick oder aus einer Eingabeaufforderung starten.
  Die C-Laufzeit ist statisch eingebunden, es wird kein „Visual C++ Redistributable“ benötigt.
  Bei einem Fehler bleibt das Konsolenfenster offen, bis die Eingabetaste gedrückt wird.
* **macOS**: Binary ist nicht signiert: einmal `xattr -d com.apple.quarantine multicam-macos-*`,
  dann aus dem Terminal starten; macOS fragt nach der Kamera-Berechtigung.

## Bedienung

```text
multicam                              # alle USB-Kameras außer der Ausschlussliste (30c9:0050 = interne Laptop-Kamera)
multicam --list                       # nur Geräte und Kameras auflisten
multicam --width 1280 --height 720
multicam --devices /dev/video4 /dev/video6      # Linux
multicam --devices 0 1 2                        # Windows/macOS: Kamera-Index
multicam --include-all                # Ausschlussliste ignorieren, auch Nicht-USB-Kameras
multicam --log /pfad/kunde.log        # Protokoll an anderen Ort (Standard: neben dem Programm)
multicam --no-log                     # ohne Protokolldatei
multicam --headless                   # ohne Fenster, z. B. beim Kunden über Nacht
multicam --duration 30                # nach 30 s automatisch beenden
```

Beenden mit `q`, `Esc` oder Fenster schließen (Headless: Strg+C).

**Hot-Plug:** Das Programm kann vor dem Anstecken gestartet werden. Hubs und Kameras, die später
kommen, werden als `USB ERSCHIENEN` protokolliert, Kameras bekommen automatisch eine Kachel und
werden mit überwacht (`KAMERA NEU`). Verschwindet ein Gerät, steht `USB VERSCHWUNDEN` bzw.
`TRENNUNG` mit Sekundenstempel im Protokoll. Die Zeile „USB jetzt vorhanden“ in der Diagnose zeigt
jederzeit alle externen Hubs und Videogeräte, die der Rechner gerade sieht – also auch einen Hub
ohne Kameras.

**Protokoll:** Bei jedem Start entsteht automatisch `multicam_<Datum>_<Uhrzeit>.log` im Ordner der
ausführbaren Datei (falls dort nicht schreibbar: Arbeitsverzeichnis, Benutzerordner, Temp). Diese eine
Datei enthält alles, was man vom Kunden braucht: Gerätelisten, Umgebung (Betriebssystem, USB-Controller,
Firmware, Seriennummern, Alt-Settings), zeitgestempelte Ereignisse (Trennungen, Resets, System-Log),
Statuszeilen alle 10 s und am Ende den vollständigen Diagnosebericht mit Zählern und Checkliste.
Der Pfad wird beim Start und beim Beenden auf der Konsole ausgegeben. `--report datei.txt` legt den
Bericht zusätzlich separat ab.

Hinweis zu Windows-Ereignissen: „requires further installation“ (Kernel-PnP 411/430) ist ein normaler
Zwischenschritt der Treibereinrichtung direkt nach dem Anstecken und wird als *install* (kein Fehler)
geführt. Echte Enumerationsfehler erkennt man an Pseudo-Geräten wie `VID_0000&PID_0002`,
`DEVICE_DESCRIPTOR_FAILURE` oder „Unbekanntes USB-Gerät“; diese zählen als *enum_fehler*.
Schnittstellen zusammengesetzter Geräte (`MI_00`) werden nicht doppelt gezählt.

Hinweis zu Windows-Kamerafehlern: „Hardware MFT failed to start streaming due to lack of hardware
resources“ (MF_E_HW_MFT_FAILED_START_STREAMING) ist die Windows-Meldung für einen verweigerten
Stream-Start. Ursachen: eine andere App benutzt die Kamera (das Programm nennt sie, aus der Windows-
Kameranutzungsliste), die USB-Bandbreite reicht nicht (Windows-Pendant zu ENOSPC) oder die Kamera
reagiert nach Standby/Störung nicht mehr (aus- und einstecken). Nach Fehlzyklen wartet das Programm
1 bis 10 s vor dem nächsten Versuch und meldet nur den 1., 2., 3., 5. und jeden 10. Abbruch.

## Was die Plattformen liefern

| Merkmal | Linux | Windows | macOS |
|---|---|---|---|
| Kamerabilder, MJPEG, gemessene Datenrate | ja (V4L2) | ja (Media Foundation) | ja (AVFoundation) |
| USB-Topologie, Geschwindigkeit, bMaxPower, Alt-Settings (libusb) | ja | ja | ja |
| Aktiv reservierte Isochron-Bandbreite | ja (sysfs) | nur Maximum laut Deskriptor | nur Maximum laut Deskriptor |
| Trennungen/Neu-Erkennungen (USB-Poller) | ja, 1 s | ja, 2 s | ja, 1 s |
| Port-Zustand, Überstrom-Zähler, Autosuspend | ja | nein | nein |
| System-Log | journalctl seit Boot + live | Kernel-PnP-Konfigurationslog + USB-Warnungen/-Fehler im System-Log (alle 10 s) | `log show/stream` (Kernel, USB) |
| Zuordnung Kamera -> USB-Gerät | exakt (sysfs) | über VID/PID und Seriennummer | über Location-ID |

Windows- und macOS-Pfade sind implementiert, aber nur Linux wurde auf echter Hardware getestet.

## Selbst bauen

```bash
cargo build --release            # Rust stable; Linux: siehe apt-Pakete im Workflow
./target/release/multicam --list
```

## Warum erkennt ein Kunde die Kameras mit 3 m Verlängerung nur abwechselnd?

Typische Ursachen, die das Programm sichtbar macht:

1. **Spannungsabfall**: Hub ohne Netzteil oder dünne Verlängerung. 3 Kameras × 500 mA über 3 m
   dünnes Kabel lässt die 5 V einbrechen, Kameras resetten. Symptom: alle Kameras fallen zugleich aus,
   der Hub selbst wird neu erkannt, Fehler -110/-71. Bewertung im Programm: „Fehler VOR dem Hub“.
2. **Signalqualität**: 3 m Verlängerung + Hub-Kabel + interne Verkabelung von Front-Ports liegt
   nahe der 5-m-Grenze; billige Kabel ohne Schirm schaffen keinen sauberen High-Speed-Handshake.
   Symptom: Enumerationsfehler, `device descriptor read/64, error -71`, Speed-Fallback auf 12 Mbit/s,
   defekte MJPEG-Frames.
3. **Energieverwaltung**: Autosuspend von Hub/Kameras, von dem sich billige Hubs nicht sauber erholen.
   Symptom: Ausfälle nach Leerlaufphasen; Abhilfe `power/control = on` bzw. Energieverwaltung im
   Geräte-Manager.
4. **EMI**: Kabel neben Motoren, Frequenzumrichtern, Schaltnetzteilen. Symptom: sporadische
   Trennungen, Kernel-Meldung `disabled by hub (EMI?)`.
5. **Anderer USB-Controller/BIOS**: Was an einem PC noch gerade geht, kippt an einem anderen
   Controller mit anderem Timing. Der Bericht listet Controller, Kernel/OS und Firmware zum Vergleich.
6. **Namenswechsel statt Ausfall**: Kameras ohne Seriennummer bekommen nach jeder Neu-Erkennung eine
   andere Nummer. Software, die auf `/dev/video4` oder Index 0 festnagelt, „sieht“ die Kamera nicht mehr.

Vorgehen beim Kunden: Programm starten (bei Bedarf `--headless` für Stunden laufen lassen), danach die
entstandene `multicam_*.log` aus dem Programmordner schicken lassen und mit demselben Aufbau am eigenen
PC vergleichen.

## Kabelprüfung mit dem Multimeter (Wareneingang)

Befund vom 19.12.2026: Zwei 3-m-Verlängerungen einer Charge hatten 1,1 Ω je Ader (entspricht
30 AWG, Sollwert < 0,4 Ω) und **keinen Schirmdurchgang** zwischen den Steckerhülsen. Ungeschirmte
Kabel sind nach USB-2.0-Spezifikation nur für Low-Speed (Maus, Tastatur) zulässig. Ob so ein Kabel
mit High-Speed-Geräten läuft, hängt vom Host-Controller, von Störungen am Standort und von der
Exemplarstreuung ab: ein Kabel der Charge lief, das baugleiche zweite nicht, am Linux-Laptop liefen
beide. Genau dieses Verhalten erzeugt beim Kunden das wechselnde Erkennen der Kameras.

| Messung am losen Kabel | Sollwert | Bedeutung bei Abweichung |
|---|---|---|
| Steckerhülse zu Buchsenhülse | < 1 Ω | kein Schirm -> High-Speed unzuverlässig, EMI-anfällig |
| Jede Ader Pin zu Pin (3 m) | < 0,4 Ω | zu dünn -> Spannung am Hub bricht unter Last ein |
| Pin 1 (VBUS) gegen Pin 4 (GND) | > 1 MΩ | Leck/Kurzschluss -> Port schaltet ab |

Zusätzlich mechanisch prüfen: Der Stecker muss bis zum Anschlag in die PC-Buchse gehen. Bei dem
defekten Exemplar lief das Kabel wieder, sobald die dicken, elektrisch nicht angebundenen
Metallhülsen der Stecker entfernt waren: Die Hülse hatte an der Gehäuseblende angestoßen, der Stecker
saß 1 bis 2 mm zu kurz, nur die längeren Stromkontakte hatten Kontakt. Am Laptop mit bündigen
Buchsen fiel das nicht auf.

Im gesteckten Zustand nie den Widerstand messen, sondern die Spannung an der Kabelbuchse
(Pin 1 gegen Pin 4, DC): 4,75 bis 5,25 V, unter Last mit laufenden Kameras nicht unter 4,5 V.

## Befund an diesem Aufbau (19.12.2026)

3 identische USB-2.0-Kameras an einem Hub auf einem Bus: jede Kamera reserviert beim Stream-Start das
Isochron-Alt-Setting mit 3x1020 Byte je 125 µs = 195,8 Mbit/s, unabhängig vom Format. Zwei passen
ins Budget (80 % von 480 Mbit/s), die dritte scheitert mit `ENOSPC` („Not enough bandwidth for
altsetting 3“). Die Bilddaten selbst sind nur ~3 Mbit/s je Kamera; entscheidend ist, was die
Kamera-Firmware als `dwMaxPayloadTransferSize` meldet. Abhilfe: eine Kamera an den zweiten
USB-Controller des Rechners, oder Kameras, die bei MJPEG eine kleinere Reservierung anmelden.

## Verzeichnis

| Pfad | Inhalt |
|---|---|
| `src/main.rs` | Kommandozeile, Start, Headless-Modus, Abschlussbericht |
| `src/camera.rs` | Kamera-Erkennung, Zuordnung zu USB-Geräten, Aufnahme-Thread mit Statistik |
| `src/usb.rs` | USB-Topologie (libusb), Alt-Settings, Linux-sysfs, Stabilitäts-Poller, Bewertung |
| `src/syslog.rs` | Kernel-/System-Log je Plattform |
| `src/diag.rs` | Protokoll, Textpanels, Umgebungsbericht, Diagnosebericht, Checkliste |
| `src/gui.rs` | Fenster (eframe/egui) |
| `prototype_python/` | Erster Prototyp (Python/OpenCV/Tk, nur Linux), mit eigener README |
