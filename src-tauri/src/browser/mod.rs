pub mod adoption;
pub mod agent;
#[cfg(feature = "desktop")]
pub mod auth_session;
pub mod bridge;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub mod cef_engine;
pub use ferryx_browser::browser::certificate_overrides;
#[cfg(feature = "desktop")]
pub mod codec_fallback;
pub use ferryx_browser::browser::cookies;
pub mod data_paths;
#[cfg(feature = "desktop")]
pub use ferryx_browser_host::browser::default_browser;
pub mod download;
pub use ferryx_browser::browser::engine_install;
pub use ferryx_browser::browser::extensions;
pub use ferryx_browser_host::browser::find;
pub mod gestures;
pub use ferryx_browser::browser::guest;
pub mod hard_reload;
pub use ferryx_browser::browser::library;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub mod linux;
pub use ferryx_browser::browser::load_error;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod macos_dialogs;
pub use ferryx_browser::browser::manager;
pub mod media;
pub use ferryx_browser::browser::model;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser::browser::pick_hover;
pub use ferryx_browser_host::browser::picker;
pub use ferryx_browser::browser::popup;
pub use ferryx_browser::browser::remote_bridge_protocol;
pub use ferryx_browser::browser::remote_driver;
pub use ferryx_browser::browser::remote_input;
pub use ferryx_browser_host::browser::remote_service;
#[cfg(feature = "desktop")]
pub mod screenshot;
pub mod security;
pub use ferryx_browser::browser::sign_in_handoff;
pub mod site_permissions;
pub mod snapshot_source;
#[cfg(test)]
mod snapshot_source_tests;
pub use ferryx_browser::browser::state_cookies;
// End-to-end encrypted sync of bookmarks, history, open tabs and settings.
pub use ferryx_browser_host::browser::sync;
// Downloads, print, find, zoom, file chooser and page notifications (both engines).
pub use ferryx_browser_host::browser::system;
#[cfg(all(test, feature = "desktop"))]
pub mod tests;
pub use ferryx_browser_host::browser::vault;
pub mod webview2_host;
#[cfg(feature = "desktop")]
pub mod webview_download;
pub use ferryx_browser::browser::webview_ready;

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
pub use media::handle_media_envelope;
pub use media::{
    browser_media_control_script, browser_media_control_script_at, clamp_seek_position,
    is_media_envelope, BrowserMediaControlResult, BrowserMediaState, MediaControlAction,
    BROWSER_MEDIA_STATE_EVENT, MAX_SEEK_POSITION_MS,
};
pub use model::*;
pub use remote_bridge_protocol::*;
pub use remote_driver::*;
pub use remote_input::*;
pub use remote_service::*;
pub use security::{default_desktop_user_agent, validate_url, BrowserError};
pub use snapshot_source::*;
pub use state_cookies::PersistedCookie;

pub use ferryx_browser::browser::import;
