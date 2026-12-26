//! Wire protocol models, constants, and operations for daemon-owned browser sync and
//! `BrowserLibrary` (`browserSyncV1`).
//!
//! Separate from `browserRegistryV1` (todo 6): a desktop app negotiates `browserSyncV1` on the
//! daemon connection and announces `browserSyncV1` when subscribing to remote events so the
//! daemon and app agree on who owns `<data>/browser/sync.lock`, `BrowserLibrary` (bookmarks and
//! history), and the sync loop.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Capability advertised in `HandshakeOk` and `GetCapabilities` by a daemon that owns browser
/// sync and `BrowserLibrary`, and announced by a desktop app in `SubscribeRemoteEvents`.
pub const BROWSER_SYNC_CAPABILITY: &str = "browserSyncV1";

/// Desktop-directed event emitted on `SubscribeRemoteEvents` after a daemon sync cycle completes
/// (matches the existing frontend listener name).
pub const DAEMON_EVENT_BROWSER_SYNC_CHANGED: &str = "browser_sync_changed";

/// Desktop-directed event emitted on `SubscribeRemoteEvents` after bookmarks or history change
/// (matches the existing frontend listener name).
pub const DAEMON_EVENT_BROWSER_LIBRARY_CHANGED: &str = "browser_library_changed";

/// Structured error code when the signed-in account differs from the account that owns local
/// synced browser data.
pub const BROWSER_SYNC_ACCOUNT_MISMATCH_CODE: &str = "SYNC_ACCOUNT_CHANGED";

/// Structured error code when daemon sync/library is paused because an older desktop app without
/// `browserSyncV1` is attached.
pub const BROWSER_SYNC_PAUSED_OLD_APP_CODE: &str = "BROWSER_SYNC_PAUSED_OLD_APP";

/// High-level lifecycle state of daemon-owned browser sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserSyncLifecycleState {
    /// Sync is enabled, has the account's key, and is caught up (or actively syncing).
    Synced,
    /// Sync is disabled (either never enabled without an auto-joinable key, or explicitly opted out).
    #[default]
    Disabled,
    /// This device cannot sync yet because the account has no sync key or this machine's vault
    /// device is not yet approved / has no unsealable key copy.
    NeedsKey,
    /// Signed in to a different account than the one local tabs belong to; requires explicit confirmation.
    AccountMismatch,
    /// Not signed in to a Ferryx account; all browser features work locally.
    SignedOut,
    /// Sync server is unreachable or returning transient errors; all browser features work locally.
    Offline,
    /// Paused with `BrowserLibrary` closed and `sync.lock` released while an older desktop app runs.
    PausedOldApp,
}

/// Operations served by `DaemonRequest::BrowserSyncCall` (gated by [`BROWSER_SYNC_CAPABILITY`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "op",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BrowserSyncOp {
    /// Read current sync status, cursors, lifecycle state, and last error.
    Status,
    /// Fetch sync metadata and device list from the account sync server.
    Devices,
    /// Explicitly enable sync on this device (clears persisted opt-out).
    Enable {
        #[serde(default)]
        device_name: String,
        /// Whether to include the recovery secret in a `Created` outcome. CLI leaves this `false`
        /// unless `--show-secret` is passed.
        #[serde(default)]
        show_secret: bool,
        /// Explicit confirmation to switch ownership when signed in to a different account.
        #[serde(default)]
        adopt_different_account: bool,
    },
    /// Explicitly disable sync on this device and persist opt-out across restarts.
    Disable {
        #[serde(default)]
        delete_server_data: bool,
    },
    /// Recover the account's sync key on this device using the recovery secret.
    Recover { secret: String },
    /// Rotate the account's sync key and return the new recovery secret.
    ResetKey,
    /// Return this device's copy of the current recovery secret.
    RecoverySecret,
    /// Trigger an immediate sync cycle and return its report (if enabled).
    Now,
    /// Remove a device from the account's sync device list.
    RemoveDevice { device_id: String },
    /// Publish this device's legacy per-device `tabs` record (kept for one release).
    PublishTabs { spaces: Value },
    /// Record local browser settings with LWW clocks and return merged synced settings.
    PublishSettings {
        values: Map<String, Value>,
        defaults: Map<String, Value>,
    },
    /// Read other devices' legacy `tabs` records.
    RemoteTabs,
    /// Enable or disable `vault.accountSync` (turning it off deletes the server's `vault`
    /// collection and clears local `vault` mirror rows).
    SetVaultAccountSync { enabled: bool },
    /// Read per-device vault sync status (`lastSync`, `route`, `pendingCount`,
    /// `accountSyncEnabled`, `rotationPending`).
    VaultAccountSyncStatus,
}

impl BrowserSyncOp {
    /// Whether this operation is read-only and safe to retry across a stale pooled connection.
    #[must_use]
    pub fn is_retry_safe(&self) -> bool {
        matches!(
            self,
            Self::Status | Self::Devices | Self::RemoteTabs | Self::VaultAccountSyncStatus
        )
    }
}

/// Operations served by `DaemonRequest::BrowserLibraryCall` (gated by [`BROWSER_SYNC_CAPABILITY`]).
///
/// Covers all 15 desktop `BrowserLibrary` Tauri commands plus live history recording and reload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "op",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BrowserLibraryOp {
    BookmarksGet,
    BookmarkAdd {
        title: String,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
    },
    BookmarkFolderCreate {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
    },
    BookmarkUpdate {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    BookmarkMove {
        id: String,
        parent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<usize>,
    },
    BookmarkDelete {
        id: String,
    },
    BookmarksImport {
        root: String,
        entries: Value,
    },
    HistoryList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    HistorySuggest {
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    HistoryDelete {
        url: String,
    },
    HistoryClear {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<i64>,
    },
    HistoryImport {
        visits: Value,
    },
    HistoryMigrateLegacy {
        visits: Value,
    },
    HistorySetEnabled {
        enabled: bool,
    },
    HistoryRecordVisit {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        visited_at: i64,
    },
    HistoryUpdateTitle {
        url: String,
        title: String,
    },
    SearchSuggest {
        engine: String,
        query: String,
    },
    /// Reloads cached bookmark and history handles from disk and notifies sync of local changes.
    Reload,
}

impl BrowserLibraryOp {
    /// Whether this operation is read-only and safe to retry across a stale pooled connection.
    #[must_use]
    pub fn is_retry_safe(&self) -> bool {
        matches!(
            self,
            Self::BookmarksGet
                | Self::HistoryList { .. }
                | Self::HistorySuggest { .. }
                | Self::SearchSuggest { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn browser_sync_capability_and_event_names_are_pinned() {
        assert_eq!(BROWSER_SYNC_CAPABILITY, "browserSyncV1");
        assert_eq!(DAEMON_EVENT_BROWSER_SYNC_CHANGED, "browser_sync_changed");
        assert_eq!(
            DAEMON_EVENT_BROWSER_LIBRARY_CHANGED,
            "browser_library_changed"
        );
        assert_eq!(BROWSER_SYNC_ACCOUNT_MISMATCH_CODE, "SYNC_ACCOUNT_CHANGED");
        assert_eq!(
            BROWSER_SYNC_PAUSED_OLD_APP_CODE,
            "BROWSER_SYNC_PAUSED_OLD_APP"
        );
    }

    #[test]
    fn browser_sync_and_library_ops_round_trip_camel_case() {
        let sync_ops = [
            BrowserSyncOp::Status,
            BrowserSyncOp::Devices,
            BrowserSyncOp::Enable {
                device_name: "Laptop".into(),
                show_secret: false,
                adopt_different_account: true,
            },
            BrowserSyncOp::Disable {
                delete_server_data: false,
            },
            BrowserSyncOp::Recover {
                secret: "FXS1-TEST".into(),
            },
            BrowserSyncOp::ResetKey,
            BrowserSyncOp::RecoverySecret,
            BrowserSyncOp::Now,
            BrowserSyncOp::RemoveDevice {
                device_id: "dev-1".into(),
            },
            BrowserSyncOp::PublishTabs { spaces: json!([]) },
            BrowserSyncOp::PublishSettings {
                values: Map::new(),
                defaults: Map::new(),
            },
            BrowserSyncOp::RemoteTabs,
            BrowserSyncOp::SetVaultAccountSync { enabled: false },
            BrowserSyncOp::VaultAccountSyncStatus,
        ];
        for op in sync_ops {
            let encoded = serde_json::to_string(&op).unwrap();
            let decoded: BrowserSyncOp = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, op);
        }

        let lib_ops = [
            BrowserLibraryOp::BookmarksGet,
            BrowserLibraryOp::BookmarkAdd {
                title: "Docs".into(),
                url: "https://docs.example/".into(),
                parent_id: Some("bar".into()),
            },
            BrowserLibraryOp::BookmarkFolderCreate {
                name: "Work".into(),
                parent_id: None,
            },
            BrowserLibraryOp::BookmarkUpdate {
                id: "b1".into(),
                title: Some("New".into()),
                url: None,
            },
            BrowserLibraryOp::BookmarkMove {
                id: "b1".into(),
                parent_id: "f1".into(),
                index: Some(0),
            },
            BrowserLibraryOp::BookmarkDelete { id: "b1".into() },
            BrowserLibraryOp::BookmarksImport {
                root: "bar".into(),
                entries: json!([]),
            },
            BrowserLibraryOp::HistoryList {
                query: Some("docs".into()),
                before: None,
                limit: Some(50),
            },
            BrowserLibraryOp::HistorySuggest {
                query: "doc".into(),
                limit: Some(8),
            },
            BrowserLibraryOp::HistoryDelete {
                url: "https://docs.example/".into(),
            },
            BrowserLibraryOp::HistoryClear {
                from: Some(10),
                to: Some(20),
            },
            BrowserLibraryOp::HistoryImport { visits: json!([]) },
            BrowserLibraryOp::HistoryMigrateLegacy { visits: json!([]) },
            BrowserLibraryOp::HistorySetEnabled { enabled: true },
            BrowserLibraryOp::HistoryRecordVisit {
                url: "https://docs.example/".into(),
                title: Some("Docs".into()),
                visited_at: 1000,
            },
            BrowserLibraryOp::HistoryUpdateTitle {
                url: "https://docs.example/".into(),
                title: "Docs v2".into(),
            },
            BrowserLibraryOp::SearchSuggest {
                engine: "google".into(),
                query: "ferryx".into(),
            },
            BrowserLibraryOp::Reload,
        ];
        for op in lib_ops {
            let encoded = serde_json::to_string(&op).unwrap();
            let decoded: BrowserLibraryOp = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, op);
        }
    }
}
