//! Gesangseinsatz schätzen (#299): wann im Titel zum ersten Mal gesungen wird.
//!
//! Ein kleines Netz (drei Mal 192 → 48 → 1, gemittelt) sagt alle 0,2 s, wie wahrscheinlich
//! gerade gesungen wird. Eingang sind 32 Mel-Bänder (100 Hz bis 8 kHz) der Mono-Summe: je Band
//! Mittel, Streuung und Bewegung in 1 s und 3 s Umgebung, bezogen auf den Mittelwert des
//! Titels. Die Gewichte liegen als Tabelle in `vocal_model.bin`; Training, Daten und Messwerte
//! stehen in `scripts/ramp/README.md`.
//!
//! **Lieber keine Angabe als eine falsche:** Klingt es schon vor dem Einsatz halb nach Gesang,
//! beginnt der Titel sofort mit Gesang oder liegt der Einsatz nach [`MAX_ONSET_S`], gibt es kein
//! Ergebnis. Die Oberfläche kennzeichnet den Wert immer als geschätzt. Gesprochenes über Musik
//! und Instrumente, die wie Gesang klingen, bleiben schwierig. Läuft offline in der Analyse
//! (Hintergrund-Thread), nie im Audio- oder UI-Thread.

use realfft::RealFftPlanner;

/// So viele Sekunden ab Dateianfang gehen in die Messung ein (wie im Training).
const SEARCH_SECONDS: f64 = 150.0;
/// Spätester Einsatz, der angezeigt wird; spätere Treffer sind meist übersehener früherer Gesang.
pub const MAX_ONSET_S: f64 = 45.0;
/// Früher Gesang ist keine Ramp.
const MIN_ONSET_S: f64 = 1.0;
/// Unter dieser Dateirate fehlt das obere Band.
const MIN_RATE: u32 = 16_000;
/// Leiser als das (dBFS, Spitze) gilt der Titel als still.
const QUIET: f32 = 0.003;

const BANDS: usize = 32;
const INPUTS: usize = BANDS * 6;
const HIDDEN: usize = 48;
const NETS: usize = 3;
/// Messpunkte je Schritt des Netzes (20 ms mal 10 = 0,2 s).
const STEP: usize = 10;
const STEP_S: f64 = 0.2;
/// Halbe Breite der beiden Umgebungen in Messpunkten (je 20 ms).
const AROUND: [usize; 2] = [25, 75];

/// Ab hier gilt ein Schritt als Gesang …
const HIGH: f32 = 0.7;
/// … wenn auch die nächsten [`HOLD`] Schritte im Mittel darüber liegen …
const LOW: f32 = 0.5;
const HOLD: usize = 10;
/// … und die lautesten 10 % der 20 s davor im Mittel darunter.
const CLEAR: f32 = 0.4;

static MODEL: &[u8] = include_bytes!("vocal_model.bin");
const MODEL_BYTES: usize = 8 * INPUTS + NETS * (4 + 2 * INPUTS * HIDDEN + 8 * HIDDEN + 4);
const _: () = assert!(include_bytes!("vocal_model.bin").len() == MODEL_BYTES);

/// Warum es keine Schätzung gibt (für Protokoll und Auswertung).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VocalSkip {
    /// Dateirate unter [`MIN_RATE`].
    LowRate,
    /// Der Titel ist still.
    Quiet,
    /// Nirgends ein deutlicher, anhaltender Anstieg.
    NoRise,
    /// Gesang ab der ersten Sekunde.
    FromStart,
    /// Schon vor dem Einsatz klingt es halb nach Gesang.
    Unclear,
    /// Einsatz nach [`MAX_ONSET_S`].
    TooLate,
}

impl VocalSkip {
    pub fn code(self) -> &'static str {
        match self {
            Self::LowRate => "low_rate",
            Self::Quiet => "quiet",
            Self::NoRise => "no_rise",
            Self::FromStart => "from_start",
            Self::Unclear => "unclear",
            Self::TooLate => "too_late",
        }
    }
}

/// Sekunde des ersten Gesangseinsatzes ab Dateianfang, `None`, wenn keiner sicher erkennbar ist.
pub fn detect_vocal_start(left: &[f32], right: &[f32], rate: u32) -> Option<f64> {
    estimate_vocal_start(left, right, rate).ok()
}

/// Vorschlag zum Übernehmen im Editor: die sichere Schätzung oder, wo [`detect_vocal_start`]
/// schweigt, die erste deutliche Stelle, die nach Gesang klingt (`sure = false`). Kann daneben
/// liegen; der Mensch hört gegen und übernimmt oder setzt selbst.
pub fn suggest_vocal_start(left: &[f32], right: &[f32], rate: u32) -> Option<(f64, bool)> {
    let p = probabilities(left, right, rate).ok()?;
    match onset(&p) {
        Ok(t) if t <= MAX_ONSET_S => Some((t, true)),
        Ok(t) | Err((VocalSkip::Unclear | VocalSkip::TooLate, Some(t))) => Some((t, false)),
        Err(_) => None,
    }
}

fn probabilities(left: &[f32], right: &[f32], rate: u32) -> Result<Vec<f32>, VocalSkip> {
    if rate < MIN_RATE {
        return Err(VocalSkip::LowRate);
    }
    let n = left
        .len()
        .min(right.len())
        .min((SEARCH_SECONDS * f64::from(rate)) as usize);
    let mono: Vec<f32> = left[..n]
        .iter()
        .zip(&right[..n])
        .map(|(l, r)| 0.5 * (l + r))
        .collect();
    if mono.iter().all(|x| x.abs() < QUIET) {
        return Err(VocalSkip::Quiet);
    }
    Ok(vocal_probability(&mono, rate))
}

/// Wie [`detect_vocal_start`], mit dem Grund, wenn es keine Schätzung gibt.
pub fn estimate_vocal_start(left: &[f32], right: &[f32], rate: u32) -> Result<f64, VocalSkip> {
    let t = onset(&probabilities(left, right, rate)?).map_err(|(why, _)| why)?;
    if t > MAX_ONSET_S {
        return Err(VocalSkip::TooLate);
    }
    Ok(t)
}

/// Erster sicherer Einsatz in einer Folge von Wahrscheinlichkeiten (je 0,2 s).
fn onset(p: &[f32]) -> Result<f64, (VocalSkip, Option<f64>)> {
    let mean = |x: &[f32]| x.iter().sum::<f32>() / x.len().max(1) as f32;
    let k = (0..p.len().saturating_sub(HOLD))
        .find(|&k| p[k] > HIGH && mean(&p[k..k + HOLD]) > LOW)
        .ok_or((VocalSkip::NoRise, None))?;
    let t = k as f64 * STEP_S;
    if t < MIN_ONSET_S {
        return Err((VocalSkip::FromStart, None));
    }
    let mut before = p[k.saturating_sub(100)..k.saturating_sub(4)].to_vec();
    before.sort_by(|a, b| b.total_cmp(a));
    before.truncate((before.len() / 10).max(1));
    if before.is_empty() || mean(&before) <= CLEAR {
        Ok(t)
    } else {
        Err((VocalSkip::Unclear, Some(t)))
    }
}

/// Pegel je Mel-Band (dB) alle 20 ms.
fn band_levels(x: &[f32], rate: u32) -> Vec<[f32; BANDS]> {
    let rate_f = f64::from(rate);
    // 2048 Samples bei 44,1 kHz; bei anderer Rate dieselbe Dauer.
    let size = ((rate_f * 2048.0 / 44_100.0 / 2.0).round() as usize * 2).max(64);
    let hop = ((rate_f * 0.02).round() as usize).max(1);
    let fft = RealFftPlanner::<f32>::new().plan_fft_forward(size);
    let window: Vec<f32> = (0..size)
        .map(|i| (0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / size as f64).cos()) as f32)
        .collect();
    let mel = |f: f64| 2595.0 * (1.0 + f / 700.0).log10();
    let (lo, hi) = (mel(100.0), mel(8_000.0));
    let edge = |i: usize| {
        let m = lo + (hi - lo) * i as f64 / (BANDS + 1) as f64;
        700.0 * (10f64.powf(m / 2595.0) - 1.0)
    };
    // Dreiecke je Band: erster Bin und Gewichte (Summe 1).
    let bands: Vec<(usize, Vec<f32>)> = (0..BANDS)
        .map(|b| {
            let (a, c, d) = (edge(b), edge(b + 1), edge(b + 2));
            let all: Vec<f64> = (0..=size / 2)
                .map(|i| {
                    let f = i as f64 * rate_f / size as f64;
                    ((f - a) / (c - a)).min((d - f) / (d - c)).max(0.0)
                })
                .collect();
            let sum: f64 = all.iter().sum::<f64>().max(1e-12);
            let first = all.iter().position(|w| *w > 0.0).unwrap_or(0);
            let w = all[first..]
                .iter()
                .take_while(|w| **w > 0.0)
                .map(|w| (w / sum) as f32)
                .collect();
            (first, w)
        })
        .collect();
    let scale = (2048.0 / size as f32).powi(2);
    let (mut buf, mut spec) = (fft.make_input_vec(), fft.make_output_vec());
    let mut out = Vec::with_capacity(x.len() / hop + 1);
    for frame in x.windows(size).step_by(hop) {
        for ((b, s), w) in buf.iter_mut().zip(frame).zip(&window) {
            *b = s * w;
        }
        if fft.process(&mut buf, &mut spec).is_err() {
            break;
        }
        let mut row = [0.0f32; BANDS];
        for (r, (first, w)) in row.iter_mut().zip(&bands) {
            let e: f32 = spec[*first..]
                .iter()
                .zip(w)
                .map(|(c, w)| c.norm_sqr() * w)
                .sum();
            *r = 10.0 * (e * scale + 1e-7).log10();
        }
        out.push(row);
    }
    out
}

/// Wahrscheinlichkeit für Gesang, ein Wert je 0,2 s.
fn vocal_probability(mono: &[f32], rate: u32) -> Vec<f32> {
    let levels = band_levels(mono, rate);
    let n = levels.len();
    if n == 0 {
        return Vec::new();
    }
    // Bezug: mittlerer Pegel je Band über alles, was nicht still ist.
    let loud: Vec<f32> = levels
        .iter()
        .map(|r| r.iter().sum::<f32>() / BANDS as f32)
        .collect();
    let top = loud.iter().copied().fold(f32::MIN, f32::max);
    let mut mean = [0.0f64; BANDS];
    let mut count = 0.0f64;
    for (row, _) in levels.iter().zip(&loud).filter(|(_, l)| **l > top - 50.0) {
        count += 1.0;
        for (m, v) in mean.iter_mut().zip(row) {
            *m += f64::from(*v);
        }
    }
    mean.iter_mut().for_each(|m| *m /= count.max(1.0));
    // Laufende Summen von Wert, Quadrat und Änderung je Band.
    let mut sums = vec![[[0.0f64; 3]; BANDS]; n + 1];
    for i in 0..n {
        for b in 0..BANDS {
            let v = f64::from(levels[i][b]) - mean[b];
            let d = f64::from((levels[i][b] - levels[i.saturating_sub(1)][b]).abs());
            let s = sums[i][b];
            sums[i + 1][b] = [s[0] + v, s[1] + v * v, s[2] + d];
        }
    }
    let model = Model::read();
    (0..n)
        .step_by(STEP)
        .map(|t| {
            let mut x = [0.0f32; INPUTS];
            for (j, w) in AROUND.iter().enumerate() {
                let (a, b) = (t.saturating_sub(*w), (t + w + 1).min(n));
                let k = (b - a) as f64;
                for (c, (end, start)) in sums[b].iter().zip(&sums[a]).enumerate() {
                    let [v, q, d] = [0, 1, 2].map(|i| (end[i] - start[i]) / k);
                    let at = j * 3 * BANDS + c;
                    x[at] = v as f32;
                    x[at + BANDS] = (q - v * v).max(0.0).sqrt() as f32;
                    x[at + 2 * BANDS] = d as f32;
                }
            }
            model.run(&x)
        })
        .collect()
}

struct Net {
    /// Eingang mal verdeckte Schicht, zeilenweise je Eingang.
    w: Vec<f32>,
    b: Vec<f32>,
    v: Vec<f32>,
    c: f32,
}

struct Model {
    mean: Vec<f32>,
    dev: Vec<f32>,
    nets: Vec<Net>,
}

impl Model {
    fn read() -> Self {
        let mut rest = MODEL;
        let mut take = |n: usize| {
            let (a, b) = rest.split_at(n);
            rest = b;
            a
        };
        let floats = |b: &[u8]| -> Vec<f32> {
            b.as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect()
        };
        let mean = floats(take(4 * INPUTS));
        let dev = floats(take(4 * INPUTS));
        let nets = (0..NETS)
            .map(|_| {
                let scale = floats(take(4))[0];
                Net {
                    w: take(2 * INPUTS * HIDDEN)
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| f32::from(i16::from_le_bytes(*c)) * scale)
                        .collect(),
                    b: floats(take(4 * HIDDEN)),
                    v: floats(take(4 * HIDDEN)),
                    c: floats(take(4))[0],
                }
            })
            .collect();
        Self { mean, dev, nets }
    }

    fn run(&self, x: &[f32; INPUTS]) -> f32 {
        let mut sum = 0.0;
        for net in &self.nets {
            let mut h = [0.0f32; HIDDEN];
            h.copy_from_slice(&net.b);
            for (i, row) in net.w.as_chunks::<HIDDEN>().0.iter().enumerate() {
                let z = (x[i] - self.mean[i]) / self.dev[i];
                for (h, w) in h.iter_mut().zip(row) {
                    *h += z * w;
                }
            }
            let y: f32 = h.iter().zip(&net.v).map(|(h, v)| h.max(0.0) * v).sum();
            sum += 1.0 / (1.0 + (-(y + net.c)).exp());
        }
        sum / self.nets.len() as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44_100;

    /// Das Signal der Python-Referenz: Bass, ab 6 s eine Stimme aus Obertönen.
    fn reference(rate: u32) -> Vec<f32> {
        let r = f64::from(rate);
        let tau = std::f64::consts::TAU;
        let mut phase = 0.0f64;
        (0..(12.0 * r) as usize)
            .map(|i| {
                let t = i as f64 / r;
                phase += tau * (220.0 + 6.0 * (tau * 5.0 * t).sin()) / r;
                let h: f64 = (1..=12)
                    .map(|k| (f64::from(k) * phase).sin() / f64::from(k))
                    .sum();
                let v = 0.2 * h * (0.5 + 0.5 * (tau * 3.0 * t).sin()).powi(2);
                (0.2 * (tau * 55.0 * t).sin() + if t >= 6.0 { v } else { 0.0 }) as f32
            })
            .collect()
    }

    /// Rechnet Rust dasselbe wie das Training (`scripts/ramp/export.py`)?
    #[test]
    fn matches_the_reference_from_training() {
        let p = vocal_probability(&reference(RATE), RATE);
        let want = [
            (0, 0.0),
            (10, 0.0),
            (20, 0.0),
            (29, 0.0),
            (32, 0.749),
            (40, 0.0344),
            (59, 0.0366),
        ];
        for (i, w) in want {
            assert!((p[i] - w).abs() < 0.02, "Schritt {i}: {} statt {w}", p[i]);
        }
    }

    /// Dieselbe Musik bei 48 kHz ergibt fast dasselbe Urteil.
    #[test]
    fn the_sample_rate_does_not_matter() {
        let a = vocal_probability(&reference(44_100), 44_100);
        let b = vocal_probability(&reference(48_000), 48_000);
        let diff = a.iter().zip(&b).map(|(a, b)| (a - b).abs()).sum::<f32>() / a.len() as f32;
        assert!(diff < 0.05, "im Mittel {diff}");
    }

    #[test]
    fn onset_needs_a_clear_and_lasting_rise() {
        let p = |parts: &[(usize, f32)]| -> Vec<f32> {
            parts.iter().flat_map(|&(n, v)| vec![v; n]).collect()
        };
        assert_eq!(onset(&p(&[(60, 0.1), (40, 0.9)])), Ok(12.0));
        // Kurzer Ausreißer zählt nicht.
        assert_eq!(
            onset(&p(&[(60, 0.1), (2, 0.9), (60, 0.1)])),
            Err((VocalSkip::NoRise, None))
        );
        // Davor schon halb Gesang: unsicher, also keine Angabe.
        assert_eq!(
            onset(&p(&[(60, 0.6), (40, 0.9)])),
            Err((VocalSkip::Unclear, Some(12.0)))
        );
        // Gesang von Anfang an ist keine Ramp.
        assert_eq!(
            onset(&p(&[(2, 0.1), (60, 0.9)])),
            Err((VocalSkip::FromStart, None))
        );
        assert_eq!(onset(&p(&[(100, 0.1)])), Err((VocalSkip::NoRise, None)));
        assert_eq!(onset(&[]), Err((VocalSkip::NoRise, None)));
    }

    #[test]
    fn silence_short_files_and_low_rates_give_nothing() {
        let quiet = [0.0; 88_200];
        assert_eq!(detect_vocal_start(&quiet, &quiet, RATE), None);
        assert_eq!(detect_vocal_start(&[0.1; 100], &[0.1; 100], RATE), None);
        let x = reference(8_000);
        assert_eq!(detect_vocal_start(&x, &x, 8_000), None);
    }
}
