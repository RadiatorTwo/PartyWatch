# PartyWatch: Fenster und Kurzcode

Stand: 2026-12-02

## Ziel und Warum

PartyWatch läuft heute nur über die Kommandozeile, und zum Beitreten braucht man ein Ticket mit etwa 180 Zeichen. Freunde sollen künftig nur das Programm öffnen, einen kurzen Code eintippen und auf Beitreten klicken. Der Host soll einen Film per Dateidialog wählen und den Code einfach weitergeben können, zum Beispiel per Discord-Sprachchat vorlesen.

Außerdem muss der erste echte Test über das Internet zeigen, ob und wie die Verbindung steht. Deshalb zeigt das Fenster für jede Verbindung an, ob sie direkt oder über ein Relay läuft, und den Ping.

## Ziele

- Doppelklick auf `partywatch.exe` öffnet ein Fenster. Es erscheint kein Konsolenfenster.
- Host: Er klickt "Film teilen…", wählt eine Datei und sieht einen Code wie `K7QM-2XPA` mit Kopieren-Knopf. mpv öffnet sich.
- Client: Er tippt den Code ein, klickt "Beitreten", und mpv öffnet sich.
- Verbindungsanzeige:
  - Host: Liste der Zuschauer mit "direkt" oder "Relay" und Ping.
  - Client: eigene Verbindung mit "direkt" oder "Relay" und Ping.
- Das Eingabefeld akzeptiert weiterhin das lange Ticket (`endpoint…`) als Rückfallweg.
- Die Befehle `host <datei>` und `join <code|ticket>` bleiben für Tests erhalten, im separaten Programm `partywatch-cli.exe` (siehe Aufbau).

## Nicht-Ziele (vorerst)

- Chat, Anzeigenamen, Lobby
- Steuerung durch Clients
- Einladungslinks (`partywatch://`), Transcode-Modus, Installer
- Ein mpv-Bild, das im PartyWatch-Fenster eingebettet ist. mpv bleibt ein eigenes Fenster.

## Anti-Ziele

- Ein eigener Server ist nicht erlaubt. Erlaubt ist nur, was iroh mit dem Preset `N0` ohnehin nutzt: Relays und DNS/pkarr von n0.
- Der Freund darf keine Kommandozeile und keine Konfiguration brauchen.

## Ansätze (betrachtet)

- **A) Kurzcode, aus dem der Schlüssel abgeleitet wird (gewählt).** Aus dem Code wird der geheime iroh-Schlüssel des Hosts abgeleitet. Der Client berechnet daraus dieselbe Endpoint-ID und findet die Adressen über den n0-DNS (pkarr), den das Preset `N0` schon veröffentlicht. Der Code ist abtippbar und vorlesbar. Nachteil: Wer den Code kennt, kann beitreten. Er gilt nur für eine Sitzung.
- **B) Das lange Ticket per Kopieren und Einfügen.** Am robustesten, aber nicht vorlesbar. Bleibt als Rückfallweg.
- **C) Einladungslink.** Eigene Link-Schemata sind in Discord oft nicht klickbar, man bräuchte eine Weiterleitungsseite. Das ist später möglich.

Der Nutzer hat A gewählt.

## Entscheidungen

### Kurzcode

- 8 Zeichen Crockford-Base32 (`0-9 A-Z` ohne `I L O U`). Das ergibt 40 Bit Zufall. Anzeige als `XXXX-XXXX`.
- Bei jedem "Film teilen" wird ein neuer Code erzeugt.
- Eingabe normalisieren:
  - in Großbuchstaben umwandeln
  - Leerzeichen und Bindestriche entfernen
  - `O` wird zu `0`, `I` und `L` werden zu `1`
- Schlüssel: `SecretKey::from_bytes(sha256("partywatch/room-key/v1" || code_normalisiert))`.
- Erkennung im Eingabefeld: Beginnt die Eingabe mit `endpoint`, ist sie ein Ticket. Sonst ist sie ein Code. Hat ein Code nach der Normalisierung nicht genau 8 gültige Zeichen, erscheint die Meldung "Ungültiger Code".
- Sicherheit: Ein schneller Hash reicht. Ein Angreifer müsste Kandidaten-IDs online beim n0-DNS abfragen, das ist bei 2^40 Möglichkeiten nicht machbar. Wer den Code mitliest, kann beitreten. Das wird bewusst akzeptiert.

### Verbindung

- Der Host nutzt das Preset `N0` mit dem abgeleiteten Schlüssel.
- In DNS landet nur die Relay-URL des Hosts, nicht seine IP. Das ist der iroh-Standard `AddrFilter::relay_only()`. Ein Beitritt per Code startet daher über das Relay, danach versucht iroh Hole Punching zu einer direkten Verbindung. (Meine Entscheidung: keine IP öffentlich im DNS.)
- Wann der Code angezeigt wird:
  - `online()` wartet nur auf die Relay-Verbindung, nicht auf die Veröffentlichung im DNS.
  - Deshalb prüft der Host danach selbst, ob seine eigene ID über den n0-DNS auflösbar ist.
  - Erst wenn das klappt, erscheint der Code. Zeitbudget für beides zusammen: 15 s. Danach eine Warnung anzeigen und den Code trotzdem zeigen. (Meine Entscheidung.)
- Der Client verbindet sich mit der reinen `EndpointId`. Die Adressen findet iroh über die Address Lookup. Gesamt-Timeout 30 s. Gelingt die Verbindung nicht, lautet die Meldung: "Host nicht erreichbar. Code prüfen, läuft der Host noch?"
- Verbindungsart und Ping kommen aus `Connection::paths()` bzw. `paths_stream()`: `is_relay()`, `is_ip()`, `rtt()`. Aktualisierung etwa jede Sekunde.
- Rückfall per Ticket: Die Host-Ansicht hat neben "Kopieren" (Code) einen kleineren Knopf "Ticket kopieren". Die Kommandozeile gibt Code und Ticket aus. (Meine Entscheidung.)
- `--no-relay` funktioniert nur im Ticket-Modus. Mit einem Code kombiniert gibt es eine klare Fehlermeldung, denn ohne Relay und DNS lässt sich ein Code nicht auflösen. (Meine Entscheidung.)

### Oberfläche

- `eframe`/`egui` für die Oberfläche, `rfd` für den Dateidialog. Ein kleines Fenster von etwa 420×300.
- **Startansicht:**
  - Knopf "Film teilen…"
  - Trenner "oder"
  - Eingabefeld "Code" und Knopf "Beitreten"
  - Darunter eine Zeile für Fehlermeldungen
- **Host-Ansicht:**
  - Dateiname
  - Code groß dargestellt, mit Knopf "Kopieren"
  - Zuschauerliste: Kurz-ID, direkt/Relay, Ping
  - Knopf "Beenden"
- **Client-Ansicht:**
  - Status: "Verbinde…" → "Verbunden (direkt, 35 ms)" oder "Verbunden (Relay, 120 ms)" → "Host hat beendet"
  - Knopf "Verlassen"
- **Lebensdauer:**
  - Wird mpv beim Host geschlossen oder "Beenden" geklickt, endet die Sitzung, und das Fenster kehrt zur Startansicht zurück.
  - Beim Client gilt dasselbe für das Schließen von mpv, "Verlassen" oder das Ende der Sitzung durch den Host.
  - Wird das PartyWatch-Fenster geschlossen, endet die Sitzung und mpv wird beendet.
- Sprache der Oberfläche: Deutsch.

### Aufbau

- Die Netzwerk- und Sync-Logik läuft auf einer tokio-Runtime in einem Hintergrund-Thread. Die Oberfläche läuft auf dem Haupt-Thread.
- `host::run` und `client::run` werden zu Sitzungen, die Ereignisse an die Oberfläche melden: Code bereit, Zuschauer verbunden oder getrennt, Pfad-Info, Ende mit Grund. Sie lassen sich von außen abbrechen.
- Die Kommandozeile nutzt dieselben Sitzungen und gibt die Ereignisse als Log aus.
- Crate-Aufteilung: eine Bibliothek mit Sitzungen, Protokoll und mpv-Steuerung, dazu zwei Programme (Binaries). (Meine Entscheidung.)
  - `partywatch.exe`: das Fenster, mit `#![windows_subsystem = "windows"]`, damit kein Konsolenfenster erscheint. Das ist die Datei für Freunde.
  - `partywatch-cli.exe`: normales Konsolenprogramm mit `host` und `join`. Die Konsole wartet auf das Programm, und der Exit-Code ist auswertbar. Für Tests und Skripte.
- mpv wird im Fenster genauso gesucht wie bisher: `PARTYWATCH_MPV`, dann `mpv.exe` neben der Programmdatei, dann der `PATH`. Wird mpv nicht gefunden, zeigt das Fenster eine verständliche Fehlermeldung.

## Dem Umsetzer überlassen

- Modulaufteilung, Ereignistypen, Kanäle (zum Beispiel `tokio::sync::mpsc` und `egui::Context::request_repaint`)
- Genaues Layout und Abstände
- Wie die Pfad-Info aus iroh 1.5 gelesen wird

## Tests

- Unit-Tests:
  - Normalisieren und Prüfen von Codes
  - Ableitung des Schlüssels: Gleicher Code ergibt dieselbe ID, ein anderer Code eine andere.
  - Unterscheidung Ticket oder Code
- End-to-End lokal mit `partywatch-cli.exe`: Host und Client auf einem PC, Beitritt nur mit dem Kurzcode über das echte n0-DNS. Der Sync funktioniert wie bisher. Optional als `#[ignore]`-Test.
- Manuell: Test mit einem Freund über das Internet. Die Anzeige zeigt direkt oder Relay.
