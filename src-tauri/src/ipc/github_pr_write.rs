//! Confirmation-bound GitHub pull-request writes: `gh pr create` and `gh pr merge --squash`.
//!
//! `ipc/github_pr.rs` stays read only; every write lives here. Each write is:
//!
//! * addressed by an opaque `(workspace_id, slug)` pair, never a filesystem path;
//! * bound to a [`WriteConfirmation`] whose `confirmation_digest` is the SHA-256 of its canonical
//!   fields, checked against the worktree's `HEAD` before anything runs;
//! * refused outright for [`CallerOrigin::HubAutonomous`]: hub autonomy may never create, merge or
//!   land, and a phone caller needs a durable approval receipt for exactly this digest, because
//!   `Effect::VcsProtected` never admits a class precedent;
//! * one fixed argument array ([`gh_pr_create_args`], [`gh_pr_merge_squash_args`]) whose effect
//!   class is re-checked against `ferryx_hub::effect` before `gh` is spawned;
//! * receipted in `CompanionState::git_write_receipts`: the same `request_id` and intent replays
//!   the stored receipt, another intent is `REQUEST_CONFLICT`, and a write that may or may not have
//!   reached GitHub is a terminal `OPERATION_OUTCOME_UNKNOWN` that is never run again.
//!
//! The isolated Land service (`worktree::land`) shares the confirmation, the caller rules and the
//! receipt ledger, and its Tauri command lives here beside the other remote writes.

use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::ipc::github_pr::{plan_pr, run_gh, validate_branch, GhOutcome};
use crate::ipc::run_blocking;
use crate::ipc::worktree::{GIT_BRANCH_MOVED, GIT_HEAD_MOVED};
use crate::remote::companion_state::{
    CompanionStateError, CompanionStateStore, GitWriteReceiptRecord,
};
use crate::remote::machine_protocol::GitWriteStatus;
use crate::worktree::git::run_git;
#[cfg(feature = "desktop")]
use crate::worktree::land::LandIo;
use crate::worktree::land::{land, LandRequest, LandResult, SilentLandIo};
use crate::worktree::{WorkspaceRegistry, WorktreeIdentity, WorktreeManager};
use ferryx_hub::effect::Effect;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
#[cfg(feature = "desktop")]
use tauri::{AppHandle, Emitter, Runtime, State};

/// Wire code: a hub-autonomous caller asked for a create, merge or Land.
pub const AUTONOMOUS_MERGE_FORBIDDEN: &str = "AUTONOMOUS_MERGE_FORBIDDEN";
/// Wire code: the confirmation digest does not match its canonical fields.
pub const CONFIRMATION_DIGEST_MISMATCH: &str = "CONFIRMATION_DIGEST_MISMATCH";
/// Wire code: a phone caller's approval receipt does not approve this exact confirmation.
pub const APPROVAL_RECEIPT_INVALID: &str = "APPROVAL_RECEIPT_INVALID";
/// Wire code: no `gh` executable could be found or started.
pub const GH_TOOL_MISSING: &str = "GH_TOOL_MISSING";
/// Wire code: `gh` is installed but not signed in.
pub const GH_UNAUTHENTICATED: &str = "GH_UNAUTHENTICATED";
/// Wire code: this process is still running the same write; retry once it settles.
pub const REQUEST_IN_PROGRESS: &str = "REQUEST_IN_PROGRESS";

/// Domain separator of the canonical confirmation fields.
const CONFIRMATION_DOMAIN: &str = "ferryx.write-confirmation.v1";
/// Wall-clock ceiling for one `gh` write. Past it the outcome is unknown, never retried.
const PR_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const PR_WRITE_MAX_STDOUT_BYTES: usize = 64 * 1024;
const PR_TITLE_MAX_CHARS: usize = 256;
const PR_BODY_MAX_BYTES: usize = 64 * 1024;
const REQUEST_ID_MAX_CHARS: usize = 128;

/// The write a confirmation authorizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WriteAction {
    PrCreate,
    PrMergeSquash,
    Land,
}

impl WriteAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrCreate => "prCreate",
            Self::PrMergeSquash => "prMergeSquash",
            Self::Land => "land",
        }
    }
}

/// What the person confirmed. `confirmation_digest` must equal [`confirmation_digest`] of the
/// other fields, so a confirmation cannot be replayed onto another branch, head, PR or action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteConfirmation {
    pub repo_id: String,
    pub head_branch: String,
    pub base_branch: String,
    pub expected_head_sha: String,
    pub action: WriteAction,
    pub request_id: String,
    /// The pull request a squash merge targets; absent for every other action.
    #[serde(default)]
    pub pr_number: Option<u64>,
    pub confirmation_digest: String,
}

impl WriteConfirmation {
    /// The digest these fields must carry.
    pub fn canonical_digest(&self) -> String {
        confirmation_digest(
            self.action,
            &self.repo_id,
            &self.head_branch,
            &self.base_branch,
            &self.expected_head_sha,
            &self.request_id,
            self.pr_number,
        )
    }
}

/// SHA-256 (lowercase hex) of the canonical confirmation fields: a JSON array, so no field can
/// bleed into the next.
pub fn confirmation_digest(
    action: WriteAction,
    repo_id: &str,
    head_branch: &str,
    base_branch: &str,
    expected_head_sha: &str,
    request_id: &str,
    pr_number: Option<u64>,
) -> String {
    let canonical = serde_json::json!([
        CONFIRMATION_DOMAIN,
        action.as_str(),
        repo_id,
        head_branch,
        base_branch,
        expected_head_sha,
        request_id,
        pr_number,
    ]);
    sha256_hex(canonical.to_string().as_bytes())
}

/// Who is asking for the write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerOrigin {
    /// The person at this desktop, confirming in the app.
    Desktop,
    /// The paired phone, carrying the durable approval it obtained for this exact confirmation.
    PhoneE2e { approval_receipt_id: String },
    /// Hub autonomy. Always refused: it may never create, merge or land.
    HubAutonomous,
}

/// The durable approval ledger a phone write is checked against (wired by the remote gateway).
pub trait ApprovalLedger: Send + Sync {
    /// Whether `approval_receipt_id` is a recorded owner approval of exactly `confirmation_digest`.
    fn approves(&self, approval_receipt_id: &str, confirmation_digest: &str) -> bool;
}

/// The caller of one write and, for a phone caller, the ledger its approval is checked against.
#[derive(Clone, Copy)]
pub struct WriteCaller<'a> {
    pub origin: &'a CallerOrigin,
    pub approvals: Option<&'a dyn ApprovalLedger>,
}

fn coded(code: &str, message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::Custom(code.to_string()), message)
}

fn invalid(reason: &str, message: &str) -> IpcError {
    IpcError::new(IpcErrorCode::InvalidArgument, message)
        .with_details(serde_json::json!({ "reason": reason }))
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_request_id(value: &str) -> Result<(), IpcError> {
    if value.is_empty()
        || value.chars().count() > REQUEST_ID_MAX_CHARS
        || !value.chars().all(|ch| ch.is_ascii_graphic())
    {
        return Err(invalid(
            "invalid_request_id",
            "A request id of 1-128 printable characters is required.",
        ));
    }
    Ok(())
}

fn validated_branch(value: &str) -> Result<(), IpcError> {
    if validate_branch(value)? != value {
        return Err(invalid(
            "invalid_branch",
            "The branch is not a usable Git branch name.",
        ));
    }
    Ok(())
}

/// Checks the caller, the confirmation's shape and its digest. Runs before any receipt is opened
/// or any process is spawned, so a refused caller leaves no trace.
pub fn authorize_write(
    origin: &CallerOrigin,
    approvals: Option<&dyn ApprovalLedger>,
    confirmation: &WriteConfirmation,
    action: WriteAction,
    repo_id: &str,
) -> Result<(), IpcError> {
    if *origin == CallerOrigin::HubAutonomous {
        return Err(coded(
            AUTONOMOUS_MERGE_FORBIDDEN,
            "Hub autonomy may never create, merge, or land; a person must confirm this write.",
        ));
    }
    if confirmation.action != action {
        return Err(invalid(
            "action_mismatch",
            "The confirmation is for a different action.",
        ));
    }
    if confirmation.repo_id != repo_id {
        return Err(invalid(
            "repo_mismatch",
            "The confirmation is for a different checkout.",
        ));
    }
    validated_branch(&confirmation.head_branch)?;
    validated_branch(&confirmation.base_branch)?;
    if confirmation.head_branch == confirmation.base_branch {
        return Err(invalid(
            "same_branch",
            "The head and base branch must differ.",
        ));
    }
    if !is_object_id(&confirmation.expected_head_sha) {
        return Err(invalid(
            "invalid_head",
            "The expected head must be a full lowercase commit id.",
        ));
    }
    validate_request_id(&confirmation.request_id)?;
    match (action, confirmation.pr_number) {
        (WriteAction::PrMergeSquash, Some(number)) if number > 0 => {}
        (WriteAction::PrMergeSquash, _) => {
            return Err(invalid(
                "invalid_pr_number",
                "A squash merge needs the pull request number.",
            ))
        }
        (_, Some(_)) => {
            return Err(invalid(
                "unexpected_pr_number",
                "Only a squash merge names a pull request.",
            ))
        }
        (_, None) => {}
    }
    let digest = confirmation.canonical_digest();
    if confirmation.confirmation_digest != digest {
        return Err(coded(
            CONFIRMATION_DIGEST_MISMATCH,
            "The confirmation does not match what was confirmed. Confirm the write again.",
        ));
    }
    if let CallerOrigin::PhoneE2e {
        approval_receipt_id,
    } = origin
    {
        let approved =
            approvals.is_some_and(|ledger| ledger.approves(approval_receipt_id, &digest));
        if !approved {
            return Err(coded(
                APPROVAL_RECEIPT_INVALID,
                "This write needs the owner's approval of exactly this confirmation.",
            ));
        }
    }
    Ok(())
}

/// Refuses the write unless the checkout is still on the confirmed branch at the confirmed head.
/// `read_git` runs one read-only git command in the target worktree and returns its stdout.
pub(crate) fn check_head_fence(
    confirmation: &WriteConfirmation,
    read_git: impl Fn(&[&str]) -> Result<String, IpcError>,
) -> Result<(), IpcError> {
    let head = read_git(&["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_string();
    if head != confirmation.expected_head_sha {
        return Err(
            coded(GIT_HEAD_MOVED, "HEAD moved since the write was confirmed.").with_details(
                serde_json::json!({ "expected": confirmation.expected_head_sha, "actual": head }),
            ),
        );
    }
    let branch = read_git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
        .map(|branch| branch.trim().to_string())
        .unwrap_or_default();
    if branch != confirmation.head_branch {
        return Err(coded(
            GIT_BRANCH_MOVED,
            "The confirmed branch is no longer checked out.",
        )
        .with_details(
            serde_json::json!({ "expected": confirmation.head_branch, "actual": branch }),
        ));
    }
    Ok(())
}

/// Where write receipts are kept, the opaque checkout id they are fenced to (never a path) and
/// the clock they are stamped with.
pub struct WriteLedger<'a> {
    pub store: &'a CompanionStateStore,
    pub repo_id: String,
    pub now_ms: u64,
}

/// What a receipt row stores in its `worktree_id` string slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LedgerPayload {
    action: WriteAction,
    repo_id: String,
    digest: String,
    /// The process that dispatched the write. A pending row from another process is a crash
    /// leftover; one from this process is a write that is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_instance_id: Option<String>,
    #[serde(default)]
    outcome: Option<serde_json::Value>,
}

enum Claimed {
    Fresh,
    Replay(serde_json::Value),
    Conflict,
    InProgress,
    Unknown,
}

/// A random id of this process, stamped on every claim it dispatches.
fn owner_instance_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// Rows are keyed by action so these receipts never share a key with a commit or push receipt.
fn ledger_key(action: WriteAction, request_id: &str) -> String {
    format!("{}:{request_id}", action.as_str())
}

fn payload_of(row: &GitWriteReceiptRecord) -> Result<LedgerPayload, CompanionStateError> {
    serde_json::from_str(&row.worktree_id).map_err(|_| CompanionStateError::Corrupt)
}

fn store_failure(error: CompanionStateError) -> IpcError {
    IpcError::new(
        IpcErrorCode::InternalError,
        format!("The write receipt store failed: {error}"),
    )
}

/// The terminal answer for a write that may or may not have happened.
pub(crate) fn outcome_unknown(request_id: &str) -> IpcError {
    IpcError::new(
        IpcErrorCode::OperationOutcomeUnknown,
        "The outcome of this write is unknown and it is never run again. Re-read the branch or pull request before deciding.",
    )
    .with_details(serde_json::json!({ "requestId": request_id }))
}

/// `open -> claim`: returns the stored outcome of a completed replay, or `None` when this call
/// now owns the write. A dispatched-but-unrecorded row of this process is still running and is
/// `REQUEST_IN_PROGRESS`; one left by another process becomes a terminal unknown.
pub(crate) fn claim_write(
    ledger: &WriteLedger<'_>,
    action: WriteAction,
    request_id: &str,
    digest: &str,
) -> Result<Option<serde_json::Value>, IpcError> {
    let key = ledger_key(action, request_id);
    let claimed = ledger
        .store
        .update(ledger.now_ms, |state| {
            if let Some(row) = state.git_write_receipts.get_mut(&key) {
                let payload = payload_of(row)?;
                if payload.digest != digest
                    || payload.repo_id != ledger.repo_id
                    || payload.action != action
                {
                    return Ok(Claimed::Conflict);
                }
                if !row.outcome_unknown {
                    if row.completed_at_ms.is_none()
                        && payload.outcome.is_none()
                        && payload.owner_instance_id.as_deref() == Some(owner_instance_id())
                    {
                        return Ok(Claimed::InProgress);
                    }
                    if let (Some(_), Some(outcome)) = (row.completed_at_ms, payload.outcome) {
                        return Ok(Claimed::Replay(outcome));
                    }
                    row.outcome_unknown = true;
                    row.completed_at_ms.get_or_insert(ledger.now_ms);
                    row.revision += 1;
                }
                return Ok(Claimed::Unknown);
            }
            let payload = LedgerPayload {
                action,
                repo_id: ledger.repo_id.clone(),
                digest: digest.to_string(),
                owner_instance_id: Some(owner_instance_id().to_string()),
                outcome: None,
            };
            state.git_write_receipts.insert(
                key.clone(),
                GitWriteReceiptRecord {
                    request_id: key.clone(),
                    worktree_id: serde_json::to_string(&payload)
                        .map_err(|_| CompanionStateError::Corrupt)?,
                    completed_at_ms: None,
                    outcome_unknown: false,
                    revision: 1,
                },
            );
            Ok(Claimed::Fresh)
        })
        .map_err(store_failure)?;
    match claimed {
        Claimed::Fresh => Ok(None),
        Claimed::Replay(outcome) => Ok(Some(outcome)),
        Claimed::Conflict => Err(IpcError::new(
            IpcErrorCode::RequestConflict,
            "This request id was already used for a different write.",
        )
        .with_details(serde_json::json!({ "requestId": request_id }))),
        Claimed::InProgress => Err(coded(
            REQUEST_IN_PROGRESS,
            "This write is still running. Retry once it settles to read its receipt.",
        )
        .with_details(serde_json::json!({ "requestId": request_id }))),
        Claimed::Unknown => Err(outcome_unknown(request_id)),
    }
}

/// Drops a claim whose write provably did not happen, so the same request id may run again.
pub(crate) fn release_write(ledger: &WriteLedger<'_>, action: WriteAction, request_id: &str) {
    let key = ledger_key(action, request_id);
    let released = ledger.store.update(ledger.now_ms, |state| {
        let pending = state.git_write_receipts.get(&key).is_some_and(|row| {
            !row.outcome_unknown
                && row.completed_at_ms.is_none()
                && payload_of(row).is_ok_and(|payload| payload.outcome.is_none())
        });
        if pending {
            state.git_write_receipts.remove(&key);
        }
        Ok(())
    });
    if let Err(error) = released {
        tracing::warn!(%error, request_id, "write claim was not released; a retry reports an unknown outcome");
    }
}

/// `record`: stores the end of a claimed write. `unknown` marks it terminal. A write that cannot
/// be recorded is reported as unknown, which is also what the row says on the next retry.
pub(crate) fn record_write(
    ledger: &WriteLedger<'_>,
    action: WriteAction,
    request_id: &str,
    outcome: &impl Serialize,
    unknown: bool,
) -> Result<(), IpcError> {
    let key = ledger_key(action, request_id);
    let value = serde_json::to_value(outcome).map_err(|_| outcome_unknown(request_id))?;
    ledger
        .store
        .update(ledger.now_ms, |state| {
            let row = state
                .git_write_receipts
                .get_mut(&key)
                .ok_or(CompanionStateError::Corrupt)?;
            let mut payload = payload_of(row)?;
            payload.outcome = Some(value);
            row.worktree_id =
                serde_json::to_string(&payload).map_err(|_| CompanionStateError::Corrupt)?;
            row.completed_at_ms = Some(ledger.now_ms);
            row.outcome_unknown |= unknown;
            row.revision += 1;
            Ok(())
        })
        .map_err(|error| {
            tracing::warn!(%error, request_id, "write receipt was not recorded");
            outcome_unknown(request_id)
        })
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The one `gh pr create` argv. Every element is a constant, a validated branch, the canonical
/// `owner/repository` of the checkout's GitHub origin, the validated title, or the path of the
/// private temp file holding the body. `--repo` pins the repository, because `gh` is not started
/// inside the checkout, and names the `github.com` host so an inherited `GH_HOST` cannot redirect
/// the write.
pub fn gh_pr_create_args(
    repository: &str,
    head: &str,
    base: &str,
    title: &str,
    body_file: &Path,
) -> Vec<String> {
    vec![
        "pr".to_string(),
        "create".to_string(),
        "--repo".to_string(),
        format!("github.com/{repository}"),
        "--head".to_string(),
        head.to_string(),
        "--base".to_string(),
        base.to_string(),
        "--title".to_string(),
        title.to_string(),
        "--body-file".to_string(),
        body_file.to_string_lossy().into_owned(),
    ]
}

/// The one `gh pr merge` argv: a squash merge that GitHub refuses unless the PR head is still the
/// confirmed commit.
pub fn gh_pr_merge_squash_args(
    repository: &str,
    pr_number: u64,
    expected_head_sha: &str,
) -> Vec<String> {
    vec![
        "pr".to_string(),
        "merge".to_string(),
        pr_number.to_string(),
        "--repo".to_string(),
        format!("github.com/{repository}"),
        "--squash".to_string(),
        "--match-head-commit".to_string(),
        expected_head_sha.to_string(),
    ]
}

/// The effect class the hub gate assigns to `gh <args>`.
fn gh_effect(args: &[String]) -> Effect {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push("gh".to_string());
    argv.extend_from_slice(args);
    ferryx_hub::effect::classify_argv(&argv, None).effect
}

fn require_effect(args: &[String], expected: Effect) -> Result<(), IpcError> {
    let effect = gh_effect(args);
    if effect != expected {
        return Err(IpcError::internal(format!(
            "the gh write classified as {effect:?}, not {expected:?}; refusing to run it"
        )));
    }
    Ok(())
}

fn validate_title(raw: &str) -> Result<String, IpcError> {
    let title = raw.trim();
    if title.is_empty()
        || title.chars().count() > PR_TITLE_MAX_CHARS
        || title.starts_with('-')
        || title.chars().any(char::is_control)
    {
        return Err(invalid(
            "invalid_title",
            "The pull request title must be 1-256 characters on one line and must not start with '-'.",
        ));
    }
    Ok(title.to_string())
}

/// Clean UTF-8 for the body file: CRLF becomes LF and control characters other than newline and
/// tab are dropped, so no terminal escape reaches GitHub.
fn clean_body(raw: &str) -> Result<String, IpcError> {
    if raw.len() > PR_BODY_MAX_BYTES {
        return Err(invalid(
            "body_too_large",
            "The pull request body is larger than 64 KiB.",
        ));
    }
    let mut body = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    body.push('\n');
                }
            }
            '\n' | '\t' => body.push(ch),
            ch if ch.is_control() => {}
            ch => body.push(ch),
        }
    }
    Ok(body)
}

/// A private (`0600` on Unix) temp file holding the body; removed when dropped.
fn body_file(body: &str) -> Result<tempfile::NamedTempFile, IpcError> {
    let io_error = |error: std::io::Error| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("could not write the pull request body: {}", error.kind()),
        )
    };
    let mut file = tempfile::Builder::new()
        .prefix("ferryx-pr-body-")
        .suffix(".md")
        .tempfile()
        .map_err(io_error)?;
    file.write_all(body.as_bytes()).map_err(io_error)?;
    file.flush().map_err(io_error)?;
    Ok(file)
}

/// A receipted pull-request write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubPrWriteReceipt {
    pub request_id: String,
    pub action: WriteAction,
    pub repo_id: String,
    /// Canonical `owner/repository` the write went to.
    pub repository: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub head_branch: String,
    pub base_branch: String,
    pub expected_head_sha: String,
    pub status: GitWriteStatus,
    pub recorded_at_ms: u64,
}

/// How a failed `gh` write ended.
enum GhFailure {
    /// `gh` refused before reaching GitHub, or GitHub answered with a definite refusal.
    NotWritten(IpcError),
    /// The request may have reached GitHub.
    Unknown,
}

/// Sorts a `run_gh` failure. Only answers that prove nothing was written release the claim:
/// no `gh`, a signed-out `gh`, a 404 or a rate limit. A timeout, an oversized or unreadable answer,
/// or any other failure may have written, so it is unknown.
fn classify_gh_write_failure(error: IpcError) -> GhFailure {
    match error.code {
        IpcErrorCode::CliExecutableNotFound => {
            GhFailure::NotWritten(coded(GH_TOOL_MISSING, error.message))
        }
        IpcErrorCode::Unauthorized => {
            GhFailure::NotWritten(coded(GH_UNAUTHENTICATED, error.message))
        }
        IpcErrorCode::NotFound | IpcErrorCode::RateLimited => GhFailure::NotWritten(error),
        _ => GhFailure::Unknown,
    }
}

/// The number of the PR `gh pr create` printed, provided its URL belongs to `repository`.
fn created_pr_number(stdout: &str, repository: &str) -> Option<(u64, String)> {
    let url = stdout
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with("https://"))?;
    let rest = url.strip_prefix("https://github.com/")?;
    let (repo, number) = rest.rsplit_once("/pull/")?;
    if !repo.eq_ignore_ascii_case(repository) {
        return None;
    }
    Some((number.parse().ok()?, url.to_string()))
}

/// What one PR write runs, after the shared checks.
enum PrWrite<'a> {
    Create { title: &'a str, body: &'a str },
    MergeSquash,
}

/// The resolved `gh`, the fixed argv and the body file that must outlive the write.
struct PreparedWrite {
    program: PathBuf,
    args: Vec<String>,
    body: Option<tempfile::NamedTempFile>,
}

/// Everything between the receipt claim and the spawn: the head fence, the `gh` lookup, the body
/// file and the argv whose effect class is re-checked. Any error here means nothing was written.
fn prepare_pr_write(
    worktree: &Path,
    program: impl FnOnce() -> Result<PathBuf, IpcError>,
    confirmation: &WriteConfirmation,
    repository: &str,
    content: Option<&(String, String)>,
) -> Result<PreparedWrite, IpcError> {
    check_head_fence(confirmation, |args| {
        run_git(worktree, args).map_err(IpcError::from)
    })?;
    let program = program().map_err(|error| match classify_gh_write_failure(error) {
        GhFailure::NotWritten(error) => error,
        GhFailure::Unknown => coded(GH_TOOL_MISSING, "The GitHub CLI (gh) could not be started."),
    })?;
    let Some((title, body)) = content else {
        let args = gh_pr_merge_squash_args(
            repository,
            confirmation.pr_number.unwrap_or_default(),
            &confirmation.expected_head_sha,
        );
        require_effect(&args, Effect::VcsProtected)?;
        return Ok(PreparedWrite {
            program,
            args,
            body: None,
        });
    };
    let file = body_file(body)?;
    let args = gh_pr_create_args(
        repository,
        &confirmation.head_branch,
        &confirmation.base_branch,
        title,
        file.path(),
    );
    require_effect(&args, Effect::VcsRemote)?;
    Ok(PreparedWrite {
        program,
        args,
        body: Some(file),
    })
}

/// The shared PR write flow: authorize, resolve the GitHub repository, claim the receipt, fence the
/// head, run the fixed argv, and record or release.
fn run_pr_write(
    worktree: &Path,
    program: impl FnOnce() -> Result<PathBuf, IpcError>,
    caller: WriteCaller<'_>,
    confirmation: &WriteConfirmation,
    write: PrWrite<'_>,
    ledger: &WriteLedger<'_>,
) -> Result<GitHubPrWriteReceipt, IpcError> {
    let action = match write {
        PrWrite::Create { .. } => WriteAction::PrCreate,
        PrWrite::MergeSquash => WriteAction::PrMergeSquash,
    };
    authorize_write(
        caller.origin,
        caller.approvals,
        confirmation,
        action,
        &ledger.repo_id,
    )?;
    let content = match write {
        PrWrite::Create { title, body } => Some((validate_title(title)?, clean_body(body)?)),
        PrWrite::MergeSquash => None,
    };
    let repository = plan_pr(worktree, Some(&confirmation.head_branch))?
        .repository
        .full_name();
    let digest = sha256_hex(
        serde_json::json!([confirmation.confirmation_digest, repository, content])
            .to_string()
            .as_bytes(),
    );
    let request_id = confirmation.request_id.as_str();
    if let Some(stored) = claim_write(ledger, action, request_id, &digest)? {
        return serde_json::from_value(stored).map_err(|_| outcome_unknown(request_id));
    }
    let prepared = prepare_pr_write(
        worktree,
        program,
        confirmation,
        &repository,
        content.as_ref(),
    );
    let PreparedWrite {
        program,
        args,
        body,
    } = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            release_write(ledger, action, request_id);
            return Err(error);
        }
    };
    let receipt = |status: GitWriteStatus, pr_number: Option<u64>, url: Option<String>| {
        GitHubPrWriteReceipt {
            request_id: request_id.to_string(),
            action,
            repo_id: ledger.repo_id.clone(),
            repository: repository.clone(),
            pr_number,
            url,
            head_branch: confirmation.head_branch.clone(),
            base_branch: confirmation.base_branch.clone(),
            expected_head_sha: confirmation.expected_head_sha.clone(),
            status,
            recorded_at_ms: ledger.now_ms,
        }
    };
    let outcome = run_gh(&program, &args, PR_WRITE_TIMEOUT, PR_WRITE_MAX_STDOUT_BYTES);
    drop(body);
    let unknown = |pr_number: Option<u64>| -> Result<GitHubPrWriteReceipt, IpcError> {
        record_write(
            ledger,
            action,
            request_id,
            &receipt(GitWriteStatus::Unknown, pr_number, None),
            true,
        )?;
        Err(outcome_unknown(request_id))
    };
    match outcome {
        Ok(GhOutcome::Stdout(stdout)) => {
            let applied = match action {
                WriteAction::PrCreate => match created_pr_number(&stdout, &repository) {
                    Some((number, url)) => {
                        receipt(GitWriteStatus::Applied, Some(number), Some(url))
                    }
                    // gh reported success but not a PR of this repository: it may have created one.
                    None => return unknown(None),
                },
                _ => receipt(GitWriteStatus::Applied, confirmation.pr_number, None),
            };
            record_write(ledger, action, request_id, &applied, false)?;
            Ok(applied)
        }
        Ok(GhOutcome::NoPullRequest) => unknown(confirmation.pr_number),
        Err(error) => match classify_gh_write_failure(error) {
            GhFailure::NotWritten(error) => {
                release_write(ledger, action, request_id);
                Err(error)
            }
            GhFailure::Unknown => unknown(confirmation.pr_number),
        },
    }
}

/// Opens a pull request from the confirmed head branch into the confirmed base branch.
pub fn create_pull_request(
    worktree: &Path,
    program: impl FnOnce() -> Result<PathBuf, IpcError>,
    caller: WriteCaller<'_>,
    confirmation: &WriteConfirmation,
    title: &str,
    body: &str,
    ledger: &WriteLedger<'_>,
) -> Result<GitHubPrWriteReceipt, IpcError> {
    run_pr_write(
        worktree,
        program,
        caller,
        confirmation,
        PrWrite::Create { title, body },
        ledger,
    )
}

/// Squash-merges the confirmed pull request, only while its head is still the confirmed commit.
pub fn merge_pull_request_squash(
    worktree: &Path,
    program: impl FnOnce() -> Result<PathBuf, IpcError>,
    caller: WriteCaller<'_>,
    confirmation: &WriteConfirmation,
    ledger: &WriteLedger<'_>,
) -> Result<GitHubPrWriteReceipt, IpcError> {
    run_pr_write(
        worktree,
        program,
        caller,
        confirmation,
        PrWrite::MergeSquash,
        ledger,
    )
}

/// The opaque checkout id receipts are fenced to, spelled like `ipc::worktree`'s remote writes
/// (`<workspace>/<ws_id>/<slug>`, where a remote worktree's `ws_id` is the workspace id).
pub fn write_repo_id(workspace_id: &str, slug: &str) -> String {
    format!("{workspace_id}/{workspace_id}/{slug}")
}

/// Resolves `(workspace_id, slug)` to its manager and jailed canonical worktree path.
fn resolve_target(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
    slug: &str,
) -> Result<(WorktreeManager, PathBuf), IpcError> {
    let identity = WorktreeIdentity {
        ws_id: workspace_id.to_string(),
        slug: slug.to_string(),
    };
    let (manager, worktree) = registry
        .resolve_worktree(workspace_id, &identity)
        .map_err(IpcError::from)?;
    let path = manager
        .canonical_allowed_path(&worktree.path)
        .map_err(IpcError::from)?;
    Ok((manager, path))
}

/// The managed worktree directory of the repository: the same volume as its object store.
fn managed_root(manager: &WorktreeManager) -> PathBuf {
    manager.repo_root().join(manager.layout().worktree_dir)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The companion state file beside the rest of this machine's Ferryx data.
#[cfg(feature = "desktop")]
fn open_store() -> Result<CompanionStateStore, IpcError> {
    let data = crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key)).ok_or_else(
        || {
            IpcError::new(
                IpcErrorCode::InternalError,
                "There is no Ferryx data directory.",
            )
        },
    )?;
    CompanionStateStore::open(crate::attribution::companion_state_path(&data))
        .map_err(store_failure)
}

/// `cmd_github_pr_create` request. Never carries a path.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitHubPrCreateRequest {
    pub workspace_id: String,
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub confirmation: WriteConfirmation,
}

/// `cmd_github_pr_merge` request. The PR number travels inside the confirmation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitHubPrMergeRequest {
    pub workspace_id: String,
    pub slug: String,
    pub confirmation: WriteConfirmation,
}

/// `cmd_worktree_land` request. `check_command` is the optional single-line landing check run
/// inside the temporary clone; only the desktop owner can supply it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeLandRequest {
    pub workspace_id: String,
    pub slug: String,
    pub confirmation: WriteConfirmation,
    #[serde(default)]
    pub check_command: Option<String>,
}

/// The phone's create request: the gateway supplies the workspace and slug from its route.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemotePrCreateRequest {
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub confirmation: WriteConfirmation,
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_github_pr_create(
    registry: State<'_, WorkspaceRegistry>,
    request: GitHubPrCreateRequest,
) -> Result<GitHubPrWriteReceipt, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || {
        let (_, path) = resolve_target(&registry, &request.workspace_id, &request.slug)?;
        let store = open_store()?;
        let ledger = WriteLedger {
            store: &store,
            repo_id: write_repo_id(&request.workspace_id, &request.slug),
            now_ms: now_ms(),
        };
        create_pull_request(
            &path,
            crate::ipc::github_pr::resolve_gh_program,
            WriteCaller {
                origin: &CallerOrigin::Desktop,
                approvals: None,
            },
            &request.confirmation,
            &request.title,
            &request.body,
            &ledger,
        )
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_github_pr_merge(
    registry: State<'_, WorkspaceRegistry>,
    request: GitHubPrMergeRequest,
) -> Result<GitHubPrWriteReceipt, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || {
        let (_, path) = resolve_target(&registry, &request.workspace_id, &request.slug)?;
        let store = open_store()?;
        let ledger = WriteLedger {
            store: &store,
            repo_id: write_repo_id(&request.workspace_id, &request.slug),
            now_ms: now_ms(),
        };
        merge_pull_request_squash(
            &path,
            crate::ipc::github_pr::resolve_gh_program,
            WriteCaller {
                origin: &CallerOrigin::Desktop,
                approvals: None,
            },
            &request.confirmation,
            &ledger,
        )
    })
    .await
}

/// Progress of one Land, as emitted on `WORKTREE_LAND_PROGRESS_EVENT`.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorktreeLandProgressPayload {
    workspace_id: String,
    slug: String,
    #[serde(flatten)]
    progress: crate::worktree::land::LandProgress,
}

#[cfg(feature = "desktop")]
struct EmitLandIo<R: Runtime> {
    app: AppHandle<R>,
    workspace_id: String,
    slug: String,
}

#[cfg(feature = "desktop")]
impl<R: Runtime> LandIo for EmitLandIo<R> {
    fn progress(&self, progress: &crate::worktree::land::LandProgress) {
        let payload = WorktreeLandProgressPayload {
            workspace_id: self.workspace_id.clone(),
            slug: self.slug.clone(),
            progress: progress.clone(),
        };
        if let Err(error) = self
            .app
            .emit(crate::worktree::land::WORKTREE_LAND_PROGRESS_EVENT, payload)
        {
            tracing::warn!(%error, "land progress emit failed; the land itself continues");
        }
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_land<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeLandRequest,
) -> Result<LandResult, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || {
        let (manager, path) = resolve_target(&registry, &request.workspace_id, &request.slug)?;
        let store = open_store()?;
        let ledger = WriteLedger {
            store: &store,
            repo_id: write_repo_id(&request.workspace_id, &request.slug),
            now_ms: now_ms(),
        };
        let io = EmitLandIo {
            app,
            workspace_id: request.workspace_id.clone(),
            slug: request.slug.clone(),
        };
        let root = managed_root(&manager);
        land(
            &LandRequest {
                worktree: &path,
                managed_root: &root,
                confirmation: &request.confirmation,
                origin: &CallerOrigin::Desktop,
                approvals: None,
                check_command: request.check_command.as_deref(),
            },
            &ledger,
            &io,
        )
    })
    .await
}

/// Phone pull-request creation (mounted by todo 39). Never takes a path; the caller's origin and
/// approval ledger decide whether it may run at all.
pub(crate) async fn github_pr_create_for_remote(
    registry: WorkspaceRegistry,
    store: Arc<CompanionStateStore>,
    approvals: Arc<dyn ApprovalLedger>,
    origin: CallerOrigin,
    workspace_id: String,
    slug: String,
    request: RemotePrCreateRequest,
) -> Result<GitHubPrWriteReceipt, IpcError> {
    run_blocking(move || {
        let (_, path) = resolve_target(&registry, &workspace_id, &slug)?;
        let ledger = WriteLedger {
            store: &store,
            repo_id: write_repo_id(&workspace_id, &slug),
            now_ms: now_ms(),
        };
        create_pull_request(
            &path,
            crate::ipc::github_pr::resolve_gh_program,
            WriteCaller {
                origin: &origin,
                approvals: Some(approvals.as_ref()),
            },
            &request.confirmation,
            &request.title,
            &request.body,
            &ledger,
        )
    })
    .await
}

/// Phone squash merge (mounted by todo 39). `VcsProtected`: a per-request approval, never a
/// class precedent.
pub(crate) async fn github_pr_merge_for_remote(
    registry: WorkspaceRegistry,
    store: Arc<CompanionStateStore>,
    approvals: Arc<dyn ApprovalLedger>,
    origin: CallerOrigin,
    workspace_id: String,
    slug: String,
    confirmation: WriteConfirmation,
) -> Result<GitHubPrWriteReceipt, IpcError> {
    run_blocking(move || {
        let (_, path) = resolve_target(&registry, &workspace_id, &slug)?;
        let ledger = WriteLedger {
            store: &store,
            repo_id: write_repo_id(&workspace_id, &slug),
            now_ms: now_ms(),
        };
        merge_pull_request_squash(
            &path,
            crate::ipc::github_pr::resolve_gh_program,
            WriteCaller {
                origin: &origin,
                approvals: Some(approvals.as_ref()),
            },
            &confirmation,
            &ledger,
        )
    })
    .await
}

/// Phone Land (mounted by todo 39). A phone caller cannot supply a check command.
pub(crate) async fn worktree_land_for_remote(
    registry: WorkspaceRegistry,
    store: Arc<CompanionStateStore>,
    approvals: Arc<dyn ApprovalLedger>,
    origin: CallerOrigin,
    workspace_id: String,
    slug: String,
    confirmation: WriteConfirmation,
) -> Result<LandResult, IpcError> {
    run_blocking(move || {
        let (manager, path) = resolve_target(&registry, &workspace_id, &slug)?;
        let ledger = WriteLedger {
            store: &store,
            repo_id: write_repo_id(&workspace_id, &slug),
            now_ms: now_ms(),
        };
        let root = managed_root(&manager);
        land(
            &LandRequest {
                worktree: &path,
                managed_root: &root,
                confirmation: &confirmation,
                origin: &origin,
                approvals: Some(approvals.as_ref()),
                check_command: None,
            },
            &ledger,
            &SilentLandIo,
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_hub::effect::requires_always_ask;

    const HEAD_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn confirmation(action: WriteAction, pr_number: Option<u64>) -> WriteConfirmation {
        let mut confirmation = WriteConfirmation {
            repo_id: "ws1/ws1/feat".into(),
            head_branch: "ferryx/ws1/feat".into(),
            base_branch: "main".into(),
            expected_head_sha: HEAD_SHA.into(),
            action,
            request_id: "req-1".into(),
            pr_number,
            confirmation_digest: String::new(),
        };
        confirmation.confirmation_digest = confirmation.canonical_digest();
        confirmation
    }

    fn code(error: &IpcError) -> serde_json::Value {
        serde_json::to_value(&error.code).unwrap()
    }

    struct Approvals(&'static str);

    impl ApprovalLedger for Approvals {
        fn approves(&self, approval_receipt_id: &str, confirmation_digest: &str) -> bool {
            approval_receipt_id == self.0 && !confirmation_digest.is_empty()
        }
    }

    #[test]
    fn create_and_merge_argv_are_fixed_arrays() {
        assert_eq!(
            gh_pr_create_args(
                "acme/widgets",
                "ferryx/ws1/feat",
                "main",
                "Fix it",
                Path::new("/data/body.md")
            ),
            vec![
                "pr",
                "create",
                "--repo",
                "github.com/acme/widgets",
                "--head",
                "ferryx/ws1/feat",
                "--base",
                "main",
                "--title",
                "Fix it",
                "--body-file",
                "/data/body.md",
            ]
        );
        assert_eq!(
            gh_pr_merge_squash_args("acme/widgets", 12, HEAD_SHA),
            vec![
                "pr",
                "merge",
                "12",
                "--repo",
                "github.com/acme/widgets",
                "--squash",
                "--match-head-commit",
                HEAD_SHA,
            ]
        );
        for args in [
            gh_pr_create_args("acme/widgets", "a", "b", "t", Path::new("/f")),
            gh_pr_merge_squash_args("acme/widgets", 1, HEAD_SHA),
        ] {
            for forbidden in [
                "--force",
                "--admin",
                "--auto",
                "--delete-branch",
                "api",
                "close",
            ] {
                assert!(
                    !args.iter().any(|arg| arg == forbidden),
                    "{forbidden} in {args:?}"
                );
            }
        }
    }

    /// The effect gate, not this module's opinion: create is `VcsRemote`, the squash merge is
    /// `VcsProtected`, which always asks when tainted and never admits a class precedent.
    #[test]
    fn create_classifies_as_vcs_remote_and_merge_as_vcs_protected() {
        let create = gh_pr_create_args(
            "acme/widgets",
            "ferryx/ws1/feat",
            "main",
            "Fix",
            Path::new("/f"),
        );
        assert_eq!(gh_effect(&create), Effect::VcsRemote);
        let merge = gh_pr_merge_squash_args("acme/widgets", 12, HEAD_SHA);
        assert_eq!(gh_effect(&merge), Effect::VcsProtected);
        assert!(requires_always_ask(Effect::VcsProtected, true));
        assert!(!Effect::VcsProtected.allows_class_precedent());
        assert!(Effect::VcsRemote.allows_class_precedent());
        assert!(require_effect(&merge, Effect::VcsRemote).is_err());
        assert!(require_effect(&create, Effect::VcsRemote).is_ok());
    }

    #[test]
    fn hub_autonomy_is_refused_for_every_write() {
        for (action, pr) in [
            (WriteAction::PrCreate, None),
            (WriteAction::PrMergeSquash, Some(12)),
            (WriteAction::Land, None),
        ] {
            let error = authorize_write(
                &CallerOrigin::HubAutonomous,
                Some(&Approvals("approval-1")),
                &confirmation(action, pr),
                action,
                "ws1/ws1/feat",
            )
            .unwrap_err();
            assert_eq!(code(&error), AUTONOMOUS_MERGE_FORBIDDEN);
        }
    }

    #[test]
    fn a_tampered_or_mismatched_confirmation_is_refused() {
        let good = confirmation(WriteAction::PrMergeSquash, Some(12));
        authorize_write(
            &CallerOrigin::Desktop,
            None,
            &good,
            WriteAction::PrMergeSquash,
            "ws1/ws1/feat",
        )
        .unwrap();

        let mut tampered = good.clone();
        tampered.pr_number = Some(13);
        let error = authorize_write(
            &CallerOrigin::Desktop,
            None,
            &tampered,
            WriteAction::PrMergeSquash,
            "ws1/ws1/feat",
        )
        .unwrap_err();
        assert_eq!(code(&error), CONFIRMATION_DIGEST_MISMATCH);
        let mut forged = good.clone();
        forged.confirmation_digest = "0".repeat(64);
        let error = authorize_write(
            &CallerOrigin::Desktop,
            None,
            &forged,
            WriteAction::PrMergeSquash,
            "ws1/ws1/feat",
        )
        .unwrap_err();
        assert_eq!(code(&error), CONFIRMATION_DIGEST_MISMATCH);

        for (action, repo) in [
            (WriteAction::Land, "ws1/ws1/feat"),
            (WriteAction::PrMergeSquash, "ws1/ws1/other"),
        ] {
            let error =
                authorize_write(&CallerOrigin::Desktop, None, &good, action, repo).unwrap_err();
            assert_eq!(error.code, IpcErrorCode::InvalidArgument);
        }
        let mut injected = confirmation(WriteAction::PrCreate, None);
        injected.head_branch = "--repo".into();
        injected.confirmation_digest = injected.canonical_digest();
        let error = authorize_write(
            &CallerOrigin::Desktop,
            None,
            &injected,
            WriteAction::PrCreate,
            "ws1/ws1/feat",
        )
        .unwrap_err();
        assert_eq!(error.code, IpcErrorCode::InvalidArgument);
        let mut short = confirmation(WriteAction::PrCreate, None);
        short.expected_head_sha = "abc1234".into();
        short.confirmation_digest = short.canonical_digest();
        assert!(authorize_write(
            &CallerOrigin::Desktop,
            None,
            &short,
            WriteAction::PrCreate,
            "ws1/ws1/feat"
        )
        .is_err());
    }

    #[test]
    fn a_phone_write_needs_an_approval_of_this_digest() {
        let good = confirmation(WriteAction::PrMergeSquash, Some(12));
        let phone = CallerOrigin::PhoneE2e {
            approval_receipt_id: "approval-1".into(),
        };
        let error = authorize_write(
            &phone,
            None,
            &good,
            WriteAction::PrMergeSquash,
            "ws1/ws1/feat",
        )
        .unwrap_err();
        assert_eq!(code(&error), APPROVAL_RECEIPT_INVALID);
        let error = authorize_write(
            &phone,
            Some(&Approvals("other")),
            &good,
            WriteAction::PrMergeSquash,
            "ws1/ws1/feat",
        )
        .unwrap_err();
        assert_eq!(code(&error), APPROVAL_RECEIPT_INVALID);
        authorize_write(
            &phone,
            Some(&Approvals("approval-1")),
            &good,
            WriteAction::PrMergeSquash,
            "ws1/ws1/feat",
        )
        .unwrap();
    }

    #[test]
    fn titles_and_bodies_are_cleaned_or_refused() {
        assert_eq!(
            validate_title("  Fix the parser ").unwrap(),
            "Fix the parser"
        );
        for bad in ["", "   ", "--repo evil/repo", "two\nlines", "\u{1b}[31mred"] {
            assert!(validate_title(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            clean_body("a\r\nb\rc\u{1b}[0m\td").unwrap(),
            "a\nb\nc[0m\td"
        );
        assert!(clean_body(&"x".repeat(PR_BODY_MAX_BYTES + 1)).is_err());
    }

    #[test]
    fn only_definite_refusals_release_the_claim() {
        let not_written = |code: IpcErrorCode| {
            matches!(
                classify_gh_write_failure(IpcError::new(code, "x")),
                GhFailure::NotWritten(_)
            )
        };
        for code in [
            IpcErrorCode::CliExecutableNotFound,
            IpcErrorCode::Unauthorized,
            IpcErrorCode::NotFound,
            IpcErrorCode::RateLimited,
        ] {
            assert!(not_written(code.clone()), "{code:?}");
        }
        for code in [
            IpcErrorCode::Timeout,
            IpcErrorCode::OutputLimitExceeded,
            IpcErrorCode::InternalError,
            IpcErrorCode::IoError,
            IpcErrorCode::ParseError,
        ] {
            assert!(!not_written(code.clone()), "{code:?} may have written");
        }
        match classify_gh_write_failure(IpcError::new(IpcErrorCode::CliExecutableNotFound, "x")) {
            GhFailure::NotWritten(error) => assert_eq!(code(&error), GH_TOOL_MISSING),
            GhFailure::Unknown => panic!("a missing gh never wrote"),
        }
        match classify_gh_write_failure(IpcError::new(IpcErrorCode::Unauthorized, "x")) {
            GhFailure::NotWritten(error) => assert_eq!(code(&error), GH_UNAUTHENTICATED),
            GhFailure::Unknown => panic!("a signed-out gh never wrote"),
        }
    }

    #[test]
    fn created_pr_urls_must_belong_to_the_repository() {
        assert_eq!(
            created_pr_number(
                "Creating pull request\nhttps://github.com/acme/widgets/pull/7\n",
                "acme/widgets"
            ),
            Some((7, "https://github.com/acme/widgets/pull/7".to_string()))
        );
        assert_eq!(
            created_pr_number("https://github.com/evil/widgets/pull/7", "acme/widgets"),
            None
        );
        assert_eq!(created_pr_number("done", "acme/widgets"), None);
    }

    /// A pending claim of this process is a running write and stays recordable; one stamped by
    /// another (crashed) process is a terminal unknown.
    #[test]
    fn a_pending_claim_is_in_progress_here_and_unknown_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let store = CompanionStateStore::open(dir.path().join("state.v1.json")).unwrap();
        let ledger = WriteLedger {
            store: &store,
            repo_id: "ws1/ws1/feat".into(),
            now_ms: 1_000,
        };
        let action = WriteAction::PrMergeSquash;
        assert_eq!(claim_write(&ledger, action, "live", "d").unwrap(), None);
        let error = claim_write(&ledger, action, "live", "d").unwrap_err();
        assert_eq!(code(&error), REQUEST_IN_PROGRESS);
        assert!(
            !store.snapshot().unwrap().git_write_receipts["prMergeSquash:live"].outcome_unknown
        );
        record_write(&ledger, action, "live", &"done", false).unwrap();
        assert_eq!(
            claim_write(&ledger, action, "live", "d").unwrap(),
            Some(serde_json::json!("done"))
        );

        assert_eq!(claim_write(&ledger, action, "crashed", "d").unwrap(), None);
        store
            .update(1_000, |state| {
                let row = state
                    .git_write_receipts
                    .get_mut("prMergeSquash:crashed")
                    .unwrap();
                let mut payload = payload_of(row)?;
                payload.owner_instance_id = Some("previous-process".into());
                row.worktree_id = serde_json::to_string(&payload).unwrap();
                Ok(())
            })
            .unwrap();
        let error = claim_write(&ledger, action, "crashed", "d").unwrap_err();
        assert_eq!(error.code, IpcErrorCode::OperationOutcomeUnknown);
        assert!(
            store.snapshot().unwrap().git_write_receipts["prMergeSquash:crashed"].outcome_unknown
        );
    }

    #[test]
    fn confirmation_wire_shape_is_camel_case_and_closed() {
        let good = confirmation(WriteAction::PrMergeSquash, Some(12));
        let value = serde_json::to_value(&good).unwrap();
        assert_eq!(value["action"], "prMergeSquash");
        assert_eq!(value["expectedHeadSha"], HEAD_SHA);
        let mut extra = value.clone();
        extra["force"] = serde_json::json!(true);
        assert!(serde_json::from_value::<WriteConfirmation>(extra).is_err());
        assert_eq!(
            serde_json::from_value::<WriteConfirmation>(value).unwrap(),
            good
        );
    }

    #[cfg(unix)]
    mod fixture_gh {
        use super::*;
        use crate::worktree::git::run_git;

        struct Fixture {
            dir: tempfile::TempDir,
            repo: PathBuf,
            store: CompanionStateStore,
            head: String,
        }

        fn git(cwd: &Path, args: &[&str]) -> String {
            let mut full = vec![
                "-c",
                "user.name=Ferryx",
                "-c",
                "user.email=test@ferryx.invalid",
            ];
            full.extend_from_slice(args);
            run_git(cwd, &full).unwrap()
        }

        fn fixture() -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "-q", "-b", "main"]);
            git(
                &repo,
                &[
                    "commit",
                    "-q",
                    "--no-gpg-sign",
                    "--allow-empty",
                    "-m",
                    "base",
                ],
            );
            git(&repo, &["checkout", "-q", "-b", "ferryx/ws1/feat"]);
            git(
                &repo,
                &[
                    "commit",
                    "-q",
                    "--no-gpg-sign",
                    "--allow-empty",
                    "-m",
                    "feature",
                ],
            );
            git(
                &repo,
                &["remote", "add", "origin", "git@github.com:acme/widgets.git"],
            );
            let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
            let store = CompanionStateStore::open(
                dir.path().join("state").join("team-machine-state.v1.json"),
            )
            .unwrap();
            Fixture {
                dir,
                repo,
                store,
                head,
            }
        }

        const DESKTOP: WriteCaller<'static> = WriteCaller {
            origin: &CallerOrigin::Desktop,
            approvals: None,
        };

        fn ledger(fx: &Fixture) -> WriteLedger<'_> {
            WriteLedger {
                store: &fx.store,
                repo_id: "ws1/ws1/feat".into(),
                now_ms: 1_000,
            }
        }

        fn confirm(
            fx: &Fixture,
            action: WriteAction,
            pr: Option<u64>,
            request_id: &str,
        ) -> WriteConfirmation {
            let mut c = confirmation(action, pr);
            c.expected_head_sha = fx.head.clone();
            c.request_id = request_id.into();
            c.confirmation_digest = c.canonical_digest();
            c
        }

        /// A `gh` stand-in that appends its argv (one per line, then `--end--`) to `args.log`,
        /// installed without an inheritable writable descriptor (see `write_script`) so a
        /// concurrent fork cannot make its `exec` fail with `ETXTBSY`.
        fn fixture_gh(fx: &Fixture, body: &str) -> PathBuf {
            let log = fx.dir.path().join("args.log");
            crate::ipc::github_pr::tests::fixture_gh::write_script(
                fx.dir.path(),
                "gh",
                &format!(
                    "printf '%s\\n' \"$@\" >> '{}'\necho --end-- >> '{}'\n{body}",
                    log.display(),
                    log.display()
                ),
            )
        }

        fn calls(fx: &Fixture) -> Vec<Vec<String>> {
            let Ok(log) = std::fs::read_to_string(fx.dir.path().join("args.log")) else {
                return Vec::new();
            };
            log.split("--end--\n")
                .filter(|call| !call.is_empty())
                .map(|call| call.lines().map(str::to_string).collect())
                .collect()
        }

        #[test]
        fn creates_a_pull_request_once_and_replays_the_receipt() {
            let fx = fixture();
            let gh = fixture_gh(&fx, "echo https://github.com/acme/widgets/pull/42");
            let c = confirm(&fx, WriteAction::PrCreate, None, "create-1");
            let run = || {
                create_pull_request(
                    &fx.repo,
                    || Ok(gh.clone()),
                    DESKTOP,
                    &c,
                    "Land the parser",
                    "Body line\r\n",
                    &ledger(&fx),
                )
            };
            let first = run().unwrap();
            assert_eq!(first.status, GitWriteStatus::Applied);
            assert_eq!(first.pr_number, Some(42));
            assert_eq!(first.repository, "acme/widgets");
            assert_eq!(run().unwrap(), first, "a replay returns the stored receipt");
            let calls = calls(&fx);
            assert_eq!(calls.len(), 1, "a replay must not run gh again: {calls:?}");
            let args = &calls[0];
            assert_eq!(
                args[..11],
                [
                    "pr",
                    "create",
                    "--repo",
                    "github.com/acme/widgets",
                    "--head",
                    "ferryx/ws1/feat",
                    "--base",
                    "main",
                    "--title",
                    "Land the parser",
                    "--body-file",
                ]
            );
            assert!(
                !Path::new(&args[11]).exists(),
                "the body file is removed after the write"
            );
            assert!(!args.iter().any(|arg| arg.starts_with("--force")));
        }

        #[test]
        fn squash_merges_with_match_head_commit() {
            let fx = fixture();
            let gh = fixture_gh(&fx, "echo merged >&2");
            let c = confirm(&fx, WriteAction::PrMergeSquash, Some(42), "merge-1");
            let receipt =
                merge_pull_request_squash(&fx.repo, || Ok(gh.clone()), DESKTOP, &c, &ledger(&fx))
                    .unwrap();
            assert_eq!(receipt.status, GitWriteStatus::Applied);
            assert_eq!(receipt.pr_number, Some(42));
            assert_eq!(
                calls(&fx),
                vec![vec![
                    "pr".to_string(),
                    "merge".into(),
                    "42".into(),
                    "--repo".into(),
                    "github.com/acme/widgets".into(),
                    "--squash".into(),
                    "--match-head-commit".into(),
                    fx.head.clone(),
                ]]
            );
        }

        #[test]
        fn hub_autonomy_and_a_moved_head_never_reach_gh() {
            let fx = fixture();
            let gh = fixture_gh(&fx, "echo merged");
            let c = confirm(&fx, WriteAction::PrMergeSquash, Some(42), "merge-hub");
            let hub = WriteCaller {
                origin: &CallerOrigin::HubAutonomous,
                approvals: None,
            };
            let error =
                merge_pull_request_squash(&fx.repo, || Ok(gh.clone()), hub, &c, &ledger(&fx))
                    .unwrap_err();
            assert_eq!(code(&error), AUTONOMOUS_MERGE_FORBIDDEN);

            let mut stale = confirm(&fx, WriteAction::PrMergeSquash, Some(42), "merge-stale");
            stale.expected_head_sha = "1".repeat(40);
            stale.confirmation_digest = stale.canonical_digest();
            let error = merge_pull_request_squash(
                &fx.repo,
                || Ok(gh.clone()),
                DESKTOP,
                &stale,
                &ledger(&fx),
            )
            .unwrap_err();
            assert_eq!(code(&error), GIT_HEAD_MOVED);
            assert!(calls(&fx).is_empty());
            // The refused fence released its claim.
            assert!(!fx
                .store
                .snapshot()
                .unwrap()
                .git_write_receipts
                .contains_key("prMergeSquash:merge-stale"));
        }

        #[test]
        fn a_missing_or_signed_out_gh_is_structured_and_retryable() {
            let fx = fixture();
            let c = confirm(&fx, WriteAction::PrCreate, None, "create-missing");
            let missing = fx.dir.path().join("no-such-gh");
            let error = create_pull_request(
                &fx.repo,
                || Ok(missing.clone()),
                DESKTOP,
                &c,
                "t",
                "",
                &ledger(&fx),
            )
            .unwrap_err();
            assert_eq!(code(&error), GH_TOOL_MISSING);

            let gh = fixture_gh(
                &fx,
                "echo 'To get started with GitHub CLI, please run:  gh auth login' >&2\nexit 4",
            );
            let error = create_pull_request(
                &fx.repo,
                || Ok(gh.clone()),
                DESKTOP,
                &c,
                "t",
                "",
                &ledger(&fx),
            )
            .unwrap_err();
            assert_eq!(code(&error), GH_UNAUTHENTICATED);
            assert_eq!(calls(&fx).len(), 1);
            assert!(!fx
                .store
                .snapshot()
                .unwrap()
                .git_write_receipts
                .contains_key("prCreate:create-missing"));
        }

        #[test]
        fn an_ambiguous_failure_is_unknown_and_never_retried() {
            let fx = fixture();
            let gh = fixture_gh(&fx, "echo 'connection reset by peer' >&2\nexit 1");
            let c = confirm(&fx, WriteAction::PrMergeSquash, Some(42), "merge-unknown");
            let run = || {
                merge_pull_request_squash(&fx.repo, || Ok(gh.clone()), DESKTOP, &c, &ledger(&fx))
            };
            assert_eq!(
                run().unwrap_err().code,
                IpcErrorCode::OperationOutcomeUnknown
            );
            assert_eq!(
                run().unwrap_err().code,
                IpcErrorCode::OperationOutcomeUnknown
            );
            assert_eq!(calls(&fx).len(), 1, "an unknown outcome is never run again");
            assert!(
                fx.store.snapshot().unwrap().git_write_receipts["prMergeSquash:merge-unknown"]
                    .outcome_unknown
            );
        }

        #[test]
        fn the_same_request_id_with_another_title_conflicts() {
            let fx = fixture();
            let gh = fixture_gh(&fx, "echo https://github.com/acme/widgets/pull/42");
            let c = confirm(&fx, WriteAction::PrCreate, None, "create-2");
            let run = |title: &str| {
                create_pull_request(
                    &fx.repo,
                    || Ok(gh.clone()),
                    DESKTOP,
                    &c,
                    title,
                    "",
                    &ledger(&fx),
                )
            };
            run("First").unwrap();
            assert_eq!(
                run("Second").unwrap_err().code,
                IpcErrorCode::RequestConflict
            );
            assert_eq!(calls(&fx).len(), 1);
        }
    }
}
