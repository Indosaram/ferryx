//! Per-worktree git writes: the receipted commit and push the phone API uses. Pushes never
//! force and only ever push `refs/heads/*`.
//!
//! Commit and push are fenced by the head and branch the caller expects, and a caller that
//! passes a `request_id` gets a durable receipt in the companion state
//! (`CompanionState::git_write_receipts`): a retry with the same id and intent replays the
//! stored receipt without running Git, a retry with a different intent is `REQUEST_CONFLICT`,
//! and a write that may or may not have happened is a terminal `OPERATION_OUTCOME_UNKNOWN` that
//! is never re-run.

use ferryx_remote_core::companion_state::{
    CompanionStateError, CompanionStateStore, GitWriteReceiptRecord,
};
use ferryx_daemon_client::remote::machine_protocol::{GitWriteOp, GitWriteReceipt, GitWriteStatus};
use crate::git::run_git;
use crate::model::WorktreeError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Trailer key naming the model of an attributed commit. Only a public model label is written.
pub const MODEL_TRAILER: &str = "Ferryx-Model";

/// A commit: the message, an optional idempotency key, the head/branch fence and the opt-in
/// attribution trailers `(Ferryx-Attribution token, optional Ferryx-Model)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitOptions {
    pub message: String,
    pub request_id: Option<String>,
    pub expected_head: Option<String>,
    pub expected_branch: Option<String>,
    pub attribution_trailers: Option<(String, Option<String>)>,
    /// Stage every change in the checkout (`git add -A`) after the fence holds, then commit.
    pub stage_all: bool,
}

/// A push: an optional idempotency key, the head/branch fence and an optional remote to push to
/// instead of the upstream (or `origin`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushOptions {
    pub request_id: Option<String>,
    pub expected_head: Option<String>,
    pub expected_branch: Option<String>,
    pub remote: Option<String>,
}

/// Where receipts are kept, the opaque checkout id they are fenced to (never a path) and the
/// clock the receipt is stamped with.
pub struct GitWriteLedger<'a> {
    pub store: &'a CompanionStateStore,
    pub repo_id: String,
    pub now_ms: u64,
}

/// A receipted push and whether this call set the upstream (a replay never does).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPushOutcome {
    pub receipt: GitWriteReceipt,
    pub set_upstream: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum GitChangeError {
    #[error("Nothing is staged to commit")]
    NothingToCommit,
    #[error("Commit message cannot be empty")]
    EmptyMessage,
    #[error("The remote rejected the push: {stderr}")]
    PushRejected { stderr: String },
    #[error("The branch has no upstream and the repository has no 'origin' remote")]
    NoRemote,
    #[error("HEAD is detached; check out a branch before pushing")]
    DetachedHead,
    #[error("Invalid revision '{value}'")]
    InvalidRevision { value: String },
    #[error("HEAD moved: expected {expected}, found {actual}")]
    HeadMoved { expected: String, actual: String },
    #[error("The branch moved: expected {expected}, found {actual}")]
    BranchMoved { expected: String, actual: String },
    #[error("The attribution trailer is not a valid token or public model label")]
    InvalidAttribution,
    #[error("A request id of 1-128 printable characters is required")]
    InvalidRequestId,
    #[error("Request '{request_id}' was already used for a different git write")]
    RequestConflict { request_id: String },
    #[error("The outcome of request '{request_id}' is unknown; it is never run again")]
    OutcomeUnknown { request_id: String },
    #[error("The git write receipt store failed: {0}")]
    ReceiptStore(String),
    #[error(transparent)]
    Worktree(#[from] WorktreeError),
}


impl From<GitChangeError> for ferryx_foundation::ipc_error::IpcError {
    fn from(error: GitChangeError) -> Self {
        use crate::change_events::{GIT_BRANCH_MOVED, GIT_HEAD_MOVED};
        use ferryx_foundation::ipc_error::IpcErrorCode;
        let message = error.to_string();
        match error {
            GitChangeError::NothingToCommit => Self::new(IpcErrorCode::GitNothingToCommit, message),
            GitChangeError::PushRejected { stderr } => {
                Self::new(IpcErrorCode::GitPushRejected, message)
                    .with_details(serde_json::json!({ "stderr": stderr }))
            }
            GitChangeError::NoRemote => Self::new(IpcErrorCode::GitNoRemote, message),
            GitChangeError::EmptyMessage => Self::new(IpcErrorCode::InvalidArgument, message)
                .with_details(serde_json::json!({ "reason": "empty_message" })),
            GitChangeError::DetachedHead => Self::new(IpcErrorCode::InvalidArgument, message)
                .with_details(serde_json::json!({ "reason": "detached_head" })),
            GitChangeError::InvalidRevision { value } => {
                Self::new(IpcErrorCode::InvalidArgument, message).with_details(
                    serde_json::json!({ "reason": "invalid_revision", "value": value }),
                )
            }
            GitChangeError::HeadMoved { expected, actual } => {
                Self::new(IpcErrorCode::Custom(GIT_HEAD_MOVED.into()), message)
                    .with_details(serde_json::json!({ "expected": expected, "actual": actual }))
            }
            GitChangeError::BranchMoved { expected, actual } => {
                Self::new(IpcErrorCode::Custom(GIT_BRANCH_MOVED.into()), message)
                    .with_details(serde_json::json!({ "expected": expected, "actual": actual }))
            }
            GitChangeError::InvalidAttribution => Self::new(IpcErrorCode::InvalidArgument, message)
                .with_details(serde_json::json!({ "reason": "invalid_attribution" })),
            GitChangeError::InvalidRequestId => Self::new(IpcErrorCode::InvalidArgument, message)
                .with_details(serde_json::json!({ "reason": "invalid_request_id" })),
            GitChangeError::RequestConflict { request_id } => {
                Self::new(IpcErrorCode::RequestConflict, message)
                    .with_details(serde_json::json!({ "requestId": request_id }))
            }
            GitChangeError::OutcomeUnknown { request_id } => {
                Self::new(IpcErrorCode::OperationOutcomeUnknown, message)
                    .with_details(serde_json::json!({ "requestId": request_id }))
            }
            GitChangeError::ReceiptStore(_) => Self::new(IpcErrorCode::InternalError, message),
            GitChangeError::Worktree(error) => error.into(),
        }
    }
}

/// Refuses a caller-supplied revision Git could read as an option or that carries control or
/// whitespace characters (the rules of `git::validate_git_value`, plus whitespace).
fn validate_revision_input(value: &str) -> Result<(), GitChangeError> {
    if value.is_empty()
        || value.len() > 256
        || value.starts_with('-')
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(GitChangeError::InvalidRevision {
            value: value.into(),
        });
    }
    Ok(())
}

/// HEAD and the checked-out branch as the fence saw them; `None` for an unborn HEAD or a
/// detached one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fence {
    head: Option<String>,
    branch: Option<String>,
}

fn current_head(worktree: &Path) -> Result<Option<String>, GitChangeError> {
    match run_git(worktree, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Ok(head) => Ok(Some(head.trim().to_string()).filter(|head| !head.is_empty())),
        Err(WorktreeError::GitError { code: Some(1), .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn current_branch(worktree: &Path) -> Result<Option<String>, GitChangeError> {
    match run_git(worktree, &["symbolic-ref", "--short", "-q", "HEAD"]) {
        Ok(branch) => Ok(Some(branch.trim().to_string()).filter(|branch| !branch.is_empty())),
        Err(WorktreeError::GitError { code: Some(1), .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reads HEAD and the branch, and refuses before any write when either differs from what the
/// caller expects. Only reads Git.
fn check_fence(
    worktree: &Path,
    expected_head: Option<&str>,
    expected_branch: Option<&str>,
) -> Result<Fence, GitChangeError> {
    let fence = Fence {
        head: current_head(worktree)?,
        branch: current_branch(worktree)?,
    };
    if let Some(expected) = expected_head {
        let expected = expected.trim();
        if !fence
            .head
            .as_deref()
            .is_some_and(|head| head.eq_ignore_ascii_case(expected))
        {
            return Err(GitChangeError::HeadMoved {
                expected: expected.into(),
                actual: fence.head.clone().unwrap_or_default(),
            });
        }
    }
    if let Some(expected) = expected_branch {
        let expected = expected.trim();
        let expected = expected.strip_prefix("refs/heads/").unwrap_or(expected);
        if fence.branch.as_deref() != Some(expected) {
            return Err(GitChangeError::BranchMoved {
                expected: expected.into(),
                actual: fence.branch.clone().unwrap_or_default(),
            });
        }
    }
    Ok(fence)
}

/// `--trailer` arguments for an opted-in attribution: an opaque token and, optionally, a model
/// label that passes the same filter the commit hook uses.
fn commit_trailers(options: &CommitOptions) -> Result<Vec<String>, GitChangeError> {
    if options.message.trim().is_empty() {
        return Err(GitChangeError::EmptyMessage);
    }
    let Some((token, model)) = &options.attribution_trailers else {
        return Ok(Vec::new());
    };
    if !crate::attribution::is_attribution_token(token) {
        return Err(GitChangeError::InvalidAttribution);
    }
    let mut args = vec![
        "--trailer".to_string(),
        format!("{}: {token}", crate::attribution::ATTRIBUTION_TRAILER),
    ];
    if let Some(model) = model {
        match crate::attribution::public_model(model) {
            Some(public) if public == *model => {
                args.extend([
                    "--trailer".to_string(),
                    format!("{MODEL_TRAILER}: {public}"),
                ]);
            }
            _ => return Err(GitChangeError::InvalidAttribution),
        }
    }
    Ok(args)
}

fn run_commit(
    worktree: &Path,
    message: &str,
    trailers: &[String],
) -> Result<String, GitChangeError> {
    match run_git(worktree, &["diff", "--cached", "--quiet"]) {
        Ok(_) => return Err(GitChangeError::NothingToCommit),
        Err(WorktreeError::GitError { code: Some(1), .. }) => {}
        Err(error) => return Err(error.into()),
    }
    let mut args: Vec<&str> = vec!["commit", "-q", "-m", message];
    args.extend(trailers.iter().map(String::as_str));
    run_git(worktree, &args)?;
    Ok(run_git(worktree, &["rev-parse", "HEAD"])?
        .trim()
        .to_string())
}

fn validated_request_id(request_id: Option<&str>) -> Result<&str, GitChangeError> {
    match request_id {
        Some(id)
            if !id.trim().is_empty()
                && id.len() <= 128
                && id.trim() == id
                && !id.chars().any(char::is_control) =>
        {
            Ok(id)
        }
        _ => Err(GitChangeError::InvalidRequestId),
    }
}

/// The intent a request id is bound to. Its digest decides replay versus `REQUEST_CONFLICT`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WriteIntent<'a> {
    op: GitWriteOp,
    repo_id: &'a str,
    expected_head: Option<&'a str>,
    expected_branch: Option<&'a str>,
    message: Option<&'a str>,
    trailers: &'a [String],
    remote: Option<&'a str>,
    /// Omitted when false, so digests of writes recorded before the flag existed still match.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stage_all: bool,
}

fn intent_digest(intent: &WriteIntent<'_>) -> String {
    let bytes = serde_json::to_vec(intent).unwrap_or_default();
    Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What a receipt row stores in its `worktree_id` string: the checkout it is fenced to, the
/// intent digest and, once the write ended, the receipt itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptPayload {
    repo_id: String,
    digest: String,
    #[serde(default)]
    receipt: Option<GitWriteReceipt>,
}

enum Claimed {
    Fresh,
    Replay(GitWriteReceipt),
    Conflict,
    Unknown,
}

fn store_error(error: CompanionStateError) -> GitChangeError {
    GitChangeError::ReceiptStore(error.to_string())
}

fn payload_of(row: &GitWriteReceiptRecord) -> Result<ReceiptPayload, CompanionStateError> {
    serde_json::from_str(&row.worktree_id).map_err(|_| CompanionStateError::Corrupt)
}

/// Opens the request id's row and claims it in one locked update. Returns the stored receipt
/// for a completed replay, or `None` when this call now owns the write.
fn claim_receipt(
    ledger: &GitWriteLedger<'_>,
    request_id: &str,
    digest: &str,
) -> Result<Option<GitWriteReceipt>, GitChangeError> {
    let claimed = ledger
        .store
        .update(ledger.now_ms, |state| {
            if let Some(row) = state.git_write_receipts.get_mut(request_id) {
                let payload = payload_of(row)?;
                if payload.digest != digest || payload.repo_id != ledger.repo_id {
                    return Ok(Claimed::Conflict);
                }
                if !row.outcome_unknown {
                    if let (Some(_), Some(receipt)) = (row.completed_at_ms, payload.receipt) {
                        return Ok(Claimed::Replay(receipt));
                    }
                    // Dispatched earlier and never recorded: it may have written, so it becomes a
                    // terminal unknown instead of being run a second time.
                    row.outcome_unknown = true;
                    row.completed_at_ms.get_or_insert(ledger.now_ms);
                    row.revision += 1;
                }
                return Ok(Claimed::Unknown);
            }
            let payload = ReceiptPayload {
                repo_id: ledger.repo_id.clone(),
                digest: digest.to_string(),
                receipt: None,
            };
            state.git_write_receipts.insert(
                request_id.to_string(),
                GitWriteReceiptRecord {
                    request_id: request_id.to_string(),
                    worktree_id: serde_json::to_string(&payload)
                        .map_err(|_| CompanionStateError::Corrupt)?,
                    completed_at_ms: None,
                    outcome_unknown: false,
                    revision: 1,
                },
            );
            Ok(Claimed::Fresh)
        })
        .map_err(store_error)?;
    match claimed {
        Claimed::Fresh => Ok(None),
        Claimed::Replay(receipt) => Ok(Some(receipt)),
        Claimed::Conflict => Err(GitChangeError::RequestConflict {
            request_id: request_id.into(),
        }),
        Claimed::Unknown => Err(GitChangeError::OutcomeUnknown {
            request_id: request_id.into(),
        }),
    }
}

/// Drops a claim whose write provably did not happen, so the same request id may run again.
fn release_claim(ledger: &GitWriteLedger<'_>, request_id: &str) {
    let released = ledger.store.update(ledger.now_ms, |state| {
        let pending = state.git_write_receipts.get(request_id).is_some_and(|row| {
            !row.outcome_unknown
                && row.completed_at_ms.is_none()
                && payload_of(row).is_ok_and(|payload| payload.receipt.is_none())
        });
        if pending {
            state.git_write_receipts.remove(request_id);
        }
        Ok(())
    });
    if let Err(error) = released {
        tracing::warn!(%error, request_id, "git write claim was not released; a retry reports an unknown outcome");
    }
}

/// Records the end of a claimed write. A write that cannot be recorded is reported as unknown,
/// which is also what the durable row will say on the next retry.
fn record_receipt(
    ledger: &GitWriteLedger<'_>,
    receipt: &GitWriteReceipt,
) -> Result<(), GitChangeError> {
    ledger
        .store
        .update(ledger.now_ms, |state| {
            let row = state
                .git_write_receipts
                .get_mut(&receipt.request_id)
                .ok_or(CompanionStateError::Corrupt)?;
            let mut payload = payload_of(row)?;
            payload.receipt = Some(receipt.clone());
            row.worktree_id =
                serde_json::to_string(&payload).map_err(|_| CompanionStateError::Corrupt)?;
            row.completed_at_ms = Some(ledger.now_ms);
            row.outcome_unknown |= receipt.status == GitWriteStatus::Unknown;
            row.revision += 1;
            Ok(())
        })
        .map_err(|error| {
            tracing::warn!(%error, request_id = %receipt.request_id, "git write receipt was not recorded");
            GitChangeError::OutcomeUnknown { request_id: receipt.request_id.clone() }
        })
}

/// Commits the index with a durable receipt: `open -> claim -> record`. The `expected_head` and
/// `expected_branch` fence is checked before anything is written. A replay returns the stored
/// receipt without running Git; a commit that may have landed is a terminal unknown.
pub fn git_commit_with_receipt(
    worktree: &Path,
    options: &CommitOptions,
    ledger: &GitWriteLedger<'_>,
) -> Result<GitWriteReceipt, GitChangeError> {
    let request_id = validated_request_id(options.request_id.as_deref())?;
    let trailers = commit_trailers(options)?;
    let digest = intent_digest(&WriteIntent {
        op: GitWriteOp::Commit,
        repo_id: &ledger.repo_id,
        expected_head: options.expected_head.as_deref(),
        expected_branch: options.expected_branch.as_deref(),
        message: Some(&options.message),
        trailers: &trailers,
        remote: None,
        stage_all: options.stage_all,
    });
    if let Some(receipt) = claim_receipt(ledger, request_id, &digest)? {
        return Ok(receipt);
    }
    let fence = match check_fence(
        worktree,
        options.expected_head.as_deref(),
        options.expected_branch.as_deref(),
    ) {
        Ok(fence) => fence,
        Err(error) => {
            release_claim(ledger, request_id);
            return Err(error);
        }
    };
    let receipt = |status: GitWriteStatus, resulting_head: Option<String>| GitWriteReceipt {
        request_id: request_id.to_string(),
        op: GitWriteOp::Commit,
        repo_id: ledger.repo_id.clone(),
        branch: fence.branch.clone().unwrap_or_default(),
        expected_head: fence.head.clone(),
        resulting_head,
        remote_ref: None,
        status,
        recorded_at_ms: ledger.now_ms,
    };
    if options.stage_all {
        if let Err(error) = run_git(worktree, &["add", "-A"]) {
            release_claim(ledger, request_id);
            return Err(error.into());
        }
    }
    match run_commit(worktree, &options.message, &trailers) {
        Ok(sha) => {
            let applied = receipt(GitWriteStatus::Applied, Some(sha));
            record_receipt(ledger, &applied)?;
            Ok(applied)
        }
        Err(error) => {
            // HEAD still where the fence saw it proves nothing was committed.
            let unchanged = matches!(error, GitChangeError::NothingToCommit)
                || current_head(worktree).is_ok_and(|head| head == fence.head);
            if unchanged {
                release_claim(ledger, request_id);
                return Err(error);
            }
            record_receipt(ledger, &receipt(GitWriteStatus::Unknown, None))?;
            Err(GitChangeError::OutcomeUnknown {
                request_id: request_id.into(),
            })
        }
    }
}

fn config_value(worktree: &Path, key: &str) -> Result<Option<String>, GitChangeError> {
    match run_git(worktree, &["config", "--get", key]) {
        Ok(value) => Ok(Some(value.trim().to_string()).filter(|v| !v.is_empty())),
        Err(WorktreeError::GitError { code: Some(1), .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// `push --porcelain` prints one stdout line per ref, and its first character is the flag. `!`
/// means the ref was rejected. Unlike the summary text, the flag is never translated.
fn is_rejection(porcelain_stdout: &str) -> bool {
    porcelain_stdout.lines().any(|line| line.starts_with('!'))
}

fn push_error(error: WorktreeError) -> GitChangeError {
    match error {
        WorktreeError::GitError { stderr, stdout, .. } if is_rejection(&stdout) => {
            GitChangeError::PushRejected {
                stderr: if stderr.is_empty() { stdout } else { stderr },
            }
        }
        error => error.into(),
    }
}

/// Where a push goes: always `refs/heads/<branch>` to a `refs/heads/*` destination, so notes
/// (`refs/notes/ferryx`), checkpoints and tags are never pushed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PushPlan {
    remote: String,
    branch: String,
    destination: String,
    set_upstream: bool,
}

/// The branch's upstream, or `remote_override` (else `origin`) with `-u` when it has none.
fn plan_push(
    worktree: &Path,
    branch: Option<String>,
    remote_override: Option<&str>,
) -> Result<PushPlan, GitChangeError> {
    let branch = branch.ok_or(GitChangeError::DetachedHead)?;
    if let Some(remote) = remote_override {
        validate_revision_input(remote)?;
    }
    let upstream_remote = config_value(worktree, &format!("branch.{branch}.remote"))?;
    let upstream_merge = config_value(worktree, &format!("branch.{branch}.merge"))?;
    let upstream = match (upstream_remote, upstream_merge) {
        (Some(remote), Some(merge)) if remote != "." => Some((remote, merge)),
        _ => None,
    };
    let (remote, destination, set_upstream) = match (remote_override, upstream) {
        (None, Some((remote, merge))) => (remote, merge, false),
        (Some(wanted), Some((remote, merge))) if wanted == remote => (remote, merge, false),
        (wanted, upstream) => {
            let remote = wanted.unwrap_or("origin").to_string();
            let remotes = run_git(worktree, &["remote"])?;
            if !remotes.lines().any(|name| name.trim() == remote) {
                return Err(GitChangeError::NoRemote);
            }
            (remote, format!("refs/heads/{branch}"), upstream.is_none())
        }
    };
    if remote.starts_with('-') || remote.chars().any(char::is_control) {
        return Err(GitChangeError::NoRemote);
    }
    if !destination.starts_with("refs/heads/")
        || destination.contains(':')
        || destination
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(GitChangeError::InvalidRevision { value: destination });
    }
    Ok(PushPlan {
        remote,
        branch,
        destination,
        set_upstream,
    })
}

/// Never forces: no `--force`, no `+` refspec. A GUI-launched Git has no terminal to prompt on,
/// so credential prompts fail instead of waiting (`run_git` also sets `GIT_TERMINAL_PROMPT=0`).
fn run_push(worktree: &Path, plan: &PushPlan) -> Result<(), WorktreeError> {
    let refspec = format!("refs/heads/{}:{}", plan.branch, plan.destination);
    let mut args = vec!["-c", "credential.interactive=never", "push", "--porcelain"];
    if plan.set_upstream {
        args.push("-u");
    }
    args.extend([plan.remote.as_str(), refspec.as_str()]);
    run_git(worktree, &args).map(|_| ())
}

/// Pushes the current branch to its upstream, or to `origin` (or `options.remote`) with `-u`
/// when it has none, after checking the `expected_head`/`expected_branch` fence. Never forces.
/// The push carries a durable receipt. A remote rejection is recorded as `Rejected` (and
/// returned as `PushRejected`; a replay returns the `Rejected` receipt). Any other failure after
/// dispatch may have reached the remote, so it is a terminal unknown and never retried.
pub fn git_push_with_receipt(
    worktree: &Path,
    options: &PushOptions,
    ledger: &GitWriteLedger<'_>,
) -> Result<GitPushOutcome, GitChangeError> {
    let request_id = validated_request_id(options.request_id.as_deref())?;
    let digest = intent_digest(&WriteIntent {
        op: GitWriteOp::Push,
        repo_id: &ledger.repo_id,
        expected_head: options.expected_head.as_deref(),
        expected_branch: options.expected_branch.as_deref(),
        message: None,
        trailers: &[],
        remote: options.remote.as_deref(),
        stage_all: false,
    });
    if let Some(receipt) = claim_receipt(ledger, request_id, &digest)? {
        return Ok(GitPushOutcome {
            receipt,
            set_upstream: false,
        });
    }
    let planned = check_fence(
        worktree,
        options.expected_head.as_deref(),
        options.expected_branch.as_deref(),
    )
    .and_then(|fence| {
        let plan = plan_push(worktree, fence.branch.clone(), options.remote.as_deref())?;
        Ok((fence, plan))
    });
    let (fence, plan) = match planned {
        Ok(planned) => planned,
        Err(error) => {
            release_claim(ledger, request_id);
            return Err(error);
        }
    };
    let receipt = |status: GitWriteStatus| GitWriteReceipt {
        request_id: request_id.to_string(),
        op: GitWriteOp::Push,
        repo_id: ledger.repo_id.clone(),
        branch: plan.branch.clone(),
        expected_head: fence.head.clone(),
        resulting_head: fence.head.clone(),
        remote_ref: Some(format!("{}:{}", plan.remote, plan.destination)),
        status,
        recorded_at_ms: ledger.now_ms,
    };
    match run_push(worktree, &plan).map_err(push_error) {
        Ok(()) => {
            let applied = receipt(GitWriteStatus::Applied);
            record_receipt(ledger, &applied)?;
            Ok(GitPushOutcome {
                receipt: applied,
                set_upstream: plan.set_upstream,
            })
        }
        Err(GitChangeError::PushRejected { stderr }) => {
            record_receipt(ledger, &receipt(GitWriteStatus::Rejected))?;
            Err(GitChangeError::PushRejected { stderr })
        }
        Err(_) => {
            record_receipt(ledger, &receipt(GitWriteStatus::Unknown))?;
            Err(GitChangeError::OutcomeUnknown {
                request_id: request_id.into(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn init_repo(path: &Path) {
        run_git(path, &["init", "-q", "-b", "main"]).unwrap();
        configure_identity(path);
    }

    fn configure_identity(path: &Path) {
        run_git(path, &["config", "user.name", "Changes Test"]).unwrap();
        run_git(path, &["config", "user.email", "changes@ferryx.test"]).unwrap();
        run_git(path, &["config", "commit.gpgsign", "false"]).unwrap();
    }

    /// A repository with one commit and a bare `origin` remote that has not seen it yet.
    fn repo_with_bare_remote() -> (TempDir, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        let bare = dir.path().join("remote.git");
        fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        fs::write(repo.join("file.txt"), "first\n").unwrap();
        run_git(&repo, &["add", "file.txt"]).unwrap();
        run_git(&repo, &["commit", "-q", "-m", "base"]).unwrap();
        run_git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", "remote.git"],
        )
        .unwrap();
        run_git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        (dir, repo, bare)
    }

    fn stage(repo: &Path, path: &str) {
        run_git(repo, &["add", "--", path]).unwrap();
    }

    #[test]
    fn commit_and_push_round_trip() {
        let (dir, repo, bare) = repo_with_bare_remote();
        let store = store(&dir);
        fs::write(repo.join("file.txt"), "first\nline\n").unwrap();
        stage(&repo, "file.txt");

        let committed = git_commit_with_receipt(
            &repo,
            &receipted_commit(&repo, "c1", "msg"),
            &ledger(&store),
        )
        .unwrap();
        let sha = committed.resulting_head.unwrap();
        assert_eq!(sha, head(&repo));
        assert_eq!(run_git(&repo, &["status", "--porcelain"]).unwrap(), "");

        // No upstream yet: pushes to origin and records the upstream.
        let first =
            git_push_with_receipt(&repo, &receipted_push(&repo, "p1"), &ledger(&store)).unwrap();
        assert_eq!(
            first.receipt.remote_ref.as_deref(),
            Some("origin:refs/heads/main")
        );
        assert_eq!(first.receipt.branch, "main");
        assert!(first.set_upstream);
        let log = run_git(&bare, &["log", "--format=%H", "main"]).unwrap();
        assert!(log.contains(&sha), "{log}");

        // With an upstream, the next push goes to it.
        let second_sha = commit_file(&repo, "second.txt", "two\n", "second");
        let second =
            git_push_with_receipt(&repo, &receipted_push(&repo, "p2"), &ledger(&store)).unwrap();
        assert!(!second.set_upstream);
        let log = run_git(&bare, &["log", "--format=%H", "main"]).unwrap();
        assert!(log.contains(&second_sha), "{log}");
    }

    #[test]
    fn commit_refuses_an_empty_index_or_message() {
        let (dir, repo, _bare) = repo_with_bare_remote();
        let store = store(&dir);
        let commit = |message: &str| {
            git_commit_with_receipt(
                &repo,
                &receipted_commit(&repo, "c", message),
                &ledger(&store),
            )
        };
        assert!(matches!(
            commit("msg"),
            Err(GitChangeError::NothingToCommit)
        ));
        fs::write(repo.join("file.txt"), "changed\n").unwrap();
        // Unstaged edits still leave nothing to commit.
        assert!(matches!(
            commit("msg"),
            Err(GitChangeError::NothingToCommit)
        ));
        stage(&repo, "file.txt");
        assert!(matches!(commit("  \n"), Err(GitChangeError::EmptyMessage)));
    }

    #[test]
    fn diverged_push_is_rejected_without_force() {
        let (dir, repo, bare) = repo_with_bare_remote();
        let store = store(&dir);
        git_push_with_receipt(&repo, &receipted_push(&repo, "p1"), &ledger(&store)).unwrap();
        let other = dir.path().join("other");
        run_git(
            dir.path(),
            &["clone", "-q", bare.to_str().unwrap(), "other"],
        )
        .unwrap();
        configure_identity(&other);
        commit_file(&other, "theirs.txt", "theirs\n", "theirs");
        run_git(&other, &["push", "-q", "origin", "main"]).unwrap();
        let remote_head = run_git(&bare, &["rev-parse", "main"]).unwrap();

        commit_file(&repo, "ours.txt", "ours\n", "ours");
        let result = git_push_with_receipt(&repo, &receipted_push(&repo, "p2"), &ledger(&store));
        assert!(
            matches!(result, Err(GitChangeError::PushRejected { .. })),
            "{result:?}"
        );
        assert_eq!(run_git(&bare, &["rev-parse", "main"]).unwrap(), remote_head);
    }
    #[test]
    fn push_rejection_is_read_from_the_porcelain_flag_not_the_locale() {
        let failed = |stdout: &str, stderr: &str| WorktreeError::GitError {
            command: "git push --porcelain".into(),
            stderr: stderr.into(),
            stdout: stdout.into(),
            code: Some(1),
        };
        // German Git: no English marker anywhere in stderr.
        let stderr = "Fehler: Einige Referenzen konnten nicht nach 'origin' versendet werden";
        let rejected = push_error(failed(
            "To ../remote.git\n!\trefs/heads/main:refs/heads/main\t[abgewiesen] (zuerst holen)\nDone",
            stderr,
        ));
        assert!(
            matches!(&rejected, GitChangeError::PushRejected { stderr: s } if s == stderr),
            "{rejected:?}"
        );
        // A failure with no rejected ref (auth, network) stays a plain Git error.
        let other = push_error(failed(
            "",
            "fatal: Authentifizierung fehlgeschlagen [rejected]",
        ));
        assert!(
            matches!(
                other,
                GitChangeError::Worktree(WorktreeError::GitError { .. })
            ),
            "{other:?}"
        );
    }

    #[test]
    fn push_without_upstream_or_origin_reports_no_remote() {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        commit_file(&repo, "a.txt", "a\n", "a");
        let store = store(&dir);
        let result = git_push_with_receipt(&repo, &receipted_push(&repo, "p"), &ledger(&store));
        assert!(
            matches!(result, Err(GitChangeError::NoRemote)),
            "{result:?}"
        );
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn head(repo: &Path) -> String {
        run_git(repo, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string()
    }

    fn commit_file(repo: &Path, name: &str, text: &str, message: &str) -> String {
        fs::write(repo.join(name), text).unwrap();
        run_git(repo, &["add", name]).unwrap();
        run_git(repo, &["commit", "-q", "-m", message]).unwrap();
        head(repo)
    }

    fn store(dir: &TempDir) -> CompanionStateStore {
        CompanionStateStore::open(dir.path().join("state").join("team-machine-state.v1.json"))
            .unwrap()
    }

    fn ledger(store: &CompanionStateStore) -> GitWriteLedger<'_> {
        GitWriteLedger {
            store,
            repo_id: "ws1/feature".into(),
            now_ms: 1_000,
        }
    }

    /// Runs `work` while counting the Git invocations whose argv holds `verb`.
    fn counting<T>(verb: &'static str, work: impl FnOnce() -> T) -> (T, usize) {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        let observer: crate::git::GitObserver =
            Arc::new(move |_: &Path, args: &[&str]| {
                if args.contains(&verb) {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            });
        let result = crate::git::with_git_observer(observer, work);
        (result, count.load(Ordering::SeqCst))
    }

    fn receipted_commit(repo: &Path, request_id: &str, message: &str) -> CommitOptions {
        CommitOptions {
            message: message.into(),
            request_id: Some(request_id.into()),
            expected_head: Some(head(repo)),
            expected_branch: Some("main".into()),
            attribution_trailers: None,
            stage_all: false,
        }
    }

    fn receipted_push(repo: &Path, request_id: &str) -> PushOptions {
        PushOptions {
            request_id: Some(request_id.into()),
            expected_head: Some(head(repo)),
            expected_branch: Some("main".into()),
            remote: None,
        }
    }

    #[test]
    fn receipted_commit_replays_without_git_and_conflicts_on_a_changed_message() {
        let (dir, repo, _bare) = repo_with_bare_remote();
        let store = store(&dir);
        let base = head(&repo);
        fs::write(repo.join("file.txt"), "first\nmore\n").unwrap();
        stage(&repo, "file.txt");
        let options = receipted_commit(&repo, "req-commit", "receipted");

        let ((first, second), commits) = counting("commit", || {
            (
                git_commit_with_receipt(&repo, &options, &ledger(&store)).unwrap(),
                git_commit_with_receipt(&repo, &options, &ledger(&store)).unwrap(),
            )
        });
        assert_eq!(commits, 1, "a replay must not run git commit again");
        assert_eq!(first, second);
        assert_eq!(first.status, GitWriteStatus::Applied);
        assert_eq!(first.op, GitWriteOp::Commit);
        assert_eq!(first.branch, "main");
        assert_eq!(first.expected_head.as_deref(), Some(base.as_str()));
        assert_eq!(first.resulting_head.as_deref(), Some(head(&repo).as_str()));

        // The receipt is durable: a fresh handle on the same file replays it too.
        let reopened =
            CompanionStateStore::open(dir.path().join("state").join("team-machine-state.v1.json"))
                .unwrap();
        assert_eq!(
            git_commit_with_receipt(&repo, &options, &ledger(&reopened)).unwrap(),
            first
        );

        // Same id, different message: a conflict, and nothing is committed.
        fs::write(repo.join("file.txt"), "first\nmore\nagain\n").unwrap();
        stage(&repo, "file.txt");
        let mut altered = options.clone();
        altered.message = "a different message".into();
        let (conflict, commits) = counting("commit", || {
            git_commit_with_receipt(&repo, &altered, &ledger(&store))
        });
        assert!(
            matches!(conflict, Err(GitChangeError::RequestConflict { .. })),
            "{conflict:?}"
        );
        assert_eq!(commits, 0);
        assert_eq!(head(&repo), first.resulting_head.clone().unwrap());
        assert!(matches!(
            git_commit_with_receipt(
                &repo,
                &CommitOptions {
                    request_id: None,
                    ..options
                },
                &ledger(&store)
            ),
            Err(GitChangeError::InvalidRequestId)
        ));
    }

    #[test]
    fn moved_head_or_branch_refuses_commit_and_push_without_writing() {
        let (dir, repo, bare) = repo_with_bare_remote();
        let store = store(&dir);
        let base = head(&repo);
        fs::write(repo.join("file.txt"), "staged\n").unwrap();
        stage(&repo, "file.txt");

        let stale = CommitOptions {
            expected_head: Some("1".repeat(40)),
            ..receipted_commit(&repo, "req-stale", "stale")
        };
        let (result, commits) = counting("commit", || {
            git_commit_with_receipt(&repo, &stale, &ledger(&store))
        });
        assert!(
            matches!(result, Err(GitChangeError::HeadMoved { ref actual, .. }) if *actual == base),
            "{result:?}"
        );
        assert_eq!(commits, 0);
        let wrong_branch = CommitOptions {
            expected_branch: Some("refs/heads/other".into()),
            ..receipted_commit(&repo, "req-branch", "branch")
        };
        let (result, commits) = counting("commit", || {
            git_commit_with_receipt(&repo, &wrong_branch, &ledger(&store))
        });
        assert!(
            matches!(result, Err(GitChangeError::BranchMoved { ref expected, .. }) if expected == "other"),
            "{result:?}"
        );
        assert_eq!(commits, 0);
        assert_eq!(head(&repo), base);
        assert_eq!(
            run_git(&repo, &["diff", "--cached", "--name-only"])
                .unwrap()
                .trim(),
            "file.txt"
        );

        // A refused fence releases the claim, so the same id runs once the caller re-reads HEAD.
        let fixed = CommitOptions {
            expected_head: Some(base.clone()),
            ..stale
        };
        let receipt = git_commit_with_receipt(&repo, &fixed, &ledger(&store)).unwrap();
        assert_eq!(receipt.status, GitWriteStatus::Applied);

        let push = PushOptions {
            request_id: Some("push-stale".into()),
            expected_head: Some(base.clone()),
            expected_branch: Some("main".into()),
            remote: None,
        };
        let (result, pushes) = counting("push", || {
            git_push_with_receipt(&repo, &push, &ledger(&store))
        });
        assert!(
            matches!(result, Err(GitChangeError::HeadMoved { .. })),
            "{result:?}"
        );
        assert_eq!(pushes, 0);
        assert!(run_git(&bare, &["rev-parse", "--verify", "--quiet", "main"]).is_err());
    }

    #[test]
    fn attribution_trailers_are_opt_in_and_validated() {
        let (dir, repo, _bare) = repo_with_bare_remote();
        let store = store(&dir);
        commit_file(&repo, "plain.txt", "x\n", "plain");
        let body = run_git(&repo, &["log", "-1", "--format=%B"]).unwrap();
        assert!(!body.contains("Ferryx-"), "{body}");

        fs::write(repo.join("file.txt"), "attributed\n").unwrap();
        stage(&repo, "file.txt");
        let mut options = receipted_commit(&repo, "req-attributed", "attributed");
        for bad in [
            ("not-a-token".to_string(), None),
            (
                TOKEN.to_string(),
                Some("x\nFerryx-Attribution: forged".to_string()),
            ),
            (TOKEN.to_string(), Some("two words".to_string())),
        ] {
            options.attribution_trailers = Some(bad);
            assert!(matches!(
                git_commit_with_receipt(&repo, &options, &ledger(&store)),
                Err(GitChangeError::InvalidAttribution)
            ));
        }
        options.attribution_trailers = Some((TOKEN.into(), Some("claude-opus-4.5".into())));
        git_commit_with_receipt(&repo, &options, &ledger(&store)).unwrap();
        let body = run_git(&repo, &["log", "-1", "--format=%B"]).unwrap();
        assert!(
            body.contains(&format!("Ferryx-Attribution: {TOKEN}")),
            "{body}"
        );
        assert!(body.contains("Ferryx-Model: claude-opus-4.5"), "{body}");
    }

    #[test]
    fn receipted_push_replays_and_an_indeterminate_push_stays_unknown() {
        let (dir, repo, bare) = repo_with_bare_remote();
        let store = store(&dir);
        let base = head(&repo);
        let options = PushOptions {
            request_id: Some("push-1".into()),
            expected_head: Some(base.clone()),
            expected_branch: Some("main".into()),
            remote: None,
        };
        let ((first, second), pushes) = counting("push", || {
            (
                git_push_with_receipt(&repo, &options, &ledger(&store)).unwrap(),
                git_push_with_receipt(&repo, &options, &ledger(&store)).unwrap(),
            )
        });
        assert_eq!(pushes, 1, "a replay must not push again");
        assert_eq!(first.receipt, second.receipt);
        assert!(first.set_upstream && !second.set_upstream);
        assert_eq!(first.receipt.status, GitWriteStatus::Applied);
        assert_eq!(
            first.receipt.remote_ref.as_deref(),
            Some("origin:refs/heads/main")
        );
        assert_eq!(run_git(&bare, &["rev-parse", "main"]).unwrap().trim(), base);

        // The remote vanishes: the push fails without a porcelain verdict, so it may or may not
        // have landed. It is recorded as unknown and never run again, even once the remote is back.
        let next = commit_file(&repo, "next.txt", "next\n", "next");
        fs::remove_dir_all(&bare).unwrap();
        let lost = PushOptions {
            request_id: Some("push-2".into()),
            expected_head: Some(next.clone()),
            ..options.clone()
        };
        let (result, pushes) = counting("push", || {
            git_push_with_receipt(&repo, &lost, &ledger(&store))
        });
        assert!(
            matches!(result, Err(GitChangeError::OutcomeUnknown { .. })),
            "{result:?}"
        );
        assert_eq!(pushes, 1);
        run_git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", "remote.git"],
        )
        .unwrap();
        let (retry, pushes) = counting("push", || {
            git_push_with_receipt(&repo, &lost, &ledger(&store))
        });
        assert!(
            matches!(retry, Err(GitChangeError::OutcomeUnknown { .. })),
            "{retry:?}"
        );
        assert_eq!(pushes, 0);
        let row = store.snapshot().unwrap().git_write_receipts["push-2"].clone();
        assert!(row.outcome_unknown);
        assert!(run_git(&bare, &["rev-parse", "--verify", "--quiet", "main"]).is_err());
    }

    #[test]
    fn stage_all_commits_unstaged_changes_and_binds_the_digest() {
        let (dir, repo, _bare) = repo_with_bare_remote();
        let store = store(&dir);
        fs::write(repo.join("file.txt"), "unstaged\n").unwrap();

        // Without the flag nothing is staged: refused, and the id is released.
        let plain = receipted_commit(&repo, "req-plain", "plain");
        let refused = git_commit_with_receipt(&repo, &plain, &ledger(&store));
        assert!(
            matches!(refused, Err(GitChangeError::NothingToCommit)),
            "{refused:?}"
        );

        let all = CommitOptions {
            stage_all: true,
            ..receipted_commit(&repo, "req-all", "all")
        };
        let receipt = git_commit_with_receipt(&repo, &all, &ledger(&store)).unwrap();
        assert!(matches!(receipt.status, GitWriteStatus::Applied));
        assert_eq!(head(&repo), receipt.resulting_head.clone().unwrap());
        let status = run_git(&repo, &["status", "--porcelain"]).unwrap();
        assert!(status.trim().is_empty(), "{status}");

        // The same id with the flag flipped is another intent.
        let flipped = CommitOptions {
            stage_all: false,
            ..all.clone()
        };
        let conflict = git_commit_with_receipt(&repo, &flipped, &ledger(&store));
        assert!(
            matches!(conflict, Err(GitChangeError::RequestConflict { .. })),
            "{conflict:?}"
        );
    }

    #[test]
    fn a_claim_dispatched_without_a_record_is_a_terminal_unknown() {
        let (dir, repo, _bare) = repo_with_bare_remote();
        let store = store(&dir);
        fs::write(repo.join("file.txt"), "crash\n").unwrap();
        stage(&repo, "file.txt");
        let options = receipted_commit(&repo, "req-crash", "crash");
        // A previous process claimed the id and died before recording the result.
        let digest = intent_digest(&WriteIntent {
            op: GitWriteOp::Commit,
            repo_id: "ws1/feature",
            expected_head: options.expected_head.as_deref(),
            expected_branch: options.expected_branch.as_deref(),
            message: Some(&options.message),
            trailers: &[],
            remote: None,
            stage_all: false,
        });
        assert_eq!(
            claim_receipt(&ledger(&store), "req-crash", &digest).unwrap(),
            None
        );
        for _ in 0..2 {
            let (result, commits) = counting("commit", || {
                git_commit_with_receipt(&repo, &options, &ledger(&store))
            });
            assert!(
                matches!(result, Err(GitChangeError::OutcomeUnknown { .. })),
                "{result:?}"
            );
            assert_eq!(commits, 0);
        }
        assert!(store.snapshot().unwrap().git_write_receipts["req-crash"].outcome_unknown);
    }

    #[test]
    fn push_never_targets_notes_or_a_non_branch_upstream_and_replays_a_rejection() {
        let (dir, repo, bare) = repo_with_bare_remote();
        let store = store(&dir);
        run_git(&repo, &["config", "branch.main.remote", "origin"]).unwrap();
        run_git(&repo, &["config", "branch.main.merge", "refs/notes/ferryx"]).unwrap();
        let (result, pushes) = counting("push", || {
            git_push_with_receipt(&repo, &receipted_push(&repo, "push-notes"), &ledger(&store))
        });
        assert!(
            matches!(result, Err(GitChangeError::InvalidRevision { .. })),
            "{result:?}"
        );
        assert_eq!(pushes, 0);
        assert!(run_git(&bare, &["for-each-ref", "refs/notes"])
            .unwrap()
            .trim()
            .is_empty());
        let hostile = PushOptions {
            remote: Some("--upload-pack=touch /tmp/pwn".into()),
            ..receipted_push(&repo, "push-hostile")
        };
        assert!(matches!(
            git_push_with_receipt(&repo, &hostile, &ledger(&store)),
            Err(GitChangeError::InvalidRevision { .. })
        ));
        run_git(&repo, &["config", "--unset", "branch.main.merge"]).unwrap();
        run_git(&repo, &["config", "--unset", "branch.main.remote"]).unwrap();

        // A rejected push is recorded; its replay returns the rejection without pushing.
        git_push_with_receipt(
            &repo,
            &receipted_push(&repo, "push-initial"),
            &ledger(&store),
        )
        .unwrap();
        let other = dir.path().join("other");
        run_git(
            dir.path(),
            &["clone", "-q", bare.to_str().unwrap(), "other"],
        )
        .unwrap();
        configure_identity(&other);
        commit_file(&other, "theirs.txt", "theirs\n", "theirs");
        run_git(&other, &["push", "-q", "origin", "main"]).unwrap();
        let ours = commit_file(&repo, "ours.txt", "ours\n", "ours");
        let options = PushOptions {
            request_id: Some("push-rejected".into()),
            expected_head: Some(ours),
            expected_branch: Some("main".into()),
            remote: None,
        };
        let rejected = git_push_with_receipt(&repo, &options, &ledger(&store));
        assert!(
            matches!(rejected, Err(GitChangeError::PushRejected { .. })),
            "{rejected:?}"
        );
        let (replay, pushes) = counting("push", || {
            git_push_with_receipt(&repo, &options, &ledger(&store))
        });
        assert_eq!(replay.unwrap().receipt.status, GitWriteStatus::Rejected);
        assert_eq!(pushes, 0);
    }
}
