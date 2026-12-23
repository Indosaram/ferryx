//! Browser stores, wire protocol and pure policy that depend on no part of the app.
//! The module tree mirrors src-tauri, so every `crate::` path inside the moved files still holds.

pub mod browser {
    pub mod agent {
        pub mod limits;
        pub mod redact;
    }
    pub mod bridge {
        pub mod cdp_order;
        pub mod keys;
        pub mod menu_table;
    }
    pub mod extensions;
    pub mod library {
        pub mod bookmarks;
        pub mod history;
        pub mod suggest;
    }
    pub mod pick_hover;
    pub mod remote_bridge_protocol;
    pub mod remote_driver;
    pub mod sync {
        pub mod crypto;
        pub mod merge;
        pub mod model;
    }
    pub mod vault {
        pub mod crypto;
        pub mod generator;
        pub mod origin;
    }
    pub mod webview_ready;
}
pub mod remote {
    pub mod browser_protocol;
}
