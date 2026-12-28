//! The pull-request lane as clients read it; `supervisor::pr_lane` fills it.
use serde::{Deserialize, Serialize};

/// Outage causes: `gh` is not installed, `gh` is signed out, GitHub answered the query with
/// errors, or `gh` failed some other way.
pub const OUTAGE_GH_MISSING: &str = "gh_missing";

pub const OUTAGE_GH_UNAUTHENTICATED: &str = "gh_unauthenticated";

/// The status of a lane that was never refreshed: unknown, not "no PR".
pub const NOT_REFRESHED: &str = "not_refreshed";

/// The combined check state of the PR's last commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Success,
    Failure,
    Pending,
    None,
}

impl CheckState {
    pub fn from_rollup(raw: Option<&str>) -> Self {
        match raw {
            Some("SUCCESS") => Self::Success,
            Some("FAILURE" | "ERROR") => Self::Failure,
            Some(_) => Self::Pending,
            None => Self::None,
        }
    }
}

/// One check on the PR's last commit. `truncated_hint` is set on every check of a list GitHub
/// cut at [`CHECKS_PER_PR`], so a reader knows more checks exist than are shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrCheck {
    pub name: String,
    pub state: PrCheckState,
    pub details_url: Option<String>,
    pub truncated_hint: bool,
}

/// Who acts next on a PR. The declaration order is the lane order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrLaneKind {
    /// The owner: a review is requested, or the PR is ready (not a draft, checks green or none).
    WaitsOnOwner,
    /// A live agent session is on the PR's head branch.
    AgentWorking,
    /// Checks fail and no agent is on it.
    Failing,
    /// Checks still running, or a draft nobody is on: nobody needs to act yet.
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    pub url: String,
    pub title: String,
    pub number: u64,
    pub repo: String,
    pub head_ref_name: String,
    pub is_draft: bool,
    pub review_decision: Option<String>,
    pub checks: CheckState,
    /// The individual checks behind `checks`; empty when the PR has none or an older hub
    /// published the lane.
    #[serde(default)]
    pub pr_checks: Vec<PrCheck>,
    /// The owner's review is requested on it.
    pub review_requested: bool,
    pub updated_at: String,
    pub lane: PrLaneKind,
}

/// The lane as clients read it (`GET supervisor/prs`, `panel.prs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrLane {
    pub prs: Vec<PullRequest>,
    /// Why the lane is empty because `gh` failed (`gh_missing`, `gh_unauthenticated`,
    /// `gh_failed`); `None` when the fetch succeeded.
    pub outage: Option<String>,
    pub refreshed_at_ms: i64,
}

impl PrLane {
    /// Same PRs and outage, ignoring when it was refreshed.
    pub fn same_content(&self, other: &Self) -> bool {
        self.prs == other.prs && self.outage == other.outage
    }

    /// The typed reading of `outage`, `prs` and `refreshed_at_ms`.
    pub fn status(&self) -> PrLaneStatus {
        match self.outage.as_deref() {
            Some(OUTAGE_GH_MISSING) => PrLaneStatus::ToolMissing,
            Some(OUTAGE_GH_UNAUTHENTICATED) => PrLaneStatus::Unauthenticated,
            Some(code) => PrLaneStatus::QueryError {
                code: code.to_owned(),
            },
            None if self.refreshed_at_ms == 0 => PrLaneStatus::QueryError {
                code: NOT_REFRESHED.into(),
            },
            None if self.prs.is_empty() => PrLaneStatus::NoPullRequest,
            None => PrLaneStatus::Ok,
        }
    }

    pub fn feed(&self) -> PrLaneFeed {
        PrLaneFeed::from(self.clone())
    }
}

/// Why the lane holds what it holds. Only `Ok` and `NoPullRequest` describe GitHub; the rest say
/// the lane could not be read, so an empty list must not be shown as "nothing waits".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrLaneStatus {
    Ok,
    NoPullRequest,
    ToolMissing,
    Unauthenticated,
    QueryError { code: String },
}

/// The lane with its typed status, as a client should read it: `{status, prs, outage,
/// refreshedAtMs}`. `prs` stays empty whenever the status is not `ok`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrLaneFeed {
    pub status: PrLaneStatus,
    #[serde(flatten)]
    pub lane: PrLane,
}

impl From<PrLane> for PrLaneFeed {
    fn from(lane: PrLane) -> Self {
        Self {
            status: lane.status(),
            lane,
        }
    }
}

/// One check's outcome, from a `CheckRun` (status + conclusion) or a `StatusContext` (state).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrCheckState {
    Passing,
    Failing,
    Pending,
    Neutral,
    Cancelled,
}

impl PrCheckState {
    pub fn from_check_run(status: Option<&str>, conclusion: Option<&str>) -> Self {
        if status != Some("COMPLETED") {
            return Self::Pending;
        }
        match conclusion {
            Some("SUCCESS") => Self::Passing,
            Some("FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE") => Self::Failing,
            Some("CANCELLED") => Self::Cancelled,
            _ => Self::Neutral,
        }
    }

    pub fn from_status_context(state: Option<&str>) -> Self {
        match state {
            Some("SUCCESS") => Self::Passing,
            Some("FAILURE" | "ERROR") => Self::Failing,
            Some("PENDING" | "EXPECTED") => Self::Pending,
            _ => Self::Neutral,
        }
    }
}
