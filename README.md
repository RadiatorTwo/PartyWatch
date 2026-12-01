# PartyWatch

Gemeinsam Filme schauen über das Internet, ohne Server. Ein Host spielt eine lokale Videodatei ab, Freunde schauen synchron mit.

## Voraussetzungen

- [mpv](https://mpv.io). Suchreihenfolge: `--mpv <pfad>` bzw. `PARTYWATCH_MPV`, dann `mpv.exe` im selben Ordner wie `partywatch.exe`, dann `mpv` im `PATH`. Für die Weitergabe `mpv.exe` einfach neben `partywatch.exe` legen.
- Rust zum Bauen: `cargo build --release`

## Benutzung

Host:

```
partywatch host "C:\Filme\film.mkv"
```

Gibt ein Ticket aus und öffnet mpv (pausiert). Das Ticket an die Freunde schicken. Starten, pausieren und springen nur im mpv-Fenster des Hosts.

Client:

```
partywatch join endpoint...
```

Weitere Optionen:

- `--mpv-arg=<option>`: zusätzliche mpv-Option, mehrfach nutzbar, z. B. `--mpv-arg=--fs`
- `--no-relay`: keine iroh-Relays, nur direkte Verbindungen (LAN, offene Ports)
- `RUST_LOG=partywatch=debug`: zeigt die Abweichung zum Host

## Funktionsweise

- **Verbindung:** [iroh](https://iroh.computer) (QUIC). Hole Punching, Relay nur als Fallback. Das Ticket enthält die Adresse des Hosts.
- **Video:** Der Client startet einen HTTP-Proxy auf `127.0.0.1`. mpv liest die Datei darüber, jeder HTTP-Range-Request wird zu einem QUIC-Stream zum Host. Kein Re-Encoding, volle Qualität.
- **Sync:** Der Host fragt mpv alle 0,5 s nach Position und Pause-Status und sendet beides an alle Clients. Der Client korrigiert:
  - unter 0,3 s Abweichung: nichts
  - 0,3–3 s: Geschwindigkeit 0,90–1,10
  - über 3 s oder Host pausiert: Sprung zur Position
- **mpv-Steuerung:** JSON-IPC über Named Pipe (Windows) bzw. Unix-Socket.

## Grenzen (MVP)

- Der Upload des Hosts muss für Dateibitrate × Anzahl Clients reichen.
- Netzwerklaufzeit wird nicht ausgeglichen; Clients liegen um die einfache Laufzeit (typisch < 0,1 s) zurück.
- Die `mpv.conf` jedes Nutzers gilt mit. `loop-file=inf` beim Host lässt den Film für alle wiederholen.
