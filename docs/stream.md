# Senden: woa-streamd und Shoutcast

WOA sendet über einen eigenen Prozess, `woa-streamd`. Die Oberfläche liefert nur den Sendemix.
Stürzt sie ab, sendet woa-streamd weiter: nach 2 s ohne Ton die Notfall-Playlist, und wenn die
Oberfläche wieder da ist, blendet er über 1 s zurück.

```
Mixer (Audio-Thread) ──rtrb──▶ Feeder-Thread ──lokal──▶ woa-streamd ──MP3/TCP──▶ Shoutcast DNAS
                                                         │ Notfall-Playlist
                                                         └ streamd-status.json (alle 250 ms)
```

## Server

Es gibt keinen vorgegebenen Server: Das Feld „Server“ ist anfangs leer, jeder trägt seinen
eigenen ein (Name oder IP-Adresse). Bestehende Einstellungen behalten ihren Eintrag.

- Typisch für Shoutcast DNAS v2: Server-Port 8000, Quell-Port 8001, Stream-ID 1
- Hören: `https://radio.example/stream`. Ein Server ohne Quelle spielt oft eine eigene Notfall-Schleife; das ist erwartet.

## Protokoll: Shoutcast 1 (Legacy)

DNAS v2 nimmt das alte Quellprotokoll an:

1. Kennwort und CRLF senden. Ab Stream-ID 2 lautet die Zeile `kennwort:#sid`.
2. Der Server antwortet mit `OK2`.
3. `icy-*`-Kopfzeilen senden (`content-type: audio/mpeg`, `icy-name`, `icy-br`, `icy-pub:0` …), dann eine Leerzeile.
4. Danach folgt rohes MP3.

Warum nicht Uvox2 (das v2-Protokoll):

- Uvox2 braucht Binär-Rahmen und eine XTEA-verschlüsselte Anmeldung, also viel mehr Code für dasselbe Ergebnis.
- Auf dem eigenen Server ist nur der v1-Quellport von außen offen.

**Titel:** Das v1-Protokoll kann keine Titel in der Quellverbindung tragen; die `icy-*`-Kopfzeilen
gelten nur einmal beim Anmelden. Titel gehen nur per HTTP an `admin.cgi?mode=updinfo`, und dabei
steht das Quell-Kennwort im Klartext in der URL. WOA setzt Titel deshalb **nur bei lokalem Server**
(Host Loopback) und eingetragenem `admin_port`. Gegen einen entfernten Server werden **vorerst keine
Titel gesendet**; der Admin-Port ist dort meist von außen gesperrt. Die Hörerzahl (`/7.html`,
ohne Kennwort) kommt, sobald ein `admin_port` erreichbar ist.

**Bekanntes Risiko:** Die Quellanmeldung auf 8001 läuft im Klartext (Shoutcast 1 kennt kein TLS).
Wer die Strecke mitlesen kann, sieht das Kennwort. Abhilfe wäre ein Tunnel oder TLS-Proxy vor dem
DNAS; das gehört zum Server (bretteins.infra).

**Wiederverbinden:**

- Backoff von 1 s bis 4 s.
- Nach abgelehntem Kennwort wird erst nach 60 s wieder versucht. Hat es in dieser Sendung schon gegolten, gilt der normale Backoff.
- In der Zwischenzeit werden höchstens 5 s MP3 gepuffert, Älteres fällt weg.

**Kodierung:** MP3 CBR 128 kbit/s mit LAME, 44,1 kHz (oder 48 kHz).

## Protokoll: Icecast 2

Mit `"protocol": "icecast"` und `"mount": "/stream"` in `stream.json` spricht woa-streamd Icecast:
`PUT <mount> HTTP/1.1` mit `Authorization: Basic` (`source:<kennwort>`), `Content-Type: audio/mpeg`,
`Expect: 100-continue`; `100` oder `200` heißt angenommen, `401`/`403` Kennwort falsch. Titel und
Hörerzahl werden bei Icecast noch nicht übertragen. Für den Dauertest gibt es einen lokalen Icecast:
`tests/broadcast/icecast.sh start|stop` (siehe `docs/abnahme.md`, Paket 10).

## Dauertest

`woa-headless broadcast-test radio.json --hours 8 --pass-file … --emergency …` sendet ohne Audiogerät
gegen einen Server, beendet die Oberfläche einmal hart und prüft die Übernahme durch die
Notfall-Playlist. Die Fristen für die Übernahme und die Sendezeit laufen erst, wenn die Oberfläche
die Playlist gemessen hat; der Test dauert um die Messzeit länger. Zähler und Bericht: siehe CHANGELOG 0.5.0. `streamd-status.json` hat dafür
`live_underruns`.

## Einrichten

Am einfachsten im Programm: **Einstellungen → „Sendung: Stream-Server und Kennwort“**.

- **Servertyp:** Shoutcast v1, Shoutcast v2 (DNAS, mit Stream-ID) oder Icecast 2. Es geht jeder Server dieser Art, nicht nur der eigene.
- **Server und Port:** Name oder IP und der Port, wie ihn der Server hat (Shoutcast `portbase`, Icecast `port`). Shoutcast nimmt die Quelle auf `port + 1` an, das zeigt das Fenster an. In das Feld „Server“ darf man eine ganze Adresse einfügen (`http://1.2.3.4:8000/live`).
- **Icecast:** Mountpoint (`/stream`) und Benutzer (meist `source`).
- **Kennwort:** das Quell-Kennwort des Servers, nicht das Admin-Kennwort. Es kommt in den Schlüsselbund des Systems (Windows Anmeldeinformationsverwaltung, Linux Secret Service, macOS Schlüsselbund), unter Dienst `woa`, Eintrag `stream-source`. Ohne Schlüsselbund liegt es in `stream-source.pass` im Datenordner (Modus 0600). Es steht nie in `config.json` und nie im Log.
- **Verbindung testen:** meldet sich ohne Ton an und erklärt das Ergebnis. Nicht während der Sendung.

Die Angaben stehen im Schlüssel `stream` von `~/.config/woa/config.json` (Windows: `%APPDATA%\woa`), alles außer dem Kennwort. Alle Felder haben Vorgaben:

```json
"stream": {
  "schema": 2,
  "protocol": "shoutcast",
  "host": "radio.example",
  "port": 8000,
  "user": "source",
  "mount": "/stream",
  "admin_port": null,
  "stream_id": 1,
  "bitrate_kbps": 128,
  "sample_rate": 44100,
  "name": "WOA – Wir on Air",
  "emergency": ["/home/<du>/Musik/notfall"],
  "silence_seconds": 2.0
}
```

`protocol` ist `shoutcast`, `shoutcast2` oder `icecast`. Shoutcast v2 wird über den Legacy-Quellport
(`port + 1`) bedient, nicht über Uvox2 (siehe oben).

**Umstieg von 0.34.28 und früher:** Dort stand der Quell-Port in `port` (8001) und der Pfad einer
Kennwortdatei in `password_file`. Beim Laden rechnet WOA einmal um (`schema` 1 → 2: Shoutcast-Port minus 1) und
übernimmt die Kennwortdatei beim Start in den Schlüsselbund; die Datei selbst bleibt liegen. Wer
Skripte mit `password_file` hat, kann den Eintrag weiter setzen; er gewinnt dann gegen den Schlüsselbund.
Die Kommandozeile (`stream-test`, `broadcast-test`) nimmt weiter den Quell-Port (8001) und `--pass-file`.

`emergency` nimmt Dateien oder Ordner samt Unterordnern (WAV, MP3, FLAC …). Sie laufen der Reihe nach und
endlos. Gefüllt wird sie im Fenster **Einstellungen › Notfall-Playlist**: Titel und Ordner aus dem Dateimanager,
der Bibliothek oder der Sende-Playlist hineinziehen oder unten hinzufügen. Jede Änderung ist sofort gespeichert und
gilt ab der nächsten Sendung. Ist die Liste leer, steht vor der Sendung ein Hinweis neben „Auf Sendung“, und dann bleibt es bei Stille vom Pult still. Stürzt die Oberfläche ab, spielt woa-streamd
dann die Titel der Sende-Playlist weiter, ab dem Titel nach dem letzten.

## Bedienen

Im Radio-Modus gibt es den Knopf **„Auf Sendung“**:

- Er startet woa-streamd abgelöst, in einer eigenen Prozessgruppe, und hängt den Sendemix an.
- Daneben zeigt eine Zeile den Zustand: verbunden, verbinde neu oder Notfall-Playlist, dazu Hörer, Bitrate und Dauer.
- Endet woa-streamd mitten in der Sendung, startet ihn die Oberfläche sofort neu (weitere Versuche nach 5, 10 und je 20 s). Hat sie ihn nicht selbst gestartet, merkt sie es nach etwa 7 s an der alten Status-Datei. Endet er schon beim Start mit einem Grund (kein Server, kein Kennwort), bleibt es bei der Meldung.
- **„Sendung beenden“** meldet ab und beendet woa-streamd.
- Schließt man nur das Fenster oder stürzt WOA ab, läuft die Sendung weiter. Beim nächsten Start hängt sich WOA wieder an.

Weitere Wege an die Sendung:

- **Agent:** Das MCP-Tool `stream_status` liefert den Inhalt von `streamd-status.json` mit `running` und `summary`; `air_log` liefert das Sendeprotokoll eines Zeitraums.
- **Probe ohne Oberfläche:**

```
cargo run -q -p woa-headless -- stream-test --host radio.example --port 8001 --sid 1 \
  --pass-file ~/.secrets/daw.woa/shoutcast-source.pass --seconds 30
```

Exit-Codes:

| Code | Bedeutung |
|---|---|
| 0 | gesendet |
| 3 | Kennwort abgelehnt |
| 4 | Server nicht erreichbar |
| 1 | sonst |

## Sendeprotokoll

Solange die Sendung läuft und den Server erreicht, schreibt WOA mit, was hörbar lief: Playlist, Decks A–C, die Party-Seiten (nur mit offenem Crossfader und Kanalfader), Carts und die Notfall-Playlist. Je Titel stehen Beginn, gespielte Dauer, Titel, Interpret, Album, Jahr, Komponist, Label, ISRC, Quelle und die Hörer (Schnitt und Spitze) im Protokoll. Bei einer Überblendung zählen beide Titel für die Zeit, in der sie liefen; was kürzer als 2 Sekunden lief, zählt nicht. Moderation am Mikrofon erzeugt keine Zeile, ein Voice-Track der Playlist steht mit Quelle „Moderation“ da. Im Protokoll steht nur, was WOA selbst abspielt: Musik, die im Pult-Modus von einem anderen Gerät am Pult kommt, oder die ein Gast oder Anrufer einspielt, sieht WOA nicht.

- **An und aus:** Einstellungen › Radio › „Sendeprotokoll führen“, Vorgabe an. Aus schreibt WOA keine Zeile; der laufende Titel endet im Protokoll mit der Dauer bis dahin. woa-streamd liest die Einstellung beim Start der Sendung, für die Notfall-Playlist gilt eine Änderung also erst ab der nächsten Sendung. Feld `stream.air_log` in `config.json`.
- **Leeren:** „Leeren …“ im Fenster löscht nach Rückfrage alle Einträge samt noch nicht übernommener Notfall-Zeilen. Während einer Sendung ist es gesperrt. Die Spielhistorie der Rotation bleibt.
- **Fenster:** Ansicht › Sendeprotokoll. Zeitraum wählen (letzte 24 Stunden, Monat, Quartal, letztes Quartal, alles), „Als CSV speichern“ schreibt die Tabelle mit Summen (gespielte und verschiedene Titel, Spielzeit, Hörer im Schnitt) für die Tabellenkalkulation.
- **Titelangaben** kommen aus den Titelinfos der Datei zum Spielzeitpunkt. Fehlen Komponist, Label oder ISRC in der Datei, bleibt die Spalte leer; das Fenster zählt, bei wie vielen Zeilen etwas fehlt. Ohne Titelinfos gilt der Dateiname (`Interpret - Titel`).
- **Ablage:** Tabelle `airplays` in der Bibliotheksdatenbank im Datenordner. Ein laufender Titel wird alle 10 Sekunden nachgetragen; ein Absturz kostet höchstens diese Spanne.
- **Notfall-Playlist:** woa-streamd kennt die Bibliothek nicht und schreibt seine Titel in `sendeprotokoll-notfall.jsonl` im Datenordner. Beim Öffnen des Fensters (und beim Aufruf von `air_log`) wandern sie ins Protokoll, Quelle „Notfall“.

**Hilfe zur Meldung:** Einstellungen › Radio › „Hilfe zur Meldung (GEMA, GVL)“, Vorgabe aus (Feld `meldehilfe`). Sie zeigt im Fenster die Zahlen für eine Anmeldung und eine Anleitung:

- **Sendedauer** und **Musikanteil** aus der Tabelle `air_sessions`. Eine Überblendung zählt einmal, Voice-Tracks und Sprechpausen sind Sendezeit ohne Musik, Jingles sind Musik, die Notfall-Playlist zählt ganz als Musik. Liegen im Zeitraum Sendungen von vor 0.42.58, steht „–“.
- **Hörer im Schnitt** über die ganze Sendezeit. Unterschiedliche Hörer pro Tag zählt WOA nicht.
- **Musiktitel in der Bibliothek** als Schätzung für die Zahl gespeicherter Titel.

Das Protokoll ist die Grundlage für eine Meldung an Verwertungsgesellschaften (in Deutschland GEMA und GVL). WOA meldet nichts selbst und ersetzt keine Rechtsberatung: Welche Angaben in welcher Form verlangt werden, steht im jeweiligen Lizenzvertrag.

## Lokale Verbindung Oberfläche → woa-streamd

**Unix:** Unix-Socket `link.sock` in `<datenordner>/streamd/`.

- Der Ordner hat Modus 0700, der Socket 0600. Fremde Benutzer kommen nicht an den Daemon.
- Ein Symlink als Ordner wird abgelehnt.

**Windows:** TCP auf 127.0.0.1.

**Für beide gilt:**

- Ein Token mit 64 Hex-Zeichen steht in `streamd.link` (Unix 0600) und wird in konstanter Zeit verglichen.
- Die Anmeldung hat feste Größe und eine Frist von 200 ms.
- Höchstens 4 Verbindungen warten gleichzeitig auf die Anmeldung. Kommt eine weitere, fliegt die älteste wartende.
- Nach erfolgreicher Anmeldung wird die Verbindung unter derselben Sperre aus der Warteliste genommen und kann nicht mehr verdrängt werden.
- Rahmen sind auf 1 MiB begrenzt, und die Größe wird vor jeder Allokation geprüft.

**Bekannter Rest (Windows):** Ein lokaler Prozess desselben Rechners kann durch viele Verbindungen
das Verbinden der Oberfläche stören. Senden kann er ohne Token nicht. Eine Named Pipe mit ACL nur für
den Benutzer wäre besser, ist aber mit `std` allein nicht sauber zu bauen und deshalb nicht gebaut.

## Fehlerbilder

| Anzeige / Log | Ursache | Abhilfe |
|---|---|---|
| „Kennwort abgelehnt“ | falsches Kennwort oder falsche Stream-ID | Kennwort-Datei prüfen; nächster Versuch nach 60 s |
| „verbinde neu“ mit Connect-Fehler | Server weg, Port zu, kein Netz | wartet selbst, Backoff bis 4 s |
| „Kennwortdatei … nicht lesbar“ | Datei fehlt | Datei anlegen (siehe oben) |
| „woa-streamd läuft schon“ | zweiter Start | nichts tun, WOA hängt sich an den laufenden an |
| Notfall-Playlist, obwohl WOA läuft | kein Ton im Sendemix (Stille unter −80 dBFS) oder Feeder getrennt | Wiedergabe prüfen; Status `ui_connected` |
| keine Hörerzahl, kein Titel | `admin_port` leer (Vorgabe); Titel nur bei lokalem Server | gewollt (Kennwort sonst in der URL) |

Logs: `<datenordner>/logs/streamd/`. Status: `<datenordner>/streamd-status.json`.
