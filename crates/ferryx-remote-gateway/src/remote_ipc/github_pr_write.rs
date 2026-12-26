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
//!   class is re-checked against `ferryx_hub_proto::effect` before `gh` is spawned;
//! * receipted in `CompanionState::git_write_receipts`: the same `request_id` and intent replays
//!   the stored receipt, another intent is `REQUEST_CONFLICT`, and a write that may or may not have
//!   reached GitHub is a terminal `OPERATION_OUTCOME_UNKNOWN` that is never run again.
//!
//! The isolated Land service (`worktree::land`) shares the confirmation, the caller rules and the
//! receipt ledger, and its Tauri command lives here beside the other remote writes.

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use crate::remote_ipc::github_pr::{plan_pr, run_gh, GhOutcome};
use ferryx_foundation::blocking::run_blocking;
use crate::remote::companion_state::CompanionStateStore;
use crate::remote::machine_protocol::GitWriteStatus;
use crate::worktree::git::run_git;
use crate::worktree::land::{land, LandRequest, LandResult, SilentLandIo};
use crate::worktree::{WorkspaceRegistry, WorktreeIdentity, WorktreeManager};
use ferryx_hub_proto::effect::Effect;
pub use ferryx_worktree::write_guard::{
    authorize_write, check_head_fence, claim_write, confirmation_digest, outcome_unknown,
    record_write, release_write, sha256_hex, ApprovalLedger, CallerOrigin, WriteAction,
    WriteCaller, WriteConfirmation, WriteLedger, APPROVAL_RECEIPT_INVALID,
    AUTONOMOUS_MERGE_FORBIDDEN, CONFIRMATION_DIGEST_MISMATCH, REQUEST_IN_PROGRESS,
};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Wire code: no `gh` executable could be found or started.
pub const GH_TOOL_MISSING: &str = "GH_TOOL_MISSING";
/// Wire code: `gh` is installed but not signed in.
pub const GH_UNAUTHENTICATED: &str = "GH_UNAUTHENTICATED";

/// Wall-clock ceiling for one `gh` write. Past it the outcome is unknown, never retried.
const PR_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const PR_WRITE_MAX_STDOUT_BYTES: usize = 64 * 1024;
const PR_TITLE_MAX_CHARS: usize = 256;
const PR_BODY_MAX_BYTES: usize = 64 * 1024;

fn coded(code: &str, message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::Custom(code.to_string()), message)
}

fn invalid(reason: &str, message: &str) -> IpcError {
    IpcError::new(IpcErrorCode::InvalidArgument, message)
        .with_details(serde_json::json!({ "reason": reason }))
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
    ferryx_hub_proto::effect::classify_argv(&argv, None).effect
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

/// The phone's create request: the gateway supplies the workspace and slug from its route.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemotePrCreateRequest {
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub confirmation: WriteConfirmation,
}

/// Phone pull-request creation (mounted by todo 39). Never takes a path; the caller's origin and
/// approval ledger decide whether it may run at all.
pub async fn github_pr_create_for_remote(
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
            crate::remote_ipc::github_pr::resolve_gh_program,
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
pub async fn github_pr_merge_for_remote(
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
            crate::remote_ipc::github_pr::resolve_gh_program,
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
pub async fn worktree_land_for_remote(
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
    use ferryx_hub_proto::effect::requires_always_ask;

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

    #[cfg(unix)]
    mod fixture_gh {
        use super::*;
        use ferryx_worktree::change_events::GIT_HEAD_MOVED;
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
            crate::remote_ipc::github_pr::tests::fixture_gh::write_script(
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
