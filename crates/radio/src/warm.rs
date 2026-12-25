//! Ton im Arbeitsspeicher halten, wenn der Rechner knapp wird.
//!
//! Titel liegen fertig dekodiert im Speicher, ein Titel rund 80 MB. Wird der Speicher knapp,
//! lagert das Betriebssystem aus, was lange niemand angefasst hat, also gerade die Stellen, die
//! erst noch gespielt werden. Der Audio-Thread wartete dann mitten im Takt auf die Platte
//! (Dauertest 24.12.2026: 5394 Blöcke zu spät, bis zu 3 s).
//!
//! [`Warmer`] fasst deshalb in einem eigenen Thread regelmäßig an, was als Nächstes dran ist:
//! [`AHEAD_SECONDS`] vor jeder Abspielstelle und den Anfang jedes geladenen Carts. Muss etwas
//! von der Platte zurück, wartet dieser Thread und nicht der Ton. Das braucht keine Rechte, im
//! Gegensatz zu gesperrtem Speicher (`mlock`: unter Linux üblicherweise höchstens 8 MB).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use basedrop::Shared;

use crate::audio::Stereo;
use crate::codes;
use crate::mixer::{Cmd, DECK_EMPTY, Status};

/// So weit vor der Abspielstelle liegt der Ton im Speicher (rund 11 MB je laufendem Titel).
pub const AHEAD_SECONDS: usize = 30;
/// So viel davon kommt zuerst dran, bei allen Quellen, bevor der Rest folgt.
const FIRST_SECONDS: usize = 4;
/// Anfang jedes geladenen Carts: Er muss auf Tastendruck sofort klingen.
const HEAD_SECONDS: usize = 3;
/// So viel holt der Control-Thread selbst, bevor er einen Puffer an den Mixer gibt.
const HANDOVER_SECONDS: usize = 1;
/// Abstand der Runden: kurz genug, dass die Seiten als „gerade benutzt“ gelten.
const EVERY: Duration = Duration::from_millis(500);
/// So lange bleibt ein Puffer, den der Mixer noch nicht oder nicht mehr nennt.
const GRACE: Duration = Duration::from_secs(5);
/// Ab dieser Dauer einer Runde musste Ton von der Platte zurückgeholt werden.
const SLOW: Duration = Duration::from_millis(200);
/// Höchstens so oft wird das gemeldet.
const REPORT_EVERY: Duration = Duration::from_secs(60);
/// Kleinste Speicherseite (4 KiB) in Samples: ein Zugriff je Seite genügt.
const PAGE_SAMPLES: usize = 4096 / std::mem::size_of::<f32>();

/// Freigegebene Puffer gehen gleich an das Betriebssystem zurück. Beim Programmstart aufrufen.
///
/// glibc hebt seine Grenze dafür sonst mit jedem großen Puffer an (bis 32 MB) und behält danach
/// Reste dekodierter Titel: gemessen 795 statt 434 MB im Sendetest vom 25.12.2026. Windows gibt
/// große Blöcke von sich aus zurück.
pub fn return_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        const M_MMAP_THRESHOLD: i32 = -3;
        const THRESHOLD: i32 = 256 * 1024;
        unsafe extern "C" {
            fn mallopt(param: i32, value: i32) -> i32;
        }
        // SAFETY: `mallopt` nimmt zwei Zahlen und ist laut glibc zu jeder Zeit erlaubt.
        let ok = unsafe { mallopt(M_MMAP_THRESHOLD, THRESHOLD) };
        if ok == 0 {
            tracing::debug!("mallopt refused the mmap threshold");
        }
    }
}

fn touch_slice(x: &[f32]) {
    for v in x.iter().step_by(PAGE_SAMPLES) {
        std::hint::black_box(*v);
    }
    // Der Ausschnitt beginnt selten am Seitenanfang: die letzte Seite eigens.
    if let Some(v) = x.last() {
        std::hint::black_box(*v);
    }
}

/// Holt `frames` Frames ab `from` in den Arbeitsspeicher. Kann auf die Platte warten, also nie
/// im Audio-Thread und nie unter einer Sperre aufrufen, auf die der Ton wartet.
pub fn touch(buf: &Stereo, from: usize, frames: usize) {
    let end = from.saturating_add(frames).min(buf.frames());
    if from < end {
        touch_slice(&buf.left[from..end]);
        touch_slice(&buf.right[from..end]);
    }
}

/// Wer den Puffer spielt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Role {
    /// Playlist-Titel (uid).
    Music(u32),
    /// Voice-Track zu diesem Titel (uid).
    Voice(u32),
    Deck(usize),
    Party(usize),
    /// Laufendes Cart (Stimme).
    Cart(usize),
}

#[derive(Clone)]
struct Item {
    buf: Shared<Stereo>,
    /// Erster Frame (Cue-In).
    start: usize,
    /// Cue-Out, für Carts: Der Mixer nennt dort nur den Rest.
    end: usize,
    since: Instant,
}

#[derive(Default)]
struct Items {
    playing: HashMap<Role, Item>,
    /// Geladene Carts mit ihrem ersten Frame.
    carts: Vec<(Shared<Stereo>, usize)>,
}

/// Abspielstelle, soweit der Mixer sie nennt. `None`: Der Puffer wird nicht mehr gebraucht.
fn position(role: Role, it: &Item, s: &Status, now: Instant) -> Option<usize> {
    let fresh = now.saturating_duration_since(it.since) < GRACE;
    let known = |uid: u32| {
        s.current.load(Ordering::Acquire) == uid || s.next.load(Ordering::Acquire) == uid
    };
    let side = |state: u32, pos: u64| {
        if state == DECK_EMPTY {
            it.start
        } else {
            pos as usize
        }
    };
    match role {
        Role::Music(uid) if s.current.load(Ordering::Acquire) == uid => {
            Some(s.position.load(Ordering::Acquire) as usize)
        }
        Role::Music(uid) => (known(uid) || fresh).then_some(it.start),
        Role::Voice(uid) => (known(uid) || fresh).then_some(it.start),
        // Decks und Seiten bleiben, bis sie geleert oder neu belegt werden.
        Role::Deck(k) => Some(side(
            s.deck_state.get(k)?.load(Ordering::Acquire),
            s.deck_pos.get(k)?.load(Ordering::Acquire),
        )),
        Role::Party(k) => Some(side(
            s.party_state.get(k)?.load(Ordering::Acquire),
            s.party_pos.get(k)?.load(Ordering::Acquire),
        )),
        Role::Cart(voice) => match s.cart_rest.get(voice)?.load(Ordering::Acquire) as usize {
            0 => fresh.then_some(it.start),
            rest => Some(it.end.saturating_sub(rest)),
        },
    }
}

/// Eine Runde: erst das Nächste aller Quellen, dann der Rest des Fensters. Liefert, wie lange
/// sie dauerte.
fn round(items: &Mutex<Items>, status: &Status, rate: usize) -> Duration {
    let now = Instant::now();
    // Unter der Sperre nur Zeiger kopieren: Der Control-Thread darf nicht auf die Platte warten.
    let (playing, carts) = {
        let Ok(mut g) = items.lock() else {
            return Duration::ZERO;
        };
        g.playing
            .retain(|role, it| position(*role, it, status, now).is_some());
        let playing: Vec<(Shared<Stereo>, usize)> = g
            .playing
            .iter()
            .filter_map(|(role, it)| Some((it.buf.clone(), position(*role, it, status, now)?)))
            .collect();
        (playing, g.carts.clone())
    };
    let t = Instant::now();
    for (buf, pos) in &playing {
        touch(buf, *pos, FIRST_SECONDS * rate);
    }
    for (buf, start) in &carts {
        touch(buf, *start, HEAD_SECONDS * rate);
    }
    for (buf, pos) in &playing {
        touch(
            buf,
            pos.saturating_add(FIRST_SECONDS * rate),
            (AHEAD_SECONDS - FIRST_SECONDS) * rate,
        );
    }
    t.elapsed()
}

/// Meldet selten, dass Ton ausgelagert war (die Runde wartete auf die Platte).
#[derive(Default)]
struct SlowReport {
    worst: Duration,
    last: Option<Instant>,
}

impl SlowReport {
    /// Die zu meldende Dauer, sobald wieder gemeldet werden darf.
    fn note(&mut self, took: Duration, now: Instant) -> Option<Duration> {
        if took >= SLOW {
            self.worst = self.worst.max(took);
        }
        let quiet = self
            .last
            .is_none_or(|t| now.saturating_duration_since(t) >= REPORT_EVERY);
        if self.worst.is_zero() || !quiet {
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.worst))
    }
}

/// Hält den bevorstehenden Ton des Sendemixers im Speicher. Endet mit dem Controller.
pub(crate) struct Warmer {
    items: Arc<Mutex<Items>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    rate: usize,
}

impl Warmer {
    pub(crate) fn spawn(status: Arc<Status>, rate: u32) -> std::io::Result<Self> {
        let items = Arc::new(Mutex::new(Items::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let rate = rate.max(1) as usize;
        let thread = {
            let (items, stop) = (Arc::clone(&items), Arc::clone(&stop));
            std::thread::Builder::new()
                .name("woa-radio-warm".into())
                .spawn(move || {
                    let mut slow = SlowReport::default();
                    while !stop.load(Ordering::Acquire) {
                        let took = round(&items, &status, rate);
                        if let Some(d) = slow.note(took, Instant::now()) {
                            tracing::warn!(
                                art = codes::MEMORY_PAGED_MS,
                                wert = d.as_millis() as u64,
                                "audio was paged out, fetched back ahead of playback"
                            );
                        }
                        std::thread::park_timeout(EVERY);
                    }
                })?
        };
        Ok(Self {
            items,
            stop,
            thread: Some(thread),
            rate,
        })
    }

    /// Merkt sich den Puffer eines Kommandos und holt seinen Anfang, bevor der Mixer ihn
    /// bekommt: Zwischen Taste und Ton läge sonst keine Runde des Threads.
    pub(crate) fn note(&self, cmd: &Cmd) {
        let since = Instant::now();
        let item = |buf: &Shared<Stereo>, start: usize, end: usize| Item {
            buf: buf.clone(),
            start,
            end,
            since,
        };
        let (role, it) = match cmd {
            Cmd::Queue { uid, buf, cues, .. } => {
                (Role::Music(*uid), item(buf, cues.start, cues.end))
            }
            Cmd::VoiceOver { uid, buf, .. } => (Role::Voice(*uid), item(buf, 0, buf.frames())),
            Cmd::Cart {
                slot,
                buf,
                start,
                end,
                ..
            } => (Role::Cart(*slot), item(buf, *start, *end)),
            Cmd::DeckLoad {
                deck,
                buf,
                start,
                end,
                ..
            } => (Role::Deck(*deck), item(buf, *start, *end)),
            Cmd::PartyLoad {
                side,
                buf,
                start,
                end,
                ..
            } => (Role::Party(*side), item(buf, *start, *end)),
            Cmd::DeckEject(k) => return self.forget(Role::Deck(*k)),
            Cmd::PartyEject(k) => return self.forget(Role::Party(*k)),
            _ => return,
        };
        touch(&it.buf, it.start, HANDOVER_SECONDS * self.rate);
        if let Ok(mut g) = self.items.lock() {
            g.playing.insert(role, it);
        }
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }

    /// Übernimmt einen Puffer, den der Mixer schon hat; die Stelle nennt [`Status`].
    pub(crate) fn adopt(&self, role: Role, buf: &Shared<Stereo>) {
        if let Ok(mut g) = self.items.lock() {
            let it = Item {
                buf: buf.clone(),
                start: 0,
                end: buf.frames(),
                since: Instant::now(),
            };
            g.playing.insert(role, it);
        }
    }

    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.items.lock().map_or(0, |g| g.playing.len())
    }

    fn forget(&self, role: Role) {
        if let Ok(mut g) = self.items.lock() {
            g.playing.remove(&role);
        }
    }

    /// Die geladenen Carts des gezeigten Satzes mit ihrem ersten Frame.
    pub(crate) fn set_carts(&self, carts: Vec<(Shared<Stereo>, usize)>) {
        if let Ok(mut g) = self.items.lock() {
            g.carts = carts;
        }
    }
}

impl Drop for Warmer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            // Nicht warten: Holt er gerade etwas von der Platte, stünde sonst der Aufrufer.
            drop(t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use basedrop::Collector;

    const RATE: usize = 1_000;

    fn stereo(frames: usize) -> Stereo {
        Stereo {
            left: vec![0.1; frames],
            right: vec![0.1; frames],
        }
    }

    fn item(c: &Collector, start: usize, end: usize, age: Duration) -> Item {
        Item {
            buf: Shared::new(&c.handle(), stereo(100_000)),
            start,
            end,
            since: Instant::now().checked_sub(age).unwrap(),
        }
    }

    #[test]
    fn touch_stays_inside_the_buffer() {
        let s = Stereo {
            left: vec![0.0; 5_000],
            right: vec![0.0; 4_000],
        };
        touch(&s, 0, usize::MAX);
        touch(&s, 3_999, 10);
        touch(&s, 4_500, 10);
        touch(&Stereo::default(), 0, 1);
    }

    #[test]
    fn follows_the_play_position_and_lets_go_afterwards() {
        let c = Collector::new();
        let s = Status::default();
        let old = Duration::from_secs(60);
        let now = Instant::now();
        let it = item(&c, 500, 90_000, old);

        // Bereitgelegt: ab Cue-In. Läuft: ab der Stelle. Vorbei: loslassen.
        s.next.store(7, Ordering::Release);
        assert_eq!(position(Role::Music(7), &it, &s, now), Some(500));
        s.next.store(8, Ordering::Release);
        s.current.store(7, Ordering::Release);
        s.position.store(42_000, Ordering::Release);
        assert_eq!(position(Role::Music(7), &it, &s, now), Some(42_000));
        s.current.store(8, Ordering::Release);
        assert_eq!(position(Role::Music(7), &it, &s, now), None);
        // Eben erst geschickt, der Mixer kennt ihn noch nicht.
        let new = item(&c, 500, 90_000, Duration::ZERO);
        assert_eq!(position(Role::Music(7), &new, &s, now), Some(500));

        // Carts nennen nur den Rest.
        s.cart_rest[3].store(10_000, Ordering::Release);
        assert_eq!(position(Role::Cart(3), &it, &s, now), Some(80_000));
        s.cart_rest[3].store(0, Ordering::Release);
        assert_eq!(position(Role::Cart(3), &it, &s, now), None);

        // Ein stehendes Deck bleibt warm, auch nach langer Zeit.
        assert_eq!(position(Role::Deck(1), &it, &s, now), Some(500));
        s.deck_state[1].store(crate::mixer::DECK_READY, Ordering::Release);
        s.deck_pos[1].store(1_234, Ordering::Release);
        assert_eq!(position(Role::Deck(1), &it, &s, now), Some(1_234));
    }

    #[test]
    fn a_round_drops_what_is_over() {
        let c = Collector::new();
        let s = Status::default();
        s.current.store(1, Ordering::Release);
        let old = Duration::from_secs(60);
        let items = Mutex::new(Items::default());
        {
            let mut g = items.lock().unwrap();
            g.playing.insert(Role::Music(1), item(&c, 0, 1, old));
            g.playing.insert(Role::Music(2), item(&c, 0, 1, old));
        }
        round(&items, &s, RATE);
        let g = items.lock().unwrap();
        assert!(g.playing.contains_key(&Role::Music(1)));
        assert_eq!(g.playing.len(), 1);
    }

    /// Titel, der schon vor dem Einschalten lief, und Titel danach: beide zählen. Ohne den
    /// ersten Fall wartete der Audio-Thread einmal je Block auf die Platte (25.12.2026).
    #[test]
    fn covers_what_played_before_and_what_comes_after() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for i in 0..16_000 {
            w.write_sample(((i % 50) * 200) as i16).unwrap();
        }
        w.finalize().unwrap();

        let mut show = crate::RadioShow::default();
        show.playlist.push(crate::PlaylistEntry::new(&wav));
        let (mut c, _mixer) = crate::control::Controller::new(show, 8_000);
        c.start();
        assert_eq!(c.warm_count(), 0, "offline gibt es keinen Vorwärmer");
        c.set_background_loading(true);
        assert_eq!(c.warm_count(), 1, "laufender Titel übernommen");
        c.set_background_loading(false);
        c.deck_load(0, wav, crate::Cues::default()).unwrap();
        c.set_background_loading(true);
        assert_eq!(c.warm_count(), 2, "geladenes Deck übernommen");
        c.deck_eject(0);
        assert_eq!(c.warm_count(), 1, "geleertes Deck losgelassen");
    }

    #[test]
    fn slow_rounds_are_reported_rarely_and_with_the_worst() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut r = SlowReport::default();
        assert_eq!(r.note(ms(50), t), None);
        assert_eq!(r.note(ms(300), t), Some(ms(300)));
        assert_eq!(r.note(ms(900), t + ms(1_000)), None);
        assert_eq!(r.note(ms(400), t + ms(2_000)), None);
        assert_eq!(r.note(ms(1), t + ms(61_000)), Some(ms(900)));
        assert_eq!(r.note(ms(1), t + ms(200_000)), None);
    }
}
