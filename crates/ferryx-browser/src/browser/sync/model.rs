//! Plaintext record shapes. These are what a device encrypts; the server never sees them.
//!
//! Every record carries `updatedAt` (ms) and the writing `deviceId`, which together are the
//! last-writer-wins clock, and a delete is a record with `deleted: true` (a tombstone).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::browser::library::history::{ClearedRange, HistoryUrlState};

pub use super::hlc::{HlcClock, HlcStamp, MAX_CLOCK_DRIFT_MS};
pub use super::rank::{
    cmp_rank_and_id, is_valid_rank, rank_after, rank_before, rank_between, rank_between_opt,
    rank_initial, RankError, MAX_RANK_LEN,
};

pub const BOOKMARKS: &str = "bookmarks";
pub const HISTORY: &str = "history";
pub const TABS: &str = "tabs";
pub const SETTINGS: &str = "settings";
/// Sealed copies of the sync key, one per vault device. Not encrypted with the sync key.
pub const KEYS: &str = "keys";
/// Shared browser profiles, one record per profile.
pub const PROFILES: &str = "profiles";
/// Shared browser spaces, one record per space.
pub const SPACES: &str = "spaces";
/// Shared browser pinned folders, one record per folder.
pub const FOLDERS: &str = "folders";
/// Shared browser tabs, one record per tab.
pub const SHARED_TABS: &str = "sharedTabs";

/// Built-in default browser profile id; cannot be deleted.
pub const DEFAULT_PROFILE_ID: &str = "default";
pub const DEFAULT_PROFILE_NAME: &str = "Default";
/// Built-in private browser profile id; private data is never synced.
pub const PRIVATE_PROFILE_ID: &str = "private";
/// Built-in default Space id; cannot be deleted, so at least one Space always exists.
pub const DEFAULT_SPACE_ID: &str = "space-default";
pub const DEFAULT_SPACE_NAME: &str = "Personal";
pub const DEFAULT_SPACE_COLOR: &str = "#6C8CFF";
/// Global 4x3 Favorites grid limit enforced by read-time projection (overflow goes to `pinned`).
pub const MAX_FAVORITES: usize = 12;
/// How long tombstones for profiles, spaces, folders and shared tabs are retained (180 days).
pub const SHARED_TOMBSTONE_TTL_MS: i64 = 180 * 86_400_000;
/// Offline duration past which a device performs a full pull and sends only local edits since its
/// last sync so expired tombstones are not resurrected.
pub const OFFLINE_FULL_PULL_THRESHOLD_MS: i64 = SHARED_TOMBSTONE_TTL_MS;

/// Typed identifier for every browser sync collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncCollection {
    Bookmarks,
    History,
    Tabs,
    Settings,
    Keys,
    Profiles,
    Spaces,
    Folders,
    SharedTabs,
}

impl SyncCollection {
    pub const ALL: &'static [Self] = &[
        Self::Bookmarks,
        Self::History,
        Self::Tabs,
        Self::Settings,
        Self::Keys,
        Self::Profiles,
        Self::Spaces,
        Self::Folders,
        Self::SharedTabs,
    ];

    pub const ALL_NAMES: &'static [&'static str] = &[
        BOOKMARKS,
        HISTORY,
        TABS,
        SETTINGS,
        KEYS,
        PROFILES,
        SPACES,
        FOLDERS,
        SHARED_TABS,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bookmarks => BOOKMARKS,
            Self::History => HISTORY,
            Self::Tabs => TABS,
            Self::Settings => SETTINGS,
            Self::Keys => KEYS,
            Self::Profiles => PROFILES,
            Self::Spaces => SPACES,
            Self::Folders => FOLDERS,
            Self::SharedTabs => SHARED_TABS,
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            BOOKMARKS => Some(Self::Bookmarks),
            HISTORY => Some(Self::History),
            TABS => Some(Self::Tabs),
            SETTINGS => Some(Self::Settings),
            KEYS => Some(Self::Keys),
            PROFILES => Some(Self::Profiles),
            SPACES => Some(Self::Spaces),
            FOLDERS => Some(Self::Folders),
            SHARED_TABS => Some(Self::SharedTabs),
            _ => None,
        }
    }

    /// Whether this collection belongs to the shared profile/space/folder/tab model.
    #[must_use]
    pub const fn is_shared_browser(self) -> bool {
        matches!(
            self,
            Self::Profiles | Self::Spaces | Self::Folders | Self::SharedTabs
        )
    }
}

impl fmt::Display for SyncCollection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SyncCollection {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown sync collection: {s}"))
    }
}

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
    "remoteLocalhostAction",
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

fn default_profile_id_string() -> String {
    DEFAULT_PROFILE_ID.to_string()
}

fn default_page_zoom() -> f64 {
    1.0
}

/// Whether `url` is allowed in a shared tab record: only valid `http://` or `https://` URLs
/// with a host and no embedded credentials. Rejects `javascript:`, `file://`, `data:`, etc.
#[must_use]
pub fn is_syncable_shared_tab_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

/// Whether `url` is safe for a shared tab's `faviconUrl`: `http(s)` or non-script raster data URI.
#[must_use]
pub fn is_safe_favicon_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return false;
    }
    if is_syncable_shared_tab_url(trimmed) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("data:image/png;")
        || lower.starts_with("data:image/jpeg;")
        || lower.starts_with("data:image/webp;")
        || lower.starts_with("data:image/gif;")
        || lower.starts_with("data:image/x-icon;")
        || lower.starts_with("data:image/vnd.microsoft.icon;")
}

/// Section of a shared browser tab (`favorite`, `pinned`, or `today`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum SharedTabSection {
    Favorite,
    Pinned,
    #[default]
    Today,
}

/// Optional page scroll and zoom state carried by a shared tab record.
/// Unknown JSON fields are preserved and written back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabPageState {
    #[serde(default)]
    pub scroll_x: f64,
    #[serde(default)]
    pub scroll_y: f64,
    #[serde(default = "default_page_zoom")]
    pub zoom: f64,
    #[serde(default)]
    pub for_url: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// One shared browser profile (collection: [`PROFILES`]).
///
/// Profile `"default"` cannot be deleted; `"private"` is never synced.
/// Unknown JSON fields are preserved in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedProfileRecord {
    pub profile_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub rank: String,
    #[serde(default)]
    pub created_at: i64,
    pub updated_stamp: HlcStamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_stamp: Option<HlcStamp>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SharedProfileRecord {
    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted_stamp.is_some() && self.profile_id != DEFAULT_PROFILE_ID
    }

    #[must_use]
    pub fn tombstone_stamp(&self) -> Option<&HlcStamp> {
        if self.profile_id == DEFAULT_PROFILE_ID {
            None
        } else {
            self.deleted_stamp.as_ref()
        }
    }
}

/// One shared browser Space (collection: [`SPACES`]).
///
/// Space `"space-default"` cannot be deleted, so at least one Space always exists.
/// Unknown JSON fields are preserved in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedSpaceRecord {
    pub space_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default = "default_profile_id_string")]
    pub profile_id: String,
    #[serde(default)]
    pub rank: String,
    #[serde(default)]
    pub created_at: i64,
    pub updated_stamp: HlcStamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_stamp: Option<HlcStamp>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SharedSpaceRecord {
    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted_stamp.is_some() && self.space_id != DEFAULT_SPACE_ID
    }

    #[must_use]
    pub fn tombstone_stamp(&self) -> Option<&HlcStamp> {
        if self.space_id == DEFAULT_SPACE_ID {
            None
        } else {
            self.deleted_stamp.as_ref()
        }
    }
}

/// One shared pinned folder inside a Space (collection: [`FOLDERS`]).
/// Unknown JSON fields are preserved in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedFolderRecord {
    pub folder_id: String,
    #[serde(default)]
    pub space_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub rank: String,
    #[serde(default)]
    pub created_at: i64,
    pub updated_stamp: HlcStamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_stamp: Option<HlcStamp>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SharedFolderRecord {
    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted_stamp.is_some()
    }

    #[must_use]
    pub fn tombstone_stamp(&self) -> Option<&HlcStamp> {
        self.deleted_stamp.as_ref()
    }
}

/// One shared browser tab (collection: [`SHARED_TABS`]).
///
/// Placement (`spaceId`, `profileId`, `section`, `folderId`, `rank`) and content (`url`, `title`,
/// `faviconUrl`, `engineHint`, `pageState`) are independent LWW registers stamped by
/// `placementStamp` and `contentStamp`, so a concurrent move and navigation both survive.
/// `closedStamp` is a final tombstone for this `tabId` (reopening creates a new `tabId`).
/// Unknown JSON fields are preserved in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedTabRecord {
    pub tab_id: String,
    #[serde(default)]
    pub space_id: String,
    #[serde(default = "default_profile_id_string")]
    pub profile_id: String,
    #[serde(default)]
    pub section: SharedTabSection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub rank: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_hint: Option<String>,
    #[serde(default)]
    pub origin_machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_workspace_key: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    pub placement_stamp: HlcStamp,
    pub content_stamp: HlcStamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_stamp: Option<HlcStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_state: Option<TabPageState>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SharedTabRecord {
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed_stamp.is_some()
    }

    #[must_use]
    pub fn tombstone_stamp(&self) -> Option<&HlcStamp> {
        self.closed_stamp.as_ref()
    }
}

/// Complete raw CRDT state of the four shared browser sync collections (live records + unexpired
/// tombstones). Read-time repairs are never written back into this state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedBrowserState {
    #[serde(default)]
    pub profiles: BTreeMap<String, SharedProfileRecord>,
    #[serde(default)]
    pub spaces: BTreeMap<String, SharedSpaceRecord>,
    #[serde(default)]
    pub folders: BTreeMap<String, SharedFolderRecord>,
    #[serde(default)]
    pub tabs: BTreeMap<String, SharedTabRecord>,
}

/// A batch of shared browser records pulled from or staged for the sync server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedSyncBatch {
    #[serde(default)]
    pub profiles: Vec<SharedProfileRecord>,
    #[serde(default)]
    pub spaces: Vec<SharedSpaceRecord>,
    #[serde(default)]
    pub folders: Vec<SharedFolderRecord>,
    #[serde(default)]
    pub tabs: Vec<SharedTabRecord>,
}

impl SharedSyncBatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
            && self.spaces.is_empty()
            && self.folders.is_empty()
            && self.tabs.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.profiles.len() + self.spaces.len() + self.folders.len() + self.tabs.len()
    }
}

#[cfg(test)]
mod sync_setting_key_tests {
    use super::*;

    #[test]
    fn synced_setting_keys_include_remote_localhost_action() {
        assert!(SYNCED_SETTING_KEYS.contains(&"linkClickTarget"));
        assert!(SYNCED_SETTING_KEYS.contains(&"remoteLocalhostAction"));
    }
}
