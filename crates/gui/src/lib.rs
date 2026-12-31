//! egui-Oberfläche (M0-Prototyp): Spurliste, Undo/Redo, Datei, Autosave, Feedback.
//!
//! Die Logik steckt fensterunabhängig in [`state`] und [`feedback`] (testbar ohne
//! Display); [`app`] ist nur die dünne eframe-Schicht darüber.

pub mod abnahme;
mod air_trouble;
pub mod akkorde;
pub mod analysis;
pub mod app;
mod assistant_ui;
pub mod automation;
pub mod beats;
pub mod browser;
mod chat_ui;
pub mod clock_editor;
pub mod controls;
pub mod covers;
pub mod cue_editor;
pub mod elevenlabs_ui;
mod emergency_ui;
pub(crate) mod esc;
pub mod event_editor;
pub mod exit;
pub mod export_dialog;
pub mod feedback;
pub mod fragen;
pub mod hoerer;
mod input_watch;
pub mod instance;
/// Alter Pfad des Jingle-Assistenten, jetzt [`widgets::wizard`].
pub use widgets::wizard as jingle_assistent;
pub mod jingle_fx;
mod ki_setup;
mod ki_ui;
pub mod library;
pub mod manage;
pub mod mcp_live;
pub mod ordner;
mod os_drop;
mod outputs;
mod outputs_ui;
pub mod party;
mod phone;
/// Alter Pfad der Piano-Roll, jetzt [`widgets::piano_roll`].
pub use widgets::piano_roll as pianoroll;
pub mod player;
pub mod probeton;
pub mod produktionen;
pub mod protokoll;
pub mod radio;
pub mod remote;
pub mod sendeprotokoll;
pub mod settings;
mod sources;
pub mod state;
mod stream_ui;
pub mod tag_editor;
pub mod theme;
pub mod timeline;
pub mod titel_tab;
pub mod track_export;
pub mod update;
pub mod vocal_ui;
pub mod voice_editor;
pub mod widgets;
mod wishes;
mod xrun;

pub use app::WoaApp;
pub use feedback::{GuiConfig, Mode, PflOutput};
pub use phone::PhoneInput;
pub use state::AppState;
