//! #324: Ein Cart duckt die Musik nur, solange er hörbar ist. Stille am Ende einer Cart-Datei
//! (typisch hinter Jingles) hielt die Musik bisher bis zum Dateiende unten. Ohne Audiogerät.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::path::Path;

use assert_no_alloc::{AllocDisabler, assert_no_alloc};

use woa_radio::{Controller, Mixer, PlaylistEntry, RadioShow};

#[global_allocator]
static ALLOC: AllocDisabler = AllocDisabler;

const SR: u32 = 48_000;
const BLOCK: usize = 256;

/// Schreibt `loud` Sekunden Gleichspannung `amp`, danach `quiet` Sekunden Stille.
fn write(path: &Path, loud: f64, quiet: f64, amp: f32) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for _ in 0..(loud * f64::from(SR)) as usize * 2 {
        w.write_sample(amp).unwrap();
    }
    for _ in 0..(quiet * f64::from(SR)) as usize * 2 {
        w.write_sample(0.0f32).unwrap();
    }
    w.finalize().unwrap();
}

fn level_after(c: &mut Controller, m: &mut Mixer, seconds: f64) -> f32 {
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    let n = ((seconds * f64::from(SR)) as usize / BLOCK).max(1);
    for _ in 0..n {
        c.pump();
        assert_no_alloc(|| m.process(&mut l, &mut r));
    }
    l.iter().fold(0.0f32, |p, v| p.max(v.abs()))
}

#[test]
fn silent_cart_tail_does_not_hold_the_music_down() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("musik.wav");
    let jingle = tmp.path().join("jingle.wav");
    write(&music, 20.0, 0.0, 0.25);
    write(&jingle, 1.0, 4.0, 0.1);
    let show = RadioShow {
        crossfade_seconds: 0.0,
        bus_processing: false,
        mic_processing: false,
        playlist: vec![PlaylistEntry::new(&music)],
        ..RadioShow::default()
    };
    let (mut c, mut m) = Controller::new(show, SR);
    c.measure_missing();
    c.assign_cart(0, Some(jingle)).unwrap();
    c.start();
    let free = level_after(&mut c, &mut m, 1.0);
    assert!(free > 0.2, "Musik läuft: {free}");
    c.trigger_cart(0);
    let ducked = level_after(&mut c, &mut m, 0.8);
    assert!(ducked < free * 0.7, "Cart duckt: {ducked} gegen {free}");
    // 1,5 s nach dem Ende des Hörbaren: Musik wieder oben, obwohl der Cart noch 2,7 s Stille hat.
    let after = level_after(&mut c, &mut m, 1.7);
    assert!(
        (after - free).abs() < 0.02,
        "Musik nach dem Jingle wieder oben: {after} gegen {free}"
    );
}

/// Zwei Carts ohne Playlist: Bett (0,25) auf Platz 1, leiser Jingle (0,004) auf Platz 2, damit der
/// Ausgang fast nur das Bett zeigt.
fn bed_and_jingle(dir: &Path) -> (Controller, Mixer) {
    let (bed, jingle) = (dir.join("bett.wav"), dir.join("jingle.wav"));
    write(&bed, 20.0, 0.0, 0.25);
    write(&jingle, 1.0, 4.0, 0.004);
    let show = RadioShow {
        duck_db: -12.0,
        bus_processing: false,
        mic_processing: false,
        ..RadioShow::default()
    };
    let (mut c, m) = Controller::new(show, SR);
    c.assign_cart(0, Some(bed)).unwrap();
    c.assign_cart(1, Some(jingle)).unwrap();
    (c, m)
}

/// Moderator 23.12.2026: Ein Jingle über laufender Hintergrundmusik senkt sie ab, danach kommt
/// sie zurück, auch wenn die Jingle-Datei noch Stille hat.
#[test]
fn newer_cart_ducks_the_running_cart_and_lets_it_return() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, mut m) = bed_and_jingle(tmp.path());
    c.trigger_cart(0);
    let free = level_after(&mut c, &mut m, 0.5);
    assert!((free - 0.25).abs() < 0.01, "Bett allein voll: {free}");
    c.trigger_cart(1);
    let ducked = level_after(&mut c, &mut m, 0.8);
    assert!(
        (ducked - 0.25 * 0.251 - 0.004).abs() < 0.01,
        "Bett abgesenkt: {ducked}"
    );
    let after = level_after(&mut c, &mut m, 1.7);
    assert!((after - free).abs() < 0.01, "Bett zurück: {after}");
}

/// Der zuletzt gestartete Cart bleibt voll, auch wenn er auf dem früheren Platz liegt.
#[test]
fn the_newest_cart_stays_loud() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, mut m) = bed_and_jingle(tmp.path());
    c.trigger_cart(1);
    level_after(&mut c, &mut m, 0.2);
    c.trigger_cart(0);
    let bed = level_after(&mut c, &mut m, 0.5);
    assert!(bed > 0.24, "Bett als letztes gestartet: {bed}");
}

#[test]
fn carts_do_not_duck_each_other_when_switched_off() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, mut m) = bed_and_jingle(tmp.path());
    c.set_carts_duck_carts(false);
    c.trigger_cart(0);
    level_after(&mut c, &mut m, 0.5);
    c.trigger_cart(1);
    let both = level_after(&mut c, &mut m, 0.8);
    assert!((both - 0.254).abs() < 0.01, "beide voll: {both}");
}

/// Stimme und Jingle zugleich: Das Bett sinkt einmal um die Ducking-Tiefe, nicht zweimal.
#[test]
fn voice_and_jingle_do_not_duck_the_bed_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, mut m) = bed_and_jingle(tmp.path());
    c.trigger_cart(0);
    level_after(&mut c, &mut m, 0.5);
    c.set_phone_on(true);
    level_after(&mut c, &mut m, 0.5);
    c.trigger_cart(1);
    let bed = level_after(&mut c, &mut m, 0.8);
    assert!((bed - 0.0628).abs() < 0.01, "einmal abgesenkt: {bed}");
}
