//! Stereodateien bleiben auf der Audiospur stereo (#640). Die Tests gehen durch echte Dateien,
//! denn der Fehler lag beim Dekodieren.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen.

use std::path::Path;

use woa_engine::clip::{load_clip_audio, render_clips};
use woa_model::{Clip, ClipId, Project, Track, TrackId, TrackKind};

const RATE: u32 = 48_000;

fn tone(freq: f64, n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| (0.4 * (std::f64::consts::TAU * freq * i as f64 / f64::from(RATE)).sin()) as f32)
        .collect()
}

/// Stärke der Frequenz `freq` in `x` (Amplitude, einzelne DFT-Stelle).
fn level(x: &[f32], freq: f64) -> f64 {
    let (mut re, mut im) = (0.0, 0.0);
    for (i, s) in x.iter().enumerate() {
        let a = std::f64::consts::TAU * freq * i as f64 / f64::from(RATE);
        re += f64::from(*s) * a.cos();
        im += f64::from(*s) * a.sin();
    }
    2.0 * (re * re + im * im).sqrt() / x.len() as f64
}

fn write_wav(path: &Path, channels: &[&[f32]]) {
    let spec = hound::WavSpec {
        channels: channels.len() as u16,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).expect("create");
    for i in 0..channels[0].len() {
        for c in channels {
            w.write_sample(c[i]).expect("write");
        }
    }
    w.finalize().expect("finalize");
}

/// Eine Spur mit je einem Clip pro Datei, hintereinander (je 2 Beats = 1 s bei 120 bpm).
fn project(files: &[&str]) -> Project {
    let mut p = Project::new("stereo");
    let mut t = Track::new(TrackId(1), "t", TrackKind::Audio);
    for (i, f) in files.iter().enumerate() {
        t.clips.push(Clip::new(
            ClipId(2 + i as u64),
            "c",
            2.0 * i as f64,
            2.0,
            Some((*f).into()),
        ));
    }
    p.tracks.push(t);
    p
}

fn render(p: &Project, dir: &Path, seconds: f64) -> (Vec<f32>, Vec<f32>) {
    render_clips(p, RATE, seconds, &mut |rel| {
        load_clip_audio(&dir.join(rel), RATE).ok()
    })
    .expect("render")
}

#[test]
fn each_channel_of_a_stereo_file_stays_on_its_side() {
    let dir = tempfile::tempdir().expect("tmp");
    let n = RATE as usize;
    write_wav(
        &dir.path().join("s.wav"),
        &[&tone(440.0, n), &tone(1000.0, n)],
    );
    let (l, r) = render(&project(&["s.wav"]), dir.path(), 1.0);
    let centre = 0.4 * std::f64::consts::FRAC_1_SQRT_2;
    assert!(
        (level(&l, 440.0) - centre).abs() < 0.01,
        "{}",
        level(&l, 440.0)
    );
    assert!((level(&r, 1000.0) - centre).abs() < 0.01);
    assert!(level(&l, 1000.0) < 0.001, "right tone on the left");
    assert!(level(&r, 440.0) < 0.001, "left tone on the right");
}

#[test]
fn pan_balances_a_stereo_track() {
    let dir = tempfile::tempdir().expect("tmp");
    let n = RATE as usize;
    write_wav(
        &dir.path().join("s.wav"),
        &[&tone(440.0, n), &tone(1000.0, n)],
    );
    let mut p = project(&["s.wav"]);
    p.tracks[0].pan = -1.0;
    let (l, r) = render(&p, dir.path(), 1.0);
    assert!(level(&l, 440.0) > 0.39);
    assert!(level(&l, 1000.0) < 0.001, "no fold-down when panned");
    assert!(r.iter().all(|s| s.abs() < 1e-6));
}

#[test]
fn mono_clip_on_a_stereo_track_sounds_as_on_a_mono_track() {
    let dir = tempfile::tempdir().expect("tmp");
    let n = RATE as usize;
    write_wav(
        &dir.path().join("s.wav"),
        &[&tone(440.0, n), &tone(1000.0, n)],
    );
    write_wav(&dir.path().join("m.wav"), &[&tone(300.0, n)]);
    let mono = render(&project(&["m.wav"]), dir.path(), 1.0);
    let mixed = render(&project(&["m.wav", "s.wav"]), dir.path(), 2.0);
    assert_eq!(mixed.0[..n], mono.0[..]);
    assert_eq!(mixed.1[..n], mono.1[..]);
}

/// Dehnen schneidet beide Kanäle an denselben Stellen: Die Summe der Kanäle ist die Dehnung
/// der Summe.
#[test]
fn stretching_keeps_both_channels_in_step() {
    let n = RATE as usize;
    let (l, r) = (tone(440.0, n), tone(1000.0, n));
    let (a, b) = woa_dsp::stretch::stretch_and_pitch_stereo(&l, &r, 1.25, 0.0);
    let mid: Vec<f32> = l.iter().zip(&r).map(|(x, y)| 0.5 * (x + y)).collect();
    let want = woa_dsp::stretch::stretch_and_pitch(&mid, 1.25, 0.0);
    assert_eq!(a.len(), want.len());
    for i in 0..want.len() {
        assert!((0.5 * (a[i] + b[i]) - want[i]).abs() < 1e-5, "sample {i}");
    }
}

/// Ein Sidechain-Kompressor regelt auch auf einer Stereospur, beide Kanäle gleich.
#[test]
fn sidechain_ducks_both_channels_of_a_stereo_track() {
    use woa_model::{EffectKind, Insert, InsertId};
    let dir = tempfile::tempdir().expect("tmp");
    let n = RATE as usize;
    write_wav(
        &dir.path().join("s.wav"),
        &[&tone(440.0, n), &tone(1000.0, n)],
    );
    write_wav(&dir.path().join("v.wav"), &[&tone(300.0, n)]);
    let mut p = project(&["s.wav"]);
    let mut voice = Track::new(TrackId(9), "voice", TrackKind::Audio);
    voice
        .clips
        .push(Clip::new(ClipId(20), "v", 0.0, 2.0, Some("v.wav".into())));
    p.tracks.push(voice);
    let (dry_l, dry_r) = render(&p, dir.path(), 1.0);
    let mut ins = Insert::new(InsertId(30), EffectKind::Compressor);
    ins.sidechain = Some(TrackId(9));
    p.tracks[0].inserts.push(ins);
    let (l, r) = render(&p, dir.path(), 1.0);
    let left = level(&l, 440.0) / level(&dry_l, 440.0);
    let right = level(&r, 1000.0) / level(&dry_r, 1000.0);
    assert!(left < 0.9, "ducked: {left}");
    assert!((left - right).abs() < 0.02, "same gain: {left} {right}");
}
