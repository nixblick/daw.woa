//! Party- und DJ-Decks im Betrieb: Der Control-Thread liest keine Datei selbst
//! ([`loads_on_this_thread`]), und was während des Ladens gedrückt wird, geschieht danach von
//! selbst. Die Tests warten auf Ereignisse, nicht auf Uhrzeiten.
//!
//! „Lädt noch“ ist hier kein Glücksspiel: Der Test taktet den Controller nur, wenn er will, und
//! ohne Takt legt niemand einen Titel ein.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use woa_radio::audio::loads_on_this_thread;
use woa_radio::control::{DjCommand, DjTrackInfo, PartySideView};
use woa_radio::{Controller, Mixer, PlaylistEntry, RadioShow};

const SR: u32 = 48_000;
const BLOCK: usize = 240;

fn tone(dir: &Path, name: &str, seconds: f64) -> PathBuf {
    let path = dir.join(name);
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&path, spec).unwrap();
    for i in 0..(seconds * f64::from(SR)) as usize {
        let v = (8000.0 * (i as f32 * 440.0 * std::f32::consts::TAU / SR as f32).sin()) as i16;
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
    path
}

/// `lens`: Länge je Titel in Sekunden; 0 = unlesbare Datei.
fn party(dir: &Path, lens: &[f64]) -> (Controller, Mixer) {
    let playlist = lens
        .iter()
        .enumerate()
        .map(|(k, &s)| {
            let name = format!("t{k}.wav");
            let p = if s > 0.0 {
                tone(dir, &name, s)
            } else {
                let p = dir.join(name);
                std::fs::write(&p, b"kein wav").unwrap();
                p
            };
            PlaylistEntry::new(&p)
        })
        .collect();
    let show = RadioShow {
        crossfade_seconds: 1.0,
        party_auto: true,
        bus_processing: false,
        mic_processing: false,
        playlist,
        ..RadioShow::default()
    };
    let (mut c, m) = Controller::new_deferred(show, SR);
    c.set_background_loading(true);
    (c, m)
}

/// Nur der Mixer (Ton läuft weiter, der Controller legt nichts ein).
fn sound(m: &mut Mixer, blocks: usize) -> f32 {
    let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
    let mut peak = 0.0f32;
    for _ in 0..blocks {
        m.process(&mut l, &mut r);
        peak = l.iter().fold(peak, |p, v| p.max(v.abs()));
    }
    peak
}

fn until(c: &mut Controller, m: &mut Mixer, what: &str, done: impl Fn(&Controller) -> bool) {
    let t0 = Instant::now();
    while !done(c) {
        assert!(
            t0.elapsed().as_secs() < 60,
            "{what}: kam nie, {:?}",
            c.party_view()
        );
        c.pump();
        sound(m, 1);
        std::thread::sleep(Duration::from_micros(200));
    }
}

fn side(c: &Controller, s: usize) -> PartySideView {
    c.party_view().unwrap().sides[s].clone()
}

fn both_ready(c: &Controller) -> bool {
    (0..2).all(|s| {
        let v = side(c, s);
        v.index.is_some() && !v.loading && v.end > 0.0
    })
}

/// Der ganze Abend ohne einen Lesevorgang im Control-Thread: hinein, Start, zwei Übergänge von
/// selbst, „Weiter“, „Zurück“, DJ-Laden und DJ-Weiter.
#[test]
fn the_control_thread_never_reads_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[2.0, 2.0, 20.0, 20.0, 5.0, 5.0]);
    let before = loads_on_this_thread();
    c.party_enter();
    assert_eq!(side(&c, 0).index, Some(0), "der Titel steht sofort fest");
    c.party_start();
    until(&mut c, &mut m, "erster Titel", |c| side(c, 0).playing);
    until(&mut c, &mut m, "von selbst zum zweiten", |c| {
        side(c, 1).playing && side(c, 1).index == Some(1)
    });
    until(&mut c, &mut m, "von selbst zum dritten", |c| {
        side(c, 0).playing && side(c, 0).index == Some(2)
    });
    c.party_next();
    until(&mut c, &mut m, "Weiter", |c| {
        side(c, 1).playing && side(c, 1).index == Some(3)
    });
    c.party_previous();
    until(&mut c, &mut m, "Zurück", |c| {
        c.party_live_index() == Some(2) && side(c, 0).playing
    });
    c.party_pause_all();
    until(&mut c, &mut m, "Pause", |c| !c.party_playing());
    c.dj(DjCommand::View { dj: true }).unwrap();
    c.dj(DjCommand::Load { side: 0, index: 4 }).unwrap();
    c.dj(DjCommand::Load { side: 1, index: 5 }).unwrap();
    c.dj(DjCommand::Play { side: 0 }).unwrap();
    until(&mut c, &mut m, "DJ-Play nach dem Laden", |c| {
        side(c, 0).playing && side(c, 0).index == Some(4)
    });
    assert_eq!(loads_on_this_thread(), before, "Control-Thread hat gelesen");
}

/// Der laufende Titel wird übernommen, nicht neu gelesen: Er spielt ohne Lücke weiter.
#[test]
fn entering_keeps_the_running_title_without_reading_it_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[20.0, 3.0, 3.0]);
    c.start();
    until(&mut c, &mut m, "Playlist läuft", |c| {
        c.current_index() == Some(0)
    });
    // Auch der nächste liegt schon bereit: früher galt nur der zuletzt gelesene als bekannt.
    for _ in 0..200 {
        c.pump();
        sound(&mut m, 1);
    }
    std::fs::remove_file(dir.path().join("t0.wav")).unwrap();
    let before = loads_on_this_thread();
    c.party_enter();
    assert!(!side(&c, 0).loading, "der Puffer der Playlist gilt");
    assert!(sound(&mut m, 4) > 0.1, "kein Loch beim Wechsel");
    assert!(side(&c, 0).playing);
    assert_eq!(loads_on_this_thread(), before);
}

/// Start gedrückt, solange der Titel lädt: Er startet von selbst; Pause nimmt es zurück.
#[test]
fn play_while_loading_starts_later_and_pause_takes_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[3.0, 3.0]);
    c.party_enter();
    if side(&c, 0).loading {
        c.party_play(0);
        assert!(side(&c, 0).armed);
        c.party_pause(0);
        assert!(!side(&c, 0).armed);
    }
    until(&mut c, &mut m, "geladen", both_ready);
    assert!(!c.party_playing(), "zurückgenommen heißt: bleibt stehen");
    c.party_play(0);
    until(&mut c, &mut m, "läuft", |c| side(c, 0).playing);
}

/// Der nächste Titel ist beim Ende des laufenden noch nicht da: Er kommt danach, statt dass es
/// still bleibt oder der alte Titel von vorn beginnt.
#[test]
fn a_late_title_still_takes_over_after_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[3.0, 3.0, 3.0, 3.0]);
    c.party_enter();
    until(&mut c, &mut m, "geladen", both_ready);
    c.party_start();
    until(&mut c, &mut m, "läuft", |c| side(c, 0).playing);
    // Frisch angefordert und noch nicht eingelegt, dann läuft der Titel in einem Zug aus.
    c.remove(1);
    c.pump();
    let was_loading = side(&c, 1).loading;
    sound(&mut m, 700);
    assert!(!side(&c, 0).playing, "der erste ist zu Ende");
    until(&mut c, &mut m, "der nächste übernimmt", |c| {
        side(c, 1).playing
    });
    assert_eq!(
        side(&c, 1).index,
        Some(1),
        "geladen wurde noch: {was_loading}"
    );
    // Und der Abend geht weiter.
    until(&mut c, &mut m, "auch der übernächste", |c| {
        side(c, 0).playing && side(c, 0).index == Some(2)
    });
}

/// Pause, während der Übergang auf einen ladenden Titel wartet: Es bleibt still.
#[test]
fn pause_all_also_cancels_a_waiting_transition() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[3.0, 3.0, 3.0]);
    c.party_enter();
    until(&mut c, &mut m, "geladen", both_ready);
    c.party_start();
    until(&mut c, &mut m, "läuft", |c| side(c, 0).playing);
    c.remove(1);
    c.pump();
    c.party_next();
    c.party_pause_all();
    until(&mut c, &mut m, "geladen und still", |c| {
        both_ready(c) && !c.party_playing()
    });
    for _ in 0..100 {
        c.pump();
        sound(&mut m, 1);
    }
    assert!(!c.party_playing() && !c.party_armed());
}

/// Eine kaputte Datei hält den Übergang nicht auf und wird genau einmal gemeldet.
#[test]
fn an_unreadable_title_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[2.0, 0.0, 0.0, 2.0]);
    c.party_enter();
    c.party_start();
    until(&mut c, &mut m, "der vierte übernimmt", |c| {
        side(c, 1).playing && side(c, 1).index == Some(3)
    });
}

/// Bei Zufall steht die Wahl fest, solange der Titel lädt.
#[test]
fn shuffle_does_not_change_its_mind_while_loading() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[2.0; 8]);
    c.toggle_shuffle();
    c.party_enter();
    let pick = side(&c, 1).index;
    assert!(pick.is_some());
    until(&mut c, &mut m, "geladen", |c| {
        assert_eq!(side(c, 1).index, pick);
        both_ready(c)
    });
}

/// Die Oberfläche schickt Tempo und Tonart, sobald der Titel feststeht, also oft vor dem Ende
/// des Ladens. Sie dürfen beim Einlegen nicht verloren gehen.
#[test]
fn analysis_sent_while_loading_survives() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[3.0, 3.0]);
    c.party_enter();
    c.dj(DjCommand::View { dj: true }).unwrap();
    c.dj_track_info(
        0,
        DjTrackInfo {
            index: 0,
            bpm: Some(120.0),
            ..DjTrackInfo::default()
        },
    );
    until(&mut c, &mut m, "geladen", both_ready);
    let v = c.dj_view().unwrap();
    assert_eq!(v.decks[0].bpm, Some(120.0));
    assert!(v.decks[0].cue_point.is_some());
}

/// DJ-„Weiter“ auf ein ladendes Deck: Es übernimmt danach, das alte hält an und lädt weiter.
#[test]
fn dj_transition_waits_for_the_loading_deck() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[30.0, 30.0, 3.0]);
    c.party_enter();
    c.dj(DjCommand::View { dj: true }).unwrap();
    c.dj(DjCommand::Play { side: 0 }).unwrap();
    until(&mut c, &mut m, "A läuft", |c| side(c, 0).playing);
    c.dj(DjCommand::Load { side: 1, index: 1 }).unwrap();
    c.dj(DjCommand::Transition).unwrap();
    until(&mut c, &mut m, "B übernimmt", |c| side(c, 1).playing);
    until(&mut c, &mut m, "A hat den dritten", |c| {
        !side(c, 0).playing && side(c, 0).index == Some(2) && !side(c, 0).loading
    });
}

/// „Zurück“ auf einen Titel, der erst gelesen werden muss: Er spielt und bleibt liegen, die
/// Automatik schiebt der Seite keinen anderen unter.
#[test]
fn back_to_a_title_that_must_be_read_keeps_playing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[60.0, 60.0, 60.0, 60.0]);
    c.set_cue(2);
    c.party_enter();
    c.party_start();
    until(
        &mut c,
        &mut m,
        "dritter läuft, vierter liegt bereit",
        |c| side(c, 0).playing && side(c, 0).index == Some(2) && both_ready(c),
    );
    c.party_previous();
    until(&mut c, &mut m, "der zweite läuft", |c| side(c, 1).playing);
    for _ in 0..400 {
        c.pump();
        assert!(side(&c, 1).playing);
        assert_eq!(side(&c, 1).index, Some(1));
        sound(&mut m, 1);
    }
    assert!(sound(&mut m, 4) > 0.1, "und ist zu hören");
}

/// „Weiter“ früh im Titel: Der alte hält danach an und macht seine Seite frei, also geht es am
/// Ende des neuen weiter. Ein zweiter Druck während der Fahrt führt weiter, nicht zurück.
#[test]
fn next_early_in_a_long_title_does_not_end_in_silence() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[120.0, 4.0, 4.0, 60.0]);
    c.party_enter();
    c.party_start();
    until(&mut c, &mut m, "läuft", |c| {
        side(c, 0).playing && both_ready(c)
    });
    c.party_next();
    until(&mut c, &mut m, "der dritte kommt von selbst", |c| {
        side(c, 0).playing && side(c, 0).index == Some(2)
    });
    until(&mut c, &mut m, "der vierte", |c| {
        side(c, 1).playing && side(c, 1).index == Some(3)
    });
}

#[test]
fn next_twice_goes_two_titles_on() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[60.0, 60.0, 60.0]);
    c.party_enter();
    c.party_start();
    until(&mut c, &mut m, "läuft", |c| {
        side(c, 0).playing && both_ready(c)
    });
    c.party_next();
    c.pump();
    sound(&mut m, 2);
    c.party_next();
    until(&mut c, &mut m, "der dritte", |c| {
        c.party_live_index() == Some(2) && side(c, 0).playing
    });
}

/// Im Stand „Zurück“, dann gleich Play: Der vorige Titel spielt, sobald er da ist.
#[test]
fn back_then_play_while_standing_plays_the_previous_title() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[3.0, 3.0, 3.0, 3.0]);
    c.set_cue(2);
    c.party_enter();
    until(&mut c, &mut m, "geladen", both_ready);
    c.party_previous();
    c.party_start();
    until(&mut c, &mut m, "der zweite läuft", |c| {
        c.party_playing() && c.party_live_index() == Some(1)
    });
}

/// Der erste Titel ist nicht lesbar, Play war schon gedrückt: Dann spielt der nächste lesbare.
#[test]
fn play_on_an_unreadable_first_title_starts_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[0.0, 0.0, 3.0]);
    c.party_enter();
    c.party_start();
    until(&mut c, &mut m, "der dritte läuft", |c| {
        c.party_playing() && c.party_live_index() == Some(2)
    });
}

/// Wer die Party verlässt, während der gestartete Titel noch lädt, hört ihn in der Playlist.
#[test]
fn leaving_while_the_started_title_loads_starts_the_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[3.0, 3.0]);
    c.party_enter();
    c.party_start();
    c.party_leave();
    until(&mut c, &mut m, "die Playlist spielt", |c| {
        c.is_running() && c.current_index() == Some(0)
    });
    assert!(sound(&mut m, 8) > 0.1);
}

/// Zufall ohne Wiederholen: jeder Titel genau einmal, dann ist Schluss.
#[test]
fn shuffle_plays_every_title_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = party(dir.path(), &[2.5, 2.5, 0.0, 2.5, 2.5, 2.5]);
    c.toggle_shuffle();
    c.party_enter();
    c.party_start();
    until(&mut c, &mut m, "läuft", |c| c.party_playing());
    // Starts je Seite: Beim Überblenden sind kurz zwei Titel zugleich an.
    let heard = std::cell::RefCell::new(Vec::new());
    let on = std::cell::RefCell::new([None; 2]);
    until(&mut c, &mut m, "Ende", |c| {
        for s in 0..2 {
            let v = side(c, s);
            let now = v.index.filter(|_| v.playing);
            if now != on.borrow()[s] {
                on.borrow_mut()[s] = now;
                heard.borrow_mut().extend(now);
            }
        }
        !c.party_playing() && !c.party_armed() && heard.borrow().len() >= 5
    });
    let mut h = heard.into_inner();
    h.sort_unstable();
    assert_eq!(h, [0, 1, 3, 4, 5]);
}
