//! Wire protocol models, constants, and intent operations for the daemon-owned browser registry
//! (`browserRegistryV1`).
//!
//! No `ferryx-browser` or `tauri` dependency lives here: the shared CRDT records (`SharedProfileRecord`,
//! `SharedSpaceRecord`, `SharedFolderRecord`, `SharedTabRecord`) and their unstamped projection
//! (`ProjectedBrowserView`) travel as canonical camelCase JSON matching `ferryx-browser::browser::sync`,
//! while the intent ops, local instance table, `profileDirs`, `appSeen`, and error codes are strongly
//! typed on the daemon wire.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Capability advertised in `HandshakeOk` and `GetCapabilities` by a daemon that owns
/// `<data>/browser/registry.sqlite` and serves `BrowserRegistryGet` / `BrowserRegistryApply`.
pub const BROWSER_REGISTRY_CAPABILITY: &str = "browserRegistryV1";

/// Capability advertised in `HandshakeOk` and `GetCapabilities` by a daemon that enforces
/// `<profile dir>/ferryx-owner.lock` and serves `BrowserProfileHandover`.
pub const BROWSER_PROFILE_HANDOVER_CAPABILITY: &str = "browserProfileHandoverV1";

/// Desktop-directed daemon event emitted on `SubscribeRemoteEvents` after every committed
/// browser registry revision change. Payload shape: [`BrowserRegistryChangedEvent`]
/// (`{"revision": <u64>}`).
pub const DAEMON_EVENT_BROWSER_REGISTRY_CHANGED: &str = "browserRegistryChanged";

/// Desktop-directed daemon event emitted on `SubscribeRemoteEvents` when a daemon-owned
/// Chromium profile whose handover was previously deferred (`InUse`) becomes idle and ready
/// for desktop takeover. Payload shape: [`BrowserProfileHandoverReadyEvent`]
/// (`{"profileId": "..."}`).
pub const DAEMON_EVENT_BROWSER_PROFILE_HANDOVER_READY: &str = "browserProfileHandoverReady";

/// Error code returned when a mutating op targets a tab whose `closedStamp` is already set.
pub const BROWSER_REGISTRY_TAB_CLOSED_CODE: &str = "TAB_CLOSED";

/// Error code returned when an op attempts to store a private tab or private profile in the
/// registry (private tabs and cookies are never stored).
pub const BROWSER_REGISTRY_PRIVATE_TAB_CODE: &str = "BROWSER_REGISTRY_PRIVATE_TAB";

/// Error code returned when a shared tab or favicon uses a disallowed URL scheme (such as
/// `file://` or `javascript:`).
pub const BROWSER_REGISTRY_UNSAFE_URL_CODE: &str = "BROWSER_REGISTRY_UNSAFE_URL";

/// Error code returned when an op attempts to delete a built-in protected record (`default`
/// profile or `space-default` space).
pub const BROWSER_REGISTRY_PROTECTED_RECORD_CODE: &str = "BROWSER_REGISTRY_PROTECTED_RECORD";

/// Error code returned when an op references a missing tab, space, folder, profile, or agent
/// instance.
pub const BROWSER_REGISTRY_NOT_FOUND_CODE: &str = "BROWSER_REGISTRY_NOT_FOUND";

/// Error code returned when an op has malformed fields (empty name, invalid id/rank/page state,
/// duplicate id, or future `baseRevision`).
pub const BROWSER_REGISTRY_INVALID_OP_CODE: &str = "BROWSER_REGISTRY_INVALID_OP";

/// Error code returned when the daemon's browser registry is unavailable (for example closed for
/// daemon handover or unable to acquire `registry.lock`).
pub const BROWSER_REGISTRY_UNAVAILABLE_CODE: &str = "BROWSER_REGISTRY_UNAVAILABLE";

fn default_page_zoom() -> f64 {
    1.0
}

/// Three-state patch for nullable optional fields on intent ops:
/// * absent JSON key -> [`Self::Keep`] (leave existing value unchanged)
/// * explicit `null` -> [`Self::Clear`] (set field to `None`)
/// * explicit value -> [`Self::Set`] (set field to `Some(value)`)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum OptionalPatch<T> {
    #[default]
    Keep,
    Clear,
    Set(T),
}

impl<T> OptionalPatch<T> {
    #[must_use]
    pub fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

    #[must_use]
    pub fn apply_to(self, current: Option<T>) -> Option<T> {
        match self {
            Self::Keep => current,
            Self::Clear => None,
            Self::Set(value) => Some(value),
        }
    }
}

impl<T: Serialize> Serialize for OptionalPatch<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Keep | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OptionalPatch<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<T>::deserialize(deserializer)? {
            Some(value) => Ok(Self::Set(value)),
            None => Ok(Self::Clear),
        }
    }
}

/// Which browser runtime owns a device-local tab instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InstanceOwner {
    Desktop,
    Headless,
}

impl InstanceOwner {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Headless => "headless",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "desktop" => Some(Self::Desktop),
            "headless" => Some(Self::Headless),
            _ => None,
        }
    }
}

/// Lifecycle state of a device-local tab instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InstanceState {
    Asleep,
    Live,
}

impl InstanceState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Asleep => "asleep",
            Self::Live => "live",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "asleep" => Some(Self::Asleep),
            "live" => Some(Self::Live),
            _ => None,
        }
    }
}

/// Device-only desktop app awareness state recorded in `registry.sqlite`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppSeenState {
    #[default]
    None,
    Old,
    Aware,
}

impl AppSeenState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Old => "old",
            Self::Aware => "aware",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "old" => Some(Self::Old),
            "aware" => Some(Self::Aware),
            _ => None,
        }
    }
}

/// Device-only row in `instances(tabId, browserId, owner, state, ...)`.
///
/// Tabs opened by an agent have `is_agent_tab == true` and live only in this device-local table
/// (shown in host listings and in this machine's "Agents" group) until the owner promotes one
/// into `shared_tabs` via [`BrowserRegistryOp::KeepAgentTab`]. Never synced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabInstance {
    pub tab_id: String,
    pub browser_id: String,
    pub owner: InstanceOwner,
    pub state: InstanceState,
    #[serde(default)]
    pub is_agent_tab: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub updated_at: i64,
}

/// Wire section enum matching `ferryx_browser::browser::sync::model::SharedTabSection`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum BrowserRegistryTabSection {
    Favorite,
    Pinned,
    #[default]
    Today,
}

/// Wire page scroll/zoom state matching `ferryx_browser::browser::sync::model::TabPageState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRegistryPageState {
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

/// Profile entry accepted by [`BrowserRegistryOp::ImportSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportProfileInput {
    pub profile_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<String>,
}

/// Space entry accepted by [`BrowserRegistryOp::ImportSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSpaceInput {
    pub space_id: String,
    pub name: String,
    #[serde(default)]
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<String>,
}

/// Folder entry accepted by [`BrowserRegistryOp::ImportSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFolderInput {
    pub folder_id: String,
    pub space_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<String>,
}

/// Tab entry accepted by [`BrowserRegistryOp::ImportSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportTabInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub section: BrowserRegistryTabSection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<String>,
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_workspace_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_state: Option<BrowserRegistryPageState>,
    #[serde(default)]
    pub is_private: bool,
}

/// One intent operation sent to `DaemonRequest::BrowserRegistryApply`.
///
/// Shared record ops carry no HLC stamps from the client: the daemon stamps them atomically with
/// its persisted `HlcClock` (and rebases stale `baseRevision` edits against the latest state).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "op",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BrowserRegistryOp {
    /// Opens a new shared tab. Refuses `isPrivate: true`, `profileId: "private"`, and non-`http(s)` URLs.
    OpenTab {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default)]
        section: BrowserRegistryTabSection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
        url: String,
        #[serde(default)]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        favicon_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine_hint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_machine_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_workspace_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page_state: Option<BrowserRegistryPageState>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_private: bool,
    },
    /// Updates placement of an existing shared tab (`placementStamp` only). Fails with `TAB_CLOSED`
    /// if the tab is already closed.
    MoveTab {
        tab_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<BrowserRegistryTabSection>,
        #[serde(default, skip_serializing_if = "OptionalPatch::is_keep")]
        folder_id: OptionalPatch<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
    },
    /// Updates content of an existing shared tab (`contentStamp` only). Fails with `TAB_CLOSED`
    /// if the tab is already closed.
    NavigateTab {
        tab_id: String,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "OptionalPatch::is_keep")]
        favicon_url: OptionalPatch<String>,
        #[serde(default, skip_serializing_if = "OptionalPatch::is_keep")]
        page_state: OptionalPatch<BrowserRegistryPageState>,
        #[serde(default, skip_serializing_if = "OptionalPatch::is_keep")]
        engine_hint: OptionalPatch<String>,
    },
    /// Updates only the scroll/zoom `pageState` of an existing shared tab (`contentStamp`). Fails
    /// with `TAB_CLOSED` if the tab is already closed.
    UpdateTabPageState {
        tab_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page_state: Option<BrowserRegistryPageState>,
    },
    /// Permanently closes a shared tab by setting `closedStamp`. Subsequent move/navigate/pageState/close
    /// ops for this `tabId` fail with `TAB_CLOSED`.
    CloseTab { tab_id: String },
    /// Creates a shared Space.
    CreateSpace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        name: String,
        #[serde(default)]
        color: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
    },
    /// Renames or updates attributes of an existing shared Space.
    RenameSpace {
        space_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "OptionalPatch::is_keep")]
        icon: OptionalPatch<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
    },
    /// Deletes (tombstones) a shared Space. Built-in `space-default` cannot be deleted.
    DeleteSpace { space_id: String },
    /// Creates a shared pinned folder inside a Space.
    CreateFolder {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder_id: Option<String>,
        space_id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
    },
    /// Renames or moves an existing shared folder.
    RenameFolder {
        folder_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        #[serde(default, skip_serializing_if = "OptionalPatch::is_keep")]
        parent_id: OptionalPatch<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
    },
    /// Deletes (tombstones) a shared folder.
    DeleteFolder { folder_id: String },
    /// Creates a shared profile. Profile `"private"` is always rejected.
    CreateProfile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
    },
    /// Renames or updates attributes of an existing shared profile.
    RenameProfile {
        profile_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "OptionalPatch::is_keep")]
        color: OptionalPatch<String>,
        #[serde(default, skip_serializing_if = "OptionalPatch::is_keep")]
        icon: OptionalPatch<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
    },
    /// Deletes (tombstones) a shared profile. Built-in `"default"` and `"private"` cannot be deleted.
    DeleteProfile { profile_id: String },
    /// Inserts or updates a device-only runtime tab instance (`instances` table, never synced).
    UpsertInstance {
        tab_id: String,
        browser_id: String,
        owner: InstanceOwner,
        state: InstanceState,
        #[serde(default)]
        is_agent_tab: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Removes a device-only runtime tab instance (`instances` table).
    RemoveInstance { tab_id: String },
    /// Promotes a device-only agent tab (`instances` row with `is_agent_tab == true`) into
    /// `shared_tabs`, keeping its live browser instance attached and clearing `is_agent_tab`.
    KeepAgentTab {
        tab_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_tab_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default)]
        section: BrowserRegistryTabSection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_machine_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_workspace_key: Option<String>,
    },
    /// Maps a shared `profileId` to the device-local storage directory id (`profile_dirs` table).
    SetProfileDir { profile_id: String, dir_id: String },
    /// Updates device-only desktop app awareness state (`none`, `old`, `aware`).
    SetAppSeen { state: AppSeenState },
    /// Idempotent one-time bulk import helper (used by migration from legacy local storage).
    /// Private tabs/profiles and non-syncable URLs are skipped cleanly rather than stored.
    ImportSnapshot {
        #[serde(default)]
        import_key: String,
        #[serde(default)]
        profiles: Vec<ImportProfileInput>,
        #[serde(default)]
        spaces: Vec<ImportSpaceInput>,
        #[serde(default)]
        folders: Vec<ImportFolderInput>,
        #[serde(default)]
        tabs: Vec<ImportTabInput>,
        #[serde(default)]
        profile_dirs: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_seen: Option<AppSeenState>,
    },
}

/// Snapshot returned by `DaemonRequest::BrowserRegistryGet` and embedded in
/// [`BrowserRegistryApplyResult`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRegistrySnapshot {
    pub revision: u64,
    /// `true` when the request supplied `since == Some(revision)` and no payload was retransmitted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
    /// Deterministic unstamped `ProjectedBrowserView` JSON (`ferryx_browser::browser::sync::shared_merge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected: Option<Value>,
    /// Raw CRDT `SharedBrowserState` JSON including HLC stamps and unexpired tombstones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_state: Option<Value>,
    /// All device-only live/asleep tab instances on this machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<TabInstance>,
    /// Subset of `instances` representing agent-opened tabs in this machine's "Agents" group
    /// (`is_agent_tab == true`, not in `shared_tabs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_tabs: Vec<TabInstance>,
    /// Device-only mapping from shared `profileId` to local directory id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_dirs: BTreeMap<String, String>,
    /// Device-only app awareness state (`none`, `old`, `aware`).
    #[serde(default)]
    pub app_seen: AppSeenState,
}

/// Answer to `DaemonRequest::BrowserRegistryApply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRegistryApplyResult {
    pub revision: u64,
    /// `true` when `baseRevision` was older than the registry's revision before apply and the
    /// daemon rebased the ops onto the latest state.
    pub rebased: bool,
    pub applied_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_ids: Vec<String>,
    pub snapshot: BrowserRegistrySnapshot,
}

/// Payload of [`DAEMON_EVENT_BROWSER_REGISTRY_CHANGED`] emitted on `SubscribeRemoteEvents`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRegistryChangedEvent {
    pub revision: u64,
}

/// Whether a headless tab shares logins/cookies with the desktop app's Chromium profile
/// (`Shared`) or runs in a separate cookie jar (`Separate`, e.g. system-webview tabs opened
/// headlessly, or `remote-headless` fallback when an older lock-unaware desktop app uses this
/// data directory).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LoginState {
    Shared,
    Separate,
}

impl LoginState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Separate => "separate",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "shared" => Some(Self::Shared),
            "separate" => Some(Self::Separate),
            _ => None,
        }
    }
}

/// Why a daemon-owned headless tab currently blocks closing its profile for desktop handover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HandoverBlockReason {
    DriverLease,
    AgentLease,
    ActiveViewer,
    UnsavedFormInput,
}

/// One daemon-owned headless tab currently holding a profile open against desktop handover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoverBlocker {
    pub browser_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub reasons: Vec<HandoverBlockReason>,
}

/// Outcome of `DaemonRequest::BrowserProfileHandover` (desktop requesting a Chromium profile
/// currently owned by the daemon).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ProfileHandoverResult {
    /// The daemon either did not own this profile or closed every idle headless tab, stopped
    /// the profile's engine process, and released `<profile dir>/ferryx-owner.lock`.
    HandedOver {
        profile_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        closed_browser_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        closed_tab_ids: Vec<String>,
    },
    /// At least one tab in the profile has an active driver lease, agent lease, viewer, or
    /// unsaved form input. The daemon keeps owning the profile and will emit
    /// [`DAEMON_EVENT_BROWSER_PROFILE_HANDOVER_READY`] once the last blocker clears.
    InUse {
        profile_id: String,
        blocking_tabs: Vec<HandoverBlocker>,
    },
}

/// Payload of [`DAEMON_EVENT_BROWSER_PROFILE_HANDOVER_READY`] emitted on `SubscribeRemoteEvents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserProfileHandoverReadyEvent {
    pub profile_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn capability_event_and_error_constants_are_pinned() {
        assert_eq!(BROWSER_REGISTRY_CAPABILITY, "browserRegistryV1");
        assert_eq!(
            BROWSER_PROFILE_HANDOVER_CAPABILITY,
            "browserProfileHandoverV1"
        );
        assert_eq!(
            DAEMON_EVENT_BROWSER_REGISTRY_CHANGED,
            "browserRegistryChanged"
        );
        assert_eq!(
            DAEMON_EVENT_BROWSER_PROFILE_HANDOVER_READY,
            "browserProfileHandoverReady"
        );
        assert_eq!(BROWSER_REGISTRY_TAB_CLOSED_CODE, "TAB_CLOSED");
    }

    #[test]
    fn login_state_and_profile_handover_types_round_trip() {
        for (state, text) in [
            (LoginState::Shared, "shared"),
            (LoginState::Separate, "separate"),
        ] {
            assert_eq!(state.as_str(), text);
            assert_eq!(LoginState::parse(text), Some(state));
            assert_eq!(serde_json::to_value(state).unwrap(), json!(text));
        }
        let handed_over = ProfileHandoverResult::HandedOver {
            profile_id: "work".into(),
            closed_browser_ids: vec!["headless-1".into()],
            closed_tab_ids: vec!["tab-1".into()],
        };
        let handed_over_json = serde_json::to_value(&handed_over).unwrap();
        assert_eq!(handed_over_json["status"], "handedOver");
        assert_eq!(handed_over_json["profileId"], "work");
        assert_eq!(
            serde_json::from_value::<ProfileHandoverResult>(handed_over_json).unwrap(),
            handed_over
        );

        let in_use = ProfileHandoverResult::InUse {
            profile_id: "work".into(),
            blocking_tabs: vec![HandoverBlocker {
                browser_id: "headless-2".into(),
                tab_id: Some("tab-2".into()),
                reasons: vec![
                    HandoverBlockReason::DriverLease,
                    HandoverBlockReason::UnsavedFormInput,
                ],
            }],
        };
        let in_use_json = serde_json::to_value(&in_use).unwrap();
        assert_eq!(in_use_json["status"], "inUse");
        assert_eq!(in_use_json["blockingTabs"][0]["browserId"], "headless-2");
        assert_eq!(
            serde_json::from_value::<ProfileHandoverResult>(in_use_json).unwrap(),
            in_use
        );

        let ready = BrowserProfileHandoverReadyEvent {
            profile_id: "work".into(),
        };
        let ready_json = serde_json::to_value(&ready).unwrap();
        assert_eq!(ready_json, json!({ "profileId": "work" }));
        assert_eq!(
            serde_json::from_value::<BrowserProfileHandoverReadyEvent>(ready_json).unwrap(),
            ready
        );
    }

    #[test]
    fn optional_patch_distinguishes_absent_null_and_value_in_ops() {
        let keep: BrowserRegistryOp = serde_json::from_value(json!({
            "op": "moveTab",
            "tabId": "t1",
            "rank": "W"
        }))
        .unwrap();
        assert_eq!(
            keep,
            BrowserRegistryOp::MoveTab {
                tab_id: "t1".into(),
                space_id: None,
                profile_id: None,
                section: None,
                folder_id: OptionalPatch::Keep,
                rank: Some("W".into()),
            }
        );
        let keep_json = serde_json::to_value(&keep).unwrap();
        assert!(keep_json.get("folderId").is_none());

        let clear: BrowserRegistryOp = serde_json::from_value(json!({
            "op": "moveTab",
            "tabId": "t1",
            "folderId": null
        }))
        .unwrap();
        assert_eq!(
            clear,
            BrowserRegistryOp::MoveTab {
                tab_id: "t1".into(),
                space_id: None,
                profile_id: None,
                section: None,
                folder_id: OptionalPatch::Clear,
                rank: None,
            }
        );
        let clear_json = serde_json::to_value(&clear).unwrap();
        assert_eq!(clear_json.get("folderId"), Some(&Value::Null));

        let set: BrowserRegistryOp = serde_json::from_value(json!({
            "op": "moveTab",
            "tabId": "t1",
            "folderId": "f-1"
        }))
        .unwrap();
        assert_eq!(
            set,
            BrowserRegistryOp::MoveTab {
                tab_id: "t1".into(),
                space_id: None,
                profile_id: None,
                section: None,
                folder_id: OptionalPatch::Set("f-1".into()),
                rank: None,
            }
        );
        let set_json = serde_json::to_value(&set).unwrap();
        assert_eq!(set_json["folderId"], "f-1");
    }

    #[test]
    fn device_only_enums_round_trip_camel_case() {
        for (owner, text) in [
            (InstanceOwner::Desktop, "desktop"),
            (InstanceOwner::Headless, "headless"),
        ] {
            assert_eq!(owner.as_str(), text);
            assert_eq!(InstanceOwner::parse(text), Some(owner));
            assert_eq!(serde_json::to_value(owner).unwrap(), json!(text));
        }
        for (state, text) in [
            (InstanceState::Asleep, "asleep"),
            (InstanceState::Live, "live"),
        ] {
            assert_eq!(state.as_str(), text);
            assert_eq!(InstanceState::parse(text), Some(state));
            assert_eq!(serde_json::to_value(state).unwrap(), json!(text));
        }
        for (seen, text) in [
            (AppSeenState::None, "none"),
            (AppSeenState::Old, "old"),
            (AppSeenState::Aware, "aware"),
        ] {
            assert_eq!(seen.as_str(), text);
            assert_eq!(AppSeenState::parse(text), Some(seen));
            assert_eq!(serde_json::to_value(seen).unwrap(), json!(text));
        }
    }
}
