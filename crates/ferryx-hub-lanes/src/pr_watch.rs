//! Watched pull-request auto-wake registry and ETag-aware transition evaluator.
//!
//! Tracks lane/session subscriptions to GitHub pull requests, evaluates meaningful state
//! transitions purely (short-circuiting on HTTP 304 / matching ETags), persists subscriptions and
//! emitted transition dedup keys in SQLite so the same transition never wakes a lane twice, and
//! emits typed [`PrWakeEvent`] notifications into both the lane event stream and the supervisor
//! pending-wake queue.

use std::collections::HashSet;

use async_trait::async_trait;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

use crate::error::{HubError, Result};
use crate::lanes::pull_request::LanePullRequest;
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::{
    insert_wake, require_binding, require_goal, SupervisorRuntime, WakeCause, MAX_ID_CHARS,
};

/// `lane_events.kind` written when a watched PR triggers a lane wake.
pub const PR_WATCH_WAKE_EVENT_KIND: &str = "pr_watch_wake";

const MAX_LANE_ID_CHARS: usize = 256;
const MAX_REPO_CHARS: usize = 256;
const MAX_NAMED_FAILED_CHECKS: usize = 3;

/// Meaningful PR state transitions that can wake a watching lane or supervisor goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrTransition {
    Merged,
    Closed,
    ChecksFailed,
    ChecksPassed,
    ReviewRequested,
    ChangesRequested,
}

impl PrTransition {
    pub const ALL: [Self; 6] = [
        Self::Merged,
        Self::Closed,
        Self::ChecksFailed,
        Self::ChecksPassed,
        Self::ReviewRequested,
        Self::ChangesRequested,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::ChecksFailed => "checks_failed",
            Self::ChecksPassed => "checks_passed",
            Self::ReviewRequested => "review_requested",
            Self::ChangesRequested => "changes_requested",
        }
    }

    pub fn bit(self) -> u32 {
        match self {
            Self::Merged => PrTriggerMask::MERGED_BIT,
            Self::Closed => PrTriggerMask::CLOSED_BIT,
            Self::ChecksFailed => PrTriggerMask::CHECKS_FAILED_BIT,
            Self::ChecksPassed => PrTriggerMask::CHECKS_PASSED_BIT,
            Self::ReviewRequested => PrTriggerMask::REVIEW_REQUESTED_BIT,
            Self::ChangesRequested => PrTriggerMask::CHANGES_REQUESTED_BIT,
        }
    }

    /// Stable deduplication key for this transition at `head_sha`.
    ///
    /// A merge is terminal and deduplicates globally for the PR (`"merged"`). Other transitions
    /// include the normalized head SHA so a replay of the same observation never wakes twice while
    /// a subsequent push that triggers a fresh CI failure or pass still wakes once for the new SHA.
    pub fn dedup_key(self, head_sha: &str) -> String {
        let sha = head_sha.trim();
        match self {
            Self::Merged => "merged".to_owned(),
            _ if sha.is_empty() => self.as_str().to_owned(),
            _ => format!("{}:{sha}", self.as_str()),
        }
    }
}

/// Bitmask selecting which [`PrTransition`] events wake a watching lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PrTriggerMask(u32);

impl PrTriggerMask {
    pub const MERGED_BIT: u32 = 1 << 0;
    pub const CLOSED_BIT: u32 = 1 << 1;
    pub const CHECKS_FAILED_BIT: u32 = 1 << 2;
    pub const CHECKS_PASSED_BIT: u32 = 1 << 3;
    pub const REVIEW_REQUESTED_BIT: u32 = 1 << 4;
    pub const CHANGES_REQUESTED_BIT: u32 = 1 << 5;

    pub const NONE: Self = Self(0);
    pub const ALL: Self = Self(
        Self::MERGED_BIT
            | Self::CLOSED_BIT
            | Self::CHECKS_FAILED_BIT
            | Self::CHECKS_PASSED_BIT
            | Self::REVIEW_REQUESTED_BIT
            | Self::CHANGES_REQUESTED_BIT,
    );

    pub const fn from_bits_truncate(bits: u32) -> Self {
        Self(bits & Self::ALL.0)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub fn from_transition(transition: PrTransition) -> Self {
        Self(transition.bit())
    }

    pub fn from_transitions(transitions: impl IntoIterator<Item = PrTransition>) -> Self {
        let mut bits = 0u32;
        for transition in transitions {
            bits |= transition.bit();
        }
        Self(bits)
    }

    pub fn contains(self, transition: PrTransition) -> bool {
        (self.0 & transition.bit()) != 0
    }

    pub fn with(self, transition: PrTransition) -> Self {
        Self(self.0 | transition.bit())
    }

    pub fn without(self, transition: PrTransition) -> Self {
        Self(self.0 & !transition.bit())
    }
}

impl Default for PrTriggerMask {
    fn default() -> Self {
        Self::ALL
    }
}

/// Normalized pull-request lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrLifecycleState {
    Open,
    Closed,
    Merged,
}

impl PrLifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            "merged" => Some(Self::Merged),
            _ => None,
        }
    }
}

/// Rolled-up CI check state on the PR head commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrChecksRollup {
    #[default]
    None,
    Pending,
    Passing,
    Failing,
}

impl PrChecksRollup {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "passing" | "success" | "green" | "passed" => Self::Passing,
            "failing" | "failure" | "failed" | "error" => Self::Failing,
            "pending" | "expected" | "running" | "in_progress" | "queued" => Self::Pending,
            _ => Self::None,
        }
    }
}

/// GitHub PR review decision state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrReviewState {
    #[default]
    None,
    ReviewRequired,
    Approved,
    ChangesRequested,
    Commented,
}

impl PrReviewState {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "REVIEW_REQUIRED" => Self::ReviewRequired,
            "APPROVED" => Self::Approved,
            "CHANGES_REQUESTED" => Self::ChangesRequested,
            "COMMENTED" => Self::Commented,
            _ => Self::None,
        }
    }
}

/// Snapshot of a watched PR as observed from GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrObservedState {
    pub state: PrLifecycleState,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub checks: PrChecksRollup,
    #[serde(default)]
    pub review_decision: PrReviewState,
    #[serde(default)]
    pub review_requested: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// HTTP ETag returned by the upstream API (strong `"..."` or weak `W/"..."`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

impl PrObservedState {
    pub fn open(head_sha: impl Into<String>) -> Self {
        Self {
            state: PrLifecycleState::Open,
            head_sha: head_sha.into(),
            checks: PrChecksRollup::None,
            review_decision: PrReviewState::None,
            review_requested: false,
            failed_checks: Vec::new(),
            url: None,
            title: None,
            etag: None,
        }
    }

    pub fn from_lane_pr(pr: &LanePullRequest) -> Self {
        Self {
            state: PrLifecycleState::parse(&pr.state).unwrap_or(PrLifecycleState::Open),
            head_sha: pr.head_sha.clone().unwrap_or_default(),
            checks: pr
                .checks_state
                .as_deref()
                .map(PrChecksRollup::parse)
                .unwrap_or(PrChecksRollup::None),
            review_decision: PrReviewState::None,
            review_requested: false,
            failed_checks: Vec::new(),
            url: (!pr.url.is_empty()).then(|| pr.url.clone()),
            title: (!pr.title.is_empty()).then(|| pr.title.clone()),
            etag: None,
        }
    }
}

/// Result of one conditional PR fetch (`If-None-Match` aware).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PrFetchResult {
    /// Upstream answered HTTP 304 Not Modified: nothing changed.
    NotModified {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        etag: Option<String>,
    },
    /// Upstream returned a full PR snapshot (HTTP 200).
    Snapshot(PrObservedState),
}

/// Normalizes an HTTP ETag for weak comparison (RFC 9110 §8.8.3.2), stripping an optional `W/`
/// prefix and surrounding whitespace. Returns `None` for empty inputs.
pub fn normalize_etag(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("W/")
        .or_else(|| trimmed.strip_prefix("w/"))
        .unwrap_or(trimmed)
        .trim();
    (!stripped.is_empty()).then_some(stripped)
}

/// True when both sides carry a non-empty ETag with the same opaque tag (weak comparison).
pub fn etags_match(left: Option<&str>, right: Option<&str>) -> bool {
    match (
        left.and_then(normalize_etag),
        right.and_then(normalize_etag),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Pure ETag-aware diff evaluator between a previous observed PR snapshot and the latest fetch.
///
/// * `PrFetchResult::NotModified` immediately short-circuits with zero transitions.
/// * A `Snapshot` whose ETag matches `prev.etag` short-circuits with zero transitions.
/// * On a first observation (`prev == None`), an open PR establishes a baseline without emitting
///   spurious wakes, while an already-terminal (`Merged` / `Closed`) PR emits its terminal event.
/// * When `prev` is `Some`, detects meaningful state transitions (`Merged`, `Closed`,
///   `ChecksFailed`, `ChecksPassed`, `ReviewRequested`, `ChangesRequested`), re-triggering CI
///   verdicts when a new head SHA lands.
pub fn evaluate_pr_transition(
    prev: Option<&PrObservedState>,
    next: &PrFetchResult,
) -> Vec<PrTransition> {
    let next_state = match next {
        PrFetchResult::NotModified { .. } => return Vec::new(),
        PrFetchResult::Snapshot(snapshot) => snapshot,
    };

    let Some(prev_state) = prev else {
        return match next_state.state {
            PrLifecycleState::Merged => vec![PrTransition::Merged],
            PrLifecycleState::Closed => vec![PrTransition::Closed],
            PrLifecycleState::Open => Vec::new(),
        };
    };

    if etags_match(prev_state.etag.as_deref(), next_state.etag.as_deref()) {
        return Vec::new();
    }

    match next_state.state {
        PrLifecycleState::Merged => {
            if prev_state.state != PrLifecycleState::Merged {
                return vec![PrTransition::Merged];
            }
            return Vec::new();
        }
        PrLifecycleState::Closed => {
            if prev_state.state == PrLifecycleState::Open {
                return vec![PrTransition::Closed];
            }
            return Vec::new();
        }
        PrLifecycleState::Open => {}
    }

    let mut transitions = Vec::new();
    let head_changed =
        !next_state.head_sha.trim().is_empty() && prev_state.head_sha != next_state.head_sha;

    if next_state.checks == PrChecksRollup::Failing
        && (prev_state.checks != PrChecksRollup::Failing || head_changed)
    {
        transitions.push(PrTransition::ChecksFailed);
    }

    if next_state.checks == PrChecksRollup::Passing
        && (prev_state.checks != PrChecksRollup::Passing || head_changed)
    {
        transitions.push(PrTransition::ChecksPassed);
    }

    let newly_review_requested = (next_state.review_requested && !prev_state.review_requested)
        || (next_state.review_decision == PrReviewState::ReviewRequired
            && prev_state.review_decision != PrReviewState::ReviewRequired);
    if newly_review_requested {
        transitions.push(PrTransition::ReviewRequested);
    }

    if next_state.review_decision == PrReviewState::ChangesRequested
        && prev_state.review_decision != PrReviewState::ChangesRequested
    {
        transitions.push(PrTransition::ChangesRequested);
    }

    transitions
}

/// Concise, actionable wake context emitted for a transition.
pub fn format_wake_context(
    pr_number: u64,
    transition: PrTransition,
    head_sha: &str,
    failed_checks: &[String],
) -> String {
    let sha = short_sha(head_sha);
    match transition {
        PrTransition::Merged => format!("PR #{pr_number} merged — ready to settle/clean up"),
        PrTransition::Closed => {
            format!("PR #{pr_number} closed without merge — review or clean up lane")
        }
        PrTransition::ChecksFailed => {
            let named: Vec<&str> = failed_checks
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .take(MAX_NAMED_FAILED_CHECKS)
                .collect();
            if named.is_empty() {
                format!("PR #{pr_number} CI check failed on {sha}")
            } else {
                let extra = failed_checks.len().saturating_sub(named.len());
                if extra > 0 {
                    format!(
                        "PR #{pr_number} CI check failed on {sha} ({}, +{extra} more)",
                        named.join(", ")
                    )
                } else {
                    format!(
                        "PR #{pr_number} CI check failed on {sha} ({})",
                        named.join(", ")
                    )
                }
            }
        }
        PrTransition::ChecksPassed => {
            format!("PR #{pr_number} CI checks passed on {sha} — ready for review/merge")
        }
        PrTransition::ReviewRequested => {
            format!("PR #{pr_number} review requested — waiting on reviewer feedback")
        }
        PrTransition::ChangesRequested => {
            format!("PR #{pr_number} changes requested on {sha} — address review feedback")
        }
    }
}

fn short_sha(sha: &str) -> &str {
    let trimmed = sha.trim();
    if trimmed.is_empty() {
        return "unknown";
    }
    let end = trimmed
        .char_indices()
        .nth(7)
        .map_or(trimmed.len(), |(idx, _)| idx);
    &trimmed[..end]
}

/// Typed wake event emitted into the supervisor/lane wake path when a watched PR transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrWakeEvent {
    pub event_id: String,
    pub watch_id: String,
    pub lane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub repo: String,
    pub pr_number: u64,
    pub transition: PrTransition,
    pub head_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub context: String,
    pub observed_at: String,
}

/// Parameters to create or update a persisted PR watch subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchPrRequest {
    pub lane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub repo: String,
    pub pr_number: u64,
    #[serde(default)]
    pub trigger_mask: PrTriggerMask,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_state: Option<PrObservedState>,
}

/// Persisted PR watch subscription row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrWatchSubscription {
    pub watch_id: String,
    pub lane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub repo: String,
    pub pr_number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_state: Option<PrLifecycleState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_snapshot: Option<PrObservedState>,
    pub trigger_mask: PrTriggerMask,
    pub active: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Conditional PR fetch source seam used by [`PrWatchRegistry::poll_once`].
///
/// Production adapters pass `if_none_match` as an `If-None-Match` HTTP header and run any
/// blocking subprocess/IO off the async reactor.
#[async_trait]
pub trait PrWatchSource: Send + Sync {
    async fn fetch(
        &self,
        repo: &str,
        pr_number: u64,
        if_none_match: Option<&str>,
    ) -> Result<PrFetchResult>;
}

/// Summary of one [`PrWatchRegistry::poll_once`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrWatchPollReport {
    pub checked: usize,
    pub not_modified: usize,
    pub woken: usize,
    pub failed: usize,
    pub failed_watches: Vec<String>,
    pub events: Vec<PrWakeEvent>,
}

type WatchRow = (
    String,
    String,
    Option<String>,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
    String,
    String,
);

const WATCH_COLUMNS: &str = "watch_id, lane_id, session_id, repo, pr_number, etag, last_state, \
     last_head_sha, last_snapshot_json, trigger_mask, active, created_at, updated_at";

fn watch_from_row(row: WatchRow) -> Result<PrWatchSubscription> {
    let (
        watch_id,
        lane_id,
        session_id,
        repo,
        pr_number,
        etag,
        last_state,
        last_head_sha,
        last_snapshot_json,
        trigger_mask,
        active,
        created_at,
        updated_at,
    ) = row;
    let pr_number = u64::try_from(pr_number)
        .map_err(|_| HubError::message(format!("negative pr_number {pr_number} in pr_watch")))?;
    let last_state = last_state.as_deref().and_then(PrLifecycleState::parse);
    let last_snapshot = match last_snapshot_json {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str::<PrObservedState>(&raw).ok(),
        _ => None,
    };
    let mask = PrTriggerMask::from_bits_truncate(u32::try_from(trigger_mask).unwrap_or(0));
    Ok(PrWatchSubscription {
        watch_id,
        lane_id,
        session_id,
        repo,
        pr_number,
        etag,
        last_state,
        last_head_sha,
        last_snapshot,
        trigger_mask: mask,
        active: active != 0,
        created_at,
        updated_at,
    })
}

fn validate_watch_request(req: &WatchPrRequest) -> Result<()> {
    let lane_id = req.lane_id.trim();
    if lane_id.is_empty() || lane_id.len() > MAX_LANE_ID_CHARS {
        return Err(HubError::message(format!(
            "invalid watch lane_id {:?}",
            req.lane_id
        )));
    }
    let repo = req.repo.trim();
    let Some((owner, name)) = repo.split_once('/') else {
        return Err(HubError::message(format!(
            "invalid watch repo {:?}: expected owner/repo",
            req.repo
        )));
    };
    if owner.is_empty()
        || name.is_empty()
        || name.contains('/')
        || repo.len() > MAX_REPO_CHARS
        || repo.chars().any(char::is_whitespace)
    {
        return Err(HubError::message(format!(
            "invalid watch repo {:?}: expected owner/repo",
            req.repo
        )));
    }
    if req.pr_number == 0 || i64::try_from(req.pr_number).is_err() {
        return Err(HubError::message("pr_number must be positive"));
    }
    Ok(())
}

fn build_wake_event_id(watch_id: &str, transition: PrTransition, head_sha: &str) -> String {
    let dedup = transition.dedup_key(head_sha);
    let raw = format!("pr-watch:{watch_id}:{dedup}");
    if raw.len() <= MAX_ID_CHARS {
        raw
    } else {
        format!("pr-watch:{}", crate::archive::sha256_hex(raw.as_bytes()))
    }
}

/// Durable registry for watched PR subscriptions, ETag state, transition deduplication, and
/// supervisor/lane wake emission.
#[derive(Clone)]
pub struct PrWatchRegistry {
    pool: SqlitePool,
}

impl PrWatchRegistry {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Creates the PR watch tables idempotently so any hub SQLite pool can host watches without
    /// altering core schema migrations.
    pub async fn ensure_schema(&self) -> Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS pr_watch_subscriptions (
                watch_id TEXT PRIMARY KEY,
                lane_id TEXT NOT NULL,
                session_id TEXT,
                repo TEXT NOT NULL,
                pr_number INTEGER NOT NULL CHECK(pr_number > 0),
                etag TEXT,
                last_state TEXT,
                last_head_sha TEXT,
                last_snapshot_json TEXT,
                trigger_mask INTEGER NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(lane_id, repo, pr_number)
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_pr_watch_repo_pr
             ON pr_watch_subscriptions(repo, pr_number) WHERE active = 1",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_pr_watch_lane
             ON pr_watch_subscriptions(lane_id)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS pr_watch_emitted_transitions (
                watch_id TEXT NOT NULL REFERENCES pr_watch_subscriptions(watch_id) ON DELETE CASCADE,
                dedup_key TEXT NOT NULL,
                transition TEXT NOT NULL,
                event_id TEXT NOT NULL,
                emitted_at TEXT NOT NULL,
                PRIMARY KEY (watch_id, dedup_key)
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Persists (or reactivates/updates) a PR watch subscription for `(lane_id, repo, pr_number)`.
    pub async fn subscribe(&self, req: WatchPrRequest) -> Result<PrWatchSubscription> {
        validate_watch_request(&req)?;
        self.ensure_schema().await?;
        let now = now_rfc3339();
        let watch_id = Uuid::new_v4().to_string();
        let lane_id = req.lane_id.trim().to_owned();
        let repo = req.repo.trim().to_owned();
        let pr_number = i64::try_from(req.pr_number)
            .map_err(|_| HubError::message("pr_number out of range"))?;
        let trigger_mask = i64::from(req.trigger_mask.bits());

        let (etag, last_state, last_head_sha, last_snapshot_json) = match &req.initial_state {
            Some(snap) => (
                snap.etag.clone(),
                Some(snap.state.as_str().to_owned()),
                (!snap.head_sha.is_empty()).then(|| snap.head_sha.clone()),
                Some(
                    serde_json::to_string(snap)
                        .map_err(|e| HubError::message(format!("serialize pr snapshot: {e}")))?,
                ),
            ),
            None => (None, None, None, None),
        };

        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO pr_watch_subscriptions(
                 watch_id, lane_id, session_id, repo, pr_number, etag, last_state,
                 last_head_sha, last_snapshot_json, trigger_mask, active, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?)
             ON CONFLICT(lane_id, repo, pr_number) DO UPDATE SET
                 session_id = COALESCE(excluded.session_id, pr_watch_subscriptions.session_id),
                 trigger_mask = excluded.trigger_mask,
                 active = 1,
                 etag = COALESCE(pr_watch_subscriptions.etag, excluded.etag),
                 last_state = COALESCE(pr_watch_subscriptions.last_state, excluded.last_state),
                 last_head_sha = COALESCE(pr_watch_subscriptions.last_head_sha, excluded.last_head_sha),
                 last_snapshot_json = COALESCE(pr_watch_subscriptions.last_snapshot_json, excluded.last_snapshot_json),
                 updated_at = excluded.updated_at",
        )
        .bind(&watch_id)
        .bind(&lane_id)
        .bind(&req.session_id)
        .bind(&repo)
        .bind(pr_number)
        .bind(&etag)
        .bind(&last_state)
        .bind(&last_head_sha)
        .bind(&last_snapshot_json)
        .bind(trigger_mask)
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await?;

        let sql = format!(
            "SELECT {WATCH_COLUMNS} FROM pr_watch_subscriptions
             WHERE lane_id = ? AND repo = ? AND pr_number = ?"
        );
        let row: WatchRow = sqlx::query_as(&sql)
            .bind(&lane_id)
            .bind(&repo)
            .bind(pr_number)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        watch_from_row(row)
    }

    /// Marks the watch subscription inactive for `(lane_id, repo, pr_number)`. Returns `true` if
    /// an active watch was deactivated. Dedup records stay intact so re-subscribing never replays
    /// already-emitted wakes.
    pub async fn unsubscribe(&self, lane_id: &str, repo: &str, pr_number: u64) -> Result<bool> {
        self.ensure_schema().await?;
        let pr_number =
            i64::try_from(pr_number).map_err(|_| HubError::message("pr_number out of range"))?;
        let updated = sqlx::query(
            "UPDATE pr_watch_subscriptions SET active = 0, updated_at = ?
             WHERE lane_id = ? AND repo = ? AND pr_number = ? AND active = 1",
        )
        .bind(now_rfc3339())
        .bind(lane_id.trim())
        .bind(repo.trim())
        .bind(pr_number)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    /// Marks a watch subscription inactive by `watch_id`.
    pub async fn unsubscribe_by_id(&self, watch_id: &str) -> Result<bool> {
        self.ensure_schema().await?;
        let updated = sqlx::query(
            "UPDATE pr_watch_subscriptions SET active = 0, updated_at = ?
             WHERE watch_id = ? AND active = 1",
        )
        .bind(now_rfc3339())
        .bind(watch_id)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn get(
        &self,
        lane_id: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Option<PrWatchSubscription>> {
        self.ensure_schema().await?;
        let pr_number =
            i64::try_from(pr_number).map_err(|_| HubError::message("pr_number out of range"))?;
        let sql = format!(
            "SELECT {WATCH_COLUMNS} FROM pr_watch_subscriptions
             WHERE lane_id = ? AND repo = ? AND pr_number = ?"
        );
        let row: Option<WatchRow> = sqlx::query_as(&sql)
            .bind(lane_id.trim())
            .bind(repo.trim())
            .bind(pr_number)
            .fetch_optional(&self.pool)
            .await?;
        row.map(watch_from_row).transpose()
    }

    pub async fn get_by_id(&self, watch_id: &str) -> Result<Option<PrWatchSubscription>> {
        self.ensure_schema().await?;
        let sql = format!("SELECT {WATCH_COLUMNS} FROM pr_watch_subscriptions WHERE watch_id = ?");
        let row: Option<WatchRow> = sqlx::query_as(&sql)
            .bind(watch_id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(watch_from_row).transpose()
    }

    pub async fn list_active(&self) -> Result<Vec<PrWatchSubscription>> {
        self.ensure_schema().await?;
        let sql = format!(
            "SELECT {WATCH_COLUMNS} FROM pr_watch_subscriptions
             WHERE active = 1 ORDER BY repo, pr_number, lane_id"
        );
        let rows: Vec<WatchRow> = sqlx::query_as(&sql).fetch_all(&self.pool).await?;
        rows.into_iter().map(watch_from_row).collect()
    }

    pub async fn list_for_lane(&self, lane_id: &str) -> Result<Vec<PrWatchSubscription>> {
        self.ensure_schema().await?;
        let sql = format!(
            "SELECT {WATCH_COLUMNS} FROM pr_watch_subscriptions
             WHERE lane_id = ? AND active = 1 ORDER BY repo, pr_number"
        );
        let rows: Vec<WatchRow> = sqlx::query_as(&sql)
            .bind(lane_id.trim())
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(watch_from_row).collect()
    }

    pub async fn list_for_pr(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PrWatchSubscription>> {
        self.ensure_schema().await?;
        let pr_number =
            i64::try_from(pr_number).map_err(|_| HubError::message("pr_number out of range"))?;
        let sql = format!(
            "SELECT {WATCH_COLUMNS} FROM pr_watch_subscriptions
             WHERE repo = ? AND pr_number = ? AND active = 1 ORDER BY lane_id"
        );
        let rows: Vec<WatchRow> = sqlx::query_as(&sql)
            .bind(repo.trim())
            .bind(pr_number)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(watch_from_row).collect()
    }

    pub async fn has_emitted(&self, watch_id: &str, dedup_key: &str) -> Result<bool> {
        self.ensure_schema().await?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM pr_watch_emitted_transitions
                WHERE watch_id = ? AND dedup_key = ?
            )",
        )
        .bind(watch_id)
        .bind(dedup_key)
        .fetch_one(&self.pool)
        .await?;
        Ok(exists)
    }

    /// Evaluates one fetch result against a single watch subscription, persists the updated ETag
    /// and snapshot atomically, deduplicates every transition, and emits typed [`PrWakeEvent`]s
    /// into both `lane_events` and `supervisor_pending_wakes`.
    pub async fn record_fetch(
        &self,
        watch_id: &str,
        fetch: &PrFetchResult,
        observed_at: &str,
        rt: Option<&SupervisorRuntime>,
    ) -> Result<Vec<PrWakeEvent>> {
        DateTime::parse_from_rfc3339(observed_at).map_err(|_| {
            HubError::message(format!(
                "pr_watch: observed_at is not RFC 3339: {observed_at}"
            ))
        })?;
        self.ensure_schema().await?;

        let mut tx = self.pool.begin_write().await?;
        let (events, woken_goals) =
            record_fetch_in_tx(&mut tx, watch_id, fetch, observed_at).await?;
        tx.commit().await?;

        notify_after_commit(&events, &woken_goals, rt);
        Ok(events)
    }

    /// Evaluates one fetch result against every active watch on `(repo, pr_number)`.
    pub async fn record_fetch_for_pr(
        &self,
        repo: &str,
        pr_number: u64,
        fetch: &PrFetchResult,
        observed_at: &str,
        rt: Option<&SupervisorRuntime>,
    ) -> Result<Vec<PrWakeEvent>> {
        DateTime::parse_from_rfc3339(observed_at).map_err(|_| {
            HubError::message(format!(
                "pr_watch: observed_at is not RFC 3339: {observed_at}"
            ))
        })?;
        self.ensure_schema().await?;
        let watches = self.list_for_pr(repo, pr_number).await?;
        let mut all_events = Vec::new();
        let mut all_goals = Vec::new();

        let mut tx = self.pool.begin_write().await?;
        for watch in &watches {
            let (events, goals) =
                record_fetch_in_tx(&mut tx, &watch.watch_id, fetch, observed_at).await?;
            all_events.extend(events);
            all_goals.extend(goals);
        }
        tx.commit().await?;

        notify_after_commit(&all_events, &all_goals, rt);
        Ok(all_events)
    }

    /// Single deterministic pass over all active watches using `source` and injected clock
    /// `observed_at`, forwarding each watch's persisted ETag as `If-None-Match`.
    pub async fn poll_once(
        &self,
        source: &dyn PrWatchSource,
        observed_at: &str,
        rt: Option<&SupervisorRuntime>,
    ) -> Result<PrWatchPollReport> {
        DateTime::parse_from_rfc3339(observed_at).map_err(|_| {
            HubError::message(format!(
                "pr_watch: observed_at is not RFC 3339: {observed_at}"
            ))
        })?;
        self.ensure_schema().await?;
        let active = self.list_active().await?;
        let mut report = PrWatchPollReport::default();

        for watch in active {
            report.checked += 1;
            let fetched = match source
                .fetch(&watch.repo, watch.pr_number, watch.etag.as_deref())
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    tracing::warn!(
                        watch_id = %watch.watch_id,
                        repo = %watch.repo,
                        pr_number = watch.pr_number,
                        %error,
                        "watched PR fetch failed"
                    );
                    report.failed += 1;
                    report.failed_watches.push(watch.watch_id);
                    continue;
                }
            };
            if matches!(fetched, PrFetchResult::NotModified { .. }) {
                report.not_modified += 1;
            }
            let events = self
                .record_fetch(&watch.watch_id, &fetched, observed_at, rt)
                .await?;
            report.woken += events.len();
            report.events.extend(events);
        }

        Ok(report)
    }
}

async fn record_fetch_in_tx(
    tx: &mut SqliteConnection,
    watch_id: &str,
    fetch: &PrFetchResult,
    observed_at: &str,
) -> Result<(Vec<PrWakeEvent>, Vec<String>)> {
    let sql = format!("SELECT {WATCH_COLUMNS} FROM pr_watch_subscriptions WHERE watch_id = ?");
    let row: Option<WatchRow> = sqlx::query_as(&sql)
        .bind(watch_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        return Err(HubError::message(format!("pr watch {watch_id} not found")));
    };
    let watch = watch_from_row(row)?;
    if !watch.active {
        return Ok((Vec::new(), Vec::new()));
    }

    let prev = watch.last_snapshot.clone().or_else(|| {
        watch.last_state.map(|state| PrObservedState {
            state,
            head_sha: watch.last_head_sha.clone().unwrap_or_default(),
            checks: PrChecksRollup::None,
            review_decision: PrReviewState::None,
            review_requested: false,
            failed_checks: Vec::new(),
            url: None,
            title: None,
            etag: watch.etag.clone(),
        })
    });

    let transitions = evaluate_pr_transition(prev.as_ref(), fetch);

    match fetch {
        PrFetchResult::NotModified { etag } => {
            if let Some(new_etag) = etag.as_deref().filter(|e| !e.trim().is_empty()) {
                sqlx::query(
                    "UPDATE pr_watch_subscriptions SET etag = ?, updated_at = ? WHERE watch_id = ?",
                )
                .bind(new_etag)
                .bind(observed_at)
                .bind(&watch.watch_id)
                .execute(&mut *tx)
                .await?;
            }
            Ok((Vec::new(), Vec::new()))
        }
        PrFetchResult::Snapshot(snapshot) => {
            let effective_etag = snapshot
                .etag
                .clone()
                .filter(|e| !e.trim().is_empty())
                .or_else(|| watch.etag.clone());
            let mut stored_snapshot = snapshot.clone();
            stored_snapshot.etag = effective_etag.clone();
            let snapshot_json = serde_json::to_string(&stored_snapshot)
                .map_err(|e| HubError::message(format!("serialize pr snapshot: {e}")))?;
            let head_sha_opt =
                (!snapshot.head_sha.trim().is_empty()).then(|| snapshot.head_sha.clone());

            sqlx::query(
                "UPDATE pr_watch_subscriptions
                 SET etag = ?, last_state = ?, last_head_sha = ?, last_snapshot_json = ?, updated_at = ?
                 WHERE watch_id = ?",
            )
            .bind(&effective_etag)
            .bind(snapshot.state.as_str())
            .bind(&head_sha_opt)
            .bind(&snapshot_json)
            .bind(observed_at)
            .bind(&watch.watch_id)
            .execute(&mut *tx)
            .await?;

            let mut events = Vec::new();
            let mut woken_goals = Vec::new();

            for transition in transitions {
                if !watch.trigger_mask.contains(transition) {
                    continue;
                }
                let dedup_key = transition.dedup_key(&snapshot.head_sha);
                let event_id = build_wake_event_id(&watch.watch_id, transition, &snapshot.head_sha);

                let inserted = sqlx::query(
                    "INSERT OR IGNORE INTO pr_watch_emitted_transitions(
                         watch_id, dedup_key, transition, event_id, emitted_at
                     ) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(&watch.watch_id)
                .bind(&dedup_key)
                .bind(transition.as_str())
                .bind(&event_id)
                .bind(observed_at)
                .execute(&mut *tx)
                .await?;

                if inserted.rows_affected() == 0 {
                    continue;
                }

                let context = format_wake_context(
                    watch.pr_number,
                    transition,
                    &snapshot.head_sha,
                    &snapshot.failed_checks,
                );
                let event = PrWakeEvent {
                    event_id,
                    watch_id: watch.watch_id.clone(),
                    lane_id: watch.lane_id.clone(),
                    session_id: watch.session_id.clone(),
                    repo: watch.repo.clone(),
                    pr_number: watch.pr_number,
                    transition,
                    head_sha: snapshot.head_sha.clone(),
                    url: snapshot.url.clone(),
                    context,
                    observed_at: observed_at.to_owned(),
                };

                emit_lane_event_in_tx(&mut *tx, &event).await?;
                if let Some(goal_id) = emit_supervisor_wake_in_tx(&mut *tx, &event).await? {
                    woken_goals.push(goal_id);
                }
                events.push(event);
            }

            Ok((events, woken_goals))
        }
    }
}

async fn emit_lane_event_in_tx(tx: &mut SqliteConnection, event: &PrWakeEvent) -> Result<()> {
    let lead: Option<String> =
        sqlx::query_scalar("SELECT lead_session_key FROM lanes WHERE key = ?")
            .bind(&event.lane_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(lead_session_key) = lead else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&event.lane_id)
    .bind(lead_session_key)
    .bind(PR_WATCH_WAKE_EVENT_KIND)
    .bind(&event.context)
    .bind(&event.observed_at)
    .bind(&event.observed_at)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

async fn emit_supervisor_wake_in_tx(
    tx: &mut SqliteConnection,
    event: &PrWakeEvent,
) -> Result<Option<String>> {
    let goal_id: Option<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals
         WHERE lane_key = ? AND run_state NOT IN ('completed', 'cancelled')
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&event.lane_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(goal_id) = goal_id else {
        return Ok(None);
    };
    let goal = require_goal(&mut *tx, &goal_id).await?;
    let binding = require_binding(&mut *tx, &goal_id).await?;
    insert_wake(
        &mut *tx,
        &goal,
        binding.generation,
        WakeCause::Report,
        &event.event_id,
        &event.observed_at,
    )
    .await?;
    Ok(Some(goal_id))
}

fn notify_after_commit(
    events: &[PrWakeEvent],
    woken_goals: &[String],
    rt: Option<&SupervisorRuntime>,
) {
    if events.is_empty() {
        return;
    }
    crate::runtime_signals::nudge();
    if let Some(rt) = rt {
        let mut seen = HashSet::new();
        for goal_id in woken_goals {
            if seen.insert(goal_id.as_str()) {
                rt.changes().announce(goal_id);
            }
        }
        if !woken_goals.is_empty() {
            rt.poke_wakes();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goals::contract::RequirementSpec;
    use crate::goals::types::GoalMode;
    use crate::supervisor::{
        admit_request, bind_project_host, create_project, ensure_identity, pending_wakes,
        AdmitRequest, ChannelProvider, ExecutionKind, ExecutionTarget,
    };

    const T0: &str = "2027-01-02T05:00:00Z";
    const T1: &str = "2027-01-02T05:01:00Z";
    const T2: &str = "2027-01-02T05:02:00Z";
    const T3: &str = "2027-01-02T05:03:00Z";

    fn snap(
        state: PrLifecycleState,
        head_sha: &str,
        checks: PrChecksRollup,
        review_decision: PrReviewState,
        review_requested: bool,
        etag: Option<&str>,
    ) -> PrObservedState {
        PrObservedState {
            state,
            head_sha: head_sha.to_owned(),
            checks,
            review_decision,
            review_requested,
            failed_checks: if checks == PrChecksRollup::Failing {
                vec!["cargo-test".to_owned()]
            } else {
                Vec::new()
            },
            url: Some("https://github.com/acme/ferryx/pull/42".to_owned()),
            title: Some("Add PR auto-wake".to_owned()),
            etag: etag.map(str::to_owned),
        }
    }

    #[test]
    fn evaluate_pr_transition_detects_all_six_meaningful_transitions() {
        let base = snap(
            PrLifecycleState::Open,
            "1111111aaaa",
            PrChecksRollup::Pending,
            PrReviewState::None,
            false,
            Some("\"etag-1\""),
        );

        // 1. Merged
        let merged = snap(
            PrLifecycleState::Merged,
            "1111111aaaa",
            PrChecksRollup::Passing,
            PrReviewState::Approved,
            false,
            Some("\"etag-2\""),
        );
        assert_eq!(
            evaluate_pr_transition(Some(&base), &PrFetchResult::Snapshot(merged)),
            vec![PrTransition::Merged]
        );

        // 2. Closed
        let closed = snap(
            PrLifecycleState::Closed,
            "1111111aaaa",
            PrChecksRollup::Pending,
            PrReviewState::None,
            false,
            Some("\"etag-2\""),
        );
        assert_eq!(
            evaluate_pr_transition(Some(&base), &PrFetchResult::Snapshot(closed)),
            vec![PrTransition::Closed]
        );

        // 3. ChecksFailed
        let failed = snap(
            PrLifecycleState::Open,
            "1111111aaaa",
            PrChecksRollup::Failing,
            PrReviewState::None,
            false,
            Some("\"etag-2\""),
        );
        assert_eq!(
            evaluate_pr_transition(Some(&base), &PrFetchResult::Snapshot(failed)),
            vec![PrTransition::ChecksFailed]
        );

        // 4. ChecksPassed
        let passed = snap(
            PrLifecycleState::Open,
            "1111111aaaa",
            PrChecksRollup::Passing,
            PrReviewState::None,
            false,
            Some("\"etag-2\""),
        );
        assert_eq!(
            evaluate_pr_transition(Some(&base), &PrFetchResult::Snapshot(passed)),
            vec![PrTransition::ChecksPassed]
        );

        // 5. ReviewRequested
        let review_req = snap(
            PrLifecycleState::Open,
            "1111111aaaa",
            PrChecksRollup::Pending,
            PrReviewState::ReviewRequired,
            true,
            Some("\"etag-2\""),
        );
        assert_eq!(
            evaluate_pr_transition(Some(&base), &PrFetchResult::Snapshot(review_req)),
            vec![PrTransition::ReviewRequested]
        );

        // 6. ChangesRequested
        let changes_req = snap(
            PrLifecycleState::Open,
            "1111111aaaa",
            PrChecksRollup::Pending,
            PrReviewState::ChangesRequested,
            false,
            Some("\"etag-2\""),
        );
        assert_eq!(
            evaluate_pr_transition(Some(&base), &PrFetchResult::Snapshot(changes_req)),
            vec![PrTransition::ChangesRequested]
        );
    }

    #[test]
    fn evaluate_pr_transition_handles_etag_short_circuit_and_304() {
        let prev = snap(
            PrLifecycleState::Open,
            "aaaa111",
            PrChecksRollup::Pending,
            PrReviewState::None,
            false,
            Some("W/\"abc123\""),
        );

        // HTTP 304 Not Modified always produces zero transitions.
        assert!(evaluate_pr_transition(
            Some(&prev),
            &PrFetchResult::NotModified {
                etag: Some("W/\"abc123\"".to_owned())
            }
        )
        .is_empty());

        // Matching strong/weak ETag short-circuits without emitting transitions.
        let same_etag_snapshot = snap(
            PrLifecycleState::Merged,
            "aaaa111",
            PrChecksRollup::Passing,
            PrReviewState::Approved,
            false,
            Some("\"abc123\""),
        );
        assert!(etags_match(
            prev.etag.as_deref(),
            same_etag_snapshot.etag.as_deref()
        ));
        assert!(
            evaluate_pr_transition(Some(&prev), &PrFetchResult::Snapshot(same_etag_snapshot))
                .is_empty()
        );

        // Different ETag evaluates semantic diff normally.
        let new_etag_snapshot = snap(
            PrLifecycleState::Merged,
            "aaaa111",
            PrChecksRollup::Passing,
            PrReviewState::Approved,
            false,
            Some("W/\"def456\""),
        );
        assert_eq!(
            evaluate_pr_transition(Some(&prev), &PrFetchResult::Snapshot(new_etag_snapshot)),
            vec![PrTransition::Merged]
        );
    }

    #[test]
    fn evaluate_pr_transition_retriggers_checks_only_on_new_head_sha() {
        let failed_sha1 = snap(
            PrLifecycleState::Open,
            "1111111aaaa",
            PrChecksRollup::Failing,
            PrReviewState::ChangesRequested,
            false,
            Some("\"e1\""),
        );
        // Same SHA still failing, different ETag -> no duplicate ChecksFailed or ChangesRequested.
        let still_failed_sha1 = snap(
            PrLifecycleState::Open,
            "1111111aaaa",
            PrChecksRollup::Failing,
            PrReviewState::ChangesRequested,
            false,
            Some("\"e2\""),
        );
        assert!(evaluate_pr_transition(
            Some(&failed_sha1),
            &PrFetchResult::Snapshot(still_failed_sha1)
        )
        .is_empty());

        // New commit SHA also failing CI -> emits ChecksFailed for the new SHA,
        // while keeping ChangesRequested quiet (already in ChangesRequested before push).
        let failed_sha2 = snap(
            PrLifecycleState::Open,
            "2222222bbbb",
            PrChecksRollup::Failing,
            PrReviewState::ChangesRequested,
            false,
            Some("\"e3\""),
        );
        assert_eq!(
            evaluate_pr_transition(Some(&failed_sha1), &PrFetchResult::Snapshot(failed_sha2)),
            vec![PrTransition::ChecksFailed]
        );
    }

    #[test]
    fn evaluate_pr_transition_first_observation_baselines_open_and_fires_terminal() {
        let open = snap(
            PrLifecycleState::Open,
            "aaaa111",
            PrChecksRollup::Failing,
            PrReviewState::ChangesRequested,
            true,
            Some("\"e1\""),
        );
        assert!(evaluate_pr_transition(None, &PrFetchResult::Snapshot(open)).is_empty());

        let merged = snap(
            PrLifecycleState::Merged,
            "aaaa111",
            PrChecksRollup::Passing,
            PrReviewState::Approved,
            false,
            Some("\"e2\""),
        );
        assert_eq!(
            evaluate_pr_transition(None, &PrFetchResult::Snapshot(merged)),
            vec![PrTransition::Merged]
        );
    }

    #[test]
    fn wake_context_formatting_is_concise_and_actionable() {
        assert_eq!(
            format_wake_context(42, PrTransition::Merged, "abc1234567890", &[]),
            "PR #42 merged — ready to settle/clean up"
        );
        assert_eq!(
            format_wake_context(42, PrTransition::ChecksFailed, "abc1234567890", &[]),
            "PR #42 CI check failed on abc1234"
        );
        assert_eq!(
            format_wake_context(
                42,
                PrTransition::ChecksFailed,
                "abc1234567890",
                &["clippy".to_owned(), "unit-tests".to_owned()],
            ),
            "PR #42 CI check failed on abc1234 (clippy, unit-tests)"
        );
    }

    async fn insert_lane(pool: &SqlitePool, key: &str) {
        sqlx::query(
            "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status,
                 done_signals, last_activity_at)
             VALUES(?, 'Watch lane', 'lead-1', '/repo', 'sess-1', 'working', '[]', ?)",
        )
        .bind(key)
        .bind(T0)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn registry_persists_subscription_and_deduplicates_transitions_never_waking_twice() {
        let pool = crate::storage::memory().await.unwrap();
        insert_lane(&pool, "lane-pr").await;
        let registry = PrWatchRegistry::new(pool.clone());

        let initial = snap(
            PrLifecycleState::Open,
            "abc12349999",
            PrChecksRollup::Pending,
            PrReviewState::None,
            false,
            Some("W/\"v1\""),
        );
        let sub = registry
            .subscribe(WatchPrRequest {
                lane_id: "lane-pr".to_owned(),
                session_id: Some("sess-1".to_owned()),
                repo: "acme/ferryx".to_owned(),
                pr_number: 42,
                trigger_mask: PrTriggerMask::ALL,
                initial_state: Some(initial.clone()),
            })
            .await
            .unwrap();
        assert_eq!(sub.etag.as_deref(), Some("W/\"v1\""));
        assert_eq!(sub.last_state, Some(PrLifecycleState::Open));
        assert_eq!(sub.last_head_sha.as_deref(), Some("abc12349999"));

        // 304 Not Modified emits nothing and preserves ETag.
        let not_mod = registry
            .record_fetch(
                &sub.watch_id,
                &PrFetchResult::NotModified { etag: None },
                T1,
                None,
            )
            .await
            .unwrap();
        assert!(not_mod.is_empty());

        // CI failure wakes once.
        let failed = snap(
            PrLifecycleState::Open,
            "abc12349999",
            PrChecksRollup::Failing,
            PrReviewState::None,
            false,
            Some("W/\"v2\""),
        );
        let first = registry
            .record_fetch(
                &sub.watch_id,
                &PrFetchResult::Snapshot(failed.clone()),
                T1,
                None,
            )
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].transition, PrTransition::ChecksFailed);
        assert!(first[0]
            .context
            .contains("PR #42 CI check failed on abc1234"));

        // Replaying the same transition (even after state flicker back to Pending -> Failing on the
        // same SHA) NEVER wakes the lane a second time.
        let pending_again = snap(
            PrLifecycleState::Open,
            "abc12349999",
            PrChecksRollup::Pending,
            PrReviewState::None,
            false,
            Some("W/\"v3\""),
        );
        assert!(registry
            .record_fetch(
                &sub.watch_id,
                &PrFetchResult::Snapshot(pending_again),
                T2,
                None
            )
            .await
            .unwrap()
            .is_empty());

        let failed_replay = snap(
            PrLifecycleState::Open,
            "abc12349999",
            PrChecksRollup::Failing,
            PrReviewState::None,
            false,
            Some("W/\"v4\""),
        );
        let replay = registry
            .record_fetch(
                &sub.watch_id,
                &PrFetchResult::Snapshot(failed_replay),
                T3,
                None,
            )
            .await
            .unwrap();
        assert!(
            replay.is_empty(),
            "same transition on same SHA must never wake twice"
        );

        // Verify persisted lane_events has exactly 1 wake event.
        let lane_events: Vec<(String, String)> = sqlx::query_as(
            "SELECT kind, body FROM lane_events WHERE lane_key = 'lane-pr' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(lane_events.len(), 1);
        assert_eq!(lane_events[0].0, PR_WATCH_WAKE_EVENT_KIND);
        assert!(lane_events[0]
            .1
            .contains("PR #42 CI check failed on abc1234"));

        // Merged wakes once and never again even if reset/replayed.
        let merged = snap(
            PrLifecycleState::Merged,
            "abc12349999",
            PrChecksRollup::Passing,
            PrReviewState::Approved,
            false,
            Some("W/\"v5\""),
        );
        let merged_events = registry
            .record_fetch(&sub.watch_id, &PrFetchResult::Snapshot(merged), T3, None)
            .await
            .unwrap();
        assert_eq!(merged_events.len(), 1);
        assert_eq!(merged_events[0].transition, PrTransition::Merged);
        assert_eq!(
            merged_events[0].context,
            "PR #42 merged — ready to settle/clean up"
        );
        assert!(registry.has_emitted(&sub.watch_id, "merged").await.unwrap());
    }

    #[tokio::test]
    async fn registry_respects_trigger_mask_and_emits_supervisor_pending_wake() {
        let pool = crate::storage::memory().await.unwrap();
        let rt = SupervisorRuntime::new();
        let identity = ensure_identity(&pool, "owner@example.com").await.unwrap();
        let project = create_project(
            &pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/acme/ferryx",
        )
        .await
        .unwrap();
        bind_project_host(&pool, &project.project_id, "local", "/repo/.git")
            .await
            .unwrap();
        let admission = admit_request(
            &pool,
            rt.as_ref(),
            &AdmitRequest {
                supervisor_id: identity.supervisor_id.clone(),
                owner_principal: "owner@example.com".to_owned(),
                source_adapter: ChannelProvider::DESKTOP,
                source_message_id: "msg-pr-watch-1".to_owned(),
                body: "Watch PR #42".to_owned(),
                project_id: project.project_id.clone(),
                channel_binding_id: None,
                target: ExecutionTarget {
                    kind: ExecutionKind::Pty,
                    host_id: "local".to_owned(),
                },
                title: "PR #42 watch".to_owned(),
                cwd: "/repo".to_owned(),
                instruction: "Wait for PR #42".to_owned(),
                requirements: vec![RequirementSpec {
                    id: "r1".to_owned(),
                    text: "PR merged".to_owned(),
                    verifier: "test:true".to_owned(),
                }],
                mode: GoalMode::Supervised,
                turn_limit: 5,
                operation_grant: Vec::new(),
            },
        )
        .await
        .unwrap();
        let receipt = admission.receipt;

        let registry = PrWatchRegistry::new(pool.clone());
        // Subscribe ONLY for Merged (ignoring ChecksFailed).
        let sub = registry
            .subscribe(WatchPrRequest {
                lane_id: receipt.lane_key.clone(),
                session_id: Some("sess-sv".to_owned()),
                repo: "acme/ferryx".to_owned(),
                pr_number: 42,
                trigger_mask: PrTriggerMask::from_transition(PrTransition::Merged),
                initial_state: Some(snap(
                    PrLifecycleState::Open,
                    "deadbeef0000",
                    PrChecksRollup::Pending,
                    PrReviewState::None,
                    false,
                    Some("\"e1\""),
                )),
            })
            .await
            .unwrap();

        // ChecksFailed is filtered out by trigger_mask -> zero wakes.
        let failed = snap(
            PrLifecycleState::Open,
            "deadbeef0000",
            PrChecksRollup::Failing,
            PrReviewState::None,
            false,
            Some("\"e2\""),
        );
        assert!(registry
            .record_fetch(
                &sub.watch_id,
                &PrFetchResult::Snapshot(failed),
                T1,
                Some(rt.as_ref())
            )
            .await
            .unwrap()
            .is_empty());

        // Merged passes trigger_mask -> enqueues supervisor_pending_wakes row!
        let merged = snap(
            PrLifecycleState::Merged,
            "deadbeef0000",
            PrChecksRollup::Passing,
            PrReviewState::Approved,
            false,
            Some("\"e3\""),
        );
        let events = registry
            .record_fetch(
                &sub.watch_id,
                &PrFetchResult::Snapshot(merged),
                T2,
                Some(rt.as_ref()),
            )
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].transition, PrTransition::Merged);

        let due = DateTime::parse_from_rfc3339(T3)
            .unwrap()
            .with_timezone(&chrono::Utc);
        let wakes = pending_wakes(&pool, due, 10).await.unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].goal_id, receipt.goal_id);
        assert_eq!(wakes[0].cause, WakeCause::Report);
        assert_eq!(wakes[0].event_id, events[0].event_id);
    }

    struct ScriptedSource {
        responses: std::sync::Mutex<Vec<(Option<String>, Result<PrFetchResult>)>>,
    }

    #[async_trait]
    impl PrWatchSource for ScriptedSource {
        async fn fetch(
            &self,
            _repo: &str,
            _pr_number: u64,
            if_none_match: Option<&str>,
        ) -> Result<PrFetchResult> {
            let mut guard = self.responses.lock().unwrap();
            let (expected_etag, response) = guard.remove(0);
            assert_eq!(
                if_none_match,
                expected_etag.as_deref(),
                "source must receive the persisted ETag as If-None-Match"
            );
            response
        }
    }

    #[tokio::test]
    async fn poll_once_forwards_etag_and_handles_304_and_transition() {
        let pool = crate::storage::memory().await.unwrap();
        let registry = PrWatchRegistry::new(pool);

        registry
            .subscribe(WatchPrRequest {
                lane_id: "lane-poll".to_owned(),
                session_id: None,
                repo: "acme/ferryx".to_owned(),
                pr_number: 7,
                trigger_mask: PrTriggerMask::ALL,
                initial_state: Some(snap(
                    PrLifecycleState::Open,
                    "cafe0001",
                    PrChecksRollup::Pending,
                    PrReviewState::None,
                    false,
                    Some("W/\"etag-a\""),
                )),
            })
            .await
            .unwrap();

        let source = ScriptedSource {
            responses: std::sync::Mutex::new(vec![
                (
                    Some("W/\"etag-a\"".to_owned()),
                    Ok(PrFetchResult::NotModified {
                        etag: Some("W/\"etag-a\"".to_owned()),
                    }),
                ),
                (
                    Some("W/\"etag-a\"".to_owned()),
                    Ok(PrFetchResult::Snapshot(snap(
                        PrLifecycleState::Open,
                        "cafe0001",
                        PrChecksRollup::Passing,
                        PrReviewState::None,
                        false,
                        Some("W/\"etag-b\""),
                    ))),
                ),
            ]),
        };

        let r1 = registry.poll_once(&source, T1, None).await.unwrap();
        assert_eq!(r1.checked, 1);
        assert_eq!(r1.not_modified, 1);
        assert_eq!(r1.woken, 0);

        let r2 = registry.poll_once(&source, T2, None).await.unwrap();
        assert_eq!(r2.checked, 1);
        assert_eq!(r2.not_modified, 0);
        assert_eq!(r2.woken, 1);
        assert_eq!(r2.events[0].transition, PrTransition::ChecksPassed);

        let persisted = registry
            .get("lane-poll", "acme/ferryx", 7)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.etag.as_deref(), Some("W/\"etag-b\""));
    }
}
