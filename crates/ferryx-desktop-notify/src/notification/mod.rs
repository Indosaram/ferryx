//! Native desktop notification and attention domain.
//!
//! [`actor::DesktopNotificationActor`] owns the single-authority
//! [`ferryx_notify::AttentionKernel`]. OS banner submission, audio playback, and
//! Dock/tray badge mutations stay `pub(super)` inside this module so no
//! external caller can bypass the actor.

pub use ferryx_notify::activation;
pub use ferryx_notify::badge;
pub use ferryx_notify::capture_guard;
pub use ferryx_notify::notification_model as model;
pub use ferryx_notify::permission;
pub use ferryx_notify::settings_store;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use ferryx_notify::waiter_registry;

pub mod actor;
mod audio;
#[cfg(target_os = "macos")]
pub mod macos_delegate;
mod macos_dock;
#[cfg(target_os = "macos")]
mod macos_submission;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod notify_rust_adapter;

pub use activation::NotificationActivations;
pub use actor::{
    BrowserApprovalAlert, DesktopNotificationActor, NoopNotificationWindowRouter,
    NoopRemotePresenceHook, NotificationWindowRouter, RemotePresenceHook,
    ATTENTION_SNAPSHOT_UPDATED_EVENT, NOTIFICATION_SETTINGS_CHANGED_EVENT,
};
pub use model::*;
pub use permission::*;

/// Installs the macOS `UNUserNotificationCenter` delegate for click & foreground
/// presentation handling.
#[cfg(target_os = "macos")]
pub fn install_macos_notification_delegate(
    activations: std::sync::Arc<NotificationActivations>,
) -> Option<objc2::rc::Retained<macos_delegate::FerryxNotificationDelegate>> {
    if permission::macos::has_bundle_identity() {
        Some(macos_delegate::install_delegate(activations))
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
