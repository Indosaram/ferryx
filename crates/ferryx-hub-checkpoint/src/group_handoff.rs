//! Portable cross-machine workspace group handoff bundle export and apply.
//!
//! Captures a group of managed worktree panes (branch name, base commit SHA, safely capped
//! unified git patch of uncommitted changes, agent id, resumable conversation id, and layout
//! slot) into a portable [`WorkspaceGroupHandoffBundle`], and materializes it on a target host
//! strictly inside the repository's managed worktree root jail
//! (`ferryx_foundation::worktree_naming`), rolling back completely on any [`GroupHandoffError::PatchConflict`]
//! or validation failure so partial corrupt state is never left behind.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use ferryx_foundation::worktree_naming;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::lanes::worktree::without_verbatim_prefix;

/// Current wire format version for [`WorkspaceGroupHandoffBundle`].
pub const GROUP_HANDOFF_FORMAT_VERSION: u32 = 1;

/// Safe default per-pane limit for unified git patches (2 MiB).
pub const DEFAULT_MAX_PATCH_BYTES: usize = 2 * 1024 * 1024;

/// Maximum number of pane handoff items permitted in a single bundle.
pub const MAX_BUNDLE_ITEMS: usize = 64;

/// Maximum serialized bundle size accepted by [`WorkspaceGroupHandoffBundle::from_json_bytes`] (16 MiB).
pub const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;

const MAX_ID_LEN: usize = 256;
const MAX_URL_LEN: usize = 2048;

/// Side in Ferryx's binary pane split tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SplitSide {
    First,
    Second,
}

/// Position of a handed-off pane within the workspace group's tab/split layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutSlot {
    pub slot_id: String,
    #[serde(default)]
    pub tab_index: u32,
    #[serde(default)]
    pub pane_index: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub split_path: Vec<SplitSide>,
    /// Split ratio in basis points (`1..=10000`, e.g. `5000` = 50%).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio_bps: Option<u16>,
    #[serde(default)]
    pub focused: bool,
}

/// One pane's portable handoff record. Never carries raw filesystem paths — target paths are
/// derived solely from `(workspace_id, worktree_slug)` via `ferryx_foundation::worktree_naming`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneHandoffItem {
    pub worktree_slug: String,
    pub branch_name: String,
    pub base_commit_sha: String,
    /// Optional unified git patch of uncommitted changes (staged, unstaged, and untracked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted_patch: Option<String>,
    /// Lowercase hex SHA-256 of `uncommitted_patch` bytes when a patch is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_sha256: Option<String>,
    /// Agent identifier (e.g. `"claude"`, `"codex"`), or `None` for a plain shell pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Provider conversation/session id that the target daemon can resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumable_conversation_id: Option<String>,
    pub layout_slot: LayoutSlot,
}

/// Portable cross-machine workspace group handoff bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGroupHandoffBundle {
    pub version: u32,
    pub bundle_id: String,
    pub created_at: String,
    pub source_host_id: String,
    pub target_host_id: String,
    pub workspace_id: String,
    pub workspace_repo_url: String,
    pub items: Vec<PaneHandoffItem>,
}

impl WorkspaceGroupHandoffBundle {
    /// Validates structural invariants, identifiers, branch/SHA formats, slug safety, and patch
    /// size/checksum caps without touching the filesystem.
    pub fn validate(&self, max_patch_bytes: usize) -> Result<(), GroupHandoffError> {
        if self.version != GROUP_HANDOFF_FORMAT_VERSION {
            return Err(GroupHandoffError::UnsupportedVersion {
                found: self.version,
                expected: GROUP_HANDOFF_FORMAT_VERSION,
            });
        }
        validate_non_empty_id("bundle_id", &self.bundle_id)?;
        validate_non_empty_id("source_host_id", &self.source_host_id)?;
        validate_non_empty_id("target_host_id", &self.target_host_id)?;
        validate_safe_workspace_id(&self.workspace_id)?;
        validate_repo_url(&self.workspace_repo_url)?;
        if self.items.len() > MAX_BUNDLE_ITEMS {
            return Err(GroupHandoffError::InvalidBundle(format!(
                "bundle contains {} items, exceeding cap of {MAX_BUNDLE_ITEMS}",
                self.items.len()
            )));
        }

        let mut seen_slugs = HashSet::new();
        let mut seen_branches = HashSet::new();
        for item in &self.items {
            validate_safe_slug(&item.worktree_slug)?;
            if !seen_slugs.insert(item.worktree_slug.as_str()) {
                return Err(GroupHandoffError::InvalidBundle(format!(
                    "duplicate worktree_slug '{}'",
                    item.worktree_slug
                )));
            }
            validate_branch_name(&item.branch_name)?;
            if !seen_branches.insert(item.branch_name.as_str()) {
                return Err(GroupHandoffError::InvalidBundle(format!(
                    "duplicate branch_name '{}'",
                    item.branch_name
                )));
            }
            validate_commit_sha(&item.base_commit_sha)?;
            validate_non_empty_id("layout_slot.slot_id", &item.layout_slot.slot_id)?;
            if let Some(ratio) = item.layout_slot.ratio_bps {
                if ratio == 0 || ratio > 10_000 {
                    return Err(GroupHandoffError::InvalidBundle(format!(
                        "invalid layout_slot.ratio_bps {ratio} (expected 1..=10000)"
                    )));
                }
            }
            if let Some(agent_id) = &item.agent_id {
                validate_non_empty_id("agent_id", agent_id)?;
            }
            if let Some(conv_id) = &item.resumable_conversation_id {
                validate_non_empty_id("resumable_conversation_id", conv_id)?;
            }
            if let Some(patch) = &item.uncommitted_patch {
                if patch.len() > max_patch_bytes {
                    return Err(GroupHandoffError::PatchTooLarge {
                        worktree_slug: item.worktree_slug.clone(),
                        patch_bytes: patch.len(),
                        max_bytes: max_patch_bytes,
                    });
                }
                if let Some(expected_sha) = &item.patch_sha256 {
                    let actual_sha = sha256_hex(patch.as_bytes());
                    if !expected_sha.eq_ignore_ascii_case(&actual_sha) {
                        return Err(GroupHandoffError::PatchChecksumMismatch {
                            worktree_slug: item.worktree_slug.clone(),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Serializes this bundle to JSON bytes after validating its structure.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, GroupHandoffError> {
        self.validate(DEFAULT_MAX_PATCH_BYTES)?;
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| GroupHandoffError::InvalidBundle(error.to_string()))?;
        if bytes.len() > MAX_BUNDLE_BYTES {
            return Err(GroupHandoffError::InvalidBundle(format!(
                "serialized bundle is {} bytes, exceeding cap of {MAX_BUNDLE_BYTES}",
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    /// Parses and validates a bundle from JSON bytes within [`MAX_BUNDLE_BYTES`].
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, GroupHandoffError> {
        if bytes.len() > MAX_BUNDLE_BYTES {
            return Err(GroupHandoffError::InvalidBundle(format!(
                "bundle payload is {} bytes, exceeding cap of {MAX_BUNDLE_BYTES}",
                bytes.len()
            )));
        }
        let bundle: Self = serde_json::from_slice(bytes)
            .map_err(|error| GroupHandoffError::InvalidBundle(error.to_string()))?;
        bundle.validate(DEFAULT_MAX_PATCH_BYTES)?;
        Ok(bundle)
    }
}

/// Source pane description handed to [`export_group_handoff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPaneSpec {
    pub worktree_path: PathBuf,
    pub agent_id: Option<String>,
    pub resumable_conversation_id: Option<String>,
    pub layout_slot: LayoutSlot,
}

/// Inputs for [`export_group_handoff`].
#[derive(Debug, Clone)]
pub struct ExportGroupHandoffRequest {
    pub source_host_id: String,
    pub target_host_id: String,
    pub workspace_id: String,
    pub repo_root: PathBuf,
    /// Optional explicit remote URL; inferred from `git remote get-url origin` when `None`.
    pub workspace_repo_url: Option<String>,
    pub max_patch_bytes: usize,
    pub items: Vec<ExportPaneSpec>,
}

impl ExportGroupHandoffRequest {
    pub fn new(
        source_host_id: impl Into<String>,
        target_host_id: impl Into<String>,
        workspace_id: impl Into<String>,
        repo_root: impl Into<PathBuf>,
        items: Vec<ExportPaneSpec>,
    ) -> Self {
        Self {
            source_host_id: source_host_id.into(),
            target_host_id: target_host_id.into(),
            workspace_id: workspace_id.into(),
            repo_root: repo_root.into(),
            workspace_repo_url: None,
            max_patch_bytes: DEFAULT_MAX_PATCH_BYTES,
            items,
        }
    }
}

/// Inputs for [`apply_group_handoff`].
#[derive(Debug, Clone)]
pub struct ApplyGroupHandoffRequest {
    pub target_host_id: String,
    pub target_repo_root: PathBuf,
    /// Optional path to `worktree-settings.json` passed to `worktree_naming::layout_for_repo`.
    pub settings_path: Option<PathBuf>,
    pub max_patch_bytes: usize,
    /// When `false` (default), refuses bundles whose `target_host_id` does not match this host.
    pub allow_host_id_override: bool,
}

impl ApplyGroupHandoffRequest {
    pub fn new(target_host_id: impl Into<String>, target_repo_root: impl Into<PathBuf>) -> Self {
        Self {
            target_host_id: target_host_id.into(),
            target_repo_root: target_repo_root.into(),
            settings_path: worktree_naming::settings_path(),
            max_patch_bytes: DEFAULT_MAX_PATCH_BYTES,
            allow_host_id_override: false,
        }
    }
}

/// How the target daemon should launch the handed-off agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentResumeMode {
    /// Resume an existing provider conversation id in the restored worktree.
    ResumeConversation,
    /// Start a fresh agent session in the restored worktree when no conversation id was carried.
    FreshInWorktree,
}

/// Actionable descriptor emitted by [`apply_group_handoff`] telling the target daemon how to
/// rehydrate and resume one agent pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentResumeDescriptor {
    pub host_id: String,
    pub workspace_id: String,
    pub worktree_slug: String,
    pub worktree_path: PathBuf,
    pub branch_name: String,
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumable_conversation_id: Option<String>,
    pub layout_slot: LayoutSlot,
    pub resume_mode: AgentResumeMode,
}

/// Materialized worktree entry returned by [`apply_group_handoff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedPaneWorktree {
    pub worktree_slug: String,
    pub branch_name: String,
    pub worktree_path: PathBuf,
    pub base_commit_sha: String,
    pub patch_applied: bool,
    pub layout_slot: LayoutSlot,
}

/// Complete outcome of a clean [`apply_group_handoff`] operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyGroupHandoffResult {
    pub bundle_id: String,
    pub source_host_id: String,
    pub target_host_id: String,
    pub workspace_id: String,
    pub applied_items: Vec<AppliedPaneWorktree>,
    pub resume_descriptors: Vec<AgentResumeDescriptor>,
}

/// Typed failures for group handoff export, validation, and apply.
#[derive(Debug, thiserror::Error)]
pub enum GroupHandoffError {
    #[error("unsupported group handoff bundle version {found} (expected {expected})")]
    UnsupportedVersion { found: u32, expected: u32 },
    #[error("invalid group handoff bundle: {0}")]
    InvalidBundle(String),
    #[error("target host mismatch: bundle targets '{expected}', this host is '{actual}'")]
    TargetHostMismatch { expected: String, actual: String },
    #[error("worktree path '{path}' rejected by root jail: {reason}")]
    PathOutsideJail { path: String, reason: String },
    #[error(
        "uncommitted patch for '{worktree_slug}' is {patch_bytes} bytes, exceeding cap of {max_bytes} bytes"
    )]
    PatchTooLarge {
        worktree_slug: String,
        patch_bytes: usize,
        max_bytes: usize,
    },
    #[error("patch checksum mismatch for '{worktree_slug}'")]
    PatchChecksumMismatch { worktree_slug: String },
    #[error(
        "patch conflict applying handoff for '{worktree_slug}' on branch '{branch_name}': {detail}"
    )]
    PatchConflict {
        worktree_slug: String,
        branch_name: String,
        conflicting_files: Vec<String>,
        detail: String,
    },
    #[error("worktree '{path}' is on a detached HEAD; a named branch is required for handoff")]
    DetachedHead { path: String },
    #[error("base commit '{sha}' not found in target repository")]
    BaseCommitMissing { sha: String },
    #[error("worktree target '{path}' already exists")]
    WorktreeAlreadyExists { path: String },
    #[error("git command failed: {0}")]
    Git(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl GroupHandoffError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedVersion { .. } => "HANDOFF_UNSUPPORTED_VERSION",
            Self::InvalidBundle(_) => "HANDOFF_INVALID_BUNDLE",
            Self::TargetHostMismatch { .. } => "HANDOFF_TARGET_HOST_MISMATCH",
            Self::PathOutsideJail { .. } => "HANDOFF_PATH_OUTSIDE_JAIL",
            Self::PatchTooLarge { .. } => "HANDOFF_PATCH_TOO_LARGE",
            Self::PatchChecksumMismatch { .. } => "HANDOFF_PATCH_CHECKSUM_MISMATCH",
            Self::PatchConflict { .. } => "HANDOFF_PATCH_CONFLICT",
            Self::DetachedHead { .. } => "HANDOFF_DETACHED_HEAD",
            Self::BaseCommitMissing { .. } => "HANDOFF_BASE_COMMIT_MISSING",
            Self::WorktreeAlreadyExists { .. } => "HANDOFF_WORKTREE_ALREADY_EXISTS",
            Self::Git(_) => "HANDOFF_GIT_FAILED",
            Self::Io(_) => "HANDOFF_IO_FAILED",
        }
    }
}

/// Validates that an existing `candidate` directory sits strictly inside `repo_root`'s managed
/// worktree root jail as defined by [`ferryx_foundation::worktree_naming`].
///
/// Rejects relative paths, `..` traversal, control characters, leading-dash components, arbitrary
/// paths outside `.ferryx-worktrees/` (or legacy `.orca-worktrees/`), symlinks escaping
/// `repo_root`, retired `.archive`/`.trash` checkouts, and subdirectories nested below a worktree
/// root. Returns `(canonical_worktree_path, validated_slug)`.
pub fn validate_worktree_path_in_jail(
    repo_root: &Path,
    candidate: &Path,
) -> Result<(PathBuf, String), GroupHandoffError> {
    let raw_display = candidate.to_string_lossy().into_owned();
    validate_lexical_abs_path(candidate, &raw_display)?;

    let canonical_root = canonicalize_plain(repo_root)?;
    let canonical_candidate =
        canonicalize_plain(candidate).map_err(|error| GroupHandoffError::PathOutsideJail {
            path: raw_display.clone(),
            reason: format!("cannot resolve path: {error}"),
        })?;

    if canonical_candidate == canonical_root || !canonical_candidate.starts_with(&canonical_root) {
        return Err(GroupHandoffError::PathOutsideJail {
            path: raw_display,
            reason: format!(
                "canonical path '{}' is outside repository root '{}'",
                canonical_candidate.display(),
                canonical_root.display()
            ),
        });
    }

    if worktree_naming::is_retired_checkout(&canonical_root, &canonical_candidate) {
        return Err(GroupHandoffError::PathOutsideJail {
            path: raw_display,
            reason: "retired archive/trash checkouts cannot be handed off".to_owned(),
        });
    }

    let cand_str = canonical_candidate.to_string_lossy();
    let Some(split_root) = worktree_naming::split_repo_root(&cand_str) else {
        return Err(GroupHandoffError::PathOutsideJail {
            path: raw_display,
            reason: format!(
                "path is not inside a managed worktree directory ({})",
                worktree_naming::WORKTREE_DIR
            ),
        });
    };

    let split_root_canonical = canonicalize_plain(Path::new(split_root)).map_err(|error| {
        GroupHandoffError::PathOutsideJail {
            path: raw_display.clone(),
            reason: format!("managed worktree root could not be resolved: {error}"),
        }
    })?;
    if split_root_canonical != canonical_root {
        return Err(GroupHandoffError::PathOutsideJail {
            path: raw_display,
            reason: "managed worktree root does not match target repository root".to_owned(),
        });
    }

    let Some(slug) = worktree_naming::slug_from_worktree_path(&cand_str) else {
        return Err(GroupHandoffError::PathOutsideJail {
            path: raw_display,
            reason: "cannot extract managed worktree slug from path".to_owned(),
        });
    };
    validate_safe_slug(&slug).map_err(|error| GroupHandoffError::PathOutsideJail {
        path: raw_display.clone(),
        reason: error.to_string(),
    })?;

    match worktree_naming::managed_worktree_subdir(&cand_str, &slug) {
        Some(None) => {}
        Some(Some(sub)) => {
            return Err(GroupHandoffError::PathOutsideJail {
                path: raw_display,
                reason: format!("expected managed worktree root, not subdirectory '{sub}'"),
            });
        }
        None => {
            return Err(GroupHandoffError::PathOutsideJail {
                path: raw_display,
                reason: "path does not match managed worktree layout".to_owned(),
            });
        }
    }

    if !canonical_candidate.join(".git").is_file() {
        return Err(GroupHandoffError::PathOutsideJail {
            path: raw_display,
            reason: "path is not a linked git worktree root (missing .git file)".to_owned(),
        });
    }

    Ok((canonical_candidate, slug))
}

/// Computes and validates the target managed worktree path for `(workspace_id, worktree_slug)`
/// strictly through [`ferryx_foundation::worktree_naming`], verifying that no existing ancestor
/// symlink escapes `repo_root`.
pub fn resolve_jailed_worktree_path(
    repo_root: &Path,
    settings_path: Option<&Path>,
    workspace_id: &str,
    worktree_slug: &str,
) -> Result<PathBuf, GroupHandoffError> {
    validate_safe_workspace_id(workspace_id)?;
    validate_safe_slug(worktree_slug)?;

    let canonical_root = canonicalize_plain(repo_root)?;
    let layout = worktree_naming::layout_for_repo(settings_path, &canonical_root);
    let rel = worktree_naming::worktree_rel_path(layout.worktree_dir, workspace_id, worktree_slug);

    let mut target = canonical_root.clone();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            return Err(GroupHandoffError::PathOutsideJail {
                path: rel,
                reason: format!("unsafe path component '{seg}'"),
            });
        }
        target.push(seg);
    }

    let managed_root = canonical_root.join(layout.worktree_dir);
    if !target.starts_with(&managed_root) {
        return Err(GroupHandoffError::PathOutsideJail {
            path: target.to_string_lossy().into_owned(),
            reason: "resolved worktree path escaped managed worktree root".to_owned(),
        });
    }
    if worktree_naming::is_retired_checkout(&canonical_root, &target) {
        return Err(GroupHandoffError::PathOutsideJail {
            path: target.to_string_lossy().into_owned(),
            reason: "resolved path targets retired archive/trash directory".to_owned(),
        });
    }

    // Verify no pre-existing ancestor symlink escapes canonical_root.
    let mut cursor = target.as_path();
    while !cursor.exists() {
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }
    if cursor.exists() {
        let canonical_ancestor = canonicalize_plain(cursor)?;
        if !canonical_ancestor.starts_with(&canonical_root) {
            return Err(GroupHandoffError::PathOutsideJail {
                path: target.to_string_lossy().into_owned(),
                reason: format!(
                    "ancestor symlink '{}' escapes repository root '{}'",
                    canonical_ancestor.display(),
                    canonical_root.display()
                ),
            });
        }
    }

    let target_str = target.to_string_lossy();
    if worktree_naming::managed_worktree_subdir(&target_str, worktree_slug) != Some(None) {
        return Err(GroupHandoffError::PathOutsideJail {
            path: target_str.into_owned(),
            reason: "resolved path does not match managed worktree root layout".to_owned(),
        });
    }

    Ok(target)
}

/// Exports a workspace group of managed worktrees into a portable [`WorkspaceGroupHandoffBundle`].
///
/// All blocking filesystem and git subprocess work runs on a dedicated blocking thread.
pub async fn export_group_handoff(
    request: ExportGroupHandoffRequest,
) -> Result<WorkspaceGroupHandoffBundle, GroupHandoffError> {
    blocking(move || export_group_handoff_blocking(&request)).await
}

/// Applies a portable [`WorkspaceGroupHandoffBundle`] onto a target repository inside its managed
/// worktree root jail, rolling back all worktrees and created branches if any patch conflicts or
/// validation fails, and returns [`AgentResumeDescriptor`]s for the target daemon.
///
/// All blocking filesystem and git subprocess work runs on a dedicated blocking thread.
pub async fn apply_group_handoff(
    bundle: WorkspaceGroupHandoffBundle,
    request: ApplyGroupHandoffRequest,
) -> Result<ApplyGroupHandoffResult, GroupHandoffError> {
    blocking(move || apply_group_handoff_blocking(&bundle, &request)).await
}

fn export_group_handoff_blocking(
    request: &ExportGroupHandoffRequest,
) -> Result<WorkspaceGroupHandoffBundle, GroupHandoffError> {
    validate_non_empty_id("source_host_id", &request.source_host_id)?;
    validate_non_empty_id("target_host_id", &request.target_host_id)?;
    validate_safe_workspace_id(&request.workspace_id)?;
    if request.items.len() > MAX_BUNDLE_ITEMS {
        return Err(GroupHandoffError::InvalidBundle(format!(
            "cannot export {} items (cap {MAX_BUNDLE_ITEMS})",
            request.items.len()
        )));
    }

    let canonical_root = canonicalize_plain(&request.repo_root)?;
    ensure_git_repo(&canonical_root)?;

    let workspace_repo_url = match &request.workspace_repo_url {
        Some(url) if !url.trim().is_empty() => url.trim().to_owned(),
        _ => resolve_origin_url(&canonical_root)?,
    };
    validate_repo_url(&workspace_repo_url)?;

    let mut items = Vec::with_capacity(request.items.len());
    for spec in &request.items {
        let (canonical_wt, slug) =
            validate_worktree_path_in_jail(&canonical_root, &spec.worktree_path)?;
        let branch_name = git_stdout(&canonical_wt, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        if branch_name == "HEAD" || branch_name.is_empty() {
            return Err(GroupHandoffError::DetachedHead {
                path: canonical_wt.to_string_lossy().into_owned(),
            });
        }
        validate_branch_name(&branch_name)?;
        let base_commit_sha = git_stdout(&canonical_wt, &["rev-parse", "--verify", "HEAD"])?;
        validate_commit_sha(&base_commit_sha)?;

        let patch_opt = capture_uncommitted_patch(&canonical_wt, &slug, request.max_patch_bytes)?;
        let patch_sha256 = patch_opt.as_ref().map(|p| sha256_hex(p.as_bytes()));

        items.push(PaneHandoffItem {
            worktree_slug: slug,
            branch_name,
            base_commit_sha,
            uncommitted_patch: patch_opt,
            patch_sha256,
            agent_id: spec
                .agent_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            resumable_conversation_id: spec
                .resumable_conversation_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            layout_slot: spec.layout_slot.clone(),
        });
    }

    let bundle = WorkspaceGroupHandoffBundle {
        version: GROUP_HANDOFF_FORMAT_VERSION,
        bundle_id: Uuid::new_v4().to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        source_host_id: request.source_host_id.trim().to_owned(),
        target_host_id: request.target_host_id.trim().to_owned(),
        workspace_id: request.workspace_id.trim().to_owned(),
        workspace_repo_url,
        items,
    };
    bundle.validate(request.max_patch_bytes)?;
    Ok(bundle)
}

fn apply_group_handoff_blocking(
    bundle: &WorkspaceGroupHandoffBundle,
    request: &ApplyGroupHandoffRequest,
) -> Result<ApplyGroupHandoffResult, GroupHandoffError> {
    bundle.validate(request.max_patch_bytes)?;
    validate_non_empty_id("target_host_id", &request.target_host_id)?;

    if !request.allow_host_id_override && bundle.target_host_id != request.target_host_id {
        return Err(GroupHandoffError::TargetHostMismatch {
            expected: bundle.target_host_id.clone(),
            actual: request.target_host_id.clone(),
        });
    }

    let canonical_root = canonicalize_plain(&request.target_repo_root)?;
    ensure_git_repo(&canonical_root)?;
    let layout =
        worktree_naming::layout_for_repo(request.settings_path.as_deref(), &canonical_root);

    // Pre-flight every item before mutating git or disk: resolve jailed path, confirm target does
    // not already exist, and confirm base commit is present in the target repository.
    let mut planned: Vec<(&PaneHandoffItem, PathBuf)> = Vec::with_capacity(bundle.items.len());
    for item in &bundle.items {
        let target_path = resolve_jailed_worktree_path(
            &canonical_root,
            request.settings_path.as_deref(),
            &bundle.workspace_id,
            &item.worktree_slug,
        )?;
        if target_path.exists() {
            return Err(GroupHandoffError::WorktreeAlreadyExists {
                path: target_path.to_string_lossy().into_owned(),
            });
        }
        verify_commit_exists(&canonical_root, &item.base_commit_sha)?;
        planned.push((item, target_path));
    }

    // Ensure managed worktree dir is excluded in repo-local `.git/info/exclude` (never `.gitignore`).
    if !planned.is_empty() {
        if let Ok(common_dir) = git_stdout(&canonical_root, &["rev-parse", "--git-common-dir"]) {
            let exclude_file = worktree_naming::exclude_file(&canonical_root, &common_dir);
            let patterns =
                worktree_naming::managed_exclude_patterns(&canonical_root, layout.worktree_dir);
            let _ = worktree_naming::ensure_excluded(&exclude_file, &patterns);
        }
    }

    let mut rollback = ApplyRollback::new(canonical_root.clone());
    let mut applied_items = Vec::with_capacity(planned.len());
    let mut resume_descriptors = Vec::new();

    for (item, target_path) in planned {
        if let Some(parent) = target_path.parent() {
            rollback.track_missing_parents(parent)?;
            fs::create_dir_all(parent)?;
        }

        let branch_ref = format!("refs/heads/{}", item.branch_name);
        let branch_existed = git_status_ok(
            &canonical_root,
            &["rev-parse", "--verify", "--quiet", &branch_ref],
        )?;
        let path_arg = without_verbatim_prefix(target_path.clone())
            .to_string_lossy()
            .into_owned();

        if branch_existed {
            git_run(
                &canonical_root,
                &["worktree", "add", "--", &path_arg, &item.branch_name],
            )?;
        } else {
            git_run(
                &canonical_root,
                &[
                    "worktree",
                    "add",
                    "-b",
                    &item.branch_name,
                    "--",
                    &path_arg,
                    &item.base_commit_sha,
                ],
            )?;
        }

        let created_branch = (!branch_existed).then(|| item.branch_name.clone());
        rollback.record_worktree(target_path.clone(), created_branch);

        // Re-verify canonicalized path stayed strictly inside root jail after creation.
        let (canonical_wt, _) = validate_worktree_path_in_jail(&canonical_root, &target_path)?;

        let patch_applied = if let Some(patch) = item.uncommitted_patch.as_deref() {
            if !patch.is_empty() {
                apply_patch_strict(&canonical_wt, &item.worktree_slug, &item.branch_name, patch)?;
                true
            } else {
                false
            }
        } else {
            false
        };

        if let Some(agent_id) = &item.agent_id {
            let resume_mode = if item.resumable_conversation_id.is_some() {
                AgentResumeMode::ResumeConversation
            } else {
                AgentResumeMode::FreshInWorktree
            };
            resume_descriptors.push(AgentResumeDescriptor {
                host_id: request.target_host_id.clone(),
                workspace_id: bundle.workspace_id.clone(),
                worktree_slug: item.worktree_slug.clone(),
                worktree_path: canonical_wt.clone(),
                branch_name: item.branch_name.clone(),
                agent_id: agent_id.clone(),
                resumable_conversation_id: item.resumable_conversation_id.clone(),
                layout_slot: item.layout_slot.clone(),
                resume_mode,
            });
        }

        applied_items.push(AppliedPaneWorktree {
            worktree_slug: item.worktree_slug.clone(),
            branch_name: item.branch_name.clone(),
            worktree_path: canonical_wt,
            base_commit_sha: item.base_commit_sha.clone(),
            patch_applied,
            layout_slot: item.layout_slot.clone(),
        });
    }

    // All items succeeded: disarm rollback guard so created worktrees remain.
    rollback.commit();

    Ok(ApplyGroupHandoffResult {
        bundle_id: bundle.bundle_id.clone(),
        source_host_id: bundle.source_host_id.clone(),
        target_host_id: request.target_host_id.clone(),
        workspace_id: bundle.workspace_id.clone(),
        applied_items,
        resume_descriptors,
    })
}

/// Captures staged, unstaged, and untracked changes relative to `HEAD` using a temporary
/// `GIT_INDEX_FILE` so the source worktree's real git index and files are never mutated.
fn capture_uncommitted_patch(
    worktree: &Path,
    worktree_slug: &str,
    max_patch_bytes: usize,
) -> Result<Option<String>, GroupHandoffError> {
    let staging = TempDirGuard::new("ferryx-handoff-idx")?;
    // Must not pre-exist as a 0-byte file; `git read-tree` initializes it cleanly.
    let tmp_index = staging.path().join("index");

    git_with_index(worktree, &tmp_index, &["read-tree", "HEAD"])?;
    git_with_index(worktree, &tmp_index, &["add", "-A"])?;
    let output = git_with_index_raw(
        worktree,
        &tmp_index,
        &[
            "diff",
            "--cached",
            "--binary",
            "--no-ext-diff",
            "--no-color",
            "HEAD",
        ],
    )?;
    if !output.status.success() {
        return Err(GroupHandoffError::Git(format!(
            "git diff --cached HEAD: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if output.stdout.is_empty() {
        return Ok(None);
    }
    if output.stdout.len() > max_patch_bytes {
        return Err(GroupHandoffError::PatchTooLarge {
            worktree_slug: worktree_slug.to_owned(),
            patch_bytes: output.stdout.len(),
            max_bytes: max_patch_bytes,
        });
    }
    let patch = String::from_utf8(output.stdout).map_err(|_| {
        GroupHandoffError::InvalidBundle(format!(
            "uncommitted diff for '{worktree_slug}' is not valid UTF-8"
        ))
    })?;
    Ok(Some(patch))
}

/// Strictly validates with `git apply --check` before applying; never leaves partial conflict
/// markers on disk.
fn apply_patch_strict(
    worktree: &Path,
    worktree_slug: &str,
    branch_name: &str,
    patch: &str,
) -> Result<(), GroupHandoffError> {
    let check = git_stdin(worktree, &["apply", "--check", "-"], patch.as_bytes())?;
    if !check.status.success() {
        let stderr = String::from_utf8_lossy(&check.stderr).trim().to_owned();
        let conflicting_files = parse_patch_conflict_files(&stderr);
        return Err(GroupHandoffError::PatchConflict {
            worktree_slug: worktree_slug.to_owned(),
            branch_name: branch_name.to_owned(),
            conflicting_files,
            detail: stderr,
        });
    }

    let applied = git_stdin(worktree, &["apply", "-"], patch.as_bytes())?;
    if !applied.status.success() {
        let stderr = String::from_utf8_lossy(&applied.stderr).trim().to_owned();
        let conflicting_files = parse_patch_conflict_files(&stderr);
        return Err(GroupHandoffError::PatchConflict {
            worktree_slug: worktree_slug.to_owned(),
            branch_name: branch_name.to_owned(),
            conflicting_files,
            detail: stderr,
        });
    }
    Ok(())
}

/// Extracts file paths named in `git apply` failure lines (`error: patch failed: <file>:<line>`,
/// `error: <file>: patch does not apply`, `error: <file>: already exists in working directory`).
fn parse_patch_conflict_files(stderr: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in stderr.lines() {
        let trimmed = line.trim();
        let candidate = if let Some(rest) = trimmed.strip_prefix("error: patch failed: ") {
            rest.rsplit_once(':').map(|(path, _)| path).unwrap_or(rest)
        } else if let Some(rest) = trimmed.strip_prefix("error: ") {
            rest.split_once(": ")
                .map(|(path, _)| path)
                .filter(|path| !path.contains(' '))
                .unwrap_or("")
        } else {
            ""
        };
        let path = candidate.trim();
        if !path.is_empty() && !files.iter().any(|existing| existing == path) {
            files.push(path.to_owned());
        }
    }
    files
}

/// RAII rollback guard for [`apply_group_handoff_blocking`]. Unwinds every created worktree,
/// branch, and newly created parent directory on drop unless [`Self::commit`] was called.
struct ApplyRollback {
    repo_root: PathBuf,
    created_worktrees: Vec<(PathBuf, Option<String>)>,
    created_dirs: Vec<PathBuf>,
    committed: bool,
}

impl ApplyRollback {
    fn new(repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            created_worktrees: Vec::new(),
            created_dirs: Vec::new(),
            committed: false,
        }
    }

    fn track_missing_parents(&mut self, dir: &Path) -> Result<(), GroupHandoffError> {
        let mut missing = Vec::new();
        let mut cursor = dir;
        while !cursor.exists() && cursor != self.repo_root {
            if !cursor.starts_with(&self.repo_root) {
                break;
            }
            missing.push(cursor.to_path_buf());
            let Some(parent) = cursor.parent() else {
                break;
            };
            cursor = parent;
        }
        // Record shallowest first so reverse removal deletes deepest first.
        for path in missing.into_iter().rev() {
            if !self.created_dirs.contains(&path) {
                self.created_dirs.push(path);
            }
        }
        Ok(())
    }

    fn record_worktree(&mut self, path: PathBuf, created_branch: Option<String>) {
        self.created_worktrees.push((path, created_branch));
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for ApplyRollback {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (path, created_branch) in self.created_worktrees.iter().rev() {
            let path_arg = without_verbatim_prefix(path.clone())
                .to_string_lossy()
                .into_owned();
            let _ = git_raw(
                &self.repo_root,
                &["worktree", "remove", "--force", "--", &path_arg],
            );
            if path.exists() {
                let _ = fs::remove_dir_all(path);
            }
            if let Some(branch) = created_branch {
                let _ = git_raw(&self.repo_root, &["branch", "-D", "--", branch]);
            }
        }
        let _ = git_raw(&self.repo_root, &["worktree", "prune"]);
        for dir in self.created_dirs.iter().rev() {
            // Only removes empty directories; never disturbs pre-existing content.
            let _ = fs::remove_dir(dir);
        }
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, GroupHandoffError> {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        crate::checkpoint::create_private_dir(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn validate_lexical_abs_path(path: &Path, display: &str) -> Result<(), GroupHandoffError> {
    if display.is_empty() {
        return Err(GroupHandoffError::PathOutsideJail {
            path: display.to_owned(),
            reason: "path cannot be empty".to_owned(),
        });
    }
    if display.chars().any(|c| c.is_control() || c == '\0') {
        return Err(GroupHandoffError::PathOutsideJail {
            path: display.to_owned(),
            reason: "path contains control characters".to_owned(),
        });
    }
    if !path.is_absolute() {
        return Err(GroupHandoffError::PathOutsideJail {
            path: display.to_owned(),
            reason: "path must be absolute".to_owned(),
        });
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(GroupHandoffError::PathOutsideJail {
                    path: display.to_owned(),
                    reason: "parent traversal ('..') is forbidden".to_owned(),
                });
            }
            Component::Normal(part) => {
                if part.to_string_lossy().starts_with('-') {
                    return Err(GroupHandoffError::PathOutsideJail {
                        path: display.to_owned(),
                        reason: "path component cannot start with '-'".to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_safe_workspace_id(ws_id: &str) -> Result<(), GroupHandoffError> {
    validate_single_path_segment("workspace_id", ws_id)
}

fn validate_safe_slug(slug: &str) -> Result<(), GroupHandoffError> {
    if slug.is_empty() || slug.len() > MAX_ID_LEN {
        return Err(GroupHandoffError::InvalidBundle(format!(
            "invalid worktree_slug '{slug}'"
        )));
    }
    if slug.starts_with('/') || slug.ends_with('/') || slug.contains('\\') || slug.contains("..") {
        return Err(GroupHandoffError::InvalidBundle(format!(
            "unsafe worktree_slug '{slug}'"
        )));
    }
    for segment in slug.split('/') {
        validate_single_path_segment("worktree_slug segment", segment)?;
    }
    Ok(())
}

fn validate_single_path_segment(label: &str, seg: &str) -> Result<(), GroupHandoffError> {
    if seg.is_empty()
        || seg.len() > MAX_ID_LEN
        || seg == "."
        || seg == ".."
        || seg.starts_with('-')
        || seg.contains(['/', '\\', ':'])
        || seg.contains("..")
        || seg.ends_with(".lock")
        || seg.chars().any(char::is_control)
        || seg == worktree_naming::WORKTREE_ARCHIVE_DIR
        || seg == worktree_naming::WORKTREE_TRASH_DIR
        || worktree_naming::is_worktree_dir(seg)
    {
        return Err(GroupHandoffError::InvalidBundle(format!(
            "unsafe {label} '{seg}'"
        )));
    }
    Ok(())
}

fn validate_branch_name(branch: &str) -> Result<(), GroupHandoffError> {
    if branch.is_empty()
        || branch.len() > MAX_ID_LEN
        || branch.starts_with('-')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.ends_with(".lock")
        || branch.contains("..")
        || branch.contains("@{")
        || branch.contains("//")
        || branch.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
    {
        return Err(GroupHandoffError::InvalidBundle(format!(
            "invalid git branch name '{branch}'"
        )));
    }
    for seg in branch.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || seg.ends_with(".lock")
        {
            return Err(GroupHandoffError::InvalidBundle(format!(
                "invalid git branch name '{branch}'"
            )));
        }
    }
    Ok(())
}

fn validate_commit_sha(sha: &str) -> Result<(), GroupHandoffError> {
    let valid_len = sha.len() == 40 || sha.len() == 64;
    if !valid_len || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GroupHandoffError::InvalidBundle(format!(
            "invalid base_commit_sha '{sha}'"
        )));
    }
    Ok(())
}

fn validate_non_empty_id(field: &str, value: &str) -> Result<(), GroupHandoffError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ID_LEN || trimmed.chars().any(char::is_control) {
        return Err(GroupHandoffError::InvalidBundle(format!(
            "invalid {field} '{value}'"
        )));
    }
    Ok(())
}

fn validate_repo_url(url: &str) -> Result<(), GroupHandoffError> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_LEN || trimmed.chars().any(char::is_control) {
        return Err(GroupHandoffError::InvalidBundle(format!(
            "invalid workspace_repo_url '{url}'"
        )));
    }
    Ok(())
}

fn canonicalize_plain(path: &Path) -> Result<PathBuf, GroupHandoffError> {
    Ok(without_verbatim_prefix(fs::canonicalize(path)?))
}

fn ensure_git_repo(repo: &Path) -> Result<(), GroupHandoffError> {
    let ok = git_status_ok(repo, &["rev-parse", "--is-inside-work-tree"])?;
    if !ok {
        return Err(GroupHandoffError::Git(format!(
            "'{}' is not a git repository",
            repo.display()
        )));
    }
    Ok(())
}

fn resolve_origin_url(repo: &Path) -> Result<String, GroupHandoffError> {
    match git_stdout(repo, &["remote", "get-url", "origin"]) {
        Ok(url) if !url.is_empty() => Ok(url),
        _ => Ok(format!("file://{}", repo.to_string_lossy())),
    }
}

fn verify_commit_exists(repo: &Path, sha: &str) -> Result<(), GroupHandoffError> {
    let spec = format!("{sha}^{{commit}}");
    if git_status_ok(repo, &["cat-file", "-e", &spec])? {
        Ok(())
    } else {
        Err(GroupHandoffError::BaseCommitMissing {
            sha: sha.to_owned(),
        })
    }
}

fn git_cmd(repo: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(without_verbatim_prefix(repo.to_path_buf()))
        .args(args)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("LANGUAGE")
        .stdin(Stdio::null());
    cmd
}

fn git_raw(repo: &Path, args: &[&str]) -> Result<std::process::Output, GroupHandoffError> {
    Ok(git_cmd(repo, args).output()?)
}

fn git_status_ok(repo: &Path, args: &[&str]) -> Result<bool, GroupHandoffError> {
    Ok(git_raw(repo, args)?.status.success())
}

fn git_run(repo: &Path, args: &[&str]) -> Result<(), GroupHandoffError> {
    let output = git_raw(repo, args)?;
    if !output.status.success() {
        return Err(GroupHandoffError::Git(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String, GroupHandoffError> {
    let output = git_raw(repo, args)?;
    if !output.status.success() {
        return Err(GroupHandoffError::Git(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_with_index_raw(
    repo: &Path,
    index_file: &Path,
    args: &[&str],
) -> Result<std::process::Output, GroupHandoffError> {
    Ok(git_cmd(repo, args)
        .env("GIT_INDEX_FILE", index_file)
        .output()?)
}

fn git_with_index(repo: &Path, index_file: &Path, args: &[&str]) -> Result<(), GroupHandoffError> {
    let output = git_with_index_raw(repo, index_file, args)?;
    if !output.status.success() {
        return Err(GroupHandoffError::Git(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn git_stdin(
    repo: &Path,
    args: &[&str],
    stdin_bytes: &[u8],
) -> Result<std::process::Output, GroupHandoffError> {
    let mut child = git_cmd(repo, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes)?;
    }
    Ok(child.wait_with_output()?)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, GroupHandoffError> + Send + 'static,
) -> Result<T, GroupHandoffError> {
    crate::running_bot::spawn_blocking(work)
        .await
        .map_err(|error| GroupHandoffError::Git(format!("blocking task failed: {error}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git_run(dir, &["init"]).unwrap();
        git_run(dir, &["config", "user.name", "Ferryx Test"]).unwrap();
        git_run(dir, &["config", "user.email", "test@ferryx.dev"]).unwrap();
        git_run(dir, &["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(dir.join("README.md"), "# Ferryx\nline-1\nline-2\n").unwrap();
        fs::write(dir.join("app.txt"), "alpha\nbeta\ngamma\n").unwrap();
        git_run(dir, &["add", "."]).unwrap();
        git_run(dir, &["commit", "-m", "Initial commit"]).unwrap();
    }

    fn create_managed_worktree(repo: &Path, ws_id: &str, slug: &str) -> PathBuf {
        let wt = repo
            .join(worktree_naming::WORKTREE_DIR)
            .join(ws_id)
            .join(slug);
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        let branch = format!("{}/{ws_id}/{slug}", worktree_naming::DEFAULT_BRANCH_PREFIX);
        let wt_arg = without_verbatim_prefix(wt.clone())
            .to_string_lossy()
            .into_owned();
        git_run(
            repo,
            &["worktree", "add", "-b", &branch, "--", &wt_arg, "HEAD"],
        )
        .unwrap();
        canonicalize_plain(&wt).unwrap()
    }

    fn slot(id: &str, tab: u32, pane: u32, focused: bool) -> LayoutSlot {
        LayoutSlot {
            slot_id: id.to_owned(),
            tab_index: tab,
            pane_index: pane,
            split_path: vec![SplitSide::First],
            ratio_bps: Some(5000),
            focused,
        }
    }

    #[tokio::test]
    async fn bundle_round_trip_exports_and_applies_with_patches_and_resume_descriptors() {
        let root_tmp = TempDirGuard::new("ferryx-gho-rt").unwrap();
        let src_repo = root_tmp.path().join("src-repo");
        let dst_repo = root_tmp.path().join("dst-repo");
        init_repo(&src_repo);
        git_run(
            &src_repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/ferryx.git",
            ],
        )
        .unwrap();

        // Clone src_repo into dst_repo so both hosts share commit history.
        let clone = Command::new("git")
            .args([
                "clone",
                "--quiet",
                &src_repo.to_string_lossy(),
                &dst_repo.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(clone.status.success());

        // Create two managed worktrees on source host.
        let wt_a = create_managed_worktree(&src_repo, "ws-main", "feat-auth");
        let wt_b = create_managed_worktree(&src_repo, "ws-main", "fix-ci");

        // Unstaged + staged + untracked modifications in wt_a.
        fs::write(
            wt_a.join("README.md"),
            "# Ferryx\nline-1 modified\nline-2\n",
        )
        .unwrap();
        fs::write(wt_a.join("app.txt"), "alpha\nbeta-staged\ngamma\n").unwrap();
        git_run(&wt_a, &["add", "app.txt"]).unwrap();
        fs::write(wt_a.join("new_note.txt"), "brand new untracked file\n").unwrap();
        // wt_b remains clean.

        let exported = export_group_handoff(ExportGroupHandoffRequest::new(
            "host-mac",
            "host-linux",
            "ws-main",
            &src_repo,
            vec![
                ExportPaneSpec {
                    worktree_path: wt_a.clone(),
                    agent_id: Some("claude".to_owned()),
                    resumable_conversation_id: Some("conv-uuid-123".to_owned()),
                    layout_slot: slot("root.left", 0, 0, true),
                },
                ExportPaneSpec {
                    worktree_path: wt_b.clone(),
                    agent_id: Some("codex".to_owned()),
                    resumable_conversation_id: None,
                    layout_slot: slot("root.right", 0, 1, false),
                },
            ],
        ))
        .await
        .unwrap();

        assert_eq!(exported.version, GROUP_HANDOFF_FORMAT_VERSION);
        assert_eq!(exported.source_host_id, "host-mac");
        assert_eq!(exported.target_host_id, "host-linux");
        assert_eq!(
            exported.workspace_repo_url,
            "https://github.com/acme/ferryx.git"
        );
        assert_eq!(exported.items.len(), 2);
        assert!(exported.items[0].uncommitted_patch.is_some());
        assert!(exported.items[0].patch_sha256.is_some());
        assert!(exported.items[1].uncommitted_patch.is_none());

        // Portable JSON round-trip.
        let json_bytes = exported.to_json_bytes().unwrap();
        let decoded = WorkspaceGroupHandoffBundle::from_json_bytes(&json_bytes).unwrap();
        assert_eq!(decoded, exported);

        // Apply on target host with isolated settings path.
        let mut apply_req = ApplyGroupHandoffRequest::new("host-linux", &dst_repo);
        apply_req.settings_path = Some(root_tmp.path().join("no-settings.json"));
        let result = apply_group_handoff(decoded, apply_req).await.unwrap();

        assert_eq!(result.applied_items.len(), 2);
        assert_eq!(result.resume_descriptors.len(), 2);

        // Verify worktrees landed strictly inside target's `.ferryx-worktrees/ws-main/<slug>`.
        let applied_a = &result.applied_items[0];
        let applied_b = &result.applied_items[1];
        assert!(applied_a.patch_applied);
        assert!(!applied_b.patch_applied);
        assert_eq!(
            fs::read_to_string(applied_a.worktree_path.join("README.md")).unwrap(),
            "# Ferryx\nline-1 modified\nline-2\n"
        );
        assert_eq!(
            fs::read_to_string(applied_a.worktree_path.join("app.txt")).unwrap(),
            "alpha\nbeta-staged\ngamma\n"
        );
        assert_eq!(
            fs::read_to_string(applied_a.worktree_path.join("new_note.txt")).unwrap(),
            "brand new untracked file\n"
        );

        // Verify agent-resume descriptors for target daemon.
        assert_eq!(result.resume_descriptors[0].agent_id, "claude");
        assert_eq!(
            result.resume_descriptors[0]
                .resumable_conversation_id
                .as_deref(),
            Some("conv-uuid-123")
        );
        assert_eq!(
            result.resume_descriptors[0].resume_mode,
            AgentResumeMode::ResumeConversation
        );
        assert_eq!(result.resume_descriptors[1].agent_id, "codex");
        assert_eq!(
            result.resume_descriptors[1].resume_mode,
            AgentResumeMode::FreshInWorktree
        );
    }

    #[tokio::test]
    async fn path_jail_rejects_arbitrary_traversal_retired_and_symlink_escape_paths() {
        let root_tmp = TempDirGuard::new("ferryx-gho-jail").unwrap();
        let repo = root_tmp.path().join("repo");
        let outside = root_tmp.path().join("outside");
        init_repo(&repo);
        fs::create_dir_all(&outside).unwrap();

        // 1. Raw arbitrary path outside repo.
        assert!(matches!(
            validate_worktree_path_in_jail(&repo, &outside),
            Err(GroupHandoffError::PathOutsideJail { .. })
        ));

        // 2. Relative path and `..` traversal.
        assert!(matches!(
            validate_worktree_path_in_jail(&repo, Path::new(".ferryx-worktrees/ws/slug")),
            Err(GroupHandoffError::PathOutsideJail { .. })
        ));
        assert!(matches!(
            validate_worktree_path_in_jail(&repo, &repo.join(".ferryx-worktrees/ws/../../outside")),
            Err(GroupHandoffError::PathOutsideJail { .. })
        ));

        // 3. Arbitrary subdirectory inside repo (not under `.ferryx-worktrees`).
        let arbitrary_subdir = repo.join("src");
        fs::create_dir_all(&arbitrary_subdir).unwrap();
        assert!(matches!(
            validate_worktree_path_in_jail(&repo, &arbitrary_subdir),
            Err(GroupHandoffError::PathOutsideJail { .. })
        ));

        // 4. Retired `.archive` / `.trash` checkout inside `.ferryx-worktrees`.
        let retired = repo
            .join(worktree_naming::WORKTREE_DIR)
            .join(".archive/ws/old-1");
        fs::create_dir_all(&retired).unwrap();
        assert!(matches!(
            validate_worktree_path_in_jail(&repo, &retired),
            Err(GroupHandoffError::PathOutsideJail { .. })
        ));

        // 5. Subdirectory below a valid managed worktree root is rejected.
        let valid_wt = create_managed_worktree(&repo, "ws1", "good");
        let nested = valid_wt.join("subdir");
        fs::create_dir_all(&nested).unwrap();
        assert!(validate_worktree_path_in_jail(&repo, &valid_wt).is_ok());
        assert!(matches!(
            validate_worktree_path_in_jail(&repo, &nested),
            Err(GroupHandoffError::PathOutsideJail { .. })
        ));

        // 6. Crafty bundle slugs / workspace ids rejected by resolve_jailed_worktree_path.
        for bad_slug in [
            "../escape",
            "/abs",
            "a/../b",
            "-dash",
            ".archive",
            ".ferryx-worktrees",
        ] {
            assert!(
                resolve_jailed_worktree_path(&repo, None, "ws1", bad_slug).is_err(),
                "slug '{bad_slug}' must be rejected"
            );
        }

        // 7. Symlink planted inside `.ferryx-worktrees/` escaping to `outside`.
        #[cfg(unix)]
        {
            let link_parent = repo.join(worktree_naming::WORKTREE_DIR).join("ws-evil");
            fs::create_dir_all(link_parent.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside, &link_parent).unwrap();
            assert!(matches!(
                resolve_jailed_worktree_path(&repo, None, "ws-evil", "escape"),
                Err(GroupHandoffError::PathOutsideJail { .. })
            ));
        }
    }

    #[tokio::test]
    async fn patch_conflict_rolls_back_all_worktrees_and_branches_cleanly() {
        let root_tmp = TempDirGuard::new("ferryx-gho-conflict").unwrap();
        let src_repo = root_tmp.path().join("src");
        let dst_repo = root_tmp.path().join("dst");
        init_repo(&src_repo);
        let clone = Command::new("git")
            .args([
                "clone",
                "--quiet",
                &src_repo.to_string_lossy(),
                &dst_repo.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(clone.status.success());

        let wt_ok = create_managed_worktree(&src_repo, "ws-atomic", "pane-ok");
        let wt_bad = create_managed_worktree(&src_repo, "ws-atomic", "pane-bad");

        fs::write(wt_ok.join("README.md"), "# Ferryx\nline-1 ok\nline-2\n").unwrap();
        fs::write(wt_bad.join("app.txt"), "alpha\nbeta-source-edit\ngamma\n").unwrap();

        let bundle = export_group_handoff(ExportGroupHandoffRequest::new(
            "host-a",
            "host-b",
            "ws-atomic",
            &src_repo,
            vec![
                ExportPaneSpec {
                    worktree_path: wt_ok,
                    agent_id: Some("claude".to_owned()),
                    resumable_conversation_id: None,
                    layout_slot: slot("s0", 0, 0, true),
                },
                ExportPaneSpec {
                    worktree_path: wt_bad,
                    agent_id: Some("claude".to_owned()),
                    resumable_conversation_id: None,
                    layout_slot: slot("s1", 0, 1, false),
                },
            ],
        ))
        .await
        .unwrap();

        // Advance `ferryx/ws-atomic/pane-bad` on dst_repo with a conflicting commit on `app.txt`
        // so applying pane-bad's patch fails after pane-ok has already been created!
        git_run(&dst_repo, &["config", "user.name", "Dst User"]).unwrap();
        git_run(&dst_repo, &["config", "user.email", "dst@ferryx.dev"]).unwrap();
        git_run(&dst_repo, &["config", "commit.gpgsign", "false"]).unwrap();
        git_run(&dst_repo, &["checkout", "-b", "ferryx/ws-atomic/pane-bad"]).unwrap();
        fs::write(dst_repo.join("app.txt"), "CONFLICT\nDIFFERENT\nLINES\n").unwrap();
        git_run(&dst_repo, &["add", "app.txt"]).unwrap();
        git_run(&dst_repo, &["commit", "-m", "Conflicting commit on target"]).unwrap();
        // Switch main checkout back to default branch so `ferryx/ws-atomic/pane-bad` is attachable.
        git_run(&dst_repo, &["checkout", "-"]).unwrap();

        let mut apply_req = ApplyGroupHandoffRequest::new("host-b", &dst_repo);
        apply_req.settings_path = Some(root_tmp.path().join("no-settings.json"));
        let err = apply_group_handoff(bundle, apply_req).await.unwrap_err();

        match &err {
            GroupHandoffError::PatchConflict {
                worktree_slug,
                branch_name,
                conflicting_files,
                ..
            } => {
                assert_eq!(worktree_slug, "pane-bad");
                assert_eq!(branch_name, "ferryx/ws-atomic/pane-bad");
                assert!(
                    conflicting_files.iter().any(|f| f == "app.txt"),
                    "expected app.txt in conflicting_files, got {conflicting_files:?}"
                );
            }
            other => panic!("expected PatchConflict, got {other:?}"),
        }
        assert_eq!(err.code(), "HANDOFF_PATCH_CONFLICT");

        // Verify ZERO partial corrupt state:
        // 1. Neither pane-ok nor pane-bad worktree exists on disk.
        assert!(!dst_repo
            .join(worktree_naming::WORKTREE_DIR)
            .join("ws-atomic/pane-ok")
            .exists());
        assert!(!dst_repo
            .join(worktree_naming::WORKTREE_DIR)
            .join("ws-atomic/pane-bad")
            .exists());
        // 2. Only the main checkout remains in `git worktree list`.
        let list = git_stdout(&dst_repo, &["worktree", "list", "--porcelain"]).unwrap();
        let wt_count = list.lines().filter(|l| l.starts_with("worktree ")).count();
        assert_eq!(
            wt_count, 1,
            "rollback must leave only the main checkout:\n{list}"
        );
        // 3. The newly created branch for pane-ok was rolled back, while the pre-existing
        //    target branch for pane-bad was preserved!
        assert!(!git_status_ok(
            &dst_repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/heads/ferryx/ws-atomic/pane-ok"
            ]
        )
        .unwrap());
        assert!(git_status_ok(
            &dst_repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/heads/ferryx/ws-atomic/pane-bad"
            ]
        )
        .unwrap());
    }

    #[tokio::test]
    async fn patch_size_cap_and_checksum_validation_are_enforced() {
        let root_tmp = TempDirGuard::new("ferryx-gho-cap").unwrap();
        let repo = root_tmp.path().join("repo");
        init_repo(&repo);
        let wt = create_managed_worktree(&repo, "ws-cap", "big");
        fs::write(wt.join("big.txt"), "x".repeat(4096)).unwrap();

        let mut req = ExportGroupHandoffRequest::new(
            "host-a",
            "host-b",
            "ws-cap",
            &repo,
            vec![ExportPaneSpec {
                worktree_path: wt,
                agent_id: None,
                resumable_conversation_id: None,
                layout_slot: slot("s0", 0, 0, true),
            }],
        );
        req.max_patch_bytes = 512;

        let err = export_group_handoff(req).await.unwrap_err();
        assert!(matches!(err, GroupHandoffError::PatchTooLarge { .. }));
        assert_eq!(err.code(), "HANDOFF_PATCH_TOO_LARGE");

        // Tampering with patch invalidates SHA-256 checksum on decode/validate.
        let mut bundle = WorkspaceGroupHandoffBundle {
            version: GROUP_HANDOFF_FORMAT_VERSION,
            bundle_id: "b1".to_owned(),
            created_at: "2027-01-02T05:00:00Z".to_owned(),
            source_host_id: "host-a".to_owned(),
            target_host_id: "host-b".to_owned(),
            workspace_id: "ws-cap".to_owned(),
            workspace_repo_url: "https://github.com/acme/ferryx.git".to_owned(),
            items: vec![PaneHandoffItem {
                worktree_slug: "big".to_owned(),
                branch_name: "ferryx/ws-cap/big".to_owned(),
                base_commit_sha: "a".repeat(40),
                uncommitted_patch: Some("diff --git a/x b/x\n".to_owned()),
                patch_sha256: Some("0".repeat(64)),
                agent_id: None,
                resumable_conversation_id: None,
                layout_slot: slot("s0", 0, 0, true),
            }],
        };
        assert!(matches!(
            bundle.validate(DEFAULT_MAX_PATCH_BYTES),
            Err(GroupHandoffError::PatchChecksumMismatch { .. })
        ));

        // Wrong target host id is refused on apply.
        bundle.items[0].patch_sha256 = Some(sha256_hex(
            bundle.items[0]
                .uncommitted_patch
                .as_ref()
                .unwrap()
                .as_bytes(),
        ));
        let apply_err =
            apply_group_handoff(bundle, ApplyGroupHandoffRequest::new("wrong-host", &repo))
                .await
                .unwrap_err();
        assert!(matches!(
            apply_err,
            GroupHandoffError::TargetHostMismatch { .. }
        ));
    }
}
