//! Vorsorglich laden, ohne der Sendung die Rechenzeit zu nehmen.
//!
//! Auf zwei Kernen belegte ein langer Titel beim Laden beide, und der Sendemix kam zu spät
//! (31.12.2026: Lücken im Stream, wenn ein Ladevorgang im Schnitt 3,8 statt 0,9 s dauerte). Was
//! nur auf Vorrat lädt, läuft deshalb in [`relaxed`]: ein Thread statt mehrerer, dazwischen
//! Pausen. Wartet jemand darauf, sagt er es mit [`hurry`], und bis dahin fällt beides weg.
//!
//! Weniger Vorrang beim Betriebssystem ist kein Ersatz: Auf einem vollen Windows-Rechner kam ein
//! gedrückter Cart dann mehr als 8 s nicht.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Bis zu so vielen Kernen lohnt sich die Rücksicht. Darüber bleibt immer einer frei.
const FEW_CORES: usize = 2;
/// So lange rechnet ein schonender Thread am Stück.
const WORK: Duration = Duration::from_millis(20);
/// Längste Pause am Stück: So schnell merkt der Thread, dass jemand wartet.
const LONGEST_REST: Duration = Duration::from_millis(50);
/// So viel Arbeit am Stück gleicht eine Pause höchstens aus (Messen ruft [`step`] erst am Ende).
const MOST_WORK: Duration = Duration::from_secs(1);
/// So lange gilt ein [`hurry`]. Wer wartet, wiederholt es in jedem Takt (10 ms).
const HURRY_MS: u64 = 500;

thread_local! {
    /// Schonender Thread: Beginn der laufenden Arbeitsspanne.
    static SINCE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Bis wann jemand wartet, in ms seit [`now_ms`] begann.
static HURRY_UNTIL: AtomicU64 = AtomicU64::new(0);

/// So viele Threads laden gerade mit Rücksicht. Sie teilen sich den halben Kern.
static ACTIVE: AtomicU32 = AtomicU32::new(0);

/// Rücksicht überhaupt nehmen? Zum Vergleich abschaltbar.
static ENABLED: AtomicBool = AtomicBool::new(true);

/// Schaltet die Rücksicht aus oder wieder ein, auch für das, was gerade lädt.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Lädt `f` nur auf Vorrat? Dann mit Rücksicht, falls der Rechner wenige Kerne hat.
pub fn relaxed<T>(f: impl FnOnce() -> T) -> T {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    relaxed_on(cores, f)
}

fn relaxed_on<T>(cores: usize, f: impl FnOnce() -> T) -> T {
    /// Stellt den Thread zurück, auch wenn `f` abstürzt.
    struct Back(Option<Instant>);
    impl Drop for Back {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
            SINCE.with(|s| s.set(self.0));
        }
    }
    if cores > FEW_CORES {
        return f();
    }
    ACTIVE.fetch_add(1, Ordering::Relaxed);
    let _back = Back(SINCE.with(|s| s.replace(Some(Instant::now()))));
    f()
}

/// Jemand wartet auf einen Titel: Alle laden mit voller Kraft. In jedem Takt wiederholen.
pub fn hurry() {
    HURRY_UNTIL.store(now_ms().saturating_add(HURRY_MS), Ordering::Relaxed);
}

/// Arbeitet dieser Thread gerade mit Rücksicht? Dann keine Helfer starten.
pub fn is_relaxed() -> bool {
    SINCE.with(Cell::get).is_some()
        && ENABLED.load(Ordering::Relaxed)
        && now_ms() >= HURRY_UNTIL.load(Ordering::Relaxed)
}

/// Pause nach `worked` bei `threads` schonenden Threads: Zusammen belegen sie einen halben Kern.
fn rest_for(worked: Duration, threads: u32) -> Duration {
    (worked.min(MOST_WORK) * (2 * threads.clamp(1, 8) - 1)).max(Duration::from_millis(1))
}

/// Kleine Arbeitseinheit fertig: Zeit für eine Pause? Allein dauert sie so lange wie die Arbeit
/// davor, der Thread belegt also höchstens einen halben Kern. Nimmt ihm schon ein anderer Prozess die
/// Rechenzeit, zählt das mit, und die Pause wird länger. Kostet sonst fast nichts.
pub fn step() {
    let Some(since) = SINCE.with(Cell::get) else {
        return;
    };
    let worked = since.elapsed();
    if worked < WORK {
        return;
    }
    let mut rest = rest_for(worked, ACTIVE.load(Ordering::Relaxed));
    // In Stücken: Wartet plötzlich jemand, geht es gleich weiter.
    while !rest.is_zero() && is_relaxed() {
        let nap = rest.min(LONGEST_REST);
        std::thread::sleep(nap);
        rest -= nap;
    }
    SINCE.with(|s| s.set(Some(Instant::now())));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, PoisonError};

    /// [`HURRY_UNTIL`] gilt für das ganze Programm: diese Tests nacheinander.
    static ONE: Mutex<()> = Mutex::new(());

    fn calm() -> std::sync::MutexGuard<'static, ()> {
        let g = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        HURRY_UNTIL.store(0, Ordering::Relaxed);
        g
    }

    /// Dauer von `n` Arbeitseinheiten zu 25 ms.
    fn work(n: u32) -> Duration {
        let t0 = Instant::now();
        for _ in 0..n {
            std::thread::sleep(Duration::from_millis(25));
            step();
        }
        t0.elapsed()
    }

    #[test]
    fn rests_as_long_as_it_works_on_few_cores_only() {
        let _g = calm();
        assert!(!is_relaxed());
        // 4 × 25 ms Arbeit und mindestens ebenso viel Pause.
        assert!(relaxed_on(2, || work(4)) >= Duration::from_millis(200));
        assert!(!relaxed_on(8, is_relaxed), "viele Kerne: keine Rücksicht");
    }

    /// Messen meldet sich erst am Ende: Auch dann ruht der Thread so lange, wie er rechnete.
    #[test]
    fn a_long_stretch_is_paid_back() {
        let w = Duration::from_millis(400);
        assert_eq!(rest_for(w, 1), w);
        assert_eq!(rest_for(Duration::from_secs(9), 1), MOST_WORK);
    }

    #[test]
    fn switched_off_nobody_rests() {
        let _g = calm();
        set_enabled(false);
        let relaxed = relaxed_on(2, is_relaxed);
        set_enabled(true);
        assert!(!relaxed && relaxed_on(2, is_relaxed));
    }

    #[test]
    fn several_loaders_share_half_a_core() {
        let w = Duration::from_millis(20);
        for n in [1u32, 2, 3] {
            // Anteil eines Threads mal Zahl der Threads.
            let busy = f64::from(n) * w.as_secs_f64() / (w + rest_for(w, n)).as_secs_f64();
            assert!((busy - 0.5).abs() < 1e-9, "{n} Threads: {busy}");
        }
    }

    #[test]
    fn someone_waiting_ends_the_rest() {
        let _g = calm();
        relaxed_on(1, || {
            assert!(is_relaxed());
            hurry();
            assert!(!is_relaxed());
            HURRY_UNTIL.store(0, Ordering::Relaxed);
            assert!(is_relaxed(), "danach wieder mit Rücksicht");
        });
    }

    #[test]
    fn a_crash_does_not_leave_the_thread_relaxed() {
        let _g = calm();
        let r = std::panic::catch_unwind(|| relaxed_on(1, || panic!("kaputte Datei")));
        assert!(r.is_err());
        assert!(!is_relaxed());
    }
}
