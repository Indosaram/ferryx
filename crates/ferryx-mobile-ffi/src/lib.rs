//! The phone app's native cores, without Tauri types. `mobile/src-tauri` wraps them in commands.

uniffi::setup_scaffolding!();

#[cfg(target_os = "android")]
pub mod android;
pub mod biometric;
pub mod platform;
pub mod push_seal;
pub mod runtime;
