//! Where every browser data root lives.
//!
//! A run with `FERRYX_DATA_DIR` set (QA, tests, a second isolated instance) keeps all browser
//! data under that directory: the app and page webviews' data folders, named profiles, the
//! Chromium engine's profiles, the library and the window state. Without it nothing moves:
//! roots stay at the app data dir, and the webviews keep the platform default folder
//! (`%LOCALAPPDATA%\<identifier>` for WebView2, the identifier's dir for WebKitGTK).
//!
//! Every named profile lives under Ferryx's unified app-managed profile directory
//! ([`app_profile_dir`], `<data>/browser-profiles/<id>`). On Windows and Linux a system-webview
//! named profile keeps its files under that folder (separate WebView2 environment so browser
//! arguments never meet the app environment's), while its Chromium engine user data lives in
//! `<data>/browser-profiles/<id>/chromium` ([`cef_profile_dir`], keeping pre-existing
//! `<data>/browser-cef/<id>` directories intact non-destructively). macOS has no named WebKit
//! store, so a named profile opens on Chromium there (`ipc::browser::requested_engine`).
//!
//! WebView2 lets `WEBVIEW2_USER_DATA_FOLDER` replace the folder of every environment the process
//! creates. Left in place it puts every profile in one folder, where the first environment with
//! other arguments fails with `HRESULT_FROM_WIN32(ERROR_INVALID_STATE)` (0x8007139F) and the
//! profiles would share cookies anyway. The Windows app therefore takes it out of its
//! environment at startup ([`adopt_webview2_folder_override`]) and keeps the folder it named for
//! the app webview and the default profile, where WebView2 had put them before.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// WebView2's process-wide user data folder override.
pub const WEBVIEW2_USER_DATA_FOLDER_VAR: &str = "WEBVIEW2_USER_DATA_FOLDER";

static ADOPTED_WEBVIEW2_FOLDER: OnceLock<PathBuf> = OnceLock::new();

/// Removes [`WEBVIEW2_USER_DATA_FOLDER_VAR`] from this process's environment and returns the
/// folder it named (`None` when unset or empty).
pub fn take_webview2_folder_override() -> Option<PathBuf> {
    let folder = std::env::var_os(WEBVIEW2_USER_DATA_FOLDER_VAR).filter(|dir| !dir.is_empty());
    std::env::remove_var(WEBVIEW2_USER_DATA_FOLDER_VAR);
    folder.map(PathBuf::from)
}

/// Called once at app startup, before any webview exists: the override's folder becomes the
/// shared webview folder ([`shared_webview_dir`]) and stops overriding the profiles' own.
pub fn adopt_webview2_folder_override() {
    if let Some(folder) = take_webview2_folder_override() {
        let _ = ADOPTED_WEBVIEW2_FOLDER.set(folder);
    }
}

/// The isolation override, ignored when empty.
pub fn isolated_root(env: Option<&OsStr>) -> Option<PathBuf> {
    env.filter(|dir| !dir.is_empty()).map(PathBuf::from)
}

/// The browser data root: the isolation override, else the app data dir.
pub fn data_root(
    env: Option<&OsStr>,
    app_data_dir: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    isolated_root(env).or_else(app_data_dir)
}

/// Canonical app-managed profile directory (`<root>/browser-profiles/<profile_id>`).
pub fn app_profile_dir(root: &Path, profile_id: &str) -> PathBuf {
    root.join("browser-profiles").join(profile_id)
}

/// A named profile's system-webview data folder (same app-managed profile directory).
pub fn named_profile_dir(root: &Path, profile_id: &str) -> PathBuf {
    app_profile_dir(root, profile_id)
}

/// The WebView2 data folder of private system-webview tabs on Windows. InPrivate stores no site
/// data there; the folder only gives private tabs their own environment and browser args.
#[cfg(any(target_os = "windows", test, feature = "test-support"))]
pub fn private_webview_dir(root: &Path) -> PathBuf {
    root.join("browser-private-webview")
}

/// Serializes the tests that change WebView2's environment variables.
#[cfg(any(test, feature = "test-support"))]
pub static WEBVIEW2_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Legacy pre-unification Chromium profile directory (`<root>/browser-cef/<profile_id>`).
pub fn legacy_cef_profile_dir(root: &Path, profile_id: &str) -> PathBuf {
    root.join("browser-cef").join(profile_id)
}

/// A profile's Chromium engine user data under Ferryx's app-managed profile tree
/// (`<root>/browser-profiles/<profile_id>/chromium`).
///
/// Non-destructive compatibility: if an existing install already stored profile data in the
/// legacy `<root>/browser-cef/<profile_id>` directory and has no unified `chromium` directory
/// yet, keep using the legacy path in place so existing cookies, logins and extensions survive
/// untouched without moving or deleting profile directories.
pub fn cef_profile_dir(root: &Path, profile_id: &str) -> PathBuf {
    let unified = app_profile_dir(root, profile_id).join("chromium");
    if unified.is_dir() {
        return unified;
    }
    let legacy = legacy_cef_profile_dir(root, profile_id);
    if legacy.is_dir() {
        return legacy;
    }
    unified
}

/// The data folder of the app webview and of the default page webviews (and of private ones
/// off Windows): an adopted WebView2 folder override, else the isolated root's. `None` keeps the
/// platform default so existing installs keep their data.
pub fn shared_webview_dir(env: Option<&OsStr>) -> Option<PathBuf> {
    shared_webview_dir_in(ADOPTED_WEBVIEW2_FOLDER.get().map(PathBuf::as_path), env)
}

fn shared_webview_dir_in(adopted: Option<&Path>, env: Option<&OsStr>) -> Option<PathBuf> {
    adopted
        .map(Path::to_path_buf)
        .or_else(|| isolated_root(env).map(|root| root.join("webview")))
}

/// The window-state file. `None` keeps the plugin's default under the app config dir.
pub fn window_state_file(env: Option<&OsStr>) -> Option<PathBuf> {
    isolated_root(env).map(|root| root.join(".window-state.json"))
}

/// A WKWebsiteDataStore identifier for an isolated folder (macOS has no data folder option):
/// the same folder always maps to the same store.
pub fn data_store_identifier(dir: &Path) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(dir.to_string_lossy().as_bytes());
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    // RFC 4122 version 4 / variant bits, so the bytes are a well-formed UUID.
    id[6] = (id[6] & 0x0f) | 0x40;
    id[8] = (id[8] & 0x3f) | 0x80;
    id
}

/// The app identifier of `tauri.conf.json`: the desktop app's data dir is
/// `<platform data dir>/<identifier>`, so the daemon reads the same value the app is built with.
fn app_identifier() -> Option<String> {
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../../../../src-tauri/tauri.conf.json")).ok()?;
    config.get("identifier")?.as_str().map(str::to_owned)
}

/// The browser data root of a process with no Tauri app (the daemon): the isolation override,
/// else the same app data dir the desktop app resolves, so both find one engine install.
pub fn process_data_root() -> Option<PathBuf> {
    data_root(std::env::var_os("FERRYX_DATA_DIR").as_deref(), || {
        Some(dirs::data_dir()?.join(app_identifier()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn env(value: &str) -> Option<OsString> {
        Some(OsString::from(value))
    }

    #[test]
    fn the_webview2_folder_override_leaves_the_environment_and_keeps_its_folder() {
        let _env = WEBVIEW2_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = std::env::var_os(WEBVIEW2_USER_DATA_FOLDER_VAR);
        let forced = std::env::temp_dir().join("ferryx-forced-webview2");
        std::env::set_var(WEBVIEW2_USER_DATA_FOLDER_VAR, &forced);
        let taken = take_webview2_folder_override();
        let left = std::env::var_os(WEBVIEW2_USER_DATA_FOLDER_VAR);
        std::env::set_var(WEBVIEW2_USER_DATA_FOLDER_VAR, "");
        let empty = take_webview2_folder_override();
        let left_empty = std::env::var_os(WEBVIEW2_USER_DATA_FOLDER_VAR);
        if let Some(value) = saved {
            std::env::set_var(WEBVIEW2_USER_DATA_FOLDER_VAR, value);
        }
        assert_eq!(taken, Some(forced.clone()));
        assert_eq!(
            left, None,
            "WebView2 would still force every profile into one folder"
        );
        assert_eq!(empty, None);
        assert_eq!(left_empty, None);

        let isolated = env("isolated");
        assert_eq!(
            shared_webview_dir_in(Some(&forced), isolated.as_deref()),
            Some(forced.clone())
        );
        assert_eq!(
            shared_webview_dir_in(None, isolated.as_deref()),
            Some(PathBuf::from("isolated").join("webview"))
        );
        assert_ne!(
            Some(named_profile_dir(Path::new("isolated"), "qa")),
            shared_webview_dir_in(Some(&forced), isolated.as_deref())
        );
    }

    #[test]
    fn the_override_roots_every_browser_dir() {
        let root = std::env::temp_dir().join("ferryx-isolated");
        let value = env(root.to_str().expect("utf-8 temp dir"));
        let resolved = data_root(value.as_deref(), || {
            panic!("the app data dir must not be consulted")
        })
        .expect("root");
        assert_eq!(resolved, root);
        assert_eq!(
            named_profile_dir(&resolved, "work"),
            root.join("browser-profiles").join("work")
        );
        assert_eq!(
            cef_profile_dir(&resolved, "default"),
            root.join("browser-profiles")
                .join("default")
                .join("chromium")
        );
        assert_eq!(
            private_webview_dir(&resolved),
            root.join("browser-private-webview")
        );
        assert_ne!(
            Some(private_webview_dir(&resolved)),
            shared_webview_dir(value.as_deref())
        );
        assert_eq!(
            shared_webview_dir(value.as_deref()),
            Some(root.join("webview"))
        );
        assert_eq!(
            window_state_file(value.as_deref()),
            Some(root.join(".window-state.json"))
        );
        for dir in [
            named_profile_dir(&resolved, "work"),
            cef_profile_dir(&resolved, "default"),
            shared_webview_dir(value.as_deref()).expect("webview dir"),
            private_webview_dir(&resolved),
        ] {
            assert!(
                dir.starts_with(&root),
                "{} escapes the isolated root",
                dir.display()
            );
        }
    }

    #[test]
    fn without_the_override_existing_locations_are_kept() {
        let app_data = PathBuf::from("app-data");
        for unset in [None, env("")] {
            assert_eq!(
                data_root(unset.as_deref(), || Some(app_data.clone())),
                Some(app_data.clone())
            );
            assert_eq!(shared_webview_dir(unset.as_deref()), None);
            assert_eq!(window_state_file(unset.as_deref()), None);
            assert_eq!(isolated_root(unset.as_deref()), None);
        }
        assert_eq!(
            named_profile_dir(&app_data, "work"),
            app_data.join("browser-profiles").join("work")
        );
        assert_eq!(
            cef_profile_dir(&app_data, "work"),
            app_data
                .join("browser-profiles")
                .join("work")
                .join("chromium")
        );
    }

    #[test]
    fn cef_profile_dir_keeps_existing_legacy_profile_and_prefers_app_managed_dir_for_new_profiles()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        // Fresh app-managed profile lives under browser-profiles/<id>/chromium.
        assert_eq!(
            cef_profile_dir(dir.path(), "work"),
            dir.path()
                .join("browser-profiles")
                .join("work")
                .join("chromium")
        );
        // Existing legacy browser-cef/<id> directory is preserved non-destructively.
        let legacy = legacy_cef_profile_dir(dir.path(), "default");
        std::fs::create_dir_all(&legacy).expect("create legacy dir");
        assert_eq!(cef_profile_dir(dir.path(), "default"), legacy);
    }

    #[test]
    fn a_store_identifier_is_stable_per_folder_and_a_v4_uuid() {
        let a = data_store_identifier(Path::new("/qa/a/webview"));
        assert_eq!(a, data_store_identifier(Path::new("/qa/a/webview")));
        assert_ne!(a, data_store_identifier(Path::new("/qa/b/webview")));
        assert_eq!(a[6] >> 4, 4);
        assert_eq!(a[8] >> 6, 0b10);
    }

    /// The daemon's data root follows the identifier the app is configured with, not a copy.
    #[test]
    fn the_daemon_reads_the_app_identifier_from_the_tauri_config() {
        let identifier = app_identifier().expect("app config names an identifier");
        assert!(!identifier.is_empty());
        assert!(
            !identifier.contains(['/', '\\']),
            "{identifier} is one path segment"
        );
    }
}
