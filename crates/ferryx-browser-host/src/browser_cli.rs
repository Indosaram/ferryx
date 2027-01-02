//! Pure non-Tauri browser CLI wire types, endpoint token/port helpers, line framing, and
//! UDS/TCP client functions extracted from `src-tauri/src/ipc/browser_cli.rs`.

use crate::browser::{
    BrowserAutomationRequest, BrowserAutomationSnapshot, BrowserConsoleEntry, BrowserCookieEntry,
    BrowserError, BrowserSessionSummary, BrowserWaitCondition,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::BufReader;

fn default_true() -> bool {
    true
}

/// A secret value transmitted on the local CLI wire that is zeroized on drop and never printed
/// in `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedSecret(zeroize::Zeroizing<String>);

impl RedactedSecret {
    pub fn new(value: String) -> Self {
        Self(zeroize::Zeroizing::new(value))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn into_zeroizing(self) -> zeroize::Zeroizing<String> {
        self.0
    }
}

impl std::fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"[redacted]\"")
    }
}

impl Serialize for RedactedSecret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for RedactedSecret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::new(value))
    }
}

/// Maximum number of steps allowed in one `browser.batch` request.
pub const MAX_BATCH_STEPS: usize = 20;

/// Public metadata for one browser profile returned by `browser.profiles.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserProfileInfo {
    pub id: String,
    pub name: String,
    pub is_private: bool,
    pub active_tab_count: usize,
}

/// Resolves `--profile` and `--incognito` into a validated [`BrowserProfileId`].
/// When `incognito` is true, always resolves to [`BrowserProfileId::Private`].
pub fn resolve_requested_profile(
    profile: Option<&str>,
    incognito: bool,
) -> Result<Option<crate::browser::BrowserProfileId>, String> {
    if incognito {
        return Ok(Some(crate::browser::BrowserProfileId::Private));
    }
    match profile.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => crate::browser::BrowserProfileId::from_id(raw)
            .map(Some)
            .ok_or_else(|| format!("invalid browser profile id `{raw}`")),
        None => Ok(None),
    }
}

/// Whether `BrowserCliRequest::SecretFill` assigns a field directly (`fill`) or dispatches
/// key-by-key typing (`type`) inside the isolated world.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SecretFillMode {
    Fill,
    Type,
}

/// One step inside a `browser.batch` request. Every step is re-authorized against live policy,
/// origin grants, and the active tab lease before execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BatchStep {
    Act {
        #[serde(default)]
        generation: u64,
        action: crate::browser::model::BrowserAutomationAction,
        #[serde(default)]
        postcondition: Option<BrowserWaitCondition>,
    },
    Wait {
        condition: BrowserWaitCondition,
    },
    Observe {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default, alias = "maxChars")]
        max_chars: Option<u32>,
        #[serde(default)]
        diff: bool,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default, alias = "ref")]
        reference: Option<String>,
        #[serde(default, alias = "showHidden")]
        show_hidden: bool,
    },
    Navigate {
        url: String,
    },
    #[serde(alias = "emulateMedia")]
    EmulateMedia {
        #[serde(default)]
        media: Option<String>,
        #[serde(default, alias = "colorScheme")]
        color_scheme: Option<String>,
        #[serde(default, alias = "reducedMotion")]
        reduced_motion: Option<String>,
        #[serde(default)]
        reset: bool,
    },
    #[serde(alias = "checkLayout")]
    CheckLayout,
    Screenshot {
        #[serde(default, alias = "outPath", alias = "path")]
        out_path: Option<String>,
        #[serde(default, alias = "fullPage")]
        full_page: bool,
        #[serde(default, alias = "ref")]
        reference: Option<String>,
        #[serde(default)]
        annotated: bool,
    },
}

impl BatchStep {
    pub const fn op_name(&self) -> &'static str {
        match self {
            Self::Act { .. } => "act",
            Self::Wait { .. } => "wait",
            Self::Observe { .. } => "observe",
            Self::Navigate { .. } => "navigate",
            Self::EmulateMedia { .. } => "emulate_media",
            Self::CheckLayout => "check_layout",
            Self::Screenshot { .. } => "screenshot",
        }
    }
}

/// Result of one executed step in a `browser.batch` reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchStepOutcome {
    pub index: usize,
    pub op: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "camelCase")]
pub enum BrowserCliRequest {
    #[serde(rename_all = "camelCase")]
    Vault {
        browser_id: String,
        action: BrowserVaultCliAction,
    },
    /// Daemon-internal: ask the GUI to execute a broker-authorized fill.
    ///
    /// The secret is deliberately *not* on this wire. The GUI reads the credential from its own
    /// vault store by `item_id` and fills through the same `fill_for_page` path the browser-agent
    /// vault surface uses, so a process that hijacks this endpoint learns only an item id and an
    /// origin it could already name. `lease_id` is the broker's authorization for this fill and is
    /// metadata only.
    #[serde(rename_all = "camelCase")]
    VaultBrokerFill {
        browser_id: String,
        origin: String,
        item_id: String,
        #[serde(default)]
        username: Option<String>,
        lease_id: String,
    },
    /// Daemon-internal: resolve a live tab origin for a broker-authorized fill. No secret.
    #[serde(rename_all = "camelCase")]
    VaultTabOrigin {
        browser_id: String,
    },
    /// Daemon-internal: export one non-private tab's cookies and `localStorage` strictly in memory
    /// after local OS presence on the sending machine (plan todo 15).
    #[serde(rename_all = "camelCase")]
    LoginHandoffExport {
        browser_id: String,
    },
    /// Daemon-internal: import one verified, decrypted single-site login handoff payload into the
    /// matching `profileId` strictly in memory and reload the tab (plan todo 15).
    #[serde(rename_all = "camelCase")]
    LoginHandoffImport {
        payload: crate::browser::login_handoff::LoginHandoffPayload,
    },
    /// Daemon-internal: execute a `/api/v1/browser/agent` command that already passed Machine +
    /// Control paired-host authentication, private-tab checks, and high-risk approval on the
    /// attached desktop GUI process (`daemon_peer`-only).
    #[serde(rename_all = "camelCase")]
    DaemonAgentForward {
        request: Box<BrowserCliRequest>,
    },
    /// Daemon-internal: show and await an interactive high-risk approval card on the attached
    /// desktop GUI process for a `/api/v1/browser/agent` operation (`daemon_peer`-only).
    #[serde(rename_all = "camelCase")]
    DaemonAgentApproval {
        #[serde(default)]
        controller_id: Option<String>,
        tool: String,
        #[serde(default)]
        file_path: Option<String>,
    },
    List,
    ProfilesList,
    Snapshot {
        #[serde(alias = "browserId")]
        browser_id: String,
        #[serde(default)]
        diff: bool,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default, alias = "ref")]
        reference: Option<String>,
        #[serde(default, alias = "showHidden")]
        show_hidden: bool,
    },
    /// The text-mode observe (`snapshot --mode text`): the page in reading order with element
    /// refs, bounded by `max_chars`. Classified and granted exactly like `Snapshot`.
    #[serde(rename_all = "camelCase")]
    SnapshotText {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(default, alias = "max_chars")]
        max_chars: Option<u32>,
        #[serde(default)]
        diff: bool,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default, alias = "ref")]
        reference: Option<String>,
        #[serde(default, alias = "show_hidden")]
        show_hidden: bool,
    },
    Act {
        request: BrowserAutomationRequest,
    },
    #[serde(rename_all = "camelCase")]
    OpenFile {
        path: String,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        col: Option<u32>,
    },
    /// Opens the viewer on a remote desktop share this device joined (`rd share open`).
    #[serde(rename_all = "camelCase")]
    OpenRemoteDesktopShare {
        host_id: String,
        label: String,
        grant_id: String,
    },
    /// A URL the OS asked a second Ferryx process to open (Ferryx as the default browser).
    /// The running app opens it in a new browser tab.
    #[serde(rename_all = "camelCase")]
    OpenInboundUrl {
        url: String,
    },
    #[serde(rename_all = "camelCase")]
    Open {
        url: String,
        #[serde(default, alias = "workspace_id")]
        workspace_id: Option<String>,
        #[serde(default, alias = "worktree_path")]
        worktree_path: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        incognito: bool,
    },
    #[serde(rename_all = "camelCase")]
    Navigate {
        #[serde(alias = "browser_id")]
        browser_id: String,
        url: String,
    },
    #[serde(rename_all = "camelCase")]
    Back {
        #[serde(alias = "browser_id")]
        browser_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Forward {
        #[serde(alias = "browser_id")]
        browser_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Reload {
        #[serde(alias = "browser_id")]
        browser_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Close {
        #[serde(alias = "browser_id")]
        browser_id: String,
    },
    Identify,
    /// Extracts the page's content (rendered text, markdown, or serialized DOM), bounded by
    /// `max_chars`. Sensitive page data: admitted only with a read grant on the tab's origin.
    #[serde(rename_all = "camelCase")]
    Read {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(default)]
        format: Option<BrowserReadFormat>,
        #[serde(default, alias = "max_chars")]
        max_chars: Option<u32>,
    },
    #[serde(rename_all = "camelCase")]
    Eval {
        #[serde(alias = "browser_id")]
        browser_id: String,
        script: String,
    },
    #[serde(rename_all = "camelCase")]
    Wait {
        #[serde(alias = "browser_id")]
        browser_id: String,
        condition: BrowserWaitCondition,
    },
    #[serde(rename_all = "camelCase")]
    Console {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(default, alias = "errors_only")]
        errors_only: Option<bool>,
        #[serde(default)]
        clear: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    Focus {
        #[serde(alias = "browser_id")]
        browser_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Screenshot {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(alias = "out_path")]
        out_path: String,
        #[serde(default, alias = "full_page")]
        full_page: bool,
        #[serde(default, alias = "ref")]
        reference: Option<String>,
        #[serde(default)]
        annotated: bool,
    },
    /// Exports the tab as a PDF via CDP `Page.printToPDF`. When `out_path` is `None`, writes
    /// atomically to `<data>/agent-pdfs/<controller>/<uuid>.pdf` without an approval card; any
    /// other destination requires a one-shot file capability approval.
    #[serde(rename_all = "camelCase")]
    Pdf {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(default, alias = "out_path")]
        out_path: Option<String>,
        #[serde(default)]
        format: Option<String>,
        #[serde(default)]
        landscape: bool,
        #[serde(default = "default_true", alias = "print_background")]
        print_background: bool,
    },
    #[serde(rename_all = "camelCase")]
    Cookies {
        #[serde(alias = "browser_id")]
        browser_id: String,
        action: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        path: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Storage {
        #[serde(alias = "browser_id")]
        browser_id: String,
        kind: String,
        action: String,
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default, alias = "clear_all")]
        clear_all: Option<bool>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        domain: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    TabList,
    #[serde(rename_all = "camelCase")]
    TabNew {
        #[serde(default)]
        url: Option<String>,
        #[serde(default, alias = "workspace_id")]
        workspace_id: Option<String>,
        #[serde(default, alias = "worktree_path")]
        worktree_path: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        incognito: bool,
    },
    #[serde(rename_all = "camelCase")]
    TabSwitch {
        #[serde(default, alias = "browser_id")]
        browser_id: Option<String>,
        #[serde(default)]
        index: Option<usize>,
    },
    #[serde(rename_all = "camelCase")]
    TabClose {
        #[serde(default, alias = "browser_id")]
        browser_id: Option<String>,
        #[serde(default)]
        index: Option<usize>,
    },
    #[serde(rename_all = "camelCase")]
    StateSave {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(alias = "out_path")]
        out_path: String,
    },
    #[serde(rename_all = "camelCase")]
    StateLoad {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(alias = "in_path")]
        in_path: String,
    },
    #[serde(rename_all = "camelCase")]
    Dialog {
        #[serde(alias = "browser_id")]
        browser_id: String,
        action: String,
        #[serde(default, alias = "prompt_text")]
        prompt_text: Option<String>,
        #[serde(default)]
        policy: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Download {
        #[serde(default, alias = "browser_id")]
        browser_id: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        id: Option<String>,
        action: String,
    },
    #[serde(rename_all = "camelCase")]
    Highlight {
        #[serde(alias = "browser_id")]
        browser_id: String,
        selector: String,
        #[serde(default, alias = "duration_ms")]
        duration_ms: Option<u64>,
    },
    /// QA probe: drops the file at `path` on the page at viewport point (`x`, `y`), CSS
    /// pixels, through CDP. `serde_json::Number` keeps the enum `Eq`.
    #[serde(rename_all = "camelCase")]
    DropFiles {
        #[serde(alias = "browser_id")]
        browser_id: String,
        path: String,
        x: serde_json::Number,
        y: serde_json::Number,
    },
    #[serde(rename_all = "camelCase")]
    RemoteAttach {
        #[serde(default)]
        protocol_version: Option<u32>,
    },
    /// Settings > Browser > Extensions from the CLI: `list`, or `remove` of `extension_id`
    /// (Chrome confirms the removal in its own dialog, as from the Settings row).
    #[serde(rename_all = "camelCase")]
    Extensions {
        action: String,
        #[serde(default, alias = "extension_id")]
        extension_id: Option<String>,
        #[serde(default)]
        profile: Option<String>,
    },
    /// The tab's recent requests (Chromium engine tabs): URLs, statuses, timing and sizes with
    /// credential headers and secret parameters redacted. Recording starts with the first call.
    #[serde(rename_all = "camelCase")]
    NetworkList {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(default)]
        limit: Option<u32>,
        #[serde(default)]
        clear: Option<bool>,
    },
    /// One logged response body, capped at `max_bytes`; needs an eval grant.
    #[serde(rename_all = "camelCase")]
    NetworkBody {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(alias = "request_id")]
        request_id: String,
        #[serde(default, alias = "max_bytes")]
        max_bytes: Option<u32>,
    },
    /// Emulates a device's viewport in a Chromium engine tab until `ViewportReset`.
    #[serde(rename_all = "camelCase")]
    ViewportSet {
        #[serde(alias = "browser_id")]
        browser_id: String,
        width: u32,
        height: u32,
        #[serde(default, alias = "device_scale_factor")]
        device_scale_factor: Option<serde_json::Number>,
        #[serde(default)]
        mobile: Option<bool>,
        #[serde(default)]
        touch: Option<bool>,
        #[serde(default, alias = "user_agent")]
        user_agent: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ViewportReset {
        #[serde(alias = "browser_id")]
        browser_id: String,
    },
    /// Emulates CSS media type and media features (`prefers-color-scheme`,
    /// `prefers-reduced-motion`) on a Chromium tab via CDP `Emulation.setEmulatedMedia`.
    #[serde(rename_all = "camelCase")]
    EmulateMedia {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(default)]
        media: Option<String>,
        #[serde(default, alias = "color_scheme")]
        color_scheme: Option<String>,
        #[serde(default, alias = "reduced_motion")]
        reduced_motion: Option<String>,
        #[serde(default)]
        reset: bool,
    },
    /// Checks horizontal overflow and empty SVGs on the tab (bounded to 5,000 elements / 10
    /// entries per list).
    #[serde(rename_all = "camelCase")]
    CheckLayout {
        #[serde(alias = "browser_id")]
        browser_id: String,
    },
    /// Runs a sequence of up to 20 steps on a tab; every step re-runs full policy, origin
    /// grant, and lease-fence checks before executing.
    #[serde(rename_all = "camelCase")]
    Batch {
        #[serde(alias = "browser_id")]
        browser_id: String,
        steps: Vec<BatchStep>,
        #[serde(default = "default_true", alias = "stop_on_error")]
        stop_on_error: bool,
    },
    /// Stores a RAM-only zeroized secret scoped to the calling controller (30-minute TTL).
    #[serde(rename_all = "camelCase")]
    SecretSet {
        name: String,
        value: RedactedSecret,
    },
    /// Lists secret names and remaining TTLs owned by the calling controller (never values).
    #[serde(rename_all = "camelCase")]
    SecretList,
    /// Clears one named secret or all secrets owned by the calling controller.
    #[serde(rename_all = "camelCase")]
    SecretClear {
        #[serde(default)]
        name: Option<String>,
    },
    /// Fills or types a stored RAM-only secret into an observed element (or focused element for
    /// `type`) strictly inside an isolated world, respecting `eval_blocks_vault` and never
    /// echoing the secret back in replies, logs, or errors.
    #[serde(rename_all = "camelCase")]
    SecretFill {
        #[serde(alias = "browser_id")]
        browser_id: String,
        generation: u64,
        #[serde(default, alias = "ref")]
        reference: Option<String>,
        #[serde(alias = "secret_name", alias = "secret")]
        secret_name: String,
        mode: SecretFillMode,
        #[serde(default)]
        postcondition: Option<BrowserWaitCondition>,
    },
    /// Attaches a local file to an observed `<input type="file">` element after one-shot
    /// file-capability approval in app chrome.
    #[serde(rename_all = "camelCase")]
    Upload {
        #[serde(alias = "browser_id")]
        browser_id: String,
        path: String,
        #[serde(alias = "ref")]
        reference: String,
        #[serde(default)]
        generation: Option<u64>,
    },
    /// Dispatches trusted native input (key, text, or viewport click) on a desktop tab of
    /// either engine (CDP on a Chromium engine tab, the platform input path on a system
    /// webview tab) after one-shot native-capability approval in app chrome.
    #[serde(rename_all = "camelCase")]
    NativeInput {
        #[serde(alias = "browser_id")]
        browser_id: String,
        action: BrowserNativeInputAction,
    },
    /// Hands tab control back to the desktop user (reclaiming the agent lease) without closing
    /// the tab.
    #[serde(rename_all = "camelCase")]
    RequestHelp {
        #[serde(alias = "browser_id")]
        browser_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Explicitly claims or releases the tab's agent lease (the local twin of the remote driver
    /// lease): acquire returns the lease epoch and TTL; release may fence on that epoch.
    #[serde(rename_all = "camelCase")]
    TabLease {
        #[serde(alias = "browser_id")]
        browser_id: String,
        action: String,
        #[serde(default, alias = "lease_epoch")]
        lease_epoch: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BrowserNativeInputAction {
    #[serde(alias = "keypress")]
    Key {
        key: String,
    },
    Type {
        text: String,
    },
    #[serde(rename_all = "camelCase")]
    Click {
        x: serde_json::Number,
        y: serde_json::Number,
        #[serde(default)]
        click_count: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum BrowserVaultCliAction {
    ListForPage,
    RequestUse {
        handle: String,
    },
    Fill {
        handle: String,
        grant: String,
    },
    Totp {
        handle: String,
        grant: String,
    },
    #[serde(rename_all = "camelCase")]
    GeneratePassword {
        #[serde(default)]
        length: Option<u32>,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default, alias = "include_lowercase")]
        include_lowercase: Option<bool>,
        #[serde(default, alias = "include_uppercase")]
        include_uppercase: Option<bool>,
        #[serde(default, alias = "include_digits")]
        include_digits: Option<bool>,
        #[serde(default, alias = "include_symbols")]
        include_symbols: Option<bool>,
        #[serde(default, alias = "avoid_ambiguous")]
        avoid_ambiguous: Option<bool>,
        #[serde(default, alias = "word_count")]
        word_count: Option<u32>,
        #[serde(default)]
        separator: Option<String>,
        #[serde(default)]
        capitalize: Option<bool>,
        #[serde(default, alias = "include_number")]
        include_number: Option<bool>,
        #[serde(default, alias = "store_as")]
        store_as: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultCredentialHandle {
    pub handle: String,
    pub origin: String,
    pub username: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum VaultCliReply {
    ListForPage {
        handles: Vec<VaultCredentialHandle>,
    },
    RequestUse {
        grant: String,
        expires_in_secs: u64,
    },
    Fill {
        status: VaultFillStatus,
    },
    Totp {
        filled: bool,
        code_never_returned: bool,
    },
    GeneratePassword {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret_name: Option<String>,
        strength_score: u8,
        entropy_bits: serde_json::Number,
    },
}

/// A closed set of fill outcomes. The page script can distinguish these but must never
/// report a value, selector, field count, or exception text: any of those would turn the
/// reply into a read oracle for the credential it just placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VaultFillStatus {
    /// The password (and possibly the username) were written into visible fields.
    Filled,
    /// Only a username field was found; no password was written.
    UsernameOnly,
    /// The password field exists but every candidate was hidden or unusable.
    NotVisible,
    /// No usable field was found at all.
    NoFields,
    /// The document was no longer the approved origin when the script ran.
    OriginMismatch,
    /// The script ran in a subframe and refused to touch the page.
    NotTop,
    /// The script was dispatched but this engine cannot report its result back.
    Dispatched,
}

impl VaultFillStatus {
    /// Maps the raw script token to the closed set. An unrecognised token is reported as
    /// dispatched rather than as success, so a new script outcome can never be mistaken
    /// for a verified fill.
    pub fn from_script_token(token: &str) -> Self {
        match token.trim() {
            "filled" => Self::Filled,
            "username-only" => Self::UsernameOnly,
            "not-visible" => Self::NotVisible,
            "no-fields" => Self::NoFields,
            "origin-mismatch" => Self::OriginMismatch,
            "not-top" => Self::NotTop,
            _ => Self::Dispatched,
        }
    }
}

/// Custom serde deserializer that cleanly converts between a u64 integer or decimal string
/// without falling back to legacy modes or non-numeric types.
pub fn deserialize_u64_or_decimal_string<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct U64OrDecimalStringVisitor;

    impl<'de> serde::de::Visitor<'de> for U64OrDecimalStringVisitor {
        type Value = Option<u64>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a u64 integer or a decimal string")
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(Some(v))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if v >= 0 {
                Ok(Some(v as u64))
            } else {
                Err(E::custom("expected non-negative integer for u64"))
            }
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            trimmed
                .parse::<u64>()
                .map(Some)
                .map_err(|_| E::custom(format!("invalid decimal string for u64: '{v}'")))
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }
    }

    deserializer.deserialize_option(U64OrDecimalStringVisitor)
}

fn never_grant_client_approval<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ = bool::deserialize(deserializer);
    Ok(false)
}

/// Closed remote browser operations permitted over framed remote transport.
///
/// Excludes the lifecycle and capture commands (List, Open, Close, Focus, Screenshot, Cookies,
/// Storage, RemoteAttach): those belong to the local CLI driver, not to a remote control
/// session. Input commands (click, fill, keypress) are permitted because the remote backend
/// guards every one of them with the driver lease, desktop epoch, instance id and document
/// generation, so a remote session can only act while it holds control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "camelCase")]
pub enum RemoteBrowserOperation {
    #[serde(rename_all = "camelCase")]
    Navigate { browser_id: String, url: String },
    #[serde(rename_all = "camelCase")]
    Back { browser_id: String },
    #[serde(rename_all = "camelCase")]
    Forward { browser_id: String },
    #[serde(rename_all = "camelCase")]
    Reload { browser_id: String },
    #[serde(rename_all = "camelCase")]
    Click {
        browser_id: String,
        #[serde(default)]
        reference: Option<String>,
        #[serde(default)]
        snapshot_id: Option<String>,
        #[serde(default, deserialize_with = "deserialize_u64_or_decimal_string")]
        map_revision: Option<u64>,
        #[serde(default)]
        u: Option<f64>,
        #[serde(default)]
        v: Option<f64>,
        #[serde(default)]
        stream_id: Option<u32>,
        #[serde(default)]
        sequence_number: Option<u32>,
        #[serde(default, deserialize_with = "deserialize_u64_or_decimal_string")]
        document_generation: Option<u64>,
        #[serde(default, deserialize_with = "deserialize_u64_or_decimal_string")]
        viewport_revision: Option<u64>,
        #[serde(default)]
        capture_rect: Option<crate::browser::model::LogicalRect>,
        #[serde(default)]
        geometry_source: Option<String>,
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
    },
    #[serde(rename_all = "camelCase")]
    Fill {
        browser_id: String,
        reference: String,
        value: String,
        #[serde(default)]
        snapshot_id: Option<String>,
        #[serde(default, deserialize_with = "deserialize_u64_or_decimal_string")]
        map_revision: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Keypress { browser_id: String, key: String },
    #[serde(rename_all = "camelCase")]
    Wait {
        browser_id: String,
        condition: BrowserWaitCondition,
        #[serde(default, alias = "timeout_ms")]
        timeout_ms: Option<u64>,
        #[serde(default, deserialize_with = "never_grant_client_approval")]
        has_approval: bool,
    },
    #[serde(rename_all = "camelCase")]
    Eval {
        browser_id: String,
        script: String,
        #[serde(default, deserialize_with = "never_grant_client_approval")]
        has_approval: bool,
    },
    #[serde(rename_all = "camelCase")]
    GetState { browser_id: String },
    #[serde(rename_all = "camelCase")]
    Snapshot { browser_id: String },
    #[serde(rename_all = "camelCase")]
    List {
        #[serde(default)]
        workspace_id: Option<String>,
        #[serde(default)]
        worktree_slug: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Execute {
        browser_id: String,
        command: String,
        #[serde(default)]
        params: Option<serde_json::Value>,
        #[serde(default)]
        document_generation: Option<String>,
        #[serde(default)]
        browser_instance_id: Option<String>,
        #[serde(default)]
        desktop_epoch: Option<String>,
        #[serde(default)]
        lease_epoch: Option<String>,
        #[serde(default)]
        device_id: Option<String>,
        #[serde(default)]
        connection_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    SubscribeViewer {
        browser_id: String,
        device_id: String,
        viewer_instance_id: String,
        #[serde(default)]
        options: Option<ferryx_browser::remote::browser_protocol::BrowserSubscribeOptions>,
    },
    #[serde(rename_all = "camelCase")]
    UnsubscribeViewer {
        browser_id: String,
        subscription_id: String,
    },
    #[serde(rename_all = "camelCase")]
    ClaimDriver {
        browser_id: String,
        device_id: String,
        connection_id: String,
        subscription_id: String,
        #[serde(default, deserialize_with = "deserialize_u64_or_decimal_string")]
        lease_epoch: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    ReleaseDriver {
        subscription_id: String,
        #[serde(default, deserialize_with = "deserialize_u64_or_decimal_string")]
        lease_epoch: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    HeartbeatDriver {
        device_id: String,
        connection_id: String,
        subscription_id: String,
        #[serde(default, deserialize_with = "deserialize_u64_or_decimal_string")]
        lease_epoch: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    RequestHelp { browser_id: String, reason: String },
    #[serde(rename_all = "camelCase")]
    DoneHandoff {
        browser_id: String,
        #[serde(default)]
        cancel: bool,
    },
}

impl RemoteBrowserOperation {
    pub fn validate(&self) -> Result<(), IpcError> {
        match self {
            Self::List { .. } => Ok(()),
            Self::Execute {
                browser_id,
                command,
                ..
            } => {
                if browser_id.trim().is_empty() {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "browserId required",
                    ));
                }
                if command.trim().is_empty() {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "command required",
                    ));
                }
                Ok(())
            }
            Self::SubscribeViewer { browser_id, .. } => {
                if browser_id.trim().is_empty() {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "browserId required",
                    ));
                }
                Ok(())
            }
            Self::UnsubscribeViewer { browser_id, .. } => {
                if browser_id.trim().is_empty() {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "browserId required",
                    ));
                }
                Ok(())
            }
            Self::ClaimDriver { .. }
            | Self::ReleaseDriver { .. }
            | Self::HeartbeatDriver { .. } => Ok(()),
            Self::RequestHelp { browser_id, reason } => {
                if browser_id.trim().is_empty() {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "browserId required",
                    ));
                }
                if reason.trim().is_empty() {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "reason required",
                    ));
                }
                Ok(())
            }
            Self::DoneHandoff { browser_id, .. } => {
                if browser_id.trim().is_empty() {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "browserId required",
                    ));
                }
                Ok(())
            }
            Self::Navigate { url, .. } => {
                crate::browser::security::validate_url_remote(url)
                    .map_err(|e| remote_url_error_to_ipc(IpcError::from(e)))?;
                Ok(())
            }
            Self::Fill {
                reference,
                value,
                snapshot_id,
                map_revision,
                ..
            } => {
                crate::browser::remote_input::validate_fill(reference, value)
                    .map_err(|e| IpcError::new(IpcErrorCode::InvalidArgument, e.to_string()))?;
                match (snapshot_id, map_revision) {
                    (Some(sid), Some(_)) if !sid.trim().is_empty() => {}
                    _ => {
                        return Err(IpcError::new(
                            IpcErrorCode::Custom("BROWSER_INVALID_SNAPSHOT".into()),
                            "remote fill requires valid snapshot_id and map_revision",
                        ));
                    }
                }
                Ok(())
            }
            Self::Keypress { key, .. } => {
                crate::browser::remote_input::validate_page_key(key)
                    .map_err(|e| IpcError::new(IpcErrorCode::InvalidArgument, e.to_string()))?;
                Ok(())
            }
            Self::Eval {
                script,
                has_approval,
                ..
            } => {
                crate::browser::remote_input::validate_eval_script(script, *has_approval)
                    .map_err(|e| IpcError::new(IpcErrorCode::InvalidArgument, e.to_string()))?;
                Ok(())
            }
            Self::Wait {
                condition,
                has_approval,
                ..
            } => {
                let script: Option<&str> = match condition {
                    BrowserWaitCondition::Function { script } => Some(script.as_str()),
                    BrowserWaitCondition::WithTimeout { inner, .. } => match &**inner {
                        BrowserWaitCondition::Function { script } => Some(script.as_str()),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(script) = script {
                    crate::browser::remote_input::validate_eval_script(script, *has_approval)
                        .map_err(|e| IpcError::new(IpcErrorCode::InvalidArgument, e.to_string()))?;
                }
                Ok(())
            }
            Self::Click {
                reference,
                snapshot_id,
                map_revision,
                u,
                v,
                ..
            } => {
                if let Some(ref_str) = reference {
                    if ref_str.trim().is_empty() {
                        return Err(IpcError::new(
                            IpcErrorCode::InvalidArgument,
                            "click reference cannot be empty",
                        ));
                    }
                    match (snapshot_id, map_revision) {
                        (Some(sid), Some(_)) if !sid.trim().is_empty() => {}
                        _ => {
                            return Err(IpcError::new(
                                IpcErrorCode::Custom("BROWSER_INVALID_SNAPSHOT".into()),
                                "remote reference click requires valid snapshot_id and map_revision",
                            ));
                        }
                    }
                } else if let (Some(u_val), Some(v_val)) = (*u, *v) {
                    if !u_val.is_finite()
                        || !v_val.is_finite()
                        || !(0.0..=1.0).contains(&u_val)
                        || !(0.0..=1.0).contains(&v_val)
                    {
                        return Err(IpcError::new(
                            IpcErrorCode::InvalidArgument,
                            "click coordinates must be finite and within [0.0, 1.0]",
                        ));
                    }
                } else {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "click requires either reference or (u, v) coordinates",
                    ));
                }
                Ok(())
            }
            Self::Snapshot { browser_id } => {
                if browser_id.trim().is_empty() {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "browser_id cannot be empty",
                    ));
                }
                Ok(())
            }
            Self::Back { .. }
            | Self::Forward { .. }
            | Self::Reload { .. }
            | Self::GetState { .. } => Ok(()),
        }
    }
}

/// Maps a URL policy failure on a remote operation onto the remote error codes: a malformed
/// URL is a bad request. A scheme denial keeps `BROWSER_URL_SCHEME_DENIED`, the local CLI's
/// code: it refuses this URL, not the driver lease (`BROWSER_FORBIDDEN` would drop it).
pub fn remote_url_error_to_ipc(e: IpcError) -> IpcError {
    match e.code {
        IpcErrorCode::BrowserUrlInvalid => IpcError::new(
            IpcErrorCode::Custom("BROWSER_INVALID_REQUEST".into()),
            e.message,
        ),
        _ => e,
    }
}

/// Maps a driver broker refusal by variant: a lease problem is a policy refusal and a
/// busy lease or a rate limit keeps its own retryable code (the daemon maps
/// BROWSER_DRIVER_BUSY and RATE_LIMITED back to typed errors).
pub fn driver_error_to_ipc(e: crate::browser::remote_driver::RemoteDriverError) -> IpcError {
    use crate::browser::remote_driver::RemoteDriverError;
    let code = match e {
        RemoteDriverError::RateLimited => IpcErrorCode::RateLimited,
        RemoteDriverError::BrowserDriverBusy { .. } => {
            IpcErrorCode::Custom("BROWSER_DRIVER_BUSY".into())
        }
        RemoteDriverError::InvalidLease(_) => {
            IpcErrorCode::Custom("BROWSER_INVALID_REQUEST".into())
        }
        RemoteDriverError::Unauthorized(_)
        | RemoteDriverError::StaleLease { .. }
        | RemoteDriverError::DesktopReclaimed => IpcErrorCode::Custom("BROWSER_FORBIDDEN".into()),
    };
    IpcError::new(code, e.to_string())
}

/// An authenticated request line: the capability token plus the command itself.
///
/// The control socket drives the user's logged-in browser, so possession of the
/// endpoint address alone must never be sufficient. On Windows the endpoint is a
/// loopback TCP port that every local process can reach, and on unix the socket
/// mode only narrows callers to the same uid. The token is what actually proves
/// the caller was allowed to read the capability file this process wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserCliEnvelope {
    pub token: String,
    #[serde(flatten)]
    pub request: BrowserCliRequest,
}

/// A paired controller's credential, sent beside the transport token
/// (`ferryx browser controllers pair`). Never logged or echoed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerAuth {
    pub id: String,
    pub secret: String,
}

impl std::fmt::Debug for ControllerAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControllerAuth")
            .field("id", &self.id)
            .field("secret", &"[redacted]")
            .finish()
    }
}

/// Optional fields of a CLI envelope read beside the request: the controller credential and
/// the controller management sub-protocol (pairing, grants), which is not a browser request.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCliEnvelopeExtras {
    #[serde(default)]
    pub controller_auth: Option<ControllerAuth>,
    #[serde(default)]
    pub agent: Option<crate::browser::agent::wire::AgentRequest>,
}

pub const BROWSER_CLI_UNAUTHORIZED: &str = "BROWSER_CLI_UNAUTHORIZED";

/// Length of the hex-encoded capability token (32 bytes of entropy).
pub const BROWSER_CLI_TOKEN_BYTES: usize = 32;

/// Capability file that carries the token for the current server instance. It
/// sits beside the socket/port file inside the 0700 runtime directory.
pub fn browser_cli_token_path() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join("browser.token")
}

pub fn token_path_for(endpoint_path: &Path) -> PathBuf {
    endpoint_path.with_file_name(match endpoint_path.file_name().and_then(|n| n.to_str()) {
        Some(name) => format!("{name}.token"),
        None => "browser.token".to_string(),
    })
}

pub fn generate_browser_cli_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; BROWSER_CLI_TOKEN_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Compares two tokens without leaking their matching prefix length through
/// timing. Length is public information here, so an early length check is safe.
pub fn tokens_match(expected: &str, provided: &str) -> bool {
    let expected = expected.as_bytes();
    let provided = provided.as_bytes();
    if expected.len() != provided.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in expected.iter().zip(provided.iter()) {
        difference |= left ^ right;
    }
    difference == 0
}

pub fn write_token_file(path: &Path, token: &str) -> Result<(), BrowserError> {
    match fs::symlink_metadata(path) {
        Ok(_) => fs::remove_file(path).map_err(|error| {
            BrowserError::Internal(format!(
                "Failed to replace browser CLI token file {}: {error}",
                path.display()
            ))
        })?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(BrowserError::Internal(format!(
                "Failed to inspect browser CLI token file {}: {error}",
                path.display()
            )))
        }
    }
    fs::write(path, token).map_err(|error| {
        BrowserError::Internal(format!("Failed to write browser CLI token file: {error}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            BrowserError::Internal(format!(
                "Failed to restrict browser CLI token file permissions: {error}"
            ))
        })?;
    }
    Ok(())
}

pub fn read_token_file(path: &Path) -> Result<String, BrowserError> {
    let token = fs::read_to_string(path).map_err(|error| {
        BrowserError::CliUnavailable(format!("Ferryx desktop app is not running: {error}"))
    })?;
    let token = token.trim().to_string();
    if token.is_empty() {
        return Err(BrowserError::CliUnavailable(format!(
            "Invalid browser CLI token in {}: token is empty",
            path.display()
        )));
    }
    Ok(token)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserReadFormat {
    /// The page's main content distilled to plain text (headings, paragraphs, lists).
    Text,
    /// The page's main content distilled to markdown (title, byline, headings, links, lists,
    /// code, tables).
    Markdown,
    /// The serialized DOM (`document.documentElement.outerHTML`).
    Dom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BrowserCliResponse {
    Vault(VaultCliReply),
    List {
        sessions: Vec<BrowserSessionSummary>,
    },
    Profiles {
        profiles: Vec<BrowserProfileInfo>,
    },
    Snapshot {
        snapshot: BrowserAutomationSnapshot,
    },
    /// A compact diff against the previous snapshot for `(controller, browser_id)`.
    #[serde(rename_all = "camelCase")]
    SnapshotDiff {
        browser_id: String,
        generation: u64,
        url: String,
        title: String,
        truncated: bool,
        diff: crate::browser::agent::protocol::SnapshotDiff,
    },
    /// A text-mode observe: refs in `text` act like an element observe's.
    #[serde(rename_all = "camelCase")]
    SnapshotText {
        browser_id: String,
        generation: u64,
        url: String,
        title: String,
        text: String,
        truncated: bool,
    },
    /// `dispatched`/`applied` are flattened into the response; an old client that reads only
    /// `type` still sees `acted`.
    Acted {
        #[serde(flatten)]
        outcome: crate::browser::model::BrowserActOutcome,
    },
    /// Metadata-only broker fill outcome. The secret is never echoed.
    #[serde(rename_all = "camelCase")]
    VaultBrokerFilled {
        filled: bool,
    },
    /// Metadata-only live tab origin for daemon-internal broker fill resolution.
    #[serde(rename_all = "camelCase")]
    TabOrigin {
        origin: String,
    },
    /// Daemon-internal in-memory exported site state for login handoff (redacted `Debug`,
    /// zeroized on drop).
    #[serde(rename_all = "camelCase")]
    LoginHandoffExported {
        state: crate::browser::login_handoff::ExportedSiteState,
    },
    /// Daemon-internal post-reload inspection after importing a single-site login handoff.
    #[serde(rename_all = "camelCase")]
    LoginHandoffImported {
        summary: crate::browser::login_handoff::ImportedReloadSummary,
    },
    /// Daemon-internal approval resolution from the attached desktop GUI process.
    #[serde(rename_all = "camelCase")]
    DaemonAgentApprovalResult {
        resolution: crate::browser::agent::protocol::ApprovalResolution,
    },
    Opened {
        browser: BrowserSessionSummary,
        adoption: crate::browser::adoption::BrowserAdoption,
    },
    Navigated,
    Closed,
    Identified {
        browser: Option<BrowserSessionSummary>,
    },
    /// `browser read`: extracted page content in the requested format.
    #[serde(rename_all = "camelCase")]
    ReadContent {
        browser_id: String,
        url: String,
        title: String,
        format: BrowserReadFormat,
        content: String,
        truncated: bool,
        /// The article's author line, when the distiller found one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        byline: Option<String>,
        /// Whether a main article was found (always false for the DOM format).
        #[serde(default)]
        distilled: bool,
        /// Why the content is best-effort (the page has no article); absent for an article.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Evaluated {
        result: Option<String>,
        truncated: bool,
    },
    Waited,
    Focused,
    ScreenshotSaved {
        path: String,
    },
    #[serde(rename_all = "camelCase")]
    PdfSaved {
        path: String,
        #[serde(default)]
        bytes: u64,
    },
    ConsoleEntries {
        entries: Vec<BrowserConsoleEntry>,
    },
    CookieEntries {
        cookies: Vec<BrowserCookieEntry>,
    },
    StorageValue {
        value: Option<String>,
    },
    TabSwitched {
        browser: BrowserSessionSummary,
        index: usize,
    },
    StateSaved {
        path: String,
    },
    StateLoaded,
    #[serde(rename_all = "camelCase")]
    RemoteAttached {
        service_epoch: String,
        protocol_version: u32,
    },
    DialogHandled {
        dialog: crate::browser::model::BrowserDialogEntry,
    },
    DialogEntries {
        dialogs: Vec<crate::browser::model::BrowserDialogEntry>,
    },
    DialogPolicySet {
        policy: String,
    },
    DownloadStarted {
        download: crate::browser::download::DownloadRecord,
    },
    Downloads {
        downloads: Vec<crate::browser::download::DownloadRecord>,
    },
    DownloadCancelled {
        id: String,
        cancelled: bool,
    },
    Highlighted {
        highlight: crate::browser::picker::BrowserHighlightResult,
    },
    FilesDropped {
        calls: serde_json::Value,
    },
    Extensions {
        listing: serde_json::Value,
    },
    /// `NetworkList`: `entries`, `dropped`, `withheld`, `startedNow`.
    NetworkLog {
        listing: serde_json::Value,
    },
    /// `NetworkBody`: `id`, `mimeType`, `base64`, `body`, `size`, `truncated`.
    NetworkBody {
        body: serde_json::Value,
    },
    ViewportChanged {
        reset: bool,
    },
    MediaEmulated {
        reset: bool,
    },
    LayoutChecked {
        report: crate::browser::agent::protocol::LayoutCheckReport,
    },
    #[serde(rename_all = "camelCase")]
    BatchCompleted {
        browser_id: String,
        completed: usize,
        total: usize,
        stopped_early: bool,
        results: Vec<BatchStepOutcome>,
    },
    SecretStored {
        secret: crate::browser::agent::secrets::SecretMetadata,
    },
    SecretList {
        secrets: Vec<crate::browser::agent::secrets::SecretMetadata>,
    },
    SecretCleared {
        cleared: usize,
    },
    #[serde(rename_all = "camelCase")]
    FileOpened {
        path: String,
    },
    InboundUrlOpened,
    /// The app took the share; the viewer itself reports whether the host let it in.
    RemoteDesktopShareOpening,
    #[serde(rename_all = "camelCase")]
    Uploaded {
        browser_id: String,
        name: String,
        bytes: u64,
        sha256: String,
    },
    #[serde(rename_all = "camelCase")]
    NativeInputDispatched {
        browser_id: String,
        input_mode: String,
    },
    #[serde(rename_all = "camelCase")]
    HelpRequested {
        browser_id: String,
        handed_off: bool,
        reason: Option<String>,
    },
    /// `browser lease acquire`: the claimed lease epoch and its remaining life in milliseconds.
    #[serde(rename_all = "camelCase")]
    TabLeaseAcquired {
        browser_id: String,
        lease_epoch: u64,
        expires_in_ms: u64,
    },
    /// `browser lease release`: the tab's agent lease ended.
    #[serde(rename_all = "camelCase")]
    TabLeaseReleased {
        browser_id: String,
    },
    Error {
        code: String,
        message: String,
        /// Structured context of the failure (for example a typed input refusal), carried
        /// from `IpcError::details` so the daemon can rebuild the typed error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
    },
}

pub const CLI_OPEN_FILE_EVENT: &str = "ferryx:cli-open-file";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliOpenFilePayload {
    pub path: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

pub const CLI_OPEN_RD_SHARE_EVENT: &str = "ferryx:cli-open-rd-share";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliOpenRdSharePayload {
    pub host_id: String,
    pub label: String,
    pub grant_id: String,
}

#[cfg(unix)]
pub fn browser_cli_socket_path() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join("browser.sock")
}

#[cfg(not(unix))]
pub fn browser_cli_socket_path() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join("browser.port")
}

struct EndpointLock {
    _file: std::fs::File,
}

fn claim_host_browser_cli_endpoint(
    endpoint_path: &Path,
) -> Result<Option<EndpointLock>, BrowserError> {
    let lock_path = endpoint_lock_path(endpoint_path);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| BrowserError::Internal(e.to_string()))?;
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|e| BrowserError::Internal(e.to_string()))?
    };
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| BrowserError::Internal(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                return Ok(None);
            }
            return Err(BrowserError::Internal(err.to_string()));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED =
            unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
                return Ok(None);
            }
            return Err(BrowserError::Internal(err.to_string()));
        }
    }
    Ok(Some(EndpointLock { _file: file }))
}

/// Returns the token file path beside a browser CLI endpoint (`<endpoint>.token`).
pub fn browser_cli_endpoint_token_path(endpoint_path: &Path) -> PathBuf {
    token_path_for(endpoint_path)
}

/// Returns the advisory lock file path beside a browser CLI endpoint (`<endpoint>.lock`).
pub fn browser_cli_endpoint_lock_path(endpoint_path: &Path) -> PathBuf {
    endpoint_lock_path(endpoint_path)
}

pub fn is_daemon_internal(request: &BrowserCliRequest) -> bool {
    matches!(
        request,
        BrowserCliRequest::VaultBrokerFill { .. }
            | BrowserCliRequest::VaultTabOrigin { .. }
            | BrowserCliRequest::LoginHandoffExport { .. }
            | BrowserCliRequest::LoginHandoffImport { .. }
            | BrowserCliRequest::DaemonAgentForward { .. }
            | BrowserCliRequest::DaemonAgentApproval { .. }
    )
}

/// Local endpoint served by the Ferryx daemon when no desktop app is attached (or alongside the
/// desktop endpoint without competing for its socket lock). Clients resolve desktop first, daemon
/// second.
#[cfg(unix)]
pub fn daemon_browser_cli_socket_path() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join("browser-daemon.sock")
}

#[cfg(not(unix))]
pub fn daemon_browser_cli_socket_path() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join("browser-daemon.port")
}

/// Which local browser agent endpoint answered a client connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedBrowserEndpoint {
    Desktop,
    Daemon,
}

/// Handle to a managed browser agent endpoint server started via
/// [`start_browser_agent_server_at_path_managed`]. Calling [`Self::stop`] or dropping the handle
/// ends the accept loop, cleans up the endpoint files, and releases the endpoint lock.
pub struct BrowserCliServerHandle {
    stop_tx: tokio::sync::watch::Sender<bool>,
    endpoint_path: PathBuf,
}

impl BrowserCliServerHandle {
    pub fn endpoint_path(&self) -> &Path {
        &self.endpoint_path
    }

    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }
}

impl Drop for BrowserCliServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_server_task(future: impl std::future::Future<Output = ()> + Send + 'static) {
    tokio::spawn(ferryx_foundation::task::boxed(future));
}

/// Outcome of starting the browser CLI endpoint. Several GUIs share one runtime directory, so
/// at most one of them serves `browser.sock` (`browser.port` on Windows) and its token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserCliServerStart {
    /// This process holds the endpoint lock and serves the endpoint until its listener ends.
    Serving,
    /// A live instance already holds the endpoint lock. This process left the endpoint and its
    /// token untouched and serves no browser CLI endpoint of its own.
    ServedByPeer,
}

/// Serves the local browser agent protocol on `endpoint_path` backed by `host`, returning a
/// [`BrowserCliServerHandle`] that stops the listener cleanly when requested or dropped.
/// Works in both desktop and headless/no-desktop daemon builds.
#[cfg(unix)]
pub fn start_browser_agent_server_at_path_managed(
    host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    socket_path: &Path,
) -> Result<(BrowserCliServerStart, Option<BrowserCliServerHandle>), BrowserError> {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let started = start_browser_agent_server_unix(host, socket_path, Some(stop_rx))?;
    let handle = match started {
        BrowserCliServerStart::Serving => Some(BrowserCliServerHandle {
            stop_tx,
            endpoint_path: socket_path.to_path_buf(),
        }),
        BrowserCliServerStart::ServedByPeer => None,
    };
    Ok((started, handle))
}

#[cfg(unix)]
pub fn start_browser_agent_server_at_path(
    host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    socket_path: &Path,
) -> Result<BrowserCliServerStart, BrowserError> {
    start_browser_agent_server_unix(host, socket_path, None)
}

#[cfg(unix)]
fn start_browser_agent_server_unix(
    host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    socket_path: &Path,
    stop_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<BrowserCliServerStart, BrowserError> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::net::UnixListener;

    let runtime_dir = socket_path
        .parent()
        .ok_or_else(|| BrowserError::Internal("browser CLI socket path has no parent".into()))?;
    fs::create_dir_all(runtime_dir).map_err(|error| BrowserError::Internal(error.to_string()))?;
    fs::set_permissions(runtime_dir, fs::Permissions::from_mode(0o700))
        .map_err(|error| BrowserError::Internal(error.to_string()))?;
    let Some(endpoint_lock) = claim_host_browser_cli_endpoint(socket_path)? else {
        tracing::info!(
            path = %socket_path.display(),
            "Another Ferryx instance serves the browser CLI socket; leaving it untouched"
        );
        return Ok(BrowserCliServerStart::ServedByPeer);
    };
    match fs::symlink_metadata(socket_path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(socket_path)
            .map_err(|error| BrowserError::Internal(error.to_string()))?,
        Ok(_) => {
            return Err(BrowserError::Internal(
                "browser CLI socket path is not a socket".into(),
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(BrowserError::Internal(error.to_string())),
    }
    let listener = UnixListener::bind(socket_path)
        .map_err(|error| BrowserError::Internal(error.to_string()))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| BrowserError::Internal(error.to_string()))?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .map_err(|error| BrowserError::Internal(error.to_string()))?;
    let token = Arc::new(generate_browser_cli_token());
    let token_path = token_path_for(socket_path);
    write_token_file(&token_path, token.as_str())?;
    // Publish desktop GUI identity so the daemon can verify the peer before sending a
    // broker-authorized fill. Headless daemon endpoints never publish GUI identity.
    if !host.is_headless() {
        if let Err(error) =
            ferryx_vault::browser_fill_proxy::peer::publish_endpoint_record(socket_path)
        {
            tracing::warn!(%error, "browser CLI could not publish its identity beside the endpoint");
        }
    }

    let managed = stop_rx.is_some();
    let cleanup_socket = socket_path.to_path_buf();
    spawn_server_task(async move {
        // Held for as long as this listener serves: releasing it is what allows a later
        // start to replace the endpoint.
        let _endpoint_lock = endpoint_lock;
        let listener = match tokio::net::UnixListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::error!("Failed to register browser CLI socket with Tokio: {error}");
                return;
            }
        };
        let listener = &listener;
        serve_accept_loop_until(
            move || async move { listener.accept().await.map(|(stream, _)| stream) },
            move |stream| {
                let host = Arc::clone(&host);
                let token = Arc::clone(&token);
                spawn_server_task(async move {
                    let daemon_peer = false;
                    log_connection_result(
                        handle_host_connection(stream, host, token, daemon_peer).await,
                    );
                });
            },
            stop_rx,
        )
        .await;
        if managed {
            let _ = ferryx_foundation::blocking::run_blocking(move || {
                let _ = fs::remove_file(&cleanup_socket);
                let _ = fs::remove_file(&token_path);
                Ok::<_, IpcError>(())
            })
            .await;
        }
        drop(_endpoint_lock);
    });
    Ok(BrowserCliServerStart::Serving)
}

#[cfg(not(unix))]
pub fn start_browser_agent_server_at_path_managed(
    host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    port_path: &Path,
) -> Result<(BrowserCliServerStart, Option<BrowserCliServerHandle>), BrowserError> {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let started = start_browser_agent_server_tcp(host, port_path, Some(stop_rx))?;
    let handle = match started {
        BrowserCliServerStart::Serving => Some(BrowserCliServerHandle {
            stop_tx,
            endpoint_path: port_path.to_path_buf(),
        }),
        BrowserCliServerStart::ServedByPeer => None,
    };
    Ok((started, handle))
}

#[cfg(not(unix))]
pub fn start_browser_agent_server_at_path(
    host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    port_path: &Path,
) -> Result<BrowserCliServerStart, BrowserError> {
    start_browser_agent_server_tcp(host, port_path, None)
}

#[cfg(not(unix))]
fn start_browser_agent_server_tcp(
    host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    port_path: &Path,
    stop_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<BrowserCliServerStart, BrowserError> {
    use std::net::TcpListener;

    let runtime_dir = port_path
        .parent()
        .ok_or_else(|| BrowserError::Internal("browser CLI socket path has no parent".into()))?;
    fs::create_dir_all(runtime_dir).map_err(|error| BrowserError::Internal(error.to_string()))?;
    let Some(endpoint_lock) = claim_host_browser_cli_endpoint(port_path)? else {
        tracing::info!(
            path = %port_path.display(),
            "Another Ferryx instance serves the browser CLI port; leaving it untouched"
        );
        return Ok(BrowserCliServerStart::ServedByPeer);
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|error| BrowserError::Internal(format!("Failed to bind TCP listener: {error}")))?;
    let port = listener
        .local_addr()
        .map_err(|error| BrowserError::Internal(format!("Failed to get local port: {error}")))?
        .port();

    listener
        .set_nonblocking(true)
        .map_err(|error| BrowserError::Internal(error.to_string()))?;

    write_port_file(port_path, port)?;
    let token = Arc::new(generate_browser_cli_token());
    let token_path = token_path_for(port_path);
    write_token_file(&token_path, token.as_str())?;

    let managed = stop_rx.is_some();
    let cleanup_port = port_path.to_path_buf();
    #[cfg(windows)]
    let record_path = port_path.to_path_buf();
    spawn_server_task(async move {
        #[cfg(windows)]
        if !host.is_headless() {
            if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                ferryx_vault::browser_fill_proxy::peer::publish_endpoint_record(&record_path)
                    .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))
            })
            .await
            {
                tracing::warn!(%error, "Failed to publish browser CLI GUI identity");
            }
        }
        // Held for as long as this listener serves: releasing it is what allows a later
        // start to replace the endpoint.
        let _endpoint_lock = endpoint_lock;
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::error!("Failed to register browser CLI TCP listener with Tokio: {error}");
                return;
            }
        };
        let listener = &listener;
        serve_accept_loop_until(
            move || async move { listener.accept().await.map(|(stream, _)| stream) },
            move |stream| {
                let host = Arc::clone(&host);
                let token = Arc::clone(&token);
                spawn_server_task(async move {
                    let daemon_peer = false;
                    log_connection_result(
                        handle_host_connection(stream, host, token, daemon_peer).await,
                    );
                });
            },
            stop_rx,
        )
        .await;
        if managed {
            let _ = ferryx_foundation::blocking::run_blocking(move || {
                let _ = fs::remove_file(&cleanup_port);
                let _ = fs::remove_file(&token_path);
                Ok::<_, IpcError>(())
            })
            .await;
        }
        drop(_endpoint_lock);
    });
    Ok(BrowserCliServerStart::Serving)
}

async fn serve_accept_loop_until<S, F, Fut>(
    mut accept: F,
    mut on_connection: impl FnMut(S),
    mut stop_rx: Option<tokio::sync::watch::Receiver<bool>>,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<S>>,
{
    loop {
        tokio::select! {
            biased;
            _ = wait_server_stopped(&mut stop_rx) => break,
            result = accept() => match result {
                Ok(stream) => on_connection(stream),
                Err(error) => accept_error_backoff(&error).await,
            }
        }
    }
}

async fn wait_server_stopped(stop_rx: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    match stop_rx {
        Some(rx) => {
            if rx.wait_for(|&stopped| stopped).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

pub async fn accept_error_backoff(error: &std::io::Error) {
    tracing::warn!(%error, "browser CLI accept failed; retrying");
    tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
}

pub fn log_connection_result(result: Result<(), BrowserError>) {
    if let Err(error) = result {
        tracing::debug!(%error, "browser CLI connection ended with an error");
    }
}

/// Upper bound for a single CLI request line (1 MiB). A connection whose line
/// exceeds this is rejected with `BROWSER_CLI_REQUEST_TOO_LARGE` instead of

/// tells the authority it departed.
///
/// [`AgentRequest::Presence`]: crate::browser::agent::wire::AgentRequest::Presence
async fn serve_agent_presence<R, W>(
    host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    auth: Option<&ControllerAuth>,
    reader: &mut R,
    mut writer: W,
) -> Result<(), BrowserError>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use crate::browser::agent::wire::AgentResponse;
    use tokio::io::AsyncWriteExt;

    let attended = match auth {
        Some(auth) => crate::browser::agent::runtime::attend(host.as_ref(), auth).await,
        None => Err(IpcError::from(
            crate::browser::agent::AuthorityError::PairingRequired,
        )),
    };
    let response = match &attended {
        Ok(_) => AgentResponse::Present,
        Err(error) => crate::browser::agent::wire::error(error.clone()),
    };
    let mut text = serde_json::to_string(&response)
        .map_err(|error| BrowserError::Internal(error.to_string()))?;
    text.push('\n');
    let written = async {
        writer.write_all(text.as_bytes()).await?;
        writer.flush().await
    }
    .await;
    if let Ok(controller) = attended {
        if written.is_ok() {
            peer_gone(reader).await;
        }
        crate::browser::agent::runtime::depart(host, controller);
    }
    written.map_err(|error| BrowserError::Internal(error.to_string()))
}

/// Serves one accepted browser CLI connection backed by `host` (desktop GUI or headless daemon).
/// `daemon_peer` is the accept path's verdict from [`daemon_peer_verified`]; only a desktop-host
/// connection verified as the daemon may reach daemon-internal broker requests.
async fn handle_host_connection<S>(
    stream: S,
    host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    expected_token: Arc<String>,
    daemon_peer: bool,
) -> Result<(), BrowserError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    use tokio::io::AsyncWriteExt;

    let unauthorized = || BrowserCliResponse::Error {
        code: BROWSER_CLI_UNAUTHORIZED.into(),
        details: None,
        message: "browser CLI requires the capability token of the running Ferryx app".into(),
    };

    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut is_remote_attach = false;
    let request_line = match tokio::time::timeout(
        REQUEST_READ_TIMEOUT,
        read_limited_line(&mut reader, MAX_REQUEST_BYTES),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            return Err(BrowserError::Internal(
                "browser CLI request line not received in time".into(),
            ))
        }
    };
    let response = match request_line {
        Ok(RequestLine::Eof) => return Ok(()),
        Ok(RequestLine::TooLarge) => BrowserCliResponse::Error {
            code: "BROWSER_CLI_REQUEST_TOO_LARGE".into(),
            details: None,
            message: format!(
                "request exceeds the maximum of {MAX_REQUEST_BYTES} bytes per connection"
            ),
        },
        Ok(RequestLine::Line(line)) => {
            // Authorization is decided before the command is interpreted, so an
            // unauthorized peer learns nothing about which commands exist or
            // whether its arguments named a real browser session.
            let extras = serde_json::from_str::<serde_json::Value>(line.trim())
                .ok()
                .filter(|value| {
                    value
                        .get("token")
                        .and_then(|token| token.as_str())
                        .is_some_and(|token| tokens_match(expected_token.as_str(), token))
                })
                .map(|value| {
                    serde_json::from_value::<BrowserCliEnvelopeExtras>(value).unwrap_or_default()
                });
            if let Some(agent) = extras.as_ref().and_then(|extras| extras.agent.clone()) {
                let auth = extras
                    .as_ref()
                    .and_then(|extras| extras.controller_auth.clone());
                use crate::browser::agent::wire::AgentRequest;
                let response = match agent {
                    AgentRequest::Presence => {
                        return serve_agent_presence(host, auth.as_ref(), &mut reader, writer)
                            .await;
                    }
                    // A requester that disconnects while waiting will never read the answer:
                    // its request ends so the approval card closes (F3 r2, todo 68).
                    AgentRequest::Await { approval_id } => {
                        let request = AgentRequest::Await {
                            approval_id: approval_id.clone(),
                        };
                        tokio::select! {
                            response = crate::browser::agent::wire::execute(Arc::clone(&host), auth.as_ref(), request) => response,
                            () = peer_gone(&mut reader) => {
                                crate::browser::agent::runtime::withdraw_approval(host.as_ref(), &approval_id);
                                return Ok(());
                            }
                        }
                    }
                    other => {
                        crate::browser::agent::wire::execute(
                            Arc::clone(&host),
                            auth.as_ref(),
                            other,
                        )
                        .await
                    }
                };
                let mut text = serde_json::to_string(&response)
                    .map_err(|error| BrowserError::Internal(error.to_string()))?;
                text.push('\n');
                writer
                    .write_all(text.as_bytes())
                    .await
                    .map_err(|error| BrowserError::Internal(error.to_string()))?;
                writer
                    .flush()
                    .await
                    .map_err(|error| BrowserError::Internal(error.to_string()))?;
                return Ok(());
            }
            match serde_json::from_str::<BrowserCliEnvelope>(line.trim()) {
                Ok(envelope) if tokens_match(expected_token.as_str(), &envelope.token) => {
                    let auth = extras.and_then(|extras| extras.controller_auth);
                    // Every request goes through admission, including the daemon-internal broker
                    // fill. `classify_cli` refuses `VaultBrokerFill`/`VaultTabOrigin` for every
                    // caller, so they pass only when this connection is the kernel-attested
                    // daemon (`daemon_peer`) talking to the desktop host, never on the daemon
                    // endpoint and never because a token holder asked for one.
                    let admission = if daemon_peer
                        && !host.is_headless()
                        && is_daemon_internal(&envelope.request)
                    {
                        crate::browser::agent::runtime::Admission::Allowed(Default::default())
                    } else {
                        crate::browser::agent::runtime::admit_cli(
                            host.as_ref(),
                            auth.as_ref(),
                            &envelope.request,
                        )
                        .await
                    };
                    match admission {
                        crate::browser::agent::runtime::Admission::Refused(error) => {
                            error_response(error)
                        }
                        crate::browser::agent::runtime::Admission::Allowed(admitted) => {
                            use crate::browser::agent::runtime as agent;
                            if matches!(envelope.request, BrowserCliRequest::RemoteAttach { .. }) {
                                is_remote_attach = true;
                            }
                            let request =
                                agent::with_resolved_tab(envelope.request, admitted.resolved_tab);
                            // Admission takes or renews the controller's tab lease and a release
                            // ends one: the app chrome shows which tabs are being acted on.
                            let acting = admitted.controller.is_some();
                            if acting {
                                agent::announce_lease_changes(Arc::clone(&host));
                            }
                            let spent = admitted.spent;
                            let execute = async {
                                match admitted.fence {
                                    Some(fence) => {
                                        agent::ACT_FENCE.scope(fence, host.run_tool(request)).await
                                    }
                                    None => host.run_tool(request).await,
                                }
                            };
                            // A request that reaches into an embedded frame checks that frame's
                            // own origin grant for this controller.
                            let response = match admitted.controller {
                                Some(controller) => {
                                    agent::ADMITTED_CONTROLLER.scope(controller, execute).await
                                }
                                None => execute.await,
                            };
                            agent::settle_spent_capability(spent, &response);
                            if acting {
                                agent::announce_lease_changes(Arc::clone(&host));
                            }
                            agent::filter_response(admitted.listing, host.as_ref(), response)
                        }
                    }
                }
                Ok(_) => unauthorized(),
                Err(error) => {
                    // Only a caller holding the token learns why its request is malformed.
                    let authorized = serde_json::from_str::<serde_json::Value>(line.trim())
                        .ok()
                        .and_then(|value| {
                            value
                                .get("token")
                                .and_then(|token| token.as_str())
                                .map(|token| tokens_match(expected_token.as_str(), token))
                        })
                        .unwrap_or(false);
                    if !authorized {
                        unauthorized()
                    } else {
                        BrowserCliResponse::Error {
                            code: "BROWSER_CLI_REQUEST_INVALID".into(),
                            details: None,
                            message: error.to_string(),
                        }
                    }
                }
            }
        }
        Err(error) => return Err(BrowserError::Internal(error.to_string())),
    };
    let mut response_str = serde_json::to_string(&response)
        .map_err(|error| BrowserError::Internal(error.to_string()))?;
    response_str.push('\n');
    writer
        .write_all(response_str.as_bytes())
        .await
        .map_err(|error| BrowserError::Internal(error.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|error| BrowserError::Internal(error.to_string()))?;

    if is_remote_attach && matches!(response, BrowserCliResponse::RemoteAttached { .. }) {
        return host.run_framed_ipc(&mut reader, &mut writer).await;
    }

    Ok(())
}

/// Lock file guarding one browser CLI endpoint (`browser.sock.lock` / `browser.port.lock`).
pub fn endpoint_lock_path(endpoint_path: &Path) -> PathBuf {
    endpoint_path.with_file_name(match endpoint_path.file_name().and_then(|n| n.to_str()) {
        Some(name) => format!("{name}.lock"),
        None => "browser.lock".to_string(),
    })
}

pub fn write_port_file(path: &Path, port: u16) -> Result<(), BrowserError> {
    if let Some(parent) = path.parent() {
        let file_stem = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("browser_port");
        let temp_path = parent.join(format!(".{file_stem}.tmp.{}", std::process::id()));
        fs::write(&temp_path, port.to_string()).map_err(|error| {
            BrowserError::Internal(format!("Failed to write port file: {error}"))
        })?;

        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || meta.is_dir() {
                    let _ = fs::remove_file(&temp_path);
                    return Err(BrowserError::Internal(format!(
                        "Path {} is a directory or symlink, refusing to overwrite",
                        path.display()
                    )));
                }
                if let Err(error) = fs::remove_file(path) {
                    let _ = fs::remove_file(&temp_path);
                    return Err(BrowserError::Internal(format!(
                        "Failed to replace existing port file {}: {error}",
                        path.display()
                    )));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                let _ = fs::remove_file(&temp_path);
                return Err(BrowserError::Internal(format!(
                    "Failed to inspect existing port file {}: {error}",
                    path.display()
                )));
            }
        }

        if let Err(error) = fs::rename(&temp_path, path) {
            let _ = fs::remove_file(&temp_path);
            fs::write(path, port.to_string()).map_err(|write_err| {
                BrowserError::Internal(format!(
                    "Failed to persist port file: {write_err} (rename error: {error})"
                ))
            })?;
        }
    } else {
        fs::write(path, port.to_string()).map_err(|error| {
            BrowserError::Internal(format!("Failed to write port file: {error}"))
        })?;
    }
    Ok(())
}

pub fn read_port_from_file(path: &Path) -> Result<u16, BrowserError> {
    let content = fs::read_to_string(path).map_err(|error| {
        BrowserError::CliUnavailable(format!("Ferryx desktop app is not running: {error}"))
    })?;
    let port: u16 = content.trim().parse().map_err(|error| {
        BrowserError::CliUnavailable(format!(
            "Invalid browser CLI port in {}: {error}",
            path.display()
        ))
    })?;
    if port == 0 {
        return Err(BrowserError::CliUnavailable(format!(
            "Invalid browser CLI port in {}: port cannot be 0",
            path.display()
        )));
    }
    Ok(port)
}

/// Upper bound for a single CLI request line (1 MiB). A connection whose line
/// exceeds this is rejected with `BROWSER_CLI_REQUEST_TOO_LARGE` instead of
/// being buffered without bound.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Upper bound for one CLI response line read by the client.
pub const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// How long the client waits for the response. It exceeds the longest bounded server-side
/// command (a wait, capped at 120s).
pub const RESPONSE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);

pub enum RequestLine {
    Eof,
    Line(String),
    TooLarge,
}

pub async fn read_limited_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<RequestLine, std::io::Error> {
    use tokio::io::AsyncBufReadExt;

    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if line.is_empty() {
                RequestLine::Eof
            } else {
                RequestLine::Line(String::from_utf8_lossy(&line).into_owned())
            });
        }
        match available.iter().position(|&byte| byte == b'\n') {
            Some(newline_index) => {
                if line.len() + newline_index + 1 > max_bytes {
                    return Ok(RequestLine::TooLarge);
                }
                line.extend_from_slice(&available[..=newline_index]);
                reader.consume(newline_index + 1);
                return Ok(RequestLine::Line(
                    String::from_utf8_lossy(&line).into_owned(),
                ));
            }
            None => {
                if line.len() + available.len() > max_bytes {
                    return Ok(RequestLine::TooLarge);
                }
                let chunk_len = available.len();
                line.extend_from_slice(available);
                reader.consume(chunk_len);
            }
        }
    }
}

/// Maps a typed remote browser executor error onto the public IPC error.
///
/// Classification is by variant only: message text can carry page-controlled
/// strings and must never choose the IPC code.
pub fn remote_browser_error_to_ipc(
    e: super::remote::browser_backend::RemoteBrowserError,
) -> IpcError {
    use super::remote::browser_backend::RemoteBrowserError;
    match e {
        RemoteBrowserError::TargetNotFound(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_TARGET_NOT_FOUND".into()), msg)
        }
        RemoteBrowserError::StaleFrame(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_STALE_FRAME".into()), msg)
        }
        RemoteBrowserError::StaleIdentity(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_STALE_IDENTITY".into()), msg)
        }
        RemoteBrowserError::StaleGeneration(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_STALE_GENERATION".into()), msg)
        }
        // The same typed codes the local CLI answers with for a stale ref and a denied scheme.
        RemoteBrowserError::StaleRef(msg) => IpcError::new(IpcErrorCode::BrowserStaleRef, msg),
        RemoteBrowserError::SchemeDenied(msg) => {
            IpcError::new(IpcErrorCode::BrowserUrlSchemeDenied, msg)
        }
        RemoteBrowserError::Forbidden(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_FORBIDDEN".into()), msg)
        }
        RemoteBrowserError::NotFound(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_NOT_FOUND".into()), msg)
        }
        RemoteBrowserError::InvalidRequest(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_INVALID_REQUEST".into()), msg)
        }
        RemoteBrowserError::WaitTimeout => {
            IpcError::new(IpcErrorCode::BrowserWaitTimeout, "wait timeout expired")
        }
        RemoteBrowserError::Unavailable(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_UNAVAILABLE".into()), msg)
        }
        RemoteBrowserError::ExecutionFailed(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_EXECUTION_FAILED".into()), msg)
        }
        RemoteBrowserError::InputRefused(explanation) => {
            IpcError::new(IpcErrorCode::Unsupported, explanation.to_string())
                .with_details(explanation.to_details())
        }
        RemoteBrowserError::DriverBusy(msg) => {
            IpcError::new(IpcErrorCode::Custom("BROWSER_DRIVER_BUSY".into()), msg)
        }
        RemoteBrowserError::RateLimited(msg) => IpcError::new(IpcErrorCode::RateLimited, msg),
        RemoteBrowserError::DialogBlocking { kind, message } => IpcError::new(
            IpcErrorCode::BrowserDialogBlocking,
            format!("A JavaScript {kind} dialog is blocking the page: {message}"),
        )
        .with_details(serde_json::json!({ "type": kind, "message": message })),
        error @ (RemoteBrowserError::EngineNotInstalled { .. }
        | RemoteBrowserError::EngineOffscreenUnsupported { .. }
        | RemoteBrowserError::ProfileInUse { .. }) => {
            let (code, _, _) = super::remote::browser_ws::map_remote_browser_error(&error);
            let details = super::remote::browser_ws::remote_browser_error_details(&error);
            let ipc = IpcError::new(IpcErrorCode::Custom(code.into()), error.to_string());
            match details {
                Some(details) => ipc.with_details(details),
                None => ipc,
            }
        }
    }
}

pub fn ipc_error_code_string(code: IpcErrorCode) -> String {
    serde_json::to_value(&code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{code:?}"))
}

/// Resolves once the peer has closed its side of the connection (or it failed). Bytes it sends
/// meanwhile are discarded: a held connection carries nothing after its request line.
pub async fn peer_gone<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) {
    use tokio::io::AsyncBufReadExt;
    loop {
        match reader.fill_buf().await {
            Ok([]) | Err(_) => return,
            Ok(bytes) => {
                let read = bytes.len();
                reader.consume(read);
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub async fn send_over_stream<S>(
    stream: S,
    request: BrowserCliRequest,
    token: String,
) -> Result<BrowserCliResponse, BrowserError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    send_over_stream_as(stream, request, token, None).await
}

/// Sends a request with the paired controller credential beside the token (never in the
/// request itself).
pub async fn send_over_stream_as<S>(
    stream: S,
    request: BrowserCliRequest,
    token: String,
    auth: Option<ControllerAuth>,
) -> Result<BrowserCliResponse, BrowserError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut envelope = serde_json::to_value(&BrowserCliEnvelope { token, request })
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    if let Some(auth) = auth {
        envelope["controllerAuth"] = serde_json::to_value(auth)
            .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    }
    let response = send_envelope_over_stream(stream, envelope).await?;
    serde_json::from_str(response.trim())
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))
}

/// The controller the CLI acts as: `--controller`/`FERRYX_BROWSER_CONTROLLER`, else the
/// default selection; none until the user pairs one.
async fn cli_controller_auth() -> Result<Option<ControllerAuth>, BrowserError> {
    let explicit = CLI_CONTROLLER.lock().clone();
    ferryx_foundation::blocking::run_blocking(move || {
        let Some(dir) = crate::browser::agent::client::store_dir() else {
            return Ok(Ok(None));
        };
        Ok(crate::browser::agent::client::load_auth(
            &dir,
            explicit.as_deref(),
        ))
    })
    .await
    .map_err(|error| BrowserError::Internal(error.to_string()))?
    .map_err(BrowserError::CliUnavailable)
}

/// `--controller <uuid>` of the running CLI invocation.
pub static CLI_CONTROLLER: std::sync::LazyLock<parking_lot::Mutex<Option<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Writes one JSON envelope line and reads one response line.
pub async fn send_envelope_over_stream<S>(
    stream: S,
    envelope: serde_json::Value,
) -> Result<String, BrowserError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;

    let (reader, mut writer) = tokio::io::split(stream);
    let mut request_json = serde_json::to_string(&envelope)
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    request_json.push('\n');
    writer
        .write_all(request_json.as_bytes())
        .await
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    let mut reader = BufReader::new(reader);
    let response = match tokio::time::timeout(
        RESPONSE_READ_TIMEOUT,
        read_limited_line(&mut reader, MAX_RESPONSE_BYTES),
    )
    .await
    {
        Err(_) => {
            return Err(BrowserError::AutomationFailed(
                "timed out waiting for the Ferryx desktop app to respond".into(),
            ))
        }
        Ok(Err(error)) => return Err(BrowserError::AutomationFailed(error.to_string())),
        Ok(Ok(RequestLine::TooLarge)) => {
            return Err(BrowserError::AutomationFailed(format!(
                "browser CLI response exceeds {MAX_RESPONSE_BYTES} bytes"
            )))
        }
        Ok(Ok(RequestLine::Eof)) => String::new(),
        Ok(Ok(RequestLine::Line(line))) => line,
    };
    Ok(response)
}

/// Sends one controller management request (`browser controllers ...`) to the running app.
pub async fn send_agent_request(
    auth: Option<ControllerAuth>,
    request: crate::browser::agent::wire::AgentRequest,
) -> Result<crate::browser::agent::wire::AgentResponse, String> {
    let (stream, token) = connect_browser_endpoint()
        .await
        .map_err(|error| error.to_string())?;
    let mut envelope = serde_json::json!({ "token": token, "agent": request });
    if let Some(auth) = auth {
        envelope["controllerAuth"] =
            serde_json::to_value(auth).map_err(|error| error.to_string())?;
    }
    let response = send_envelope_over_stream(stream, envelope)
        .await
        .map_err(|error| error.to_string())?;
    serde_json::from_str(response.trim()).map_err(|error| error.to_string())
}

/// The two halves of a registered presence connection; dropping them is the adapter leaving.
pub type AgentPresence<S> = (BufReader<tokio::io::ReadHalf<S>>, tokio::io::WriteHalf<S>);

/// Registers `auth`'s process with the app over `stream` ([`AgentRequest::Presence`]) and hands
/// back the open connection once the app answered `present`.
///
/// [`AgentRequest::Presence`]: crate::browser::agent::wire::AgentRequest::Presence
pub async fn open_agent_presence<S>(
    stream: S,
    token: &str,
    auth: ControllerAuth,
) -> Result<AgentPresence<S>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use crate::browser::agent::wire::{AgentRequest, AgentResponse};
    use tokio::io::AsyncWriteExt;

    let envelope = serde_json::json!({
        "token": token,
        "agent": AgentRequest::Presence,
        "controllerAuth": auth,
    });
    let mut line = envelope.to_string();
    line.push('\n');
    let (reader, mut writer) = tokio::io::split(stream);
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    writer.flush().await.map_err(|error| error.to_string())?;
    let mut reader = BufReader::new(reader);
    let answer = match read_limited_line(&mut reader, MAX_RESPONSE_BYTES)
        .await
        .map_err(|error| error.to_string())?
    {
        RequestLine::Line(answer) => answer,
        RequestLine::Eof | RequestLine::TooLarge => {
            return Err("the app closed the presence connection".into())
        }
    };
    match serde_json::from_str::<AgentResponse>(answer.trim()) {
        Ok(AgentResponse::Present) => Ok((reader, writer)),
        Ok(other) => Err(format!("presence was not registered: {other:?}")),
        Err(error) => Err(error.to_string()),
    }
}

/// After a failed presence registration or a dropped held connection, the next registration
/// attempt waits out the [`PresenceRetry`] backoff (its current `delay`). The adapter's own
/// requests re-arm sooner (see `browser::agent::pipe::SocketTransport`); this bounds how long
/// a connection dropped with no traffic leaves the app thinking the controller is gone.
#[derive(Debug)]
struct PresenceRetry {
    delay: std::time::Duration,
}

impl PresenceRetry {
    /// The test seam can pin the pause; production waits a beat between attempts.
    fn new() -> Self {
        Self {
            delay: presence_retry_pause(),
        }
    }

    /// Waits out the current pause, then grows it towards the ceiling so an app that is down
    /// for a while is retried at a steady, idle rate instead of in a hot loop.
    async fn wait(&mut self) {
        let pause = self.delay;
        tokio::time::sleep(pause).await;
        self.delay = (self.delay * 2).min(std::time::Duration::from_secs(30));
    }
}

#[cfg(not(any(test, feature = "test-support")))]
fn presence_retry_pause() -> std::time::Duration {
    std::time::Duration::from_secs(5)
}

/// Tests pin the retry pause per case, so "the adapter registers again" is observed as an
/// event, not after a fixed production-length sleep.
#[cfg(any(test, feature = "test-support"))]
pub static PRESENCE_RETRY_TEST_PAUSE: std::sync::Mutex<std::time::Duration> =
    std::sync::Mutex::new(std::time::Duration::from_millis(50));

#[cfg(any(test, feature = "test-support"))]
fn presence_retry_pause() -> std::time::Duration {
    *PRESENCE_RETRY_TEST_PAUSE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Holds this adapter process's presence with the running app until the process ends, so the
/// app closes the controller's approval requests and frees its tabs when the process ends.
/// Registration is retried for as long as the adapter lives: a one-shot failure (the app
/// mid-restart, the endpoint replacing, the listener accepting and dropping) or a held
/// connection that drops while the adapter keeps running would otherwise depart a controller
/// that is still here, and the app would clear the leases its requests keep renewing (F3 r3b,
/// todo 76). An app that does not know presence (older build) or is not running is retried the
/// same way; the delay keeps that idle.
pub async fn hold_agent_presence(auth: ControllerAuth) {
    // The path travels by value so the hold can outlive the frame that spawned it.
    let socket_path = browser_cli_socket_path();
    hold_agent_presence_with(
        move || {
            let socket_path = socket_path.clone();
            async move {
                connect_browser_endpoint_at(&socket_path)
                    .await
                    .map_err(|error| error.to_string())
            }
        },
        auth,
    )
    .await
}

/// [`hold_agent_presence`] over the connections `connect` opens to the app's endpoint (one per
/// registration attempt, with the endpoint's transport token).
pub async fn hold_agent_presence_with<C, F, S>(mut connect: C, auth: ControllerAuth)
where
    C: FnMut() -> F,
    F: std::future::Future<Output = Result<(S, String), String>>,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut retry = PresenceRetry::new();
    loop {
        let held = match connect().await {
            Ok((stream, token)) => open_agent_presence(stream, &token, auth.clone()).await,
            Err(error) => Err(error),
        };
        match held {
            Ok((mut reader, _writer)) => peer_gone(&mut reader).await,
            Err(error) => tracing::debug!(%error, "no presence held with the Ferryx app"),
        }
        retry.wait().await;
    }
}

async fn connect_browser_endpoint() -> Result<(BrowserEndpointStream, String), BrowserError> {
    let (stream, token, _) = connect_browser_endpoint_with_fallback(
        &browser_cli_socket_path(),
        &daemon_browser_cli_socket_path(),
    )
    .await?;
    Ok((stream, token))
}

/// Resolves the local browser agent endpoint: tries `desktop_path` first and falls back to
/// `daemon_path` when the desktop app is not running.
pub async fn connect_browser_endpoint_with_fallback(
    desktop_path: &Path,
    daemon_path: &Path,
) -> Result<(BrowserEndpointStream, String, ResolvedBrowserEndpoint), BrowserError> {
    match connect_browser_endpoint_at(desktop_path).await {
        Ok((stream, token)) => Ok((stream, token, ResolvedBrowserEndpoint::Desktop)),
        Err(desktop_error) => match connect_browser_endpoint_at(daemon_path).await {
            Ok((stream, token)) => Ok((stream, token, ResolvedBrowserEndpoint::Daemon)),
            Err(daemon_error) => Err(BrowserError::CliUnavailable(format!(
                "neither the Ferryx desktop app nor the Ferryx daemon browser endpoint is reachable (desktop: {desktop_error}; daemon: {daemon_error})"
            ))),
        },
    }
}

#[cfg(unix)]
pub type BrowserEndpointStream = tokio::net::UnixStream;
#[cfg(not(unix))]
pub type BrowserEndpointStream = tokio::net::TcpStream;

/// Connects to the endpoint served at `socket_path` (a socket on Unix, a port file elsewhere)
/// and reads its transport token.
#[cfg(unix)]
pub async fn connect_browser_endpoint_at(
    socket_path: &Path,
) -> Result<(tokio::net::UnixStream, String), BrowserError> {
    let token_path = token_path_for(socket_path);
    let token = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, IpcError>(read_token_file(&token_path))
    })
    .await
    .map_err(|e| BrowserError::Internal(e.to_string()))??;
    let stream = tokio::net::UnixStream::connect(&socket_path)
        .await
        .map_err(|error| {
            BrowserError::CliUnavailable(format!("Ferryx desktop app is not running: {error}"))
        })?;
    Ok((stream, token))
}

#[cfg(not(unix))]
pub async fn connect_browser_endpoint_at(
    port_path: &Path,
) -> Result<(tokio::net::TcpStream, String), BrowserError> {
    let port_path = port_path.to_path_buf();
    let token_path = token_path_for(&port_path);
    let port = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, IpcError>(read_port_from_file(&port_path))
    })
    .await
    .map_err(|e| BrowserError::Internal(e.to_string()))??;
    let token = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, IpcError>(read_token_file(&token_path))
    })
    .await
    .map_err(|e| BrowserError::Internal(e.to_string()))??;
    let stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .map_err(|error| {
            BrowserError::CliUnavailable(format!("Ferryx desktop app is not running: {error}"))
        })?;
    Ok((stream, token))
}

/// Sends one browser CLI request resolving desktop endpoint first, daemon endpoint second.
pub async fn send_browser_cli_request(
    request: BrowserCliRequest,
) -> Result<BrowserCliResponse, BrowserError> {
    let auth = cli_controller_auth().await?;
    send_browser_cli_request_as(request, auth).await
}

/// Sends one browser CLI request directly to the daemon's local browser agent endpoint
/// (`browser.sock.daemon`), preserving `controllerAuth` and full verb support.
pub async fn send_daemon_browser_cli_request(
    request: BrowserCliRequest,
) -> Result<BrowserCliResponse, BrowserError> {
    let auth = cli_controller_auth().await?;
    send_browser_cli_request_at_path_as(request, &daemon_browser_cli_socket_path(), auth).await
}

/// Sends one request as the given controller (the pipe and MCP adapters pick their
/// credential once per request), resolving desktop endpoint first and daemon endpoint second.
pub async fn send_browser_cli_request_as(
    request: BrowserCliRequest,
    auth: Option<ControllerAuth>,
) -> Result<BrowserCliResponse, BrowserError> {
    let (response, _) = send_browser_cli_request_with_fallback(
        request,
        &browser_cli_socket_path(),
        &daemon_browser_cli_socket_path(),
        auth,
    )
    .await?;
    Ok(response)
}

/// Sends one request resolving `desktop_path` first and falling back to `daemon_path`.
pub async fn send_browser_cli_request_with_fallback(
    request: BrowserCliRequest,
    desktop_path: &Path,
    daemon_path: &Path,
    auth: Option<ControllerAuth>,
) -> Result<(BrowserCliResponse, ResolvedBrowserEndpoint), BrowserError> {
    let (stream, token, resolved) =
        connect_browser_endpoint_with_fallback(desktop_path, daemon_path).await?;
    let response = send_over_stream_as(stream, request, token, auth).await?;
    Ok((response, resolved))
}

/// Test seam: sends one request as `auth` to the endpoint at `path`.

/// Test seam: sends one request as `auth` to the endpoint at `path`.
#[cfg(any(test, feature = "test-support"))]
pub async fn send_browser_cli_request_for_test(
    request: BrowserCliRequest,
    path: &Path,
    auth: Option<ControllerAuth>,
) -> Result<BrowserCliResponse, BrowserError> {
    send_browser_cli_request_at_path_as(request, path, auth).await
}

#[cfg(any(test, feature = "test-support"))]
#[cfg(unix)]
pub async fn send_browser_cli_request_at_path(
    request: BrowserCliRequest,
    socket_path: &Path,
) -> Result<BrowserCliResponse, BrowserError> {
    send_browser_cli_request_at_path_as(request, socket_path, None).await
}

#[cfg(unix)]
pub async fn send_browser_cli_request_at_path_as(
    request: BrowserCliRequest,
    socket_path: &Path,
    auth: Option<ControllerAuth>,
) -> Result<BrowserCliResponse, BrowserError> {
    use tokio::net::UnixStream;

    let path_buf = token_path_for(socket_path);
    let token = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, IpcError>(read_token_file(&path_buf))
    })
    .await
    .map_err(|e| BrowserError::Internal(e.to_string()))??;
    let stream = UnixStream::connect(socket_path).await.map_err(|error| {
        BrowserError::CliUnavailable(format!("Ferryx desktop app is not running: {error}"))
    })?;
    send_over_stream_as(stream, request, token, auth).await
}

#[cfg(any(test, feature = "test-support"))]
#[cfg(not(unix))]
pub async fn send_browser_cli_request_at_path(
    request: BrowserCliRequest,
    port_path: &Path,
) -> Result<BrowserCliResponse, BrowserError> {
    send_browser_cli_request_at_path_as(request, port_path, None).await
}

#[cfg(not(unix))]
pub async fn send_browser_cli_request_at_path_as(
    request: BrowserCliRequest,
    port_path: &Path,
    auth: Option<ControllerAuth>,
) -> Result<BrowserCliResponse, BrowserError> {
    use tokio::net::TcpStream;

    let port_path_buf = port_path.to_path_buf();
    let port = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, IpcError>(read_port_from_file(&port_path_buf))
    })
    .await
    .map_err(|e| BrowserError::Internal(e.to_string()))??;
    let token_path_buf = token_path_for(port_path);
    let token = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, IpcError>(read_token_file(&token_path_buf))
    })
    .await
    .map_err(|e| BrowserError::Internal(e.to_string()))??;
    let stream = TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .map_err(|error| {
            BrowserError::CliUnavailable(format!("Ferryx desktop app is not running: {error}"))
        })?;
    send_over_stream_as(stream, request, token, auth).await
}

/// Daemon → GUI transport for broker fills. The peer is verified as the GUI *before* the request
/// line is written, so a listener that is not the GUI gets nothing at all.
///
/// Unix: [`daemon_side_verified_peer`] reads the kernel's peer credentials for the accepted
/// connection and resolves that live pid's executable image. Windows attributes the established
/// loopback connection through the TCP owner table and checks the process token's user SID.
#[cfg(unix)]
pub async fn send_verified_browser_cli_request_at_path(
    request: BrowserCliRequest,
    socket_path: &Path,
) -> Result<BrowserCliResponse, BrowserError> {
    use tokio::net::UnixStream;

    let path_buf = token_path_for(socket_path);
    let token = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, IpcError>(read_token_file(&path_buf))
    })
    .await
    .map_err(|e| BrowserError::Internal(e.to_string()))??;
    let stream = UnixStream::connect(socket_path).await.map_err(|error| {
        BrowserError::CliUnavailable(format!("Ferryx desktop app is not running: {error}"))
    })?;
    if !daemon_side_verified_peer(&stream, socket_path).await {
        return Err(BrowserError::CliUnavailable(
            ferryx_vault::browser_fill_proxy::peer::UNVERIFIED.to_owned(),
        ));
    }
    send_over_stream_as(stream, request, token, None).await
}

#[cfg(windows)]
pub async fn send_verified_browser_cli_request_at_path(
    request: BrowserCliRequest,
    port_path: &Path,
) -> Result<BrowserCliResponse, BrowserError> {
    use ferryx_vault::browser_fill_proxy::peer::{self, Expectation, Identity};

    let path = port_path.to_path_buf();
    let (port, token) =
        ferryx_foundation::blocking::run_blocking(move || {
            Ok::<_, IpcError>(read_port_from_file(&path).and_then(|port| {
                read_token_file(&token_path_for(&path)).map(|token| (port, token))
            }))
        })
        .await
        .map_err(|error| BrowserError::Internal(error.to_string()))??;
    let stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|error| {
            BrowserError::CliUnavailable(format!("Ferryx desktop app is not running: {error}"))
        })?;
    let local_port = stream
        .local_addr()
        .map_err(|error| BrowserError::CliUnavailable(error.to_string()))?
        .port();
    let path = port_path.to_path_buf();
    let verified = ferryx_foundation::blocking::run_blocking(move || {
        let verified = (|| {
            let pid = peer::tcp_peer_pid(port, local_port)?;
            // Require a readable live start time even when the same-image expectation wins.
            peer::process_start(pid)?;
            let identity = Identity {
                same_user: peer::same_user(pid),
                pid: Some(pid),
                exe: peer::process_image(pid),
            };
            let mut expectations = vec![Expectation::Image(peer::own_image())];
            if let Some(record) = peer::read_endpoint_record(&path) {
                expectations.push(Expectation::Published {
                    pid: record.pid,
                    start: record.start,
                    exe: PathBuf::from(record.exe),
                });
            }
            Some(peer::judge(&identity, &expectations).is_ok())
        })()
        .unwrap_or(false);
        Ok::<_, IpcError>(verified)
    })
    .await
    .unwrap_or(false);
    if !verified {
        return Err(BrowserError::CliUnavailable(peer::UNVERIFIED.to_owned()));
    }
    send_over_stream_as(stream, request, token, None).await
}

#[cfg(not(any(unix, windows)))]
pub async fn send_verified_browser_cli_request_at_path(
    _request: BrowserCliRequest,
    _port_path: &Path,
) -> Result<BrowserCliResponse, BrowserError> {
    // No kernel endpoint attribution is implemented on this platform.
    Err(BrowserError::CliUnavailable(
        ferryx_vault::browser_fill_proxy::peer::UNVERIFIED.to_owned(),
    ))
}

/// Whether the process on the other end of `stream` is the GUI that bound this endpoint.
///
/// The kernel supplies the peer uid and pid (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS);
/// the pid's live image is then compared with this process's image and with the identity the GUI
/// published beside its endpoint. Anything unreadable refuses.
#[cfg(unix)]
async fn daemon_side_verified_peer(stream: &tokio::net::UnixStream, socket_path: &Path) -> bool {
    use ferryx_vault::browser_fill_proxy::peer::{self, Expectation, Identity};

    let Ok(cred) = stream.peer_cred() else {
        return false;
    };
    let uid = cred.uid();
    let Some(raw_pid) = cred.pid() else {
        return false;
    };
    let Ok(pid) = u32::try_from(raw_pid) else {
        return false;
    };
    // SAFETY: `getuid` takes no arguments, dereferences no pointers, and has no side effects.
    let own_uid = unsafe { libc::getuid() };
    // The image lookup and the endpoint record are filesystem work: decide off this thread.
    let socket_path = socket_path.to_path_buf();
    ferryx_foundation::blocking::run_blocking(move || {
        let identity = Identity {
            uid: Some(uid),
            pid: Some(pid),
            exe: peer::process_image(pid),
        };
        let published =
            peer::read_endpoint_record(&socket_path).map(|record| Expectation::Published {
                pid: record.pid,
                start: record.start,
                exe: std::path::PathBuf::from(record.exe),
            });
        let mut expectations = vec![Expectation::Image(peer::own_image())];
        if let Some(published) = published {
            expectations.push(published);
        }
        Ok::<_, IpcError>(peer::judge(&identity, own_uid, &expectations).is_ok())
    })
    .await
    .unwrap_or(false)
}

#[derive(Clone, Debug)]
struct BrowserCliFillTransport {
    socket_path: PathBuf,
}

impl BrowserCliFillTransport {
    async fn send(
        &self,
        request: BrowserCliRequest,
    ) -> Result<BrowserCliResponse, ferryx_vault::browser_fill_proxy::BrowserFillBridgeError> {
        match send_verified_browser_cli_request_at_path(request, &self.socket_path).await {
            Ok(response) => Ok(response),
            // GUI missing/unreachable/unauthorized: fail closed, no panic, no secret leak.
            Err(_) => Err(ferryx_vault::browser_fill_proxy::BrowserFillBridgeError::Denied),
        }
    }
}

#[async_trait::async_trait]
impl ferryx_vault::browser_fill_proxy::BrowserFillTransport for BrowserCliFillTransport {
    async fn resolve_tab_origin(
        &self,
        browser_id: String,
    ) -> Result<String, ferryx_vault::browser_fill_proxy::BrowserFillBridgeError> {
        let response = self
            .send(BrowserCliRequest::VaultTabOrigin { browser_id })
            .await?;
        match response {
            BrowserCliResponse::TabOrigin { origin } => Ok(origin),
            BrowserCliResponse::Error { .. } => {
                Err(ferryx_vault::browser_fill_proxy::BrowserFillBridgeError::Denied)
            }
            _ => Err(
                ferryx_vault::browser_fill_proxy::BrowserFillBridgeError::Transport(
                    "unexpected browser fill bridge reply".to_owned(),
                ),
            ),
        }
    }

    async fn execute_fill(
        &self,
        request: ferryx_vault::browser_fill_proxy::BrowserFillBridgeRequest,
    ) -> Result<bool, ferryx_vault::browser_fill_proxy::BrowserFillBridgeError> {
        let response = self
            .send(BrowserCliRequest::VaultBrokerFill {
                browser_id: request.browser_id,
                origin: request.origin,
                item_id: request.item_id,
                username: request.username,
                lease_id: request.lease_id,
            })
            .await?;
        match response {
            BrowserCliResponse::VaultBrokerFilled { filled } => Ok(filled),
            BrowserCliResponse::Error { .. } => {
                Err(ferryx_vault::browser_fill_proxy::BrowserFillBridgeError::Denied)
            }
            _ => Err(
                ferryx_vault::browser_fill_proxy::BrowserFillBridgeError::Transport(
                    "unexpected browser fill bridge reply".to_owned(),
                ),
            ),
        }
    }
}

/// Forwards `browser_fill` to the desktop GUI process over the authenticated browser CLI socket.
#[derive(Clone, Debug)]
pub struct GuiBrowserFillProxy {
    inner: ferryx_vault::browser_fill_proxy::BrowserFillProxy<BrowserCliFillTransport>,
}

impl GuiBrowserFillProxy {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            inner: ferryx_vault::browser_fill_proxy::BrowserFillProxy::new(
                BrowserCliFillTransport { socket_path },
            ),
        }
    }

    /// Default proxy targeting the daemon runtime's browser CLI endpoint.
    #[must_use]
    pub fn for_runtime() -> Self {
        Self::new(browser_cli_socket_path())
    }
}

impl keyferryx_core::service::broker::BrowserFillHandler for GuiBrowserFillProxy {
    fn redeems_browser_fill_lease(&self) -> bool {
        self.inner.redeems_browser_fill_lease()
    }

    fn resolve_tab_origin<'a>(
        &'a self,
        tab: &'a str,
    ) -> keyferryx_core::service::broker::BrowserFillFuture<'a, String> {
        self.inner.resolve_tab_origin(tab)
    }

    fn execute_fill<'a>(
        &'a self,
        request: keyferryx_core::service::broker::BrowserFillRequest,
    ) -> keyferryx_core::service::broker::BrowserFillFuture<
        'a,
        keyferryx_core::service::broker::BrowserFillOutcome,
    > {
        self.inner.execute_fill(request)
    }
}

/// Builds the script for a remote-operation keypress with the remote executor's builder.
pub fn keypress_operation_script(key: &str) -> Result<String, IpcError> {
    let params = serde_json::json!({ "key": key });
    crate::browser::remote_input::build_input_script("keypress", &params)
        .map_err(|e| IpcError::new(IpcErrorCode::InvalidArgument, e.to_string()))
}

/// Upper bound on one browser wait requested over the CLI or a framed remote operation.
pub const MAX_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

pub fn clamp_wait_timeout_ms(timeout_ms: u64) -> u64 {
    timeout_ms.min(MAX_WAIT_TIMEOUT.as_millis() as u64)
}

pub fn clamp_cli_wait_condition(condition: BrowserWaitCondition) -> BrowserWaitCondition {
    match condition {
        BrowserWaitCondition::WithTimeout { inner, timeout_ms } => {
            BrowserWaitCondition::WithTimeout {
                inner,
                timeout_ms: clamp_wait_timeout_ms(timeout_ms),
            }
        }
        other => other,
    }
}

pub fn browser_unavailable(message: &str) -> IpcError {
    IpcError::new(IpcErrorCode::Custom("BROWSER_UNAVAILABLE".into()), message)
}

/// Builds the error response for an IPC failure, keeping its code, message and details.
pub fn error_response(error: IpcError) -> BrowserCliResponse {
    BrowserCliResponse::Error {
        code: ipc_error_code_string(error.code),
        message: error.message,
        details: error.details,
    }
}

/// Error response for a framed remote operation. A bad argument is reported as an invalid
/// request; the details (for example a typed input refusal) always travel with it.
pub fn framed_error_response(error: IpcError) -> BrowserCliResponse {
    let code = match error.code {
        IpcErrorCode::InvalidArgument => "BROWSER_CLI_REQUEST_INVALID".to_string(),
        other => ipc_error_code_string(other),
    };
    BrowserCliResponse::Error {
        code,
        message: error.message,
        details: error.details,
    }
}

/// Maps a decoded click failure onto the IPC surface by variant only.
pub fn point_click_decode_error_to_ipc(
    err: crate::browser::remote_input::ActionDecodeError,
) -> IpcError {
    use crate::browser::remote_input::ActionDecodeError;
    match err {
        ActionDecodeError::Refused(input_err) => {
            IpcError::new(input_err.ipc_error_code(), input_err.to_string())
                .with_details(input_err.explanation().to_details())
        }
        ActionDecodeError::NotFound(message) => IpcError::new(
            IpcErrorCode::Custom("BROWSER_TARGET_NOT_FOUND".into()),
            message,
        ),
        ActionDecodeError::Failed(message) | ActionDecodeError::Malformed(message) => {
            IpcError::new(IpcErrorCode::BrowserAutomationFailed, message)
        }
    }
}

/// Pause after a failed `accept` before retrying. Errors such as EMFILE or ECONNABORTED are
/// transient, so the listener keeps serving instead of ending for good.
pub const ACCEPT_ERROR_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// Accepts connections until the task is dropped. A failed accept is logged and retried
/// after a short pause, never ending the listener.
pub async fn serve_accept_loop<S, F, Fut>(mut accept: F, mut on_connection: impl FnMut(S))
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<S>>,
{
    loop {
        match accept().await {
            Ok(stream) => on_connection(stream),
            Err(error) => accept_error_backoff(&error).await,
        }
    }
}

/// How long the server waits for a connection's request line before closing it, so idle
/// peers cannot pin connection tasks and buffers.
pub const REQUEST_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Publishes this process's identity beside the browser CLI endpoint it just bound so the daemon
/// can verify the GUI peer before sending a broker-authorized vault fill.
pub fn publish_endpoint_record(endpoint: &Path) -> Result<(), String> {
    ferryx_vault::browser_fill_proxy::peer::publish_endpoint_record(endpoint)
}

/// Test-only helper: leaves a Unix socket node at `path` that nobody listens on, as an exited
/// server leaves behind.
#[cfg(all(unix, any(test, feature = "test-support")))]
pub fn stale_unix_socket_for_test(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: `sockaddr_un` is plain old data; all-zero bytes are a valid (empty) address.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    assert!(
        bytes.len() < address.sun_path.len(),
        "socket path too long: {}",
        path.display()
    );
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: a plain syscall with constant arguments; the result is checked before use.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
    // SAFETY: `address` is a valid, NUL-terminated `sockaddr_un` that outlives the call, and the
    // length passed is its size.
    let bound = unsafe {
        libc::bind(
            fd,
            std::ptr::addr_of!(address).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    let error = std::io::Error::last_os_error();
    // SAFETY: `fd` is the descriptor `socket` returned above and nothing else owns it.
    unsafe { libc::close(fd) };
    assert_eq!(bound, 0, "bind {}: {error}", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::{BrowserProfileId, BrowserSessionSummary};
    use std::sync::Arc;

    #[test]
    fn remote_operation_keypress_dispatches_the_validated_trimmed_key() {
        let script = keypress_operation_script(" a ").expect("padded single char is allowed");
        assert!(
            script.contains(r#"const name = "a";"#),
            "must dispatch the trimmed key that was validated, got {script}"
        );
        assert!(
            !script.contains(r#"" a ""#),
            "raw padded key must not be dispatched"
        );
        assert!(keypress_operation_script("\u{1b}").is_err());
    }

    #[test]
    fn selector_click_missing_target_maps_to_browser_target_not_found() {
        use crate::browser::remote_input::{
            build_selector_click_script, decode_point_click_result,
        };
        let script = build_selector_click_script(r##""#btn""##);
        assert!(
            script.contains(r#"ok: false, code: "not_found""#),
            "selector-click script must tag a missing target with code not_found: {script}"
        );
        let missing = decode_point_click_result(
            r#"{"ok":false,"code":"not_found","error":"element not found"}"#,
        )
        .unwrap_err();
        assert_eq!(
            ipc_error_code_string(point_click_decode_error_to_ipc(missing).code),
            "BROWSER_TARGET_NOT_FOUND"
        );
        let untagged =
            decode_point_click_result(r#"{"ok":false,"error":"element not found"}"#).unwrap_err();
        assert_eq!(
            ipc_error_code_string(point_click_decode_error_to_ipc(untagged).code),
            ipc_error_code_string(IpcErrorCode::BrowserAutomationFailed)
        );
    }

    #[test]
    fn remote_execution_failed_page_text_is_not_reclassified() {
        use crate::remote::browser_backend::RemoteBrowserError;
        for text in [
            "element not found",
            "no element at coordinates",
            "no active element",
            "BROWSER_TARGET_NOT_FOUND: spoofed by page",
            "BROWSER_STALE_FRAME: viewport revision changed",
        ] {
            let err = remote_browser_error_to_ipc(RemoteBrowserError::ExecutionFailed(text.into()));
            assert_eq!(
                ipc_error_code_string(err.code),
                "BROWSER_EXECUTION_FAILED",
                "page-controlled text {text:?} must not choose the IPC code"
            );
        }
    }

    #[test]
    fn test_browser_cli_open_file_request_serialization() {
        let json = r#"{"command":"openFile","path":"/x","line":3}"#;
        let parsed: BrowserCliRequest = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed,
            BrowserCliRequest::OpenFile {
                path: "/x".into(),
                line: Some(3),
                col: None,
            }
        );
        let serialized = serde_json::to_string(&parsed).unwrap();
        let roundtrip: BrowserCliRequest = serde_json::from_str(&serialized).unwrap();
        assert_eq!(roundtrip, parsed);

        let response = BrowserCliResponse::FileOpened { path: "/x".into() };
        let resp_json = serde_json::to_string(&response).unwrap();
        assert_eq!(resp_json, r#"{"type":"fileOpened","path":"/x"}"#);
        assert_eq!(
            serde_json::from_str::<BrowserCliResponse>(&resp_json).unwrap(),
            response
        );
    }

    #[test]
    fn open_remote_desktop_share_keeps_its_wire_form() {
        let json = r#"{"command":"openRemoteDesktopShare","hostId":"h","label":"Studio","grantId":"ab12"}"#;
        let parsed: BrowserCliRequest = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed,
            BrowserCliRequest::OpenRemoteDesktopShare {
                host_id: "h".into(),
                label: "Studio".into(),
                grant_id: "ab12".into(),
            }
        );
        assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        assert_eq!(
            serde_json::to_string(&BrowserCliResponse::RemoteDesktopShareOpening).unwrap(),
            r#"{"type":"remoteDesktopShareOpening"}"#
        );
    }

    #[test]
    fn test_browser_cli_list_request_serialization() {
        let req = BrowserCliRequest::List;
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(json, r#"{"command":"list"}"#);
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, BrowserCliRequest::List);
    }

    #[test]
    fn test_browser_cli_tab_and_state_requests_serialization() {
        let tab_list = BrowserCliRequest::TabList;
        let json = serde_json::to_string(&tab_list).unwrap();
        assert_eq!(json, r#"{"command":"tabList"}"#);
        assert_eq!(
            serde_json::from_str::<BrowserCliRequest>(&json).unwrap(),
            tab_list
        );

        let tab_new = BrowserCliRequest::TabNew {
            url: Some("https://example.com/app".into()),
            workspace_id: Some("ws-main".into()),
            worktree_path: None,
            profile: None,
            incognito: false,
        };
        let new_json = serde_json::to_string(&tab_new).unwrap();
        assert!(new_json.contains(r#""command":"tabNew""#));
        assert_eq!(
            serde_json::from_str::<BrowserCliRequest>(&new_json).unwrap(),
            tab_new
        );

        let tab_switch = BrowserCliRequest::TabSwitch {
            browser_id: None,
            index: Some(2),
        };
        let switch_json = serde_json::to_string(&tab_switch).unwrap();
        assert_eq!(
            serde_json::from_str::<BrowserCliRequest>(&switch_json).unwrap(),
            tab_switch
        );

        let state_save = BrowserCliRequest::StateSave {
            browser_id: "b-1".into(),
            out_path: "/tmp/state.json".into(),
        };
        let save_json = serde_json::to_string(&state_save).unwrap();
        assert_eq!(
            serde_json::from_str::<BrowserCliRequest>(&save_json).unwrap(),
            state_save
        );

        let state_load = BrowserCliRequest::StateLoad {
            browser_id: "b-1".into(),
            in_path: "/tmp/state.json".into(),
        };
        let load_json = serde_json::to_string(&state_load).unwrap();
        assert_eq!(
            serde_json::from_str::<BrowserCliRequest>(&load_json).unwrap(),
            state_load
        );
    }

    #[test]
    fn test_browser_cli_list_response_serialization() {
        let resp = BrowserCliResponse::List {
            sessions: vec![BrowserSessionSummary {
                browser_id: "test-id".to_string(),
                webview_label: "test-label".to_string(),
                workspace_id: Some("ws-1".to_string()),
                profile_id: BrowserProfileId::Default,
                url: "https://example.com/".to_string(),
                title: Some("Example".to_string()),
                visible: true,
                engine: crate::browser::BrowserEngine::Chromium,
                zoom_factor: 1.0,
                suspended: false,
            }],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""engine":"chromium""#), "{json}");
        let parsed: BrowserCliResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, resp);
    }

    #[test]
    fn browser_cli_tokens_match_only_on_exact_equality() {
        let token = generate_browser_cli_token();
        assert_eq!(token.len(), BROWSER_CLI_TOKEN_BYTES * 2);
        assert!(tokens_match(&token, &token.clone()));
        assert!(!tokens_match(&token, &token[..token.len() - 1]));
        assert!(!tokens_match(&token, ""));
        // Two separately minted tokens must not collide.
        assert_ne!(token, generate_browser_cli_token());
    }

    #[test]
    fn test_write_port_file_replaces_existing_file() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let port_path = temp_dir.path().join("browser.port");
        write_port_file(&port_path, 11111).expect("write initial port file");
        assert_eq!(read_port_from_file(&port_path).expect("read port"), 11111);

        write_port_file(&port_path, 22222).expect("overwrite port file");
        assert_eq!(
            read_port_from_file(&port_path).expect("read updated port"),
            22222
        );
    }

    #[test]
    fn test_read_port_from_file_missing_returns_unavailable() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let port_path = temp_dir.path().join("nonexistent.port");
        let result = read_port_from_file(&port_path);
        assert!(matches!(result, Err(BrowserError::CliUnavailable(_))));
    }

    #[test]
    fn test_read_port_from_file_malformed_returns_unavailable() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let port_path = temp_dir.path().join("invalid.port");

        fs::write(&port_path, "not-a-port\n").expect("write malformed");
        assert!(matches!(
            read_port_from_file(&port_path),
            Err(BrowserError::CliUnavailable(_))
        ));

        fs::write(&port_path, "0\n").expect("write port 0");
        assert!(matches!(
            read_port_from_file(&port_path),
            Err(BrowserError::CliUnavailable(_))
        ));

        fs::write(&port_path, "70000\n").expect("write out-of-range port");
        assert!(matches!(
            read_port_from_file(&port_path),
            Err(BrowserError::CliUnavailable(_))
        ));

        fs::write(&port_path, "   \n").expect("write empty/whitespace");
        assert!(matches!(
            read_port_from_file(&port_path),
            Err(BrowserError::CliUnavailable(_))
        ));
    }

    #[tokio::test]
    async fn test_read_limited_line_rejects_oversized_request_line() {
        let mut oversized = vec![b'a'; MAX_REQUEST_BYTES];
        oversized.push(b'!');
        oversized.push(b'\n');
        let mut reader = BufReader::new(&oversized[..]);
        let result = read_limited_line(&mut reader, MAX_REQUEST_BYTES).await;
        assert!(matches!(result, Ok(RequestLine::TooLarge)));

        // A line exactly at the cap is still accepted.
        let mut exact = vec![b'a'; MAX_REQUEST_BYTES - 1];
        exact.push(b'\n');
        let mut reader = BufReader::new(&exact[..]);
        let result = read_limited_line(&mut reader, MAX_REQUEST_BYTES).await;
        assert!(matches!(result, Ok(RequestLine::Line(_))));
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn test_browser_cli_send_request_stale_port_fails() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let port_path = temp_dir.path().join("stale.port");

        // Bind to get an unused port and immediately close it
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let closed_port = listener.local_addr().expect("local addr").port();
        drop(listener);

        write_port_file(&port_path, closed_port).expect("write stale port file");

        let result = send_browser_cli_request_at_path(BrowserCliRequest::List, &port_path).await;
        assert!(matches!(result, Err(BrowserError::CliUnavailable(_))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_browser_cli_send_request_missing_token_file_fails() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let socket_path = temp_dir.path().join("stale.sock");
        std::fs::write(&socket_path, b"").expect("write socket placeholder");

        let result = send_browser_cli_request_at_path(BrowserCliRequest::List, &socket_path).await;
        // The token read must fail first (ENOENT, os error 2). A connect failure against the
        // placeholder file would instead report ECONNREFUSED, so this pins the token path.
        match result {
            Err(BrowserError::CliUnavailable(message)) => assert!(
                message.contains("os error 2"),
                "expected the missing-token read error, got: {message}"
            ),
            other => panic!("expected CliUnavailable from the token read, got {other:?}"),
        }
    }

    #[test]
    fn test_browser_cli_phase3_wire_serialization() {
        use crate::browser::model::{
            BrowserConsoleEntry, BrowserCookieEntry, BrowserWaitCondition,
        };

        // Eval
        let req = BrowserCliRequest::Eval {
            browser_id: "b1".into(),
            script: "1 + 1".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""command":"eval""#));
        assert!(json.contains(r#""browserId":"b1""#));
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        // DropFiles
        let req = BrowserCliRequest::DropFiles {
            browser_id: "b1".into(),
            path: "/tmp/a.txt".into(),
            x: serde_json::Number::from_f64(10.5).unwrap(),
            y: serde_json::Number::from_f64(20.0).unwrap(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""command":"dropFiles""#));
        assert!(json.contains(r#""browserId":"b1""#));
        assert!(json.contains(r#""x":10.5"#));
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        // Wait
        let req = BrowserCliRequest::Wait {
            browser_id: "b1".into(),
            condition: BrowserWaitCondition::Selector {
                selector: "#main".into(),
            },
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""command":"wait""#));
        assert!(json.contains(r##""selector":"#main""##));
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        // Console
        let req = BrowserCliRequest::Console {
            browser_id: "b1".into(),
            errors_only: Some(true),
            clear: Some(false),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""command":"console""#));
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        // Focus
        let req = BrowserCliRequest::Focus {
            browser_id: "b1".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""command":"focus""#));
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        // Screenshot
        let req = BrowserCliRequest::Screenshot {
            browser_id: "b1".into(),
            out_path: "/tmp/shot.png".into(),
            full_page: false,
            reference: None,
            annotated: false,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""command":"screenshot""#));
        assert!(json.contains(r#""outPath":"/tmp/shot.png""#));
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        // Cookies
        let req = BrowserCliRequest::Cookies {
            browser_id: "b1".into(),
            action: "get".into(),
            name: Some("foo".into()),
            value: None,
            domain: None,
            path: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""command":"cookies""#));
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        // Storage
        let req = BrowserCliRequest::Storage {
            browser_id: "b1".into(),
            kind: "local".into(),
            action: "get".into(),
            key: Some("theme".into()),
            value: None,
            clear_all: None,
            url: None,
            domain: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""command":"storage""#));
        let parsed: BrowserCliRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        // Responses
        let resp = BrowserCliResponse::Evaluated {
            result: Some("hello".into()),
            truncated: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"evaluated""#));

        let resp = BrowserCliResponse::Waited;
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"waited""#));

        let resp = BrowserCliResponse::Focused;
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"focused""#));

        let resp = BrowserCliResponse::ScreenshotSaved {
            path: "/tmp/shot.png".into(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"screenshotSaved""#));

        let resp = BrowserCliResponse::ConsoleEntries {
            entries: vec![BrowserConsoleEntry {
                level: "warn".into(),
                text: "careful".into(),
                at_ms: 1234,
            }],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"consoleEntries""#));

        let resp = BrowserCliResponse::CookieEntries {
            cookies: vec![BrowserCookieEntry {
                name: "c1".into(),
                value: "v1".into(),
            }],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"cookieEntries""#));

        let resp = BrowserCliResponse::StorageValue {
            value: Some("dark".into()),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"storageValue""#));
    }

    #[test]
    fn test_phase4_owner_reclaim_invalidates_remote_driver() {
        let broker = crate::browser::remote_driver::RemoteDriverBroker::new();

        // 1. Remote viewer claims driver lease
        let lease = broker
            .claim("dev1", "conn1", "sub1", "b1", true)
            .expect("claim driver");
        assert_eq!(lease.device_id, "dev1");

        // Validate active lease succeeds
        assert!(broker
            .validate_lease("b1", lease.lease_epoch, "dev1", "conn1")
            .is_ok());

        // 2. Desktop owner revokes / reclaims control
        let new_epoch = broker.desktop_reclaim("b1");
        assert_ne!(new_epoch, lease.lease_epoch);

        // 3. Prior remote lease is now rejected with DesktopReclaimed
        let err = broker
            .validate_lease("b1", lease.lease_epoch, "dev1", "conn1")
            .unwrap_err();
        assert_eq!(
            err,
            crate::browser::remote_driver::RemoteDriverError::DesktopReclaimed
        );
    }

    #[test]
    fn test_secondary_wait_function_condition_consent_and_size_limit() {
        use crate::browser::model::BrowserWaitCondition;

        // 1. Function condition without approval must be rejected
        let wait_no_approval = RemoteBrowserOperation::Wait {
            browser_id: "b1".into(),
            condition: BrowserWaitCondition::Function {
                script: "() => true".into(),
            },
            timeout_ms: None,
            has_approval: false,
        };
        let err_no_appr = wait_no_approval.validate().unwrap_err();
        assert!(
            err_no_appr.message.contains("approval")
                || format!("{:?}", err_no_appr).contains("approval")
        );

        // 2. Function condition with script > 32 KiB must be rejected
        let huge_script = "x".repeat(32 * 1024 + 1);
        let wait_too_large = RemoteBrowserOperation::Wait {
            browser_id: "b1".into(),
            condition: BrowserWaitCondition::Function {
                script: huge_script,
            },
            timeout_ms: None,
            has_approval: true,
        };
        let err_too_large = wait_too_large.validate().unwrap_err();
        assert!(
            err_too_large.message.contains("large")
                || format!("{:?}", err_too_large).contains("large")
        );

        // 3. Function condition with approval and script <= 32 KiB must succeed
        let wait_valid = RemoteBrowserOperation::Wait {
            browser_id: "b1".into(),
            condition: BrowserWaitCondition::Function {
                script: "document.title === 'Done'".into(),
            },
            timeout_ms: None,
            has_approval: true,
        };
        assert!(wait_valid.validate().is_ok());

        // 4. Non-function condition succeeds even with has_approval: false
        let wait_selector = RemoteBrowserOperation::Wait {
            browser_id: "b1".into(),
            condition: BrowserWaitCondition::Selector {
                selector: "#ready-btn".into(),
            },
            timeout_ms: None,
            has_approval: false,
        };
        assert!(wait_selector.validate().is_ok());

        let wait_text = RemoteBrowserOperation::Wait {
            browser_id: "b1".into(),
            condition: BrowserWaitCondition::Text {
                text: "Success".into(),
            },
            timeout_ms: None,
            has_approval: false,
        };
        assert!(wait_text.validate().is_ok());
    }

    #[test]
    fn test_r4_click_consumes_authoritative_geometry_and_snapshot_returns_catalogue() {
        // 1. Click consumes WS-provided authoritative geometry (captureRect, geometrySource, x, y)
        let click_json = serde_json::json!({
            "operation": "click",
            "browserId": "b1",
            "u": 0.5,
            "v": 0.5,
            "streamId": 1,
            "sequenceNumber": 4,
            "documentGeneration": "1",
            "viewportRevision": "1",
            "captureRect": { "x": 10.0, "y": 20.0, "width": 640.0, "height": 480.0 },
            "geometrySource": "wkSnapshot",
            "x": 330.0,
            "y": 260.0,
        });
        let click_op: RemoteBrowserOperation = serde_json::from_value(click_json).unwrap();
        match &click_op {
            RemoteBrowserOperation::Click {
                capture_rect,
                geometry_source,
                x,
                y,
                ..
            } => {
                assert_eq!(
                    capture_rect.as_ref().map(|r| (r.x, r.y, r.width, r.height)),
                    Some((10.0, 20.0, 640.0, 480.0))
                );
                assert_eq!(geometry_source.as_deref(), Some("wkSnapshot"));
                assert_eq!(*x, Some(330.0));
                assert_eq!(*y, Some(260.0));
            }
            _ => panic!("Expected Click operation"),
        }

        // 2. Snapshot catalogue extraction requires elements array, not just elementsCount
        let legacy_snap = serde_json::json!({
            "snapshotId": "s1",
            "mapRevision": "1",
            "documentGeneration": "1",
            "elementsCount": 5,
        });
        let legacy_res = crate::remote::browser_ws::snapshot_catalogue_from_backend(&legacy_snap);
        assert!(
            legacy_res.is_err(),
            "Legacy count-only snapshot payload must be rejected by catalogue parser"
        );

        let full_snap = serde_json::json!({
            "snapshotId": "s1",
            "mapRevision": "1",
            "documentGeneration": "1",
            "elementsCount": 1,
            "elements": [
                {
                    "ref": "btn-1",
                    "role": "button",
                    "name": "Submit",
                    "tagName": "button",
                }
            ]
        });
        let res = crate::remote::browser_ws::snapshot_catalogue_from_backend(&full_snap);
        assert!(
            res.is_ok(),
            "Snapshot backend payload with elements catalogue must succeed"
        );
        let (snap_id, map_rev, _, elements) = res.unwrap();
        assert_eq!(snap_id, "s1");
        assert_eq!(map_rev, "1");
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["ref"], "btn-1");
    }

    #[test]
    fn test_r5_15_eval_wait_lease_approval_and_normalization() {
        use crate::browser::model::BrowserWaitCondition;

        // 1. Client sending hasApproval: true in JSON is NOT trusted (must be rejected)
        let eval_json_untrusted = serde_json::json!({
            "operation": "eval",
            "browserId": "b1",
            "script": "2 + 2",
            "hasApproval": true
        });
        let eval_op: RemoteBrowserOperation = serde_json::from_value(eval_json_untrusted).unwrap();
        assert!(
            eval_op.validate().is_err(),
            "Client-supplied hasApproval boolean must not grant approval"
        );

        // 2. Direct Rust construction with has_approval: true succeeds
        let eval_trusted = RemoteBrowserOperation::Eval {
            browser_id: "b1".into(),
            script: "2 + 2".into(),
            has_approval: true,
        };
        assert!(eval_trusted.validate().is_ok());

        // 3. String wait condition with timeoutMs is accepted and preserved
        let wait_json = serde_json::json!({
            "operation": "wait",
            "browserId": "b1",
            "condition": "document.title !== ''",
            "timeoutMs": 3500
        });
        let wait_op: RemoteBrowserOperation = serde_json::from_value(wait_json).unwrap();
        match wait_op {
            RemoteBrowserOperation::Wait {
                condition,
                timeout_ms,
                ..
            } => {
                assert_eq!(
                    condition,
                    BrowserWaitCondition::Function {
                        script: "document.title !== ''".into()
                    }
                );
                assert_eq!(timeout_ms, Some(3500));
            }
            _ => panic!("Expected Wait operation"),
        }
    }

    #[test]
    fn f1_cli_and_remote_wait_timeouts_are_clamped() {
        // Given an absurd timeout, when it is clamped, then it is bounded by MAX_WAIT_TIMEOUT
        // (u64::MAX ms would overflow the deadline arithmetic downstream).
        let max_ms = MAX_WAIT_TIMEOUT.as_millis() as u64;
        assert_eq!(max_ms, 120_000);
        assert_eq!(clamp_wait_timeout_ms(u64::MAX), max_ms);
        assert_eq!(clamp_wait_timeout_ms(3_500), 3_500);
        let clamped = clamp_cli_wait_condition(BrowserWaitCondition::WithTimeout {
            inner: Box::new(BrowserWaitCondition::Selector {
                selector: "#ready".into(),
            }),
            timeout_ms: u64::MAX,
        });
        assert_eq!(
            clamped,
            BrowserWaitCondition::WithTimeout {
                inner: Box::new(BrowserWaitCondition::Selector {
                    selector: "#ready".into(),
                }),
                timeout_ms: max_ms,
            }
        );
    }

    #[tokio::test]
    async fn f5_accept_loop_survives_an_accept_error() {
        // Given an accept that fails once, when the loop runs, then it keeps accepting.
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
        let counter = Arc::clone(&attempts);
        let accept = move || {
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                match n {
                    0 => Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted)),
                    1 => Ok(7u32),
                    _ => std::future::pending().await,
                }
            }
        };
        let task = tokio::spawn(serve_accept_loop(accept, move |stream| {
            let _ = tx.send(stream);
        }));
        let accepted = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("a connection after the failed accept");
        assert_eq!(accepted, Some(7));
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn f7_client_gives_up_on_a_server_that_never_answers() {
        let (client, _server) = tokio::io::duplex(64 * 1024);
        let result = tokio::time::timeout(
            RESPONSE_READ_TIMEOUT * 2,
            send_over_stream(client, BrowserCliRequest::List, "t".into()),
        )
        .await
        .expect("the client must stop waiting for the response");
        assert!(
            matches!(result, Err(BrowserError::AutomationFailed(_))),
            "{result:?}"
        );
    }

    #[test]
    fn b9_framed_errors_carry_details_and_typed_driver_codes() {
        use crate::remote::browser_backend::RemoteBrowserError;
        let explanation = crate::browser::remote_input::RefusedInputExplanation {
            code: "ime_composition".into(),
            reason: "input refused".into(),
            input_class: "text".into(),
            remediation: "retry".into(),
        };
        let expected_details = explanation.to_details();
        let ipc = remote_browser_error_to_ipc(RemoteBrowserError::InputRefused(explanation));
        let wire = serde_json::to_value(framed_error_response(ipc)).expect("serialize");
        assert_eq!(wire["type"], "error");
        assert_eq!(wire["code"], "UNSUPPORTED");
        assert_eq!(wire["details"], expected_details);

        // An error without details omits the field entirely.
        let plain = serde_json::to_value(framed_error_response(IpcError::new(
            IpcErrorCode::BrowserNotFound,
            "gone",
        )))
        .expect("serialize");
        assert!(plain.get("details").is_none(), "{plain}");

        let busy = remote_browser_error_to_ipc(RemoteBrowserError::DriverBusy("busy".into()));
        assert_eq!(ipc_error_code_string(busy.code), "BROWSER_DRIVER_BUSY");
        let limited = remote_browser_error_to_ipc(RemoteBrowserError::RateLimited("slow".into()));
        assert_eq!(ipc_error_code_string(limited.code), "RATE_LIMITED");
        let stale =
            remote_browser_error_to_ipc(RemoteBrowserError::StaleIdentity("recreated".into()));
        assert_eq!(ipc_error_code_string(stale.code), "BROWSER_STALE_IDENTITY");
        let navigated =
            remote_browser_error_to_ipc(RemoteBrowserError::StaleGeneration("navigated".into()));
        assert_eq!(
            ipc_error_code_string(navigated.code),
            "BROWSER_STALE_GENERATION"
        );
        // A stale ref and a denied scheme keep the local CLI's own codes, never BROWSER_FORBIDDEN.
        let stale_ref = remote_browser_error_to_ipc(RemoteBrowserError::StaleRef("changed".into()));
        assert_eq!(ipc_error_code_string(stale_ref.code), "BROWSER_STALE_REF");
        assert_eq!(
            ipc_error_code_string(
                IpcError::from(crate::browser::BrowserError::AutomationSnapshotStale).code
            ),
            "BROWSER_STALE_REF"
        );
        let denied = remote_browser_error_to_ipc(RemoteBrowserError::SchemeDenied("file:".into()));
        assert_eq!(
            ipc_error_code_string(denied.code),
            "BROWSER_URL_SCHEME_DENIED"
        );
        let blocked = remote_browser_error_to_ipc(RemoteBrowserError::DialogBlocking {
            kind: "alert".into(),
            message: "Saved".into(),
        });
        assert_eq!(
            blocked.details,
            Some(serde_json::json!({ "type": "alert", "message": "Saved" }))
        );
        assert_eq!(
            ipc_error_code_string(blocked.code),
            "BROWSER_DIALOG_BLOCKING"
        );
    }

    #[test]
    fn browser_cli_read_request_and_response_serialization() {
        // The pipe's `read` frame and the CLI's `browser read` command share this wire shape.
        let request = serde_json::from_value::<BrowserCliRequest>(serde_json::json!({
            "command": "read",
            "browserId": "b1",
            "format": "markdown",
            "maxChars": 4000,
        }))
        .expect("a read request parses");
        assert_eq!(
            request,
            BrowserCliRequest::Read {
                browser_id: "b1".into(),
                format: Some(BrowserReadFormat::Markdown),
                max_chars: Some(4000),
            }
        );
        // Defaults: no format means text, no bound means the observe default.
        let request = serde_json::from_value::<BrowserCliRequest>(serde_json::json!({
            "command": "read",
            "browserId": "b1",
        }))
        .expect("a bare read request parses");
        assert_eq!(
            request,
            BrowserCliRequest::Read {
                browser_id: "b1".into(),
                format: None,
                max_chars: None,
            }
        );
        // Malformed: an unknown format never reaches admission.
        assert!(
            serde_json::from_value::<BrowserCliRequest>(serde_json::json!({
                "command": "read",
                "browserId": "b1",
                "format": "pdf",
            }))
            .is_err()
        );
        let response = serde_json::to_value(BrowserCliResponse::ReadContent {
            browser_id: "b1".into(),
            url: "https://example.test/article".into(),
            title: "Example".into(),
            format: BrowserReadFormat::Markdown,
            content: "# Example".into(),
            truncated: false,
            byline: Some("By Ada".into()),
            distilled: true,
            note: None,
        })
        .expect("response serializes");
        assert_eq!(response["type"], "readContent");
        assert_eq!(response["format"], "markdown");
        assert_eq!(response["content"], "# Example");
        assert_eq!(response["byline"], "By Ada");
        assert_eq!(response["distilled"], true);
        assert!(response.get("note").is_none(), "an article carries no note");
        // A page with no article is content plus a note, never an error response.
        let best_effort = serde_json::to_value(BrowserCliResponse::ReadContent {
            browser_id: "b1".into(),
            url: "https://example.test/app".into(),
            title: "App".into(),
            format: BrowserReadFormat::Text,
            content: "Dashboard".into(),
            truncated: false,
            byline: None,
            distilled: false,
            note: Some("no main article was found".into()),
        })
        .expect("response serializes");
        assert_eq!(best_effort["type"], "readContent");
        assert_eq!(best_effort["distilled"], false);
        assert_eq!(best_effort["note"], "no main article was found");
        // An older reply without the distiller fields still parses.
        let old: BrowserCliResponse = serde_json::from_value(serde_json::json!({
            "type": "readContent", "browserId": "b1", "url": "u", "title": "t",
            "format": "dom", "content": "<html></html>", "truncated": false,
        }))
        .expect("an older read reply parses");
        assert!(matches!(
            old,
            BrowserCliResponse::ReadContent {
                distilled: false,
                note: None,
                ..
            }
        ));
    }

    #[test]
    fn phase1_wire_backwards_compatibility_and_secret_redaction() {
        // Legacy Open / TabNew / Screenshot / Snapshot / SnapshotText payloads omit new fields.
        let open: BrowserCliRequest = serde_json::from_value(serde_json::json!({
            "command": "open",
            "url": "https://example.test/"
        }))
        .expect("legacy open parses");
        assert_eq!(
            open,
            BrowserCliRequest::Open {
                url: "https://example.test/".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            }
        );
        let shot: BrowserCliRequest = serde_json::from_value(serde_json::json!({
            "command": "screenshot",
            "browserId": "b1",
            "outPath": "/tmp/a.png"
        }))
        .expect("legacy screenshot parses");
        assert_eq!(
            shot,
            BrowserCliRequest::Screenshot {
                browser_id: "b1".into(),
                out_path: "/tmp/a.png".into(),
                full_page: false,
                reference: None,
                annotated: false,
            }
        );
        let snap: BrowserCliRequest = serde_json::from_value(serde_json::json!({
            "command": "snapshot",
            "browser_id": "b1"
        }))
        .expect("legacy snapshot parses");
        assert_eq!(
            snap,
            BrowserCliRequest::Snapshot {
                browser_id: "b1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }
        );
        let pdf: BrowserCliRequest = serde_json::from_value(serde_json::json!({
            "command": "pdf",
            "browserId": "b1"
        }))
        .expect("minimal pdf parses");
        assert_eq!(
            pdf,
            BrowserCliRequest::Pdf {
                browser_id: "b1".into(),
                out_path: None,
                format: None,
                landscape: false,
                print_background: true,
            }
        );
        let secret_req = BrowserCliRequest::SecretSet {
            name: "tok".into(),
            value: RedactedSecret::new("my-super-secret-token".into()),
        };
        let dbg = format!("{secret_req:?}");
        assert!(!dbg.contains("my-super-secret-token"), "Debug leaked secret: {dbg}");
        assert!(dbg.contains("[redacted]"));
        assert_eq!(
            resolve_requested_profile(Some("work"), true).unwrap(),
            Some(BrowserProfileId::Private)
        );
        assert_eq!(
            resolve_requested_profile(Some("work"), false).unwrap(),
            Some(BrowserProfileId::Named("work".into()))
        );
        assert!(resolve_requested_profile(Some("../bad"), false).is_err());
    }
}
