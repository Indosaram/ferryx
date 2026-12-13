use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub locked: Option<String>,
    pub prunable: Option<String>,
}

impl Worktree {
    /// Returns the short branch name if this worktree is checked out on a branch.
    /// For example, `refs/heads/ferryx/ws1/feat` -> `ferryx/ws1/feat`.
    pub fn branch_short_name(&self) -> Option<&str> {
        self.branch
            .as_deref()
            .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b))
    }

    /// Extracts the workspace ID and slug when the branch follows `<prefix>/<ws-id>/<slug>` for
    /// the Ferryx prefix, a legacy prefix (`orca`) or a configured one.
    pub fn orca_info(&self) -> Option<OrcaWorktreeInfo> {
        let branch = self.branch_short_name()?;
        crate::worktree::naming::parse_known_branch(branch)
            .map(|(ws_id, slug)| OrcaWorktreeInfo { ws_id, slug })
    }
}

/// A linked worktree of a registered repository that lives outside its root jail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalWorktree {
    #[serde(flatten)]
    pub worktree: Worktree,
    /// The checkout sits under an Orca workspaces directory (`.../orca/workspaces/...`). Judged
    /// from the path alone; Orca's own data files are never read.
    pub created_by_orca: bool,
}

impl ExternalWorktree {
    pub fn new(worktree: Worktree) -> Self {
        let created_by_orca = is_orca_workspace_path(&worktree.path);
        Self {
            worktree,
            created_by_orca,
        }
    }
}

/// True when `path` contains the consecutive components `orca/workspaces`, the directory Orca
/// creates its worktrees in. Component matching keeps this correct for Windows separators too.
pub fn is_orca_workspace_path(path: &std::path::Path) -> bool {
    let names: Vec<_> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    names
        .windows(2)
        .any(|pair| pair[0] == "orca" && pair[1] == "workspaces")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaWorktreeInfo {
    pub ws_id: String,
    pub slug: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeIdentity {
    pub ws_id: String,
    pub slug: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirtyFile {
    pub status_code: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirtyState {
    pub is_dirty: bool,
    pub files: Vec<DirtyFile>,
}

impl DirtyState {
    pub fn clean() -> Self {
        Self {
            is_dirty: false,
            files: Vec::new(),
        }
    }

    pub fn dirty(files: Vec<DirtyFile>) -> Self {
        Self {
            is_dirty: !files.is_empty(),
            files,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorktreeOptions {
    pub ws_id: String,
    pub slug: String,
    pub path: PathBuf,
    pub base_ref: Option<String>,
}

impl CreateWorktreeOptions {
    pub fn new(
        ws_id: impl Into<String>,
        slug: impl Into<String>,
        path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            ws_id: ws_id.into(),
            slug: slug.into(),
            path: path.into(),
            base_ref: None,
        }
    }

    pub fn with_base_ref(mut self, base_ref: impl Into<String>) -> Self {
        self.base_ref = Some(base_ref.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchDeletionPreview {
    pub dirty_state: DirtyState,
    pub missing: bool,
    pub branch: String,
    pub head: String,
    pub upstream: Option<String>,
    pub merged: bool,
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
}

#[derive(Debug, Error)]
pub enum WorktreeError {
    #[error("Worktree is locked by active sessions: {session_ids:?}")]
    LockedByActiveSessions { session_ids: Vec<String> },
    #[error("Worktree '{path}' has open file handles; close them before retrying retirement")]
    RetirementHandleBusy { path: PathBuf },
    #[error("Worktree '{path}' has live sessions")]
    WorktreeBusy {
        path: PathBuf,
        live_session_ids: Vec<String>,
    },
    #[error("Worktree '{path}' is locked: {reason}")]
    WorktreeLocked { path: PathBuf, reason: String },
    #[error("Worktree '{path}' was removed but branch '{branch}' was retained: {source}")]
    WorktreeRemovedBranchRetained {
        path: PathBuf,
        branch: String,
        source: Box<WorktreeError>,
    },
    #[error("Worktree '{path}' was removed but prune failed: {source}")]
    WorktreeRemovedPruneFailed {
        path: PathBuf,
        source: Box<WorktreeError>,
    },
    #[error("Local filesystem and Git operations are unsupported for direct SSH projects")]
    RemoteUnsupported,

    #[error("Git command failed ({command}): {stderr} (exit code: {code:?})")]
    GitError {
        command: String,
        stderr: String,
        stdout: String,
        code: Option<i32>,
    },

    #[error("Worktree at '{path}' is dirty ({count} uncommitted/untracked files); deletion forbidden for 1-writer-1-worktree isolation")]
    DirtyWorktree {
        path: PathBuf,
        count: usize,
        files: Vec<String>,
    },

    #[error("Worktree '{path}' already has active writer '{owner_id}'")]
    WriterAlreadyActive { path: PathBuf, owner_id: String },

    #[error("Writer lease for '{path}' is owned by '{owner_id}', not '{requested_owner_id}'")]
    WriterLeaseOwnerMismatch {
        path: PathBuf,
        owner_id: String,
        requested_owner_id: String,
    },

    #[error(
        "Branch '{branch}' at {head} is not merged; use the explicit destructive deletion API"
    )]
    UnmergedBranch { branch: String, head: String },

    #[error("Workspace '{workspace_id}' is not registered")]
    WorkspaceNotFound { workspace_id: String },

    #[error("Workspace '{workspace_id}' is already registered")]
    WorkspaceAlreadyRegistered { workspace_id: String },

    #[error("Worktree identity '{ws_id}/{slug}' was not found in workspace '{workspace_id}'")]
    WorktreeIdentityNotFound {
        workspace_id: String,
        ws_id: String,
        slug: String,
    },

    #[error("Path '{path}' escapes registered workspace root '{root}'")]
    PathOutsideWorkspace { path: PathBuf, root: PathBuf },

    #[error("Invalid path '{path}': {reason}")]
    InvalidPath { path: PathBuf, reason: String },

    #[error("Worktree not found at '{path}'")]
    WorktreeNotFound { path: PathBuf },

    #[error("Worktree already exists at target path '{path}'")]
    WorktreeAlreadyExists { path: PathBuf },

    #[error("Branch already exists: '{branch}'")]
    BranchAlreadyExists { branch: String },

    #[error("Invalid workspace ID or slug for branch namespace: {reason}")]
    InvalidNamespace { reason: String },

    #[error("Invalid worktree setup command: {reason}")]
    InvalidSetupCommand { reason: String },

    #[error("Repository root invalid or not found at '{path}'")]
    InvalidRepoRoot { path: PathBuf },

    #[error("'{path}' is not inside a git repository; worktree operations are unavailable")]
    NotAGitRepository { path: PathBuf },

    #[error("Failed to parse git output: {0}")]
    ParseError(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetirementTier {
    Archive,
    Trash,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetirementState {
    ArchivePending,
    Archived,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetirementReceipt {
    pub id: String,
    pub repo_root: PathBuf,
    pub original_path: PathBuf,
    pub retired_path: PathBuf,
    pub branch: Option<String>,
    pub head_sha: String,
    pub tier: RetirementTier,
    pub dirty: bool,
    pub unpushed: bool,
    pub size_bytes: u64,
    pub retired_at_ms: u64,
    pub auto_purge_at_ms: Option<u64>,
    pub state: RetirementState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetirementPurgePreview {
    pub size_bytes: u64,
    pub age_ms: u64,
    pub branch: Option<String>,
    pub dirty: bool,
    pub unpushed: bool,
}
