//! woa-streamd-Kern: Oberfläche weg → nach ≤ 2,5 s Notfall-Playlist, Oberfläche zurück →
//! Sendemix, `Stop` beendet die Sendung.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

mod fake_server;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fake_server::{start, wait_for};
use woa_stream::link::{self, KIND_AUDIO, KIND_STOP, KIND_TITLE, audio_payload, write_frame};
use woa_stream::status::{self, StreamStatus};
use woa_stream::{StreamConfig, daemon};

const KW: &str = "test-kw-456";
const SR: u32 = 44_100;

fn write_wav(path: &Path, seconds: f32) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..(seconds * SR as f32) as usize {
        let v = (i as f32 * 220.0 * std::f32::consts::TAU / SR as f32).sin() * 0.3;
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
}

/// Oberfläche spielen: 20-ms-Blöcke Ton im Takt, bis `stop`.
fn ui(link: std::path::PathBuf, stop: Arc<AtomicBool>, title: &'static str) {
    let mut s: link::LocalStream = link::connect(&link, SR).unwrap();
    write_frame(&mut s, KIND_TITLE, title.as_bytes()).unwrap();
    let n = SR as usize / 50;
    let mut k = 0usize;
    let mut bytes = Vec::new();
    let t0 = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let block: Vec<f32> = (0..n)
            .flat_map(|i| {
                let v = ((k + i) as f32 * 440.0 * std::f32::consts::TAU / SR as f32).sin() * 0.5;
                [v, v]
            })
            .collect();
        audio_payload(&block, &mut bytes);
        if write_frame(&mut s, KIND_AUDIO, &bytes).is_err() {
            return;
        }
        k += n;
        let due = t0 + Duration::from_secs_f64(k as f64 / f64::from(SR));
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
}

fn status_of(dir: &Path) -> StreamStatus {
    status::read(&status::status_path(dir)).unwrap_or_default()
}

/// Sendet `seconds` lang nur die Notfall-Playlist (keine Oberfläche) und gibt das
/// Notfall-Protokoll zurück; `None`, wenn es die Datei nicht gibt.
fn emergency_only(air_log: bool) -> Option<Vec<woa_radio::airlog::EmergencyPlay>> {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let notfall = tmp.path().join("notfall");
    std::fs::create_dir_all(&notfall).unwrap();
    write_wav(&notfall.join("Lang.wav"), 60.0);
    let kw_file = tmp.path().join("source.pass");
    std::fs::write(&kw_file, format!("{KW}\n")).unwrap();
    let fake = start(KW);
    let cfg = StreamConfig {
        host: "127.0.0.1".into(),
        port: fake.port - 1,
        sample_rate: SR,
        password_file: kw_file,
        emergency: vec![notfall],
        silence_seconds: 0.2,
        air_log,
        ..StreamConfig::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let daemon = {
        let (data, stop) = (data.clone(), Arc::clone(&stop));
        std::thread::spawn(move || daemon::run(cfg, &data, stop))
    };
    // Ab dem Moment zählen, in dem die Datei spielt: Vorher wird sie noch dekodiert, auf einem
    // ausgelasteten Rechner mehrere Sekunden lang.
    assert!(wait_for(Duration::from_secs(60), || {
        status_of(&data).title == "Lang"
    }));
    let playing = status_of(&data).emergency_seconds;
    assert!(wait_for(Duration::from_secs(30), || {
        status_of(&data).emergency_seconds >= playing + 4
    }));
    stop.store(true, Ordering::Relaxed);
    assert!(daemon.join().unwrap().is_ok());
    data.join(woa_radio::airlog::EMERGENCY_FILE)
        .exists()
        .then(|| woa_radio::airlog::read_emergency(&data))
}

#[test]
fn emergency_plays_are_logged_unless_switched_off() {
    let plays = emergency_only(true).expect("Protokoll fehlt");
    assert_eq!(plays.len(), 1, "{plays:?}");
    assert!(plays[0].seconds >= 2.0, "{plays:?}");
    assert!(plays[0].path.ends_with("Lang.wav"));
    assert_eq!(emergency_only(false), None, "aus: keine Datei");
}

#[test]
fn emergency_takes_over_and_hands_back() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let notfall = tmp.path().join("notfall");
    std::fs::create_dir_all(&notfall).unwrap();
    write_wav(&notfall.join("Notfall-Titel.wav"), 2.0);
    let kw_file = tmp.path().join("source.pass");
    std::fs::write(&kw_file, format!("{KW}\n")).unwrap();

    let fake = start(KW);
    let cfg = StreamConfig {
        host: "127.0.0.1".into(),
        port: fake.port - 1,
        admin_port: Some(fake.admin),
        stream_id: 1,
        sample_rate: SR,
        password_file: kw_file,
        emergency: vec![notfall.clone()],
        ..StreamConfig::default()
    };
    let stop_daemon = Arc::new(AtomicBool::new(false));
    let daemon = {
        let (cfg, data, stop) = (cfg.clone(), data.clone(), Arc::clone(&stop_daemon));
        std::thread::spawn(move || daemon::run(cfg, &data, stop))
    };
    let link = link::link_path(&data);
    assert!(wait_for(Duration::from_secs(3), || link::is_alive(&link)));

    // Oberfläche sendet.
    let ui_stop = Arc::new(AtomicBool::new(false));
    let ui1 = {
        let (l, s) = (link.clone(), Arc::clone(&ui_stop));
        std::thread::spawn(move || ui(l, s, "Live-Titel"))
    };
    assert!(wait_for(Duration::from_secs(3), || {
        let s = status_of(&data);
        s.connected && s.ui_connected && s.source == "Sendemix" && s.title == "Live-Titel"
    }));
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(status_of(&data).source, "Sendemix");

    // Oberfläche „stürzt ab“.
    ui_stop.store(true, Ordering::Relaxed);
    ui1.join().unwrap();
    let gone = Instant::now();
    assert!(wait_for(Duration::from_secs(4), || status_of(&data).emergency));
    let took = gone.elapsed();
    assert!(took <= Duration::from_millis(2500), "Notfall nach {took:?}");
    let s = status_of(&data);
    assert_eq!(s.source, "Notfall-Playlist");
    assert!(s.connected, "server connection stays up");
    // #400: Der Status nennt den Grund und die Zahl der Notfall-Dateien.
    assert_eq!(s.emergency_files, 1);
    assert!(
        s.emergency_reason.starts_with("Oberfläche getrennt"),
        "Grund: {:?}",
        s.emergency_reason
    );
    assert!(
        s.emergency_line()
            .unwrap()
            .starts_with("NOTFALL: Oberfläche")
    );
    assert!(wait_for(Duration::from_secs(3), || {
        fake.seen
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("song=Notfall-Titel"))
    }));

    // Oberfläche zurück.
    ui_stop.store(false, Ordering::Relaxed);
    let ui2 = {
        let (l, s) = (link.clone(), Arc::clone(&ui_stop));
        std::thread::spawn(move || ui(l, s, "Wieder da"))
    };
    assert!(wait_for(Duration::from_secs(2), || {
        let s = status_of(&data);
        !s.emergency && s.title == "Wieder da"
    }));
    ui_stop.store(true, Ordering::Relaxed);
    ui2.join().unwrap();

    // Daten kamen die ganze Zeit an, im Takt (≈ 16 kB/s bei 128 kbit/s).
    let bytes = fake.seen.bytes.lock().unwrap().len();
    assert!(bytes > 40_000, "{bytes}");
    assert_eq!(fake.seen.logins.load(Ordering::Relaxed), 1);

    // Stop von der Oberfläche beendet woa-streamd.
    let mut s = link::connect(&link, SR).unwrap();
    write_frame(&mut s, KIND_STOP, &[]).unwrap();
    let r = daemon.join().unwrap();
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(status_of(&data).connection, "beendet");
    assert!(!link.exists());
}

/// Wartet, bis der Daemon die Verbindung schließt; liefert die Zeit bis dahin.
fn closed_within(s: &mut link::LocalStream, limit: Duration) -> Option<Duration> {
    use std::io::Read;
    let t = Instant::now();
    s.set_read_timeout(Some(limit)).unwrap();
    let mut b = [0u8; 16];
    match s.read(&mut b) {
        Ok(0) => Some(t.elapsed()),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => Some(t.elapsed()),
        _ => None,
    }
}

#[test]
fn local_link_rejects_strangers() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let kw_file = tmp.path().join("source.pass");
    std::fs::write(&kw_file, format!("{KW}\n")).unwrap();
    let fake = start(KW);
    let cfg = StreamConfig {
        host: "127.0.0.1".into(),
        port: fake.port - 1,
        password_file: kw_file,
        ..StreamConfig::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let daemon = {
        let (cfg, data, stop) = (cfg, data.clone(), Arc::clone(&stop));
        std::thread::spawn(move || daemon::run(cfg, &data, stop))
    };
    let link = link::link_path(&data);
    assert!(wait_for(Duration::from_secs(3), || link::is_alive(&link)));
    let open = || link::open_raw(&link).unwrap().0;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let info = link::LinkInfo::read(&link).unwrap();
        let dir = info.socket.parent().unwrap();
        let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "socket dir must be owner-only");
    }
    std::thread::sleep(Duration::from_millis(300));

    // Wrong token.
    let mut s = open();
    let bad = "0".repeat(link::TOKEN_LEN);
    write_frame(&mut s, link::KIND_HELLO, &link::hello_payload(SR, &bad)).unwrap();
    assert!(closed_within(&mut s, Duration::from_secs(1)).is_some());

    // Oversized hello header: closed at once, nothing allocated.
    let mut s = open();
    s.write_all(&[link::KIND_HELLO, 0xFF, 0xFF, 0xFF, 0x7F])
        .unwrap();
    assert!(closed_within(&mut s, Duration::from_secs(1)).is_some());

    // Silent peer: closed after the handshake deadline (200 ms), not later.
    let mut s = open();
    let t = closed_within(&mut s, Duration::from_secs(2)).expect("not closed");
    assert!(t <= Duration::from_millis(700), "{t:?}");

    // Several silent connections stay open; the real UI still gets in at once,
    // because the oldest waiting one is evicted, not the newcomer.
    let idle: Vec<link::LocalStream> = (0..12).map(|_| open()).collect();
    // The real UI still gets in.
    let mut s = link::connect(&link, SR).unwrap();
    assert!(wait_for(Duration::from_secs(2), || status_of(&data).ui_connected));
    drop(idle);
    write_frame(&mut s, KIND_STOP, &[]).unwrap();
    assert!(daemon.join().unwrap().is_ok());
}

#[test]
fn missing_password_file_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = StreamConfig {
        host: "127.0.0.1".into(),
        password_file: tmp.path().join("fehlt.pass"),
        ..StreamConfig::default()
    };
    let r = daemon::run(cfg, tmp.path(), Arc::new(AtomicBool::new(false)));
    let e = r.unwrap_err();
    assert!(e.contains("fehlt.pass"), "{e}");
    let s = status_of(tmp.path());
    assert_eq!(s.connection, "beendet");
    assert!(s.last_error.unwrap().contains("Kennwortdatei"));
}

/// Fake-Oberfläche unter Last: echter Feeder, Sendemix in unregelmäßigen Häppchen (20 bis
/// 100 ms), ein 200-ms-Hänger, 48 kHz → 44,1 kHz, dazu ein Verbindungsabriss mitten in der
/// Sendung. Im Sendestream darf keine Lücke entstehen: kein Unterlauf, keine Kürzung, und
/// der Feeder verbindet sich selbst neu.
#[test]
fn feeder_under_load_and_link_drop_leaves_no_gap() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let kw_file = tmp.path().join("source.pass");
    std::fs::write(&kw_file, format!("{KW}\n")).unwrap();
    let fake = start(KW);
    let cfg = StreamConfig {
        host: "127.0.0.1".into(),
        port: fake.port - 1,
        admin_port: Some(fake.admin),
        stream_id: 1,
        sample_rate: SR,
        password_file: kw_file,
        ..StreamConfig::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let daemon = {
        let (cfg, data, stop) = (cfg, data.clone(), Arc::clone(&stop));
        std::thread::spawn(move || daemon::run(cfg, &data, stop))
    };
    let link = link::link_path(&data);
    assert!(wait_for(Duration::from_secs(3), || link::is_alive(&link)));

    const UI_RATE: u32 = 48_000;
    let (mut producer, consumer) = rtrb::RingBuffer::new(UI_RATE as usize * 2);
    let feeder = link::Feeder::spawn(consumer, UI_RATE, link.clone()).unwrap();
    let t0 = Instant::now();
    let mut k: u64 = 0;
    let mut lcg: u32 = 7;
    let mut dropped_link = false;
    let mut stalled = false;
    while t0.elapsed() < Duration::from_secs(6) {
        // Bis „jetzt“ erzeugen (Takt der Soundkarte), in einem Häppchen.
        let due = (t0.elapsed().as_secs_f64() * f64::from(UI_RATE)) as u64;
        while k < due && producer.slots() >= 2 {
            let v = (k as f32 * 440.0 * std::f32::consts::TAU / UI_RATE as f32).sin() * 0.5;
            producer.push(v).unwrap();
            producer.push(v).unwrap();
            k += 1;
        }
        let at = t0.elapsed();
        if !stalled && at > Duration::from_secs(2) {
            stalled = true;
            std::thread::sleep(Duration::from_millis(200));
        }
        if !dropped_link && at > Duration::from_secs(3) {
            // Eine zweite Anmeldung löst die Verbindung des Feeders ab (Abriss).
            dropped_link = true;
            drop(link::connect(&link, UI_RATE).unwrap());
        }
        lcg = lcg.wrapping_mul(1_103_515_245).wrapping_add(12345);
        std::thread::sleep(Duration::from_millis(20 + u64::from((lcg >> 16) % 80)));
    }
    let s = status_of(&data);
    assert!(s.ui_connected, "{s:?}");
    assert_eq!(s.source, "Sendemix");
    assert_eq!((s.live_underruns, s.live_trims), (0, 0), "{s:?}");
    assert!(feeder.reconnects() >= 1, "Feeder hat neu verbunden");
    assert!(feeder.is_connected());
    feeder.stop_broadcast();
    assert!(daemon.join().unwrap().is_ok());
}

/// #367: „Sendung beenden“ und gleich wieder „Auf Sendung“ (start → ende → start → ende →
/// start, wie die Oberfläche es macht). Nie zwei woa-streamd am Server („Stream In Use“),
/// jede beendete Sendung meldet sich ab, der Feeder hängt am laufenden woa-streamd.
#[test]
fn quick_restart_never_leaves_two_streamd() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let kw_file = tmp.path().join("source.pass");
    std::fs::write(&kw_file, format!("{KW}\n")).unwrap();
    let fake = start(KW);
    let cfg = StreamConfig {
        host: "127.0.0.1".into(),
        port: fake.port - 1,
        admin_port: Some(fake.admin),
        stream_id: 1,
        sample_rate: SR,
        password_file: kw_file,
        ..StreamConfig::default()
    };
    let link = link::link_path(&data);
    let mut daemons = Vec::new();
    // Wie `go_on_air` in der Oberfläche: woa-streamd nur starten, wenn keiner antwortet.
    let on_air = |daemons: &mut Vec<std::thread::JoinHandle<Result<(), String>>>| {
        if !link::is_alive(&link) {
            let (cfg, data) = (cfg.clone(), data.clone());
            daemons.push(std::thread::spawn(move || {
                daemon::run(cfg, &data, Arc::new(AtomicBool::new(false)))
            }));
            assert!(wait_for(Duration::from_secs(3), || link::is_alive(&link)));
        }
        let (_producer, consumer) = rtrb::RingBuffer::<f32>::new(SR as usize * 2);
        link::Feeder::spawn(consumer, SR, link.clone()).unwrap()
    };
    let f = on_air(&mut daemons);
    assert!(wait_for(Duration::from_secs(3), || f.is_connected()));
    assert!(wait_for(Duration::from_secs(3), || fake
        .seen
        .logins
        .load(Ordering::Relaxed)
        == 1));
    // Mehrmals schnell hintereinander (Fenster hing, Klicks kamen gesammelt an).
    let mut f = f;
    for _ in 0..6 {
        f.stop_broadcast();
        f = on_air(&mut daemons);
    }
    let seen = &fake.seen;
    // Ein „Stream In Use“ im Augenblick des Wechsels darf vorkommen (der Server hat das
    // Trennen noch nicht verarbeitet); danach sendet genau eine Quelle, nicht keine.
    assert!(
        wait_for(Duration::from_secs(8), || seen
            .active
            .load(Ordering::SeqCst)
            == 1
            && f.is_connected()),
        "in_use={}",
        seen.in_use.load(Ordering::Relaxed)
    );
    assert!(f.is_connected(), "Feeder hängt am laufenden woa-streamd");
    let finished = daemons.iter().filter(|d| d.is_finished()).count();
    assert_eq!(daemons.len() - finished, 1, "genau ein woa-streamd läuft");
    f.stop_broadcast();
    for d in daemons {
        assert!(d.join().unwrap().is_ok());
    }
    assert_eq!(seen.active.load(Ordering::SeqCst), 0);
    assert_eq!(
        seen.logouts.load(Ordering::Relaxed),
        seen.logins.load(Ordering::Relaxed),
        "jede Sendung hat sich abgemeldet"
    );
    assert!(!link.exists());
}

/// Leere Notfall-Playlist: Bei Stille vom Pult bleibt es still. Ist die Oberfläche weg, läuft
/// die Sende-Playlist nach dem letzten Titel weiter statt 30 Minuten Stille.
#[test]
fn empty_emergency_list_uses_the_show_only_when_the_ui_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let mut show = woa_radio::RadioShow::default();
    for n in ["Eins.wav", "Zwei.wav"] {
        let p = tmp.path().join(n);
        write_wav(&p, 20.0);
        show.playlist.push(woa_radio::PlaylistEntry::new(&p));
    }
    show.save(&data.join(woa_radio::RADIO_FILE)).unwrap();
    let kw_file = tmp.path().join("source.pass");
    std::fs::write(&kw_file, format!("{KW}\n")).unwrap();
    let fake = start(KW);
    let cfg = StreamConfig {
        host: "127.0.0.1".into(),
        port: fake.port - 1,
        sample_rate: SR,
        password_file: kw_file,
        silence_seconds: 0.3,
        name: "Sender".into(),
        ..StreamConfig::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let daemon = {
        let (data, stop) = (data.clone(), Arc::clone(&stop));
        std::thread::spawn(move || daemon::run(cfg, &data, stop))
    };
    let link = link::link_path(&data);
    assert!(wait_for(Duration::from_secs(10), || link::is_alive(&link)));
    // Verbunden, aber still.
    let mut s = link::connect(&link, SR).unwrap();
    write_frame(&mut s, KIND_TITLE, b"Eins").unwrap();
    assert!(wait_for(Duration::from_secs(10), || {
        let st = status_of(&data);
        st.emergency && st.emergency_seconds >= 2
    }));
    let st = status_of(&data);
    assert_eq!(st.title, "Sender", "Stille vom Pult bleibt Stille");
    assert!(woa_radio::airlog::read_emergency(&data).is_empty());
    // Oberfläche weg.
    s.shutdown();
    drop(s);
    assert!(
        wait_for(Duration::from_secs(20), || status_of(&data).title == "Zwei"),
        "{:?}",
        status_of(&data)
    );
    stop.store(true, Ordering::Relaxed);
    assert!(daemon.join().unwrap().is_ok());
}

/// Die Platte hängt (hier: eine Status-Datei, deren Öffnen nie zurückkommt). Der Ton geht
/// trotzdem weiter zum Server.
#[cfg(unix)]
#[test]
fn a_hanging_disk_does_not_stop_the_sound() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    // Eine Pipe ohne Leser: Jedes Öffnen zum Schreiben wartet.
    let pipe = status::status_path(&data).with_extension("json.tmp");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let kw_file = tmp.path().join("source.pass");
    std::fs::write(&kw_file, format!("{KW}\n")).unwrap();
    let fake = start(KW);
    let cfg = StreamConfig {
        host: "127.0.0.1".into(),
        port: fake.port - 1,
        sample_rate: SR,
        password_file: kw_file,
        ..StreamConfig::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let daemon = {
        let (data, stop) = (data.clone(), Arc::clone(&stop));
        std::thread::spawn(move || daemon::run(cfg, &data, stop))
    };
    // Rund 3 s Ton bei 128 kbit/s; vorher kam nach dem ersten Status nichts mehr.
    let more = wait_for(Duration::from_secs(30), || {
        fake.seen.bytes.lock().unwrap().len() > 48_000
    });
    // Platte wieder da: Der wartende Schreiber kommt frei, die Sendung endet sauber.
    // Eigener Thread: Hat niemand die Pipe geöffnet, wartete auch das Lesen für immer.
    let reader = std::thread::spawn(move || std::fs::read(&pipe));
    assert!(wait_for(Duration::from_secs(30), || reader.is_finished()));
    stop.store(true, Ordering::Relaxed);
    assert!(daemon.join().unwrap().is_ok());
    assert!(more, "kein Ton, solange die Platte hing");
    assert_eq!(status_of(&data).connection, "beendet");
}
