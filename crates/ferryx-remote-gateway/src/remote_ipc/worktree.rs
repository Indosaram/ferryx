//! Pure remote worktree commit/push core shared between desktop IPC and the remote gateway.

use std::sync::Arc;

use ferryx_daemon_client::remote::machine_protocol::GitWriteReceipt;
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::IpcError;
use ferryx_remote_core::companion_state::CompanionStateStore;
use ferryx_worktree::changes::{
    git_commit_with_receipt, git_push_with_receipt, CommitOptions, GitChangeError, GitWriteLedger,
    PushOptions,
};
use ferryx_worktree::{WorkspaceRegistry, WorktreeError, WorktreeIdentity};
use serde::{Deserialize, Serialize};

/// Advertised by a host whose remote commit accepts `stageAll`; an older host refuses the field.
pub const COMMIT_STAGE_ALL_CAPABILITY: &str = "worktreeCommitStageAllV1";

/// A remote commit (todo 39): the fence is required, and the target is only ever a workspace id
/// and a worktree slug, never a path.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteCommitRequest {
    pub request_id: String,
    pub expected_head: String,
    pub expected_branch: String,
    pub message: String,
    #[serde(default)]
    pub attribute_session_id: Option<String>,
    /// Stage every change in the worktree before committing (the phone cannot stage files).
    #[serde(default)]
    pub stage_all: bool,
}

/// A remote push (todo 39): the fence is required; never forces.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemotePushRequest {
    pub request_id: String,
    pub expected_head: String,
    pub expected_branch: String,
    #[serde(default)]
    pub remote: Option<String>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The opaque checkout id a receipt is fenced to: workspace and slug (`<ws>/<ws>/<slug>`, the
/// worktree's `ws_id` being the workspace id), or `<ws>/<ws>` for the workspace's root
/// checkout, so no filesystem path is ever stored in a receipt.
pub fn write_target_id(workspace_id: &str, slug: Option<&str>) -> String {
    match slug {
        Some(slug) => format!("{workspace_id}/{workspace_id}/{slug}"),
        None => format!("{workspace_id}/{workspace_id}"),
    }
}

/// The opt-in attribution trailers of `session_id`: its opaque token, and no model label (the
/// companion record carries none, so none is published).
fn attribution_trailers(
    store: &CompanionStateStore,
    session_id: &str,
    now_ms: u64,
) -> Result<(String, Option<String>), GitChangeError> {
    if session_id.trim().is_empty() {
        return Err(GitChangeError::InvalidAttribution);
    }
    store
        .update(now_ms, |state| {
            Ok(ferryx_worktree::attribution::attribution_token_for(
                state, session_id, now_ms,
            ))
        })
        .map(|token| (token, None))
        .map_err(|error| GitChangeError::ReceiptStore(error.to_string()))
}

/// Runs a git write under a 40 s budget. The grant sender lives for the whole write, so a closed
/// channel can never read as a revocation.
fn with_write_budget<T>(work: impl FnOnce() -> T) -> T {
    let (_grant, revoked) = tokio::sync::watch::channel(false);
    ferryx_worktree::git::with_git_budget(
        ferryx_worktree::git::GitBudget {
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(40),
            revoked,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cancellation: None,
        },
        work,
    )
}

/// Resolves `<workspace_id>/<slug>` the way the remote API addresses worktrees (the worktree's
/// `ws_id` is the workspace id) to its jailed canonical path.
pub fn remote_worktree_path(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
    slug: &str,
) -> Result<std::path::PathBuf, IpcError> {
    let identity = WorktreeIdentity {
        ws_id: workspace_id.to_string(),
        slug: slug.to_string(),
    };
    let (manager, worktree) = registry
        .resolve_worktree(workspace_id, &identity)
        .map_err(IpcError::from)?;
    manager
        .canonical_allowed_path(&worktree.path)
        .map_err(IpcError::from)
}

/// The checkout a remote git write addresses: the managed worktree `slug`, or with no slug the
/// workspace's own root checkout. Either way the target is resolved from the registry and kept
/// inside the workspace's root jail; a caller never names a path.
fn remote_checkout_path(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
    slug: Option<&str>,
) -> Result<std::path::PathBuf, IpcError> {
    if let Some(slug) = slug {
        return remote_worktree_path(registry, workspace_id, slug);
    }
    let manager = registry.manager(workspace_id).map_err(IpcError::from)?;
    if !manager.git_backing().map_err(IpcError::from)? {
        return Err(IpcError::from(WorktreeError::NotAGitRepository {
            path: manager.repo_root().to_path_buf(),
        }));
    }
    manager
        .canonical_allowed_path(manager.repo_root())
        .map_err(IpcError::from)
}

/// Remote commit with a durable receipt (mounted by todo 39). Never takes a path.
pub async fn commit_for_remote(
    registry: WorkspaceRegistry,
    store: Arc<CompanionStateStore>,
    workspace_id: String,
    slug: Option<String>,
    request: RemoteCommitRequest,
) -> Result<GitWriteReceipt, IpcError> {
    run_blocking(move || {
        let path = remote_checkout_path(&registry, &workspace_id, slug.as_deref())?;
        let now = now_ms();
        let attribution = request
            .attribute_session_id
            .as_deref()
            .map(|session| attribution_trailers(&store, session, now))
            .transpose()?;
        let options = CommitOptions {
            message: request.message,
            request_id: Some(request.request_id),
            expected_head: Some(request.expected_head),
            expected_branch: Some(request.expected_branch),
            attribution_trailers: attribution,
            stage_all: request.stage_all,
        };
        let ledger = GitWriteLedger {
            store: &store,
            repo_id: write_target_id(&workspace_id, slug.as_deref()),
            now_ms: now,
        };
        with_write_budget(|| git_commit_with_receipt(&path, &options, &ledger))
            .map_err(IpcError::from)
    })
    .await
}

/// Remote push with a durable receipt (mounted by todo 39). Never takes a path; never forces.
pub async fn push_for_remote(
    registry: WorkspaceRegistry,
    store: Arc<CompanionStateStore>,
    workspace_id: String,
    slug: Option<String>,
    request: RemotePushRequest,
) -> Result<GitWriteReceipt, IpcError> {
    run_blocking(move || {
        let path = remote_checkout_path(&registry, &workspace_id, slug.as_deref())?;
        let options = PushOptions {
            request_id: Some(request.request_id),
            expected_head: Some(request.expected_head),
            expected_branch: Some(request.expected_branch),
            remote: request.remote,
        };
        let ledger = GitWriteLedger {
            store: &store,
            repo_id: write_target_id(&workspace_id, slug.as_deref()),
            now_ms: now_ms(),
        };
        with_write_budget(|| git_push_with_receipt(&path, &options, &ledger))
            .map(|outcome| outcome.receipt)
            .map_err(IpcError::from)
    })
    .await
}
