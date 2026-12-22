//! Vorab-Dekodieren (#595): ein Hintergrund-Thread liest und misst die Titel, die als
//! Nächstes gespielt werden (Cue-Titel, nächster Titel). Der Control-Thread nimmt den fertigen
//! Puffer, statt beim Drücken von „Start“ selbst zu dekodieren und alle anderen Befehle
//! (Deck, Carts, Stopp) so lange warten zu lassen.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::audio::{Measured, Stereo, file_stamp, load_stereo, measure};

/// Höchstens so viele fertige Titel liegen im Speicher (Cue-Titel, nächster, ein Reserve).
const MAX_READY: usize = 3;

/// So lange wartet der Sendeablauf auf einen laufenden Vorab-Auftrag, danach lädt er selbst
/// (Thread hängt oder ist tot).
const PENDING_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// Liegt ein Auftrag so lange ohne Ergebnis, gilt der Thread als hängend oder tot: Ein neuer
/// Auftrag ersetzt ihn (startet den Thread neu); beim zweiten Mal gilt die Datei als nicht
/// lesbar, damit kein Deck für immer „lädt“ (Review 22.12.2026).
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(120);

/// Ein fertig dekodierter und gemessener Titel.
pub struct Preloaded {
    pub stereo: Stereo,
    pub measured: Measured,
    /// Dauer von Dekodieren und Messen in ms (fürs Log).
    pub decode_ms: u64,
    pub measure_ms: u64,
}

enum Slot {
    /// Seit wann, und wie oft schon angefordert.
    Pending(Instant, u8),
    /// Nicht lesbar, mit Grund ([`Preloader::take_failed`]).
    Failed(String),
    Ready {
        stamp: Option<String>,
        item: Box<Preloaded>,
    },
}

struct Cache {
    slots: HashMap<PathBuf, Slot>,
    /// Reihenfolge der Anforderung, älteste vorn.
    order: Vec<PathBuf>,
}

/// Cache plus Thread. Der Thread startet erst bei der ersten Anforderung und endet, wenn
/// der Controller verschwindet.
pub struct Preloader {
    rate: u32,
    /// Lautheit, Cues und Gesang messen (Sendeablauf); aus fürs Vorhören.
    measure: bool,
    cache: Arc<Mutex<Cache>>,
    tx: Option<Sender<PathBuf>>,
}

impl Preloader {
    pub fn new(rate: u32) -> Self {
        Self::with_measure(rate, true)
    }

    /// Nur dekodieren, nicht messen (Vorhören).
    pub fn plain(rate: u32) -> Self {
        Self::with_measure(rate, false)
    }

    /// Abtastrate, in der dieser Lader dekodiert.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    fn with_measure(rate: u32, measure: bool) -> Self {
        Self {
            rate,
            measure,
            cache: Arc::new(Mutex::new(Cache {
                slots: HashMap::new(),
                order: Vec::new(),
            })),
            tx: None,
        }
    }

    /// Fordert `path` an, falls er nicht schon angefordert oder fertig ist.
    pub fn request(&mut self, path: &Path) {
        {
            let Ok(mut c) = self.cache.lock() else {
                return;
            };
            // Fertig oder in Arbeit: nichts tun. Ein alter Fehler wird neu versucht, ein
            // hängender Auftrag einmal neu gestellt.
            let mut tries = 1u8;
            match c.slots.get(path) {
                Some(Slot::Ready { .. }) => return,
                Some(Slot::Pending(t, _)) if t.elapsed() < STALE_AFTER => return,
                Some(Slot::Pending(_, n)) if *n >= 2 => {
                    c.slots.insert(
                        path.to_path_buf(),
                        Slot::Failed("Lesen abgebrochen (Datei zu groß oder beschädigt?)".into()),
                    );
                    return;
                }
                Some(Slot::Pending(_, n)) => {
                    tries = n + 1;
                    // Thread hängt oder ist tot: einen neuen starten.
                    self.tx = None;
                }
                _ => {}
            }
            c.slots.remove(path);
            c.order.retain(|p| p != path);
            // Platz schaffen: älteste angeforderte Einträge raus (laufende Aufträge
            // landen dann nirgends, siehe Thread).
            while c.order.len() >= MAX_READY {
                let old = c.order.remove(0);
                c.slots.remove(&old);
            }
            c.slots
                .insert(path.to_path_buf(), Slot::Pending(Instant::now(), tries));
            c.order.push(path.to_path_buf());
        }
        if self.tx.is_none() {
            self.tx = self.spawn();
        }
        if let Some(tx) = &self.tx
            && tx.send(path.to_path_buf()).is_err()
        {
            // Thread beendet: beim nächsten Mal neu starten.
            self.tx = None;
            if let Ok(mut c) = self.cache.lock() {
                c.slots.remove(path);
                c.order.retain(|p| p != path);
            }
        }
    }

    fn spawn(&self) -> Option<Sender<PathBuf>> {
        let (tx, rx) = channel::<PathBuf>();
        let (cache, rate, with_measure) = (Arc::clone(&self.cache), self.rate, self.measure);
        let spawned = std::thread::Builder::new()
            .name("woa-radio-preload".into())
            .spawn(move || {
                for p in rx {
                    // Schon verdrängt: nicht mehr dekodieren.
                    let wanted = cache.lock().is_ok_and(|c| c.slots.contains_key(&p));
                    if !wanted {
                        continue;
                    }
                    let stamp = file_stamp(&p);
                    let t0 = Instant::now();
                    let loaded = load_stereo(&p, rate);
                    let decode_ms = t0.elapsed().as_millis() as u64;
                    let Ok(mut c) = cache.lock() else {
                        return;
                    };
                    match loaded {
                        Ok(stereo) => {
                            drop(c);
                            let t1 = Instant::now();
                            let measured = if with_measure {
                                measure(&stereo, rate)
                            } else {
                                Measured {
                                    lufs: None,
                                    peak_db: None,
                                    seconds: stereo.frames() as f64 / f64::from(rate.max(1)),
                                    auto_cues: crate::cues::Cues::default(),
                                    vocal: None,
                                    vocal_skip: None,
                                }
                            };
                            let measure_ms = t1.elapsed().as_millis() as u64;
                            let Ok(mut c) = cache.lock() else {
                                return;
                            };
                            if let Some(slot) = c.slots.get_mut(&p) {
                                *slot = Slot::Ready {
                                    stamp,
                                    item: Box::new(Preloaded {
                                        stereo,
                                        measured,
                                        decode_ms,
                                        measure_ms,
                                    }),
                                };
                            }
                        }
                        Err(e) => {
                            // Der Fehler wird beim echten Laden gemeldet; Decks und Vorhören
                            // holen ihn mit `take_failed`, statt endlos neu anzufordern.
                            tracing::debug!(error = %e, "preload failed");
                            if let Some(slot) = c.slots.get_mut(&p) {
                                *slot = Slot::Failed(e);
                            }
                        }
                    }
                }
            });
        match spawned {
            Ok(_) => Some(tx),
            Err(e) => {
                tracing::warn!(art = "radio.preload_failed", error = %e, "preload thread failed");
                None
            }
        }
    }

    /// Nimmt den fertigen Titel heraus. `None`: nicht (mehr) fertig oder die Datei hat sich
    /// geändert; dann lädt der Aufrufer selbst.
    pub fn take(&mut self, path: &Path) -> Option<Preloaded> {
        let mut c = self.cache.lock().ok()?;
        if !matches!(c.slots.get(path), Some(Slot::Ready { .. })) {
            return None;
        }
        c.order.retain(|p| p != path);
        match c.slots.remove(path) {
            Some(Slot::Ready { stamp, item }) if stamp == file_stamp(path) => Some(*item),
            _ => None,
        }
    }

    /// Wird `path` gerade vorab geladen (höchstens [`PENDING_MAX`] lang gilt das)? Dann wartet
    /// der Aufrufer, statt selbst zu dekodieren und den Control-Thread zu blockieren.
    pub fn is_pending(&self, path: &Path) -> bool {
        self.cache.lock().is_ok_and(
            |c| matches!(c.slots.get(path), Some(Slot::Pending(t, _)) if t.elapsed() < PENDING_MAX),
        )
    }

    /// Grund, falls `path` nicht lesbar war (nimmt den Eintrag heraus).
    pub fn take_failed(&mut self, path: &Path) -> Option<String> {
        let mut c = self.cache.lock().ok()?;
        if !matches!(c.slots.get(path), Some(Slot::Failed(_))) {
            return None;
        }
        c.order.retain(|p| p != path);
        match c.slots.remove(path) {
            Some(Slot::Failed(e)) => Some(e),
            _ => None,
        }
    }

    /// Ist `path` fertig (ohne ihn herauszunehmen)?
    pub fn is_ready(&self, path: &Path) -> bool {
        self.cache
            .lock()
            .is_ok_and(|c| matches!(c.slots.get(path), Some(Slot::Ready { .. })))
    }
}
