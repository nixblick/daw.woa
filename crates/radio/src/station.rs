//! Der Controller in einem eigenen Thread: Die Sendung läuft weiter, auch wenn die
//! Oberfläche gerade nicht zeichnet (Fenster minimiert). Die Oberfläche schickt Aufträge
//! als Closures und liest einen Schnappschuss ([`View`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio::{Measured, Stereo, measure_file};
use crate::control::Controller;
use crate::show::{PlaylistEntry, RadioShow};
use crate::{CARTS, mixer::NONE};

/// Takt des Control-Threads.
const TICK: Duration = Duration::from_millis(10);
/// So lange darf das Beenden auf die letzte Mitschnitt-Datei warten.
const RECORDING_CLOSE: Duration = Duration::from_secs(3);
/// So lange steht eine Meldung in der Ansicht (#644).
const MESSAGE_TTL: Duration = Duration::from_secs(30);
/// Höchstens so viele Meldungszeilen gleichzeitig (#644: der Stapel verdeckte die Sendeanzeige).
const MESSAGE_MAX: usize = 3;

/// Die Meldungszeilen der Radio-Ansicht (#644, Tester 18.12.2026: „die Zeilen werden immer
/// mehr“). Dieselbe Meldung steht nur einmal da (die neue ersetzt die alte), jede läuft nach
/// [`MESSAGE_TTL`] ab, und es bleiben höchstens [`MESSAGE_MAX`] Zeilen.
#[derive(Debug, Default)]
struct MessageLog {
    lines: Vec<(String, Instant)>,
}

impl MessageLog {
    fn push(&mut self, text: String) {
        self.push_at(text, Instant::now());
    }

    fn push_at(&mut self, text: String, now: Instant) {
        self.lines.retain(|(t, _)| *t != text);
        self.lines.push((text, now));
        if self.lines.len() > MESSAGE_MAX {
            self.lines.drain(..self.lines.len() - MESSAGE_MAX);
        }
    }

    fn expire(&mut self, now: Instant) {
        self.lines
            .retain(|(_, at)| now.saturating_duration_since(*at) < MESSAGE_TTL);
    }

    fn texts(&self) -> Vec<String> {
        self.lines.iter().map(|(t, _)| t.clone()).collect()
    }
}

type Job = Box<dyn FnOnce(&mut Controller) + Send>;

/// Auftrag an den Mess-Thread.
enum MeasureJob {
    /// Gerade hinzugefügt: auf jeden Fall messen.
    New(PathBuf),
    /// Beim Laden oder Umschalten einer Playlist: nur, falls nötig ([`needs_measuring`]).
    IfMissing(Box<PlaylistEntry>),
}

/// Fehlt dem Titel eine gültige Messung? Fragt nach dem Stand der Datei, wartet also vielleicht auf
/// die Platte. `unreadable`: Dateien, die in genau diesem Stand schon nicht lesbar waren. Sie
/// werden erst nach einer Änderung wieder versucht.
fn needs_measuring(e: &PlaylistEntry, unreadable: &HashMap<PathBuf, Option<String>>) -> bool {
    !e.is_measured()
        && unreadable
            .get(&e.path)
            .is_none_or(|old| *old != crate::audio::file_stamp(&e.path))
}

enum Msg {
    /// Befehl samt Zeitpunkt des Absendens (Wartezeit fürs Log, #595).
    Job(Job, Instant),
    Measured(PathBuf, Result<Measured, String>),
    /// Ein Cart aus dem Hintergrund-Lader: Platz, Pfad, Audio und Gesangseinsatz.
    CartDecoded(usize, PathBuf, Result<(Stereo, Option<f64>), String>),
    Quit,
}

/// Ein Titel in der Anzeige.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewEntry {
    pub title: String,
    pub path: PathBuf,
    pub seconds: Option<f64>,
    pub lufs: Option<f64>,
    pub gain_db: f64,
    /// Cue-Punkte (Paket 15).
    pub cues: crate::cues::Cues,
    /// Voice-Track: Beginn der Stimme, ob der Eintrag auf „prüfen“ steht (Paket 30).
    pub voice: Option<VoiceBrief>,
    /// Erster Gesangseinsatz (#299): Ramp-Marke oder Schätzung.
    pub vocal: Option<crate::show::VocalMark>,
}

/// Kurzform eines Voice-Tracks für die Anzeige.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceBrief {
    pub params: crate::voicetrack::VoiceParams,
    pub check: bool,
}

/// Zustand eines Decks für die Anzeige.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeckView {
    /// Titelname, `None` = leer.
    pub title: Option<String>,
    pub path: Option<PathBuf>,
    pub cues: crate::Cues,
    pub playing: bool,
    /// Sekunden bis zum Ende (Cue-Out).
    pub remaining: f64,
    /// Länge von Cue-In bis Cue-Out in Sekunden.
    pub length: f64,
    /// „Zurück zur Playlist“ an (gilt auch für ein leeres Deck).
    pub back_to_playlist: bool,
    /// Erster Gesangseinsatz (#299): Ramp-Marke oder Schätzung.
    pub vocal: Option<crate::show::VocalMark>,
    /// Belegt, die Datei lädt noch im Hintergrund (#655).
    pub loading: bool,
    /// Startet von selbst, sobald die Datei gelesen ist.
    pub armed: bool,
}

/// Schnappschuss für die Oberfläche.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    /// Geteilt: neu gebaut nur, wenn sich die Sendung ändert; ein Bild kopiert nur den Zeiger
    /// (Review 22.12.2026).
    pub playlist: Arc<Vec<ViewEntry>>,
    /// Namen aller Playlisten und Index der aktiven (crate::playlists).
    pub playlists: Vec<String>,
    pub active_playlist: usize,
    pub current: Option<usize>,
    pub cue: usize,
    pub running: bool,
    /// „Start“ gedrückt, der Titel lädt noch und startet dann von selbst.
    pub start_waiting: bool,
    /// Sendung läuft, ist aber still: Der nächste Titel lädt noch.
    pub holding: bool,
    pub remaining_title: f64,
    /// Wiederholen: aus, Playlist, Titel.
    pub repeat: crate::control::Repeat,
    /// Zufällige Reihenfolge.
    pub shuffle: bool,
    /// Pausiert: (Restzeit, Länge) des angehaltenen Titels in Sekunden.
    pub paused: Option<(f64, f64)>,
    pub remaining_total: f64,
    pub crossfade_seconds: f64,
    /// Stopp mit Ausblenden an (#227) und seine Dauer (Sekunden).
    pub stop_fade: bool,
    pub stop_fade_seconds: f64,
    /// Dauer der Fade-Tasten (Sekunden).
    pub fade_seconds: f64,
    /// Auto-Weiter in der Sende-Playlist (#148).
    pub auto_next: bool,
    /// Regler „Wiedergabe Notebook“ und „Stream senden“ (#96).
    pub out_monitor: crate::show::OutLevel,
    pub out_stream: crate::show::OutLevel,
    pub duck_db: f64,
    /// Carts senken die Musik ab (#149).
    pub cart_duck: bool,
    /// Ein neu gestarteter Cart senkt laufende Carts ab.
    pub carts_duck_carts: bool,
    /// Ducking-Zeiten (Sekunden): Stille bis zur Rückkehr, Einblendung.
    pub duck_hold_seconds: f64,
    pub duck_release_seconds: f64,
    /// Sendebus-Processing an.
    pub bus_processing: bool,
    /// Mikro-Kette an.
    pub mic_processing: bool,
    /// Ziel-Lautheit (LUFS).
    pub target_lufs: f64,
    /// Lautheitsregelung des Sendebusses (dB).
    pub bus_agc_db: f32,
    /// Größte Absenkung Kompressor + Limiter seit dem letzten Bild (dB).
    pub bus_reduction_db: f32,
    /// Kurzzeit-Lautheit am Sendeausgang (LUFS).
    pub bus_lufs: f32,
    /// Mikro-Gate offen.
    pub mic_gate_open: bool,
    pub carts: Vec<Option<String>>,
    /// Taste je Cart (Name wie `egui::Key::name`), `None` = keine.
    pub cart_keys: Vec<Option<String>>,
    /// Datei je Cart.
    pub cart_paths: Vec<Option<std::path::PathBuf>>,
    /// Start und Ende je Cart.
    pub cart_cues: Vec<crate::Cues>,
    /// Laufende Carts des gezeigten Satzes, ein Bit je Platz.
    pub carts_playing: u32,
    /// Je Satz: Läuft dort ein Cart?
    pub cart_sets_playing: Vec<bool>,
    /// Alle laufenden Carts aus jedem Satz.
    pub carts_on_air: Vec<crate::control::CartOnAir>,
    /// Restzeit je Cart in Sekunden (0 = steht).
    pub cart_remaining: Vec<f64>,
    /// Sekunden bis zum Gesangseinsatz je laufendem Cart (#299), `None` = keiner erkannt,
    /// steht oder schon vorbei.
    pub cart_vocal_in: Vec<Option<f64>>,
    /// Gesamtdauer je Cart in Sekunden (#292), `None` = frei oder nicht geladen.
    pub cart_seconds: Vec<Option<f64>>,
    /// Cart belegt, aber noch nicht geladen (lädt im Hintergrund).
    pub cart_loading: Vec<bool>,
    /// Gedrückt, startet von selbst, sobald die Datei da ist.
    pub cart_armed: Vec<bool>,
    /// Namen der Cart-Wall-Sätze und der aktive (#292).
    pub cart_sets: Vec<String>,
    pub cart_set: usize,
    /// Die Decks A bis C.
    pub decks: Vec<DeckView>,
    /// Party mit zwei Decks (`None`: aus). Dann sind `current`, `running`, `paused` und
    /// `remaining_title` die der hörbaren Seite.
    pub party: Option<crate::control::PartyDuoView>,
    /// DJ-Ansicht der Party (DJ-Paket), `None` ohne Party.
    pub dj: Option<crate::control::DjView>,
    pub mic_open: bool,
    /// Telefon auf Sendung.
    pub phone_on: bool,
    /// Spitze des Telefon-Eingangs seit der letzten Ansicht (0..1).
    pub phone_peak: f32,
    /// Spitze des Pult-Eingangs seit der letzten Ansicht (0..1, #301).
    pub pult_peak: f32,
    /// Spitze des Ducking-Auslösers seit der letzten Ansicht (0..1, #596).
    pub trigger_peak: f32,
    /// Spitze des Mikro-Eingangs vor Kette und Regler seit der letzten Ansicht (#594).
    pub mic_raw_peak: f32,
    /// Absenkung der Musik gerade (linear, 1 = nicht geduckt, #594).
    pub duck_gain: f32,
    /// Warum gerade geduckt wird (Bits `mixer::DUCK_*`).
    pub duck_cause: u32,
    /// Spitzen seit der letzten Ansicht (linear) für die LED-Meter: Playlist, Carts, Decks,
    /// Mikro nach ihrem Fader und der Sendemix (Master), #216.
    pub meters: [f32; 5],
    /// Spitzen je Ausgang seit der letzten Ansicht (linear): Notebook, Stream; hinter Regler
    /// und Stumm.
    pub out_meters: [f32; 2],
    /// Spitze des Vorhör-Ausgangs (PFL) seit der letzten Ansicht (linear).
    pub pfl_peak: f32,
    /// Gespielte Titel ausblenden (#215).
    pub hide_played: bool,
    /// Erster offener Titel; die davor sind gespielt.
    pub first_open: usize,
    pub recording: Option<PathBuf>,
    /// Mitschnitt läuft (auch bevor die erste Datei offen ist).
    pub recording_on: bool,
    pub messages: Vec<String>,
    /// Wird gerade gemessen.
    pub measuring: usize,
    /// Zähler für Änderungen an Playlist/Carts/Einstellungen (zum Speichern).
    pub revision: u64,
    /// Zuletzt geladener Titel und Dauer des Dekodierens in Millisekunden.
    pub last_load: Option<(PathBuf, u64)>,
    /// Sekunden bis zum Ramp-Punkt (Intro-Ende) des laufenden Titels.
    pub ramp_remaining: Option<f64>,
    /// Kopfhörer-Ausgang für das Vorhören eingehängt.
    pub pfl_available: bool,
    /// Vorhören läuft.
    pub pfl_playing: bool,
    /// Was gerade vorgehört wird (nur solange es läuft), für „Vorhören stoppen“ (#205).
    pub pfl_source: Option<crate::control::PflSource>,
    /// Stelle des Vorhörens in Sekunden ab Dateianfang (#375: das vorgehörte Deck läuft sichtbar).
    pub pfl_position: f64,
    /// Cue-Bearbeitungen lassen sich zurücknehmen / wiederholen.
    pub cues_undo: bool,
    pub cues_redo: bool,
    /// Nächstes Zeit-Event: Name, Sekunden bis dahin, hart (Paket 29).
    pub next_event: Option<(String, f64, bool)>,
    /// Zuletzt gespieltes Zeit-Event und Abweichung in Sekunden (positiv: zu spät).
    pub last_event: Option<(String, f64)>,
    /// Verpasste Zeit-Events seit dem Start.
    pub events_missed: u32,
    /// Gast-Kanäle mit Pegel und Pufferzustand (Paket 37).
    pub guests: Vec<woa_guests::GuestView>,
    /// Einladungen und Warteraum der Browser-Gäste (Paket 38).
    pub web: woa_guests::WebView,
}

/// Griff auf den laufenden Sende-Thread.
pub struct Station {
    tx: Sender<Msg>,
    view: Arc<Mutex<View>>,
    show: Arc<Mutex<RadioShow>>,
    thread: Option<JoinHandle<()>>,
    rate: u32,
    measuring: Arc<AtomicUsize>,
    /// Warteschlange des einen Mess-Threads (siehe [`Self::measure`]).
    measure_tx: Mutex<Option<Sender<MeasureJob>>>,
}

impl Station {
    /// Startet den Thread mit `controller`.
    pub fn spawn(mut controller: Controller) -> Result<Self, String> {
        controller.set_background_loading(true);
        let (tx, rx) = channel();
        let view = Arc::new(Mutex::new(View::default()));
        let show = Arc::new(Mutex::new(controller.show().clone()));
        let rate = controller.rate();
        let measuring = Arc::new(AtomicUsize::new(0));
        let (v, s, m) = (Arc::clone(&view), Arc::clone(&show), Arc::clone(&measuring));
        let loader = cart_loader(tx.clone(), rate);
        // Eigener Thread für Carts, die jemand gerade gedrückt hat: Der andere sitzt nach einem
        // Satzwechsel vielleicht sekundenlang an einer langen Datei.
        let urgent = cart_loader(tx.clone(), rate);
        let thread = std::thread::Builder::new()
            .name("woa-radio-control".into())
            .spawn(move || run(controller, rx, v, s, m, loader, urgent))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            view,
            show,
            thread: Some(thread),
            rate,
            measuring,
            measure_tx: Mutex::new(None),
        })
    }

    /// Führt `f` im Control-Thread aus.
    pub fn with(&self, f: impl FnOnce(&mut Controller) + Send + 'static) {
        if self.tx.send(Msg::Job(Box::new(f), Instant::now())).is_err() {
            tracing::warn!(art = "radio.control_gone", "radio control thread gone");
        }
    }

    /// Legt eine Sprachdatei als Voice-Track bei `at` (sonst hinten) in die Playlist. Gelesen
    /// wird sie in einem eigenen Thread; verschiebt sich die Playlist solange, bleibt sie vor
    /// demselben Eintrag.
    pub fn add_voice(&self, path: PathBuf, at: Option<usize>) {
        let (tx, rate) = (self.tx.clone(), self.rate);
        self.with(move |c| {
            let before = at.and_then(|i| c.show().playlist.get(i)).map(|e| e.uid);
            let spawned = std::thread::Builder::new()
                .name("woa-radio-voice".into())
                .spawn(move || {
                    let m = crate::preload::guarded(|| measure_file(&path, rate));
                    let job: Job = Box::new(move |c: &mut Controller| {
                        let at = before
                            .and_then(|u| c.show().playlist.iter().position(|e| e.uid == u))
                            .or(at);
                        if let Err(e) = m.and_then(|m| c.add_voice_measured(&path, m, at)) {
                            c.report(crate::codes::MSG_VOICE_EDIT_FAILED, e);
                        }
                    });
                    let _ = tx.send(Msg::Job(job, Instant::now()));
                });
            if let Err(e) = spawned {
                c.report(crate::codes::MSG_VOICE_EDIT_FAILED, e.to_string());
            }
        });
    }

    /// Fügt Dateien hinzu und misst sie im Hintergrund (Ergebnis wird gecacht).
    #[tracing::instrument(level = "info", skip_all, name = "station_add_files")]
    pub fn add_files(&self, paths: Vec<PathBuf>) {
        let todo = paths.clone();
        self.with(move |c| {
            c.add(&paths, None);
        });
        self.measure(todo.into_iter().map(MeasureJob::New));
    }

    /// Misst im Hintergrund alle Titel, die noch keine (gültige) Messung haben.
    pub fn measure_missing(&self, show: &RadioShow) {
        // Ob eine Messung noch gilt, prüft der Mess-Thread: Hier ruft die Oberfläche auf, und bei
        // vielen Titeln auf einer trägen Platte stünde sonst das Fenster.
        self.measure(
            show.playlist
                .iter()
                .cloned()
                .map(|e| MeasureJob::IfMissing(Box::new(e))),
        );
    }

    /// Misst nacheinander in einem einzigen Hintergrund-Thread. Früher bekam jede Datei einen
    /// eigenen Thread; elf Titel auf einmal dekodierten dann elf Threads parallel und ließen
    /// auf einem schwachen Notebook der Oberfläche keine CPU mehr (Hänger beim Hinzufügen).
    fn measure(&self, jobs: impl Iterator<Item = MeasureJob>) {
        let Ok(mut guard) = self.measure_tx.lock() else {
            return;
        };
        for job in jobs {
            let new = matches!(job, MeasureJob::New(_));
            if new {
                self.measuring.fetch_add(1, Ordering::Relaxed);
            }
            let job = match guard.as_ref() {
                Some(q) => match q.send(job) {
                    Ok(()) => continue,
                    Err(e) => e.0,
                },
                None => job,
            };
            // Kein Mess-Thread (noch keiner oder beendet): einen starten.
            let (qtx, qrx) = channel::<MeasureJob>();
            let _ = qtx.send(job);
            let (tx, rate) = (self.tx.clone(), self.rate);
            let measuring = Arc::clone(&self.measuring);
            let spawned = std::thread::Builder::new()
                .name("woa-radio-measure".into())
                .spawn(move || {
                    let mut unreadable = HashMap::new();
                    for job in qrx {
                        let p = match job {
                            MeasureJob::New(p) => p,
                            MeasureJob::IfMissing(e) if needs_measuring(&e, &unreadable) => {
                                measuring.fetch_add(1, Ordering::Relaxed);
                                e.path
                            }
                            MeasureJob::IfMissing(_) => continue,
                        };
                        // Kurz Luft lassen: Beim Start misst WOA viele Titel nacheinander, und
                        // das Fenster soll dabei flüssig bleiben (Review 22.12.2026).
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        let r = woa_engine::pace::relaxed(|| {
                            crate::preload::guarded(|| measure_file(&p, rate))
                        });
                        if r.is_err() {
                            unreadable.insert(p.clone(), crate::audio::file_stamp(&p));
                        } else {
                            unreadable.remove(&p);
                        }
                        if tx.send(Msg::Measured(p, r)).is_err() {
                            return;
                        }
                    }
                });
            match spawned {
                Ok(_) => *guard = Some(qtx),
                Err(e) => {
                    if new {
                        self.measuring.fetch_sub(1, Ordering::Relaxed);
                    }
                    tracing::warn!(art = "radio.measure_thread_failed", error = %e, "measure thread failed");
                }
            }
        }
    }

    /// Letzter Schnappschuss.
    pub fn view(&self) -> View {
        self.view.lock().map(|v| v.clone()).unwrap_or_default()
    }

    /// Inhalt für `radio.json` nach allen schon geschickten Aufträgen (#380): wartet, bis der
    /// Control-Thread die Warteschlange bis hierher abgearbeitet hat (höchstens `timeout`),
    /// sonst der letzte Schnappschuss. Zum Sichern vor dem Schließen.
    pub fn show_synced(&self, timeout: std::time::Duration) -> RadioShow {
        let (tx, rx) = channel();
        self.with(move |c| {
            let _ = tx.send(c.show().clone());
        });
        rx.recv_timeout(timeout).unwrap_or_else(|_| self.show())
    }

    /// Aktueller Inhalt für `radio.json`.
    pub fn show(&self) -> RadioShow {
        self.show.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Zustand von Deck `k` aus Sendung und Mixer-Status.
fn deck_view(c: &Controller, k: usize) -> DeckView {
    let st = c.status();
    let rate = f64::from(c.rate());
    let entry = c.show().decks.get(k).and_then(Option::as_ref);
    let state = st.deck_state[k].load(Ordering::Acquire);
    if let Some(e) = entry.filter(|_| c.deck_loading(k)) {
        return DeckView {
            title: Some(e.label.clone()),
            path: Some(e.path.clone()),
            cues: e.cues,
            back_to_playlist: c.deck_return(k),
            loading: true,
            armed: c.deck_armed(k),
            ..DeckView::default()
        };
    }
    if entry.is_none() || state == crate::mixer::DECK_EMPTY {
        return DeckView {
            back_to_playlist: c.deck_return(k),
            ..DeckView::default()
        };
    }
    let (pos, end) = (
        st.deck_pos[k].load(Ordering::Acquire),
        st.deck_end[k].load(Ordering::Acquire),
    );
    let start = entry.map_or(0.0, |e| e.cues.start());
    DeckView {
        title: entry.map(|e| e.label.clone()),
        path: entry.map(|e| e.path.clone()),
        cues: entry.map(|e| e.cues).unwrap_or_default(),
        playing: state == crate::mixer::DECK_PLAYING,
        remaining: end.saturating_sub(pos) as f64 / rate,
        length: (end as f64 / rate - start).max(0.0),
        back_to_playlist: c.deck_return(k),
        vocal: entry.and_then(|e| crate::show::vocal_mark(&e.cues, e.vocal)),
        loading: false,
        armed: false,
    }
}

/// Liest ein Cart für [`Controller::cart_decoded`]. Eine kaputte Datei ergibt einen Fehler, keinen
/// Absturz.
pub fn decode_cart(path: &Path, rate: u32) -> Result<(Stereo, Option<f64>), String> {
    crate::preload::guarded(|| {
        let s = crate::audio::load_stereo(path, rate)?;
        let v = crate::control::cart_vocal_start(&s, rate);
        Ok((s, v))
    })
}

/// Startet den Thread, der Carts nacheinander dekodiert (#655): eine 30-Minuten-Datei hält so
/// nur ihn an, nicht das Pult. `None`, wenn kein Thread startet; dann lädt der Control-Thread.
fn cart_loader(tx: Sender<Msg>, rate: u32) -> Option<Sender<(usize, PathBuf)>> {
    let (qtx, qrx) = channel::<(usize, PathBuf)>();
    let spawned = std::thread::Builder::new()
        .name("woa-radio-carts".into())
        .spawn(move || {
            for (slot, p) in qrx {
                let sent = woa_engine::pace::relaxed(|| {
                    let r = decode_cart(&p, rate);
                    let sent = tx.send(Msg::CartDecoded(slot, p, r)).is_ok();
                    // Erst abliefern, dann ruhen.
                    woa_engine::pace::step();
                    sent
                });
                if !sent {
                    return;
                }
            }
        });
    match spawned {
        Ok(_) => Some(qtx),
        Err(e) => {
            tracing::warn!(art = "radio.cart_thread_failed", error = %e, "cart loader thread failed");
            None
        }
    }
}

/// Zeilen der Playlist für die Anzeige.
fn playlist_view_of(c: &Controller) -> Vec<ViewEntry> {
    let target = c.show().target_lufs;
    c.show()
        .playlist
        .iter()
        .map(|e| ViewEntry {
            title: e.title(),
            path: e.path.clone(),
            seconds: e.seconds,
            lufs: e.lufs,
            gain_db: e.gain_db(target),
            cues: e.cues,
            voice: e.voice.as_ref().map(|v| VoiceBrief {
                params: v.params,
                check: v.check,
            }),
            vocal: e
                .voice
                .is_none()
                .then(|| crate::show::vocal_mark(&e.cues, e.vocal))
                .flatten(),
        })
        .collect()
}

fn run(
    mut c: Controller,
    rx: Receiver<Msg>,
    view: Arc<Mutex<View>>,
    show_out: Arc<Mutex<RadioShow>>,
    measuring: Arc<AtomicUsize>,
    mut loader: Option<Sender<(usize, PathBuf)>>,
    urgent: Option<Sender<(usize, PathBuf)>>,
) {
    let mut revision = 0u64;
    let mut last_show = c.show().clone();
    let mut playlist_view = Arc::new(playlist_view_of(&c));
    let mut messages = MessageLog::default();
    loop {
        loop {
            match rx.try_recv() {
                Ok(Msg::Job(f, sent)) => {
                    c.note_queue_wait(sent.elapsed());
                    f(&mut c);
                }
                Ok(Msg::Measured(p, r)) => {
                    measuring.fetch_sub(1, Ordering::Relaxed);
                    match r {
                        Ok(m) => c.set_measured(&p, m),
                        Err(e) => {
                            c.note(crate::codes::MSG_MEASURE_FAILED);
                            messages.push(e);
                        }
                    }
                }
                Ok(Msg::CartDecoded(slot, p, r)) => c.cart_decoded(slot, &p, r),
                Ok(Msg::Quit) | Err(TryRecvError::Disconnected) => {
                    // Danach endet vielleicht das Programm: der Datei Zeit zum Schließen geben,
                    // aber nicht ewig, die Oberfläche wartet hierauf.
                    c.finish_recording(RECORDING_CLOSE);
                    return;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        // Nach dem Öffnen offene Carts und Decks nachladen (#642), eines je Runde, damit
        // Befehle und Ansicht dazwischen drankommen.
        match &loader {
            Some(q) => {
                c.load_next_deck();
                c.pfl_poll();
                while let Some((q, (slot, p))) = c
                    .take_urgent_cart_job()
                    .map(|j| (urgent.as_ref().unwrap_or(q), j))
                    .or_else(|| c.take_cart_job().map(|j| (q, j)))
                    .or_else(|| c.take_stock_job().map(|j| (q, j)))
                {
                    if q.send((slot, p)).is_err() {
                        // Lader-Thread beendet (z. B. Panik an einer kaputten Datei): ab jetzt
                        // lädt der Control-Thread selbst, offene Aufträge werden frei.
                        tracing::warn!(art = "radio.cart_thread_gone", "cart loader thread gone");
                        c.cart_loader_gone();
                        loader = None;
                        break;
                    }
                }
            }
            None => {
                c.load_next_audio();
            }
        }
        c.pump();
        if let Some(m) = c.take_message() {
            messages.push(m);
        }
        if *c.show() != last_show {
            last_show = c.show().clone();
            playlist_view = Arc::new(playlist_view_of(&c));
            revision += 1;
            if let Ok(mut s) = show_out.lock() {
                *s = last_show.clone();
            }
        }
        let st = c.status();
        let party = c.party_view();
        let dj = c.dj_view();
        let v = View {
            playlist: Arc::clone(&playlist_view),
            playlists: c.show().playlist_names(),
            active_playlist: c.show().active,
            current: if party.is_some() {
                party
                    .as_ref()
                    .filter(|p| p.sides[p.live].playing)
                    .and_then(|p| p.sides[p.live].index)
            } else {
                c.current_index()
            },
            cue: party
                .as_ref()
                .and_then(|p| p.sides[p.live].index)
                .unwrap_or_else(|| c.cue_index()),
            running: c.party_playing()
                // Startet gleich: Die große Taste nimmt das zurück.
                || c.party_armed()
                || (c.is_running() && st.current.load(Ordering::Acquire) != NONE),
            start_waiting: c.start_waiting(),
            holding: c.holding(),
            remaining_title: match &party {
                Some(p) => (p.sides[p.live].end - p.sides[p.live].position).max(0.0),
                None => c.remaining_title(),
            },
            repeat: c.repeat(),
            shuffle: c.shuffle(),
            paused: match &party {
                Some(p) => {
                    let s = &p.sides[p.live];
                    (!c.party_playing() && s.index.is_some() && s.position > 0.0)
                        .then(|| ((s.end - s.position).max(0.0), s.end))
                }
                None => c.paused_times(),
            },
            remaining_total: c.remaining_total(),
            crossfade_seconds: c.show().crossfade_seconds,
            stop_fade: c.show().stop_fade,
            stop_fade_seconds: c.show().stop_fade_seconds,
            fade_seconds: c.show().fade_seconds,
            auto_next: c.show().auto_next,
            out_monitor: c.show().out_monitor,
            out_stream: c.show().out_stream,
            duck_db: c.show().duck_db,
            cart_duck: c.show().cart_duck,
            carts_duck_carts: c.show().carts_duck_carts,
            duck_hold_seconds: c.show().duck_hold_seconds,
            duck_release_seconds: c.show().duck_release_seconds,
            bus_processing: c.show().bus_processing,
            mic_processing: c.show().mic_processing,
            target_lufs: c.show().target_lufs,
            bus_agc_db: st.bus_agc_db(),
            bus_reduction_db: st.take_bus_reduction(),
            bus_lufs: st.bus_lufs(),
            mic_gate_open: st.mic_gate_open.load(Ordering::Relaxed),
            carts: (0..CARTS)
                .map(|i| {
                    c.show()
                        .carts
                        .get(i)
                        .and_then(|x| x.as_ref().map(|e| e.label.clone()))
                })
                .collect(),
            cart_keys: (0..CARTS).map(|i| c.show().cart_key(i)).collect(),
            cart_paths: (0..CARTS)
                .map(|i| {
                    c.show()
                        .carts
                        .get(i)
                        .and_then(Option::as_ref)
                        .map(|e| e.path.clone())
                })
                .collect(),
            cart_cues: (0..CARTS)
                .map(|i| {
                    c.show()
                        .carts
                        .get(i)
                        .and_then(Option::as_ref)
                        .map(|e| e.cues)
                        .unwrap_or_default()
                })
                .collect(),
            carts_playing: c.carts_playing(c.show().cart_set),
            cart_sets_playing: (0..crate::cart_sets::CART_SETS)
                .map(|set| c.carts_playing(set) != 0)
                .collect(),
            carts_on_air: c.carts_on_air(),
            cart_remaining: (0..CARTS).map(|i| c.cart_remaining(i)).collect(),
            cart_seconds: (0..CARTS).map(|i| c.cart_seconds(i)).collect(),
            cart_loading: (0..CARTS).map(|i| c.cart_loading(i)).collect(),
            cart_armed: (0..CARTS).map(|i| c.cart_armed(i)).collect(),
            cart_vocal_in: (0..CARTS).map(|i| c.cart_vocal_in(i)).collect(),
            cart_sets: c.show().cart_set_names(),
            cart_set: c.show().cart_set,
            decks: (0..crate::DECKS).map(|k| deck_view(&c, k)).collect(),
            party,
            dj,
            mic_open: st.mic_open.load(Ordering::Acquire),
            phone_on: st.phone_on.load(Ordering::Acquire),
            phone_peak: st.take_phone_peak(),
            pult_peak: st.take_pult_peak(),
            trigger_peak: st.take_trigger_peak(),
            mic_raw_peak: st.take_mic_raw_peak(),
            duck_gain: st.duck_gain(),
            duck_cause: st.duck_cause(),
            meters: {
                let [m, c, d] = st.take_bus_peaks();
                [m, c, d, st.take_mic_peak(), st.take_peak()]
            },
            out_meters: st.take_output_peaks(),
            pfl_peak: c.take_pfl_peak(),
            hide_played: c.show().hide_played,
            first_open: c.first_open_index(),
            recording: c.recording_file().map(|p| p.to_path_buf()),
            recording_on: c.is_recording(),
            messages: messages.texts(),
            measuring: measuring.load(Ordering::Relaxed),
            revision,
            last_load: c
                .last_load()
                .map(|(p, d)| (p.clone(), d.as_millis() as u64)),
            ramp_remaining: c.ramp_remaining(),
            pfl_available: c.has_pfl(),
            pfl_playing: c.pfl_playing(),
            pfl_source: c.pfl_current(),
            pfl_position: c.pfl_position(),
            cues_undo: c.can_undo_cues(),
            cues_redo: c.can_redo_cues(),
            next_event: c.next_event(crate::control::wall_now()),
            last_event: c.last_event().cloned(),
            events_missed: c.events_missed(),
            guests: c.guests_view(),
            web: c.guests_web_view(),
        };
        if let Ok(mut out) = view.lock() {
            *out = v;
        }
        messages.expire(Instant::now());
        std::thread::sleep(TICK);
    }
}

#[cfg(test)]
mod measure_tests {
    use super::*;

    /// Eine kaputte Datei wird nicht bei jedem Umschalten der Playlist neu gelesen, eine
    /// ausgetauschte schon.
    #[test]
    fn an_unreadable_file_is_tried_again_only_after_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("kaputt.mp3");
        std::fs::write(&p, b"kein mp3").unwrap();
        let e = PlaylistEntry::new(p.clone());
        let mut bad = HashMap::new();
        assert!(needs_measuring(&e, &bad));
        bad.insert(p.clone(), crate::audio::file_stamp(&p));
        assert!(!needs_measuring(&e, &bad));
        std::fs::write(&p, b"eine andere Datei").unwrap();
        assert!(needs_measuring(&e, &bad));
    }
}

#[cfg(test)]
mod message_log_tests {
    use super::*;

    /// #644: viermal dieselbe Meldung (jede Verschiebung in der Playlist) ergibt eine Zeile.
    #[test]
    fn the_same_message_shows_once() {
        let mut m = MessageLog::default();
        let t0 = Instant::now();
        for i in 0..4 {
            m.push_at(
                "Voice-Track übersprungen".into(),
                t0 + Duration::from_secs(i),
            );
        }
        assert_eq!(m.texts(), vec!["Voice-Track übersprungen".to_string()]);
    }

    #[test]
    fn at_most_three_lines_and_the_newest_stay() {
        let mut m = MessageLog::default();
        let t0 = Instant::now();
        for i in 0..5 {
            m.push_at(format!("Meldung {i}"), t0);
        }
        assert_eq!(m.texts(), vec!["Meldung 2", "Meldung 3", "Meldung 4"]);
    }

    #[test]
    fn a_message_goes_away_after_its_time_and_a_repeat_keeps_it() {
        let mut m = MessageLog::default();
        let t0 = Instant::now();
        m.push_at("alt".into(), t0);
        m.push_at("neu".into(), t0 + Duration::from_secs(20));
        m.expire(t0 + Duration::from_secs(29));
        assert_eq!(m.texts().len(), 2, "vor Ablauf stehen beide");
        m.expire(t0 + Duration::from_secs(31));
        assert_eq!(m.texts(), vec!["neu".to_string()]);
        // Dieselbe Meldung noch einmal: die Frist beginnt neu.
        m.push_at("neu".into(), t0 + Duration::from_secs(45));
        m.expire(t0 + Duration::from_secs(60));
        assert_eq!(m.texts(), vec!["neu".to_string()]);
        m.expire(t0 + Duration::from_secs(76));
        assert!(m.texts().is_empty());
    }
}
