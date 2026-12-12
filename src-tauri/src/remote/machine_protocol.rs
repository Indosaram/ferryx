//! Machine DTOs only. Admission and persistence are owned by later packets.
use crate::scoped_contracts::{Epoch, RunTarget};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MACHINE_JSON_MAX_BYTES: usize = 64 * 1024;
pub const DIRECTORY_JSON_MAX_BYTES: usize = 256 * 1024;
pub const CONTROL_JSON_MAX_BYTES: usize = 16 * 1024;
/// Raw bytes one paired file-read chunk may carry.
pub const FILE_READ_CHUNK_MAX_BYTES: u32 = 256 * 1024;
/// Response cap for one file-read chunk: base64 of [FILE_READ_CHUNK_MAX_BYTES] plus envelope.
pub const FILE_READ_JSON_MAX_BYTES: usize = 512 * 1024;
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
        _ => return Err("INVALID_REQUEST"),
    };
    if obj.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("INVALID_REQUEST");
    }
    if matches!(kind, "agentResume" | "agentContinue") {
        let Some(provider) = obj.get("providerSession").and_then(|item| item.as_object()) else {
            return Err("INVALID_REQUEST");
        };
        if provider.keys().any(|key| !matches!(key.as_str(), "key" | "id")) {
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

fn required<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    if s.trim().is_empty() {
        return Err(serde::de::Error::custom("identity is required"));
    }
    Ok(s)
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
/// The host wire contract for request ids: a bare hyphenated UUID (36 chars,
/// hyphens at 8/13/18/23, hex elsewhere). Callers may carry richer local ids
/// (for example `shell-replacement-<uuid>` or `restart-<session>-<uuid>`), so
/// every submit boundary must normalize through [`host_request_id`] before a
/// machine request is serialized.
pub fn is_hyphenated_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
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

fn request_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = required(d)?;
    if !is_hyphenated_uuid(&s) {
        return Err(serde::de::Error::custom("hyphenated UUID required"));
    }
    Ok(s)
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
    Ok(format!("daemon-session:{:x}", Sha256::digest(bytes)))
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
    pub start_sequence: Epoch,
    pub end_sequence: Epoch,
    /// Host-scoped pid of the session's process on the serving machine (absent from older
    /// hosts). A remote pid: it never names a process on the reading machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<crate::ssh::bridge::RemotePid>,
}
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}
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
    /// Where this host believes it can be reached without the relay, most recently observed
    /// first. A routing hint only: the attach handshake still proves identity, and a client
    /// that cannot reach any of these falls back to the relay. Omitted by hosts that publish
    /// nothing, so an older or loopback-only host keeps the exact wire shape it had before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub published_origins: Vec<crate::paired_host::inventory::PublishedOrigin>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineError {
    #[serde(deserialize_with = "required")]
    pub code: String,
    #[serde(deserialize_with = "required")]
    pub message: String,
    pub retryable: bool,
    #[serde(deserialize_with = "request_id")]
    pub request_id: String,
    pub details: serde_json::Map<String, serde_json::Value>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub error: MachineError,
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

/// Longest worktree key a layout document may be bucketed under.
const MAX_SHARED_WORKTREE_KEY_BYTES: usize = 4 + 128;
/// Longest workspace-relative path a `file` leaf may carry.
const MAX_SHARED_FILE_REL_PATH_BYTES: usize = 512;
/// Leaf kinds the shared document may name.
const SHARED_PANE_KINDS: [&str; 6] = ["terminal", "browser", "file", "changes", "dag", "remoteDesktop"];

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
            tabs: Vec::new(),
        }
    }
}

/// One tab. `pane_tree` is null for tabs that own no panes (non-terminal kinds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedTab {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub pinned: bool,
    pub pane_tree: Option<SharedPane>,
}

/// A pane tree node. Field names and the split shape mirror the desktop's `PaneNode`.
///
/// A leaf's metadata is additive and optional: a legacy `layoutSyncV1` client publishes only
/// `leafId` and `backendSessionId`, and a terminal leaf keeps publishing exactly those.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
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
    pub base_revision: u64,
    pub tabs: Vec<SharedTab>,
}

/// One completed layout write: the stored document, and whether the caller's base lost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutPutOutcome {
    pub layout: SharedLayout,
    pub conflict: bool,
}
