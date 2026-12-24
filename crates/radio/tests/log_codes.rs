//! #647: Meldungen und Bedienereignisse kommen als feste Codes mit Zahl in der Upload-Senke
//! an, nie mit Text. Geprüft an der echten Senke ohne Netz (`capture_layer`).

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::path::{Path, PathBuf};

use tracing_subscriber::layer::SubscriberExt;
use woa_radio::codes::{self, ALL};
use woa_radio::voicetrack::{VoiceParams, VoiceTrack};
use woa_radio::{Controller, Cues, Mixer, PlaylistEntry, RadioShow};
use woa_telemetry::scrub::{MAX_ART, is_identifier};
use woa_telemetry::{Capture, Event, capture_layer};

const SR: u32 = 8_000;

fn write_wav(path: &Path, seconds: f64) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for _ in 0..(seconds * f64::from(SR)) as usize * 2 {
        w.write_sample(0.1f32).unwrap();
    }
    w.finalize().unwrap();
}

/// Führt `f` mit der Upload-Senke aus.
fn captured(f: impl FnOnce(&Capture)) {
    let (layer, cap) = capture_layer();
    let sub = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(sub, || f(&cap));
}

fn run(c: &mut Controller, m: &mut Mixer, seconds: f64) {
    let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
    for _ in 0..(seconds * f64::from(SR)) as usize / 256 {
        c.pump();
        m.process(&mut l, &mut r);
        // Der Vorlade-Thread (#595) braucht echte Zeit.
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    c.pump();
}

/// Werte aller Ereignisse der Art `art`.
fn values(events: &[Event], art: &str) -> Vec<i64> {
    events
        .iter()
        .filter(|e| e.art() == art)
        .map(Event::wert)
        .collect()
}

/// Nichts als Codes: jede Art ist eine bekannte oder der Name einer Warnung bzw. Messung, und
/// kein Datei- oder Titelname steht irgendwo im Paket.
fn assert_no_text(events: &[Event]) {
    let body = serde_json::to_string(events).unwrap();
    assert!(!body.contains("geheim"), "{body}");
    for e in events {
        assert!(is_identifier(e.art(), MAX_ART), "{e:?}");
        assert!(
            ALL.contains(&e.art())
                || e.art().starts_with("span.")
                || e.art().starts_with("log.warn.")
                || WARNINGS.contains(&e.art()),
            "unknown art: {e:?}"
        );
    }
}

/// Warnungen, die die Szenarien hier auslösen.
const WARNINGS: &[&str] = &[
    "radio.voice_check",
    "radio.track_load_failed",
    "radio.deck_load_failed",
    "radio.decode_failed",
];

fn files(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
    names
        .iter()
        .map(|n| {
            let p = dir.join(format!("geheim-{n}.wav"));
            write_wav(&p, 30.0);
            p
        })
        .collect()
}

#[test]
fn every_code_passes_the_scrubber_and_is_documented() {
    let doc = include_str!("../../../docs/telemetrie.md");
    for art in ALL {
        assert!(is_identifier(art, MAX_ART), "{art}");
        assert!(doc.contains(&format!("`{art}`")), "{art} fehlt in docs");
    }
    // Gegenprobe: ein Titel oder Dateiname wäre keine Art.
    for text in ["Mein Lieblingssong", "sendung.wav", "C:\\Musik\\a.mp3"] {
        assert!(!is_identifier(text, MAX_ART), "{text}");
    }
}

/// Jede Warnung im Radio-Teil heißt nach ihrer Sache, nicht nach Datei und Zeile.
#[test]
fn every_radio_warning_has_a_stable_name() {
    let sources = [
        include_str!("../src/control.rs"),
        include_str!("../src/control/duo.rs"),
        include_str!("../src/station.rs"),
        include_str!("../src/ordner.rs"),
        include_str!("../src/audio.rs"),
        include_str!("../src/party.rs"),
        include_str!("../src/preload.rs"),
        include_str!("../../gui/src/radio.rs"),
    ];
    for src in sources {
        for call in src.split("tracing::warn!(").skip(1) {
            let head: String = call.split(';').next().unwrap().to_string();
            assert!(head.contains("art = "), "warn without art: {head}");
            if let Some(rest) = head.split("art = \"").nth(1) {
                let art = rest.split('"').next().unwrap();
                assert!(is_identifier(art, MAX_ART), "{art}");
            }
        }
    }
}

/// Nachstellen von #644: ein Eintrag neben einem Voice-Track wird viermal verschoben.
#[test]
fn moving_around_a_voice_track_shows_up_as_four_moves_and_a_skipped_voice() {
    let tmp = tempfile::tempdir().unwrap();
    let f = files(tmp.path(), &["a", "stimme", "b", "c"]);
    let mut voice = PlaylistEntry::new(&f[1]);
    voice.voice = Some(VoiceTrack::new(VoiceParams::default()));
    let mut show = RadioShow {
        playlist: vec![
            PlaylistEntry::new(&f[0]),
            voice,
            PlaylistEntry::new(&f[2]),
            PlaylistEntry::new(&f[3]),
        ],
        ..RadioShow::default()
    };
    show.relink_voices();
    captured(|cap| {
        let (mut c, mut m) = Controller::new(show, SR);
        c.start();
        run(&mut c, &mut m, 0.5);
        let mut ev = cap.drain();
        for (n, (from, to)) in [(3, 2), (2, 3), (3, 2), (2, 3)].into_iter().enumerate() {
            assert!(c.move_entry(from, to));
            // Der neue Nachbar wird erst vorab dekodiert (#595), dann erst kommt der
            // Voice-Track dran.
            for _ in 0..500 {
                if values(&ev, codes::MSG_VOICE_SKIPPED).len() > n {
                    break;
                }
                run(&mut c, &mut m, 0.04);
                std::thread::sleep(std::time::Duration::from_millis(10));
                ev.extend(cap.drain());
            }
        }
        assert_eq!(values(&ev, codes::PLAYLIST_START), [1]);
        assert_eq!(values(&ev, codes::PLAYLIST_MOVE), [1, 2, 3, 4]);
        assert_eq!(values(&ev, codes::MSG_VOICE_CHECK), [1]);
        assert_eq!(values(&ev, codes::MSG_VOICE_SKIPPED), [1, 2, 3, 4]);
        assert_eq!(values(&ev, codes::VOICE_SKIPPED), [1, 1, 1, 1]);

        c.confirm_voice(1).unwrap();
        c.stop();
        let ev = cap.drain();
        assert_eq!(values(&ev, codes::VOICE_CONFIRMED), [1]);
        assert_eq!(values(&ev, codes::PLAYLIST_STOP), [1]);
        assert_no_text(&ev);
    });
}

/// Nachstellen von #645: „Zurück zur Playlist“ nach einem Deck, während die Playlist leer ist
/// bzw. die Rückkehr aus ist.
#[test]
fn deck_start_end_and_the_reason_for_not_returning() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("geheim-jingle.wav");
    write_wav(&file, 0.5);
    captured(|cap| {
        let (mut c, mut m) = Controller::new(RadioShow::default(), SR);
        c.deck_load(2, file.clone(), Cues::default()).unwrap();
        for (on, reason) in [(true, 2), (false, 3)] {
            c.set_deck_return(2, on);
            c.deck_cue(2);
            c.deck_play(2);
            run(&mut c, &mut m, 1.5);
            let ev = cap.drain();
            assert_eq!(values(&ev, codes::DECK_START), [2], "{ev:?}");
            assert_eq!(values(&ev, codes::DECK_END), [2], "{ev:?}");
            assert_eq!(values(&ev, codes::DECK_RETURN_SKIPPED), [reason], "{ev:?}");
            assert_no_text(&ev);
        }
    });
}

#[test]
fn playlist_end_empty_playlist_and_load_errors_are_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let short = tmp.path().join("geheim-kurz.wav");
    write_wav(&short, 1.0);
    captured(|cap| {
        let (mut c, mut m) = Controller::new(RadioShow::default(), SR);
        c.start();
        assert_eq!(values(&cap.drain(), codes::MSG_PLAYLIST_EMPTY), [1]);

        c.add(std::slice::from_ref(&short), None);
        c.start();
        run(&mut c, &mut m, 3.0);
        let ev = cap.drain();
        assert_eq!(values(&ev, codes::PLAYLIST_END), [1], "{ev:?}");

        let missing = tmp.path().join("geheim-fehlt.wav");
        assert!(c.deck_load(0, missing.clone(), Cues::default()).is_err());
        c.report(
            codes::MSG_DECK_FAILED,
            "geheim: Text nur für den Schirm".into(),
        );
        c.add(&[missing], Some(0));
        c.set_cue(0);
        c.start();
        let ev = cap.drain();
        assert_eq!(values(&ev, codes::MSG_DECK_LOAD_FAILED), [1], "{ev:?}");
        assert_eq!(values(&ev, codes::MSG_DECK_FAILED), [1], "{ev:?}");
        assert_eq!(values(&ev, codes::MSG_TRACK_LOAD_FAILED), [1], "{ev:?}");
        assert_no_text(&ev);
    });
}

/// Wiederkehrende Meldungen fluten nicht: die ersten 20, danach nur Zweierpotenzen.
#[test]
fn a_repeating_message_keeps_its_count_without_flooding() {
    captured(|cap| {
        let mut c = woa_radio::codes::Codes::default();
        for _ in 0..100 {
            c.emit(codes::MSG_RECORDING_DROPPED);
        }
        let v = values(&cap.drain(), codes::MSG_RECORDING_DROPPED);
        assert_eq!(v.len(), 22);
        assert_eq!(v.last(), Some(&64));
    });
}

/// #651: Neuverbindungen, verworfene Daten, Unterläufe und Hänger von woa-streamd kommen
/// mit ihrem Stand an, gebremst, und je Prozess von vorn.
#[test]
fn stream_counters_are_codes_with_their_totals() {
    let base = codes::StreamCounters {
        pid: 1,
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let at = |s: u64| t + std::time::Duration::from_secs(s);
    captured(|cap| {
        let mut w = codes::StreamWatch::default();
        w.observe(base, at(0));
        assert!(cap.drain().is_empty());

        let lost = codes::StreamCounters {
            reconnects: 1,
            bytes_dropped: 4_000,
            live_underruns: 2,
            stalls: 1,
            ..base
        };
        w.observe(lost, at(1));
        let ev = cap.drain();
        assert_eq!(values(&ev, codes::STREAM_RECONNECTS), [1], "{ev:?}");
        assert_eq!(values(&ev, codes::STREAM_BYTES_DROPPED), [4_000]);
        assert_eq!(values(&ev, codes::STREAM_LIVE_UNDERRUNS), [2]);
        assert_eq!(values(&ev, codes::STREAM_STALLS), [1]);
        assert_no_text(&ev);

        let more = codes::StreamCounters {
            bytes_dropped: 9_000,
            ..lost
        };
        w.observe(more, at(2));
        assert!(cap.drain().is_empty(), "gebremst");
        w.observe(more, at(11));
        let ev = cap.drain();
        assert_eq!(values(&ev, codes::STREAM_BYTES_DROPPED), [9_000], "{ev:?}");
        assert_eq!(ev.len(), 1, "{ev:?}");

        // Eine Pause kommt mit Dauer, Arbeitsanteil und freiem Speicher, einmal.
        let gap = codes::StreamCounters {
            gaps: 1,
            gap_ms: 1_800,
            gap_work_ms: 3,
            gap_free_mb: Some(412),
            ..more
        };
        w.observe(gap, at(12));
        let ev = cap.drain();
        assert_eq!(values(&ev, codes::STREAM_GAPS), [1], "{ev:?}");
        assert_eq!(values(&ev, codes::STREAM_GAP_MS), [1_800]);
        assert_eq!(values(&ev, codes::STREAM_GAP_WORK_MS), [3]);
        assert_eq!(values(&ev, codes::STREAM_GAP_FREE_MB), [412]);
        assert_no_text(&ev);
        w.observe(gap, at(30));
        assert!(cap.drain().is_empty(), "dieselbe Pause nur einmal");

        // Neuer woa-streamd: seine Zähler beginnen bei 0.
        let next = codes::StreamCounters {
            pid: 2,
            reconnects: 1,
            ..Default::default()
        };
        w.observe(next, at(31));
        assert_eq!(values(&cap.drain(), codes::STREAM_RECONNECTS), [1]);
    });
}
