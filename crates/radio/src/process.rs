//! Der eigene Prozess gegenüber dem Betriebssystem: Vorrang, Energiesparen, eigene Rechenzeit.
//!
//! Windows 11 drosselt Prozesse, deren Fenster nicht vorn ist (EcoQoS, gröbere Zeitgeber). Beim
//! Wechsel zum Explorer knisterte so der Ton. Die App und der Sendeprozess, der gar kein Fenster
//! hat, sagen beim Start: nicht drosseln, Zeitgeber-Auflösung behalten. Die Audio-Threads meldet
//! cpal zusätzlich als „Pro Audio“ (MMCSS, Feature `realtime`) an.
//!
//! Ohne neue Abhängigkeit, nur Aufrufe in kernel32. Fehler stehen im Log, der Start geht weiter.

use std::time::{Duration, Instant};

/// Schaltet die Drosselung für diesen Prozess ab.
#[cfg(windows)]
pub fn no_throttling() {
    #[repr(C)]
    struct ProcessPowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }
    const PROCESS_POWER_THROTTLING: i32 = 4;
    const CURRENT_VERSION: u32 = 1;
    const EXECUTION_SPEED: u32 = 0x1;
    const IGNORE_TIMER_RESOLUTION: u32 = 0x4;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetProcessInformation(
            process: *mut std::ffi::c_void,
            class: i32,
            info: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
    }

    // Maske gesetzt, Zustand 0: diese Drosselungen sind ausdrücklich aus.
    let state = ProcessPowerThrottlingState {
        version: CURRENT_VERSION,
        control_mask: EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION,
        state_mask: 0,
    };
    // SAFETY: Pseudo-Handle des eigenen Prozesses; die Struktur lebt bis zum Ende des Aufrufs
    // und hat das von Windows erwartete Layout (drei u32).
    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            PROCESS_POWER_THROTTLING,
            (&raw const state).cast(),
            std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
        )
    };
    if ok == 0 {
        tracing::warn!(
            art = "radio.process.throttled",
            error = %std::io::Error::last_os_error(),
            "power throttling not disabled"
        );
    } else {
        tracing::info!("power throttling disabled");
    }
}

#[cfg(not(windows))]
pub fn no_throttling() {}

/// Eine Stufe mehr Vorrang für den ganzen Prozess (Windows: „höher als normal“).
///
/// Für den Sendeprozess: Er braucht kaum Rechenzeit, aber pünktlich. Bewusst nicht „hoch“ oder
/// „Echtzeit“, damit er nie die Oberfläche oder Treiber verdrängt.
#[cfg(windows)]
pub fn raise_priority() {
    const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetPriorityClass(process: *mut std::ffi::c_void, class: u32) -> i32;
    }
    // SAFETY: Pseudo-Handle des eigenen Prozesses, sonst nur eine Zahl.
    let ok = unsafe { SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) };
    if ok == 0 {
        tracing::warn!(
            art = "radio.process.priority_failed",
            error = %std::io::Error::last_os_error(),
            "priority not raised"
        );
    } else {
        tracing::info!("priority raised");
    }
}

#[cfg(not(windows))]
pub fn raise_priority() {}

/// Der laufende Thread darf warten: Titel im Voraus laden, messen. Auf zwei Kernen nahm das Laden
/// langer Titel sonst dem Sendemix die Rechenzeit (31.12.2026). Nicht für Titel, auf die jemand
/// gerade wartet.
pub fn background_thread() {
    set_thread_priority(-1);
}

/// Der laufende Thread braucht wenig, aber pünktlich (Sendemix an den Sendeprozess).
pub fn prompt_thread() {
    set_thread_priority(1);
}

/// -1 = `THREAD_PRIORITY_BELOW_NORMAL`, 1 = `THREAD_PRIORITY_ABOVE_NORMAL`.
#[cfg(windows)]
fn set_thread_priority(level: i32) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut std::ffi::c_void;
        fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
    }
    // SAFETY: Pseudo-Handle des eigenen Threads, sonst nur eine Zahl.
    if unsafe { SetThreadPriority(GetCurrentThread(), level) } == 0 {
        tracing::warn!(
            art = "radio.process.priority_failed",
            error = %std::io::Error::last_os_error(),
            "thread priority not set"
        );
    }
}

#[cfg(not(windows))]
fn set_thread_priority(_level: i32) {}

/// Zahl der Kerne (mit Hyper-Threading), mindestens 1.
pub fn cores() -> u64 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u64)
}

/// Eigene Prozessorlast zwischen zwei Abfragen.
#[derive(Debug, Default)]
pub struct CpuMeter {
    last: Option<(Duration, Instant)>,
}

impl CpuMeter {
    /// Anteil dieses Prozesses an allen Kernen seit der letzten Abfrage in Promille: 1000 = alle
    /// Kerne voll, bei 8 Kernen ist ein voller Kern 125. Geteilt durch zehn passt der Wert zu
    /// `radio.machine.cpu_avg_pct`. Die erste Abfrage liefert `None`.
    pub fn permille(&mut self) -> Option<u64> {
        let new = (cpu_time()?, Instant::now());
        let (cpu, at) = self.last.replace(new)?;
        share_permille(new.0.checked_sub(cpu)?, new.1.duration_since(at), cores())
    }
}

fn share_permille(cpu: Duration, wall: Duration, cores: u64) -> Option<u64> {
    let all = wall.as_micros() * u128::from(cores);
    let p = (cpu.as_micros() * 1000).checked_div(all)?;
    u64::try_from(p.min(1000)).ok()
}

/// Rechenzeit dieses Prozesses seit seinem Start, alle Threads zusammen.
#[cfg(target_os = "linux")]
fn cpu_time() -> Option<Duration> {
    parse_self_stat(&std::fs::read_to_string("/proc/self/stat").ok()?)
}

/// `utime` und `stime` in Ticks; der Kernel meldet sie an Programme immer als 1/100 s.
#[cfg(target_os = "linux")]
fn parse_self_stat(stat: &str) -> Option<Duration> {
    // Der Programmname in Klammern darf Leerzeichen enthalten.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let kernel: u64 = fields.next()?.parse().ok()?;
    Some(Duration::from_millis((user + kernel) * 10))
}

#[cfg(windows)]
fn cpu_time() -> Option<Duration> {
    /// `FILETIME` (minwindef.h), Einheit 100 ns.
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    impl FileTime {
        fn value(&self) -> u64 {
            u64::from(self.high) << 32 | u64::from(self.low)
        }
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn GetProcessTimes(
            process: *mut std::ffi::c_void,
            created: *mut FileTime,
            ended: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    let (mut created, mut ended) = (FileTime::default(), FileTime::default());
    let (mut kernel, mut user) = (FileTime::default(), FileTime::default());
    // SAFETY: Pseudo-Handle des eigenen Prozesses; die vier Strukturen leben bis zum Ende des
    // Aufrufs und haben das SDK-Layout.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &raw mut created,
            &raw mut ended,
            &raw mut kernel,
            &raw mut user,
        )
    };
    (ok != 0).then(|| Duration::from_nanos((kernel.value() + user.value()).saturating_mul(100)))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn cpu_time() -> Option<Duration> {
    None
}

/// Ob der Rechner am Netz hängt; `None` wenn unbekannt oder ohne Akku nicht feststellbar.
#[cfg(windows)]
pub fn on_mains() -> Option<bool> {
    /// `SYSTEM_POWER_STATUS` (winbase.h).
    #[repr(C)]
    #[derive(Default)]
    struct PowerStatus {
        ac_line: u8,
        battery_flag: u8,
        battery_percent: u8,
        system_flag: u8,
        battery_seconds: u32,
        battery_full_seconds: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemPowerStatus(status: *mut PowerStatus) -> i32;
    }
    let mut s = PowerStatus::default();
    // SAFETY: Die Struktur lebt bis zum Ende des Aufrufs und hat das SDK-Layout.
    let ok = unsafe { GetSystemPowerStatus(&raw mut s) };
    // 255 heißt unbekannt.
    match (ok, s.ac_line) {
        (0, _) => None,
        (_, 0) => Some(false),
        (_, 1) => Some(true),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
pub fn on_mains() -> Option<bool> {
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).ok();
    let mut found = None;
    for e in std::fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        if read(e.path().join("type")).is_some_and(|t| t.trim() == "Mains") {
            let on = read(e.path().join("online")).is_some_and(|o| o.trim() == "1");
            found = Some(found.unwrap_or(false) || on);
        }
    }
    found
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn on_mains() -> Option<bool> {
    None
}

/// Takt des Prozessors in Prozent seines Nenntakts, Mittel aller Kerne. Deutlich unter 100 bei
/// hoher Last heißt: Der Rechner bremst sich selbst (Hitze, Akku, Energiesparplan).
#[cfg(windows)]
pub fn clock_pct() -> Option<u64> {
    /// `PROCESSOR_POWER_INFORMATION` (powerbase.h), eine je Kern.
    #[repr(C)]
    #[derive(Clone, Default)]
    struct CorePower {
        number: u32,
        max_mhz: u32,
        current_mhz: u32,
        mhz_limit: u32,
        max_idle_state: u32,
        current_idle_state: u32,
    }
    const PROCESSOR_INFORMATION: i32 = 11;
    #[link(name = "powrprof")]
    unsafe extern "system" {
        fn CallNtPowerInformation(
            level: i32,
            input: *const std::ffi::c_void,
            input_len: u32,
            output: *mut std::ffi::c_void,
            output_len: u32,
        ) -> i32;
    }
    let mut all = vec![CorePower::default(); usize::try_from(cores()).ok()?];
    let len = u32::try_from(std::mem::size_of_val(all.as_slice())).ok()?;
    // SAFETY: Ohne Eingabe; der Puffer lebt bis zum Ende des Aufrufs, hat das SDK-Layout und
    // `len` nennt seine Größe in Bytes. Ist er zu klein, schreibt Windows nichts und meldet es.
    let status = unsafe {
        CallNtPowerInformation(
            PROCESSOR_INFORMATION,
            std::ptr::null(),
            0,
            all.as_mut_ptr().cast(),
            len,
        )
    };
    if status != 0 {
        return None;
    }
    let sum = |f: fn(&CorePower) -> u32| all.iter().map(|c| u64::from(f(c))).sum::<u64>();
    (sum(|c| c.current_mhz) * 100).checked_div(sum(|c| c.max_mhz))
}

#[cfg(target_os = "linux")]
pub fn clock_pct() -> Option<u64> {
    let (mut now, mut max) = (0u64, 0u64);
    for core in 0..cores() {
        let read = |name: &str| -> Option<u64> {
            let p = format!("/sys/devices/system/cpu/cpu{core}/cpufreq/{name}");
            std::fs::read_to_string(p).ok()?.trim().parse().ok()
        };
        now += read("scaling_cur_freq")?;
        max += read("cpuinfo_max_freq")?;
    }
    (now * 100).checked_div(max)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn clock_pct() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_share_counts_all_cores() {
        let s = Duration::from_secs;
        assert_eq!(share_permille(s(5), s(5), 8), Some(125));
        assert_eq!(share_permille(s(40), s(5), 8), Some(1000));
        assert_eq!(share_permille(s(1), s(0), 8), None);
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn a_busy_process_is_measured() {
        let mut m = CpuMeter::default();
        assert_eq!(m.permille(), None, "erste Abfrage");
        // Bis Rechenzeit messbar ist, statt eine feste Zeit zu warten.
        let before = cpu_time().unwrap_or_default();
        let mut x = 1u64;
        while cpu_time().unwrap_or_default() < before + Duration::from_millis(100) {
            for i in 0..100_000u64 {
                x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(i));
            }
        }
        let p = m.permille();
        assert!(p.is_some_and(|p| (1..=1000).contains(&p)), "{p:?}");
    }

    /// Auf einem Rechner ohne Akku oder in einer VM darf beides fehlen, aber nie Unsinn liefern.
    #[test]
    fn power_values_are_plausible_or_missing() {
        assert!(cores() >= 1);
        assert!(
            clock_pct().is_none_or(|p| (1..=300).contains(&p)),
            "{:?}",
            clock_pct()
        );
        let _ = on_mains();
        // Darf nie abbrechen.
        no_throttling();
        raise_priority();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_name_with_spaces_does_not_shift_the_fields() {
        let s = "42 (woa (x) y) S 1 2 3 4 5 6 7 8 9 10 250 50 0 0 20 0 9 0";
        assert_eq!(parse_self_stat(s), Some(Duration::from_secs(3)));
    }
}
