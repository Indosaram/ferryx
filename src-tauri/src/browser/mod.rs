pub mod adoption;
pub mod agent;
#[cfg(feature = "desktop")]
pub mod auth_session {
    pub use ferryx_browser_desktop::browser::auth_session::{
        supports, AuthCallback, AuthSessionOutcome,
    };

    pub async fn run<R: tauri::Runtime>(
        app: &tauri::AppHandle<R>,
        authorize_url: String,
        callback: AuthCallback,
    ) -> AuthSessionOutcome {
        super::desktop_hooks::ensure_installed();
        ferryx_browser_desktop::browser::auth_session::run(app, authorize_url, callback).await
    }
}
pub mod bridge {
    pub use ferryx_browser::browser::bridge::*;

    #[cfg(all(
        feature = "desktop",
        not(any(target_os = "macos", target_os = "linux", target_os = "windows"))
    ))]
    pub use ferryx_browser_desktop::browser::bridge::fallback;
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    pub use ferryx_browser_desktop::browser::bridge::linux;
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    pub use ferryx_browser_desktop::browser::bridge::macos;
    #[cfg(all(feature = "desktop", target_os = "windows"))]
    pub use ferryx_browser_desktop::browser::bridge::windows;
    #[cfg(feature = "desktop")]
    pub use ferryx_browser_desktop::browser::bridge::{
        add_page_document_start_script, eval_in_world, forget_webview, DocumentStartDone,
        EVAL_READY_TIMEOUT,
    };

    #[cfg(feature = "desktop")]
    pub(crate) fn install<R: tauri::Runtime>(
        webview: &tauri::Webview<R>,
        ctx: &BridgeInstallCtx,
    ) -> TrustedBridgeKind {
        super::desktop_hooks::ensure_installed();
        ferryx_browser_desktop::browser::bridge::install(webview, ctx)
    }
}
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser_desktop::browser::cef_engine;
#[cfg(all(
    test,
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
mod cef_engine_print_tests;
pub use ferryx_browser::browser::certificate_overrides;
pub use ferryx_browser::browser::cookies;
#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::codec_fallback;
pub mod data_paths {
    pub use ferryx_browser_host::browser::data_paths::*;

    #[cfg(feature = "desktop")]
    pub use ferryx_browser_desktop::browser::data_paths::app_data_root;
}
#[cfg(feature = "desktop")]
pub use ferryx_browser_host::browser::default_browser;
#[cfg(feature = "desktop")]
pub(crate) mod desktop_hooks;
pub mod download {
    pub use ferryx_browser::browser::download::*;

    #[cfg(feature = "desktop")]
    pub fn register_download_event_forwarder<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
        super::desktop_hooks::ensure_installed();
        ferryx_browser_desktop::browser::download::register_download_event_forwarder(app);
    }
}
pub use ferryx_browser::browser::engine_install;
pub use ferryx_browser::browser::extensions;
pub use ferryx_browser::browser::guest;
#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::gestures;
pub use ferryx_browser_host::browser::find;
pub mod hard_reload {
    pub use ferryx_browser::browser::hard_reload::*;

    #[cfg(feature = "desktop")]
    pub use ferryx_browser_desktop::browser::hard_reload::hard_reload;
}
pub use ferryx_browser::browser::import;
pub use ferryx_browser::browser::library;
pub use ferryx_browser::browser::load_error;
pub use ferryx_browser_host::browser::login_handoff;
#[cfg(test)]
mod login_handoff_tests;
pub use ferryx_browser::browser::manager;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub use ferryx_browser_desktop::browser::linux;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use ferryx_browser_desktop::browser::macos_dialogs;
#[cfg(feature = "desktop")]
pub mod media {
    pub use ferryx_browser_desktop::browser::media::{
        browser_media_control_script, browser_media_control_script_at,
        browser_media_snapshot_script, clamp_artwork_url, clamp_seek_position, clamp_text,
        forget_browser, handle_media_envelope, is_media_envelope, media_reporter_script,
        media_state_key, parse_media_envelope, publish, BrowserMediaControlResult,
        BrowserMediaState, MediaControlAction, MediaEventThrottle, BROWSER_MEDIA_STATE_EVENT,
        MAX_ALBUM_CHARS, MAX_ARTIST_CHARS, MAX_ARTWORK_CHARS, MAX_MEDIA_EVENTS_PER_SECOND,
        MAX_SEEK_POSITION_MS, MAX_TITLE_CHARS,
    };

    pub fn install_engine_media_poller<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        manager: std::sync::Arc<crate::browser::manager::BrowserManager>,
    ) {
        super::desktop_hooks::ensure_installed();
        ferryx_browser_desktop::browser::media::install_engine_media_poller(app, manager);
    }
}
pub use ferryx_browser::browser::model;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser::browser::pick_hover;
pub use ferryx_browser::browser::popup;
pub use ferryx_browser::browser::remote_bridge_protocol;
pub use ferryx_browser::browser::remote_driver;
pub use ferryx_browser::browser::remote_input;
pub use ferryx_browser_host::browser::picker;
pub use ferryx_browser_host::browser::profile_lock;
pub use ferryx_browser_host::browser::remote_service;
#[cfg(feature = "desktop")]
pub mod screenshot;
pub mod security {
    pub use ferryx_browser::browser::security::*;

    #[cfg(feature = "desktop")]
    pub use ferryx_browser_desktop::browser::security::default_desktop_user_agent;

    #[cfg(not(feature = "desktop"))]
    pub fn default_desktop_user_agent() -> &'static str {
        static USER_AGENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        USER_AGENT.get_or_init(|| system_user_agent(None)).as_str()
    }
}
pub use ferryx_browser::browser::sign_in_handoff;
pub mod site_permissions;
pub mod snapshot_source {
    pub use ferryx_browser_host::browser::snapshot_source::*;

    #[cfg(feature = "desktop")]
    pub use ferryx_browser_desktop::browser::snapshot_source::{
        capture_browser_snapshot, TauriBrowserSnapshotSource,
    };
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    pub use ferryx_browser_desktop::browser::snapshot_source::{
        capture_webview_snapshot, capture_webview_snapshot_with_coordinator,
        parse_native_snapshot_result,
    };
}
pub use ferryx_browser::browser::state_cookies;
// End-to-end encrypted sync of bookmarks, history, open tabs and settings.
pub use ferryx_browser_host::browser::sync;
// Downloads, print, find, zoom, file chooser and page notifications (both engines).
pub use ferryx_browser_host::browser::system;
#[cfg(all(test, feature = "desktop"))]
pub mod tests;
pub use ferryx_browser::browser::webview_ready;
#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::webview2_host;
#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::webview_download;
pub use ferryx_browser_host::browser::vault;

pub use bridge::{TrustedAction, TrustedBridgeKind};
pub use cookies::{cookie_from_imported, parse_cookie_file, ImportedCookie};
pub use download::download_url_to_path;
pub use find::{browser_find_script, parse_browser_find_callback, BROWSER_CLEAR_FIND_SCRIPT};
pub use guest::{
    browser_guest_bridge_script, parse_browser_guest_action, BrowserGuestAction,
    BROWSER_DOWNLOAD_REQUESTED_EVENT, BROWSER_ELEMENT_PICKED_EVENT, BROWSER_LINK_CLICKED_EVENT,
    BROWSER_OPEN_REQUESTED_EVENT, BROWSER_PAGE_FOCUSED_EVENT, BROWSER_SHORTCUT_REQUESTED_EVENT,
};
pub use manager::BrowserManager;
#[cfg(feature = "desktop")]
pub use media::{
    browser_media_control_script, browser_media_control_script_at, clamp_seek_position,
    handle_media_envelope, is_media_envelope, BrowserMediaControlResult, BrowserMediaState,
    MediaControlAction, BROWSER_MEDIA_STATE_EVENT, MAX_SEEK_POSITION_MS,
};
pub use model::*;
pub use remote_bridge_protocol::*;
pub use remote_driver::*;
pub use remote_input::*;
pub use remote_service::*;
pub use security::{default_desktop_user_agent, validate_url, BrowserError};
pub use snapshot_source::*;
pub use state_cookies::PersistedCookie;
