# PartyWatch

Gemeinsam Filme schauen über das Internet, ohne eigenen Server. Ein Host spielt eine lokale Videodatei ab, Freunde schauen synchron mit.

## Installation (Windows)

1. ZIP vom [neuesten Release](https://github.com/RadiatorTwo/PartyWatch/releases/latest) entpacken.
2. [mpv](https://mpv.io/installation/) besorgen und `mpv.exe` in denselben Ordner wie `partywatch.exe` legen. Alternativ: mpv im `PATH` oder Umgebungsvariable `PARTYWATCH_MPV` auf den Pfad setzen.
3. `partywatch.exe` starten.

## Benutzung

**Film teilen:** "Film teilen…" klicken, Datei wählen. Es erscheint ein Code wie `K7QM-2XPA`. Den Code an die Freunde schicken oder vorlesen. Starten, pausieren und springen nur im mpv-Fenster des Hosts – alle anderen folgen.

**Beitreten:** Code eintippen (Groß-/Kleinschreibung und Bindestrich egal), "Beitreten" klicken.

Das Fenster zeigt pro Verbindung, ob sie **direkt** oder über ein **Relay** läuft, und den Ping. Falls ein Code nicht gefunden wird: Der Host kann mit "Ticket kopieren" ein langes Ticket weitergeben, das ebenfalls ins Code-Feld passt.

## Kommandozeile

`partywatch-cli.exe` für Tests und Skripte:

```
partywatch-cli host "C:\Filme\film.mkv"
partywatch-cli join K7QM-2XPA
```

Optionen:

- `--mpv <pfad>`: mpv-Programm
- `--mpv-arg=<option>`: zusätzliche mpv-Option, mehrfach nutzbar, z. B. `--mpv-arg=--fs`
- `--no-relay`: nur direkte Verbindungen, nur mit Ticket
- `RUST_LOG=partywatch=debug`: zeigt die Abweichung zum Host

Strg+C beendet sauber.

## Funktionsweise

- **Verbindung:** [iroh](https://iroh.computer) (QUIC). Hole Punching, Relay von n0 als Fallback.
- **Code:** Der Host würfelt 8 Zeichen (40 Bit) und leitet daraus seinen iroh-Schlüssel ab. Der Client berechnet aus dem Code dieselbe Endpoint-ID und findet den Host über den n0-DNS (pkarr). Im DNS steht nur die Relay-Adresse, nicht die IP. Wer den Code kennt, kann beitreten; pro Sitzung gibt es einen neuen.
- **Video:** Der Client startet einen HTTP-Proxy auf `127.0.0.1`. mpv liest die Datei darüber; jeder HTTP-Range-Request wird zu einem QUIC-Stream zum Host. Kein Re-Encoding.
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

- Der Upload des Hosts muss für Dateibitrate × Anzahl Zuschauer reichen.
- Die `mpv.conf` jedes Nutzers gilt mit. `loop-file=inf` beim Host lässt den Film für alle wiederholen.
