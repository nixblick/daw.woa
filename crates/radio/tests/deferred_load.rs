//! #642: Beim Öffnen des Sendemixers darf der Aufrufer (Oberflächen-Thread) keine Carts und
//! Decks dekodieren; das holt der Control-Thread nach. Ohne Audiogerät.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::path::Path;
use std::time::{Duration, Instant};

use woa_radio::{CartEntry, Controller, RadioShow, station::Station};

const SR: u32 = 48_000;

fn write(path: &Path) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for _ in 0..SR {
        w.write_sample(0.1f32).unwrap();
    }
    w.finalize().unwrap();
}

/// Sendung mit Cart 1 und Deck A auf derselben Datei.
fn show(dir: &Path) -> RadioShow {
    let file = dir.join("jingle.wav");
    write(&file);
    let mut s = RadioShow::default();
    s.carts[0] = Some(CartEntry::new(file.clone()));
    s.decks[0] = Some(CartEntry::new(file));
    s.sanitize();
    s
}

#[test]
fn opening_decodes_nothing_and_the_control_thread_catches_up() {
    let tmp = tempfile::tempdir().unwrap();
    let (c, mut m) = Controller::new_deferred(show(tmp.path()), SR);
    assert_eq!(c.cart_seconds(0), None, "Cart schon beim Öffnen dekodiert");
    // Die Sendung ist sofort vollständig: Speichern während des Nachladens verliert nichts.
    assert!(c.show().carts[0].is_some() && c.show().decks[0].is_some());

    let station = Station::spawn(c).unwrap();
    assert!(station.show().carts[0].is_some() && station.show().decks[0].is_some());
    let end = Instant::now() + Duration::from_secs(20);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    loop {
        // Ohne Audiogerät muss der Test den Mixer antreiben, sonst bleibt das Deck „leer“.
        m.process(&mut l, &mut r);
        let v = station.view();
        let cart = v.cart_seconds.first().copied().flatten();
        let deck = v.decks.first().and_then(|d| d.title.as_ref());
        if cart.is_some() && deck.is_some() {
            break;
        }
        assert!(Instant::now() < end, "nicht nachgeladen");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_cart_pressed_before_its_turn_is_loaded_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, _m) = Controller::new_deferred(show(tmp.path()), SR);
    assert_eq!(c.cart_seconds(0), None);
    c.trigger_cart(0);
    assert!(c.cart_seconds(0).is_some(), "Tastendruck ging ins Leere");
}

#[test]
fn a_deck_started_before_its_turn_takes_over() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, _m) = Controller::new_deferred(show(tmp.path()), SR);
    c.deck_take_over(0, false).unwrap();
}
