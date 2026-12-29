//! Pausen des Sende-Takts messen: wie lange, wie viel davon eigene Arbeit, wie viel Speicher frei.
//!
//! `stalls` zählt nur Rückstand, der Ton gekostet hat, und sagt nicht, woran es lag. Hier zählt
//! jede Pause ab [`GAP`]. Ist fast nichts davon Arbeit, bekam der Prozess vom Rechner keine
//! Rechenzeit; ist fast alles Arbeit, stand der Takt in einem eigenen Schritt oder wurde mitten
//! darin angehalten: „Arbeit“ ist vergangene Zeit, nicht Rechenzeit. Welcher Schritt es war,
//! zeigen die Zusatzwerte [`woa_radio::codes::STREAMD_GAP_LOCK_MS`] und
//! [`woa_radio::codes::STREAMD_GAP_BLOCKS`].

use std::time::{Duration, Instant};

/// Ab hier zählt eine Pause. Üblich sind 5 bis 20 ms zwischen zwei Runden.
pub const GAP: Duration = Duration::from_millis(500);
/// So lange behält der Status eine Pause, wenn danach nur kürzere kommen: Sonst verdeckte ein
/// kleiner Nachläufer den großen Hänger, bevor die Oberfläche ihn liest.
const HOLD: Duration = Duration::from_secs(30);

/// Eine Pause des Sende-Takts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub ms: u64,
    /// Davon in der eigenen Runde verbracht, der Rest im Schlaf danach.
    pub work_ms: u64,
}

/// Misst von Rundenbeginn zu Rundenbeginn.
#[derive(Debug, Default)]
pub struct GapWatch {
    start: Option<Instant>,
    rest: Option<Instant>,
    /// Pausen seit Start der Sendung.
    pub count: u32,
    kept: Option<(Gap, Instant)>,
}

impl GapWatch {
    /// Eine Runde beginnt. Liefert die Pause, wenn seit der vorigen zu viel Zeit verging.
    pub fn begin(&mut self, now: Instant) -> Option<Gap> {
        let prev = self.start.replace(now)?;
        let rest = self.rest.take().unwrap_or(now);
        let total = now.saturating_duration_since(prev);
        if total < GAP {
            return None;
        }
        let gap = Gap {
            ms: total.as_millis() as u64,
            work_ms: rest.saturating_duration_since(prev).as_millis() as u64,
        };
        self.count = self.count.saturating_add(1);
        Some(gap)
    }

    /// Die Runde ist fertig, jetzt schläft der Takt.
    pub fn rest(&mut self, now: Instant) {
        self.rest = Some(now);
    }

    /// Ob `gap` in den Status gehört: die längste der letzten [`HOLD`].
    pub fn keep(&mut self, gap: Gap, now: Instant) -> bool {
        let newer = self
            .kept
            .is_none_or(|(old, at)| gap.ms >= old.ms || now.saturating_duration_since(at) >= HOLD);
        if newer {
            self.kept = Some((gap, now));
        }
        newer
    }
}

/// Freier Arbeitsspeicher des Rechners in MB, `None` wenn unbekannt.
pub fn free_memory_mb() -> Option<u64> {
    memory().map(|(free, _)| free)
}

/// (frei, gesamt) in MB.
#[cfg(target_os = "linux")]
pub(crate) fn memory() -> Option<(u64, u64)> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(target_os = "linux")]
fn parse_meminfo(meminfo: &str) -> Option<(u64, u64)> {
    let mb = |key: &str| -> Option<u64> {
        let line = meminfo.lines().find(|l| l.starts_with(key))?;
        let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb / 1024)
    };
    Some((mb("MemAvailable:")?, mb("MemTotal:")?))
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn memory() -> Option<(u64, u64)> {
    None
}

/// (frei, gesamt) in MB, ohne neue Abhängigkeit (wie `woa-telemetry`).
#[cfg(windows)]
pub(crate) fn memory() -> Option<(u64, u64)> {
    /// `MEMORYSTATUSEX` (sysinfoapi.h).
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatus {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatus) -> i32;
    }
    let mut m = MemoryStatus {
        length: std::mem::size_of::<MemoryStatus>() as u32,
        ..MemoryStatus::default()
    };
    // SAFETY: Die Struktur lebt bis zum Ende des Aufrufs, hat das SDK-Layout und `length`
    // nennt ihre Größe.
    let ok = unsafe { GlobalMemoryStatusEx(&raw mut m) };
    const MB: u64 = 1024 * 1024;
    (ok != 0).then_some((m.avail_phys / MB, m.total_phys / MB))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_gap_is_split_into_work_and_sleep() {
        let t = Instant::now();
        let mut w = GapWatch::default();
        assert_eq!(w.begin(t), None, "erste Runde");
        w.rest(t + ms(2));
        assert_eq!(w.begin(t + ms(20)), None, "üblicher Takt");
        // Im Schlaf hängen geblieben: der Rechner.
        w.rest(t + ms(22));
        let slept = w.begin(t + ms(1520));
        assert_eq!(
            slept,
            Some(Gap {
                ms: 1500,
                work_ms: 2
            })
        );
        // In der Runde hängen geblieben: ein eigener Schritt.
        w.rest(t + ms(2520));
        let worked = w.begin(t + ms(2525));
        assert_eq!(
            worked,
            Some(Gap {
                ms: 1005,
                work_ms: 1000
            })
        );
        assert_eq!(w.count, 2);
    }

    #[test]
    fn a_small_gap_does_not_hide_the_big_one_before_it() {
        let t = Instant::now();
        let mut w = GapWatch::default();
        let gap = |ms| Gap { ms, work_ms: 0 };
        assert!(w.keep(gap(3000), t));
        assert!(!w.keep(gap(600), t + ms(5_000)));
        assert!(w.keep(gap(4000), t + ms(6_000)));
        assert!(w.keep(gap(600), t + ms(36_000)));
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn free_memory_is_known() {
        assert!(free_memory_mb().is_some_and(|mb| mb > 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn meminfo_is_read_in_mb() {
        let text = "MemTotal: 8000000 kB\nMemFree: 1 kB\nMemAvailable:  2048000 kB\n";
        assert_eq!(parse_meminfo(text), Some((2000, 7812)));
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None);
    }
}
