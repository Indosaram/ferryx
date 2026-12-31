//! The phone app's native cores, without Tauri types. `mobile/src-tauri` wraps them in commands.

uniffi::setup_scaffolding!();

#[cfg(target_os = "android")]
pub mod android;
pub mod api;
pub mod attach_bridge;
pub mod biometric;
pub mod car_bridge;
pub mod mail;
pub mod media_proxy;
pub mod platform;
pub mod preview_proxy;
pub mod push;
pub mod push_seal;
pub mod runtime;
