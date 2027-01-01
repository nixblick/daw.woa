//! Kern von `woa-streamd`: nimmt den Sendemix der Oberfläche an, spielt nach
//! `silence_seconds` ohne Ton selbst die Notfall-Playlist, kodiert MP3 und schickt es
//! über den [`Uplink`] an den Server.
//!
//! woa-streamd ist der Takt der Sendung: Er gibt Audio im Wanduhr-Takt aus (Blöcke zu
//! 20 ms). Der Sendemix der Oberfläche läuft über einen kleinen Puffer mit Vorlauf; läuft
//! er leer, wird mit Stille aufgefüllt, wird er zu voll (Uhren driften), wird gekürzt.
//! Wechsel zwischen Sendemix und Notfall-Playlist werden über 1 s überblendet.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use woa_guests::resample::StreamResampler;
use woa_radio::audio::{Stereo, is_supported};
use woa_radio::preload::{Poll, Preloader};

use crate::config::StreamConfig;
use crate::gap::{Gap, GapWatch, free_memory_mb};
use crate::health::{DiskWait, HealthWatch, Levels};
use crate::jitter::LiveBuffer;
use crate::kennwort::Kennwort;
use crate::link::{
    HANDSHAKE, KIND_AUDIO, KIND_STOP, KIND_TITLE, LinkInfo, LocalListener, LocalStream, MAX_FRAME,
    decode_audio, is_alive, link_path, read_frame_patient, read_hello,
};
use crate::mp3::Mp3Encoder;
use crate::status::{self, StreamStatus};
use crate::uplink::{Phase, Uplink};

/// Unter diesem Pegel gilt der Sendemix als Stille (≈ −80 dBFS).
const SILENCE: f32 = 1e-4;
/// Überblendzeit Sendemix ↔ Notfall-Playlist.
const FADE_SECONDS: f32 = 1.0;
/// Unterläufe und Kürzungen höchstens so oft ins Log.
const JITTER_LOG_EVERY: Duration = Duration::from_secs(10);
const BLOCK_MS: u32 = 20;
const STATUS_EVERY: Duration = Duration::from_millis(250);
/// Höchstens so viele lokale Verbindungen gleichzeitig vor der Anmeldung. Kommt eine
/// weitere, wird die älteste wartende geschlossen (nicht die neue), damit stumme
/// Verbindungen die echte Oberfläche nicht aussperren.
const MAX_PENDING: usize = 4;

/// Was die Oberfläche geschickt hat.
struct Inbox {
    live: LiveBuffer,
    last_sound: Option<Instant>,
    ui_connected: bool,
    title: Option<String>,
    generation: u64,
}

impl Inbox {
    fn new(rate: u32) -> Self {
        Self {
            live: LiveBuffer::new(rate),
            last_sound: None,
            ui_connected: false,
            title: None,
            generation: 0,
        }
    }
}

/// So viele Sekunden vor dem Ende eines Notfall-Titels lädt der nächste.
const NEXT_AHEAD_SECONDS: usize = 30;

/// Notfall-Playlist: Dateien der Reihe nach, endlos. Gelesen wird in einem eigenen Thread: Eine
/// lange Datei hielte sonst den Sende-Takt an und die Hörer bekämen gar nichts.
pub struct Emergency {
    files: Vec<PathBuf>,
    loader: Preloader,
    rate: u32,
    idx: usize,
    cur: Option<Arc<Stereo>>,
    /// Hält das Nächste von `cur` im Arbeitsspeicher, auch solange kein Notfall ist.
    warm: EmergencyWarm,
    /// Datei von `cur` und die Nummer ihres Ladens (fürs Sendeprotokoll).
    cur_path: PathBuf,
    loads: u64,
    pos: usize,
    title: String,
    failed_round: usize,
    pause_until: Option<Instant>,
}

/// Titel und Abspielstelle (Frames).
type WarmItem = (Arc<Stereo>, usize);

/// Fasst den Notfall-Titel in einem eigenen Thread regelmäßig an ([`woa_radio::warm`]). Er liegt
/// sonst stundenlang unberührt, wird ausgelagert und stockt genau dann, wenn er einspringen soll.
struct EmergencyWarm {
    /// Der Sende-Takt hält die Sperre nur zum Eintragen, der Thread nur zum
    /// Abholen.
    slot: Arc<Mutex<Option<WarmItem>>>,
    stop: Arc<AtomicBool>,
}

impl EmergencyWarm {
    fn spawn(rate: u32) -> Self {
        let slot: Arc<Mutex<Option<WarmItem>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let spawned = {
            let (slot, stop) = (Arc::clone(&slot), Arc::clone(&stop));
            let frames = woa_radio::warm::AHEAD_SECONDS * rate as usize;
            std::thread::Builder::new()
                .name("woa-streamd-warm".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let item = slot.lock().ok().and_then(|g| g.clone());
                        if let Some((buf, pos)) = item {
                            woa_radio::warm::touch(&buf, pos, frames);
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                })
        };
        if let Err(e) = spawned {
            tracing::warn!(art = "radio.streamd.thread_failed", error = %e, "warm thread failed");
        }
        Self { slot, stop }
    }

    fn set(&self, cur: Option<&Arc<Stereo>>, pos: usize) {
        if let Ok(mut g) = self.slot.lock() {
            *g = cur.map(|c| (Arc::clone(c), pos));
        }
    }
}

impl Drop for EmergencyWarm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// So tief und so viele Dateien liest [`expand`] höchstens: Wer seine ganze Sammlung wählt, soll
/// nicht auf den Start der Sendung warten.
const FOLDER_DEPTH: usize = 8;
const FOLDER_FILES: usize = 5000;

/// Lesbare Dateien eines Ordners samt Unterordnern. Verknüpften Ordnern folgt es nicht (Kreise).
fn files_in(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for d in std::fs::read_dir(dir)?.filter_map(Result::ok) {
        if out.len() >= FOLDER_FILES {
            break;
        }
        let p = d.path();
        if d.file_type().is_ok_and(|t| t.is_dir()) {
            if depth < FOLDER_DEPTH
                && let Err(err) = files_in(&p, depth + 1, out)
            {
                tracing::warn!(art = "radio.streamd.emergency_folder", dir = %p.display(), error = %err, "notfall: unterordner unlesbar");
            }
        } else if p.is_file() && is_supported(&p) {
            out.push(p);
        }
    }
    Ok(())
}

/// Ordner werden zu ihren lesbaren Dateien samt Unterordnern (sortiert), Dateien bleiben.
pub fn expand(entries: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in entries {
        if e.is_dir() {
            let mut files = Vec::new();
            if let Err(err) = files_in(e, 0, &mut files) {
                tracing::warn!(art = "radio.streamd.emergency_folder", dir = %e.display(), error = %err, "notfall: ordner unlesbar");
            }
            files.sort();
            out.extend(files);
        } else if is_supported(e) {
            out.push(e.clone());
        } else {
            tracing::warn!(art = "radio.streamd.emergency_file", file = %e.display(), "notfall: format nicht lesbar, übersprungen");
        }
    }
    out
}

impl Emergency {
    pub fn new(entries: &[PathBuf], rate: u32) -> Self {
        let files = expand(entries);
        if files.is_empty() {
            tracing::warn!(
                art = "radio.streamd.emergency_empty",
                "notfall-playlist leer: bei Stille vom Pult wird Stille gesendet"
            );
        }
        let mut e = Self {
            files: Vec::new(),
            loader: Preloader::plain(rate.max(1)),
            rate,
            idx: 0,
            cur: None,
            warm: EmergencyWarm::spawn(rate),
            cur_path: PathBuf::new(),
            loads: 0,
            pos: 0,
            title: String::new(),
            failed_round: 0,
            pause_until: None,
        };
        e.set_files(files);
        e
    }

    /// Andere Liste; der erste Titel lädt sofort, damit er im Notfall bereitliegt.
    fn set_files(&mut self, files: Vec<PathBuf>) {
        self.files = files;
        self.idx = 0;
        self.cur = None;
        self.warm.set(None, 0);
        self.title.clear();
        self.failed_round = 0;
        self.pause_until = None;
        if let Some(p) = self.files.first() {
            self.loader.request(p);
        }
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// Die geladene Datei mit der Nummer ihres Ladens; `None`, solange nichts spielbar ist.
    pub fn current(&self) -> Option<(u64, &Path)> {
        self.cur
            .as_ref()
            .map(|_| (self.loads, self.cur_path.as_path()))
    }

    fn load_next(&mut self) {
        if self.files.is_empty() {
            return;
        }
        if let Some(t) = self.pause_until {
            if Instant::now() < t {
                return;
            }
            self.pause_until = None;
        }
        let path = self.files[self.idx % self.files.len()].clone();
        let loaded = match self.loader.take_loaded(&path) {
            Some(p) => Some(p.stereo),
            None => match self.loader.poll(&path) {
                Poll::Failed => {
                    self.loader.take_failed(&path);
                    None
                }
                Poll::Pending | Poll::Ready => return,
            },
        };
        self.idx = (self.idx + 1) % self.files.len();
        match loaded {
            Some(s) if s.frames() > 0 => {
                self.title = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.cur = Some(Arc::new(s));
                self.cur_path = path;
                self.loads += 1;
                self.pos = 0;
                self.failed_round = 0;
            }
            _ => {
                tracing::warn!(art = "radio.streamd.emergency_file", file = %path.display(), "notfall: datei nicht spielbar");
                self.failed_round += 1;
                if self.failed_round >= self.files.len() {
                    // Keine Datei spielbar: 10 s Stille, dann neu versuchen.
                    self.failed_round = 0;
                    self.pause_until = Some(Instant::now() + Duration::from_secs(10));
                }
            }
        }
    }

    /// Holt den ersten Titel fest in den Speicher, solange noch alles läuft: Fällt mit dem Ton
    /// auch das Laufwerk aus, ist er trotzdem da.
    fn prepare(&mut self) {
        if self.cur.is_none() {
            self.load_next();
            self.warm.set(self.cur.as_ref(), self.pos);
        }
    }

    /// Rechtzeitig vor dem Ende den nächsten Titel laden; ein unlesbarer wird gleich
    /// übersprungen, nicht erst, wenn er dran ist.
    fn look_ahead(&mut self) {
        let near = self.cur.as_ref().is_some_and(|c| {
            c.frames().saturating_sub(self.pos) < NEXT_AHEAD_SECONDS * self.rate as usize
        });
        if self.files.len() < 2 || !near || self.failed_round >= self.files.len() {
            return;
        }
        let next = self.files[self.idx % self.files.len()].clone();
        if !self.loader.is_ready(&next) && self.loader.poll(&next) == Poll::Failed {
            self.loader.take_failed(&next);
            tracing::warn!(art = "radio.streamd.emergency_file", file = %next.display(), "notfall: datei nicht spielbar");
            self.idx = (self.idx + 1) % self.files.len();
            self.failed_round += 1;
        }
    }

    /// Füllt `l`/`r` (Stille, wenn nichts spielbar ist).
    pub fn fill(&mut self, l: &mut [f32], r: &mut [f32]) {
        let n = l.len().min(r.len());
        let mut i = 0;
        let mut tries = 0;
        while i < n {
            let done = self.cur.as_ref().is_none_or(|c| self.pos >= c.frames());
            if done && self.files.len() == 1 && self.cur.as_ref().is_some_and(|c| c.frames() > 0) {
                // Eine einzige Datei: von vorn, ohne sie neu zu lesen.
                self.pos = 0;
                self.loads += 1;
            } else if done {
                let old = self.cur.take().filter(|c| c.frames() > 0);
                self.load_next();
                if self.cur.is_none() && old.is_some() {
                    // Der nächste ist nicht da (lädt noch, Laufwerk weg): lieber denselben noch
                    // einmal als Stille.
                    self.cur = old;
                    self.pos = 0;
                    self.loads += 1;
                }
                if self.cur.is_none() {
                    tries += 1;
                    if tries > self.files.len().max(1) {
                        break;
                    }
                    continue;
                }
            }
            if let Some(c) = self.cur.as_ref() {
                let k = (c.frames() - self.pos).min(n - i);
                l[i..i + k].copy_from_slice(&c.left[self.pos..self.pos + k]);
                r[i..i + k].copy_from_slice(&c.right[self.pos..self.pos + k]);
                self.pos += k;
                i += k;
            }
        }
        l[i..n].fill(0.0);
        r[i..n].fill(0.0);
        self.warm.set(self.cur.as_ref(), self.pos);
        self.look_ahead();
    }
}

/// Hält die fertige Mischung unter der Decke des Sendebusses (-1 dBFS). Die Oberfläche begrenzt
/// den Live-Ton schon; Titel der Notfall-Playlist kommen ungeregelt aus der Datei (#685).
fn limit_mix(lim: &mut woa_dsp::dynamics::Limiter, l: &mut [f32], r: &mut [f32]) {
    let c = lim.ceiling();
    for (a, b) in l.iter_mut().zip(r.iter_mut()) {
        let g = lim.gain(a.abs().max(b.abs()));
        *a = (*a * g).clamp(-c, c);
        *b = (*b * g).clamp(-c, c);
    }
}

/// Titel der Sende-Playlist als Ersatz für eine leere Notfall-Playlist, beginnend nach `last`
/// (dem zuletzt gesendeten Titel). Leer, wenn es keine lesbare Sendung gibt.
pub fn files_from_show(data_dir: &Path, last: Option<&str>) -> Vec<PathBuf> {
    let show = match woa_radio::RadioShow::load(&data_dir.join(woa_radio::RADIO_FILE)) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(art = "radio.streamd.show_unreadable", error = %e, "notfall: sendung nicht lesbar");
            return Vec::new();
        }
    };
    let mut music: Vec<_> = show.playlist.iter().filter(|e| e.voice.is_none()).collect();
    if let Some(k) = last.and_then(|t| music.iter().position(|e| e.title() == t)) {
        let n = music.len();
        music.rotate_left((k + 1) % n);
    }
    let files: Vec<PathBuf> = music.iter().map(|e| e.path.clone()).collect();
    expand(&files)
}

/// Was auf die Platte geht.
enum Paper {
    Status(Box<StreamStatus>),
    /// Schritt im Notfall-Protokoll (siehe `EmergencyLog::step`).
    Play {
        now: i64,
        file: Option<(u64, PathBuf)>,
        seconds: f64,
    },
}

/// Schreibt Status und Notfall-Protokoll in einem eigenen Thread. Bis 0.42.70 tat das der
/// Sende-Takt selbst, viermal je Sekunde: Stockte die Platte, stand der Ton.
struct Clerk {
    tx: Option<std::sync::mpsc::Sender<Paper>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Clerk {
    fn spawn(data_dir: &Path, air_log: bool, disk: DiskWait) -> Result<Self, String> {
        let (tx, rx) = std::sync::mpsc::channel::<Paper>();
        let path = status::status_path(data_dir);
        let mut log = air_log.then(|| woa_radio::airlog::EmergencyLog::new(data_dir));
        let thread = std::thread::Builder::new()
            .name("woa-streamd-disk".into())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    // Nach einem Hänger zählt nur der neueste Stand.
                    let mut newest = None;
                    for p in std::iter::once(first).chain(rx.try_iter()) {
                        match p {
                            Paper::Status(s) => newest = Some(s),
                            Paper::Play { now, file, seconds } => {
                                if let Some(log) = log.as_mut() {
                                    let file = file.as_ref().map(|(n, p)| (*n, p.as_path()));
                                    log.step(now, file, seconds);
                                }
                            }
                        }
                    }
                    let Some(s) = newest else { continue };
                    let t = Instant::now();
                    let written = status::write(&path, &s);
                    disk.note(t.elapsed());
                    if let Err(e) = written {
                        tracing::warn!(art = "radio.streamd.status_not_written", error = %e, "status not written");
                    }
                }
                if let Some(log) = log.as_mut() {
                    log.close();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    fn send(&self, p: Paper) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(p);
        }
    }
}

impl Drop for Clerk {
    /// Schreibt den Rest und schließt das Protokoll ab.
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// [`files_from_show`] in einem eigenen Thread: Der Sende-Takt wartet nicht auf die Platte.
fn read_show(
    data_dir: PathBuf,
    last: Option<String>,
) -> Option<std::sync::mpsc::Receiver<Vec<PathBuf>>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("woa-streamd-show".into())
        .spawn(move || {
            let _ = tx.send(files_from_show(&data_dir, last.as_deref()));
        });
    match spawned {
        Ok(_) => Some(rx),
        Err(e) => {
            tracing::warn!(art = "radio.streamd.show_unreadable", error = %e, "notfall: sendung nicht lesbar");
            None
        }
    }
}

/// Startet woa-streamd im aktuellen Thread und kehrt erst zurück, wenn die Sendung endet
/// (`Stop` von der Oberfläche oder `stop` von außen).
pub fn run(cfg: StreamConfig, data_dir: &Path, stop: Arc<AtomicBool>) -> Result<(), String> {
    let status_path = status::status_path(data_dir);
    let started = Instant::now();
    let fail = |msg: String| {
        let s = StreamStatus {
            updated_unix: crate::unix_now(),
            pid: std::process::id(),
            server: cfg.label(),
            connection: "beendet".into(),
            last_error: Some(msg.clone()),
            ..StreamStatus::default()
        };
        let _ = status::write(&status_path, &s);
        msg
    };
    cfg.validate().map_err(fail)?;
    let kw = Kennwort::load(&cfg, data_dir).map_err(fail)?;
    let link = link_path(data_dir);
    if is_alive(&link) {
        return Err(fail("woa-streamd läuft schon".into()));
    }

    let listener = LocalListener::bind(data_dir).map_err(|e| fail(e.to_string()))?;
    let token = crate::random_token();
    let info = listener
        .info(token.clone())
        .map_err(|e| fail(e.to_string()))?;
    info.write(&link)
        .map_err(|e| fail(format!("{}: {e}", link.display())))?;

    let rate = cfg.sample_rate;
    let inbox = Arc::new(Mutex::new(Inbox::new(rate)));
    {
        let inbox = Arc::clone(&inbox);
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("woa-streamd-accept".into())
            .spawn(move || accept(listener, token, rate, inbox, stop))
            .map_err(|e| fail(e.to_string()))?;
    }

    let mut enc = Mp3Encoder::new(rate, cfg.bitrate_kbps).map_err(fail)?;
    let uplink = Uplink::spawn(cfg.clone(), kw).map_err(fail)?;
    let mut emergency = Emergency::new(&cfg.emergency, rate);
    let disk = DiskWait::default();
    let clerk = Clerk::spawn(data_dir, cfg.air_log, disk.clone()).map_err(fail)?;
    let health = HealthWatch::spawn(disk);
    let mut levels = Levels::new(rate, Instant::now());
    let mut limiter =
        woa_dsp::dynamics::Limiter::new(woa_radio::dynamics::CEILING_DB, 0.08, rate as f32);
    let mut logged_play = false;
    tracing::info!(
        server = %cfg.label(),
        emergency_files = emergency.len(),
        "woa-streamd on air"
    );

    let block = (rate * BLOCK_MS / 1000) as usize;
    let fade_step = 1.0 / (FADE_SECONDS * rate as f32);
    let silence = Duration::from_secs_f64(cfg.silence_seconds.max(0.1));
    let (mut ll, mut lr) = (vec![0.0f32; block], vec![0.0f32; block]);
    let (mut el, mut er) = (vec![0.0f32; block], vec![0.0f32; block]);
    // Voll auf: Mit 0 begann jede Sendung mit einer Sekunde aus der Notfall-Playlist.
    let mut gain_live = 1.0f32;
    // Eigene Notfall-Playlist leer: Bei Stille vom Pult bleibt es still (Absicht: Sprechpause,
    // Playlist zu Ende). Nur wenn die Oberfläche weg ist, läuft die Sende-Playlist weiter, dann
    // bis wieder Ton vom Pult kommt.
    let own_list = !emergency.is_empty();
    let mut from_show = false;
    let mut show_files: Option<std::sync::mpsc::Receiver<Vec<PathBuf>>> = None;
    let mut last_title: Option<String> = None;
    let mut ui_seen = false;
    let mut produced: u64 = 0;
    let mut sent_title = String::new();
    let mut next_status = Instant::now();
    let mut live_now = false;
    let mut emergency_on = false;
    let mut emergency_since = Instant::now();
    let mut emergency_reason = "";
    let emergency_files = emergency.len() as u32;
    let (mut live_underruns, mut live_trims) = (0u32, 0u32);
    let mut logged = (0u32, 0u32);
    let mut stalls = 0u32;
    let mut gap_watch = GapWatch::default();
    let mut gap: Option<(Gap, Option<u64>)> = None;
    // Je Runde: Warten auf `inbox` und kodierte Blöcke, damit eine Pause ihren Schritt nennt.
    let (mut lock_wait, mut round_blocks) = (Duration::ZERO, 0u64);
    let mut round_cpu = None;
    let mut next_jitter_log = Instant::now();
    // Seit wann die Oberfläche fehlt (für Abmelden ohne Notfall-Playlist bzw. nach dem Zeitlimit).
    let mut ui_gone_since: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let cpu = woa_radio::process::thread_cpu();
        if let Some(g) = gap_watch.begin(now) {
            let free_mb = free_memory_mb();
            tracing::warn!(
                art = "radio.streamd.loop_gap",
                wert = g.ms,
                ms = g.ms,
                work_ms = g.work_ms,
                lock_ms = lock_wait.as_millis() as u64,
                blocks = round_blocks,
                free_mb,
                "stream loop gap"
            );
            tracing::info!(
                art = woa_radio::codes::STREAMD_GAP_LOCK_MS,
                wert = lock_wait.as_millis() as u64,
                "stream loop gap: waited for inbox"
            );
            tracing::info!(
                art = woa_radio::codes::STREAMD_GAP_BLOCKS,
                wert = round_blocks,
                "stream loop gap: blocks encoded"
            );
            if let Some(used) = cpu.zip(round_cpu).and_then(|(b, a)| b.checked_sub(a)) {
                tracing::info!(
                    art = woa_radio::codes::STREAMD_GAP_CPU_MS,
                    wert = used.as_millis() as u64,
                    "stream loop gap: own cpu time"
                );
            }
            if gap_watch.keep(g, now) {
                gap = Some((g, free_mb));
            }
        }
        (lock_wait, round_blocks) = (Duration::ZERO, 0);
        round_cpu = cpu;
        let due = (started.elapsed().as_secs_f64() * f64::from(rate)) as u64;
        let (caught, skipped) = catch_up(
            produced,
            due,
            lock_timed(&inbox, &mut lock_wait)
                .live
                .catch_up_frames(rate),
            block as u64,
        );
        if skipped > 0 {
            tracing::warn!(
                art = "radio.streamd.stalled",
                wert = skipped,
                blocks = skipped,
                "stream stalled, skipping backlog"
            );
            stalls = stalls.saturating_add(1);
            produced = caught;
            lock_timed(&inbox, &mut lock_wait).live.cut_to_target();
        }
        while produced + block as u64 <= due {
            // Sendemix holen.
            let (live_ok, ui_title) = {
                let mut ib = lock_timed(&inbox, &mut lock_wait);
                // Was noch im Puffer wartet, ist noch nicht gesendet: erst danach zählt die Stille.
                let wait = silence + Duration::from_millis(ib.live.millis(rate));
                let live_ok = ib
                    .last_sound
                    .map_or(started.elapsed() < silence, |t| t.elapsed() < wait);
                let connected = ib.ui_connected;
                ui_seen |= connected;
                match (connected, ui_gone_since) {
                    (true, _) => ui_gone_since = None,
                    (false, None) => ui_gone_since = Some(Instant::now()),
                    (false, Some(_)) => {}
                }
                if !live_ok && gain_live <= 0.0 {
                    ib.live.cut_to_start();
                }
                ib.live.pull(&mut ll, &mut lr, connected);
                live_underruns = ib.live.underruns;
                live_trims = ib.live.trims;
                if live_ok == emergency_on {
                    emergency_on = !live_ok;
                    if emergency_on {
                        let reason = if connected {
                            "silence"
                        } else {
                            "ui disconnected"
                        };
                        emergency_since = Instant::now();
                        emergency_reason = if connected {
                            "Stille vom Sendemix"
                        } else {
                            "Oberfläche getrennt"
                        };
                        // 1 = Stille vom Pult, 2 = Oberfläche weg.
                        let wert = if connected { 1 } else { 2 };
                        tracing::warn!(
                            art = "radio.streamd.emergency_on",
                            wert = wert,
                            reason,
                            "emergency on"
                        );
                    } else {
                        tracing::info!(
                            art = woa_radio::codes::STREAMD_EMERGENCY_OFF,
                            wert = emergency_since.elapsed().as_secs(),
                            "emergency off"
                        );
                    }
                }
                (live_ok, ib.title.clone())
            };
            live_now = live_ok;
            if own_list {
                emergency.prepare();
            } else if live_ok {
                if let Some(t) = ui_title.as_ref().filter(|t| !t.is_empty()) {
                    last_title = Some(t.clone());
                }
                if from_show && gain_live >= 1.0 {
                    // Beim nächsten Ausfall neu lesen, ab dem Titel, der dann lief.
                    from_show = false;
                    show_files = None;
                    emergency.set_files(Vec::new());
                }
            } else if !from_show
                && cfg.emergency_enabled
                && ui_seen
                && ui_gone_since.is_some_and(|t| t.elapsed() >= silence)
            {
                from_show = true;
                show_files = read_show(data_dir.to_path_buf(), last_title.clone());
            }
            if let Some(files) = show_files.as_ref().and_then(|rx| rx.try_recv().ok()) {
                tracing::warn!(
                    art = "radio.streamd.emergency_from_show",
                    files = files.len(),
                    "notfall-playlist leer, nehme die sende-playlist"
                );
                show_files = None;
                emergency.set_files(files);
            }
            let stay_silent = !own_list && !from_show;
            let target = if live_ok { 1.0 } else { 0.0 };
            if (gain_live < 1.0 || !live_ok) && !stay_silent {
                emergency.fill(&mut el, &mut er);
            } else {
                el.fill(0.0);
                er.fill(0.0);
            }
            // Sendeprotokoll (#633): was aus der Notfall-Playlist auf Sendung geht.
            let play = emergency.current().filter(|_| !live_ok && !stay_silent);
            if cfg.air_log && (play.is_some() || logged_play) {
                logged_play = play.is_some();
                clerk.send(Paper::Play {
                    now: crate::unix_now() as i64,
                    file: play.map(|(n, p)| (n, p.to_path_buf())),
                    seconds: block as f64 / f64::from(rate),
                });
            }
            for i in 0..block {
                if gain_live < target {
                    gain_live = (gain_live + fade_step).min(1.0);
                } else if gain_live > target {
                    gain_live = (gain_live - fade_step).max(0.0);
                }
                let g = gain_live;
                ll[i] = ll[i] * g + el[i] * (1.0 - g);
                lr[i] = lr[i] * g + er[i] * (1.0 - g);
            }
            limit_mix(&mut limiter, &mut ll, &mut lr);
            levels.push(&ll, &lr);
            match enc.encode(&ll, &lr) {
                Ok(bytes) => uplink.send(bytes),
                Err(e) => {
                    tracing::warn!(art = "radio.streamd.encode_failed", error = %e, "encode failed")
                }
            }
            produced += block as u64;
            round_blocks += 1;

            let title = if live_ok {
                live_title(ui_title, &cfg.name)
            } else if stay_silent || emergency.title().is_empty() {
                cfg.name.clone()
            } else {
                emergency.title().to_string()
            };
            if title != sent_title {
                uplink.set_title(&title);
                sent_title = title;
            }
        }

        if sign_off_without_ui(
            cfg.emergency_enabled,
            cfg.emergency_max_minutes,
            ui_gone_since.map(|t| t.elapsed()),
            // Am Anfang braucht die Oberfläche einen Moment, bis sie verbunden ist.
            if ui_seen {
                silence
            } else {
                silence.max(Duration::from_secs(5))
            },
        ) {
            tracing::warn!(
                art = "radio.streamd.signed_off_without_ui",
                enabled = cfg.emergency_enabled,
                max_minutes = cfg.emergency_max_minutes,
                "no ui, notfall-playlist ends, signing off"
            );
            break;
        }
        if (live_underruns, live_trims) != logged && Instant::now() >= next_jitter_log {
            next_jitter_log = Instant::now() + JITTER_LOG_EVERY;
            let level_ms = lock_timed(&inbox, &mut lock_wait).live.millis(rate);
            tracing::warn!(
                art = "radio.streamd.buffer_gap",
                wert = u64::from(live_underruns - logged.0) + u64::from(live_trims - logged.1),
                underruns = live_underruns - logged.0,
                trims = live_trims - logged.1,
                total_underruns = live_underruns,
                level_ms,
                "sendemix buffer gap"
            );
            logged = (live_underruns, live_trims);
        }
        if Instant::now() >= next_status {
            next_status = Instant::now() + STATUS_EVERY;
            let ui = lock_timed(&inbox, &mut lock_wait).ui_connected;
            let mut s = build_status(&cfg, &uplink, started, live_now, ui, &sent_title, "");
            s.live_underruns = live_underruns;
            s.live_trims = live_trims;
            s.stalls = stalls;
            put_gap(&mut s, gap_watch.count, gap);
            s.emergency_files = if from_show {
                emergency.len() as u32
            } else {
                emergency_files
            };
            if emergency_on {
                let secs = emergency_since.elapsed().as_secs();
                s.emergency_seconds = secs;
                s.emergency_reason = format!("{emergency_reason} seit {secs} s");
            }
            clerk.send(Paper::Status(Box::new(s)));
        }
        levels.report(Instant::now(), false);
        gap_watch.rest(Instant::now());
        std::thread::sleep(Duration::from_millis(5));
    }

    levels.report(Instant::now(), true);
    drop(health);
    if let Ok(bytes) = enc.flush() {
        uplink.send(bytes);
    }
    let mut s = build_status(&cfg, &uplink, started, false, false, &sent_title, "beendet");
    s.live_underruns = live_underruns;
    s.live_trims = live_trims;
    s.stalls = stalls;
    put_gap(&mut s, gap_watch.count, gap);
    if logged_play {
        // Laufenden Notfall-Titel jetzt abschließen: Das Abmelden kann bei gestörter Leitung so
        // lange dauern, dass die Oberfläche den Prozess vorher beendet.
        clerk.send(Paper::Play {
            now: crate::unix_now() as i64,
            file: None,
            seconds: 0.0,
        });
    }
    drop(uplink);
    drop(clerk);
    // Nur die eigenen Dateien löschen, nie die eines Nachfolgers (#367). Socket zuerst:
    // Wer auf das Verschwinden der Link-Datei wartet, startet danach gleich neu.
    if LinkInfo::read(&link).is_none_or(|i| i.token == info.token) {
        if !info.socket.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&info.socket);
        }
        let _ = std::fs::remove_file(&link);
    }
    let _ = status::write(&status_path, &s);
    tracing::info!("woa-streamd off air");
    Ok(())
}

/// Ob woa-streamd sich abmeldet, weil die Oberfläche seit `gone` fehlt: sofort (nach der
/// Stille-Frist `grace`), wenn die Notfall-Playlist aus ist; sonst nach `max_minutes`
/// (0 = nie). Stille bei verbundener Oberfläche (`gone == None`) beendet nichts.
pub fn sign_off_without_ui(
    enabled: bool,
    max_minutes: u32,
    gone: Option<Duration>,
    grace: Duration,
) -> bool {
    let Some(gone) = gone else {
        return false;
    };
    if !enabled {
        return gone >= grace;
    }
    max_minutes > 0 && gone >= Duration::from_secs(u64::from(max_minutes) * 60)
}

fn build_status(
    cfg: &StreamConfig,
    uplink: &Uplink,
    started: Instant,
    live: bool,
    ui: bool,
    title: &str,
    connection: &str,
) -> StreamStatus {
    let u = uplink.state();
    let connection = if connection.is_empty() {
        match u.phase {
            Phase::Connecting => "verbinde",
            Phase::Connected => "verbunden",
            Phase::Reconnecting => "verbinde neu",
        }
    } else {
        connection
    };
    StreamStatus {
        updated_unix: crate::unix_now(),
        pid: std::process::id(),
        server: cfg.label(),
        connection: connection.to_string(),
        connected: u.phase == Phase::Connected,
        source: if live { "Sendemix" } else { "Notfall-Playlist" }.to_string(),
        emergency: !live,
        ui_connected: ui,
        listeners: u.listeners,
        listeners_peak: u.listeners_peak,
        listeners_unique: u.listeners_unique,
        bitrate_kbps: cfg.bitrate_kbps,
        sample_rate: cfg.sample_rate,
        connected_seconds: u.connected_since.map_or(0, |t| t.elapsed().as_secs()),
        on_air_seconds: started.elapsed().as_secs(),
        title: title.to_string(),
        last_error: u.last_error,
        reconnects: u.reconnects,
        retry_in_seconds: u
            .retry_at
            .map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
        bytes_sent: u.bytes_sent,
        bytes_dropped: u.bytes_dropped,
        live_underruns: 0,
        live_trims: 0,
        stalls: 0,
        gaps: 0,
        gap_ms: 0,
        gap_work_ms: 0,
        gap_free_mb: None,
        emergency_reason: String::new(),
        emergency_seconds: 0,
        emergency_files: 0,
    }
}

type Pending = Mutex<std::collections::VecDeque<(u64, LocalStream)>>;

fn accept(
    listener: LocalListener,
    token: String,
    rate: u32,
    inbox: Arc<Mutex<Inbox>>,
    stop: Arc<AtomicBool>,
) {
    let pending: Arc<Pending> = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let mut next_id = 0u64;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok(s) => {
                next_id += 1;
                let id = next_id;
                let Ok(handle) = s.try_clone() else {
                    continue;
                };
                {
                    let mut p = match pending.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    while p.len() >= MAX_PENDING {
                        if let Some((_, old)) = p.pop_front() {
                            old.shutdown();
                        }
                    }
                    p.push_back((id, handle));
                }
                let (token, inbox, stop, p) = (
                    token.clone(),
                    Arc::clone(&inbox),
                    Arc::clone(&stop),
                    Arc::clone(&pending),
                );
                let spawned = std::thread::Builder::new()
                    .name("woa-streamd-ui".into())
                    .spawn(move || serve(s, id, &token, rate, &inbox, &stop, &p));
                if let Err(e) = spawned {
                    tracing::warn!(art = "radio.streamd.thread_failed", error = %e, "ui thread failed");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                tracing::warn!(art = "radio.streamd.accept_failed", error = %e, "accept failed");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    // Die Socket-Datei räumt `run` ab, nur solange sie noch uns gehört (#367).
    drop(listener);
}

fn lock(inbox: &Mutex<Inbox>) -> std::sync::MutexGuard<'_, Inbox> {
    match inbox.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// Wie [`lock`], zählt die Wartezeit auf `waited`.
fn lock_timed<'a>(
    inbox: &'a Mutex<Inbox>,
    waited: &mut Duration,
) -> std::sync::MutexGuard<'a, Inbox> {
    let t = Instant::now();
    let guard = lock(inbox);
    *waited += t.elapsed();
    guard
}

/// Eine Verbindung der Oberfläche. Nach gültigem `Hello` löst sie jede ältere ab, es gibt
/// also höchstens eine aktive Oberfläche.
fn serve(
    mut s: LocalStream,
    id: u64,
    token: &str,
    out_rate: u32,
    inbox: &Mutex<Inbox>,
    stop: &AtomicBool,
    pending: &Pending,
) {
    let _ = s.set_nonblocking(false);
    let hello = read_hello(&mut s, token, Instant::now() + HANDSHAKE);
    // Atomar aus „wartend“ nehmen: Unter derselben Sperre, unter der `accept` verdrängt.
    // War die Verbindung schon verdrängt, gilt sie nicht; danach kann sie es nicht mehr werden.
    let still_pending = {
        let mut p = match pending.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let before = p.len();
        p.retain(|(i, _)| *i != id);
        p.len() != before
    };
    let Some(in_rate) = hello.filter(|_| still_pending) else {
        return; // Prüfverbindung, Frist vorbei oder falsches Token.
    };
    let mut buf = Vec::new();
    if !(8_000..=384_000).contains(&in_rate) {
        tracing::warn!(
            art = "radio.streamd.bad_rate",
            wert = in_rate,
            rate = in_rate,
            "ui link: bad rate"
        );
        return;
    }
    let my_gen = {
        let mut ib = lock(inbox);
        ib.generation += 1;
        ib.ui_connected = true;
        // Puffer nicht leeren: Nach kurzem Abriss geht der Sendemix nahtlos weiter.
        ib.generation
    };
    tracing::info!("ui connected");
    let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
    let mut samples = Vec::new();
    // Ein Resampler je Verbindung: Phase und letzter Frame bleiben über Häppchen erhalten.
    let mut rs = StreamResampler::new(in_rate, out_rate);
    let mut resampled = Vec::new();
    // Auch eine abgelöste Verbindung liest ihren Rest noch: ein `Stop` darin gilt (#367,
    // sonst verdrängte das Hello der nächsten Sendung das `Stop` der vorigen).
    while !stop.load(Ordering::Relaxed) {
        let go_on = || !stop.load(Ordering::Relaxed);
        match read_frame_patient(&mut s, &mut buf, MAX_FRAME, &go_on) {
            Ok(KIND_AUDIO) => {
                decode_audio(&buf, &mut samples);
                let loud = samples.iter().any(|x| x.abs() > SILENCE);
                // Umrechnen ohne Sperre: der Sende-Takt wartet sonst darauf.
                resampled.clear();
                rs.process(&samples, &mut resampled);
                let mut ib = lock(inbox);
                if ib.generation != my_gen {
                    break;
                }
                if loud {
                    ib.last_sound = Some(Instant::now());
                }
                ib.live.push(&resampled);
            }
            Ok(KIND_TITLE) => {
                let mut ib = lock(inbox);
                if ib.generation != my_gen {
                    break;
                }
                ib.title = Some(String::from_utf8_lossy(&buf).into_owned());
            }
            Ok(KIND_STOP) => {
                tracing::info!("stop from ui");
                stop.store(true, Ordering::Relaxed);
                break;
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if lock(inbox).generation != my_gen {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let mut ib = lock(inbox);
    if ib.generation == my_gen {
        ib.ui_connected = false;
        tracing::info!("ui disconnected");
    }
}

/// Titel für die Hörer. Kein Titel (Mikrofon, Cart ohne Namen) heißt Sendername: Einen leeren
/// lehnt der Server ab, und die Hörer sähen weiter den vorigen (31.12.2026: 49 von 125).
fn live_title(ui: Option<String>, name: &str) -> String {
    ui.filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| name.to_string())
}

fn put_gap(s: &mut StreamStatus, count: u32, gap: Option<(Gap, Option<u64>)>) {
    s.gaps = count;
    if let Some((g, free_mb)) = gap {
        s.gap_ms = g.ms;
        s.gap_work_ms = g.work_ms;
        s.gap_free_mb = free_mb;
    }
}

/// Begrenzt das Aufholen nach einem Stillstand auf höchstens `max_behind` Frames:
/// liegt `due` weiter voraus, wird `produced` in ganzen Blöcken vorgezogen.
/// Gibt den neuen Stand und die Zahl übersprungener Blöcke zurück.
fn catch_up(produced: u64, due: u64, max_behind: u64, block: u64) -> (u64, u64) {
    let behind = due.saturating_sub(produced);
    if block == 0 || behind <= max_behind {
        return (produced, 0);
    }
    let skipped = (behind - block) / block;
    (produced + skipped * block, skipped)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_send_mix_never_exceeds_the_ceiling() {
        // Notfall-Titel kommen ungeregelt aus der Datei (Spitzen über 0 dBFS).
        let mut lim =
            woa_dsp::dynamics::Limiter::new(woa_radio::dynamics::CEILING_DB, 0.08, 44_100.0);
        let mut l: Vec<f32> = (0..4410)
            .map(|i| if i % 2 == 0 { 1.147 } else { -1.05 })
            .collect();
        let mut r = l.clone();
        super::limit_mix(&mut lim, &mut l, &mut r);
        let c = lim.ceiling();
        assert!(l.iter().chain(&r).all(|x| x.abs() <= c + 1e-6));
    }

    use super::*;

    #[test]
    fn notfall_ends_after_limit_or_at_once_when_off() {
        let g = Duration::from_secs(2);
        let m = |x: u64| Some(Duration::from_secs(x * 60));
        // Oberfläche da (nur Stille): nie abmelden.
        assert!(!sign_off_without_ui(true, 30, None, g));
        assert!(!sign_off_without_ui(false, 30, None, g));
        // An, 30 min: bis dahin Notfall-Playlist, dann abmelden.
        assert!(!sign_off_without_ui(true, 30, m(29), g));
        assert!(sign_off_without_ui(true, 30, m(30), g));
        // 0 = ohne Grenze (bisheriges Verhalten).
        assert!(!sign_off_without_ui(true, 0, m(600), g));
        // Aus: nach der Stille-Frist sofort.
        assert!(!sign_off_without_ui(
            false,
            30,
            Some(Duration::from_secs(1)),
            g
        ));
        assert!(sign_off_without_ui(false, 30, Some(g), g));
    }

    #[test]
    fn catch_up_caps_backlog() {
        assert_eq!(catch_up(0, 48_000, 48_000, 960), (0, 0));
        let (p, n) = catch_up(0, 48_000 * 600, 48_000, 960);
        assert!(n > 0);
        let rest = 48_000 * 600 - p;
        assert!((960..2 * 960).contains(&rest), "rest {rest}");
        assert_eq!(p % 960, 0);
    }

    #[test]
    fn resample_per_connection_keeps_frame_balance() {
        // 60 s 48 kHz in wechselnd langen Häppchen (~20 ms) nach 44,1 kHz.
        let mut rs = StreamResampler::new(48_000, 44_100);
        let (mut fed, mut out, mut buf) = (0usize, 0usize, Vec::new());
        let mut k = 0usize;
        while fed < 48_000 * 60 {
            let n = (960 + (k * 37) % 61 - 30).min(48_000 * 60 - fed);
            k += 1;
            let chunk: Vec<f32> = (0..n)
                .flat_map(|i| {
                    let v = ((fed + i) as f32 * 0.01).sin();
                    [v, v]
                })
                .collect();
            buf.clear();
            rs.process(&chunk, &mut buf);
            out += buf.len() / 2;
            fed += n;
        }
        let want = 44_100 * 60;
        assert!(out.abs_diff(want) <= 1, "out {out} want {want}");
    }

    fn write_tone(p: &Path, seconds: u32) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(p, spec).unwrap();
        for _ in 0..44_100 * 2 * seconds {
            w.write_sample(0.25f32).unwrap();
        }
        w.finalize().unwrap();
    }

    /// Wartet, bis der Hintergrund-Thread den nächsten Titel gelesen hat.
    fn wait_ready(e: &mut Emergency) {
        let next = e.files[e.idx].clone();
        let t0 = Instant::now();
        while e.loader.poll(&next) == Poll::Pending {
            assert!(t0.elapsed().as_secs() < 60, "nie geladen");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Solange ein Titel lädt, kommt Stille, und zwar sofort: Der Sende-Takt liest nie selbst.
    #[test]
    fn a_loading_title_never_holds_the_clock() {
        let tmp = tempfile::tempdir().unwrap();
        for n in ["a.wav", "b.wav"] {
            write_tone(&tmp.path().join(n), 2);
        }
        let before = woa_radio::audio::loads_on_this_thread();
        let mut e = Emergency::new(&[tmp.path().to_path_buf()], 44_100);
        let (mut a, mut b) = (vec![0.0; 882], vec![0.0; 882]);
        for want in ["a", "b", "a"] {
            wait_ready(&mut e);
            while e.title() != want || e.cur.is_none() {
                e.fill(&mut a, &mut b);
            }
        }
        assert_eq!(woa_radio::audio::loads_on_this_thread(), before);
    }

    /// Notfall-Dateien auf einem Stick, der mit dem Ton ausfällt: Der erste Titel liegt schon im
    /// Speicher.
    #[test]
    fn the_first_title_plays_even_if_the_drive_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.wav");
        write_tone(&p, 2);
        let mut e = Emergency::new(std::slice::from_ref(&p), 44_100);
        let t0 = Instant::now();
        while e.cur.is_none() {
            assert!(t0.elapsed().as_secs() < 60, "nie geladen");
            e.prepare();
            std::thread::sleep(Duration::from_millis(2));
        }
        std::fs::remove_file(&p).unwrap();
        e.files.push(tmp.path().join("auch-weg.wav"));
        let (mut l, mut r) = (vec![0.0; 882], vec![0.0; 882]);
        // Länger als die 2 s des Titels: Er läuft weiter, es wird nie still.
        for _ in 0..250 {
            e.fill(&mut l, &mut r);
            assert!(l.iter().all(|v| *v > 0.2));
        }
    }

    /// Der übernächste Titel lädt schon während des laufenden, wenn der nächste kaputt ist.
    #[test]
    fn a_broken_next_title_is_skipped_ahead_of_time() {
        let tmp = tempfile::tempdir().unwrap();
        write_tone(&tmp.path().join("a.wav"), 25);
        std::fs::write(tmp.path().join("b.wav"), b"kaputt").unwrap();
        write_tone(&tmp.path().join("c.wav"), 2);
        let mut e = Emergency::new(&[tmp.path().to_path_buf()], 44_100);
        let c = tmp.path().join("c.wav");
        let (mut l, mut r) = (vec![0.0; 8], vec![0.0; 8]);
        let t0 = Instant::now();
        while !e.loader.is_ready(&c) {
            assert!(t0.elapsed().as_secs() < 60, "nie vorgeladen");
            e.fill(&mut l, &mut r);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(e.title(), "a");
    }

    #[test]
    fn an_empty_list_falls_back_to_the_show_after_the_last_title() {
        let tmp = tempfile::tempdir().unwrap();
        let mut show = woa_radio::RadioShow::default();
        for n in ["eins.mp3", "zwei.mp3", "drei.mp3"] {
            let p = tmp.path().join(n);
            std::fs::write(&p, b"x").unwrap();
            show.playlist.push(woa_radio::PlaylistEntry::new(&p));
        }
        show.save(&tmp.path().join(woa_radio::RADIO_FILE)).unwrap();
        let names = |last| -> Vec<String> {
            files_from_show(tmp.path(), last)
                .iter()
                .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(names(Some("eins")), ["zwei", "drei", "eins"]);
        assert_eq!(names(None), ["eins", "zwei", "drei"]);
        assert!(files_from_show(&tmp.path().join("fehlt"), None).is_empty());
    }

    #[test]
    fn a_folder_brings_its_subfolders_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("b/tief");
        std::fs::create_dir_all(&sub).unwrap();
        for p in ["c.mp3", "a.mp3", "b/tief/x.MP3", "b/cover.jpg"] {
            std::fs::write(tmp.path().join(p), b"x").unwrap();
        }
        let got = expand(&[tmp.path().to_path_buf(), tmp.path().join("fehlt")]);
        let want: Vec<_> = ["a.mp3", "b/tief/x.MP3", "c.mp3"]
            .iter()
            .map(|p| tmp.path().join(p))
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn emergency_loops_and_survives_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(&p, spec).unwrap();
        for _ in 0..1000 {
            w.write_sample(0.5f32).unwrap();
            w.write_sample(0.5f32).unwrap();
        }
        w.finalize().unwrap();
        std::fs::write(tmp.path().join("notiz.txt"), "x").unwrap();
        let mut e = Emergency::new(&[tmp.path().to_path_buf()], 44_100);
        assert_eq!(e.len(), 1);
        let (mut l, mut r) = (vec![0.0; 2500], vec![0.0; 2500]);
        wait_ready(&mut e);
        e.fill(&mut l, &mut r);
        assert!(l.iter().all(|x| (*x - 0.5).abs() < 1e-6), "loops endlessly");
        assert_eq!(e.title(), "a");
        // 2500 Frames aus einer 1000-Frame-Datei: dreimal begonnen.
        assert_eq!(e.current(), Some((3, p.as_path())));
        let mut none = Emergency::new(&[], 44_100);
        assert_eq!(none.current(), None);
        none.fill(&mut l, &mut r);
        assert!(l.iter().all(|x| *x == 0.0));
    }

    #[test]
    fn without_a_title_listeners_see_the_station() {
        assert_eq!(live_title(Some("A - B".into()), "Sender"), "A - B");
        assert_eq!(live_title(Some("  ".into()), "Sender"), "Sender");
        assert_eq!(live_title(None, "Sender"), "Sender");
    }
}
