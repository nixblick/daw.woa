# daw.woa – WOA, Wir on Air

Radio-DAW in Rust für Linux und Windows, GPLv3. Drei Modi (Produzent, Radio, Party) auf einer Engine;
Mensch und KI-Agent (MCP) gleichberechtigt.

**Das vollständige Konzept steht in [`docs/konzept.md`](docs/konzept.md). Vor jeder Arbeit lesen.**
Was dort steht, gilt; diese Datei wiederholt nur die Regeln, die bei jeder Zeile Code gelten.

## Echtzeit- und Stabilitätsregeln

Diese Regeln stehen wörtlich in der `CLAUDE.md` und gelten für jede Zeile Code.

1. Im Audio-Thread: keine Allokation, kein Mutex, kein I/O, kein Logging.
2. Kommunikation nur über lock-free Queues (`rtrb`).
3. Struktur-Änderungen baut der Control-Thread als neuen Graphen, atomarer Tausch (`arc-swap`), Freigabe außerhalb des Audio-Threads (`basedrop`).
4. Buffer vorab allokieren; Parameter glätten gegen Zipper-Noise.
5. Tests mit `assert_no_alloc` um jeden Process-Call.
6. Kein `unwrap()` außerhalb von Tests; jeder Fehler wird geloggt und sauber behandelt.
7. Autosave alle paar Sekunden, Wiederherstellung nach Absturz.
8. Stream-Prozess getrennt von der Oberfläche; Notfall-Playlist bei Ausfall.
9. Vor jedem Release ein Dauertest von mindestens 8 Stunden Radio-Betrieb ohne Underrun.

## Architektur in einem Satz

GUI und Agent schreiben nie direkt in die Engine. Beide schicken Commands an eine gemeinsame Schicht
(`crates/model`); daraus entstehen Undo, Projektdatei und der Audio-Graph. Stream-Encoder und
Notfall-Playlist laufen als eigener Prozess (`apps/woa-streamd`).

## Arbeitsweise

1. Pro Session ein klar umrissenes Feature aus dem aktuellen Meilenstein (Issues mit Label `milestone`,
   M0–M11 der Reihe nach), mit Akzeptanzkriterium. **Plan-Mode zuerst**, Code erst nach Andrés OK.
2. Kleine Commits, ein Feature pro Branch, Merge nur bei grüner CI:
   `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo fmt --check`, `cargo deny check`.
   Lokal (Notebook: viel Speicher, wenig Kerne) nur die geänderten Crates mit `scripts/schnelltest.sh -p <Crate>`
   (tagsüber volle Leistung, nachts sparsam; André, 29.12.2026) und `--clippy`; die volle Testsuite
   läuft nur in der CI, die auf `main` Pflicht ist (André, 30.10.2026). Ein Rust-Bau gleichzeitig,
   `CARGO_TARGET_DIR` unter `~/.cache`, nie unter `/tmp`.
   **Vor jedem Push `scripts/vorflug.sh`** (fmt --check, clippy -D warnings, test; lokal mit
   `-p <Crate>` für die geänderten Crates). Ein vergessenes `cargo fmt` war zweimal Anlass für rote
   CI-Mails (André 03.11.2026). Optionaler Hook je Klon, prüft vor jedem Push nur das Format:
   `git config core.hooksPath scripts/hooks` (aus: `git config --unset core.hooksPath`).
   Tests warten auf Ereignisse statt auf feste Uhrzeiten und setzen keine engen Wandzeit-Grenzen;
   Leistungsmessungen sind in der CI (`CI` gesetzt) nur grobe Schranken.
3. Golden-File-Tests für den Klang (`tests/golden/`), `assert_no_alloc` für Echtzeit,
   Snapshot-Tests (`insta`) für das Projektformat.
4. Testen per Feedback-Button: Screenshot plus Hinweis wird Issue, Agent arbeitet Issues ab.
5. Regelmäßige Telemetrie-Auswertung durch Claude Code; Auffälligkeiten werden Issues.
6. Ab und zu Architektur-Review, damit die Codebasis verständlich bleibt.
7. **Abnahme in Paketen** (André, 29.10.2026: „ich will nicht jede funktion einzeln abnehmen … ich nehme pakete ab“).
   Claude baut ein ganzes Nutzer-Paket (z. B. Aufnehmen + Abspielen + Speichern) am Stück, prüft selbst
   (Tests, Probelauf am Gerät) und merged grüne PRs ohne Rückfrage. André nimmt nur das fertige Paket ab,
   mit einer kurzen Klickliste in `docs/abnahme.md`. Keine Einzel-Rückfragen je Funktion.
   **Prüfpunkte (André 02.11.2026):** Jeder PR mit für Nutzer sichtbarer Änderung trägt seine Prüfpunkte in
   `docs/abnahme.json` ein (Fenster Entwickler › Abnahme). Bei der Auswertung der Rückmeldungen werden
   Punkte mit „ok“ dort entfernt; ein geänderter Punkt bekommt eine neue `version`. WOA blendet auf dem
   Gerät mit „Geht“ abgenommene Punkte je id+version aus (`abnahme-erledigt.json` im Datenordner).
   Tests senden nie an den echten Feedback-Server (`feedback::may_send`).
8. Nach jeder Änderung: `CHANGELOG.md` und Workspace-Version nachziehen, commit, push.
   **Fällt ein Dauertest durch**, wird er ohne Rückfrage in der nächsten Nacht wiederholt (André, 25.12.2026).
9. Crate-Versionen und Pflegestand vor dem Einbinden prüfen; die Liste im Konzept ist nicht frisch recherchiert.

## Geheimnisse

Nie im Repo. Vault: `~/.secrets/daw.woa/`. Die App enthält keine GitHub-Zugangsdaten; Feedback und
Telemetrie gehen an den eigenen Server (`server/`), der die Issues erzeugt.

**Das Repo ist öffentlich** (André, 30.10.2026). Nichts Internes hinein: keine Servernamen, IPs,
Pfade unter `/home/<name>`, internen Repos oder Token-Listen, keine Runbooks für André, keine
Mitbewerber-Analysen, keine geklonten Referenz-Repos. Solches liegt lokal unter `docs/intern/`
(gitignored). In Code und Doku heißt der Server nur „eigener Server“.

## Gestaltung

`docs/design/woa-design-system/README.md` ist die verbindliche Gestaltungsvorgabe für `crates/gui`:
Tokens (`tokens.json`) sind verbindlich, die Screen-Entwürfe sind Zielbilder.

**Einstellungen einsortieren** (André, 03.11.2026): Jede Einstellung ist ein Eintrag im Register
`crates/gui/src/settings.rs` (Bereich, Gruppe, Titel, Suchwörter mit Umgangssprache, Felder); Fenster,
Filter und Menü-Abkürzungen bauen sich daraus. Betrifft sie nur eine Ansicht → deren Bereich (Radio,
Party, Produzent). Braucht sie ein fremdes Konto oder einen Schlüssel → „Dienste und Konten“, Gruppe
nach Zweck (Assistent, Stimmen und Klänge, Steuerung von außen …; fehlt der Zweck, neue Gruppe).
Sonst → Allgemein bzw. Audio und Geräte. Neue Einstellung = Register-Eintrag, kein Umbau.
**Audio-Geräte an einem Ort** (André, 03.11.2026): Soundkarten (Ausgänge, Vorhören, Mikrofon, Telefon,
Pult-Eingang) werden nur im Fenster „Audio-Geräte“ (`outputs_ui.rs`) gewählt. Andere Stellen verweisen
dorthin, keine zweiten Wähler (Test `devices_are_listed_only_here`). Ausnahme: Aufnahmequelle je Spur.

## Struktur

`crates/` Bibliotheken (model, engine, dsp, io, library, plugins, radio, stream, guests, remote, agent,
telemetry, updater, gui) · `apps/` woa, woa-headless, woa-streamd · `server/` Feedback/Telemetrie ·
`packaging/` MSI, AppImage, Flatpak · `docs/` Konzept, Anleitungen, Sound-Lizenzen · `tests/golden/` Referenz-Renders.
