//! Last der Ausgabe-Callbacks und Aussetzer je Ausgang (#582).
//!
//! Jeder Ausgabestrom ([`crate::device::ManagedOutput`]) misst im Audio-Callback seine
//! Laufzeit gegen die Zeit, die sein Puffer abdeckt (`frames / rate`). Nur Atomics, keine
//! Allokation, kein Lock. Ein Aussetzer (Xrun) ist ein Callback, der länger brauchte als
//! sein Puffer (`late`), oder ein Unterlauf, den der Treiber meldet (`driver`).
//!
//! Gelesen wird im Control-Thread: `audio summary` alle 2 min, `WARN audio xrun` höchstens
//! alle 10 s je Ausgang, das MCP-Werkzeug `engine_status`. Ohne Geräte-Feature vorhanden,
//! damit Agent und Tests es ohne Soundkarte lesen können.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Zähler eines Ausgabestroms. Der Audio-Thread schreibt ([`CallbackLoad::record`]), alle
/// anderen lesen ([`CallbackLoad::snapshot`]).
#[derive(Debug, Default)]
pub struct CallbackLoad {
    callbacks: AtomicU64,
    /// Summe der Last je Callback in Promille der Pufferzeit.
    permille_sum: AtomicU64,
    /// Höchste Last seit dem letzten [`CallbackLoad::take_max`].
    permille_max: AtomicU64,
    permille_last: AtomicU64,
    late: AtomicU64,
    driver: AtomicU64,
    frames: AtomicU64,
    rate: AtomicU32,
}

impl CallbackLoad {
    /// Ein Callback über `frames` Frames bei `rate` Hz hat `took` gebraucht. Läuft im
    /// Audio-Thread: nur Atomics.
    pub fn record(&self, took: Duration, frames: usize, rate: u32) {
        if frames == 0 || rate == 0 {
            return;
        }
        let budget_ns = (frames as u64).saturating_mul(1_000_000_000) / u64::from(rate);
        let ns = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        let permille = ns.saturating_mul(1000) / budget_ns.max(1);
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        self.permille_sum.fetch_add(permille, Ordering::Relaxed);
        self.permille_max.fetch_max(permille, Ordering::Relaxed);
        self.permille_last.store(permille, Ordering::Relaxed);
        if ns > budget_ns {
            self.late.fetch_add(1, Ordering::Relaxed);
        }
        self.frames.store(frames as u64, Ordering::Relaxed);
        self.rate.store(rate, Ordering::Relaxed);
    }

    /// Ein Unterlauf, den der Treiber gemeldet hat (Fehlerpfad, darf im Audio-Thread laufen).
    pub fn count_driver_xrun(&self) {
        self.driver.fetch_add(1, Ordering::Relaxed);
    }

    /// Stand aller Zähler; `max_permille` ist die höchste Last seit dem letzten
    /// [`CallbackLoad::take_max`].
    pub fn snapshot(&self) -> LoadSnapshot {
        LoadSnapshot {
            callbacks: self.callbacks.load(Ordering::Relaxed),
            permille_sum: self.permille_sum.load(Ordering::Relaxed),
            max_permille: self.permille_max.load(Ordering::Relaxed),
            last_permille: self.permille_last.load(Ordering::Relaxed),
            late: self.late.load(Ordering::Relaxed),
            driver: self.driver.load(Ordering::Relaxed),
            frames: self.frames.load(Ordering::Relaxed),
            rate: self.rate.load(Ordering::Relaxed),
        }
    }

    /// Höchste Last seit dem letzten Aufruf (Promille) und von vorn zählen; für die
    /// Zusammenfassung alle 2 min.
    pub fn take_max(&self) -> u64 {
        self.permille_max.swap(0, Ordering::Relaxed)
    }
}

/// Stand der Zähler eines Ausgangs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoadSnapshot {
    /// Callbacks seit dem Öffnen.
    pub callbacks: u64,
    /// Summe der Last in Promille (für Mittelwerte über ein Zeitfenster).
    pub permille_sum: u64,
    /// Höchste Last seit der letzten Zusammenfassung, Promille.
    pub max_permille: u64,
    /// Last des letzten Callbacks, Promille.
    pub last_permille: u64,
    /// Callbacks, die länger brauchten als ihr Puffer.
    pub late: u64,
    /// Vom Treiber gemeldete Unterläufe.
    pub driver: u64,
    /// Frames des letzten Callbacks (was der Treiber wirklich liefert).
    pub frames: u64,
    /// Abtastrate des letzten Callbacks.
    pub rate: u32,
}

impl LoadSnapshot {
    /// Aussetzer bisher: zu späte Callbacks plus Unterläufe des Treibers.
    pub fn xruns(&self) -> u64 {
        self.late.saturating_add(self.driver)
    }

    /// Mittlere Last in Promille seit `prev` (0 ohne Callbacks dazwischen).
    pub fn avg_permille_since(&self, prev: &Self) -> u64 {
        let n = self.callbacks.saturating_sub(prev.callbacks);
        self.permille_sum
            .saturating_sub(prev.permille_sum)
            .checked_div(n)
            .unwrap_or(0)
    }

    /// Mittlere Last in Promille seit dem Öffnen.
    pub fn avg_permille(&self) -> u64 {
        self.avg_permille_since(&Self::default())
    }
}

/// Promille als Prozent mit einer Nachkommastelle (für Log und MCP).
pub fn pct(permille: u64) -> f64 {
    permille as f64 / 10.0
}

/// Ein Ausgang mit Bezeichnung (`player`, `radio`, `pfl` …), Gerät und Zählern.
#[derive(Debug, Clone)]
pub struct OutputLoad {
    pub label: &'static str,
    pub device: String,
    pub load: Arc<CallbackLoad>,
}

static OUTPUTS: Mutex<Vec<OutputLoad>> = Mutex::new(Vec::new());

/// Zähler des Ausgangs `label` (Control-Thread, beim Öffnen). Ein Ausgang behält seine
/// Zähler über ein Neuöffnen; das Gerät wird aktualisiert.
pub fn register(label: &'static str, device: &str) -> Arc<CallbackLoad> {
    let Ok(mut all) = OUTPUTS.lock() else {
        return Arc::default();
    };
    if let Some(o) = all.iter_mut().find(|o| o.label == label) {
        device.clone_into(&mut o.device);
        return Arc::clone(&o.load);
    }
    let load = Arc::<CallbackLoad>::default();
    all.push(OutputLoad {
        label,
        device: device.to_owned(),
        load: Arc::clone(&load),
    });
    load
}

/// Alle bisher geöffneten Ausgänge dieses Prozesses.
pub fn outputs() -> Vec<OutputLoad> {
    OUTPUTS.lock().map(|a| a.clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_is_measured_against_the_buffer_time() {
        let l = CallbackLoad::default();
        // 480 Frames bei 48 kHz = 10 ms.
        l.record(Duration::from_millis(2), 480, 48_000);
        l.record(Duration::from_millis(6), 480, 48_000);
        let s = l.snapshot();
        assert_eq!(s.callbacks, 2);
        assert_eq!(s.avg_permille(), 400);
        assert_eq!(s.max_permille, 600);
        assert_eq!(s.last_permille, 600);
        assert_eq!(s.xruns(), 0);
        assert_eq!((s.frames, s.rate), (480, 48_000));
        assert!((pct(s.max_permille) - 60.0).abs() < 1e-9);
    }

    #[test]
    fn a_callback_longer_than_its_buffer_is_an_xrun() {
        let l = CallbackLoad::default();
        // 128 Frames bei 48 kHz = 2,67 ms; 3 ms sind zu spät.
        l.record(Duration::from_millis(3), 128, 48_000);
        l.record(Duration::from_millis(1), 128, 48_000);
        l.count_driver_xrun();
        let s = l.snapshot();
        assert_eq!((s.late, s.driver, s.xruns()), (1, 1, 2));
        assert!(s.max_permille > 1000, "{}", s.max_permille);
    }

    #[test]
    fn window_average_and_max_start_over() {
        let l = CallbackLoad::default();
        l.record(Duration::from_millis(8), 480, 48_000);
        let prev = l.snapshot();
        assert_eq!(l.take_max(), 800);
        l.record(Duration::from_millis(1), 480, 48_000);
        l.record(Duration::from_millis(3), 480, 48_000);
        let now = l.snapshot();
        assert_eq!(now.avg_permille_since(&prev), 200);
        assert_eq!(now.max_permille, 300);
        assert_eq!(now.avg_permille_since(&now), 0);
    }

    #[test]
    fn empty_callbacks_are_ignored() {
        let l = CallbackLoad::default();
        l.record(Duration::from_millis(1), 0, 48_000);
        l.record(Duration::from_millis(1), 480, 0);
        assert_eq!(l.snapshot(), LoadSnapshot::default());
    }

    #[test]
    fn record_does_not_allocate() {
        // Der Test-Allokator der Crate (AllocDisabler) ist in `pairs` gesetzt.
        let l = CallbackLoad::default();
        assert_no_alloc::assert_no_alloc(|| {
            for _ in 0..100 {
                l.record(Duration::from_micros(500), 128, 48_000);
            }
            l.count_driver_xrun();
        });
        assert_eq!(l.snapshot().callbacks, 100);
    }

    #[test]
    fn an_output_keeps_its_counters_when_reopened() {
        let a = register("test-reopen", "Gerät A");
        a.count_driver_xrun();
        let b = register("test-reopen", "Gerät B");
        assert_eq!(b.snapshot().driver, 1);
        let o = outputs();
        let mine: Vec<_> = o.iter().filter(|o| o.label == "test-reopen").collect();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].device, "Gerät B");
    }
}
