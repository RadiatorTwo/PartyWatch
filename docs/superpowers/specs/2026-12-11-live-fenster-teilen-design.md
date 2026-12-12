# PartyWatch: Live-Modus – Fenster und Anwendungston teilen

Stand: 2026-12-11

## Ziel und Warum

Heute teilt PartyWatch nur Videodateien von der Festplatte. Typischer Wunsch: Ein Video läuft im Browser (YouTube, ein anderer Stream), und die Runde soll es gemeinsam sehen.

Neu: Der Host wählt ein Fenster (typisch: Browser). PartyWatch nimmt das Bild dieses Fensters und **nur den Ton dieser Anwendung** auf, nicht den System-Ton. Beides geht live an alle Zuschauer. Zuschauer sehen den Strom in mpv.

Der Nutzer hat eine URL-Lösung (mpv + yt-dlp) ausdrücklich verworfen. Ziel ist das Abgreifen beliebiger Anwendungen.

**Typische Runde:** Host plus 2 bis 4 Zuschauer. Der Host-Upload reicht für Bitrate × Zuschauer.

**Erfolg:**
- Browser-Video in 1080p bei 30 fps kommt flüssig bei 2 bis 4 Zuschauern an.
- Zuschauer liegen etwa 3 bis 5 Sekunden hinter dem Host. Das ist ein Richtwert, keine harte Grenze: flüssiges Bild ist wichtiger als geringe Verzögerung. **(Nutzer)**
- Zuschauer mit Direktverbindung sind der Normalfall. Über Relay verbundene Zuschauer sind best effort. **(Nutzer)**
- Bild und Ton bleiben über 2 Stunden synchron, ohne Drift.
- Ton anderer Anwendungen (Discord, Spiele, Systemklänge) ist nie zu hören.
- Ohne Hardware-Encoder funktioniert es trotzdem (Software-Encoder).

## Ziele

- Neuer Host-Modus "Fenster teilen" neben "Datei teilen".
- Fensterauswahl in der PartyWatch-GUI.
- Bild-Capture des gewählten Fensters, Ton-Capture des zugehörigen Prozessbaums.
- Kodierung nativ unter Windows (Media Foundation), keine Zusatz-Binaries.
- Live-Übertragung über die bestehende iroh-Verbindung, direkt Host → jeder Zuschauer.
- Wiedergabe bei Zuschauern in mpv, wie bisher gestartet und gesteuert.
- Beitritt per Raum-Code wie heute. Später beitretende Zuschauer steigen sofort ein.

## Nicht-Ziele (vorerst)

- Vorausladen, Seek, Pause oder sonstige Steuerung durch Zuschauer. Der Strom läuft einfach.
- Weiterreichen des Live-Stroms unter Zuschauern (Swarm). Host sendet direkt an jeden.
- Ton nur eines einzelnen Browser-Tabs. Alle Tabs des Browsers sind hörbar.
- Live-Modus für den Host in der CLI. Die CLI kann aber einem Live-Raum beitreten (siehe unten).
- Andere Plattformen als Windows für den Host. Zuschauer brauchen kein Windows-Feature außer mpv.
- DRM-geschützte Inhalte (Netflix, Disney+, Prime). Diese erscheinen im Capture schwarz; das ist hinzunehmen.
- Kompatibilität mit Version 1.0.0. Alle Teilnehmer brauchen die neue Version.
- Ganzer Bildschirm oder Monitor als Quelle.

## Anti-Ziele

- Kein System-Ton und kein Ton fremder Anwendungen im Strom.
- Kein `ffmpeg.exe` oder andere externe Encoder. Der Nutzer hat Weg "ffmpeg" verworfen, weil Hardwarebeschleunigung dort Probleme machen kann.
- Kein eigener Server. Erlaubt bleibt nur, was iroh mit Preset `N0` nutzt.
- Zuschauer brauchen weiterhin keine Konfiguration.
- Der bestehende Datei-Modus darf sich nicht verschlechtern.

## Ansätze (betrachtet)

- **A) URL teilen (mpv + yt-dlp).** Jeder streamt selbst, Sync wie heute. Vom Nutzer verworfen: Ziel ist Abgreifen beliebiger Anwendungen.
- **B) Capture in Rust, Encoding mit gebündeltem `ffmpeg.exe`.** Wenig eigener Code, robuste Encoder. Aber Zip 80 bis 100 MB größer, Rohbilder per Pipe kosten CPU. Vom Nutzer verworfen: Hardwarebeschleunigung über ffmpeg kann Probleme machen, lieber gleich nativ.
- **C) Alles nativ in Rust (gewählt).** Capture über `Windows.Graphics.Capture` und WASAPI Process Loopback, Encoding über Media Foundation, MPEG-TS-Muxing selbst gebaut. Mehr Code, dafür keine Zusatzdatei, Frames bleiben bei Hardware-Encoding auf der GPU.
- Verworfen ohne Wahl: ffmpeg allein (`gdigrab`). Kann keinen Ton pro Prozess, hardwarebeschleunigte Browserfenster bleiben oft schwarz.

Der Nutzer hat C gewählt.

## Entscheidungen

Markierung: **(Nutzer)** = vom Nutzer entschieden. **(Vorschlag)** = mein Vorschlag, dem Nutzer genannt, nicht widersprochen. **(Builder-Wahl)** = beim Schreiben festgelegt, darf der Builder mit Begründung ändern.

### Plattform und Abhängigkeiten

- Host-Live-Modus nur unter Windows 10 2004 (Build 19041) oder neuer. Process Loopback braucht diese Version. **(Vorschlag)**
- Neue Abhängigkeit: Crate `windows` (WinRT + COM), nur unter `cfg(windows)`. Bestehendes `windows-sys` bleibt für den Datei-Cache. **(Builder-Wahl)**
- Auf anderen Plattformen und auf älterem Windows ist der Button "Fenster teilen" deaktiviert, mit Hinweistext.

### Quelle wählen

- Eigene Fensterliste in der egui-GUI, kein System-Picker. Einträge: Fenstertitel und Prozessname, nur sichtbare Top-Level-Fenster mit Titel, ohne PartyWatch und mpv selbst. Aktualisieren-Knopf. **(Builder-Wahl)**
- Aus dem Fenster-Handle (`HWND`) wird die Prozess-ID (`GetWindowThreadProcessId`) bestimmt.
- Fenster von `explorer.exe` werden nicht angeboten. Grund: der Prozessbaum von `explorer.exe` enthält jedes daraus gestartete Programm (Discord, Spiele), deren Ton gegen das Anti-Ziel verstoßen würde. **(Builder-Wahl)**
- Store-Apps: Das Fenster gehört `ApplicationFrameHost.exe`. Für den Ton wird die PID des eingebetteten App-Fensters (Kindfenster `Windows.UI.Core.CoreWindow`) genommen. Findet sich keines, wird der Eintrag nicht angeboten. **(Builder-Wahl)**

### Bild-Capture

- `Windows.Graphics.Capture` über `IGraphicsCaptureItemInterop::CreateForWindow`, Frame-Pool mit D3D11-Gerät.
- Mauszeiger nicht mit aufnehmen (`IsCursorCaptureEnabled = false`). **(Builder-Wahl)**
- Gelber Capture-Rahmen: unter Windows 11 abschalten (`IsBorderRequired = false`), unter Windows 10 bleibt er. **(Builder-Wahl)**
- Ausgabe mit konstanter Bildrate 30 fps. Kommt kein neues Frame (statisches Bild, Video pausiert), wird das letzte wiederholt. Grund: mpv und der Encoder bekommen einen gleichmäßigen Strom; der Strom stockt nie. **(Vorschlag)**
- Ausgabegröße wird beim Start festgelegt: Fenster-Clientbereich, skaliert auf höchstens 1920×1080, Seitenverhältnis erhalten, gerade Pixelzahlen. Ändert der Host danach die Fenstergröße, wird in die feste Ausgabegröße skaliert, mit schwarzen Rändern. **(Builder-Wahl)**
- Skalierung und Umwandlung BGRA → NV12 auf der GPU (D3D11 Video Processor). **(Builder-Wahl)**
- Fenster minimiert: letztes Bild bleibt stehen, Ton läuft weiter. Fenster geschlossen: Sitzung endet für alle mit Meldung.

### Ton-Capture

- WASAPI Process Loopback: `ActivateAudioInterfaceAsync` mit `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, Ziel-PID des Fensters, Modus `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`. **(Nutzer: nur Anwendungston; Technik: Vorschlag)**
- Der Prozessbaum enthält bei Chrome, Edge und Firefox den Audio-Kindprozess. Folge: alle Tabs des Browsers sind hörbar. Das ist dem Nutzer genannt.
- Format: 48 kHz, Stereo. Liefert der Prozess keinen Ton (Stille, keine Pakete), wird Stille eingefügt, damit die Tonspur lückenlos bleibt. **(Vorschlag)**

### Zeitbasis und Synchronität

- Bild und Ton bekommen Zeitstempel aus derselben Uhr (QPC): Frame-`SystemRelativeTime` bzw. QPC-Position aus `IAudioCaptureClient::GetBuffer`. PTS = QPC − Startzeit. **(Builder-Wahl)**
- Ziel: Bild und Ton beim Zuschauer innerhalb ±100 ms. Kein Drift über 2 Stunden.

### Kodierung

- Video: H.264 über Media Foundation. Zuerst Hardware-MFT (`MFTEnumEx` mit `MFT_ENUM_FLAG_HARDWARE`, mit DXGI Device Manager, Frames bleiben auf der GPU). Fehlt er oder schlägt Start oder Lauf fehl: automatischer Wechsel auf den Software-Encoder von Windows. **(Vorschlag, Nutzer hat ihn gehört)**
- Hardware: 1080p (bzw. Ausgabegröße), 30 fps, etwa 6 Mbit/s, konstante Bitrate, Low-Latency-Modus, keine B-Frames. **(Vorschlag)**
- Feste Bitrate, keine Anpassung an langsame Zuschauer während der Sitzung. **(Nutzer)**
- Software-Fallback: auf höchstens 1280×720 reduziert, etwa 4 Mbit/s, damit die CPU mitkommt. **(Builder-Wahl)**
- Keyframe alle 2 Sekunden. Grund: neue Zuschauer steigen schnell ein, und nach Paketverlust erholt sich das Bild schnell. **(Vorschlag)**
- Ton: AAC-LC über den Media-Foundation-AAC-Encoder, 48 kHz Stereo, 160 kbit/s, ADTS. Grund: in Windows enthalten, keine C-Abhängigkeit (Opus bräuchte libopus). **(Builder-Wahl)**
- Host-GUI zeigt, welcher Encoder läuft (Hardware oder Software).

### Muxing

- Eigener minimaler MPEG-TS-Muxer: PAT, PMT, PES für H.264 (Annex B, SPS/PPS vor jedem Keyframe) und AAC (ADTS), PCR auf der Video-PID. Grund: Media Foundation hat keinen TS-Sink, TS ist für Live-Ströme in mpv robust und erlaubt Einstieg an jedem Keyframe. **(Builder-Wahl)**
- Unit-Tests für den Muxer (Paketgröße 188, Continuity Counter, PAT/PMT-Inhalt, PES-Zeitstempel).

### Protokoll

- Neue ALPN `partywatch/4`.
- `Info` sagt, welcher Modus läuft: Datei (Name, Größe wie heute) oder Live (Anzeigename = Fenstertitel). Der Client entscheidet danach, welchen Pfad er nimmt. **(Builder-Wahl, Form offen)**
- Live: Der Host öffnet nach dem Beitritt pro Zuschauer einen unidirektionalen Stream und schreibt TS-Daten in Rahmen fester Obergrenze. Der Strom beginnt mit PAT/PMT und dem letzten Keyframe, den der Host im Speicher hält (aktuelle GOP). Grund: später Beitretende sehen sofort ein Bild. **(Builder-Wahl)**
- Langsamer Zuschauer: Pro Zuschauer eine begrenzte Warteschlange (etwa 3 Sekunden). Läuft sie voll, verwirft der Host Daten bis zum nächsten Keyframe. Andere Zuschauer bleiben unberührt. Die Größe darf großzügig sein, weil flüssiges Bild vor geringer Verzögerung geht. **(Vorschlag, Nutzer bestätigt Richtung)**
- Im Live-Modus entfallen für die Verbindung: `Have`-Streams, Piece-Anfragen, Swarm. Zuschauer verbinden sich nicht untereinander. `Ctl::State` und `Request::Pause` werden nicht genutzt.
- Der Steuer-Stream (`Open::Control`) bleibt auch im Live-Modus. Darüber laufen Sitzungsende und eine Live-Statusmeldung des Hosts (Auflösung, fps, Encoder Hardware/Software, Zahl der Zuschauer). Form der Nachricht offen. **(Builder-Wahl)**
- Datei-Modus bleibt unverändert, nur die ALPN-Version steigt.

### Zuschauer-Seite

- Der Client nimmt den Live-Strom an und reicht ihn über den bestehenden lokalen HTTP-Server (`axum`, `127.0.0.1`) als endlose Antwort ohne Länge an mpv. **(Builder-Wahl; Alternative stdin, falls einfacher)**
- mpv-Start im Live-Modus: keine `--pause`, kleiner Cache (Ziel 1 bis 2 Sekunden Puffer), TS-Demuxer erzwingen, `--hwdec=auto-safe`, Titel = Fenstertitel des Hosts. Genaue Optionen stimmt der Builder ab. **(Builder-Wahl)**
- Pausiert der Zuschauer in mpv lokal, gibt es keine Rückmeldung an den Host. Beim Fortsetzen springt mpv an das Live-Ende, damit der Abstand nicht wächst. **(Builder-Wahl)**
- Kein Positions-Sync über `Ctl::State`. Alle liegen etwa gleich weit hinter dem Host, weil der Strom live ist.
- Verbindung zum Host weg oder Host beendet: Meldung, mpv schließt wie heute.
- Die CLI kann einem Live-Raum beitreten, weil sie denselben Client-Code nutzt.

### Host-Seite und GUI

- Startseite: zweiter Knopf "Fenster teilen" neben "Datei wählen". Danach Fensterliste, Auswahl, Start.
- Host startet im Live-Modus **kein** mpv. Der Host schaut im Browser selbst und steuert dort Pause und Spulen. **(Nutzer)**
- "Teilen beenden" schließt den Raum für alle, wie heute beim Datei-Host. Kein Wechsel des Fensters oder des Modus innerhalb einer Sitzung. `Info` bleibt eine einmalige Entscheidung beim Beitritt. **(Builder-Wahl)**
- Der Schalter "Zuschauer dürfen pausieren" wird im Live-Modus ausgeblendet.

### Verbindungsanzeige

Vorhandene Anzeige wird übernommen: Verbindungsart und Laufzeit (`Direkt · 12 ms` / `Relay · 48 ms`, `src/gui/stats.rs`) und Rate pro Verbindung. Neu im Live-Modus: **(Vorschlag, Nutzer hat Anzeige verlangt)**

- **Rückstand** (Host, pro Zuschauer): Sekunden Daten in der Warteschlange dieses Zuschauers.
- **Aussetzer** (Host pro Zuschauer, Zuschauer für sich): Zahl der Male, in denen Daten bis zum nächsten Keyframe verworfen wurden. Der Zuschauer erfährt die Zahl über die Live-Statusmeldung oder zählt Lücken selbst (Builder-Wahl).
- **Puffer** (Zuschauer): Sekunden im mpv-Cache (`demuxer-cache-duration`).
- Ab dem ersten Aussetzer wird die Zeile gelb, mit Hinweis "Verbindung zu langsam".

Host-Ansicht:

```
Teilt: "YouTube – Mozilla Firefox"   1920×1080 · 30 fps · Hardware (NVENC)
Raum-Code  ABCD-EFGH

Zuschauer
  Anna    Direkt · 12 ms    ↑ 6,1 Mbit/s   Rückstand 0,2 s
  Ben     Relay · 48 ms     ↑ 4,8 Mbit/s   Rückstand 2,1 s   ⚠ 3 Aussetzer
                                                    [ Teilen beenden ]
```

Zuschauer-Ansicht:

```
Live: "YouTube – Mozilla Firefox"   1920×1080 · Hardware
Host      Direkt · 12 ms    ↓ 6,1 Mbit/s
Puffer    1,4 s             Aussetzer 0
3 Zuschauer
```
- Gestaltung folgt dem bestehenden Redesign (Theme, Widgets in `src/gui/`).

### Fehlerfälle

- Capture oder Ton lässt sich nicht starten (Windows zu alt, Fenster weg, Rechte): Meldung in der GUI, Host bleibt auf der Startseite.
- Hardware-Encoder fällt während der Sitzung aus: Wechsel auf Software, neuer Keyframe, Sitzung läuft weiter. Zuschauer sehen einen kurzen Sprung. Ändert sich dabei die Auflösung (auf 720p), muss mpv das verkraften; neue PAT/PMT werden nicht nötig, SPS ändert sich. **(Builder-Wahl)**

## Was beim Builder liegt

- Modul-Aufteilung (Vorschlag: `src/live/` mit `capture.rs`, `audio.rs`, `encode.rs`, `ts.rs`, `stream.rs`).
- Genaue Media-Foundation-Attribute, Auswahl des Hardware-MFT bei mehreren GPUs.
- Rahmenformat auf dem Live-Stream, Größe der Warteschlange, mpv-Optionen.
- Form der `Info`-Erweiterung.
- Teststrategie für Capture und Encoder (diese brauchen echte Hardware). Hinweis: In Tests keine Dateien des Nutzers abspielen und keine mpv-Fenster öffnen, ohne zu fragen. Synthetische Testbilder und Testtöne sind in Ordnung.
