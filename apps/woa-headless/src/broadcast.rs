//! Dauertest der Sendung (Paket 10): `broadcast-test` und sein Kindprozess `broadcast-ui`.
//!
//! `broadcast-test` lässt den Kern von woa-streamd (`woa_stream::daemon::run`) in einem
//! Thread laufen und startet die „Oberfläche“ als eigenen Prozess (`broadcast-ui`). Dieser
//! rechnet den echten Sendemixer (Playlist, Crossfade, Sendebus-Processing) im Takt der Uhr,
//! aber **ohne Audiogerät** (Null-Ausgabe: nichts wird hörbar abgespielt), und schickt den
//! Sendemix über die lokale Verbindung an den Sendeprozess. Einmal (Vorgabe: zur Hälfte)
//! wird die Oberfläche hart beendet; die Notfall-Playlist muss binnen 2,5 s übernehmen,
//! danach startet die Oberfläche neu und übernimmt wieder.
//!
//! Die Oberfläche misst vor dem Senden alle Titel und meldet dann „bereit“. Die Fristen für
//! die Übernahme (und die Sendezeit des Tests) laufen erst ab dieser Meldung (#653).
//!
//! Gezählt wird:
//! - `late_blocks`: Blöcke, die der Mixer später als einen Block nach ihrer Zeit fertig
//!   hatte. Mit einem echten Gerät wäre das ein Aussetzer (Underrun).
//! - `stream_dropped`: Samples, die nicht in den Sende-Ring passten.
//! - `live_underruns`: Der Sendeprozess hatte bei verbundener Oberfläche keinen Sendemix
//!   mehr im Puffer.
//! - `reconnects`: Verbindungsabbrüche zum Server.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use woa_radio::audio::Stereo;
use woa_radio::{Controller, RadioShow};
use woa_stream::link::{self, Feeder};
use woa_stream::status::{self, StreamStatus};
use woa_stream::{StreamConfig, daemon};

/// Mixer-Block (Frames).
const BLOCK: usize = 512;
/// Höchstens so lange darf die Übernahme durch die Notfall-Playlist dauern.
pub const FAILOVER_LIMIT: Duration = Duration::from_millis(2500);
/// So lange wartet der Test höchstens auf „bereit“ (Messen der Playlist).
const READY_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Zeile der Oberfläche, sobald sie gemessen hat und sendet, gefolgt von der Messdauer in ms.
const READY_PREFIX: &str = "ui-bereit messung_ms=";

/// Was die Oberfläche je Zeile meldet (`ui-stand late=… dropped=… holds=… frames=…`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiCounts {
    pub late: u64,
    pub dropped: u64,
    /// So oft war die Sendung still, weil der nächste Titel noch lud.
    pub holds: u64,
    pub frames: u64,
}

impl UiCounts {
    fn line(&self) -> String {
        format!(
            "ui-stand late={} dropped={} holds={} frames={}",
            self.late, self.dropped, self.holds, self.frames
        )
    }

    /// Liest eine `ui-stand`-Zeile.
    pub fn parse(line: &str) -> Option<Self> {
        let rest = line.strip_prefix("ui-stand ")?;
        let mut c = Self::default();
        for part in rest.split_whitespace() {
            let (k, v) = part.split_once('=')?;
            let v: u64 = v.parse().ok()?;
            match k {
                "late" => c.late = v,
                "dropped" => c.dropped = v,
                "holds" => c.holds = v,
                "frames" => c.frames = v,
                _ => {}
            }
        }
        Some(c)
    }
}

/// Ein zu spät gerechneter Block: Position (Frames) und Verspätung (µs).
#[derive(Debug, Clone, Copy)]
struct Late {
    frame: u64,
    micros: u64,
}

/// Zähler, die der Takt-Thread schreibt und der Steuer-Thread liest.
#[derive(Default)]
struct Clock {
    frames: AtomicU64,
    late: AtomicU64,
    stop: AtomicBool,
}

/// Takt-Thread: rechnet den Mixer im Takt der Uhr, wie ein Audio-Callback. Hier geschieht nichts außer `process` und Warten: kein Dekodieren,
/// kein Logging.
/// Verspätungen gehen über eine `rtrb`-Queue an den Steuer-Thread.
fn run_clock(
    mut mixer: woa_radio::Mixer,
    rate: u32,
    total: u64,
    clock: &Clock,
    mut late_tx: rtrb::Producer<Late>,
) {
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    let block = Duration::from_secs_f64(BLOCK as f64 / f64::from(rate));
    let start = Instant::now();
    let mut frames = 0u64;
    while frames < total && !clock.stop.load(Ordering::Relaxed) {
        mixer.process(&mut l, &mut r);
        frames += BLOCK as u64;
        clock.frames.store(frames, Ordering::Release);
        let due = start + Duration::from_secs_f64(frames as f64 / f64::from(rate));
        let now = Instant::now();
        if now > due + block {
            clock.late.fetch_add(1, Ordering::Release);
            let _ = late_tx.push(Late {
                frame: frames,
                micros: (now - due).as_micros() as u64,
            });
        } else if let Some(wait) = due.checked_duration_since(now) {
            std::thread::sleep(wait);
        }
    }
}

/// Logzeile der Oberfläche auf stderr: Unix-Zeit (zum Abgleich mit dem Systemjournal),
/// Prozess-ID (erste und neu gestartete Oberfläche unterscheiden) und Sekunden seit Start.
fn ui_log(start: Instant, msg: &str) {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    eprintln!(
        "ui-log unix={unix:.3} pid={} t={:.3} {msg}",
        std::process::id(),
        start.elapsed().as_secs_f64()
    );
}

/// Seitenfehler und Auslagerung des Prozesses (nur Linux), um ein Stocken des ganzen
/// Prozesses (Speicherdruck) von einem langsamen Mixer zu unterscheiden.
fn memory_note() -> String {
    let majflt = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|s| {
            // Feld 12 (majflt), gezählt nach dem Programmnamen in Klammern.
            let rest = s.rsplit_once(')')?.1;
            rest.split_whitespace().nth(9).map(str::to_owned)
        })
        .unwrap_or_else(|| "?".into());
    let swap = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmSwap:"))
                .map(|l| l.trim_start_matches("VmSwap:").trim().to_owned())
        })
        .unwrap_or_else(|| "?".into());
    let clock = thread_faults(CLOCK_THREAD).map_or_else(|| "?".into(), |n| n.to_string());
    format!("Speicher: majflt={majflt} takt={clock} VmSwap={swap}")
}

/// Name des Takt-Threads (höchstens 15 Zeichen, sonst kürzt Linux ihn).
const CLOCK_THREAD: &str = "woa-takt";

/// Seitenfehler mit Plattenzugriff eines einzelnen Threads (nur Linux): So oft musste genau
/// dieser Thread auf ausgelagerten Speicher warten.
fn thread_faults(name: &str) -> Option<u64> {
    for t in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
        let comm = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
        if comm.trim_end() == name {
            let stat = std::fs::read_to_string(t.path().join("stat")).ok()?;
            let rest = stat.rsplit_once(')')?.1;
            return rest.split_whitespace().nth(9)?.parse().ok();
        }
    }
    None
}

/// Kindprozess: Sendemixer im Takt, Null-Ausgabe, Sendemix an `link`.
///
/// Zwei Threads wie in der Oberfläche: Der Takt-Thread rechnet nur den Mixer
/// ([`run_clock`]), dieser Thread steuert (Titel dekodieren, Playlist im Kreis, Titel an den
/// Feeder, Bericht). Bis 0.5.1 lief beides in einer Schleife; das Dekodieren beim Neustart
/// der Playlist (rund 250 ms für 3 min MP3) hielt den Takt an, daher die Bündel zu später
/// Blöcke im Dauertest vom 30.10.2026.
pub fn cmd_broadcast_ui(
    radio: &Path,
    link: &Path,
    rate: u32,
    seconds: f64,
    record: Option<&Path>,
) -> Result<(), String> {
    let show = RadioShow::load(radio)?;
    if show.playlist.is_empty() {
        return Err(format!("{}: Playlist ist leer", radio.display()));
    }
    let (mut c, mixer) = Controller::new(show, rate);
    let measuring = Instant::now();
    c.measure_missing();
    let measure_ms = measuring.elapsed().as_millis();
    // 2 s Puffer zum Feeder; er schickt alle paar Millisekunden.
    let (producer, consumer) = rtrb::RingBuffer::new(rate as usize * 4);
    c.set_stream_output(Some(producer));
    let feeder = Feeder::spawn(consumer, rate, link.to_path_buf())?;
    if let Some(dir) = record {
        c.start_recording_in(dir);
    }
    c.start();
    if let Some(m) = c.take_message() {
        return Err(m);
    }
    // Ab hier wie im Pult: Kein Laden hält den Steuer-Thread auf. Dazu Betrieb neben der
    // Playlist: alle zwei Minuten eine andere Datei aufs Deck, ein Zeit-Event je Stunde.
    c.set_background_loading(true);
    let files: Vec<PathBuf> = c.show().playlist.iter().map(|e| e.path.clone()).collect();
    c.set_events(hourly_event(&files));
    let (mut deck_at, mut deck_n) = (Instant::now() + Duration::from_secs(20), 0usize);
    let mut carts = CartDesk::new(c.show(), rate)?;
    let total = (seconds.max(0.0) * f64::from(rate)) as u64;
    let clock = Arc::new(Clock::default());
    let (late_tx, mut late_rx) = rtrb::RingBuffer::<Late>::new(4096);
    let ticker = {
        let clock = Arc::clone(&clock);
        std::thread::Builder::new()
            .name(CLOCK_THREAD.into())
            .spawn(move || run_clock(mixer, rate, total, &clock, late_tx))
            .map_err(|e| format!("Takt-Thread: {e}"))?
    };
    println!("{READY_PREFIX}{measure_ms}");
    let start = Instant::now();
    let mut counts = UiCounts::default();
    let mut next_report = start + Duration::from_secs(5);
    let mut title = String::new();
    let mut last_turn = Instant::now();
    let mut next_note = start + Duration::from_secs(60);
    loop {
        c.load_next_deck();
        carts.turn(&mut c, start);
        c.pump();
        if Instant::now() >= deck_at {
            deck_at += Duration::from_secs(120);
            deck_n += 1;
            let path = files[deck_n % files.len()].clone();
            if let Err(e) = c.deck_load(0, path, woa_radio::Cues::default()) {
                ui_log(start, &format!("Deck: {e}"));
            }
        }
        if c.finished() {
            // Playlist zu Ende: von vorn, damit die Sendung durchläuft.
            c.set_cue(0);
            c.start();
            if let Some((p, d)) = c.last_load() {
                ui_log(
                    start,
                    &format!(
                        "playlist neu, {} in {} ms dekodiert",
                        p.display(),
                        d.as_millis()
                    ),
                );
            }
        }
        if let Some(m) = c.take_message() {
            ui_log(start, &m);
        }
        if let Some(i) = c.current_index()
            && let Some(e) = c.show().playlist.get(i)
        {
            let t = e.title();
            if t != title {
                feeder.set_title(&t);
                title = t;
            }
        }
        let mut any_late = false;
        while let Ok(x) = late_rx.pop() {
            any_late = true;
            ui_log(
                start,
                &format!(
                    "block zu spät um {:.1} ms (Sendezeit {:.3} s)",
                    x.micros as f64 / 1000.0,
                    x.frame as f64 / f64::from(rate)
                ),
            );
        }
        if any_late || Instant::now() >= next_note {
            next_note = Instant::now() + Duration::from_secs(60);
            ui_log(start, &memory_note());
        }
        let now = Instant::now();
        let gap = now - last_turn;
        last_turn = now;
        if gap > Duration::from_millis(100) {
            ui_log(
                start,
                &format!("Steuer-Thread stand {} ms still", gap.as_millis()),
            );
        }
        counts.frames = clock.frames.load(Ordering::Acquire);
        counts.late = clock.late.load(Ordering::Acquire);
        let done = ticker.is_finished();
        if done || Instant::now() >= next_report {
            next_report += Duration::from_secs(5);
            counts.holds = u64::from(c.holds());
            counts.dropped = c.status().stream_dropped.load(Ordering::Relaxed);
            println!("{}", counts.line());
        }
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    clock.stop.store(true, Ordering::Relaxed);
    if ticker.join().is_err() {
        return Err("Takt-Thread abgestürzt".into());
    }
    c.finish_recording(Duration::from_secs(30));
    if let Some(m) = c.take_message() {
        ui_log(start, &m);
    }
    // Nur den Feeder lösen: Der Sendeprozess gehört dem Test.
    drop(feeder);
    Ok(())
}

type DecodedCart = (usize, PathBuf, Result<(Stereo, Option<f64>), String>);

/// Bedient die Carts der Testsendung wie jemand am Pult: jede Minute ein anderer Satz und daraus
/// ein Cart. Geladen wird wie im Pult in zwei Threads, auch der Vorrat der übrigen Sätze. Ohne
/// belegte Carts tut es nichts.
struct CartDesk {
    jobs: mpsc::Sender<(usize, PathBuf)>,
    urgent: mpsc::Sender<(usize, PathBuf)>,
    done: mpsc::Receiver<DecodedCart>,
    /// Alle belegten Plätze (Satz, Platz), reihum durch die Sätze.
    places: Vec<(usize, usize)>,
    press_at: Instant,
    pressed: usize,
}

impl CartDesk {
    const EVERY: Duration = Duration::from_secs(60);

    fn new(show: &RadioShow, rate: u32) -> Result<Self, String> {
        let (tx, done) = mpsc::channel();
        let loader = |tx: mpsc::Sender<DecodedCart>| {
            let (jobs, rx) = mpsc::channel::<(usize, PathBuf)>();
            std::thread::Builder::new()
                .name("woa-test-carts".into())
                .spawn(move || {
                    for (slot, p) in rx {
                        let sent = woa_engine::pace::relaxed(|| {
                            let r = woa_radio::station::decode_cart(&p, rate);
                            let sent = tx.send((slot, p, r)).is_ok();
                            woa_engine::pace::step();
                            sent
                        });
                        if !sent {
                            return;
                        }
                    }
                })
                .map(|_| jobs)
                .map_err(|e| format!("Cart-Thread: {e}"))
        };
        Ok(Self {
            jobs: loader(tx.clone())?,
            urgent: loader(tx)?,
            done,
            places: cart_places(show),
            press_at: Instant::now() + Duration::from_secs(10),
            pressed: 0,
        })
    }

    /// Eine Runde der Schleife.
    fn turn(&mut self, c: &mut Controller, start: Instant) {
        while let Ok((slot, p, r)) = self.done.try_recv() {
            c.cart_decoded(slot, &p, r);
        }
        if let Some(job) = c.take_urgent_cart_job() {
            self.urgent.send(job).ok();
        } else if let Some(job) = c.take_cart_job().or_else(|| c.take_stock_job()) {
            self.jobs.send(job).ok();
        }
        if self.places.is_empty() || Instant::now() < self.press_at {
            return;
        }
        self.press_at += Self::EVERY;
        let (set, slot) = self.places[self.pressed % self.places.len()];
        self.pressed += 1;
        if let Err(e) = c.select_cart_set(set) {
            ui_log(start, &format!("Cart-Satz {}: {e}", set + 1));
            return;
        }
        let ready = if c.cart_loading(slot) {
            "lädt noch"
        } else {
            "bereit"
        };
        c.trigger_cart(slot);
        ui_log(
            start,
            &format!("Cart Satz {} Platz {}: {ready}", set + 1, slot + 1),
        );
    }
}

/// Belegte Plätze (Satz, Platz), so geordnet, dass der Satz jedes Mal wechselt.
fn cart_places(show: &RadioShow) -> Vec<(usize, usize)> {
    let filled = |set: usize, slot: usize| {
        let carts = if set == show.cart_set {
            Some(&show.carts)
        } else {
            show.cart_sets.get(set).map(|s| &s.carts)
        };
        carts.and_then(|c| c.get(slot)).is_some_and(Option::is_some)
    };
    (0..woa_radio::CARTS)
        .flat_map(|slot| (0..woa_radio::cart_sets::CART_SETS).map(move |set| (set, slot)))
        .filter(|&(set, slot)| filled(set, slot))
        .collect()
}

/// Ein weiches Event je Stunde mit der zweiten Datei der Playlist, 5 min nach jetzt.
fn hourly_event(files: &[PathBuf]) -> woa_radio::events::EventTable {
    use woa_radio::events::{EventTable, Kind, Pattern, TimeEvent, Timing};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let events = files.get(1).map(|path| TimeEvent {
        id: 1,
        name: "Sendetest".into(),
        kind: Kind::Jingle,
        path: path.clone(),
        pattern: Pattern::hourly(((now / 60 + 5) % 60) as u8),
        timing: Timing::Soft,
        enabled: true,
    });
    EventTable {
        utc_offset_min: 0,
        auto_dst: false,
        events: events.into_iter().collect(),
        ..EventTable::default()
    }
}

/// Länge aller Mitschnitt-Dateien in `dir` in Sekunden; ein Fehler nennt die kaputte Datei.
fn recorded_seconds(dir: &Path) -> Result<f64, String> {
    let mut sum = 0.0;
    for f in std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
    {
        // Hart beendet, bevor das erste Mal geschrieben wurde: kein Ton, aber auch nicht kaputt.
        if f.metadata().is_ok_and(|m| m.len() == 0) {
            continue;
        }
        let r =
            hound::WavReader::open(f.path()).map_err(|e| format!("{}: {e}", f.path().display()))?;
        sum += f64::from(r.duration()) / f64::from(r.spec().sample_rate.max(1));
    }
    Ok(sum)
}

/// Einstellungen von `broadcast-test`.
#[derive(Debug, Clone)]
pub struct TestPlan {
    pub radio: PathBuf,
    pub seconds: f64,
    /// Nach so vielen Sekunden die Oberfläche hart beenden (`None` = nie).
    pub kill_ui_at: Option<f64>,
    pub cfg: StreamConfig,
    /// Ordner für Link, Status und Log; Vorgabe ist ein Temp-Ordner.
    pub data: PathBuf,
    /// Mitschnitt laufen lassen und am Ende seine Länge prüfen.
    pub record: bool,
    /// Bericht als JSON (optional).
    pub report: Option<PathBuf>,
    /// Frist für die erste Übernahme durch die Oberfläche.
    pub connect_limit: Duration,
    /// Frist für die Übernahme nach dem Neustart.
    pub handback_limit: Duration,
}

/// Ergebnis des Dauertests.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Report {
    pub seconds_planned: f64,
    pub seconds_run: f64,
    pub server: String,
    pub late_blocks: u64,
    pub stream_dropped: u64,
    /// So oft war die Sendung still, weil der nächste Titel noch lud.
    pub holds: u64,
    pub live_underruns: u64,
    /// So oft stand der Sendeprozess selbst länger als 3 s und übersprang Ton.
    pub stalls: u64,
    /// So oft lief sein Puffer über und wurde gekürzt.
    pub live_trims: u64,
    pub reconnects: u32,
    pub bytes_sent: u64,
    /// Länge aller Mitschnitt-Dateien (nur mit `--record`).
    pub recorded_seconds: Option<f64>,
    pub ui_killed: bool,
    /// Messdauer der ersten und der neu gestarteten Oberfläche (zählt in keine Frist).
    pub measure_ms: Option<u64>,
    pub restart_measure_ms: Option<u64>,
    pub failover_ms: Option<u64>,
    pub handback_ms: Option<u64>,
    pub problems: Vec<String>,
    pub passed: bool,
}

/// Ordner der Mitschnitte dieses Tests.
fn record_dir(plan: &TestPlan) -> PathBuf {
    plan.data.join(woa_radio::RECORDINGS_DIR)
}

fn spawn_ui(
    plan: &TestPlan,
    link: &Path,
    seconds: f64,
    counts: Arc<Mutex<UiCounts>>,
    base: UiCounts,
) -> Result<(Child, Arc<OnceLock<u64>>), String> {
    let exe = std::env::current_exe().map_err(|e| format!("eigenes Programm: {e}"))?;
    let mut cmd = Command::new(exe);
    if plan.record {
        cmd.arg("broadcast-ui")
            .arg("--record")
            .arg(record_dir(plan));
    } else {
        cmd.arg("broadcast-ui");
    }
    let mut child = cmd
        .arg(&plan.radio)
        .arg("--link")
        .arg(link)
        .arg("--rate")
        .arg(plan.cfg.sample_rate.to_string())
        .arg("--seconds")
        .arg(format!("{seconds:.3}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("broadcast-ui: {e}"))?;
    // Je Kind ein eigenes Signal: Das der ersten Oberfläche gilt nicht für die neue.
    let ready = Arc::new(OnceLock::new());
    if let Some(out) = child.stdout.take() {
        let ready = Arc::clone(&ready);
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(ms) = line.strip_prefix(READY_PREFIX) {
                    let _ = ready.set(ms.parse().unwrap_or(0));
                }
                if let Some(c) = UiCounts::parse(&line)
                    && let Ok(mut g) = counts.lock()
                {
                    *g = UiCounts {
                        late: base.late + c.late,
                        dropped: base.dropped + c.dropped,
                        holds: base.holds + c.holds,
                        frames: base.frames + c.frames,
                    };
                }
            }
        });
    }
    Ok((child, ready))
}

/// Wartet, bis die Oberfläche „bereit“ meldet, und liefert ihre Messdauer. `None`, wenn sie
/// vorher endet oder [`READY_LIMIT`] verstreicht.
fn wait_ready(child: &mut Child, ready: &OnceLock<u64>) -> Option<u64> {
    wait_until(READY_LIMIT, || {
        ready.get().is_some() || !matches!(child.try_wait(), Ok(None))
    });
    ready.get().copied()
}

fn wait_until(limit: Duration, mut ok: impl FnMut() -> bool) -> Option<Duration> {
    let t0 = Instant::now();
    while t0.elapsed() < limit {
        if ok() {
            return Some(t0.elapsed());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Dauertest: Sendeprozess im Thread, Oberfläche als Kindprozess, einmal Absturz.
pub fn cmd_broadcast_test(plan: &TestPlan) -> Result<Report, String> {
    plan.cfg.validate()?;
    woa_stream::Kennwort::from_file(&plan.cfg.password_file)?;
    std::fs::create_dir_all(&plan.data).map_err(|e| format!("{}: {e}", plan.data.display()))?;
    let status_path = status::status_path(&plan.data);
    let read_status = || status::read(&status_path).unwrap_or_default();

    let stop = Arc::new(AtomicBool::new(false));
    let daemon = {
        let (cfg, data, stop) = (plan.cfg.clone(), plan.data.clone(), Arc::clone(&stop));
        std::thread::Builder::new()
            .name("woa-streamd".into())
            .spawn(move || daemon::run(cfg, &data, stop))
            .map_err(|e| e.to_string())?
    };
    let link = link::link_path(&plan.data);
    if wait_until(Duration::from_secs(5), || link::is_alive(&link)).is_none() {
        stop.store(true, Ordering::Relaxed);
        let err = match daemon.join() {
            Ok(Err(e)) => e,
            _ => "Sendeprozess startet nicht".into(),
        };
        return Err(err);
    }

    let mut report = Report {
        seconds_planned: plan.seconds,
        server: plan.cfg.label(),
        ..Report::default()
    };
    let counts = Arc::new(Mutex::new(UiCounts::default()));
    let (mut child, ready) = spawn_ui(
        plan,
        &link,
        plan.seconds,
        Arc::clone(&counts),
        UiCounts::default(),
    )?;
    report.measure_ms = wait_ready(&mut child, &ready);
    // Sendezeit wie die Oberfläche: ab „bereit“.
    let start = Instant::now();
    let connected = wait_until(plan.connect_limit, || {
        let s = read_status();
        s.connected && s.ui_connected && !s.emergency
    });
    if connected.is_none() {
        let s = read_status();
        let why = s.last_error.unwrap_or_else(|| {
            if s.connected {
                "Oberfläche sendet nicht".into()
            } else {
                s.connection.clone()
            }
        });
        report
            .problems
            .push(format!("Sendung kam nicht zustande: {why}"));
    }

    let peak_reconnects = AtomicU64::new(0);
    let mut killed = plan.kill_ui_at.is_none();
    let mut next_line = Instant::now() + Duration::from_secs(60);
    // Seit wann die neu gestartete Oberfläche bereit ist, solange sie nicht übernommen hat.
    let mut awaiting_handback: Option<Instant> = None;
    loop {
        if let Some(since) = awaiting_handback {
            let s = read_status();
            if s.ui_connected && !s.emergency {
                awaiting_handback = None;
                let d = since.elapsed();
                report.handback_ms = Some(d.as_millis() as u64);
                if d > plan.handback_limit {
                    report.problems.push(format!(
                        "Oberfläche hat erst nach {} ms übernommen",
                        d.as_millis()
                    ));
                }
            }
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        let elapsed = start.elapsed().as_secs_f64();
        if !killed && plan.kill_ui_at.is_some_and(|t| elapsed >= t) {
            killed = true;
            report.ui_killed = true;
            let base = counts.lock().map(|g| *g).unwrap_or_default();
            let _ = child.kill();
            let _ = child.wait();
            match wait_until(Duration::from_secs(5), || read_status().emergency) {
                Some(d) => {
                    report.failover_ms = Some(d.as_millis() as u64);
                    if d > FAILOVER_LIMIT {
                        report
                            .problems
                            .push(format!("Notfall-Playlist erst nach {} ms", d.as_millis()));
                    }
                }
                None => report
                    .problems
                    .push("Notfall-Playlist hat nicht übernommen".into()),
            }
            let rest = (plan.seconds - start.elapsed().as_secs_f64()).max(1.0);
            let (new_child, ready) = spawn_ui(plan, &link, rest, Arc::clone(&counts), base)?;
            child = new_child;
            report.restart_measure_ms = wait_ready(&mut child, &ready);
            awaiting_handback = Some(Instant::now());
        }
        let s = read_status();
        peak_reconnects.fetch_max(u64::from(s.reconnects), Ordering::Relaxed);
        if Instant::now() >= next_line {
            next_line += Duration::from_secs(60);
            let c = counts.lock().map(|g| *g).unwrap_or_default();
            println!(
                "broadcast-test: {} von {} · {} · zu spät {} · verloren {} · Puffer leer {} · gestanden {} · gekürzt {} · neu verbunden {}",
                woa_stream::status::clock(start.elapsed().as_secs()),
                woa_stream::status::clock(plan.seconds as u64),
                s.source,
                c.late,
                c.dropped,
                s.live_underruns,
                s.stalls,
                s.live_trims,
                s.reconnects
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if awaiting_handback.is_some() {
        report
            .problems
            .push("Oberfläche hat nach dem Neustart nicht übernommen".into());
    }
    report.seconds_run = start.elapsed().as_secs_f64();
    // Ein letzter Status, dann Sendeprozess beenden.
    std::thread::sleep(Duration::from_millis(400));
    let s: StreamStatus = read_status();
    stop.store(true, Ordering::Relaxed);
    match daemon.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => report.problems.push(format!("Sendeprozess: {e}")),
        Err(_) => report.problems.push("Sendeprozess abgestürzt".into()),
    }
    let c = counts.lock().map(|g| *g).unwrap_or_default();
    report.late_blocks = c.late;
    report.stream_dropped = c.dropped;
    report.holds = c.holds;
    if c.holds > 0 {
        report
            .problems
            .push(format!("{}-mal still, nächster Titel lud noch", c.holds));
    }
    report.live_underruns = u64::from(s.live_underruns);
    // Der letzte Stand nach dem Ende: Hing die Platte, war der vorige veraltet.
    let last = read_status();
    report.stalls = u64::from(last.stalls);
    report.live_trims = u64::from(last.live_trims);
    if report.stalls + report.live_trims > 0 {
        report.problems.push(format!(
            "Sendeprozess stand {}-mal, Puffer {}-mal gekürzt",
            report.stalls, report.live_trims
        ));
    }
    report.reconnects = s
        .reconnects
        .max(peak_reconnects.load(Ordering::Relaxed) as u32);
    report.bytes_sent = s.bytes_sent;
    if c.late > 0 {
        report
            .problems
            .push(format!("{} Blöcke zu spät (Aussetzer)", c.late));
    }
    if c.dropped > 0 {
        report
            .problems
            .push(format!("{} Samples nicht an den Sendeprozess", c.dropped));
    }
    if report.live_underruns > 0 {
        report.problems.push(format!(
            "Sendeprozess {}-mal ohne Sendemix im Puffer",
            report.live_underruns
        ));
    }
    if report.reconnects > 0 {
        report.problems.push(format!(
            "{} Verbindungsabbrüche zum Server",
            report.reconnects
        ));
    }
    if plan.record {
        // Beim harten Ende fehlen bis zu 5 s in der Datei und bis zu 5 s in der Zählung.
        let slack = if report.ui_killed { 10.0 } else { 1.0 };
        let sent = c.frames as f64 / f64::from(plan.cfg.sample_rate.max(1));
        match recorded_seconds(&record_dir(plan)) {
            Ok(s) => {
                report.recorded_seconds = Some(s);
                if s + slack < sent {
                    report
                        .problems
                        .push(format!("Mitschnitt {s:.1} s von {sent:.1} s gesendet"));
                }
            }
            Err(e) => report.problems.push(format!("Mitschnitt: {e}")),
        }
    }
    report.passed = report.problems.is_empty();
    if let Some(p) = &plan.report {
        let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        std::fs::write(p, text).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Jeder belegte Cart kommt dran, und der Satz wechselt dabei.
    #[test]
    fn cart_places_walk_through_the_sets() {
        let cart = |n: &str| Some(woa_radio::CartEntry::new(n));
        let mut show = RadioShow::default();
        assert!(cart_places(&show).is_empty());
        show.cart_sets = woa_radio::cart_sets::default_sets();
        show.cart_set = 1;
        show.carts = vec![cart("b0"), None, cart("b2")];
        show.cart_sets[0].carts = vec![cart("a0"), cart("a1")];
        assert_eq!(cart_places(&show), [(0, 0), (1, 0), (0, 1), (1, 2)]);
    }

    #[test]
    fn parses_ui_lines() {
        let c = UiCounts {
            late: 2,
            dropped: 0,
            holds: 1,
            frames: 4096,
        };
        assert_eq!(UiCounts::parse(&c.line()), Some(c));
        assert_eq!(UiCounts::parse("sonst etwas"), None);
    }
}
