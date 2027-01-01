//! Was der Moderator während der Sendung über Störungen erfährt.
//!
//! Am Pult steht nur, wobei er etwas tun kann. Was WOA selbst behebt (eine kurze Lücke, eine neu
//! aufgebaute Verbindung), geht ins Protokoll und in die Messwerte; wer es sehen will, schaltet
//! „Technische Meldungen“ ein. Anlass: „Lücken im Sendestream: 4“ verunsicherte mitten in der
//! Sendung, zu tun war nichts (31.12.2026).

use std::time::{Duration, Instant};

/// So lange darf die Leitung zum Sendeprozess fehlen, bevor der Moderator eingreifen soll. Der
/// Feeder verbindet sofort neu, und ein beendeter Prozess startet nach spätestens 5 s wieder.
const STUCK_AFTER: Duration = Duration::from_secs(20);
/// So lange darf der Sendeserver mitten in der Sendung weg sein, bevor es am Pult steht.
const OFFLINE_AFTER: Duration = Duration::from_secs(10);
/// So viele Neustarts des Sendeprozesses in [`RESTART_SPAN`] heißen: Er fängt sich nicht.
const RESTARTS: usize = 3;
const RESTART_SPAN: Duration = Duration::from_secs(300);

/// Störungen der laufenden Sendung, die nicht von selbst vorbeigehen.
#[derive(Debug, Default)]
pub struct AirTrouble {
    unlinked: Option<Instant>,
    offline: Option<Instant>,
    /// War diese Sendung schon einmal beim Server? Vorher zählt jeder Fehler sofort: Dann
    /// stimmt meist eine Einstellung nicht, und der Moderator wartet auf den Beginn.
    was_online: bool,
    restarts: Vec<Instant>,
    stuck_now: bool,
    offline_now: bool,
}

impl AirTrouble {
    /// Einmal je Takt. `linked`: Das Pult ist mit dem Sendeprozess verbunden. `online`: Der
    /// Sendeprozess ist mit dem Server verbunden (`None`: unbekannt).
    pub fn step(&mut self, on_air: bool, linked: bool, online: Option<bool>, now: Instant) {
        if !on_air {
            *self = Self::default();
            return;
        }
        let lasts = |since: &mut Option<Instant>, trouble: bool, patience: Duration| {
            if !trouble {
                *since = None;
                return false;
            }
            now.duration_since(*since.get_or_insert(now)) >= patience
        };
        self.stuck_now = lasts(&mut self.unlinked, !linked, STUCK_AFTER);
        self.was_online |= online == Some(true);
        let patience = if self.was_online {
            OFFLINE_AFTER
        } else {
            Duration::ZERO
        };
        self.offline_now = lasts(&mut self.offline, online == Some(false), patience);
    }

    /// Der Sendeprozess wurde neu gestartet. `true`: schon zu oft, der Moderator muss ran.
    pub fn restarted(&mut self, now: Instant) -> bool {
        self.restarts
            .retain(|t| now.duration_since(*t) < RESTART_SPAN);
        self.restarts.push(now);
        self.restarts.len() >= RESTARTS
    }

    /// Der Ton kommt seit [`STUCK_AFTER`] nicht mehr im Sendeprozess an.
    pub fn stuck(&self) -> bool {
        self.stuck_now
    }

    /// Der Sendeserver ist weg, und das ist kein kurzer Wackler.
    pub fn offline(&self) -> bool {
        self.offline_now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn short_drops_stay_quiet_and_long_ones_do_not() {
        let (mut a, t) = (AirTrouble::default(), Instant::now());
        a.step(true, true, Some(true), t);
        a.step(true, false, Some(false), t + s(1));
        a.step(true, false, Some(false), t + s(10));
        assert!(!a.stuck() && !a.offline(), "9 s behebt WOA selbst");
        a.step(true, false, Some(false), t + s(11));
        assert!(a.offline() && !a.stuck());
        a.step(true, false, Some(false), t + s(21));
        assert!(a.stuck());
        a.step(true, true, Some(true), t + s(22));
        assert!(!a.stuck() && !a.offline(), "wieder da: Meldung weg");
        a.step(true, false, Some(true), t + s(23));
        assert!(!a.stuck(), "die Frist beginnt neu");
    }

    /// Falsches Kennwort oder falscher Server beim Start: sofort sagen.
    #[test]
    fn a_server_that_never_answered_is_reported_at_once() {
        let (mut a, t) = (AirTrouble::default(), Instant::now());
        a.step(true, true, None, t);
        assert!(!a.offline());
        a.step(true, true, Some(false), t + s(1));
        assert!(a.offline());
        a.step(false, false, Some(false), t + s(60));
        assert!(!a.offline() && !a.stuck(), "keine Sendung, keine Störung");
    }

    #[test]
    fn only_repeated_restarts_need_the_presenter() {
        let (mut a, t) = (AirTrouble::default(), Instant::now());
        assert!(!a.restarted(t));
        assert!(!a.restarted(t + s(400)));
        assert!(!a.restarted(t + s(410)));
        assert!(a.restarted(t + s(420)), "dreimal in fünf Minuten");
    }
}
