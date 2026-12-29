//! Sendemixer: jeder Process-Aufruf unter `assert_no_alloc`, dazu Crossfade, Ducking,
//! Carts, Mikro, Stopp, Mitschnitt und Offline-Render (Länge, Lautheit).

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use woa_engine::loudness::integrated_lufs;
use woa_radio::mixer::NONE;
use woa_radio::{Controller, Mixer, PlaylistEntry, RadioShow, render};

#[global_allocator]
static ALLOC: AllocDisabler = AllocDisabler;

const SR: u32 = 48_000;
const BLOCK: usize = 256;

/// Schreibt `seconds` Sinus (oder Gleichwert bei `freq == 0`) mit Amplitude `amp`.
fn write_tone(path: &Path, seconds: f64, freq: f32, amp: f32) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    let n = (seconds * f64::from(SR)) as usize;
    for i in 0..n {
        let v = if freq == 0.0 {
            amp
        } else {
            (i as f32 * freq * std::f32::consts::TAU / SR as f32).sin() * amp
        };
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
}

fn show_of(paths: &[PathBuf], crossfade: f64) -> RadioShow {
    RadioShow {
        crossfade_seconds: crossfade,
        // Diese Tests prüfen die Mechanik des Mixers; das Processing hat eigene Tests.
        bus_processing: false,
        mic_processing: false,
        playlist: paths.iter().map(PlaylistEntry::new).collect(),
        ..RadioShow::default()
    }
}

/// Ein Block unter `assert_no_alloc`, vorher und nachher ein Control-Takt.
fn block(c: &mut Controller, m: &mut Mixer, l: &mut [f32], r: &mut [f32]) {
    c.pump();
    assert_no_alloc(|| m.process(l, r));
    c.pump();
}

#[test]
fn crossfade_is_constant_power_and_handover_is_alloc_free() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    let b = tmp.path().join("b.wav");
    // DC 0.5 on both: auto-gain off (no measurement possible for DC? it is measured),
    // so compare shapes relative to the steady level.
    write_tone(&a, 1.0, 0.0, 0.5);
    write_tone(&b, 1.0, 0.0, 0.5);
    let mut show = show_of(&[a, b], 0.25);
    show.target_lufs = -16.0;
    let (mut c, mut m) = Controller::new(show, SR);
    c.start();
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    let mut out = Vec::new();
    for _ in 0..(2 * SR as usize / BLOCK) {
        block(&mut c, &mut m, &mut l, &mut r);
        out.extend_from_slice(&l);
    }
    let xf = SR as usize / 4;
    let steady = out[1000];
    assert!(steady > 0.0);
    // Crossfade starts at 1 s − 0.25 s; in the middle both are at −3 dB: sum = √2 · steady.
    let start = SR as usize - xf;
    let mid = out[start + xf / 2];
    assert!(
        (mid / steady - std::f32::consts::SQRT_2).abs() < 0.01,
        "{mid} vs {steady}"
    );
    // Before and after the fade: steady level, no gap.
    assert!((out[start - 1] / steady - 1.0).abs() < 1e-3);
    assert!((out[start + xf + 10] / steady - 1.0).abs() < 1e-3);
    // Ends at 2 s − 0.25 s.
    let end = 2 * SR as usize - xf;
    assert!(out[end - 1] > 0.0 && out[end + 1] == 0.0);
    assert_eq!(c.status().music_end.load(Ordering::Acquire), end as u64);
    assert!(c.finished());
}

#[test]
fn ducking_cart_mic_stop_and_recording() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("musik.wav");
    let jingle = tmp.path().join("jingle.wav");
    write_tone(&a, 3.0, 0.0, 0.2);
    write_tone(&jingle, 0.1, 0.0, 0.1);
    let mut show = show_of(&[a], 3.0);
    show.duck_db = -12.0;
    // Dieser Test misst das Mikro-Ducking; das Cart-Ducking hat einen eigenen Test (#149).
    show.cart_duck = false;
    let (mut c, mut m) = Controller::new(show, SR);
    c.assign_cart(4, Some(jingle)).unwrap();
    let (mut mic_tx, mic_rx) = rtrb::RingBuffer::new(SR as usize);
    c.set_mic_input(Some(mic_rx));
    c.start_recording(tmp.path());
    c.start();

    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    for _ in 0..20 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    let music = l[BLOCK - 1];
    assert!(music > 0.0);

    // Cart overlays the music.
    c.trigger_cart(4);
    block(&mut c, &mut m, &mut l, &mut r);
    let with_cart = l[BLOCK - 1];
    assert!(with_cart > music * 1.1, "{with_cart} vs {music}");
    assert_ne!(c.status().carts[0].load(Ordering::Acquire) & (1 << 4), 0);

    // Mic open and spoken into (a quiet ±0.01 voice, above the gate): music glides down by
    // 12 dB, no step larger than a small fraction. Averaging two samples cancels the voice.
    c.set_mic_open(true);
    let mut prev = l[BLOCK - 1];
    let mut max_step = 0.0f32;
    let mut last = 0.0;
    for _ in 0..(SR as usize / BLOCK) {
        for k in 0..BLOCK {
            let v = if k % 2 == 0 { 0.01 } else { -0.01 };
            let _ = mic_tx.push(v);
            let _ = mic_tx.push(v);
        }
        block(&mut c, &mut m, &mut l, &mut r);
        for &v in l.iter() {
            max_step = max_step.max((v - prev).abs());
            prev = v;
        }
        last = (l[BLOCK - 1] + l[BLOCK - 2]) / 2.0;
    }
    // The cart (0.1 s) is over by now; only ducked music remains.
    assert_eq!(c.status().carts[0].load(Ordering::Acquire) & (1 << 4), 0);
    let ratio = 20.0 * (last / music).log10();
    assert!((ratio + 12.0).abs() < 0.2, "ducked by {ratio} dB");
    assert!(max_step < 0.12, "smooth: {max_step}");
    assert!(c.status().mic_open.load(Ordering::Acquire));

    // Mic closed: back up (linear in 1 s).
    c.set_mic_open(false);
    for _ in 0..(SR as usize * 6 / 5 / BLOCK) {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert!((l[BLOCK - 1] / music - 1.0).abs() < 0.01);

    // Next without a following title fades out; Stop is quiet and alloc-free.
    c.stop();
    for _ in 0..10 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert!(l.iter().all(|v| *v == 0.0));
    assert_eq!(c.status().current.load(Ordering::Acquire), NONE);

    let files = c.finish_recording(std::time::Duration::from_secs(30));
    assert_eq!(files.len(), 1);
    let name = files[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("sendung-20") && name.ends_with(".wav"),
        "{name}"
    );
    assert!(files[0].starts_with(tmp.path().join("mitschnitte")));
    let reader = hound::WavReader::open(&files[0]).unwrap();
    assert_eq!(reader.spec().channels, 2);
    assert_eq!(reader.spec().bits_per_sample, 16);
    assert!(reader.duration() as usize > 2 * SR as usize);
}

#[test]
fn next_crossfades_early() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    let b = tmp.path().join("b.wav");
    write_tone(&a, 10.0, 0.0, 0.3);
    write_tone(&b, 2.0, 0.0, 0.3);
    let (mut c, mut m) = Controller::new(show_of(&[a, b], 0.5), SR);
    c.start();
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    for _ in 0..10 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert_eq!(c.current_index(), Some(0));
    c.start_or_next();
    for _ in 0..(SR as usize / BLOCK) {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert_eq!(c.current_index(), Some(1), "second title after 0.5 s fade");
    assert!(c.remaining_title() < 2.0 && c.remaining_title() > 0.5);
}

#[test]
fn render_length_and_loudness() {
    let tmp = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for (i, (secs, freq, amp)) in [(8.0, 440.0, 0.05), (6.0, 660.0, 0.4), (7.0, 550.0, 0.15)]
        .into_iter()
        .enumerate()
    {
        let p = tmp.path().join(format!("t{i}.wav"));
        write_tone(&p, secs, freq, amp);
        paths.push(p);
    }
    let mut show = show_of(&paths, 3.0);
    show.bus_processing = true;
    let out = render(&show, SR).unwrap();
    let expect = (8 + 6 + 7 - 3 - 3) * SR as usize;
    assert_eq!(out.left.len(), expect);
    let lufs = integrated_lufs(&out.left, &out.right, SR).unwrap();
    assert!((lufs + 16.0).abs() <= 1.0, "{lufs}");
    let peak = out.left.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(peak <= 0.8913, "ceiling -1 dBFS: {peak}");
}

#[test]
fn bus_processing_limits_and_levels_without_alloc() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("laut.wav");
    let jingle = tmp.path().join("jingle.wav");
    // Lauter Titel und ein Cart darüber: die rohe Summe liegt über 0 dBFS.
    write_tone(&a, 12.0, 440.0, 0.9);
    write_tone(&jingle, 2.0, 660.0, 0.9);
    let mut show = show_of(&[a], 0.0);
    show.bus_processing = true;
    show.mic_processing = true;
    let (mut c, mut m) = Controller::new(show, SR);
    c.assign_cart(0, Some(jingle)).unwrap();
    let (mut mic_tx, mic_rx) = rtrb::RingBuffer::new(SR as usize);
    c.set_mic_input(Some(mic_rx));
    let (producer, mut consumer) = rtrb::RingBuffer::new(SR as usize * 2);
    c.set_stream_output(Some(producer));
    c.start();
    c.trigger_cart(0);
    c.set_mic_open(true);
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    let mut sent = Vec::new();
    let mut peak = 0.0f32;
    for b in 0..(10 * SR as usize / BLOCK) {
        for i in 0..BLOCK {
            let t = (b * BLOCK + i) as f32;
            let v = (t * 1000.0 * std::f32::consts::TAU / SR as f32).sin() * 0.5;
            let _ = mic_tx.push(v);
            let _ = mic_tx.push(v);
        }
        block(&mut c, &mut m, &mut l, &mut r);
        while let Ok(v) = consumer.pop() {
            peak = peak.max(v.abs());
            sent.push(v);
        }
    }
    assert!(peak <= 0.8913, "stream never above -1 dBFS: {peak}");
    assert!(
        c.status().take_bus_reduction() > 0.0,
        "limiter/compressor worked"
    );
    assert!(c.status().mic_gate_open.load(Ordering::Relaxed));
    // #297: the bus no longer rides the level; each title keeps its own fixed gain.
    assert_eq!(c.status().bus_agc_db(), 0.0);

    // Switched off: the AGC reports 0 dB.
    c.set_processing(false, false);
    block(&mut c, &mut m, &mut l, &mut r);
    block(&mut c, &mut m, &mut l, &mut r);
    assert_eq!(c.status().bus_agc_db(), 0.0);
}

#[test]
fn stream_ring_gets_the_broadcast_without_alloc_and_counts_drops() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    write_tone(&a, 1.0, 0.0, 0.5);
    let (mut c, mut m) = Controller::new(show_of(&[a], 0.0), SR);
    let (producer, mut consumer) = rtrb::RingBuffer::new(BLOCK * 2 * 3);
    c.set_stream_output(Some(producer));
    c.start();
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    for _ in 0..20 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    // The ring holds 3 blocks; the rest is counted and never blocks the callback.
    assert_eq!(consumer.slots(), BLOCK * 2 * 3);
    let dropped = c.status().stream_dropped.load(Ordering::Relaxed);
    assert_eq!(dropped as usize, BLOCK * 2 * 17);
    let mut got = Vec::new();
    while let Ok(v) = consumer.pop() {
        got.push(v);
    }
    assert!(got.iter().any(|v| *v > 0.1), "music in stream");
    // Detached: no more pushes.
    c.set_stream_output(None);
    block(&mut c, &mut m, &mut l, &mut r);
    block(&mut c, &mut m, &mut l, &mut r);
    assert_eq!(consumer.slots(), 0);
}

/// Paket 14: Pegelregler für Musik und Carts (vom Controller-Fader), geglättet und ohne
/// Allokation im Process-Aufruf.
#[test]
fn level_faders_scale_music_and_carts_smoothly() {
    use woa_radio::mixer::LevelBus;
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("musik.wav");
    let jingle = tmp.path().join("jingle.wav");
    write_tone(&a, 3.0, 0.0, 0.4);
    write_tone(&jingle, 2.0, 0.0, 0.2);
    let mut show = show_of(&[a], 3.0);
    // Hier zählen die Regler, nicht das Cart-Ducking (#149).
    show.cart_duck = false;
    let (mut c, mut m) = Controller::new(show, SR);
    c.assign_cart(0, Some(jingle)).unwrap();
    c.start();
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    for _ in 0..20 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    let full = l[BLOCK - 1];
    // Die Musik hat ihre Titel-Verstärkung (Lautheitsausgleich); gerechnet wird relativ.
    assert!(full > 0.1, "{full}");

    // Musik auf −6 dB: gleitet hin (kein Sprung), landet bei der Hälfte.
    c.set_level(LevelBus::Music, -6.0206);
    let mut prev = full;
    let mut max_step = 0.0f32;
    for _ in 0..40 {
        block(&mut c, &mut m, &mut l, &mut r);
        for &x in l.iter() {
            max_step = max_step.max((x - prev).abs());
            prev = x;
        }
    }
    assert!((l[BLOCK - 1] - full / 2.0).abs() < 2e-3, "{}", l[BLOCK - 1]);
    assert!(max_step < 0.002, "Sprung {max_step}");

    // Cart dazu, Carts-Regler ganz unten: nur die Musik bleibt.
    c.set_level(LevelBus::Carts, -100.0);
    c.trigger_cart(0);
    for _ in 0..40 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert_ne!(
        c.status().carts[0].load(Ordering::Acquire) & 1,
        0,
        "Cart läuft"
    );
    assert!((l[BLOCK - 1] - full / 2.0).abs() < 2e-3, "{}", l[BLOCK - 1]);
    // Carts wieder auf 0 dB: Cart hörbar.
    c.set_level(LevelBus::Carts, 0.0);
    for _ in 0..40 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert!(
        (l[BLOCK - 1] - (full / 2.0 + 0.2)).abs() < 2e-3,
        "{}",
        l[BLOCK - 1]
    );
}

#[test]
fn cue_points_shape_the_offline_render() {
    let tmp = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for (i, secs) in [8.0, 6.0].into_iter().enumerate() {
        let p = tmp.path().join(format!("c{i}.wav"));
        write_tone(&p, secs, 440.0, 0.2);
        paths.push(p);
    }
    let mut show = show_of(&paths, 3.0);
    // Titel 1: 1 s bis 7 s, Fade-Out ab 6 s (1 s Überblendung); Titel 2 ab 2 s.
    show.playlist[0].cues = woa_radio::Cues {
        cue_in: Some(1.0),
        cue_out: Some(7.0),
        fade_out: Some(6.0),
        ramp: Some(3.0),
        ..Default::default()
    };
    show.playlist[1].cues = woa_radio::Cues {
        cue_in: Some(2.0),
        ..Default::default()
    };
    let out = render(&show, SR).unwrap();
    // 6 s + 4 s - 1 s = 9 s.
    assert_eq!(out.left.len(), 9 * SR as usize);
    // Die Vorhersage der Restzeit stimmt mit dem Render überein.
    let mut measured = show.clone();
    measured.playlist[0].seconds = Some(8.0);
    measured.playlist[1].seconds = Some(6.0);
    assert!((measured.total_seconds_from(0) - 9.0).abs() < 1e-6);
}

#[test]
fn pfl_never_reaches_the_broadcast() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("pfl.wav");
    write_tone(&p, 2.0, 440.0, 0.5);
    let show = show_of(std::slice::from_ref(&p), 0.0);
    let (mut c, mut m) = Controller::new(show, SR);
    let (h, mut pfl) = woa_radio::pfl::channel(SR);
    c.set_pfl(Some(h));
    c.pfl_title(0, false).unwrap();
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    let (mut hl, mut hr) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    let mut heard = 0.0f32;
    for _ in 0..20 {
        block(&mut c, &mut m, &mut l, &mut r);
        assert_no_alloc(|| pfl.process(&mut hl, &mut hr));
        assert!(
            l.iter().chain(r.iter()).all(|v| *v == 0.0),
            "broadcast silent"
        );
        heard = hl.iter().fold(heard, |a, v| a.max(v.abs()));
    }
    assert!(heard > 0.4, "headphones hear the title: {heard}");
    assert!(c.pfl_playing());
    c.pfl_stop();
    assert_no_alloc(|| pfl.process(&mut hl, &mut hr));
    assert!(!c.pfl_playing());
    assert!(c.pfl_cart(0).is_err());
}

#[test]
fn pfl_toggle_stops_same_source_and_switches_to_another() {
    use woa_radio::control::PflSource;
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    let b = tmp.path().join("b.wav");
    write_tone(&a, 2.0, 440.0, 0.5);
    write_tone(&b, 2.0, 660.0, 0.5);
    let (mut c, _m) = Controller::new(show_of(&[a, b], 0.0), SR);
    let (h, mut pfl) = woa_radio::pfl::channel(SR);
    c.set_pfl(Some(h));
    let (mut hl, mut hr) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);

    c.pfl_toggle(PflSource::Title(0)).unwrap();
    pfl.process(&mut hl, &mut hr);
    assert!(c.pfl_previewing(PflSource::Title(0)));
    assert_eq!(c.pfl_current(), Some(PflSource::Title(0)));

    // Andere Quelle: wechselt dorthin.
    c.pfl_toggle(PflSource::Title(1)).unwrap();
    pfl.process(&mut hl, &mut hr);
    assert!(c.pfl_previewing(PflSource::Title(1)));
    assert!(!c.pfl_previewing(PflSource::Title(0)));

    // Zweiter Klick auf dieselbe Quelle: stoppt.
    c.pfl_toggle(PflSource::Title(1)).unwrap();
    pfl.process(&mut hl, &mut hr);
    assert!(!c.pfl_playing());
    assert_eq!(c.pfl_current(), None);
}

#[test]
fn cue_edits_undo_and_redo() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("u.wav");
    write_tone(&p, 4.0, 440.0, 0.2);
    let (mut c, _m) = Controller::new(show_of(std::slice::from_ref(&p), 0.0), SR);
    let cues = woa_radio::Cues {
        hook: Some(2.0),
        ..Default::default()
    };
    c.set_cues(0, cues).unwrap();
    let bad = woa_radio::Cues {
        cue_in: Some(9.0),
        cue_out: Some(1.0),
        ..Default::default()
    };
    assert!(c.set_cues(0, bad).is_err());
    assert!(c.undo_cues());
    assert!(c.show().playlist[0].cues.is_empty());
    assert!(c.redo_cues());
    assert_eq!(c.show().playlist[0].cues, cues);
}

/// Zahl der Frames, in denen am linken Ausgang etwas liegt, bis das Cart durch ist.
fn cart_frames(c: &mut Controller, m: &mut Mixer, slot: usize, seconds: f64) -> usize {
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    c.trigger_cart(slot);
    let (mut sounding, mut first) = (0usize, None);
    for b in 0..((seconds * f64::from(SR)) as usize / BLOCK) {
        block(c, m, &mut l, &mut r);
        for (i, v) in l.iter().enumerate() {
            if v.abs() > 0.01 {
                sounding += 1;
                first.get_or_insert(b * BLOCK + i);
            }
        }
    }
    let _ = first;
    sounding
}

#[test]
fn cart_plays_only_between_its_cue_points() {
    use woa_radio::Cues;
    let tmp = tempfile::tempdir().unwrap();
    let jingle = tmp.path().join("jingle.wav");
    write_tone(&jingle, 2.0, 0.0, 0.3);
    let show = RadioShow {
        bus_processing: false,
        mic_processing: false,
        ..RadioShow::default()
    };
    let (mut c, mut m) = Controller::new(show, SR);
    c.assign_cart(2, Some(jingle)).unwrap();
    let whole = cart_frames(&mut c, &mut m, 2, 2.5);
    assert!((whole as f64 / f64::from(SR) - 2.0).abs() < 0.02, "{whole}");
    c.set_cart_cues(
        2,
        Cues {
            cue_in: Some(0.5),
            cue_out: Some(1.25),
            ..Cues::default()
        },
    )
    .unwrap();
    let cut = cart_frames(&mut c, &mut m, 2, 2.5);
    assert!((cut as f64 / f64::from(SR) - 0.75).abs() < 0.02, "{cut}");
    assert_eq!(c.status().carts[0].load(Ordering::Acquire) & (1 << 2), 0);
    // Ein Ende hinter der Datei oder vor dem Anfang wird abgelehnt.
    let past = Cues {
        cue_out: Some(5.0),
        ..Cues::default()
    };
    assert!(c.set_cart_cues(2, past).is_err());
}

#[test]
fn playlists_switch_and_delete_never_stop_the_running_title() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    let b = tmp.path().join("b.wav");
    write_tone(&a, 1.0, 0.0, 0.3);
    write_tone(&b, 2.0, 0.0, 0.3);
    let (mut c, mut m) = Controller::new(show_of(std::slice::from_ref(&a), 0.0), SR);
    let other = c.new_playlist("Abend");
    assert!(c.playlist_add(other, std::slice::from_ref(&b)));
    c.start();
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    for _ in 0..10 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    let playing = c.status().current.load(Ordering::Acquire);
    assert_ne!(playing, NONE);
    // Die laufende Playlist lässt sich auf Sendung nicht löschen.
    assert!(c.delete_playlist(0).is_err());
    assert_eq!(c.show().playlists.len(), 2);
    // Wechsel: der laufende Titel spielt weiter, danach kommt die neue Playlist.
    assert!(c.select_playlist(other));
    block(&mut c, &mut m, &mut l, &mut r);
    assert_eq!(c.status().current.load(Ordering::Acquire), playing);
    assert!(c.on_air());
    // Die alte (nicht mehr aktive) darf jetzt weg, ohne Abbruch, und kommt per Undo zurück.
    let d = c.delete_playlist(0).unwrap();
    assert_eq!(c.status().current.load(Ordering::Acquire), playing);
    assert_eq!(c.show().active_name(), "Abend");
    c.restore_playlist(d);
    assert_eq!(c.show().playlist_names(), vec!["Playlist 1", "Abend"]);
    assert_eq!(c.show().active_name(), "Abend");
    for _ in 0..(SR as usize * 3 / 2 / BLOCK) {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert_eq!(c.current_index(), Some(0), "b aus „Abend“ läuft nach a");
    assert_eq!(c.show().playlist[0].path, b);
}

/// #149: Ein Cart senkt die Musik ab wie das Mikro, nach dem Cart geht sie zügig zurück;
/// abschaltbar über `cart_duck`.
#[test]
fn cart_ducks_music_and_releases_in_the_set_time() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("musik.wav");
    let silent = tmp.path().join("stumm.wav");
    write_tone(&a, 4.0, 0.0, 0.2);
    // A barely audible cart (-48 dBFS, #324 ducks only while a cart is audible): the output is
    // almost the music alone, so its gain is measurable.
    write_tone(&silent, 0.5, 0.0, 0.004);
    for on in [true, false] {
        let mut show = show_of(std::slice::from_ref(&a), 3.0);
        show.duck_db = -12.0;
        show.cart_duck = on;
        let (mut c, mut m) = Controller::new(show, SR);
        c.assign_cart(0, Some(silent.clone())).unwrap();
        c.start();
        let mut l = vec![0.0f32; BLOCK];
        let mut r = vec![0.0f32; BLOCK];
        for _ in 0..20 {
            block(&mut c, &mut m, &mut l, &mut r);
        }
        let music = l[BLOCK - 1];
        assert!(music > 0.0);
        c.trigger_cart(0);
        // 0.4 s into the cart.
        for _ in 0..75 {
            block(&mut c, &mut m, &mut l, &mut r);
        }
        let during = l[BLOCK - 1] / music;
        if on {
            assert!((during - 0.251).abs() < 0.03, "ducked to {during}");
        } else {
            assert!((during - 1.0).abs() < 0.03, "not ducked: {during}");
        }
        // Cart ends at 0.5 s; the music fades back in linearly in 1 s (05.11.2026).
        for _ in 0..210 {
            block(&mut c, &mut m, &mut l, &mut r);
        }
        assert_eq!(c.status().carts[0].load(Ordering::Acquire), 0);
        let after = l[BLOCK - 1] / music;
        assert!((after - 1.0).abs() < 0.02, "back to {after}");
    }
}

/// #96: Regler mit Stumm-Knopf für die Ausgänge „Wiedergabe Notebook“ (Abhören) und
/// „Stream senden“: je ein eigener, geglätteter Gain, ohne Allokation im Process-Aufruf.
#[test]
fn output_faders_scale_monitor_and_stream_separately() {
    use woa_radio::show::{OutLevel, Output};
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("musik.wav");
    write_tone(&a, 3.0, 0.0, 0.4);
    let (mut c, mut m) = Controller::new(show_of(&[a], 0.0), SR);
    let (producer, mut consumer) = rtrb::RingBuffer::new(BLOCK * 2 * 4);
    c.set_stream_output(Some(producer));
    c.start();
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    let mut last_stream = 0.0f32;
    let mut run = |c: &mut Controller, m: &mut Mixer, l: &mut [f32], r: &mut [f32], n: usize| {
        let mut prev = l[BLOCK - 1];
        let mut max_step = 0.0f32;
        for _ in 0..n {
            block(c, m, l, r);
            for &x in l.iter() {
                max_step = max_step.max((x - prev).abs());
                prev = x;
            }
            while let Ok(v) = consumer.pop() {
                last_stream = v;
            }
        }
        (max_step, last_stream)
    };
    let (_, s) = run(&mut c, &mut m, &mut l, &mut r, 20);
    let full = l[BLOCK - 1];
    assert!(full > 0.1, "{full}");
    assert!((s - full).abs() < 1e-4, "Stream wie Abhören: {s} {full}");

    // Abhören auf −6 dB: gleitet hin, der Stream bleibt voll.
    c.set_output(
        Output::Monitor,
        OutLevel {
            db: -6.0206,
            mute: false,
        },
    );
    let (step, s) = run(&mut c, &mut m, &mut l, &mut r, 40);
    assert!((l[BLOCK - 1] - full / 2.0).abs() < 2e-3, "{}", l[BLOCK - 1]);
    assert!(step < 0.002, "Sprung {step}");
    assert!((s - full).abs() < 1e-4, "Stream unverändert: {s}");

    // Stream stumm: der Stream wird still, das Abhören bleibt.
    c.set_output(
        Output::Stream,
        OutLevel {
            db: 0.0,
            mute: true,
        },
    );
    let (_, s) = run(&mut c, &mut m, &mut l, &mut r, 40);
    assert!(s.abs() < 1e-4, "Stream stumm: {s}");
    assert!((l[BLOCK - 1] - full / 2.0).abs() < 2e-3, "{}", l[BLOCK - 1]);
    assert!(c.show().out_stream.mute);
    assert_eq!(c.show().out_monitor.db, -6.0206);

    // Abhören stumm: still, ohne Sprung.
    c.set_output(
        Output::Monitor,
        OutLevel {
            db: -6.0206,
            mute: true,
        },
    );
    let (step, _) = run(&mut c, &mut m, &mut l, &mut r, 40);
    assert!(l[BLOCK - 1].abs() < 1e-4, "{}", l[BLOCK - 1]);
    assert!(step < 0.002, "Sprung {step}");
}

/// #96: Alte radio.json ohne Ausgangsregler laden mit 100 %, nicht stumm; neue Werte bleiben
/// beim Speichern erhalten.
#[test]
fn output_levels_default_to_full_and_round_trip() {
    use woa_radio::show::OutLevel;
    let old = RadioShow::from_json(r#"{"version":1}"#).unwrap();
    assert_eq!(
        old.out_monitor,
        OutLevel {
            db: 0.0,
            mute: false
        }
    );
    assert_eq!(
        old.out_stream,
        OutLevel {
            db: 0.0,
            mute: false
        }
    );
    let show = RadioShow {
        out_monitor: OutLevel {
            db: -12.0,
            mute: false,
        },
        out_stream: OutLevel {
            db: 0.0,
            mute: true,
        },
        ..RadioShow::default()
    };
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("radio.json");
    show.save(&p).unwrap();
    let back = RadioShow::load(&p).unwrap();
    assert_eq!(back.out_monitor, show.out_monitor);
    assert_eq!(back.out_stream, show.out_stream);
}

/// #292: Satz wechseln lässt einen laufenden Cart weiterlaufen; der neue Satz ist leer,
/// der alte kommt beim Zurückwechseln samt Dauer wieder.
#[test]
fn running_cart_survives_cart_set_switch() {
    let tmp = tempfile::tempdir().unwrap();
    let jingle = tmp.path().join("jingle.wav");
    write_tone(&jingle, 1.0, 0.0, 0.1);
    let (mut c, mut m) = Controller::new(RadioShow::default(), SR);
    c.assign_cart(0, Some(jingle)).unwrap();
    assert!((c.cart_seconds(0).unwrap() - 1.0).abs() < 0.01);
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    c.trigger_cart(0);
    block(&mut c, &mut m, &mut l, &mut r);
    assert_ne!(c.status().carts[0].load(Ordering::Acquire) & 1, 0);

    c.select_cart_set(1).unwrap();
    assert!(c.show().carts[0].is_none());
    assert!(c.cart_seconds(0).is_none());
    for _ in 0..10 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert_ne!(
        c.status().carts[0].load(Ordering::Acquire) & 1,
        0,
        "läuft weiter"
    );
    assert!(l[BLOCK - 1] != 0.0);

    c.select_cart_set(0).unwrap();
    assert!(c.show().carts[0].is_some());
    assert!(c.cart_seconds(0).is_some());
    assert!(c.select_cart_set(9).is_err());
}

/// Moderator 22.12.2026: Ein Cart aus Satz 2 lief, und nach dem Satzwechsel leuchtete derselbe
/// Platz im neuen Satz; ein Druck darauf hielt den Cart aus Satz 2 an. Jetzt gehört jeder Cart
/// zu seinem Satz, und das Protokoll nennt die Datei, die wirklich läuft.
#[test]
fn a_running_cart_belongs_to_its_set() {
    let tmp = tempfile::tempdir().unwrap();
    let (one, two) = (tmp.path().join("eins.wav"), tmp.path().join("zwei.wav"));
    write_tone(&one, 2.0, 0.0, 0.1);
    write_tone(&two, 2.0, 0.0, 0.1);
    let (mut c, mut m) = Controller::new(RadioShow::default(), SR);
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    c.assign_cart(5, Some(one)).unwrap();
    c.select_cart_set(1).unwrap();
    c.assign_cart(5, Some(two)).unwrap();
    c.trigger_cart(5);
    block(&mut c, &mut m, &mut l, &mut r);
    assert!(c.cart_playing(5));

    // Satz 1: Platz 6 steht, obwohl der aus Satz 2 läuft.
    c.select_cart_set(0).unwrap();
    assert!(!c.cart_playing(5));
    assert_eq!(c.cart_remaining(5), 0.0);
    assert_eq!(c.carts_playing(1), 1 << 5);
    let names = |c: &Controller| -> Vec<(usize, String)> {
        c.carts_on_air()
            .into_iter()
            .map(|a| (a.set, a.title))
            .collect()
    };
    assert_eq!(names(&c), [(1, "zwei".to_string())]);

    // Der Druck startet den Cart aus Satz 1, der andere läuft weiter.
    c.trigger_cart(5);
    block(&mut c, &mut m, &mut l, &mut r);
    assert!(c.cart_playing(5));
    assert_eq!(
        names(&c),
        [(0, "eins".to_string()), (1, "zwei".to_string())]
    );

    // Ausblenden und Stopp treffen nur den gezeigten Satz.
    c.fade_cart(5);
    c.fade_cart(5);
    block(&mut c, &mut m, &mut l, &mut r);
    assert!(!c.cart_playing(5));
    c.select_cart_set(1).unwrap();
    assert!(c.cart_playing(5));
    c.trigger_cart(5);
    block(&mut c, &mut m, &mut l, &mut r);
    assert!(c.carts_on_air().is_empty());
    assert!(!c.anything_running());
}

/// Fade alles nimmt auch Carts aus nicht gezeigten Sätzen mit.
#[test]
fn fade_all_reaches_carts_of_other_sets() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    write_tone(&a, 5.0, 0.0, 0.1);
    let show = RadioShow {
        fade_seconds: 0.1,
        ..RadioShow::default()
    };
    let (mut c, mut m) = Controller::new(show, SR);
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    c.select_cart_set(4).unwrap();
    c.assign_cart(15, Some(a)).unwrap();
    c.trigger_cart(15);
    block(&mut c, &mut m, &mut l, &mut r);
    c.select_cart_set(0).unwrap();
    assert!(c.anything_running(), "Cart aus Satz 5 läuft");
    c.fade_all();
    for _ in 0..(SR as usize * 2 / BLOCK) {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    assert!(!c.anything_running());
}

/// Moderator 05.11.2026: offenes, aber stilles Mikro hält die Musik nur 0,5 s unten; danach
/// blendet sie in 1 s wieder ein. Decks werden mit abgesenkt.
#[test]
fn ducking_returns_after_half_a_second_of_silence_and_reaches_decks() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("deck.wav");
    write_tone(&a, 5.0, 0.0, 0.2);
    let mut show = show_of(&[], 0.0);
    show.duck_db = -12.0;
    let (mut c, mut m) = Controller::new(show, SR);
    c.deck_load(0, a, woa_radio::Cues::default()).unwrap();
    c.deck_play(0);
    let (mut mic_tx, mic_rx) = rtrb::RingBuffer::new(SR as usize);
    c.set_mic_input(Some(mic_rx));
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    for _ in 0..20 {
        block(&mut c, &mut m, &mut l, &mut r);
    }
    let full = l[BLOCK - 1];
    assert!(full > 0.1);
    c.set_mic_open(true);
    let mut run = |secs: f64, voice: f32| {
        let mut last = 0.0;
        for _ in 0..((secs * f64::from(SR)) as usize / BLOCK) {
            for k in 0..BLOCK {
                let v = if k % 2 == 0 { voice } else { -voice };
                let _ = mic_tx.push(v);
                let _ = mic_tx.push(v);
            }
            block(&mut c, &mut m, &mut l, &mut r);
            last = (l[BLOCK - 1] + l[BLOCK - 2]) / 2.0;
        }
        last
    };
    let ducked = run(0.5, 0.02);
    assert!(
        (20.0 * (ducked / full).log10() + 12.0).abs() < 0.5,
        "Deck abgesenkt"
    );
    let held = run(0.4, 0.0);
    assert!(
        (held / ducked - 1.0).abs() < 0.02,
        "0,4 s Stille: bleibt unten"
    );
    let mid = run(0.6, 0.0);
    assert!(
        mid > ducked * 1.2 && mid < full * 0.9,
        "kommt zurück: {mid}"
    );
    let back = run(1.0, 0.0);
    assert!(
        (back / full - 1.0).abs() < 0.01,
        "nach 1 s Einblenden wieder voll"
    );
}

/// #537: Die eigene Stimme kommt ab Werk nicht auf den Abhörausgang (Kopfhörer), sonst hört
/// der Moderator sich um die Pufferlänge verzögert doppelt. Nur `set_mic_monitor(true)` legt
/// sie dazu.
#[test]
fn own_voice_is_not_in_the_headphones_unless_asked() {
    let (mut c, mut m) = Controller::new(show_of(&[], 3.0), SR);
    let (mut mic_tx, mic_rx) = rtrb::RingBuffer::new(SR as usize);
    c.set_mic_input(Some(mic_rx));
    c.set_mic_open(true);
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    let mut speak = |c: &mut Controller, m: &mut Mixer, l: &mut [f32], r: &mut [f32]| {
        let mut peak = 0.0f32;
        for _ in 0..20 {
            for _ in 0..BLOCK {
                let _ = mic_tx.push(0.3);
                let _ = mic_tx.push(0.3);
            }
            block(c, m, l, r);
            peak = l.iter().chain(r.iter()).fold(peak, |p, v| p.max(v.abs()));
        }
        peak
    };
    let off = speak(&mut c, &mut m, &mut l, &mut r);
    assert!(off < 1e-6, "Stimme im Kopfhörer: {off}");
    c.set_mic_monitor(true);
    let on = speak(&mut c, &mut m, &mut l, &mut r);
    assert!(on > 0.1, "Mithören an, aber still: {on}");
}

/// #556: Die Mikro-Anzeige zeigt das Signal auch bei geschlossenem Mikro; auf Sendung geht
/// es erst mit MIKRO OFFEN.
#[test]
fn mic_meter_shows_signal_while_closed() {
    let (mut c, mut m) = Controller::new(show_of(&[], 3.0), SR);
    let (mut mic_tx, mic_rx) = rtrb::RingBuffer::new(SR as usize);
    c.set_mic_input(Some(mic_rx));
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    let mut out = 0.0f32;
    let mut meter = 0.0f32;
    for _ in 0..20 {
        for _ in 0..BLOCK {
            let _ = mic_tx.push(0.3);
            let _ = mic_tx.push(0.3);
        }
        block(&mut c, &mut m, &mut l, &mut r);
        out = l.iter().chain(r.iter()).fold(out, |p, v| p.max(v.abs()));
        meter = meter.max(c.status().take_mic_peak());
    }
    assert!(
        meter > 0.1,
        "Anzeige bei geschlossenem Mikro still: {meter}"
    );
    assert!(out < 1e-6, "geschlossenes Mikro hörbar: {out}");
}

/// #655: Ein Satzwechsel, dessen Carts nicht im Zwischenspeicher liegen, lädt sie nicht am
/// Stück (Sekunden Stillstand des Control-Threads), sondern nach und nach wie beim Öffnen;
/// ein früher gedrückter Cart lädt sofort.
#[test]
fn cart_set_switch_defers_uncached_carts() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    let b = tmp.path().join("b.wav");
    write_tone(&a, 1.0, 0.0, 0.1);
    write_tone(&b, 2.0, 0.0, 0.1);
    let (mut c, _m) = Controller::new(RadioShow::default(), SR);
    c.assign_cart(0, Some(a)).unwrap();
    c.select_cart_set(1).unwrap();
    c.assign_cart(0, Some(b)).unwrap();
    // Frischer Controller: leerer Zwischenspeicher.
    let (mut c, _m) = Controller::new(c.show().clone(), SR);
    c.select_cart_set(0).unwrap();
    assert!(c.cart_seconds(0).is_none(), "noch nicht geladen");
    c.trigger_cart(0);
    assert!(
        (c.cart_seconds(0).unwrap() - 1.0).abs() < 0.01,
        "Druck lädt sofort"
    );
    c.select_cart_set(1).unwrap();
    assert!(c.cart_seconds(0).is_some(), "Satz 2 war noch im Speicher");
    c.select_cart_set(0).unwrap();
    assert!(c.cart_seconds(0).is_some(), "Satz 1 war noch im Speicher");
    while c.load_next_audio() {}
}

/// #655: Im Betrieb dekodiert ein Hintergrund-Thread die Carts. Der Control-Thread gibt nur
/// den Auftrag heraus, lädt Decks weiter selbst und setzt das Ergebnis ein, wenn der Platz noch
/// darauf wartet. Ein veraltetes Ergebnis (Satz inzwischen gewechselt) landet nur im Speicher.
#[test]
fn carts_are_decoded_off_the_control_thread() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    let b = tmp.path().join("b.wav");
    write_tone(&a, 1.0, 0.0, 0.1);
    write_tone(&b, 2.0, 0.0, 0.1);
    let (mut c, _m) = Controller::new(RadioShow::default(), SR);
    c.assign_cart(0, Some(a.clone())).unwrap();
    c.select_cart_set(1).unwrap();
    c.assign_cart(0, Some(b.clone())).unwrap();
    let (mut c, _m) = Controller::new_deferred(c.show().clone(), SR);
    c.select_cart_set(0).unwrap();
    assert!(c.cart_loading(0));
    assert!(!c.load_next_deck(), "Carts lädt nicht der Control-Thread");
    let (slot, path) = c.take_cart_job().unwrap();
    assert_eq!((slot, &path), (0, &a));
    assert!(
        c.take_cart_job().is_none(),
        "derselbe Auftrag nicht doppelt"
    );
    // Satz gewechselt, bevor das Ergebnis kommt: Platz 0 wartet jetzt auf b.
    c.select_cart_set(1).unwrap();
    let load = |p: &std::path::Path| woa_radio::audio::load_stereo(p, SR).map(|s| (s, None));
    c.cart_decoded(slot, &path, load(&path));
    assert!(
        c.cart_seconds(0).is_none(),
        "a gehört nicht mehr auf Platz 0"
    );
    let (slot, path) = c.take_cart_job().unwrap();
    assert_eq!(path, b);
    c.cart_decoded(slot, &path, load(&path));
    assert!((c.cart_seconds(0).unwrap() - 2.0).abs() < 0.01);
    assert!(!c.cart_loading(0));
    // a liegt schon im Speicher: zurück zu Satz 1 ist sofort da.
    c.select_cart_set(0).unwrap();
    assert!((c.cart_seconds(0).unwrap() - 1.0).abs() < 0.01);
}

/// Review 22.12.2026: Im Betrieb liest ein Hintergrund-Thread das Deck; der Control-Thread
/// legt es erst ein, wenn es fertig ist. Eine kleine Datei spielt beim Drücken sofort.
#[test]
fn decks_load_in_the_background() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    write_tone(&a, 1.0, 0.0, 0.1);
    let (mut c, _m) = Controller::new_deferred(RadioShow::default(), SR);
    c.set_background_loading(true);
    c.deck_load(0, a.clone(), woa_radio::Cues::default())
        .unwrap();
    assert!(c.deck_loading(0), "liegt erst beim Hintergrund-Lader");
    let t0 = std::time::Instant::now();
    while c.deck_loading(0) {
        assert!(t0.elapsed().as_secs() < 20, "Deck nie geladen");
        c.load_next_deck();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(c.show().decks[0].is_some());
    // Kleine Datei, noch nicht im Hintergrund fertig: Druck lädt sofort.
    let b = tmp.path().join("b.wav");
    write_tone(&b, 0.5, 0.0, 0.1);
    c.deck_load(1, b, woa_radio::Cues::default()).unwrap();
    c.deck_play(1);
    assert!(!c.deck_loading(1), "kleine Datei spielt beim Drücken");
    // Unlesbare Datei: Meldung statt endlosem Warten.
    let bad = tmp.path().join("kaputt.wav");
    std::fs::write(&bad, b"kein wav").unwrap();
    c.deck_load(2, bad, woa_radio::Cues::default()).unwrap();
    let t0 = std::time::Instant::now();
    while c.deck_loading(2) {
        assert!(t0.elapsed().as_secs() < 20, "Fehler nie gemeldet");
        c.load_next_deck();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(c.show().decks[2].is_none());
    assert!(c.take_message().is_some());
}

/// Review 22.12.2026: Ändert sich ein Deck von außen (radio.json), während WOA im Hintergrund
/// lädt, darf das alte Deck nicht unter dem neuen Titel weiterspielen.
#[test]
fn deck_changed_outside_does_not_keep_the_old_buffer() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.wav");
    let b = tmp.path().join("b.wav");
    write_tone(&a, 1.0, 0.0, 0.1);
    write_tone(&b, 2.0, 0.0, 0.1);
    let (mut c, _m) = Controller::new(RadioShow::default(), SR);
    c.deck_load(0, a, woa_radio::Cues::default()).unwrap();
    assert!(!c.deck_loading(0));
    c.set_background_loading(true);
    let mut show = c.show().clone();
    show.decks[0] = Some(woa_radio::show::CartEntry::new(b));
    c.replace_show(show);
    assert!(c.deck_loading(0), "neue Datei lädt im Hintergrund");
    c.deck_play(0);
    // Das Deck ist leer, bis b geladen ist: nichts Altes läuft an.
    let t0 = std::time::Instant::now();
    while c.deck_loading(0) {
        assert!(t0.elapsed().as_secs() < 20, "Deck nie geladen");
        c.load_next_deck();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Eine radio.json von 0.42.72 (vor dem Update) behält ihre Werte; was es noch nicht gab, kommt
/// mit der Vorgabe dazu.
#[test]
fn show_from_before_the_update_keeps_its_settings() {
    let old = RadioShow::from_json(
        r#"{"version":1,"duck_db":-9.0,"cart_duck":false,"target_lufs":-14.0,
            "crossfade_seconds":4.5,"duck_hold_seconds":0.8,
            "out_monitor":{"db":2.0,"mute":false},"out_stream":{"db":-1.5,"mute":false}}"#,
    )
    .unwrap();
    assert_eq!((old.duck_db, old.target_lufs), (-9.0, -14.0));
    assert_eq!((old.crossfade_seconds, old.duck_hold_seconds), (4.5, 0.8));
    assert_eq!((old.out_monitor.db, old.out_stream.db), (2.0, -1.5));
    assert!(!old.cart_duck);
    assert!(old.carts_duck_carts);
    assert_eq!(old.levels, woa_radio::show::SourceLevels::default());
}

/// Gespeicherte Regler wirken ab dem ersten Ton, nicht nur in der Anzeige. Neuladen der Sendung
/// von außen verstellt das laufende Pult nicht.
#[test]
fn stored_source_faders_reach_the_mixer() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("musik.wav");
    write_tone(&a, 4.0, 0.0, 0.2);
    let play = |db: f64| {
        let mut show = show_of(std::slice::from_ref(&a), 3.0);
        show.levels.music = db;
        let outside = show_of(std::slice::from_ref(&a), 3.0);
        let (mut c, mut m) = Controller::new(show, SR);
        c.start();
        let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
        for _ in 0..60 {
            block(&mut c, &mut m, &mut l, &mut r);
        }
        c.replace_show(outside);
        for _ in 0..60 {
            block(&mut c, &mut m, &mut l, &mut r);
        }
        l[BLOCK - 1]
    };
    let ratio = play(-6.0206) / play(0.0);
    assert!((ratio - 0.5).abs() < 0.01, "Musik bei -6 dB: {ratio}");
}
