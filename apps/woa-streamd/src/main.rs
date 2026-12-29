//! Stream-Prozess mit Notfall-Playlist.
//!
//! `woa-streamd [--config <config.json>] [--data-dir <ordner>]`
//!
//! Liest den Schlüssel `stream` aus `config.json`, meldet sich beim Shoutcast-Server an und
//! sendet, bis die Oberfläche „Sendung beenden“ schickt. Läuft getrennt von der
//! Oberfläche weiter, wenn diese abstürzt (dann Notfall-Playlist).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use woa_stream::StreamConfig;
use woa_telemetry::UploadConfig;

/// So oft liest der Prozess nach, ob der Nutzer dem Senden noch zustimmt.
const CONSENT_EVERY: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    woa_radio::warm::return_freed_memory();
    let mut config = woa_radio::config_dir().join("config.json");
    let mut data_dir = woa_radio::data_dir();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" => match args.next() {
                Some(p) => config = PathBuf::from(p),
                None => return usage(),
            },
            "--data-dir" => match args.next() {
                Some(p) => data_dir = PathBuf::from(p),
                None => return usage(),
            },
            "--version" => {
                println!("woa-streamd {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ => return usage(),
        }
    }
    // Warnungen des Sendeprozesses lagen bis 0.42.74 nur auf dem Rechner des Nutzers. Die
    // Oberfläche wartet beim Beenden 1,5 s auf diesen Prozess, der letzte Upload also kürzer.
    let upload = upload_config(&config).map(|c| UploadConfig {
        shutdown_wait: Duration::from_secs(1),
        ..c
    });
    if upload.is_some() {
        follow_consent(config.clone());
    }
    let _telemetry = match woa_telemetry::init(&data_dir.join("logs").join("streamd"), upload) {
        Ok(t) => Some(t),
        Err(e) => {
            eprintln!("woa-streamd: Log nicht verfügbar: {e}");
            None
        }
    };
    // Ohne Fenster gilt der Prozess für Windows als Hintergrund: Auf einem ausgelasteten Rechner
    // bekam er bis zu 20 s keine Rechenzeit, und in der Sendung fehlte Ton.
    woa_radio::process::no_throttling();
    woa_radio::process::raise_priority();
    let cfg = match StreamConfig::load_from(&config) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(art = "radio.streamd.config_unreadable", error = %e, "config unreadable");
            eprintln!("woa-streamd: {e}");
            return ExitCode::from(2);
        }
    };
    tracing::info!(version = env!("CARGO_PKG_VERSION"), server = %cfg.label(), "woa-streamd start");
    match woa_stream::daemon::run(cfg, &data_dir, Arc::new(AtomicBool::new(false))) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(art = "radio.streamd.failed", error = %e, "woa-streamd failed");
            eprintln!("woa-streamd: {e}");
            ExitCode::from(1)
        }
    }
}

/// Zustimmung und Ziel aus der `config.json` der App; `None` heißt: nichts senden.
fn upload_config(config: &Path) -> Option<UploadConfig> {
    UploadConfig::from_app_config(&std::fs::read_to_string(config).ok()?)
}

/// Zieht der Nutzer die Zustimmung während der Sendung zurück, hört auch dieser Prozess auf.
fn follow_consent(config: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("woa-streamd-consent".into())
        .spawn(move || {
            loop {
                std::thread::sleep(CONSENT_EVERY);
                woa_telemetry::set_upload_enabled(upload_config(&config).is_some());
            }
        });
    if let Err(e) = spawned {
        eprintln!("woa-streamd: {e}");
    }
}

fn usage() -> ExitCode {
    eprintln!("Aufruf: woa-streamd [--config <config.json>] [--data-dir <ordner>]");
    ExitCode::from(2)
}
