//! Dateien lesen und messen (Control-Thread): Stereo-Puffer in Engine-Rate, Lautheit.

use std::path::Path;

use woa_engine::decode::{MAX_RATE, MIN_RATE, decode_file, is_readable, resample_linear};
use woa_engine::loudness::integrated_lufs;
use woa_engine::pace;

/// Fertig dekodiertes Stereo in Mixer-Rate, beide Kanäle gleich lang.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stereo {
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

impl Stereo {
    pub fn frames(&self) -> usize {
        self.left.len().min(self.right.len())
    }

    /// Ende des Hörbaren zwischen `start` und `end`: der Frame nach dem letzten Sample über
    /// [`SILENCE`]. Stille am Ende (z. B. hinter einem Jingle) zählt nicht (#324).
    pub fn audible_end(&self, start: usize, end: usize) -> usize {
        let end = end.min(self.frames());
        let start = start.min(end);
        (start..end)
            .rev()
            .find(|&i| self.left[i].abs() > SILENCE || self.right[i].abs() > SILENCE)
            .map_or(start, |i| i + 1)
    }
}

/// Unter diesem Betrag gilt ein Sample als still (−50 dBFS).
pub const SILENCE: f32 = 0.003_162_278;

/// Formate, die der Sendeablauf lesen kann (wie die Engine, `woa_engine::decode::EXTENSIONS`).
pub fn is_supported(path: &Path) -> bool {
    is_readable(path)
}

thread_local! {
    static LOADS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Dieser Thread wartet auf Helfer, die für ihn lesen: zählt wie selbst gelesen.
pub(crate) fn note_load() {
    LOADS.with(|n| n.set(n.get() + 1));
}

/// So viele Dateien hat dieser Thread selbst gelesen. Der Control-Thread soll das im Betrieb
/// nur bei winzigen Jingles tun: Solange er liest, warten alle Tasten (Moderator 22.12.2026).
pub fn loads_on_this_thread() -> u64 {
    LOADS.with(std::cell::Cell::get)
}

/// Dateiname ohne Ordner (Meldungen und Telemetrie tragen nie den vollen Pfad).
fn short_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| "?".into(), |n| n.to_string_lossy().into_owned())
}

/// Fehlermeldung für eine Datei, die nicht gelesen werden kann.
pub fn unsupported(path: &Path) -> String {
    format!(
        "{}: nicht lesbar, nur {}",
        short_name(path),
        woa_engine::decode::FILTER_NAME
    )
}

/// Liest jede lesbare Audiodatei als Stereo in `rate` (mono wird verdoppelt, mehr als zwei
/// Kanäle: die ersten beiden; Rate linear umgerechnet). Nie im Audio-Thread aufrufen.
///
/// Zählt je Thread mit ([`loads_on_this_thread`]).
///
/// Scheitert das Laden, steht der Grund in der Meldung („Name.mp3: Grund“) und im Log
/// (`track decode failed` mit Endung, Größe und Fehlertext, ohne Pfad; #599).
#[tracing::instrument(level = "info", skip_all, name = "audio_load")]
pub fn load_stereo(path: &Path, rate: u32) -> Result<Stereo, String> {
    note_load();
    load_stereo_inner(path, rate).inspect_err(|e| {
        let ext = path
            .extension()
            .map_or_else(String::new, |x| x.to_string_lossy().to_ascii_lowercase());
        let bytes = std::fs::metadata(path).ok().map(|m| m.len());
        tracing::warn!(art = "radio.decode_failed", ext = %ext, bytes = ?bytes, error = %e, "track decode failed");
    })
}

fn load_stereo_inner(path: &Path, rate: u32) -> Result<Stereo, String> {
    if !is_supported(path) {
        return Err(unsupported(path));
    }
    if !(MIN_RATE..=MAX_RATE).contains(&rate) {
        return Err(format!("{}: Abtastrate außerhalb", short_name(path)));
    }
    let d = decode_file(path).map_err(|e| format!("{}: {e}", short_name(path)))?;
    let from = d.rate;
    // Speicher sparen (Review 22.12.2026): Datei verbrauchen, umrechnen und das Original gleich
    // freigeben. Beide Kanäle zugleich: Darauf wartet jemand (Moderator 22.12.2026).
    let (left, right) = d.into_stereo();
    if from == rate || left.is_empty() {
        return Ok(Stereo { left, right });
    }
    if left.len() > LONG_FRAMES {
        // Langer Mix: nacheinander, sonst lägen vier große Puffer zugleich im Speicher.
        let l = resample(&left, from, rate);
        drop(left);
        let right = resample(&right, from, rate);
        return Ok(Stereo { left: l, right });
    }
    let (left, right) = both(
        move || resample(&left, from, rate),
        move || resample(&right, from, rate),
    );
    Ok(Stereo { left, right })
}

/// Ab hier (rund 10 Minuten) zählt beim Umrechnen der Speicher mehr als die Zeit.
const LONG_FRAMES: usize = 48_000 * 600;

/// Rechnet `a` und `b` gleichzeitig (`a` in einem Helfer). Ein Absturz in `a` geht an den
/// Aufrufer weiter, wie ohne Helfer. Lädt der Thread nur auf Vorrat ([`pace`]), nacheinander.
fn both<A: Send, B>(a: impl FnOnce() -> A + Send, b: impl FnOnce() -> B) -> (A, B) {
    if pace::is_relaxed() {
        let a = a();
        pace::step();
        let b = b();
        pace::step();
        return (a, b);
    }
    std::thread::scope(|sc| {
        let a = sc.spawn(a);
        let b = b();
        match a.join() {
            Ok(a) => (a, b),
            Err(e) => std::panic::resume_unwind(e),
        }
    })
}

/// Linear von `from` auf `to` Hz.
pub fn resample(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    resample_linear(x, from, to)
}

/// Messwerte eines Titels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    pub lufs: Option<f64>,
    pub peak_db: Option<f64>,
    pub seconds: f64,
    /// Cue-Vorschlag aus der Stille vorn und hinten (Paket 25). Gilt nur für Titel ohne
    /// eigene Cue-Punkte; von Hand gesetzte haben Vorrang.
    pub auto_cues: crate::cues::Cues,
    /// Geschätzter erster Gesangseinsatz in Sekunden (#299), `None` = keiner erkennbar.
    pub vocal: Option<f64>,
    /// Warum es keinen Gesangseinsatz gibt (für das Protokoll).
    pub vocal_skip: Option<woa_dsp::analysis::vocal::VocalSkip>,
}

/// Misst integrierte Lautheit, Spitze und Länge und schlägt Cue-Punkte vor.
pub fn measure(s: &Stereo, rate: u32) -> Measured {
    let level = || {
        let peak = s
            .left
            .iter()
            .chain(&s.right)
            .fold(0.0f32, |m, v| m.max(v.abs()));
        (peak, integrated_lufs(&s.left, &s.right, rate))
    };
    let vocal = || woa_dsp::analysis::vocal::estimate_vocal_start(&s.left, &s.right, rate);
    let ((peak, lufs), (vocal, auto_cues)) = both(level, || {
        both(vocal, || suggest_cues(&s.left, &s.right, rate))
    });
    Measured {
        lufs,
        peak_db: (peak > 0.0).then(|| 20.0 * f64::from(peak).log10()),
        seconds: s.frames() as f64 / f64::from(rate.max(1)),
        auto_cues,
        vocal: vocal.ok(),
        vocal_skip: vocal.err(),
    }
}

/// Rate für Messungen außerhalb des Mixers (Cue-Editor), so fein wie im Sendeablauf.
pub const ESTIMATE_RATE: u32 = 48_000;

/// Cue-Vorschlag für einen Titel (Stille vorn und hinten, Beginn des Ausklangs).
pub fn suggest_cues(left: &[f32], right: &[f32], rate: u32) -> crate::cues::Cues {
    let a = woa_dsp::analysis::track::suggest_cues(left, right, rate);
    crate::cues::Cues {
        cue_in: a.cue_in,
        cue_out: a.cue_out,
        fade_out: a.fade_out,
        ..crate::cues::Cues::default()
    }
}

/// Liest und misst eine Datei (für den Hintergrund-Thread beim Hinzufügen).
pub fn measure_file(path: &Path, rate: u32) -> Result<Measured, String> {
    load_stereo(path, rate).map(|s| measure(&s, rate))
}

/// Kennung des Dateistands (Größe und Änderungszeit), damit eine gecachte Messung
/// nach einer Änderung der Datei nicht mehr gilt.
pub fn file_stamp(path: &Path) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    Some(format!("{}-{mtime}", m.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_mono_int_wav_as_stereo_and_resamples() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 24_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&p, spec).unwrap();
        for _ in 0..240 {
            w.write_sample(16_384i16).unwrap();
        }
        w.finalize().unwrap();
        let s = load_stereo(&p, 24_000).unwrap();
        assert_eq!(s.frames(), 240);
        assert!((s.left[3] - 0.5).abs() < 1e-6 && s.left == s.right);
        assert_eq!(load_stereo(&p, 48_000).unwrap().frames(), 480);
        assert!(file_stamp(&p).is_some());
        let e = load_stereo(&tmp.path().join("x.opus"), 48_000).unwrap_err();
        assert!(e.contains("MP3"), "{e}");
        assert!(e.starts_with("x.opus: "), "kein voller Pfad: {e}");
    }

    #[test]
    fn broken_file_reports_name_and_reason_without_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("kaputt.mp3");
        std::fs::write(&p, b"kein mp3").unwrap();
        let e = load_stereo(&p, 48_000).unwrap_err();
        assert!(e.starts_with("kaputt.mp3: "), "{e}");
        assert!(!e.contains(tmp.path().to_str().unwrap()), "{e}");
    }

    #[test]
    fn reads_mp3_and_flac_as_stereo_in_mixer_rate() {
        let tmp = tempfile::tempdir().unwrap();
        let l: Vec<f32> = (0..44_100)
            .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / 44_100.0).sin())
            .collect();
        let r: Vec<f32> = l.iter().map(|v| v * 0.5).collect();
        for ext in ["flac", "mp3"] {
            let p = tmp.path().join(format!("t.{ext}"));
            woa_engine::export::export_stereo(&p, &l, &r, 44_100).unwrap();
            assert!(is_supported(&p));
            let s = load_stereo(&p, 48_000).unwrap();
            assert!(
                s.frames().abs_diff(48_000) <= 2_700,
                "{ext}: {}",
                s.frames()
            );
            let m = measure(&s, 48_000);
            // Sinus -6 dBFS Spitze; MP3 darf leicht überschwingen.
            let peak = m.peak_db.unwrap();
            assert!((peak + 6.0).abs() < 0.5, "{ext}: {peak}");
        }
    }
}
