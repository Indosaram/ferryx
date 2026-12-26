//! Native notification and desktop attention domain.
//!
//! Headless models, permissions, settings persistence, capture guard, activation
//! queue, and click waiter registry live in [`ferryx_notify`] (Tauri-free so
//! `ferryx-cli --no-default-features` compiles cleanly). The desktop actor,
//! audio playback, OS banners, and Dock badge live in [`ferryx_desktop_notify`]
//! behind the `desktop` feature.

pub use ferryx_notify::activation;
pub use ferryx_notify::badge;
pub use ferryx_notify::capture_guard;
pub use ferryx_notify::notification_model as model;
pub use ferryx_notify::permission;
pub use ferryx_notify::settings_store;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use ferryx_notify::waiter_registry;

#[cfg(feature = "desktop")]
pub mod actor;

pub use activation::NotificationActivations;
#[cfg(feature = "desktop")]
pub use actor::{
    DesktopNotificationActor, ATTENTION_SNAPSHOT_UPDATED_EVENT, NOTIFICATION_SETTINGS_CHANGED_EVENT,
};
pub use model::*;
pub use permission::*;

/// Installs the macOS `UNUserNotificationCenter` delegate for click & foreground
/// presentation handling.
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use ferryx_desktop_notify::notification::install_macos_notification_delegate;
