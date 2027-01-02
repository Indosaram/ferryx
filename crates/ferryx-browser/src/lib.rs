//! Browser stores, wire protocol, pure policy and the engine-independent browser core. Nothing
//! here depends on tauri; the app crate keeps the webview, window and command adapters.
//! The module tree mirrors src-tauri, so every `crate::` path inside the moved files still holds.

pub mod browser {
    pub mod adblock;
    pub mod agent {
        pub mod catalog;
        pub mod grants;
        pub mod limits;
        #[cfg(feature = "desktop")]
        pub mod observe;
        pub mod origin;
        pub mod protocol;
        pub mod redact;

        pub use catalog::GrantScope;
        pub use protocol::{
            AuthorityError, ControllerId, VaultAction, APPROVAL_NEEDS_APP,
            BROWSER_CONTROLLER_REVOKED, BROWSER_UNKNOWN_CAPABILITY,
        };
    }
    pub mod bridge;
    pub mod certificate_overrides;
    pub mod cookies;
    pub mod download;
    pub mod engine_install;
    pub mod extensions;
    pub mod guest;
    pub mod hard_reload;
    pub mod import;
    pub mod library;
    pub mod load_error;
    pub mod manager;
    pub mod model;
    pub mod pick_hover;
    pub mod popup;
    pub mod remote_bridge_protocol;
    pub mod remote_driver;
    pub mod remote_input;
    pub mod security;
    pub mod sign_in_handoff;
    pub mod site_permissions;
    pub mod skills;
    pub mod state_cookies;
    pub mod sub_profiles;
    pub mod sync;
    pub mod vault;
    pub mod webview_ready;

    pub use manager::BrowserManager;
    pub use model::*;
    pub use security::{validate_url, BrowserError};
}
pub mod remote {
    pub mod browser_protocol;
}
