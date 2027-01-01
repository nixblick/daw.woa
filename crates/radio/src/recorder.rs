//! Mitschnitt der Sendung in einem eigenen Thread.
//!
//! Der Audio-Thread schreibt in einen Ring, der Schreib-Thread `woa-radio-record` leert ihn und
//! schreibt WAV-Dateien. Der Control-Thread startet, beendet und fragt nur nach Meldungen: Hängt
//! die Platte, wartet allein der Schreib-Thread. Vorher schrieb der Control-Thread selbst, und
//! eine Platte, die 0,7 s brauchte, hielt jede Taste ebenso lange an (28.12.2026).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use crate::codes;

/// So lange darf die Platte hängen, ohne dass Ton fehlt (rund 8 MB bei 48 kHz).
const QUEUE_SECONDS: usize = 20;
/// Eine Mitschnitt-Datei je so vielen Sekunden (WAV-Grenze 4 GiB).
const FILE_SECONDS: u64 = 3600;
/// So oft kommt der Mitschnitt auf die Platte, dazwischen liegt er im Speicher. So viel fehlt
/// höchstens nach einem Absturz.
const FLUSH_SECONDS: u64 = 5;
/// Fasst mehr als [`FLUSH_SECONDS`] bei 48 kHz (0,96 MB), damit nichts vorher schreibt.
const BUFFER_BYTES: usize = 1024 * 1024;
/// Takt des Schreib-Threads.
const TICK: Duration = Duration::from_millis(50);
/// So lange nimmt er nach dem Stopp noch an, was der Audio-Thread schon unterwegs hat.
const GRACE: Duration = Duration::from_millis(200);
/// Ab dieser Dauer eines Schreibvorgangs hängt die Platte.
const SLOW: Duration = Duration::from_millis(500);
/// Höchstens so oft wird das gemeldet.
const REPORT_EVERY: Duration = Duration::from_secs(60);

type WavOut = hound::WavWriter<std::io::BufWriter<std::fs::File>>;

enum Event {
    /// Eine neue Datei ist offen.
    Opened(PathBuf),
    Ended(Ended),
}

/// Ergebnis eines Mitschnitts.
pub(crate) struct Ended {
    pub files: Vec<PathBuf>,
    pub seconds: u64,
    /// Grund, falls er nicht auf Befehl endete oder die letzte Datei nicht zu schließen war.
    pub error: Option<String>,
    /// Die letzte Datei ist vollständig geschlossen.
    pub closed: bool,
}

/// Griff des Control-Threads auf einen Schreib-Thread. Keine Methode außer [`Self::wait`] wartet.
pub(crate) struct Recorder {
    stop: Arc<AtomicBool>,
    events: Receiver<Event>,
    thread: std::thread::Thread,
    file: Option<PathBuf>,
}

impl Recorder {
    /// Startet den Schreib-Thread für den Ordner `dir`; der Producer gehört dem Audio-Thread.
    pub fn spawn(dir: &Path, rate: u32) -> Result<(rtrb::Producer<f32>, Self), String> {
        let (producer, consumer) = rtrb::RingBuffer::new(rate as usize * 2 * QUEUE_SECONDS);
        let r = Self::start(Recording {
            dir: dir.to_path_buf(),
            consumer,
            writer: None,
            frames_in_file: 0,
            rate,
            files: Vec::new(),
            free: crate::platz::free_bytes,
            file_frames: FILE_SECONDS * u64::from(rate),
            until_check: 0,
        })?;
        Ok((producer, r))
    }

    fn start(rec: Recording) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, events) = channel();
        let flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("woa-radio-record".into())
            .spawn(move || write_until_stopped(rec, &flag, &tx))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            events,
            thread: handle.thread().clone(),
            file: None,
        })
    }

    /// Kein neuer Ton mehr: Der Schreib-Thread schreibt den Rest und schließt die Datei.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.thread.unpark();
    }

    /// Datei, in die gerade geschrieben wird.
    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Holt Meldungen ab; das Ergebnis, sobald der Mitschnitt zu Ende ist.
    pub fn poll(&mut self) -> Option<Ended> {
        loop {
            match self.events.try_recv() {
                Ok(Event::Opened(p)) => self.file = Some(p),
                Ok(Event::Ended(e)) => return Some(e),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => return Some(thread_gone()),
            }
        }
    }

    /// Wartet bis `until` auf das Ergebnis. `None`: Die Platte hängt länger; der Schreib-Thread
    /// macht weiter, solange das Programm läuft.
    pub fn wait(&mut self, until: Instant) -> Option<Ended> {
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(Event::Opened(p)) => self.file = Some(p),
                Ok(Event::Ended(e)) => return Some(e),
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => return Some(thread_gone()),
            }
        }
    }
}

impl Drop for Recorder {
    /// Auch ohne Stopp (Pult fällt weg) schließt der Schreib-Thread seine Datei.
    fn drop(&mut self) {
        self.stop();
    }
}

fn thread_gone() -> Ended {
    Ended {
        files: Vec::new(),
        seconds: 0,
        error: Some("Schreib-Thread beendet".into()),
        closed: false,
    }
}

/// Der Schreib-Thread: leert den Ring, bis der Audio-Thread seinen Producer abgibt oder der Stopp
/// [`GRACE`] her ist (ohne laufende Soundkarte gibt ihn niemand ab).
fn write_until_stopped(mut rec: Recording, stop: &AtomicBool, tx: &Sender<Event>) {
    let mut stopped: Option<Instant> = None;
    let mut reported: Option<Instant> = None;
    let mut known = 0;
    let result = loop {
        if stopped.is_none() && stop.load(Ordering::Acquire) {
            stopped = Some(Instant::now());
        }
        // Vor dem Leeren gefragt: Was der Ring dann noch hat, ist der Rest.
        let last = rec.consumer.is_abandoned() || stopped.is_some_and(|t| t.elapsed() >= GRACE);
        let t = Instant::now();
        let drained = rec.drain();
        if t.elapsed() >= SLOW && reported.is_none_or(|r| r.elapsed() >= REPORT_EVERY) {
            reported = Some(Instant::now());
            tracing::warn!(
                art = codes::RECORDING_SLOW_MS,
                wert = t.elapsed().as_millis() as u64,
                "mitschnitt: disk is slow"
            );
        }
        for p in &rec.files[known..] {
            let _ = tx.send(Event::Opened(p.clone()));
        }
        known = rec.files.len();
        if drained.is_err() || last {
            break drained;
        }
        std::thread::park_timeout(TICK);
    };
    // Nach einem Fehler bleibt der Rest des Rings liegen: Er ginge auf die volle Platte.
    let shut = rec.close_file();
    let closed = shut.is_ok();
    let _ = tx.send(Event::Ended(Ended {
        seconds: rec.seconds(),
        files: rec.files,
        error: result.and(shut).err(),
        closed,
    }));
}

/// Ein laufender Mitschnitt.
struct Recording {
    dir: PathBuf,
    consumer: rtrb::Consumer<f32>,
    writer: Option<(PathBuf, WavOut)>,
    frames_in_file: u64,
    rate: u32,
    files: Vec<PathBuf>,
    /// Freier Platz im Zielordner (Tests setzen eine eigene Funktion ein).
    free: fn(&Path) -> Option<u64>,
    /// Eine Datei je so vielen Frames ([`FILE_SECONDS`]).
    file_frames: u64,
    /// Frames bis zur nächsten Frage nach dem freien Platz.
    until_check: u64,
}

impl Recording {
    /// Alle zehn Sekunden Ton: Bleibt weniger als die Reserve frei, endet der Mitschnitt, bevor
    /// die Platte voll ist und auch das Speichern der Sendung scheitert.
    fn check_space(&mut self) -> Result<(), String> {
        // Zwei Schreibvorgänge lang, so fällt die Frage mit jedem zweiten zusammen.
        self.until_check = u64::from(self.rate) * FLUSH_SECONDS * 2;
        match (self.free)(&self.dir) {
            Some(b) if b < crate::platz::RESERVE_BYTES => Err(format!(
                "Die Platte ist fast voll ({} MB frei)",
                b / (1024 * 1024)
            )),
            _ => Ok(()),
        }
    }

    fn open_file(&mut self) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let stamp = crate::utc_now_stamp();
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: self.rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        // Der vorige Mitschnitt schließt vielleicht noch: Den Namen vergibt das Dateisystem.
        let (path, file) = (0..100)
            .find_map(|n| {
                let name = match n {
                    0 => format!("sendung-{stamp}.wav"),
                    n => format!("sendung-{stamp}-{n}.wav"),
                };
                let path = self.dir.join(name);
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    Ok(f) => Some(Ok((path, f))),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => Some(Err(format!("{}: {e}", path.display()))),
                }
            })
            .unwrap_or_else(|| Err(format!("{}: kein freier Dateiname", self.dir.display())))?;
        let w = hound::WavWriter::new(std::io::BufWriter::with_capacity(BUFFER_BYTES, file), spec)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        tracing::info!(file = %path.display(), "mitschnitt file opened");
        self.files.push(path.clone());
        self.writer = Some((path, w));
        self.frames_in_file = 0;
        Ok(())
    }

    fn close_file(&mut self) -> Result<(), String> {
        if let Some((p, w)) = self.writer.take() {
            w.finalize().map_err(|e| format!("{}: {e}", p.display()))?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        match self.writer.as_mut() {
            Some((p, w)) => w.flush().map_err(|e| format!("{}: {e}", p.display())),
            None => Ok(()),
        }
    }

    /// Übernimmt alles, was im Ring liegt; alle [`FLUSH_SECONDS`] kommt es samt gültigem
    /// Dateikopf auf die Platte.
    fn drain(&mut self) -> Result<(), String> {
        let limit = self.file_frames;
        let flush_every = u64::from(self.rate) * FLUSH_SECONDS;
        while self.consumer.slots() >= 2 {
            if self.until_check.is_multiple_of(flush_every) {
                self.flush()?;
            }
            // Vor dem Öffnen: Auf einer vollen Platte entsteht keine leere Datei.
            if self.until_check == 0 {
                self.check_space()?;
            }
            if self.writer.is_none() || self.frames_in_file >= limit {
                self.close_file()?;
                self.open_file()?;
            }
            self.until_check -= 1;
            let (Ok(l), Ok(r)) = (self.consumer.pop(), self.consumer.pop()) else {
                break;
            };
            if let Some((p, w)) = self.writer.as_mut() {
                for s in [l, r] {
                    let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                    w.write_sample(v)
                        .map_err(|e| format!("{}: {e}", p.display()))?;
                }
            }
            self.frames_in_file += 1;
        }
        Ok(())
    }

    /// Bisher aufgenommene Sekunden, über alle Dateien.
    fn seconds(&self) -> u64 {
        let full = (self.files.len() as u64).saturating_sub(1) * self.file_frames;
        (full + self.frames_in_file) / u64::from(self.rate.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording(dir: &Path, free: fn(&Path) -> Option<u64>) -> (rtrb::Producer<f32>, Recording) {
        let (p, consumer) = rtrb::RingBuffer::new(4_000);
        let r = Recording {
            dir: dir.to_path_buf(),
            consumer,
            writer: None,
            frames_in_file: 0,
            rate: 8,
            files: Vec::new(),
            free,
            file_frames: 500,
            until_check: 0,
        };
        (p, r)
    }

    /// Beim Wechsel zur nächsten Datei fehlt kein Sample und keins ist doppelt.
    #[test]
    fn the_next_file_continues_without_a_gap() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut p, mut r) = recording(tmp.path(), |_| None);
        for i in 0..1_200i32 {
            p.push(i as f32 / 32_767.0).unwrap();
            p.push(-i as f32 / 32_767.0).unwrap();
        }
        r.drain().unwrap();
        r.close_file().unwrap();
        assert_eq!(r.files.len(), 3);
        let mut left = Vec::new();
        for f in &r.files {
            let s: Vec<i16> = hound::WavReader::open(f)
                .unwrap()
                .into_samples::<i16>()
                .map(Result::unwrap)
                .collect();
            left.extend(s.chunks(2).map(|c| i32::from(c[0])));
        }
        assert_eq!(left, (0..1_200).collect::<Vec<i32>>());
    }

    /// Eine träge Platte hält jede Taste auf: Die Datei wächst nur alle fünf Sekunden und ist
    /// danach auch ohne Stopp lesbar.
    #[test]
    fn the_disk_is_touched_every_five_seconds_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut p, mut r) = recording(tmp.path(), |_| None);
        let mut sizes = Vec::new();
        // 16 Sekunden bei 8 Hz, eine Runde je Frame.
        for _ in 0..16 * 8 {
            p.push(0.5).unwrap();
            p.push(0.5).unwrap();
            r.drain().unwrap();
            sizes.push(std::fs::metadata(&r.files[0]).unwrap().len());
        }
        sizes.dedup();
        // Leer, dann 5, 10 und 15 Sekunden zu 4 Byte je Frame.
        assert_eq!(sizes, [0, 44 + 160, 44 + 320, 44 + 480]);
        let w = hound::WavReader::open(&r.files[0]).unwrap();
        assert_eq!(w.duration(), 15 * 8);
        assert_eq!(r.seconds(), 16);
    }

    /// Kurz vor voller Platte endet der Mitschnitt mit Meldung, die Datei bleibt lesbar.
    #[test]
    fn a_nearly_full_disk_ends_the_recording_with_a_readable_file() {
        use std::sync::atomic::AtomicU32;
        static ASKED: AtomicU32 = AtomicU32::new(0);
        let tmp = tempfile::tempdir().unwrap();
        let (mut p, mut r) = recording(tmp.path(), |_| {
            // Beim zweiten Fragen (nach zehn Sekunden Ton) ist die Platte fast voll.
            Some(if ASKED.fetch_add(1, Ordering::Relaxed) == 0 {
                u64::MAX
            } else {
                1024 * 1024
            })
        });
        for _ in 0..400 {
            p.push(0.5).unwrap();
        }
        let e = r.drain().unwrap_err();
        assert!(e.contains("fast voll"), "{e}");
        r.close_file().unwrap();
        assert_eq!(hound::WavReader::open(&r.files[0]).unwrap().duration(), 80);
    }

    /// Der ganze Weg mit Thread: Ist kein Platz, entsteht keine Datei; wird er knapp, endet die
    /// Datei dort und der Rest des Rings wird nicht mehr geschrieben.
    #[test]
    fn the_thread_ends_by_itself_on_a_nearly_full_disk() {
        for (first, frames) in [(0, None), (u64::MAX, Some(80))] {
            let tmp = tempfile::tempdir().unwrap();
            let (mut p, mut r) =
                recording(tmp.path(), if first == 0 { |_| Some(0) } else { |_| None });
            if first != 0 {
                // Die erste Frage ist beantwortet, die nächste kommt nach 80 Frames.
                r.until_check = 80;
                r.free = |_| Some(0);
            }
            for _ in 0..400 {
                p.push(0.5).unwrap();
            }
            let mut rec = Recorder::start(r).unwrap();
            let e = rec.wait(soon()).unwrap();
            assert!(e.error.is_some_and(|m| m.contains("fast voll")) && e.closed);
            let files: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().flatten().collect();
            assert_eq!(files.len(), usize::from(frames.is_some()));
            assert_eq!(files.len(), e.files.len());
            for f in files {
                let w = hound::WavReader::open(f.path()).unwrap();
                assert_eq!(Some(w.duration()), frames);
            }
        }
    }

    /// Der Control-Thread meldet das Ende von selbst und nimmt danach wieder auf.
    #[test]
    fn the_controller_reports_a_full_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut c, _mixer) = crate::Controller::new(crate::RadioShow::default(), 48_000);
        let (mut p, mut r) = recording(tmp.path(), |_| Some(0));
        r.until_check = 80;
        for _ in 0..400 {
            p.push(0.5).unwrap();
        }
        c.recording = Some(Recorder::start(r).unwrap());
        let until = soon();
        while c.is_recording() && Instant::now() < until {
            c.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!c.is_recording());
        let m = c.take_message().unwrap();
        assert!(
            m.contains("fast voll") && m.contains("ist gespeichert"),
            "{m}"
        );
        c.start_recording_in(tmp.path());
        assert!(c.is_recording());
        c.finish_recording(Duration::from_secs(30));
        assert!(!c.is_recording());
    }

    /// Weit genug weg, dass auch ein voller Rechner es schafft.
    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    /// Eine Platte, die erst antwortet, wenn der Test es erlaubt.
    macro_rules! hanging_disk {
        ($gate:ident) => {{
            static $gate: AtomicBool = AtomicBool::new(false);
            (
                &$gate,
                (|_: &Path| {
                    while !$gate.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    None
                }) as fn(&Path) -> Option<u64>,
            )
        }};
    }

    /// Hängt die Platte, wartet weder der Takt noch der Stopp noch ein neuer Mitschnitt auf sie;
    /// danach ist alles da.
    #[test]
    fn a_hanging_disk_does_not_hold_the_control_thread() {
        let (gate, free) = hanging_disk!(GATE);
        let tmp = tempfile::tempdir().unwrap();
        let (mut p, r) = recording(tmp.path(), free);
        for _ in 0..2_000 {
            p.push(0.5).unwrap();
        }
        let mut rec = Recorder::start(r).unwrap();
        // Kehrte einer dieser Aufrufe erst mit der Platte zurück, endete der Test nie.
        assert!(rec.poll().is_none() && rec.file().is_none());
        rec.stop();
        assert!(rec.poll().is_none());
        assert!(
            rec.wait(Instant::now() + Duration::from_millis(50))
                .is_none()
        );
        gate.store(true, Ordering::Release);
        drop(p);
        let e = rec.wait(soon()).unwrap();
        assert_eq!(e.error, None);
        let frames: u32 = e
            .files
            .iter()
            .map(|f| hound::WavReader::open(f).unwrap().duration())
            .sum();
        assert_eq!(frames, 1_000);
    }

    /// Was der Audio-Thread nach dem Stopp noch abliefert, bis er den Producer abgibt, ist drin.
    #[test]
    fn the_tail_after_stop_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut p, r) = recording(tmp.path(), |_| None);
        p.push(0.5).unwrap();
        p.push(0.5).unwrap();
        let mut rec = Recorder::start(r).unwrap();
        rec.stop();
        p.push(0.25).unwrap();
        p.push(0.25).unwrap();
        drop(p);
        let e = rec.wait(soon()).unwrap();
        assert_eq!(hound::WavReader::open(&e.files[0]).unwrap().duration(), 2);
    }

    /// Fällt der Griff weg (Pult beendet), schließt der Thread die Datei von selbst.
    #[test]
    fn dropping_the_handle_closes_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut p, r) = recording(tmp.path(), |_| None);
        for _ in 0..16 {
            p.push(0.5).unwrap();
        }
        drop(Recorder::start(r).unwrap());
        let until = soon();
        // Der Producer verschwindet erst mit dem Schreib-Thread aus dem Spiel.
        while !p.is_abandoned() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let f = std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .next()
            .unwrap();
        assert_eq!(hound::WavReader::open(f.path()).unwrap().duration(), 8);
    }

    /// Zwei Mitschnitte in derselben Sekunde bekommen zwei Dateien.
    #[test]
    fn two_recordings_in_one_second_get_two_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for _ in 0..3 {
            let (mut p, mut r) = recording(tmp.path(), |_| None);
            p.push(0.5).unwrap();
            p.push(0.5).unwrap();
            r.drain().unwrap();
            r.close_file().unwrap();
            files.extend(r.files);
        }
        files.sort();
        files.dedup();
        assert_eq!(files.len(), 3);
    }
}
