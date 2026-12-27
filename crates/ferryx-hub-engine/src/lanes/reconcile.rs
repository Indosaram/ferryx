//! Startup reconciliation of open lanes and the lead's bounded recovery summary.
//!
//! A hub generation starts with whatever the previous one left in `lanes`: a lane may have a
//! recorded close intent, may be paused, may point at a session that died with its process, or
//! may never have been kicked off at all. This module finishes the decidable cases before any
//! new work is admitted, reports a lost lane once to its lead, and leaves the worktree in place
//! so a human can recover the work.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::Notify;

use super::pause;
use super::settle_close::{self, CloseRequest};
use super::settle_stop::SessionStopper;
use super::state::{self, LaneStatus};
use crate::agent_control::{AgentControl, AgentOp};
use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

/// Hard cap on the lead's recovery summary, in UTF-8 bytes.
pub const RECOVERY_SUMMARY_MAX_BYTES: usize = 8192;

/// `hub_meta` key holding the summary the lead session is opened with.
pub const SUMMARY_META_KEY: &str = "lead:recovery_summary";

/// Event kind of a lane whose session is gone.
pub const LOST_KIND: &str = "lane_lost";

/// Event kind of a lane that was never confirmed kicked off.
pub const UNCONFIRMED_KIND: &str = "lane_unconfirmed";

const SUMMARY_ROWS_LIMIT: i64 = 50;
const TRANSCRIPT_TAIL: i64 = 5;
const TRANSCRIPT_LINE_CHARS: usize = 240;
const TRUNCATION_MARKER: &str = "\n[summary truncated]\n";

const NOT_OPEN: &str = "('closed','verified_done','failed')";

/// Admission latch closed from the moment a hub generation opens its pool until startup
/// reconciliation has finished. New work waits on it; a failed reconciliation keeps it closed
/// so work is never admitted against lanes nobody has looked at.
#[derive(Debug)]
pub struct StartupLatch {
    ready: AtomicBool,
    notify: Notify,
}

/// Returned by [`StartupLatch::check`] while reconciliation is still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("startup reconciliation has not finished; new work is not admitted yet")]
pub struct StartupPending;

impl StartupLatch {
    /// A closed latch, shared by the hub and every admission caller.
    pub fn closed() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Opens the latch for every waiter and future caller.
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Non-blocking admission check.
    pub fn check(&self) -> std::result::Result<(), StartupPending> {
        if self.is_ready() {
            Ok(())
        } else {
            Err(StartupPending)
        }
    }

    /// Waits until reconciliation finishes. The notify future is armed before the second check,
    /// so a `mark_ready` between the check and the await is never lost.
    pub async fn wait_ready(&self) {
        while !self.is_ready() {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_ready() {
                return;
            }
            notified.await;
        }
    }
}

impl Default for StartupLatch {
    fn default() -> Self {
        Self {
            ready: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }
}

fn latch_slot() -> &'static Mutex<Option<Arc<StartupLatch>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<StartupLatch>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Installs a fresh closed latch for this hub generation, replacing a previous generation's.
pub fn install_startup_latch() -> Arc<StartupLatch> {
    let latch = StartupLatch::closed();
    *latch_slot().lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&latch));
    latch
}

/// The installed latch, if a hub generation installed one.
pub fn startup_latch() -> Option<Arc<StartupLatch>> {
    latch_slot()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// True when no latch is installed (unit tests, tools) or reconciliation finished.
pub fn startup_ready() -> bool {
    startup_latch().is_none_or(|latch| latch.is_ready())
}

/// Blocks new work until the generation's reconciliation finishes. Without an installed latch
/// (unit tests) admission is immediate.
pub async fn await_startup() {
    if let Some(latch) = startup_latch() {
        latch.wait_ready().await;
    }
}

/// Liveness probe for one lane session. Production uses agent control's `list`; tests inject a
/// recorder. `Err` means the identity is unknown, never that the session is gone.
#[async_trait]
pub trait LaneProbe: Send + Sync {
    async fn alive(&self, host_id: Option<&str>, session_id: &str) -> Result<bool>;
}

/// [`LaneProbe`] over agent control.
pub struct AgentControlProbe(pub Arc<dyn AgentControl>);

#[async_trait]
impl LaneProbe for AgentControlProbe {
    async fn alive(&self, host_id: Option<&str>, session_id: &str) -> Result<bool> {
        let reply = self.0.execute(host_id, AgentOp::List).await?;
        session_alive(&reply, session_id)
    }
}

fn text_field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|name| value.get(*name).and_then(Value::as_str))
}

/// Whether `session_id` appears in an agent-control `list` reply as a live session. A reply
/// without a `sessions` array is an error: an unknown identity must never be read as lost.
pub fn session_alive(reply: &Value, session_id: &str) -> Result<bool> {
    let sessions = reply
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or_else(|| HubError::message("agent control list reply has no sessions array"))?;
    for session in sessions {
        let id = text_field(session, &["sessionId", "session_id", "id"]);
        if id != Some(session_id) {
            continue;
        }
        let state = text_field(session, &["state", "status"]).unwrap_or_default();
        let terminal = matches!(
            state,
            "exited" | "ended" | "closed" | "gone" | "dead" | "stopped"
        );
        return Ok(!terminal);
    }
    Ok(false)
}

/// Clears the pane id of a queued or blocked lane whose recorded pane is gone: a legacy lane left
/// blocked with the id of a pane that no longer runs is detached, not live, so it can be adopted.
/// A pane the probe reports alive stays attached (an adoption keeps refusing it), and a probe
/// that cannot answer changes nothing: an unknown identity is never read as lost. The clear is
/// conditional on the pane id and status the probe saw, so a lane that moved meanwhile keeps its
/// pane. Returns whether the pane id was cleared.
pub async fn detach_dead_pane(
    pool: &SqlitePool,
    lane_key: &str,
    probe: &dyn LaneProbe,
) -> Result<bool> {
    let lane: Option<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT status, host_id, omo_thread_id FROM lanes WHERE key = ?")
            .bind(lane_key)
            .fetch_optional(pool)
            .await?;
    let Some((status, host, Some(pane))) = lane else {
        return Ok(false);
    };
    let detachable =
        status == LaneStatus::Queued.as_str() || status == LaneStatus::Blocked.as_str();
    if !detachable || pane.trim().is_empty() {
        return Ok(false);
    }
    let host = host.filter(|host| !host.is_empty());
    match probe.alive(host.as_deref(), pane.trim()).await {
        Ok(false) => {}
        Ok(true) => return Ok(false),
        Err(error) => {
            tracing::warn!(lane = %lane_key, %error, "the lane's pane was not probed; it stays attached");
            return Ok(false);
        }
    }
    let cleared = sqlx::query(
        "UPDATE lanes SET omo_thread_id = NULL, updated_at = ?
          WHERE key = ? AND omo_thread_id = ? AND status = ?",
    )
    .bind(now_rfc3339())
    .bind(lane_key)
    .bind(&pane)
    .bind(&status)
    .execute(pool)
    .await?
    .rows_affected()
        == 1;
    if cleared {
        tracing::info!(lane = %lane_key, pane = %pane, "a {status} lane's pane is gone; its pane id was cleared");
    }
    Ok(cleared)
}

/// What startup reconciliation did with each open lane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub resumed: usize,
    pub reattached: usize,
    pub lost: usize,
    pub failed: usize,
    pub parked: usize,
    pub left: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Resumed,
    Reattached,
    Lost,
    Failed,
    Parked,
    Left,
}

impl ReconcileReport {
    fn count(&mut self, step: Step) {
        match step {
            Step::Resumed => self.resumed += 1,
            Step::Reattached => self.reattached += 1,
            Step::Lost => self.lost += 1,
            Step::Failed => self.failed += 1,
            Step::Parked => self.parked += 1,
            Step::Left => self.left += 1,
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct OpenLane {
    key: String,
    title: String,
    cwd: String,
    status: String,
    host_id: Option<String>,
    omo_thread_id: Option<String>,
}

/// Reconciles every open lane once: recorded close intents finish, paused lanes stay parked,
/// confirmed sessions are probed, and a lane whose session is gone (or was never kicked off)
/// fails with one event to its lead and no retry. The worktree is never removed here.
pub async fn reconcile_open_lanes(
    pool: &SqlitePool,
    probe: &dyn LaneProbe,
    stopper: Option<&dyn SessionStopper>,
) -> Result<ReconcileReport> {
    let lanes: Vec<OpenLane> = sqlx::query_as(&format!(
        "SELECT key, title, cwd, status, host_id, omo_thread_id
           FROM lanes WHERE status NOT IN {NOT_OPEN}
          ORDER BY created_at, key"
    ))
    .fetch_all(pool)
    .await?;
    let mut report = ReconcileReport::default();
    for lane in &lanes {
        match reconcile_one(pool, lane, probe, stopper).await {
            Ok(step) => report.count(step),
            Err(error) => {
                tracing::warn!(lane = %lane.key, %error, "an open lane was not reconciled; it stays as it was");
                report.left += 1;
            }
        }
        if let Err(error) = sqlx::query("UPDATE lanes SET last_reconciled_at = ? WHERE key = ?")
            .bind(now_rfc3339())
            .bind(&lane.key)
            .execute(pool)
            .await
        {
            tracing::warn!(lane = %lane.key, %error, "the lane's reconcile stamp was not written");
        }
    }
    Ok(report)
}

async fn reconcile_one(
    pool: &SqlitePool,
    lane: &OpenLane,
    probe: &dyn LaneProbe,
    stopper: Option<&dyn SessionStopper>,
) -> Result<Step> {
    if settle_close::close_intent(pool, &lane.key).await?.is_some() {
        if lane.status == LaneStatus::Queued.as_str() {
            return fail_lane(
                pool,
                lane,
                "a close intent was recorded on a queued lane with no kickoff",
                UNCONFIRMED_KIND,
                &format!("reconcile:unconfirmed:{}", lane.key),
            )
            .await;
        }
        settle_close::finish_close(
            pool,
            CloseRequest {
                key: &lane.key,
                reason: "reconcile: recorded close intent",
                resumed: true,
                stopper,
            },
        )
        .await?;
        return Ok(Step::Resumed);
    }
    if pause::is_paused(pool, &lane.key).await? {
        return Ok(Step::Parked);
    }
    if lane.status == LaneStatus::Blocked.as_str() {
        // A blocked lane may wait on the owner without any worker session, so it is not a
        // startup failure; a pane id it still records for a pane that is gone is cleared, so
        // the lane reads as detached (and can be adopted).
        detach_dead_pane(pool, &lane.key, probe).await?;
        return Ok(Step::Left);
    }
    if lane.status == LaneStatus::DoneClaimed.as_str()
        || lane.status == LaneStatus::NotDone.as_str()
    {
        // A claim belongs to the settlement driver.
        return Ok(Step::Left);
    }
    let session = lane
        .omo_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|session| !session.is_empty());
    let Some(session) = session else {
        return fail_lane(
            pool,
            lane,
            "no confirmed kickoff session was recorded",
            UNCONFIRMED_KIND,
            &format!("reconcile:unconfirmed:{}", lane.key),
        )
        .await;
    };
    let host = lane.host_id.as_deref().filter(|host| !host.is_empty());
    match probe.alive(host, session).await {
        Ok(true) => {
            tracing::info!(lane = %lane.key, session, "an open lane's session is alive; reattached");
            Ok(Step::Reattached)
        }
        Ok(false) => lost_lane(pool, lane, session).await,
        Err(error) => {
            tracing::warn!(
                lane = %lane.key,
                session,
                %error,
                "an open lane's session identity is unknown; the lane is left intact"
            );
            Ok(Step::Left)
        }
    }
}

async fn fail_lane(
    pool: &SqlitePool,
    lane: &OpenLane,
    reason: &str,
    kind: &str,
    source_event_id: &str,
) -> Result<Step> {
    state::transition(pool, &lane.key, LaneStatus::Failed, Some(reason)).await?;
    let body = format!(
        "lane {} ({}) failed during startup reconciliation: {}.\nNo automatic retry was started. The worktree is kept at {}.",
        lane.key, lane.title, reason, lane.cwd
    );
    settle_close::announce(pool, &lane.key, kind, &body, Some(source_event_id)).await?;
    Ok(Step::Failed)
}

async fn lost_lane(pool: &SqlitePool, lane: &OpenLane, session: &str) -> Result<Step> {
    let reason = format!("reconcile: session {session} is gone");
    state::transition(pool, &lane.key, LaneStatus::Failed, Some(&reason)).await?;
    let tail = transcript_tail(pool, &lane.key)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(lane = %lane.key, %error, "the lane's transcript tail was not read");
            "(unavailable)".to_owned()
        });
    let body = format!(
        "lane {} ({}) was lost during startup reconciliation: session {} is no longer alive.\nNo automatic retry was started. The worktree is kept at {}.\nLast transcript:\n{}",
        lane.key, lane.title, session, lane.cwd, tail
    );
    settle_close::announce(
        pool,
        &lane.key,
        LOST_KIND,
        &body,
        Some(&format!("reconcile:lost:{}", lane.key)),
    )
    .await?;
    Ok(Step::Lost)
}

/// The last few transcript lines, one line each, truncated per line so the event body stays
/// small even when a worker wrote a wall of text.
async fn transcript_tail(pool: &SqlitePool, key: &str) -> Result<String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT role, text FROM lane_transcript WHERE lane_key = ?
          ORDER BY id DESC LIMIT ?",
    )
    .bind(key)
    .bind(TRANSCRIPT_TAIL)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok("(none)".to_owned());
    }
    let mut lines = Vec::with_capacity(rows.len());
    for (role, text) in rows.into_iter().rev() {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let text: String = text.chars().take(TRANSCRIPT_LINE_CHARS).collect();
        lines.push(format!("[{role}] {text}"));
    }
    Ok(lines.join("\n"))
}

/// Builds the lead's recovery summary. Never longer than
/// [`RECOVERY_SUMMARY_MAX_BYTES`] bytes; truncation happens on a UTF-8 boundary.
pub async fn build_lead_recovery_summary(pool: &SqlitePool) -> Result<String> {
    let lanes: Vec<(String, String, String)> = sqlx::query_as(&format!(
        "SELECT key, status, title FROM lanes WHERE status NOT IN {NOT_OPEN}
          ORDER BY created_at, key LIMIT ?"
    ))
    .bind(SUMMARY_ROWS_LIMIT)
    .fetch_all(pool)
    .await?;
    let requests: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT r.source_adapter, r.source_message_id, substr(r.body, 1, 160), g.lane_key, g.run_state
           FROM supervisor_requests r JOIN supervisor_goals g ON g.goal_id = r.goal_id
           JOIN lanes l ON l.key = g.lane_key
          WHERE l.status NOT IN ('verified_done','closed','failed')
          ORDER BY r.id DESC LIMIT ?",
    )
    .bind(SUMMARY_ROWS_LIMIT)
    .fetch_all(pool)
    .await?;
    let questions: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT question_id, adapter, missing, substr(draft_json, 1, 160)
           FROM supervisor_questions WHERE status = 'open' ORDER BY created_at, question_id LIMIT ?",
    )
    .bind(SUMMARY_ROWS_LIMIT)
    .fetch_all(pool)
    .await?;
    let damaged = damaged_records(pool).await?;

    let mut summary = String::new();
    summary.push_str("Ferryx lead recovery summary\n");
    summary.push_str(&format!("open lanes: {}\n", lanes.len()));
    summary.push_str("\nOPEN LANES\n");
    if lanes.is_empty() {
        summary.push_str("(none)\n");
    } else {
        for (key, status, title) in &lanes {
            summary.push_str(&format!("- {key} [{status}] {title}\n"));
        }
    }
    summary.push_str("\nOPEN REQUESTS\n");
    if requests.is_empty() {
        summary.push_str("(none)\n");
    } else {
        for (adapter, message, body, lane, state) in &requests {
            summary.push_str(&format!(
                "- {lane} ({adapter} {message}): next step: {}; request: {body}\n",
                next_step(state)
            ));
        }
    }
    summary.push_str("\nOPEN QUESTIONS\n");
    if questions.is_empty() {
        summary.push_str("(none)\n");
    } else {
        for (id, adapter, missing, draft) in &questions {
            summary.push_str(&format!(
                "- question {id} ({adapter}, missing {missing}): {draft}\n"
            ));
        }
    }
    summary.push_str("\nDAMAGED RECORDS\n");
    if damaged.is_empty() {
        summary.push_str("(none)\n");
    } else {
        for record in &damaged {
            summary.push_str(&format!("- {record}\n"));
        }
    }
    Ok(clamp_summary(summary))
}

fn next_step(run_state: &str) -> &'static str {
    match run_state {
        "ready" => "dispatch the goal",
        "dispatching" => "await the dispatch receipt",
        "running" => "await the worker's report",
        "waiting_children" => "await the child work",
        "waiting_event" => "await the named event",
        "awaiting_owner" => "owner decision required",
        "verifying" => "verify the done claim",
        "paused" => "resume when the owner allows",
        "degraded" => "repair the degraded run",
        "delivery_uncertain" => "resolve the uncertain delivery",
        _ => "inspect the run",
    }
}

async fn damaged_records(pool: &SqlitePool) -> Result<Vec<String>> {
    let mut damaged = Vec::new();
    let invalid: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM lanes WHERE close_intent_json IS NOT NULL
           AND NOT json_valid(close_intent_json) ORDER BY key LIMIT 20",
    )
    .fetch_all(pool)
    .await?;
    for key in invalid {
        damaged.push(format!("lane {key}: close_intent_json is not valid JSON"));
    }
    let unbound: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT key FROM lanes WHERE close_intent_json IS NOT NULL
           AND json_valid(close_intent_json) AND status NOT IN {NOT_OPEN}
          ORDER BY key LIMIT 20"
    ))
    .fetch_all(pool)
    .await?;
    for key in unbound {
        if settle_close::close_intent(pool, &key).await?.is_none() {
            damaged.push(format!(
                "lane {key}: close intent no longer matches the lane's claim"
            ));
        }
    }
    let cwdless: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT key FROM lanes WHERE trim(cwd) = '' AND status NOT IN {NOT_OPEN}
          ORDER BY key LIMIT 20"
    ))
    .fetch_all(pool)
    .await?;
    for key in cwdless {
        damaged.push(format!("lane {key}: open lane has no cwd"));
    }
    // A goal with no lane row has no lifecycle authority to read: its own terminal run state
    // is all that says whether it is still open.
    let orphans: Vec<String> = sqlx::query_scalar(
        "SELECT g.goal_id FROM supervisor_goals g LEFT JOIN lanes l ON l.key = g.lane_key
          WHERE l.key IS NULL AND g.run_state NOT IN ('completed','cancelled')
          ORDER BY g.goal_id LIMIT 20",
    )
    .fetch_all(pool)
    .await?;
    for goal in orphans {
        damaged.push(format!("goal {goal}: no lane row for the open goal"));
    }
    Ok(damaged)
}

/// Clamps `summary` to [`RECOVERY_SUMMARY_MAX_BYTES`] without splitting a character. The marker
/// only appears when something was actually removed.
pub fn clamp_summary(mut summary: String) -> String {
    if summary.len() <= RECOVERY_SUMMARY_MAX_BYTES {
        return summary;
    }
    let keep = RECOVERY_SUMMARY_MAX_BYTES - TRUNCATION_MARKER.len();
    let mut end = keep;
    while end > 0 && !summary.is_char_boundary(end) {
        end -= 1;
    }
    summary.truncate(end);
    summary.push_str(TRUNCATION_MARKER);
    summary
}

/// Stores the summary in `hub_meta` so a supervisor installed after the hub opened can load it.
pub async fn persist_lead_recovery_summary(pool: &SqlitePool, summary: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(SUMMARY_META_KEY)
    .bind(summary)
    .execute(pool)
    .await?;
    Ok(())
}

/// The summary persisted by the last hub generation, if any.
pub async fn load_lead_recovery_summary(pool: &SqlitePool) -> Result<Option<String>> {
    let summary: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(SUMMARY_META_KEY)
        .fetch_optional(pool)
        .await?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeProbe {
        alive: Vec<String>,
        fail: bool,
    }

    impl FakeProbe {
        fn with_alive(ids: &[&str]) -> Self {
            Self {
                alive: ids.iter().map(|id| (*id).to_owned()).collect(),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                alive: Vec::new(),
                fail: true,
            }
        }
    }

    #[async_trait]
    impl LaneProbe for FakeProbe {
        async fn alive(&self, _host: Option<&str>, session_id: &str) -> Result<bool> {
            if self.fail {
                return Err(HubError::message("agent control is down"));
            }
            Ok(self.alive.iter().any(|id| id == session_id))
        }
    }

    #[derive(Default)]
    struct RecordedStopper(Mutex<Vec<String>>);

    #[async_trait]
    impl SessionStopper for RecordedStopper {
        async fn stop(&self, _host: Option<&str>, session_id: &str, _lane: &str) -> Result<()> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(session_id.to_owned());
            Ok(())
        }
    }

    async fn lane(pool: &SqlitePool, key: &str, status: &str, session: Option<&str>, cwd: &str) {
        state::insert_lane(pool, key, "a title", "lead-1", cwd, "[]")
            .await
            .unwrap();
        sqlx::query("UPDATE lanes SET status = ?, omo_thread_id = ? WHERE key = ?")
            .bind(status)
            .bind(session)
            .bind(key)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn status(pool: &SqlitePool, key: &str) -> String {
        sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
            .bind(key)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn events(pool: &SqlitePool, key: &str) -> Vec<(String, String)> {
        sqlx::query_as("SELECT kind, body FROM lane_events WHERE lane_key = ? ORDER BY id")
            .bind(key)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    fn intent() -> String {
        serde_json::json!({
            "at": "2026-01-02T00:00:00Z",
            "evidence": "done",
            "close_at": "2026-01-02T00:00:00Z",
            "claim_at": null,
            "contract_revision": null,
        })
        .to_string()
    }

    #[tokio::test]
    async fn an_alive_session_is_reattached_and_keeps_its_status() {
        let pool = crate::storage::memory().await.unwrap();
        lane(&pool, "w-a", "working", Some("s1"), "/work/a").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::with_alive(&["s1"]), None)
            .await
            .unwrap();
        assert_eq!(report.reattached, 1);
        assert_eq!(report.lost, 0);
        assert_eq!(status(&pool, "w-a").await, "working");
        assert!(events(&pool, "w-a").await.is_empty());
        let stamped: Option<String> =
            sqlx::query_scalar("SELECT last_reconciled_at FROM lanes WHERE key = 'w-a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(stamped.is_some());
    }

    #[tokio::test]
    async fn a_gone_session_fails_once_with_the_transcript_tail() {
        let pool = crate::storage::memory().await.unwrap();
        let dir =
            std::env::temp_dir().join(format!("ferryx-reconcile-lost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("work.txt"), "kept").unwrap();
        lane(
            &pool,
            "w-lost",
            "working",
            Some("s-gone"),
            &dir.to_string_lossy(),
        )
        .await;
        for line in 1..=7 {
            sqlx::query("INSERT INTO lane_transcript(lane_key, at, role, text) VALUES(?,?,?,?)")
                .bind("w-lost")
                .bind("2026-01-02T00:00:00Z")
                .bind("thread_post")
                .bind(format!("line-{line}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        let report = reconcile_open_lanes(&pool, &FakeProbe::default(), None)
            .await
            .unwrap();
        assert_eq!(report.lost, 1);
        assert_eq!(status(&pool, "w-lost").await, "failed");
        let evs = events(&pool, "w-lost").await;
        assert_eq!(evs.len(), 1, "one lost event");
        assert_eq!(evs[0].0, LOST_KIND);
        assert!(evs[0].1.contains("session s-gone is no longer alive"));
        assert!(evs[0].1.contains("line-7"), "tail keeps the newest line");
        assert!(!evs[0].1.contains("line-1"), "tail keeps only five lines");
        assert!(dir.join("work.txt").exists(), "the worktree is left intact");
        let again = reconcile_open_lanes(&pool, &FakeProbe::default(), None)
            .await
            .unwrap();
        assert_eq!(again.lost, 0, "a failed lane is not open");
        assert_eq!(events(&pool, "w-lost").await.len(), 1, "no second event");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_queued_lane_without_a_kickoff_fails_without_retry() {
        let pool = crate::storage::memory().await.unwrap();
        lane(&pool, "w-q", "queued", None, "/work/q").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::failing(), None)
            .await
            .unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(report.lost, 0);
        assert_eq!(status(&pool, "w-q").await, "failed");
        let evs = events(&pool, "w-q").await;
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, UNCONFIRMED_KIND);
        assert!(evs[0].1.contains("No automatic retry"));
        let again = reconcile_open_lanes(&pool, &FakeProbe::failing(), None)
            .await
            .unwrap();
        assert_eq!(again.failed, 0, "the failed lane is not retried");
        assert_eq!(events(&pool, "w-q").await.len(), 1);
    }

    #[tokio::test]
    async fn a_recorded_close_intent_is_finished() {
        let pool = crate::storage::memory().await.unwrap();
        lane(&pool, "w-close", "working", Some("s1"), "/work/close").await;
        sqlx::query("UPDATE lanes SET close_intent_json = ? WHERE key = 'w-close'")
            .bind(intent())
            .execute(&pool)
            .await
            .unwrap();
        let stopper = RecordedStopper::default();
        let report = reconcile_open_lanes(&pool, &FakeProbe::default(), Some(&stopper))
            .await
            .unwrap();
        assert_eq!(report.resumed, 1);
        assert_eq!(status(&pool, "w-close").await, "verified_done");
        assert_eq!(
            stopper.0.lock().unwrap().clone(),
            vec!["s1".to_owned()],
            "the closing lane's session is stopped"
        );
    }

    #[tokio::test]
    async fn a_paused_lane_is_left_parked() {
        let pool = crate::storage::memory().await.unwrap();
        lane(&pool, "w-pause", "working", Some("s1"), "/work/pause").await;
        pause::pause(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            "w-pause",
            "lead-1",
        )
        .await
        .unwrap();
        let report = reconcile_open_lanes(&pool, &FakeProbe::with_alive(&["s1"]), None)
            .await
            .unwrap();
        assert_eq!(report.parked, 1);
        assert_eq!(report.reattached, 0);
        assert_eq!(status(&pool, "w-pause").await, "working");
        assert!(events(&pool, "w-pause").await.is_empty());
    }

    #[tokio::test]
    async fn an_unknown_identity_leaves_the_lane_alone() {
        let pool = crate::storage::memory().await.unwrap();
        lane(&pool, "w-unknown", "working", Some("s1"), "/work/u").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::failing(), None)
            .await
            .unwrap();
        assert_eq!(report.left, 1);
        assert_eq!(report.lost, 0);
        assert_eq!(status(&pool, "w-unknown").await, "working");
        assert!(events(&pool, "w-unknown").await.is_empty());
    }

    #[tokio::test]
    async fn a_done_claim_is_left_to_the_settlement_driver() {
        let pool = crate::storage::memory().await.unwrap();
        lane(&pool, "w-claim", "done_claimed", Some("s1"), "/work/c").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::failing(), None)
            .await
            .unwrap();
        assert_eq!(report.left, 1);
        assert_eq!(status(&pool, "w-claim").await, "done_claimed");
    }

    /// A blocked lane stays blocked and gets no event, but a pane id it records for a pane that
    /// is gone is cleared; an alive pane, or one the probe cannot answer for, is kept.
    #[tokio::test]
    async fn a_blocked_lane_keeps_its_status_and_loses_only_a_dead_pane_id() {
        let pool = crate::storage::memory().await.unwrap();
        lane(&pool, "w-stale", "blocked", Some("s-gone"), "/work/stale").await;
        lane(&pool, "w-live", "blocked", Some("s-live"), "/work/live").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::with_alive(&["s-live"]), None)
            .await
            .unwrap();
        assert_eq!(report.left, 2);
        let panes: Vec<(String, String, Option<String>)> =
            sqlx::query_as("SELECT key, status, omo_thread_id FROM lanes ORDER BY key")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            panes,
            [
                (
                    "w-live".to_owned(),
                    "blocked".to_owned(),
                    Some("s-live".to_owned())
                ),
                ("w-stale".to_owned(), "blocked".to_owned(), None),
            ]
        );
        assert!(events(&pool, "w-stale").await.is_empty());

        lane(&pool, "w-unknown", "blocked", Some("s1"), "/work/unknown").await;
        assert!(!detach_dead_pane(&pool, "w-unknown", &FakeProbe::failing())
            .await
            .unwrap());
        let kept: Option<String> =
            sqlx::query_scalar("SELECT omo_thread_id FROM lanes WHERE key = 'w-unknown'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            kept.as_deref(),
            Some("s1"),
            "an unanswered probe never reads as gone"
        );
    }

    #[tokio::test]
    async fn the_summary_is_capped_on_a_utf8_boundary() {
        let pool = crate::storage::memory().await.unwrap();
        let title = "é".repeat(300);
        for index in 0..60 {
            state::insert_lane(
                &pool,
                &format!("w-many-{index}"),
                &title,
                "lead-1",
                "/work/many",
                "[]",
            )
            .await
            .unwrap();
        }
        let summary = build_lead_recovery_summary(&pool).await.unwrap();
        assert!(summary.len() <= RECOVERY_SUMMARY_MAX_BYTES);
        assert!(summary.is_char_boundary(summary.len()));
        assert!(summary.contains("OPEN LANES"));
        assert!(summary.ends_with("[summary truncated]\n"));
        assert!(!summary.contains('\u{fffd}'));
    }

    #[tokio::test]
    async fn the_summary_lists_open_lanes_and_damaged_records() {
        let pool = crate::storage::memory().await.unwrap();
        lane(&pool, "w-open", "working", Some("s1"), "/work/open").await;
        sqlx::query("UPDATE lanes SET close_intent_json = '{not json' WHERE key = 'w-open'")
            .execute(&pool)
            .await
            .unwrap();
        let summary = build_lead_recovery_summary(&pool).await.unwrap();
        assert!(summary.contains("w-open [working] a title"));
        assert!(summary.contains("OPEN REQUESTS\n(none)"));
        assert!(summary.contains("OPEN QUESTIONS\n(none)"));
        assert!(summary.contains("lane w-open: close_intent_json is not valid JSON"));
    }

    #[tokio::test]
    async fn the_summary_round_trips_through_hub_meta() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(load_lead_recovery_summary(&pool).await.unwrap(), None);
        persist_lead_recovery_summary(&pool, "first").await.unwrap();
        persist_lead_recovery_summary(&pool, "second")
            .await
            .unwrap();
        assert_eq!(
            load_lead_recovery_summary(&pool).await.unwrap().as_deref(),
            Some("second")
        );
    }

    #[tokio::test]
    async fn admission_waits_for_the_latch() {
        let latch = StartupLatch::closed();
        assert!(latch.check().is_err());
        let waiter = Arc::clone(&latch);
        let admitted = tokio::spawn(async move {
            waiter.wait_ready().await;
            true
        });
        tokio::task::yield_now().await;
        assert!(!admitted.is_finished(), "admission is still blocked");
        latch.mark_ready();
        let admitted = tokio::time::timeout(std::time::Duration::from_secs(1), admitted)
            .await
            .expect("the waiter is released")
            .unwrap();
        assert!(admitted);
        assert!(latch.check().is_ok());
    }

    #[tokio::test]
    async fn session_alive_rejects_a_reply_without_sessions() {
        assert!(session_alive(&serde_json::json!({}), "s1").is_err());
        assert!(!session_alive(&serde_json::json!({"sessions": []}), "s1").unwrap());
        assert!(session_alive(
            &serde_json::json!({"sessions": [{"sessionId": "s1", "state": "working"}]}),
            "s1"
        )
        .unwrap());
        assert!(!session_alive(
            &serde_json::json!({"sessions": [{"sessionId": "s1", "state": "exited"}]}),
            "s1"
        )
        .unwrap());
    }
}
