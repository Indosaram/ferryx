//! Plaintext record shapes. These are what a device encrypts; the server never sees them.
//!
//! Every record carries `updatedAt` (ms) and the writing `deviceId`, which together are the
//! last-writer-wins clock, and a delete is a record with `deleted: true` (a tombstone).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::browser::library::history::{ClearedRange, HistoryUrlState};

pub const BOOKMARKS: &str = "bookmarks";
pub const HISTORY: &str = "history";
pub const TABS: &str = "tabs";
pub const SETTINGS: &str = "settings";
/// Sealed copies of the sync key, one per vault device. Not encrypted with the sync key.
pub const KEYS: &str = "keys";

/// History older than this is not uploaded.
pub const HISTORY_RETENTION_MS: i64 = 90 * 86_400_000;
/// Most history URLs one device uploads.
pub const HISTORY_UPLOAD_LIMIT: usize = 5_000;
/// Most tabs in one device's tabs record.
pub const MAX_SYNCED_TABS: usize = 500;

/// Settings that mean the same on every device. Profiles and the default profile are not here:
/// a profile's data directory exists only on the device that made it.
pub const SYNCED_SETTING_KEYS: &[&str] = &[
    "homePage",
    "searchEngine",
    "defaultZoom",
    "restoreTabsOnLaunch",
    "rememberBrowsingHistory",
    "openLinksInBuiltInBrowser",
    "linkClickTarget",
    "modifierClickTarget",
    "shiftOpensSystemBrowser",
    "showTerminalLinkActions",
    "localhostWorktreeLabels",
    "askWhereToSave",
    "searchSuggestions",
    "showBookmarkBar",
];
/// Largest JSON value one setting may hold.
pub const MAX_SETTING_BYTES: usize = 4 * 1024;

/// Last-writer-wins order: later `updatedAt` wins, the larger device id breaks a tie.
#[must_use]
pub fn newer(a: (i64, &str), b: (i64, &str)) -> bool {
    a > b
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BookmarkKind {
    Bookmark,
    Folder,
}

/// A bookmark, a folder, or the tombstone of either.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BookmarkRecord {
    pub id: String,
    pub kind: BookmarkKind,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub parent_id: String,
    #[serde(default)]
    pub position: u32,
    #[serde(default)]
    pub created_at: i64,
    pub updated_at: i64,
    pub device_id: String,
    #[serde(default)]
    pub deleted: bool,
}

impl BookmarkRecord {
    #[must_use]
    pub fn stamp(&self) -> (i64, &str) {
        (self.updated_at, &self.device_id)
    }
}

/// A history URL (visits unioned on merge) or a cleared time range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum HistoryRecord {
    Url(HistoryUrlState),
    ClearedRange(ClearedRange),
}

impl HistoryRecord {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Url(state) => &state.guid,
            Self::ClearedRange(range) => &range.id,
        }
    }
}

/// One browser setting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingRecord {
    pub key: String,
    #[serde(default)]
    pub value: Value,
    pub updated_at: i64,
    pub device_id: String,
    #[serde(default)]
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TabEntry {
    pub url: String,
    #[serde(default)]
    pub title: String,
    /// `favorite`, `pinned` or `today`.
    #[serde(default)]
    pub section: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TabSpace {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub tabs: Vec<TabEntry>,
}

/// One device's open Spaces and tabs. Each device writes only its own record; other devices
/// show it so the user can open a tab from it. Never merged into the local sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TabsRecord {
    pub device_id: String,
    #[serde(default)]
    pub device_name: String,
    pub updated_at: i64,
    #[serde(default)]
    pub spaces: Vec<TabSpace>,
    #[serde(default)]
    pub deleted: bool,
}

/// Whether a URL may appear in a synced bookmark or tab.
#[must_use]
pub fn is_syncable_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Keeps only syncable tabs, up to [`MAX_SYNCED_TABS`] across all spaces.
#[must_use]
pub fn sanitize_spaces(spaces: Vec<TabSpace>) -> Vec<TabSpace> {
    let mut budget = MAX_SYNCED_TABS;
    spaces
        .into_iter()
        .map(|mut space| {
            space.name = space.name.chars().take(80).collect();
            space.tabs.retain(|tab| is_syncable_url(&tab.url));
            space.tabs.truncate(budget);
            for tab in &mut space.tabs {
                tab.title = tab.title.chars().take(300).collect();
            }
            budget -= space.tabs.len();
            space
        })
        .collect()
}
