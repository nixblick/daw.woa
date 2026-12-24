//! Der echte Sendeprozess wird mitten in der Sendung abgeschossen: Die Wache startet ihn neu,
//! der Feeder hängt sich wieder an, und „Sendung beenden“ lässt keinen Prozess zurück.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use woa_stream::StreamConfig;
use woa_stream::link::{Feeder, LinkInfo, is_alive, link_path};
use woa_stream::watch::{OwnStreamd, StreamdWatch};

fn spawn(dir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_woa-streamd"))
        .arg("--config")
        .arg(dir.join("config.json"))
        .arg("--data-dir")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Taktet die Wache wie die Oberfläche, bis der Feeder verbunden ist; zählt die Neustarts.
fn until_linked(dir: &Path, own: &mut OwnStreamd, w: &mut StreamdWatch, f: &Feeder) -> u32 {
    let t0 = Instant::now();
    let mut starts = 0;
    while !f.is_connected() {
        assert!(t0.elapsed().as_secs() < 90, "nie verbunden");
        if w.step(false, own.state(false, false), Instant::now()) {
            own.set(spawn(dir));
            starts += 1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    w.step(true, own.state(false, false), Instant::now());
    starts
}

#[test]
fn killed_on_air_it_comes_back_once_and_ends_with_the_show() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pass = dir.join("source.pass");
    std::fs::write(&pass, "test-kw\n").unwrap();
    // Kein Server unter dieser Adresse: Der Prozess lebt trotzdem und versucht es weiter.
    let stream = StreamConfig {
        host: "127.0.0.1".into(),
        port: 9,
        password_file: pass,
        ..StreamConfig::default()
    };
    let config = serde_json::json!({ "stream": stream });
    std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
    let link = link_path(dir);

    let (mut own, mut watch) = (OwnStreamd::default(), StreamdWatch::default());
    own.set(spawn(dir));
    // Der Mixer liefert ständig Ton, daran bemerkt der Feeder den Abriss.
    let (mut tx, rx) = rtrb::RingBuffer::new(44_100);
    let on = Arc::new(AtomicBool::new(true));
    let mixer = {
        let on = Arc::clone(&on);
        std::thread::spawn(move || {
            while on.load(Ordering::Relaxed) {
                for _ in 0..1764 {
                    let _ = tx.push(0.1);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let feeder = Feeder::spawn(rx, 44_100, link.clone()).unwrap();
    assert_eq!(until_linked(dir, &mut own, &mut watch, &feeder), 0);

    let old = LinkInfo::read(&link).unwrap().pid;
    kill(old);
    let t0 = Instant::now();
    while feeder.is_connected() {
        assert!(t0.elapsed().as_secs() < 60, "Abriss nie bemerkt");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(until_linked(dir, &mut own, &mut watch, &feeder), 1);
    println!("wieder verbunden nach {:?}", t0.elapsed());
    assert_ne!(LinkInfo::read(&link).unwrap().pid, old);

    feeder.stop_broadcast();
    on.store(false, Ordering::Relaxed);
    mixer.join().unwrap();
    own.finish(&link, 44_100);
    assert!(!is_alive(&link));
}

/// „Sendung beenden“, bevor der Prozess seine Link-Datei geschrieben hat: Er darf nicht
/// danach ohne Oberfläche weitersenden.
#[test]
fn stopped_while_starting_it_does_not_stay_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pass = dir.join("source.pass");
    std::fs::write(&pass, "test-kw\n").unwrap();
    let stream = StreamConfig {
        host: "127.0.0.1".into(),
        port: 9,
        password_file: pass,
        ..StreamConfig::default()
    };
    let config = serde_json::json!({ "stream": stream });
    std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
    let mut own = OwnStreamd::default();
    own.set(spawn(dir));
    own.finish(&link_path(dir), 44_100);
    assert!(!is_alive(&link_path(dir)));
}

/// Der ganze Prozess steht 1,5 s, wie bei einem überlasteten Rechner: Danach nennt der Status
/// Dauer und freien Speicher.
#[cfg(target_os = "linux")]
#[test]
fn a_frozen_process_reports_how_long_it_stood() {
    use woa_stream::status::{read, status_path};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pass = dir.join("source.pass");
    std::fs::write(&pass, "test-kw\n").unwrap();
    let stream = StreamConfig {
        host: "127.0.0.1".into(),
        port: 9,
        password_file: pass,
        ..StreamConfig::default()
    };
    let config = serde_json::json!({ "stream": stream });
    std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
    let mut child = spawn(dir);
    let pid = child.id().to_string();
    let signal = |s: &str| {
        assert!(
            Command::new("kill")
                .args([s, &pid])
                .status()
                .unwrap()
                .success()
        )
    };
    let status = status_path(dir);
    let t0 = Instant::now();
    while read(&status).is_none() {
        assert!(t0.elapsed().as_secs() < 60, "nie auf Sendung");
        std::thread::sleep(Duration::from_millis(20));
    }
    signal("-STOP");
    std::thread::sleep(Duration::from_millis(1500));
    signal("-CONT");
    let t0 = Instant::now();
    let s = loop {
        if let Some(s) = read(&status).filter(|s| s.gap_ms >= 1400) {
            break s;
        }
        assert!(t0.elapsed().as_secs() < 60, "Pause nie gemeldet");
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = child.kill();
    let _ = child.wait();
    println!(
        "{} ms, Arbeit {} ms, frei {:?} MB",
        s.gap_ms, s.gap_work_ms, s.gap_free_mb
    );
    assert!(s.gaps >= 1, "{s:?}");
    assert!(s.gap_work_ms <= s.gap_ms, "{s:?}");
    assert!(s.gap_free_mb.is_some_and(|mb| mb > 0), "{s:?}");
}

fn kill(pid: u32) {
    let pid = pid.to_string();
    let done = if cfg!(windows) {
        Command::new("taskkill").args(["/F", "/PID", &pid]).status()
    } else {
        Command::new("kill").args(["-9", &pid]).status()
    };
    assert!(done.unwrap().success());
}
