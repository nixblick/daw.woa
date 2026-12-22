//! Sendeprotokoll (#633): schreibt mit, was auf Sendung hörbar lief, und zeigt es als Fenster
//! mit CSV-Export. Die Rechnung steht in [`woa_radio::airlog`], die Ablage in
//! [`woa_library::airlog`]; hier sind der Anschluss an die Radio-Ansicht ([`Recorder`]) und
//! das Fenster ([`SendeprotokollWindow`]).
//!
//! Das Protokoll ist die Grundlage für eine Meldung an Verwertungsgesellschaften. Gemeldet
//! wird nichts, und das Fenster ersetzt keine Rechtsberatung.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui;
use woa_engine::localtime::{Zone, civil, days_from_civil};
use woa_library::airlog::{self, AirSession, Airplay, Figures, NewAirplay};
use woa_library::{DB_FILE, Library};
use woa_radio::airlog::{AirLog, EMERGENCY_FILE, Event, Tally, audible, read_emergency};
use woa_radio::station::View;

use crate::fragen::{fenster, kopf};
use crate::ordner::Modal;
use crate::theme;

/// So oft rechnet der Mitschreiber (die Oberfläche zeichnet öfter).
const TICK: f64 = 0.25;
/// So oft lädt das offene Fenster neu.
const RELOAD: Duration = Duration::from_secs(3);

/// Schreibt mit, was auf Sendung läuft. Gerechnet wird im Takt der Oberfläche, geschrieben
/// (Tags lesen, SQLite) in einem eigenen Thread, der erst beim ersten Titel startet.
pub struct Recorder {
    /// Sendeprotokoll führen (Einstellungen › Radio). Aus: keine Zeile, keine Datenbank.
    pub enabled: bool,
    db: PathBuf,
    log: AirLog,
    last: f64,
    tx: Option<Sender<Event>>,
    thread: Option<JoinHandle<()>>,
}

impl Recorder {
    /// `data_dir`: Datenordner mit der Bibliotheksdatenbank.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            enabled: true,
            db: data_dir.join(DB_FILE),
            log: AirLog::new(),
            last: f64::NEG_INFINITY,
            tx: None,
            thread: None,
        }
    }

    /// Ein Takt zur Zeit `now` (Unix-Sekunden). `on_air`: Die Sendung läuft und erreicht den
    /// Server. `listeners`: Hörerzahl, wenn bekannt.
    pub fn tick(&mut self, now: f64, on_air: bool, view: &View, listeners: Option<u32>) {
        if (now - self.last).abs() < TICK {
            return;
        }
        self.last = now;
        // Mitten im Titel ausgeschaltet: Er endet im Protokoll mit der Dauer bis hier.
        let on_air = on_air && self.enabled;
        let playing = if on_air { audible(view) } else { Vec::new() };
        let events = self.log.tick(now, on_air, &playing, listeners);
        self.send(events);
    }

    fn send(&mut self, events: Vec<Event>) {
        if events.is_empty() {
            return;
        }
        if self.tx.is_none() {
            let (tx, rx) = channel();
            let db = self.db.clone();
            match std::thread::Builder::new()
                .name("woa-sendeprotokoll".into())
                .spawn(move || write_loop(&db, &rx))
            {
                Ok(h) => {
                    self.tx = Some(tx);
                    self.thread = Some(h);
                }
                Err(e) => {
                    tracing::error!(error = %e, "air log writer not started");
                    return;
                }
            }
        }
        if let Some(tx) = &self.tx {
            for e in events {
                if tx.send(e).is_err() {
                    tracing::error!("air log writer gone");
                    break;
                }
            }
        }
    }

    /// Schließt laufende Titel ab und wartet, bis alles geschrieben ist.
    pub fn finish(&mut self, now: f64) {
        let events = self.log.tick(now, false, &[], None);
        self.send(events);
        self.tx = None;
        if let Some(h) = self.thread.take()
            && h.join().is_err()
        {
            tracing::error!("air log writer panicked");
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.finish(unix_now_f());
    }
}

/// Unix-Sekunden mit Bruchteil.
pub fn unix_now_f() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn write_loop(db: &Path, rx: &Receiver<Event>) {
    let mut lib: Option<Library> = None;
    let mut ids: HashMap<u64, i64> = HashMap::new();
    // Laufende Sendung: Schlüssel und Nummer in der Datenbank.
    let mut session: Option<(u64, i64)> = None;
    while let Ok(event) = rx.recv() {
        if lib.is_none() {
            if let Some(d) = db.parent()
                && let Err(e) = std::fs::create_dir_all(d)
            {
                tracing::error!(error = %e, "air log folder not created");
            }
            match Library::open(db) {
                Ok(l) => lib = Some(l),
                Err(e) => {
                    tracing::error!(error = %e, "air log: library not opened");
                    continue;
                }
            }
        }
        let Some(l) = lib.as_ref() else { continue };
        let update = |l: &Library, ids: &HashMap<u64, i64>, t: &Tally| {
            if let Some(id) = ids.get(&t.key)
                && let Err(e) =
                    l.airplay_progress(*id, t.seconds, t.listeners_avg, t.listeners_peak)
            {
                tracing::error!(error = %e, "air log line not updated");
            }
        };
        match event {
            Event::Started {
                started,
                playing,
                tally,
            } => {
                let row = NewAirplay {
                    started,
                    seconds: tally.seconds,
                    path: playing.path.to_string_lossy().into_owned(),
                    source: playing.source.label(),
                    credits: airlog::credits_for(&playing.path, &playing.title),
                    listeners_avg: tally.listeners_avg,
                    listeners_peak: tally.listeners_peak,
                    emergency: false,
                };
                match l.airplay_start(&row) {
                    Ok(id) => {
                        ids.insert(tally.key, id);
                    }
                    Err(e) => tracing::error!(error = %e, "air log line not written"),
                }
            }
            Event::Progress(t) => update(l, &ids, &t),
            Event::Finished(t) => {
                update(l, &ids, &t);
                ids.remove(&t.key);
            }
            Event::Session(s) => {
                let id = session.filter(|(k, _)| *k == s.key).map(|(_, id)| id);
                let row = AirSession {
                    started: s.started,
                    seconds: s.seconds,
                    music_seconds: s.music_seconds,
                    listener_seconds: s.listener_seconds,
                    listener_time: s.listener_time,
                    listeners_peak: s.listeners_peak,
                };
                match l.air_session_save(id, &row) {
                    Ok(id) => session = Some((s.key, id)),
                    Err(e) => tracing::error!(error = %e, "air session not written"),
                }
            }
        }
    }
}

/// Übernimmt, was der Stream-Prozess aus der Notfall-Playlist gesendet hat, ins Protokoll.
/// Gibt die Zahl der neuen Zeilen zurück.
pub fn import_emergency(data_dir: &Path) -> Result<usize, String> {
    let plays: Vec<_> = read_emergency(data_dir)
        .into_iter()
        .map(|p| (p.started, p.seconds, p.path))
        .collect();
    if plays.is_empty() {
        return Ok(0);
    }
    let lib = Library::open(&data_dir.join(DB_FILE)).map_err(|e| e.to_string())?;
    lib.airplay_import_emergency(&plays)
        .map_err(|e| e.to_string())
}

/// Löscht das Sendeprotokoll samt der noch nicht übernommenen Notfall-Zeilen (sonst kämen sie
/// beim nächsten Öffnen zurück). Gibt die Zahl der gelöschten Zeilen zurück.
pub fn clear(data_dir: &Path) -> Result<usize, String> {
    match std::fs::remove_file(data_dir.join(EMERGENCY_FILE)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let db = data_dir.join(DB_FILE);
    if !db.is_file() {
        return Ok(0);
    }
    Library::open(&db)
        .and_then(|l| l.airplays_clear())
        .map_err(|e| e.to_string())
}

/// Was das Fenster von der App wissen muss.
#[derive(Debug, Clone, Copy)]
pub struct Stand {
    /// Das Sendeprotokoll wird geführt.
    pub enabled: bool,
    /// Eine Sendung läuft: Leeren ist gesperrt, weil gerade Zeilen entstehen.
    pub on_air: bool,
    /// Hilfe zur Meldung (GEMA, GVL) eingeschaltet.
    pub meldehilfe: bool,
    /// Fotomodus: Beispielzeilen, keine Datenbank.
    pub photo: bool,
}

/// Zeitraum des Fensters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Period {
    /// Die letzten 24 Stunden (eine Sendung über Mitternacht bleibt beisammen).
    #[default]
    Day,
    Month,
    Quarter,
    LastQuarter,
    All,
}

impl Period {
    pub const ALL: [Period; 5] = [
        Period::Day,
        Period::Month,
        Period::Quarter,
        Period::LastQuarter,
        Period::All,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Period::Day => "Letzte 24 Stunden",
            Period::Month => "Dieser Monat",
            Period::Quarter => "Dieses Quartal",
            Period::LastQuarter => "Letztes Quartal",
            Period::All => "Alles",
        }
    }

    /// Kurzname für den Dateinamen.
    fn slug(self, now: i64, zone: Zone) -> String {
        let (y, m, d) = civil(zone.local(now).day);
        let q = (i64::from(m) - 1) / 3 + 1;
        match self {
            Period::Day => format!("{y}-{m:02}-{d:02}"),
            Period::Month => format!("{y}-{m:02}"),
            Period::Quarter => format!("{y}-Q{q}"),
            Period::LastQuarter if q == 1 => format!("{}-Q4", y - 1),
            Period::LastQuarter => format!("{y}-Q{}", q - 1),
            Period::All => "gesamt".into(),
        }
    }

    /// Unix-Grenzen `[from, to)` zur Zeit `now` in `zone`.
    pub fn range(self, now: i64, zone: Zone) -> (i64, i64) {
        let (y, m, _) = civil(zone.local(now).day);
        let m = i64::from(m);
        // Beginn des Monats `m` (1..=12, darf über- und unterlaufen) im Jahr `y`.
        let month_start = |y: i64, m: i64| {
            let (y, m) = (y + (m - 1).div_euclid(12), (m - 1).rem_euclid(12) + 1);
            let day = days_from_civil(y, m, 1);
            zone.to_unix(day, 0).unwrap_or(day * 86_400)
        };
        let q = (m - 1) / 3 * 3 + 1;
        match self {
            Period::Day => (now - 86_400, i64::MAX),
            Period::Month => (month_start(y, m), month_start(y, m + 1)),
            Period::Quarter => (month_start(y, q), month_start(y, q + 3)),
            Period::LastQuarter => (month_start(y, q - 3), month_start(y, q)),
            Period::All => (0, i64::MAX),
        }
    }
}

/// Fenster „Sendeprotokoll“.
#[derive(Default)]
pub struct SendeprotokollWindow {
    pub open: bool,
    maximized: bool,
    was_open: bool,
    period: Period,
    rows: Vec<Airplay>,
    figures: Figures,
    loaded: Option<(Period, Instant)>,
    error: Option<String>,
    /// Meldung nach dem Speichern.
    note: Option<String>,
    /// Die Frage „Sendeprotokoll leeren?“ steht offen.
    ask_clear: bool,
    /// „Einstellungen öffnen“ gedrückt; die App holt es mit [`Self::take_settings_request`].
    want_settings: bool,
}

impl SendeprotokollWindow {
    fn reload(&mut self, data_dir: &Path, now: i64) {
        self.loaded = Some((self.period, Instant::now()));
        let db = data_dir.join(DB_FILE);
        if !db.is_file() {
            self.rows.clear();
            self.figures = Figures::default();
            self.error = None;
            return;
        }
        let (from, to) = self.period.range(now, Zone::CENTRAL_EUROPE);
        // Nach einem Update hat die Datenbank noch das alte Schema; nur lesend geöffnet würde sie
        // abgelehnt. `open` bringt sie auf den Stand.
        let lib = Library::open_read_only(&db).or_else(|_| Library::open(&db));
        let read = lib.and_then(|l| {
            let rows = l.airplays_between(from, to)?;
            let figures = l.air_figures(from, to, &rows)?;
            Ok((rows, figures))
        });
        match read {
            Ok((rows, figures)) => {
                self.rows = rows;
                self.figures = figures;
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn save(&mut self, now: i64, meldehilfe: bool) {
        let zone = Zone::CENTRAL_EUROPE;
        let name = format!("Sendeprotokoll {}.csv", self.period.slug(now, zone));
        let Some(path) = crate::ordner::dialog(crate::ordner::Art::Sendungen)
            .set_title("Sendeprotokoll speichern")
            .set_file_name(name)
            .add_filter("CSV", &["csv"])
            .save_file_modal()
        else {
            return;
        };
        let figures = meldehilfe.then_some(&self.figures);
        self.note = Some(match save_csv(&path, &self.rows, zone, figures) {
            Ok(()) => format!("Gespeichert: {}", path.display()),
            Err(e) => format!("Nicht gespeichert: {e}"),
        });
    }

    /// Fotomodus und Tests: Beispielzeilen statt Datenbank.
    pub fn demo(&mut self) {
        self.open = true;
        self.was_open = true;
        self.period = Period::Day;
        self.rows = demo_rows();
        self.figures = Figures {
            seconds: 1080.0,
            music_seconds: 756.0,
            listeners_avg: Some(12.8),
            stock: 412,
            incomplete: false,
        };
        self.loaded = None;
    }

    /// Der Nutzer will zur Einstellung „Sendeprotokoll führen“.
    pub fn take_settings_request(&mut self) -> bool {
        std::mem::take(&mut self.want_settings)
    }

    /// Frage vor dem Leeren.
    fn clear_question(&mut self, ctx: &egui::Context, data_dir: &Path, on_air: bool) {
        if !self.ask_clear {
            return;
        }
        let mut choice = None;
        let shown = egui::Window::new("Sendeprotokoll leeren?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    "Alle Einträge aus allen Zeiträumen werden gelöscht. Das lässt sich nicht \
                     rückgängig machen. Gespeicherte CSV-Dateien bleiben.",
                );
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!on_air, egui::Button::new("Alles löschen"))
                        .clicked()
                    {
                        choice = Some(true);
                    }
                    if ui.button("Abbrechen").clicked() {
                        choice = Some(false);
                    }
                });
            });
        if let Some(r) = &shown
            && crate::esc::frage(ctx, r.response.layer_id, "sendeprotokoll-leeren")
        {
            choice = Some(false);
        }
        if choice == Some(true) {
            self.note = Some(match clear(data_dir) {
                Ok(n) => {
                    tracing::info!(lines = n, "air log cleared");
                    "Sendeprotokoll geleert.".into()
                }
                Err(e) => {
                    tracing::error!(error = %e, "air log not cleared");
                    format!("Nicht geleert: {e}")
                }
            });
            self.loaded = None;
        }
        if choice.is_some() {
            self.ask_clear = false;
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, data_dir: &Path, stand: Stand) {
        let photo = stand.photo;
        if !self.open {
            self.was_open = false;
            self.ask_clear = false;
            return;
        }
        let now = unix_now_f() as i64;
        if !photo {
            if !self.was_open {
                // Notfall-Zeilen des Stream-Prozesses übernehmen; Tags lesen nicht im UI-Thread.
                let dir = data_dir.to_path_buf();
                let spawned = std::thread::Builder::new()
                    .name("woa-sendeprotokoll-notfall".into())
                    .spawn(move || match import_emergency(&dir) {
                        Ok(0) => {}
                        Ok(n) => tracing::info!(lines = n, "air log: emergency plays imported"),
                        Err(e) => tracing::error!(error = %e, "air log: emergency import failed"),
                    });
                if let Err(e) = spawned {
                    tracing::error!(error = %e, "air log: import thread not started");
                }
            }
            let stale = self
                .loaded
                .is_none_or(|(p, at)| p != self.period || at.elapsed() >= RELOAD);
            if stale {
                self.reload(data_dir, now);
            }
            ctx.request_repaint_after(RELOAD);
        }
        self.was_open = true;
        let mut open = self.open;
        let mut max = self.maximized;
        let mut save = false;
        fenster(ctx, "woa-sendeprotokoll", max).show(ctx, |ui| {
            kopf(
                ui,
                theme::ic::LIST_CHECKS,
                "Sendeprotokoll",
                "Was auf Sendung lief, mit Dauer und Hörern. Bleibt auf diesem Rechner.",
                &mut open,
                &mut max,
            );
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("sendeprotokoll-zeitraum")
                    .selected_text(self.period.label())
                    .show_ui(ui, |ui| {
                        for p in Period::ALL {
                            ui.selectable_value(&mut self.period, p, p.label());
                        }
                    });
                if ui
                    .add_enabled(
                        !self.rows.is_empty(),
                        egui::Button::new(format!("{} Als CSV speichern …", theme::ic::EXPORT)),
                    )
                    .on_hover_text(
                        "Tabelle mit Summen für die Tabellenkalkulation (Semikolon-getrennt)",
                    )
                    .clicked()
                {
                    save = true;
                }
                if ui
                    .add_enabled(
                        !stand.on_air && !photo,
                        egui::Button::new(format!("{} Leeren …", theme::ic::TRASH)),
                    )
                    .on_hover_text("Löscht alle Einträge, nach Rückfrage")
                    .on_disabled_hover_text("Erst die Sendung beenden")
                    .clicked()
                {
                    self.ask_clear = true;
                }
            });
            if !stand.enabled {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Das Sendeprotokoll ist ausgeschaltet, es kommt nichts Neues dazu.");
                    if ui.button("Einstellungen öffnen").clicked() {
                        self.want_settings = true;
                    }
                });
            }
            if let Some(n) = &self.note {
                ui.label(egui::RichText::new(n).small().color(theme::text_dim()));
            }
            if let Some(e) = &self.error {
                ui.label(egui::RichText::new(e).color(theme::danger_text()));
            }
            ui.add_space(theme::SPACE_3);
            if stand.meldehilfe {
                meldehilfe(ui, &self.figures);
                ui.add_space(theme::SPACE_3);
            }
            inhalt(ui, &self.rows, stand.meldehilfe);
        });
        self.open = open;
        self.maximized = max;
        self.clear_question(ctx, data_dir, stand.on_air);
        if save {
            self.save(now, stand.meldehilfe);
        }
    }
}

/// Schreibt die CSV-Datei.
pub fn save_csv(
    path: &Path,
    rows: &[Airplay],
    zone: Zone,
    figures: Option<&Figures>,
) -> Result<(), String> {
    std::fs::write(path, airlog::export_csv(rows, zone, figures)).map_err(|e| e.to_string())
}

/// Hinweis auf Zeilen, denen für eine Meldung etwas fehlt.
pub fn missing_note(rows: &[Airplay]) -> Option<String> {
    let count = |f: fn(&Airplay) -> bool| rows.iter().filter(|r| f(r)).count();
    let artist = count(|r| r.play.credits.artist.is_empty());
    let composer = count(|r| r.play.credits.composer.is_empty());
    let label = count(|r| r.play.credits.label.is_empty());
    if artist + composer + label == 0 {
        return None;
    }
    Some(format!(
        "In den Dateien fehlt: Interpret bei {artist}, Komponist bei {composer}, Label bei \
         {label} von {} Zeilen. Das Protokoll zeigt nur, was in den Titelinfos steht.",
        rows.len()
    ))
}

fn kachel(ui: &mut egui::Ui, titel: &str, wert: &str) {
    theme::card_frame().show(ui, |ui| {
        ui.set_min_width(130.0);
        ui.vertical(|ui| {
            ui.label(theme::panel_label(titel.to_uppercase()));
            ui.label(
                egui::RichText::new(wert)
                    .font(egui::FontId::monospace(26.0))
                    .color(theme::text()),
            );
        });
    });
}

/// Schritte der Anleitung. Ohne Preise: Die ändern sich, und WOA erführe es nicht.
const ANLEITUNG: [&str; 6] = [
    "Wer öffentlich fremde Musik streamt, braucht in Deutschland in der Regel zwei Verträge: \
     GEMA (Komponisten und Texter) und GVL (Interpreten und Labels). Beide vor der ersten Sendung.",
    "GEMA: online im Portal anmelden, Tarif Radio/Webradio. Gefragt sind Musikanteil und \
     unterschiedliche Hörer pro Tag. Die Hörer pro Tag zählt WOA nicht, der Schnitt oben ist \
     etwas anderes; bitte schätzen und im Zweifel nachfragen.",
    "GVL: Anmeldebogen Webradio. Gefragt sind Sendedauer, Hörer im Schnitt je Stunde und die Zahl \
     der gespeicherten Titel. Die Bibliothek ist dafür nur ein Anhalt: Es zählt, was für die \
     Sendung kopiert wurde.",
    "Die GVL macht Auflagen zum Programm, zum Beispiel wie viele Titel eines Albums oder \
     Interpreten in drei Stunden laufen dürfen. Vor der Sendung nachlesen; WOA prüft das nicht.",
    "Ob eine Titelliste verlangt wird, steht im Vertrag. „Als CSV speichern“ liefert sie. Fehlende \
     Komponisten, Labels und ISRC in der Datei nachtragen.",
    "Musik vom Pult, von Gästen oder Anrufern sieht WOA nicht. Sie fehlt in Liste und Musikanteil.",
];

/// Zahlen und Anleitung, nur mit eingeschalteter Meldehilfe.
fn meldehilfe(ui: &mut egui::Ui, f: &Figures) {
    theme::card_frame().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(theme::panel_label("ZAHLEN FÜR DIE ANMELDUNG"));
        egui::Grid::new("sendeprotokoll-zahlen")
            .spacing([theme::SPACE_5, 4.0])
            .show(ui, |ui| {
                for (name, value) in f.lines() {
                    ui.label(egui::RichText::new(name).color(theme::text_dim()));
                    ui.label(egui::RichText::new(value).font(egui::FontId::monospace(14.0)));
                    ui.end_row();
                }
            });
        if f.incomplete {
            ui.label(
                egui::RichText::new(
                    "Im Zeitraum liegen Sendungen von vor Version 0.42.58. Damals hat WOA die \
                     Sendedauer noch nicht mitgeschrieben.",
                )
                .small()
                .color(theme::text_dim()),
            );
        }
        egui::CollapsingHeader::new("Anleitung: GEMA und GVL").show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("sendeprotokoll-anleitung")
                .max_height(220.0)
                .show(ui, |ui| {
                    for (i, schritt) in ANLEITUNG.iter().enumerate() {
                        ui.label(format!("{}. {schritt}", i + 1));
                    }
                    ui.horizontal(|ui| {
                        ui.hyperlink_to(
                            "GEMA: Webradio",
                            "https://www.gema.de/de/musiknutzer/tarifuebersicht/webradio",
                        );
                        ui.hyperlink_to("GVL", "https://gvl.de");
                    });
                });
            ui.label(
                egui::RichText::new(
                    "Stand 12/2026, vor der Anmeldung prüfen. Keine Rechtsberatung. WOA meldet \
                     nichts selbst.",
                )
                .small()
                .color(theme::text_dim()),
            );
        });
    });
}

fn inhalt(ui: &mut egui::Ui, rows: &[Airplay], meldehilfe: bool) {
    let zone = Zone::CENTRAL_EUROPE;
    let s = airlog::summary(rows);
    ui.horizontal(|ui| {
        kachel(ui, "Gespielt", &s.plays.to_string());
        kachel(ui, "Verschiedene", &s.distinct.to_string());
        kachel(ui, "Spielzeit", &airlog::length_text(s.seconds));
        kachel(
            ui,
            "Hörer Schnitt",
            &s.listeners_avg.map_or("–".into(), airlog::number_text),
        );
    });
    ui.add_space(theme::SPACE_3);
    if rows.is_empty() {
        ui.label(
            egui::RichText::new(
                "Keine Einträge in diesem Zeitraum. Mitgeschrieben wird, solange eine Sendung \
                 läuft und das Sendeprotokoll eingeschaltet ist.",
            )
            .color(theme::text_dim()),
        );
        return;
    }
    if let Some(n) = missing_note(rows).filter(|_| meldehilfe) {
        ui.label(egui::RichText::new(n).small().color(theme::text_dim()));
        ui.add_space(theme::SPACE_3);
    }
    theme::card_frame().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("sendeprotokoll-zeilen")
                    .striped(true)
                    .spacing([theme::SPACE_5, 4.0])
                    .show(ui, |ui| {
                        for h in [
                            "Beginn",
                            "Dauer",
                            "Titel",
                            "Interpret",
                            "Komponist",
                            "Label",
                            "ISRC",
                            "Quelle",
                            "Hörer",
                        ] {
                            ui.label(egui::RichText::new(h).small().color(theme::text_dim()));
                        }
                        ui.end_row();
                        let mono =
                            |s: String| egui::RichText::new(s).font(egui::FontId::monospace(12.0));
                        let text = |ui: &mut egui::Ui, s: &str| {
                            ui.label(theme::display_text(s).into_owned());
                        };
                        // Neueste oben.
                        for p in rows.iter().rev().map(|r| &r.play) {
                            ui.label(mono(format!(
                                "{} {}",
                                airlog::date_text(p.started, zone),
                                airlog::time_text(p.started, zone)
                            )));
                            ui.label(mono(airlog::length_text(p.seconds)));
                            text(ui, &p.credits.title);
                            text(ui, &p.credits.artist);
                            text(ui, &p.credits.composer);
                            text(ui, &p.credits.label);
                            ui.label(mono(p.credits.isrc.clone()));
                            text(ui, &p.source);
                            ui.label(mono(
                                p.listeners_avg.map_or("–".into(), airlog::number_text),
                            ));
                            ui.end_row();
                        }
                    });
            });
    });
}

fn demo_rows() -> Vec<Airplay> {
    use woa_library::tags::Credits;
    let start = 1_798_754_400;
    let row =
        |i: i64, secs: f64, artist: &str, title: &str, composer: &str, source: &str| Airplay {
            id: i,
            play: NewAirplay {
                started: start + i * 215,
                seconds: secs,
                path: format!("/musik/{artist} - {title}.mp3"),
                source: source.into(),
                credits: Credits {
                    title: title.into(),
                    artist: artist.into(),
                    composer: composer.into(),
                    label: if composer.is_empty() {
                        String::new()
                    } else {
                        "Eigenlabel".into()
                    },
                    isrc: if composer.is_empty() {
                        String::new()
                    } else {
                        format!("DEA12260{i:04}")
                    },
                    ..Credits::default()
                },
                listeners_avg: Some(11.0 + i as f64 * 1.5),
                listeners_peak: Some(14 + i as u32),
                emergency: source == airlog::EMERGENCY_SOURCE,
            },
        };
    vec![
        row(0, 212.0, "Die Band", "Zeit", "Erika Muster", "Playlist"),
        row(
            1,
            198.4,
            "Nordlicht",
            "Hafen bei Nacht",
            "Jan Beispiel",
            "Party A",
        ),
        row(2, 8.0, "", "Stundenjingle", "", "Cart 1"),
        row(3, 240.9, "Vier Viertel", "Letzter Tanz", "", "Party B"),
        row(4, 95.0, "", "Ruhige Stunde", "", airlog::EMERGENCY_SOURCE),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use woa_radio::station::ViewEntry;

    const Z: Zone = Zone::CENTRAL_EUROPE;
    /// 31.12.2026 23:58:30 MEZ.
    const NYE: i64 = 1_798_757_910;

    fn view(name: &str) -> View {
        View {
            playlist: vec![ViewEntry {
                title: name.into(),
                path: PathBuf::from(format!("/gibt/es/nicht/{name}.mp3")),
                seconds: None,
                lufs: None,
                gain_db: 0.0,
                cues: woa_radio::Cues::default(),
                voice: None,
                vocal: None,
            }]
            .into(),
            current: Some(0),
            running: true,
            remaining_title: 200.0,
            ..View::default()
        }
    }

    #[test]
    fn recorder_writes_what_ran_on_air() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = Recorder::new(dir.path());
        let t0 = NYE as f64;
        let song = view("Die Band - Zeit");
        // Nicht auf Sendung: nichts.
        for s in 0..5 {
            rec.tick(t0 + f64::from(s), false, &song, None);
        }
        for s in 5..=65 {
            rec.tick(t0 + f64::from(s), true, &song, Some(12));
        }
        let other = view("Nordlicht - Hafen");
        for s in 66..=80 {
            rec.tick(t0 + f64::from(s), true, &other, Some(20));
        }
        rec.finish(t0 + 81.0);
        let lib = Library::open(&dir.path().join(DB_FILE)).unwrap();
        let rows = lib.airplays_between(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 2);
        let (a, b) = (&rows[0].play, &rows[1].play);
        assert_eq!(a.started, NYE + 5);
        assert_eq!(a.seconds, 60.0);
        assert_eq!(
            (a.credits.artist.as_str(), a.credits.title.as_str()),
            ("Die Band", "Zeit")
        );
        assert_eq!(a.source, "Playlist");
        assert_eq!(a.listeners_avg, Some(12.0));
        assert_eq!(b.seconds, 14.0);
        assert_eq!(b.listeners_peak, Some(20));
        // Die Sendezeit läuft über beide Titel durch, eine Zeile.
        let f = lib.air_figures(0, i64::MAX, &rows).unwrap();
        assert_eq!((f.seconds, f.music_seconds), (75.0, 75.0));
        assert!(!f.incomplete);
    }

    #[test]
    fn recorder_without_plays_creates_no_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = Recorder::new(dir.path());
        rec.tick(NYE as f64, true, &View::default(), None);
        rec.finish(NYE as f64 + 1.0);
        assert!(!dir.path().join(DB_FILE).exists());
    }

    #[test]
    fn window_reads_a_database_from_before_the_update() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILE);
        let mut rec = Recorder::new(dir.path());
        let song = view("Die Band - Zeit");
        for s in 0..20 {
            rec.tick(NYE as f64 + f64::from(s), true, &song, None);
        }
        rec.finish(NYE as f64 + 20.0);
        // Zurück auf Schema 8, wie es 0.42.57 hinterlässt.
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch("DROP TABLE air_sessions; PRAGMA user_version = 8;")
            .unwrap();
        drop(c);
        assert!(Library::open_read_only(&db).is_err());
        let mut w = SendeprotokollWindow::default();
        w.reload(dir.path(), NYE + 60);
        assert_eq!(w.error, None);
        assert_eq!(w.rows.len(), 1);
        assert!(w.figures.incomplete);
    }

    #[test]
    fn switched_off_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = Recorder::new(dir.path());
        rec.enabled = false;
        let song = view("Die Band - Zeit");
        for s in 0..30 {
            rec.tick(NYE as f64 + f64::from(s), true, &song, Some(3));
        }
        assert!(rec.thread.is_none(), "kein Schreiber");
        rec.finish(NYE as f64 + 30.0);
        assert!(!dir.path().join(DB_FILE).exists());
    }

    #[test]
    fn switching_off_mid_title_closes_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = Recorder::new(dir.path());
        let song = view("Die Band - Zeit");
        for s in 0..60 {
            rec.enabled = s <= 25;
            rec.tick(NYE as f64 + f64::from(s), true, &song, None);
        }
        rec.finish(NYE as f64 + 60.0);
        let lib = Library::open(&dir.path().join(DB_FILE)).unwrap();
        let rows = lib.airplays_between(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].play.seconds, 25.0);
    }

    #[test]
    fn clear_empties_the_log_for_good_and_keeps_the_rotation() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(clear(dir.path()), Ok(0), "nichts da");
        assert!(!dir.path().join(DB_FILE).exists());
        let mut log = woa_radio::airlog::EmergencyLog::new(dir.path());
        let file = PathBuf::from("/n/Ruhige Stunde.mp3");
        for s in 0..40 {
            log.step(NYE + s, Some((1, &file)), 1.0);
        }
        log.close();
        assert_eq!(import_emergency(dir.path()), Ok(1));
        let lib = Library::open(&dir.path().join(DB_FILE)).unwrap();
        lib.record_play(1, "die band", "pop", NYE).unwrap();
        assert_eq!(clear(dir.path()), Ok(1));
        assert_eq!(import_emergency(dir.path()), Ok(0), "kommt nicht zurück");
        assert!(lib.airplays_between(0, i64::MAX).unwrap().is_empty());
        assert_eq!(lib.plays_since(0).unwrap().len(), 1);
    }

    #[test]
    fn emergency_lines_are_imported_once() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(import_emergency(dir.path()), Ok(0));
        let mut log = woa_radio::airlog::EmergencyLog::new(dir.path());
        let file = PathBuf::from("/n/Ruhige Stunde.mp3");
        for s in 0..40 {
            log.step(NYE + s, Some((1, &file)), 1.0);
        }
        log.close();
        assert_eq!(import_emergency(dir.path()), Ok(1));
        assert_eq!(import_emergency(dir.path()), Ok(0));
        let lib = Library::open(&dir.path().join(DB_FILE)).unwrap();
        let rows = lib.airplays_between(0, i64::MAX).unwrap();
        assert_eq!(rows[0].play.seconds, 40.0);
        assert!(rows[0].play.emergency);
    }

    #[test]
    fn periods_follow_the_local_calendar() {
        let at = |y, m, d, h: i64| Z.to_unix(days_from_civil(y, m, d), h * 3600).unwrap();
        assert_eq!(
            Period::Month.range(NYE, Z),
            (at(2026, 12, 1, 0), at(2027, 1, 1, 0))
        );
        assert_eq!(
            Period::Quarter.range(NYE, Z),
            (at(2026, 10, 1, 0), at(2027, 1, 1, 0))
        );
        assert_eq!(
            Period::LastQuarter.range(NYE, Z),
            (at(2026, 7, 1, 0), at(2026, 10, 1, 0))
        );
        // Im Januar liegt das letzte Quartal im Vorjahr.
        let jan = NYE + 3600;
        assert_eq!(
            Period::LastQuarter.range(jan, Z),
            (at(2026, 10, 1, 0), at(2027, 1, 1, 0))
        );
        assert_eq!(Period::LastQuarter.slug(jan, Z), "2026-Q4");
        assert_eq!(Period::Quarter.slug(NYE, Z), "2026-Q4");
        assert_eq!(Period::Day.slug(NYE, Z), "2026-12-31");
        // Eine Sendung über Mitternacht bleibt in „Letzte 24 Stunden“ beisammen.
        let (from, to) = Period::Day.range(jan, Z);
        assert!(from < NYE && NYE < to);
    }

    #[test]
    fn missing_note_counts_gaps() {
        let rows = demo_rows();
        let n = missing_note(&rows).unwrap();
        assert!(n.contains("Interpret bei 2"), "{n}");
        assert!(n.contains("Komponist bei 3"), "{n}");
        assert!(missing_note(&rows[..2]).is_none());
    }

    #[test]
    fn csv_is_saved_and_window_draws() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p.csv");
        save_csv(&p, &demo_rows(), Z, None).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("\u{feff}Datum;Uhrzeit;"));
        assert!(text.contains("Die Band"));
        assert!(text.contains("Gespielte Titel;5"));
        assert!(
            !text.contains("Anmeldung"),
            "ohne Meldehilfe keine Zahlen dafür"
        );
    }

    #[test]
    fn window_names_the_societies_only_with_the_reporting_help() {
        use egui_kittest::kittest::Queryable;
        for meldehilfe in [false, true] {
            let mut w = SendeprotokollWindow::default();
            w.demo();
            let mut h = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1366.0, 768.0))
                .build_ui_state(
                    |ui, w: &mut SendeprotokollWindow| {
                        let ctx = ui.ctx().clone();
                        if theme::install_fonts(&ctx) {
                            theme::apply(&ctx, theme::Theme::Dunkel, theme::Mode::Radio);
                            return;
                        }
                        let stand = Stand {
                            enabled: true,
                            on_air: false,
                            meldehilfe,
                            photo: true,
                        };
                        w.show(ui.ctx(), Path::new("/gibt/es/nicht"), stand);
                    },
                    w,
                );
            h.run_steps(4);
            for word in ["GEMA", "GVL", "Anmeldung", "ANMELDUNG", "Komponist bei"] {
                let found = h.query_all_by_label_contains(word).next().is_some();
                if !meldehilfe {
                    assert!(!found, "{word} ohne Meldehilfe");
                }
            }
            let found = h.query_all_by_label_contains("GEMA").next().is_some();
            assert_eq!(found, meldehilfe);
        }
    }
}
