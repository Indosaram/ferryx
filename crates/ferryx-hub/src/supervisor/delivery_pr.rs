//! Pull-request delivery over `gh` using argument arrays.
//!
//! Reuses an open non-fork PR or creates one, checks PR readiness and CI stability
//! across two reads 60 s apart, and merges only at the reviewed head commit without
//! `--admin` or `--auto`.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::error::{HubError, Result};
use crate::supervisor::fault::redact;

/// Minimum time between two consecutive green CI reads before merging.
pub const GREEN_STABILITY_WINDOW: Duration = Duration::seconds(60);

/// Grace window after a push during which `HeadChanged` and `NoChecks` wait instead of refusing.
pub const PUSH_SETTLE_WINDOW: Duration = Duration::seconds(300);

const CMD_TIMEOUT: StdDuration = StdDuration::from_secs(60);

const PR_VIEW_FIELDS: &str =
    "number,url,state,isDraft,headRefOid,mergeStateStatus,reviewDecision,mergeCommit";
const PR_LIST_FIELDS: &str =
    "number,url,state,isDraft,headRefOid,mergeStateStatus,reviewDecision,mergeCommit,isCrossRepository";
const PR_CHECKS_FIELDS: &str = "name,bucket";
const REPO_MERGE_FIELDS: &str = "mergeCommitAllowed,squashMergeAllowed,rebaseMergeAllowed";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn as_flag(self) -> &'static str {
        match self {
            Self::Merge => "--merge",
            Self::Squash => "--squash",
            Self::Rebase => "--rebase",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GreenObservation {
    pub head: String,
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrInfo {
    pub number: u64,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    pub head_ref_oid: String,
    pub merge_state_status: String,
    pub review_decision: Option<String>,
    pub merge_commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PrCheckEntry {
    pub name: String,
    pub bucket: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChecksVerdict {
    Green,
    Pending,
    Failed { failed_checks: Vec<String> },
    NoChecks,
    AllSkipped,
    Unreadable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrStatus {
    Merged {
        number: u64,
        url: String,
        merge_commit: String,
    },
    MergedOtherHead {
        number: u64,
        url: String,
        merge_commit: String,
        expected_head: String,
        actual_head: String,
    },
    Queued {
        number: u64,
        url: String,
    },
    Ready {
        pr: PrInfo,
    },
    WaitingCi {
        pr: PrInfo,
        first_green: Option<GreenObservation>,
    },
    Moved {
        pr: PrInfo,
        reason: String,
    },
    Blocked {
        pr: PrInfo,
    },
    Draft {
        pr: PrInfo,
    },
    ReviewRequired {
        pr: PrInfo,
    },
    ChangesRequested {
        pr: PrInfo,
    },
    HeadChanged {
        pr: PrInfo,
        expected_head: String,
        actual_head: String,
    },
    Closed {
        pr: PrInfo,
    },
    NoChecks {
        pr: PrInfo,
    },
    ChecksFailed {
        pr: PrInfo,
        failed_checks: Vec<String>,
    },
    Unreadable {
        reason: String,
    },
}

struct CmdOutput {
    status_code: Option<i32>,
    success: bool,
    stdout: Vec<u8>,
    stderr: String,
}

async fn run_cmd(program: &str, worktree: &Path, args: &[String]) -> Result<CmdOutput> {
    let mut cmd = crate::child_env::command(program);
    cmd.args(args)
        .current_dir(worktree)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = tokio::time::timeout(CMD_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            HubError::message(redact(&format!(
                "{program} timed out after {}s",
                CMD_TIMEOUT.as_secs()
            )))
        })?
        .map_err(|error| {
            HubError::message(redact(&format!("{program} could not start: {error}")))
        })?;

    let stderr: String = redact(&String::from_utf8_lossy(&output.stderr))
        .chars()
        .take(500)
        .collect();
    Ok(CmdOutput {
        status_code: output.status.code(),
        success: output.status.success(),
        stdout: output.stdout,
        stderr,
    })
}

/// Builds the English PR body naming requirements and review result.
pub fn format_pr_body(requirements: &[String], review_summary: &str) -> String {
    let mut body = String::from("## Requirements\n");
    for req in requirements {
        body.push_str(&format!("- {req}\n"));
    }
    body.push_str("\n## Review\n");
    body.push_str(review_summary.trim());
    body.push('\n');
    body
}

/// Reuses an existing open non-fork PR for `branch` or creates a new one via `gh pr create`.
pub async fn ensure_pr(
    gh_program: &str,
    worktree: &Path,
    branch: &str,
    target: &str,
    title: &str,
    requirements: &[String],
    review_summary: &str,
) -> Result<PrInfo> {
    let list_args = [
        "pr".to_owned(),
        "list".to_owned(),
        "--head".to_owned(),
        branch.to_owned(),
        "--base".to_owned(),
        target.to_owned(),
        "--state".to_owned(),
        "open".to_owned(),
        "--json".to_owned(),
        PR_LIST_FIELDS.to_owned(),
    ];
    let list_out = run_cmd(gh_program, worktree, &list_args).await?;
    if !list_out.success {
        return Err(HubError::message(redact(&format!(
            "gh pr list failed ({}): {}",
            list_out.status_code.unwrap_or(-1),
            list_out.stderr.trim()
        ))));
    }
    let mut matches = parse_pr_list(&list_out.stdout)?;
    if matches.len() > 1 {
        return Err(HubError::message(format!(
            "multiple open PRs found for {branch} -> {target}"
        )));
    }
    if let Some(existing) = matches.pop() {
        return Ok(existing);
    }

    let body = format_pr_body(requirements, review_summary);
    let create_args = [
        "pr".to_owned(),
        "create".to_owned(),
        "--head".to_owned(),
        branch.to_owned(),
        "--base".to_owned(),
        target.to_owned(),
        "--title".to_owned(),
        title.to_owned(),
        "--body".to_owned(),
        body,
    ];
    let out = run_cmd(gh_program, worktree, &create_args).await?;
    if !out.success {
        return Err(HubError::message(redact(&format!(
            "gh pr create failed ({}): {}",
            out.status_code.unwrap_or(-1),
            out.stderr.trim()
        ))));
    }
    view_pr(gh_program, worktree, branch).await
}

/// Reads PR metadata via `gh pr view <selector> --json ...`.
pub async fn view_pr(gh_program: &str, worktree: &Path, selector: &str) -> Result<PrInfo> {
    let args = [
        "pr".to_owned(),
        "view".to_owned(),
        selector.to_owned(),
        "--json".to_owned(),
        PR_VIEW_FIELDS.to_owned(),
    ];
    let out = run_cmd(gh_program, worktree, &args).await?;
    if !out.success {
        return Err(HubError::message(redact(&format!(
            "gh pr view failed ({}): {}",
            out.status_code.unwrap_or(-1),
            out.stderr.trim()
        ))));
    }
    parse_pr_info(&out.stdout)
}

fn parse_pr_list(bytes: &[u8]) -> Result<Vec<PrInfo>> {
    let arr: Vec<Value> = serde_json::from_slice(bytes)
        .map_err(|e| HubError::message(redact(&format!("unreadable gh pr list JSON: {e}"))))?;
    let mut out = Vec::new();
    for item in &arr {
        if item
            .get("isCrossRepository")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        out.push(parse_pr_value(item)?);
    }
    Ok(out)
}

pub fn parse_pr_info(bytes: &[u8]) -> Result<PrInfo> {
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| HubError::message(redact(&format!("unreadable gh pr view JSON: {e}"))))?;
    parse_pr_value(&v)
}

fn parse_pr_value(v: &Value) -> Result<PrInfo> {
    let number = v
        .get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| HubError::message("gh pr view JSON missing number"))?;
    let url = v
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::message("gh pr view JSON missing url"))?
        .to_owned();
    let state = v
        .get("state")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::message("gh pr view JSON missing state"))?
        .to_owned();
    let is_draft = v
        .get("isDraft")
        .and_then(Value::as_bool)
        .ok_or_else(|| HubError::message("gh pr view JSON missing isDraft"))?;
    let head_ref_oid = v
        .get("headRefOid")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::message("gh pr view JSON missing headRefOid"))?
        .to_owned();
    let merge_state_status = v
        .get("mergeStateStatus")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::message("gh pr view JSON missing mergeStateStatus"))?
        .to_owned();
    let review_decision = v
        .get("reviewDecision")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let merge_commit = v
        .pointer("/mergeCommit/oid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Ok(PrInfo {
        number,
        url,
        state,
        is_draft,
        head_ref_oid,
        merge_state_status,
        review_decision,
        merge_commit,
    })
}

/// Reads PR checks via `gh pr checks <selector> --json name,bucket`.
///
/// `gh pr checks` exits non-zero for pending (exit 8) or failed (exit 1) checks while still
/// printing JSON to stdout, and prints its own message when there are no checks.
pub async fn check_pr_checks(gh_program: &str, worktree: &Path, selector: &str) -> ChecksVerdict {
    let args = [
        "pr".to_owned(),
        "checks".to_owned(),
        selector.to_owned(),
        "--json".to_owned(),
        PR_CHECKS_FIELDS.to_owned(),
    ];
    let out = match run_cmd(gh_program, worktree, &args).await {
        Ok(out) => out,
        Err(err) => {
            return ChecksVerdict::Unreadable {
                reason: redact(&err.to_string()),
            }
        }
    };
    parse_checks_output(&out.stdout, &out.stderr, out.success)
}

pub fn parse_checks_output(stdout: &[u8], stderr: &str, success: bool) -> ChecksVerdict {
    if stdout.iter().all(u8::is_ascii_whitespace) {
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("no checks") {
            return ChecksVerdict::NoChecks;
        }
        if !success {
            return ChecksVerdict::Unreadable {
                reason: redact(&format!("gh pr checks failed: {}", stderr.trim())),
            };
        }
        return ChecksVerdict::NoChecks;
    }

    let entries: Vec<PrCheckEntry> = match serde_json::from_slice(stdout) {
        Ok(entries) => entries,
        Err(err) => {
            return ChecksVerdict::Unreadable {
                reason: redact(&format!("unreadable gh pr checks JSON: {err}")),
            }
        }
    };

    if entries.is_empty() {
        return ChecksVerdict::NoChecks;
    }

    let mut failed_checks = Vec::new();
    let mut has_pending = false;
    let mut has_pass = false;

    for entry in &entries {
        match entry.bucket.as_str() {
            "fail" | "cancel" => failed_checks.push(entry.name.clone()),
            "pending" => has_pending = true,
            "pass" => has_pass = true,
            "skipping" => {}
            other => {
                return ChecksVerdict::Unreadable {
                    reason: format!("unknown check bucket '{other}' for '{}'", entry.name),
                }
            }
        }
    }

    if !failed_checks.is_empty() {
        return ChecksVerdict::Failed { failed_checks };
    }
    if has_pending {
        return ChecksVerdict::Pending;
    }
    if !has_pass {
        return ChecksVerdict::AllSkipped;
    }
    ChecksVerdict::Green
}

fn evaluate_merged(pr: &PrInfo, expected_head: &str) -> PrStatus {
    let Some(commit) = pr.merge_commit.clone().filter(|c| !c.is_empty()) else {
        return PrStatus::Unreadable {
            reason: format!("merged PR #{} has no mergeCommit", pr.number),
        };
    };
    if pr.head_ref_oid != expected_head {
        return PrStatus::MergedOtherHead {
            number: pr.number,
            url: pr.url.clone(),
            merge_commit: commit,
            expected_head: expected_head.to_owned(),
            actual_head: pr.head_ref_oid.clone(),
        };
    }
    PrStatus::Merged {
        number: pr.number,
        url: pr.url.clone(),
        merge_commit: commit,
    }
}

fn in_push_settle_window(last_push_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    last_push_at.is_some_and(|t| now.signed_duration_since(t) < PUSH_SETTLE_WINDOW)
}

/// Evaluates PR readiness without blocking: returns `WaitingCi` with the first green observation
/// on the initial green read, and `Ready` once the same head has been green for 60 s.
pub fn evaluate_pr_status(
    pr: PrInfo,
    checks: ChecksVerdict,
    expected_head: &str,
    first_green: Option<&GreenObservation>,
    last_push_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> PrStatus {
    if pr.state == "MERGED" {
        return evaluate_merged(&pr, expected_head);
    }
    if pr.state == "CLOSED" {
        return PrStatus::Closed { pr };
    }
    let settling = in_push_settle_window(last_push_at, now);
    if pr.head_ref_oid != expected_head {
        if settling {
            return PrStatus::WaitingCi {
                pr,
                first_green: None,
            };
        }
        let actual_head = pr.head_ref_oid.clone();
        return PrStatus::HeadChanged {
            pr,
            expected_head: expected_head.to_owned(),
            actual_head,
        };
    }
    if pr.is_draft {
        return PrStatus::Draft { pr };
    }
    match pr.review_decision.as_deref() {
        Some("CHANGES_REQUESTED") => return PrStatus::ChangesRequested { pr },
        Some("REVIEW_REQUIRED") => return PrStatus::ReviewRequired { pr },
        _ => {}
    }
    if matches!(pr.merge_state_status.as_str(), "BEHIND" | "DIRTY") {
        let reason = pr.merge_state_status.clone();
        return PrStatus::Moved { pr, reason };
    }

    match checks {
        ChecksVerdict::Unreadable { reason } => PrStatus::Unreadable { reason },
        ChecksVerdict::NoChecks => {
            if settling {
                PrStatus::WaitingCi {
                    pr,
                    first_green: None,
                }
            } else {
                PrStatus::NoChecks { pr }
            }
        }
        ChecksVerdict::AllSkipped => PrStatus::NoChecks { pr },
        ChecksVerdict::Failed { failed_checks } => PrStatus::ChecksFailed { pr, failed_checks },
        ChecksVerdict::Pending => PrStatus::WaitingCi {
            pr,
            first_green: None,
        },
        ChecksVerdict::Green => {
            if pr.merge_state_status == "BLOCKED" {
                return PrStatus::Blocked { pr };
            }
            if let Some(obs) = first_green.filter(|o| o.head == expected_head) {
                if now.signed_duration_since(obs.observed_at) >= GREEN_STABILITY_WINDOW {
                    return PrStatus::Ready { pr };
                }
                return PrStatus::WaitingCi {
                    pr,
                    first_green: Some(obs.clone()),
                };
            }
            PrStatus::WaitingCi {
                pr,
                first_green: Some(GreenObservation {
                    head: expected_head.to_owned(),
                    observed_at: now,
                }),
            }
        }
    }
}

/// Polls PR state and checks once and evaluates readiness.
pub async fn poll_pr_status(
    gh_program: &str,
    worktree: &Path,
    selector: &str,
    expected_head: &str,
    first_green: Option<&GreenObservation>,
    last_push_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> PrStatus {
    let pr = match view_pr(gh_program, worktree, selector).await {
        Ok(pr) => pr,
        Err(err) => {
            return PrStatus::Unreadable {
                reason: redact(&err.to_string()),
            }
        }
    };
    if pr.state == "MERGED" {
        return evaluate_merged(&pr, expected_head);
    }
    let checks = check_pr_checks(gh_program, worktree, selector).await;
    evaluate_pr_status(pr, checks, expected_head, first_green, last_push_at, now)
}

async fn choose_merge_method(gh_program: &str, worktree: &Path) -> Result<MergeMethod> {
    let args = [
        "repo".to_owned(),
        "view".to_owned(),
        "--json".to_owned(),
        REPO_MERGE_FIELDS.to_owned(),
    ];
    let out = run_cmd(gh_program, worktree, &args).await?;
    if !out.success {
        return Err(HubError::message(redact(&format!(
            "gh repo view failed ({}): {}",
            out.status_code.unwrap_or(-1),
            out.stderr.trim()
        ))));
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| HubError::message(redact(&format!("unreadable gh repo view JSON: {e}"))))?;
    if v.get("mergeCommitAllowed").and_then(Value::as_bool) == Some(true) {
        return Ok(MergeMethod::Merge);
    }
    if v.get("squashMergeAllowed").and_then(Value::as_bool) == Some(true) {
        return Ok(MergeMethod::Squash);
    }
    if v.get("rebaseMergeAllowed").and_then(Value::as_bool) == Some(true) {
        return Ok(MergeMethod::Rebase);
    }
    Err(HubError::message(
        "repository allows none of merge, squash, or rebase",
    ))
}

/// Merges a ready PR with `--match-head-commit <head>` using the first allowed method.
/// Safe to repeat after a crash: reads the PR first and returns `Merged` if already merged.
pub async fn merge_pr(
    gh_program: &str,
    worktree: &Path,
    pr_number: u64,
    expected_head: &str,
) -> Result<PrStatus> {
    let selector = pr_number.to_string();
    let current = view_pr(gh_program, worktree, &selector).await?;
    if current.state == "MERGED" {
        return Ok(evaluate_merged(&current, expected_head));
    }
    if current.head_ref_oid != expected_head {
        return Ok(PrStatus::HeadChanged {
            actual_head: current.head_ref_oid.clone(),
            pr: current,
            expected_head: expected_head.to_owned(),
        });
    }

    let method = choose_merge_method(gh_program, worktree).await?;
    let args = [
        "pr".to_owned(),
        "merge".to_owned(),
        selector.clone(),
        "--match-head-commit".to_owned(),
        expected_head.to_owned(),
        method.as_flag().to_owned(),
    ];
    let out = run_cmd(gh_program, worktree, &args).await?;
    if !out.success {
        if let Ok(after) = view_pr(gh_program, worktree, &selector).await {
            if after.state == "MERGED" {
                return Ok(evaluate_merged(&after, expected_head));
            }
        }
        return Err(HubError::message(redact(&format!(
            "gh pr merge {pr_number} failed ({}): {}",
            out.status_code.unwrap_or(-1),
            out.stderr.trim()
        ))));
    }

    let after = view_pr(gh_program, worktree, &selector).await?;
    if after.state == "MERGED" {
        Ok(evaluate_merged(&after, expected_head))
    } else if after.state == "OPEN" {
        Ok(PrStatus::Queued {
            number: after.number,
            url: after.url,
        })
    } else {
        Err(HubError::message(format!(
            "gh pr merge {pr_number} completed but PR state is {}",
            after.state
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// A temporary directory, removed when dropped.
    #[cfg(unix)]
    struct TempDir(std::path::PathBuf);

    #[cfg(unix)]
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("delivery-pr-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(unix)]
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample_pr(head: &str) -> PrInfo {
        PrInfo {
            number: 42,
            url: "https://github.com/org/repo/pull/42".to_owned(),
            state: "OPEN".to_owned(),
            is_draft: false,
            head_ref_oid: head.to_owned(),
            merge_state_status: "CLEAN".to_owned(),
            review_decision: Some("APPROVED".to_owned()),
            merge_commit: None,
        }
    }

    #[test]
    fn parse_checks_handles_all_buckets_and_errors() {
        assert_eq!(
            parse_checks_output(b"", "no checks reported on the 'feat' branch", false),
            ChecksVerdict::NoChecks
        );
        assert_eq!(
            parse_checks_output(b"[]", "", true),
            ChecksVerdict::NoChecks
        );
        assert_eq!(
            parse_checks_output(br#"[{"name":"lint","bucket":"skipping"}]"#, "", true),
            ChecksVerdict::AllSkipped
        );
        assert_eq!(
            parse_checks_output(
                br#"[{"name":"test","bucket":"fail"},{"name":"lint","bucket":"pass"}]"#,
                "",
                false
            ),
            ChecksVerdict::Failed {
                failed_checks: vec!["test".to_owned()]
            }
        );
        assert_eq!(
            parse_checks_output(
                br#"[{"name":"test","bucket":"pending"},{"name":"lint","bucket":"pass"}]"#,
                "",
                false
            ),
            ChecksVerdict::Pending
        );
        assert!(matches!(
            parse_checks_output(b"{bad json", "", true),
            ChecksVerdict::Unreadable { .. }
        ));
        assert!(matches!(
            parse_checks_output(b"", "gh auth login required", false),
            ChecksVerdict::Unreadable { .. }
        ));
        assert_eq!(
            parse_checks_output(
                br#"[{"name":"test","bucket":"pass"},{"name":"lint","bucket":"skipping"}]"#,
                "",
                true
            ),
            ChecksVerdict::Green
        );
    }

    #[test]
    fn evaluate_pr_status_table() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let t1 = t0 + Duration::seconds(59);
        let t2 = t0 + Duration::seconds(60);
        let push_recent = Some(t0 - Duration::seconds(10));
        let push_expired = Some(t0 - Duration::seconds(301));

        let first = evaluate_pr_status(
            sample_pr("abc123"),
            ChecksVerdict::Green,
            "abc123",
            None,
            None,
            t0,
        );
        let obs = match first {
            PrStatus::WaitingCi {
                first_green: Some(obs),
                ..
            } => obs,
            other => panic!("expected WaitingCi with first_green, got {other:?}"),
        };

        assert!(matches!(
            evaluate_pr_status(
                sample_pr("abc123"),
                ChecksVerdict::Green,
                "abc123",
                Some(&obs),
                None,
                t1,
            ),
            PrStatus::WaitingCi { .. }
        ));
        assert!(matches!(
            evaluate_pr_status(
                sample_pr("abc123"),
                ChecksVerdict::Green,
                "abc123",
                Some(&obs),
                None,
                t2,
            ),
            PrStatus::Ready { .. }
        ));

        // Inside 5-min push settle window: HeadChanged and NoChecks wait.
        assert!(matches!(
            evaluate_pr_status(
                sample_pr("old_head"),
                ChecksVerdict::Green,
                "abc123",
                None,
                push_recent,
                t0,
            ),
            PrStatus::WaitingCi {
                first_green: None,
                ..
            }
        ));
        assert!(matches!(
            evaluate_pr_status(
                sample_pr("abc123"),
                ChecksVerdict::NoChecks,
                "abc123",
                None,
                push_recent,
                t0,
            ),
            PrStatus::WaitingCi {
                first_green: None,
                ..
            }
        ));

        // After 5-min push settle window: HeadChanged and NoChecks refuse.
        assert!(matches!(
            evaluate_pr_status(
                sample_pr("old_head"),
                ChecksVerdict::Green,
                "abc123",
                None,
                push_expired,
                t0,
            ),
            PrStatus::HeadChanged { .. }
        ));
        assert!(matches!(
            evaluate_pr_status(
                sample_pr("abc123"),
                ChecksVerdict::NoChecks,
                "abc123",
                None,
                push_expired,
                t0,
            ),
            PrStatus::NoChecks { .. }
        ));

        // BLOCKED with green checks and no review reason -> Blocked.
        let mut blocked = sample_pr("abc123");
        blocked.merge_state_status = "BLOCKED".to_owned();
        blocked.review_decision = None;
        assert!(matches!(
            evaluate_pr_status(
                blocked,
                ChecksVerdict::Green,
                "abc123",
                Some(&obs),
                None,
                t2
            ),
            PrStatus::Blocked { .. }
        ));

        // MERGED without commit -> Unreadable; MERGED at other head -> MergedOtherHead.
        let mut merged_no_commit = sample_pr("abc123");
        merged_no_commit.state = "MERGED".to_owned();
        assert!(matches!(
            evaluate_pr_status(
                merged_no_commit,
                ChecksVerdict::Green,
                "abc123",
                None,
                None,
                t0,
            ),
            PrStatus::Unreadable { .. }
        ));

        let mut merged_other = sample_pr("other_head");
        merged_other.state = "MERGED".to_owned();
        merged_other.merge_commit = Some("mc1".to_owned());
        assert!(matches!(
            evaluate_pr_status(merged_other, ChecksVerdict::Green, "abc123", None, None, t0),
            PrStatus::MergedOtherHead { .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stub_gh_happy_queued_and_fork_exclusion() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let argv_log = dir.path().join("argv.log");
        let gh_path = dir.path().join("gh");

        let script = format!(
            r#"#!/bin/sh
echo "$@" >> "{}"
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  echo '[{{"number":99,"url":"https://github.com/o/r/pull/99","state":"OPEN","isDraft":false,"headRefOid":"fork1","mergeStateStatus":"CLEAN","reviewDecision":null,"mergeCommit":null,"isCrossRepository":true}},{{"number":42,"url":"https://github.com/o/r/pull/42","state":"OPEN","isDraft":false,"headRefOid":"head1","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","mergeCommit":null,"isCrossRepository":false}}]'
  exit 0
fi
if [ "$1" = "repo" ] && [ "$2" = "view" ]; then
  echo '{{"mergeCommitAllowed":false,"squashMergeAllowed":true,"rebaseMergeAllowed":true}}'
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  echo '{{"number":42,"url":"https://github.com/o/r/pull/42","state":"OPEN","isDraft":false,"headRefOid":"head1","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","mergeCommit":null}}'
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "checks" ]; then
  echo '[{{"name":"ci","bucket":"pass"}}]'
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "merge" ]; then
  exit 0
fi
exit 1
"#,
            argv_log.display()
        );
        // Copied by another process: a test forking while this one held the file open for
        // writing would make running it fail with "text file busy".
        let source = dir.path().join("gh.source");
        std::fs::write(&source, script).unwrap();
        let copied = std::process::Command::new("cp")
            .arg(&source)
            .arg(&gh_path)
            .status()
            .unwrap();
        assert!(copied.success());
        std::fs::set_permissions(&gh_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gh = gh_path.to_str().unwrap();
        let pr = ensure_pr(gh, dir.path(), "feat", "main", "Title", &[], "ok")
            .await
            .unwrap();
        assert_eq!(pr.number, 42);

        let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let status1 = poll_pr_status(gh, dir.path(), "42", "head1", None, None, t0).await;
        let obs = match status1 {
            PrStatus::WaitingCi {
                first_green: Some(obs),
                ..
            } => obs,
            other => panic!("expected WaitingCi, got {other:?}"),
        };
        let status2 = poll_pr_status(
            gh,
            dir.path(),
            "42",
            "head1",
            Some(&obs),
            None,
            t0 + Duration::seconds(60),
        )
        .await;
        assert!(matches!(status2, PrStatus::Ready { .. }));

        let merged = merge_pr(gh, dir.path(), 42, "head1").await.unwrap();
        assert!(matches!(merged, PrStatus::Queued { number: 42, .. }));

        let log = std::fs::read_to_string(&argv_log).unwrap();
        assert!(log.contains("pr merge 42 --match-head-commit head1 --squash"));
    }
}
