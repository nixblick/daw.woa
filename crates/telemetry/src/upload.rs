//! Upload-Senke: gebündelte Ereignisse an `POST <url>` (die `/ingest`-Route).
//!
//! Wire-Vertrag (kompatibel zu bretteins `ingest_zeilen`, siehe `docs/telemetrie.md`):
//!
//! ```json
//! {"install_id":"…","app_version":"0.1.0","os":"linux",
//!  "ereignisse":[{"zeit_ms":1690000000000,"stufe":"warn","modul":"woa_engine","art":"xrun","wert":1}]}
//! ```
//!
//! - Opt-in: ohne `enabled` oder mit leerer URL startet nichts. Ausnahme
//!   [`Uploader::start_switchable`] (die App): Der Thread läuft, sobald eine URL da ist, und
//!   [`Uploader::set_enabled`] schaltet das Senden sofort an und aus. Aus heißt: nichts wird
//!   gepuffert, ein vorhandener Puffer wird verworfen, kein Netz.
//! - Nur Code/Stufe/Zahl; `modul` und `art` laufen durch [`crate::scrub`].
//! - HTTP (`ureq`, blockierend) nur im eigenen Thread. Erfassen ist ein `try_send` auf eine
//!   begrenzte Queue; ist sie voll, wird das Ereignis verworfen statt zu blockieren.
//! - 2xx heißt: Server hat gespeichert, Puffer leeren. Alles andere: Puffer behalten,
//!   später erneut versuchen (der Server antwortet 503, wenn er nicht speichern konnte).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::span;
use tracing_log::NormalizeEvent;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::scrub::{MAX_ART, MAX_MODUL, is_identifier, module_from_target};

/// Stufe eines Ereignisses (Server erkennt `error`/`warn` als Fehler/Warnung).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    fn from_tracing(l: &tracing::Level) -> Self {
        match *l {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warn,
            tracing::Level::INFO => Level::Info,
            _ => Level::Debug,
        }
    }
}

/// Ein Ereignis auf der Leitung. Felder können nur über [`Event::new`] entstehen,
/// das den Scrubber erzwingt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    zeit_ms: u64,
    stufe: Level,
    modul: String,
    art: String,
    wert: i64,
}

impl Event {
    /// Baut ein Ereignis; `None`, wenn `modul` oder `art` kein zulässiger Bezeichner ist.
    pub fn new(stufe: Level, modul: &str, art: &str, wert: i64) -> Option<Self> {
        if !is_identifier(modul, MAX_MODUL) || !is_identifier(art, MAX_ART) {
            return None;
        }
        Some(Self {
            zeit_ms: now_ms(),
            stufe,
            modul: modul.to_string(),
            art: art.to_string(),
            wert,
        })
    }

    pub fn art(&self) -> &str {
        &self.art
    }
    pub fn modul(&self) -> &str {
        &self.modul
    }
    pub fn wert(&self) -> i64 {
        self.wert
    }
    pub fn stufe(&self) -> Level {
        self.stufe
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Log-Endpunkt des eigenen Servers (eigener Server).
pub const DEFAULT_INGEST_URL: &str = "https://feedback.wironair.de/api/logs/ingest";

/// Neue zufällige Installations-ID im UUID-v4-Format, ohne Personenbezug.
///
/// Zufall aus dem zufällig gesäten `RandomState` der Standardbibliothek plus Zeit und
/// Prozess-ID (keine zusätzliche Abhängigkeit).
pub fn new_install_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut words = [0u64; 2];
    for (i, w) in words.iter_mut().enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(now_ms());
        h.write_u32(std::process::id());
        h.write_usize(i);
        h.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        *w = h.finish();
    }
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&words[0].to_le_bytes());
    b[8..].copy_from_slice(&words[1].to_le_bytes());
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Einstellungen der Upload-Senke.
#[derive(Debug, Clone)]
pub struct UploadConfig {
    /// Opt-in des Nutzers. `false` = keine Senke, kein Thread, kein Netz.
    pub enabled: bool,
    /// Ziel, z. B. `https://example.org/ingest`. Leer = aus (Standard).
    pub url: String,
    /// Zufällige Installations-ID (UUID), höchstens 64 Zeichen.
    pub install_id: String,
    pub app_version: String,
    pub os: String,
    /// Ab so vielen Ereignissen wird sofort gesendet.
    pub batch_size: usize,
    /// Spätestens nach dieser Zeit wird gesendet, wenn etwas im Puffer liegt.
    pub interval: Duration,
    /// Obergrenze des Puffers bei Serverausfall; älteste Ereignisse fallen weg.
    pub max_buffer: usize,
    /// Kapazität der Queue zwischen Erfassen und Upload-Thread.
    pub queue_capacity: usize,
    /// HTTP-Timeout je Anfrage.
    pub timeout: Duration,
    /// So lange wartet das Beenden höchstens auf den letzten Upload.
    pub shutdown_wait: Duration,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            install_id: String::new(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            batch_size: 100,
            // Zeitnah genug für die Entwicklung, ohne die Leitung zu fluten (André 30.10.: 120 s).
            interval: Duration::from_secs(120),
            max_buffer: 2000,
            queue_capacity: 1024,
            timeout: Duration::from_secs(15),
            shutdown_wait: SHUTDOWN_WAIT,
        }
    }
}

/// Was ein Nebenprozess (woa-streamd) aus der `config.json` der App braucht.
#[derive(serde::Deserialize)]
#[serde(default)]
struct AppConfig {
    telemetry_enabled: Option<bool>,
    telemetry_url: String,
    install_id: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            telemetry_enabled: None,
            telemetry_url: DEFAULT_INGEST_URL.into(),
            install_id: String::new(),
        }
    }
}

impl UploadConfig {
    /// Aus dem Text der `config.json`. `None` ohne Zustimmung des Nutzers, ohne
    /// Installations-ID oder wenn die Datei nicht lesbar ist: im Zweifel nichts senden.
    pub fn from_app_config(text: &str) -> Option<Self> {
        let c: AppConfig = serde_json::from_str(text).ok()?;
        let agreed = c.telemetry_enabled == Some(true) && !c.install_id.trim().is_empty();
        agreed.then(|| Self {
            enabled: true,
            url: c.telemetry_url,
            install_id: c.install_id,
            ..Self::default()
        })
    }
}

#[derive(Serialize)]
struct Batch<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    install_id: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    app_version: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    os: &'a str,
    ereignisse: &'a [Event],
}

enum Msg {
    Event(Event),
    Flush(mpsc::Sender<bool>),
    /// Rest senden und enden. Nötig, weil die Layer im globalen Subscriber eigene Sender
    /// halten: Ohne dieses Signal trennt der Kanal nie, und `Drop` wartet ewig (Fenster zu,
    /// Prozess läuft weiter, MSI-Installer meldet „App muss beendet werden“, André 30.10.).
    Shutdown,
}

/// So lange wartet `Drop` höchstens auf den letzten Upload, dann endet das Programm trotzdem.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

/// Laufende Upload-Senke. Beim Drop wird ein letzter Upload versucht.
pub struct Uploader {
    tx: Option<SyncSender<Msg>>,
    handle: Option<JoinHandle<()>>,
    /// Schalter des Nutzers; Layer und Worker lesen ihn bei jedem Ereignis bzw. Senden.
    on: Arc<AtomicBool>,
    status: Arc<Mutex<UploadStatus>>,
    shutdown_wait: Duration,
}

impl Uploader {
    /// Startet den Upload-Thread; `None` ohne Opt-in oder ohne URL.
    pub fn start(cfg: UploadConfig) -> Option<Self> {
        if !cfg.enabled {
            return None;
        }
        Self::start_switchable(cfg)
    }

    /// Startet den Upload-Thread, sobald eine URL gesetzt ist, auch ohne Opt-in. `enabled`
    /// ist nur der Anfangszustand des Schalters; [`Self::set_enabled`] wirkt sofort, ohne
    /// Neustart der App. `None` ohne URL.
    pub fn start_switchable(cfg: UploadConfig) -> Option<Self> {
        if cfg.url.trim().is_empty() {
            return None;
        }
        let on = Arc::new(AtomicBool::new(cfg.enabled));
        let shutdown_wait = cfg.shutdown_wait;
        let (tx, rx) = mpsc::sync_channel(cfg.queue_capacity.max(1));
        let worker_on = Arc::clone(&on);
        let status = Arc::new(Mutex::new(UploadStatus::default()));
        let worker_status = Arc::clone(&status);
        let handle = std::thread::Builder::new()
            .name("woa-telemetry-upload".into())
            .spawn(move || worker(cfg, rx, worker_on, worker_status));
        match handle {
            Ok(h) => Some(Self {
                tx: Some(tx),
                handle: Some(h),
                on,
                status,
                shutdown_wait,
            }),
            Err(e) => {
                eprintln!("woa-telemetry: upload thread not started: {e}");
                None
            }
        }
    }

    /// Ereignis einreihen, blockiert nie. `false`, wenn die Queue voll ist oder das
    /// Ereignis den Scrubber nicht passiert.
    pub fn record(&self, stufe: Level, modul: &str, art: &str, wert: i64) -> bool {
        match Event::new(stufe, modul, art, wert) {
            Some(e) => self.send(e),
            None => false,
        }
    }

    /// Senden an- oder ausschalten, wirkt ab dem nächsten Ereignis.
    pub fn set_enabled(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
    }

    /// Der Schalter selbst, für [`crate::set_upload_enabled`].
    pub(crate) fn switch(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.on)
    }

    /// Stand des letzten Sendeversuchs.
    pub fn status(&self) -> UploadStatus {
        *lock_status(&self.status)
    }

    pub(crate) fn status_handle(&self) -> Arc<Mutex<UploadStatus>> {
        Arc::clone(&self.status)
    }

    /// Steht der Schalter auf an?
    pub fn is_enabled(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    fn send(&self, e: Event) -> bool {
        if !self.is_enabled() {
            return false;
        }
        match &self.tx {
            Some(tx) => match tx.try_send(Msg::Event(e)) {
                Ok(()) => true,
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
            },
            None => false,
        }
    }

    /// Jetzt senden und auf das Ergebnis warten (`true` = Server hat 2xx gegeben
    /// oder nichts war zu senden).
    pub fn flush(&self) -> bool {
        let Some(tx) = &self.tx else { return false };
        let (rtx, rrx) = mpsc::channel();
        if tx.send(Msg::Flush(rtx)).is_err() {
            return false;
        }
        rrx.recv().unwrap_or(false)
    }

    /// tracing-Layer, der WARN/ERROR und Ereignisse mit Feld `art` in die Senke speist.
    /// Nachricht und alle anderen Felder bleiben lokal.
    pub fn layer(&self) -> UploadLayer {
        UploadLayer {
            tx: self.tx.clone(),
            on: Arc::clone(&self.on),
            throttle: Mutex::new(Throttle::default()),
        }
    }
}

impl Drop for Uploader {
    fn drop(&mut self) {
        // Worker anweisen, den Rest zu senden und zu enden; höchstens SHUTDOWN_WAIT warten.
        if let Some(tx) = self.tx.take() {
            let _ = tx.try_send(Msg::Shutdown);
        }
        if let Some(h) = self.handle.take() {
            let until = Instant::now() + self.shutdown_wait;
            while !h.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

fn worker(
    cfg: UploadConfig,
    rx: Receiver<Msg>,
    on: Arc<AtomicBool>,
    status: Arc<Mutex<UploadStatus>>,
) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(cfg.timeout))
        .http_status_as_error(false)
        .build()
        .into();
    let mut buf: VecDeque<Event> = VecDeque::new();
    let mut last = Instant::now();
    // Nach einem Fehlschlag wartet der Puffer aufs nächste Intervall, statt ohne Netz
    // bei jedem neuen Ereignis erneut zu senden (der Puffer bleibt dann voll).
    let mut failed = false;
    loop {
        let wait = cfg.interval.saturating_sub(last.elapsed());
        match rx.recv_timeout(wait) {
            Ok(Msg::Event(e)) => {
                if !on.load(Ordering::Relaxed) {
                    buf.clear();
                    continue;
                }
                push_bounded(&mut buf, e, cfg.max_buffer);
                if wants_batch_send(buf.len(), cfg.batch_size, failed) {
                    failed = !send_if_on(&agent, &cfg, &mut buf, &on, &status);
                    last = Instant::now();
                }
            }
            Ok(Msg::Flush(reply)) => {
                let ok = send_if_on(&agent, &cfg, &mut buf, &on, &status);
                failed = !ok;
                last = Instant::now();
                let _ = reply.send(ok);
            }
            Err(RecvTimeoutError::Timeout) => {
                failed = !send_if_on(&agent, &cfg, &mut buf, &on, &status);
                last = Instant::now();
            }
            Ok(Msg::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                send_if_on(&agent, &cfg, &mut buf, &on, &status);
                return;
            }
        }
    }
}

/// Wie [`send_batch`], aber bei ausgeschaltetem Schalter wird der Puffer verworfen statt
/// gesendet (Ereignisse aus der Zeit vor dem Ausschalten gehen nie mehr raus).
fn send_if_on(
    agent: &ureq::Agent,
    cfg: &UploadConfig,
    buf: &mut VecDeque<Event>,
    on: &AtomicBool,
    status: &Mutex<UploadStatus>,
) -> bool {
    if !on.load(Ordering::Relaxed) {
        buf.clear();
        return true;
    }
    send_batch(agent, cfg, buf, status)
}

/// Hängt an und verwirft bei vollem Puffer das älteste Ereignis (O(1)).
fn push_bounded(buf: &mut VecDeque<Event>, e: Event, max: usize) {
    while buf.len() >= max.max(1) {
        buf.pop_front();
    }
    buf.push_back(e);
}

/// Sofort senden, weil der Stapel voll ist? Nach einem Fehlschlag erst wieder im Intervall.
fn wants_batch_send(len: usize, batch_size: usize, failed: bool) -> bool {
    !failed && len >= batch_size.max(1)
}

/// Sendet den Puffer; leert ihn nur bei 2xx. Liefert `true` bei Erfolg oder leerem Puffer.
fn send_batch(
    agent: &ureq::Agent,
    cfg: &UploadConfig,
    buf: &mut VecDeque<Event>,
    status: &Mutex<UploadStatus>,
) -> bool {
    if buf.is_empty() {
        return true;
    }
    let batch = Batch {
        install_id: &cfg.install_id,
        app_version: &cfg.app_version,
        os: &cfg.os,
        ereignisse: buf.make_contiguous(),
    };
    let body = match serde_json::to_string(&batch) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("woa-telemetry: batch not serializable: {e}");
            return false;
        }
    };
    let result = match agent
        .post(&cfg.url)
        .header("Content-Type", "application/json")
        .send(body)
    {
        Ok(resp) if resp.status().is_success() => SendResult::Ok,
        Ok(resp) => SendResult::Http(resp.status().as_u16()),
        Err(ureq::Error::Timeout(_)) => SendResult::Timeout,
        Err(_) => SendResult::Network,
    };
    let ok = result == SendResult::Ok;
    if ok {
        buf.clear();
    }
    // Ins Log nur mit Ziel LOCAL_TARGET: der Upload-Filter lässt es draußen, sonst liefe
    // es in die eigene Senke zurück.
    let pending = buf.len();
    let change = lock_status(status).record(result, pending, now_ms());
    match change {
        Some(true) => tracing::warn!(
            target: crate::journal::LOCAL_TARGET,
            pending,
            "telemetry upload failed: {}",
            result.label()
        ),
        Some(false) => tracing::info!(
            target: crate::journal::LOCAL_TARGET,
            "telemetry upload works again"
        ),
        None => {}
    }
    ok
}

/// Ausgang eines Sendeversuchs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendResult {
    Ok,
    /// Antwort ohne 2xx.
    Http(u16),
    Timeout,
    /// Kein Netz, DNS, Zertifikat oder sonstiger Transportfehler.
    Network,
}

impl SendResult {
    /// Kurzer Text für Einstellungen und Protokoll.
    pub fn label(self) -> String {
        match self {
            Self::Ok => "ok".into(),
            Self::Http(c) => format!("Server antwortet {c}"),
            Self::Timeout => "Zeitüberschreitung".into(),
            Self::Network => "keine Verbindung".into(),
        }
    }
}

/// Stand des letzten Sendeversuchs, für Einstellungen und Feedback-Protokoll.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UploadStatus {
    /// Unix-Zeit des letzten Versuchs in ms; `None` = noch keiner.
    pub last_attempt_ms: Option<u64>,
    pub result: Option<SendResult>,
    /// Zeilen, die noch auf das Senden warten.
    pub pending: usize,
    /// Beginn der aktuellen Fehlerserie; `None` = zuletzt ok.
    pub failing_since_ms: Option<u64>,
}

impl UploadStatus {
    /// Hält einen Versuch fest. `Some(true)` = Wechsel ok→gescheitert, `Some(false)` =
    /// gescheitert→ok, sonst `None` (kein Dauerfeuer im Log).
    pub fn record(&mut self, result: SendResult, pending: usize, now_ms: u64) -> Option<bool> {
        self.last_attempt_ms = Some(now_ms);
        self.result = Some(result);
        self.pending = pending;
        if result == SendResult::Ok {
            self.failing_since_ms.take().map(|_| false)
        } else if self.failing_since_ms.is_none() {
            self.failing_since_ms = Some(now_ms);
            Some(true)
        } else {
            None
        }
    }

    /// Ein Satz für die Einstellungen. `fmt_time` formt die Unix-Zeit (ms) in Text.
    pub fn summary(&self, fmt_time: impl Fn(u64) -> String) -> String {
        let (Some(at), Some(r)) = (self.last_attempt_ms, self.result) else {
            return "noch nichts gesendet".into();
        };
        match self.failing_since_ms {
            Some(since) => format!(
                "gescheitert seit {} ({}), {} Zeilen warten",
                fmt_time(since),
                r.label(),
                self.pending
            ),
            None => format!(
                "ok, zuletzt {}, {} Zeilen warten",
                fmt_time(at),
                self.pending
            ),
        }
    }
}

fn lock_status(s: &Mutex<UploadStatus>) -> std::sync::MutexGuard<'_, UploadStatus> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Siehe [`Uploader::layer`].
pub struct UploadLayer {
    tx: Option<SyncSender<Msg>>,
    on: Arc<AtomicBool>,
    throttle: Mutex<Throttle>,
}

/// Höchstens so viele gleiche Warnungen/Fehler ohne eigenes `art` je [`LOG_WINDOW`].
/// Fremde Crates (z. B. der MP3-Dekoder) melden sonst je Frame eine Zeile, tausende pro
/// Minute, und das frisst auf einem schwachen Rechner CPU und Netz.
pub const LOG_BURST: u32 = 20;
/// Fenster der Drosselung; was darin verworfen wurde, geht danach als `log.dropped` raus.
pub const LOG_WINDOW: Duration = Duration::from_secs(60);
/// Obergrenze der gemerkten Schlüssel (modul, art), damit die Tabelle nie wächst.
const THROTTLE_KEYS: usize = 512;

/// Zählt gleiche Meldungen je Fenster. Rein, damit die Tests die Zeit vorgeben können.
#[derive(Default)]
struct Throttle {
    keys: HashMap<(String, String), (Instant, u32)>,
    swept: Option<Instant>,
}

impl Throttle {
    /// Darf die Meldung `key` jetzt raus? Dazu die abgelaufenen Fenster mit verworfenen
    /// Meldungen: (modul, Zahl verworfen).
    fn admit(&mut self, key: (String, String), now: Instant) -> (bool, Vec<(String, u32)>) {
        let mut dropped = Vec::new();
        let sweep = self
            .swept
            .is_none_or(|t| now.duration_since(t) >= LOG_WINDOW);
        if sweep || self.keys.len() >= THROTTLE_KEYS {
            self.swept = Some(now);
            self.keys.retain(|(m, _), (start, n)| {
                if now.duration_since(*start) < LOG_WINDOW {
                    return true;
                }
                if *n > LOG_BURST {
                    dropped.push((m.clone(), *n - LOG_BURST));
                }
                false
            });
        }
        let full = self.keys.len() >= THROTTLE_KEYS;
        let pass = match self.keys.get_mut(&key) {
            Some((_, n)) => {
                *n = n.saturating_add(1);
                *n <= LOG_BURST
            }
            None if !full => {
                self.keys.insert(key, (now, 1));
                true
            }
            None => false,
        };
        (pass, dropped)
    }
}

#[derive(Default)]
struct Fields {
    art: Option<String>,
    wert: i64,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "art" {
            self.art = Some(value.to_string());
        }
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == "wert" {
            self.wert = value;
        }
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "wert" {
            self.wert = i64::try_from(value).unwrap_or(i64::MAX);
        }
    }
    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
}

/// Spans, die mindestens so lange laufen, gehen als `span.<name>` mit der Dauer in ms raus.
pub const SPAN_MIN_MS: u64 = 20;

/// Startzeit eines Spans, in dessen Extensions abgelegt.
struct SpanStart(Instant);

impl<S> Layer<S> for UploadLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, _attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        if self.tx.is_some()
            && let Some(span) = ctx.span(id)
        {
            span.extensions_mut().insert(SpanStart(Instant::now()));
        }
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        let Some(tx) = &self.tx else { return };
        let Some(span) = ctx.span(&id) else { return };
        let Some(ms) = span
            .extensions()
            .get::<SpanStart>()
            .map(|s| s.0.elapsed().as_millis() as u64)
        else {
            return;
        };
        if ms < SPAN_MIN_MS {
            return;
        }
        let meta = span.metadata();
        let Some(modul) = module_from_target(meta.target()) else {
            return;
        };
        let art = format!("span.{}", meta.name().to_ascii_lowercase());
        if let Some(e) = Event::new(
            Level::Info,
            &modul,
            &art,
            i64::try_from(ms).unwrap_or(i64::MAX),
        ) {
            let _ = tx.try_send(Msg::Event(e));
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let Some(tx) = &self.tx else { return };
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        // Meldungen über das `log`-Crate (Abhängigkeiten wie symphonia) tragen als Ziel nur
        // `log`; das echte Ziel, Datei und Zeile stehen in den normalisierten Metadaten.
        let normalized = event.normalized_metadata();
        let meta = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let mut f = Fields::default();
        event.record(&mut f);
        let stufe = Level::from_tracing(meta.level());
        let own_art = f.art.is_some();
        let art = match f.art {
            Some(a) => a,
            None => match stufe {
                // Ohne eigenes `art` nennt der Code-Ort den Fehler: `log.error.app.4711`.
                Level::Error => source_art("log.error", meta.file(), meta.line()),
                Level::Warn => source_art("log.warn", meta.file(), meta.line()),
                _ => return,
            },
        };
        let Some(modul) = module_from_target(&upload_target(meta.target(), normalized.is_some()))
        else {
            return;
        };
        // Warnungen und Fehler auch mit eigenem Code bremsen: manche kommen je Takt.
        if !own_art || matches!(stufe, Level::Warn | Level::Error) {
            let (pass, dropped) = match self.throttle.lock() {
                Ok(mut t) => t.admit((modul.clone(), art.clone()), Instant::now()),
                Err(_) => (true, Vec::new()),
            };
            for (m, n) in dropped {
                if let Some(e) = Event::new(Level::Info, &m, "log.dropped", i64::from(n)) {
                    let _ = tx.try_send(Msg::Event(e));
                }
            }
            if !pass {
                return;
            }
        }
        if let Some(e) = Event::new(stufe, &modul, &art, f.wert) {
            let _ = tx.try_send(Msg::Event(e));
        }
    }
}

/// Test-Naht: die echte Senke ohne Thread und Netz.
#[doc(hidden)]
pub fn capture_layer() -> (UploadLayer, Capture) {
    let (tx, rx) = mpsc::sync_channel(4096);
    let layer = UploadLayer {
        tx: Some(tx),
        on: Arc::new(AtomicBool::new(true)),
        throttle: Mutex::new(Throttle::default()),
    };
    (layer, Capture(rx))
}

/// Empfänger zu [`capture_layer`].
#[doc(hidden)]
pub struct Capture(Receiver<Msg>);

impl Capture {
    /// Alle seit dem letzten Aufruf erfassten Ereignisse.
    pub fn drain(&self) -> Vec<Event> {
        self.0
            .try_iter()
            .filter_map(|m| match m {
                Msg::Event(e) => Some(e),
                _ => None,
            })
            .collect()
    }
}

/// Ziel für den Upload: bei Meldungen aus dem `log`-Crate nur der Crate-Name (erstes
/// Segment), nie der volle Modulpfad; eigenes tracing bleibt wie es ist.
fn upload_target(target: &str, from_log: bool) -> String {
    if from_log {
        target.split("::").next().unwrap_or("log").to_string()
    } else {
        target.to_string()
    }
}

/// `prefix.<dateiname ohne .rs>.<zeile>`; nur Kleinbuchstaben, Ziffern und `_`, sonst `prefix`.
fn source_art(prefix: &str, file: Option<&str>, line: Option<u32>) -> String {
    let stem = file
        .and_then(|f| f.rsplit(['/', '\\']).next())
        .map(|f| f.trim_end_matches(".rs"))
        .unwrap_or("");
    let stem: String = stem
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9') => c,
            _ => '_',
        })
        .collect();
    match (stem.is_empty(), line) {
        (false, Some(l)) => format!("{prefix}.{stem}.{l}"),
        (false, None) => format!("{prefix}.{stem}"),
        _ => prefix.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_logs_only_on_transitions() {
        let mut s = UploadStatus::default();
        assert_eq!(s.record(SendResult::Ok, 0, 1), None, "ok stays quiet");
        assert_eq!(s.record(SendResult::Http(404), 5, 2), Some(true));
        assert_eq!(s.record(SendResult::Http(404), 6, 3), None, "no repeat");
        assert_eq!(s.failing_since_ms, Some(2));
        assert_eq!(s.record(SendResult::Ok, 0, 4), Some(false));
        assert_eq!(s.failing_since_ms, None);
        assert!(s.summary(|t| t.to_string()).starts_with("ok"));
    }

    #[test]
    fn push_bounded_drops_oldest() {
        let mut b = VecDeque::new();
        for w in 0..5 {
            push_bounded(&mut b, Event::new(Level::Info, "m", "a", w).unwrap(), 3);
        }
        let w: Vec<i64> = b.iter().map(|e| e.wert).collect();
        assert_eq!(w, vec![2, 3, 4]);
    }

    #[test]
    fn no_batch_send_after_failure_until_interval() {
        assert!(wants_batch_send(100, 100, false));
        assert!(!wants_batch_send(99, 100, false));
        assert!(!wants_batch_send(150, 100, true));
    }

    fn key(m: &str) -> (String, String) {
        (m.to_string(), "log.warn".to_string())
    }

    #[test]
    fn throttle_lets_a_burst_through_then_counts_the_rest() {
        let mut t = Throttle::default();
        let t0 = Instant::now();
        let passed = (0..1084)
            .filter(|_| t.admit(key("symphonia_core"), t0).0)
            .count();
        assert_eq!(passed, LOG_BURST as usize);
        // Anderer Schlüssel hat sein eigenes Kontingent.
        assert!(t.admit(key("cpal"), t0).0);
        // Nach dem Fenster: wieder frei, und die Zahl der verworfenen kommt mit.
        let (pass, dropped) = t.admit(key("symphonia_core"), t0 + LOG_WINDOW);
        assert!(pass);
        assert_eq!(
            dropped,
            vec![("symphonia_core".to_string(), 1084 - LOG_BURST)]
        );
    }

    #[test]
    fn throttle_table_stays_bounded() {
        let mut t = Throttle::default();
        let t0 = Instant::now();
        for i in 0..(THROTTLE_KEYS + 50) {
            t.admit(key(&format!("m{i}")), t0);
        }
        assert!(t.keys.len() <= THROTTLE_KEYS);
    }

    #[test]
    fn log_targets_shrink_to_the_crate() {
        assert_eq!(
            upload_target("symphonia_bundle_mp3::layer3", true),
            "symphonia_bundle_mp3"
        );
        assert_eq!(
            upload_target("woa_engine::graph", false),
            "woa_engine::graph"
        );
    }
}
