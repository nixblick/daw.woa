//! Vorab-Dekodieren (#595): ein Hintergrund-Thread liest und misst die Titel, die als
//! Nächstes gespielt werden (Cue-Titel, nächster Titel). Der Control-Thread nimmt den fertigen
//! Puffer, statt beim Drücken von „Start“ selbst zu dekodieren und alle anderen Befehle
//! (Deck, Carts, Stopp) so lange warten zu lassen.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use woa_engine::pace;

use crate::audio::{Measured, Stereo, file_stamp, load_stereo, measure, suggest_cues};

/// Höchstens so viele fertige Titel liegen im Speicher (Cue-Titel, nächster, ein Reserve).
pub(crate) const MAX_READY: usize = 3;

/// Stand eines Auftrags ([`Preloader::poll`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Poll {
    /// Fertig: [`Preloader::take`] liefert den Titel.
    Ready,
    /// In Arbeit (falls nötig eben erst angefordert).
    Pending,
    /// Nicht lesbar: [`Preloader::take_failed`] liefert den Grund.
    Failed,
}

/// Ein fertig dekodierter und gemessener Titel.
pub struct Preloaded {
    pub stereo: Stereo,
    pub measured: Measured,
    /// Dauer von Dekodieren und Messen in ms (fürs Log).
    pub decode_ms: u64,
    pub measure_ms: u64,
}

enum Slot {
    /// Bei welchem Thread (Zählung seit Programmstart) und zum wievielten Mal angefordert.
    Pending(u32, u8),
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
    /// Wartet auf den Thread, vorn zuerst ([`Preloader::hurry`] stellt nach vorn).
    queue: VecDeque<PathBuf>,
    /// Schon bekannte Messwerte ([`Preloader::request_measured`]): Das Messen kostet fast so viel
    /// wie das Lesen und entfällt dann.
    known: HashMap<PathBuf, Known>,
}

/// Messwerte eines Titels und der Dateistand, für den sie gelten.
#[derive(Debug, Clone)]
pub struct Known {
    pub stamp: String,
    pub measured: Measured,
}

/// Cache plus Thread. Der Thread startet erst bei der ersten Anforderung und endet, wenn
/// der Controller verschwindet.
pub struct Preloader {
    rate: u32,
    /// Lautheit, Cues und Gesang messen (Sendeablauf); aus fürs Vorhören.
    measure: bool,
    /// Lädt nur auf Vorrat: auf wenigen Kernen mit Rücksicht ([`pace`]).
    gentle: bool,
    cache: Arc<Mutex<Cache>>,
    /// Weckt den Thread einmal je Auftrag; welcher drankommt, sagt `Cache::queue`.
    tx: Option<Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Zweiter Thread für eine Datei, auf die jemand wartet ([`Self::hurry`]).
    rush: Option<std::thread::JoinHandle<()>>,
    /// Zählt die gestarteten Threads: Aufträge eines beendeten Threads sind verloren.
    generation: u32,
    /// Höchstens so viele Einträge (fertig oder in Arbeit).
    capacity: usize,
}

impl Preloader {
    pub fn new(rate: u32) -> Self {
        Self::with_measure(rate, true)
    }

    /// Wie [`Self::new`], mit Platz für `capacity` Dateien (Zeit-Events).
    pub fn with_capacity(rate: u32, capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            ..Self::with_measure(rate, true)
        }
    }

    /// Nur dekodieren, nicht messen (Vorhören).
    pub fn plain(rate: u32) -> Self {
        Self::with_measure(rate, false)
    }

    /// Lädt lange vor dem Bedarf und nimmt deshalb auf wenigen Kernen Rücksicht, bis jemand
    /// wartet ([`Self::hurry`], [`pace::hurry`]).
    pub fn in_advance(mut self) -> Self {
        self.gentle = true;
        self
    }

    /// Abtastrate, in der dieser Lader dekodiert.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    fn with_measure(rate: u32, measure: bool) -> Self {
        Self {
            rate,
            measure,
            gentle: false,
            cache: Arc::new(Mutex::new(Cache {
                slots: HashMap::new(),
                order: Vec::new(),
                queue: VecDeque::new(),
                known: HashMap::new(),
            })),
            tx: None,
            thread: None,
            rush: None,
            generation: 0,
            capacity: MAX_READY,
        }
    }

    /// Arbeitet der Thread, bei dem ein Auftrag mit dieser Zählung liegt, noch?
    fn alive(&self, generation: u32) -> bool {
        generation == self.generation && self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stand von `path`; fordert ihn an, wenn er fehlt. Jeden Takt aufrufbar. Eine Datei darf
    /// beliebig lange brauchen: Es zählt, ob der Thread lebt, nicht die Zeit, sonst läse ein
    /// zweiter Auftrag dieselbe langsame Datei noch einmal.
    pub fn poll(&mut self, path: &Path) -> Poll {
        let stale = {
            let Ok(c) = self.cache.lock() else {
                return Poll::Failed;
            };
            match c.slots.get(path) {
                Some(Slot::Failed(_)) => return Poll::Failed,
                Some(Slot::Ready { stamp, .. }) if *stamp == file_stamp(path) => {
                    return Poll::Ready;
                }
                // Datei seitdem geändert: neu lesen.
                Some(Slot::Ready { .. }) => true,
                _ => false,
            }
        };
        if stale {
            self.forget(path);
        }
        self.request(path);
        if self
            .cache
            .lock()
            .is_ok_and(|c| matches!(c.slots.get(path), Some(Slot::Failed(_))))
        {
            return Poll::Failed;
        }
        Poll::Pending
    }

    /// Platz für `capacity` Dateien; was darüber liegt, fällt heraus, Ältestes zuerst und `keep`
    /// zuletzt.
    pub(crate) fn set_capacity(&mut self, capacity: usize, keep: &[PathBuf]) {
        self.capacity = capacity.max(1);
        if let Ok(mut c) = self.cache.lock() {
            while c.order.len() > self.capacity {
                let k = c.order.iter().position(|p| !keep.contains(p));
                let old = c.order.remove(k.unwrap_or(0));
                c.slots.remove(&old);
            }
        }
    }

    /// Ist `path` fertig, in Arbeit oder als unlesbar bekannt?
    pub(crate) fn knows(&self, path: &Path) -> bool {
        self.cache.lock().is_ok_and(|c| c.slots.contains_key(path))
    }

    /// Verwirft alles außer `paths`. Was gerade gelesen wird, landet danach nirgends.
    pub(crate) fn keep_only(&self, paths: &[PathBuf]) {
        if let Ok(mut c) = self.cache.lock() {
            c.slots.retain(|p, _| paths.contains(p));
            c.order.retain(|p| paths.contains(p));
            c.queue.retain(|p| paths.contains(p));
            c.known.retain(|p, _| paths.contains(p));
        }
    }

    fn forget(&self, path: &Path) {
        if let Ok(mut c) = self.cache.lock() {
            c.slots.remove(path);
            c.order.retain(|p| p != path);
        }
    }

    /// Wie [`Self::request`]. `known`: Messung dieses Titels; gilt sie noch, wird nur gelesen.
    pub fn request_measured(&mut self, path: &Path, known: Option<Known>) {
        if let Ok(mut c) = self.cache.lock()
            && !c.slots.contains_key(path)
        {
            match known {
                Some(m) => c.known.insert(path.to_path_buf(), m),
                None => c.known.remove(path),
            };
        }
        self.request(path);
    }

    /// Fordert `path` an, falls er nicht schon angefordert oder fertig ist. Ein alter Fehler
    /// wird neu versucht.
    pub fn request(&mut self, path: &Path) {
        let (state, tries) = {
            let Ok(mut c) = self.cache.lock() else {
                return;
            };
            match c.slots.get(path) {
                Some(Slot::Ready { .. }) => {
                    // Wieder gewünscht: Er soll nicht als Ältester herausfallen.
                    c.order.retain(|p| p != path);
                    c.order.push(path.to_path_buf());
                    return;
                }
                Some(Slot::Pending(g, n)) => (Some(*g), *n),
                _ => (None, 0),
            }
        };
        if let Some(g) = state {
            if self.alive(g) {
                return;
            }
            if tries >= 2 {
                // Zweimal ging der Thread über dieser Datei verloren.
                if let Ok(mut c) = self.cache.lock() {
                    c.slots.insert(
                        path.to_path_buf(),
                        Slot::Failed("Lesen abgebrochen (Datei beschädigt?)".into()),
                    );
                }
                return;
            }
        }
        if !self.alive(self.generation) {
            self.spawn();
        }
        let Some(tx) = &self.tx else {
            return;
        };
        if let Ok(mut c) = self.cache.lock() {
            c.slots.remove(path);
            c.order.retain(|p| p != path);
            // Platz schaffen: älteste angeforderte Einträge raus (laufende Aufträge
            // landen dann nirgends, siehe Thread).
            while c.order.len() >= self.capacity {
                let old = c.order.remove(0);
                c.slots.remove(&old);
            }
            c.slots.insert(
                path.to_path_buf(),
                Slot::Pending(self.generation, tries + 1),
            );
            c.order.push(path.to_path_buf());
            c.queue.retain(|p| p != path);
            c.queue.push_back(path.to_path_buf());
        }
        // Scheitert das Senden, ist der Thread beendet: der nächste Aufruf startet ihn neu.
        let _ = tx.send(());
    }

    /// Auf `path` wartet jemand (Taste gedrückt): sofort lesen. Sitzt der Thread gerade an einer
    /// anderen, vielleicht stundenlangen Datei, übernimmt ein zweiter. Ist auch der beschäftigt,
    /// kommt `path` als Nächstes dran. Jeden Takt aufrufbar, solange jemand wartet.
    pub fn hurry(&mut self, path: &Path) {
        if self.gentle {
            pace::hurry();
        }
        {
            let Ok(mut c) = self.cache.lock() else {
                return;
            };
            // Nicht in der Schlange: fertig, schon in Arbeit oder nie angefordert.
            let Some(k) = c.queue.iter().position(|p| p == path) else {
                return;
            };
            c.queue.remove(k);
            if self.rush.as_ref().is_some_and(|t| !t.is_finished()) {
                c.queue.push_front(path.to_path_buf());
                return;
            }
        }
        let (cache, rate, with_measure) = (Arc::clone(&self.cache), self.rate, self.measure);
        let p = path.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("woa-radio-rush".into())
            .spawn(move || decode_into(&cache, &p, rate, with_measure));
        match spawned {
            Ok(t) => self.rush = Some(t),
            Err(e) => {
                tracing::warn!(art = "radio.preload_failed", error = %e, "rush thread failed");
                if let Ok(mut c) = self.cache.lock() {
                    c.queue.push_front(path.to_path_buf());
                }
            }
        }
    }

    fn spawn(&mut self) {
        let (tx, rx) = channel::<()>();
        // Reste eines beendeten Threads: Wer sie noch braucht, fordert sie neu an.
        if let Ok(mut c) = self.cache.lock() {
            c.queue.clear();
        }
        let (cache, rate, with_measure) = (Arc::clone(&self.cache), self.rate, self.measure);
        let gentle = self.gentle;
        let spawned = std::thread::Builder::new()
            .name("woa-radio-preload".into())
            .spawn(move || {
                for () in rx {
                    // Schon verdrängt: nicht mehr dekodieren.
                    let next = cache.lock().ok().and_then(|mut c| {
                        let p = c.queue.pop_front()?;
                        if !c.slots.contains_key(&p) {
                            c.known.remove(&p);
                            return None;
                        }
                        Some(p)
                    });
                    let Some(p) = next else {
                        continue;
                    };
                    let job = || decode_into(&cache, &p, rate, with_measure);
                    if gentle {
                        pace::relaxed(job);
                    } else {
                        job();
                    }
                }
            });
        match spawned {
            Ok(t) => {
                self.generation = self.generation.wrapping_add(1);
                self.thread = Some(t);
                self.tx = Some(tx);
            }
            Err(e) => {
                tracing::warn!(art = "radio.preload_failed", error = %e, "preload thread failed");
                self.thread = None;
                self.tx = None;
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

    /// Wie [`Self::take`], ohne nachzusehen, ob die Datei noch da und unverändert ist: Der
    /// Aufrufer darf nicht auf die Platte warten (Sende-Takt), und ein Titel im Speicher spielt
    /// auch ohne Laufwerk.
    pub fn take_loaded(&mut self, path: &Path) -> Option<Preloaded> {
        let mut c = self.cache.lock().ok()?;
        if !matches!(c.slots.get(path), Some(Slot::Ready { .. })) {
            return None;
        }
        c.order.retain(|p| p != path);
        match c.slots.remove(path) {
            Some(Slot::Ready { item, .. }) => Some(*item),
            _ => None,
        }
    }

    /// Wird `path` gerade vorab geladen? Dann wartet der Aufrufer, statt selbst zu dekodieren
    /// und den Control-Thread zu blockieren.
    pub fn is_pending(&self, path: &Path) -> bool {
        self.cache
            .lock()
            .is_ok_and(|c| matches!(c.slots.get(path), Some(Slot::Pending(g, _)) if self.alive(*g)))
    }

    /// Lädt gerade irgendetwas?
    pub(crate) fn any_pending(&self) -> bool {
        self.cache.lock().is_ok_and(|c| {
            c.slots
                .values()
                .any(|s| matches!(s, Slot::Pending(g, _) if self.alive(*g)))
        })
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

/// Liest (und misst) `p` und legt das Ergebnis in seinen Platz, falls es ihn noch gibt.
fn decode_into(cache: &Mutex<Cache>, p: &Path, rate: u32, with_measure: bool) {
    let stamp = file_stamp(p);
    let known = cache
        .lock()
        .ok()
        .and_then(|mut c| c.known.remove(p))
        .filter(|k| stamp.as_ref() == Some(&k.stamp))
        .map(|k| k.measured);
    let t0 = Instant::now();
    let loaded = guarded(|| load_stereo(p, rate));
    let decode_ms = t0.elapsed().as_millis() as u64;
    let Ok(mut c) = cache.lock() else {
        return;
    };
    match loaded {
        Ok(stereo) => {
            drop(c);
            let t1 = Instant::now();
            let plain = Measured {
                lufs: None,
                peak_db: None,
                seconds: stereo.frames() as f64 / f64::from(rate.max(1)),
                auto_cues: crate::cues::Cues::default(),
                vocal: None,
                vocal_skip: None,
            };
            let measured = if let Some(m) = known.filter(|_| with_measure) {
                // Decks brauchen den Cue-Vorschlag, der Rest steht fest.
                let auto_cues = guarded(|| Ok(suggest_cues(&stereo.left, &stereo.right, rate)))
                    .unwrap_or_default();
                Measured { auto_cues, ..m }
            } else if with_measure {
                guarded(|| Ok(measure(&stereo, rate))).unwrap_or(plain)
            } else {
                plain
            };
            let measure_ms = t1.elapsed().as_millis() as u64;
            let Ok(mut c) = cache.lock() else {
                return;
            };
            if let Some(slot) = c.slots.get_mut(p) {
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
            if let Some(slot) = c.slots.get_mut(p) {
                *slot = Slot::Failed(e);
            }
        }
    }
}

/// Führt `f` aus und macht aus einem Absturz des Dekoders (kaputte Datei) einen Fehler, damit
/// der Hintergrund-Thread die übrigen Dateien weiter liest.
pub(crate) fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        tracing::warn!(art = "radio.decode_panicked", "decoder panicked");
        Err("Datei beschädigt (Lesen abgebrochen)".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(p: &mut Preloader, path: &Path) -> Poll {
        let t0 = Instant::now();
        loop {
            match p.poll(path) {
                Poll::Pending => {
                    assert!(t0.elapsed().as_secs() < 60, "nie fertig");
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                done => return done,
            }
        }
    }

    #[test]
    fn unreadable_file_ends_as_failed_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("kaputt.wav");
        std::fs::write(&bad, b"kein wav").unwrap();
        let mut p = Preloader::new(48_000);
        assert_eq!(wait(&mut p, &bad), Poll::Failed);
        assert_eq!(
            p.poll(&bad),
            Poll::Failed,
            "bleibt, bis jemand den Grund holt"
        );
        assert!(p.take_failed(&bad).is_some());
        assert!(p.take_failed(&bad).is_none());
    }

    /// Ein schon gemessener Titel wird nur gelesen; seine Werte bleiben, der Cue-Vorschlag für
    /// ein Deck kommt trotzdem dazu.
    #[test]
    fn known_values_are_not_measured_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        for k in 0..96_000 {
            // Eine Sekunde Stille, dann Ton.
            let loud = if k % 100 < 50 { 9_000i16 } else { -9_000 };
            w.write_sample(if k < 48_000 { 0 } else { loud }).unwrap();
        }
        w.finalize().unwrap();
        let known = Measured {
            lufs: Some(-77.0),
            peak_db: Some(-66.0),
            seconds: 2.0,
            auto_cues: crate::cues::Cues::default(),
            vocal: Some(1.5),
            vocal_skip: None,
        };
        let mut p = Preloader::new(48_000).in_advance();
        let stamped = |stamp: &str| {
            Some(Known {
                stamp: stamp.into(),
                measured: known,
            })
        };
        p.request_measured(&path, stamped(&file_stamp(&path).unwrap()));
        assert_eq!(wait(&mut p, &path), Poll::Ready);
        let m = p.take(&path).unwrap().measured;
        assert_eq!((m.lufs, m.vocal), (Some(-77.0), Some(1.5)));
        assert!(m.auto_cues.start() > 0.5, "{:?}", m.auto_cues);
        // Ohne bekannte Werte misst er wie bisher, auch direkt danach.
        assert_eq!(wait(&mut p, &path), Poll::Ready);
        assert_ne!(p.take(&path).unwrap().measured.lufs, Some(-77.0));
        // Ein Rest von vorhin zählt nicht, wenn neu gemessen werden soll.
        let rest = stamped(&file_stamp(&path).unwrap()).unwrap();
        p.cache.lock().unwrap().known.insert(path.clone(), rest);
        p.request_measured(&path, None);
        assert_eq!(wait(&mut p, &path), Poll::Ready);
        assert_ne!(p.take(&path).unwrap().measured.lufs, Some(-77.0));
        // Die Datei wurde seit der Messung ersetzt: neu messen.
        p.request_measured(&path, stamped("1-1"));
        assert_eq!(wait(&mut p, &path), Poll::Ready);
        assert_ne!(p.take(&path).unwrap().measured.lufs, Some(-77.0));
    }

    /// Stirbt der Thread, startet er einmal neu; danach gilt die Datei als nicht lesbar.
    #[test]
    fn dead_thread_does_not_leave_a_job_pending_forever() {
        let path = Path::new("/gibt/es/nicht.wav");
        let mut p = Preloader::new(48_000);
        for (tries, want) in [(1u8, true), (2, false)] {
            // Auftrag bei einem Thread, den es nicht mehr gibt.
            let gone = p.generation.wrapping_add(7);
            p.cache
                .lock()
                .unwrap()
                .slots
                .insert(path.into(), Slot::Pending(gone, tries));
            let before = p.generation;
            p.request(path);
            assert_eq!(p.generation != before, want, "Versuch {tries}");
        }
        assert_eq!(p.poll(path), Poll::Failed);
    }

    /// Der Thread sitzt an einer langen Datei: Der gedrückte Titel wartet nicht darauf. Ist auch
    /// der zweite Thread beschäftigt, steht er wenigstens vorn.
    #[test]
    fn a_hurried_file_does_not_wait_for_the_one_being_read() {
        let dir = tempfile::tempdir().unwrap();
        let bad = |n: &str| {
            let p = dir.path().join(n);
            std::fs::write(&p, b"kein wav").unwrap();
            p
        };
        let (a, b, c) = (bad("a.wav"), bad("b.wav"), bad("c.wav"));
        let mut p = Preloader::new(48_000);
        // Aufträge ohne Thread, der sie abholt: wie hinter einer langen Datei.
        {
            let mut s = p.cache.lock().unwrap();
            for f in [&a, &b, &c] {
                s.slots.insert(f.clone(), Slot::Pending(0, 1));
                s.queue.push_back(f.clone());
            }
        }
        p.hurry(&b);
        p.rush.take().unwrap().join().unwrap();
        assert!(matches!(
            p.cache.lock().unwrap().slots.get(&b),
            Some(Slot::Failed(_))
        ));
        let (tx, rx) = channel::<()>();
        p.rush = Some(std::thread::spawn(move || {
            let _ = rx.recv();
        }));
        p.hurry(&c);
        assert_eq!(p.cache.lock().unwrap().queue, [c, a]);
        drop(tx);
    }

    #[test]
    fn a_panicking_decoder_is_an_error() {
        assert!(guarded::<()>(|| panic!("kaputt")).is_err());
        assert_eq!(guarded(|| Ok(3)), Ok(3));
    }
}
