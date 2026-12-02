# PartyWatch: P2P-Verteilung unter Zuschauern

Stand: 2026-12-02

## Ziel und Warum

Heute holt jeder Zuschauer jedes Byte direkt beim Host. Bei 5 Zuschauern muss der Host-Upload das Fünffache der Filmbitrate schaffen. Eine 40-MBit-Leitung schafft das, viele Freunde haben aber deutlich weniger Upload und können deshalb nicht hosten.

Künftig reichen Zuschauer empfangene Daten untereinander weiter. Der Host soll jedes Stück der Datei möglichst nur einmal senden. Typische Runde: Host plus 5 Zuschauer.

**Erfolg:** Mit 5 Zuschauern, die den ganzen Film vorladen, sendet der Host insgesamt höchstens etwa das 1,5-Fache der Dateigröße, statt das 5-Fache. Die Wiedergabe ruckelt nicht häufiger als heute.

**Harte Grenze:** Der Host-Upload muss mindestens die Filmbitrate schaffen. Darunter hilft P2P nur, wenn Zuschauer vor dem Start lange genug vorladen.

## Ziele

- Datei wird in Stücke à 1 MiB aufgeteilt (letztes Stück kürzer).
- Jeder Zuschauer lädt im Hintergrund die ganze Datei vor und speichert sie in einer Temp-Datei.
- Zuschauer verbinden sich untereinander per iroh und holen Stücke bevorzugt voneinander.
- Stücke, die mpv gerade braucht (Abspielposition), haben Vorrang vor dem Vorladen.
- Der Host sendet bevorzugt Stücke, die noch kein Zuschauer hat.
- Anzeige:
  - Client: Vorlade-Fortschritt in Prozent und Zahl verbundener Mit-Zuschauer.
  - Host: pro Zuschauer zusätzlich Vorlade-Fortschritt in Prozent.

## Nicht-Ziele (vorerst)

- Prüfsummen/Integritätsprüfung der Stücke (Freundeskreis, QUIC sichert Übertragung).
- Cache über die Sitzung hinaus behalten oder Sitzung fortsetzen.
- Weiterschauen, wenn der Host geht, obwohl Zuschauer die Datei haben.
- Upload-Begrenzung pro Zuschauer, einstellbare Stückgröße.
- Kompatibilität mit Version 0.1.0. Alle Teilnehmer brauchen die neue Version.

## Anti-Ziele

- Kein eigener Server. Erlaubt bleibt nur, was iroh mit Preset `N0` nutzt.
- Der Freund braucht weiterhin keine Konfiguration.
- Die Wiedergabe darf nicht schlechter werden als heute, nur weil ein Peer langsam ist.

## Ansätze (betrachtet)

- **A) Kette/Baum.** Host bedient 1–2 Zuschauer, diese leiten an die nächsten weiter. Wenig Code. Aber jeder Weiterleiter braucht Upload = Bitrate × Anzahl Kinder, das Upload-Problem wandert nur. Fällt ein Zwischenglied aus, hängen alle darunter.
- **B) Eigener Stück-Schwarm (gewählt).** Stücke, Vorladen, „habe"-Listen, Peers untereinander verbunden, Abspielposition hat Vorrang. Upload aller Teilnehmer addiert sich. Volle Kontrolle über Prioritäten, keine große neue Abhängigkeit.
- **C) `iroh-blobs`.** Fertiges Mehrquellen-Laden mit BLAKE3-Prüfung. Host müsste die Datei beim Start hashen, Abspielpriorität und Durchreichen an mpv bleiben trotzdem Eigenbau, Verträglichkeit mit iroh 1.x ungeprüft.

Der Nutzer hat B gewählt.

## Entscheidungen

### Protokoll

- Neue ALPN `partywatch/2`. Rahmen wie bisher (u32-Länge + postcard).
- Dieselbe ALPN für Host↔Client und Client↔Client. Jede Verbindung öffnet Streams mit einem `Open`-Rahmen:
  - `Open::Control { addr }`: nur Client → Host. `addr` ist die eigene `EndpointAddr` des Clients, damit der Host sie an andere weitergeben kann (funktioniert so auch mit `--no-relay` im LAN). Host antwortet mit `Info { name, size, piece_size }`, danach Nachrichten `Ctl::State(State)` und `Ctl::Peers(Vec<EndpointAddr>)`. `Peers` kommt beim Beitritt und bei jeder Änderung als volle Liste, ohne den Empfänger selbst.
  - `Open::Have`: auf jeder Verbindung, in beide Richtungen je ein Stream. Erst volle Bitmap, danach einzelne `Have(index)`-Meldungen. Der Host sendet eine volle Bitmap und dann nichts mehr.
  - `Open::Piece { index, urgent }`: Antwort ist ein Status-Byte, danach bei `Ok` die Bytes des Stücks, dann `finish`. Status: `Ok`, `Missing` (Peer hat es nicht), `Elsewhere` (Host lehnt Vorlade-Anfrage ab, weil ein Zuschauer das Stück hat oder es gerade bekommt). Bei `Missing`/`Elsewhere` wählt der Client ein anderes Stück bzw. eine andere Quelle.
- `Open::Read` entfällt. mpv liest nur noch aus dem lokalen Cache.

### Verbindungen zwischen Zuschauern

- Bei zwei Zuschauern baut nur der mit der kleineren Endpoint-ID die Verbindung auf. So entsteht pro Paar genau eine Verbindung.
- Ein Client nimmt eingehende Verbindungen nur von IDs an, die in der letzten `Peers`-Liste des Hosts stehen. Fremde werden abgewiesen.
- Stücke zwischen Zuschauern fließen nur über direkte Pfade. Läuft eine Peer-Verbindung über ein Relay (`proto::link`), bleibt sie bestehen und tauscht `Have`-Meldungen, wird aber nicht als Quelle für Stücke gewählt. Wird der Pfad später direkt, ist der Peer automatisch wieder Quelle. Peers bedienen trotzdem jede eingehende `Piece`-Anfrage. (Entscheidung des Nutzers: keine ganzen Filme über n0-Relays zwischen Zuschauern. Host→Client darf weiterhin über Relay laufen.)
- Scheitert eine Peer-Verbindung, lädt der Client einfach weiter vom Host und den übrigen Peers. Kein Abbruch.
- Verschwindet ein Zuschauer aus der `Peers`-Liste, schließen die anderen die Verbindung zu ihm.

### Cache beim Client

- Temp-Datei unter `%TEMP%\partywatch\`, Name zufällig, Größe = Dateigröße. Wird am Sitzungsende gelöscht (auch bei Fenster schließen). (Meine Entscheidung.)
- Lässt sich die Datei nicht anlegen (z. B. zu wenig Platz), bricht der Beitritt mit verständlicher Meldung ab („Nicht genug Speicherplatz für den Film: X GB nötig").
- Bitmap der vorhandenen Stücke im Speicher.
- Der lokale HTTP-Server für mpv liest aus dem Cache. Fehlt ein Stück, markiert er es als dringend und wartet, bis es da ist.

### Planer beim Client

- **Dringend:** Stücke ab der aktuellen Leseposition von mpv (Offset der letzten HTTP-Range-Anfrage) bis etwa 16 MiB davor. Wartet mpv auf ein Stück, ist es am dringendsten.
- **Vorladen:** alle übrigen fehlenden Stücke, seltenste zuerst (wenigste Besitzer unter den Peers), bei Gleichstand zufällig. Zufall verhindert, dass alle Zuschauer gleichzeitig dasselbe Stück beim Host holen.
- **Quelle wählen:** Peer, der das Stück hat und am wenigsten offene Anfragen hat. Kein Peer hat es: Host.
- Höchstens etwa 4 offene Anfragen pro Quelle.
- Kommt ein dringendes Stück nicht binnen weniger Sekunden, wird es zusätzlich beim Host angefragt. Doppelte Ankunft ist erlaubt, das zweite Exemplar wird verworfen.
- Nach jedem fertig geschriebenen Stück: `Have(index)` an alle Verbindungen.

### Host

- Der Host hat alle Stücke und beantwortet `Piece`-Anfragen aus der Originaldatei.
- Host merkt sich, welches Stück er gerade an wen sendet. Vorlade-Anfragen (`urgent: false`) für Stücke, die ein Zuschauer schon hat oder gerade vom Host bekommt, beantwortet er mit `Elsewhere`. So geht jedes Stück im Normalfall nur einmal vom Host raus. Dringende Anfragen bedient er immer. (Meine Entscheidung.)
- Vorrang: Host und Peers bedienen dringende Anfragen vor Vorlade-Anfragen. Gleichzeitig laufende Vorlade-Sendungen sind begrenzt (Startwert Host: 2 insgesamt), damit dringende Stücke nicht nur einen kleinen Anteil der Leitung bekommen. Solange ein Client dringende Stücke vermisst, stellt er keine neuen Vorlade-Anfragen. (Meine Entscheidung.)
- Der Host verfolgt die Bitmaps aller Zuschauer (über deren `Have`-Streams). Daraus zeigt er Vorlade-Fortschritt pro Zuschauer an.

### Oberfläche

- Client: Zeile „Vorgeladen: 37 % · 3 Mit-Zuschauer".
- Host: Zuschauerliste wie bisher, pro Zeile zusätzlich Fortschritt in Prozent.
- CLI: dieselben Infos als Log-Zeilen bei Änderung, nicht dauernd.

## Dem Builder überlassen

- Genaue Werte: dringendes Fenster, Anfragen pro Quelle, Zeitlimit für Host-Rückfall. Startwerte oben, als Konstanten.
- Modulaufteilung (z. B. `piece.rs` für Bitmap und Stück-Mathematik, `swarm.rs` für Verbindungen und Planer).
- Wie der Planer intern läuft (eine Task mit Kanälen oder geteilter Zustand mit Mutex).
- Temp-Datei unter Windows: Wird beim Schreiben weit hinten die Lücke davor mit Nullen gefüllt (NTFS „valid data length"), kann das bei großen Dateien hängen. mpv liest bei MKV früh das Dateiende. Prüfen und ggf. als Sparse-Datei anlegen.
- Tests: Bitmap, Stück-Mathematik und Planer-Auswahl als Unit-Tests. Ein Integrationstest ohne mpv: Host plus 3 Clients lokal mit `--no-relay`, alle laden komplett vor; prüfen, dass Dateien identisch sind und der Host deutlich weniger als 3× die Dateigröße gesendet hat.
