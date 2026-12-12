# PartyWatch

Gemeinsam Filme schauen über das Internet, ohne eigenen Server. Ein Host spielt eine lokale Videodatei ab, Freunde schauen synchron mit.

## Installation (Windows)

1. `PartyWatch-vX.Y.Z-windows-x64.zip` vom [neuesten Release](https://github.com/RadiatorTwo/PartyWatch/releases/latest) entpacken. mpv liegt schon im Unterordner `mpv\`.
2. `partywatch.exe` starten.

PartyWatch sucht mpv in dieser Reihenfolge: Umgebungsvariable `PARTYWATCH_MPV`, `mpv\mpv.exe` neben dem Programm, `mpv.exe` neben dem Programm, `mpv` im `PATH`.

Das mitgelieferte mpv ist ein unveränderter Build von [shinchiro/mpv-winbuild-cmake](https://github.com/shinchiro/mpv-winbuild-cmake) und steht unter der GPL (Lizenz und Quellen in `mpv\`).

## Benutzung

**Film teilen:** "Film auswählen…" klicken, Datei wählen. Es erscheint ein Code wie `K7QM-2XPA`. Den Code an die Freunde schicken oder vorlesen. Starten und springen nur im mpv-Fenster des Hosts – alle anderen folgen. Zuschauer dürfen im eigenen mpv-Fenster für alle pausieren und fortsetzen; der Host kann das mit "Zuschauer dürfen pausieren" sperren (CLI: `--no-viewer-pause`) und hat mit seinem mpv-Fenster immer das letzte Wort.

**Beitreten:** Code eintippen (Groß-/Kleinschreibung und Bindestrich egal), "Beitreten" klicken.

Das Fenster zeigt pro Verbindung, ob sie **direkt** oder über ein **Relay** läuft, den Ping und die Übertragungsrate. Der Host sieht, was er an jeden Zuschauer sendet; ein Zuschauer sieht, was er vom Host und von den anderen Zuschauern lädt und an sie sendet. Falls ein Code nicht gefunden wird: Der Host kann mit "Ticket kopieren" ein langes Ticket weitergeben, das ebenfalls ins Code-Feld passt.

## Fenster teilen (Live)

Statt einer Datei kann der Host ein Programmfenster live übertragen, z. B. einen Browser mit einem Stream. Voraussetzung: Windows 10 ab Version 2004.

**Teilen:** Auf der Startseite bei "Fenster teilen" auf "Fenster auswählen…" klicken und ein Fenster wählen. Der Code erscheint wie gewohnt. Der Host sieht "Du teilst" mit Auflösung, Bildrate und Encoder (Hardware NVENC/AMF/QSV oder Software) sowie pro Zuschauer Rückstand und Aussetzer. "Teilen beenden" beendet die Sitzung für alle; schließt der Host das geteilte Fenster, endet sie ebenfalls. Explorer, PartyWatch selbst und mpv-Fenster stehen nicht zur Auswahl.

**Zuschauen:** Beitreten wie gewohnt mit dem Code; das Bild läuft in mpv. Angezeigt werden Puffer und Aussetzer. Pausieren wirkt nur lokal, beim Fortsetzen springt mpv zurück zum Live-Bild. Die erwartete Verzögerung beträgt 3–5 s.

- Ausgabe bis 1920×1080 bei 30 fps, der Software-Encoder liefert bis 1280×720. `PARTYWATCH_SOFTWARE_ENCODER=1` erzwingt den Software-Encoder.
- Übertragen wird nur der Ton des geteilten Programms (bei einem Browser alle Tabs).
- DRM-geschützte Inhalte (Netflix, Amazon Prime, Disney+ u. a.) werden nicht übertragen: Die Videofläche bleibt bei den Zuschauern schwarz.
- Bei eingeschaltetem Windows-HDR wird das Bild auf die eingestellte SDR-Inhaltshelligkeit umgerechnet; HDR-Lichter darüber werden abgeschnitten.
- Zuschauer können nicht spulen. Die CLI kann Live-Räume betreten, aber keine hosten.

## Kommandozeile

`partywatch-cli.exe` für Tests und Skripte, als eigenes ZIP `PartyWatch-cli-vX.Y.Z-windows-x64.zip` (ohne mpv; `--mpv <pfad>` angeben, mpv in den `PATH` legen oder die CLI in den Ordner der Fenster-Version kopieren):

```
partywatch-cli host "C:\Filme\film.mkv"
partywatch-cli join K7QM-2XPA
```

Optionen:

- `--mpv <pfad>`: mpv-Programm
- `--mpv-arg=<option>`: zusätzliche mpv-Option, mehrfach nutzbar, z. B. `--mpv-arg=--fs`
- `--no-relay`: nur direkte Verbindungen, nur mit Ticket
- `host --no-viewer-pause`: Zuschauer dürfen nicht pausieren
- `RUST_LOG=partywatch=debug`: zeigt die Abweichung zum Host

Strg+C beendet sauber.

## Funktionsweise

- **Verbindung:** [iroh](https://iroh.computer) (QUIC). Hole Punching, Relay von n0 als Fallback.
- **Code:** Der Host würfelt 8 Zeichen (40 Bit) und leitet daraus seinen iroh-Schlüssel ab. Der Client berechnet aus dem Code dieselbe Endpoint-ID und findet den Host über den n0-DNS (pkarr). Im DNS steht nur die Relay-Adresse, nicht die IP. Wer den Code kennt, kann beitreten; pro Sitzung gibt es einen neuen.
- **Video:** Der Client lädt den Film in 1-MiB-Stücken in eine temporäre Datei und startet einen HTTP-Server auf `127.0.0.1`. mpv liest die Datei von dort; jeder HTTP-Range-Request wird aus den vorhandenen Stücken bedient, fehlende werden mit Vorrang geholt. Kein Re-Encoding.
- **P2P-Verteilung:** Die Zuschauer tauschen die Stücke untereinander über direkte Verbindungen aus. Der Host schickt jedes Stück möglichst nur einmal, den Rest holen sich die Zuschauer voneinander. Der Upload des Hosts reicht damit meist schon für wenige Zuschauer.
- **Sync:** Der Host sendet alle 0,5 s Position und Pause-Status. Beim Beitritt springt der Client direkt an die Position, danach korrigiert er:
  - unter 0,3 s: nichts
  - 0,3–3 s: Geschwindigkeit 0,90–1,10
  - über 3 s oder Host pausiert: Sprung
- **mpv-Steuerung:** JSON-IPC über Named Pipe (Windows) bzw. Unix-Socket.

## Bauen

```
cargo build --release
```

Ergibt `target/release/partywatch.exe` (Fenster) und `partywatch-cli.exe`.

## Grenzen

- Jeder Zuschauer braucht temporären Speicherplatz in Höhe der Filmgröße (`%TEMP%\partywatch`). Die Datei wird beim Beenden gelöscht.
- Alle Teilnehmer brauchen dieselbe, neue Version; ältere Versionen können nicht beitreten.
- Sehen mehrere Zuschauer hinter demselben NAT oder nur über Relay zu, fällt der Austausch untereinander langsamer aus; der Host liefert dann mehr selbst.
- Die `mpv.conf` jedes Nutzers gilt mit. `loop-file=inf` beim Host lässt den Film für alle wiederholen.
