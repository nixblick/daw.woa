//! Sendeprotokoll (#633): was während einer Sendung hörbar lief, mit Start und gespielter Dauer.
//!
//! Dieser Teil ist reine Rechnung ohne Uhr, Ton und Datei: [`audible`] liest aus dem
//! Schnappschuss der Sendung, was gerade läuft; [`AirLog::tick`] bekommt die Zeit als Zahl und
//! liefert Ereignisse, die ein Schreiber ablegt (`woa_library::airlog`). Gezählt wird nur,
//! solange die Sendung läuft.
//!
//! Ein Titel wird erst nach [`MIN_SECONDS`] gemeldet (ein kurzes Antippen ist keine Sendung),
//! dann mit seinem wirklichen Beginn. Solange er läuft, kommt alle [`SAVE_SECONDS`] ein
//! Zwischenstand, damit ein Absturz höchstens diese Spanne an Dauer verliert.

use std::path::PathBuf;

use crate::station::View;

/// Kürzer gespielte Titel stehen nicht im Protokoll.
pub const MIN_SECONDS: f64 = 2.0;
/// Abstand der Zwischenstände eines laufenden Titels.
pub const SAVE_SECONDS: f64 = 10.0;
/// Längere Lücke zwischen zwei Takten zählt nicht als Spielzeit (Rechner schlief).
const MAX_STEP: f64 = 5.0;
/// Unter diesem Reglerstand gilt eine Party-Seite als nicht hörbar.
const SILENT: f32 = 0.02;
/// Neustart desselben Titels (Wiederholen): Die Restzeit war fast abgelaufen und springt hoch.
const RESTART_NEAR_END: f64 = 12.0;
const RESTART_JUMP: f64 = 5.0;

/// Woher der Ton kam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Playlist,
    /// Deck A bis C (0 = A).
    Deck(u8),
    /// Party-Seite (0 = A, 1 = B).
    Party(u8),
    /// Cart-Taste (0 = erste).
    Cart(u8),
    /// Voice-Track in der Playlist (aufgenommene Moderation, keine Musik).
    Voice,
}

impl Source {
    /// Kurzname für Ablage und Export.
    pub fn label(self) -> String {
        let letter = |k: u8| char::from(b'A' + k.min(25));
        match self {
            Source::Playlist => "Playlist".into(),
            Source::Voice => "Moderation".into(),
            Source::Deck(k) => format!("Deck {}", letter(k)),
            Source::Party(k) => format!("Party {}", letter(k)),
            Source::Cart(k) => format!("Cart {}", u32::from(k) + 1),
        }
    }
}

/// Ein gerade hörbarer Titel.
#[derive(Debug, Clone, PartialEq)]
pub struct Playing {
    pub source: Source,
    /// Platz in der Quelle (Playlist-Index, bei Carts der Satz, sonst 0): Derselbe Pfad an anderer Stelle ist ein
    /// neues Spiel.
    pub slot: usize,
    pub path: PathBuf,
    pub title: String,
    /// Sekunden bis zum Ende, wenn die Quelle sie kennt.
    pub remaining: Option<f64>,
}

/// Was laut Schnappschuss gerade läuft: Playlist oder Party-Seiten, Decks, Carts.
pub fn audible(v: &View) -> Vec<Playing> {
    let mut out = Vec::new();
    let entry = |i: usize| v.playlist.get(i);
    if let Some(p) = &v.party {
        for (s, side) in p.sides.iter().enumerate() {
            // Crossfader: 0 ganz links (Seite A), 1 ganz rechts.
            let cross = if s == 0 { 1.0 - p.fader } else { p.fader };
            let channel =
                v.dj.as_ref()
                    .filter(|d| d.dj)
                    .and_then(|d| d.decks.get(s))
                    .map_or(1.0, |d| d.fader);
            if !side.playing || cross < SILENT || channel < SILENT {
                continue;
            }
            if let Some((i, e)) = side.index.and_then(|i| entry(i).map(|e| (i, e))) {
                out.push(Playing {
                    source: if e.voice.is_some() {
                        Source::Voice
                    } else {
                        Source::Party(s as u8)
                    },
                    slot: i,
                    path: e.path.clone(),
                    title: e.title.clone(),
                    remaining: None,
                });
            }
        }
    } else if v.running
        && v.paused.is_none()
        && let Some((i, e)) = v.current.and_then(|i| entry(i).map(|e| (i, e)))
    {
        out.push(Playing {
            source: if e.voice.is_some() {
                Source::Voice
            } else {
                Source::Playlist
            },
            slot: i,
            path: e.path.clone(),
            title: e.title.clone(),
            remaining: Some(v.remaining_title),
        });
    }
    for (k, d) in v.decks.iter().enumerate() {
        if let (true, Some(path)) = (d.playing, &d.path) {
            out.push(Playing {
                source: Source::Deck(k as u8),
                slot: 0,
                path: path.clone(),
                title: d.title.clone().unwrap_or_default(),
                remaining: Some(d.remaining),
            });
        }
    }
    // Aus jedem Satz, mit der Datei vom Start: Die Wand kann längst einen anderen Satz zeigen.
    for c in &v.carts_on_air {
        out.push(Playing {
            source: Source::Cart(c.slot as u8),
            slot: c.set,
            path: c.path.clone(),
            title: c.title.clone(),
            remaining: Some(c.remaining),
        });
    }
    out
}

/// Stand eines Titels im Protokoll.
#[derive(Debug, Clone, PartialEq)]
pub struct Tally {
    /// Schlüssel dieses Spiels innerhalb der Programmlaufzeit.
    pub key: u64,
    /// Gespielte Sekunden bisher.
    pub seconds: f64,
    /// Hörer im Schnitt über die gespielte Zeit; `None`, solange keine Zahl kam.
    pub listeners_avg: Option<f64>,
    pub listeners_peak: Option<u32>,
}

/// Eine Sendung am Stück: wie lange gesendet wurde und wie viel davon Musik war. Anders als die
/// Summe der Titel zählt eine Überblendung hier nur einmal, und Sprechpausen zählen mit.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    /// Schlüssel dieser Sendung innerhalb der Programmlaufzeit.
    pub key: u64,
    /// Unix-Sekunden des Beginns.
    pub started: i64,
    pub seconds: f64,
    /// Sekunden, in denen Musik lief (auch Jingles); Voice-Tracks sind Moderation.
    pub music_seconds: f64,
    /// Summe Hörer mal Sekunden und die Sekunden, für die eine Hörerzahl da war.
    pub listener_seconds: f64,
    pub listener_time: f64,
    pub listeners_peak: Option<u32>,
}

/// Was der Schreiber ablegen soll.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Ein Titel läuft seit `started` (Unix-Sekunden) und hat die Mindestdauer erreicht.
    Started {
        started: i64,
        playing: Playing,
        tally: Tally,
    },
    /// Zwischenstand eines laufenden Titels.
    Progress(Tally),
    /// Endstand: Der Titel läuft nicht mehr oder die Sendung ist aus.
    Finished(Tally),
    /// Stand der laufenden oder gerade beendeten Sendung (anlegen oder nachtragen).
    Session(Session),
}

#[derive(Debug)]
struct OpenSession {
    s: Session,
    last: f64,
    saved_at: f64,
}

#[derive(Debug)]
struct Open {
    key: u64,
    playing: Playing,
    started: f64,
    seconds: f64,
    last: f64,
    /// Gemeldet (Mindestdauer erreicht).
    announced: bool,
    saved_at: f64,
    listener_seconds: f64,
    listener_time: f64,
    peak: Option<u32>,
}

impl Open {
    fn tally(&self) -> Tally {
        Tally {
            key: self.key,
            seconds: self.seconds,
            listeners_avg: (self.listener_time > 0.0)
                .then_some(self.listener_seconds / self.listener_time),
            listeners_peak: self.peak,
        }
    }

    fn same(&self, p: &Playing) -> bool {
        if self.playing.source != p.source
            || self.playing.slot != p.slot
            || self.playing.path != p.path
        {
            return false;
        }
        // Wiederholen desselben Titels: neue Zeile.
        match (self.playing.remaining, p.remaining) {
            (Some(before), Some(now)) => {
                !(before <= RESTART_NEAR_END && now > before + RESTART_JUMP)
            }
            _ => true,
        }
    }
}

/// Zustandsmaschine des Sendeprotokolls.
#[derive(Debug, Default)]
pub struct AirLog {
    open: Vec<Open>,
    session: Option<OpenSession>,
    next_key: u64,
}

impl AirLog {
    pub fn new() -> Self {
        Self::default()
    }

    fn tick_session(
        &mut self,
        now: f64,
        on_air: bool,
        music: bool,
        listeners: Option<u32>,
    ) -> Option<Event> {
        if !on_air {
            let o = self.session.take()?;
            return (o.s.seconds >= MIN_SECONDS).then_some(Event::Session(o.s));
        }
        let Some(o) = self.session.as_mut() else {
            self.next_key += 1;
            self.session = Some(OpenSession {
                s: Session {
                    key: self.next_key,
                    started: now.floor() as i64,
                    seconds: 0.0,
                    music_seconds: 0.0,
                    listener_seconds: 0.0,
                    listener_time: 0.0,
                    listeners_peak: listeners,
                },
                last: now,
                saved_at: 0.0,
            });
            return None;
        };
        let step = (now - o.last).clamp(0.0, MAX_STEP);
        o.last = now;
        o.s.seconds += step;
        if music {
            o.s.music_seconds += step;
        }
        if let Some(n) = listeners {
            o.s.listener_seconds += f64::from(n) * step;
            o.s.listener_time += step;
            o.s.listeners_peak = Some(o.s.listeners_peak.map_or(n, |m| m.max(n)));
        }
        if o.s.seconds - o.saved_at < SAVE_SECONDS {
            return None;
        }
        o.saved_at = o.s.seconds;
        Some(Event::Session(o.s.clone()))
    }

    /// Ein Takt zur Zeit `now` (Unix-Sekunden mit Bruchteil). `playing` ist das Ergebnis von
    /// [`audible`], `listeners` die Hörerzahl, wenn eine bekannt ist.
    pub fn tick(
        &mut self,
        now: f64,
        on_air: bool,
        playing: &[Playing],
        listeners: Option<u32>,
    ) -> Vec<Event> {
        let mut out = Vec::new();
        let playing: &[Playing] = if on_air { playing } else { &[] };
        // Beendete zuerst, damit ein Neustart desselben Titels eine neue Zeile bekommt.
        let mut kept = Vec::with_capacity(self.open.len());
        for o in self.open.drain(..) {
            if playing.iter().any(|p| o.same(p)) {
                kept.push(o);
            } else if o.announced {
                out.push(Event::Finished(o.tally()));
            }
        }
        self.open = kept;
        for p in playing {
            match self.open.iter_mut().find(|o| o.same(p)) {
                Some(o) => {
                    let step = (now - o.last).clamp(0.0, MAX_STEP);
                    o.last = now;
                    o.seconds += step;
                    o.playing.remaining = p.remaining;
                    if let Some(n) = listeners {
                        o.listener_seconds += f64::from(n) * step;
                        o.listener_time += step;
                        o.peak = Some(o.peak.map_or(n, |m| m.max(n)));
                    }
                    if !o.announced && o.seconds >= MIN_SECONDS {
                        o.announced = true;
                        o.saved_at = o.seconds;
                        out.push(Event::Started {
                            started: o.started.floor() as i64,
                            playing: o.playing.clone(),
                            tally: o.tally(),
                        });
                    } else if o.announced && o.seconds - o.saved_at >= SAVE_SECONDS {
                        o.saved_at = o.seconds;
                        out.push(Event::Progress(o.tally()));
                    }
                }
                None => {
                    self.next_key += 1;
                    self.open.push(Open {
                        key: self.next_key,
                        playing: p.clone(),
                        started: now,
                        seconds: 0.0,
                        last: now,
                        announced: false,
                        saved_at: 0.0,
                        listener_seconds: 0.0,
                        listener_time: 0.0,
                        peak: listeners,
                    });
                }
            }
        }
        let music = playing.iter().any(|p| p.source != Source::Voice);
        out.extend(self.tick_session(now, on_air, music, listeners));
        out
    }
}

/// Datei im Datenordner, in die der Stream-Prozess schreibt, was er aus der Notfall-Playlist
/// gesendet hat: eine JSON-Zeile je Titel. Er kennt die Bibliothek nicht und läuft gerade dann,
/// wenn die Oberfläche fehlt; die Oberfläche übernimmt die Zeilen später ins Protokoll.
pub const EMERGENCY_FILE: &str = "sendeprotokoll-notfall.jsonl";

/// Ein aus der Notfall-Playlist gesendeter Titel.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EmergencyPlay {
    /// Unix-Sekunden des Beginns.
    pub started: i64,
    pub seconds: f64,
    pub path: PathBuf,
}

/// Schreibt die Notfall-Zeilen. Kein Audio-Thread: Der Stream-Prozess ruft das aus seiner
/// Sendeschleife, die auch Dateien lädt.
#[derive(Debug)]
pub struct EmergencyLog {
    file: PathBuf,
    /// Laufender Titel und die Nummer seines Ladens (dieselbe Datei zweimal = zwei Zeilen).
    cur: Option<(u64, EmergencyPlay)>,
    failed: bool,
}

impl EmergencyLog {
    pub fn new(data_dir: &std::path::Path) -> Self {
        Self {
            file: data_dir.join(EMERGENCY_FILE),
            cur: None,
            failed: false,
        }
    }

    /// `playing`: die gerade gesendete Notfall-Datei mit der Nummer ihres Ladens, `None`, wenn
    /// der Sendemix läuft. `seconds`: wie viel seit dem letzten Aufruf gesendet wurde.
    pub fn step(&mut self, now: i64, playing: Option<(u64, &std::path::Path)>, seconds: f64) {
        let same = match (&self.cur, playing) {
            (Some((n, p)), Some((m, path))) => *n == m && p.path == path,
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.close();
            self.cur = playing.map(|(n, path)| {
                (
                    n,
                    EmergencyPlay {
                        started: now,
                        seconds: 0.0,
                        path: path.to_path_buf(),
                    },
                )
            });
        }
        if let Some((_, p)) = self.cur.as_mut() {
            p.seconds += seconds;
        }
    }

    /// Schließt den laufenden Titel ab und hängt seine Zeile an.
    pub fn close(&mut self) {
        let Some((_, play)) = self.cur.take() else {
            return;
        };
        if play.seconds < MIN_SECONDS {
            return;
        }
        if let Err(e) = self.append(&play) {
            // Einmal melden, nicht je Titel.
            if !self.failed {
                self.failed = true;
                tracing::error!(art = "radio.streamd.airlog_not_written", error = %e, "notfall-sendeprotokoll nicht geschrieben");
            }
        } else {
            self.failed = false;
        }
    }

    fn append(&self, play: &EmergencyPlay) -> std::io::Result<()> {
        use std::io::Write;
        let mut line = serde_json::to_string(play).map_err(std::io::Error::other)?;
        line.push('\n');
        if let Some(d) = self.file.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)?
            .write_all(line.as_bytes())
    }
}

/// Liest die Notfall-Zeilen aus dem Datenordner. Fehlt die Datei, ist die Liste leer; eine
/// kaputte Zeile (halb geschrieben) wird übersprungen.
pub fn read_emergency(data_dir: &std::path::Path) -> Vec<EmergencyPlay> {
    let Ok(text) = std::fs::read_to_string(data_dir.join(EMERGENCY_FILE)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{DjView, PartyDuoView};
    use crate::station::{DeckView, ViewEntry};

    const T0: f64 = 1_800_000_000.0;

    fn song(source: Source, slot: usize, name: &str) -> Playing {
        Playing {
            source,
            slot,
            path: PathBuf::from(format!("/m/{name}.mp3")),
            title: name.into(),
            remaining: None,
        }
    }

    /// Spielt `playing` von `from` bis `to` im Sekundentakt und sammelt die Ereignisse.
    fn run(
        log: &mut AirLog,
        from: u32,
        to: u32,
        playing: &[Playing],
        n: Option<u32>,
    ) -> Vec<Event> {
        (from..=to)
            .flat_map(|s| log.tick(T0 + f64::from(s), true, playing, n))
            .collect()
    }

    fn finished(ev: &[Event]) -> Vec<&Tally> {
        ev.iter()
            .filter_map(|e| match e {
                Event::Finished(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_title_is_reported_with_its_real_start_and_length() {
        let mut log = AirLog::new();
        let a = [song(Source::Playlist, 0, "a")];
        let ev = run(&mut log, 0, 25, &a, None);
        let Event::Started {
            started,
            playing,
            tally,
        } = &ev[0]
        else {
            panic!("{ev:?}");
        };
        assert_eq!(*started, T0 as i64);
        assert_eq!(playing.title, "a");
        assert_eq!(tally.seconds, MIN_SECONDS);
        // Zwischenstände nach je 10 s.
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, Event::Progress(_)))
                .count(),
            2
        );
        let end = log.tick(T0 + 26.0, true, &[], None);
        assert_eq!(finished(&end)[0].seconds, 25.0);
    }

    #[test]
    fn a_short_tap_is_not_logged() {
        let mut log = AirLog::new();
        let ev = run(&mut log, 0, 1, &[song(Source::Cart(0), 0, "jingle")], None);
        assert!(ev.is_empty());
        assert!(log.tick(T0 + 2.0, true, &[], None).is_empty());
    }

    #[test]
    fn crossfade_counts_both_titles() {
        let mut log = AirLog::new();
        let (a, b) = (
            song(Source::Party(0), 0, "a"),
            song(Source::Party(1), 1, "b"),
        );
        run(&mut log, 0, 60, std::slice::from_ref(&a), None);
        run(&mut log, 61, 68, &[a, b.clone()], None);
        let ev = run(&mut log, 69, 100, std::slice::from_ref(&b), None);
        let done = finished(&ev);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].seconds, 68.0);
        let end = log.tick(T0 + 101.0, true, &[], None);
        assert_eq!(finished(&end)[0].seconds, 39.0);
    }

    #[test]
    fn nothing_counts_off_air_and_going_off_air_closes_the_title() {
        let mut log = AirLog::new();
        let a = [song(Source::Playlist, 0, "a")];
        for s in 0..30 {
            assert!(log.tick(T0 + f64::from(s), false, &a, None).is_empty());
        }
        run(&mut log, 30, 40, &a, None);
        let ev = log.tick(T0 + 41.0, false, &a, None);
        assert_eq!(finished(&ev)[0].seconds, 10.0);
        // Wieder auf Sendung: neue Zeile, neuer Schlüssel.
        let ev = run(&mut log, 50, 53, &a, None);
        assert!(matches!(&ev[0], Event::Started { tally, .. } if tally.key > 1));
    }

    #[test]
    fn session_counts_crossfades_once_and_talk_as_air_time() {
        let mut log = AirLog::new();
        let (a, b) = (
            song(Source::Party(0), 0, "a"),
            song(Source::Party(1), 1, "b"),
        );
        // 40 s a, 10 s beide, 30 s b, 10 s Voice-Track, 10 s nur Mikro.
        run(&mut log, 0, 40, std::slice::from_ref(&a), Some(10));
        run(&mut log, 41, 50, &[a, b.clone()], Some(10));
        run(&mut log, 51, 80, &[b], Some(10));
        run(&mut log, 81, 90, &[song(Source::Voice, 2, "v")], Some(0));
        let ev = run(&mut log, 91, 100, &[], Some(0));
        assert!(ev.iter().any(|e| matches!(e, Event::Session(_))), "{ev:?}");
        let end = log.tick(T0 + 101.0, false, &[], None);
        let [Event::Session(s)] = &end[..] else {
            panic!("{end:?}");
        };
        assert_eq!(s.started, T0 as i64);
        assert_eq!((s.seconds, s.music_seconds), (100.0, 80.0));
        assert_eq!(s.listener_seconds / s.listener_time, 8.0);
        assert_eq!(s.listeners_peak, Some(10));
        assert!(log.tick(T0 + 102.0, false, &[], None).is_empty());
    }

    #[test]
    fn a_sleeping_machine_does_not_add_play_time() {
        let mut log = AirLog::new();
        let a = [song(Source::Playlist, 0, "a")];
        run(&mut log, 0, 10, &a, None);
        log.tick(T0 + 3600.0, true, &a, None);
        let ev = log.tick(T0 + 3601.0, true, &[], None);
        assert_eq!(finished(&ev)[0].seconds, 10.0 + MAX_STEP);
    }

    #[test]
    fn repeating_the_same_title_gives_two_lines() {
        let mut log = AirLog::new();
        let at = |rem: f64| Playing {
            remaining: Some(rem),
            ..song(Source::Playlist, 0, "a")
        };
        let mut ev = Vec::new();
        for s in 0..=20 {
            ev.extend(log.tick(T0 + f64::from(s), true, &[at(20.0 - f64::from(s))], None));
        }
        for s in 21..=30 {
            ev.extend(log.tick(T0 + f64::from(s), true, &[at(41.0 - f64::from(s))], None));
        }
        assert_eq!(finished(&ev).len(), 1);
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, Event::Started { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn listeners_are_averaged_over_play_time() {
        let mut log = AirLog::new();
        let a = [song(Source::Playlist, 0, "a")];
        run(&mut log, 0, 10, &a, Some(4));
        run(&mut log, 11, 20, &a, Some(8));
        let ev = log.tick(T0 + 21.0, true, &[], Some(8));
        let t = finished(&ev)[0];
        assert_eq!(t.listeners_avg, Some(6.0));
        assert_eq!(t.listeners_peak, Some(8));
    }

    fn entry(name: &str) -> ViewEntry {
        ViewEntry {
            title: name.into(),
            path: PathBuf::from(format!("/m/{name}.mp3")),
            seconds: None,
            lufs: None,
            gain_db: 0.0,
            cues: crate::Cues::default(),
            voice: None,
            vocal: None,
        }
    }

    #[test]
    fn audible_reads_playlist_decks_and_carts() {
        let mut v = View {
            playlist: vec![entry("a"), entry("b")].into(),
            current: Some(1),
            running: true,
            remaining_title: 30.0,
            ..View::default()
        };
        v.decks = vec![
            DeckView::default(),
            DeckView {
                title: Some("deck".into()),
                path: Some(PathBuf::from("/m/deck.mp3")),
                playing: true,
                remaining: 9.0,
                ..DeckView::default()
            },
        ];
        // Die Wand zeigt schon einen anderen Satz: Es zählt, womit der Cart gestartet ist.
        v.carts = vec![Some("Anderer".into()), None];
        v.carts_on_air = vec![crate::control::CartOnAir {
            set: 1,
            slot: 0,
            path: PathBuf::from("/j/1.wav"),
            title: "Jingle".into(),
            remaining: 1.5,
        }];
        let got = audible(&v);
        let names: Vec<_> = got
            .iter()
            .map(|p| (p.source.label(), p.title.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("Playlist".to_string(), "b"),
                ("Deck B".to_string(), "deck"),
                ("Cart 1".to_string(), "Jingle"),
            ]
        );
        // Ein Voice-Track ist Moderation, keine Musik.
        std::sync::Arc::make_mut(&mut v.playlist)[1].voice = Some(crate::station::VoiceBrief {
            params: crate::voicetrack::VoiceParams::default(),
            check: false,
        });
        assert_eq!(audible(&v)[0].source, Source::Voice);
        std::sync::Arc::make_mut(&mut v.playlist)[1].voice = None;
        // Pausiert oder gestoppt: die Playlist zählt nicht.
        v.paused = Some((10.0, 30.0));
        assert!(audible(&v).iter().all(|p| p.source != Source::Playlist));
    }

    #[test]
    fn audible_party_side_needs_crossfader_and_channel() {
        let mut party = PartyDuoView::default();
        party.sides[0].index = Some(0);
        party.sides[0].playing = true;
        party.sides[1].index = Some(1);
        party.sides[1].playing = true;
        let mut v = View {
            playlist: vec![entry("a"), entry("b")].into(),
            current: Some(0),
            running: true,
            party: Some(party),
            ..View::default()
        };
        let sides = |v: &View| audible(v).iter().map(|p| p.source).collect::<Vec<_>>();
        // Crossfader ganz links: nur A, obwohl B (vorgehört) läuft.
        assert_eq!(sides(&v), [Source::Party(0)]);
        if let Some(p) = v.party.as_mut() {
            p.fader = 0.5;
        }
        assert_eq!(sides(&v), [Source::Party(0), Source::Party(1)]);
        // DJ-Ansicht: Kanalfader von A zu.
        let mut dj = DjView {
            dj: true,
            ..DjView::default()
        };
        dj.decks[0].fader = 0.0;
        dj.decks[1].fader = 1.0;
        v.dj = Some(dj);
        assert_eq!(sides(&v), [Source::Party(1)]);
    }

    #[test]
    fn emergency_titles_are_appended_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (PathBuf::from("/n/a.mp3"), PathBuf::from("/n/b.mp3"));
        let mut log = EmergencyLog::new(dir.path());
        assert!(read_emergency(dir.path()).is_empty());
        let t = T0 as i64;
        for s in 0..90 {
            log.step(t + s, Some((1, &a)), 1.0);
        }
        // Kurz angespielt, dann kommt der Sendemix zurück: keine Zeile.
        log.step(t + 90, Some((2, &b)), 1.0);
        log.step(t + 91, None, 1.0);
        // Dieselbe Datei noch einmal geladen: zweite Zeile.
        for s in 100..130 {
            log.step(t + s, Some((3, &a)), 1.0);
        }
        log.close();
        log.close();
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(EMERGENCY_FILE))
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"{\"started\":1"))
            .unwrap();
        let got = read_emergency(dir.path());
        assert_eq!(
            got,
            [
                EmergencyPlay {
                    started: t,
                    seconds: 90.0,
                    path: a.clone()
                },
                EmergencyPlay {
                    started: t + 100,
                    seconds: 30.0,
                    path: a
                },
            ]
        );
    }
}
