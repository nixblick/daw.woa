//! Cart-Pad der Cart-Wall (Design-Runde 2, CartPad-README): neutral auf `surface`, die Farbe
//! steckt nur im Balken unten und in der LED. Das laufende Pad hat `accent-soft` als Fläche,
//! `accent` als Rand und füllt den Balken mit seinem Fortschritt; leere Pads sind gestrichelt.
//! Die Nummer steht groß vorn, der Titel daneben auf höchstens zwei Zeilen (#97).

use eframe::egui::{self, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Vec2};

use super::{blink_on, with_alpha};
use crate::theme;

/// Welcher Zustand ein Pad hat, für Farbe und Licht.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadState {
    Empty,
    Ready,
    Playing,
}

pub fn pad_state(filled: bool, playing: bool) -> PadState {
    if playing {
        PadState::Playing
    } else if filled {
        PadState::Ready
    } else {
        PadState::Empty
    }
}

/// Fläche je Zustand (Design-Runde 2, CartPad-README): belegt neutral `surface` (bzw. Hover),
/// laufend `accent-soft`, leer ohne Fläche (nur gestrichelter Rand).
pub fn pad_fill(state: PadState, base: Color32) -> Color32 {
    match state {
        PadState::Playing => theme::accent_soft(),
        PadState::Ready => base,
        PadState::Empty => Color32::TRANSPARENT,
    }
}

/// Farbbalken unten: Spurfarbe zu 35 % auf `surface`; beim Laufen füllt die volle Farbe den
/// Fortschritt darüber.
pub fn bar_color(color: Color32) -> Color32 {
    theme::mix(color, theme::surface(), 0.65)
}

/// Höhe des Farbbalkens.
pub const BAR_H: f32 = 5.0;
/// Höhe eines Pads im Pult.
pub const PAD_H: f32 = 46.0;
/// Symbole des Aufrufers oben rechts: Breite, Höhe und Abstand zum oberen Rand. Darunter bleibt
/// auf [`PAD_H`] genau Platz für die Restzeit.
pub const ICON_W: f32 = 24.0;
pub const ICON_H: f32 = 20.0;
pub const ICON_TOP: f32 = 2.0;

/// Höhe der großen Nummer: fast so hoch wie das Pad.
pub fn number_size(pad_height: f32) -> f32 {
    pad_height * 0.62
}

/// Schriftgröße des Cart-Namens (#292: größer, lesbarer).
pub const TITLE_SIZE: f32 = 15.0;

/// Titel neben der Nummer: umbrochen auf `width`, höchstens zwei Zeilen, Rest mit „…“.
pub fn title_job(text: &str, width: f32, color: Color32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::simple(
        text.to_string(),
        theme::label_font(TITLE_SIZE),
        color,
        width.max(1.0),
    );
    job.wrap.max_rows = 2;
    job.wrap.break_anywhere = false;
    job.wrap.overflow_character = Some('…');
    job
}

/// Ein Pad. `key` ist der Tastenname in der Ecke (nicht die Nummer), `capturing` zeigt „?“.
pub struct CartPad<'a> {
    pub number: usize,
    pub title: Option<&'a str>,
    pub key: Option<&'a str>,
    pub capturing: bool,
    pub playing: bool,
    pub color: Color32,
    /// Restzeit in Sekunden, solange das Pad läuft (Countdown rechts).
    pub remaining: Option<f64>,
    /// Gesamtdauer in Sekunden (#292), rechts unten solange das Pad steht.
    pub seconds: Option<f64>,
    /// Sekunden bis zum Gesang, solange das Pad läuft und der Gesang noch kommt (#299).
    pub vocal_in: Option<f64>,
    /// Belegt, aber noch nicht geladen: statt der Dauer steht „lädt …“ (#655).
    pub loading: bool,
    /// Gedrückt: startet von selbst, sobald die Datei da ist.
    pub armed: bool,
    /// Zahl der Symbole (je 24 px), die der Aufrufer oben rechts über das Pad legt
    /// (Fade, Vorhören). Die Ecke bleibt dann frei: keine Taste, keine LED, Titel kürzer (#388).
    pub actions: usize,
}

/// Gesamtdauer eines Carts: „0:12“, „1:30“.
pub fn duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Countdown eines laufenden Carts: „-12 s“, unter 10 s mit einer Nachkommastelle („-9,4 s“).
pub fn countdown(secs: f64) -> String {
    let s = secs.max(0.0);
    if s < 10.0 {
        format!("-{:.1} s", s).replace('.', ",")
    } else {
        format!("-{:.0} s", s.ceil())
    }
}

impl CartPad<'_> {
    pub fn ui(self, ui: &mut egui::Ui, size: Vec2) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        let state = pad_state(self.title.is_some(), self.playing);
        let r = CornerRadius::same(theme::RADIUS_MD);
        let p = ui.painter();
        let accent = theme::accent();
        let base = if resp.hovered() {
            theme::surface_hover()
        } else {
            theme::surface()
        };
        p.rect_filled(rect, r, pad_fill(state, base));
        match state {
            PadState::Empty => {
                let s = Stroke::new(1.0, theme::border_strong());
                let q = rect.shrink(0.5);
                let pts = [
                    q.left_top(),
                    q.right_top(),
                    q.right_bottom(),
                    q.left_bottom(),
                    q.left_top(),
                ];
                p.extend(egui::Shape::dashed_line(&pts, s, 4.0, 3.0));
            }
            _ => {
                let edge = if state == PadState::Playing {
                    accent
                } else {
                    theme::border_strong()
                };
                p.rect_stroke(rect, r, Stroke::new(1.0, edge), StrokeKind::Inside);
            }
        }
        let ink = if state == PadState::Empty {
            theme::text_dim()
        } else {
            theme::text()
        };
        // Große Nummer vorn in `text-dim`, Titel in Versalien daneben, Länge rechts.
        let number = p.layout_no_wrap(
            self.number.to_string(),
            theme::label_font(number_size(rect.height())),
            theme::text_dim(),
        );
        let body_mid = rect.center().y - BAR_H / 2.0;
        let num_pos = egui::pos2(rect.left() + 8.0, body_mid - number.size().y / 2.0);
        let text_left = num_pos.x + number.size().x + 8.0;
        p.galley(num_pos, number, ink);
        // Platz für die Symbole des Aufrufers oben rechts (#388): [`ICON_W`] je Symbol, 2 px Abstand.
        let corner = rect.right() - 4.0 - 26.0 * self.actions as f32;
        let mut time_left = rect.right() - 8.0;
        let mut text_right = (rect.right() - 18.0).min(corner - 4.0);
        let count = self
            .remaining
            .filter(|_| state == PadState::Playing)
            .map(countdown);
        let total = if self.loading && state == PadState::Ready {
            Some(
                if self.armed {
                    "gleich …"
                } else {
                    "lädt …"
                }
                .to_string(),
            )
        } else {
            self.seconds
                .filter(|_| state == PadState::Ready)
                .map(duration)
        };
        if let Some((t, size, c)) = count
            .as_ref()
            .map(|t| (t, if self.actions > 0 { 14.0 } else { 15.0 }, accent))
            .or(total.as_ref().map(|t| (t, 12.0, theme::text_dim())))
        {
            let g = p.layout_no_wrap(t.clone(), egui::FontId::monospace(size), c);
            let at = egui::pos2(
                rect.right() - 8.0 - g.size().x,
                // Unter den Symbolen oben rechts 5 px tiefer, damit nichts übereinander liegt.
                rect.bottom() - BAR_H - if self.actions > 0 { 0.0 } else { 5.0 } - g.size().y,
            );
            time_left = at.x - 6.0;
            text_right = text_right.min(time_left);
            p.galley(at, g, c);
        }
        // Zeit bis zum Gesang (#299) links unten über dem Balken, in `accent-2`.
        let vocal = self
            .vocal_in
            .filter(|_| state == PadState::Playing)
            .map(crate::vocal_ui::vocal_in_text);
        if let Some(t) = &vocal {
            let line =
                |t: String| p.layout_no_wrap(t, egui::FontId::monospace(11.0), theme::accent_2());
            let mut g = line(t.clone());
            if g.size().x > time_left - text_left {
                // Schmales Pad: nur die Sekunden, sonst liegt der Text über der Restzeit.
                g = line(format!("Ges. {:.0} s", self.vocal_in.unwrap_or(0.0).ceil()));
            }
            let at = egui::pos2(text_left, rect.bottom() - BAR_H - 1.0 - g.size().y);
            p.with_clip_rect(rect.shrink(2.0))
                .galley(at, g, theme::accent_2());
        }
        let shown = self.title.unwrap_or("leer");
        let upper = shown.to_uppercase();
        let mut job = title_job(&upper, text_right - text_left, ink);
        // Unter dem Titel steht die Zeit bis zum Gesang: eine Zeile, oben im Pad.
        if vocal.is_some() {
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
        }
        let title = p.layout_job(job);
        let title_pos = egui::pos2(
            text_left,
            if vocal.is_some() {
                rect.top() + 4.0
            } else {
                body_mid - title.size().y / 2.0
            },
        );
        p.with_clip_rect(rect.shrink(2.0))
            .galley(title_pos, title, ink);
        if self.actions == 0 && (self.capturing || self.key.is_some()) {
            let text = if self.capturing {
                "?"
            } else {
                self.key.unwrap_or("")
            };
            let galley = p.layout_no_wrap(
                text.to_string(),
                theme::label_font(11.0),
                if self.capturing {
                    accent
                } else {
                    theme::text()
                },
            );
            let size = galley.size() + egui::vec2(8.0, 2.0);
            let tag = Rect::from_min_size(
                egui::pos2(rect.right() - 20.0 - size.x, rect.top() + 4.0),
                size,
            );
            p.rect_filled(tag, CornerRadius::same(theme::RADIUS_XS + 2), theme::well());
            p.galley(tag.min + egui::vec2(4.0, 1.0), galley, theme::text());
        }
        // Status-LED rechts oben: laufend blinkt sie in `accent`, belegt leuchtet die Spurfarbe.
        let motion = super::motion(ui.ctx());
        let blink = if state == PadState::Playing && motion {
            let t = ui.input(|i| i.time);
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(120));
            blink_on(t, 2.0)
        } else {
            true
        };
        let led = match state {
            PadState::Playing if blink => accent,
            PadState::Playing => with_alpha(accent, 70),
            PadState::Ready => self.color,
            PadState::Empty => theme::led_off(),
        };
        if self.actions == 0 {
            p.circle_filled(egui::pos2(rect.right() - 10.0, rect.top() + 10.0), 3.5, led);
        }
        // Farbbalken unten: Spurfarbe 35 %, laufend der Fortschritt in voller Farbe.
        if state != PadState::Empty {
            let bar = Rect::from_min_max(
                egui::pos2(rect.left() + 1.0, rect.bottom() - 1.0 - BAR_H),
                egui::pos2(rect.right() - 1.0, rect.bottom() - 1.0),
            );
            let br = CornerRadius {
                nw: 0,
                ne: 0,
                sw: theme::RADIUS_MD - 1,
                se: theme::RADIUS_MD - 1,
            };
            p.rect_filled(bar, br, bar_color(self.color));
            if state == PadState::Playing
                && let (Some(rem), Some(tot)) = (self.remaining, self.seconds)
                && tot > 0.0
            {
                let done = (1.0 - rem / tot).clamp(0.0, 1.0) as f32;
                let mut fill = bar;
                fill.set_right(bar.left() + bar.width() * done);
                p.rect_filled(fill, br, self.color);
            }
        }
        let mut label = match (&count, &total) {
            (Some(t), _) | (None, Some(t)) => format!("Cart {}: {} {t}", self.number, shown),
            (None, None) => format!("Cart {}: {}", self.number, shown),
        };
        if let Some(t) = &vocal {
            label.push_str(&format!(" · {t}"));
        }
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #388: Liegen Fade- und Vorhören-Symbol oben rechts über dem Pad, zeichnet das Pad dort
    /// nichts (keine Taste, keine LED, Titel endet davor).
    #[test]
    fn pad_leaves_the_corner_free_for_icons() {
        for actions in [1usize, 2] {
            let ctx = egui::Context::default();
            theme::install_fonts(&ctx);
            let size = egui::vec2(220.0, PAD_H);
            let mut drawn = Vec::new();
            for _ in 0..3 {
                let out = ctx.run_ui(egui::RawInput::default(), |ui| {
                    CartPad {
                        number: 7,
                        title: Some("Ein sehr langer Jingle-Titel"),
                        key: Some("F7"),
                        capturing: false,
                        playing: actions == 2,
                        color: Color32::RED,
                        remaining: Some(10.0),
                        seconds: Some(15.0),
                        vocal_in: None,
                        loading: false,
                        armed: false,
                        actions,
                    }
                    .ui(ui, size);
                });
                drawn = out.shapes;
            }
            let pad = drawn
                .iter()
                .find_map(|c| match &c.shape {
                    egui::Shape::Rect(r) if (r.rect.size() - size).length() < 0.5 => Some(r.rect),
                    _ => None,
                })
                .expect("Pad-Fläche");
            let corner = Rect::from_min_max(
                egui::pos2(pad.right() - 4.0 - 26.0 * actions as f32, pad.top()),
                egui::pos2(pad.right(), pad.top() + ICON_TOP + ICON_H),
            );
            for c in &drawn {
                let hit = match &c.shape {
                    egui::Shape::Text(t) => t.visual_bounding_rect().intersects(corner),
                    egui::Shape::Circle(k) => corner.contains(k.center),
                    _ => false,
                };
                assert!(
                    !hit,
                    "{actions} Symbol(e): {:?} liegt unter den Symbolen",
                    c.shape
                );
            }
        }
    }

    /// Design-Runde 2: belegt neutral (`surface`), laufend `accent-soft`, leer ohne Fläche; der
    /// Farbbalken unten trägt die Spurfarbe zu 35 %. Nummer fast padhoch, Titel höchstens zwei Zeilen.
    #[test]
    fn pads_are_neutral_with_colour_bar_and_titles_two_lines() {
        let base = theme::surface();
        assert_eq!(pad_fill(PadState::Ready, base), base);
        assert_eq!(pad_fill(PadState::Empty, base), Color32::TRANSPARENT);
        assert_eq!(pad_fill(PadState::Playing, base), theme::accent_soft());
        let red = Color32::from_rgb(255, 0, 0);
        assert_eq!(bar_color(red), theme::mix(red, theme::surface(), 0.65));
        assert!(number_size(68.0) >= 40.0);

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let long = "Stationsjingle Morgenshow mit sehr langem Namen und noch mehr Text";
            let g = ui
                .painter()
                .layout_job(title_job(long, 120.0, Color32::WHITE));
            assert_eq!(g.rows.len(), 2);
            let short = ui
                .painter()
                .layout_job(title_job("Intro", 120.0, Color32::WHITE));
            assert_eq!(short.rows.len(), 1);
        });
    }

    #[test]
    fn duration_reads_minutes_and_seconds() {
        assert_eq!(duration(12.4), "0:12");
        assert_eq!(duration(90.0), "1:30");
        assert_eq!(duration(-1.0), "0:00");
        const { assert!(TITLE_SIZE > 13.0) };
    }

    #[test]
    fn playing_wins_over_filled_and_empty_is_unfilled() {
        assert_eq!(pad_state(true, true), PadState::Playing);
        assert_eq!(pad_state(false, true), PadState::Playing);
        assert_eq!(pad_state(true, false), PadState::Ready);
        assert_eq!(pad_state(false, false), PadState::Empty);
    }
}
