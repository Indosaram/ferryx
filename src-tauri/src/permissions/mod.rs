use serde::{Deserialize, Serialize};
#[cfg(target_os = "macos")]
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionStatus {
    Granted,
    Denied,
    NotDetermined,
    Unsupported,
    /// The OS manages this externally; Ferryx cannot query it authoritatively.
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionItemStatus {
    pub status: PermissionStatus,
    pub granted: bool,
    pub can_request: bool,
    pub can_open_settings: bool,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonPermissionsSnapshot {
    pub full_disk_access: PermissionStatus,
    pub accessibility: PermissionStatus,
    pub screen_recording: PermissionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemPermissionsStatus {
    pub platform: String,
    pub full_disk_access: PermissionItemStatus,
    pub accessibility: PermissionItemStatus,
    pub screen_recording: PermissionItemStatus,
    pub notifications: PermissionItemStatus,
    pub all_granted: bool,
    pub daemon_tcc_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_bundle_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenPermissionsSettingsResult {
    pub opened: bool,
    pub target: String,
    pub reason: Option<String>,
}

/// Resolve the macOS home directory used by the Full Disk Access probe.
///
/// macOS-only: `check_full_disk_access` is its sole caller. A future non-macOS
/// caller must also resolve `USERPROFILE` (Windows does not set `HOME`),
/// mirroring the home fallback used elsewhere in the crate.
#[cfg(target_os = "macos")]
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(target_os = "macos")]
pub fn check_full_disk_access() -> PermissionStatus {
    let Some(home) = home_dir() else {
        return PermissionStatus::NotDetermined;
    };
    let safari_dir = home.join("Library/Safari");
    if safari_dir.exists() {
        match std::fs::read_dir(&safari_dir) {
            Ok(_) => PermissionStatus::Granted,
            Err(err) if err.raw_os_error() == Some(libc::EPERM) => PermissionStatus::Denied,
            Err(_) => PermissionStatus::NotDetermined,
        }
    } else {
        let suggestions = home.join("Library/Suggestions");
        if suggestions.exists() {
            match std::fs::read_dir(&suggestions) {
                Ok(_) => PermissionStatus::Granted,
                Err(err) if err.raw_os_error() == Some(libc::EPERM) => PermissionStatus::Denied,
                Err(_) => PermissionStatus::NotDetermined,
            }
        } else {
            PermissionStatus::NotDetermined
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn check_full_disk_access() -> PermissionStatus {
    PermissionStatus::Unsupported
}

#[cfg(target_os = "macos")]
pub fn check_accessibility() -> PermissionStatus {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    if unsafe { AXIsProcessTrusted() } {
        PermissionStatus::Granted
    } else {
        PermissionStatus::Denied
    }
}

#[cfg(not(target_os = "macos"))]
pub fn check_accessibility() -> PermissionStatus {
    PermissionStatus::Unsupported
}

#[cfg(target_os = "macos")]
pub fn check_screen_recording() -> PermissionStatus {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    if unsafe { CGPreflightScreenCaptureAccess() } {
        PermissionStatus::Granted
    } else {
        PermissionStatus::Denied
    }
}

#[cfg(not(target_os = "macos"))]
pub fn check_screen_recording() -> PermissionStatus {
    PermissionStatus::Unsupported
}

#[cfg(target_os = "macos")]
pub fn request_screen_recording() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGRequestScreenCaptureAccess() -> bool;
    }
    unsafe { CGRequestScreenCaptureAccess() }
}

#[cfg(not(target_os = "macos"))]
pub fn request_screen_recording() -> bool {
    false
}

#[cfg(target_os = "macos")]
pub fn current_bundle_identity() -> (Option<String>, Option<String>) {
    use objc2_foundation::NSBundle;

    let bundle = NSBundle::mainBundle();
    let bundle_id = bundle
        .bundleIdentifier()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let bundle_name = bundle
        .infoDictionary()
        .and_then(|dict| {
            let key = objc2_foundation::NSString::from_str("CFBundleName");
            dict.objectForKey(&key)
                .and_then(|obj| obj.downcast::<objc2_foundation::NSString>().ok())
                .map(|s| s.to_string())
        })
        .filter(|s| !s.is_empty());
    (bundle_id, bundle_name)
}

#[cfg(not(target_os = "macos"))]
pub fn current_bundle_identity() -> (Option<String>, Option<String>) {
    (None, None)
}

/// Samples TCC permissions owned by the daemon process (`Ferryx Daemon.app` on macOS).
pub fn daemon_permissions_snapshot() -> DaemonPermissionsSnapshot {
    let (bundle_id, bundle_name) = current_bundle_identity();
    DaemonPermissionsSnapshot {
        full_disk_access: check_full_disk_access(),
        accessibility: check_accessibility(),
        screen_recording: check_screen_recording(),
        bundle_id,
        bundle_name,
    }
}

/// Pure zero-I/O host platform identifier (`"macos"`, `"windows"`, or `"linux"`).
pub fn current_host_platform() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "linux"
    }
}

#[cfg(target_os = "macos")]
pub fn request_accessibility() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        static kAXTrustedCheckOptionPrompt: *const std::ffi::c_void;
        fn AXIsProcessTrustedWithOptions(options: *const std::ffi::c_void) -> bool;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: *const std::ffi::c_void;
        fn CFDictionaryCreate(
            allocator: *const std::ffi::c_void,
            keys: *const *const std::ffi::c_void,
            values: *const *const std::ffi::c_void,
            numValues: isize,
            keyCallBacks: *const std::ffi::c_void,
            valueCallBacks: *const std::ffi::c_void,
        ) -> *const std::ffi::c_void;
        fn CFRelease(cf: *const std::ffi::c_void);
        static kCFTypeDictionaryKeyCallBacks: std::ffi::c_void;
        static kCFTypeDictionaryValueCallBacks: std::ffi::c_void;
    }

    unsafe {
        let keys = [kAXTrustedCheckOptionPrompt];
        let values = [kCFBooleanTrue];
        let dict = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        let trusted = AXIsProcessTrustedWithOptions(dict);
        if !dict.is_null() {
            CFRelease(dict);
        }
        trusted
    }
}

#[cfg(not(target_os = "macos"))]
pub fn request_accessibility() -> bool {
    false
}

/// Map a notification permission DTO to a UI-facing permission item.
///
/// Off-macOS the provider is non-authoritative: the OS manages notification
/// access externally, so we report `Unknown` (never a fake `can_request` that
/// would render a dead "Enable Notifications" button) while still exposing an
/// "open settings" affordance where one exists.
fn notification_item(
    platform: &str,
    raw: &crate::notification::NotificationPermissionStatusDto,
) -> PermissionItemStatus {
    const DEFAULT_DESC: &str =
        "Allows desktop alerts for agent task completions, background builds, and version updates.";

    if !raw.supported {
        return PermissionItemStatus {
            status: PermissionStatus::Unsupported,
            granted: false,
            can_request: false,
            can_open_settings: false,
            description: "Desktop notifications require a bundled Ferryx app on this platform."
                .to_string(),
        };
    }

    if raw.authoritative {
        return match raw.authorization {
            crate::notification::NotificationAuthorization::Authorized
            | crate::notification::NotificationAuthorization::Provisional => PermissionItemStatus {
                status: PermissionStatus::Granted,
                granted: true,
                can_request: false,
                can_open_settings: true,
                description: DEFAULT_DESC.to_string(),
            },
            crate::notification::NotificationAuthorization::Denied => PermissionItemStatus {
                status: PermissionStatus::Denied,
                granted: false,
                can_request: false,
                can_open_settings: true,
                description: DEFAULT_DESC.to_string(),
            },
            crate::notification::NotificationAuthorization::NotDetermined
            | crate::notification::NotificationAuthorization::Unknown => PermissionItemStatus {
                status: PermissionStatus::NotDetermined,
                granted: false,
                can_request: true,
                can_open_settings: true,
                description: DEFAULT_DESC.to_string(),
            },
        };
    }

    let description = match platform {
        "windows" => {
            "Windows manages per-app notification access in Settings > System > Notifications."
        }
        "linux" => {
            "Desktop notifications are managed by the desktop environment; most setups need no per-app grant."
        }
        _ => DEFAULT_DESC,
    };

    PermissionItemStatus {
        status: PermissionStatus::Unknown,
        granted: false,
        can_request: false,
        can_open_settings: raw.can_open_settings,
        description: description.to_string(),
    }
}

pub fn get_system_permissions_status() -> SystemPermissionsStatus {
    get_system_permissions_status_with_daemon(None)
}

pub fn get_system_permissions_status_with_daemon(
    daemon: Option<DaemonPermissionsSnapshot>,
) -> SystemPermissionsStatus {
    crate::notification::invalidate_permission_cache();

    let platform = current_host_platform().to_string();
    let (fda_status, ax_status, sr_status, daemon_tcc_source, daemon_bundle_name) = match daemon {
        Some(snap) => (
            snap.full_disk_access,
            snap.accessibility,
            snap.screen_recording,
            if cfg!(target_os = "macos") {
                "daemon".to_string()
            } else {
                "not_applicable".to_string()
            },
            snap.bundle_name
                .or_else(|| cfg!(target_os = "macos").then(|| "Ferryx Daemon".to_string())),
        ),
        None => (
            check_full_disk_access(),
            check_accessibility(),
            check_screen_recording(),
            if cfg!(target_os = "macos") {
                "gui_fallback".to_string()
            } else {
                "not_applicable".to_string()
            },
            cfg!(target_os = "macos").then(|| "Ferryx Daemon".to_string()),
        ),
    };

    let notif_raw = crate::notification::platform_permission_provider().status();
    let notifications = notification_item(&platform, &notif_raw);

    let fda_granted = fda_status == PermissionStatus::Granted;
    let ax_granted = ax_status == PermissionStatus::Granted;
    let sr_granted = sr_status == PermissionStatus::Granted;
    let notif_granted = notifications.granted;

    #[cfg(target_os = "macos")]
    let all_granted = fda_granted && ax_granted && sr_granted && notif_granted;
    #[cfg(not(target_os = "macos"))]
    let all_granted = notif_granted;

    #[cfg(target_os = "macos")]
    let deep_links = true;
    #[cfg(not(target_os = "macos"))]
    let deep_links = false;

    SystemPermissionsStatus {
        platform,
        full_disk_access: PermissionItemStatus {
            status: fda_status,
            granted: fda_granted,
            can_request: false,
            can_open_settings: deep_links,
            description: "Allows Ferryx Daemon's terminal subagents, worktrees, and git tools to read project files without folder access prompts. Restart Ferryx Daemon after changing.".to_string(),
        },
        accessibility: PermissionItemStatus {
            status: ax_status,
            granted: ax_granted,
            can_request: cfg!(target_os = "macos") && !ax_granted,
            can_open_settings: deep_links,
            description: "Allows Ferryx Daemon to inject Remote Desktop keyboard/mouse input and manage automation.".to_string(),
        },
        screen_recording: PermissionItemStatus {
            status: sr_status,
            granted: sr_granted,
            can_request: cfg!(target_os = "macos") && !sr_granted,
            can_open_settings: deep_links,
            description: "Allows Ferryx Daemon to capture the display and system audio during Remote Desktop sessions. Restart Ferryx Daemon after granting.".to_string(),
        },
        notifications,
        all_granted,
        daemon_tcc_source,
        daemon_bundle_name,
    }
}

pub fn open_system_settings_for_target(target: &str) -> OpenPermissionsSettingsResult {
    open_system_settings_for_target_with_launcher(target, |program, args| {
        crate::util::no_window_command(program)
            .args(args)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    })
}

/// Settings routing with an injected launch boundary for non-desktop contract tests.
#[doc(hidden)]
pub fn open_system_settings_for_target_with_launcher(
    target: &str,
    mut launch: impl FnMut(&str, &[&str]) -> bool,
) -> OpenPermissionsSettingsResult {
    // Linux has no supported launcher; retain the same injectable API on every target.
    let _ = &mut launch;
    #[cfg(target_os = "macos")]
    {
        if target == "notifications" {
            let notif_result =
                crate::notification::open_system_notification_settings_with_launcher(|p, a| {
                    launch(p, a)
                });
            return OpenPermissionsSettingsResult {
                opened: notif_result.opened,
                target: target.to_string(),
                reason: notif_result.reason,
            };
        }

        let url = match target {
            "full_disk_access" | "fullDiskAccess" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"
            }
            "accessibility" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            "screen_recording" | "screenRecording" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            "calendars" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Calendars"
            }
            "microphone" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
            }
            "camera" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Camera",
            "local_network" | "localNetwork" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork"
            }
            _ => {
                return OpenPermissionsSettingsResult {
                    opened: false,
                    target: target.to_string(),
                    reason: Some(format!("unknown settings target: {target}")),
                };
            }
        };

        let opened = launch("open", &[url]);

        OpenPermissionsSettingsResult {
            opened,
            target: target.to_string(),
            reason: if opened {
                None
            } else {
                Some("failed to launch open command".to_string())
            },
        }
    }

    #[cfg(target_os = "windows")]
    {
        let uri = match target {
            "notifications" => Some("ms-settings:notifications"),
            "microphone" => Some("ms-settings:privacy-microphone"),
            "camera" => Some("ms-settings:privacy-webcam"),
            _ => None,
        };
        if let Some(uri) = uri {
            let opened = launch("cmd", &["/C", "start", "", uri]);
            OpenPermissionsSettingsResult {
                opened,
                target: target.to_string(),
                reason: if opened {
                    None
                } else {
                    Some("failed to launch Windows settings".to_string())
                },
            }
        } else {
            OpenPermissionsSettingsResult {
                opened: false,
                target: target.to_string(),
                reason: Some("target unsupported on Windows".to_string()),
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        OpenPermissionsSettingsResult {
            opened: false,
            target: target.to_string(),
            reason: Some("target unsupported on Linux".to_string()),
        }
    }
}

#[cfg(test)]
mod notification_item_tests {
    use super::*;
    use crate::notification::{
        NotificationAuthorization, NotificationPermissionStatusDto, NotificationPlatform,
    };

    fn authoritative(auth: NotificationAuthorization) -> NotificationPermissionStatusDto {
        NotificationPermissionStatusDto {
            platform: NotificationPlatform::Macos,
            supported: true,
            authorization: auth,
            alerts_enabled: None,
            sounds_enabled: None,
            badges_enabled: None,
            requested: auth != NotificationAuthorization::NotDetermined,
            authoritative: true,
            can_open_settings: true,
        }
    }

    #[test]
    fn authoritative_authorized_is_granted() {
        let item = notification_item(
            "macos",
            &authoritative(NotificationAuthorization::Authorized),
        );
        assert_eq!(item.status, PermissionStatus::Granted);
        assert!(item.granted);
        assert!(!item.can_request);
        assert!(item.can_open_settings);
    }

    #[test]
    fn authoritative_provisional_is_granted() {
        let item = notification_item(
            "macos",
            &authoritative(NotificationAuthorization::Provisional),
        );
        assert_eq!(item.status, PermissionStatus::Granted);
        assert!(item.granted);
        assert!(!item.can_request);
        assert!(item.can_open_settings);
    }

    #[test]
    fn authoritative_denied_is_denied() {
        let item = notification_item("macos", &authoritative(NotificationAuthorization::Denied));
        assert_eq!(item.status, PermissionStatus::Denied);
        assert!(!item.granted);
        assert!(!item.can_request);
        assert!(item.can_open_settings);
    }

    #[test]
    fn authoritative_not_determined_can_request() {
        let item = notification_item(
            "macos",
            &authoritative(NotificationAuthorization::NotDetermined),
        );
        assert_eq!(item.status, PermissionStatus::NotDetermined);
        assert!(!item.granted);
        assert!(item.can_request);
        assert!(item.can_open_settings);
    }

    #[test]
    fn non_authoritative_windows_is_unknown_with_settings() {
        let raw =
            NotificationPermissionStatusDto::non_authoritative(NotificationPlatform::Windows, true);
        let item = notification_item("windows", &raw);
        assert_eq!(item.status, PermissionStatus::Unknown);
        assert!(!item.granted);
        assert!(!item.can_request);
        assert!(item.can_open_settings);
    }

    #[test]
    fn non_authoritative_linux_is_unknown_no_settings() {
        let raw =
            NotificationPermissionStatusDto::non_authoritative(NotificationPlatform::Linux, false);
        let item = notification_item("linux", &raw);
        assert_eq!(item.status, PermissionStatus::Unknown);
        assert!(!item.granted);
        assert!(!item.can_request);
        assert!(!item.can_open_settings);
    }

    #[test]
    fn unsupported_unbundled_notifications_map_to_unsupported() {
        let raw = NotificationPermissionStatusDto::unsupported(NotificationPlatform::Macos);
        let item = notification_item("macos", &raw);
        assert_eq!(item.status, PermissionStatus::Unsupported);
        assert!(!item.granted);
        assert!(!item.can_request);
        assert!(!item.can_open_settings);
    }

    #[test]
    fn daemon_snapshot_overrides_tcc_items_and_records_source() {
        let status = get_system_permissions_status_with_daemon(Some(DaemonPermissionsSnapshot {
            full_disk_access: PermissionStatus::Granted,
            accessibility: PermissionStatus::Granted,
            screen_recording: PermissionStatus::Denied,
            bundle_id: Some("com.ferryx.app.daemon".into()),
            bundle_name: Some("Ferryx Daemon".into()),
        }));
        assert_eq!(status.full_disk_access.status, PermissionStatus::Granted);
        assert!(status.full_disk_access.granted);
        assert_eq!(status.accessibility.status, PermissionStatus::Granted);
        assert!(!status.accessibility.can_request);
        assert_eq!(status.screen_recording.status, PermissionStatus::Denied);
        assert!(!status.screen_recording.granted);
        assert_eq!(
            status.screen_recording.can_request,
            cfg!(target_os = "macos")
        );
        assert_eq!(status.daemon_bundle_name.as_deref(), Some("Ferryx Daemon"));
        #[cfg(target_os = "macos")]
        assert_eq!(status.daemon_tcc_source, "daemon");
    }
}
