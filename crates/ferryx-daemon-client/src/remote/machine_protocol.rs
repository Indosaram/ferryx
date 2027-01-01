//! Machine DTOs only. Admission and persistence are owned by later packets.
use crate::scoped_contracts::{Epoch, RunTarget};
pub use ferryx_remote_core::machine_error::{is_hyphenated_uuid, ErrorEnvelope, MachineError};
use ferryx_remote_core::machine_error::{request_id, required};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MACHINE_JSON_MAX_BYTES: usize = 64 * 1024;
pub const DIRECTORY_JSON_MAX_BYTES: usize = 256 * 1024;
/// Response cap for `GET /api/v1/resources/processes`: up to `MAX_REPORTED_PROCESSES` rows.
pub const PROCESS_LIST_JSON_MAX_BYTES: usize = 512 * 1024;
pub const CONTROL_JSON_MAX_BYTES: usize = 16 * 1024;
/// Response cap for one standby read of its holder's supervisor (`supervisor/peer/read`). The
/// panel and snapshot views list every pane of the fleet: a real holder with 74 panes answered
/// the panel read with 149,202 bytes (about 2 KB per pane), past [MACHINE_JSON_MAX_BYTES].
/// It is the bound one machine-event frame from the same holder already has
/// (`MACHINE_EVENTS_MAX_FRAME_BYTES`), which carries the same supervisor panel data.
pub const SUPERVISOR_READ_JSON_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Raw bytes one paired file-read chunk may carry.
pub const FILE_READ_CHUNK_MAX_BYTES: u32 = 256 * 1024;
/// Response cap for one file-read chunk: base64 of [FILE_READ_CHUNK_MAX_BYTES] plus envelope.
pub const FILE_READ_JSON_MAX_BYTES: usize = 512 * 1024;
/// Response cap for one host resource sample (`GET /api/v1/resources`). Each active terminal
/// session can carry up to 12 process rows alongside the host-wide top processes, so busy paired
/// hosts with dozens of sessions easily outgrow [MACHINE_JSON_MAX_BYTES].
pub const RESOURCES_JSON_MAX_BYTES: usize = 512 * 1024;
/// Raw bytes one paired file-write chunk may carry. Base64 plus the JSON envelope of a longest
/// legal path stays under the relay's 64 KiB forwarded-body cap.
pub const FILE_WRITE_CHUNK_MAX_BYTES: u32 = 32 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("PAYLOAD_TOO_LARGE")]
    PayloadTooLarge,
    #[error("INVALID_REQUEST: {0}")]
    InvalidRequest(#[from] serde_json::Error),
}

fn is_safe_model_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '.' | '_' | '/' | ':' | '@' | '+' | ',' | '=' | '[' | ']' | '-'
        )
}

/// Create-session startup objects. Unknown keys, including any client argv, are refused.
/// Provider sessions on this boundary name an id, never a transcript path or a client command.
pub fn validate_create_startup(value: &serde_json::Value) -> Result<(), &'static str> {
    let Some(obj) = value.as_object() else {
        return Err("INVALID_REQUEST");
    };
    let Some(kind) = obj.get("kind").and_then(|item| item.as_str()) else {
        return Err("INVALID_REQUEST");
    };
    let allowed: &[&str] = match kind {
        "shell" => &["kind"],
        "agentResume" => &["kind", "agentType", "providerSession"],
        "agentContinue" => &["kind", "agentType", "providerSession", "mode"],
        "agentLaunch" => &["kind", "agentType", "model", "effort", "permissionMode"],
        _ => return Err("INVALID_REQUEST"),
    };
    if obj.contains_key("profile") {
        return Err(ferryx_agent_control_proto::LAUNCH_PROFILE_REMOTE_REFUSED_CODE);
    }
    if obj.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("INVALID_REQUEST");
    }
    if matches!(kind, "agentResume" | "agentContinue") {
        let Some(provider) = obj.get("providerSession").and_then(|item| item.as_object()) else {
            return Err("INVALID_REQUEST");
        };
        if provider
            .keys()
            .any(|key| !matches!(key.as_str(), "key" | "id" | "launcher"))
        {
            return Err("INVALID_REQUEST");
        }
    }
    if kind == "agentContinue"
        && !matches!(
            obj.get("mode").and_then(|item| item.as_str()),
            Some("fork" | "resume")
        )
    {
        return Err("INVALID_REQUEST");
    }
    if kind == "agentLaunch" {
        let Some(agent_type) = obj.get("agentType").and_then(|item| item.as_str()) else {
            return Err("INVALID_REQUEST");
        };
        if agent_type.trim().is_empty()
            || agent_type.len() > MAX_SHARED_AGENT_TYPE_BYTES
            || agent_type.chars().any(char::is_control)
        {
            return Err("INVALID_REQUEST");
        }
        for field in ["model", "effort", "permissionMode"] {
            if let Some(item) = obj.get(field) {
                if item.is_null() {
                    continue;
                }
                let Some(value) = item.as_str() else {
                    return Err("INVALID_REQUEST");
                };
                let trimmed = value.trim();
                if trimmed.is_empty()
                    || value.len() > 256
                    || value.chars().any(char::is_control)
                    || trimmed.starts_with('-')
                {
                    return Err("INVALID_REQUEST");
                }
                if field == "model"
                    && (!value.chars().all(is_safe_model_char) || trimmed.contains(".."))
                {
                    return Err("INVALID_REQUEST");
                }
            }
        }
    }
    Ok(())
}

pub fn decode_json<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    limit: usize,
) -> Result<T, DecodeError> {
    if bytes.len() > limit {
        return Err(DecodeError::PayloadTooLarge);
    }
    Ok(serde_json::from_slice(bytes)?)
}

fn explicit_null<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d)
}
fn nullable_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(d)?;
    if value.as_ref().is_some_and(|s| s.trim().is_empty()) {
        return Err(serde::de::Error::custom("nonempty string or null required"));
    }
    Ok(value)
}
fn text_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let value = Vec::<String>::deserialize(d)?;
    if value.iter().any(|s| s.trim().is_empty()) {
        return Err(serde::de::Error::custom("nonempty list entries required"));
    }
    Ok(value)
}

/// Maps a caller-owned request id onto the host wire contract. Valid bare
/// UUIDs pass through unchanged so journal reconciliation keeps matching;
/// anything else (prefixed or otherwise non-conforming local ids) is replaced
/// with a fresh UUID that every downstream step — submit, journal poll, and
/// pending-create records — then shares.
pub fn host_request_id(candidate: &str) -> String {
    if is_hyphenated_uuid(candidate) {
        candidate.to_string()
    } else {
        uuid::Uuid::new_v4().to_string()
    }
}

fn optional_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    required(d).map(Some)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderWire {
    key: crate::daemon::protocol::AgentProviderSessionKey,
    #[serde(deserialize_with = "required")]
    id: String,
    #[serde(default, deserialize_with = "optional_text")]
    transcript_path: Option<String>,
    #[serde(default)]
    launcher: Option<crate::daemon::protocol::AgentLauncher>,
}
impl From<ProviderWire> for crate::daemon::protocol::AgentProviderSession {
    fn from(v: ProviderWire) -> Self {
        Self {
            key: v.key,
            id: v.id,
            transcript_path: v.transcript_path,
            launcher: v.launcher,
        }
    }
}
fn provider<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<crate::daemon::protocol::AgentProviderSession, D::Error> {
    ProviderWire::deserialize(d).map(Into::into)
}
fn nullable_provider<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<crate::daemon::protocol::AgentProviderSession>, D::Error> {
    Option::<ProviderWire>::deserialize(d).map(|v| v.map(Into::into))
}
fn version_one<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let n = u32::deserialize(d)?;
    if n != 1 {
        return Err(serde::de::Error::custom("unsupported apiVersion"));
    }
    Ok(n)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTerminalTarget {
    #[serde(deserialize_with = "required")]
    pub machine_id: String,
    pub daemon_epoch: Epoch,
    #[serde(deserialize_with = "required")]
    pub session_id: String,
}

pub fn desktop_workspace_id(
    host_key: &str,
    remote_workspace_id: &str,
) -> Result<String, serde_json::Error> {
    let bytes = serde_json::to_vec(&["pairedDaemon", host_key, remote_workspace_id])?;
    Ok(format!("daemon:{:x}", Sha256::digest(bytes)))
}

pub fn proxy_backend_id(
    host_key: &str,
    target: &RemoteTerminalTarget,
) -> Result<String, serde_json::Error> {
    let epoch = target.daemon_epoch.0.to_string();
    let bytes = serde_json::to_vec(&[host_key, &target.machine_id, &epoch, &target.session_id])?;
    Ok(format!("{PROXY_BACKEND_PREFIX}{:x}", Sha256::digest(bytes)))
}

const PROXY_BACKEND_PREFIX: &str = "daemon-session:";

/// The identity a paired proxy proves to a pane binding. The backend id hashes the exact host,
/// machine, target epoch and session, so the same remote session keeps this value across proxy
/// actors and local daemon replacements, and no other session shares it. It says nothing about
/// the local output sequence space, which belongs to the serving daemon.
pub fn proxy_incarnation(backend_id: &str) -> String {
    let digest = backend_id
        .strip_prefix(PROXY_BACKEND_PREFIX)
        .unwrap_or(backend_id);
    format!("paired:{digest}")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "PairedProjectWire")]
pub struct PairedProject {
    pub workspace_id: String,
    pub repo_root: String,
    pub target: RunTarget,
    pub remote_workspace_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairedProjectWire {
    workspace_id: String,
    repo_root: String,
    target: RunTarget,
    remote_workspace_id: String,
}
impl TryFrom<PairedProjectWire> for PairedProject {
    type Error = &'static str;
    fn try_from(v: PairedProjectWire) -> Result<Self, Self::Error> {
        if !matches!(v.target, RunTarget::PairedDaemon { .. })
            || v.remote_workspace_id.trim().is_empty()
            || v.repo_root.trim().is_empty()
            || !v.workspace_id.starts_with("daemon:")
            || v.workspace_id.len() != 71
            || !v.workspace_id[7..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid paired project");
        }
        Ok(Self {
            workspace_id: v.workspace_id,
            repo_root: v.repo_root,
            target: v.target,
            remote_workspace_id: v.remote_workspace_id,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeIdentity {
    #[serde(deserialize_with = "required")]
    pub ws_id: String,
    #[serde(deserialize_with = "required")]
    pub slug: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    #[serde(deserialize_with = "required")]
    pub workspace_id: String,
    #[serde(deserialize_with = "required")]
    pub repo_root: String,
    #[serde(deserialize_with = "nullable_text")]
    pub git_root: Option<String>,
    #[serde(deserialize_with = "nullable_text")]
    pub git_common_dir: Option<String>,
    #[serde(deserialize_with = "nullable_text")]
    pub git_remote: Option<String>,
    #[serde(deserialize_with = "nullable_text")]
    pub git_branch: Option<String>,
    #[serde(deserialize_with = "nullable_text")]
    pub git_head: Option<String>,
    pub availability: Availability,
    pub revision: Epoch,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Availability {
    Ready,
    Missing,
    PermissionDenied,
    Invalid,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Completeness {
    Complete,
    Partial,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Projects {
    pub revision: Epoch,
    pub completeness: Completeness,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub desktop_local_snapshot_exists: bool,
    pub projects: Vec<Project>,
    #[serde(deserialize_with = "text_list")]
    pub unavailable_workspace_ids: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    #[serde(deserialize_with = "required")]
    pub workspace_id: String,
    #[serde(deserialize_with = "explicit_null")]
    pub identity: Option<WorktreeIdentity>,
    #[serde(deserialize_with = "required")]
    pub path: String,
    pub head: String,
    #[serde(deserialize_with = "nullable_text")]
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    #[serde(deserialize_with = "nullable_text")]
    pub locked: Option<String>,
    #[serde(deserialize_with = "nullable_text")]
    pub prunable: Option<String>,
    pub managed: bool,
    /// The workspace's own root git checkout (the repository the project was registered from).
    /// A remote commit or push with no slug targets exactly this row; a plain folder has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub root: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktrees {
    pub revision: Epoch,
    pub worktrees: Vec<Worktree>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    pub target: RemoteTerminalTarget,
    #[serde(deserialize_with = "required")]
    pub workspace_id: String,
    #[serde(deserialize_with = "explicit_null")]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(deserialize_with = "required")]
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub running: bool,
    #[serde(deserialize_with = "nullable_provider")]
    pub provider_session: Option<crate::daemon::protocol::AgentProviderSession>,
    /// The conversation the agent was started with, when that is all the host knows: the agent
    /// may have switched since. It fills in for an absent `providerSession` and never replaces an
    /// id a client already holds. Read live when the inventory is listed and never journaled;
    /// absent from older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_provider_session: Option<crate::daemon::protocol::AgentProviderSession>,
    pub start_sequence: Epoch,
    pub end_sequence: Epoch,
    /// Host-scoped pid of the session's process on the serving machine (absent from older
    /// hosts). A remote pid: it never names a process on the reading machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<crate::ssh::bridge::RemotePid>,
    /// The agent conversation's thread title: the first prompt typed into it, one line. Read
    /// live when the inventory is listed and never journaled; absent from older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_title: Option<String>,
    /// The name a person gave the tab that shows the session. Read live when the inventory is
    /// listed and never journaled; absent where none was given and from older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_name: Option<String>,
    /// The program holding the pane's foreground when it is not an agent (absent from older
    /// hosts and for an agent pane). Read live when the inventory is listed, never journaled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<ForegroundProgram>,
    /// The host's continuity record of this pane. Never journaled; absent from older hosts.
    #[serde(
        default,
        deserialize_with = "crate::daemon::protocol::deserialize_lenient_continuity",
        skip_serializing_if = "Option::is_none"
    )]
    pub continuity: Option<crate::daemon::protocol::PaneContinuity>,
}
pub use ferryx_terminal::foreground::ForegroundProgram;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sessions {
    pub revision: Epoch,
    pub completeness: Completeness,
    pub sessions: Vec<Session>,
    #[serde(deserialize_with = "text_list")]
    pub unavailable_workspace_ids: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryEntry {
    #[serde(deserialize_with = "required")]
    pub name: String,
    #[serde(deserialize_with = "required")]
    pub path: String,
    pub hidden: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Directories {
    #[serde(deserialize_with = "required")]
    pub path: String,
    #[serde(deserialize_with = "nullable_text")]
    pub parent_path: Option<String>,
    #[serde(deserialize_with = "required")]
    pub home_path: String,
    pub entries: Vec<DirectoryEntry>,
    pub truncated: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredRepository {
    #[serde(deserialize_with = "required")]
    pub repo_root: String,
    pub is_linked_worktree: bool,
    #[serde(deserialize_with = "nullable_text")]
    pub git_common_dir: Option<String>,
    #[serde(deserialize_with = "nullable_text")]
    pub branch: Option<String>,
    /// The host's own workspace id when this root is registered in its machine catalog.
    #[serde(deserialize_with = "nullable_text")]
    pub registered_workspace_id: Option<String>,
}
/// `GET /api/v1/fs/repositories` (capability `repoDiscoveryV1`). Shares the directory
/// response bound; caps set `truncated` rather than failing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Repositories {
    #[serde(deserialize_with = "required")]
    pub path: String,
    pub repos: Vec<DiscoveredRepository>,
    pub truncated: bool,
    pub elapsed_ms: u64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccessScope {
    Mirror,
    Machine,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Permission {
    View,
    Control,
}
pub use ferryx_remote_core::machine_error::Platform;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub directory_entries: u32,
    pub terminal_sessions: u32,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    #[serde(deserialize_with = "version_one")]
    pub api_version: u32,
    #[serde(deserialize_with = "required")]
    pub machine_id: String,
    pub daemon_epoch: Epoch,
    pub platform: Platform,
    pub access_scope: AccessScope,
    pub permission: Permission,
    #[serde(deserialize_with = "text_list")]
    pub capabilities: Vec<String>,
    pub limits: Limits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_major: Option<u32>,
    /// Where this host believes it can be reached without the relay, most recently observed
    /// first. A routing hint only: the attach handshake still proves identity, and a client
    /// that cannot reach any of these falls back to the relay. Omitted by hosts that publish
    /// nothing, so an older or loopback-only host keeps the exact wire shape it had before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub published_origins: Vec<crate::paired_host::inventory::PublishedOrigin>,
    /// The host's own reference host id (`FERRYX_HOST_ID`, else `local`) as its capability
    /// document publishes it. The session refs on the host's event socket name this host or
    /// `local`. Absent from hosts that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_host_id: Option<String>,
}
impl Capabilities {
    pub fn schema_gate(&self) -> SchemaGate {
        SchemaGate {
            schema_fingerprint: self.schema_fingerprint.clone(),
            schema_major: self.schema_major,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayGap {
    pub requested_after_sequence: Epoch,
    pub available_from_sequence: Epoch,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Attached {
    Attached {
        target: RemoteTerminalTarget,
        generation: Epoch,
        cols: u16,
        rows: u16,
        start_sequence: Epoch,
        end_sequence: Epoch,
        #[serde(deserialize_with = "explicit_null")]
        replay_gap: Option<ReplayGap>,
        /// True when the PTY-owning host answers VT queries for this session (via its local
        /// native surface or daemon screen mirror), so remote viewers must not emit duplicates.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        host_answers_vt_queries: bool,
        /// True when the replay was over budget: the replay frame carries only its newest tail
        /// behind a gap, and the whole history follows as `history` frames once the client
        /// sends `historyBackfill`. A client that never asks keeps the tail.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        deferred_history: bool,
        /// True when the host reads `reattach` on `resize`: the size a reconnecting client
        /// remembered, which must not take the terminal back from the desktop. A client sends
        /// the field only to such a host, because older ones refuse unknown fields.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reattach_resize: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasteUploadChunkRequest {
    #[serde(deserialize_with = "request_id")]
    pub request_id: String,
    pub upload_id: String,
    pub file_name: String,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasteUploadChunkResult {
    pub remote_path: Option<String>,
    pub chunk_index: u32,
}

/// Reads one byte range of a regular file on the paired host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileReadRequest {
    #[serde(deserialize_with = "request_id")]
    pub request_id: String,
    /// Host-side session id whose working tree anchors a relative path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Absolute host-side directory anchoring a relative path; wins over the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub path: String,
    pub offset: u64,
    pub length: u32,
    /// Set by file copy: refuse a final symlink instead of following it, and skip the
    /// viewer's whole-file size cap (a copy streams pages to disk).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub copy: bool,
    /// Set by streaming range preview and unbounded remote readers: follows symlinks like a
    /// normal preview while skipping the legacy 8 MiB whole-file ceiling because each request
    /// reads at most [`FILE_READ_CHUNK_MAX_BYTES`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileReadResult {
    pub resolved_path: String,
    pub total_bytes: u64,
    pub offset: u64,
    /// Base64 of the bytes at `offset`.
    pub data: String,
    pub eof: bool,
    /// Host-side content version stamp (size, mtime, inode); every page of one read must
    /// carry the same value. Older hosts omit it and send an empty string.
    #[serde(default)]
    pub version: String,
}

/// Writes one byte range of a regular file on the paired host. `data` is base64 of at most
/// [`FILE_WRITE_CHUNK_MAX_BYTES`]. The chunk whose end equals `total_bytes` publishes the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileWriteRequest {
    #[serde(deserialize_with = "request_id")]
    pub request_id: String,
    pub path: String,
    pub upload_id: String,
    pub offset: u64,
    pub total_bytes: u64,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileWriteResult {
    pub path: String,
    pub offset: u64,
    pub complete: bool,
}

/// One child of a paired directory listing. A symlink is named, never followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// Lists one page of a directory. `cursor` is the last name of the previous page; names sort
/// in byte order and the page resumes after that name. Each page stays under the relay body cap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileListRequest {
    #[serde(deserialize_with = "request_id")]
    pub request_id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileListEntry {
    pub name: String,
    pub kind: FileKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileListResult {
    pub path: String,
    pub entries: Vec<FileListEntry>,
    pub truncated: bool,
}

/// Creates the named directory and no parent above it. An existing directory is success.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileMkdirRequest {
    #[serde(deserialize_with = "request_id")]
    pub request_id: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileMkdirResult {
    pub path: String,
    pub created: bool,
}

#[cfg(test)]
#[path = "machine_protocol_tests.rs"]
mod tests;

#[path = "machine_protocol_lifecycle.rs"]
mod lifecycle;
pub use lifecycle::*;

/// Capability name a host advertises once it serves the workspace layout document.
pub const LAYOUT_SYNC_CAPABILITY: &str = "layoutSyncV1";

/// Capability name a host advertises when `POST /api/v1/sessions` accepts `worktreePath`
/// for verified external/unmanaged Git worktrees of the target workspace.
pub const EXTERNAL_WORKTREE_SPAWN_CAPABILITY: &str = "externalWorktreeSpawnV1";

/// Capability name a host advertises when `POST /api/v1/sessions` accepts `shell`, the program
/// a shell pane starts instead of the host's default shell.
pub const SHELL_PREFERENCE_CAPABILITY: &str = "terminalShellPreferenceV1";

/// Capability name a host advertises when `POST /api/v1/sessions` accepts `opener`.
pub const SESSION_OPENER_CAPABILITY: &str = "sessionOpenerV1";

/// Capability name a host advertises when `POST /api/v1/sessions` accepts
/// `startup: { "kind": "agentLaunch", ... }` to launch a fresh agent pane.
pub const SESSION_AGENT_LAUNCH_CAPABILITY: &str = "sessionAgentLaunchV1";

/// Capability name a host advertises when its machine event socket (`/api/v1/events`) carries a
/// `panel.session` frame for every agent transition. A peer without it is polled instead.
pub const PANEL_SESSION_EVENTS_CAPABILITY: &str = "panelSessionEventsV1";

/// Capability name a host advertises when its machine event socket answers every
/// [`MACHINE_EVENTS_HEARTBEAT_PING`] text frame with [`MACHINE_EVENTS_HEARTBEAT_PONG`]. A relay
/// answers WebSocket pings itself, so only this reply proves the host is alive.
pub const MACHINE_EVENTS_HEARTBEAT_CAPABILITY: &str = "machineEventsHeartbeatV1";
/// The heartbeat a peer sends on the machine event socket.
pub const MACHINE_EVENTS_HEARTBEAT_PING: &str = r#"{"type":"heartbeat.ping"}"#;
/// The host's reply to [`MACHINE_EVENTS_HEARTBEAT_PING`].
pub const MACHINE_EVENTS_HEARTBEAT_PONG: &str = r#"{"type":"heartbeat.pong"}"#;

/// Longest worktree key a layout document may be bucketed under.
const MAX_SHARED_WORKTREE_KEY_BYTES: usize = 4 + 128;
/// Longest workspace-relative path a `file` leaf may carry.
const MAX_SHARED_FILE_REL_PATH_BYTES: usize = 512;
/// Leaf kinds the shared document may name.
const SHARED_PANE_KINDS: [&str; 6] = [
    "terminal",
    "browser",
    "file",
    "changes",
    "dag",
    "remoteDesktop",
];
/// The retired desktop Changes pane. An older publisher still names it as a leaf `paneKind` or a
/// tab `kind`, so it stays readable, but [`drop_retired_shared_panes`] removes it before storing.
const RETIRED_CHANGES_KIND: &str = "changes";

/// Whether `key` names a worktree bucket the shared layout may be scoped to.
///
/// Exactly three forms are accepted: the bare `main`, `wt:<slug>` with a `[A-Za-z0-9._-]{1,128}`
/// slug, and `ext:<hex>` with a `[0-9a-f]{16,64}` id. The single `:` after the prefix is the only
/// colon a key may carry, so drive letters, absolute paths, `..`, whitespace and empty suffixes
/// are all refused.
pub fn validate_shared_worktree_key(key: &str) -> bool {
    if key == "main" {
        return true;
    }
    if key.len() > MAX_SHARED_WORKTREE_KEY_BYTES {
        return false;
    }
    if let Some(slug) = key.strip_prefix("wt:") {
        return !slug.is_empty()
            && slug.len() <= 128
            && !slug.contains("..")
            && slug
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    }
    if let Some(id) = key.strip_prefix("ext:") {
        return (16..=64).contains(&id.len())
            && id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    }
    false
}

/// Whether `path` is a workspace-relative POSIX path a `file` leaf may show: non-empty, at most
/// 512 bytes, no leading `/`, no `\`, no control character, no `..` segment and no drive prefix.
pub fn validate_shared_file_rel_path(path: &str) -> bool {
    if path.is_empty()
        || path.len() > MAX_SHARED_FILE_REL_PATH_BYTES
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|segment| segment == "..")
    {
        return false;
    }
    let mut chars = path.chars();
    !matches!((chars.next(), chars.next()), (Some(letter), Some(':')) if letter.is_ascii_alphabetic())
}

/// Longest agent type a leaf may name.
const MAX_SHARED_AGENT_TYPE_BYTES: usize = 64;
/// Longest provider conversation id a leaf may carry.
const MAX_SHARED_PROVIDER_SESSION_ID_BYTES: usize = 512;

/// Whether a leaf's `agent_type` is non-empty, bounded and free of control characters.
pub fn validate_shared_agent_type(agent_type: &str) -> bool {
    !agent_type.is_empty()
        && agent_type.len() <= MAX_SHARED_AGENT_TYPE_BYTES
        && !agent_type.chars().any(char::is_control)
}

/// Whether a leaf's provider conversation id is non-empty, bounded and free of control characters.
/// The key is checked by its type: only `session_id` and `conversation_id` decode.
pub fn validate_shared_provider_session(session: &SharedProviderSession) -> bool {
    !session.id.is_empty()
        && session.id.len() <= MAX_SHARED_PROVIDER_SESSION_ID_BYTES
        && !session.id.chars().any(char::is_control)
}

/// Whether a leaf's declared `pane_kind` is one this contract knows.
pub fn validate_shared_pane_kind(kind: &str) -> bool {
    SHARED_PANE_KINDS.contains(&kind)
}

/// The tabs with every retired Changes pane removed: a Changes tab is dropped, a Changes leaf is
/// cut from its split (the sibling takes the split's place), and a tab left with no leaf is
/// dropped. Every other tab and leaf is kept as published.
pub fn drop_retired_shared_panes(tabs: Vec<SharedTab>) -> Vec<SharedTab> {
    fn without_retired(pane: SharedPane) -> Option<SharedPane> {
        match pane {
            SharedPane::Leaf {
                pane_kind: Some(kind),
                ..
            } if kind == RETIRED_CHANGES_KIND => None,
            SharedPane::Split {
                direction,
                ratio,
                first,
                second,
            } => match (without_retired(*first), without_retired(*second)) {
                (Some(first), Some(second)) => Some(SharedPane::Split {
                    direction,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            },
            leaf => Some(leaf),
        }
    }
    tabs.into_iter()
        .filter(|tab| tab.kind != RETIRED_CHANGES_KIND)
        .filter_map(|mut tab| match tab.pane_tree.take() {
            None => Some(tab),
            Some(tree) => {
                tab.pane_tree = Some(without_retired(tree)?);
                Some(tab)
            }
        })
        .collect()
}

/// One workspace's layout document: tabs and pane structure only, never view state
/// (no active tab, focus, scroll or split mode). `workspace_id` is the HOST workspace id and
/// `worktree_key` scopes the document to one worktree of that workspace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedLayout {
    pub workspace_id: String,
    /// `main`, `wt:<slug>` or `ext:<hex>`; absent is the workspace-level document legacy clients
    /// publish and read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_key: Option<String>,
    pub revision: u64,
    /// New each time the daemon starts a document it does not have, so that clients can tell one begun
    /// again from the one that was dropped or lost. Absent for one an older daemon started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_id: Option<String>,
    pub tabs: Vec<SharedTab>,
}

impl SharedLayout {
    /// The document a workspace that has never published reads as.
    pub fn empty(workspace_id: &str) -> Self {
        Self::empty_for(workspace_id, None)
    }

    /// The same empty document scoped to one worktree of the workspace.
    pub fn empty_for(workspace_id: &str, worktree_key: Option<&str>) -> Self {
        Self {
            workspace_id: workspace_id.to_owned(),
            worktree_key: worktree_key.map(str::to_owned),
            revision: 0,
            start_id: None,
            tabs: Vec::new(),
        }
    }
}

/// Longest URL a standalone tab may carry.
const MAX_SHARED_URL_BYTES: usize = 8 * 1024;
/// Longest pane kind, DAG run id or host id a standalone tab may carry.
const MAX_SHARED_CONTENT_ID_BYTES: usize = 512;

/// What a standalone (non-terminal) tab shows. It is kept out of `pane_tree`, which an older
/// client reads as a terminal tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedTabContent {
    /// A kind this build does not know is stored as published.
    pub pane_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Workspace-relative POSIX path a `file` tab shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dag_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
}

/// Whether a standalone tab's content is within bounds and names no absolute path or file data.
pub fn validate_shared_tab_content(content: &SharedTabContent) -> bool {
    let id = |value: &str| {
        !value.is_empty()
            && value.len() <= MAX_SHARED_CONTENT_ID_BYTES
            && !value.chars().any(char::is_control)
    };
    let url = |value: &str| {
        let scheme = value.split(':').next().unwrap_or_default();
        value.len() <= MAX_SHARED_URL_BYTES
            && !value.chars().any(char::is_control)
            && !scheme.eq_ignore_ascii_case("file")
            && !scheme.eq_ignore_ascii_case("data")
            && !scheme.eq_ignore_ascii_case("javascript")
    };
    id(&content.pane_kind)
        && content.url.as_deref().is_none_or(url)
        && content
            .file_rel_path
            .as_deref()
            .is_none_or(validate_shared_file_rel_path)
        && content.dag_run_id.as_deref().is_none_or(id)
        && content.host_id.as_deref().is_none_or(id)
}

/// One tab. `pane_tree` is null for tabs that own no panes (non-terminal kinds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedTab {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub pinned: bool,
    /// The name a person gave the tab, beside its automatic `label`; empty once it was taken back.
    /// Absent where none was given, and from a writer that does not know the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_label: Option<String>,
    /// A person took the pin off, which the writer knew. Absent from one that does not know the field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unpinned: bool,
    pub pane_tree: Option<SharedPane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<SharedTabContent>,
}

/// A pane tree node. Field names and the split shape mirror the desktop's `PaneNode`.
///
/// A leaf's metadata is additive and optional: a legacy `layoutSyncV1` client publishes only
/// `leafId` and `backendSessionId`, and a terminal leaf keeps publishing exactly those.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SharedPane {
    Leaf {
        leaf_id: String,
        /// Empty for a leaf that owns no backend session (browser, file, changes, DAG, remote
        /// desktop), so an older reader never sees a missing field.
        #[serde(default)]
        backend_session_id: String,
        /// `terminal`, `browser`, `file`, `changes`, `dag` or `remoteDesktop`; absent reads as a
        /// terminal, which is what a legacy client publishes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        /// Workspace-relative POSIX path a `file` leaf shows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_rel_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dag_run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        /// Agent a terminal leaf runs (e.g. `claude`), so a window that rebuilds the pane can
        /// resume its conversation even after the leaf's backend is gone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_type: Option<String>,
        /// The conversation a terminal leaf shows; never carries a launcher or transcript path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_session: Option<SharedProviderSession>,
    },
    Split {
        direction: SharedPaneDirection,
        ratio: f64,
        first: Box<SharedPane>,
        second: Box<SharedPane>,
    },
}

/// The provider conversation a terminal leaf names: the key and id only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedProviderSession {
    pub key: crate::daemon::protocol::AgentProviderSessionKey,
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SharedPaneDirection {
    Horizontal,
    Vertical,
}

impl SharedPane {
    /// A terminal leaf carrying no metadata: the shape every legacy publisher writes.
    pub fn leaf(leaf_id: impl Into<String>, backend_session_id: impl Into<String>) -> Self {
        Self::Leaf {
            leaf_id: leaf_id.into(),
            backend_session_id: backend_session_id.into(),
            pane_kind: None,
            browser_id: None,
            url: None,
            file_rel_path: None,
            dag_run_id: None,
            host_id: None,
            agent_type: None,
            provider_session: None,
        }
    }
}

/// `PUT /api/v1/workspace/layout` body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutPutRequest {
    #[serde(deserialize_with = "required")]
    pub workspace_id: String,
    /// Which worktree of the workspace the document belongs to; absent is the workspace-level
    /// document legacy clients write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_key: Option<String>,
    /// The folder below the managed directory that holds a `wt:<slug>` worktree, where it is not the
    /// one of this workspace id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_folder: Option<String>,
    pub base_revision: u64,
    /// The start of the document that revision is of (`SharedLayout::start_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_start_id: Option<String>,
    pub tabs: Vec<SharedTab>,
}

/// The document a layout write was made from. A document that was dropped and begun again can be at
/// the same revision; its start tells them apart. A client that knows no start names the revision only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutBase {
    pub revision: u64,
    pub start_id: Option<String>,
}

impl LayoutBase {
    pub fn is(&self, layout: &SharedLayout) -> bool {
        self.revision == layout.revision
            && (self.start_id.is_none() || self.start_id == layout.start_id)
    }
}

impl From<u64> for LayoutBase {
    fn from(revision: u64) -> Self {
        Self {
            revision,
            start_id: None,
        }
    }
}

impl From<&SharedLayout> for LayoutBase {
    fn from(layout: &SharedLayout) -> Self {
        Self {
            revision: layout.revision,
            start_id: layout.start_id.clone(),
        }
    }
}

/// One completed layout write: the stored document, and whether the caller's base lost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutPutOutcome {
    pub layout: SharedLayout,
    pub conflict: bool,
}

/// Most worktree keys, and most reads, one view write may carry.
pub const MAX_WORKSPACE_VIEW_ENTRIES: usize = 1024;
const MAX_PANE_MARK_ID_BYTES: usize = 512;

/// What a pane mark says about its pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneMarkState {
    Unread,
    NeedsInput,
}

/// One pane's newest unread or needs-input episode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneMark {
    pub leaf_id: String,
    pub state: PaneMarkState,
    pub episode_id: String,
    /// Epoch ms when this episode was read; absent while it is unread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<u64>,
}

/// One workspace's view document: worktree order and pane marks, never paths or titles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceView {
    pub workspace_id: String,
    pub revision: u64,
    /// Worktree keys in sidebar order; empty until a desktop stores one.
    #[serde(default)]
    pub worktree_order: Vec<String>,
    #[serde(default)]
    pub marks: Vec<PaneMark>,
}

impl WorkspaceView {
    /// The document a workspace that was never written reads as.
    pub fn empty(workspace_id: &str) -> Self {
        Self {
            workspace_id: workspace_id.to_owned(),
            revision: 0,
            worktree_order: Vec::new(),
            marks: Vec::new(),
        }
    }
}

/// A client's statement that it saw one episode of one pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneMarkRead {
    pub leaf_id: String,
    pub episode_id: String,
}

/// `PUT /api/v1/workspace/view` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceViewPutRequest {
    #[serde(deserialize_with = "required")]
    pub workspace_id: String,
    pub base_revision: u64,
    /// Absent leaves the stored order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_order: Option<Vec<String>>,
    #[serde(default)]
    pub read: Vec<PaneMarkRead>,
}

/// One completed view write: the stored document, and whether the caller's base lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceViewPutOutcome {
    pub view: WorkspaceView,
    pub conflict: bool,
}

/// Whether a view write holds only well-formed, distinct worktree keys and bounded mark ids.
pub fn validate_workspace_view_put(
    worktree_order: Option<&[String]>,
    read: &[PaneMarkRead],
) -> bool {
    let id = |value: &str| {
        !value.is_empty()
            && value.len() <= MAX_PANE_MARK_ID_BYTES
            && !value.chars().any(char::is_control)
    };
    worktree_order.is_none_or(|keys| {
        let mut seen = std::collections::HashSet::new();
        keys.len() <= MAX_WORKSPACE_VIEW_ENTRIES
            && keys
                .iter()
                .all(|key| validate_shared_worktree_key(key) && seen.insert(key))
    }) && read.len() <= MAX_WORKSPACE_VIEW_ENTRIES
        && read
            .iter()
            .all(|read| id(&read.leaf_id) && id(&read.episode_id))
}

/// Major version of the team-machine wire schema. Peers on different majors cannot talk.
pub const SCHEMA_MAJOR: u32 = 1;

/// The canonical tokens the schema fingerprint is computed from: every team-machine capability
/// and every wire field the team-machine contract added, with `?` marking an optional field.
/// Never build timestamps, paths or compiler output, so equal sources give equal fingerprints.
const WIRE_SCHEMA_FIELD_TOKENS: [&str; 24] = [
    "agentStateReport.files?",
    "agentStateReport.lastAction?",
    "agentStateReport.degradedPolicyReason?",
    "remoteWrite.clientInstanceId?",
    "remoteWrite.ptyIncarnation?",
    "remoteWrite.inputEpoch?",
    "remoteWrite.inputSeq?",
    "remoteWrite.payloadSha256?",
    "inputAck.clientInstanceId",
    "inputAck.ptyIncarnation",
    "inputAck.inputEpoch",
    "inputAck.acceptedSeq",
    "inputAck.committedSeq",
    "inputReset.ptyIncarnation",
    "inputReset.nextEpoch",
    "inputReset.reason",
    "mutationFailed.requestId",
    "mutationFailed.kind",
    "mutationFailed.code",
    "mutationFailed.message",
    "mutationFailed.rollbackRevision?",
    "canonicalDeliveryState.sent|queued|failed|unknown",
    "deepLink.panel=decision|session",
    "deepLink.session",
];

/// The sorted, de-duplicated canonical tokens of this build's wire schema.
pub fn wire_schema_tokens() -> Vec<String> {
    let mut tokens: Vec<String> = crate::daemon::protocol::TEAM_MACHINE_CAPABILITIES
        .iter()
        .map(|capability| format!("capability:{capability}"))
        .chain(
            WIRE_SCHEMA_FIELD_TOKENS
                .iter()
                .map(|field| format!("field:{field}")),
        )
        .collect();
    tokens.sort_unstable();
    tokens.dedup();
    tokens
}

/// `sha256:<hex>` over `tokens` sorted and de-duplicated, each length-prefixed so token
/// boundaries cannot collide. The order the caller lists them in does not matter.
pub fn schema_fingerprint_of<S: AsRef<str>>(tokens: &[S]) -> String {
    let mut sorted: Vec<&str> = tokens.iter().map(|token| token.as_ref()).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut hasher = Sha256::new();
    for token in sorted {
        hasher.update((token.len() as u64).to_le_bytes());
        hasher.update(token.as_bytes());
    }
    format!("sha256:{:x}", hasher.finalize())
}

/// This build's schema fingerprint.
pub fn schema_fingerprint() -> String {
    schema_fingerprint_of(&wire_schema_tokens())
}

/// The schema identity a peer advertises beside its capabilities. Both fields are optional: a
/// peer that predates the schema gate omits them and is classified, never rejected outright.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaGate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_major: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_fingerprint: Option<String>,
}

impl SchemaGate {
    /// What this build advertises.
    pub fn current() -> Self {
        Self {
            schema_major: Some(SCHEMA_MAJOR),
            schema_fingerprint: Some(schema_fingerprint()),
        }
    }
}

/// How two peers' schemas relate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SchemaCompatibility {
    /// Same major and same fingerprint.
    Exact,
    /// Same major (or a peer that does not say) with a different or missing fingerprint: the
    /// difference is additive optional fields and capabilities, which both sides negotiate.
    CompatibleSkew,
    /// Different majors.
    Incompatible,
}

/// Classifies `peer` against `local`. Only a major mismatch is incompatible; a fingerprint
/// difference alone never rejects a peer.
pub fn classify_schema_compatibility(local: &SchemaGate, peer: &SchemaGate) -> SchemaCompatibility {
    match (local.schema_major, peer.schema_major) {
        (Some(mine), Some(theirs)) if mine != theirs => SchemaCompatibility::Incompatible,
        (Some(_), Some(_))
            if local.schema_fingerprint.is_some()
                && local.schema_fingerprint == peer.schema_fingerprint =>
        {
            SchemaCompatibility::Exact
        }
        _ => SchemaCompatibility::CompatibleSkew,
    }
}

/// Machine event type of a mutation the host could not apply after acknowledging it.
pub const MUTATION_FAILED_EVENT: &str = "mutation.failed";

/// A mutation the host accepted and then failed to apply. `rollback_revision` names the
/// revision the host restored, when it restored one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MutationFailedEvent {
    #[serde(deserialize_with = "required")]
    pub request_id: String,
    #[serde(deserialize_with = "required")]
    pub kind: String,
    #[serde(deserialize_with = "required")]
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_revision: Option<u64>,
}

/// The panel a canonical deep link opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeepLinkPanel {
    /// A decision or inbox ask waiting on the person.
    Decision,
    /// A session that finished or failed.
    Session,
}

impl DeepLinkPanel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Session => "session",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "decision" => Some(Self::Decision),
            "session" => Some(Self::Session),
            _ => None,
        }
    }
}

/// Percent-encodes every byte outside RFC 3986 unreserved characters, upper-case hex.
fn encode_query_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn decode_query_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else if bytes[index].is_ascii() {
            decoded.push(bytes[index]);
            index += 1;
        } else {
            return None;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The canonical deep link of one session ref: `/?panel=<panel>&session=<encoded ref>`.
pub fn deep_link(panel: DeepLinkPanel, session_ref: &str) -> String {
    format!(
        "/?panel={}&session={}",
        panel.as_str(),
        encode_query_component(session_ref)
    )
}

/// The deep link a decision or inbox ask opens.
pub fn decision_deep_link(session_ref: &str) -> String {
    deep_link(DeepLinkPanel::Decision, session_ref)
}

/// The deep link a finished or failed session alert opens.
pub fn session_deep_link(session_ref: &str) -> String {
    deep_link(DeepLinkPanel::Session, session_ref)
}

/// Parses a canonical deep link back into its panel and session ref. Anything else is `None`.
pub fn parse_deep_link(link: &str) -> Option<(DeepLinkPanel, String)> {
    let query = link.strip_prefix("/?")?;
    let mut panel = None;
    let mut session = None;
    for pair in query.split('&') {
        match pair.split_once('=')? {
            ("panel", value) if panel.is_none() => panel = Some(DeepLinkPanel::parse(value)?),
            ("session", value) if session.is_none() => {
                session = Some(decode_query_component(value)?)
            }
            _ => return None,
        }
    }
    let session = session.filter(|session| !session.is_empty())?;
    Some((panel?, session))
}

#[cfg(test)]
mod agent_launch_tests {
    use super::*;

    #[test]
    fn capability_and_startup_serde_match_agent_launch_contract() {
        assert_eq!(SESSION_AGENT_LAUNCH_CAPABILITY, "sessionAgentLaunchV1");

        let minimal: Startup = serde_json::from_value(serde_json::json!({
            "kind": "agentLaunch",
            "agentType": "claude",
        }))
        .expect("minimal agentLaunch decodes");
        assert_eq!(
            minimal,
            Startup::AgentLaunch {
                agent_type: "claude".into(),
                model: None,
                effort: None,
                permission_mode: None,
            }
        );
        let serialized = serde_json::to_value(&minimal).expect("serialize minimal");
        assert_eq!(
            serialized,
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude",
            })
        );

        let explicit_nulls: Startup = serde_json::from_value(serde_json::json!({
            "kind": "agentLaunch",
            "agentType": "codex",
            "model": null,
            "effort": null,
            "permissionMode": null,
        }))
        .expect("explicit nulls decode");
        assert_eq!(
            explicit_nulls,
            Startup::AgentLaunch {
                agent_type: "codex".into(),
                model: None,
                effort: None,
                permission_mode: None,
            }
        );

        let full: Startup = serde_json::from_value(serde_json::json!({
            "kind": "agentLaunch",
            "agentType": "claude",
            "model": "opus",
            "effort": "high",
            "permissionMode": "auto-accept-edits",
        }))
        .expect("full agentLaunch decodes");
        assert_eq!(
            serde_json::to_value(&full).expect("serialize full"),
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude",
                "model": "opus",
                "effort": "high",
                "permissionMode": "auto-accept-edits",
            })
        );
    }

    #[test]
    fn a_remote_create_carrying_a_launch_profile_is_refused_by_name() {
        for kind in ["agentLaunch", "agentResume"] {
            assert_eq!(
                validate_create_startup(&serde_json::json!({
                    "kind": kind,
                    "agentType": "claude",
                    "profile": {"role": "worker"},
                })),
                Err("LAUNCH_PROFILE_REMOTE_REFUSED")
            );
        }
    }

    #[test]
    fn validate_create_startup_enforces_agent_launch_keys_and_value_hygiene() {
        for valid in [
            serde_json::json!({"kind": "agentLaunch", "agentType": "claude"}),
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude",
                "model": null,
                "effort": null,
                "permissionMode": null,
            }),
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "codex",
                "model": "gpt-5.4",
                "effort": "xhigh",
                "permissionMode": "full-access",
            }),
        ] {
            assert_eq!(validate_create_startup(&valid), Ok(()), "{valid}");
        }

        for extra in ["command", "args", "argv", "unknownKey"] {
            let mut bad = serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude",
            });
            bad[extra] = serde_json::json!("sh");
            assert_eq!(
                validate_create_startup(&bad),
                Err("INVALID_REQUEST"),
                "extra key {extra} must be rejected"
            );
        }

        for bad in [
            serde_json::json!({"kind": "agentLaunch"}),
            serde_json::json!({"kind": "agentLaunch", "agentType": "  "}),
            serde_json::json!({"kind": "agentLaunch", "agentType": "claude\n"}),
            serde_json::json!({"kind": "agentLaunch", "agentType": "claude", "model": ""}),
            serde_json::json!({"kind": "agentLaunch", "agentType": "claude", "model": "   "}),
            serde_json::json!({"kind": "agentLaunch", "agentType": "claude", "model": 123}),
            serde_json::json!({"kind": "agentLaunch", "agentType": "claude", "model": "--bad"}),
            serde_json::json!({"kind": "agentLaunch", "agentType": "claude", "model": "a\0b"}),
            serde_json::json!({"kind": "agentLaunch", "agentType": "claude", "effort": "-x"}),
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude",
                "permissionMode": "auto\n--bad",
            }),
        ] {
            assert_eq!(
                validate_create_startup(&bad),
                Err("INVALID_REQUEST"),
                "malformed startup {bad} must be rejected"
            );
        }
    }

    #[test]
    fn validate_create_startup_rejects_model_injection_and_allows_real_model_ids() {
        for model in [
            "anthropic/claude-opus-4-6",
            "gpt-5.4-mini",
            "claude-opus-4-8[context=1m,effort=high,fast=false]",
            "provider/model:xhigh",
            "model@2026+1_a",
        ] {
            let valid = serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude",
                "model": model,
            });
            assert_eq!(
                validate_create_startup(&valid),
                Ok(()),
                "valid model {model} must be accepted"
            );
        }

        for model in [
            "foo\"&calc.exe",
            "foo&calc.exe",
            "a b",
            " opus",
            "../evil",
            "foo/../bar",
            "foo|bar",
            "%COMSPEC%",
            "foo^bar",
            "foo<bar",
            "foo>bar",
            "foo;bar",
            "$HOME",
            "foo`id`",
            "foo(bar)",
            "foo\\bar",
        ] {
            let bad = serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude",
                "model": model,
            });
            assert_eq!(
                validate_create_startup(&bad),
                Err("INVALID_REQUEST"),
                "unsafe model {model} must be rejected"
            );
        }
    }
}
