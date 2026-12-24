//! Der echte Sendeprozess lädt seine Codes hoch, aber nur mit Zustimmung (`config.json` der App).

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use woa_stream::StreamConfig;
use woa_stream::link::{link_path, stop_daemon};
use woa_stream::status::{read, status_path};

/// Nimmt alles mit 200 an und reicht die Rümpfe weiter.
fn fake_server() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h == "\r\n" || h.is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"accepted\":1}",
            );
        }
    });
    (format!("http://{addr}/api/logs/ingest"), rx)
}

fn write_config(dir: &Path, url: &str, agreed: Option<bool>) {
    let pass = dir.join("source.pass");
    std::fs::write(&pass, "geheim-kw\n").unwrap();
    let stream = StreamConfig {
        host: "127.0.0.1".into(),
        port: 9,
        password_file: pass,
        ..StreamConfig::default()
    };
    let config = serde_json::json!({
        "install_id": "11111111-2222-4333-8444-555555555555",
        "telemetry_enabled": agreed,
        "telemetry_url": url,
        "stream": stream,
    });
    // Umbenennen wie die App: Der Prozess liest nie eine halbe Datei.
    let tmp = dir.join("config.tmp");
    std::fs::write(&tmp, config.to_string()).unwrap();
    std::fs::rename(&tmp, dir.join("config.json")).unwrap();
}

fn on_air(dir: &Path) -> Child {
    let child = Command::new(env!("CARGO_BIN_EXE_woa-streamd"))
        .arg("--config")
        .arg(dir.join("config.json"))
        .arg("--data-dir")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    while read(&status_path(dir)).is_none() {
        assert!(t0.elapsed().as_secs() < 60, "nie auf Sendung");
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

fn end(dir: &Path, mut child: Child) {
    assert!(stop_daemon(&link_path(dir), 44_100));
    assert!(child.wait().unwrap().success());
}

#[test]
fn with_consent_warnings_levels_and_machine_arrive_as_codes() {
    let (url, rx) = fake_server();
    let tmp = tempfile::tempdir().unwrap();
    write_config(tmp.path(), &url, Some(true));
    let child = on_air(tmp.path());
    // Erst nach 10 s gilt der Rest am Sendungsende als Messung.
    std::thread::sleep(Duration::from_secs(11));
    end(tmp.path(), child);
    let sent: String = rx.try_iter().collect();
    for art in [
        "radio.streamd.connect_failed",
        "radio.streamd.emergency_empty",
        "radio.streamd.emergency_on",
        "radio.stream.peak_permille",
        "radio.machine.mem_free_mb",
        "radio.machine.cpu_max_pct",
        "radio.machine.disk_wait_ms",
    ] {
        assert!(sent.contains(&format!("\"{art}\"")), "{art} fehlt: {sent}");
    }
    assert!(sent.contains("11111111-2222-4333-8444-555555555555"));
    for text in ["127.0.0.1", "geheim", "source.pass", "Stille"] {
        assert!(!sent.contains(text), "{text}: {sent}");
    }
}

#[test]
fn without_consent_nothing_leaves_the_machine() {
    let (url, rx) = fake_server();
    for agreed in [None, Some(false)] {
        let tmp = tempfile::tempdir().unwrap();
        write_config(tmp.path(), &url, agreed);
        let child = on_air(tmp.path());
        end(tmp.path(), child);
    }
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn consent_withdrawn_on_air_stops_the_upload() {
    let (url, rx) = fake_server();
    let tmp = tempfile::tempdir().unwrap();
    write_config(tmp.path(), &url, Some(true));
    let child = on_air(tmp.path());
    write_config(tmp.path(), &url, Some(false));
    // Der Prozess liest alle 5 s nach.
    std::thread::sleep(Duration::from_secs(8));
    end(tmp.path(), child);
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
}
