//! Native notification and desktop attention domain.
//!
//! [`actor::DesktopNotificationActor`] owns the single-authority
//! [`ferryx_notify::AttentionKernel`]. OS banner submission, audio playback, and
//! Dock/tray badge mutations stay `pub(super)` inside this module so no
//! external caller can bypass the actor.

pub mod activation;
#[cfg(feature = "desktop")]
pub mod actor;
#[cfg(feature = "desktop")]
mod audio;
/// Screen-capture / privacy suppression of alerts; desktop capture is honestly `Unknown`.
pub mod capture_guard;
#[cfg(target_os = "macos")]
mod macos_delegate;
#[cfg(feature = "desktop")]
mod macos_dock;
#[cfg(target_os = "macos")]
mod macos_submission;
pub mod model;
#[cfg(all(feature = "desktop", any(target_os = "windows", target_os = "linux")))]
mod notify_rust_adapter;
pub mod permission;
#[cfg(feature = "desktop")]
pub mod settings_store;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub mod waiter_registry;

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
pub fn install_macos_notification_delegate(
    activations: std::sync::Arc<NotificationActivations>,
) -> Option<objc2::rc::Retained<macos_delegate::FerryxNotificationDelegate>> {
    if permission::macos::has_bundle_identity() {
        Some(macos_delegate::install_delegate(activations))
    } else {
        None
    }
}

/// Open the OS notification settings for Ferryx.
///
/// Deliberately narrow: the target is fixed per platform and never accepted
/// from the frontend, so this cannot become a general URI-open primitive.
pub fn open_system_notification_settings() -> OpenSystemSettingsResult {
    open_system_notification_settings_with_launcher(|program, args| {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            run_opener(program, args)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (program, args);
            false
        }
    })
}

/// Notifications pane target used by macOS 12 and earlier, where the pane is
/// not addressable per application.
pub const MACOS_LEGACY_NOTIFICATION_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.notifications";

/// Notification settings deep link for a given macOS version and bundle identity.
pub fn macos_notification_settings_url(major_version: isize, bundle_id: Option<&str>) -> String {
    if major_version >= 13 {
        if let Some(id) = bundle_id.map(str::trim).filter(|id| !id.is_empty()) {
            return format!(
                "x-apple.systempreferences:com.apple.Notifications-Settings.extension?id={id}"
            );
        }
    }
    MACOS_LEGACY_NOTIFICATION_SETTINGS_URL.to_string()
}

pub fn open_system_notification_settings_with_launcher(
    launch: impl FnOnce(&str, &[&str]) -> bool,
) -> OpenSystemSettingsResult {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSBundle, NSProcessInfo};

        let major_version = NSProcessInfo::processInfo()
            .operatingSystemVersion()
            .majorVersion;
        let bundle_id = permission::macos::has_bundle_identity()
            .then(|| {
                NSBundle::mainBundle()
                    .bundleIdentifier()
                    .map(|id| id.to_string())
            })
            .flatten();

        open_macos_notification_settings_for(major_version, bundle_id.as_deref(), launch)
    }

    #[cfg(target_os = "windows")]
    {
        if launch("cmd", &["/C", "start", "", "ms-settings:notifications"]) {
            return OpenSystemSettingsResult {
                opened: true,
                reason: None,
            };
        }
        OpenSystemSettingsResult {
            opened: false,
            reason: Some("could not open Windows notification settings".into()),
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = launch;
        OpenSystemSettingsResult {
            opened: false,
            reason: Some("unsupported".into()),
        }
    }
}

pub fn open_macos_notification_settings_for(
    major_version: isize,
    bundle_id: Option<&str>,
    launch: impl FnOnce(&str, &[&str]) -> bool,
) -> OpenSystemSettingsResult {
    let url = macos_notification_settings_url(major_version, bundle_id);
    if launch("open", &[url.as_str()]) {
        return OpenSystemSettingsResult {
            opened: true,
            reason: None,
        };
    }
    OpenSystemSettingsResult {
        opened: false,
        reason: Some("could not open macOS notification settings".into()),
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[allow(dead_code)]
pub fn run_opener(program: &str, args: &[&str]) -> bool {
    crate::util::no_window_command(program)
        .args(args)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests;
