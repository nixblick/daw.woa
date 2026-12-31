# Telemetrie und Feedback (`crates/telemetry`, `woa-telemetry`)

Stand 28.10.2026. Grundsätze im Konzept, Abschnitt „Logging, Telemetrie & Datenschutz“.

## Lokales Log

- `woa_telemetry::init(log_dir, upload)` richtet `tracing` ein: JSON-Zeilen in
  `<log_dir>/woa.JJJJ-MM-TT.log`, eine Datei je Tag, höchstens 30 Dateien (`LOG_RETENTION_DAYS`).
- Filter per Umgebungsvariable `WOA_LOG` (Syntax von `EnvFilter`), Standard `info`.
- Panic-Hook: schreibt Ort, Nachricht und Backtrace als `error` ins lokale Log und erzeugt das
  Upload-Ereignis `art = "panic"` (ohne Nachricht). Der vorige Hook läuft danach weiter.
- Nie aus dem Audio-Thread loggen (CLAUDE.md, Regel 1).

## Upload-Senke (Opt-in)

- Aus, solange `UploadConfig.enabled == false` oder `url` leer ist (Standard). Dann kein Thread,
  kein Netz.
- Erfasst wird über den tracing-Layer: jedes Ereignis mit Feld `art` (plus optional `wert`) und
  jedes `warn`/`error` (dann `art = log.warn`/`log.error`). Direkt: `Uploader::record(stufe, modul, art, wert)`.
- **Nur Code, Stufe, Zahl.** Nachricht und alle anderen Felder bleiben lokal. `modul` (aus dem
  tracing-Target, `::` → `.`) und `art` müssen `^[a-z0-9_.-]+$` sein (60/80 Zeichen), kein `..`,
  kein führender Punkt, keine Dateiendung (`scrub.rs`). Sonst wird das Ereignis verworfen.
- Gebündelt: ab `batch_size` (200) Ereignissen oder nach `interval` (300 s). HTTP (`ureq`) läuft
  nur im Thread `woa-telemetry-upload`; Erfassen ist `try_send` auf eine begrenzte Queue.
- 2xx = gespeichert, Puffer leeren. Alles andere: Puffer behalten (höchstens `max_buffer`,
  älteste fallen weg) und später erneut. Beim Beenden ein letzter Versuch.

### Wire-Vertrag: `POST <url>` (bretteins `/ingest` bzw. `/api/logs/ingest`)

```json
{"install_id":"<uuid>","app_version":"0.1.0","os":"linux",
 "ereignisse":[{"zeit_ms":1761600000000,"stufe":"warn","modul":"woa_engine","art":"xrun","wert":1}]}
```

Geprüft gegen den Server-Ingest, Stand 28.10.2026:

| Server erwartet | WOA schickt |
|---|---|
| `ereignisse` Liste, höchstens 2000 | ja, Puffer höchstens 2000 |
| `modul`/`art` Pflicht, `^[a-z0-9_.-]+$`, 60/80 Zeichen | Scrubber erzwingt dasselbe, strenger |
| `stufe` ≤ 20 Zeichen; `error`/`warn` zählen als Fehler/Warnung | `error`, `warn`, `info`, `debug` |
| `wert`, `zeit_ms` ganzzahlig, `zeit_ms` in ms-Epoche | `i64`, `u64` |
| `install_id` ≤ 64, `app_version` ≤ 32, `os` ≤ 32, optional | gesetzt, leer = weggelassen |
| Antwort 200 `{"accepted":n}`; 503 = nicht gespeichert | nur 2xx leert den Puffer |
| `Authorization: Bearer` nur, wenn der Server ein Token setzt | kein Token (die App trägt keine Geheimnisse) |

Folge: Der WOA-Server betreibt `/api/logs/ingest` ohne Token (wie bretteins mit leerem
`LOG_INGEST_TOKEN`); Schutz sind Whitelist für `modul`/`art` und Ratenbremse.

## Einstellungen und Opt-in (`apps/woa`, seit 0.1.15)

- `config.json` im Konfigurationsordner (`~/.config/woa/` bzw. `%APPDATA%\woa\`):
  `install_id` (zufällige UUID v4, beim ersten Start erzeugt, ohne Personenbezug),
  `telemetry_enabled` (`null` = noch nicht gefragt, `true`/`false`), optional `telemetry_url`
  (Standard `https://feedback.wironair.de/api/logs/ingest`) und `feedback_url`.
- Erster Start: Dialog „Fehlercodes senden?“. Ohne Ja bleibt die Senke aus (kein Thread, kein Netz).
  Später umschaltbar unter „Einstellungen“; gilt ab dem nächsten Start.
- `woa-headless log-test` schickt ohne `--url` an dieselbe Adresse.

## Datenschutz

Gesendet wird nur, wenn der Nutzer zugestimmt hat: Ereigniscode, Stufe, Zahl, Zeitpunkt, dazu
Installations-ID, App-Version und Betriebssystem. Keine Texte, Dateinamen, Pfade, Projektinhalte
oder Aufnahmen. Die Installations-ID ist Zufall und lässt sich durch Löschen von `install_id` in
`config.json` neu würfeln. Server: eigene Instanz, Aufbewahrung nach der Retention des Servers.

## Feedback

`submit_feedback(text, screenshot_png: Option<Vec<u8>>, &FeedbackMeta)` → `Result<Option<u64>>`
(Issue-Nummer, wenn der Server sie nennt). Blockierend, nie im Audio-/GUI-Thread aufrufen.

```json
{"kind":"feedback","title":"<erste Zeile, 80>","body":"<text>\n\nInstall: <id>","type":"bug",
 "trust":"L0","app":"0.1.0","appVersion":"0.1.0","os":"linux","installId":"<id>",
 "sentAt":1761600000000,"images":[{"name":"screenshot.png","content_b64":"…"}]}
```

Wie bretteins (`bretteins.desktop/app/core/src/feedback_req.rs`, Server `handle_feedback` und
`save_images`): `type` aus bug|idee|frage|lob (sonst leer → `feedback`), Text bis 20000 Zeichen,
Screenshot nur PNG bis 3 MB. Antwort 201/200 `{"ok":true,"issue":n}`; 429/502/503 → Fehler.

## Was ab 0.32.x zusätzlich gesendet wird (30.10.2026)

Alle 120 Sekunden statt alle 5 Minuten (André 30.10.). Weiter nur Bezeichner und Zahlen:

| `art` | `wert` | Woher |
|---|---|---|
| `log.warn.<datei>.<zeile>`, `log.error.<datei>.<zeile>` | 0 | jede Warnung/jeder Fehler ohne eigenes `art`; der Code-Ort statt der Nachricht |
| `span.<name>` | Dauer in ms | jede Aktion mit `#[tracing::instrument]`, die 20 ms oder länger dauert (z. B. `span.playlist_add`, `span.audio_load`, `span.show_load`, `span.dawproject_import`, `span.decode_file`, `span.ffmpeg_decode`, `span.export`, `span.render_stems`, `span.render_clips`, `span.load_wav`) |
| `ui.frame_slow` | längster Frame in ms | Oberfläche ruckelt (Frame ≥ 100 ms), höchstens einmal je Sekunde |
| Zusammenfassung alle 120 s | Zahl | `ui.frames`, `ui.fps`, `ui.frame_avg_ms`, `ui.frame_max_ms`, `ui.frames_slow`, `app.uptime_s`, `proc.rss_mb` und `proc.threads` (Linux und Windows), `proc.cpu_permille` (eigene Last der App, 1000 = alle Kerne voll), `project.tracks`, `project.clips`, `project.midi_notes`, `project.inserts`, `project.automation_points`, `soundfont.banks`, `soundfont.mb` (Samples der geladenen SoundFont-Bänke), `project.dirty`, `ui.zoom_pct`, `player.open`, `radio.underruns_total` |
| `audio.xruns`, `audio.cb_avg_pct`, `audio.cb_max_pct` | Zahl bzw. Prozent | mit der Zusammenfassung alle 120 s (#582): Aussetzer aller Ausgänge im Zeitraum, höchste mittlere und höchste Callback-Last (Prozent der Pufferzeit) über alle Ausgänge; im Log je Ausgang eine Zeile `audio summary` (`output`, `xruns`, `late`, `driver`, `cb_avg_pct`, `cb_max_pct`, `buffer_frames`, `rate`, `device`) |
| `audio.xrun` | neue Aussetzer | ein Ausgang hatte Aussetzer (Callback länger als sein Puffer oder Unterlauf vom Treiber), sofort, danach höchstens alle 10 s je Ausgang; im Log `WARN audio xrun` mit Ausgang, Abspielposition `beat` (Player), `playing`, aktiven Spuren und Inserts, Last, Puffer, Rate, Gerät |
| `ui.hang_open` | Dauer in ms | ein Frame hängt seit 2 s, danach alle 10 s erneut, auch wenn das Fenster nie mehr reagiert (Logzeile `ui stall`) |
| `radio.deck_return.fired` | Deck (0 bis 2) | „Zurück zur Playlist“ hat nach einem Deck die Playlist gestartet oder fortgesetzt (#645) |
| `radio.deck_return.skipped` | Grund: 1 Playlist lief schon, 2 Playlist leer, 3 Rückkehr am Deck aus, 4 Start gelang nicht | ein Deck ist zu Ende, die Playlist wurde nicht gestartet (#645) |
| `radio.voice.skipped` | 1 | ein Voice-Track ging nicht auf Sendung, weil er auf „prüfen“ steht (#644); ohne Namen des Tracks |
| `radio.stream_silent` | 1 | die Sendung ist still, obwohl am Pult etwas zu hören ist (oft Absicht: Playlist zu Ende) |
| `ui.stall_ended` | Gesamtdauer in ms | der gemeldete Hänger ist vorbei (Logzeile `ui stall ended`) |

### Radio-Teil: Meldungen und Bedienung (#647)

Alles feste Codes (`crates/radio/src/codes.rs`), nie der Text der Meldung, kein Titel, kein
Dateiname. `wert` ist, wo nichts anderes steht, das wievielte Auftreten seit Programmstart:
viermal dieselbe Meldung kommt als vier Zeilen mit 1 bis 4 an. Ab dem 21. Mal gehen nur noch
die Zweierpotenzen raus. Warnungen und Fehler sind zusätzlich auf 20 je Art und Minute gebremst.

| `art` | `wert` | Wann |
|---|---|---|
| `radio.playlist.move` | Anzahl | Eintrag verschoben |
| `radio.playlist.start` | Anzahl | Playlist gestartet oder fortgesetzt |
| `radio.playlist.stop` | Anzahl | Playlist gestoppt oder ausgeblendet (nicht Pause) |
| `radio.playlist.hold` | Millisekunden | Sendung war still, weil der nächste Titel noch lud |
| `radio.playlist.end` | Anzahl | Playlist von selbst zu Ende |
| `radio.voice.confirmed` | Anzahl | Voice-Track bestätigt |
| `radio.deck.start` | Deck (0 bis 2) | Deck gestartet |
| `radio.deck.end` | Deck (0 bis 2) | Deck zu Ende |
| `radio.cart.start` | Satz mal 100 plus Platz (206 = Satz 2, Cart 6) | Cart gestartet |
| `radio.cart.stop` | wie oben | Cart von Hand gestoppt |
| `radio.playlist.start_wait_ms` | Millisekunden | Start oder Sprung gedrückt, der Titel lud noch: so lange bis zum Start |
| `radio.deck.start_wait_ms` | Millisekunden | dasselbe für ein Deck |
| `radio.cart.start_wait_ms` | Millisekunden | dasselbe für ein Cart |
| `radio.command.wait_ms` | Millisekunden | Ein Befehl wartete 150 ms oder länger auf den Steuer-Thread, höchstens eine Zeile je Sekunde |

Meldungen auf dem Schirm, `wert` = Anzahl:

| `art` | Meldung |
|---|---|
| `radio.msg.command_lost` | Befehl verloren, Warteschlange voll |
| `radio.msg.preview_failed` | Vorhören ging nicht |
| `radio.msg.deck_failed`, `radio.msg.cart_failed`, `radio.msg.cart_key_failed` | Deck laden oder übernehmen, Cart belegen oder Satz wechseln, Cart-Taste |
| `radio.msg.playlist_failed`, `radio.msg.m3u_failed`, `radio.msg.rename_failed` | Playlist umbenennen oder löschen, M3U ein- oder auslesen, Umbenennen |
| `radio.msg.voice_edit_failed`, `radio.msg.cue_failed`, `radio.msg.dj_failed` | Voice-Track anlegen, ändern oder bestätigen, Cue-Punkte, DJ-Kommando |
| `radio.msg.playlist_empty` | Playlist ist leer |
| `radio.msg.track_load_failed`, `radio.msg.deck_load_failed`, `radio.msg.cart_load_failed`, `radio.msg.measure_failed` | Datei für Playlist, Deck oder Cart nicht ladbar bzw. nicht messbar |
| `radio.msg.voice_check`, `radio.msg.voice_skipped`, `radio.msg.voice_load_failed`, `radio.msg.voice_empty` | Voice-Track: bitte prüfen, übersprungen, nicht ladbar, leer |
| `radio.msg.event_missed`, `radio.msg.event_load_failed` | Zeit-Event verpasst, Datei nicht ladbar |
| `radio.msg.guests_no_network`, `radio.msg.guests_failed`, `radio.msg.guest_notice` | Browser-Gäste |
| `radio.msg.recording_failed`, `radio.msg.recording_stopped`, `radio.msg.recording_dropped`, `radio.msg.recording_space` | Mitschnitt gescheitert, angehalten, Ton verloren, wenig Platz |
| `radio.msg.party_failed`, `radio.msg.party_load_failed` | Party-Betrieb |
| `radio.msg.open_failed`, `radio.msg.pfl_off`, `radio.msg.pfl_failed` | Fehler beim Öffnen des Pults, Vorhören aus bzw. gescheitert |
| `radio.msg.trigger_failed`, `radio.msg.trigger_lost` | Ducking-Auslöser |
| `radio.msg.pult_missing`, `radio.msg.pult_failed`, `radio.msg.pult_lost`, `radio.msg.pult_mic` | Pult-Modus |
| `radio.msg.air_failed`, `radio.msg.no_station`, `radio.msg.streamd_failed` | Sendung lässt sich nicht starten |
| `radio.msg.streamd_restarted` | Der Sendeprozess endete mitten in der Sendung und startet neu |
| `radio.msg.reconnect_failed`, `radio.msg.output_lost` | Audio-Ausgang |
| `radio.msg.mic_back`, `radio.msg.mic_lost`, `radio.msg.mic_silent`, `radio.msg.mic_rate`, `radio.msg.mic_failed` | Mikrofon |
| `radio.msg.cart_keys`, `radio.msg.key_taken`, `radio.msg.drop_failed` | Tasten und Ablage |
| `radio.msg.still_loading` | Start, Sprung, Deck oder Cart gedrückt oder nächster Titel fällig, die lange Datei lädt noch im Hintergrund |
| `radio.msg.show_changed_outside`, `radio.msg.show_load_failed`, `radio.msg.save_failed` | radio.json |

Zeilen der Meldungszeile, einmal je Erscheinen: `radio.notice.pult_lost`,
`radio.notice.trigger_lost`, `radio.notice.stream_silent`, `radio.notice.emergency`,
`radio.notice.emergency_empty`, `radio.notice.stream`, `radio.notice.link`, `radio.notice.stuck`,
`radio.notice.phone`, `radio.notice.output`, `radio.notice.save`, `radio.notice.other`.

Sendung: Zähler aus dem Status von `woa-streamd` (#651). Die Oberfläche liest seine Status-Datei und meldet, wenn ein Zähler gewachsen ist, höchstens
alle 10 s je Code. `wert` ist der Stand seit Start von `woa-streamd`, nicht die Zahl der Meldungen.
Ohne laufende Oberfläche kommt nichts an.

| `art` | `wert` | Spricht für |
|---|---|---|
| `radio.stream.reconnects` | Verbindung zum Sendeserver verloren oder Verbindungsversuch gescheitert (jeder Versuch zählt) | Leitung oder Server |
| `radio.stream.bytes_dropped` | verworfene Bytes, weil sie nicht rausgingen | Leitung oder Server |
| `radio.stream.live_underruns` | kein Sendemix im Puffer trotz verbundener Oberfläche | Oberfläche lieferte `woa-streamd` zu spät |
| `radio.stream.stalls` | `woa-streamd` stand selbst und hat Rückstand übersprungen, für den kein Ton mehr im Puffer lag oder der über 3 s war („stream stalled, skipping backlog“) | der Rechner, nicht die Leitung |
| `radio.stream.gaps` | Pausen des Sende-Takts ab 0,5 s, auch solche, die er ohne Tonverlust aufgeholt hat | siehe unten |

Zu jeder Meldung von `radio.stream.gaps` gehören drei Werte der längsten Pause der letzten 30 s:
`radio.stream.gap_ms` (Dauer), `radio.stream.gap_work_ms` (davon in der eigenen Runde verbracht) und
`radio.stream.gap_free_mb` (freier Arbeitsspeicher des Rechners direkt danach).

- Arbeit nahe 0: Der Prozess bekam keine Rechenzeit, der Rechner war überlastet oder stand.
- Arbeit fast so lang wie die Pause: Der Takt hing in einem eigenen Schritt, oder er wurde mitten darin angehalten.
- `stalls` ohne `gaps`: Der Rückstand wuchs langsam, viele kurze Verzögerungen statt einer Pause.

Seit 0.42.75 lädt `woa-streamd` auch selbst hoch, mit derselben Zustimmung und Installations-ID aus
`config.json`. Zieht der Nutzer sie zurück, hört er nach höchstens 5 s auf. Alle 2 min und am Ende
der Sendung:

| `art` | `wert` |
|---|---|
| `radio.stream.peak_permille` | höchste Spitze des Streams vor dem Encoder: 1000 = 0 dBFS, 891 = -1 dBFS; ab 1000 übersteuert es |
| `radio.stream.lufs_tenths` | Lautheit in Zehnteln unter null: 140 = -14,0 LUFS; fehlt bei Stille |
| `radio.machine.mem_free_mb`, `radio.machine.mem_used_pct` | wenigster freier Arbeitsspeicher in MB, höchste Belegung in Prozent |
| `radio.machine.cpu_max_pct`, `radio.machine.cpu_avg_pct` | Last aller Kerne: höchste über 5 s, Mittel |
| `radio.machine.disk_wait_ms` | längstes Schreiben der kleinen Status-Datei |
| `radio.machine.cores` | Zahl der Kerne, mit Hyper-Threading |
| `radio.machine.on_mains` | 1 = am Netz, 0 = Akku; fehlt, wenn unbekannt |
| `radio.machine.clock_pct` | Takt in Prozent des Nenntakts, Mittel aller Kerne; fehlt, wenn unbekannt |
| `radio.streamd.cpu_permille` | eigene Last des Sendeprozesses, 1000 = alle Kerne voll |
| `radio.memory.paged_ms` | bevorstehender Ton war ausgelagert (Speicher knapp) und kam rechtzeitig zurück, Dauer der längsten Runde in ms, höchstens einmal je Minute |

Woher die Last kommt, zeigt der Vergleich: `radio.machine.cpu_avg_pct` gegen `proc.cpu_permille` und
`radio.streamd.cpu_permille`, beide durch zehn geteilt. Bleibt viel übrig, rechnet ein anderes
Programm. Volle Last bei niedrigem `clock_pct` heißt, dass sich der Rechner selbst bremst.

Einzelne Ereignisse. Ohne Angabe ist `wert` 0.

| `art` | Bedeutung, `wert` |
|---|---|
| `radio.streamd.connected` | Verbindung zum Sendeserver steht, 1 |
| `radio.streamd.connect_failed`, `radio.streamd.connection_lost`, `radio.streamd.title_failed` | Verbindungsversuch gescheitert, Verbindung abgerissen, Titel nicht angenommen; 1 Server nicht erreichbar, 2 Kennwort abgelehnt, 3 Quelle belegt, 4 anders abgelehnt, 5 Leitung abgerissen |
| `radio.streamd.loop_gap` | Pause des Sende-Takts ab 0,5 s, Millisekunden |
| `radio.streamd.loop_gap_lock_ms` | zu jeder Pause: Warten auf den Empfang vom Pult, Millisekunden |
| `radio.streamd.loop_gap_blocks` | zu jeder Pause: in dieser Runde kodierte Blöcke zu 20 ms; viele heißt, er holte Rückstand auf |
| `radio.streamd.loop_gap_cpu_ms` | zu jeder Pause: eigene Rechenzeit des Sende-Takts, Millisekunden; viel weniger als die Pause heißt, er bekam keinen Kern |
| `radio.recording.start`, `radio.recording.stop` | Mitschnitt beginnt, 1; endet, aufgenommene Sekunden |
| `radio.recording.slow_ms` | Ein Schreibvorgang des Mitschnitts dauerte so viele Millisekunden (ab 500, höchstens einmal je Minute). Er hält nur den Mitschnitt auf, nicht das Pult |
| `radio.process.throttled`, `radio.process.priority_failed` | Windows: Energiesparen nicht abgeschaltet, Vorrang nicht erhöht |
| `radio.streamd.stalled` | Rückstand übersprungen, Blöcke zu 20 ms |
| `radio.streamd.buffer_gap` | Puffer leer gelaufen oder gekürzt, wie oft seit der letzten Meldung |
| `radio.streamd.emergency_on` | Notfall-Playlist beginnt: 1 Stille vom Pult, 2 Oberfläche weg |
| `radio.streamd.emergency_off` | Notfall-Playlist vorbei, Dauer in Sekunden |
| `radio.streamd.emergency_empty`, `radio.streamd.emergency_from_show` | Notfall-Playlist leer; stattdessen läuft die Sende-Playlist |
| `radio.streamd.emergency_file`, `radio.streamd.emergency_folder`, `radio.streamd.show_unreadable` | Datei, Ordner oder Sendung für den Notfall nicht lesbar |
| `radio.streamd.signed_off_without_ui` | Oberfläche blieb weg, Sendung beendet |
| `radio.streamd.encode_failed`, `radio.streamd.thread_failed`, `radio.streamd.accept_failed`, `radio.streamd.bad_rate` | MP3-Encoder, Thread oder lokale Verbindung |
| `radio.streamd.status_not_written`, `radio.streamd.airlog_not_written` | Status oder Sendeprotokoll nicht geschrieben |
| `radio.streamd.config_unreadable`, `radio.streamd.failed` | Einstellungen nicht lesbar, Sendeprozess mit Fehler beendet |
| `radio.streamd.link_lost`, `radio.streamd.stop_timeout`, `radio.streamd.killed`, `radio.streamd.not_ended` | aus Sicht der Oberfläche: Verbindung zum Sendeprozess weg, Prozess endet nicht |

Gesangseinsatz (Ramp) je gemessenem Playlist-Titel, `wert` = wie oft seit Programmstart:

| `art` | Bedeutung |
|---|---|
| `radio.vocal.found` | Schätzung gefunden |
| `radio.vocal.none.no_rise` | nirgends ein deutlicher Anstieg |
| `radio.vocal.none.from_start` | Gesang ab der ersten Sekunde |
| `radio.vocal.none.unclear` | schon vor dem Einsatz klingt es halb nach Gesang |
| `radio.vocal.none.too_late` | Einsatz nach 45 s |
| `radio.vocal.none.quiet`, `radio.vocal.none.low_rate` | stiller Titel, zu niedrige Dateirate |

Vorrat: `radio.cart_stock_mb`, `wert` = MB im Speicher, sobald nach dem Start alle Cart-Sätze geladen
sind oder der Platz dafür aufgebraucht ist.

Cart-Wall: `radio.cart_set.switch_ms`, `wert` = Millisekunden, bis nach einem Satzwechsel alle
Carts geladen sind.

Zustand mit der Zusammenfassung alle 120 s (Modul `woa_telemetry`):

| `art` | `wert` |
|---|---|
| `radio.onair` | 1 = das Pult sendet |
| `radio.playlist.len` | Einträge der Playlist |
| `radio.playlist.running` | 1 = Playlist läuft |
| `radio.voice.check_count` | Voice-Tracks auf „prüfen“ |
| `radio.messages_visible` | höchste Zahl gleichzeitig gestapelter Meldungszeilen seit der letzten Zusammenfassung (höchstens 3) |
| `radio.option.cart_stock` | 1 = „Alle Cart-Sätze in den Speicher laden“ ist an |
| `radio.option.spare_titles` | 1 = „Mehrere Titel im Voraus laden“ ist an |
| `radio.option.gentle_loading` | 1 = „Beim Laden Rücksicht auf die Sendung nehmen“ ist an |
| `radio.option.reuse_measured` | 1 = „Lautheit nur einmal messen“ ist an |
| `radio.option.prompt_air` | 1 = „Sendung bevorzugt behandeln“ ist an |
| `radio.emergency_playlist.len` | Dateien der Notfall-Playlist, nur während der Sendung |

Die Werte `radio.option.*` (Einstellungen › Radio › Laden und Rechenzeit) kommen zusätzlich sofort, wenn
jemand den Schalter umlegt. So lässt sich eine Sendung mit und ohne eine Neuerung vergleichen.

Warnungen des Radio-Teils tragen feste Namen (`radio.pult_faults`, `radio.mic_faults`,
`radio.output_lost`, `radio.track_load_failed` usw.) statt `log.warn.<datei>.<zeile>`.

**Hänger-Wächter (#583):** Gemessen werden der gezeichnete Frame und die Arbeit davor im
UI-Thread (`App::logic`: KI-Werkzeuge, Graph, Laden). Vor teuren Schritten setzt der UI-Thread
einen kurzen Aktionsnamen (`woa_telemetry::action`: `MCP <werkzeug>`, `Projekt laden`,
`Projekt speichern`, `Graph neu bauen`, `Bank laden`, `Plugins suchen`, `Sendemixer öffnen`);
`ui stall` und `ui stall ended` nennen ihn im Feld `action` (verschachtelt `a > b`). Ab 10 s
schreibt der Wächter einmal je Hänger `ui stall stack` mit dem Stack des UI-Threads, nur in Datei
und Protokoll, nie in den Upload: unter Windows x64 je Frame `modul+0xoffset` (Funktionsnamen
mit der PDB desselben Builds), auf anderen Systemen nur die Aktionen. Der Aktionsname geht nicht
in den Upload, nur `art` und Dauer.

Auswertung auf dem Server: Datenbank `woa_stats`, Tabelle `log_lines` (Spalte `ms` = `wert`).
