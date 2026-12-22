//! Laden im Hintergrund (Betrieb, wie in der Station): Der Control-Thread wartet auf keine
//! lange Datei, und was darauf wartet (Start, nächster Titel, Deck, Event, Vorhören), läuft
//! los, sobald sie da ist. Die Tests warten auf Ereignisse, nicht auf Uhrzeiten.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use woa_radio::control::PflSource;
use woa_radio::events::{EventTable, Kind, Pattern, TimeEvent, Timing};
use woa_radio::mixer::{DECK_PLAYING, NONE};
use woa_radio::{Controller, Cues, Mixer, PlaylistEntry, RadioShow};

const SR: u32 = 48_000;
const BLOCK: usize = 256;
/// So lang, dass die Datei nicht mehr als „kurz“ gilt (über 8 MiB).
const LONG: f64 = 30.0;

fn tone(dir: &Path, name: &str, seconds: f64) -> PathBuf {
    let path = dir.join(name);
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(&path, spec).unwrap();
    for i in 0..(seconds * f64::from(SR)) as usize {
        let v = 0.25 * (i as f32 * 440.0 * std::f32::consts::TAU / SR as f32).sin();
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
    path
}

fn live(files: &[&PathBuf]) -> (Controller, Mixer) {
    let show = RadioShow {
        crossfade_seconds: 0.0,
        bus_processing: false,
        mic_processing: false,
        playlist: files
            .iter()
            .map(|f| PlaylistEntry::new(f.as_path()))
            .collect(),
        ..RadioShow::default()
    };
    let (mut c, m) = Controller::new_deferred(show, SR);
    c.set_background_loading(true);
    (c, m)
}

fn step(c: &mut Controller, m: &mut Mixer, now: Option<f64>) {
    let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
    c.load_next_deck();
    c.pfl_poll();
    match now {
        Some(t) => c.pump_at(t),
        None => c.pump(),
    }
    m.process(&mut l, &mut r);
}

/// Taktet, bis `done`; schläft kurz, damit der Hintergrund-Thread vorankommt.
fn until(
    c: &mut Controller,
    m: &mut Mixer,
    now: Option<f64>,
    what: &str,
    mut done: impl FnMut(&Controller) -> bool,
) {
    let t0 = Instant::now();
    while !done(c) {
        assert!(t0.elapsed().as_secs() < 90, "{what}: kam nie");
        step(c, m, now);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn current(c: &Controller) -> u32 {
    c.status().current.load(Ordering::Acquire)
}

#[test]
fn start_waits_for_a_long_title_and_a_second_press_cancels() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "lang.wav", LONG);
    let (mut c, mut m) = live(&[&a]);
    c.play();
    assert!(c.start_waiting() && !c.is_running(), "wartet auf die Datei");
    assert!(c.take_message().is_some_and(|m| m.contains("lädt noch")));
    c.play();
    c.start_or_next();
    assert!(c.start_waiting(), "andere Aufrufer brechen nicht ab");
    c.press_start_or_next();
    assert!(!c.start_waiting(), "zweiter Druck am Pult bricht ab");
    until(&mut c, &mut m, None, "Vorab-Laden", |c| c.is_preloaded(0));
    assert_eq!(current(&c), NONE, "abgebrochen heißt: startet nicht");
    c.play();
    until(&mut c, &mut m, None, "Start", |c| current(c) != NONE);
}

#[test]
fn waiting_start_begins_by_itself_and_stop_cancels_it() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "lang.wav", LONG);
    let (mut c, mut m) = live(&[&a]);
    c.start();
    assert!(c.start_waiting());
    c.stop();
    assert!(!c.start_waiting(), "Stopp nimmt den Start zurück");
    c.start();
    if c.start_waiting() {
        until(&mut c, &mut m, None, "Start von selbst", |c| {
            current(c) != NONE
        });
    }
    assert!(c.is_running());
}

/// Der nächste Titel kommt so spät dazu, dass er beim Ende des laufenden noch lädt: Die
/// Sendung endet nicht, sondern läuft mit ihm weiter.
#[test]
fn show_goes_on_when_the_next_title_is_still_loading() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "kurz.wav", 2.0);
    let b = tone(dir.path(), "lang.wav", LONG);
    let (mut c, mut m) = live(&[&a]);
    c.start();
    until(&mut c, &mut m, None, "erster Titel", |c| current(c) != NONE);
    let first = current(&c);
    while c.remaining_title() > 0.1 {
        step(&mut c, &mut m, None);
    }
    c.add(&[b], None);
    // Ohne Pause takten: a läuft aus, während b gelesen wird.
    let mut held = false;
    for _ in 0..60 {
        step(&mut c, &mut m, None);
        held |= c.holding();
        assert!(c.is_running(), "Sendung endete, obwohl b noch lädt");
    }
    until(&mut c, &mut m, None, "zweiter Titel", |c| {
        ![NONE, first].contains(&current(c))
    });
    assert!(held, "b war schneller da als gedacht, Test prüft nichts");
    assert_eq!((c.holds(), c.holding()), (1, false));
    assert!(c.is_running());
}

/// In der Lücke auf einen anderen langen Titel springen: der läuft, nicht der erwartete.
#[test]
fn jump_while_the_show_is_held_plays_the_chosen_title() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "kurz.wav", 2.0);
    let b = tone(dir.path(), "b.wav", LONG);
    let d = tone(dir.path(), "d.wav", LONG);
    let (mut c, mut m) = live(&[&a]);
    c.start();
    until(&mut c, &mut m, None, "erster Titel", |c| current(c) != NONE);
    while c.remaining_title() > 0.05 {
        step(&mut c, &mut m, None);
    }
    c.add(&[b, d], None);
    let mut n = 0;
    while current(&c) != NONE {
        step(&mut c, &mut m, None);
        n += 1;
        assert!(n < 200, "a endet nicht");
    }
    // Noch einmal Play stört das Warten nicht.
    c.play();
    assert!(c.is_running());
    let want = c.show().playlist[2].uid;
    c.set_cue(2);
    c.start();
    until(&mut c, &mut m, None, "gewählter Titel", |c| {
        current(c) == want
    });
}

#[test]
fn unreadable_next_title_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "a.wav", 2.0);
    let bad = dir.path().join("kaputt.wav");
    std::fs::write(&bad, b"kein wav").unwrap();
    let b = tone(dir.path(), "b.wav", 2.0);
    let (mut c, mut m) = live(&[&a, &bad, &b]);
    let last = c.show().playlist[2].uid;
    c.start();
    until(&mut c, &mut m, None, "Titel nach dem kaputten", |c| {
        current(c) == last
    });
}

#[test]
fn shuffle_plays_every_title_once() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = (0..5)
        .map(|i| tone(dir.path(), &format!("{i}.wav"), 1.0))
        .collect();
    let (mut c, mut m) = live(&files.iter().collect::<Vec<_>>());
    c.set_shuffle(true);
    c.start();
    let mut seen = Vec::new();
    until(&mut c, &mut m, None, "alle fünf Titel", |c| {
        let u = current(c);
        if u != NONE && seen.last() != Some(&u) {
            seen.push(u);
        }
        seen.len() == 5
    });
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 5, "ein Titel lief doppelt");
}

#[test]
fn pressed_deck_starts_when_its_long_file_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "lang.wav", LONG);
    let (mut c, mut m) = live(&[]);
    c.deck_load(0, a.clone(), Cues::default()).unwrap();
    c.deck_play(0);
    assert!(c.deck_armed(0));
    c.deck_play(0);
    assert!(!c.deck_armed(0), "zweiter Druck nimmt es zurück");
    c.deck_play(0);
    c.deck_eject(0);
    assert!(!c.deck_armed(0) && !c.deck_loading(0), "leeren auch");
    c.deck_load(0, a, Cues::default()).unwrap();
    if c.deck_loading(0) {
        c.deck_play(0);
    }
    until(&mut c, &mut m, None, "Deck läuft", |c| {
        c.status().deck_state[0].load(Ordering::Acquire) == DECK_PLAYING
    });
    assert!(!c.deck_armed(0));
}

/// Playlist und Decks haben je ihre eigene Taste: Keine nimmt der anderen das Warten.
#[test]
fn waiting_decks_and_playlist_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = ["a.wav", "b.wav", "c.wav"]
        .iter()
        .map(|n| tone(dir.path(), n, LONG))
        .collect();
    let (mut c, _m) = live(&[&files[0]]);
    c.deck_load(0, files[1].clone(), Cues::default()).unwrap();
    c.deck_load(1, files[2].clone(), Cues::default()).unwrap();
    c.start();
    c.deck_play(0);
    c.deck_play(1);
    assert!(c.start_waiting() && c.deck_armed(0) && c.deck_armed(1));
    c.stop();
    assert!(!c.start_waiting());
    assert!(
        c.deck_armed(0) && c.deck_armed(1),
        "Stopp gilt der Playlist"
    );
    c.fade_all();
    assert!(
        !c.deck_armed(0) && !c.deck_armed(1),
        "Fade alles gilt allem"
    );
}

const T0: i64 = 1_793_016_000 - 1_793_016_000 % 86_400 + 12 * 3600;

fn with_event(c: &mut Controller, path: &Path, timing: Timing) {
    c.set_events(EventTable {
        utc_offset_min: 0,
        auto_dst: false,
        events: vec![TimeEvent {
            id: 1,
            name: "Nachrichten".into(),
            kind: Kind::Jingle,
            path: path.to_path_buf(),
            pattern: Pattern::hourly(0),
            timing,
            enabled: true,
        }],
        ..EventTable::default()
    });
}

/// Die Zeit des Events kommt, bevor seine Datei gelesen ist: Es wird gleich danach gesendet.
#[test]
fn due_event_plays_once_its_file_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "a.wav", LONG);
    let ev = tone(dir.path(), "event.wav", LONG);
    for timing in [Timing::Soft, Timing::Hard] {
        let (mut c, mut m) = live(&[&a]);
        with_event(&mut c, &ev, timing);
        let hour = (T0 + 3600) as f64;
        c.pump_at(hour - 60.0);
        c.start();
        until(&mut c, &mut m, Some(hour - 60.0), "Titel", |c| {
            current(c) != NONE
        });
        // Erst jetzt bemerkt: laden und auslösen im selben Takt.
        c.pump_at(hour + 0.5);
        assert_eq!(c.show().playlist.len(), 1, "Datei lädt noch");
        until(&mut c, &mut m, Some(hour + 1.0), "Event", |c| {
            c.show().playlist.iter().any(|e| e.path == ev)
        });
        assert_eq!(c.events_missed(), 0);
        if matches!(timing, Timing::Hard) {
            // Es schneidet in den laufenden Titel ein und wartet nicht auf dessen Ende.
            until(&mut c, &mut m, Some(hour + 1.0), "Event läuft", |c| {
                c.current_index()
                    .is_some_and(|i| c.show().playlist[i].path == ev)
            });
        }
    }
}

#[test]
fn unreadable_event_file_is_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "a.wav", 20.0);
    let bad = dir.path().join("kaputt.wav");
    std::fs::write(&bad, b"kein wav").unwrap();
    let (mut c, mut m) = live(&[&a]);
    with_event(&mut c, &bad, Timing::Soft);
    let hour = (T0 + 3600) as f64;
    c.pump_at(hour - 60.0);
    c.start();
    until(&mut c, &mut m, Some(hour - 60.0), "Titel", |c| {
        current(c) != NONE
    });
    until(&mut c, &mut m, Some(hour - 10.0), "Meldung", |c| {
        c.events_missed() == 1
    });
    for _ in 0..20 {
        step(&mut c, &mut m, Some(hour + 1.0));
    }
    assert_eq!(c.events_missed(), 1);
}

#[test]
fn preview_starts_when_ready_and_then_seeks_without_reading_again() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "a.wav", LONG);
    let (mut c, mut m) = live(&[&a]);
    let (h, mut pfl) = woa_radio::pfl::channel(SR);
    c.set_pfl(Some(h));
    let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
    c.pfl_title_at(0, 5.0).unwrap();
    assert!(c.pfl_loading() && !c.pfl_playing());
    until(&mut c, &mut m, None, "Vorhören", |c| !c.pfl_loading());
    pfl.process(&mut l, &mut r);
    assert_eq!(c.pfl_current(), Some(PflSource::Title(0)));
    assert!((c.pfl_position() - 5.0).abs() < 0.1);
    c.pfl_title_at(0, 12.0).unwrap();
    assert!(!c.pfl_loading(), "Datei liegt noch im Speicher");
    pfl.process(&mut l, &mut r);
    assert!((c.pfl_position() - 12.0).abs() < 0.1);
    // Stopp nimmt auch ein wartendes Vorhören zurück.
    let b = tone(dir.path(), "b.wav", LONG);
    c.pfl_file(&b).unwrap();
    c.pfl_stop();
    assert!(!c.pfl_loading());
}

/// Voice-Track über die Station: gelesen im Hintergrund, eingefügt vor demselben Eintrag.
#[test]
fn station_adds_a_voice_track_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = ["a.wav", "b.wav"]
        .iter()
        .map(|n| tone(dir.path(), n, 3.0))
        .collect();
    let voice = tone(dir.path(), "stimme.wav", 1.0);
    let (c, _m) = live(&files.iter().collect::<Vec<_>>());
    let st = woa_radio::station::Station::spawn(c).unwrap();
    st.add_voice(voice.clone(), Some(1));
    let t0 = Instant::now();
    while st.view().playlist.len() < 3 {
        assert!(t0.elapsed().as_secs() < 60, "Voice-Track kam nie");
        std::thread::sleep(Duration::from_millis(5));
    }
    let v = st.view();
    assert_eq!(v.playlist[1].path, voice);
    assert!(v.playlist[1].voice.is_some());
}

/// Ein Voice-Track vor dem nächsten Titel wird mit ihm vorab gelesen und geht mit auf Sendung.
#[test]
fn title_with_a_voice_track_is_queued_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (
        tone(dir.path(), "a.wav", 6.0),
        tone(dir.path(), "b.wav", 6.0),
    );
    let (mut c, mut m) = live(&[&a, &b]);
    c.add_voice(&tone(dir.path(), "stimme.wav", 1.0), Some(1))
        .unwrap();
    let second = c.show().playlist[2].uid;
    c.start();
    until(&mut c, &mut m, None, "zweiter Titel", |c| {
        current(c) == second
    });
}

/// Taktet Controller und Mixer `seconds` lang ohne Pause; `now` läuft mit.
fn play_for(c: &mut Controller, m: &mut Mixer, now: &mut f64, seconds: f64) {
    let end = *now + seconds;
    while *now < end {
        step(c, m, Some(*now));
        *now += BLOCK as f64 / f64::from(SR);
    }
}

/// Sendung mit hartem Event: eingeplant, dann über die Zeit hinweg pausiert oder gestoppt. Es
/// gilt als verpasst und bleibt nicht als stummer Eintrag liegen (Review 22.12.2026).
#[test]
fn missed_hard_event_leaves_no_silent_entry() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "a.wav", 14.0);
    let b = tone(dir.path(), "b.wav", 10.0);
    let ev = tone(dir.path(), "event.wav", 2.0);
    for stop in [false, true] {
        let (mut c, mut m) = live(&[&a, &b]);
        with_event(&mut c, &ev, Timing::Hard);
        let hour = (T0 + 3600) as f64;
        let mut now = hour - 12.0;
        c.pump_at(now);
        c.start();
        until(&mut c, &mut m, Some(now), "Event eingeplant", |c| {
            current(c) != NONE && c.show().playlist.iter().any(|e| e.path == ev)
        });
        play_for(&mut c, &mut m, &mut now, 2.0);
        if stop {
            c.stop()
        } else {
            c.pause()
        }
        now = hour + 0.5;
        play_for(&mut c, &mut m, &mut now, 0.5);
        assert_eq!(c.events_missed(), 1, "stop={stop}");
        assert!(
            c.show().playlist.iter().all(|e| e.path != ev),
            "stop={stop}"
        );
        c.play();
        let last = c.show().playlist[1].uid;
        // Der zweite Titel kommt: Früher blieb die Sendung vor dem Event still stehen.
        let end = now + 20.0;
        while current(&c) != last {
            assert!(now < end, "stop={stop}: Sendung steht still");
            play_for(&mut c, &mut m, &mut now, 0.1);
        }
    }
}

/// Bringt eine Sendung in die stille Lücke: Titel 1 ist aus, der lange Titel danach lädt.
fn held(dir: &Path, more: &[&PathBuf]) -> (Controller, Mixer) {
    let a = tone(dir, "kurz.wav", 1.0);
    let (mut c, mut m) = live(&[&a]);
    c.start();
    until(&mut c, &mut m, None, "erster Titel", |c| current(c) != NONE);
    while c.remaining_title() > 0.05 {
        step(&mut c, &mut m, None);
    }
    c.add(
        &more.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>(),
        None,
    );
    let mut n = 0;
    while !c.holding() {
        step(&mut c, &mut m, None);
        n += 1;
        assert!(n < 200, "keine Lücke");
    }
    (c, m)
}

/// Ein Deck löst die still wartende Playlist ab: Der Titel startet nicht unter dem Deck, und
/// „Start“ beginnt danach mit ihm.
#[test]
fn deck_taking_over_in_the_gap_stops_the_waiting_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let b = tone(dir.path(), "lang.wav", LONG);
    let d = tone(dir.path(), "deck.wav", 20.0);
    let (mut c, mut m) = held(dir.path(), &[&b]);
    c.set_background_loading(false);
    c.deck_load(0, d, woa_radio::Cues::default()).unwrap();
    c.set_background_loading(true);
    c.deck_take_over(0, true).unwrap();
    assert!(!c.is_running());
    until(&mut c, &mut m, None, "b gelesen", |c| c.is_preloaded(1));
    for _ in 0..50 {
        step(&mut c, &mut m, None);
        assert_eq!(current(&c), NONE, "Playlist läuft unter dem Deck");
    }
    assert_eq!(c.cue_index(), 1);
}

/// Wird der erwartete Titel in der Lücke gelöscht, geht es mit dem danach weiter.
#[test]
fn removing_the_awaited_title_goes_on_with_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let b = tone(dir.path(), "lang.wav", LONG);
    let d = tone(dir.path(), "danach.wav", 3.0);
    let (mut c, mut m) = held(dir.path(), &[&b, &d]);
    let next = c.show().playlist[2].uid;
    c.remove(1);
    until(&mut c, &mut m, None, "Titel danach", |c| current(c) == next);
    assert!(c.is_running());
}

/// „Weiter“ ohne Auto-Weiter auf eine lange Datei, und der laufende Titel endet vorher: Der
/// gewählte Titel kommt trotzdem, wie angekündigt.
#[test]
fn waiting_jump_survives_the_end_of_the_running_title() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "kurz.wav", 1.0);
    let b = tone(dir.path(), "lang.wav", LONG);
    let (mut c, mut m) = live(&[&a]);
    c.set_auto_next(false);
    c.start();
    until(&mut c, &mut m, None, "erster Titel", |c| current(c) != NONE);
    while c.remaining_title() > 0.05 {
        step(&mut c, &mut m, None);
    }
    c.add(&[b], None);
    let want = c.show().playlist[1].uid;
    c.start_or_next();
    let mut gap = false;
    until(&mut c, &mut m, None, "gewählter Titel", |c| {
        gap |= current(c) == NONE;
        current(c) == want
    });
    assert!(gap, "b war schneller da als gedacht, Test prüft nichts");
}

/// „Vorheriger“ auf eine lange Datei, dann doch „Weiter“: Der spätere Druck gilt, der frühere
/// Wechsel schneidet den Titel nicht mehr ab.
#[test]
fn next_overrules_an_earlier_jump_that_is_still_loading() {
    let dir = tempfile::tempdir().unwrap();
    let long = tone(dir.path(), "lang.wav", LONG);
    let a = tone(dir.path(), "a.wav", 20.0);
    let b = tone(dir.path(), "b.wav", 20.0);
    let (mut c, mut m) = live(&[&long, &a, &b]);
    c.set_cue(1);
    c.start();
    until(&mut c, &mut m, None, "a läuft und b liegt bereit", |c| {
        current(c) != NONE && c.status().next.load(Ordering::Acquire) != NONE
    });
    c.previous();
    c.start_or_next();
    let want = c.show().playlist[2].uid;
    until(&mut c, &mut m, None, "b", |c| current(c) == want);
    until(&mut c, &mut m, None, "lange Datei gelesen", |c| {
        c.is_preloaded(0) || c.remaining_title() < 5.0
    });
    for _ in 0..50 {
        step(&mut c, &mut m, None);
        assert_eq!(current(&c), want, "b wurde abgeschnitten");
    }
}

/// Harte Events kommen auch bei Zufall und „Titel wiederholen“ pünktlich, und „Weiter“ kurz
/// davor blendet nicht in die Stille.
#[test]
fn hard_event_is_on_time_with_shuffle_repeat_and_next() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "a.wav", 40.0);
    let b = tone(dir.path(), "b.wav", 40.0);
    let ev = tone(dir.path(), "event.wav", 2.0);
    for case in ["zufall", "titel", "weiter", "titel+weiter", "vorspulen"] {
        let (mut c, mut m) = live(&[&a, &b, &a]);
        match case {
            "zufall" => c.set_shuffle(true),
            "titel" | "titel+weiter" => c.set_repeat(woa_radio::control::Repeat::One),
            _ => {}
        }
        with_event(&mut c, &ev, Timing::Hard);
        let hour = (T0 + 3600) as f64;
        let mut now = hour - 15.0;
        c.pump_at(now);
        c.start();
        until(&mut c, &mut m, Some(now), "Event eingeplant", |c| {
            current(c) != NONE && c.show().playlist.iter().any(|e| e.path == ev)
        });
        play_for(&mut c, &mut m, &mut now, 1.0);
        if case == "vorspulen" {
            // Der Titel endet weit vor dem Event: Der nächste füllt die Zeit.
            let first = current(&c);
            c.seek(c.remaining_title() - 1.0);
            until(&mut c, &mut m, Some(now), "Titel nach dem Vorspulen", |c| {
                ![NONE, first].contains(&current(c))
            });
            assert!(c.on_air());
        }
        if case.ends_with("weiter") {
            let first = current(&c);
            c.start_or_next();
            until(&mut c, &mut m, Some(now), "Titel nach Weiter", |c| {
                ![NONE, first].contains(&current(c))
            });
        }
        while c.last_event().is_none() {
            assert!(now < hour + 3.0, "{case}: Event kam nicht");
            play_for(&mut c, &mut m, &mut now, 0.1);
        }
        assert!(c.last_event().unwrap().1.abs() < 0.5, "{case}");
        assert_eq!(c.events_missed(), 0, "{case}");
        // Danach geht es mit einem Titel weiter, der noch nicht lief.
        let event = current(&c);
        play_for(&mut c, &mut m, &mut now, 2.5);
        until(&mut c, &mut m, Some(now), "Titel nach dem Event", |c| {
            assert!(c.is_running(), "{case}: Sendung endete nach dem Event");
            ![NONE, event].contains(&current(c))
        });
    }
}

/// Zwei Events zur selben Minute (Jingle und Nachrichten um Mitternacht): Das harte kommt
/// pünktlich, das andere gleich danach, und die Sendung läuft weiter.
#[test]
fn two_events_at_the_same_time_both_play_and_the_show_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "a.wav", 40.0);
    let news = tone(dir.path(), "nachrichten.wav", 2.0);
    let jingle = tone(dir.path(), "jingle.wav", 3.0);
    for second in [Timing::Hard, Timing::Soft] {
        let (mut c, mut m) = live(&[&a, &a, &a]);
        with_event(&mut c, &news, Timing::Hard);
        let mut table = c.events().clone();
        let mut other = table.events[0].clone();
        other.id = 2;
        other.path = jingle.clone();
        other.timing = second;
        table.events.push(other);
        c.set_events(table);
        let hour = (T0 + 3600) as f64;
        let mut now = hour - 15.0;
        c.pump_at(now);
        c.start();
        until(&mut c, &mut m, Some(now), "Events gelesen", |c| {
            current(c) != NONE && c.show().playlist.iter().any(|e| e.path == news)
        });
        for _ in 0..200 {
            step(&mut c, &mut m, Some(now));
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut heard: Vec<PathBuf> = Vec::new();
        let t0 = Instant::now();
        while heard.len() < 4 {
            assert!(t0.elapsed().as_secs() < 90, "{second:?}: nur {heard:?}");
            play_for(&mut c, &mut m, &mut now, 0.05);
            assert!(
                c.is_running(),
                "{second:?}: Sendung endete bei {}",
                now - hour
            );
            if let Some(i) = c.current_index() {
                let p = c.show().playlist[i].path.clone();
                if heard.last() != Some(&p) {
                    if heard.len() == 1 {
                        assert!((now - hour).abs() < 0.6, "{second:?}: {}", now - hour);
                    }
                    heard.push(p);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(heard.len(), 4, "{second:?}: {heard:?}");
        assert_eq!((&heard[0], &heard[3]), (&a, &a), "{second:?}");
        assert!(
            heard.contains(&news) && heard.contains(&jingle),
            "{second:?}"
        );
        assert_eq!(c.events_missed(), 0, "{second:?}");
        if matches!(second, Timing::Soft) {
            assert_eq!(heard[1], news, "das harte zuerst");
            let at = |p: &PathBuf| c.show().playlist.iter().position(|e| e.path == *p);
            assert!(at(&news) < at(&jingle), "sonst käme das harte doppelt");
        }
    }
}

/// Eine gewöhnliche MP3 (unter 8 MiB, wie fast jeder Titel).
fn mp3(dir: &Path, name: &str, seconds: f64) -> PathBuf {
    let path = dir.join(name);
    let l: Vec<f32> = (0..(seconds * f64::from(SR)) as usize)
        .map(|i| 0.25 * (i as f32 * 440.0 * std::f32::consts::TAU / SR as f32).sin())
        .collect();
    woa_engine::export::export_stereo(&path, &l, &l, SR).unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() < 8 << 20);
    path
}

fn own_loads() -> u64 {
    woa_radio::audio::loads_on_this_thread()
}

/// Taktet auch den Cart-Lader (in der Station ein eigener Thread) und wartet auf `done`.
fn until_with_carts(
    c: &mut Controller,
    m: &mut Mixer,
    what: &str,
    mut done: impl FnMut(&mut Controller) -> bool,
) {
    let t0 = Instant::now();
    while !done(c) {
        assert!(t0.elapsed().as_secs() < 90, "{what}: kam nie");
        while let Some((slot, p)) = c.take_urgent_cart_job().or_else(|| c.take_cart_job()) {
            let q = p.clone();
            let r = std::thread::spawn(move || {
                woa_radio::audio::load_stereo(&q, SR).map(|s| (s, None))
            })
            .join()
            .unwrap();
            c.cart_decoded(slot, &p, r);
        }
        step(c, m, None);
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Moderator 22.12.2026: Titel starteten mit 1 bis 2 Sekunden Versatz, wenn Carts liefen. Der
/// Control-Thread las gewöhnliche MP3 beim Drücken selbst, solange standen alle Tasten.
#[test]
fn pressing_start_deck_or_cart_never_decodes_on_the_control_thread() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = (0..5)
        .map(|i| mp3(dir.path(), &format!("t{i}.mp3"), 45.0))
        .collect();
    let mut show = RadioShow {
        crossfade_seconds: 0.0,
        bus_processing: false,
        mic_processing: false,
        playlist: files[..2]
            .iter()
            .map(|f| PlaylistEntry::new(f.as_path()))
            .collect(),
        ..RadioShow::default()
    };
    show.carts[0] = Some(woa_radio::CartEntry::new(files[2].clone()));
    show.carts[1] = Some(woa_radio::CartEntry::new(files[3].clone()));
    let (mut c, mut m) = Controller::new_deferred(show, SR);
    c.set_background_loading(true);
    let before = own_loads();
    c.trigger_cart(0);
    c.trigger_cart(1);
    c.start();
    c.deck_load(0, files[4].clone(), Cues::default()).unwrap();
    c.deck_play(0);
    // Jedes für sich: Auf einem langsamen Rechner ist das erste schon zu Ende, bevor das letzte
    // geladen ist.
    let (mut carts, mut deck, mut title, mut jump) = ([false; 2], false, false, false);
    until_with_carts(&mut c, &mut m, "alles lief", |c| {
        for (i, seen) in carts.iter_mut().enumerate() {
            *seen |= c.carts_playing(0) & (1 << i) != 0;
            // Länger als 3 s geladen: WOA bittet um einen neuen Druck.
            if !*seen && !c.cart_loading(i) {
                c.trigger_cart(i);
            }
        }
        deck |= c.status().deck_state[0].load(Ordering::Acquire) == DECK_PLAYING;
        if !title && current(c) != NONE {
            title = true;
            c.start_or_next();
        }
        jump |= c.current_index() == Some(1);
        carts == [true; 2] && deck && title && jump
    });
    assert_eq!(own_loads(), before, "der Control-Thread hat selbst gelesen");
}

/// Zwei Sätze, in Satz 1 auf Platz 1 eine gewöhnliche MP3.
fn cart_wall(dir: &Path) -> (Controller, Mixer) {
    let mut show = RadioShow {
        crossfade_seconds: 0.0,
        bus_processing: false,
        mic_processing: false,
        ..RadioShow::default()
    };
    show.carts[0] = Some(woa_radio::CartEntry::new(mp3(dir, "cart.mp3", 45.0)));
    let (mut c, m) = Controller::new_deferred(show, SR);
    c.set_background_loading(true);
    (c, m)
}

/// Fertiger Ton, wie ihn der Cart-Thread der Station liefert. Nicht hier dekodiert: Auf einem
/// langsamen Rechner dauerte das länger als die 3 s, die ein gedrücktes Cart wartet.
fn deliver(c: &mut Controller, job: (usize, PathBuf)) {
    let one = vec![0.2f32; SR as usize];
    let s = woa_radio::audio::Stereo {
        left: one.clone(),
        right: one,
    };
    c.cart_decoded(job.0, &job.1, Ok((s, None)));
}

#[test]
fn pressed_cart_plays_even_if_the_set_changes_before_it_is_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = cart_wall(dir.path());
    c.trigger_cart(0);
    let job = c.take_urgent_cart_job().expect("gedrückt: sofort lesen");
    assert!(c.take_urgent_cart_job().is_none(), "nur einmal");
    c.select_cart_set(1).unwrap();
    deliver(&mut c, job);
    step(&mut c, &mut m, None);
    assert_eq!((c.carts_playing(0), c.carts_playing(1)), (1, 0));
}

#[test]
fn pressed_cart_is_taken_back_by_a_new_file_and_fade_all_not_by_a_second_press() {
    let dir = tempfile::tempdir().unwrap();
    let other = tone(dir.path(), "anders.wav", 1.0);
    type Undo = Box<dyn Fn(&mut Controller)>;
    let undos: [Undo; 3] = [
        // Ungeduld: Der zweite Druck bricht nicht ab.
        Box::new(|c| c.trigger_cart(0)),
        Box::new(move |c| c.assign_cart(0, Some(other.clone())).unwrap()),
        Box::new(Controller::fade_all),
    ];
    for (k, undo) in undos.into_iter().enumerate() {
        let (mut c, mut m) = cart_wall(dir.path());
        c.trigger_cart(0);
        let job = c.take_urgent_cart_job().unwrap();
        assert!(c.cart_armed(0));
        undo(&mut c);
        deliver(&mut c, job);
        step(&mut c, &mut m, None);
        assert_eq!(c.carts_playing(0), u32::from(k == 0), "Fall {k}");
    }
}

/// Eilige Carts warten nicht, bis der Lader mit einem anderen fertig ist.
#[test]
fn pressed_cart_overtakes_the_one_being_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _m) = cart_wall(dir.path());
    let b = mp3(dir.path(), "zwei.mp3", 50.0);
    c.assign_cart(1, Some(b.clone())).unwrap();
    assert_eq!(c.take_cart_job().unwrap().0, 0, "der kleinere zuerst");
    c.trigger_cart(1);
    assert!(c.take_cart_job().is_none(), "einer nach dem anderen");
    assert_eq!(c.take_urgent_cart_job(), Some((1, b)));
}

/// Der Cue-Titel wandert auf ein Deck: Die Playlist lädt ihn gleich wieder.
#[test]
fn cue_title_put_on_a_deck_is_loaded_again_for_the_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let a = mp3(dir.path(), "a.mp3", 45.0);
    let (mut c, mut m) = live(&[&a]);
    until(&mut c, &mut m, None, "Vorab-Laden", |c| c.is_preloaded(0));
    c.deck_load(0, a, Cues::default()).unwrap();
    until(&mut c, &mut m, None, "Deck geladen", |c| !c.deck_loading(0));
    until(&mut c, &mut m, None, "wieder da", |c| c.is_preloaded(0));
}

/// „Playlist ablösen“ auf einem Deck, das noch lädt: Die Playlist läuft weiter und wird
/// abgelöst, sobald das Deck bereit ist.
#[test]
fn deck_takes_over_as_soon_as_it_is_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let a = tone(dir.path(), "a.wav", 20.0);
    let (mut c, mut m) = live(&[&a]);
    c.start();
    until(&mut c, &mut m, None, "Playlist", |c| current(c) != NONE);
    c.deck_load(0, mp3(dir.path(), "deck.mp3", 45.0), Cues::default())
        .unwrap();
    c.deck_take_over(0, false).unwrap();
    assert!(c.deck_armed(0) && c.is_running());
    // Ohne Mixer-Takt laden: Sonst wäre die Playlist auf einem langsamen Rechner vorher zu Ende.
    let t0 = Instant::now();
    while c.deck_armed(0) {
        assert!(t0.elapsed().as_secs() < 90, "nie geladen");
        c.load_next_deck();
        std::thread::sleep(Duration::from_millis(1));
    }
    until(&mut c, &mut m, None, "abgelöst", |c| {
        c.status().deck_state[0].load(Ordering::Acquire) == DECK_PLAYING
    });
    assert!(!c.is_running() && c.is_paused());
}
