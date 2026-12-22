//! Wache der Oberfläche über woa-streamd: Endet der Prozess mitten in der Sendung (Absturz,
//! Virenscanner, Taskmanager), startet sie ihn neu. Vorher blieb es still, bis es jemand
//! merkte, und die ON-AIR-Lampe leuchtete weiter.

use std::time::{Duration, Instant};

/// So lange darf ein Prozess weg sein, der schon verbunden war.
const LOST_AFTER: Duration = Duration::from_secs(2);
/// So lange darf der erste Start dauern (Virenscanner prüft die Datei).
const FIRST_AFTER: Duration = Duration::from_secs(12);
/// Abstand der Versuche; der letzte Wert gilt weiter.
const RETRY: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
];

/// Entscheidet je Takt, ob woa-streamd neu gestartet werden soll.
#[derive(Debug, Default)]
pub struct StreamdWatch {
    was_connected: bool,
    gone_since: Option<Instant>,
    next: Option<Instant>,
    tries: usize,
}

impl StreamdWatch {
    /// Neue Sendung oder Sendung beendet.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// `linked`: Der Feeder ist mit woa-streamd verbunden. `running`: Dessen Status-Datei ist
    /// frisch. `true`: jetzt neu starten.
    pub fn step(&mut self, linked: bool, running: bool, now: Instant) -> bool {
        if linked {
            self.reset();
            self.was_connected = true;
            return false;
        }
        if running {
            // Lebt, nur die Leitung dorthin fehlt: Der Feeder verbindet selbst neu.
            self.gone_since = None;
            return false;
        }
        let since = *self.gone_since.get_or_insert(now);
        let patience = if self.was_connected {
            LOST_AFTER
        } else {
            FIRST_AFTER
        };
        if now.duration_since(since) < patience || self.next.is_some_and(|t| now < t) {
            return false;
        }
        self.next = Some(now + RETRY[self.tries.min(RETRY.len() - 1)]);
        self.tries += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Läuft in Schritten von 0,5 s und nennt die Sekunden, in denen neu gestartet wird.
    fn starts(w: &mut StreamdWatch, t0: Instant, secs: std::ops::Range<u64>) -> Vec<u64> {
        (secs.start * 2..secs.end * 2)
            .filter(|h| w.step(false, false, t0 + Duration::from_millis(h * 500)))
            .map(|h| h / 2)
            .collect()
    }

    #[test]
    fn a_dead_process_is_restarted_with_growing_distance() {
        let t0 = Instant::now();
        let mut w = StreamdWatch::default();
        assert!(!w.step(true, true, t0));
        assert_eq!(starts(&mut w, t0, 0..60), [2, 7, 17, 37, 57]);
        // Wieder da: Der nächste Ausfall zählt neu.
        let t1 = t0 + Duration::from_secs(100);
        assert!(!w.step(true, true, t1));
        assert_eq!(starts(&mut w, t1, 0..4), [2]);
    }

    #[test]
    fn a_slow_first_start_does_not_begin_a_second_process() {
        let t0 = Instant::now();
        let mut w = StreamdWatch::default();
        assert_eq!(starts(&mut w, t0, 0..13), [12]);
    }

    #[test]
    fn a_living_process_is_left_alone() {
        let t0 = Instant::now();
        let mut w = StreamdWatch::default();
        assert!(!w.step(true, true, t0));
        for s in 0..60 {
            assert!(!w.step(false, true, t0 + Duration::from_secs(s)));
        }
    }
}
