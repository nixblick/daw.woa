//! Sendeprotokoll (#633): was auf Sendung lief, wie lange und vor wie vielen Hörern. Die Zeilen
//! liegen in der Tabelle `airplays` der Bibliotheksdatenbank; [`export_csv`] macht daraus die
//! Datei, die als Grundlage für eine Meldung an Verwertungsgesellschaften dient. Gemeldet wird
//! hier nichts.
//!
//! Die Titelangaben einer Zeile sind Abzüge zum Spielzeitpunkt ([`credits_for`]): Wer die Datei
//! später umbenennt oder umtaggt, ändert das Protokoll nicht.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{OptionalExtension, params};
use woa_engine::localtime::{Zone, civil};

use crate::tags::{self, Credits};
use crate::{Library, Result};

/// Quelle der Zeilen aus der Notfall-Playlist.
pub const EMERGENCY_SOURCE: &str = "Notfall";

/// Eine neue Zeile.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewAirplay {
    /// Unix-Sekunden des Beginns.
    pub started: i64,
    pub seconds: f64,
    pub path: String,
    /// Woher der Ton kam, z. B. „Playlist“, „Deck A“, „Notfall“.
    pub source: String,
    pub credits: Credits,
    pub listeners_avg: Option<f64>,
    pub listeners_peak: Option<u32>,
    /// Vom Stream-Prozess aus der Notfall-Playlist gesendet.
    pub emergency: bool,
}

/// Eine Zeile des Protokolls.
#[derive(Debug, Clone, PartialEq)]
pub struct Airplay {
    pub id: i64,
    pub play: NewAirplay,
}

/// Titelangaben für eine Datei zum Spielzeitpunkt: aus den Tags, und wo die schweigen, aus dem
/// angezeigten Namen (`Interpret - Titel`, sonst der ganze Name als Titel). Eine nicht lesbare
/// Datei ergibt nur die Angaben aus dem Namen.
pub fn credits_for(path: &Path, shown: &str) -> Credits {
    let mut c = match tags::read_credits(path) {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(error = %e, "air log: no tags, using the shown name");
            Credits::default()
        }
    };
    let shown = shown.trim();
    let (artist, title) = match shown.split_once(" - ") {
        Some((a, t)) => (a.trim(), t.trim()),
        None => ("", shown),
    };
    if c.title.is_empty() {
        c.title = title.to_string();
        if c.artist.is_empty() {
            c.artist = artist.to_string();
        }
    }
    c
}

impl Library {
    /// Legt eine Zeile an und gibt ihre Nummer zurück.
    pub fn airplay_start(&self, a: &NewAirplay) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO airplays(started, seconds, path, source, title, artist, album, year, \
             composer, label, isrc, listeners_avg, listeners_peak, emergency) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                a.started,
                a.seconds,
                a.path,
                a.source,
                a.credits.title,
                a.credits.artist,
                a.credits.album,
                a.credits.year,
                a.credits.composer,
                a.credits.label,
                a.credits.isrc,
                a.listeners_avg,
                a.listeners_peak,
                a.emergency,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Trägt den Stand eines laufenden oder beendeten Titels nach.
    pub fn airplay_progress(
        &self,
        id: i64,
        seconds: f64,
        listeners_avg: Option<f64>,
        listeners_peak: Option<u32>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE airplays SET seconds = ?2, listeners_avg = ?3, listeners_peak = ?4 \
             WHERE id = ?1",
            params![id, seconds, listeners_avg, listeners_peak],
        )?;
        Ok(())
    }

    /// Übernimmt Titel, die der Stream-Prozess aus der Notfall-Playlist gesendet hat
    /// (Beginn, Sekunden, Datei). Schon bekannte bleiben, wie sie sind; die Tags werden nur
    /// für neue gelesen. Gibt die Zahl der neuen Zeilen zurück.
    pub fn airplay_import_emergency(
        &self,
        plays: &[(i64, f64, std::path::PathBuf)],
    ) -> Result<usize> {
        let mut added = 0;
        for (started, seconds, file) in plays {
            let path = file.to_string_lossy().into_owned();
            let known: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM airplays WHERE started = ?1 AND path = ?2 AND emergency = 1",
                    params![started, path],
                    |r| r.get(0),
                )
                .optional()?;
            if known.is_some() {
                continue;
            }
            let shown = file
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.airplay_start(&NewAirplay {
                started: *started,
                seconds: *seconds,
                path,
                source: EMERGENCY_SOURCE.into(),
                credits: credits_for(file, &shown),
                emergency: true,
                ..NewAirplay::default()
            })?;
            added += 1;
        }
        Ok(added)
    }

    /// Löscht das ganze Sendeprotokoll und gibt die Zahl der Zeilen zurück. Die Spielhistorie
    /// der Rotation (`plays`) bleibt.
    pub fn airplays_clear(&self) -> Result<usize> {
        self.transaction(|l| {
            l.conn.execute("DELETE FROM air_sessions", [])?;
            Ok(l.conn.execute("DELETE FROM airplays", [])?)
        })
    }

    /// Legt eine Sendung an (`id` = `None`) oder trägt ihren Stand nach; gibt die Nummer zurück.
    pub fn air_session_save(&self, id: Option<i64>, s: &AirSession) -> Result<i64> {
        let values = params![
            s.started,
            s.seconds,
            s.music_seconds,
            s.listener_seconds,
            s.listener_time,
            s.listeners_peak,
            id
        ];
        // `id` NULL vergibt SQLite selbst.
        self.conn.execute(
            "INSERT OR REPLACE INTO air_sessions(started, seconds, music_seconds, \
             listener_seconds, listener_time, listeners_peak, id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            values,
        )?;
        Ok(id.unwrap_or_else(|| self.conn.last_insert_rowid()))
    }

    /// Zahlen für eine Anmeldung zum Zeitraum `from <= started < to`; `rows` sind dessen Zeilen.
    pub fn air_figures(&self, from: i64, to: i64, rows: &[Airplay]) -> Result<Figures> {
        let mut st = self.conn.prepare(
            "SELECT started, seconds, music_seconds, listener_seconds, listener_time, \
             listeners_peak FROM air_sessions WHERE started >= ?1 AND started < ?2",
        )?;
        let sessions = st
            .query_map([from, to], |r| {
                Ok(AirSession {
                    started: r.get(0)?,
                    seconds: r.get(1)?,
                    music_seconds: r.get(2)?,
                    listener_seconds: r.get(3)?,
                    listener_time: r.get(4)?,
                    listeners_peak: r.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let first: Option<i64> =
            self.conn
                .query_row("SELECT min(started) FROM air_sessions", [], |r| r.get(0))?;
        let stock: i64 = self.conn.query_row(
            "SELECT count(*) FROM tracks WHERE kind = 'music'",
            [],
            |r| r.get(0),
        )?;
        let mut f = Figures {
            stock: stock.max(0) as usize,
            // Live gespielt, bevor es Sendezeiten gab: Die Summe wäre zu klein.
            incomplete: rows
                .iter()
                .any(|r| !r.play.emergency && first.is_none_or(|t| r.play.started < t)),
            ..Figures::default()
        };
        let (mut listeners, mut time) = (0.0, 0.0);
        for s in &sessions {
            f.seconds += s.seconds;
            f.music_seconds += s.music_seconds;
            listeners += s.listener_seconds;
            time += s.listener_time;
        }
        // Die Notfall-Playlist läuft ohne Oberfläche, also außerhalb der Sendezeiten oben; sie
        // ist durchgehend Musik.
        for r in rows.iter().filter(|r| r.play.emergency) {
            f.seconds += r.play.seconds;
            f.music_seconds += r.play.seconds;
        }
        f.listeners_avg = (time > 0.0).then_some(listeners / time);
        Ok(f)
    }

    /// Zeilen mit Beginn in `from <= started < to`, älteste zuerst.
    pub fn airplays_between(&self, from: i64, to: i64) -> Result<Vec<Airplay>> {
        let mut st = self.conn.prepare(
            "SELECT id, started, seconds, path, source, title, artist, album, year, composer, \
             label, isrc, listeners_avg, listeners_peak, emergency FROM airplays \
             WHERE started >= ?1 AND started < ?2 ORDER BY started, id",
        )?;
        let rows = st.query_map([from, to], |r| {
            Ok(Airplay {
                id: r.get(0)?,
                play: NewAirplay {
                    started: r.get(1)?,
                    seconds: r.get(2)?,
                    path: r.get(3)?,
                    source: r.get(4)?,
                    credits: Credits {
                        title: r.get(5)?,
                        artist: r.get(6)?,
                        album: r.get(7)?,
                        year: r.get(8)?,
                        composer: r.get(9)?,
                        label: r.get(10)?,
                        isrc: r.get(11)?,
                    },
                    listeners_avg: r.get(12)?,
                    listeners_peak: r.get(13)?,
                    emergency: r.get(14)?,
                },
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
}

/// Eine Sendung am Stück (siehe `woa_radio::airlog::Session`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AirSession {
    pub started: i64,
    pub seconds: f64,
    pub music_seconds: f64,
    pub listener_seconds: f64,
    pub listener_time: f64,
    pub listeners_peak: Option<u32>,
}

/// Zahlen, nach denen eine Anmeldung fragt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Figures {
    /// Sekunden auf Sendung, mit Moderation und Pausen.
    pub seconds: f64,
    /// Davon mit Musik; Überblendungen zählen einmal.
    pub music_seconds: f64,
    /// Hörer im Schnitt über die Sendezeit, für die eine Zahl da war.
    pub listeners_avg: Option<f64>,
    /// Musiktitel in der Bibliothek, nur eine Schätzung für „gespeicherte Titel“.
    pub stock: usize,
    /// Im Zeitraum liegen Titel aus der Zeit, als WOA die Sendezeit noch nicht mitschrieb.
    pub incomplete: bool,
}

impl Figures {
    /// Musikanteil in Prozent; `None` ohne Sendezeit oder bei unvollständigen Daten.
    pub fn music_percent(&self) -> Option<f64> {
        (!self.incomplete && self.seconds > 0.0)
            .then(|| (self.music_seconds / self.seconds * 100.0).clamp(0.0, 100.0))
    }

    /// Beschriftung und Wert je Zahl, für Fenster und CSV. `–`, wo WOA es nicht weiß.
    pub fn lines(&self) -> [(&'static str, String); 4] {
        let none = || "–".to_string();
        let known = !self.incomplete && self.seconds > 0.0;
        [
            (
                "Sendedauer",
                if known {
                    length_text(self.seconds)
                } else {
                    none()
                },
            ),
            (
                "Musikanteil",
                self.music_percent()
                    .map_or_else(none, |p| format!("{p:.0} %")),
            ),
            (
                "Hörer im Schnitt der Sendezeit",
                self.listeners_avg
                    .filter(|_| known)
                    .map_or_else(none, number_text),
            ),
            (
                "Musiktitel in der Bibliothek (Schätzung)",
                self.stock.to_string(),
            ),
        ]
    }
}

/// Summen über einen Zeitraum.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub plays: usize,
    /// Verschiedene Dateien.
    pub distinct: usize,
    /// Summe der gespielten Sekunden.
    pub seconds: f64,
    /// Hörer im Schnitt, gewichtet mit der Spielzeit; `None` ohne Hörerzahlen.
    pub listeners_avg: Option<f64>,
    pub listeners_peak: Option<u32>,
}

pub fn summary(rows: &[Airplay]) -> Summary {
    let mut s = Summary {
        plays: rows.len(),
        distinct: rows
            .iter()
            .map(|r| r.play.path.as_str())
            .collect::<HashSet<_>>()
            .len(),
        ..Summary::default()
    };
    let (mut weighted, mut time) = (0.0, 0.0);
    for p in rows.iter().map(|r| &r.play) {
        s.seconds += p.seconds;
        if let Some(avg) = p.listeners_avg {
            weighted += avg * p.seconds;
            time += p.seconds;
        }
        if let Some(peak) = p.listeners_peak {
            s.listeners_peak = Some(s.listeners_peak.map_or(peak, |m| m.max(peak)));
        }
    }
    s.listeners_avg = (time > 0.0).then_some(weighted / time);
    s
}

/// `TT.MM.JJJJ` in der Zone.
pub fn date_text(unix: i64, zone: Zone) -> String {
    let (y, m, d) = civil(zone.local(unix).day);
    format!("{d:02}.{m:02}.{y}")
}

/// `HH:MM:SS` in der Zone.
pub fn time_text(unix: i64, zone: Zone) -> String {
    let l = zone.local(unix);
    format!("{:02}:{:02}:{:02}", l.hour, l.minute, l.second)
}

/// Dauer als `M:SS` bzw. `H:MM:SS`, auf Sekunden gerundet.
pub fn length_text(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Zahl mit Komma und einer Nachkommastelle (deutsche Tabellenkalkulation).
pub fn number_text(v: f64) -> String {
    format!("{v:.1}").replace('.', ",")
}

/// Ein Feld für die CSV-Datei: Zeilenumbrüche werden Leerzeichen, Trennzeichen und
/// Anführungszeichen werden eingefasst, und ein Feld, das eine Tabellenkalkulation als Formel
/// läse (`=`, `+`, `-`, `@` am Anfang), bekommt ein Hochkomma davor. Tags kommen aus fremden
/// Dateien.
fn field(s: &str) -> String {
    let mut v: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if v.starts_with(['=', '+', '-', '@']) {
        v.insert(0, '\'');
    }
    if v.contains([';', '"']) {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v
    }
}

/// Kopfzeile der CSV-Datei.
pub const CSV_HEADER: [&str; 14] = [
    "Datum",
    "Uhrzeit",
    "Dauer",
    "Sekunden",
    "Titel",
    "Interpret",
    "Album",
    "Jahr",
    "Komponist",
    "Label",
    "ISRC",
    "Quelle",
    "Hörer Schnitt",
    "Hörer Spitze",
];

/// Das Protokoll als CSV: Semikolon-getrennt, UTF-8 mit BOM und CRLF (so öffnet es eine
/// deutsche Tabellenkalkulation richtig), Zeiten in `zone`. Unter den Zeilen stehen die Summen.
///
/// Mit `figures` folgen die Zahlen für die Anmeldung.
pub fn export_csv(rows: &[Airplay], zone: Zone, figures: Option<&Figures>) -> String {
    let mut out = String::from("\u{feff}");
    let mut line = |cells: &[String]| {
        out.push_str(&cells.join(";"));
        out.push_str("\r\n");
    };
    let head: Vec<String> = CSV_HEADER.iter().map(|s| (*s).to_string()).collect();
    line(&head);
    for p in rows.iter().map(|r| &r.play) {
        let c = &p.credits;
        line(&[
            date_text(p.started, zone),
            time_text(p.started, zone),
            length_text(p.seconds),
            format!("{}", p.seconds.max(0.0).round() as u64),
            field(&c.title),
            field(&c.artist),
            field(&c.album),
            field(&c.year),
            field(&c.composer),
            field(&c.label),
            field(&c.isrc),
            field(&p.source),
            p.listeners_avg.map(number_text).unwrap_or_default(),
            p.listeners_peak.map(|n| n.to_string()).unwrap_or_default(),
        ]);
    }
    let s = summary(rows);
    line(&[]);
    line(&["Gespielte Titel".into(), s.plays.to_string()]);
    line(&["Verschiedene Titel".into(), s.distinct.to_string()]);
    line(&["Spielzeit".into(), length_text(s.seconds)]);
    line(&["Spielzeit in Minuten".into(), number_text(s.seconds / 60.0)]);
    line(&[
        "Hörer im Schnitt".into(),
        s.listeners_avg.map(number_text).unwrap_or_default(),
    ]);
    line(&[
        "Hörer Spitze".into(),
        s.listeners_peak.map(|n| n.to_string()).unwrap_or_default(),
    ]);
    if let Some(f) = figures {
        line(&[]);
        line(&["Zahlen für die Anmeldung".into()]);
        for (name, value) in f.lines() {
            line(&[name.into(), value]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MIGRATIONS;

    /// 31.12.2026 23:58:30 MEZ.
    const NYE: i64 = 1_798_757_910;

    fn play(started: i64, seconds: f64, artist: &str, title: &str) -> NewAirplay {
        NewAirplay {
            started,
            seconds,
            path: format!("/m/{artist} - {title}.mp3"),
            source: "Playlist".into(),
            credits: Credits {
                title: title.into(),
                artist: artist.into(),
                ..Credits::default()
            },
            ..NewAirplay::default()
        }
    }

    #[test]
    fn a_play_is_stored_updated_and_read_back() {
        let lib = Library::open_in_memory().unwrap();
        let mut a = play(NYE, 2.0, "Die Band", "Zeit");
        a.credits.isrc = "DEA123456789".into();
        let id = lib.airplay_start(&a).unwrap();
        lib.airplay_progress(id, 201.4, Some(11.5), Some(14))
            .unwrap();
        lib.airplay_start(&play(NYE + 300, 180.0, "Andere", "Lied"))
            .unwrap();
        let rows = lib.airplays_between(NYE, NYE + 300).unwrap();
        assert_eq!(rows.len(), 1);
        let p = &rows[0].play;
        assert_eq!(p.seconds, 201.4);
        assert_eq!(p.listeners_avg, Some(11.5));
        assert_eq!(p.listeners_peak, Some(14));
        assert_eq!(p.credits.isrc, "DEA123456789");
        assert_eq!(lib.airplays_between(0, i64::MAX).unwrap().len(), 2);
    }

    #[test]
    fn figures_add_sessions_and_emergency_time() {
        let lib = Library::open_in_memory().unwrap();
        let mut s = AirSession {
            started: NYE,
            seconds: 10.0,
            music_seconds: 10.0,
            ..AirSession::default()
        };
        let id = lib.air_session_save(None, &s).unwrap();
        s.seconds = 900.0;
        s.music_seconds = 600.0;
        s.listener_seconds = 4500.0;
        s.listener_time = 900.0;
        assert_eq!(lib.air_session_save(Some(id), &s).unwrap(), id);
        lib.airplay_start(&play(NYE, 600.0, "a", "x")).unwrap();
        let mut e = play(NYE + 900, 100.0, "", "notfall");
        e.emergency = true;
        lib.airplay_start(&e).unwrap();
        let rows = lib.airplays_between(0, i64::MAX).unwrap();
        let f = lib.air_figures(0, i64::MAX, &rows).unwrap();
        assert_eq!((f.seconds, f.music_seconds), (1000.0, 700.0));
        assert_eq!(f.music_percent(), Some(70.0));
        assert_eq!(f.listeners_avg, Some(5.0));
        assert!(!f.incomplete);
        // Ein Titel von vor der ersten Sendezeit: lieber keine Zahl als eine falsche.
        lib.airplay_start(&play(NYE - 5000, 200.0, "b", "y"))
            .unwrap();
        let rows = lib.airplays_between(0, i64::MAX).unwrap();
        let f = lib.air_figures(0, i64::MAX, &rows).unwrap();
        assert!(f.incomplete);
        assert_eq!(f.music_percent(), None);
        assert_eq!(f.lines()[0].1, "–");
        lib.airplays_clear().unwrap();
        let f = lib.air_figures(0, i64::MAX, &[]).unwrap();
        assert_eq!(f.seconds, 0.0);
    }

    #[test]
    fn migration_from_v8_adds_sessions_and_keeps_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lib.sqlite3");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            for script in &MIGRATIONS[..8] {
                c.execute_batch(script).unwrap();
            }
            c.execute("INSERT INTO airplays(started, path) VALUES (5, '/a')", [])
                .unwrap();
            c.pragma_update(None, "user_version", 8).unwrap();
        }
        let lib = Library::open(&db).unwrap();
        let rows = lib.airplays_between(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(lib.air_figures(0, i64::MAX, &rows).unwrap().incomplete);
    }

    #[test]
    fn emergency_import_is_repeatable() {
        let lib = Library::open_in_memory().unwrap();
        let plays = [
            (
                NYE,
                90.0,
                std::path::PathBuf::from("/n/Die Band - Zeit.mp3"),
            ),
            (NYE + 90, 30.0, std::path::PathBuf::from("/n/ruhe.mp3")),
        ];
        assert_eq!(lib.airplay_import_emergency(&plays).unwrap(), 2);
        assert_eq!(lib.airplay_import_emergency(&plays).unwrap(), 0);
        let rows = lib.airplays_between(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 2);
        let p = &rows[0].play;
        assert!(p.emergency);
        assert_eq!(p.source, EMERGENCY_SOURCE);
        assert_eq!(
            (p.credits.artist.as_str(), p.credits.title.as_str()),
            ("Die Band", "Zeit")
        );
    }

    #[test]
    fn migration_from_v7_adds_the_air_log_and_keeps_plays() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lib.sqlite3");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            for script in &MIGRATIONS[..7] {
                c.execute_batch(script).unwrap();
            }
            c.execute(
                "INSERT INTO plays(track_id, artist, category, played) VALUES (1, 'a', 'b', 5)",
                [],
            )
            .unwrap();
            c.pragma_update(None, "user_version", 7).unwrap();
        }
        let lib = Library::open(&db).unwrap();
        assert_eq!(lib.schema_version().unwrap(), crate::SCHEMA_VERSION);
        assert_eq!(lib.plays_since(0).unwrap().len(), 1);
        assert!(lib.airplays_between(0, i64::MAX).unwrap().is_empty());
        lib.airplay_start(&play(NYE, 1.0, "a", "b")).unwrap();
    }

    #[test]
    fn credits_fall_back_to_the_shown_name() {
        let missing = Path::new("/gibt/es/nicht.mp3");
        let c = credits_for(missing, " Die Band - Zeit ");
        assert_eq!((c.artist.as_str(), c.title.as_str()), ("Die Band", "Zeit"));
        let c = credits_for(missing, "jingle_final");
        assert_eq!((c.artist.as_str(), c.title.as_str()), ("", "jingle_final"));
    }

    #[test]
    fn summary_weights_listeners_by_play_time() {
        let mut a = play(NYE, 100.0, "a", "x");
        a.listeners_avg = Some(10.0);
        a.listeners_peak = Some(12);
        let mut b = play(NYE + 100, 300.0, "b", "y");
        b.listeners_avg = Some(2.0);
        b.listeners_peak = Some(3);
        let again = play(NYE + 400, 50.0, "a", "x");
        let rows: Vec<Airplay> = [a, b, again]
            .into_iter()
            .enumerate()
            .map(|(i, play)| Airplay { id: i as i64, play })
            .collect();
        let s = summary(&rows);
        assert_eq!((s.plays, s.distinct), (3, 2));
        assert_eq!(s.seconds, 450.0);
        assert_eq!(s.listeners_avg, Some(4.0));
        assert_eq!(s.listeners_peak, Some(12));
    }

    #[test]
    fn texts_use_local_time_and_german_numbers() {
        let z = Zone::CENTRAL_EUROPE;
        assert_eq!(date_text(NYE, z), "31.12.2026");
        assert_eq!(time_text(NYE, z), "23:58:30");
        assert_eq!(date_text(NYE + 90, z), "01.01.2027");
        assert_eq!(length_text(201.4), "3:21");
        assert_eq!(length_text(3725.0), "1:02:05");
        assert_eq!(number_text(11.46), "11,5");
    }

    #[test]
    fn csv_has_header_rows_and_sums() {
        let mut a = play(NYE, 201.4, "Die Band", "Zeit; \"live\"");
        a.credits.composer = "Erika Muster".into();
        a.credits.label = "Eigenlabel".into();
        a.credits.isrc = "DEA123456789".into();
        a.listeners_avg = Some(11.46);
        a.listeners_peak = Some(14);
        let mut b = play(NYE + 200, 95.0, "=cmd()", "zwei\nzeilen");
        b.source = "Notfall".into();
        b.emergency = true;
        let rows: Vec<Airplay> = [a, b]
            .into_iter()
            .enumerate()
            .map(|(i, play)| Airplay { id: i as i64, play })
            .collect();
        let csv = export_csv(&rows, Zone::CENTRAL_EUROPE, None);
        let want = "\u{feff}Datum;Uhrzeit;Dauer;Sekunden;Titel;Interpret;Album;Jahr;Komponist;\
                    Label;ISRC;Quelle;Hörer Schnitt;Hörer Spitze\r\n\
                    31.12.2026;23:58:30;3:21;201;\"Zeit; \"\"live\"\"\";Die Band;;;Erika Muster;\
                    Eigenlabel;DEA123456789;Playlist;11,5;14\r\n\
                    01.01.2027;00:01:50;1:35;95;zwei zeilen;'=cmd();;;;;;Notfall;;\r\n\
                    \r\n\
                    Gespielte Titel;2\r\n\
                    Verschiedene Titel;2\r\n\
                    Spielzeit;4:56\r\n\
                    Spielzeit in Minuten;4,9\r\n\
                    Hörer im Schnitt;11,5\r\n\
                    Hörer Spitze;14\r\n";
        assert_eq!(csv, want);
        let f = Figures {
            seconds: 400.0,
            music_seconds: 300.0,
            stock: 12,
            ..Figures::default()
        };
        let csv = export_csv(&rows, Zone::CENTRAL_EUROPE, Some(&f));
        assert!(csv.starts_with(want), "die Tabelle bleibt gleich");
        assert!(csv.contains("Musikanteil;75 %\r\n"), "{csv}");
    }
}
