//! Confirmation-bound write authorization, head fencing, and receipt ledger shared by isolated
//! Land ([`crate::land`]) and GitHub pull-request writes (`ipc::github_pr_write`).

use crate::change_events::{GIT_BRANCH_MOVED, GIT_HEAD_MOVED};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_remote_core::companion_state::{
    CompanionStateError, CompanionStateStore, GitWriteReceiptRecord,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

/// Wire code: a hub-autonomous caller asked for a create, merge or Land.
pub const AUTONOMOUS_MERGE_FORBIDDEN: &str = "AUTONOMOUS_MERGE_FORBIDDEN";
/// Wire code: the confirmation digest does not match its canonical fields.
pub const CONFIRMATION_DIGEST_MISMATCH: &str = "CONFIRMATION_DIGEST_MISMATCH";
/// Wire code: a phone caller's approval receipt does not approve this exact confirmation.
pub const APPROVAL_RECEIPT_INVALID: &str = "APPROVAL_RECEIPT_INVALID";
/// Wire code: this process is still running the same write; retry once it settles.
pub const REQUEST_IN_PROGRESS: &str = "REQUEST_IN_PROGRESS";

/// Domain separator of the canonical confirmation fields.
const CONFIRMATION_DOMAIN: &str = "ferryx.write-confirmation.v1";
const REQUEST_ID_MAX_CHARS: usize = 128;
const BRANCH_MAX_CHARS: usize = 200;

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

/// A branch name that is safe to hand to `git` / `gh` as one argument.
///
/// The charset git accepts in a ref plus a leading-dash rejection: a value that passes here
/// cannot become a flag (`--repo evil/repo`) or a second command, and it cannot escape the
/// `--json` read that follows it.
pub fn validate_branch(raw: &str) -> Result<String, IpcError> {
    let branch = raw.trim();
    let invalid = || {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            "The lane branch is not a usable Git branch name.",
        )
    };
    if branch.is_empty()
        || branch.chars().count() > BRANCH_MAX_CHARS
        || branch.starts_with('-')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with(".lock")
        || branch.contains("..")
        || branch.contains("//")
        || branch.contains("@{")
        || branch
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        || !branch
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/' | '+'))
    {
        return Err(invalid());
    }
    Ok(branch.to_string())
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
pub fn check_head_fence(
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
pub fn outcome_unknown(request_id: &str) -> IpcError {
    IpcError::new(
        IpcErrorCode::OperationOutcomeUnknown,
        "The outcome of this write is unknown and it is never run again. Re-read the branch or pull request before deciding.",
    )
    .with_details(serde_json::json!({ "requestId": request_id }))
}

/// `open -> claim`: returns the stored outcome of a completed replay, or `None` when this call
/// now owns the write. A dispatched-but-unrecorded row of this process is still running and is
/// `REQUEST_IN_PROGRESS`; one left by another process becomes a terminal unknown.
pub fn claim_write(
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
pub fn release_write(ledger: &WriteLedger<'_>, action: WriteAction, request_id: &str) {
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
pub fn record_write(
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

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
