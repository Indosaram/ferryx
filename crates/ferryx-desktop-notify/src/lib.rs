//! Desktop notification actor, OS banner/dock/audio adapters, and cross-platform tray/hotkey
//! for Ferryx.
//!
//! Optional desktop-only crate behind `src-tauri`'s `desktop` feature so headless `ferryx-cli`
//! (`--no-default-features`) never links Tauri, Rodio, notify-rust, or GTK/AppIndicator.

pub mod notification;
pub mod tray;
