//! Fenster „Notfall-Playlist“ (#684): Titel und Ordner hineinziehen oder auswählen, einzeln
//! entfernen. Jede Änderung gilt sofort und ist gespeichert; woa-streamd liest die Liste beim
//! Start der Sendung.
//!
//! Dateien ansehen (Ordner lesen, Längen, fehlt sie?) macht ein eigener Thread: Ein langsames
//! Laufwerk hält so nie die Oberfläche an.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use eframe::egui;
use woa_stream::StreamConfig;

use crate::ordner::Modal;
use crate::theme;

/// Was über einen Eintrag bekannt ist.
#[derive(Debug, Clone, Default, PartialEq)]
struct RowInfo {
    /// Zahl der Titel, wenn der Eintrag ein Ordner ist.
    folder: Option<usize>,
    seconds: f64,
    /// Warum dieser Eintrag (ganz oder zum Teil) nicht spielt.
    problem: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Scan {
    rows: Vec<RowInfo>,
    /// Spielbare Titel insgesamt.
    titles: usize,
    seconds: f64,
}

/// Länge einer Datei aus ihrem Kopf; `Err` = nicht lesbar.
fn length(p: &Path) -> Result<f64, String> {
    woa_library::tags::read_header(p).map(|h| h.duration)
}

fn scan(entries: &[PathBuf]) -> Scan {
    let mut out = Scan::default();
    for e in entries {
        let mut row = RowInfo::default();
        if !e.exists() {
            row.problem = Some("fehlt".into());
        } else {
            let files = woa_stream::daemon::expand(std::slice::from_ref(e));
            let mut broken = 0;
            for f in &files {
                match length(f) {
                    Ok(s) => row.seconds += s,
                    Err(err) => {
                        tracing::warn!(error = %err, "emergency playlist: file not readable");
                        broken += 1;
                    }
                }
            }
            let good = files.len() - broken;
            if e.is_dir() {
                row.folder = Some(good);
                if files.is_empty() {
                    row.problem = Some("keine Titel darin".into());
                } else if broken > 0 {
                    row.problem = Some(format!("{broken} nicht lesbar"));
                }
            } else if good == 0 {
                row.problem = Some("nicht lesbar".into());
            }
            out.titles += good;
        }
        out.seconds += row.seconds;
        out.rows.push(row);
    }
    out
}

/// Hängt an, was WOA abspielen kann und noch nicht in der Liste steht. Liefert, wie viele
/// Einträge dazukamen und wie viele Dateien WOA nicht lesen kann.
fn add_entries(cfg: &mut StreamConfig, paths: Vec<PathBuf>) -> (usize, usize) {
    let (mut added, mut unreadable) = (0, 0);
    for p in paths {
        if !p.is_dir() && !woa_engine::decode::is_readable(&p) {
            unreadable += 1;
        } else if !cfg.emergency.contains(&p) {
            cfg.emergency.push(p);
            added += 1;
        }
    }
    (added, unreadable)
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .unwrap_or(p.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn titles(n: usize) -> String {
    if n == 1 {
        "1 Titel".into()
    } else {
        format!("{n} Titel")
    }
}

fn minutes(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

#[derive(Default)]
pub struct EmergencyUi {
    open: bool,
    /// Fläche des Fensters im letzten Bild (Ziel beim Ziehen).
    rect: Option<egui::Rect>,
    /// Einträge, zu denen `state` gehört.
    seen: Vec<PathBuf>,
    state: Scan,
    /// Läuft gerade: Einträge und Ergebnis.
    running: Option<(Vec<PathBuf>, Receiver<Scan>)>,
    note: Option<String>,
}

impl EmergencyUi {
    pub fn open(&mut self) {
        self.open = true;
        self.note = None;
        // Neu nachsehen: Ein Stick kann inzwischen fehlen, ein Ordner voller sein.
        self.seen = Vec::new();
        self.state = Scan::default();
    }

    /// Hält Titelzahl und Zustand der Einträge aktuell. Je Bild aufrufen, kostet ohne
    /// Änderung nur einen Vergleich.
    pub fn refresh(&mut self, ctx: &egui::Context, entries: &[PathBuf]) {
        if let Some((list, rx)) = &self.running {
            match rx.try_recv() {
                Ok(s) => {
                    self.seen = list.clone();
                    self.state = s;
                    self.running = None;
                }
                Err(TryRecvError::Disconnected) => {
                    // Der Thread ist gestorben: nicht endlos neu versuchen.
                    self.seen = list.clone();
                    self.state = Scan::default();
                    self.running = None;
                }
                Err(TryRecvError::Empty) => return,
            }
        }
        if self.seen == entries {
            return;
        }
        if entries.is_empty() {
            self.seen = Vec::new();
            self.state = Scan::default();
            return;
        }
        let (tx, rx) = channel();
        let (list, ctx) = (entries.to_vec(), ctx.clone());
        let work = list.clone();
        let spawned = std::thread::Builder::new()
            .name("woa-notfall-liste".into())
            .spawn(move || {
                let _ = tx.send(scan(&work));
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => self.running = Some((list, rx)),
            Err(e) => {
                tracing::warn!(error = %e, "emergency playlist: scan thread failed");
                self.seen = list;
            }
        }
    }

    /// Spielbare Titel; `None`, solange WOA noch nachsieht.
    pub fn count(&self, entries: &[PathBuf]) -> Option<usize> {
        (self.seen == entries).then_some(self.state.titles)
    }

    /// Fläche, auf der Gezogenes in die Notfall-Playlist gehört (nur bei offenem Fenster).
    pub fn zone(&self) -> Option<egui::Rect> {
        self.rect.filter(|_| self.open)
    }

    /// Nimmt gezogene oder gewählte Dateien und Ordner auf. `true` = Liste geändert.
    pub fn add(&mut self, cfg: &mut StreamConfig, paths: Vec<PathBuf>) -> bool {
        if paths.is_empty() {
            return false;
        }
        let (added, unreadable) = add_entries(cfg, paths);
        self.note = match (added, unreadable) {
            (0, 0) => Some("Steht schon in der Liste.".into()),
            (_, 0) => None,
            (_, n) => Some(format!(
                "{} kann WOA nicht abspielen und {} deshalb nicht dabei.",
                if n == 1 {
                    "Eine Datei".into()
                } else {
                    format!("{n} Dateien")
                },
                if n == 1 { "ist" } else { "sind" }
            )),
        };
        added > 0
    }

    /// Zeichnet das Fenster. `streaming`: Die Sendung läuft gerade. `true` = geändert, speichern.
    pub fn show(&mut self, ctx: &egui::Context, cfg: &mut StreamConfig, streaming: bool) -> bool {
        if !self.open {
            self.rect = None;
            return false;
        }
        let mut changed = false;
        let mut open = true;
        let mut remove = None;
        let resp = egui::Window::new("Notfall-Playlist")
            .open(&mut open)
            .collapsible(false)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(
                        "Fällt WOA aus oder wird es im Stream still, laufen diese Titel, bis du \
                         zurück bist. 10 bis 20 Titel reichen.",
                    )
                    .small()
                    .color(theme::text_dim()),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    changed |= ui
                        .checkbox(&mut cfg.emergency_enabled, "Bei Ausfall spielen")
                        .on_hover_text(
                            "Aus: Stürzt WOA ab oder wird es während der Sendung geschlossen, \
                             endet die Sendung sofort.",
                        )
                        .changed();
                    if cfg.emergency_enabled {
                        ui.label("höchstens");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.emergency_max_minutes)
                                    .range(0..=1440)
                                    .suffix(" min"),
                            )
                            .on_hover_text(
                                "Danach meldet sich die Sendung selbst ab. 0 = ohne Grenze.",
                            )
                            .changed();
                    }
                });
                ui.add_space(4.0);
                let target = drag_over(ui.ctx(), self.rect);
                theme::lcd_show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if cfg.emergency.is_empty() {
                        empty_hint(ui, target);
                    } else {
                        remove = self.rows(ui, &cfg.emergency);
                    }
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button(format!("{} Titel hinzufügen", theme::ic::PLUS))
                        .clicked()
                        && let Some(files) = crate::ordner::dialog_musik()
                            .add_filter(
                                woa_engine::decode::FILTER_NAME,
                                &woa_engine::decode::dialog_extensions(),
                            )
                            .pick_files_modal()
                    {
                        changed |= self.add(cfg, files);
                    }
                    if ui
                        .button(format!("{} Ordner hinzufügen", theme::ic::FOLDER_OPEN))
                        .on_hover_text("Alle Titel darin, auch aus Unterordnern")
                        .clicked()
                        && let Some(dir) = crate::ordner::dialog_musik().pick_folder_modal()
                    {
                        changed |= self.add(cfg, vec![dir]);
                    }
                    ui.label(egui::RichText::new(self.summary(cfg)).color(theme::text_dim()));
                });
                if let Some(n) = &self.note {
                    ui.label(egui::RichText::new(n).small().color(theme::warn()));
                }
                if streaming {
                    ui.label(
                        egui::RichText::new(
                            "Die Sendung läuft. Änderungen gelten ab der nächsten Sendung.",
                        )
                        .small()
                        .color(theme::text_dim()),
                    );
                }
            });
        self.rect = resp.as_ref().map(|r| r.response.rect);
        // #441: Esc schließt das oberste Fenster (gemeinsame Regel).
        if crate::esc::nach(ctx, &resp, "notfall-playlist") {
            open = false;
        }
        if let Some(i) = remove {
            cfg.emergency.remove(i);
            self.note = None;
            changed = true;
        }
        self.open = open;
        changed
    }

    fn summary(&self, cfg: &StreamConfig) -> String {
        if cfg.emergency.is_empty() {
            return "Noch leer".into();
        }
        match self.count(&cfg.emergency) {
            None => "WOA sieht die Dateien durch …".into(),
            Some(n) => format!("{} · {} min", titles(n), minutes(self.state.seconds)),
        }
    }

    /// Die Einträge; liefert den Eintrag, der weg soll.
    fn rows(&self, ui: &mut egui::Ui, entries: &[PathBuf]) -> Option<usize> {
        let known = self.seen == entries;
        let mut remove = None;
        let h = 26.0;
        egui::ScrollArea::vertical()
            .id_salt("notfall_liste")
            .max_height(260.0)
            .auto_shrink([false, true])
            .show_rows(ui, h, entries.len(), |ui, range| {
                for i in range {
                    let Some(p) = entries.get(i) else { continue };
                    let info = self.state.rows.get(i).filter(|_| known);
                    let name = name_of(p);
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), h),
                        egui::Sense::hover(),
                    );
                    let mut row = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect)
                            .id_salt(("notfall", i))
                            .layout(egui::Layout::right_to_left(egui::Align::Center)),
                    );
                    let x = row
                        .small_button(theme::ic::X)
                        .on_hover_text("Aus der Liste nehmen (die Datei bleibt)");
                    x.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::WidgetType::Button,
                            true,
                            format!("{name} entfernen"),
                        )
                    });
                    if x.clicked() {
                        remove = Some(i);
                    }
                    if let Some(info) = info {
                        if let Some(problem) = &info.problem {
                            row.label(egui::RichText::new(problem).small().color(theme::warn()));
                        }
                        let detail = match info.folder {
                            Some(n) => Some(titles(n)),
                            None if info.seconds > 0.0 => Some(minutes(info.seconds)),
                            None => None,
                        };
                        if let Some(d) = detail {
                            row.label(egui::RichText::new(d).small().color(theme::text_dim()));
                        }
                    }
                    let folder = info.is_some_and(|r| r.folder.is_some());
                    row.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.label(if folder {
                            theme::ic::FOLDER_OPEN
                        } else {
                            theme::ic::MUSIC_NOTE
                        });
                        ui.add(egui::Label::new(&name).truncate())
                            .on_hover_text(p.display().to_string());
                    });
                }
            });
        remove
    }
}

/// Zieht jemand gerade Dateien über das Fenster?
fn drag_over(ctx: &egui::Context, rect: Option<egui::Rect>) -> bool {
    let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
    hovering
        && rect.is_some_and(|r| crate::os_drop::drop_position(ctx).is_none_or(|p| r.contains(p)))
}

fn empty_hint(ui: &mut egui::Ui, target: bool) {
    ui.vertical_centered(|ui| {
        ui.add_space(34.0);
        ui.label(
            egui::RichText::new("Titel oder Ordner hierher ziehen")
                .strong()
                .color(if target {
                    theme::accent()
                } else {
                    theme::text()
                }),
        );
        ui.label(
            egui::RichText::new(
                "aus dem Dateimanager, der Bibliothek oder der Sende-Playlist, oder unten \
                 hinzufügen",
            )
            .small()
            .color(theme::text_dim()),
        );
        ui.add_space(34.0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(p: &Path, seconds: u32) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(p, spec).unwrap();
        for _ in 0..seconds * 8_000 {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn files_and_folders_are_appended_once_and_the_rest_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, txt) = (tmp.path().join("a.mp3"), tmp.path().join("notiz.txt"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&txt, b"x").unwrap();
        let mut cfg = StreamConfig::default();
        let mut ui = EmergencyUi::default();
        let dir = tmp.path().to_path_buf();
        assert!(ui.add(&mut cfg, vec![a.clone(), dir.clone(), txt]));
        assert_eq!(cfg.emergency, [a.clone(), dir]);
        assert!(ui.note.as_deref().unwrap().contains("Eine Datei"));
        assert!(!ui.add(&mut cfg, vec![a]), "kein zweites Mal");
        assert_eq!(cfg.emergency.len(), 2);
    }

    #[test]
    fn scan_counts_subfolders_and_names_what_does_not_play() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("ordner/unter");
        std::fs::create_dir_all(&sub).unwrap();
        wav(&tmp.path().join("ordner/eins.wav"), 2);
        wav(&sub.join("zwei.wav"), 3);
        std::fs::write(tmp.path().join("ordner/kaputt.wav"), b"kaputt").unwrap();
        let single = tmp.path().join("einzeln.wav");
        wav(&single, 4);
        let s = scan(&[
            tmp.path().join("ordner"),
            single,
            tmp.path().join("weg.mp3"),
        ]);
        assert_eq!(s.titles, 3);
        assert!((s.seconds - 9.0).abs() < 0.1, "{}", s.seconds);
        assert_eq!(s.rows[0].folder, Some(2));
        assert_eq!(s.rows[0].problem.as_deref(), Some("1 nicht lesbar"));
        assert_eq!(s.rows[1].problem, None);
        assert_eq!(s.rows[2].problem.as_deref(), Some("fehlt"));
    }

    #[test]
    fn count_is_unknown_until_the_scan_is_back() {
        let tmp = tempfile::tempdir().unwrap();
        wav(&tmp.path().join("a.wav"), 1);
        let list = vec![tmp.path().to_path_buf()];
        let ctx = egui::Context::default();
        let mut ui = EmergencyUi::default();
        assert_eq!(ui.count(&[]), Some(0));
        assert_eq!(ui.count(&list), None);
        let t0 = std::time::Instant::now();
        while ui.count(&list).is_none() {
            assert!(t0.elapsed().as_secs() < 60, "nie fertig");
            ui.refresh(&ctx, &list);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(ui.count(&list), Some(1));
        ui.refresh(&ctx, &[]);
        assert_eq!(ui.count(&[]), Some(0));
    }

    #[test]
    fn window_draws_and_a_click_removes_only_that_entry() {
        use egui_kittest::kittest::Queryable;
        let cfg = StreamConfig {
            emergency: vec!["/m/eins.mp3".into(), "/m/zwei.mp3".into()],
            ..StreamConfig::default()
        };
        let mut win = EmergencyUi::default();
        win.open();
        let mut h = egui_kittest::Harness::builder()
            .with_size(egui::vec2(900.0, 600.0))
            .build_ui_state(
                |ui, s: &mut (EmergencyUi, StreamConfig, bool)| {
                    let ctx = ui.ctx().clone();
                    if theme::install_fonts(&ctx) {
                        return;
                    }
                    s.2 |= s.0.show(&ctx, &mut s.1, false);
                },
                (win, cfg, false),
            );
        h.run_steps(4);
        assert!(!h.state().2, "Zeichnen ändert nichts");
        assert!(h.state().0.zone().is_some());
        h.get_by_label("eins.mp3 entfernen").click();
        h.run_steps(3);
        assert!(h.state().2);
        assert_eq!(h.state().1.emergency, [PathBuf::from("/m/zwei.mp3")]);
    }
}
