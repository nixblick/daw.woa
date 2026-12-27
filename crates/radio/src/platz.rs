//! Freier Platz für den Mitschnitt: Er soll die Platte nie ganz füllen.

use std::path::Path;

/// So viel bleibt auf der Platte frei; darunter hält der Mitschnitt mit Meldung an.
pub const RESERVE_BYTES: u64 = 300 * 1024 * 1024;

/// Volle Stunden Mitschnitt (Stereo, 16 Bit), die über der Reserve noch passen.
pub fn hours_left(free: u64, rate: u32) -> u64 {
    free.saturating_sub(RESERVE_BYTES) / (u64::from(rate.max(1)) * 4 * 3600)
}

/// Freie Bytes für diesen Nutzer auf der Platte von `dir` (`None`: unbekannt). Gibt es den Ordner
/// noch nicht (er entsteht beim ersten Mitschnitt), zählt der nächste vorhandene darüber.
#[cfg(windows)]
pub fn free_bytes(dir: &Path) -> Option<u64> {
    dir.ancestors().find(|p| p.exists()).and_then(free_in)
}

#[cfg(windows)]
fn free_in(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
    // Eine Netzwerkfreigabe geht nur mit `\\` am Ende.
    if wide.last() != Some(&u16::from(b'\\')) {
        wide.push(u16::from(b'\\'));
    }
    wide.push(0);
    let mut available = 0u64;
    // SAFETY: `wide` endet mit 0 und lebt bis zum Ende des Aufrufs; die ungenutzten Ausgaben
    // dürfen laut SDK null sein.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &raw mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

/// Außerhalb von Windows ohne neue Abhängigkeit nicht zu fragen: Dort endet der Mitschnitt
/// wie bisher erst mit dem Schreibfehler.
#[cfg(not(windows))]
pub fn free_bytes(_dir: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hours_keep_the_reserve() {
        let hour = 48_000 * 4 * 3600;
        assert_eq!(hours_left(RESERVE_BYTES, 48_000), 0);
        assert_eq!(hours_left(RESERVE_BYTES + hour * 8, 48_000), 8);
        assert_eq!(hours_left(0, 48_000), 0);
    }

    #[cfg(windows)]
    #[test]
    fn windows_reports_free_space() {
        let tmp = std::env::temp_dir();
        assert!(free_bytes(&tmp).is_some_and(|b| b > 0));
        assert!(free_bytes(&tmp.join("gibt/es/noch/nicht")).is_some_and(|b| b > 0));
    }
}
