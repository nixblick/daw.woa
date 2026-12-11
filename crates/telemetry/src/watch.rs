//! Hänger der Oberfläche messen, ohne Inhalte: nur Dauer in ms.
//!
//! Die GUI meldet Anfang und Ende jedes Frames ([`FrameWatch::frame`]). Daraus entstehen:
//! - `ui.frame_slow`: längster Frame ab [`SLOW_MS`], höchstens einmal je [`REPORT_EVERY`].
//! - `ui stall` (`ui.hang_open`): ein Frame läuft seit [`HANG_MS`] und mehr, gemeldet aus
//!   einem Wächter-Thread, solange er hängt (sonst sähe man eingefrorene oder abgeschossene
//!   Fenster nie), mit der laufenden Aktion ([`action`]). Ab [`STACK_MS`] einmal je Hänger
//!   `ui stall stack` mit dem Stack des UI-Threads, am Ende `ui stall ended` (#583).
//!
//! Leerlauf zählt nicht: egui zeichnet ohne Eingabe keine Frames, gemessen wird nur, was
//! zwischen Anfang und Ende eines Frames liegt ([`FrameWatch::frame`], [`FrameWatch::busy`]).

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Ab dieser Dauer gilt ein Frame als langsam (spürbares Ruckeln).
pub const SLOW_MS: u64 = 100;
/// Ab dieser Dauer gilt ein laufender Frame als Hänger.
pub const HANG_MS: u64 = 2000;
/// Ab dieser Dauer schreibt der Wächter einmal je Hänger den Stack des UI-Threads.
pub const STACK_MS: u64 = 10_000;
/// Langsame Frames werden gesammelt und höchstens so oft gemeldet.
pub const REPORT_EVERY: Duration = Duration::from_secs(1);
/// So oft geht eine Zusammenfassung raus (Frames, Speicher, Laufzeit), passend zum Upload.
pub const SUMMARY_EVERY: Duration = Duration::from_secs(120);

/// Frame-Statistik seit der letzten Zusammenfassung.
#[derive(Default)]
struct Stats {
    frames: u64,
    total_ms: u64,
    max_ms: u64,
    slow: u64,
}

struct Inner {
    /// Start des laufenden Frames in ms seit `epoch`, 0 = kein Frame läuft.
    busy_since: AtomicU64,
    epoch: Instant,
    /// Längster langsamer Frame seit der letzten Meldung und Zeit dieser Meldung.
    slow: Mutex<(u64, Instant)>,
    stats: Mutex<(Stats, Instant)>,
    started: Instant,
}

/// Misst die Frames eines Fensters; einmal je App anlegen.
pub struct FrameWatch(Arc<Inner>);

impl FrameWatch {
    /// Startet den Wächter-Thread für offene Hänger; er schreibt ins Log.
    pub fn new() -> Self {
        Self::with_reporter(Report::log)
    }

    /// Wie [`FrameWatch::new`], die Meldungen des Wächters gehen an `report`.
    fn with_reporter(report: impl FnMut(Report) + Send + 'static) -> Self {
        let inner = Arc::new(Inner {
            busy_since: AtomicU64::new(0),
            epoch: Instant::now(),
            slow: Mutex::new((0, Instant::now())),
            stats: Mutex::new((Stats::default(), Instant::now())),
            started: Instant::now(),
        });
        let w = inner.clone();
        let _ = std::thread::Builder::new()
            .name("woa-ui-watch".into())
            .spawn(move || watchdog(&w.busy_since, w.epoch, report));
        Self(inner)
    }

    /// Markiert den Beginn eines Frames; das Ende misst der Rückgabewert beim Drop.
    pub fn frame(&self) -> FrameGuard {
        self.mark_busy();
        FrameGuard {
            inner: self.0.clone(),
            start: Instant::now(),
            paused_at_start: PAUSED_TOTAL_MS.load(Ordering::Relaxed),
        }
    }

    /// Markiert Arbeit des UI-Threads außerhalb des gezeichneten Frames (z. B. `App::logic`
    /// mit den KI-Werkzeugaufrufen): Der Wächter sieht einen Hänger dort genauso, die
    /// Frame-Statistik zählt sie nicht.
    pub fn busy(&self) -> BusyGuard {
        self.mark_busy();
        BusyGuard(self.0.clone())
    }

    fn mark_busy(&self) {
        ON_UI.with(|c| c.set(true));
        #[cfg(all(windows, target_arch = "x86_64"))]
        stack::remember_thread();
        let now = ms_since(self.0.epoch).max(1);
        self.0.busy_since.store(now, Ordering::Relaxed);
    }

    /// Schickt die Zusammenfassung, wenn [`SUMMARY_EVERY`] um ist; `true` heißt, die App
    /// soll jetzt ihre eigenen Kennzahlen dazulegen (siehe [`metric`]). `project` liefert
    /// die Projektgröße als kurzen Text (nur Zahlen) für dieselbe Zeile; gerufen wird es nur,
    /// wenn die Zusammenfassung fällig ist (#585).
    pub fn summary_due(&self, project: impl FnOnce() -> String) -> bool {
        let Ok(mut st) = self.0.stats.lock() else {
            return false;
        };
        if st.1.elapsed() < SUMMARY_EVERY {
            return false;
        }
        let (s, since) = std::mem::replace(&mut *st, (Stats::default(), Instant::now()));
        drop(st);
        let secs = since.elapsed().as_secs().max(1);
        let m = Summary {
            frames: s.frames,
            fps: s.frames / secs,
            avg_ms: s.total_ms.checked_div(s.frames).unwrap_or(0),
            max_ms: s.max_ms,
            slow: s.slow,
            uptime_s: self.0.started.elapsed().as_secs(),
            rss_mb: rss_mb(),
            threads: thread_count(),
            project: project(),
        };
        m.emit();
        true
    }
}

/// Ziel der Einzelkennzahlen: nur der Upload sieht sie, Datei und Protokoll bekommen die
/// eine Zeile `ui summary`.
pub const METRIC_TARGET: &str = "woa_metric";

/// Eine Kennzahl als Upload-Ereignis (`art`, Zahl), Stufe info.
pub fn metric(art: &'static str, wert: u64) {
    tracing::info!(target: METRIC_TARGET, art, wert, "metric");
}

/// Zusammenfassung eines Zeitraums: eine Logzeile, dazu je Wert ein Upload-Ereignis.
struct Summary {
    frames: u64,
    fps: u64,
    avg_ms: u64,
    max_ms: u64,
    slow: u64,
    uptime_s: u64,
    rss_mb: Option<u64>,
    threads: Option<u64>,
    /// Projektgröße von der App (z. B. `tracks=3 clips=12 …`), leer = keine Angabe.
    project: String,
}

impl Summary {
    fn emit(&self) {
        tracing::info!(
            frames = self.frames,
            fps = self.fps,
            avg_ms = self.avg_ms,
            max_ms = self.max_ms,
            slow = self.slow,
            uptime_s = self.uptime_s,
            rss_mb = ?self.rss_mb,
            threads = ?self.threads,
            project = %self.project,
            "ui summary"
        );
        metric("ui.frames", self.frames);
        metric("ui.fps", self.fps);
        metric("ui.frame_avg_ms", self.avg_ms);
        metric("ui.frame_max_ms", self.max_ms);
        metric("ui.frames_slow", self.slow);
        metric("app.uptime_s", self.uptime_s);
        if let Some(mb) = self.rss_mb {
            metric("proc.rss_mb", mb);
        }
        if let Some(n) = self.threads {
            metric("proc.threads", n);
        }
    }
}

/// Erste Zahl hinter `key` in einem `/proc/self/status`-Text (z. B. `VmRSS:  1234 kB`).
#[cfg(any(not(windows), test))]
fn status_field(status: &str, key: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
}

/// Belegter Arbeitsspeicher in MB aus `VmRSS` (kB, unabhängig von der Seitengröße).
#[cfg(any(not(windows), test))]
fn rss_mb_from(status: &str) -> Option<u64> {
    status_field(status, "VmRSS:").map(|kb| kb / 1024)
}

/// Belegter Arbeitsspeicher in MB (Linux über `/proc`, sonst `None`).
#[cfg(not(windows))]
fn rss_mb() -> Option<u64> {
    rss_mb_from(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// Anzahl Threads des Prozesses (Linux über `/proc`, sonst `None`).
#[cfg(not(windows))]
fn thread_count() -> Option<u64> {
    status_field(
        &std::fs::read_to_string("/proc/self/status").ok()?,
        "Threads:",
    )
}

#[cfg(windows)]
use win::{rss_mb, thread_count};

/// Speicher und Threads unter Windows (#585), ohne neue Abhängigkeit (wie
/// `apps/woa/src/power.rs`): Funktionen aus kernel32, Strukturen im Layout der Windows-SDK.
#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    /// `PROCESS_MEMORY_COUNTERS` (psapi.h).
    #[repr(C)]
    #[derive(Default)]
    struct MemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    /// `THREADENTRY32` (tlhelp32.h).
    #[repr(C)]
    #[derive(Default)]
    struct ThreadEntry {
        size: u32,
        usage: u32,
        thread_id: u32,
        owner_process_id: u32,
        base_pri: i32,
        delta_pri: i32,
        flags: u32,
    }

    const TH32CS_SNAPTHREAD: u32 = 0x4;
    /// `INVALID_HANDLE_VALUE`: -1 als Zeiger.
    const INVALID_HANDLE: isize = -1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetCurrentProcessId() -> u32;
        fn K32GetProcessMemoryInfo(process: *mut c_void, pmc: *mut MemoryCounters, cb: u32) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Thread32First(snapshot: *mut c_void, entry: *mut ThreadEntry) -> i32;
        fn Thread32Next(snapshot: *mut c_void, entry: *mut ThreadEntry) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// Belegter Arbeitsspeicher in MB: Working Set des Prozesses.
    pub(super) fn rss_mb() -> Option<u64> {
        let size = std::mem::size_of::<MemoryCounters>() as u32;
        let mut pmc = MemoryCounters {
            cb: size,
            ..MemoryCounters::default()
        };
        // SAFETY: Pseudo-Handle des eigenen Prozesses (kein Schließen nötig); die Struktur
        // lebt bis zum Ende des Aufrufs, hat das SDK-Layout und `cb` nennt ihre Größe.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut pmc, size) };
        (ok != 0).then_some(pmc.working_set_size as u64 / (1024 * 1024))
    }

    /// Anzahl Threads des Prozesses aus einem Toolhelp-Schnappschuss aller Threads.
    pub(super) fn thread_count() -> Option<u64> {
        // SAFETY: ohne Argumente, liefert nur die eigene Prozess-Id.
        let pid = unsafe { GetCurrentProcessId() };
        // SAFETY: ohne Zeiger; der Schnappschuss wird unten mit CloseHandle freigegeben.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap.is_null() || snap as isize == INVALID_HANDLE {
            return None;
        }
        let mut entry = ThreadEntry {
            size: std::mem::size_of::<ThreadEntry>() as u32,
            ..ThreadEntry::default()
        };
        let mut n = 0u64;
        // SAFETY: `snap` ist ein gültiger Schnappschuss, `entry` lebt über alle Aufrufe, hat
        // das SDK-Layout und trägt seine Größe in `size`. Das Handle wird genau einmal geschlossen.
        unsafe {
            let mut more = Thread32First(snap, &raw mut entry) != 0;
            while more {
                n += u64::from(entry.owner_process_id == pid);
                more = Thread32Next(snap, &raw mut entry) != 0;
            }
            CloseHandle(snap);
        }
        (n > 0).then_some(n)
    }
}

/// Stack eines hängenden UI-Threads unter Windows x64 (#583), ohne neue Abhängigkeit.
///
/// Ablauf wie bei Stichproben-Profilern: Thread anhalten, Register und den belegten Teil
/// seines Stapels in einen vorher angelegten Puffer kopieren, sofort weiterlaufen lassen.
/// Solange er steht, läuft hier nichts, was einen Lock nehmen oder Speicher anfordern
/// könnte (der UI-Thread könnte ihn halten). Danach wird die Kopie mit den Unwind-Tabellen
/// der Module abgewickelt (`RtlVirtualUnwind`); Zeiger in den Stapel zeigen dafür in die Kopie.
/// Ausgabe je Frame `modul.dll+0xoffset`: ohne mitgelieferte PDB keine Funktionsnamen, die
/// Offsets lassen sich mit der PDB desselben Builds auflösen.
#[cfg(all(windows, target_arch = "x86_64"))]
mod stack {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Thread-Id des UI-Threads, 0 = noch kein Frame.
    static UI_TID: AtomicU32 = AtomicU32::new(0);

    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const THREAD_GET_CONTEXT: u32 = 0x0008;
    const THREAD_QUERY_INFORMATION: u32 = 0x0040;
    /// `CONTEXT_AMD64 | CONTROL | INTEGER | FLOATING_POINT` (winnt.h).
    const CONTEXT_FULL: u32 = 0x0010_000B;
    /// `GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT`.
    const UNCHANGED_REFCOUNT: u32 = 0x2;
    /// `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS`.
    const FROM_ADDRESS: u32 = 0x4;
    const MEM_COMMIT: u32 = 0x1000;
    const PAGE_READWRITE: u32 = 0x04;
    /// Höchstens so viele Frames.
    const MAX_FRAMES: usize = 64;
    /// Höchstens so viel Stapel wird kopiert (Bytes).
    const MAX_COPY: usize = 512 * 1024;
    /// Nullen hinter der Kopie, falls das Abwickeln des obersten Frames darüber liest.
    const PAD: usize = 4096;

    /// `CONTEXT` (winnt.h, x64): 1232 Byte, 16-Byte-ausgerichtet; gelesen über Wort-Indizes.
    #[repr(C, align(16))]
    struct Context([u64; 154]);
    /// `ContextFlags` (u32) liegt bei Byte 0x30 in der unteren Hälfte dieses Worts.
    const FLAGS: usize = 0x30 / 8;
    const RSP: usize = 0x98 / 8;
    const RIP: usize = 0xF8 / 8;
    /// `Rax` bis `R15`.
    const GPR: std::ops::Range<usize> = (0x78 / 8)..(0xF8 / 8);

    /// `MEMORY_BASIC_INFORMATION` (winnt.h, x64).
    #[repr(C)]
    #[derive(Default)]
    struct MemInfo {
        base: usize,
        allocation_base: usize,
        allocation_protect: u32,
        partition_id: u16,
        region_size: usize,
        state: u32,
        protect: u32,
        kind: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn OpenThread(access: u32, inherit: i32, tid: u32) -> *mut c_void;
        fn SuspendThread(thread: *mut c_void) -> u32;
        fn ResumeThread(thread: *mut c_void) -> u32;
        fn GetThreadContext(thread: *mut c_void, context: *mut Context) -> i32;
        fn VirtualQuery(address: *const c_void, info: *mut MemInfo, len: usize) -> usize;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn RtlLookupFunctionEntry(
            pc: u64,
            image_base: *mut u64,
            history: *mut c_void,
        ) -> *mut c_void;
        fn RtlVirtualUnwind(
            handler_type: u32,
            image_base: u64,
            pc: u64,
            function_entry: *mut c_void,
            context: *mut Context,
            handler_data: *mut *mut c_void,
            establisher_frame: *mut u64,
            context_pointers: *mut c_void,
        ) -> *mut c_void;
        fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
        fn GetModuleFileNameW(module: *mut c_void, name: *mut u16, size: u32) -> u32;
    }

    /// Id des aufrufenden Threads.
    #[cfg(test)]
    pub(super) fn current_tid() -> u32 {
        // SAFETY: ohne Argumente.
        unsafe { GetCurrentThreadId() }
    }

    /// Merkt sich den aufrufenden Thread als UI-Thread.
    pub(super) fn remember_thread() {
        // SAFETY: ohne Argumente, liefert nur die eigene Thread-Id.
        UI_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    }

    /// Stack des zuletzt gemerkten UI-Threads.
    pub(super) fn ui_stack() -> Result<Vec<String>, String> {
        match UI_TID.load(Ordering::Relaxed) {
            0 => Err("UI-Thread unbekannt".into()),
            tid => capture(tid),
        }
    }

    /// Stack des Threads `tid` (nicht des eigenen), innerste Frames zuerst.
    pub(super) fn capture(tid: u32) -> Result<Vec<String>, String> {
        // SAFETY: ohne Argumente.
        if tid == unsafe { GetCurrentThreadId() } {
            return Err("eigener Thread".into());
        }
        // Puffer vor dem Anhalten anlegen: danach keine Allokation mehr.
        let mut copy: Vec<u64> = vec![0; (MAX_COPY + PAD) / 8];
        let mut ctx = Context([0; 154]);
        ctx.0[FLAGS] = u64::from(CONTEXT_FULL);
        let access = THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION;
        // SAFETY: ohne Zeiger; das Handle wird unten genau einmal geschlossen.
        let thread = unsafe { OpenThread(access, 0, tid) };
        if thread.is_null() {
            return Err("Thread lässt sich nicht öffnen".into());
        }
        let mut len = 0usize;
        // SAFETY: `thread` ist gültig. Zwischen Suspend und Resume nur Systemaufrufe und
        // Kopieren in den fertigen Puffer. `ctx` hat das SDK-Layout und die Ausrichtung.
        // Gelesen wird nur der Stapel ab `Rsp` bis zum Ende seines Speicherbereichs, den
        // `VirtualQuery` als zusammenhängend belegt meldet, höchstens `MAX_COPY` Byte.
        let ok = unsafe {
            if SuspendThread(thread) == u32::MAX {
                CloseHandle(thread);
                return Err("Thread lässt sich nicht anhalten".into());
            }
            let ok = GetThreadContext(thread, &raw mut ctx) != 0;
            if ok {
                let rsp = ctx.0[RSP] as usize;
                let mut info = MemInfo::default();
                let size = std::mem::size_of::<MemInfo>();
                if VirtualQuery(rsp as *const c_void, &raw mut info, size) != 0
                    && info.state == MEM_COMMIT
                    && info.protect == PAGE_READWRITE
                {
                    let top = info.base.saturating_add(info.region_size);
                    len = top.saturating_sub(rsp).min(MAX_COPY) & !7;
                    std::ptr::copy_nonoverlapping(
                        rsp as *const u8,
                        copy.as_mut_ptr().cast::<u8>(),
                        len,
                    );
                }
            }
            ResumeThread(thread);
            CloseHandle(thread);
            ok
        };
        if !ok {
            return Err("Register nicht lesbar".into());
        }
        let addrs = unwind(&mut ctx, &mut copy, len);
        Ok(addrs.into_iter().map(describe).collect())
    }

    /// Wickelt die Stapelkopie ab und gibt die Befehlsadressen zurück.
    fn unwind(ctx: &mut Context, copy: &mut [u64], len: usize) -> Vec<u64> {
        let lo = ctx.0[RSP];
        let hi = lo + len as u64;
        let base = copy.as_ptr() as u64;
        let end = base + len as u64;
        let moved = |v: u64| {
            if (lo..hi).contains(&v) {
                v - lo + base
            } else {
                v
            }
        };
        for w in &mut copy[..len / 8] {
            *w = moved(*w);
        }
        for r in GPR {
            ctx.0[r] = moved(ctx.0[r]);
        }
        let mut out = Vec::new();
        while out.len() < MAX_FRAMES {
            let pc = ctx.0[RIP];
            if pc == 0 {
                break;
            }
            out.push(pc);
            let sp = ctx.0[RSP];
            if sp < base || sp + 8 > end {
                break;
            }
            let mut image = 0u64;
            let history = std::ptr::null_mut();
            // SAFETY: liest nur die Unwind-Tabellen der geladenen Module; `pc` darf beliebig sein.
            let entry = unsafe { RtlLookupFunctionEntry(pc, &raw mut image, history) };
            if entry.is_null() {
                // Blattfunktion ohne Tabelle: Rücksprungadresse liegt oben auf dem Stapel.
                // SAFETY: `sp` liegt mit 8 Byte in der Kopie (oben geprüft).
                ctx.0[RIP] = unsafe { *(sp as *const u64) };
                ctx.0[RSP] = sp + 8;
            } else {
                let mut data = std::ptr::null_mut();
                let mut frame = 0u64;
                // SAFETY: `entry` gehört zu `pc`, `ctx` hat das SDK-Layout; Stapelzeiger und
                // Frame-Register zeigen in die Kopie, hinter der `PAD` Nullen liegen.
                unsafe {
                    RtlVirtualUnwind(
                        0,
                        image,
                        pc,
                        entry,
                        &raw mut *ctx,
                        &raw mut data,
                        &raw mut frame,
                        std::ptr::null_mut(),
                    );
                }
            }
            // Abwickeln geht nur nach oben; sonst sind die Daten Unsinn.
            if ctx.0[RSP] <= sp {
                break;
            }
        }
        out
    }

    /// `modul+0xoffset` für eine Befehlsadresse; nur der Dateiname, kein Pfad.
    fn describe(pc: u64) -> String {
        let mut module = std::ptr::null_mut();
        let flags = FROM_ADDRESS | UNCHANGED_REFCOUNT;
        // SAFETY: Mit FROM_ADDRESS ist `name` eine Adresse, kein Text; ohne Referenzzählung
        // muss nichts freigegeben werden.
        let ok = unsafe { GetModuleHandleExW(flags, pc as *const u16, &raw mut module) };
        if ok == 0 || module.is_null() {
            return format!("0x{pc:x}");
        }
        let mut name = [0u16; 260];
        // SAFETY: `name` fasst 260 Zeichen, so viele dürfen geschrieben werden.
        let n = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), 260) } as usize;
        let path = String::from_utf16_lossy(&name[..n.min(name.len())]);
        let file = path.rsplit(['\\', '/']).next().unwrap_or("?");
        format!("{file}+0x{:x}", pc.wrapping_sub(module as u64))
    }
}

impl Inner {
    fn end(&self, took: Duration) {
        self.busy_since.store(0, Ordering::Relaxed);
        let ms = took.as_millis() as u64;
        if let Ok(mut st) = self.stats.lock() {
            st.0.frames += 1;
            st.0.total_ms += ms;
            st.0.max_ms = st.0.max_ms.max(ms);
            st.0.slow += u64::from(ms >= SLOW_MS);
        }
        let Ok(mut slow) = self.slow.lock() else {
            return;
        };
        if ms >= SLOW_MS {
            slow.0 = slow.0.max(ms);
        }
        if slow.0 > 0 && slow.1.elapsed() >= REPORT_EVERY {
            tracing::info!(art = "ui.frame_slow", wert = slow.0, "slow frame");
            *slow = (0, Instant::now());
        }
    }
}

impl Default for FrameWatch {
    fn default() -> Self {
        Self::new()
    }
}

/// Beendet beim Drop den Frame, den [`FrameWatch::frame`] begonnen hat.
pub struct FrameGuard {
    inner: Arc<Inner>,
    start: Instant,
    paused_at_start: u64,
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        let paused = PAUSED_TOTAL_MS
            .load(Ordering::Relaxed)
            .saturating_sub(self.paused_at_start);
        self.inner.end(
            self.start
                .elapsed()
                .saturating_sub(Duration::from_millis(paused)),
        );
    }
}

/// Beendet beim Drop die Arbeit, die [`FrameWatch::busy`] begonnen hat.
pub struct BusyGuard(Arc<Inner>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.busy_since.store(0, Ordering::Relaxed);
    }
}

/// So viele verschachtelte Aktionen merkt sich der Wächter.
const ACTION_DEPTH: usize = 8;
/// So viele verschiedene Aktionsnamen werden gemerkt (jeder lebt bis zum Prozessende).
const MAX_ACTION_NAMES: usize = 128;

/// Indizes in [`ACTION_NAMES`] (1-basiert, 0 = unbekannt) je Verschachtelungstiefe.
static ACTIONS: [AtomicUsize; ACTION_DEPTH] = [const { AtomicUsize::new(0) }; ACTION_DEPTH];
/// Anzahl gerade laufender Aktionen des UI-Threads.
static ACTIONS_OPEN: AtomicUsize = AtomicUsize::new(0);
/// Alle bisher genutzten Aktionsnamen; der Index steht atomar in [`ACTIONS`].
static ACTION_NAMES: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

thread_local! {
    /// Dieser Thread ist der UI-Thread (hat einen Frame gemeldet).
    static ON_UI: Cell<bool> = const { Cell::new(false) };
}

/// Index von `name` in [`ACTION_NAMES`] (1-basiert), 0 wenn die Liste voll ist.
fn intern(name: &str) -> usize {
    let Ok(mut names) = ACTION_NAMES.lock() else {
        return 0;
    };
    if let Some(i) = names.iter().position(|n| *n == name) {
        return i + 1;
    }
    if names.len() >= MAX_ACTION_NAMES {
        return 0;
    }
    names.push(Box::leak(name.to_owned().into_boxed_str()));
    names.len()
}

/// Laufende Aktion des UI-Threads, solange der Wert lebt; meldet der Wächter einen Hänger,
/// nennt er sie (`MCP analyze`, `Projekt laden`, `Graph neu bauen` …). Verschachtelt sich;
/// außerhalb des UI-Threads tut es nichts. Kein Inhalt hinein (keine Pfade, keine Titel).
#[must_use = "die Aktion gilt nur, solange der Wert lebt"]
pub struct ActionGuard {
    active: bool,
    /// Nur im Thread beenden, der die Aktion begonnen hat.
    _thread: PhantomData<*const ()>,
}

/// Beginnt eine Aktion (siehe [`ActionGuard`]).
pub fn action(name: &str) -> ActionGuard {
    if !ON_UI.with(Cell::get) {
        return ActionGuard {
            active: false,
            _thread: PhantomData,
        };
    }
    let depth = ACTIONS_OPEN.load(Ordering::Relaxed);
    if let Some(slot) = ACTIONS.get(depth) {
        slot.store(intern(name), Ordering::Relaxed);
    }
    ACTIONS_OPEN.store(depth + 1, Ordering::Release);
    ActionGuard {
        active: true,
        _thread: PhantomData,
    }
}

impl Drop for ActionGuard {
    fn drop(&mut self) {
        if self.active {
            let depth = ACTIONS_OPEN.load(Ordering::Relaxed);
            ACTIONS_OPEN.store(depth.saturating_sub(1), Ordering::Release);
        }
    }
}

/// Die laufenden Aktionen des UI-Threads, äußerste zuerst.
fn current_actions() -> Vec<&'static str> {
    let depth = ACTIONS_OPEN.load(Ordering::Acquire).min(ACTION_DEPTH);
    let Ok(names) = ACTION_NAMES.lock() else {
        return Vec::new();
    };
    ACTIONS[..depth]
        .iter()
        .map(|a| {
            let i = a.load(Ordering::Relaxed);
            i.checked_sub(1)
                .and_then(|i| names.get(i).copied())
                .unwrap_or("?")
        })
        .collect()
}

/// Aktionen als Text fürs Log: `MCP analyze > Graph neu bauen`, ohne Aktion `-`.
fn actions_text(actions: &[&str]) -> String {
    if actions.is_empty() {
        "-".into()
    } else {
        actions.join(" > ")
    }
}

fn ms_since(epoch: Instant) -> u64 {
    epoch.elapsed().as_millis() as u64
}

/// Anzahl gerade offener Messpausen (modale Dialoge).
static PAUSED: AtomicU32 = AtomicU32::new(0);
/// Summe aller bisher beendeten Messpausen in ms.
static PAUSED_TOTAL_MS: AtomicU64 = AtomicU64::new(0);

/// Hält die Messung an, solange der Wert lebt. Für modale Dialoge (Datei wählen, Ordner
/// wählen, Speichern unter): Der Frame steht dort, weil der Mensch wählt, nicht weil die
/// Oberfläche hängt. Die Zeit zählt weder als Hänger noch in `ui.frame_slow`.
#[must_use = "die Pause gilt nur, solange der Wert lebt"]
pub struct PauseGuard(Instant);

/// Beginnt eine Messpause (siehe [`PauseGuard`]).
pub fn pause() -> PauseGuard {
    PAUSED.fetch_add(1, Ordering::Relaxed);
    PauseGuard(Instant::now())
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        PAUSED_TOTAL_MS.fetch_add(self.0.elapsed().as_millis() as u64, Ordering::Relaxed);
        PAUSED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Ereignis des Wächters, in ms.
#[derive(Debug, PartialEq, Eq)]
enum Ev {
    /// Ein Frame hängt seit so vielen ms (ab [`HANG_MS`], danach alle 10 s).
    Stall(u64),
    /// Der Hänger dauert [`STACK_MS`]: jetzt einmal den Stack holen.
    Stack(u64),
    /// Der gemeldete Hänger ist vorbei, er dauerte so lange.
    Ended(u64),
}

/// Zustand des Wächters: meldet einen laufenden Hänger einmal ab [`HANG_MS`] und danach
/// alle 10 s erneut, ab [`STACK_MS`] einmal den Stack, am Ende die Gesamtdauer.
/// Reine Rechnung, damit sie ohne Uhr testbar ist.
struct Dog {
    /// Beginn des beobachteten Frames in ms seit `epoch`, 0 = keiner.
    start: u64,
    next_at: u64,
    /// Ende der letzten Pause in ms seit `epoch`: davor zählt ein Frame nicht.
    floor: u64,
    /// Beginn des gemeldeten Hängers, `None` = keiner gemeldet.
    stalled_from: Option<u64>,
    stack_done: bool,
}

impl Dog {
    fn new() -> Self {
        Self {
            start: 0,
            next_at: HANG_MS,
            floor: 0,
            stalled_from: None,
            stack_done: false,
        }
    }

    /// Beendet einen gemeldeten Hänger und setzt die Schwellen zurück.
    fn reset(&mut self, now: u64, out: &mut Vec<Ev>) {
        if let Some(from) = self.stalled_from.take() {
            out.push(Ev::Ended(now.saturating_sub(from)));
        }
        self.next_at = HANG_MS;
        self.stack_done = false;
    }

    /// Ein Schritt: `now` und `start` in ms seit `epoch` (`start` 0 = kein Frame),
    /// `paused` = eine Messpause läuft. Gibt zurück, was zu melden ist.
    fn tick(&mut self, now: u64, start: u64, paused: bool) -> Vec<Ev> {
        let mut out = Vec::new();
        if paused {
            self.floor = now;
        }
        if start != self.start {
            self.start = start;
            self.reset(now, &mut out);
        }
        if start == 0 {
            return out;
        }
        if paused {
            self.reset(now, &mut out);
            return out;
        }
        let from = start.max(self.floor);
        let open = now.saturating_sub(from);
        if open >= self.next_at {
            self.next_at = open + 10_000;
            self.stalled_from.get_or_insert(from);
            out.push(Ev::Stall(open));
        }
        if open >= STACK_MS && self.stalled_from.is_some() && !self.stack_done {
            self.stack_done = true;
            out.push(Ev::Stack(open));
        }
        out
    }
}

/// Meldung des Wächters; [`Report::log`] schreibt sie ins Log.
#[derive(Debug)]
enum Report {
    /// `WARN ui stall`: hängt seit `ms`, mit den laufenden Aktionen.
    Stall {
        /// Offene Dauer.
        ms: u64,
        /// Laufende Aktionen, äußerste zuerst.
        actions: Vec<&'static str>,
    },
    /// `WARN ui stall stack`: Stack des UI-Threads, oder warum es keinen gibt.
    Stack {
        ms: u64,
        actions: Vec<&'static str>,
        frames: Result<Vec<String>, String>,
    },
    /// `INFO ui stall ended`: Gesamtdauer und die Aktion, die beim ersten Melden lief.
    Ended {
        /// Gesamtdauer.
        ms: u64,
        /// Aktionen beim ersten Melden.
        actions: Vec<&'static str>,
    },
}

impl Report {
    fn log(self) {
        match self {
            Self::Stall { ms, actions } => tracing::warn!(
                art = "ui.hang_open",
                wert = ms,
                action = %actions_text(&actions),
                "ui stall"
            ),
            // Modulnamen und Adressen bleiben lokal (Datei und Protokoll), nie im Upload.
            Self::Stack {
                ms,
                actions,
                frames,
            } => {
                let stack = match frames {
                    Ok(f) => f.join("\n"),
                    Err(why) => format!("nicht verfügbar: {why}"),
                };
                tracing::warn!(
                    target: crate::LOCAL_TARGET,
                    ms,
                    action = %actions_text(&actions),
                    stack = %stack,
                    "ui stall stack"
                );
            }
            Self::Ended { ms, actions } => tracing::info!(
                art = "ui.stall_ended",
                wert = ms,
                action = %actions_text(&actions),
                "ui stall ended"
            ),
        }
    }
}

/// Stack des UI-Threads für `ui stall stack`.
#[cfg(all(windows, target_arch = "x86_64"))]
fn ui_stack() -> Result<Vec<String>, String> {
    stack::ui_stack()
}

/// Linux/macOS: Einen fremden Thread anhalten und auslesen ginge nur per Signal, und im
/// Signal-Handler ist ein Backtrace nicht sicher (Allokation, Locks). Dort nennt das Log die
/// laufenden Aktionen, der native Stack fehlt.
#[cfg(not(all(windows, target_arch = "x86_64")))]
fn ui_stack() -> Result<Vec<String>, String> {
    Err("nur unter Windows x64".into())
}

fn watchdog(busy_since: &AtomicU64, epoch: Instant, mut report: impl FnMut(Report)) {
    let mut dog = Dog::new();
    // Aktion beim ersten Melden; `ui stall ended` nennt sie, auch wenn sie schon vorbei ist.
    let mut first: Vec<&'static str> = Vec::new();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let start = busy_since.load(Ordering::Relaxed);
        let paused = PAUSED.load(Ordering::Relaxed) > 0;
        for ev in dog.tick(ms_since(epoch), start, paused) {
            match ev {
                Ev::Stall(ms) => {
                    let actions = current_actions();
                    if first.is_empty() {
                        first.clone_from(&actions);
                    }
                    report(Report::Stall { ms, actions });
                }
                Ev::Stack(ms) => report(Report::Stack {
                    ms,
                    actions: current_actions(),
                    frames: ui_stack(),
                }),
                Ev::Ended(ms) => report(Report::Ended {
                    ms,
                    actions: std::mem::take(&mut first),
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows liefert echte Zahlen statt `None` (#585).
    #[cfg(windows)]
    #[test]
    fn windows_reports_memory_and_threads() {
        assert!(rss_mb().is_some_and(|mb| mb > 0), "rss {:?}", rss_mb());
        let _other = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(200)));
        assert!(
            thread_count().is_some_and(|n| n >= 2),
            "threads {:?}",
            thread_count()
        );
    }

    #[test]
    fn rss_from_status_in_kb() {
        let st = "Name:\twoa\nVmRSS:\t  204800 kB\nThreads:\t7\n";
        assert_eq!(rss_mb_from(st), Some(200));
        assert_eq!(status_field(st, "Threads:"), Some(7));
        assert_eq!(rss_mb_from("Name: x\n"), None);
    }

    #[test]
    fn idle_between_frames_is_not_a_hang() {
        let w = FrameWatch::new();
        drop(w.frame());
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(w.0.busy_since.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn summary_is_one_line_in_file_and_journal() {
        use crate::{Journal, JournalLayer, journal_filter, noise_filter};
        use tracing_subscriber::Layer;
        use tracing_subscriber::layer::SubscriberExt;
        static J: std::sync::OnceLock<Journal> = std::sync::OnceLock::new();
        let j = J.get_or_init(Journal::default);
        struct Count(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl<S: tracing::Subscriber> Layer<S> for Count {
            fn on_event(
                &self,
                _e: &tracing::Event<'_>,
                _c: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sub = tracing_subscriber::registry()
            .with(JournalLayer::new(j).with_filter(journal_filter()))
            .with(Count(n.clone()).with_filter(noise_filter()));
        tracing::subscriber::with_default(sub, || {
            Summary {
                frames: 10,
                fps: 1,
                avg_ms: 2,
                max_ms: 3,
                slow: 0,
                uptime_s: 120,
                rss_mb: Some(80),
                threads: Some(12),
                project: "tracks=1 clips=2".into(),
            }
            .emit();
        });
        assert_eq!(j.len(), 1);
        assert_eq!(n.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn summary_waits_for_its_period() {
        let w = FrameWatch::new();
        drop(w.frame());
        assert!(!w.summary_due(|| unreachable!("nur wenn fällig")));
        assert_eq!(w.0.stats.lock().unwrap().0.frames, 1);
    }

    /// Keine Meldung.
    const NONE: [Ev; 0] = [];

    #[test]
    fn a_frame_open_for_long_is_reported_then_every_ten_seconds() {
        let mut d = Dog::new();
        assert_eq!(d.tick(1_000, 100, false), NONE);
        assert_eq!(d.tick(2_100, 100, false), [Ev::Stall(2_000)]);
        assert_eq!(d.tick(5_000, 100, false), NONE);
        // Ab 10 s einmal der Stack, beim nächsten Melden nicht wieder.
        assert_eq!(d.tick(10_200, 100, false), [Ev::Stack(10_100)]);
        assert_eq!(d.tick(12_200, 100, false), [Ev::Stall(12_100)]);
        assert_eq!(d.tick(22_300, 100, false), [Ev::Stall(22_200)]);
        // Frame fertig: Ende mit Gesamtdauer, danach Ruhe.
        assert_eq!(d.tick(22_550, 0, false), [Ev::Ended(22_450)]);
        assert_eq!(d.tick(22_800, 0, false), NONE);
    }

    #[test]
    fn a_short_frame_ends_without_a_message() {
        let mut d = Dog::new();
        assert_eq!(d.tick(1_000, 100, false), NONE);
        assert_eq!(d.tick(1_250, 0, false), NONE);
        // Der nächste Frame beginnt von vorn, ein neuer Hänger wird wieder gemeldet.
        assert_eq!(d.tick(1_500, 1_400, false), NONE);
        assert_eq!(d.tick(3_500, 1_400, false), [Ev::Stall(2_100)]);
        assert_eq!(d.tick(3_750, 3_600, false), [Ev::Ended(2_350)]);
    }

    #[test]
    fn a_modal_dialog_is_not_a_hang() {
        let mut d = Dog::new();
        // Frame beginnt bei 100 ms, der Dialog steht 20 s offen.
        for now in (250..20_000).step_by(250) {
            assert_eq!(d.tick(now, 100, true), NONE, "bei {now} ms");
        }
        // Dialog zu: ab hier zählt ein Frame von vorn.
        assert_eq!(d.tick(20_250, 100, false), NONE);
        // Letzte Pause-Messung bei 19 750 ms: ab dort läuft die Uhr, 2 s später ein Hänger.
        assert_eq!(d.tick(21_700, 100, false), NONE);
        assert_eq!(d.tick(21_800, 100, false), [Ev::Stall(2_050)]);
    }

    #[test]
    fn actions_nest_and_only_count_on_the_ui_thread() {
        // Ein fremder Thread setzt nichts.
        std::thread::spawn(|| assert!(!action("fremd").active))
            .join()
            .unwrap();
        assert_eq!(actions_text(&[]), "-");
        assert_eq!(
            actions_text(&["MCP analyze", "Graph"]),
            "MCP analyze > Graph"
        );
        assert_eq!(intern("Projekt laden"), intern("Projekt laden"));
    }

    /// Fertig-Kriterium von #583: Ein künstlicher Schlaf im UI-Thread ergibt `ui stall` mit
    /// der laufenden Aktion und danach `ui stall ended`.
    #[test]
    fn a_sleep_in_the_ui_thread_is_reported_with_its_action() {
        let (tx, rx) = std::sync::mpsc::channel();
        let w = FrameWatch::with_reporter(move |r| {
            let _ = tx.send(r);
        });
        {
            let _frame = w.frame();
            let _outer = action("Test-Hänger");
            let _inner = action("Graph neu bauen");
            std::thread::sleep(Duration::from_millis(HANG_MS + 1_500));
        }
        let wait = Duration::from_secs(30);
        let Report::Stall { ms, actions } = rx.recv_timeout(wait).unwrap() else {
            panic!("erst ui stall erwartet");
        };
        assert!(ms >= HANG_MS, "{ms}");
        assert_eq!(actions, ["Test-Hänger", "Graph neu bauen"]);
        let Report::Ended { ms, actions } = rx.recv_timeout(wait).unwrap() else {
            panic!("dann ui stall ended erwartet");
        };
        assert!(ms >= HANG_MS, "{ms}");
        assert_eq!(actions, ["Test-Hänger", "Graph neu bauen"]);
    }

    /// Unter Windows x64 kommt der Stack eines wartenden Threads samt Frames im eigenen Modul.
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn windows_reads_the_stack_of_a_waiting_thread() {
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            tid_tx.send(stack::current_tid()).unwrap();
            let _ = stop_rx.recv();
        });
        let tid = tid_rx.recv().unwrap();
        let frames = stack::capture(tid).unwrap();
        stop_tx.send(()).unwrap();
        t.join().unwrap();
        let exe = std::env::current_exe().unwrap();
        let exe = exe.file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(frames.len() >= 2, "{frames:?}");
        assert!(
            frames.iter().any(|f| f.to_lowercase().starts_with(&exe)),
            "{exe} fehlt in {frames:?}"
        );
        assert!(stack::capture(stack::current_tid()).is_err());
    }

    #[test]
    fn pause_time_is_taken_off_the_frame() {
        let w = FrameWatch::new();
        let t = PAUSED_TOTAL_MS.load(Ordering::Relaxed);
        let g = w.frame();
        let p = pause();
        std::thread::sleep(Duration::from_millis(20));
        drop(p);
        assert!(PAUSED_TOTAL_MS.load(Ordering::Relaxed) >= t + 20);
        // Der Frame war nur wegen der Pause lang: 0 ms, nicht langsam.
        drop(g);
        assert!(w.0.stats.lock().unwrap().0.max_ms < 5);
    }

    #[test]
    fn a_slow_frame_is_remembered_until_reported() {
        let w = FrameWatch::new();
        w.0.end(Duration::from_millis(SLOW_MS + 50));
        assert_eq!(w.0.slow.lock().unwrap().0, SLOW_MS + 50);
        w.0.end(Duration::from_millis(5));
        assert_eq!(w.0.slow.lock().unwrap().0, SLOW_MS + 50);
    }
}
