# Fenster und Kurzcode – Implementierungsplan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** PartyWatch bekommt ein Fenster (Film teilen / Code eingeben) und einen 8-stelligen Beitrittscode statt des langen Tickets.

**Architecture:** Die Crate wird zu Bibliothek plus zwei Programmen: `partywatch` (egui-Fenster, ohne Konsole) und `partywatch-cli`.
- Host- und Client-Sitzungen sind async-Funktionen, die Ereignisse über einen `tokio::sync::mpsc`-Kanal melden.
- Die Oberfläche startet die Sitzungen auf einer tokio-Runtime und bricht sie per `JoinHandle::abort()` ab. mpv stirbt dann über `kill_on_drop`.
- Der Code bestimmt per SHA-256 den iroh-`SecretKey` des Hosts. Der Client findet den Host über den n0-DNS (pkarr).

**Tech Stack:** Rust 2024, iroh 1.5, iroh-tickets 1, eframe 0.38, rfd 0.18, sha2 0.11, tokio, axum, mpv über JSON-IPC

**Spec:** `docs/superpowers/specs/2026-12-02-gui-und-kurzcode-design.md`

## Global Constraints

- Kein eigener Server. Nur iroh-Preset `N0` (n0-Relays, n0-DNS/pkarr).
- Im DNS steht nur die Relay-URL, keine IP. Den Standard `AddrFilter` von iroh nicht ändern.
- Code: 8 Zeichen Crockford-Base32 `0123456789ABCDEFGHJKMNPQRSTVWXYZ`, Anzeige `XXXX-XXXX`, bei jedem Teilen neu.
- Normalisierung: Großbuchstaben; Leerzeichen und `-` entfernen; `O` wird `0`, `I` und `L` werden `1`.
- Schlüssel: `SecretKey::from_bytes(&sha256(b"partywatch/room-key/v1" ++ normalisierter_code))`
- Eingabe, die mit `endpoint` beginnt, ist ein Ticket, sonst ein Code.
- Host: Code erst zeigen, wenn die eigene ID über DNS auflösbar ist. Budget 15 s inklusive `online()`, danach mit Warnung trotzdem zeigen.
- Client: Verbindungs-Timeout 30 s. Meldung: "Host nicht erreichbar. Code prüfen, läuft der Host noch?"
- `--no-relay` zusammen mit einem Code führt zu einem Fehler.
- Oberfläche auf Deutsch. Texte: "Film teilen…", "oder", "Code", "Beitreten", "Kopieren", "Ticket kopieren", "Beenden", "Verlassen", "Verbinde…", "Verbunden (direkt, 35 ms)" / "Verbunden (Relay, 120 ms)", "Host hat beendet", "Ungültiger Code".
- Commits ohne Co-Authored-By oder andere KI-Zuschreibung.

## Review Focus

1. Code mit Kleinbuchstaben, Leerzeichen oder `O` statt `0` eingetippt: wird akzeptiert (Task 1, Test `normalize_tolerates_typos`).
2. Falscher oder abgelaufener Code: Fehlermeldung nach höchstens 30 s, kein Hängen (Task 2, manueller Schritt mit Fantasie-Code).
3. mpv nicht gefunden: Das Fenster zeigt den Fehler und kehrt zur Startansicht zurück, kein Absturz (Task 3, manueller Schritt mit `PARTYWATCH_MPV=nichtda`).
4. Host schließt das PartyWatch-Fenster, während Clients verbunden sind: Der Client zeigt "Host hat beendet", sein mpv schließt sich (Task 3, manueller Schritt).
5. Leeres Code-Feld oder Doppelklick auf "Beitreten": "Ungültiger Code" bzw. kein zweiter Start (Task 1, Test `parse_rejects_empty`; Task 3: Knopf während einer Sitzung nicht verfügbar).

---

### Task 1: Bibliothek, zwei Programme, Raumcode

**Files:**
- Modify: `Cargo.toml`: `[lib] name = "partywatch"`, `[[bin]] name="partywatch" path="src/main.rs"`, `[[bin]] name="partywatch-cli" path="src/bin/partywatch-cli.rs"`. Dependencies `sha2 = "0.11"`, `eframe = "0.38"`, `rfd = "0.18"`.
- Create: `src/lib.rs` (`pub mod client; pub mod code; pub mod host; pub mod mpv; pub mod proto;`)
- Create: `src/code.rs`
- Create: `src/bin/partywatch-cli.rs`: Inhalt des bisherigen `src/main.rs`, Module über `partywatch::…`.
- Modify: `src/main.rs`: vorerst nur `fn main() {}` mit `#![windows_subsystem = "windows"]`. Die Oberfläche kommt in Task 3.

**Interfaces:**
- Produces:
  - `pub struct RoomCode(String)`, enthält die normalisierten 8 Zeichen.
  - `RoomCode::random() -> RoomCode`
  - `RoomCode::parse(&str) -> anyhow::Result<RoomCode>`. Fehlertext "Ungültiger Code".
  - `impl Display`: Ausgabe `XXXX-XXXX`.
  - `RoomCode::secret_key(&self) -> iroh::SecretKey`
  - `pub enum JoinTarget { Code(RoomCode), Ticket(iroh::EndpointAddr) }`
  - `JoinTarget::parse(&str) -> anyhow::Result<JoinTarget>`

- [ ] **Step 1: Write the failing tests in `src/code.rs`**

```rust
#[test] fn random_is_8_valid_chars_and_displays_grouped() {
    let c = RoomCode::random(); let s = c.to_string();
    assert_eq!(s.len(), 9); assert_eq!(&s[4..5], "-");
    assert_eq!(RoomCode::parse(&s).unwrap(), c);
}
#[test] fn normalize_tolerates_typos() {
    assert_eq!(RoomCode::parse("k7qo-2xpl").unwrap(), RoomCode::parse("K7Q0 2XP1").unwrap());
}
#[test] fn parse_rejects_bad_input() {
    for bad in ["", "ABC", "K7QM2XPAX", "K7QM-2XPU"] { assert!(RoomCode::parse(bad).is_err(), "{bad}"); }
}
#[test] fn parse_rejects_empty() { assert!(JoinTarget::parse("   ").is_err()); }
#[test] fn key_is_deterministic_and_distinct() {
    let a = RoomCode::parse("K7QM-2XPA").unwrap();
    assert_eq!(a.secret_key().public(), a.secret_key().public());
    assert_ne!(a.secret_key().public(), RoomCode::parse("K7QM-2XPB").unwrap().secret_key().public());
}
#[test] fn target_detects_ticket_vs_code() {
    let t = iroh_tickets::endpoint::EndpointTicket::new(
        iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&[7; 32]).public())).to_string();
    assert!(matches!(JoinTarget::parse(&t).unwrap(), JoinTarget::Ticket(_)));
    assert!(matches!(JoinTarget::parse("k7qm2xpa").unwrap(), JoinTarget::Code(_)));
}
```

- [ ] **Step 2: Run** `cargo test code::` → FAIL (Typen fehlen)
- [ ] **Step 3: Implement `src/code.rs`.** Zufall aus `rand`, bereits über iroh im Baum. Falls nicht direkt nutzbar: `getrandom`, oder 5 Bytes aus `SecretKey::generate().to_bytes()`. Aus den 40 Bit werden 8×5 Bit, jeweils ins Alphabet abgebildet. Dazu Crate-Aufteilung wie unter Files.
- [ ] **Step 4: Run** `cargo test` → alle PASS. `cargo build` baut beide Programme. `target/debug/partywatch-cli.exe --help` zeigt `host` und `join`.
- [ ] **Step 5: Commit** `git commit -m "Split into library and two binaries, add room codes"`

### Task 2: Sitzungen mit Ereignissen, Beitritt per Code, Verbindungsinfo

**Files:**
- Modify: `src/proto.rs`, `src/host.rs`, `src/client.rs`, `src/bin/partywatch-cli.rs`

**Interfaces:**
- Consumes: `RoomCode`, `JoinTarget` (Task 1), `mpv::Launch`
- Produces:
  - In `proto.rs`:
    - `pub async fn bind(relay: bool, secret: Option<SecretKey>) -> Result<Endpoint>`
    - `pub async fn wait_published(ep: &Endpoint, budget: Duration) -> bool`: zuerst `online()`, dann alle 1 s `ep.address_lookup()?.resolve(ep.id())`, bis das erste `Ok(Ok(_))` kommt.
    - `#[derive(Clone, Copy, Debug)] pub struct Link { pub relay: bool, pub rtt: Duration }`
    - `pub fn link(conn: &Connection) -> Option<Link>`: der Pfad mit `is_selected()` aus `conn.paths()`
    - `impl Display for Link`: Ausgabe "direkt, 35 ms" bzw. "Relay, 120 ms"
  - In `host.rs`:
    - `pub enum HostEvent { Ready { code: String, ticket: String, published: bool }, Viewer { id: String, link: Option<Link> }, ViewerLeft { id: String } }`
    - `pub async fn run(file: PathBuf, relay: bool, mpv: &Launch, events: UnboundedSender<HostEvent>) -> Result<()>`
    - `Viewer` wird pro Verbindung etwa jede Sekunde gesendet.
    - `Ok(())`, wenn mpv geschlossen wurde.
  - In `client.rs`:
    - `pub enum ClientEvent { Connected { name: String }, Link(Option<Link>), HostEnded }`
    - `pub async fn run(target: JoinTarget, relay: bool, mpv: &Launch, events: UnboundedSender<ClientEvent>) -> Result<()>`
    - `Code` zusammen mit `relay == false` ergibt den Fehler "Beitritt per Code braucht Relays (ohne --no-relay starten)".
    - Ziel: `JoinTarget::Code(c)` → `EndpointAddr::new(c.secret_key().public())`.
    - Timeout-Fehler: "Host nicht erreichbar. Code prüfen, läuft der Host noch?"
    - `Link` etwa jede Sekunde senden.
    - Schließt der Host, kommt `HostEnded`, dann `Ok(())`.
  - Die Fehlermeldung für fehlendes mpv in `mpv.rs` wird deutsch: "mpv nicht gefunden (…). mpv.exe neben partywatch.exe legen oder PARTYWATCH_MPV setzen."

- [ ] **Step 1: Write failing test in `src/proto.rs`**

```rust
#[test] fn link_display() {
    assert_eq!(Link { relay: false, rtt: Duration::from_millis(35) }.to_string(), "direkt, 35 ms");
    assert_eq!(Link { relay: true, rtt: Duration::from_millis(120) }.to_string(), "Relay, 120 ms");
}
```

- [ ] **Step 2: Run** `cargo test proto::` → FAIL
- [ ] **Step 3: Implement** die Interfaces oben.
  - Der Host bindet mit `Some(code.secret_key())`.
  - `Ready` wird nach `wait_published(&ep, 15 s)` gesendet. Mit `relay == false` sofort `published: false`.
  - Die Sync-Logik bleibt unverändert.
  - Die CLI erzeugt einen Kanal und gibt die Ereignisse aus:
    - Host: `Code: K7QM-2XPA` und `Ticket: endpoint…`, dazu eine Warnung bei `published == false`.
    - Zuschauer und Client: Zeilen mit dem `Link`.
  - `join` nimmt `JoinTarget::parse(arg)`.
- [ ] **Step 4: Run** `cargo test` und `cargo clippy` ohne Warnungen.
- [ ] **Step 5: E2E per Code.** Mit `partywatch-cli host test.mp4` (Relay an) den Code aus der Ausgabe lesen und `partywatch-cli join <code>` starten. Erwartet:
  - Client-Log zeigt Verbunden und eine Link-Zeile.
  - Drift im Debug-Log unter 0,3 s.
  - Host-mpv beenden (Kindprozess per ParentProcessId stoppen, nie `taskkill /IM mpv.exe`): Beide Programme enden mit Code 0.
- [ ] **Step 6: Falscher Code.** `partywatch-cli join ZZZZ-ZZZZ` endet nach höchstens 30 s mit "Host nicht erreichbar…" und Exit-Code ≠ 0.
- [ ] **Step 7: Commit** `git commit -m "Join by room code, session events, connection info"`

### Task 3: Fenster

**Files:**
- Create: `src/gui.rs`. In `lib.rs`: `pub mod gui;`
- Modify: `src/main.rs`: `fn main() -> eframe::Result` ruft `partywatch::gui::run()`.

**Interfaces:**
- Consumes: `host::run`, `client::run`, `HostEvent`, `ClientEvent`, `Link`, `JoinTarget::parse`, `mpv::bundled_or_path`
- Produces: `pub fn run() -> eframe::Result`

- [ ] **Step 1: Implement `gui::run`.**
  - Eine eigene `tokio::runtime::Runtime` gehört der App. Fenster 420×300, Titel "PartyWatch".
  - Ansichten laut Spec, Abschnitt Oberfläche:
    - `Start { input, error }`
    - `Hosting { name, ready: Option<(code, ticket, published)>, viewers: BTreeMap<String, Option<Link>>, task }`
    - `Joined { status, link, task }`
  - "Film teilen…" öffnet `rfd::FileDialog` mit Filter "Video" (`mkv mp4 avi mov webm m4v ts`).
  - Die Sitzung läuft per `runtime.spawn` in einem Wrapper. Der Wrapper sendet am Ende ein zusätzliches internes Ereignis `Ended(Option<String>)` mit dem Fehlertext.
  - Ereignisse werden jeden Frame per `try_recv` abgeholt. Während einer Sitzung: `ctx.request_repaint_after(250 ms)`.
  - "Beenden" und "Verlassen" führen `task.abort()` aus und wechseln zur Startansicht.
  - `Ended(Some(err))` → Startansicht mit Fehlerzeile. `HostEnded` → Status "Host hat beendet", der Knopf heißt dann "Zurück".
  - Solange die Host-Ansicht noch nicht `ready` ist: Text "Code wird vorbereitet…". `published == false` → gelbe Warnung "Code evtl. nicht auffindbar – im Zweifel Ticket kopieren".
  - Host-Ansicht: Dateiname, Code groß, "Kopieren" (Code), kleiner Knopf "Ticket kopieren", Zuschauerliste (Kurz-ID, `Link` oder "verbinde…"), "Beenden". Kopieren über `ctx.copy_text`.
  - Fenster schließen: Die Runtime wird beim Drop der App mit abgebaut, Sitzungen und mpv enden. Die Runtime nicht leaken.
  - mpv-Pfad: `PARTYWATCH_MPV`, sonst `mpv::bundled_or_path()`. Immer mit Relay.
- [ ] **Step 2: Run** `cargo build` und `cargo clippy` ohne Warnungen.
- [ ] **Step 3: Manuell prüfen.** Zwei Fenster `partywatch.exe` auf einem PC:
  - Fenster A teilt `test.mp4`. Der Code erscheint, und Kopieren funktioniert.
  - Fenster B tritt mit dem kleingeschriebenen Code bei. Es zeigt "Verbunden (…)", A listet den Zuschauer.
  - A schließt sein Fenster. B zeigt "Host hat beendet", Bs mpv schließt sich.
  - Mit `PARTYWATCH_MPV=nichtda` "Film teilen…": Fehlerzeile mit der mpv-Meldung, kein Absturz.
  - Beim Doppelklick auf `partywatch.exe` erscheint kein Konsolenfenster.
- [ ] **Step 4: Commit** `git commit -m "Add window: share a film or join by code"`

### Task 4: Doku und Veröffentlichung

**Files:**
- Modify: `README.md`: Benutzung mit Fenster und Code, CLI unter `partywatch-cli`, der Abschnitt Funktionsweise ergänzt um Kurzcode und DNS.

- [ ] **Step 1: README aktualisieren**
- [ ] **Step 2: Commit** `git add README.md docs && git commit -m "Document window, room codes and CLI"`
- [ ] **Step 3: Push** `git push`. Vorher `git log -1 --format=%B` prüfen: keine KI-Zuschreibung.
