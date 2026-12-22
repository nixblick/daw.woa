//! Cue-Editor (Paket 15): Wellenform eines Playlist-Titels mit Cue-In, Cue-Out, Ramp,
//! Hook und Fade-Out-Marker. Klick in die Wellenform setzt den gewählten Marker,
//! „Übernehmen“ schickt die Punkte als ein Undo-Schritt an den Controller. Vorhören geht
//! nur auf den Kopfhörer-Ausgang (PFL), nie auf den Sendebus.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use eframe::egui;
use woa_radio::Cues;

use crate::theme;

/// Rate, in der der Titel gelesen wird: dieselbe wie im Sendeablauf, damit der geschätzte
/// Gesangsbeginn hier und in der Playlist gleich ist.
const PEAK_RATE: u32 = woa_radio::audio::ESTIMATE_RATE;
/// Balken der Wellenform.
const BINS: usize = 600;

/// Welcher Marker per Klick gesetzt wird.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    CueIn,
    CueOut,
    Ramp,
    Hook,
    FadeOut,
}

impl Marker {
    pub const ALL: [Marker; 5] = [
        Marker::CueIn,
        Marker::Ramp,
        Marker::Hook,
        Marker::FadeOut,
        Marker::CueOut,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Marker::CueIn => "Cue-In",
            Marker::CueOut => "Cue-Out",
            Marker::Ramp => "Ramp (Gesang)",
            Marker::Hook => "Hook",
            Marker::FadeOut => "Fade-Out",
        }
    }

    fn color(self) -> egui::Color32 {
        match self {
            Marker::CueIn | Marker::CueOut => theme::ok(),
            Marker::Ramp => theme::accent_2(),
            Marker::Hook => theme::cue(),
            Marker::FadeOut => theme::on_air(),
        }
    }

    pub fn get(self, c: &Cues) -> Option<f64> {
        match self {
            Marker::CueIn => c.cue_in,
            Marker::CueOut => c.cue_out,
            Marker::Ramp => c.ramp,
            Marker::Hook => c.hook,
            Marker::FadeOut => c.fade_out,
        }
    }

    pub fn set(self, c: &mut Cues, v: Option<f64>) {
        let slot = match self {
            Marker::CueIn => &mut c.cue_in,
            Marker::CueOut => &mut c.cue_out,
            Marker::Ramp => &mut c.ramp,
            Marker::Hook => &mut c.hook,
            Marker::FadeOut => &mut c.fade_out,
        };
        *slot = v;
    }
}

/// Marker, die die Analyse vorschlägt.
/// Ramp ist der geschätzte erste Gesangseinsatz (#299).
const AUTO_MARKERS: [Marker; 4] = [Marker::CueIn, Marker::Ramp, Marker::FadeOut, Marker::CueOut];

/// Was der Editor nach einem Bild vom Radio-Layout will.
#[derive(Debug, Clone, PartialEq)]
pub enum CueAction {
    Apply(usize, Cues),
    Preview(usize, f64),
    StopPreview,
    Undo,
    Redo,
}

/// Zeit auf eine Zehntelsekunde: „1:05.3“.
pub fn fine_clock(seconds: f64) -> String {
    let t = (seconds.max(0.0) * 10.0).round() / 10.0;
    let m = (t / 60.0).floor();
    format!("{}:{:04.1}", m as u64, t - m * 60.0)
}

/// Höchstwerte je Balken (0..1).
pub fn peaks(left: &[f32], right: &[f32], bins: usize) -> Vec<f32> {
    let n = left.len().min(right.len());
    if n == 0 || bins == 0 {
        return Vec::new();
    }
    (0..bins)
        .map(|b| {
            let (a, z) = (
                b * n / bins,
                ((b + 1) * n / bins).max(b * n / bins + 1).min(n),
            );
            left[a..z]
                .iter()
                .chain(&right[a..z])
                .fold(0.0f32, |m, v| m.max(v.abs()))
                .min(1.0)
        })
        .collect()
}

/// Wellenform und Länge in Sekunden, oder Fehler.
/// Wellenform, Länge, Vorschläge und ob der Ramp-Vorschlag sicher ist.
type PeakResult = Result<(Vec<f32>, f64, Cues, bool), String>;

/// Ein offener Editor.
pub struct CueEditor {
    pub index: usize,
    pub path: PathBuf,
    /// Cart-Wall statt Playlist: `index` ist das Cart, es zählen Cue-In, Ramp und Cue-Out.
    pub cart: bool,
    /// Cart-Wall-Satz, zu dem das Cart gehört.
    pub cart_set: usize,
    /// Deck statt Cart: `index` ist das Deck (mit `cart` gesetzt).
    pub deck: bool,
    title: String,
    seconds: Option<f64>,
    pub draft: Cues,
    marker: Marker,
    peaks: Option<Vec<f32>>,
    loading: Option<Receiver<PeakResult>>,
    error: Option<String>,
    /// Vorschlag aus der Analyse (Stille vorn und hinten, Ausklang, Gesang geschätzt).
    auto: Cues,
    /// Stelle des laufenden Vorhörens dieses Titels (Sekunden ab Dateianfang), vom Aufrufer
    /// je Bild gesetzt; `None`, wenn gerade nicht dieser Titel vorgehört wird.
    pub pfl_at: Option<f64>,
    /// Ist der Ramp-Vorschlag in `auto` eine sichere Schätzung (sonst nur ein Kandidat)?
    ramp_sure: bool,
    /// Zeit unter der Maus in der Wellenform (Sekunden).
    hover_at: Option<f64>,
    /// Stelle des letzten Rechtsklicks in die Wellenform (Sekunden), für „Gesang beginnt hier“.
    menu_at: Option<f64>,
}

impl CueEditor {
    /// Öffnet den Editor für Titel `index`; die Wellenform lädt im Hintergrund.
    pub fn open(
        index: usize,
        path: PathBuf,
        title: String,
        seconds: Option<f64>,
        cues: Cues,
    ) -> Self {
        let (tx, rx) = channel();
        let p = path.clone();
        let spawned = std::thread::Builder::new()
            .name("woa-cue-peaks".into())
            .spawn(move || {
                let r = woa_radio::audio::load_stereo(&p, PEAK_RATE).map(|s| {
                    let mut auto = woa_radio::audio::suggest_cues(&s.left, &s.right, PEAK_RATE);
                    // Auch ein unsicherer Kandidat wird angeboten (zum Übernehmen, Wunsch eines
                    // Moderators 22.12.2026); die Playlist zeigt nur sichere Werte.
                    let hint =
                        woa_dsp::analysis::vocal::suggest_vocal_start(&s.left, &s.right, PEAK_RATE);
                    auto.ramp = hint.map(|(t, _)| t);
                    (
                        peaks(&s.left, &s.right, BINS),
                        s.frames() as f64 / f64::from(PEAK_RATE),
                        auto,
                        hint.is_some_and(|(_, sure)| sure),
                    )
                });
                let _ = tx.send(r);
            });
        let error = spawned.err().map(|e| format!("Wellenform: {e}"));
        Self {
            index,
            path,
            cart: false,
            cart_set: 0,
            deck: false,
            title,
            seconds,
            draft: cues,
            marker: Marker::CueIn,
            peaks: None,
            loading: Some(rx),
            error,
            auto: Cues::default(),
            menu_at: None,
            pfl_at: None,
            hover_at: None,
            ramp_sure: false,
        }
    }

    /// Die Marker, die dieser Editor anbietet: bei Cart und Deck Anfang, Ramp und Ende.
    fn markers(&self) -> &'static [Marker] {
        if self.cart {
            &[Marker::CueIn, Marker::Ramp, Marker::CueOut]
        } else {
            &Marker::ALL
        }
    }

    /// Gibt es einen Vorschlag für einen Marker, der noch nicht gesetzt ist?
    pub fn can_fill_auto(&self) -> bool {
        AUTO_MARKERS
            .iter()
            .filter(|m| self.markers().contains(m))
            .filter(|m| **m != Marker::Ramp || self.ramp_sure)
            .any(|m| m.get(&self.draft).is_none() && m.get(&self.auto).is_some())
    }

    /// Setzt die vorgeschlagenen Marker, die noch fehlen. Gesetzte bleiben (Handarbeit hat
    /// Vorrang). Passt das Ergebnis nicht zusammen, bleibt der Entwurf unverändert.
    pub fn fill_auto(&mut self) -> bool {
        let mut next = self.draft;
        for m in AUTO_MARKERS
            .into_iter()
            .filter(|m| self.markers().contains(m))
            // Eine unsichere Ramp nur über ihren eigenen Knopf, nicht im Paket.
            .filter(|m| *m != Marker::Ramp || self.ramp_sure)
        {
            if m.get(&next).is_none() {
                m.set(&mut next, m.get(&self.auto));
            }
        }
        if next == self.draft || next.validate(self.seconds).is_err() {
            return false;
        }
        self.draft = next;
        true
    }

    /// „Gesang beginnt hier“: setzt die Ramp-Marke (von Hand, hat Vorrang vor der Schätzung).
    pub fn set_vocal_here(&mut self, seconds: f64) {
        Marker::Ramp.set(&mut self.draft, Some(seconds));
        self.marker = Marker::Ramp;
    }

    fn auto_text(&self) -> String {
        let parts: Vec<String> = AUTO_MARKERS
            .iter()
            .filter(|m| self.markers().contains(m))
            .filter_map(|m| m.get(&self.auto).map(|v| format!("{} {v:.2} s", m.label())))
            .collect();
        if self.loading.is_some() {
            String::new()
        } else if parts.is_empty() {
            "Kein Vorschlag: keine Stille vorn oder hinten, kein Gesang erkannt".into()
        } else {
            format!("Vorschlag: {}", parts.join(" · "))
        }
    }

    fn poll(&mut self) {
        let Some(rx) = &self.loading else { return };
        match rx.try_recv() {
            Ok(Ok((p, secs, auto, sure))) => {
                self.auto = auto;
                self.ramp_sure = sure;
                self.peaks = Some(p);
                self.seconds.get_or_insert(secs);
                self.loading = None;
            }
            Ok(Err(e)) => {
                self.error = Some(e);
                self.loading = None;
            }
            Err(TryRecvError::Disconnected) => self.loading = None,
            Err(TryRecvError::Empty) => {}
        }
    }

    /// Zeichnet das Fenster. `open` wird `false`, wenn es geschlossen wird.
    pub fn ui(
        &mut self,
        ctx: &egui::Context,
        open: &mut bool,
        pfl: (bool, bool),
        undo: (bool, bool),
    ) -> Vec<CueAction> {
        self.poll();
        if self.loading.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        let mut out = Vec::new();
        let title = if self.deck {
            format!("Deck schneiden: {}", self.title)
        } else if self.cart {
            format!("Cart schneiden: {}", self.title)
        } else {
            format!("Cue-Punkte: {}", self.title)
        };
        let esc_resp = egui::Window::new(title)
            .id(egui::Id::new("woa-cue-editor"))
            .open(open)
            .default_width(640.0)
            .show(ctx, |ui| self.body(ui, pfl, undo, &mut out));
        // #441: Esc schließt das oberste Fenster (gemeinsame Regel).
        if crate::esc::nach(ctx, &esc_resp, "cue-editor") {
            *open = false;
        }
        out
    }

    fn body(
        &mut self,
        ui: &mut egui::Ui,
        (pfl_available, pfl_playing): (bool, bool),
        (can_undo, can_redo): (bool, bool),
        out: &mut Vec<CueAction>,
    ) {
        let len = self.seconds.unwrap_or(0.0);
        ui.horizontal(|ui| {
            ui.label("Klick setzt:");
            for &m in self.markers() {
                ui.selectable_value(
                    &mut self.marker,
                    m,
                    egui::RichText::new(m.label()).color(m.color()),
                );
            }
        });
        // Beim Vorhören: laufende Zeit und den gewählten Marker genau dort setzen (Wunsch eines
        // Moderators, 22.12.2026). Sonst die Zeit unter der Maus.
        ui.horizontal(|ui| {
            if let Some(t) = self.pfl_at.filter(|t| t.is_finite()) {
                ui.label(
                    egui::RichText::new(format!(
                        "{} Vorhören {}",
                        theme::ic::HEADPHONES,
                        fine_clock(t)
                    ))
                    .monospace()
                    .size(15.0)
                    .color(theme::accent_2()),
                );
                if ui
                    .button(format!("{} hier setzen", self.marker.label()))
                    .on_hover_text("Setzt den gewählten Marker an die Stelle, die gerade läuft")
                    .clicked()
                {
                    self.marker.set(
                        &mut self.draft,
                        Some((t.clamp(0.0, len) * 100.0).round() / 100.0),
                    );
                }
            } else if let Some(t) = self.hover_at {
                ui.label(
                    egui::RichText::new(format!("Maus {}", fine_clock(t)))
                        .monospace()
                        .color(theme::text_dim()),
                );
            } else {
                ui.label(
                    egui::RichText::new("Vorhören zeigt hier die laufende Zeit")
                        .color(theme::text_dim()),
                );
            }
        });
        let (rect, resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(200.0), 110.0),
            egui::Sense::click_and_drag(),
        );
        self.hover_at = resp
            .hover_pos()
            .filter(|_| len > 0.0)
            .map(|p| (f64::from((p.x - rect.left()) / rect.width()) * len).clamp(0.0, len));
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 4.0, theme::well());
        let x_of = |s: f64| rect.left() + (s / len.max(1e-9)) as f32 * rect.width();
        if let Some(p) = &self.peaks {
            let w = rect.width() / p.len().max(1) as f32;
            let start = self.draft.start();
            let end = self.draft.end(len);
            for (i, v) in p.iter().enumerate() {
                let x = rect.left() + i as f32 * w;
                let t = (i as f64 + 0.5) / p.len() as f64 * len;
                let col = if t < start || t > end {
                    theme::border()
                } else {
                    theme::text_dim()
                };
                let h = v * rect.height() * 0.48;
                painter.line_segment(
                    [
                        egui::pos2(x, rect.center().y - h),
                        egui::pos2(x, rect.center().y + h),
                    ],
                    egui::Stroke::new(w.max(1.0), col),
                );
            }
        } else if self.loading.is_some() {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Wellenform wird gelesen …",
                egui::FontId::proportional(13.0),
                theme::text_dim(),
            );
        }
        if len > 0.0 {
            for m in Marker::ALL {
                if let Some(s) = m.get(&self.draft) {
                    let x = x_of(s);
                    painter.line_segment(
                        [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                        egui::Stroke::new(2.0, m.color()),
                    );
                    painter.text(
                        egui::pos2(x + 3.0, rect.top() + 2.0),
                        egui::Align2::LEFT_TOP,
                        m.label(),
                        egui::FontId::proportional(11.0),
                        m.color(),
                    );
                }
            }
            if let Some(t) = self.pfl_at.filter(|t| t.is_finite() && *t <= len) {
                let x = x_of(t);
                painter.line_segment(
                    [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                    egui::Stroke::new(2.0, theme::accent_2()),
                );
                painter.text(
                    egui::pos2(x + 3.0, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    fine_clock(t),
                    egui::FontId::monospace(11.0),
                    theme::accent_2(),
                );
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(50));
            }
            // Vorschläge der Analyse als blasse Linien, solange der Marker nicht gesetzt ist.
            for m in AUTO_MARKERS {
                if m.get(&self.draft).is_none()
                    && let Some(s) = m.get(&self.auto)
                {
                    let x = x_of(s);
                    painter.line_segment(
                        [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                        egui::Stroke::new(1.0, theme::mix(m.color(), theme::well(), 0.45)),
                    );
                    painter.text(
                        egui::pos2(x + 3.0, rect.bottom() - 2.0),
                        egui::Align2::LEFT_BOTTOM,
                        if m == Marker::Ramp && self.ramp_sure {
                            "Gesang (geschätzt)".to_string()
                        } else if m == Marker::Ramp {
                            "Gesang? (unsicher)".to_string()
                        } else {
                            format!("{} (Vorschlag)", m.label())
                        },
                        egui::FontId::proportional(10.0),
                        theme::mix(m.color(), theme::well(), 0.35),
                    );
                }
            }
            if let Some(pos) = resp.interact_pointer_pos()
                && (resp.clicked() || resp.dragged())
            {
                let s = (f64::from((pos.x - rect.left()) / rect.width()) * len).clamp(0.0, len);
                self.marker
                    .set(&mut self.draft, Some((s * 100.0).round() / 100.0));
            }
            // Rechtsklick: „Gesang beginnt hier“ setzt die Ramp-Marke an diese Stelle (#299).
            if resp.secondary_clicked()
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let s = (f64::from((pos.x - rect.left()) / rect.width()) * len).clamp(0.0, len);
                self.menu_at = Some((s * 100.0).round() / 100.0);
            }
            resp.context_menu(|ui| {
                if let Some(s) = self.menu_at
                    && ui
                        .button(format!(
                            "{} Gesang beginnt hier ({})",
                            theme::ic::MICROPHONE_STAGE,
                            crate::radio::clock(s)
                        ))
                        .clicked()
                {
                    self.set_vocal_here(s);
                    ui.close();
                }
            });
        }
        ui.add_space(4.0);
        egui::Grid::new("woa-cue-values")
            .num_columns(3)
            .show(ui, |ui| {
                for m in Marker::ALL {
                    ui.colored_label(m.color(), m.label());
                    match m.get(&self.draft) {
                        Some(mut v) => {
                            if ui
                                .add(
                                    egui::DragValue::new(&mut v)
                                        .speed(0.01)
                                        .range(0.0..=len.max(0.0))
                                        .suffix(" s")
                                        .max_decimals(2),
                                )
                                .changed()
                            {
                                m.set(&mut self.draft, Some(v));
                            }
                            if ui
                                .small_button("x")
                                .on_hover_text("Marker entfernen")
                                .clicked()
                            {
                                m.set(&mut self.draft, None);
                            }
                        }
                        None => {
                            ui.label(egui::RichText::new("nicht gesetzt").color(theme::text_dim()));
                            ui.label("");
                        }
                    }
                    ui.end_row();
                }
            });
        // Ramp-Vorschlag einzeln übernehmen, auch wenn WOA unsicher ist.
        if self.markers().contains(&Marker::Ramp)
            && self.draft.ramp.is_none()
            && let Some(t) = self.auto.ramp
        {
            ui.horizontal(|ui| {
                let what = if self.ramp_sure {
                    "geschätzt"
                } else {
                    "unsicher, bitte gegenhören"
                };
                if ui
                    .button(format!(
                        "{} Ramp-Vorschlag übernehmen: {} ({what})",
                        theme::ic::MICROPHONE_STAGE,
                        fine_clock(t)
                    ))
                    .on_hover_text(
                        "Setzt die Ramp-Marke an die erkannte Stelle; danach frei verschiebbar",
                    )
                    .clicked()
                {
                    self.set_vocal_here((t * 100.0).round() / 100.0);
                }
                if pfl_available
                    && ui
                        .button(format!("{} ab 3 s davor hören", theme::ic::HEADPHONES))
                        .clicked()
                {
                    out.push(CueAction::Preview(self.index, (t - 3.0).max(0.0)));
                }
            });
        }
        ui.horizontal(|ui| {
            let can_fill = self.can_fill_auto();
            if ui
                .add_enabled(can_fill, egui::Button::new("Vorschlag einsetzen"))
                .on_hover_text(
                    "Setzt Cue-In, Ramp (Gesang, geschätzt), Fade-Out und Cue-Out aus der Analyse \
                     (Stille vorn und hinten, Beginn des Ausklangs). Schon gesetzte Marker bleiben unverändert.",
                )
                .on_disabled_hover_text(if self.auto.is_empty() {
                    "Die Analyse schlägt hier nichts vor (keine Stille vorn oder hinten)"
                } else {
                    "Alle vorgeschlagenen Marker sind schon gesetzt"
                })
                .clicked()
            {
                self.fill_auto();
            }
            ui.label(
                egui::RichText::new(self.auto_text())
                    .small()
                    .color(theme::text_dim()),
            );
        });
        let check = self.draft.validate(self.seconds);
        if let Err(e) = &check {
            ui.colored_label(theme::on_air(), e);
        }
        if let Some(e) = &self.error {
            ui.colored_label(theme::on_air(), e);
        }
        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(check.is_ok(), egui::Button::new("Übernehmen"))
                .on_hover_text("Als ein Rückgängig-Schritt speichern")
                .clicked()
            {
                out.push(CueAction::Apply(self.index, self.draft));
            }
            if ui
                .add_enabled(can_undo, egui::Button::new("Rückgängig"))
                .on_hover_text("Cue-Bearbeitung zurücknehmen")
                .clicked()
            {
                out.push(CueAction::Undo);
            }
            if ui
                .add_enabled(can_redo, egui::Button::new("Wiederholen"))
                .on_hover_text("Cue-Bearbeitung wiederholen")
                .clicked()
            {
                out.push(CueAction::Redo);
            }
            ui.separator();
            let from = self.marker.get(&self.draft).unwrap_or(self.draft.start());
            let hint = if pfl_available {
                "Im Kopfhörer (PFL) ab dem gewählten Marker, nie auf Sendung"
            } else {
                "Kein Kopfhörer-Ausgang: Einstellungen › Audio-Geräte › Vorhören (PFL)"
            };
            if ui
                .add_enabled(
                    pfl_available,
                    egui::Button::new(format!("Vorhören ab {}", self.marker.label())),
                )
                .on_hover_text(hint)
                .on_disabled_hover_text(hint)
                .clicked()
            {
                out.push(CueAction::Preview(self.index, from));
            }
            if ui
                .add_enabled(pfl_playing, egui::Button::new("Vorhören stopp"))
                .clicked()
            {
                out.push(CueAction::StopPreview);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peaks_cover_the_whole_signal() {
        let l: Vec<f32> = (0..1000)
            .map(|i| if i == 999 { 0.9 } else { 0.1 })
            .collect();
        let p = peaks(&l, &l, 10);
        assert_eq!(p.len(), 10);
        assert!((p[9] - 0.9).abs() < 1e-6 && (p[0] - 0.1).abs() < 1e-6);
        assert!(peaks(&[], &[], 10).is_empty());
        // Mehr Balken als Werte: kein Panik, jeder Balken hat mindestens einen Wert.
        assert_eq!(peaks(&[0.5; 3], &[0.5; 3], 8).len(), 8);
    }

    /// 1 s Stille, 5 s Ton, 2 s Stille als WAV.
    fn write_gapped(path: &std::path::Path) {
        let rate = 22_050u32;
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..8 * rate as usize {
            let loud = (rate as usize..6 * rate as usize).contains(&i);
            let v = if loud {
                (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5
            } else {
                0.0
            };
            w.write_sample((v * 32767.0) as i16).unwrap();
        }
        w.finalize().unwrap();
    }

    /// Eine unsichere Ramp setzt „Vorschlag einsetzen“ nicht mit (nur ihr eigener Knopf).
    #[test]
    fn unsure_ramp_is_not_filled_in_bulk() {
        let mut ed = CueEditor::open(
            0,
            "/gibt/es/nicht.wav".into(),
            "x".into(),
            None,
            Cues::default(),
        );
        let t0 = std::time::Instant::now();
        while ed.loading.is_some() {
            assert!(t0.elapsed().as_secs() < 30, "loading hangs");
            std::thread::sleep(std::time::Duration::from_millis(10));
            ed.poll();
        }
        ed.seconds = Some(60.0);
        ed.auto = Cues {
            ramp: Some(10.0),
            ..Cues::default()
        };
        ed.ramp_sure = false;
        assert!(!ed.can_fill_auto());
        assert!(!ed.fill_auto());
        ed.ramp_sure = true;
        assert!(ed.fill_auto());
        assert_eq!(ed.draft.ramp, Some(10.0));
    }

    #[test]
    fn auto_cues_fill_only_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("luecke.wav");
        write_gapped(&p);
        let manual = Cues {
            cue_out: Some(7.5),
            ..Cues::default()
        };
        let mut ed = CueEditor::open(0, p, "Lücke".into(), None, manual);
        let t0 = std::time::Instant::now();
        while ed.loading.is_some() {
            assert!(t0.elapsed().as_secs() < 30, "loading hangs");
            std::thread::sleep(std::time::Duration::from_millis(10));
            ed.poll();
        }
        assert!(ed.error.is_none(), "{:?}", ed.error);
        assert!(
            (ed.auto.cue_in.unwrap() - 0.98).abs() < 0.05,
            "{:?}",
            ed.auto
        );
        assert!(
            (ed.auto.cue_out.unwrap() - 6.05).abs() < 0.1,
            "{:?}",
            ed.auto
        );
        assert!(ed.can_fill_auto());
        assert!(ed.fill_auto());
        assert!((ed.draft.cue_in.unwrap() - 0.98).abs() < 0.05);
        assert_eq!(ed.draft.cue_out, Some(7.5), "Handarbeit bleibt");
        assert!(ed.draft.validate(ed.seconds).is_ok());
        assert!(!ed.can_fill_auto());
        assert!(!ed.fill_auto(), "zweites Mal nichts zu tun");
    }

    #[test]
    fn fine_clock_shows_tenths() {
        assert_eq!(fine_clock(0.0), "0:00.0");
        assert_eq!(fine_clock(65.34), "1:05.3");
        assert_eq!(fine_clock(59.96), "1:00.0");
    }

    #[test]
    fn vocal_here_sets_the_ramp_by_hand() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("fehlt.wav");
        let mut ed = CueEditor::open(0, p, "x".into(), Some(30.0), Cues::default());
        ed.set_vocal_here(12.5);
        assert_eq!(ed.draft.ramp, Some(12.5));
        assert_eq!(ed.marker, Marker::Ramp);
    }

    #[test]
    fn marker_set_get() {
        let mut c = Cues::default();
        for (i, m) in Marker::ALL.into_iter().enumerate() {
            m.set(&mut c, Some(i as f64));
            assert_eq!(m.get(&c), Some(i as f64));
        }
    }
}
