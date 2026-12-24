//! Aussetzer (Xruns) der Ausgabe: Der Fehlerpfad des Stroms zählt lock-frei, geloggt
//! wird höchstens eine zusammengefasste Zeile je Minute (#51). Dazu `WARN audio xrun`
//! höchstens alle 10 s je Ausgang, sobald ein neuer Aussetzer da ist (#582).

use std::time::{Duration, Instant};

/// Abstand zwischen zwei Log-Zeilen.
pub const LOG_EVERY: Duration = Duration::from_secs(60);

/// Abstand zwischen zwei `WARN audio xrun` desselben Ausgangs.
pub const WARN_EVERY: Duration = Duration::from_secs(10);

/// Warnt bei einem neuen Aussetzer sofort, danach höchstens alle [`WARN_EVERY`]; was
/// dazwischen kommt, zählt in die nächste Warnung.
#[derive(Debug, Default)]
pub struct XrunGate {
    seen: u64,
    last: Option<Instant>,
}

impl XrunGate {
    /// Beginnt bei `total`: Aussetzer von früher (vor dem Start) warnen nicht.
    pub fn starting_at(total: u64) -> Self {
        Self {
            seen: total,
            last: None,
        }
    }

    /// Mit dem Zählerstand aufrufen. `Some(neu)`: jetzt warnen, `neu` Aussetzer seit der
    /// letzten Warnung.
    pub fn due(&mut self, total: u64, now: Instant) -> Option<u64> {
        if total <= self.seen {
            return None;
        }
        if let Some(t) = self.last
            && now.duration_since(t) < WARN_EVERY
        {
            return None;
        }
        let new = total - self.seen;
        self.seen = total;
        self.last = Some(now);
        Some(new)
    }
}

/// Takt der Zusammenfassung: merkt sich Zählerstand und Zeit der letzten Zeile.
#[derive(Debug)]
pub struct XrunLog {
    logged: u64,
    at: Instant,
}

impl XrunLog {
    pub fn new(now: Instant) -> Self {
        Self { logged: 0, at: now }
    }

    /// Mit dem aktuellen Zählerstand aufrufen. Ist eine Minute um, kommt die Zahl der
    /// Aussetzer seit der letzten Zeile zurück; der Aufrufer loggt sie mit seinem Kontext.
    pub fn due(&mut self, total: u64, now: Instant) -> Option<u64> {
        if now.duration_since(self.at) < LOG_EVERY {
            return None;
        }
        let new = total.saturating_sub(self.logged);
        self.logged = total;
        self.at = now;
        Some(new)
    }
}

/// Spuren, die klingen (nicht stumm; gibt es Solo, nur die Solo-Spuren), und deren
/// eingeschaltete Inserts und Plugins, für `WARN audio xrun`.
pub fn active_counts(project: &woa_model::Project) -> (u64, u64) {
    let solo = project.tracks.iter().any(|t| t.solo);
    let mut tracks = 0u64;
    let mut inserts = 0u64;
    let sounds = |t: &&woa_model::Track| !t.mute && (!solo || t.solo);
    for t in project.tracks.iter().filter(sounds) {
        tracks += 1;
        inserts += t.inserts.iter().filter(|i| !i.bypass).count() as u64;
        inserts += t.plugins.iter().filter(|p| !p.bypass).count() as u64;
    }
    (tracks, inserts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_summary_per_minute() {
        let t0 = Instant::now();
        let mut log = XrunLog::new(t0);
        assert_eq!(log.due(5, t0 + Duration::from_secs(10)), None);
        assert_eq!(log.due(7, t0 + Duration::from_secs(61)), Some(7));
        assert_eq!(log.due(9, t0 + Duration::from_secs(90)), None);
        assert_eq!(log.due(9, t0 + Duration::from_secs(122)), Some(2));
        assert_eq!(log.due(9, t0 + Duration::from_secs(190)), Some(0));
    }

    #[test]
    fn a_new_xrun_warns_at_once_then_at_most_every_ten_seconds() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut g = XrunGate::starting_at(3);
        assert_eq!(g.due(3, t0), None);
        assert_eq!(g.due(4, t0), Some(1));
        assert_eq!(g.due(6, t0 + s(5)), None);
        assert_eq!(g.due(7, t0 + s(9)), None);
        // Nach 10 s: alles seit der letzten Warnung.
        assert_eq!(g.due(7, t0 + s(10)), Some(3));
        assert_eq!(g.due(7, t0 + s(30)), None);
        assert_eq!(g.due(8, t0 + s(31)), Some(1));
    }
}
