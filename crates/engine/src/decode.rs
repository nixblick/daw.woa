//! Audiodateien lesen (WAV, FLAC, MP3, MP2, OGG/Vorbis, M4A/AAC/ALAC, AIFF, CAF) – nur im Control- oder Hintergrund-Thread, nie im
//! Audio-Thread. Ergebnis: interleavte f32-Samples in Dateirate; Umrechnen auf die
//! Projektrate macht [`resample_linear`].

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::well_known::{CODEC_ID_MP1, CODEC_ID_MP2, CODEC_ID_MP3};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::probe::{Probe, ProbeOptions};
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::Duration;

/// Kleinste und größte Dateirate, die gelesen wird.
pub const MIN_RATE: u32 = 8_000;
pub const MAX_RATE: u32 = 384_000;
/// Längste Datei, die gelesen wird (Speicherschutz).
pub const MAX_SECONDS: u64 = 6 * 3600;
/// Höchste Kanalzahl, die gelesen wird.
pub const MAX_CHANNELS: usize = 8;
/// Feste Obergrenze aller dekodierten Samples (alle Kanäle), unabhängig von Angaben aus der
/// Datei: 6 Stunden Stereo bei 48 kHz, gut 8 GB als f32. Gegen präparierte Dateien, deren
/// Kopf harmlos aussieht und deren Pakete dann mehr liefern.
pub const MAX_SAMPLES: usize = 6 * 3600 * 48_000 * 2;

/// Endungen, die WOA lesen kann (klein geschrieben; Vergleich ohne Rücksicht auf die
/// Schreibweise). Opus fehlt: symphonia hat keinen Opus-Decoder.
pub const EXTENSIONS: [&str; 13] = [
    "wav", "flac", "mp3", "mp2", "ogg", "oga", "m4a", "mp4", "aac", "aif", "aiff", "aifc", "caf",
];

/// Filtertext für Dateidialoge.
pub const FILTER_NAME: &str = "Audio (MP3, FLAC, WAV, OGG, M4A, AAC, AIFF, CAF, MP2)";

/// Endungen für Dateidialoge: jede klein und groß (GTK filtert nach Schreibweise).
pub fn dialog_extensions() -> Vec<String> {
    EXTENSIONS
        .iter()
        .flat_map(|e| [(*e).to_owned(), e.to_ascii_uppercase()])
        .collect()
}

/// Kann WOA diese Datei (nach Endung) lesen?
pub fn is_readable(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Dekodierte Datei: interleavte Samples in Dateirate.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Decoded {
    pub samples: Vec<f32>,
    pub channels: usize,
    pub rate: u32,
}

impl Decoded {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }

    /// Mittelwert aller Kanäle.
    pub fn mono(&self) -> Vec<f32> {
        let ch = self.channels.max(1);
        self.samples
            .chunks_exact(ch)
            .map(|f| f.iter().sum::<f32>() / ch as f32)
            .collect()
    }

    /// Wie [`Self::stereo`], aber verbraucht die Datei: Der linke Kanal entsteht im Speicher
    /// der interleavten Samples. Spitze etwa 1,5-mal die Datei statt doppelt (lange
    /// Hintergrundmusik auf einem Notebook mit wenig RAM).
    pub fn into_stereo(self) -> (Vec<f32>, Vec<f32>) {
        let ch = self.channels.max(1);
        let n = self.frames();
        let mut s = self.samples;
        let right: Vec<f32> = if ch > 1 {
            s.chunks_exact(ch).map(|f| f[1]).collect()
        } else {
            s.clone()
        };
        if ch > 1 {
            for i in 0..n {
                s[i] = s[i * ch];
            }
        }
        s.truncate(n);
        s.shrink_to_fit();
        (s, right)
    }

    /// Links/rechts (mono wird verdoppelt, mehr als zwei Kanäle: die ersten beiden).
    pub fn stereo(&self) -> (Vec<f32>, Vec<f32>) {
        let ch = self.channels.max(1);
        let mut l = Vec::with_capacity(self.frames());
        let mut r = Vec::with_capacity(self.frames());
        for f in self.samples.chunks_exact(ch) {
            l.push(f[0]);
            r.push(if ch > 1 { f[1] } else { f[0] });
        }
        (l, r)
    }
}

/// Befund einer Datei beim letzten Lesen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Damage {
    /// Gelesen, aber mit so vielen fehlerhaften Stellen (Frames).
    Damaged(u64),
    /// Nicht lesbar, mit Grund (ohne Pfad).
    Unreadable(String),
}

impl Damage {
    /// Klartext für Protokoll und Tooltip.
    pub fn text(&self, name: &str) -> String {
        match self {
            Self::Damaged(n) => format!(
                "Datei „{name}“ ist beschädigt ({n} fehlerhafte Stellen), spielt aber. \
                 Tipp: neu exportieren."
            ),
            Self::Unreadable(why) => {
                format!("Datei „{name}“ ist nicht lesbar ({why}). Tipp: neu exportieren.")
            }
        }
    }
}

/// Obergrenze der gemerkten Befunde.
const MAX_DAMAGE: usize = 10_000;

fn damage_map() -> &'static Mutex<HashMap<PathBuf, Damage>> {
    static M: std::sync::OnceLock<Mutex<HashMap<PathBuf, Damage>>> = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

/// Befund zu `path` aus dem letzten Lesen, `None` bei heiler oder noch nicht gelesener Datei.
pub fn damage(path: &Path) -> Option<Damage> {
    damage_map().lock().ok()?.get(path).cloned()
}

fn note_damage(path: &Path, d: Option<Damage>) {
    let Ok(mut m) = damage_map().lock() else {
        return;
    };
    let Some(d) = d else {
        m.remove(path);
        return;
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Nur lokal: Pfad und Name gehen nie in den Upload (`woa_telemetry::upload_filter`).
    if m.get(path) != Some(&d) {
        tracing::warn!(
            target: woa_telemetry::LOCAL_TARGET,
            datei = %path.display(),
            "{}",
            d.text(&name)
        );
    }
    if m.len() < MAX_DAMAGE || m.contains_key(path) {
        m.insert(path.to_path_buf(), d);
    }
}

thread_local! {
    static DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Wie oft dieser Thread [`decode_file`] aufgerufen hat (für Tests: „hier wird nicht dekodiert“).
pub fn decodes_on_this_thread() -> u64 {
    DECODES.with(std::cell::Cell::get)
}

/// Liest WAV (hound), FLAC oder MP3 (symphonia). Fehlertext ohne Pfad. Beschädigte oder
/// unlesbare Dateien landen mit Klartext im lokalen Protokoll und in [`damage`].
#[tracing::instrument(level = "info", skip_all, name = "decode_file")]
pub fn decode_file(path: &Path) -> Result<Decoded, String> {
    DECODES.with(|n| n.set(n.get() + 1));
    woa_telemetry::take_decoder_faults();
    let r = decode_inner(path);
    match &r {
        Ok((_, 0)) => note_damage(path, None),
        Ok((_, n)) => note_damage(path, Some(Damage::Damaged(*n))),
        Err(e) => note_damage(path, Some(Damage::Unreadable(e.clone()))),
    }
    r.map(|(d, _)| d)
}

/// Dekodiert und zählt fehlerhafte Frames (verworfene Pakete plus Warnungen des Dekoders).
fn decode_inner(path: &Path) -> Result<(Decoded, u64), String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let d = match ext.as_str() {
        "wav" => (decode_wav(path)?, 0),
        e if EXTENSIONS.contains(&e) => decode_symphonia(path, &ext)?,
        _ => return Err(format!("nicht lesbar, nur {FILTER_NAME}")),
    };
    if !(MIN_RATE..=MAX_RATE).contains(&d.0.rate) {
        return Err("Abtastrate außerhalb".into());
    }
    Ok((d.0, d.1 + woa_telemetry::take_decoder_faults()))
}

fn check_len(frames: u64, rate: u32) -> Result<(), String> {
    if rate > 0 && frames / u64::from(rate) > MAX_SECONDS {
        return Err("länger als 6 Stunden".into());
    }
    Ok(())
}

/// Rate und Kanalzahl vor dem Dekodieren und für jeden Puffer prüfen.
fn check_format(rate: u32, channels: usize) -> Result<(), String> {
    if !(MIN_RATE..=MAX_RATE).contains(&rate) {
        return Err("Abtastrate außerhalb".into());
    }
    if !(1..=MAX_CHANNELS).contains(&channels) {
        return Err(format!("{channels} Kanäle (höchstens {MAX_CHANNELS})"));
    }
    Ok(())
}

/// Passen `more` weitere Samples noch unter [`MAX_SAMPLES`]?
fn check_total(have: usize, more: usize) -> Result<(), String> {
    if have.saturating_add(more) > MAX_SAMPLES {
        return Err("zu groß (Speicherschutz)".into());
    }
    Ok(())
}

fn decode_wav(path: &Path) -> Result<Decoded, String> {
    let e = |x: hound::Error| x.to_string();
    let mut reader = hound::WavReader::open(path).map_err(e)?;
    let spec = reader.spec();
    let channels = usize::from(spec.channels);
    check_format(spec.sample_rate, channels)?;
    check_len(u64::from(reader.duration()), spec.sample_rate)?;
    check_total(0, reader.len() as usize)?;
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<_, _>>()
            .map_err(e)?,
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 * scale))
                .collect::<Result<_, _>>()
                .map_err(e)?
        }
    };
    crate::pace::step();
    Ok(Decoded {
        samples,
        channels,
        rate: spec.sample_rate,
    })
}

/// Wie weit der zweite Probe nach dem ersten Frame sucht (der Standard von symphonia: 1 MiB).
const WIDE_PROBE_BYTES: u32 = 32 * 1024 * 1024;

/// Probe mit tieferer Suche, einmal gebaut.
pub(crate) fn wide_probe() -> &'static Probe {
    static P: OnceLock<Probe> = OnceLock::new();
    P.get_or_init(|| {
        let mut p = Probe::new_with_options(&ProbeOptions {
            max_probe_depth: WIDE_PROBE_BYTES,
            ..ProbeOptions::default()
        });
        symphonia::default::register_enabled_formats(&mut p);
        p
    })
}

fn decode_symphonia(path: &Path, ext: &str) -> Result<(Decoded, u64), String> {
    let e = |x: SymError| x.to_string();
    let mut hint = Hint::new();
    hint.with_extension(ext);
    let open = || -> Result<MediaSourceStream<'static>, String> {
        let file = File::open(path).map_err(|x| x.to_string())?;
        Ok(MediaSourceStream::new(
            Box::new(file),
            MediaSourceStreamOptions::default(),
        ))
    };
    let mut format = match symphonia::default::get_probe().probe(
        &hint,
        open()?,
        FormatOptions::default(),
        MetadataOptions::default(),
    ) {
        Ok(f) => f,
        // Mehr als 1 MiB Füllbytes oder Tag-Reste vor dem ersten Frame (#347): zweiter
        // Versuch mit tieferer Suche. Der Normalfall bleibt beim schnellen Probe.
        Err(SymError::Unsupported(_)) => wide_probe()
            .probe(
                &hint,
                open()?,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(e)?,
        Err(x) => return Err(e(x)),
    };
    let track = format
        .default_track(TrackType::Audio)
        .ok_or("keine Tonspur")?;
    let track_id = track.id;
    let num_frames = track.num_frames;
    let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
        return Err("keine Tonspur".into());
    };
    let rate = params.sample_rate.unwrap_or(0);
    let channels = params.channels.as_ref().map_or(0, |c| c.count());
    check_format(rate, channels)?;
    if let Some(n) = num_frames {
        check_len(n, rate)?;
    }
    // MP3 und MP2 haben keine verlässliche Länge und dürfen das Format wechseln (nach dem
    // Codec, nicht nach der Endung: auch FLAC heißt manchmal .mp3).
    let is_mpeg = matches!(params.codec, CODEC_ID_MP1 | CODEC_ID_MP2 | CODEC_ID_MP3);
    let mut asm = Assembler::new(&params, rate, channels, is_mpeg)?;
    // Frames hinter der Länge, die der Kopf nennt (oder der Reader aus den ersten Frames
    // schätzt). Wenige sind das übliche Auffüllen am Ende; kommen mehr, stimmt die Angabe nicht
    // und gilt nicht mehr. Sonst bliebe von der Datei nur der Anfang oder gar nichts (#599).
    let mut tail: Vec<Packet> = Vec::new();
    let mut length_is_wrong = false;
    loop {
        crate::pace::step();
        let mut packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(SymError::IoError(x)) if x.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(x) => return Err(e(x)),
        };
        if packet.track_id != track_id {
            continue;
        }
        if is_mpeg && length_is_wrong {
            packet.trim_end = Duration::ZERO;
        } else if is_mpeg && packet.trim_end > Duration::ZERO {
            // Müll hinter dem Ton trägt zufällige Köpfe: Nur eine Folge gleicher Frames zählt.
            if tail
                .last()
                .is_some_and(|l| frame_kind(l) != frame_kind(&packet))
            {
                for p in tail.drain(..) {
                    asm.feed(p)?;
                }
            }
            tail.push(packet);
            if tail.len() > PADDING_FRAMES {
                length_is_wrong = true;
                for mut p in tail.drain(..) {
                    p.trim_end = Duration::ZERO;
                    asm.feed(p)?;
                }
            }
            continue;
        }
        asm.feed(packet)?;
    }
    for p in tail {
        asm.feed(p)?;
    }
    asm.finish()
}

/// Version, Layer, Rate und Kanalzahl eines MPEG-Frames.
fn frame_kind(p: &Packet) -> Option<(u8, (u32, usize))> {
    Some((*p.data.get(1)?, mpeg_format(&p.data)?))
}

/// So viele Frames hinter der angegebenen Länge gelten noch als Auffüllen des Encoders (LAME
/// füllt höchstens 4095 Samples auf, das sind knapp vier Frames zu 1152, bei 576 gut sieben).
const PADDING_FRAMES: usize = 8;

/// Setzt dekodierte Pakete zusammen, auch über einen Formatwechsel in einer MP3 hinweg.
struct Assembler<'a> {
    params: &'a AudioCodecParameters,
    decoder: Box<dyn AudioDecoder>,
    is_mpeg: bool,
    /// Ein Abschnitt je Format, der letzte ist offen.
    parts: Vec<Decoded>,
    /// Frames eines möglichen neuen Formats, bis feststeht, dass es kein Zufallstreffer ist.
    other: Vec<Packet>,
    chunk: Vec<f32>,
    total: usize,
    bad: u64,
}

fn new_decoder(params: &AudioCodecParameters) -> Result<Box<dyn AudioDecoder>, String> {
    symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|x| x.to_string())
}

impl<'a> Assembler<'a> {
    fn new(
        params: &'a AudioCodecParameters,
        rate: u32,
        channels: usize,
        is_mpeg: bool,
    ) -> Result<Self, String> {
        Ok(Self {
            params,
            decoder: new_decoder(params)?,
            is_mpeg,
            parts: vec![Decoded {
                samples: Vec::new(),
                channels,
                rate,
            }],
            other: Vec::new(),
            chunk: Vec::new(),
            total: 0,
            bad: 0,
        })
    }

    fn feed(&mut self, packet: Packet) -> Result<(), String> {
        let now = self.parts.last().map(|p| (p.rate, p.channels));
        let new = mpeg_format(&packet.data).filter(|f| self.is_mpeg && Some(*f) != now);
        let Some(f) = new else {
            self.drop_other();
            return self.decode(&packet);
        };
        if self.other.last().and_then(|p| mpeg_format(&p.data)) != Some(f) {
            self.drop_other();
        }
        self.other.push(packet);
        if self.other.len() < FORMAT_CHANGE_FRAMES {
            return Ok(());
        }
        // Das neue Format bleibt. Der Decoder legt sich auf das erste fest, also ein frischer.
        check_format(f.0, f.1)?;
        if self.parts.len() >= MAX_PARTS {
            return Err("Abtastrate oder Kanalzahl wechselt ständig".into());
        }
        self.decoder = new_decoder(self.params)?;
        self.parts.push(Decoded {
            samples: Vec::new(),
            channels: f.1,
            rate: f.0,
        });
        for p in std::mem::take(&mut self.other) {
            self.decode(&p)?;
        }
        Ok(())
    }

    /// Einzelne Frames in fremdem Format sind Schaden.
    fn drop_other(&mut self) {
        self.bad += self.other.len() as u64;
        self.other.clear();
    }

    fn decode(&mut self, packet: &Packet) -> Result<(), String> {
        let Some(part) = self.parts.last_mut() else {
            return Ok(());
        };
        match self.decoder.decode(packet) {
            Ok(buf) => {
                // In anderen Formaten als MP3 wird ein Wechsel abgelehnt.
                if buf.spec().rate() != part.rate || buf.spec().channels().count() != part.channels
                {
                    return Err("Abtastrate oder Kanalzahl wechselt in der Datei".into());
                }
                check_total(self.total, buf.frames().saturating_mul(part.channels))?;
                buf.copy_to_vec_interleaved(&mut self.chunk);
                check_total(self.total, self.chunk.len())?;
                self.total += self.chunk.len();
                part.samples.extend_from_slice(&self.chunk);
            }
            // Ein kaputter Frame ist kein Abbruch (z. B. MP3 mit Fehlern).
            Err(SymError::DecodeError(_)) => self.bad += 1,
            Err(x) => return Err(x.to_string()),
        }
        check_len(part.frames() as u64, part.rate)
    }

    fn finish(mut self) -> Result<(Decoded, u64), String> {
        self.drop_other();
        let d = join_parts(self.parts)?;
        // Früher „gelesen“ mit 0 s Länge und ohne Meldung (#599).
        if d.samples.is_empty() {
            return Err("kein lesbarer Ton in der Datei".into());
        }
        Ok((d, self.bad))
    }
}

/// So viele MPEG-Frames hintereinander müssen ein neues Format tragen, bevor es gilt (ein
/// zufälliges Sync-Wort in kaputten Daten tut das nicht).
const FORMAT_CHANGE_FRAMES: usize = 4;
/// Höchstens so viele Abschnitte mit eigenem Format je Datei.
const MAX_PARTS: usize = 1_000;

/// Abtastrate und Kanalzahl aus dem Kopf eines MPEG-Audio-Frames.
fn mpeg_format(data: &[u8]) -> Option<(u32, usize)> {
    let h = data.get(..4)?;
    if h[0] != 0xff || h[1] & 0xe0 != 0xe0 {
        return None;
    }
    let base = [44_100u32, 48_000, 32_000]
        .get(usize::from((h[2] >> 2) & 3))
        .copied()?;
    let rate = match (h[1] >> 3) & 3 {
        3 => base,
        2 => base / 2,
        0 => base / 4,
        _ => return None,
    };
    Some((rate, if h[3] >> 6 == 3 { 1 } else { 2 }))
}

/// Fügt Abschnitte mit verschiedener Rate oder Kanalzahl zusammen (#599): Es gilt die Rate des
/// längsten Abschnitts und die höchste Kanalzahl; mono wird dabei auf alle Kanäle verteilt.
fn join_parts(mut parts: Vec<Decoded>) -> Result<Decoded, String> {
    if parts.len() == 1 {
        return Ok(parts.swap_remove(0));
    }
    parts.retain(|p| !p.samples.is_empty());
    let secs = |p: &Decoded| p.frames() as f64 / f64::from(p.rate.max(1));
    let Some(rate) = parts
        .iter()
        .max_by(|a, b| secs(a).total_cmp(&secs(b)))
        .map(|p| p.rate)
    else {
        return Ok(Decoded::default());
    };
    let channels = parts.iter().map(|p| p.channels).max().unwrap_or(1);
    let need: f64 = parts.iter().map(|p| secs(p) * f64::from(rate)).sum();
    check_len(need as u64, rate)?;
    check_total(need as usize * channels, 0)?;
    let mut samples = Vec::new();
    for p in parts {
        if p.rate == rate && p.channels == channels {
            samples.extend_from_slice(&p.samples);
            continue;
        }
        let lanes: Vec<Vec<f32>> = (0..p.channels)
            .map(|c| {
                let x: Vec<f32> = p
                    .samples
                    .iter()
                    .skip(c)
                    .step_by(p.channels)
                    .copied()
                    .collect();
                resample_linear(&x, p.rate, rate)
            })
            .collect();
        let frames = lanes.first().map_or(0, Vec::len);
        samples.extend(
            (0..frames * channels).map(|i| lanes[i % channels % lanes.len()][i / channels]),
        );
    }
    Ok(Decoded {
        samples,
        channels,
        rate,
    })
}

/// Linear von `from` auf `to` Hz (wie bisher bei WAV mit anderer Rate).
pub fn resample_linear(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    if x.is_empty() || from == to || to == 0 {
        return x.to_vec();
    }
    let ratio = f64::from(from) / f64::from(to);
    let n = (x.len() as f64 / ratio) as usize;
    let last = x.len() - 1;
    (0..n)
        .map(|i| {
            if i & 0xffff == 0 {
                crate::pace::step();
            }
            let p = i as f64 * ratio;
            let a = (p as usize).min(last);
            let b = (a + 1).min(last);
            let t = (p - a as f64) as f32;
            x[a] * (1.0 - t) + x[b] * t
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn into_stereo_matches_stereo() {
        for ch in [1usize, 2, 3] {
            let d = Decoded {
                samples: (0..ch * 5).map(|i| i as f32).collect(),
                channels: ch,
                rate: 44_100,
            };
            assert_eq!(d.clone().into_stereo(), d.stereo(), "{ch} Kanäle");
        }
    }

    use super::*;
    use crate::export::export_stereo;

    /// 1 s Sinus 440 Hz, links -6 dBFS, rechts halb so laut.
    fn tone(rate: u32) -> (Vec<f32>, Vec<f32>) {
        let l: Vec<f32> = (0..rate)
            .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin())
            .collect();
        let r = l.iter().map(|v| v * 0.5).collect();
        (l, r)
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn roundtrip(ext: &str, len_tol: usize, rms_tol: f32) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(format!("t.{ext}"));
        let (l, r) = tone(44_100);
        export_stereo(&p, &l, &r, 44_100).unwrap();
        assert!(is_readable(&p));
        let d = decode_file(&p).unwrap();
        assert_eq!(d.rate, 44_100);
        assert_eq!(d.channels, 2);
        let (dl, dr) = d.stereo();
        assert!(
            dl.len().abs_diff(l.len()) <= len_tol,
            "{ext}: {} statt {}",
            dl.len(),
            l.len()
        );
        assert!((rms(&dl) - rms(&l)).abs() < rms_tol, "{ext} links");
        assert!((rms(&dr) - rms(&r)).abs() < rms_tol, "{ext} rechts");
    }

    #[test]
    fn flac_roundtrip_keeps_length_and_level() {
        roundtrip("flac", 0, 1e-3);
    }

    #[test]
    fn mp3_roundtrip_keeps_length_and_level() {
        // MP3 hat Encoder-Verzögerung und Auffüllung; gapless kürzt das meiste weg.
        roundtrip("mp3", 2_400, 0.01);
    }

    #[test]
    fn mp3_and_flac_load_as_mono_in_project_rate() {
        let dir = tempfile::tempdir().unwrap();
        for ext in ["flac", "mp3"] {
            let p = dir.path().join(format!("m.{ext}"));
            let (l, r) = tone(44_100);
            export_stereo(&p, &l, &r, 44_100).unwrap();
            let m = crate::clip::load_wav_mono(&p, 48_000).unwrap();
            assert!(m.len().abs_diff(48_000) <= 2_700, "{ext}: {}", m.len());
            let want = rms(&l) * 0.75;
            assert!((rms(&m) - want).abs() < 0.01, "{ext}: {}", rms(&m));
        }
    }

    #[test]
    fn flac_with_rate_zero_in_header_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("r0.flac");
        let (l, r) = tone(44_100);
        export_stereo(&p, &l, &r, 44_100).unwrap();
        let mut b = std::fs::read(&p).unwrap();
        // STREAMINFO: Rate sind die 20 Bit ab Byte 18.
        b[18] = 0;
        b[19] = 0;
        b[20] &= 0x0f;
        std::fs::write(&p, &b).unwrap();
        assert!(decode_file(&p).is_err());
    }

    #[test]
    fn wav_with_too_many_channels_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c9.wav");
        let spec = hound::WavSpec {
            channels: 9,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&p, spec).unwrap();
        for _ in 0..9 {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
        let e = decode_file(&p).unwrap_err();
        assert!(e.contains("Kanäle"), "{e}");
    }

    #[test]
    fn wav_claiming_huge_data_is_rejected_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.wav");
        // Kopf: 8 kHz mono 8 Bit, Datenblock angeblich fast 4 GB, real 4 Byte.
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&0xffff_fff0u32.to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&8_000u32.to_le_bytes());
        b.extend_from_slice(&8_000u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&8u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&0xffff_ffd0u32.to_le_bytes());
        b.extend_from_slice(&[128; 4]);
        std::fs::write(&p, &b).unwrap();
        assert!(decode_file(&p).is_err());
    }

    #[test]
    fn format_and_total_limits() {
        assert!(check_format(0, 2).is_err());
        assert!(check_format(48_000, 0).is_err());
        assert!(check_format(48_000, MAX_CHANNELS + 1).is_err());
        assert!(check_format(48_000, 2).is_ok());
        assert!(check_total(MAX_SAMPLES - 10, 10).is_ok());
        assert!(check_total(MAX_SAMPLES - 10, 11).is_err());
        assert!(check_total(usize::MAX, 1).is_err());
    }

    #[test]
    fn unknown_extension_and_garbage_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.opus");
        std::fs::write(&p, b"nope").unwrap();
        assert!(!is_readable(&p));
        assert!(decode_file(&p).is_err());
        let p = dir.path().join("x.ogg");
        std::fs::write(&p, b"kein ogg").unwrap();
        assert!(is_readable(&p));
        assert!(decode_file(&p).is_err());
        let p = dir.path().join("x.mp3");
        std::fs::write(&p, b"kein mp3").unwrap();
        assert!(decode_file(&p).is_err());
    }

    /// ID3v2.3-Tag mit APIC-Bild der Größe `pic` Bytes (Inhalt egal, Bildtyp Cover vorne).
    fn id3v23_with_apic(pic: usize) -> Vec<u8> {
        let mut frame = vec![0u8]; // Textkodierung ISO-8859-1
        frame.extend_from_slice(b"image/jpeg\0");
        frame.push(3); // Cover vorne
        frame.push(0); // leere Beschreibung
        frame.extend(std::iter::repeat_n(0xa5u8, pic));
        let mut body = Vec::new();
        body.extend_from_slice(b"APIC");
        body.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&frame);
        let n = body.len() as u32;
        // Tag-Größe als Synchsafe-Integer (7 Bit je Byte).
        let size = [
            ((n >> 21) & 0x7f) as u8,
            ((n >> 14) & 0x7f) as u8,
            ((n >> 7) & 0x7f) as u8,
            (n & 0x7f) as u8,
        ];
        let mut tag = b"ID3\x03\x00\x00".to_vec();
        tag.extend_from_slice(&size);
        tag.extend_from_slice(&body);
        tag
    }

    /// Issue #50: MP3 mit 1,2 MB großem ID3v2.3-Tag (Cover) scheiterte im Probe.
    #[test]
    fn mp3_with_large_id3v2_cover_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("raw.mp3");
        let (l, r) = tone(44_100);
        export_stereo(&raw, &l, &r, 44_100).unwrap();
        let mut b = id3v23_with_apic(1_200_000);
        assert!(b.len() >= 500_000);
        b.extend_from_slice(&std::fs::read(&raw).unwrap());
        let p = dir.path().join("cover.mp3");
        std::fs::write(&p, &b).unwrap();
        let d = decode_file(&p).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(d.rate, 44_100);
        assert_eq!(d.channels, 2);
        let (dl, _) = d.stereo();
        assert!(dl.len().abs_diff(l.len()) <= 2_400, "{}", dl.len());
        assert!((rms(&dl) - rms(&l)).abs() < 0.01);
    }

    /// Issue #347: Tag-Reste oder Füllbytes vor dem ersten Frame (mehr als 1 MiB) ließen den
    /// Probe mit „reached probe limit“ scheitern; die Analyse (BPM) und das Laden schlugen fehl.
    #[test]
    fn mp3_with_more_than_one_mib_of_padding_before_first_frame_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("raw.mp3");
        let (l, r) = tone(44_100);
        export_stereo(&raw, &l, &r, 44_100).unwrap();
        let mut b = vec![0u8; 1_600_000];
        b.extend_from_slice(&std::fs::read(&raw).unwrap());
        let p = dir.path().join("padded.mp3");
        std::fs::write(&p, &b).unwrap();
        let d = decode_file(&p).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((d.rate, d.channels), (44_100, 2));
        let (dl, _) = d.stereo();
        assert!(dl.len().abs_diff(l.len()) <= 2_400, "{}", dl.len());
    }

    /// Mono-MP3 (der Export schreibt immer stereo).
    fn mono_mp3(x: &[f32], rate: u32) -> Vec<u8> {
        use mp3lame_encoder::{Builder, FlushNoGap, Mode, MonoPcm, max_required_buffer_size};
        let mut b = Builder::new().unwrap();
        b.set_num_channels(1).unwrap();
        b.set_sample_rate(rate).unwrap();
        b.set_mode(Mode::Mono).unwrap();
        let mut enc = b.build().unwrap();
        let mut out = Vec::with_capacity(max_required_buffer_size(x.len()) + 7_200);
        enc.encode_to_vec(MonoPcm(x), &mut out).unwrap();
        enc.flush_to_vec::<FlushNoGap>(&mut out).unwrap();
        out
    }

    /// Hängt MP3-Stücke (Rate, Kanäle, Sekunden) aneinander und liest das Ergebnis.
    fn joined_mp3(parts: &[(u32, usize, f64)]) -> Decoded {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = Vec::new();
        for (i, &(rate, ch, secs)) in parts.iter().enumerate() {
            let x: Vec<f32> = (0..(f64::from(rate) * secs) as usize)
                .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin())
                .collect();
            let p = dir.path().join(format!("{i}.mp3"));
            if ch == 2 {
                export_stereo(&p, &x, &x, rate).unwrap();
                bytes.extend(std::fs::read(&p).unwrap());
            } else {
                bytes.extend(mono_mp3(&x, rate));
            }
        }
        let p = dir.path().join("joined.mp3");
        std::fs::write(&p, &bytes).unwrap();
        decode_file(&p).unwrap_or_else(|e| panic!("{e}"))
    }

    /// #599: Beginnt eine MP3 mit einem kurzen Stück in anderer Rate, las WOA nur dieses Stück
    /// (Titel mit 0:00, startet nicht, keine Meldung); VLC spielt alles. Jetzt wird alles gelesen.
    #[test]
    fn mp3_with_rate_change_is_read_to_the_end() {
        for parts in [
            [(48_000, 2, 0.3), (44_100, 2, 4.0)],
            [(44_100, 2, 4.0), (48_000, 2, 0.3)],
            [(44_100, 1, 0.3), (44_100, 2, 4.0)],
            [(44_100, 2, 4.0), (44_100, 1, 0.3)],
        ] {
            let d = joined_mp3(&parts);
            assert_eq!((d.rate, d.channels), (44_100, 2), "{parts:?}");
            let secs = d.frames() as f64 / 44_100.0;
            assert!((secs - 4.3).abs() < 0.15, "{parts:?}: {secs} s");
            // Auch der Teil nach dem Wechsel klingt, auf beiden Kanälen.
            let (l, r) = d.stereo();
            for at in [0.15, 2.0, 4.15] {
                let i = (at * 44_100.0) as usize;
                for x in [&l, &r] {
                    let level = rms(&x[i..i + 2_205]);
                    assert!((level - 0.353).abs() < 0.05, "{parts:?} {at} s: {level}");
                }
            }
        }
    }

    /// Stellt einen leeren Frame mit Info-Kopf voran, wie ihn Encoder schreiben; `None` = die
    /// richtige Zahl der Frames.
    fn with_info_header(body: &[u8], frames: Option<u32>) -> Vec<u8> {
        let first = (0..body.len() - 4)
            .find(|&i| mpeg_format(&body[i..]).is_some())
            .unwrap();
        let starts: Vec<usize> = (first..body.len() - 4)
            .filter(|&i| {
                body[i..i + 2] == body[first..first + 2] && mpeg_format(&body[i..]).is_some()
            })
            .collect();
        let size = starts[1] - first;
        // Frames gleicher Größe (feste Bitrate, ein Byte Auffüllung) abzählen.
        let (mut at, mut count) = (first, 0u32);
        while at + 4 <= body.len() {
            count += 1;
            match (size - 2..=size + 2).find(|d| starts.contains(&(at + d))) {
                Some(d) => at += d,
                None => break,
            }
        }
        let mut out = vec![0u8; size];
        out[..4].copy_from_slice(&body[first..first + 4]);
        out[36..40].copy_from_slice(b"Info");
        out[40..44].copy_from_slice(&1u32.to_be_bytes());
        out[44..48].copy_from_slice(&frames.unwrap_or(count).to_be_bytes());
        out.extend_from_slice(&body[first..]);
        out
    }

    /// Stimmt der Kopf, kommt Müll hinter dem Ton (Tag-Reste, Bilder) nicht als Geräusch dazu.
    #[test]
    fn garbage_behind_a_correct_header_adds_no_sound() {
        let dir = tempfile::tempdir().unwrap();
        let x: Vec<f32> = (0..44_100 * 4)
            .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / 44_100.0).sin())
            .collect();
        let raw = dir.path().join("raw.mp3");
        export_stereo(&raw, &x, &x, 44_100).unwrap();
        let clean = with_info_header(&std::fs::read(&raw).unwrap(), None);
        let p = dir.path().join("t.mp3");
        std::fs::write(&p, &clean).unwrap();
        let want = decode_file(&p).unwrap().frames();
        assert!(want.abs_diff(x.len()) < 6_000, "{want}");
        for len in [50_000usize, 2_000_000] {
            let mut b = clean.clone();
            let mut s = 0x1234_5678u32;
            b.extend((0..len).map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 11) as u8
            }));
            std::fs::write(&p, &b).unwrap();
            let got = decode_file(&p).unwrap().frames();
            assert!(got.abs_diff(want) <= 1_152, "{len}: {got} statt {want}");
        }
    }

    /// #599: Der Kopf („Info“/„Xing“) nennt zu wenige Frames, oft nach einem Schnitt oder einem
    /// abgebrochenen Export. WOA schnitt dort ab: Titel mit 0:00 und ohne Meldung, VLC spielt ihn.
    #[test]
    fn mp3_with_wrong_frame_count_in_the_header_is_read_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let x: Vec<f32> = (0..44_100 * 4)
            .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / 44_100.0).sin())
            .collect();
        let raw = dir.path().join("raw.mp3");
        export_stereo(&raw, &x, &x, 44_100).unwrap();
        let body = std::fs::read(&raw).unwrap();
        for frames in [0u32, 1, 20] {
            let head = with_info_header(&body, Some(frames));
            let p = dir.path().join("kopf.mp3");
            std::fs::write(&p, &head).unwrap();
            let d = decode_file(&p).unwrap_or_else(|e| panic!("{frames}: {e}"));
            let secs = d.frames() as f64 / 44_100.0;
            assert!((secs - 4.0).abs() < 0.15, "Kopf sagt {frames}: {secs} s");
        }
    }

    /// FLAC mit Endung .mp3 bleibt lesbar (die Frames sehen am Anfang aus wie MPEG).
    #[test]
    fn flac_named_mp3_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let (l, r) = tone(44_100);
        let f = dir.path().join("t.flac");
        export_stereo(&f, &l, &r, 44_100).unwrap();
        let p = dir.path().join("t.mp3");
        std::fs::rename(&f, &p).unwrap();
        assert_eq!(decode_file(&p).unwrap().frames(), l.len());
    }

    /// #599: Datei nur aus unlesbaren Frames ist ein Fehler mit Grund, kein Titel mit 0:00.
    #[test]
    fn mp3_without_any_readable_frame_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("raw.mp3");
        let (l, r) = tone(44_100);
        export_stereo(&raw, &l, &r, 44_100).unwrap();
        let mut b = std::fs::read(&raw).unwrap();
        let mut i = 0;
        // Köpfe stehen lassen, Inhalt der Frames mit 0xff füllen (ungültige Seitendaten).
        while i + 4 <= b.len() {
            if mpeg_format(&b[i..]).is_some() {
                let kbps = [
                    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
                ][usize::from(b[i + 2] >> 4)];
                let len = 144 * kbps * 1000 / 44_100 + usize::from((b[i + 2] >> 1) & 1);
                let end = (i + len.max(4)).min(b.len());
                b[i + 4..end].fill(0xff);
                i = end;
            } else {
                i += 1;
            }
        }
        let p = dir.path().join("leer.mp3");
        std::fs::write(&p, &b).unwrap();
        assert!(decode_file(&p).is_err());
        assert!(matches!(damage(&p), Some(Damage::Unreadable(_))));
    }

    /// #599: Müll hinter den MP3-Frames (oder ein Lesefehler mitten drin) verwirft nicht das
    /// bis dahin Gelesene.
    #[test]
    fn mp3_with_garbage_tail_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("raw.mp3");
        let (l, r) = tone(44_100);
        export_stereo(&raw, &l, &r, 44_100).unwrap();
        let mut bytes = std::fs::read(&raw).unwrap();
        bytes.extend((0..50_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8));
        let p = dir.path().join("tail.mp3");
        std::fs::write(&p, &bytes).unwrap();
        let d = decode_file(&p).unwrap_or_else(|e| panic!("{e}"));
        assert!(d.frames() > 40_000, "{}", d.frames());
    }

    #[test]
    fn extensions_ignore_case() {
        for e in ["x.M4A", "x.Ogg", "x.AIFF", "x.mp3", "x.CAF"] {
            assert!(is_readable(Path::new(e)), "{e}");
        }
        assert!(!is_readable(Path::new("x.opus")));
        let d = dialog_extensions();
        assert!(d.contains(&"m4a".to_owned()) && d.contains(&"M4A".to_owned()));
    }

    /// ffmpeg vorhanden? Ohne ffmpeg werden die Formattests übersprungen (mit Meldung).
    fn has_ffmpeg() -> bool {
        let ok = std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("ffmpeg fehlt, Formattest übersprungen");
        }
        ok
    }

    fn ffmpeg(input: &[&str], input_path: Option<&Path>, args: &[&str], out: &Path) -> bool {
        let mut c = std::process::Command::new("ffmpeg");
        c.args(["-v", "error", "-y"]).args(input);
        if let Some(i) = input_path {
            c.arg("-i").arg(i);
        }
        c.args(args).arg(out).status().is_ok_and(|s| s.success())
    }

    /// Alle neuen Formate, mit ffmpeg aus dem Testton erzeugt: Länge und Pegel nach dem Lesen.
    #[test]
    fn new_formats_keep_length_and_level() {
        if !has_ffmpeg() {
            return;
        }
        let cases: [(&str, &[&str], usize, f32); 8] = [
            ("t.ogg", &["-c:a", "libvorbis", "-q:a", "6"], 0, 0.01),
            ("t.oga", &["-c:a", "libvorbis", "-f", "ogg"], 0, 0.01),
            ("t.m4a", &["-c:a", "aac", "-b:a", "192k"], 2_400, 0.01),
            ("t.aac", &["-c:a", "aac", "-b:a", "192k"], 2_400, 0.01),
            ("a.m4a", &["-c:a", "alac"], 0, 1e-3),
            ("t.aiff", &["-c:a", "pcm_s16be"], 0, 1e-3),
            ("t.caf", &["-c:a", "pcm_s16le"], 0, 1e-3),
            ("t.mp2", &["-c:a", "mp2", "-b:a", "256k"], 2_400, 0.02),
        ];
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("src.wav");
        let (l, r) = tone(44_100);
        export_stereo(&wav, &l, &r, 44_100).unwrap();
        for (name, args, len_tol, rms_tol) in cases {
            let p = dir.path().join(name);
            assert!(ffmpeg(&[], Some(&wav), args, &p), "ffmpeg {name}");
            assert!(is_readable(&p), "{name}");
            let d = decode_file(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(d.rate, 44_100, "{name}");
            assert_eq!(d.channels, 2, "{name}");
            let (dl, dr) = d.stereo();
            assert!(
                dl.len().abs_diff(l.len()) <= len_tol,
                "{name}: {} statt {}",
                dl.len(),
                l.len()
            );
            assert!(
                (rms(&dl) - rms(&l)).abs() < rms_tol,
                "{name} links {}",
                rms(&dl)
            );
            assert!(
                (rms(&dr) - rms(&r)).abs() < rms_tol,
                "{name} rechts {}",
                rms(&dr)
            );
        }
    }

    /// Speicherschutz aus #49 gilt auch für die neuen Formate: 9 Kanäle werden abgelehnt.
    #[test]
    fn new_formats_respect_channel_limit() {
        if !has_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = ["-f", "lavfi", "-i", "sine=f=440:d=0.2:r=44100"];
        let pan = "pan=FL+FR+FC+LFE+BL+BR+FLC+FRC+BC|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0|c6=c0|c7=c0|c8=c0";
        for (name, codec) in [("c9.aiff", "pcm_s16be"), ("c9.caf", "pcm_s16le")] {
            let p = dir.path().join(name);
            assert!(
                ffmpeg(&src, None, &["-af", pan, "-c:a", codec], &p),
                "ffmpeg {name}"
            );
            let e = decode_file(&p).unwrap_err();
            assert!(e.contains("Kanäle"), "{name}: {e}");
        }
    }
}
