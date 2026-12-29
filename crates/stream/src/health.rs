//! Gesundheit der Sendung fürs Log: Pegel und Lautheit des Streams, Speicher, Prozessor und
//! Platte des Rechners. Alle zwei Minuten eine Zahl je Kennung, nie ein Titel oder Dateiname.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use woa_dsp::analysis::loudness::LoudnessMeter;
use woa_radio::{codes, process};

use woa_radio::process::memory;

/// Zeitraum einer Meldung.
pub const REPORT_EVERY: Duration = Duration::from_secs(120);
/// Kürzere Reste am Sendungsende sagen nichts.
const REPORT_MIN: Duration = Duration::from_secs(10);
const SAMPLE_EVERY: Duration = Duration::from_secs(5);

fn metric(art: &'static str, wert: u64) {
    let wert = i64::try_from(wert).unwrap_or(i64::MAX);
    tracing::info!(art = art, wert = wert, "stream health");
}

/// Pegel des fertigen Sendetons, kurz vor dem MP3-Encoder.
pub struct Levels {
    rate: u32,
    meter: LoudnessMeter,
    peak: f32,
    since: Instant,
}

impl Levels {
    pub fn new(rate: u32, now: Instant) -> Self {
        Self {
            rate,
            meter: LoudnessMeter::new(rate),
            peak: 0.0,
            since: now,
        }
    }

    pub fn push(&mut self, l: &[f32], r: &[f32]) {
        self.meter.push(l, r);
        for s in l.iter().chain(r) {
            self.peak = self.peak.max(s.abs());
        }
    }

    /// Meldet, wenn der Zeitraum um ist; `last`: die Sendung endet, auch ein Rest zählt.
    pub fn report(&mut self, now: Instant, last: bool) {
        let min = if last { REPORT_MIN } else { REPORT_EVERY };
        if now.saturating_duration_since(self.since) < min {
            return;
        }
        metric(codes::STREAM_PEAK, permille(self.peak));
        if let Some(l) = self.meter.integrated() {
            metric(codes::STREAM_LOUDNESS, tenths_below_zero(l));
        }
        self.meter.reset(self.rate);
        self.peak = 0.0;
        self.since = now;
    }
}

/// 1000 = Vollaussteuerung (0 dBFS), 891 = -1 dBFS, darüber übersteuert es.
fn permille(peak: f32) -> u64 {
    (f64::from(peak) * 1000.0).round() as u64
}

/// -14,0 LUFS wird 140: Der Server nimmt nur Zahlen ohne Komma.
fn tenths_below_zero(lufs: f64) -> u64 {
    (-lufs * 10.0).round().max(0.0) as u64
}

/// Messwerte des Rechners über einen Zeitraum.
#[derive(Debug, Default, PartialEq, Eq)]
struct Machine {
    free_mb: Option<u64>,
    used_pct: Option<u64>,
    cpu_max: Option<u64>,
    cpu_sum: u64,
    cpu_n: u64,
    clock_sum: u64,
    clock_n: u64,
}

impl Machine {
    fn memory(&mut self, free_mb: u64, total_mb: u64) {
        self.free_mb = Some(self.free_mb.map_or(free_mb, |m| m.min(free_mb)));
        let used = 100
            - (free_mb * 100)
                .checked_div(total_mb)
                .unwrap_or(100)
                .min(100);
        self.used_pct = Some(self.used_pct.map_or(used, |u| u.max(used)));
    }

    fn cpu(&mut self, pct: u64) {
        self.cpu_max = Some(self.cpu_max.map_or(pct, |m| m.max(pct)));
        self.cpu_sum += pct;
        self.cpu_n += 1;
    }

    fn clock(&mut self, pct: u64) {
        self.clock_sum += pct;
        self.clock_n += 1;
    }

    fn report(&self, disk_ms: u64) {
        if let Some(v) = self.free_mb {
            metric(codes::MACHINE_MEM_FREE_MB, v);
        }
        if let Some(v) = self.used_pct {
            metric(codes::MACHINE_MEM_USED_PCT, v);
        }
        if let Some(v) = self.cpu_max {
            metric(codes::MACHINE_CPU_MAX_PCT, v);
        }
        if let Some(v) = self.cpu_sum.checked_div(self.cpu_n) {
            metric(codes::MACHINE_CPU_AVG_PCT, v);
        }
        if let Some(v) = self.clock_sum.checked_div(self.clock_n) {
            metric(codes::MACHINE_CLOCK_PCT, v);
        }
        metric(codes::MACHINE_CORES, process::cores());
        if let Some(on) = process::on_mains() {
            metric(codes::MACHINE_ON_MAINS, u64::from(on));
        }
        metric(codes::MACHINE_DISK_WAIT_MS, disk_ms);
    }
}

/// Auslastung aller Kerne zwischen zwei Ständen (beschäftigt, gesamt) in Prozent.
fn load_pct(old: (u64, u64), new: (u64, u64)) -> Option<u64> {
    let total = new.1.checked_sub(old.1).filter(|t| *t > 0)?;
    let busy = new.0.saturating_sub(old.0).min(total);
    Some(busy * 100 / total)
}

/// Längste Wartezeit auf die Platte seit der letzten Meldung, vom Schreib-Thread gefüllt.
#[derive(Debug, Clone, Default)]
pub struct DiskWait(Arc<AtomicU64>);

impl DiskWait {
    pub fn note(&self, took: Duration) {
        let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        self.0.fetch_max(ms, Ordering::Relaxed);
    }

    fn take(&self) -> u64 {
        self.0.swap(0, Ordering::Relaxed)
    }
}

/// Misst den Rechner in einem eigenen Thread, solange der Wert lebt.
pub struct HealthWatch {
    stop: Option<Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HealthWatch {
    pub fn spawn(disk: DiskWait) -> Self {
        let (stop, rx) = channel();
        let thread = std::thread::Builder::new()
            .name("woa-streamd-health".into())
            .spawn(move || watch(&rx, &disk))
            .map_err(|e| {
                tracing::warn!(art = "radio.streamd.thread_failed", error = %e, "no health watch");
            })
            .ok();
        Self {
            stop: Some(stop),
            thread,
        }
    }
}

impl Drop for HealthWatch {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch(stop: &Receiver<()>, disk: &DiskWait) {
    let mut m = Machine::default();
    let mut since = Instant::now();
    let mut cpu = cpu_times();
    let mut own = process::CpuMeter::default();
    own.permille();
    loop {
        let ended = matches!(
            stop.recv_timeout(SAMPLE_EVERY),
            Ok(()) | Err(RecvTimeoutError::Disconnected)
        );
        if let Some((free, total)) = memory() {
            m.memory(free, total);
        }
        let now = cpu_times();
        // Der letzte Abschnitt ist beim Beenden beliebig kurz und sagt nichts.
        if let (false, Some(pct)) = (ended, cpu.zip(now).and_then(|(a, b)| load_pct(a, b))) {
            m.cpu(pct);
        }
        if let Some(pct) = process::clock_pct() {
            m.clock(pct);
        }
        cpu = now;
        let min = if ended { REPORT_MIN } else { REPORT_EVERY };
        if since.elapsed() >= min {
            m.report(disk.take());
            if let Some(v) = own.permille() {
                metric(codes::STREAMD_CPU, v);
            }
            m = Machine::default();
            since = Instant::now();
        }
        if ended {
            return;
        }
    }
}

/// (beschäftigt, gesamt) aller Kerne seit dem Start des Rechners, Einheit egal.
#[cfg(target_os = "linux")]
fn cpu_times() -> Option<(u64, u64)> {
    parse_stat(&std::fs::read_to_string("/proc/stat").ok()?)
}

#[cfg(target_os = "linux")]
fn parse_stat(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().next()?.strip_prefix("cpu ")?;
    // user nice system idle iowait irq softirq steal; Gastzeit steckt schon in user.
    let v: Vec<u64> = line
        .split_whitespace()
        .take(8)
        .filter_map(|n| n.parse().ok())
        .collect();
    let total: u64 = v.iter().sum();
    let idle = v.get(3)? + v.get(4)?;
    Some((total - idle, total))
}

#[cfg(windows)]
fn cpu_times() -> Option<(u64, u64)> {
    /// `FILETIME` (minwindef.h).
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    impl FileTime {
        fn value(&self) -> u64 {
            u64::from(self.high) << 32 | u64::from(self.low)
        }
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
    }
    let (mut idle, mut kernel, mut user) = Default::default();
    // SAFETY: Die drei Strukturen leben bis zum Ende des Aufrufs und haben das SDK-Layout.
    let ok = unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) };
    if ok == 0 {
        return None;
    }
    // Die Kernel-Zeit enthält den Leerlauf.
    let total = kernel.value() + user.value();
    Some((total.saturating_sub(idle.value()), total))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn cpu_times() -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_whole_positive_numbers() {
        assert_eq!(permille(1.0), 1000);
        assert_eq!(permille(0.891), 891);
        // Die Probesendung mit +4,8 dBFS.
        assert_eq!(permille(1.738), 1738);
        assert_eq!(tenths_below_zero(-14.0), 140);
        assert_eq!(tenths_below_zero(1.0), 0);
    }

    #[test]
    fn a_window_keeps_the_worst_values() {
        let mut m = Machine::default();
        m.memory(4000, 8000);
        m.memory(400, 8000);
        m.memory(2000, 8000);
        assert_eq!((m.free_mb, m.used_pct), (Some(400), Some(95)));
        m.cpu(10);
        m.cpu(90);
        assert_eq!((m.cpu_max, m.cpu_sum / m.cpu_n), (Some(90), 50));
    }

    #[test]
    fn load_is_the_busy_share_between_two_readings() {
        assert_eq!(load_pct((100, 1000), (150, 1200)), Some(25));
        assert_eq!(load_pct((100, 1000), (100, 1000)), None);
        assert_eq!(load_pct((100, 1000), (0, 0)), None);
    }

    #[test]
    fn the_longest_disk_wait_is_reported_once() {
        let d = DiskWait::default();
        d.note(Duration::from_millis(5));
        d.note(Duration::from_millis(700));
        d.note(Duration::from_millis(9));
        assert_eq!((d.take(), d.take()), (700, 0));
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn this_machine_can_be_measured() {
        let (busy, total) = cpu_times().unwrap_or_default();
        assert!(busy > 0 && busy <= total, "{busy} {total}");
        let (free, all) = memory().unwrap_or_default();
        assert!(free > 0 && free <= all, "{free} {all}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stat_counts_waiting_as_idle() {
        let s = "cpu  10 1 9 70 10 0 0 0 5 0\ncpu0 1 1 1 1\n";
        assert_eq!(parse_stat(s), Some((20, 100)));
    }
}
