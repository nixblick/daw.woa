//! Wache der Oberfläche über woa-streamd: Endet der Prozess mitten in der Sendung (Absturz,
//! Virenscanner, Taskmanager), startet sie ihn neu. Vorher blieb es still, bis es jemand
//! merkte, und die ON-AIR-Lampe leuchtete weiter.

use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

use crate::link::{LinkInfo, stop_daemon};

/// So lange darf ein Prozess weg sein, dessen Ende nur die alte Status-Datei verrät (die
/// Oberfläche hat ihn nicht selbst gestartet).
const LOST_AFTER: Duration = Duration::from_secs(2);
/// Abstand der Versuche; der letzte Wert gilt weiter.
const RETRY: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
];
/// So lange darf der Prozess nach „Sendung beenden“ noch brauchen, um sich zu beenden.
const EXIT_WAIT: Duration = Duration::from_millis(1500);

/// Was die Oberfläche über woa-streamd weiß.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Daemon {
    /// Der Prozess läuft oder startet gerade: nie einen zweiten daneben setzen.
    Alive,
    /// Der selbst gestartete Prozess hat sich beendet.
    Exited,
    /// Er hat sich beendet und einen Grund genannt (kein Server, kein Kennwort).
    Refused,
    /// Nicht selbst gestartet, und die Status-Datei ist alt.
    Unknown,
}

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

    /// `linked`: Der Feeder ist mit woa-streamd verbunden. `true`: jetzt neu starten.
    pub fn step(&mut self, linked: bool, daemon: Daemon, now: Instant) -> bool {
        if linked {
            self.reset();
            self.was_connected = true;
            return false;
        }
        let patience = match daemon {
            // Lebt, nur die Leitung dorthin fehlt: Der Feeder verbindet selbst neu.
            Daemon::Alive => {
                self.gone_since = None;
                return false;
            }
            // Falsche Einstellung: Ein Neustart ändert daran nichts, die Meldung steht schon da.
            Daemon::Refused if !self.was_connected => return false,
            Daemon::Exited | Daemon::Refused if self.was_connected => Duration::ZERO,
            // Beim ersten Start kurz warten: Der Grund steht erst gleich in der Status-Datei.
            _ => LOST_AFTER,
        };
        let since = *self.gone_since.get_or_insert(now);
        if now.duration_since(since) < patience || self.next.is_some_and(|t| now < t) {
            return false;
        }
        self.next = Some(now + RETRY[self.tries.min(RETRY.len() - 1)]);
        self.tries += 1;
        true
    }
}

/// Der von der Oberfläche gestartete woa-streamd. Fällt der Wert weg (Oberfläche zu), läuft
/// der Prozess weiter.
#[derive(Debug, Default)]
pub struct OwnStreamd(Option<Child>);

impl OwnStreamd {
    pub fn set(&mut self, child: Child) {
        self.0 = Some(child);
    }

    /// `fresh`: Die Status-Datei ist frisch. `refused`: Sie nennt „beendet“ mit Grund.
    pub fn state(&mut self, fresh: bool, refused: bool) -> Daemon {
        match self.0.as_mut().map(Child::try_wait) {
            Some(Ok(None)) => Daemon::Alive,
            Some(Ok(Some(_))) if refused => Daemon::Refused,
            Some(Ok(Some(_))) => Daemon::Exited,
            _ if fresh => Daemon::Alive,
            _ => Daemon::Unknown,
        }
    }

    /// Nach „Sendung beenden“: Sorgt dafür, dass der Prozess wirklich weg ist. War er beim
    /// Stopp erst am Starten, kannte ihn noch niemand, und er sendete danach ohne Oberfläche.
    pub fn finish(&mut self, link: &Path, rate: u32) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        let pid = child.id();
        let linked = || LinkInfo::read(link).is_some_and(|i| i.pid == pid);
        // Steht seine Link-Datei jetzt noch, hat er auf den Stopp nicht reagiert.
        let deaf = linked();
        let deadline = Instant::now() + EXIT_WAIT;
        while !deaf && Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            if linked() {
                stop_daemon(link, rate);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if matches!(child.try_wait(), Ok(None)) {
            tracing::warn!(
                art = "radio.streamd.killed",
                pid,
                "streamd still running after stop, ending it"
            );
            if let Err(e) = child.kill() {
                tracing::warn!(art = "radio.streamd.not_ended", pid, error = %e, "streamd not ended");
            }
            // Mit Frist: Hängt er in einem toten Netzlaufwerk, hinge sonst die Oberfläche mit.
            let deadline = Instant::now() + Duration::from_secs(1);
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Läuft in Schritten von 0,5 s und nennt die Sekunden, in denen neu gestartet wird.
    fn starts(w: &mut StreamdWatch, d: Daemon, t0: Instant, secs: u64) -> Vec<u64> {
        (0..secs * 2)
            .filter(|h| w.step(false, d, t0 + Duration::from_millis(h * 500)))
            .map(|h| h / 2)
            .collect()
    }

    #[test]
    fn a_dead_process_is_restarted_at_once_then_with_growing_distance() {
        let t0 = Instant::now();
        let mut w = StreamdWatch::default();
        assert!(!w.step(true, Daemon::Alive, t0));
        assert_eq!(
            starts(&mut w, Daemon::Exited, t0, 60),
            [0, 5, 15, 35, 55],
            "selbst gestartet: sofort"
        );
        // Wieder da: Der nächste Ausfall zählt neu.
        let t1 = t0 + Duration::from_secs(100);
        assert!(!w.step(true, Daemon::Alive, t1));
        assert_eq!(starts(&mut w, Daemon::Unknown, t1, 5), [2]);
    }

    /// Falsches Kennwort oder kein Server: kein Karussell. Lief die Sendung schon, war die
    /// Einstellung richtig, dann zählt nur, dass es weitergeht.
    #[test]
    fn a_refused_start_is_not_repeated_unless_it_worked_before() {
        let t0 = Instant::now();
        let mut w = StreamdWatch::default();
        assert_eq!(
            starts(&mut w, Daemon::Exited, t0, 1),
            [0u64; 0],
            "Grund fehlt noch"
        );
        assert_eq!(starts(&mut w, Daemon::Refused, t0, 60), [0u64; 0]);
        assert!(!w.step(true, Daemon::Alive, t0));
        assert_eq!(starts(&mut w, Daemon::Refused, t0, 4), [0]);
    }

    #[test]
    fn a_living_or_starting_process_is_left_alone() {
        let mut w = StreamdWatch::default();
        assert_eq!(starts(&mut w, Daemon::Alive, Instant::now(), 90), [0u64; 0]);
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_missed_the_stop_is_ended() {
        let tmp = tempfile::tempdir().unwrap();
        let sleep = |s: &str| std::process::Command::new("sleep").arg(s).spawn().unwrap();
        let mut own = OwnStreamd::default();
        assert_eq!(own.state(true, false), Daemon::Alive);
        assert_eq!(own.state(false, false), Daemon::Unknown);
        own.set(sleep("60"));
        assert_eq!(own.state(false, false), Daemon::Alive, "startet noch");
        let t0 = Instant::now();
        own.finish(&tmp.path().join("streamd.link"), 44_100);
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "beendet statt abgewartet"
        );
        assert_eq!(own.state(false, false), Daemon::Unknown);
        let mut gone = sleep("0");
        gone.wait().unwrap();
        own.set(gone);
        assert_eq!(own.state(true, false), Daemon::Exited);
        assert_eq!(own.state(false, true), Daemon::Refused);
    }
}
