//! Feste Codes für Meldungen und Bedienereignisse im Radio-Teil (#647). Hochgeladen werden
//! nur Code und Zahl, nie der Text der Meldung (`docs/telemetrie.md`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Meldung auf dem Schirm (`radio.msg.*`), Wert = wie oft seit Programmstart.
pub const MSG_COMMAND_LOST: &str = "radio.msg.command_lost";
/// Eine Bedienaktion scheiterte mit Meldung.
pub const MSG_PREVIEW_FAILED: &str = "radio.msg.preview_failed";
pub const MSG_DJ_FAILED: &str = "radio.msg.dj_failed";
pub const MSG_CART_KEY_FAILED: &str = "radio.msg.cart_key_failed";
pub const MSG_DECK_FAILED: &str = "radio.msg.deck_failed";
pub const MSG_CART_FAILED: &str = "radio.msg.cart_failed";
pub const MSG_PLAYLIST_FAILED: &str = "radio.msg.playlist_failed";
pub const MSG_M3U_FAILED: &str = "radio.msg.m3u_failed";
pub const MSG_VOICE_EDIT_FAILED: &str = "radio.msg.voice_edit_failed";
pub const MSG_RENAME_FAILED: &str = "radio.msg.rename_failed";
pub const MSG_CUE_FAILED: &str = "radio.msg.cue_failed";
pub const MSG_PLAYLIST_EMPTY: &str = "radio.msg.playlist_empty";
pub const MSG_TRACK_LOAD_FAILED: &str = "radio.msg.track_load_failed";
pub const MSG_DECK_LOAD_FAILED: &str = "radio.msg.deck_load_failed";
pub const MSG_CART_LOAD_FAILED: &str = "radio.msg.cart_load_failed";
pub const MSG_MEASURE_FAILED: &str = "radio.msg.measure_failed";
pub const MSG_GUESTS_NO_NETWORK: &str = "radio.msg.guests_no_network";
pub const MSG_GUESTS_FAILED: &str = "radio.msg.guests_failed";
pub const MSG_GUEST_NOTICE: &str = "radio.msg.guest_notice";
pub const MSG_RECORDING_FAILED: &str = "radio.msg.recording_failed";
pub const MSG_RECORDING_STOPPED: &str = "radio.msg.recording_stopped";
pub const MSG_RECORDING_DROPPED: &str = "radio.msg.recording_dropped";
pub const MSG_RECORDING_SPACE: &str = "radio.msg.recording_space";
pub const MSG_EVENT_MISSED: &str = "radio.msg.event_missed";
pub const MSG_EVENT_LOAD_FAILED: &str = "radio.msg.event_load_failed";
pub const MSG_VOICE_CHECK: &str = "radio.msg.voice_check";
pub const MSG_VOICE_SKIPPED: &str = "radio.msg.voice_skipped";
pub const MSG_VOICE_LOAD_FAILED: &str = "radio.msg.voice_load_failed";
pub const MSG_VOICE_EMPTY: &str = "radio.msg.voice_empty";
pub const MSG_PARTY_FAILED: &str = "radio.msg.party_failed";
pub const MSG_PARTY_LOAD_FAILED: &str = "radio.msg.party_load_failed";

/// Fehlerbanner des Pults (Oberfläche).
pub const MSG_OPEN_FAILED: &str = "radio.msg.open_failed";
pub const MSG_PFL_OFF: &str = "radio.msg.pfl_off";
pub const MSG_PFL_FAILED: &str = "radio.msg.pfl_failed";
pub const MSG_TRIGGER_FAILED: &str = "radio.msg.trigger_failed";
pub const MSG_TRIGGER_LOST: &str = "radio.msg.trigger_lost";
pub const MSG_PULT_MISSING: &str = "radio.msg.pult_missing";
pub const MSG_PULT_FAILED: &str = "radio.msg.pult_failed";
pub const MSG_PULT_LOST: &str = "radio.msg.pult_lost";
pub const MSG_PULT_MIC: &str = "radio.msg.pult_mic";
pub const MSG_AIR_FAILED: &str = "radio.msg.air_failed";
pub const MSG_NO_STATION: &str = "radio.msg.no_station";
pub const MSG_STREAMD_FAILED: &str = "radio.msg.streamd_failed";
/// woa-streamd endete mitten in der Sendung, die Oberfläche startet ihn neu.
pub const MSG_STREAMD_RESTARTED: &str = "radio.msg.streamd_restarted";
pub const MSG_RECONNECT_FAILED: &str = "radio.msg.reconnect_failed";
pub const MSG_CART_KEYS: &str = "radio.msg.cart_keys";
pub const MSG_OUTPUT_LOST: &str = "radio.msg.output_lost";
pub const MSG_SHOW_CHANGED_OUTSIDE: &str = "radio.msg.show_changed_outside";
pub const MSG_SHOW_LOAD_FAILED: &str = "radio.msg.show_load_failed";
pub const MSG_SAVE_FAILED: &str = "radio.msg.save_failed";
pub const MSG_MIC_BACK: &str = "radio.msg.mic_back";
pub const MSG_MIC_LOST: &str = "radio.msg.mic_lost";
pub const MSG_MIC_SILENT: &str = "radio.msg.mic_silent";
pub const MSG_MIC_RATE: &str = "radio.msg.mic_rate";
pub const MSG_MIC_FAILED: &str = "radio.msg.mic_failed";
pub const MSG_KEY_TAKEN: &str = "radio.msg.key_taken";
pub const MSG_DROP_FAILED: &str = "radio.msg.drop_failed";
/// Deck oder Cart gedrückt, die lange Datei lädt noch im Hintergrund.
pub const MSG_STILL_LOADING: &str = "radio.msg.still_loading";

/// Zeilen der Meldungszeile (Oberfläche), gemeldet beim Erscheinen.
pub const NOTICE_PULT_LOST: &str = "radio.notice.pult_lost";
pub const NOTICE_TRIGGER_LOST: &str = "radio.notice.trigger_lost";
pub const NOTICE_SILENT: &str = "radio.notice.stream_silent";
pub const NOTICE_EMERGENCY: &str = "radio.notice.emergency";
pub const NOTICE_EMERGENCY_EMPTY: &str = "radio.notice.emergency_empty";
pub const NOTICE_STREAM: &str = "radio.notice.stream";
pub const NOTICE_LINK: &str = "radio.notice.link";
pub const NOTICE_STUCK: &str = "radio.notice.stuck";
pub const NOTICE_PHONE: &str = "radio.notice.phone";
pub const NOTICE_OUTPUT: &str = "radio.notice.output";
pub const NOTICE_SAVE: &str = "radio.notice.save";
pub const NOTICE_OTHER: &str = "radio.notice.other";

/// Bedienereignisse. Wert = wie oft seit Programmstart.
pub const PLAYLIST_MOVE: &str = "radio.playlist.move";
pub const PLAYLIST_START: &str = "radio.playlist.start";
pub const PLAYLIST_STOP: &str = "radio.playlist.stop";
pub const PLAYLIST_END: &str = "radio.playlist.end";
/// Sendung war still, weil der nächste Titel noch lud; Wert = Millisekunden.
pub const PLAYLIST_HOLD: &str = "radio.playlist.hold";
pub const VOICE_CONFIRMED: &str = "radio.voice.confirmed";
/// Wert = 1.
pub const VOICE_SKIPPED: &str = "radio.voice.skipped";
/// Wert = Deck 0 bis 2.
pub const DECK_START: &str = "radio.deck.start";
pub const DECK_END: &str = "radio.deck.end";
/// Wert = Deck bzw. Grundcode (#645).
pub const DECK_RETURN_FIRED: &str = "radio.deck_return.fired";
pub const DECK_RETURN_SKIPPED: &str = "radio.deck_return.skipped";

/// Gesangseinsatz je gemessenem Titel: gefunden oder Grund, warum nicht. Wert = wie oft seit
/// Programmstart.
pub const VOCAL_FOUND: &str = "radio.vocal.found";
pub const VOCAL_NONE_LOW_RATE: &str = "radio.vocal.none.low_rate";
pub const VOCAL_NONE_QUIET: &str = "radio.vocal.none.quiet";
pub const VOCAL_NONE_NO_RISE: &str = "radio.vocal.none.no_rise";
pub const VOCAL_NONE_FROM_START: &str = "radio.vocal.none.from_start";
pub const VOCAL_NONE_UNCLEAR: &str = "radio.vocal.none.unclear";
pub const VOCAL_NONE_TOO_LATE: &str = "radio.vocal.none.too_late";
/// Cartwall-Satz gewechselt, Wert = Millisekunden bis alle Carts geladen sind.
pub const CART_SET_SWITCH_MS: &str = "radio.cart_set.switch_ms";

/// Cart gestartet oder von Hand gestoppt, Wert = Satz mal 100 plus Platz ([`cart_number`]).
pub const CART_START: &str = "radio.cart.start";
pub const CART_STOP: &str = "radio.cart.stop";

/// Taste gedrückt, die Datei lud noch: Millisekunden bis zum Start.
pub const PLAYLIST_WAIT_MS: &str = "radio.playlist.start_wait_ms";
pub const DECK_WAIT_MS: &str = "radio.deck.start_wait_ms";
pub const CART_WAIT_MS: &str = "radio.cart.start_wait_ms";
/// Ein Befehl wartete auf den Control-Thread (ab 150 ms), Wert = Millisekunden.
pub const COMMAND_WAIT_MS: &str = "radio.command.wait_ms";

/// Satz und Platz eines Carts in einer Zahl: 206 = Satz 2, Cart 6.
pub fn cart_number(set: usize, slot: usize) -> i64 {
    i64::try_from((set + 1) * 100 + slot + 1).unwrap_or(i64::MAX)
}

/// Code zum Ergebnis der Gesangsschätzung.
pub fn vocal_code(skip: Option<woa_dsp::analysis::vocal::VocalSkip>) -> &'static str {
    use woa_dsp::analysis::vocal::VocalSkip as S;
    match skip {
        None => VOCAL_FOUND,
        Some(S::LowRate) => VOCAL_NONE_LOW_RATE,
        Some(S::Quiet) => VOCAL_NONE_QUIET,
        Some(S::NoRise) => VOCAL_NONE_NO_RISE,
        Some(S::FromStart) => VOCAL_NONE_FROM_START,
        Some(S::Unclear) => VOCAL_NONE_UNCLEAR,
        Some(S::TooLate) => VOCAL_NONE_TOO_LATE,
    }
}

/// Zähler von woa-streamd (#651), Wert = Stand seit dessen Start.
pub const STREAM_RECONNECTS: &str = "radio.stream.reconnects";
pub const STREAM_BYTES_DROPPED: &str = "radio.stream.bytes_dropped";
pub const STREAM_LIVE_UNDERRUNS: &str = "radio.stream.live_underruns";
pub const STREAM_STALLS: &str = "radio.stream.stalls";
/// Pausen des Sende-Takts ab 0,5 s, Wert = Zahl seit dessen Start.
pub const STREAM_GAPS: &str = "radio.stream.gaps";
/// Zu jeder Meldung von [`STREAM_GAPS`]: Dauer, davon eigene Arbeit, freier Speicher des Rechners.
pub const STREAM_GAP_MS: &str = "radio.stream.gap_ms";
pub const STREAM_GAP_WORK_MS: &str = "radio.stream.gap_work_ms";
pub const STREAM_GAP_FREE_MB: &str = "radio.stream.gap_free_mb";

/// Pegel des Streams je 2 min: höchste Spitze, 1000 = 0 dBFS.
pub const STREAM_PEAK: &str = "radio.stream.peak_permille";
/// Lautheit des Streams je 2 min, 140 = -14,0 LUFS.
pub const STREAM_LOUDNESS: &str = "radio.stream.lufs_tenths";
/// Verbindung zum Sendeserver steht.
pub const STREAMD_CONNECTED: &str = "radio.streamd.connected";
/// Notfall-Playlist vorbei, Wert = Sekunden.
pub const STREAMD_EMERGENCY_OFF: &str = "radio.streamd.emergency_off";
/// Rechner während der Sendung, je 2 min der schlechteste Wert.
pub const MACHINE_MEM_FREE_MB: &str = "radio.machine.mem_free_mb";
pub const MACHINE_MEM_USED_PCT: &str = "radio.machine.mem_used_pct";
pub const MACHINE_CPU_MAX_PCT: &str = "radio.machine.cpu_max_pct";
pub const MACHINE_CPU_AVG_PCT: &str = "radio.machine.cpu_avg_pct";
pub const MACHINE_DISK_WAIT_MS: &str = "radio.machine.disk_wait_ms";
/// Zahl der Kerne; 1 = am Netz, 0 = Akku; Takt in Prozent des Nenntakts (Mittel).
pub const MACHINE_CORES: &str = "radio.machine.cores";
pub const MACHINE_ON_MAINS: &str = "radio.machine.on_mains";
pub const MACHINE_CLOCK_PCT: &str = "radio.machine.clock_pct";
/// Eigene Last des Sendeprozesses je 2 min, 1000 = alle Kerne voll.
pub const STREAMD_CPU: &str = "radio.streamd.cpu_permille";
/// Zu jeder Pause des Sende-Takts (`radio.streamd.loop_gap`): Warten auf den Empfang vom Pult in
/// Millisekunden und Zahl der in dieser Runde kodierten Blöcke zu 20 ms.
pub const STREAMD_GAP_LOCK_MS: &str = "radio.streamd.loop_gap_lock_ms";
pub const STREAMD_GAP_BLOCKS: &str = "radio.streamd.loop_gap_blocks";
/// Dazu die eigene Rechenzeit des Sende-Takts in Millisekunden: viel weniger als die Pause heißt,
/// er bekam keinen Kern oder wartete auf ausgelagerten Speicher.
pub const STREAMD_GAP_CPU_MS: &str = "radio.streamd.loop_gap_cpu_ms";
/// Alle Cart-Sätze liegen im Speicher (oder was hineinpasst), Wert = MB.
pub const CART_STOCK_MB: &str = "radio.cart_stock_mb";
/// Stand der abschaltbaren Neuerungen ([`crate::tuning`]), Wert 1 = an.
pub const OPTION_CART_STOCK: &str = "radio.option.cart_stock";
pub const OPTION_SPARE_TITLES: &str = "radio.option.spare_titles";
pub const OPTION_GENTLE_LOADING: &str = "radio.option.gentle_loading";
pub const OPTION_REUSE_MEASURED: &str = "radio.option.reuse_measured";
pub const OPTION_PROMPT_AIR: &str = "radio.option.prompt_air";
/// Mitschnitt beginnt (1) bzw. endet (Sekunden).
pub const RECORDING_START: &str = "radio.recording.start";
pub const RECORDING_STOP: &str = "radio.recording.stop";
/// Ein Schreibvorgang des Mitschnitts dauerte so viele Millisekunden (ab 500, höchstens einmal je
/// Minute). Er hält nur den Mitschnitt auf.
pub const RECORDING_SLOW_MS: &str = "radio.recording.slow_ms";
/// Bevorstehender Ton war ausgelagert und wurde rechtzeitig zurückgeholt, Wert = Millisekunden
/// der längsten Runde ([`crate::warm`]).
pub const MEMORY_PAGED_MS: &str = "radio.memory.paged_ms";

/// Alle Codes oben (Test: jeder passiert den Scrubber und steht in `docs/telemetrie.md`).
pub const ALL: &[&str] = &[
    MSG_COMMAND_LOST,
    MSG_PREVIEW_FAILED,
    MSG_DJ_FAILED,
    MSG_CART_KEY_FAILED,
    MSG_DECK_FAILED,
    MSG_CART_FAILED,
    MSG_PLAYLIST_FAILED,
    MSG_M3U_FAILED,
    MSG_VOICE_EDIT_FAILED,
    MSG_RENAME_FAILED,
    MSG_CUE_FAILED,
    MSG_PLAYLIST_EMPTY,
    MSG_TRACK_LOAD_FAILED,
    MSG_DECK_LOAD_FAILED,
    MSG_CART_LOAD_FAILED,
    MSG_MEASURE_FAILED,
    MSG_GUESTS_NO_NETWORK,
    MSG_GUESTS_FAILED,
    MSG_GUEST_NOTICE,
    MSG_RECORDING_FAILED,
    MSG_RECORDING_STOPPED,
    MSG_RECORDING_DROPPED,
    MSG_RECORDING_SPACE,
    MSG_EVENT_MISSED,
    MSG_EVENT_LOAD_FAILED,
    MSG_VOICE_CHECK,
    MSG_VOICE_SKIPPED,
    MSG_VOICE_LOAD_FAILED,
    MSG_VOICE_EMPTY,
    MSG_PARTY_FAILED,
    MSG_PARTY_LOAD_FAILED,
    MSG_OPEN_FAILED,
    MSG_PFL_OFF,
    MSG_PFL_FAILED,
    MSG_TRIGGER_FAILED,
    MSG_TRIGGER_LOST,
    MSG_PULT_MISSING,
    MSG_PULT_FAILED,
    MSG_PULT_LOST,
    MSG_PULT_MIC,
    MSG_AIR_FAILED,
    MSG_NO_STATION,
    MSG_STREAMD_FAILED,
    MSG_STREAMD_RESTARTED,
    MSG_RECONNECT_FAILED,
    MSG_CART_KEYS,
    MSG_OUTPUT_LOST,
    MSG_SHOW_CHANGED_OUTSIDE,
    MSG_SHOW_LOAD_FAILED,
    MSG_SAVE_FAILED,
    MSG_MIC_BACK,
    MSG_MIC_LOST,
    MSG_MIC_SILENT,
    MSG_MIC_RATE,
    MSG_MIC_FAILED,
    MSG_KEY_TAKEN,
    MSG_DROP_FAILED,
    MSG_STILL_LOADING,
    NOTICE_PULT_LOST,
    NOTICE_TRIGGER_LOST,
    NOTICE_SILENT,
    NOTICE_EMERGENCY,
    NOTICE_EMERGENCY_EMPTY,
    NOTICE_STREAM,
    NOTICE_LINK,
    CART_STOCK_MB,
    OPTION_CART_STOCK,
    OPTION_SPARE_TITLES,
    OPTION_GENTLE_LOADING,
    OPTION_REUSE_MEASURED,
    OPTION_PROMPT_AIR,
    NOTICE_STUCK,
    NOTICE_PHONE,
    NOTICE_OUTPUT,
    NOTICE_SAVE,
    NOTICE_OTHER,
    PLAYLIST_MOVE,
    PLAYLIST_START,
    PLAYLIST_STOP,
    PLAYLIST_END,
    PLAYLIST_HOLD,
    VOICE_CONFIRMED,
    VOICE_SKIPPED,
    DECK_START,
    DECK_END,
    DECK_RETURN_FIRED,
    DECK_RETURN_SKIPPED,
    STREAM_RECONNECTS,
    STREAM_BYTES_DROPPED,
    STREAM_LIVE_UNDERRUNS,
    STREAM_STALLS,
    STREAM_GAPS,
    STREAM_GAP_MS,
    STREAM_GAP_WORK_MS,
    STREAM_GAP_FREE_MB,
    STREAM_PEAK,
    STREAM_LOUDNESS,
    STREAMD_CONNECTED,
    STREAMD_EMERGENCY_OFF,
    MACHINE_MEM_FREE_MB,
    MACHINE_MEM_USED_PCT,
    MACHINE_CPU_MAX_PCT,
    MACHINE_CPU_AVG_PCT,
    MACHINE_DISK_WAIT_MS,
    MACHINE_CORES,
    MACHINE_ON_MAINS,
    MACHINE_CLOCK_PCT,
    STREAMD_CPU,
    STREAMD_GAP_LOCK_MS,
    STREAMD_GAP_BLOCKS,
    STREAMD_GAP_CPU_MS,
    RECORDING_START,
    RECORDING_STOP,
    RECORDING_SLOW_MS,
    MEMORY_PAGED_MS,
    VOCAL_FOUND,
    VOCAL_NONE_LOW_RATE,
    VOCAL_NONE_QUIET,
    VOCAL_NONE_NO_RISE,
    VOCAL_NONE_FROM_START,
    VOCAL_NONE_UNCLEAR,
    VOCAL_NONE_TOO_LATE,
    CART_SET_SWITCH_MS,
    CART_START,
    CART_STOP,
    PLAYLIST_WAIT_MS,
    DECK_WAIT_MS,
    CART_WAIT_MS,
    COMMAND_WAIT_MS,
];

/// Bis hierher geht jedes Auftreten raus, danach nur noch bei Zweierpotenzen: eine Meldung,
/// die in jedem Takt wiederkommt, flutet so weder die Queue noch den Server.
const EVERY: i64 = 20;

/// Zählerstände aus der Status-Datei von woa-streamd.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamCounters {
    pub pid: u32,
    pub reconnects: u64,
    pub bytes_dropped: u64,
    pub live_underruns: u64,
    pub stalls: u64,
    pub gaps: u64,
    pub gap_ms: u64,
    pub gap_work_ms: u64,
    pub gap_free_mb: Option<u64>,
}

/// Höchstens so oft je Code: bei hängender Leitung wächst der Zähler bei jedem Lesen.
pub const STREAM_EVERY: Duration = Duration::from_secs(10);

/// Meldet gewachsene Zähler von woa-streamd (#651). Gebremste Stände gehen beim nächsten
/// Aufruf nach Ablauf von [`STREAM_EVERY`] raus.
#[derive(Debug, Default)]
pub struct StreamWatch {
    pid: u32,
    sent: [u64; 5],
    next: [Option<Instant>; 5],
}

impl StreamWatch {
    pub fn observe(&mut self, c: StreamCounters, now: Instant) {
        if c.pid != self.pid {
            *self = Self {
                pid: c.pid,
                ..Self::default()
            };
        }
        let values = [
            (STREAM_RECONNECTS, c.reconnects),
            (STREAM_BYTES_DROPPED, c.bytes_dropped),
            (STREAM_LIVE_UNDERRUNS, c.live_underruns),
            (STREAM_STALLS, c.stalls),
            (STREAM_GAPS, c.gaps),
        ];
        for (i, (art, v)) in values.into_iter().enumerate() {
            // Kleiner als gemeldet: Zähler haben neu begonnen.
            if v < self.sent[i] {
                self.sent[i] = 0;
            }
            if v > self.sent[i] && self.next[i].is_none_or(|t| now >= t) {
                tracing::info!(
                    art = art,
                    wert = i64::try_from(v).unwrap_or(i64::MAX),
                    "stream counter"
                );
                self.sent[i] = v;
                self.next[i] = Some(now + STREAM_EVERY);
                if art == STREAM_GAPS {
                    for (art, v) in [
                        (STREAM_GAP_MS, Some(c.gap_ms)),
                        (STREAM_GAP_WORK_MS, Some(c.gap_work_ms)),
                        (STREAM_GAP_FREE_MB, c.gap_free_mb),
                    ] {
                        if let Some(v) = v {
                            let wert = i64::try_from(v).unwrap_or(i64::MAX);
                            tracing::info!(art = art, wert = wert, "stream gap");
                        }
                    }
                }
            }
        }
    }
}

/// Zählt je Code und schreibt das Upload-Ereignis.
#[derive(Debug, Default)]
pub struct Codes {
    seen: HashMap<&'static str, i64>,
    /// Kein Ereignis (Offline-Rendern ist keine Bedienung).
    pub quiet: bool,
}

impl Codes {
    /// Zählt `art` und liefert die neue Zahl.
    pub fn count(&mut self, art: &'static str) -> i64 {
        let n = self.seen.entry(art).or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    /// Ein Auftreten von `art`, Wert = Zahl seit Programmstart.
    pub fn emit(&mut self, art: &'static str) {
        let n = self.count(art);
        if !self.quiet && (n <= EVERY || (n & (n - 1)) == 0) {
            tracing::info!(art = art, wert = n, "radio code");
        }
    }
}
