//! Control-Seite des Sendeablaufs: Playlist-Zeiger, Vorladen, Carts, Mitschnitt.
//!
//! Läuft nie im Audio-Thread. Dekodiert Dateien, legt den nächsten Titel beim [`Mixer`]
//! bereit, startet und beendet den Mitschnitt ([`crate::recorder`]) und gibt verworfene
//! Puffer über den `basedrop`-Collector frei ([`Controller::pump`] regelmäßig aufrufen).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::cart_sets::{CART_SETS, CART_VOICES, cart_voice};
use crate::codes::{self, Codes};

use basedrop::{Collector, Owned, Shared};

use crate::audio::{Measured, Stereo, load_stereo, measure};
use crate::budget::Budget;
use crate::cues::{CueEdit, CueHistory, Cues};
use crate::events::{Action, EventClock, EventTable, MissedWhy};
use crate::level::{auto_gain_db, db_to_gain};
use crate::mixer::{Cmd, Mixer, NONE, Status};
use crate::preload::{Poll, Preloader};
use crate::recorder::{Ended, Recorder};
use crate::tuning::Tuning;

pub mod dj;
mod duo;
use crate::pfl::{PflCmd, PflHandle};
use crate::show::{CartEntry, PlaylistEntry, RadioShow};
use crate::warm::{Role, Warmer};
use crate::{CARTS, RECORDINGS_DIR};
pub use dj::{Band, DjCommand, DjDeckView, DjMarksChange, DjTrackInfo, DjView};
pub use duo::{PartyDuoView, PartySideView};

/// Kommandos im Flug zum Audio-Thread.
const QUEUE: usize = 256;
/// So lang zählt ein noch ungemessener Titel bei der Planung eines harten Events.
const UNMEASURED_SECONDS: f64 = 180.0;
/// Wiederholen nach Art von Apple Music: aus, ganze Playlist, ein Titel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Off,
    /// Nach dem letzten Titel beginnt die Playlist von vorn.
    All,
    /// Am Ende beginnt derselbe Titel neu; „Weiter“ springt trotzdem.
    One,
}

impl Repeat {
    /// Der nächste Zustand beim Klick: aus, Playlist, Titel, aus.
    pub fn cycled(self) -> Self {
        match self {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        }
    }

    /// Name für Anzeige-Zustand und Fernbedienung.
    pub fn name(self) -> &'static str {
        match self {
            Repeat::Off => "off",
            Repeat::All => "all",
            Repeat::One => "one",
        }
    }
}

/// Quelle des Vorhörens, damit derselbe Knopf es wieder stoppt (#205).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PflSource {
    /// Titel der Playlist (Index).
    Title(usize),
    /// Cart (Platz).
    Cart(usize),
    /// Deck A/B/C (Index).
    Deck(usize),
}

/// Quelle des Vorhörens und der Cart-Wall-Satz, der dabei gezeigt war.
type PflFrom = Option<(PflSource, usize)>;

/// Ein laufender Cart, mit der Datei, mit der er gestartet ist.
#[derive(Debug, Clone, PartialEq)]
pub struct CartOnAir {
    pub set: usize,
    pub slot: usize,
    pub path: PathBuf,
    pub title: String,
    /// Sekunden bis zum Ende.
    pub remaining: f64,
}

/// Steuert einen [`Mixer`].
pub struct Controller {
    collector: Collector,
    cmds: rtrb::Producer<Cmd>,
    status: Arc<Status>,
    rate: u32,
    show: RadioShow,
    next_uid: u32,
    /// Bereitgelegter, vom Mixer noch nicht begonnener Titel.
    pending: Option<u32>,
    /// Titelwechsel-Zähler des Mixers, als `pending` bereitgelegt wurde: so ist erkennbar,
    /// dass auch derselbe Titel (Wiederholen) wirklich neu begonnen hat.
    pending_plays: u32,
    /// Pausiert: Titel (uid), Stelle und Ende in Frames. `None`, wenn nicht pausiert.
    paused: Option<(u32, u64, u64)>,
    /// Nach dem Beginn des Titels (uid) einmal an diese Stelle springen; dazu der Stand des
    /// Titelwechsel-Zählers beim Start.
    resume_at: Option<(u32, u64, u32)>,
    /// Wiederholen und Zufall (laufen nur, nicht in der gespeicherten Sendung).
    repeat: Repeat,
    shuffle: bool,
    /// Bei Zufall schon gespielte Titel (uid).
    played: Vec<u32>,
    rng: u64,
    /// Titel, mit dem „Start“ beginnt (uid), falls nichts läuft.
    cue: Option<u32>,
    running: bool,
    carts: Vec<Option<Shared<Stereo>>>,
    /// Geschätzter Gesangseinsatz je Cart (Sekunden ab Dateianfang, #299), beim Laden aus
    /// dem dekodierten Puffer gemessen (Control-Thread).
    cart_vocal: Vec<Option<f64>>,
    /// Datei und Name je Cart-Stimme beim letzten Start.
    carts_on_air: Vec<Option<(PathBuf, String)>>,
    /// Schon dekodierte Carts (auch aus anderen Sätzen), damit ein Satzwechsel nicht jedes Mal
    /// alle Dateien neu liest (Rückmeldung 21.12.2026).
    cart_cache: CartCache,
    /// Wie viel Ton der Rechner im Speicher halten darf, und wann zuletzt gefragt.
    budget: Budget,
    /// Abschaltbare Neuerungen beim Laden.
    tuning: Tuning,
    budget_at: Option<std::time::Instant>,
    /// Wann zuletzt ein Titel auf Vorrat angefordert wurde.
    spare_at: Option<std::time::Instant>,
    /// Carts, die gerade ein Hintergrund-Thread dekodiert (Platz, Pfad).
    cart_inflight: Vec<(usize, PathBuf)>,
    /// Carts anderer Sätze, die nicht auf Vorrat passen oder nicht lesbar sind, samt der Grenze
    /// des Zwischenspeichers beim Versuch ([`Self::take_stock_job`]).
    stock_skip: HashMap<PathBuf, usize>,
    /// Seit der letzten Meldung kam etwas auf Vorrat dazu.
    stock_grew: bool,
    /// Alles da: So lange nicht wieder suchen.
    stock_rests: Option<std::time::Instant>,
    /// Gedrückte Carts, deren Datei noch lädt: starten von selbst, sobald sie da ist.
    cart_armed: Vec<ArmedCart>,
    /// Dekodierte Titel der Decks A bis C.
    decks: Vec<Option<Shared<Stereo>>>,
    /// Schreibt in einem eigenen Thread; der Control-Thread wartet nie auf die Platte.
    pub(crate) recording: Option<Recorder>,
    /// Beendete Mitschnitte, deren Datei noch geschlossen wird.
    recordings_closing: Vec<Recorder>,
    /// Stand von `status.record_dropped` bei der letzten Meldung (Samples).
    record_dropped_seen: u64,
    message: Option<String>,
    /// Titel, die sich nicht laden ließen (werden übersprungen).
    failed: Vec<u32>,
    /// Zuletzt geladener Titel und wie lange das Dekodieren dauerte (für das Log, #51).
    last_load: Option<(PathBuf, std::time::Duration)>,
    /// Vorab-Dekodierer für Cue-Titel und nächsten Titel (#595).
    preload: Preloader,
    /// Titel (uid), für die zuletzt vorab geladen wurde; ändert sich nur mit Cue und Lauf.
    preload_key: Vec<u32>,
    last_preloaded: bool,
    /// Wartezeit des laufenden Befehls in der Warteschlange des Control-Threads (#595).
    queue_wait: std::time::Duration,
    /// Messspur des zuletzt bereitgelegten Titels: Phasen von Befehl bis Ton (#595).
    load_trace: Option<LoadTrace>,
    /// Undo/Redo der Cue-Punkte (Paket 15).
    cue_history: CueHistory,
    /// Zähler der Log-Codes (#647).
    codes: Codes,
    /// Vorhören (PFL), falls ein Kopfhörer-Ausgang eingehängt ist.
    pfl: Option<PflHandle>,
    /// Im Betrieb (Station): Decks, Carts und Vorhören dekodieren Hintergrund-Threads, der
    /// Control-Thread wartet nie auf eine Datei. Offline (Tests, Render) lädt er selbst.
    background: bool,
    /// Hält den bevorstehenden Ton im Arbeitsspeicher (im Betrieb).
    warm: Option<Warmer>,
    /// Wann `warm` zuletzt die geladenen Carts bekam.
    warm_carts_at: Option<std::time::Instant>,
    /// Lädt Decks vorab (im Betrieb).
    deck_preload: Preloader,
    /// Lädt fürs Vorhören (in der Rate des Kopfhörer-Ausgangs, ohne Messen).
    pfl_loader: Option<Preloader>,
    /// Vorhören, das startet, sobald die Datei gelesen ist: Pfad, ab Sekunde, Quelle.
    pfl_wanted: Option<(PathBuf, f64, PflFrom)>,
    /// Zuletzt vorgehörte Datei (Pfad, Dateistand, Puffer): Springen im Schnitt-Editor
    /// dekodiert nicht jedes Mal neu.
    pfl_cache: Option<(PathBuf, Option<String>, Shared<Stereo>)>,
    /// Was gerade vorgehört wird (Titel, Cart, Deck), für den Umschalt-Knopf.
    pfl_source: PflFrom,
    /// Feste Zeit-Events (Paket 29).
    events: EventClock,
    /// Vorab geladene Event-Dateien (nach Event-Kennung).
    event_files: HashMap<u32, (Shared<Stereo>, Measured)>,
    /// Liest die Dateien der Zeit-Events (im Betrieb).
    event_loader: Preloader,
    /// Events, deren Datei noch lädt.
    event_waiting: Vec<EventWait>,
    /// Liest Voice-Tracks vorab (im Betrieb).
    voice_loader: Preloader,
    /// Start oder Sprung, der auf eine lange Datei wartet.
    wanted: Option<Wanted>,
    /// Nächster Titel, auf dessen Datei die laufende Sendung wartet (Kennung) und ob das
    /// schon gemeldet ist. Läuft der Titel davor aus, endet die Sendung deshalb nicht.
    awaiting: Option<(u32, bool)>,
    /// Der erwartete Titel ist ein Sprungziel von Hand: gilt auch ohne Auto-Weiter.
    jump_awaited: Option<u32>,
    /// Bei Zufall: der gewählte nächste Titel, solange er lädt (sonst würfelte jeder Takt neu).
    next_pick: Option<u32>,
    /// Seit wann die Sendung still auf den nächsten Titel wartet, und wie oft das vorkam.
    hold_since: Option<std::time::Instant>,
    holds: u32,
    /// Zuletzt bereitgelegter Titel (Pfad, Dateistand, Puffer): neu bereitlegen (Cues geändert,
    /// Titel wiederholen) liest nicht noch einmal.
    last_queued: Option<(PathBuf, Option<String>, Shared<Stereo>)>,
    /// Puffer des laufenden und des bereitgelegten Titels (uid). Der Mixer hält sie ohnehin; so
    /// übernimmt die Party den laufenden Titel, ohne ihn neu zu lesen.
    queued_bufs: Vec<(u32, Shared<Stereo>)>,
    /// Seit wann [`Self::wanted`] und die vorgemerkten Decks warten (Protokoll).
    wanted_since: std::time::Instant,
    deck_armed_since: [std::time::Instant; crate::DECKS],
    /// Letzte Zeile zu einem wartenden Befehl.
    slow_logged: Option<std::time::Instant>,
    /// Decks, die starten, sobald ihre Datei gelesen ist.
    deck_armed: [bool; crate::DECKS],
    /// Vorgemerktes Deck löst dabei die Playlist ab (mit Überblendung?), statt nur zu starten.
    deck_armed_take: [Option<bool>; crate::DECKS],
    /// Playlist-Einträge, die Zeit-Events sind (nach uid).
    event_runs: HashMap<u32, EventRun>,
    /// Schon gesendete Events (Playlist-Einträge): „Vorheriger“ und „Titel wiederholen“ gehen
    /// daran vorbei.
    events_done: Vec<u32>,
    /// Letztes gespieltes Event und seine Abweichung in Sekunden (positiv: zu spät).
    last_event: Option<(String, f64)>,
    /// Verpasste Events seit dem Start.
    events_missed: u32,
    /// Vorhör-Rendering eines Voice-Tracks läuft im Hintergrund (Paket 30).
    preview: Option<std::sync::mpsc::Receiver<Result<Stereo, String>>>,
    /// Gast-Kanäle (Paket 37).
    guests: woa_guests::GuestHub,
    /// Letzter gesehener Stand von [`Status::deck_done`] je Deck.
    deck_done_seen: [u32; crate::DECKS],
    /// „Zurück zur Playlist“ hat für diesen Deck-Lauf schon ausgelöst.
    deck_return_fired: [bool; crate::DECKS],
    /// Party mit zwei Decks (`None`: aus).
    duo: Option<duo::Duo>,
    /// DJ-Ansicht der Party (flüchtig).
    dj: dj::DjCtl,
    /// Decks und Carts, deren Datei noch nicht dekodiert ist (#642).
    unloaded: Vec<Unloaded>,
}

/// Platz, dessen Datei noch geladen werden muss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unloaded {
    Deck(usize),
    Cart(usize),
}

/// Ab dieser Wartezeit eines Befehls steht sie im Protokoll.
const SLOW_COMMAND: std::time::Duration = std::time::Duration::from_millis(150);

/// Ein gedrücktes Cart, das auf seine Datei wartet. Der Satz gehört dazu: Wer drückt und
/// gleich weiterblättert, hört den Jingle trotzdem.
#[derive(Debug, Clone, PartialEq)]
struct ArmedCart {
    set: usize,
    slot: usize,
    path: PathBuf,
    since: std::time::Instant,
}

/// So lange nach dem Druck startet ein Cart noch von selbst. Später stört ein Jingle mehr, als
/// er hilft: Dann sagt WOA, dass er bereit ist.
const CART_ARMED_FOR: std::time::Duration = std::time::Duration::from_secs(3);

/// Ab so vielen Sekunden Restzeit wartet der Ablauf auf einen laufenden Vorab-Auftrag.
const PRELOAD_WAIT_SECONDS: u64 = 10;

/// Ein Druck auf Start oder ein Sprung, der auf die Datei des Titels wartet.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Wanted {
    /// Sendung ab diesem Cue-Titel starten; `resume`: an der Stelle der Pause weiter.
    Start { uid: u32, resume: bool },
    /// Zu diesem Titel überblenden, solange `from` läuft.
    Jump { to: u32, from: u32 },
}

/// Ein Zeit-Event, dessen Datei noch lädt.
#[derive(Debug, Clone, PartialEq)]
struct EventWait {
    id: u32,
    at: i64,
    hard: bool,
    /// Seine Zeit ist schon da: gleich nach dem Laden auslösen.
    due: bool,
}

/// Phasen von „Start“ bis zum Beginn des Titels im Mixer (#595), für die Logzeile.
struct LoadTrace {
    queued_at: std::time::Instant,
    queue_wait_ms: u64,
    prep_ms: u64,
    decode_ms: u64,
    measure_ms: u64,
    preloaded: bool,
}

/// Ein Zeit-Event in der Playlist.
#[derive(Debug, Clone)]
struct EventRun {
    id: u32,
    name: String,
    at: i64,
    hard: bool,
    /// Ausgelöst: Es kommt als Nächstes. Vorher ist es nur eingeplant und hält nichts auf.
    fired: bool,
    /// Mixer-Uhr, zu der ein ausgelöstes hartes Event beginnt.
    start: Option<u64>,
    started: bool,
}

/// Linearer Gain eines Reglers; ganz unten = aus.
fn level_gain(db: f64) -> f32 {
    if db <= crate::mixer::LEVEL_MIN_DB {
        0.0
    } else {
        10f64.powf(db / 20.0) as f32
    }
}

impl Controller {
    /// Zuletzt geladener Titel und Dauer des Dekodierens.
    pub fn last_load(&self) -> Option<&(PathBuf, std::time::Duration)> {
        self.last_load.as_ref()
    }

    /// Ist Titel `index` der Playlist vorab dekodiert und gemessen (#595)?
    pub fn is_preloaded(&self, index: usize) -> bool {
        self.show
            .playlist
            .get(index)
            .is_some_and(|e| self.preload.is_ready(&e.path))
    }

    /// Kam der zuletzt bereitgelegte Titel aus dem Vorab-Laden (ohne Dekodieren beim Start)?
    pub fn last_load_preloaded(&self) -> bool {
        self.last_preloaded
    }

    /// Wie lange der Befehl, der gleich läuft, in der Warteschlange des Control-Threads stand.
    pub fn note_queue_wait(&mut self, wait: std::time::Duration) {
        self.queue_wait = wait;
        // Der Control-Thread war beschäftigt, die Taste musste warten. Höchstens eine Zeile je
        // Sekunde: Nach einem Halt kommen alle aufgelaufenen Befehle auf einmal.
        if wait >= SLOW_COMMAND && self.slow_logged.is_none_or(|t| t.elapsed().as_secs() >= 1) {
            self.slow_logged = Some(std::time::Instant::now());
            let wert = i64::try_from(wait.as_millis()).unwrap_or(i64::MAX);
            tracing::info!(art = codes::COMMAND_WAIT_MS, wert, "command waited");
        }
    }

    /// Legt Controller und Mixer an. Der Mixer gehört danach in den Audio-Callback.
    /// Carts und Decks sind beim Zurückkehren geladen (blockiert so lange).
    pub fn new(show: RadioShow, rate: u32) -> (Controller, Mixer) {
        let (mut c, mixer) = Self::new_deferred(show, rate);
        while c.load_next_audio() {}
        (c, mixer)
    }

    /// Wie [`Controller::new`], aber ohne Carts und Decks zu dekodieren (#642, für den
    /// Oberflächen-Thread). Die Sendung ist sofort vollständig; die Dateien holt
    /// [`Controller::load_next_audio`] nach, im Betrieb der Control-Thread.
    pub fn new_deferred(show: RadioShow, rate: u32) -> (Controller, Mixer) {
        let (producer, consumer) = rtrb::RingBuffer::new(QUEUE);
        let status = Arc::new(Status::default());
        let (guests, bank) = woa_guests::channel(rate);
        let mixer = Mixer::new(consumer, Arc::clone(&status), rate, bank);
        let mut c = Controller {
            collector: Collector::new(),
            cmds: producer,
            status,
            rate: rate.max(1),
            show: RadioShow::default(),
            next_uid: 1,
            pending: None,
            pending_plays: 0,
            paused: None,
            resume_at: None,
            repeat: Repeat::Off,
            shuffle: false,
            played: Vec::new(),
            rng: 0x9e37_79b9_7f4a_7c15 ^ wall_now().to_bits(),
            cue: None,
            running: false,
            carts: vec![None; CARTS],
            cart_vocal: vec![None; CARTS],
            carts_on_air: vec![None; CART_VOICES],
            cart_cache: CartCache::default(),
            budget: Budget::SMALL,
            tuning: Tuning::default(),
            budget_at: None,
            spare_at: None,
            cart_inflight: Vec::new(),
            stock_skip: HashMap::new(),
            stock_grew: false,
            stock_rests: None,
            cart_armed: Vec::new(),
            decks: vec![None; crate::DECKS],
            recording: None,
            recordings_closing: Vec::new(),
            record_dropped_seen: 0,
            message: None,
            failed: Vec::new(),
            last_load: None,
            preload: Preloader::new(rate.max(1)).in_advance(),
            preload_key: Vec::new(),
            last_preloaded: false,
            queue_wait: std::time::Duration::ZERO,
            load_trace: None,
            cue_history: CueHistory::default(),
            codes: Codes::default(),
            pfl: None,
            background: false,
            warm: None,
            warm_carts_at: None,
            deck_preload: Preloader::new(rate.max(1)),
            pfl_loader: None,
            pfl_wanted: None,
            pfl_cache: None,
            pfl_source: None,
            events: EventClock::default(),
            event_files: HashMap::new(),
            event_loader: Preloader::with_capacity(rate.max(1), 16).in_advance(),
            event_waiting: Vec::new(),
            voice_loader: Preloader::new(rate.max(1)),
            wanted: None,
            awaiting: None,
            jump_awaited: None,
            next_pick: None,
            hold_since: None,
            holds: 0,
            last_queued: None,
            queued_bufs: Vec::new(),
            wanted_since: std::time::Instant::now(),
            deck_armed_since: [std::time::Instant::now(); crate::DECKS],
            slow_logged: None,
            deck_armed: [false; crate::DECKS],
            deck_armed_take: [None; crate::DECKS],
            event_runs: HashMap::new(),
            events_done: Vec::new(),
            last_event: None,
            events_missed: 0,
            preview: None,
            guests,
            deck_done_seen: [0; crate::DECKS],
            deck_return_fired: [false; crate::DECKS],
            duo: None,
            dj: dj::DjCtl::default(),
            unloaded: Vec::new(),
        };
        // Vor dem Übernehmen: Danach wird schon der erste Titel gewählt.
        c.repeat = show.repeat;
        c.shuffle = show.shuffle;
        c.adopt_show(show, true);
        c.apply_levels();
        (c, mixer)
    }

    /// Lädt das nächste noch offene Deck oder Cart; `false`, wenn nichts mehr offen ist.
    pub fn load_next_audio(&mut self) -> bool {
        let Some(&next) = self.unloaded.first() else {
            return false;
        };
        self.load_slot(next);
        true
    }

    /// Wie [`Self::load_next_audio`], aber nur Decks: Carts dekodiert im Betrieb ein
    /// Hintergrund-Thread ([`Self::take_cart_job`]), damit eine lange Datei den Control-Thread
    /// nicht anhält.
    pub fn load_next_deck(&mut self) -> bool {
        let decks: Vec<usize> = self
            .unloaded
            .iter()
            .filter_map(|u| match u {
                Unloaded::Deck(k) => Some(*k),
                Unloaded::Cart(_) => None,
            })
            .collect();
        for k in decks {
            let Some(path) = self
                .show
                .decks
                .get(k)
                .and_then(Option::as_ref)
                .map(|e| e.path.clone())
            else {
                self.load_deck(k);
                return true;
            };
            let state = if self.preload.is_ready(&path) {
                Poll::Ready
            } else {
                self.deck_preload.poll(&path)
            };
            match state {
                Poll::Pending => {
                    if self.deck_armed[k] {
                        self.deck_preload.hurry(&path);
                    }
                }
                Poll::Ready => {
                    let armed = std::mem::take(&mut self.deck_armed[k]);
                    let take = self.deck_armed_take[k].take();
                    self.load_deck(k);
                    if armed {
                        self.log_wait(codes::DECK_WAIT_MS, self.deck_armed_since[k]);
                        match take {
                            Some(fade) => {
                                if let Err(e) = self.deck_take_over(k, fade) {
                                    self.say(codes::MSG_DECK_FAILED, e);
                                }
                            }
                            None => self.deck_play(k),
                        }
                    }
                    return true;
                }
                Poll::Failed => {
                    let err = self
                        .deck_preload
                        .take_failed(&path)
                        .unwrap_or_else(|| "Datei nicht lesbar".into());
                    self.unloaded.retain(|u| *u != Unloaded::Deck(k));
                    self.deck_armed[k] = false;
                    tracing::warn!(art = "radio.deck_load_failed", error = %err, "deck load failed");
                    self.show.decks[k] = None;
                    self.decks[k] = None;
                    self.send(Cmd::DeckEject(k));
                    self.say(codes::MSG_DECK_LOAD_FAILED, err);
                    return true;
                }
            }
        }
        false
    }

    /// Ein gedrücktes Cart, das sofort dekodiert werden soll, an allen anderen vorbei (eigener
    /// Thread der Station): Jemand wartet darauf.
    pub fn take_urgent_cart_job(&mut self) -> Option<(usize, PathBuf)> {
        let a = self
            .cart_armed
            .iter()
            .find(|a| {
                !self
                    .cart_inflight
                    .iter()
                    .any(|(s, p)| (*s == a.slot || *s == STOCK) && *p == a.path)
            })
            .cloned()?;
        self.cart_inflight.push((a.slot, a.path.clone()));
        Some((a.slot, a.path))
    }

    /// Nächstes Cart, das ein Hintergrund-Thread dekodieren soll (Platz, Pfad). Was im
    /// Zwischenspeicher liegt, wird gleich hier eingesetzt.
    pub fn take_cart_job(&mut self) -> Option<(usize, PathBuf)> {
        // Einer nach dem anderen: Nach einem Satzwechsel kommen die Jingles des neuen Satzes
        // als Nächste dran, statt hinter allen Aufträgen des alten zu warten.
        if !self.cart_inflight.is_empty() {
            return None;
        }
        loop {
            // Kleinste Datei zuerst: Jingles sind gleich da, lange Musik kommt danach.
            let slot = self
                .unloaded
                .iter()
                .filter_map(|u| match u {
                    Unloaded::Cart(i) if !self.cart_inflight.iter().any(|(s, _)| s == i) => {
                        Some(*i)
                    }
                    _ => None,
                })
                .min_by_key(|&i| {
                    self.show
                        .carts
                        .get(i)
                        .and_then(Option::as_ref)
                        .and_then(|c| std::fs::metadata(&c.path).ok())
                        .map_or(u64::MAX, |m| m.len())
                })?;
            let Some(Some(c)) = self.show.carts.get(slot) else {
                self.unloaded.retain(|u| *u != Unloaded::Cart(slot));
                continue;
            };
            let path = c.path.clone();
            if self.cart_cache.get(&path).is_some() {
                self.load_carts(&[slot]);
                continue;
            }
            self.cart_inflight.push((slot, path.clone()));
            return Some((slot, path));
        }
    }

    /// Nächstes Cart eines anderen Satzes auf Vorrat, wenn der aktive Satz fertig ist und der
    /// Rechner genug Speicher frei hat. So sind nach dem Start bald alle Sätze da, und ein
    /// Wechsel lädt nichts mehr. Fragt nicht nach den Dateien: Das läuft in jedem Takt.
    pub fn take_stock_job(&mut self) -> Option<(usize, PathBuf)> {
        let limit = self.budget.cart_bytes;
        // In der Party gibt es keine Carts.
        if !self.background
            || self.duo.is_some()
            || !self.budget.stocks_all_sets()
            || !self.cart_inflight.is_empty()
            || !self.unloaded.is_empty()
            || !self.cart_armed.is_empty()
            || self.stock_rests.is_some_and(|t| t.elapsed().as_secs() < 2)
        {
            return None;
        }
        // Ein Rest bleibt für Carts, die neu dazukommen.
        let full = self.cart_cache.bytes() >= limit / 4 * 3;
        let next = self
            .show
            .cart_sets
            .iter()
            .flat_map(|s| s.carts.iter().flatten())
            .map(|c| &c.path)
            .find(|p| {
                !full
                    && !self.cart_cache.has(p)
                    // Erst wieder versuchen, wenn deutlich mehr Platz ist.
                    && self.stock_skip.get(*p).is_none_or(|old| limit / 5 * 4 > *old)
            })
            .cloned();
        let Some(path) = next else {
            self.stock_rests = Some(std::time::Instant::now());
            if std::mem::take(&mut self.stock_grew) {
                let mb = i64::try_from(self.cart_cache.bytes() >> 20).unwrap_or(i64::MAX);
                tracing::info!(
                    art = codes::CART_STOCK_MB,
                    wert = mb,
                    "all cart sets loaded"
                );
            }
            return None;
        };
        self.cart_inflight.push((STOCK, path.clone()));
        Some((STOCK, path))
    }

    /// Ergebnis eines Auftrags aus [`Self::take_stock_job`]. Verdrängt nichts.
    fn stock_decoded(&mut self, path: &Path, r: Result<(Stereo, Option<f64>), String>) {
        let kept = match r {
            Ok((s, _)) if stereo_bytes(&s) + self.cart_cache.bytes() > self.budget.cart_bytes => {
                Some(self.budget.cart_bytes)
            }
            Ok((s, vocal)) => {
                let buf = Shared::new(&self.collector.handle(), s);
                self.cart_cache.put(path, buf, vocal);
                self.stock_grew = true;
                None
            }
            // Gemeldet wird das, wenn jemand den Satz öffnet. Bis dahin nicht noch einmal lesen.
            Err(e) => {
                tracing::debug!(error = %e, "cart not kept in stock");
                Some(usize::MAX)
            }
        };
        if let Some(limit) = kept {
            self.stock_skip.insert(path.to_path_buf(), limit);
        }
    }

    /// Platz, der auf diese Datei wartet, ein gedrückter zuerst.
    fn slot_waiting_for(&self, path: &Path) -> Option<usize> {
        let armed = self.cart_armed.iter().find(|a| a.path == path);
        armed.map(|a| a.slot).or_else(|| {
            self.unloaded.iter().find_map(|u| match u {
                Unloaded::Cart(i) => {
                    let c = self.show.carts.get(*i)?.as_ref()?;
                    (c.path == path).then_some(*i)
                }
                _ => None,
            })
        })
    }

    /// Ergebnis eines Hintergrund-Ladens: einsetzen, wenn der Platz noch darauf wartet.
    pub fn cart_decoded(
        &mut self,
        slot: usize,
        path: &Path,
        r: Result<(Stereo, Option<f64>), String>,
    ) {
        self.cart_inflight
            .retain(|(s, p)| !(*s == slot && p == path));
        let slot = if slot == STOCK {
            // Inzwischen gedrückt, oder sein Satz ist offen: gleich dorthin.
            let Some(waiting) = self.slot_waiting_for(path) else {
                self.stock_decoded(path, r);
                return;
            };
            waiting
        } else {
            slot
        };
        let wanted = self.unloaded.contains(&Unloaded::Cart(slot))
            && self
                .show
                .carts
                .get(slot)
                .and_then(Option::as_ref)
                .is_some_and(|c| c.path == path);
        match r {
            Ok((s, vocal)) => {
                let buf = Shared::new(&self.collector.handle(), s);
                self.cart_cache.put(path, buf.clone(), vocal);
                // Lesbar (geworden): darf wieder auf Vorrat.
                self.stock_skip.remove(path);
                if wanted {
                    self.unloaded.retain(|u| *u != Unloaded::Cart(slot));
                    self.cart_vocal[slot] = vocal;
                    self.carts[slot] = Some(buf.clone());
                }
                while let Some(k) = self
                    .cart_armed
                    .iter()
                    .position(|a| a.slot == slot && a.path == path)
                {
                    let a = self.cart_armed.remove(k);
                    self.start_armed_cart(&a, buf.clone());
                }
            }
            Err(e) if wanted => {
                self.cart_armed
                    .retain(|a| !(a.slot == slot && a.path == path));
                self.unloaded.retain(|u| *u != Unloaded::Cart(slot));
                tracing::warn!(art = "radio.cart_load_failed", error = %e, "cart load failed");
                self.say(codes::MSG_CART_LOAD_FAILED, e);
            }
            Err(_) => self
                .cart_armed
                .retain(|a| !(a.slot == slot && a.path == path)),
        }
    }

    /// Die Datei eines gedrückten Carts ist da: starten, solange der Druck noch frisch ist.
    fn start_armed_cart(&mut self, a: &ArmedCart, buf: Shared<Stereo>) {
        self.log_wait(codes::CART_WAIT_MS, a.since);
        if a.since.elapsed() > CART_ARMED_FOR {
            self.say(
                codes::MSG_STILL_LOADING,
                format!(
                    "Cart {} ist jetzt bereit, bitte noch einmal drücken",
                    a.slot + 1
                ),
            );
            return;
        }
        let entry = if a.set == self.show.cart_set {
            self.show.carts.get(a.slot)
        } else {
            self.show
                .cart_sets
                .get(a.set)
                .and_then(|s| s.carts.get(a.slot))
        };
        // Inzwischen neu belegt: Der Druck galt dem alten Cart.
        if let Some(e) = entry.and_then(Option::as_ref).filter(|e| e.path == a.path) {
            let e = e.clone();
            self.play_cart(a.set, a.slot, &e, buf);
        }
    }

    /// Der Hintergrund-Lader ist weg (Thread beendet): offene Aufträge freigeben, damit der
    /// Control-Thread sie selbst lädt und kein Cart für immer auf „lädt …“ steht.
    pub fn cart_loader_gone(&mut self) {
        self.cart_inflight.clear();
        self.cart_armed.clear();
    }

    /// Ist Cart `slot` belegt, aber noch nicht geladen?
    pub fn cart_loading(&self, slot: usize) -> bool {
        self.unloaded.contains(&Unloaded::Cart(slot))
    }

    /// Ist Cart `slot` gedrückt und startet, sobald seine Datei da ist?
    pub fn cart_armed(&self, slot: usize) -> bool {
        let set = self.show.cart_set;
        self.cart_armed
            .iter()
            .any(|a| a.set == set && a.slot == slot)
    }

    fn load_slot(&mut self, slot: Unloaded) {
        match slot {
            Unloaded::Deck(k) => self.load_deck(k),
            Unloaded::Cart(i) => self.load_cart(i),
        }
    }

    /// Lädt `slot` sofort, falls er noch auf seine Reihe wartet (Tastendruck kam früher).
    fn load_if_waiting(&mut self, slot: Unloaded) {
        if !self.unloaded.contains(&slot) {
            return;
        }
        // Im Betrieb liest der Control-Thread nur winzige Dateien selbst; alles andere startet
        // von selbst, sobald der Hintergrund es gelesen hat (Moderator 22.12.2026).
        if self.background && !self.quick_to_load(slot) {
            return;
        }
        self.load_slot(slot);
    }

    /// Fertig im Hintergrund oder klein genug, um es sofort zu lesen?
    fn quick_to_load(&self, slot: Unloaded) -> bool {
        let path = match slot {
            Unloaded::Deck(k) => self.show.decks.get(k),
            Unloaded::Cart(i) => self.show.carts.get(i),
        }
        .and_then(Option::as_ref)
        .map(|e| e.path.clone());
        let Some(path) = path else {
            return true;
        };
        if self.preload.is_ready(&path) || self.deck_preload.is_ready(&path) {
            return true;
        }
        is_quick(&path)
    }

    /// Wartet Deck `deck` auf seine Datei und startet dann von selbst?
    pub fn deck_armed(&self, deck: usize) -> bool {
        self.deck_armed.get(deck).copied().unwrap_or(false)
    }

    /// Wartet ein Start oder Sprung der Playlist auf die Datei?
    pub fn start_waiting(&self) -> bool {
        matches!(self.wanted, Some(Wanted::Start { .. }))
    }

    /// Schaltet das Laden im Hintergrund ein (die Station tut das beim Start).
    pub fn set_background_loading(&mut self, on: bool) {
        self.background = on;
        if !on {
            self.warm = None;
        } else if self.warm.is_none() {
            match Warmer::spawn(Arc::clone(&self.status), self.rate) {
                Ok(w) => {
                    // Was der Mixer schon hat (Start vor dem Einschalten).
                    for (uid, buf) in &self.queued_bufs {
                        w.adopt(Role::Music(*uid), buf);
                    }
                    for (k, buf) in self.decks.iter().enumerate() {
                        if let Some(buf) = buf {
                            w.adopt(Role::Deck(k), buf);
                        }
                    }
                    self.warm = Some(w);
                }
                Err(e) => {
                    tracing::warn!(art = "radio.warm_failed", error = %e, "warm thread failed");
                }
            }
        }
    }

    /// Wie viele Puffer `warm` gerade im Speicher hält.
    #[cfg(test)]
    pub(crate) fn warm_count(&self) -> usize {
        self.warm.as_ref().map_or(0, Warmer::count)
    }

    /// Nennt `warm` jede Sekunde die geladenen Carts, damit sie auf Tastendruck sofort klingen.
    fn warm_tick(&mut self) {
        let Some(w) = &self.warm else {
            return;
        };
        if self
            .warm_carts_at
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1))
        {
            return;
        }
        self.warm_carts_at = Some(std::time::Instant::now());
        w.set_carts(
            self.carts
                .iter()
                .zip(&self.show.carts)
                .filter_map(|(buf, entry)| {
                    let (buf, e) = (buf.as_ref()?, entry.as_ref()?);
                    Some((buf.clone(), e.cues.frames(self.rate, buf.frames()).start))
                })
                .collect(),
        );
    }

    /// Ist Deck `deck` belegt, aber noch nicht geladen?
    pub fn deck_loading(&self, deck: usize) -> bool {
        self.unloaded.contains(&Unloaded::Deck(deck))
    }

    fn send(&mut self, cmd: Cmd) {
        if let Some(w) = &self.warm {
            w.note(&cmd);
        }
        if self.cmds.push(cmd).is_err() {
            tracing::warn!(art = "radio.queue_full", "radio command queue full");
            self.say(
                codes::MSG_COMMAND_LOST,
                "Ein Tastendruck kam nicht an. Bitte noch einmal drücken.".into(),
            );
        }
    }

    /// Ersetzt Playlist, Carts und Einstellungen (etwa nach Laden von radio.json).
    /// Was gerade läuft, läuft weiter, wenn es noch in der Playlist steht.
    /// Regler der Quellen, Wiederholen und Zufall bleiben, wie sie am laufenden Pult stehen.
    pub fn replace_show(&mut self, mut show: RadioShow) {
        show.levels = self.show.levels;
        show.repeat = self.repeat;
        show.shuffle = self.shuffle;
        self.adopt_show(show, false);
    }

    /// `defer`: geänderte Decks und Carts nur vormerken statt gleich zu dekodieren.
    fn adopt_show(&mut self, mut show: RadioShow, defer: bool) {
        let defer = defer || self.background;
        show.sanitize();
        let old: Vec<(PathBuf, u32)> = self
            .show
            .playlist
            .iter()
            .map(|e| (e.path.clone(), e.uid))
            .collect();
        let mut used = vec![false; old.len()];
        for e in &mut show.playlist {
            // Laufzeit-Kennung behalten, damit der laufende Titel erkannt bleibt. Jede alte
            // Kennung höchstens einmal, sonst teilen sich doppelte Pfade eine uid.
            e.uid = match (0..old.len()).find(|&i| !used[i] && old[i].0 == e.path) {
                Some(i) => {
                    used[i] = true;
                    old[i].1
                }
                None => {
                    let u = self.next_uid;
                    self.next_uid += 1;
                    u
                }
            };
        }
        // Nur geänderte Slots neu laden: ein laufendes Deck oder Cart soll weiterlaufen.
        let old_decks = std::mem::take(&mut self.show.decks);
        let old_carts = std::mem::take(&mut self.show.carts);
        self.show = show;
        for deck in 0..crate::DECKS {
            if old_decks.get(deck) != self.show.decks.get(deck) {
                if defer && self.show.decks.get(deck).is_some_and(Option::is_some) {
                    if self.background {
                        // Das alte Deck nicht unter neuem Namen weiterspielen lassen.
                        self.decks[deck] = None;
                        self.deck_armed[deck] = false;
                        self.send(Cmd::DeckEject(deck));
                    }
                    self.unloaded.retain(|u| *u != Unloaded::Deck(deck));
                    self.unloaded.push(Unloaded::Deck(deck));
                } else {
                    self.load_deck(deck);
                }
            }
        }
        for slot in 0..CARTS {
            if old_carts.get(slot) != self.show.carts.get(slot) {
                self.carts[slot] = None;
                if defer && self.show.carts.get(slot).is_some_and(Option::is_some) {
                    self.unloaded.push(Unloaded::Cart(slot));
                } else {
                    self.load_cart(slot);
                }
            }
        }
        self.apply_settings();
        self.requeue();
    }

    fn apply_settings(&mut self) {
        let frames = (self.show.crossfade_seconds * f64::from(self.rate)) as usize;
        self.send(Cmd::SetCrossfade(frames));
        let stop = if self.show.stop_fade {
            (self.show.stop_fade_seconds * f64::from(self.rate)) as usize
        } else {
            0
        };
        self.send(Cmd::SetStopFade(stop));
        self.send(Cmd::SetDuck(db_to_gain(self.show.duck_db)));
        self.send(Cmd::SetCartDuck(self.show.cart_duck));
        self.send(Cmd::SetCartsDuckCarts(self.show.carts_duck_carts));
        let r = f64::from(self.rate);
        self.send(Cmd::SetDuckTimes {
            hold: (self.show.duck_hold_seconds * r) as usize,
            release: (self.show.duck_release_seconds * r) as usize,
        });
        self.send(Cmd::SetTarget(self.show.target_lufs));
        self.send(Cmd::SetProcessing {
            bus: self.show.bus_processing,
            mic: self.show.mic_processing,
        });
        self.send(Cmd::SetLevel {
            bus: crate::mixer::LevelBus::Monitor,
            gain: self.show.out_monitor.gain(),
        });
        self.send(Cmd::SetLevel {
            bus: crate::mixer::LevelBus::Stream,
            gain: self.show.out_stream.gain(),
        });
    }

    pub fn show(&self) -> &RadioShow {
        &self.show
    }

    pub fn status(&self) -> &Arc<Status> {
        &self.status
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Meldung für die Oberfläche hinterlegen (etwa ein Fehler aus einem Auftrag).
    /// `art` sagt, welche Bedienaktion scheiterte (#647).
    pub fn report(&mut self, art: &'static str, message: String) {
        let n = self.codes.count(art);
        tracing::warn!(%message, art = art, wert = n, "radio");
        self.message = Some(message);
    }

    /// Meldung mit festem Code (#647): der Code geht ins Log, der Text nur auf den Schirm.
    fn say(&mut self, art: &'static str, message: String) {
        self.codes.emit(art);
        self.message = Some(message);
    }

    /// Code ohne Meldung im Controller (die Zeile entsteht in [`crate::station`]).
    pub(crate) fn note(&mut self, art: &'static str) {
        self.codes.emit(art);
    }

    /// Letzte Meldung für die Oberfläche (einmal abholen).
    pub fn take_message(&mut self) -> Option<String> {
        self.message.take()
    }

    fn index_of(&self, uid: u32) -> Option<usize> {
        self.show.playlist.iter().position(|e| e.uid == uid)
    }

    /// Index des laufenden Titels.
    pub fn current_index(&self) -> Option<usize> {
        let cur = self.status.current.load(Ordering::Acquire);
        if cur == NONE {
            return None;
        }
        self.index_of(cur)
    }

    /// Index, mit dem „Start“ beginnt.
    pub fn cue_index(&self) -> usize {
        self.cue.and_then(|u| self.index_of(u)).unwrap_or(0)
    }

    /// Wählt den Titel, mit dem „Start“ beginnt.
    pub fn set_cue(&mut self, index: usize) {
        self.cue = self.show.playlist.get(index).map(|e| e.uid);
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    // ---- Playlist bearbeiten ---------------------------------------------------------

    /// Hängt Dateien an (oder fügt bei `at` ein). Gibt die Indizes zurück.
    #[tracing::instrument(level = "info", skip_all, name = "playlist_add")]
    pub fn add(&mut self, paths: &[PathBuf], at: Option<usize>) -> Vec<usize> {
        let mut at = at.unwrap_or(self.show.playlist.len());
        let mut out = Vec::new();
        for p in paths {
            let mut e = PlaylistEntry::new(p.clone());
            e.uid = self.next_uid;
            self.next_uid += 1;
            at = at.min(self.show.playlist.len());
            self.show.playlist.insert(at, e);
            out.push(at);
            at += 1;
        }
        self.requeue();
        out
    }

    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.show.playlist.len() {
            return false;
        }
        let gone = self.show.playlist.remove(index).uid;
        self.requeue();
        // Genau auf diesen Titel wartet die stille Sendung: mit dem danach weiter.
        if self.awaiting.is_some_and(|(u, _)| u == gone)
            && self.show.auto_next
            && !self.await_from(index)
        {
            self.awaiting = None;
        }
        true
    }

    pub fn move_entry(&mut self, from: usize, to: usize) -> bool {
        let ok = self.show.move_entry(from, to);
        if ok {
            self.codes.emit(codes::PLAYLIST_MOVE);
            self.requeue();
        }
        ok
    }

    // ---- Mehrere Playlisten (crate::playlists) ----------------------------------------

    /// Läuft die Sendung (ein Titel spielt)?
    pub fn on_air(&self) -> bool {
        self.running && self.status.current.load(Ordering::Acquire) != NONE
    }

    /// Neue leere Playlist (ohne Wechsel). Gibt ihren Index zurück.
    pub fn new_playlist(&mut self, name: &str) -> usize {
        self.show.new_playlist(name)
    }

    pub fn rename_playlist(&mut self, i: usize, name: &str) -> Result<(), String> {
        self.show.rename_playlist(i, name)
    }

    pub fn duplicate_playlist(&mut self, i: usize) -> Option<usize> {
        self.show.duplicate_playlist(i)
    }

    /// Leert Playlist `i`. Bei der aktiven spielt ein laufender Titel zu Ende.
    pub fn clear_playlist(&mut self, i: usize) -> bool {
        let ok = self.show.clear_playlist(i).is_some();
        if ok && i == self.show.active {
            self.cue = None;
            self.requeue();
        }
        ok
    }

    /// Macht Playlist `i` aktiv. Läuft ein Titel, spielt er zu Ende (ebenso Decks und
    /// Carts); danach geht es mit dem ersten Titel der neuen Playlist weiter.
    pub fn select_playlist(&mut self, i: usize) -> bool {
        if i == self.show.active {
            return i < self.show.playlists.len();
        }
        if !self.show.switch_playlist(i) {
            return false;
        }
        self.fresh_uids();
        self.cue = None;
        self.played.clear();
        self.failed.clear();
        self.cue_history = CueHistory::default();
        self.requeue();
        true
    }

    fn fresh_uids(&mut self) {
        for e in &mut self.show.playlist {
            if e.uid == 0 {
                e.uid = self.next_uid;
                self.next_uid += 1;
            }
        }
    }

    /// Löscht Playlist `i`. Die laufende Playlist während der Sendung nicht: erst eine
    /// andere wählen (der laufende Titel spielt dann zu Ende).
    pub fn delete_playlist(&mut self, i: usize) -> Result<crate::playlists::Deleted, String> {
        if i == self.show.active && self.on_air() {
            return Err(format!(
                "„{}“ läuft gerade auf Sendung. Erst eine andere Playlist wählen.",
                self.show.active_name()
            ));
        }
        let was = self.show.active;
        let d = self
            .show
            .delete_playlist(i)
            .ok_or_else(|| format!("Playlist {} gibt es nicht", i + 1))?;
        if d.was_active || was != self.show.active {
            self.fresh_uids();
            self.cue = None;
            self.played.clear();
            self.failed.clear();
            self.cue_history = CueHistory::default();
            self.requeue();
        }
        Ok(d)
    }

    /// Holt eine gelöschte Playlist zurück. War sie aktiv und läuft gerade nichts, wird sie
    /// wieder aktiv; während der Sendung kommt sie nur in die Liste zurück.
    pub fn restore_playlist(&mut self, mut d: crate::playlists::Deleted) -> usize {
        if self.on_air() {
            d.was_active = false;
        }
        let before = self.show.active;
        let at = self.show.restore_playlist(d);
        if self.show.playlist.iter().any(|e| e.uid == 0) || before != self.show.active {
            self.fresh_uids();
            self.requeue();
        }
        at
    }

    /// Hängt Titel an Playlist `i` an (die aktive wie [`Self::add`]).
    pub fn playlist_add(&mut self, i: usize, paths: &[PathBuf]) -> bool {
        if i == self.show.active {
            self.add(paths, None);
            return true;
        }
        match self.show.playlist_entries_mut(i) {
            Some(v) => {
                v.extend(paths.iter().cloned().map(PlaylistEntry::new));
                true
            }
            None => false,
        }
    }

    /// Nimmt Titel `index` aus Playlist `i`.
    pub fn playlist_remove(&mut self, i: usize, index: usize) -> bool {
        if i == self.show.active {
            return self.remove(index);
        }
        match self.show.playlist_entries_mut(i) {
            Some(v) if index < v.len() => {
                v.remove(index);
                true
            }
            _ => false,
        }
    }

    /// Verschiebt in Playlist `i` Titel `from` nach `to`.
    pub fn playlist_move(&mut self, i: usize, from: usize, to: usize) -> bool {
        if i == self.show.active {
            return self.move_entry(from, to);
        }
        match self.show.playlist_entries_mut(i) {
            Some(v) if from < v.len() && to < v.len() => {
                let e = v.remove(from);
                v.insert(to, e);
                self.codes.emit(codes::PLAYLIST_MOVE);
                true
            }
            _ => false,
        }
    }

    /// Liest eine M3U/M3U8-Datei als neue Playlist (ohne Wechsel).
    pub fn import_m3u(&mut self, path: &Path) -> Result<usize, String> {
        let (name, entries) = crate::playlists::import_m3u(path)?;
        if entries.is_empty() {
            return Err(format!("{}: keine Titel gefunden", path.display()));
        }
        Ok(self.show.add_playlist(&name, entries))
    }

    /// Schreibt Playlist `i` als M3U8.
    pub fn export_m3u(&self, i: usize, path: &Path) -> Result<(), String> {
        let e = self
            .show
            .playlist_entries(i)
            .ok_or_else(|| format!("Playlist {} gibt es nicht", i + 1))?;
        crate::playlists::export_m3u(path, e)
    }

    /// Übernimmt eine Messung (aus dem Hintergrund-Thread) für alle Einträge mit `path`.
    pub fn set_measured(&mut self, path: &Path, m: crate::audio::Measured) {
        self.note(crate::codes::vocal_code(m.vocal_skip));
        for e in &mut self.show.playlist {
            if e.path == path {
                e.set_measured(m);
            }
        }
    }

    /// Misst alle Titel ohne gültige Messung sofort (blockiert; für Offline und Agent).
    pub fn measure_missing(&mut self) {
        let rate = self.rate;
        for e in &mut self.show.playlist {
            if !e.is_measured() {
                match load_stereo(&e.path, rate) {
                    Ok(s) => e.set_measured(measure(&s, rate)),
                    Err(err) => {
                        tracing::warn!(art = "radio.measure_failed", error = %err, "measure failed")
                    }
                }
            }
        }
    }

    // ---- Einstellungen ---------------------------------------------------------------

    pub fn set_crossfade(&mut self, seconds: f64) {
        self.show.crossfade_seconds = seconds;
        self.show.sanitize();
        self.apply_settings();
    }

    /// Carts senken die Musik ab (#149), gespeichert in der Sendung.
    pub fn set_cart_duck(&mut self, on: bool) {
        self.show.cart_duck = on;
        self.apply_settings();
    }

    /// Ein neu gestarteter Cart senkt laufende Carts ab, gespeichert in der Sendung.
    pub fn set_carts_duck_carts(&mut self, on: bool) {
        self.show.carts_duck_carts = on;
        self.apply_settings();
    }

    /// Ducking-Zeiten (Sekunden): Stille bis zur Rückkehr der Musik und ihre Einblendung.
    pub fn set_duck_times(&mut self, hold: f64, release: f64) {
        self.show.duck_hold_seconds = hold;
        self.show.duck_release_seconds = release;
        self.show.sanitize();
        self.apply_settings();
    }

    pub fn set_duck(&mut self, db: f64) {
        self.show.duck_db = db;
        self.show.sanitize();
        self.apply_settings();
    }

    /// Stopp mit Ausblenden (#227) an oder aus und seine Dauer (Sekunden), gespeichert in
    /// der Sendung. Gilt für Stopp am Sende-Player und an den Decks.
    pub fn set_stop_fade(&mut self, on: bool, seconds: f64) {
        self.show.stop_fade = on;
        self.show.stop_fade_seconds = seconds;
        self.show.sanitize();
        self.apply_settings();
    }

    /// Dauer der Fade-Tasten in Sekunden (1–10), gespeichert in der Sendung; gilt ab dem
    /// nächsten Druck.
    pub fn set_fade_seconds(&mut self, seconds: f64) {
        self.show.fade_seconds = seconds;
        self.show.sanitize();
        tracing::info!(seconds = self.show.fade_seconds, "fade length set");
    }

    /// Auto-Weiter in der Sende-Playlist an oder aus (#148), gespeichert in der Sendung.
    /// Aus verwirft den schon bereitgelegten nächsten Titel; der laufende spielt zu Ende.
    pub fn set_auto_next(&mut self, on: bool) {
        self.show.auto_next = on;
        tracing::info!(on, "playlist auto next");
        if !on && self.pending.take().is_some() {
            self.send(Cmd::ClearNext);
        }
    }

    /// Gespielte Titel ausblenden (#215), gespeichert in der Sendung.
    pub fn set_hide_played(&mut self, on: bool) {
        self.show.hide_played = on;
    }

    /// Erster noch offener Titel: der laufende, sonst der nächste. Alles davor ist gespielt
    /// und zählt nicht zu [`Self::remaining_total`].
    pub fn first_open_index(&self) -> usize {
        self.current_index().unwrap_or_else(|| self.cue_index())
    }

    /// Regler eines Ausgangs (#96): „Wiedergabe Notebook“ oder „Stream senden“, mit Stumm;
    /// gespeichert in der Sendung, im Audio-Thread geglättet.
    pub fn set_output(&mut self, out: crate::show::Output, level: crate::show::OutLevel) {
        match out {
            crate::show::Output::Monitor => self.show.out_monitor = level,
            crate::show::Output::Stream => self.show.out_stream = level,
        }
        self.show.sanitize();
        self.apply_settings();
    }

    /// Sendebus- und Mikro-Processing an/aus.
    pub fn set_processing(&mut self, bus: bool, mic: bool) {
        self.show.bus_processing = bus;
        self.show.mic_processing = mic;
        self.apply_settings();
    }

    /// Pegel von Musik, Carts oder Mikro in dB (Paket 14, Fader am Controller);
    /// −60 dB und weniger = aus, höchstens +6 dB.
    pub fn set_level(&mut self, bus: crate::mixer::LevelBus, db: f64) {
        let db = db.clamp(crate::mixer::LEVEL_MIN_DB, crate::mixer::LEVEL_MAX_DB);
        let l = &mut self.show.levels;
        match bus {
            crate::mixer::LevelBus::Music => l.music = db,
            crate::mixer::LevelBus::Carts => l.carts = db,
            crate::mixer::LevelBus::Decks => l.decks = db,
            crate::mixer::LevelBus::Mic => l.mic = db,
            // Die Ausgänge haben ihren eigenen Platz ([`Self::set_output`]).
            crate::mixer::LevelBus::Monitor | crate::mixer::LevelBus::Stream => {}
        }
        self.send(Cmd::SetLevel {
            bus,
            gain: level_gain(db),
        });
    }

    /// Gibt die gespeicherten Regler der Quellen an den Mixer (beim Öffnen).
    fn apply_levels(&mut self) {
        use crate::mixer::LevelBus;
        let l = self.show.levels;
        for (bus, db) in [
            (LevelBus::Music, l.music),
            (LevelBus::Carts, l.carts),
            (LevelBus::Decks, l.decks),
            (LevelBus::Mic, l.mic),
        ] {
            self.set_level(bus, db);
        }
        self.set_phone_level(l.phone);
    }

    // ---- Transport -------------------------------------------------------------------

    /// Wiederholen-Modus.
    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    pub fn set_repeat(&mut self, r: Repeat) {
        if self.repeat != r {
            self.repeat = r;
            self.show.repeat = r;
            self.requeue_choice();
        }
    }

    /// Ein Knopf, drei Zustände: aus, Playlist, Titel, aus.
    pub fn cycle_repeat(&mut self) {
        self.set_repeat(self.repeat.cycled());
    }

    /// Zufällige Reihenfolge.
    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle != on {
            self.shuffle = on;
            self.show.shuffle = on;
            self.played.clear();
            if on && let Some(i) = self.current_index() {
                // Was gerade läuft, zählt als gespielt.
                let uid = self.show.playlist[i].uid;
                self.played.push(uid);
            }
            self.requeue_choice();
        }
    }

    pub fn toggle_shuffle(&mut self) {
        self.set_shuffle(!self.shuffle);
    }

    /// Die Wahl des nächsten Titels hat sich geändert: den bereitgelegten verwerfen, der Takt
    /// legt einen neuen bereit.
    fn requeue_choice(&mut self) {
        self.requeue();
    }

    fn rand(&mut self) -> u64 {
        // xorshift64: reicht für eine Zufallsfolge von Titeln.
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    /// Hartes Event, das eingeplant ist, aber noch nicht ausgelöst hat: Die Playlist geht
    /// daran vorbei, bis seine Zeit kommt.
    fn event_planned(&self, uid: u32) -> bool {
        self.event_runs
            .get(&uid)
            .is_some_and(|r| r.hard && !r.fired && !r.started)
    }

    /// Beginn eines ausgelösten harten Events (Mixer-Uhr), solange er noch bevorsteht.
    fn event_start(&self, uid: u32) -> Option<u64> {
        let r = self.event_runs.get(&uid).filter(|r| r.hard && r.fired)?;
        r.start
            .filter(|&s| self.status.clock.load(Ordering::Acquire) < s)
    }

    /// Nach einem Stopp drängt sich ein weiches Event nicht mehr vor: Es bleibt ein
    /// gewöhnlicher Eintrag an seiner Stelle.
    fn release_soft_events(&mut self) {
        for r in self.event_runs.values_mut().filter(|r| !r.hard) {
            r.fired = false;
        }
    }

    /// Musiktitel vor `i`, ohne Events: weder eingeplante noch schon gesendete.
    fn prev_title(&self, i: usize) -> Option<usize> {
        let mut k = self.show.prev_music(i)?;
        while self.event_planned(self.show.playlist[k].uid)
            || self.events_done.contains(&self.show.playlist[k].uid)
        {
            k = self.show.prev_music(k)?;
        }
        Some(k)
    }

    /// Nächster Musiktitel nach `i`, ohne eingeplante Events.
    fn next_title(&self, i: usize) -> Option<usize> {
        let mut k = self.show.next_music(i)?;
        while self.event_planned(self.show.playlist[k].uid) {
            k = self.show.next_music(k)?;
        }
        Some(k)
    }

    /// Titel, die als Nächstes infrage kommen, in Reihenfolge der Wahl (nur Musik, keine
    /// Voice-Tracks). `after`: erster Index der normalen Reihenfolge. `honor_one`: bei
    /// „Titel wiederholen“ kommt zuerst derselbe Titel (aus bei „Weiter“).
    fn candidates(&mut self, cur: Option<usize>, after: usize, honor_one: bool) -> Vec<usize> {
        let n = self.show.playlist.len();
        let music = |s: &Self, i: usize| {
            let e = &s.show.playlist[i];
            e.voice.is_none() && !s.event_planned(e.uid)
        };
        let mut out = Vec::new();
        if honor_one
            && self.repeat == Repeat::One
            && let Some(i) = cur.filter(|&i| i < n && music(self, i))
        {
            // Ein Zeit-Event wiederholt sich nicht: danach wieder der Titel davor.
            let event = self.event_runs.contains_key(&self.show.playlist[i].uid);
            out.extend(if event { self.prev_title(i) } else { Some(i) });
        }
        if self.shuffle {
            let mut pool: Vec<usize> = (0..n)
                .filter(|&i| music(self, i) && Some(i) != cur)
                .filter(|&i| !self.played.contains(&self.show.playlist[i].uid))
                .collect();
            if pool.is_empty() && self.repeat == Repeat::All {
                // Alle durch: eine neue Runde.
                self.played.clear();
                pool = (0..n)
                    .filter(|&i| music(self, i) && Some(i) != cur)
                    .collect();
            }
            if !pool.is_empty() {
                let k = (self.rand() % pool.len() as u64) as usize;
                out.push(pool[k]);
            }
        } else {
            out.extend((after..n).filter(|&i| music(self, i)));
            if self.repeat == Repeat::All {
                let upto = cur.map_or(0, |c| c + 1).min(n);
                out.extend((0..upto).filter(|&i| music(self, i)));
            }
        }
        out
    }

    /// Spielt Titel `index` jetzt: Überblendung dorthin (oder Start, wenn nichts läuft).
    fn jump_to(&mut self, index: usize) {
        let cur = self.status.current.load(Ordering::Acquire);
        if self.running && cur != NONE {
            self.wanted = None;
            if !self.ready_or_quick(index) {
                // Der laufende Titel läuft weiter, bis die Datei da ist.
                if let Some((to, long)) = self
                    .show
                    .playlist
                    .get(index)
                    .map(|e| (e.uid, is_long(&e.path)))
                {
                    self.wanted = Some(Wanted::Jump { to, from: cur });
                    self.wanted_since = std::time::Instant::now();
                    if long {
                        self.say(
                            codes::MSG_STILL_LOADING,
                            "Titel lädt noch (lange Datei), Wechsel folgt, sobald er bereit ist"
                                .into(),
                        );
                    }
                }
                return;
            }
            self.send(Cmd::ClearNext);
            self.pending = None;
            if self.queue_index(index) {
                self.send(Cmd::Next);
            }
        } else {
            self.set_cue(index);
            self.start();
        }
    }

    /// Vorheriger Titel; am Anfang der Playlist beginnt der laufende Titel neu.
    pub fn previous(&mut self) {
        let cur = self.current_index().unwrap_or_else(|| self.cue_index());
        let to = self.prev_title(cur).unwrap_or(cur);
        self.jump_to(to);
    }

    /// Der laufende (bzw. bereitliegende) Titel beginnt von vorn.
    pub fn restart(&mut self) {
        if self.running && self.status.current.load(Ordering::Acquire) != NONE {
            // Ohne Überblendung: zurück auf Cue-In (der Mixer begrenzt den Sprung).
            self.send(Cmd::Seek(-1_000_000_000_000));
        } else {
            let cur = self.current_index().unwrap_or_else(|| self.cue_index());
            self.set_cue(cur);
            self.start();
        }
    }

    /// Im laufenden Titel um `seconds` springen (negativ: zurück).
    pub fn seek(&mut self, seconds: f64) {
        if self.status.current.load(Ordering::Acquire) == NONE || !seconds.is_finite() {
            return;
        }
        let frames = (seconds * f64::from(self.rate)).round() as i64;
        self.send(Cmd::Seek(frames));
    }

    /// Start (wenn nichts läuft) oder Weiter (Überblenden zum nächsten Titel). Bei „Titel
    /// wiederholen“ springt Weiter trotzdem zum nächsten Titel.
    pub fn start_or_next(&mut self) {
        if self.start_waiting() {
            return;
        }
        if self.paused.is_some() {
            self.play();
            return;
        }
        if self.running
            && self.status.current.load(Ordering::Acquire) == NONE
            && self.awaiting.is_some()
        {
            // Die Sendung hält schon für den nächsten Titel, er startet von selbst.
            self.say(
                codes::MSG_STILL_LOADING,
                "Nächster Titel lädt noch und startet, sobald er bereit ist".into(),
            );
            return;
        }
        if self.running && self.status.current.load(Ordering::Acquire) != NONE {
            if self.repeat == Repeat::One {
                let cur = self.current_index();
                let after = cur.map_or(0, |i| i + 1);
                let target = self.candidates(cur, after, false).into_iter().next();
                if let Some(t) = target {
                    self.jump_to(t);
                    return;
                }
            }
            if !self.show.auto_next {
                // Nichts bereitgelegt: den nächsten Titel holen und überblenden.
                match self.current_index().and_then(|i| self.next_title(i)) {
                    Some(t) => self.jump_to(t),
                    None => self.stop(),
                }
                return;
            }
            if self.pending.is_none()
                && let Some(i) = self.awaiting.and_then(|(u, _)| self.index_of(u))
            {
                // Der nächste Titel lädt noch: nicht ins Leere blenden.
                self.jump_to(i);
                return;
            }
            // Ein hartes Event ist in weniger als einer Sekunde dran: Es kommt von selbst,
            // „Weiter“ blendete bis dahin in die Stille.
            if self.pending.is_some_and(|p| self.event_start(p).is_some()) {
                return;
            }
            // Ein früherer Sprung, der noch lädt, ist damit überholt.
            self.wanted = None;
            self.send(Cmd::Next);
        } else {
            self.start();
        }
    }

    /// Startet ab dem Cue-Titel.
    pub fn start(&mut self) {
        // Ein Voice-Track beginnt nie eine Sendung: ab dem ersten Titel dahinter.
        let from = self
            .show
            .first_music_from(self.cue_index())
            .unwrap_or(usize::MAX);
        if from >= self.show.playlist.len() {
            self.say(codes::MSG_PLAYLIST_EMPTY, "Playlist ist leer".into());
            return;
        }
        self.cancel_waits();
        if !self.ready_or_quick(from) {
            self.wanted = Some(Wanted::Start {
                uid: self.show.playlist[from].uid,
                resume: false,
            });
            self.wanted_since = std::time::Instant::now();
            // Bei einem gewöhnlichen Titel zeigt schon die Start-Taste, dass er gleich kommt.
            if is_long(&self.show.playlist[from].path) {
                self.say(
                    codes::MSG_STILL_LOADING,
                    "Titel lädt noch (lange Datei) und startet, sobald er bereit ist \
                     (noch einmal drücken: abbrechen)"
                        .into(),
                );
            }
            return;
        }
        if self.paused.take().is_some() {
            // Der Mixer hält den pausierten Titel noch: verwerfen, dann neu starten.
            self.send(Cmd::Stop);
        }
        self.send(Cmd::ClearNext);
        self.pending = None;
        self.failed.clear();
        self.played.clear();
        self.running = true;
        tracing::info!(title = from + 1, "playlist start");
        if self.queue_index(from) {
            if self.shuffle {
                let uid = self.show.playlist[from].uid;
                self.played.push(uid);
            }
            self.send(Cmd::Play);
            self.codes.emit(codes::PLAYLIST_START);
        } else {
            self.running = false;
        }
    }

    /// Blendet die Musik aus und hält an. „Start“ beginnt danach mit dem Titel, der lief.
    pub fn stop(&mut self) {
        let next = self.resume_index();
        self.cancel_waits();
        self.release_soft_events();
        self.paused = None;
        self.resume_at = None;
        if let Some(i) = next {
            self.set_cue(i);
        }
        self.running = false;
        self.pending = None;
        tracing::info!("playlist stop");
        self.codes.emit(codes::PLAYLIST_STOP);
        self.send(Cmd::Stop);
    }

    /// Frames der Fade-Taste ([`RadioShow::fade_seconds`]).
    fn fade_frames(&self) -> usize {
        (self.show.fade_seconds * f64::from(self.rate)) as usize
    }

    /// Fade-Taste der Sende-Playlist (#320): blendet den laufenden Titel in der eingestellten
    /// Dauer aus und stoppt wie [`Self::stop`]; ein zweiter Druck während der Blende stoppt
    /// sofort.
    pub fn fade_music(&mut self) {
        let next = self.resume_index();
        self.cancel_waits();
        self.release_soft_events();
        self.paused = None;
        self.resume_at = None;
        if let Some(i) = next {
            self.set_cue(i);
        }
        self.running = false;
        self.pending = None;
        tracing::info!("playlist fade");
        self.codes.emit(codes::PLAYLIST_STOP);
        let f = self.fade_frames();
        self.send(Cmd::FadeMusic(f));
    }

    /// Fade-Taste eines Decks A–C (#321): eingestellte Dauer, zweiter Druck stoppt sofort.
    pub fn fade_deck(&mut self, deck: usize) {
        self.disarm(deck);
        tracing::info!(deck = %crate::show::deck_name(deck), "deck fade");
        let f = self.fade_frames();
        self.send(Cmd::DeckFade(deck, f));
    }

    /// Fade-Taste eines Carts (#274): eingestellte Dauer, zweiter Druck stoppt sofort.
    pub fn fade_cart(&mut self, slot: usize) {
        if slot >= CARTS {
            return;
        }
        tracing::info!(slot = slot + 1, "cart fade");
        let f = self.fade_frames();
        self.send(Cmd::CartFade(cart_voice(self.show.cart_set, slot), f));
    }

    /// Fade alles: blendet alles Laufende (Playlist, Decks, Carts) in der eingestellten Dauer
    /// aus (Agent; die Taste im Sende-Deck nimmt [`Self::fade_music`]).
    pub fn fade_all(&mut self) {
        self.deck_armed = [false; crate::DECKS];
        self.cart_armed.clear();
        let next = self.resume_index();
        self.cancel_waits();
        self.release_soft_events();
        self.paused = None;
        self.resume_at = None;
        if let Some(i) = next {
            self.set_cue(i);
        }
        self.running = false;
        self.pending = None;
        tracing::info!("fade all");
        self.codes.emit(codes::PLAYLIST_STOP);
        let f = self.fade_frames();
        self.send(Cmd::FadeAll(f));
    }

    /// Läuft irgendetwas (Playlist, ein Deck oder ein Cart)? Sperrt die Fade-Taste, wenn nicht.
    pub fn anything_running(&self) -> bool {
        self.status.playing.load(Ordering::Acquire)
            || (0..CART_SETS).any(|set| self.carts_playing(set) != 0)
            || self
                .status
                .deck_state
                .iter()
                .any(|d| d.load(Ordering::Acquire) == crate::mixer::DECK_PLAYING)
    }

    /// Pause: blendet aus und hält den Titel an der Stelle fest (der Mixer behält ihn samt
    /// dem bereitgelegten nächsten). [`Self::play`] macht dort ohne Neuladen weiter.
    pub fn pause(&mut self) {
        self.pause_with(Cmd::Pause);
    }

    /// Wie [`Self::pause`], mit eigenem Ausblend-Kommando ([`Cmd::Pause`] oder
    /// [`Cmd::PauseFade`]).
    fn pause_with(&mut self, cmd: Cmd) {
        let cur = self.status.current.load(Ordering::Acquire);
        if self.running && cur == NONE && (self.awaiting.is_some() || self.pending.is_some()) {
            // Die Sendung wartet still auf den nächsten Titel: Er darf nicht unter das Deck
            // starten, das sie gerade ablöst. „Start“ und „Zurück“ beginnen mit ihm.
            self.stop();
            return;
        }
        if !self.running || cur == NONE {
            return;
        }
        let pos = self.status.position.load(Ordering::Acquire);
        let end = self.status.end.load(Ordering::Acquire);
        self.resume_at = None;
        self.wanted = None;
        self.awaiting = None;
        if let Some(i) = self.current_index() {
            self.set_cue(i);
        }
        self.running = false;
        tracing::info!("playlist pause");
        self.send(cmd);
        self.paused = Some((cur, pos, end));
    }

    /// Stopp-Knopf (#95): läuft ein Titel, hält der erste Druck an wie Pause (mit „Stopp
    /// blendet aus“ über dessen Dauer), der zweite stoppt wie [`Self::stop`].
    pub fn stop_or_pause(&mut self) {
        if !self.running || self.status.current.load(Ordering::Acquire) == NONE {
            // Decks stoppen nur an ihrer eigenen Taste (Moderator 05.11.2026, nimmt #325 zurück).
            self.stop();
            return;
        }
        let frames = if self.show.stop_fade {
            (self.show.stop_fade_seconds * f64::from(self.rate)) as usize
        } else {
            0
        };
        self.pause_with(if frames > 0 {
            Cmd::PauseFade(frames)
        } else {
            Cmd::Pause
        });
    }

    /// Pausiert (Stelle gemerkt)?
    pub fn is_paused(&self) -> bool {
        self.paused.is_some()
    }

    /// Restzeit des pausierten Titels (Sekunden) und seine Länge bis Cue-Out, wenn pausiert.
    pub fn paused_times(&self) -> Option<(f64, f64)> {
        let (_, pos, end) = self.paused?;
        let r = f64::from(self.rate);
        Some((end.saturating_sub(pos) as f64 / r, end as f64 / r))
    }

    /// Play: nach einer Pause an der gemerkten Stelle weiter, sonst starten (wie
    /// [`Self::start_or_next`]).
    pub fn play(&mut self) {
        if self.start_waiting() {
            return;
        }
        let Some((uid, pos, _)) = self.paused else {
            self.start_or_next();
            return;
        };
        let Some(i) = self.index_of(uid) else {
            // Der Titel ist nicht mehr in der Playlist: normal starten.
            self.start();
            return;
        };
        if self.status.current.load(Ordering::Acquire) == uid {
            // Der Mixer hält den Titel (oder blendet ihn noch aus): dort weiter, ohne Neuladen.
            self.paused = None;
            self.running = true;
            self.send(Cmd::Resume);
            self.codes.emit(codes::PLAYLIST_START);
            return;
        }
        let plays = self.status.plays.load(Ordering::Acquire);
        self.set_cue(i);
        self.start();
        if self.running {
            self.resume_at = Some((uid, pos, plays));
        } else if let Some(Wanted::Start { resume, .. }) = self.wanted.as_mut() {
            *resume = true;
        }
    }

    /// Nach dem Beginn des pausierten Titels an die gemerkte Stelle springen.
    fn resume_tick(&mut self) {
        let Some((uid, pos, plays)) = self.resume_at else {
            return;
        };
        if self.status.current.load(Ordering::Acquire) != uid
            || self.status.plays.load(Ordering::Acquire) == plays
        {
            return;
        }
        self.resume_at = None;
        let now = self.status.position.load(Ordering::Acquire);
        self.send(Cmd::Seek(pos as i64 - now as i64));
    }

    /// Legt Titel `index` beim Mixer bereit. `false` bei Fehler (Titel wird übersprungen
    /// gemeldet).
    fn queue_index(&mut self, index: usize) -> bool {
        let Some(e) = self.show.playlist.get(index) else {
            return false;
        };
        let (uid, path) = (e.uid, e.path.clone());
        let event = self.event_runs.get(&uid).cloned();
        let t0 = std::time::Instant::now();
        let (mut decode_ms, mut measure_ms, mut preloaded) = (0u64, 0u64, false);
        let again = self
            .last_queued
            .as_ref()
            .filter(|(p, st, _)| *p == path && *st == crate::audio::file_stamp(&path))
            .filter(|_| self.show.playlist[index].is_measured())
            .map(|(_, _, buf)| buf.clone());
        let failed = self.preload.take_failed(&path);
        let loaded: Result<Shared<Stereo>, String> =
            match event.as_ref().and_then(|r| self.event_files.get(&r.id)) {
                // Zeit-Event: schon geladen und gemessen.
                Some((buf, _)) => Ok(buf.clone()),
                None if again.is_some() => again.ok_or_else(String::new),
                None => match self.preload.take(&path) {
                    // Vorab dekodiert und gemessen (#595): nur noch übernehmen.
                    Some(p) => {
                        preloaded = true;
                        (decode_ms, measure_ms) = (p.decode_ms, p.measure_ms);
                        if let Some(e) = self.show.playlist.get_mut(index)
                            && !e.is_measured()
                        {
                            e.set_measured(p.measured);
                        }
                        Ok(Shared::new(&self.collector.handle(), p.stereo))
                    }
                    // Der Hintergrund-Lader kam mit der Datei schon nicht zurecht.
                    None if self.background && failed.is_some() => Err(failed.unwrap_or_default()),
                    None => {
                        let t = std::time::Instant::now();
                        load_stereo(&path, self.rate).map(|s| {
                            decode_ms = t.elapsed().as_millis() as u64;
                            // Nur messen, was noch keine Messung hat: das läuft im Control-Thread
                            // direkt vor dem Abspielen (#120).
                            if let Some(e) = self.show.playlist.get_mut(index)
                                && !e.is_measured()
                            {
                                let m = std::time::Instant::now();
                                e.set_measured(measure(&s, self.rate));
                                measure_ms = m.elapsed().as_millis() as u64;
                            }
                            Shared::new(&self.collector.handle(), s)
                        })
                    }
                },
            };
        let took = t0.elapsed();
        tracing::debug!(file = %path.display(), ms = took.as_millis() as u64, "track decoded");
        self.last_load = Some((path.clone(), took));
        self.last_preloaded = preloaded;
        self.load_trace = Some(LoadTrace {
            queued_at: t0,
            queue_wait_ms: self.queue_wait.as_millis() as u64,
            prep_ms: took.as_millis() as u64,
            decode_ms,
            measure_ms,
            preloaded,
        });
        match loaded {
            Ok(buf) => {
                if self.background && !self.event_runs.contains_key(&uid) {
                    let stamp = crate::audio::file_stamp(&path);
                    self.last_queued = Some((path.clone(), stamp, buf.clone()));
                }
                let gain = self
                    .show
                    .playlist
                    .get(index)
                    .map_or(0.0, |e| e.gain_db(self.show.target_lufs));
                let cues = self
                    .show
                    .playlist
                    .get(index)
                    .map(|e| e.cues)
                    .unwrap_or_default()
                    .frames(self.rate, buf.frames());
                // Übergang vom laufenden Titel (Mixxx-Logik aus Intro/Outro, `transition.rs`).
                let lead = self
                    .show
                    .prev_music(index)
                    .filter(|&p| self.current_index() == Some(p))
                    .and_then(|p| {
                        let (a, b) = (self.show.playlist.get(p)?, self.show.playlist.get(index)?);
                        (a.seconds.is_some() && b.seconds.is_some())
                            .then(|| self.show.crossfade_entries(a, b))
                    })
                    .map(|s| (s * f64::from(self.rate)) as usize);
                // Ein hartes Event wartet nur, solange seine Zeit noch kommt. Danach (zwei Events
                // zur selben Zeit) ist es ein gewöhnlicher nächster Titel.
                let start = self.event_start(uid);
                self.queued_bufs.retain(|(u, _)| *u != uid);
                self.queued_bufs.push((uid, buf.clone()));
                self.send(Cmd::Queue {
                    uid,
                    buf,
                    gain: db_to_gain(gain),
                    cues,
                    lead,
                    hold: start.is_some(),
                });
                if let Some(frame) = start {
                    self.send(Cmd::StartAt(frame));
                }
                self.pending = Some(uid);
                self.pending_plays = self.status.plays.load(Ordering::Acquire);
                self.queue_voice(index, uid);
                true
            }
            Err(err) => {
                tracing::warn!(art = "radio.track_load_failed", error = %err, "track load failed");
                self.say(codes::MSG_TRACK_LOAD_FAILED, err);
                false
            }
        }
    }

    // ---- Warten auf Dateien (im Betrieb) ----------------------------------------------

    /// Ist alles für Titel `index` gelesen (samt Voice-Track davor)? Fordert an, was fehlt.
    /// Offline immer `true`: dort liest [`Self::queue_index`] selbst. Auch eine unlesbare
    /// Datei gilt als fertig, das Bereitlegen meldet sie dann.
    fn title_ready(&mut self, index: usize) -> bool {
        if !self.background {
            return true;
        }
        let Some(e) = self.show.playlist.get(index) else {
            return true;
        };
        let (path, measured) = (e.path.clone(), e.is_measured());
        let held = self
            .event_runs
            .get(&e.uid)
            .is_some_and(|r| self.event_files.contains_key(&r.id))
            || (measured
                && self.last_queued.as_ref().is_some_and(|(p, st, _)| {
                    *p == path && *st == crate::audio::file_stamp(&path)
                }));
        let title = held || self.preload.poll(&path) != Poll::Pending;
        let voice = index
            .checked_sub(1)
            .and_then(|v| self.show.playlist.get(v))
            .filter(|v| v.voice.as_ref().is_some_and(|x| !x.check))
            .map(|v| v.path.clone());
        let voice = voice.is_none_or(|p| self.voice_loader.poll(&p) != Poll::Pending);
        title && voice
    }

    /// Wie [`Self::title_ready`], wenn jemand (oder die laufende Sendung) auf den Titel wartet:
    /// Er überholt alles, was nur vorsorglich lädt.
    fn title_ready_soon(&mut self, index: usize) -> bool {
        if self.title_ready(index) {
            return true;
        }
        if let Some(e) = self.show.playlist.get(index) {
            self.preload.hurry(&e.path);
        }
        false
    }

    /// Wie [`Self::title_ready_soon`], oder so klein, dass sofort lesen niemanden aufhält (Druck
    /// auf Start oder Sprung).
    fn ready_or_quick(&mut self, index: usize) -> bool {
        if self.title_ready_soon(index) {
            return true;
        }
        let Some(e) = self.show.playlist.get(index) else {
            return true;
        };
        self.preload.is_ready(&e.path) || is_quick(&e.path)
    }

    /// Titel, mit dem es nach einem Halt weitergeht: der laufende, sonst der, auf den die
    /// stille Sendung gerade wartet.
    fn resume_index(&self) -> Option<usize> {
        self.current_index().or_else(|| {
            let uid = self.awaiting.map(|(u, _)| u).or(self.pending);
            self.index_of(uid.filter(|_| self.running)?)
        })
    }

    /// Vergisst, worauf die Playlist wartet. Vorgemerkte Decks bleiben: Sie gehören zu ihrer
    /// eigenen Taste.
    fn cancel_waits(&mut self) {
        self.wanted = None;
        self.awaiting = None;
        self.jump_awaited = None;
        self.next_pick = None;
        self.hold_over();
    }

    /// Wartet die laufende Sendung still auf den nächsten Titel?
    pub fn holding(&self) -> bool {
        self.hold_since.is_some()
    }

    /// So oft hielt die Sendung still, weil der nächste Titel noch lud (Dauertest).
    pub fn holds(&self) -> u32 {
        self.holds
    }

    /// Stille zu Ende (Titel da oder abgebrochen): Dauer ins Log.
    fn hold_over(&mut self) {
        if let Some(t) = self.hold_since.take() {
            tracing::warn!(
                art = codes::PLAYLIST_HOLD,
                wert = t.elapsed().as_millis() as i64,
                "show was silent while the next title was loading"
            );
        }
    }

    /// Start-Taste am Pult: ein zweiter Druck, während der Titel noch lädt, bricht ab. Alle
    /// anderen Aufrufer (Rückkehr vom Deck, Agent, Fernbedienung) nehmen [`Self::play`].
    pub fn press_start_or_next(&mut self) {
        if !self.cancel_start() {
            self.start_or_next();
        }
    }

    /// Bricht einen Start ab, der noch auf seine Datei wartet.
    pub fn cancel_start(&mut self) -> bool {
        if !self.start_waiting() {
            return false;
        }
        self.wanted = None;
        self.say(codes::MSG_STILL_LOADING, "Start abgebrochen".into());
        true
    }

    /// So lange wartete ein Druck auf seine Datei (Protokoll).
    fn log_wait(&self, art: &'static str, since: std::time::Instant) {
        let wert = i64::try_from(since.elapsed().as_millis()).unwrap_or(i64::MAX);
        tracing::info!(art, wert, "pressed, file was still loading");
    }

    /// Führt einen wartenden Start oder Sprung aus, sobald die Datei da ist.
    fn wanted_tick(&mut self) {
        match self.wanted {
            None => {}
            Some(Wanted::Start { uid, resume }) => {
                let from = self.show.first_music_from(self.cue_index());
                let Some(i) = from.filter(|&i| self.show.playlist[i].uid == uid) else {
                    // Inzwischen anderer Cue oder Titel entfernt: der Druck galt dem alten.
                    self.wanted = None;
                    return;
                };
                if self.title_ready_soon(i) {
                    self.wanted = None;
                    self.log_wait(codes::PLAYLIST_WAIT_MS, self.wanted_since);
                    if resume {
                        self.play();
                    } else {
                        self.start();
                    }
                }
            }
            Some(Wanted::Jump { to, from }) => {
                let cur = self.status.current.load(Ordering::Acquire);
                // Inzwischen von selbst dort angekommen, gestoppt oder Titel entfernt.
                // Ein Zeit-Event wird nie abgeschnitten: Danach geht die Playlist normal weiter.
                let there = (cur == to && from != to) || self.event_runs.contains_key(&cur);
                let Some(i) = self.index_of(to).filter(|_| self.running && !there) else {
                    self.wanted = None;
                    return;
                };
                if self.title_ready_soon(i) {
                    self.wanted = None;
                    self.log_wait(codes::PLAYLIST_WAIT_MS, self.wanted_since);
                    self.jump_to(i);
                }
            }
        }
    }

    /// Wartet auf den ersten brauchbaren Titel ab `from`; `false`, wenn es keinen gibt.
    fn await_from(&mut self, from: usize) -> bool {
        let next = self
            .candidates(from.checked_sub(1), from, false)
            .into_iter()
            .map(|k| self.show.playlist[k].uid)
            .find(|u| !self.failed.contains(u));
        self.awaiting = next.map(|u| (u, false));
        next.is_some()
    }

    /// Der letzte Titel ist aus, der nächste lädt noch: Sendung halten und ihn bringen, sobald
    /// er da ist. `false`, wenn es nichts zu erwarten gibt (dann endet die Sendung).
    fn hold_for_awaited(&mut self) -> bool {
        let Some((uid, said)) = self.awaiting else {
            self.hold_over();
            return false;
        };
        let jump = self.jump_awaited == Some(uid);
        let Some(i) = self.index_of(uid).filter(|_| self.show.auto_next || jump) else {
            // Titel entfernt oder andere Playlist gewählt: mit dem weiter, was jetzt dran ist.
            let from = self.cue_index();
            self.awaiting = None;
            if self.show.auto_next && self.await_from(from) {
                return true;
            }
            self.jump_awaited = None;
            self.hold_over();
            return false;
        };
        if self.title_ready_soon(i) {
            self.awaiting = None;
            self.jump_awaited = None;
            self.next_pick = None;
            self.hold_over();
            if self.queue_index(i) {
                if self.shuffle {
                    self.played.push(uid);
                }
                return true;
            }
            self.failed.push(uid);
            // Kaputt: mit dem Titel danach weiter.
            return self.await_from(i + 1);
        }
        if !said {
            self.awaiting = Some((uid, true));
            if self.hold_since.is_none() {
                self.hold_since = Some(std::time::Instant::now());
                self.holds += 1;
            }
            self.say(
                codes::MSG_STILL_LOADING,
                "Nächster Titel lädt noch und startet, sobald er bereit ist".into(),
            );
        }
        true
    }

    /// Nach einer Änderung der Playlist: den bereitgelegten Titel neu bestimmen.
    fn requeue(&mut self) {
        self.next_pick = None;
        if self.pending.is_some() && self.running {
            self.unqueue();
        }
    }

    /// Nimmt den bereitgelegten Titel zurück. Bei Zufall gilt er wieder als nicht gespielt,
    /// sonst ginge mit jeder Änderung der Playlist ein Titel verloren.
    fn unqueue(&mut self) {
        self.send(Cmd::ClearNext);
        if let Some(p) = self.pending.take()
            && self.status.current.load(Ordering::Acquire) != p
        {
            self.played.retain(|u| *u != p);
        }
    }

    // ---- Decks A, B, C ---------------------------------------------------------------

    /// Lädt den Titel von Deck `deck` aus `show.decks` und legt ihn in den Mixer.
    fn load_deck(&mut self, deck: usize) {
        self.unloaded.retain(|u| *u != Unloaded::Deck(deck));
        let Some(Some(e)) = self.show.decks.get(deck) else {
            self.decks[deck] = None;
            self.send(Cmd::DeckEject(deck));
            return;
        };
        let (path, mut cues) = (e.path.clone(), e.cues);
        let from_playlist = self.preload.take(&path);
        if from_playlist.is_some() {
            // Der Titel war für die Playlist geladen: gleich noch einmal anfordern, sonst fehlt
            // er beim nächsten Druck auf Start.
            self.preload_key.clear();
        }
        let loaded = match from_playlist.or_else(|| self.deck_preload.take(&path)) {
            Some(p) => Ok((p.stereo, p.measured)),
            None => load_stereo(&path, self.rate).map(|s| {
                let m = measure(&s, self.rate);
                (s, m)
            }),
        };
        match loaded {
            Ok((s, m)) => {
                // Feste Verstärkung zum Ziel wie in der Playlist (#147, #297); gemessen beim
                // Laden, nie im Audio-Thread.
                let gain = auto_gain_db(m.lufs, m.peak_db, self.show.target_lufs);
                // Datei ohne Cues: der berechnete Vorschlag gilt, damit Stille am Anfang nicht
                // mitspielt (#595). Von Hand gesetzte Punkte haben Vorrang.
                if cues.is_empty() && m.auto_cues.validate(Some(m.seconds)).is_ok() {
                    cues = m.auto_cues;
                    if let Some(Some(e)) = self.show.decks.get_mut(deck) {
                        e.cues = cues;
                    }
                }
                // Auch ohne Umweg über die Playlist und statt einer älteren Schätzung.
                if let Some(Some(e)) = self.show.decks.get_mut(deck) {
                    e.vocal = m.vocal;
                }
                let buf = Shared::new(&self.collector.handle(), s);
                self.decks[deck] = Some(buf.clone());
                let f = cues.frames(self.rate, buf.frames());
                self.send(Cmd::DeckLoad {
                    deck,
                    buf,
                    gain: db_to_gain(gain),
                    start: f.start,
                    end: f.end,
                });
            }
            Err(err) => {
                tracing::warn!(art = "radio.deck_load_failed", error = %err, "deck load failed");
                self.show.decks[deck] = None;
                self.decks[deck] = None;
                self.send(Cmd::DeckEject(deck));
                self.say(codes::MSG_DECK_LOAD_FAILED, err);
            }
        }
    }

    /// Legt eine Datei auf Deck `deck` (steht danach am Cue-In). Ein laufendes Deck wird
    /// ersetzt.
    pub fn deck_load(&mut self, deck: usize, path: PathBuf, cues: Cues) -> Result<(), String> {
        if deck >= crate::DECKS {
            return Err(format!("Deck {} gibt es nicht", deck + 1));
        }
        let mut entry = CartEntry::new(path);
        entry.cues = Cues {
            cue_in: cues.cue_in,
            cue_out: cues.cue_out,
            // Gesangseinsatz (#299) nur zur Anzeige am Deck.
            ramp: cues.ramp,
            ..Cues::default()
        };
        let path = entry.path.clone();
        self.show.decks[deck] = Some(entry);
        if self.background {
            // Im Hintergrund lesen (#655); das alte Deck verstummt sofort.
            self.decks[deck] = None;
            self.deck_armed[deck] = false;
            self.send(Cmd::DeckEject(deck));
            self.unloaded.retain(|u| *u != Unloaded::Deck(deck));
            self.unloaded.push(Unloaded::Deck(deck));
            self.deck_preload.request(&path);
            return Ok(());
        }
        self.load_deck(deck);
        if self.show.decks[deck].is_none() {
            return Err(self
                .message
                .take()
                .unwrap_or_else(|| "Deck: Laden fehlgeschlagen".into()));
        }
        Ok(())
    }

    /// Legt Playlist-Titel `index` auf Deck `deck` (mit seinen Cue-Punkten).
    pub fn deck_load_title(&mut self, deck: usize, index: usize) -> Result<(), String> {
        let (path, cues, vocal) = self
            .show
            .playlist
            .get(index)
            .map(|e| (e.path.clone(), e.cues, e.vocal))
            .ok_or_else(|| format!("Titel {} gibt es nicht", index + 1))?;
        self.deck_load(deck, path, cues)?;
        if let Some(Some(d)) = self.show.decks.get_mut(deck) {
            d.vocal = vocal;
        }
        Ok(())
    }

    /// Deck starten. Lädt eine lange Datei noch, startet es, sobald sie da ist; ein zweiter
    /// Druck nimmt das zurück.
    pub fn deck_play(&mut self, deck: usize) {
        if deck >= crate::DECKS {
            return;
        }
        let slot = Unloaded::Deck(deck);
        if self.background && self.unloaded.contains(&slot) && !self.quick_to_load(slot) {
            if self.deck_armed[deck] {
                self.disarm(deck);
                let name = crate::show::deck_name(deck);
                self.say(
                    codes::MSG_STILL_LOADING,
                    format!("Deck {name}: Start abgebrochen, lädt weiter"),
                );
            } else {
                self.arm_deck(deck, None);
            }
            return;
        }
        self.load_if_waiting(slot);
        if self.decks.get(deck).is_some_and(Option::is_some) {
            self.deck_armed[deck] = false;
            self.deck_return_fired[deck] = false;
            tracing::info!(
                deck = %crate::show::deck_name(deck),
                art = codes::DECK_START,
                wert = deck as i64,
                "deck start"
            );
            self.send(Cmd::DeckPlay(deck));
        }
    }

    /// Merkt Deck `deck` vor, bis seine Datei gelesen ist; `take`: es löst dann die Playlist ab.
    fn arm_deck(&mut self, deck: usize, take: Option<bool>) {
        self.deck_armed[deck] = true;
        self.deck_armed_take[deck] = take;
        self.deck_armed_since[deck] = std::time::Instant::now();
        let long = self
            .show
            .decks
            .get(deck)
            .and_then(Option::as_ref)
            .is_some_and(|e| is_long(&e.path));
        if long {
            let name = crate::show::deck_name(deck);
            self.say(
                codes::MSG_STILL_LOADING,
                format!("Deck {name} lädt noch und startet, sobald es bereit ist (noch einmal drücken: abbrechen)"),
            );
        }
    }

    /// Deck anhalten (die Stelle bleibt).
    pub fn deck_stop(&mut self, deck: usize) {
        self.disarm(deck);
        tracing::info!(deck = %crate::show::deck_name(deck), "deck pause");
        self.send(Cmd::DeckStop(deck));
    }

    /// Deck anhalten und an den Anfang stellen.
    pub fn deck_cue(&mut self, deck: usize) {
        self.disarm(deck);
        tracing::info!(deck = %crate::show::deck_name(deck), "deck stop");
        self.send(Cmd::DeckCue(deck));
    }

    fn disarm(&mut self, deck: usize) {
        if let Some(a) = self.deck_armed.get_mut(deck) {
            *a = false;
        }
    }

    /// Deck leeren.
    pub fn deck_eject(&mut self, deck: usize) {
        self.disarm(deck);
        self.unloaded.retain(|u| *u != Unloaded::Deck(deck));
        if let Some(e) = self.show.decks.get_mut(deck) {
            *e = None;
        }
        if let Some(d) = self.decks.get_mut(deck) {
            *d = None;
        }
        self.send(Cmd::DeckEject(deck));
    }

    /// Setzt Cue-In und Cue-Out von Deck `deck`; gilt gleich (ein stehendes Deck springt an
    /// den neuen Anfang).
    pub fn set_deck_cues(&mut self, deck: usize, cues: Cues) -> Result<(), String> {
        let secs = self
            .decks
            .get(deck)
            .and_then(Option::as_ref)
            .map(|b| b.frames() as f64 / f64::from(self.rate));
        cues.validate(secs)?;
        self.show.set_deck_cues(deck, cues)?;
        let (rate, frames) = (
            self.rate,
            self.decks[deck].as_ref().map_or(0, |b| b.frames()),
        );
        let f = self.show.decks[deck]
            .as_ref()
            .map(|e| e.cues.frames(rate, frames))
            .unwrap_or_else(|| Cues::default().frames(rate, frames));
        self.send(Cmd::DeckCues {
            deck,
            start: f.start,
            end: f.end,
        });
        Ok(())
    }

    /// Hört Deck `deck` ab `from` Sekunden vor.
    pub fn pfl_deck_at(&mut self, deck: usize, from: f64) -> Result<(), String> {
        let path = match self.show.decks.get(deck) {
            Some(Some(c)) => c.path.clone(),
            _ => return Err(format!("Deck {} ist leer", crate::show::deck_name(deck))),
        };
        self.pfl_play(&path, from, Some(PflSource::Deck(deck)))
    }

    /// Hört Deck `deck` vor, ab seinem Cue-In.
    pub fn pfl_deck(&mut self, deck: usize) -> Result<(), String> {
        let from = self
            .show
            .decks
            .get(deck)
            .and_then(Option::as_ref)
            .map_or(0.0, |c| c.cues.start());
        self.pfl_deck_at(deck, from)
    }

    /// Eingestellte Überblendung in Frames.
    fn crossfade_frames(&self) -> usize {
        (self.show.crossfade_seconds * f64::from(self.rate)) as usize
    }

    /// „Zurück zur Playlist“ für Deck `deck` an oder aus (wird mit der Sendung gespeichert).
    /// An: Endet das Deck, läuft die Playlist mit der eingestellten Überblendung weiter.
    /// Aus: Nach dem Deck bleibt es still (zum Reden, Telefonieren).
    pub fn set_deck_return(&mut self, deck: usize, on: bool) {
        if let Some(v) = self.show.deck_return.get_mut(deck) {
            *v = on;
        }
    }

    /// Ist „Zurück zur Playlist“ für Deck `deck` an?
    pub fn deck_return(&self, deck: usize) -> bool {
        self.show.deck_return.get(deck).copied().unwrap_or(false)
    }

    /// Deck `deck` löst die Playlist ab: Die Playlist pausiert (Stelle bleibt), das Deck
    /// startet. `fade`: beide blenden über die eingestellte Überblendung, sonst harter
    /// Schnitt. Läuft das Deck schon, pausiert nur die Playlist.
    pub fn deck_take_over(&mut self, deck: usize, fade: bool) -> Result<(), String> {
        let slot = Unloaded::Deck(deck);
        if self.background && self.unloaded.contains(&slot) && !self.quick_to_load(slot) {
            // Wie die Start-Taste: löst ab, sobald die Datei da ist; bis dahin läuft die Playlist.
            self.arm_deck(deck, Some(fade));
            return Ok(());
        }
        self.load_if_waiting(slot);
        if !self.decks.get(deck).is_some_and(Option::is_some) {
            return Err(format!(
                "Deck {} ist leer",
                crate::show::deck_name(deck.min(crate::DECKS - 1))
            ));
        }
        self.deck_armed[deck] = false;
        self.wanted = None;
        let xf = if fade { self.crossfade_frames() } else { 0 };
        if self.running {
            self.pause_with(if xf > 0 {
                Cmd::PauseFade(xf)
            } else {
                Cmd::Pause
            });
        }
        self.deck_return_fired[deck] = false;
        if self.status.deck_state[deck].load(Ordering::Acquire) != crate::mixer::DECK_PLAYING {
            self.send(Cmd::DeckPlayFade(deck, xf));
        }
        Ok(())
    }

    /// „Zurück zur Playlist“: in den letzten Sekunden eines Decks (Länge der eingestellten
    /// Überblendung) oder spätestens beim Ereignis „Deck fertig“ läuft die Playlist weiter.
    /// Pausiert: ab der Pausenstelle. Sonst „Start“ ab dem Cue-Titel (nach Stopp der Titel,
    /// der zuletzt lief). Läuft die Playlist schon, passiert nichts.
    fn deck_return_tick(&mut self) {
        let xf = self.crossfade_frames();
        for k in 0..crate::DECKS {
            let done = self.status.deck_done[k].load(Ordering::Acquire);
            let ended = done != self.deck_done_seen[k];
            self.deck_done_seen[k] = done;
            if ended {
                tracing::info!(art = codes::DECK_END, wert = k as i64, "deck end");
            }
            if !self.deck_return(k) {
                if ended {
                    // Feste Codes fürs Log (#645, #647): 1 läuft schon, 2 Playlist leer,
                    // 3 Rückkehr aus, 4 Start gelang nicht.
                    tracing::info!(
                        deck = k,
                        art = "radio.deck_return.skipped",
                        wert = 3i64,
                        "deck ended, back to playlist is off"
                    );
                }
                continue;
            }
            if self.deck_return_fired[k] {
                continue;
            }
            let playing =
                self.status.deck_state[k].load(Ordering::Acquire) == crate::mixer::DECK_PLAYING;
            let rest = self.status.deck_end[k]
                .load(Ordering::Acquire)
                .saturating_sub(self.status.deck_pos[k].load(Ordering::Acquire))
                as usize;
            let fade = if playing && xf > 0 && rest <= xf {
                rest
            } else if ended {
                0
            } else {
                continue;
            };
            self.deck_return_fired[k] = true;
            if self.running {
                tracing::info!(
                    deck = k,
                    art = "radio.deck_return.skipped",
                    wert = 1i64,
                    "deck ended, playlist already running"
                );
                continue;
            }
            if self.paused.is_none() && self.show.playlist.is_empty() {
                tracing::info!(
                    deck = k,
                    art = "radio.deck_return.skipped",
                    wert = 2i64,
                    "deck ended, playlist is empty"
                );
                continue;
            }
            if fade > 0 {
                self.send(Cmd::DeckFadeOut(k, fade));
            }
            self.send(Cmd::FadeIn(fade));
            self.play();
            // Lädt der Titel noch, läuft die Playlist gleich danach weiter.
            if self.running || self.wanted.is_some() {
                tracing::info!(
                    deck = k,
                    fade,
                    art = "radio.deck_return.fired",
                    wert = k as i64,
                    "deck ended, back to playlist"
                );
            } else {
                tracing::warn!(
                    deck = k,
                    art = "radio.deck_return.skipped",
                    wert = 4i64,
                    "deck ended, playlist did not start"
                );
            }
        }
    }

    // ---- Carts -----------------------------------------------------------------------

    fn load_cart(&mut self, slot: usize) {
        self.load_carts(&[slot]);
    }

    /// Lädt die Carts `slots`: aus dem Zwischenspeicher, sonst parallel von der Platte.
    fn load_carts(&mut self, slots: &[usize]) {
        let mut todo: Vec<(usize, PathBuf)> = Vec::new();
        for &slot in slots {
            self.unloaded.retain(|u| *u != Unloaded::Cart(slot));
            let Some(Some(c)) = self.show.carts.get(slot) else {
                continue;
            };
            if let Some((buf, vocal)) = self.cart_cache.get(&c.path) {
                self.carts[slot] = Some(buf);
                self.cart_vocal[slot] = vocal;
            } else {
                todo.push((slot, c.path.clone()));
            }
        }
        let rate = self.rate;
        if !todo.is_empty() {
            crate::audio::note_load();
        }
        let loaded: Vec<CartLoaded> = std::thread::scope(|sc| {
            let jobs: Vec<_> = todo
                .into_iter()
                .map(|(slot, path)| {
                    sc.spawn(move || {
                        let r = load_stereo(&path, rate).map(|s| {
                            let v = cart_vocal_start(&s, rate);
                            (s, v)
                        });
                        (slot, path, r)
                    })
                })
                .collect();
            jobs.into_iter().filter_map(|j| j.join().ok()).collect()
        });
        for (slot, path, r) in loaded {
            match r {
                Ok((s, vocal)) => {
                    let buf = Shared::new(&self.collector.handle(), s);
                    self.cart_cache.put(&path, buf.clone(), vocal);
                    self.cart_vocal[slot] = vocal;
                    self.carts[slot] = Some(buf);
                }
                Err(e) => {
                    tracing::warn!(art = "radio.cart_load_failed", error = %e, "cart load failed");
                    self.say(codes::MSG_CART_LOAD_FAILED, e);
                }
            }
        }
    }

    /// Belegt eine Cart-Taste (`None` = frei).
    pub fn assign_cart(&mut self, slot: usize, path: Option<PathBuf>) -> Result<(), String> {
        if slot >= CARTS {
            return Err(format!("Cart {slot} gibt es nicht"));
        }
        self.unloaded.retain(|u| *u != Unloaded::Cart(slot));
        let set = self.show.cart_set;
        self.cart_armed
            .retain(|a| !(a.set == set && a.slot == slot));
        match path {
            None => {
                self.show.carts[slot] = None;
                self.carts[slot] = None;
                self.cart_vocal[slot] = None;
                Ok(())
            }
            Some(p) => {
                if self.background && self.cart_cache.get(&p).is_none() {
                    // Im Hintergrund lesen (#655).
                    self.carts[slot] = None;
                    self.cart_vocal[slot] = None;
                    self.show.carts[slot] = Some(CartEntry::new(p));
                    self.unloaded.push(Unloaded::Cart(slot));
                    return Ok(());
                }
                let (buf, vocal) = match self.cart_cache.get(&p) {
                    Some(hit) => hit,
                    None => {
                        let s = load_stereo(&p, self.rate)?;
                        let vocal = cart_vocal_start(&s, self.rate);
                        let buf = Shared::new(&self.collector.handle(), s);
                        self.cart_cache.put(&p, buf.clone(), vocal);
                        (buf, vocal)
                    }
                };
                self.cart_vocal[slot] = vocal;
                self.carts[slot] = Some(buf);
                self.show.carts[slot] = Some(CartEntry::new(p));
                Ok(())
            }
        }
    }

    /// Wechselt den Cart-Wall-Satz (#292). Ein laufender Cart spielt zu Ende und bleibt bei
    /// seinem Satz; nur Plätze,
    /// deren Belegung sich ändert, werden neu geladen.
    pub fn select_cart_set(&mut self, i: usize) -> Result<(), String> {
        let started = std::time::Instant::now();
        let old = self.show.carts.clone();
        self.show.switch_cart_set(i)?;
        let changed: Vec<usize> = (0..CARTS)
            .filter(|slot| old.get(*slot) != self.show.carts.get(*slot))
            .collect();
        for &slot in &changed {
            self.carts[slot] = None;
            self.cart_vocal[slot] = None;
        }
        // Was im Zwischenspeicher liegt, ist sofort da; der Rest lädt der Control-Thread nach
        // und nach (wie beim Öffnen) oder sofort, wenn der Cart vorher gedrückt wird (#655).
        let (cached, later): (Vec<usize>, Vec<usize>) = changed.iter().partition(|&&slot| {
            self.show.carts[slot]
                .as_ref()
                .is_none_or(|c| self.cart_cache.get(&c.path).is_some())
        });
        self.load_carts(&cached);
        for slot in later {
            self.unloaded.retain(|u| *u != Unloaded::Cart(slot));
            self.unloaded.push(Unloaded::Cart(slot));
        }
        let ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        tracing::info!(
            set = i + 1,
            changed = changed.len(),
            art = codes::CART_SET_SWITCH_MS,
            wert = ms,
            "cart set selected"
        );
        Ok(())
    }

    /// Benennt Satz `i` um.
    pub fn rename_cart_set(&mut self, i: usize, name: &str) -> Result<(), String> {
        self.show.rename_cart_set(i, name)
    }

    /// Benennt Cart `slot` um (leer = Dateiname).
    pub fn rename_cart(&mut self, slot: usize, name: &str) -> Result<(), String> {
        self.show.rename_cart(slot, name)
    }

    /// Benennt Titel `i` der aktiven Playlist um (leer = Dateiname).
    pub fn rename_title(&mut self, i: usize, name: &str) -> Result<(), String> {
        self.show.rename_title(i, name)
    }

    /// Gespielte Länge von Cart `slot` (Start bis Ende des Schnitts), wenn geladen.
    pub fn cart_seconds(&self, slot: usize) -> Option<f64> {
        let buf = self.carts.get(slot)?.as_ref()?;
        let cues = self.show.carts.get(slot)?.as_ref()?.cues;
        let f = cues.frames(self.rate, buf.frames());
        Some(f.end.saturating_sub(f.start) as f64 / f64::from(self.rate))
    }

    /// Sekunden bis zum Gesangseinsatz des laufenden Carts `slot` (#299): Ramp-Marke oder
    /// Schätzung; `None`, wenn er steht, keinen erkannten Einsatz hat oder der Gesang schon läuft.
    pub fn cart_vocal_in(&self, slot: usize) -> Option<f64> {
        let voice = cart_voice(self.show.cart_set, slot);
        if !self.cart_playing(slot) {
            return None;
        }
        // Neu belegt, während der alte Cart noch läuft: Marken und Länge gehören dem neuen.
        let path = &self.show.carts.get(slot)?.as_ref()?.path;
        if self.carts_on_air.get(voice)?.as_ref().map(|(p, _)| p) != Some(path) {
            return None;
        }
        let buf = self.carts.get(slot)?.as_ref()?;
        let cues = self.show.carts.get(slot)?.as_ref()?.cues;
        let mark = crate::show::vocal_mark(&cues, *self.cart_vocal.get(slot)?)?;
        let f = cues.frames(self.rate, buf.frames());
        let rest = self.status.cart_rest.get(voice)?.load(Ordering::Acquire) as usize;
        let pos = f.end.saturating_sub(rest) as f64 / f64::from(self.rate);
        let left = mark.seconds - pos;
        (left > 0.0).then_some(left)
    }

    /// Laufende Carts in Satz `set`, ein Bit je Platz.
    pub fn carts_playing(&self, set: usize) -> u32 {
        self.status
            .carts
            .get(set)
            .map_or(0, |c| c.load(Ordering::Acquire))
    }

    /// Läuft Cart `slot` des gezeigten Satzes? Ein Cart aus einem anderen Satz zählt nicht.
    pub fn cart_playing(&self, slot: usize) -> bool {
        slot < CARTS && self.carts_playing(self.show.cart_set) & (1 << slot) != 0
    }

    /// Restzeit von Cart `slot` des gezeigten Satzes in Sekunden (0 = steht).
    pub fn cart_remaining(&self, slot: usize) -> f64 {
        self.cart_rest_seconds(cart_voice(self.show.cart_set, slot))
    }

    fn cart_rest_seconds(&self, voice: usize) -> f64 {
        self.status
            .cart_rest
            .get(voice)
            .map_or(0.0, |r| r.load(Ordering::Acquire) as f64)
            / f64::from(self.rate)
    }

    /// Alle laufenden Carts mit der Datei, mit der sie gestartet sind, aus jedem Satz (fürs
    /// Sendeprotokoll).
    pub fn carts_on_air(&self) -> Vec<CartOnAir> {
        self.carts_on_air
            .iter()
            .enumerate()
            .filter_map(|(voice, c)| {
                let (path, title) = c.as_ref()?;
                let remaining = self.cart_rest_seconds(voice);
                (remaining > 0.0).then(|| CartOnAir {
                    set: voice / CARTS,
                    slot: voice % CARTS,
                    path: path.clone(),
                    title: title.clone(),
                    remaining,
                })
            })
            .collect()
    }

    /// Spielt Cart `slot` des gezeigten Satzes (überlagert die Musik); läuft er schon, hält er
    /// an. Carts anderer Sätze laufen unberührt weiter.
    pub fn trigger_cart(&mut self, slot: usize) {
        if slot >= CARTS {
            return;
        }
        let set = self.show.cart_set;
        let voice = cart_voice(set, slot);
        // Satz und Platz in einer Zahl: 206 = Satz 2, Cart 6.
        let wert = codes::cart_number(set, slot);
        if self.cart_playing(slot) {
            tracing::info!(art = codes::CART_STOP, wert, "cart stop");
            self.send(Cmd::CartStop(voice));
            return;
        }
        let waiting = Unloaded::Cart(slot);
        if self.background && self.unloaded.contains(&waiting) && !self.quick_to_load(waiting) {
            self.arm_cart(set, slot);
            return;
        }
        self.load_if_waiting(waiting);
        let entry = self.show.carts.get(slot).cloned().flatten();
        if let (Some(Some(buf)), Some(e)) = (self.carts.get(slot), entry) {
            let buf = buf.clone();
            self.play_cart(set, slot, &e, buf);
        }
    }

    /// Merkt ein gedrücktes Cart vor, dessen Datei noch lädt. Ein zweiter Druck ist Ungeduld,
    /// kein Abbruch: Er frischt den ersten nur auf.
    fn arm_cart(&mut self, set: usize, slot: usize) {
        if let Some(a) = self
            .cart_armed
            .iter_mut()
            .find(|a| a.set == set && a.slot == slot)
        {
            a.since = std::time::Instant::now();
            return;
        }
        let Some(Some(e)) = self.show.carts.get(slot) else {
            return;
        };
        let path = e.path.clone();
        if is_long(&path) {
            self.say(
                codes::MSG_STILL_LOADING,
                format!("Cart {} lädt noch (lange Datei), gleich bereit", slot + 1),
            );
        }
        self.cart_armed.push(ArmedCart {
            set,
            slot,
            path,
            since: std::time::Instant::now(),
        });
    }

    /// Startet das Cart `entry` von Platz `slot` in Satz `set` mit fertigem Puffer.
    fn play_cart(&mut self, set: usize, slot: usize, entry: &CartEntry, buf: Shared<Stereo>) {
        let voice = cart_voice(set, slot);
        let wert = codes::cart_number(set, slot);
        {
            tracing::info!(
                art = codes::CART_START,
                wert,
                queue_wait_ms = self.queue_wait.as_millis() as u64,
                callback_frames =
                    woa_engine::latency::OUTPUT_CALLBACK_FRAMES.load(Ordering::Relaxed),
                device_latency_ms = woa_engine::latency::output_latency().as_millis() as u64,
                "cart start"
            );
            self.carts_on_air[voice] = Some((entry.path.clone(), entry.label.clone()));
            let f = entry.cues.frames(self.rate, buf.frames());
            let duck_end = buf.audible_end(f.start, f.end);
            self.send(Cmd::Cart {
                slot: voice,
                buf,
                gain: 1.0,
                start: f.start,
                end: f.end,
                duck_end,
            });
        }
    }

    /// Setzt Start und Ende von Cart `slot`; gilt ab dem nächsten Start des Carts.
    pub fn set_cart_cues(&mut self, slot: usize, cues: Cues) -> Result<(), String> {
        let secs = self
            .carts
            .get(slot)
            .and_then(Option::as_ref)
            .map(|b| b.frames() as f64 / f64::from(self.rate));
        cues.validate(secs)?;
        self.show.set_cart_cues(slot, cues)
    }

    /// Legt die Taste von Cart `slot` fest (`None` = keine).
    pub fn set_cart_key(&mut self, slot: usize, key: Option<&str>) -> Result<(), String> {
        self.show.set_cart_key(slot, key)
    }

    // ---- Mikro -----------------------------------------------------------------------

    /// Hängt einen Mikro-Ring ein (Stereo verschachtelt in Mixer-Rate) oder aus.
    pub fn set_mic_input(&mut self, consumer: Option<rtrb::Consumer<f32>>) {
        let owned = consumer.map(|c| Owned::new(&self.collector.handle(), c));
        self.send(Cmd::MicInput(owned));
    }

    pub fn set_mic_open(&mut self, open: bool) {
        self.send(Cmd::MicOpen(open));
    }

    /// Hängt den Telefon-Eingang (Anrufer) ein oder aus. Er kommt über eine Taktverbindung
    /// ([`woa_engine::pairs::link`]) in der Rate des Mixers an.
    pub fn set_phone_input(&mut self, rx: Option<woa_engine::pairs::LinkRx>) {
        let owned = rx.map(|c| Owned::new(&self.collector.handle(), c));
        self.send(Cmd::PhoneInput(owned));
    }

    /// Hängt den Pult-Eingang (Summe des externen Mischpults, #301) ein oder aus, über eine
    /// Taktverbindung ([`woa_engine::pairs::link`]) in der Rate des Mixers.
    pub fn set_pult_input(&mut self, rx: Option<woa_engine::pairs::LinkRx>) {
        let owned = rx.map(|c| Owned::new(&self.collector.handle(), c));
        self.send(Cmd::PultInput(owned));
    }

    /// Pult-Modus (#301): Mitschnitt und Stream bekommen nur den Pult-Eingang, die interne
    /// Mischung geht nur noch auf die Ausgänge.
    pub fn set_pult_mode(&mut self, on: bool) {
        self.send(Cmd::PultMode(on));
    }

    /// Hängt den Eingang des Ducking-Auslösers ein oder aus (#596). Er wird nur gemessen und
    /// geht nie auf Sendung.
    pub fn set_trigger_input(&mut self, rx: Option<woa_engine::pairs::LinkRx>) {
        let owned = rx.map(|c| Owned::new(&self.collector.handle(), c));
        self.send(Cmd::TriggerInput(owned));
    }

    /// Ducking-Auslöser im Pult-Modus (#596): aus, eigener Eingang oder automatisch.
    pub fn set_trigger(&mut self, cfg: crate::duckdetect::TriggerCfg) {
        self.send(Cmd::Trigger(cfg));
    }

    /// Telefon auf Sendung: Der Anrufer liegt auf der Sendung, die Musik wird abgesenkt.
    pub fn set_phone_on(&mut self, on: bool) {
        self.send(Cmd::PhoneOn(on));
    }

    /// Fader des Telefon-Kanals im Pult (dB, [`crate::mixer::LEVEL_MIN_DB`] = aus).
    pub fn set_phone_level(&mut self, db: f64) {
        let db = db.clamp(crate::mixer::LEVEL_MIN_DB, crate::mixer::LEVEL_MAX_DB);
        self.show.levels.phone = db;
        self.send(Cmd::PhoneLevel(level_gain(db)));
    }

    pub fn set_mic_monitor(&mut self, on: bool) {
        self.send(Cmd::MicMonitor(on));
    }

    /// Ziele der Quellen (Ausgänge je Gerät, [`crate::routing::Plan`]).
    pub fn set_routes(&mut self, routes: crate::routing::Routes) {
        self.send(Cmd::SetRoutes(routes));
    }

    // ---- Gäste (Paket 37) ------------------------------------------------------------

    /// Gast-Kanäle: anlegen, Fader, Rückweg im Kopfhörer.
    pub fn guests(&mut self) -> &mut woa_guests::GuestHub {
        &mut self.guests
    }

    /// Anzeige der Gäste (holt die Pegelspitzen ab).
    pub fn guests_view(&self) -> Vec<woa_guests::GuestView> {
        self.guests.view()
    }

    /// Schaltet den Zugang für Browser-Gäste ein oder aus (Paket 38). `ip` ist die LAN-Adresse
    /// dieses Rechners; ohne sie gibt es keinen Link, den ein Handy erreicht.
    pub fn guests_web_set(&mut self, on: bool, ip: Option<std::net::IpAddr>) {
        if !on {
            self.guests.web_stop();
            return;
        }
        let Some(ip) = ip else {
            self.say(
                codes::MSG_GUESTS_NO_NETWORK,
                "Browser-Gäste: kein Netzwerk gefunden (WLAN verbunden?)".into(),
            );
            return;
        };
        let cfg = woa_guests::WebConfig {
            ip,
            udp_port: woa_guests::web::PREFERRED_UDP_PORT,
            https_port: woa_guests::web::PREFERRED_HTTPS_PORT,
            engine_rate: self.rate,
        };
        if let Err(e) = self.guests.web_start(&cfg) {
            tracing::warn!(art = "radio.guest_web_failed", error = %e, "guest web start failed");
            self.say(codes::MSG_GUESTS_FAILED, format!("Browser-Gäste: {e}"));
        }
    }

    /// Einladungen und Warteraum der Browser-Gäste.
    pub fn guests_web_view(&self) -> woa_guests::WebView {
        self.guests.web_view()
    }

    // ---- Sendung (woa-streamd) -------------------------------------------------------

    /// Hängt den Sende-Ring ein (Sendeausgang Stereo verschachtelt in Mixer-Rate) oder aus.
    /// Den Ring liest der Feeder aus `woa-stream` in einem eigenen Thread.
    pub fn set_stream_output(&mut self, producer: Option<rtrb::Producer<f32>>) {
        let owned = producer.map(|p| Owned::new(&self.collector.handle(), p));
        self.send(Cmd::Stream(owned));
    }

    // ---- Mitschnitt ------------------------------------------------------------------

    /// Startet den Mitschnitt nach `<data_dir>/mitschnitte/`.
    pub fn start_recording(&mut self, data_dir: &Path) {
        self.start_recording_in(&data_dir.join(RECORDINGS_DIR));
    }

    /// Startet den Mitschnitt direkt in den Ordner `dir` (WOA-Ordner „Mitschnitte“).
    pub fn start_recording_in(&mut self, dir: &Path) {
        if self.recording.is_some() {
            return;
        }
        let (producer, recorder) = match Recorder::spawn(dir, self.rate) {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!(art = "radio.recording_failed", error = %e, "mitschnitt failed");
                self.say(codes::MSG_RECORDING_FAILED, e);
                return;
            }
        };
        self.recording = Some(recorder);
        let owned = Owned::new(&self.collector.handle(), producer);
        tracing::info!(art = codes::RECORDING_START, wert = 1, "mitschnitt start");
        self.send(Cmd::Record(Some(owned)));
    }

    /// Beendet den Mitschnitt, ohne auf die Platte zu warten: Den Rest schreibt der
    /// Schreib-Thread, [`Self::pump`] meldet das Ergebnis.
    pub fn stop_recording(&mut self) {
        self.send(Cmd::Record(None));
        if let Some(r) = self.recording.take() {
            r.stop();
            self.recordings_closing.push(r);
        }
    }

    /// Wie [`Self::stop_recording`], wartet aber höchstens `timeout`, bis die Dateien geschlossen
    /// sind, und liefert sie. Für das Ende des Programms: Danach schreibt niemand mehr.
    pub fn finish_recording(&mut self, timeout: std::time::Duration) -> Vec<PathBuf> {
        self.stop_recording();
        let until = std::time::Instant::now() + timeout;
        let mut files = Vec::new();
        for mut r in std::mem::take(&mut self.recordings_closing) {
            match r.wait(until) {
                Some(e) => {
                    files.extend(e.files.iter().cloned());
                    self.recording_ended(e);
                }
                None => {
                    tracing::warn!(
                        art = "radio.recording_failed",
                        "mitschnitt not closed in time, disk hangs"
                    );
                }
            }
        }
        files
    }

    /// Ein Schreib-Thread hat seine letzte Datei geschlossen.
    fn recording_ended(&mut self, e: Ended) {
        tracing::info!(
            art = codes::RECORDING_STOP,
            wert = e.seconds,
            "mitschnitt stop"
        );
        if let Some(e) = e.error {
            tracing::warn!(art = "radio.recording_failed", error = %e, "mitschnitt failed");
            self.say(codes::MSG_RECORDING_FAILED, e);
        }
    }

    /// Meldungen der Schreib-Threads abholen.
    fn recording_tick(&mut self) {
        if let Some(e) = self.recording.as_mut().and_then(Recorder::poll) {
            // Von selbst zu Ende: Platte voll, nicht beschreibbar oder Thread weg.
            self.recording = None;
            self.send(Cmd::Record(None));
            let why = e.error.unwrap_or_else(|| "Schreiben abgebrochen".into());
            tracing::warn!(art = "radio.recording_stopped", error = %why, "mitschnitt failed, stopped");
            let kept = if e.closed && !e.files.is_empty() {
                ". Das Aufgenommene ist gespeichert"
            } else {
                ""
            };
            self.say(
                codes::MSG_RECORDING_STOPPED,
                format!("Mitschnitt angehalten: {why}{kept}"),
            );
        }
        let mut ended = Vec::new();
        self.recordings_closing.retain_mut(|r| match r.poll() {
            Some(e) => {
                ended.push(e);
                false
            }
            None => true,
        });
        for e in ended {
            self.recording_ended(e);
        }
    }

    /// Datei, in die gerade mitgeschnitten wird.
    pub fn recording_file(&self) -> Option<&Path> {
        self.recording.as_ref().and_then(Recorder::file)
    }

    pub fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    // ---- Takt des Control-Threads ----------------------------------------------------

    /// Regelmäßig aufrufen (alle paar Millisekunden): nächsten Titel bereitlegen,
    /// Meldungen des Mitschnitts abholen, alte Puffer freigeben.
    pub fn pump(&mut self) {
        self.pump_at(wall_now());
    }

    /// Wie [`Self::pump`] mit vorgegebener Uhrzeit (Unix-Sekunden). Die Tests treiben so die
    /// Zeit-Events mit einer simulierten Uhr.
    pub fn pump_at(&mut self, now: f64) {
        self.sync_voices();
        self.budget_tick();
        self.preload_tick();
        self.spare_tick();
        self.pace_tick(now);
        self.pump_queue();
        self.wanted_tick();
        self.resume_tick();
        self.event_tick(now);
        self.deck_return_tick();
        self.party_tick();
        self.dj_tick();
        self.drop_played_bufs();
        self.warm_tick();
    }

    /// Hält nur die Puffer fest, die der Mixer noch braucht (läuft, liegt bereit, pausiert).
    fn drop_played_bufs(&mut self) {
        if self.queued_bufs.is_empty() {
            return;
        }
        let current = self.status.current.load(Ordering::Acquire);
        let (pending, paused) = (self.pending, self.paused.map(|(u, _, _)| u));
        self.queued_bufs
            .retain(|(u, _)| *u == current || Some(*u) == pending || Some(*u) == paused);
    }

    /// Fordert Cue-Titel und (bei laufender Sendung) den nächsten Titel zum Vorab-Dekodieren
    /// an, sobald sie feststehen. Läuft jeden Takt, rechnet aber nur bei Änderung (#595).
    fn preload_tick(&mut self) {
        // In der Party spielen die zwei Decks, sie fordern selbst an. Der Cue und sein Nächster
        // wären hier zwei Titel umsonst: Rechenzeit und je Titel rund 90 MB.
        if self.duo.is_some() {
            return;
        }
        let mut want: Vec<usize> = Vec::new();
        if let Some(i) = self.show.first_music_from(self.cue_index()) {
            want.push(i);
        }
        // Steht die Sendung, auch den Titel nach dem Cue: „Start“ und gleich „Weiter“.
        let from = if self.running {
            self.current_index()
        } else {
            want.first().copied()
        };
        let next = from
            .filter(|_| !self.shuffle)
            .and_then(|i| self.show.next_music(i));
        want.extend(next);
        let mut key: Vec<u32> = want.iter().map(|&i| self.show.playlist[i].uid).collect();
        key.push(u32::from(self.running));
        if key == self.preload_key {
            return;
        }
        self.preload_key = key;
        // Im Stand keinen langen Mix auf Verdacht: Er belegt Lader und Speicher. Erst hier
        // gefragt, nicht in jedem Takt: Das liest von der Platte.
        if !self.running && next.is_some_and(|n| is_long(&self.show.playlist[n].path)) {
            want.pop();
        }
        for i in want {
            let Some(e) = self.show.playlist.get(i) else {
                continue;
            };
            // Zeit-Events haben ihren Puffer schon.
            if self.event_runs.contains_key(&e.uid) {
                continue;
            }
            let known = e.known().filter(|_| self.tuning.reuse_measured);
            self.preload.request_measured(&e.path, known);
        }
    }

    /// Wartet jemand auf eine Datei, die nur auf Vorrat lädt, oder wird die Zeit knapp? Dann
    /// laden alle mit voller Kraft ([`woa_engine::pace`]).
    fn pace_tick(&self, now: f64) {
        /// So lange vor dem Bedarf endet die Rücksicht.
        const SOON: f64 = 30.0;
        // Welcher Titel folgt, steht bei Zufall und Wiederholen nicht in der Playlist: Es zählt
        // jeder, der gerade lädt.
        let title_soon =
            || self.running && self.remaining_title() < SOON && self.preload.any_pending();
        // Der neue Satz wartet, bis das Cart auf Vorrat fertig ist.
        let set_waits = || {
            self.cart_inflight.iter().any(|(s, _)| *s == STOCK)
                && self.unloaded.iter().any(|u| matches!(u, Unloaded::Cart(_)))
        };
        if !self.cart_armed.is_empty()
            || set_waits()
            || self.event_waiting.iter().any(|w| w.at as f64 - now < SOON)
            || title_soon()
        {
            woa_engine::pace::hurry();
        }
    }

    /// Fragt ab und zu nach dem freien Speicher und passt die Vorräte an (nur im Betrieb).
    fn budget_tick(&mut self) {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(10);
        if !self.background || self.budget_at.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        self.budget_at = Some(std::time::Instant::now());
        let free = crate::process::memory().map(|(free, _)| free);
        self.set_budget(Budget::for_free_mb(free, self.cart_cache.bytes()));
    }

    /// Schaltet Neuerungen beim Laden aus oder ein. Was für das ganze Programm gilt, schaltet
    /// [`Tuning::apply_globals`].
    pub fn set_tuning(&mut self, t: Tuning) {
        self.tuning = t;
        self.stock_skip.clear();
        self.set_budget(self.budget);
        // Eingeschaltet: gleich nachsehen, was der Rechner hergibt.
        self.budget_at = None;
    }

    pub(crate) fn set_budget(&mut self, mut b: Budget) {
        if !self.tuning.cart_stock {
            b.cart_bytes = Budget::SMALL.cart_bytes;
        }
        if !self.tuning.spare_titles {
            b.spare_titles = Budget::SMALL.spare_titles;
        }
        self.cart_cache.set_limit(b.cart_bytes);
        if b.spare_titles != self.budget.spare_titles {
            tracing::info!(spare_titles = b.spare_titles, "titles kept in reserve");
            // Weniger Platz: Der nächste Titel und der Cue bleiben, der Vorrat dahinter geht.
            let keep: Vec<PathBuf> = self
                .show
                .playlist
                .iter()
                .filter(|e| self.preload_key.contains(&e.uid))
                .map(|e| e.path.clone())
                .collect();
            self.preload
                .set_capacity(crate::preload::MAX_READY + b.spare_titles, &keep);
        }
        self.budget = b;
    }

    /// Der nächste Takt darf wieder einen Titel auf Vorrat laden.
    #[cfg(test)]
    pub(crate) fn spare_now(&mut self) {
        self.spare_at = None;
    }

    /// Lädt bei laufender Sendung weitere Titel auf Vorrat: Hängt oder verschwindet das Laufwerk
    /// mit der Musik, geht die Sendung aus dem Speicher weiter. Einer nach dem anderen mit
    /// Abstand, damit der Vorrat keine Lastspitze macht.
    fn spare_tick(&mut self) {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(15);
        /// Längere Titel (Mixe) kosten zu viel Speicher.
        const LONGEST_SECONDS: f64 = 600.0;
        if self.budget.spare_titles == 0 || !self.running || self.shuffle || self.duo.is_some() {
            return;
        }
        if self.spare_at.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        self.spare_at = Some(std::time::Instant::now());
        // Der nächste Titel gehört `preload_tick`, der Vorrat beginnt dahinter.
        let mut at = self.current_index().and_then(|i| self.show.next_music(i));
        for _ in 0..self.budget.spare_titles {
            at = at.and_then(|i| self.show.next_music(i));
            let Some(e) = at.and_then(|i| self.show.playlist.get(i)) else {
                return;
            };
            if e.seconds.is_some_and(|s| s <= LONGEST_SECONDS)
                && !self.event_runs.contains_key(&e.uid)
                && !self.preload.knows(&e.path)
            {
                let known = e.known().filter(|_| self.tuning.reuse_measured);
                self.preload.request_measured(&e.path, known);
                return;
            }
        }
    }

    /// Logzeile Start→Ton mit Phasen (#595): Wartezeit in der Warteschlange, Dekodieren,
    /// Messen, Bereitlegen bis der Mixer beginnt, dazu Callback-Größe und Latenz des Geräts.
    fn log_load_trace(&mut self) {
        let Some(t) = self.load_trace.take() else {
            return;
        };
        let frames = woa_engine::latency::OUTPUT_CALLBACK_FRAMES.load(Ordering::Relaxed);
        let latency_ms = woa_engine::latency::output_latency().as_millis() as u64;
        tracing::info!(
            queue_wait_ms = t.queue_wait_ms,
            prep_ms = t.prep_ms,
            decode_ms = t.decode_ms,
            measure_ms = t.measure_ms,
            preloaded = t.preloaded,
            to_mixer_ms = t.queued_at.elapsed().as_millis() as u64,
            callback_frames = frames,
            device_latency_ms = latency_ms,
            "start to sound"
        );
    }

    fn pump_queue(&mut self) {
        self.collector.collect();
        if let Some(m) = self.guests.poll() {
            self.say(codes::MSG_GUEST_NOTICE, m);
        }
        self.recording_tick();
        let dropped = self.status.record_dropped.load(Ordering::Relaxed);
        if dropped > self.record_dropped_seen {
            let frames = (dropped - self.record_dropped_seen) / 2;
            self.record_dropped_seen = dropped;
            let ms = (frames * 1000 / u64::from(self.rate.max(1))).max(1);
            tracing::warn!(
                art = "radio.recording_dropped",
                frames,
                ms,
                "mitschnitt: samples dropped (queue full)"
            );
            // Nur ins Protokoll: Tun kann der Moderator nichts.
            self.note(codes::MSG_RECORDING_DROPPED);
        }
        if !self.running {
            return;
        }
        let cur = self.status.current.load(Ordering::Acquire);
        if let Some(p) = self.pending {
            if cur != p {
                // Noch bereitgelegt oder unterwegs: warten.
                return;
            }
            if self.status.plays.load(Ordering::Acquire) == self.pending_plays {
                // Derselbe Titel läuft noch (Wiederholen): der neue hat noch nicht begonnen.
                return;
            }
            // Mixer hat ihn begonnen.
            self.pending = None;
            self.log_load_trace();
        }
        // Nichts bereit: den Titel nach dem laufenden bereitlegen.
        let after = match self.index_of(cur) {
            Some(i) => i + 1,
            None if cur == NONE => {
                if self.status.playing.load(Ordering::Acquire) {
                    if let Some(Wanted::Jump { to, .. }) = self.wanted
                        && self.index_of(to).is_some()
                    {
                        // Ein Sprung wartet noch auf seine Datei, und der Titel davor ist aus:
                        // Die Sendung wartet auf ihn, auch ohne Auto-Weiter.
                        self.wanted = None;
                        self.awaiting = Some((to, false));
                        self.jump_awaited = Some(to);
                    }
                    if self.hold_for_awaited() {
                        return;
                    }
                    // Musik zu Ende, nichts mehr bereit: Sendung endet. Ohne Auto-Weiter
                    // bleibt der nächste Titel als Cue stehen.
                    self.running = false;
                    // Wartet ein Druck auf seinen Titel, bleibt der als Cue stehen.
                    if self.show.auto_next && self.wanted.is_none() {
                        self.cue = None;
                    }
                    self.send(Cmd::Stop);
                    self.codes.emit(codes::PLAYLIST_END);
                }
                return;
            }
            // Laufender Titel wurde aus der Playlist entfernt: mit dem Cue weiter.
            None => self.cue_index(),
        };
        let cur_idx = self.index_of(cur);
        if !self.show.auto_next {
            // Ohne Auto-Weiter nichts bereitlegen: der nächste Titel wird Cue für „Play“.
            self.awaiting = None;
            if let Some(i) = cur_idx {
                self.cue = self.next_title(i).map(|k| self.show.playlist[k].uid);
            }
            return;
        }
        // Ein ausgelöstes Event geht vor, auch bei Zufall und nach jeder Änderung der Playlist.
        let event = self
            .event_runs
            .iter()
            .filter(|(u, r)| r.fired && !r.started && **u != cur && !self.failed.contains(u))
            .filter_map(|(u, r)| Some((!r.hard, r.at, r.id, self.index_of(*u)?)))
            .min()
            .map(|(.., i)| i);
        // Eine gültige Zufallswahl bleibt stehen, bis ihre Datei gelesen ist.
        let picked = event.or_else(|| {
            self.next_pick
                .filter(|u| self.shuffle && !self.failed.contains(u))
                .and_then(|u| self.index_of(u))
        });
        let list = match picked {
            Some(i) => vec![i],
            None => self.candidates(cur_idx, after, true),
        };
        self.awaiting = None;
        for i in list {
            let uid = self.show.playlist[i].uid;
            if self.failed.contains(&uid) {
                continue;
            }
            // Der Titel wird gerade vorab dekodiert: im nächsten Takt nehmen, statt hier
            // zu dekodieren und alle anderen Befehle warten zu lassen (#595).
            // Läuft der Titel gleich aus, hilft Warten nicht: dann wie früher selbst laden.
            let left = self
                .status
                .end
                .load(Ordering::Acquire)
                .saturating_sub(self.status.position.load(Ordering::Acquire));
            let time = left > u64::from(self.rate) * PRELOAD_WAIT_SECONDS;
            if self.background {
                // Im Betrieb nie auf eine lange Datei warten; eine kurze kurz vor dem Ende
                // selbst lesen, falls der Lader gerade an einer langen sitzt.
                let ready = if time {
                    self.title_ready(i)
                } else {
                    self.ready_or_quick(i)
                };
                if !ready {
                    self.next_pick = Some(uid);
                    self.awaiting = Some((uid, false));
                    break;
                }
            } else if time && self.preload.is_pending(&self.show.playlist[i].path) {
                break;
            }
            self.next_pick = None;
            if self.queue_index(i) {
                if self.shuffle {
                    self.played.push(uid);
                }
                break;
            }
            // Kaputte Datei: überspringen (Meldung steht in `message`).
            self.failed.push(uid);
        }
    }

    /// Restzeit des laufenden Titels (Sekunden).
    pub fn remaining_title(&self) -> f64 {
        if self.status.current.load(Ordering::Acquire) == NONE {
            return 0.0;
        }
        let end = self.status.end.load(Ordering::Acquire);
        let pos = self.status.position.load(Ordering::Acquire);
        end.saturating_sub(pos) as f64 / f64::from(self.rate)
    }

    /// Restzeit bis zum Ende der Playlist (Sekunden): Rest des laufenden Titels plus die
    /// folgenden, abzüglich Überblendungen.
    pub fn remaining_total(&self) -> f64 {
        match self.current_index() {
            Some(i) => {
                let rest = self.remaining_title();
                let after = self.show.total_seconds_from(i + 1);
                let next = self
                    .show
                    .next_music(i)
                    .and_then(|k| self.show.playlist.get(k));
                let fade = match (self.show.playlist.get(i), next) {
                    (Some(a), Some(b)) => self.show.crossfade_entries(a, b).min(rest),
                    _ => 0.0,
                };
                rest + after - fade
            }
            None => self.show.total_seconds_from(self.cue_index()),
        }
    }

    /// Sekunden bis zum Ramp-Punkt (Intro-Ende) des laufenden Titels; `None`, wenn keiner
    /// gesetzt oder schon vorbei.
    pub fn ramp_remaining(&self) -> Option<f64> {
        let i = self.current_index()?;
        let e = self.show.playlist.get(i)?;
        // Ramp-Marke von Hand, sonst der geschätzte Gesangseinsatz (#299).
        let ramp = crate::show::vocal_mark(&e.cues, e.vocal)?.seconds;
        let pos = self.status.position.load(Ordering::Acquire) as f64 / f64::from(self.rate);
        let left = ramp - pos;
        (left > 0.0).then_some(left)
    }

    // ---- Cue-Punkte (Paket 15) -------------------------------------------------------

    /// Setzt die Cue-Punkte von Titel `index` als Undo-Schritt. Ein schon bereitgelegter
    /// Titel wird mit den neuen Punkten neu bereitgelegt; der laufende behält seine.
    pub fn set_cues(&mut self, index: usize, cues: Cues) -> Result<(), String> {
        let before = self.show.set_cues(index, cues)?;
        if before == cues {
            return Ok(());
        }
        let uid = self.show.playlist[index].uid;
        tracing::info!(index, ?cues, "cues set");
        self.cue_history.push(CueEdit {
            uid,
            before,
            after: cues,
        });
        self.cues_changed(uid);
        Ok(())
    }

    fn cues_changed(&mut self, uid: u32) {
        // Der bereitgelegte Titel selbst oder sein Vorgänger (Übergang hängt an beiden).
        let prev_of_pending = self
            .pending
            .and_then(|p| self.index_of(p))
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| self.show.playlist.get(i))
            .is_some_and(|e| e.uid == uid);
        if self.pending == Some(uid) || prev_of_pending {
            self.requeue();
        }
    }

    fn apply_cue_edit(&mut self, uid: u32, cues: Cues) -> bool {
        let Some(i) = self.index_of(uid) else {
            return false;
        };
        if self.show.set_cues(i, cues).is_err() {
            return false;
        }
        self.cues_changed(uid);
        true
    }

    /// Nimmt die letzte Cue-Bearbeitung zurück.
    pub fn undo_cues(&mut self) -> bool {
        match self.cue_history.take_undo() {
            Some(e) => self.apply_cue_edit(e.uid, e.before),
            None => false,
        }
    }

    /// Stellt die zurückgenommene Cue-Bearbeitung wieder her.
    pub fn redo_cues(&mut self) -> bool {
        match self.cue_history.take_redo() {
            Some(e) => self.apply_cue_edit(e.uid, e.after),
            None => false,
        }
    }

    pub fn can_undo_cues(&self) -> bool {
        self.cue_history.can_undo()
    }

    pub fn can_redo_cues(&self) -> bool {
        self.cue_history.can_redo()
    }

    // ---- Vorhören (PFL) --------------------------------------------------------------

    /// Hängt einen Kopfhörer-Ausgang ein oder aus.
    pub fn set_pfl(&mut self, mut pfl: Option<PflHandle>) {
        // DJ-Kopfhörer-Bus: die Sendeseite geht einmal an den Mixer, die Empfangsseite sitzt
        // im Vorhör-Spieler. Ohne Ausgang gibt es keinen Bus (Cue-Tasten gesperrt).
        let tx = pfl.as_mut().and_then(|h| h.bus_tx.take());
        let tx = tx.map(|t| basedrop::Owned::new(&self.collector.handle(), t));
        self.send(Cmd::CueBus(tx));
        self.pfl = pfl;
    }

    pub fn has_pfl(&self) -> bool {
        self.pfl.is_some()
    }

    /// Spitze des Vorhör-Ausgangs seit dem letzten Abholen (linear, 0 ohne PFL).
    pub fn take_pfl_peak(&self) -> f32 {
        self.pfl.as_ref().map_or(0.0, PflHandle::take_peak)
    }

    pub fn pfl_playing(&self) -> bool {
        self.pfl.as_ref().is_some_and(PflHandle::is_playing)
    }

    /// Stelle des Vorhörens in Sekunden ab Dateianfang (0 ohne Kopfhörer-Ausgang).
    pub fn pfl_position(&self) -> f64 {
        self.pfl.as_ref().map_or(0.0, PflHandle::position_seconds)
    }

    /// Hört `path` ab `from` vor. Liegt die Datei nicht schon vor, liest sie im Betrieb ein
    /// Hintergrund-Thread, und das Vorhören beginnt, sobald sie da ist ([`Self::pfl_poll`]).
    fn pfl_play(&mut self, path: &Path, from: f64, src: Option<PflSource>) -> Result<(), String> {
        let src = src.map(|s| (s, self.show.cart_set));
        let Some(rate) = self.pfl.as_ref().map(|h| h.rate) else {
            return Err("Kein Kopfhörer-Ausgang für das Vorhören eingestellt".into());
        };
        let stamp = crate::audio::file_stamp(path);
        let cached = self
            .pfl_cache
            .as_ref()
            .filter(|(p, st, buf)| p == path && *st == stamp && buf.frames() > 0)
            .map(|(_, _, buf)| buf.clone());
        let buf = match cached {
            Some(buf) => buf,
            None if self.background => {
                let loader = match self.pfl_loader.take() {
                    Some(l) if l.rate() == rate => l,
                    _ => Preloader::plain(rate),
                };
                self.pfl_loader = Some(loader);
                if let Some(l) = self.pfl_loader.as_mut() {
                    l.request(path);
                }
                self.pfl_wanted = Some((path.to_path_buf(), from, src));
                return Ok(());
            }
            None => {
                let s = load_stereo(path, rate)?;
                let buf = Shared::new(&self.collector.handle(), s);
                self.pfl_cache = Some((path.to_path_buf(), stamp, buf.clone()));
                buf
            }
        };
        self.pfl_wanted = None;
        self.pfl_start(path, buf, from, src)
    }

    fn pfl_start(
        &mut self,
        path: &Path,
        buf: Shared<Stereo>,
        from: f64,
        src: PflFrom,
    ) -> Result<(), String> {
        let Some(rate) = self.pfl.as_ref().map(|h| h.rate) else {
            return Err("Kein Kopfhörer-Ausgang für das Vorhören eingestellt".into());
        };
        let start = ((from.max(0.0) * f64::from(rate)) as usize).min(buf.frames());
        if let Some(h) = self.pfl.as_mut()
            && h.cmds.push(PflCmd::Play { buf, start }).is_err()
        {
            return Err("Vorhören: Warteschlange voll".into());
        }
        self.pfl_source = src;
        tracing::info!(from, "pfl start");
        tracing::info!(target: woa_telemetry::LOCAL_TARGET, datei = %path.display(), "pfl start");
        Ok(())
    }

    /// Startet ein angefordertes Vorhören, sobald der Hintergrund-Thread die Datei gelesen hat.
    pub fn pfl_poll(&mut self) {
        let Some((path, from, src)) = self.pfl_wanted.clone() else {
            return;
        };
        let Some(loader) = self.pfl_loader.as_mut() else {
            self.pfl_wanted = None;
            return;
        };
        let p = match loader.poll(&path) {
            Poll::Pending => return,
            Poll::Failed => {
                let err = loader
                    .take_failed(&path)
                    .unwrap_or_else(|| "Datei nicht lesbar".into());
                self.pfl_wanted = None;
                self.say(codes::MSG_PREVIEW_FAILED, err);
                return;
            }
            Poll::Ready => match loader.take(&path) {
                Some(p) => p,
                None => return,
            },
        };
        self.pfl_wanted = None;
        let buf = Shared::new(&self.collector.handle(), p.stereo);
        self.pfl_cache = Some((path.clone(), crate::audio::file_stamp(&path), buf.clone()));
        if let Err(e) = self.pfl_start(&path, buf, from, src) {
            self.say(codes::MSG_PREVIEW_FAILED, e);
        }
    }

    /// Wartet ein Vorhören auf seine Datei?
    pub fn pfl_loading(&self) -> bool {
        self.pfl_wanted.is_some()
    }

    /// Hört Titel `index` vor, ab Hook (falls `hook`), sonst ab Cue-In.
    pub fn pfl_title(&mut self, index: usize, hook: bool) -> Result<(), String> {
        let e = self
            .show
            .playlist
            .get(index)
            .ok_or_else(|| format!("Titel {} gibt es nicht", index + 1))?;
        let from = if hook {
            e.cues.hook.unwrap_or(e.cues.start())
        } else {
            e.cues.start()
        };
        let path = e.path.clone();
        self.pfl_play(&path, from, Some(PflSource::Title(index)))
    }

    /// Hört Titel `index` ab Sekunde `from` vor (Cue-Editor).
    pub fn pfl_title_at(&mut self, index: usize, from: f64) -> Result<(), String> {
        let path = self
            .show
            .playlist
            .get(index)
            .map(|e| e.path.clone())
            .ok_or_else(|| format!("Titel {} gibt es nicht", index + 1))?;
        self.pfl_play(&path, from, Some(PflSource::Title(index)))
    }

    /// Hört eine Datei (z. B. aus der Bibliothek) im Kopfhörer vor, von Anfang an.
    pub fn pfl_file(&mut self, path: &Path) -> Result<(), String> {
        self.pfl_play(path, 0.0, None)
    }

    /// Hört Cart `slot` ab `from` Sekunden vor (Cart-Schnitt).
    pub fn pfl_cart_at(&mut self, slot: usize, from: f64) -> Result<(), String> {
        let path = match self.show.carts.get(slot) {
            Some(Some(c)) => c.path.clone(),
            _ => return Err(format!("Cart {} ist frei", slot + 1)),
        };
        self.pfl_play(&path, from, Some(PflSource::Cart(slot)))
    }

    /// Hört Cart `slot` vor, ab seinem Cue-In.
    pub fn pfl_cart(&mut self, slot: usize) -> Result<(), String> {
        let path = match self.show.carts.get(slot) {
            Some(Some(c)) => c.path.clone(),
            _ => return Err(format!("Cart {} ist frei", slot + 1)),
        };
        let from = self.show.carts[slot]
            .as_ref()
            .map_or(0.0, |c| c.cues.start());
        self.pfl_play(&path, from, Some(PflSource::Cart(slot)))
    }

    /// Wird gerade `src` vorgehört? Dann zeigt ihr Knopf „Vorhören stoppen“.
    pub fn pfl_previewing(&self, src: PflSource) -> bool {
        self.pfl_current() == Some(src)
    }

    /// Die gerade vorgehörte Quelle, falls das Vorhören läuft.
    pub fn pfl_current(&self) -> Option<PflSource> {
        let (src, set) = self.pfl_source.filter(|_| self.pfl_playing())?;
        // Ein Cart aus einem anderen Satz ist nicht der auf demselben Platz.
        let other = matches!(src, PflSource::Cart(_)) && set != self.show.cart_set;
        (!other).then_some(src)
    }

    /// Knopf „Vorhören“: Läuft dieselbe Quelle, stoppt er; sonst hört er `src` vor (#205).
    pub fn pfl_toggle(&mut self, src: PflSource) -> Result<(), String> {
        if self.pfl_previewing(src) {
            self.pfl_stop();
            return Ok(());
        }
        match src {
            PflSource::Title(i) => self.pfl_title(i, false),
            PflSource::Cart(s) => self.pfl_cart(s),
            PflSource::Deck(d) => self.pfl_deck(d),
        }
    }

    /// Hält das Vorhören an.
    pub fn pfl_stop(&mut self) {
        self.pfl_wanted = None;
        if self.pfl_playing() {
            tracing::info!("pfl stop");
        }
        self.pfl_source = None;
        if let Some(h) = self.pfl.as_mut()
            && h.cmds.push(PflCmd::Stop).is_err()
        {
            tracing::warn!(art = "radio.pfl_queue_full", "pfl queue full");
        }
    }

    /// Ist die Sendung durch (für Offline-Render)?
    pub fn finished(&self) -> bool {
        !self.running
            && self.wanted.is_none()
            && self.pending.is_none()
            && self.status.current.load(Ordering::Acquire) == NONE
    }
}

/// Rendert die Playlist von `show` offline mit Crossfades und Auto-Gain (dieselben
/// Klassen wie live). Gibt Stereo bis zum Ende des letzten Titels zurück.
#[tracing::instrument(level = "info", skip_all, name = "show_render")]
pub fn render(show: &RadioShow, rate: u32) -> Result<Stereo, String> {
    const BLOCK: usize = 512;
    if show.playlist.is_empty() {
        return Err("Playlist ist leer".into());
    }
    let (mut c, mut mixer) = Controller::new(show.clone(), rate);
    c.codes.quiet = true;
    c.measure_missing();
    let total: f64 = c.show().total_seconds_from(0);
    let limit = ((total + 10.0) * f64::from(rate)) as usize;
    c.start();
    if let Some(m) = c.take_message() {
        return Err(m);
    }
    let mut out = Stereo::default();
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    loop {
        c.pump();
        mixer.process(&mut l, &mut r);
        out.left.extend_from_slice(&l);
        out.right.extend_from_slice(&r);
        c.pump();
        if c.finished() && !c.status().playing.load(Ordering::Acquire) {
            break;
        }
        if out.left.len() > limit {
            return Err("Render läuft über die erwartete Länge".into());
        }
    }
    let end = c.status().music_end.load(Ordering::Acquire) as usize;
    out.left.truncate(end);
    out.right.truncate(end);
    if let Some(m) = c.take_message() {
        tracing::warn!(art = "radio.render_failed", message = %m, "radio render");
    }
    Ok(out)
}

/// Aktuelle Unix-Zeit in Sekunden.
pub fn wall_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

// ---- Feste Zeit-Events (Paket 29) ----------------------------------------------------

impl Controller {
    /// Setzt die Event-Tabelle (gleiche Tabelle: nichts ändert sich).
    pub fn set_events(&mut self, table: EventTable) {
        if *self.events.table() != table {
            tracing::info!(events = table.events.len(), "event table set");
            self.events.set_table(table);
        }
    }

    pub fn events(&self) -> &EventTable {
        self.events.table()
    }

    /// Nächstes Event: Name, Sekunden bis dahin, hart.
    pub fn next_event(&self, now: f64) -> Option<(String, f64, bool)> {
        let u = self.events.upcoming()?;
        let name = self.events.table().get(u.id)?.name.clone();
        Some((name, u.at as f64 - now, u.hard))
    }

    /// Letztes gespieltes Event mit Abweichung (Sekunden, positiv = zu spät).
    pub fn last_event(&self) -> Option<&(String, f64)> {
        self.last_event.as_ref()
    }

    pub fn events_missed(&self) -> u32 {
        self.events_missed
    }

    fn event_uid(&self, id: u32, at: i64) -> Option<u32> {
        self.event_runs
            .iter()
            .find(|(_, r)| r.id == id && r.at == at)
            .map(|(u, _)| *u)
    }

    /// Fügt das Event als Playlist-Eintrag bei `at_index` ein.
    fn insert_event(&mut self, id: u32, at: i64, hard: bool, at_index: usize) -> Option<u32> {
        let ev = self.events.table().get(id)?.clone();
        let m = self.event_files.get(&id)?.1;
        let mut e = PlaylistEntry::new(ev.path.clone());
        e.uid = self.next_uid;
        self.next_uid += 1;
        e.set_measured(m);
        let uid = e.uid;
        let at_index = at_index.min(self.show.playlist.len());
        self.show.playlist.insert(at_index, e);
        self.event_runs.insert(
            uid,
            EventRun {
                id,
                name: ev.name,
                at,
                hard,
                fired: false,
                start: None,
                started: false,
            },
        );
        Some(uid)
    }

    /// Stelle in der Playlist, vor die ein hartes Event um `at` gehört: vor den ersten Titel,
    /// der erst nach `at - 1 s` beginnen würde. So läuft davor ein Titel bis zur Zeit und
    /// wird abgeblendet, statt dass das Event zu früh kommt.
    fn hard_index(&self, now: f64, at: i64) -> usize {
        let Some(cur) = self.current_index() else {
            return self.cue_index();
        };
        let target = at as f64 - 1.0 - now;
        let mut end = self.remaining_title();
        let mut k = cur + 1;
        while let Some(b) = self.show.playlist.get(k) {
            if b.voice.is_some() {
                // Voice-Tracks haben keine eigene Zeit.
                k += 1;
                continue;
            }
            let Some(a) = self
                .show
                .prev_music(k)
                .and_then(|p| self.show.playlist.get(p))
            else {
                break;
            };
            let start = end - self.show.crossfade_entries(a, b);
            if start >= target {
                // Nicht zwischen einen Voice-Track und seinen Titel schneiden.
                return if k > 0 && self.show.playlist[k - 1].voice.is_some() {
                    k - 1
                } else {
                    k
                };
            }
            end = start + b.play_seconds().unwrap_or(UNMEASURED_SECONDS);
            k += 1;
        }
        k.min(self.show.playlist.len())
    }

    fn event_tick(&mut self, now: f64) {
        let cur = self.status.current.load(Ordering::Acquire);
        let on_air = self.running && cur != NONE;
        // Gestartete Events: Abweichung festhalten, Erledigtes vergessen.
        let started: Vec<u32> = self
            .event_runs
            .iter()
            .filter(|(u, r)| !r.started && **u == cur)
            .map(|(u, _)| *u)
            .collect();
        for u in started {
            if let Some(r) = self.event_runs.get_mut(&u) {
                r.started = true;
                self.events_done.push(u);
                let dev = now - r.at as f64;
                tracing::info!(event = %r.name, hard = r.hard, deviation_s = dev, "time event started");
                self.last_event = Some((r.name.clone(), dev));
            }
        }
        self.event_runs.retain(|u, r| !r.started || *u == cur);
        let mut keep: Vec<u32> = self.event_runs.values().map(|r| r.id).collect();
        keep.extend(self.events.waiting_ids());
        keep.extend(self.event_waiting.iter().map(|w| w.id));
        self.event_files.retain(|id, _| keep.contains(id));
        self.event_wait_tick(now, on_air);
        // Ein hartes Event, dessen Zeit ohne Start verstrichen ist (gestoppt, pausiert, von Hand
        // gelöscht), darf nicht liegen bleiben: Es beginnt nie von selbst, und die Sendung
        // stünde an seiner Stelle still.
        let stale: Vec<(u32, i64)> = self
            .event_runs
            .iter()
            .filter(|(u, r)| {
                r.hard
                    && !r.started
                    && **u != cur
                    && now - r.at as f64 > crate::events::HARD_MAX_LATE + 5.0
            })
            .map(|(u, r)| (*u, r.at))
            .collect();
        for (uid, at) in stale {
            if let Some(name) = self.drop_event(uid) {
                self.event_missed(&name, at, "kam nicht an die Reihe");
            }
        }

        for a in self.events.tick(now, on_air) {
            match a {
                Action::Predecode { id, at, hard } => self.event_predecode(id, at, hard, now),
                Action::Fire {
                    id,
                    at,
                    hard,
                    in_secs,
                } => self.event_fire(id, at, hard, in_secs),
                Action::Missed { id, at, why } => {
                    let name = self
                        .events
                        .table()
                        .get(id)
                        .map_or_else(|| id.to_string(), |e| e.name.clone());
                    let why = match why {
                        MissedWhy::NotOnAir => "Sendung lief nicht".to_string(),
                        MissedWhy::TooLate(s) => format!("{s:.0} s zu spät erkannt"),
                    };
                    self.event_missed(&name, at, &why);
                    self.event_waiting.retain(|w| w.id != id);
                    if let Some(uid) = self.event_uid(id, at).filter(|u| *u != cur) {
                        self.drop_event(uid);
                    }
                }
            }
        }
    }

    fn event_missed(&mut self, name: &str, at: i64, why: &str) {
        self.events_missed += 1;
        tracing::warn!(art = "radio.event_missed", event = %name, at, %why, "time event missed");
        self.say(
            codes::MSG_EVENT_MISSED,
            format!("Event „{name}“ verpasst: {why}"),
        );
    }

    /// Nimmt ein nicht gestartetes Event wieder aus Playlist und Mixer. Liefert seinen Namen,
    /// wenn es noch in der Playlist stand.
    fn drop_event(&mut self, uid: u32) -> Option<String> {
        let run = self.event_runs.remove(&uid)?;
        // Ein alter Startbefehl ließe das nächste harte Event zu früh los. Liegt schon eins
        // bereit, gehört der Startbefehl ihm.
        let other = self
            .pending
            .is_some_and(|p| self.event_runs.get(&p).is_some_and(|r| r.hard));
        if !other {
            self.send(Cmd::ClearStartAt);
        }
        let i = self.index_of(uid);
        if let Some(i) = i {
            self.show.playlist.remove(i);
            if self.cue == Some(uid) {
                self.set_cue(i);
            }
        }
        if self.pending == Some(uid) {
            // Auch pausiert: Sonst wartet der Mixer nach „Weiter“ auf dieses Event.
            self.send(Cmd::ClearNext);
            self.pending = None;
            self.next_pick = None;
        }
        i.map(|_| run.name)
    }

    fn event_predecode(&mut self, id: u32, at: i64, hard: bool, now: f64) {
        let Some(ev) = self.events.table().get(id).cloned() else {
            return;
        };
        if !self.event_files.contains_key(&id) {
            if self.background {
                self.event_loader.poll(&ev.path);
                self.event_waiting.retain(|w| w.id != id);
                self.event_waiting.push(EventWait {
                    id,
                    at,
                    hard,
                    due: false,
                });
                return;
            }
            match load_stereo(&ev.path, self.rate) {
                Ok(s) => {
                    let m = measure(&s, self.rate);
                    let sh = Shared::new(&self.collector.handle(), s);
                    self.event_files.insert(id, (sh, m));
                }
                Err(err) => {
                    self.event_load_failed(&ev.name, &err);
                    return;
                }
            }
        }
        self.event_plan(id, at, hard, now);
    }

    fn event_load_failed(&mut self, name: &str, err: &str) {
        tracing::warn!(art = "radio.event_load_failed", event = %name, error = %err, "event file load failed");
        self.say(
            codes::MSG_EVENT_LOAD_FAILED,
            format!("Event „{name}“: {err}"),
        );
        self.events_missed += 1;
    }

    /// Setzt Events ein, deren Datei der Hintergrund-Thread fertig gelesen hat. War ihre Zeit
    /// schon da, lösen sie jetzt aus, außer ein hartes Event käme zu spät.
    fn event_wait_tick(&mut self, now: f64, on_air: bool) {
        for w in std::mem::take(&mut self.event_waiting) {
            let Some(ev) = self.events.table().get(w.id).cloned() else {
                continue;
            };
            match self.event_loader.poll(&ev.path) {
                Poll::Pending => {
                    let late = now - w.at as f64;
                    if w.hard && w.due && late > crate::events::HARD_MAX_LATE {
                        self.event_too_late(&ev.name, w.at, late);
                    } else {
                        self.event_waiting.push(w);
                    }
                }
                Poll::Failed => {
                    let err = self
                        .event_loader
                        .take_failed(&ev.path)
                        .unwrap_or_else(|| "Datei nicht lesbar".into());
                    self.event_load_failed(&ev.name, &err);
                }
                Poll::Ready => {
                    let Some(p) = self.event_loader.take(&ev.path) else {
                        self.event_waiting.push(w);
                        continue;
                    };
                    let sh = Shared::new(&self.collector.handle(), p.stereo);
                    self.event_files.insert(w.id, (sh, p.measured));
                    if w.due && !on_air {
                        self.event_missed(&ev.name, w.at, "Sendung lief nicht");
                    } else if w.due {
                        self.event_fire(w.id, w.at, w.hard, (w.at as f64 - now).max(0.0));
                    } else {
                        self.event_plan(w.id, w.at, w.hard, now);
                    }
                }
            }
        }
    }

    fn event_too_late(&mut self, name: &str, at: i64, late: f64) {
        self.events_missed += 1;
        tracing::warn!(art = "radio.event_missed", event = %name, at, late, "time event missed, file still loading");
        self.say(
            codes::MSG_EVENT_MISSED,
            format!("Event „{name}“ verpasst: Datei lädt noch ({late:.0} s nach der Zeit)"),
        );
    }

    /// Hartes Event schon jetzt an seine Stelle setzen.
    fn event_plan(&mut self, id: u32, at: i64, hard: bool, now: f64) {
        let Some(name) = self.events.table().get(id).map(|e| e.name.clone()) else {
            return;
        };
        if hard && self.event_uid(id, at).is_none() {
            let idx = self.hard_index(now, at);
            self.insert_event(id, at, true, idx);
            tracing::info!(event = %name, index = idx, "hard event planned");
        }
    }

    fn event_fire(&mut self, id: u32, at: i64, hard: bool, in_secs: f64) {
        if !self.event_files.contains_key(&id) {
            // Datei lädt noch: gleich danach auslösen. Sonst ließ sie sich nicht laden (schon
            // gemeldet).
            if let Some(w) = self.event_waiting.iter_mut().find(|w| w.id == id) {
                w.due = true;
            }
            return;
        }
        // Gleich hinter den laufenden Titel; steht der nicht mehr in der Playlist, dorthin, wo
        // sie weitergeht.
        let slot = self
            .current_index()
            .map_or_else(|| self.cue_index(), |c| c + 1);
        let uid = match self.event_uid(id, at) {
            Some(u) => u,
            None => match self.insert_event(id, at, hard, slot) {
                Some(u) => u,
                None => return,
            },
        };
        if self.status.current.load(Ordering::Acquire) == uid {
            // Von Hand schon vor seiner Zeit gestartet.
            return;
        }
        // Ein hartes Event zur selben Zeit geht vor, das weiche kommt gleich danach.
        let hard_first = self
            .event_runs
            .iter()
            .filter(|(_, r)| !hard && r.hard && r.fired && !r.started)
            .filter_map(|(u, _)| self.index_of(*u))
            .max();
        let frame =
            // Etwas Vorlauf: Ein zu spät geladenes Event schneidet trotzdem ein.
            self.status.clock.load(Ordering::Acquire)
                + (in_secs.max(0.25) * f64::from(self.rate)) as u64;
        if let Some(r) = self.event_runs.get_mut(&uid) {
            r.fired = true;
            r.start = hard.then_some(frame);
        }
        if let Some(h) = hard_first {
            // In der Playlist direkt dahinter, sonst käme das harte danach noch einmal.
            if let Some(i) = self.index_of(uid).filter(|&i| i < h) {
                let e = self.show.playlist.remove(i);
                self.show.playlist.insert(h, e);
            }
            return;
        }
        // Das Event muss das nächste sein: gleich hinter den laufenden Titel.
        if let Some(i) = self.index_of(uid)
            && i != slot
        {
            let e = self.show.playlist.remove(i);
            // Lag es davor, rückt durch das Herausnehmen alles einen Platz vor.
            let to = if i < slot { slot - 1 } else { slot }.min(self.show.playlist.len());
            self.show.playlist.insert(to, e);
        }
        if self.pending != Some(uid) && self.show.auto_next {
            // Unmittelbar bereitlegen (die Datei ist geladen): Zufall und „Titel wiederholen“
            // wählten sonst einen anderen Titel.
            self.unqueue();
            self.next_pick = None;
            self.awaiting = None;
            if let Some(i) = self.index_of(uid)
                && self.queue_index(i)
                && self.shuffle
            {
                self.played.push(uid);
            }
        }
        if hard {
            let cut = (self.remaining_title() - in_secs).max(0.0);
            tracing::info!(id, in_secs, cut_s = cut, "hard event armed");
        } else {
            tracing::info!(id, "soft event queued after the running title");
        }
    }
}

// ---- Voice-Tracking (Paket 30) --------------------------------------------------------

impl Controller {
    /// Gleicht die Voice-Tracks mit ihren Nachbarn ab; was sich geändert hat, steht auf
    /// „prüfen“ und wird nicht gesendet.
    fn sync_voices(&mut self) {
        let flagged = self.show.relink_voices();
        for i in flagged {
            let name = self
                .show
                .playlist
                .get(i)
                .map(PlaylistEntry::title)
                .unwrap_or_default();
            tracing::warn!(art = "radio.voice_check", index = i, voice = %name, "voice track neighbour changed, needs check");
            self.say(codes::MSG_VOICE_CHECK, format!(
                "Voice-Track „{name}“ (Eintrag {}): ein Nachbar hat sich geändert, bitte prüfen",
                i + 1
            ));
            // Einen schon bereitgelegten Titel ohne diesen Voice-Track neu bereitlegen, aber
            // nie den Start selbst (noch kein Titel am Laufen) wegräumen.
            if self.status.current.load(Ordering::Acquire) != NONE {
                self.requeue();
            }
        }
        self.poll_preview();
    }

    /// Legt den Voice-Track vor dem Titel `index` (Kennung `uid`) beim Mixer bereit.
    fn queue_voice(&mut self, index: usize, uid: u32) {
        let Some(vi) = index.checked_sub(1) else {
            return;
        };
        let Some(ve) = self.show.playlist.get(vi).filter(|e| e.voice.is_some()) else {
            return;
        };
        let Some(v) = ve.voice.clone() else { return };
        let (path, name) = (ve.path.clone(), ve.title());
        if v.check {
            tracing::warn!(
                voice = %name,
                art = "radio.voice.skipped",
                wert = 1i64,
                "voice track skipped: needs check"
            );
            self.say(codes::MSG_VOICE_SKIPPED, format!(
                "Voice-Track „{name}“ übersprungen: Nachbar geändert. Zum Senden den Eintrag „prüfen“ \
                 in der Playlist öffnen und bestätigen"
            ));
            return;
        }
        let loaded = match self.voice_loader.take(&path) {
            Some(p) => Ok((p.stereo, p.measured)),
            None => match self.voice_loader.take_failed(&path) {
                Some(e) => Err(e),
                // Moderationen sind kurz (höchstens MAX_VOICE_SECONDS).
                None => load_stereo(&path, self.rate).map(|s| {
                    let m = measure(&s, self.rate);
                    (s, m)
                }),
            },
        };
        let (stereo, m) = match loaded {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!(art = "radio.voice_load_failed", error = %e, "voice track load failed");
                self.say(
                    codes::MSG_VOICE_LOAD_FAILED,
                    format!("Voice-Track „{name}“: {e}"),
                );
                return;
            }
        };
        if stereo.frames() == 0 {
            self.say(
                codes::MSG_VOICE_EMPTY,
                format!("Voice-Track „{name}“ ist leer"),
            );
            return;
        }
        let auto = crate::level::auto_gain_db(m.lufs, m.peak_db, self.show.target_lufs);
        let gain = db_to_gain(auto + v.params.gain_db);
        let frames = v.params.frames(self.rate, stereo.frames());
        let buf = Shared::new(&self.collector.handle(), stereo);
        tracing::info!(
            voice = %name,
            offset_s = v.params.offset,
            duck_db = v.params.duck_db,
            gain_db = auto + v.params.gain_db,
            "voice track queued"
        );
        self.send(Cmd::VoiceOver {
            uid,
            buf,
            gain,
            frames,
        });
    }

    /// Legt eine Sprachdatei als Voice-Track bei `at` in die Playlist (gemessen, an die jetzigen
    /// Nachbarn gebunden, Beginn der Stimme vorgeschlagen). Gibt den Index zurück.
    #[tracing::instrument(level = "info", skip_all, name = "voice_add")]
    pub fn add_voice(&mut self, path: &Path, at: Option<usize>) -> Result<usize, String> {
        let m = crate::audio::measure_file(path, self.rate)?;
        self.add_voice_measured(path, m, at)
    }

    /// Wie [`Self::add_voice`] mit fertiger Messung ([`crate::station::Station::add_voice`]
    /// misst im Hintergrund).
    pub fn add_voice_measured(
        &mut self,
        path: &Path,
        m: Measured,
        at: Option<usize>,
    ) -> Result<usize, String> {
        if m.seconds < 0.2 {
            return Err(format!("{}: zu kurz für eine Moderation", path.display()));
        }
        if m.seconds > crate::voicetrack::MAX_VOICE_SECONDS {
            return Err(format!(
                "{}: länger als {} s",
                path.display(),
                crate::voicetrack::MAX_VOICE_SECONDS
            ));
        }
        let mut e = PlaylistEntry::new(path);
        e.uid = self.next_uid;
        self.next_uid += 1;
        e.set_measured(m);
        // Die Cue-Vorschläge der Titel-Analyse gelten nicht für eine Moderation.
        e.cues = Cues::default();
        let at = at.unwrap_or(self.show.playlist.len());
        let i = self.show.insert_voice(at, e);
        self.requeue();
        tracing::info!(file = %path.display(), index = i, "voice track added");
        Ok(i)
    }

    /// Ändert die Werte von Voice-Track `index`.
    pub fn set_voice(
        &mut self,
        index: usize,
        params: crate::voicetrack::VoiceParams,
    ) -> Result<(), String> {
        self.show.set_voice_params(index, params)?;
        self.requeue();
        Ok(())
    }

    /// Bestätigt einen Voice-Track auf „prüfen“.
    pub fn confirm_voice(&mut self, index: usize) -> Result<(), String> {
        self.show.confirm_voice(index)?;
        self.codes.emit(codes::VOICE_CONFIRMED);
        self.requeue();
        Ok(())
    }

    /// Rendert A, Stimme, B im Hintergrund und spielt das Ergebnis im Kopfhörer (PFL), nie auf
    /// Sendung. Das Ergebnis holt [`Self::pump_at`] ab.
    pub fn pfl_voice(&mut self, index: usize) -> Result<(), String> {
        let Some(rate) = self.pfl.as_ref().map(|h| h.rate) else {
            return Err("Kein Kopfhörer-Ausgang für das Vorhören eingestellt".into());
        };
        let show = self.show.voice_preview(index)?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("woa-voice-preview".into())
            .spawn(move || {
                let _ = tx.send(render(&show, rate));
            })
            .map_err(|e| format!("Vorhören: {e}"))?;
        self.preview = Some(rx);
        Ok(())
    }

    fn poll_preview(&mut self) {
        let Some(rx) = self.preview.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(s)) => {
                self.preview = None;
                if let Err(e) = self.pfl_stereo(s) {
                    self.report(codes::MSG_PREVIEW_FAILED, e);
                }
            }
            Ok(Err(e)) => {
                self.preview = None;
                self.report(codes::MSG_PREVIEW_FAILED, format!("Vorhören: {e}"));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.preview = None,
        }
    }

    fn pfl_stereo(&mut self, s: Stereo) -> Result<(), String> {
        self.pfl_source = None;
        let buf = Shared::new(&self.collector.handle(), s);
        let Some(h) = self.pfl.as_mut() else {
            return Err("Kein Kopfhörer-Ausgang für das Vorhören eingestellt".into());
        };
        h.cmds
            .push(PflCmd::Play { buf, start: 0 })
            .map_err(|_| "Vorhören: Warteschlange voll".to_string())
    }
}

/// Gesangseinsatz eines Carts aus dem dekodierten Puffer (#299); kurze Jingles ohne Intro
/// liefern `None`. Läuft auf dem Control-Thread beim Laden, nie im Audio-Thread.
/// Ein parallel geladenes Cart: Platz, Pfad, Audio und Gesangseinsatz oder Fehler.
type CartLoaded = (usize, PathBuf, Result<(Stereo, Option<f64>), String>);

/// Ab dieser Dateigröße (etwa 5 Minuten MP3) sagt WOA dazu, dass die Datei noch lädt; bei
/// kürzeren ist sie da, bevor jemand den Satz gelesen hat.
const LONG_BYTES: u64 = 8 << 20;

fn is_long(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.len() > LONG_BYTES)
}

/// Bis zu dieser Größe liest der Control-Thread eine gepackte Datei (MP3, FLAC …) selbst: ein
/// Jingle von etwa 20 Sekunden, wenige Hundertstelsekunden Arbeit. Früher galt die Grenze von
/// 8 MiB für alles; eine gewöhnliche MP3 hielt dann alle Tasten 1 bis 2 Sekunden an.
const QUICK_PACKED_BYTES: u64 = 512 << 10;

/// Dasselbe für WAV und AIFF: Dort ist nichts zu dekodieren.
const QUICK_PLAIN_BYTES: u64 = 8 << 20;

fn is_quick(path: &Path) -> bool {
    let plain = path.extension().is_some_and(|x| {
        ["wav", "aif", "aiff"]
            .iter()
            .any(|k| x.eq_ignore_ascii_case(k))
    });
    let limit = if plain {
        QUICK_PLAIN_BYTES
    } else {
        QUICK_PACKED_BYTES
    };
    std::fs::metadata(path).is_ok_and(|m| m.len() <= limit)
}

/// Platz eines Auftrags, der zu keiner Taste gehört ([`Controller::take_stock_job`]).
const STOCK: usize = usize::MAX;

/// Dekodierte Carts nach Pfad und Dateistand, begrenzt auf `limit` Bytes ([`Budget`]); was am
/// längsten nicht gebraucht wurde, fällt zuerst heraus.
struct CartCache {
    items: Vec<CartCached>,
    tick: u64,
    limit: usize,
}

impl Default for CartCache {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            tick: 0,
            limit: Budget::SMALL.cart_bytes,
        }
    }
}

struct CartCached {
    path: PathBuf,
    stamp: Option<String>,
    buf: Shared<Stereo>,
    vocal: Option<f64>,
    used: u64,
}

fn stereo_bytes(s: &Stereo) -> usize {
    (s.left.len() + s.right.len()) * std::mem::size_of::<f32>()
}

impl CartCache {
    /// Liegt die Datei hier? Ohne Blick auf die Platte, vielleicht also in einem alten Stand.
    fn has(&self, path: &Path) -> bool {
        self.items.iter().any(|c| c.path == path)
    }

    fn get(&mut self, path: &Path) -> Option<(Shared<Stereo>, Option<f64>)> {
        let stamp = crate::audio::file_stamp(path);
        self.tick += 1;
        let tick = self.tick;
        let hit = self
            .items
            .iter_mut()
            .find(|c| c.path == path && c.stamp == stamp)?;
        hit.used = tick;
        Some((hit.buf.clone(), hit.vocal))
    }

    fn put(&mut self, path: &Path, buf: Shared<Stereo>, vocal: Option<f64>) {
        self.items.retain(|c| c.path != path);
        if stereo_bytes(&buf) > self.limit {
            return;
        }
        self.tick += 1;
        self.items.push(CartCached {
            path: path.to_path_buf(),
            stamp: crate::audio::file_stamp(path),
            buf,
            vocal,
            used: self.tick,
        });
        self.shrink();
    }

    fn bytes(&self) -> usize {
        self.items.iter().map(|c| stereo_bytes(&c.buf)).sum()
    }

    fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
        self.shrink();
    }

    fn shrink(&mut self) {
        while self.bytes() > self.limit {
            let Some(oldest) = self
                .items
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.used)
                .map(|(i, _)| i)
            else {
                break;
            };
            self.items.swap_remove(oldest);
        }
    }
}

pub(crate) fn cart_vocal_start(s: &Stereo, rate: u32) -> Option<f64> {
    woa_dsp::analysis::vocal::detect_vocal_start(&s.left, &s.right, rate)
}

#[cfg(test)]
mod cart_cache_tests {
    use super::*;

    /// Nach dem Start holt WOA alle Sätze in den Speicher, wenn genug davon frei ist. Der Wechsel
    /// des Satzes lädt dann nichts mehr. Auf kleinen Rechnern bleibt es beim aktiven Satz.
    #[test]
    fn all_cart_sets_are_stocked_only_with_enough_memory() {
        let sound = |frames: usize| Stereo {
            left: vec![0.1; frames],
            right: vec![0.1; frames],
        };
        let mut show = crate::RadioShow::default();
        // Die Dateien gibt es nicht: Der Stand ist beide Male derselbe (keiner).
        for (set, names) in [(1, vec!["a", "zu-gross"]), (2, vec!["kaputt", "b"])] {
            show.cart_sets[set].carts = names.iter().map(|n| Some(CartEntry::new(*n))).collect();
        }
        let (mut c, _m) = Controller::new_deferred(show, 48_000);
        c.set_background_loading(true);
        c.budget = Budget::SMALL;
        assert_eq!(c.take_stock_job(), None, "wenig Speicher: kein Vorrat");

        c.budget = Budget {
            cart_bytes: Budget::SMALL.cart_bytes + (4 << 20),
            ..Budget::SMALL
        };
        c.cart_cache.set_limit(c.budget.cart_bytes);
        let mut asked = Vec::new();
        while let Some((slot, p)) = c.take_stock_job() {
            assert_eq!(c.take_stock_job(), None, "einer nach dem anderen");
            let name = p.to_string_lossy().into_owned();
            let r = match name.as_str() {
                "kaputt" => Err("nicht lesbar".into()),
                "zu-gross" => Ok((sound(110 << 20), None)),
                _ => Ok((sound(48_000), Some(1.5))),
            };
            c.cart_decoded(slot, &p, r);
            asked.push(name);
        }
        assert_eq!(
            asked,
            ["a", "zu-gross", "kaputt", "b"],
            "jeder genau einmal"
        );
        assert_eq!(c.take_message(), None, "der Moderator erfährt davon nichts");

        // Abgeschaltet gelten die alten Grenzen, auch wenn Speicher frei ist.
        let big = c.budget;
        c.set_tuning(Tuning {
            cart_stock: false,
            spare_titles: false,
            ..Tuning::default()
        });
        c.set_budget(Budget {
            spare_titles: 4,
            ..big
        });
        assert_eq!(c.budget, Budget::SMALL);
        c.set_tuning(Tuning::default());
        c.set_budget(big);
        assert_eq!(c.budget, big);

        c.select_cart_set(1).unwrap();
        assert!(c.carts[0].is_some(), "sofort da");
        assert_eq!(c.cart_vocal[0], Some(1.5));
        assert!(c.carts[1].is_none() && c.unloaded.contains(&Unloaded::Cart(1)));
        c.stock_rests = None;
        assert_eq!(c.take_stock_job(), None, "der offene Satz geht vor");
    }

    /// Ein Cart lädt gerade auf Vorrat, da öffnet der Moderator seinen Satz und drückt es: Es
    /// wird kein zweites Mal gelesen und startet, sobald es da ist.
    #[test]
    fn a_cart_from_stock_goes_straight_to_the_waiting_key() {
        let mut show = crate::RadioShow::default();
        show.cart_sets[1].carts = vec![Some(CartEntry::new("a"))];
        let (mut c, _m) = Controller::new_deferred(show, 48_000);
        c.set_background_loading(true);
        c.budget.cart_bytes += 4 << 20;
        c.cart_cache.set_limit(c.budget.cart_bytes);
        let (slot, p) = c.take_stock_job().unwrap();
        c.select_cart_set(1).unwrap();
        c.trigger_cart(0);
        assert!(c.cart_armed(0));
        assert_eq!(c.take_urgent_cart_job(), None, "lädt schon");
        let s = Stereo {
            left: vec![0.1; 4_800],
            right: vec![0.1; 4_800],
        };
        c.cart_decoded(slot, &p, Ok((s, None)));
        assert!(c.carts[0].is_some() && !c.cart_loading(0) && !c.cart_armed(0));
        assert_eq!(c.take_cart_job(), None);
    }

    /// Schrumpft die Grenze, weil der Rechner knapp wird, fällt das am längsten Ungenutzte heraus.
    #[test]
    fn a_smaller_limit_drops_the_oldest() {
        let collector = Collector::new();
        let buf = || {
            let half = vec![0.0f32; 1_000];
            let s = Stereo {
                left: half.clone(),
                right: half,
            };
            Shared::new(&collector.handle(), s)
        };
        let mut c = CartCache::default();
        for name in ["a", "b", "c"] {
            c.put(Path::new(name), buf(), None);
        }
        assert_eq!(c.bytes(), 24_000);
        assert!(c.get(Path::new("a")).is_some());
        c.set_limit(16_000);
        assert!(c.get(Path::new("b")).is_none());
        assert!(c.get(Path::new("a")).is_some() && c.get(Path::new("c")).is_some());
    }
}
