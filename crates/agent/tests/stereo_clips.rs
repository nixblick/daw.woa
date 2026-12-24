//! Stereodateien bleiben im Render stereo (#640).

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen.

use woa_model::{Clip, ClipId, Project, Track, TrackId, TrackKind};

const RATE: u32 = 48_000;

/// Stärke der Frequenz `freq` in `x` (einzelne DFT-Stelle).
fn level(x: &[f32], freq: f64) -> f64 {
    let (mut re, mut im) = (0.0, 0.0);
    for (i, s) in x.iter().enumerate() {
        let a = std::f64::consts::TAU * freq * i as f64 / f64::from(RATE);
        re += f64::from(*s) * a.cos();
        im += f64::from(*s) * a.sin();
    }
    2.0 * (re * re + im * im).sqrt() / x.len() as f64
}

#[test]
fn each_channel_of_a_stereo_file_stays_on_its_side() {
    let dir = tempfile::tempdir().expect("tmp");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(dir.path().join("s.wav"), spec).expect("create");
    for i in 0..RATE {
        for freq in [440.0, 1000.0] {
            let a = std::f64::consts::TAU * freq * f64::from(i) / f64::from(RATE);
            w.write_sample((0.4 * a.sin()) as f32).expect("write");
        }
    }
    w.finalize().expect("finalize");
    let mut p = Project::new("stereo");
    let mut t = Track::new(TrackId(1), "t", TrackKind::Audio);
    t.clips
        .push(Clip::new(ClipId(2), "c", 0.0, 2.0, Some("s.wav".into())));
    p.tracks.push(t);
    let mix = woa_agent::audio::render(&p, dir.path()).expect("render");
    assert!(level(&mix.left, 440.0) > 0.2, "left tone on the left");
    assert!(level(&mix.right, 1000.0) > 0.2, "right tone on the right");
    assert!(level(&mix.left, 1000.0) < 0.001, "right tone on the left");
    assert!(level(&mix.right, 440.0) < 0.001, "left tone on the right");
}
