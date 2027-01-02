//! The effectful pass of lane oversight: read lane states, act on what is due, re-arm.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::SqlitePool;

use super::held::{held_by_us, recovering};
use super::store::{
    ensure_run_in, load, load_in, note_fingerprint, note_pass, rearm_ceiling, record_usage_total,
    restart_clocks, stop_clocks_except, store_deadline_in, totals,
};
use super::{
    deadline, decide, reminder_text, stuck, stuck_text, AgentState, Backend, Due, StateSource,
};
use crate::agent_control::{AgentControl, LOCAL_HOST_ID};
use crate::clock::Clock;
use crate::error::Result;
use crate::lane_state::stop_clocks_in;
use crate::storage::WriteTx;
use crate::supervisor::panel_contract::HealthKind;

/// Longest wait between passes when no deadline is armed: agent state changes are polled.
const POLL: Duration = Duration::from_secs(60);
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum concurrent worktree fingerprint probes (local git or remote SSH) per oversight tick.
pub(super) const FINGERPRINT_CONCURRENCY: usize = 8;
/// How long a fault without a reset time stops the clocks: longer than the five-hour window of a
/// usage limit. A wait that recovery still follows is not bounded by it.
const PROVIDER_WAIT_MS: i64 = 6 * 3_600_000;

/// One overseen lane row: key, lead, whether the session was handed over, pane, host and worktree.
type OverseenRow = (String, String, bool, Option<String>, Option<String>, String);

struct PreparedLane<'a> {
    lane: &'a LaneRef,
    /// A handed-over session: nothing is typed into it.
    observed: bool,
    reading: LaneReading,
    backend: Backend,
    state: AgentState,
    row: super::store::Row,
    needs_fingerprint: bool,
}

/// A lane as the pass sees it. A supervisor goal's lane names the pane of its execution binding
/// (a dispatched or a handed-over session); a legacy lane names its own pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRef {
    pub key: String,
    pub lead: String,
    pub pane: Option<String>,
    /// `None` is this machine.
    pub host: Option<String>,
    /// The lane's worktree, for the stuck rule's fingerprint.
    pub cwd: String,
}

/// What the typed agent-event stream says about a lane's worker this pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneReading {
    pub backend: Backend,
    pub state: AgentState,
    /// Where the state came from: only [`StateSource::TypedEvent`] is acted on. A question from
    /// any source stops the clocks.
    pub source: StateSource,
    /// The newest typed event sequence.
    pub sequence: Option<u64>,
    /// Since when the agent has been in `state` (typed provider time).
    pub since_ms: Option<i64>,
    /// The fault its last turn ended with, as the daemon lists it.
    pub health: Option<HealthKind>,
    /// When that fault happened, as the agent stamped it.
    pub fault_at_ms: Option<i64>,
    /// The worker's cumulative token usage from its own typed usage records, when known.
    pub usage_tokens: Option<i64>,
    /// The source the usage figure came from (`pane:<host>:<session>`).
    pub usage_source: Option<String>,
}

impl From<(Backend, AgentState)> for LaneReading {
    /// A trusted typed snapshot of `state` (tests and fixed readers).
    fn from((backend, state): (Backend, AgentState)) -> Self {
        Self {
            backend,
            state,
            source: StateSource::TypedEvent,
            sequence: Some(1),
            since_ms: None,
            health: None,
            fault_at_ms: None,
            usage_tokens: None,
            usage_source: None,
        }
    }
}

impl LaneReading {
    /// Whether the agent waits for its provider at `now`: its last turn ended at its own usage
    /// limit, which has not reset yet, or in an outage. The fault decides, not the listed state: a
    /// Codex pane stays `working`, as Codex reports no failed turn. Without a reset time the wait
    /// counts for [`PROVIDER_WAIT_MS`], so a pane nobody resumes is told of after all.
    pub(super) fn waits_for_provider(&self, now: i64) -> bool {
        let reset_at_ms = match &self.health {
            Some(HealthKind::Quota { reset_at_ms }) => *reset_at_ms,
            Some(HealthKind::UpstreamError { .. }) => None,
            _ => return false,
        };
        let failed_at_ms = self.fault_at_ms.or(self.since_ms);
        reset_at_ms
            .or_else(|| failed_at_ms.map(|at| at.saturating_add(PROVIDER_WAIT_MS)))
            .is_some_and(|until| now < until)
    }
}

/// Reads each lane's backend and agent state. A lane missing from the answer is unknown.
#[async_trait]
pub trait LaneStates: Send + Sync {
    async fn read(&self, lanes: &[LaneRef]) -> HashMap<String, LaneReading>;
}

/// The pane side of oversight: the reminder and the worktree fingerprint.
#[async_trait]
pub trait OversightEffects: Send + Sync {
    /// `true` only when the reminder positively started in the pane.
    async fn remind(&self, lane: &LaneRef, text: &str) -> bool;
    /// The lane's worktree fingerprint (HEAD plus the working-tree status), or `None` when it
    /// cannot be read (no git, an unreachable host): an unknown fingerprint is never stuck.
    async fn fingerprint(&self, _lane: &LaneRef) -> Option<String> {
        None
    }
}

pub struct Oversight {
    pub pool: SqlitePool,
    /// The hub generation it holds lanes in (a ceiling hold revokes claimed sends there).
    pub runtime: Arc<crate::supervisor::SupervisorRuntime>,
    pub clock: Arc<dyn Clock>,
    pub states: Arc<dyn LaneStates>,
    pub effects: Arc<dyn OversightEffects>,
}

impl Oversight {
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<crate::supervisor::SupervisorRuntime>,
        clock: Arc<dyn Clock>,
        states: Arc<dyn LaneStates>,
        effects: Arc<dyn OversightEffects>,
    ) -> Self {
        Self {
            pool,
            runtime,
            clock,
            states,
            effects,
        }
    }
}

impl Oversight {
    /// One pass over every live, unheld lane. Returns the earliest armed deadline.
    pub async fn tick(&self) -> Result<Option<i64>> {
        let now = self.clock.now_ms();
        for applied in &note_pass(&self.pool, now).await? {
            crate::supervisor::announce_work(&self.runtime, applied);
        }
        // A supervisor goal's lane is overseen through its execution binding's pane: the session
        // the dispatcher started or the owner handed over. The goal's phase says whether it runs;
        // its lane's status only shows that.
        let rows: Vec<OverseenRow> = sqlx::query_as(
            "SELECT l.key, l.lead_session_key, COALESCE(g.observed, 0),
                    COALESCE(b.provider_session_id, l.omo_thread_id),
                    CASE WHEN b.provider_session_id IS NOT NULL
                         THEN NULLIF(b.host_id, 'local') ELSE l.host_id END,
                    l.cwd
               FROM lanes l
               LEFT JOIN supervisor_goals g ON g.lane_key = l.key
               LEFT JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id AND b.kind = 'pty'
              WHERE (g.goal_id IS NULL AND l.status IN ('working','not_done')
                     OR g.phase IN ('running','checking') AND l.status <> 'closed')
                -- A run queue's run is followed by the queue. A pane the dispatcher typed
                -- into is overseen here.
                AND NOT EXISTS(SELECT 1 FROM supervisor_goal_runs r
                     WHERE r.goal_id = g.goal_id AND r.fap_thread IS NOT NULL
                       AND (r.pane_state IS NULL OR r.pane_request IS NOT NULL
                            OR r.pane_guard IS NOT NULL)
                       AND (r.state = 'running' OR r.fap_thread = b.provider_session_id))
              ORDER BY l.key",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut lanes = Vec::with_capacity(rows.len());
        // The lanes of handed-over sessions, as read together with their panes.
        let mut handed_over = HashSet::new();
        for (key, lead, observed, pane, host, cwd) in rows {
            // A held lane is never reminded, alerted or held again, and its pane is not read.
            if held_by_us(&self.pool, &key, None).await? {
                continue;
            }
            if observed {
                handed_over.insert(key.clone());
            }
            lanes.push(LaneRef {
                key,
                lead,
                pane,
                host,
                cwd,
            });
        }
        // Whatever this pass does not watch spends none of its time.
        stop_clocks_except(&self.pool, &lanes, now).await?;
        if lanes.is_empty() {
            return Ok(None);
        }
        let states = self.states.read(&lanes).await;
        let mut prepared = Vec::with_capacity(lanes.len());
        for lane in &lanes {
            let reading = states
                .get(&lane.key)
                .cloned()
                .unwrap_or_else(|| LaneReading {
                    source: StateSource::ObserveOnly,
                    sequence: None,
                    ..(Backend::Unknown, AgentState::Unknown).into()
                });
            let observed = handed_over.contains(&lane.key);
            if let Some(mut item) = self.prepare_lane(lane, reading, now).await? {
                item.observed = observed;
                prepared.push(item);
            }
        }
        let to_probe: Vec<(usize, LaneRef)> = prepared
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| item.needs_fingerprint.then(|| (idx, item.lane.clone())))
            .collect();
        let mut fingerprints = probe_fingerprints(&self.effects, to_probe).await;
        let mut next: Option<i64> = None;
        for (idx, item) in prepared.into_iter().enumerate() {
            let fingerprint = fingerprints.remove(&idx).flatten();
            if let Some(at) = self.finish_lane(item, fingerprint, now).await? {
                next = Some(next.map_or(at, |next| next.min(at)));
            }
        }
        Ok(next)
    }

    async fn prepare_lane<'a>(
        &self,
        lane: &'a LaneRef,
        reading: LaneReading,
        now: i64,
    ) -> Result<Option<PreparedLane<'a>>> {
        let backend = reading.backend;
        let typed = reading.source == StateSource::TypedEvent && backend.typed_events();
        let state = match reading.state {
            // Whoever saw the question, the run waits for the owner: that only stops its clocks.
            AgentState::AwaitingOwner => AgentState::AwaitingOwner,
            // Only a typed reading of an agent that reports its own events is acted on.
            state if typed => state,
            _ => AgentState::Unknown,
        };
        let mut row = match load(&self.pool, &lane.key).await? {
            Some(row) if row.backend == backend => row,
            _ => {
                let mut tx = self.pool.begin_write().await?;
                ensure_run_in(&mut tx, &lane.key, now).await?;
                sqlx::query(
                    "UPDATE lane_oversight SET backend = ? WHERE lane_key = ? AND backend IS NOT ?",
                )
                .bind(backend.as_str())
                .bind(&lane.key)
                .bind(backend.as_str())
                .execute(&mut *tx)
                .await?;
                let row = load_in(&mut tx, &lane.key)
                    .await?
                    .ok_or_else(|| crate::error::HubError::message("oversight row vanished"))?;
                tx.commit().await?;
                row
            }
        };
        if row.ended {
            return Ok(None);
        }
        if reading.waits_for_provider(now)
            || (typed && recovering(&self.pool, lane).await?)
            || held_by_us(&self.pool, &lane.key, Some((&row, state))).await?
        {
            // Nothing is due meanwhile: no reminder, alert or ceiling hold.
            if row.stopped_at_ms.is_none() {
                let mut tx = self.pool.begin_write().await?;
                stop_clocks_in(&mut tx, &lane.key, now).await?;
                tx.commit().await?;
            }
            return Ok(None);
        }
        if row.stopped_at_ms.is_some() {
            row = restart_clocks(&self.pool, &lane.key, now).await?;
        }
        // Typed usage feeds the ceilings. A backend whose usage the hub cannot read records an
        // unknown figure, so its total is unknown and never read as under a ceiling.
        if let (true, Some(source)) = (backend.active(), reading.usage_source.as_deref()) {
            record_usage_total(
                &self.pool,
                &lane.key,
                source,
                reading.usage_tokens,
                None,
                now,
            )
            .await?;
        }
        // A watched goal lane whose ceiling was reported has been continued since. A lane
        // without a goal is never held, so its report stands.
        if row.snapshot.ceiling_reported && self.has_goal(&lane.key).await? {
            row = rearm_ceiling(&self.pool, &lane.key, row.run, now).await?;
        }
        let needs_fingerprint = backend.active() && state == AgentState::Working;
        Ok(Some(PreparedLane {
            lane,
            observed: false,
            reading,
            backend,
            state,
            row,
            needs_fingerprint,
        }))
    }

    async fn finish_lane(
        &self,
        prepared: PreparedLane<'_>,
        fingerprint: Option<String>,
        now: i64,
    ) -> Result<Option<i64>> {
        let PreparedLane {
            lane,
            observed,
            reading,
            backend,
            state,
            mut row,
            needs_fingerprint,
        } = prepared;
        // The stuck rule's worktree fingerprint, read only while the agent is busy.
        if needs_fingerprint {
            note_fingerprint(&self.pool, &lane.key, row.run, fingerprint.as_deref(), now).await?;
            row = load(&self.pool, &lane.key)
                .await?
                .ok_or_else(|| crate::error::HubError::message("oversight row vanished"))?;
        }
        let totals = totals(&self.pool, &lane.key, row.run).await?;
        let mut due_items = decide(&row.snapshot, backend, state, &totals, now, false);
        let working_since = reading.since_ms.filter(|_| state == AgentState::Working);
        if !due_items.iter().any(|due| matches!(due, Due::Ceiling(_)))
            && stuck(&row.snapshot, backend, state, working_since, now)
        {
            due_items.push(Due::Stuck);
        }
        // Nothing is ever typed into a handed-over session; its lead still hears of a stall.
        due_items.retain(|due| !(observed && matches!(due, Due::Remind(_))));
        let acted = !due_items.is_empty();
        for due in due_items {
            self.act(lane, row.run, &due).await?;
        }
        let latest = if acted {
            load(&self.pool, &lane.key)
                .await?
                .ok_or_else(|| crate::error::HubError::message("oversight row vanished"))?
        } else {
            row
        };
        let desired = if latest.ended {
            None
        } else {
            deadline(&latest.snapshot, latest.backend, now)
        };
        if latest.deadline_at_ms == desired {
            return Ok(desired);
        }
        let mut tx = self.pool.begin_write().await?;
        let row = load_in(&mut tx, &lane.key)
            .await?
            .ok_or_else(|| crate::error::HubError::message("oversight row vanished"))?;
        let at = store_deadline_in(&mut tx, &lane.key, &row, now).await?;
        tx.commit().await?;
        Ok(at)
    }

    async fn act(&self, lane: &LaneRef, run: i64, due: &Due) -> Result<()> {
        match due {
            Due::Remind(minutes) => {
                // Only a reminder that started counts; a refused send is retried next pass.
                if self
                    .effects
                    .remind(lane, &reminder_text(&lane.key, *minutes))
                    .await
                {
                    self.mark(lane, run, "reminders_sent = reminders_sent + 1")
                        .await?;
                }
            }
            Due::StallAlert => {
                if self.mark(lane, run, "stall_alerted = 1").await? {
                    let body = format!(
                        "Lane {} has produced no new evidence for {} minutes. Look at it: reports without evidence do not count.",
                        lane.key, super::STALL_MINUTES
                    );
                    crate::lanes::dispatch::enqueue(
                        &self.pool,
                        &lane.key,
                        &lane.lead,
                        super::STALL_EVENT,
                        &body,
                    )
                    .await?;
                }
            }
            Due::Stuck => {
                if self.mark(lane, run, "stuck_alerted = 1").await? {
                    crate::lanes::dispatch::enqueue(
                        &self.pool,
                        &lane.key,
                        &lane.lead,
                        super::STUCK_EVENT,
                        &stuck_text(&lane.key),
                    )
                    .await?;
                }
            }
            Due::Ceiling(why) => {
                let held = crate::supervisor::hold::hold_at_ceiling(
                    &self.pool,
                    &self.runtime,
                    &lane.key,
                    run,
                )
                .await;
                if matches!(held, Ok(false)) {
                    // The run moved on, or the lane has no goal: nothing holds that one, and
                    // its lead is told once.
                    if !self.has_goal(&lane.key).await?
                        && self.mark(lane, run, "ceiling_reported = 1").await?
                    {
                        let body = format!(
                            "Lane {} reached its ceiling: {why}. It has no goal and is history, so nothing was paused or stopped.",
                            lane.key
                        );
                        crate::lanes::dispatch::enqueue(
                            &self.pool,
                            &lane.key,
                            &lane.lead,
                            super::OBSTACLE_EVENT,
                            &body,
                        )
                        .await?;
                    }
                    return Ok(());
                }
                // A handed-over session is the owner's own: nothing stops it.
                let observed: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM supervisor_goals WHERE lane_key = ? AND observed = 1)",
                )
                .bind(&lane.key)
                .fetch_one(&self.pool)
                .await?;
                match &held {
                    Ok(_) => {
                        let stopped = if observed {
                            format!("reached its ceiling: {why}. It is a handed-over session, so its agent was left running.")
                        } else {
                            format!("stopped at its ceiling: {why}.")
                        };
                        let body = format!(
                            "Lane {} {stopped} The lane is held until the lead or owner continues it.",
                            lane.key
                        );
                        crate::lanes::dispatch::enqueue(
                            &self.pool,
                            &lane.key,
                            &lane.lead,
                            super::OBSTACLE_EVENT,
                            &body,
                        )
                        .await?;
                    }
                    // Tried again every pass; the same failure is told once.
                    Err(error) => {
                        tracing::warn!(%error, lane = %lane.key, "a lane at its ceiling was not held");
                        let body = format!(
                            "Lane {} reached its ceiling ({why}) but is not held: {error}",
                            lane.key
                        );
                        crate::lanes::settle_close::announce(
                            &self.pool,
                            &lane.key,
                            super::OBSTACLE_EVENT,
                            &body,
                            None,
                        )
                        .await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn has_goal(&self, lane: &str) -> Result<bool> {
        let mut conn = self.pool.acquire().await?;
        Ok(crate::lanes::pause::goal_of(&mut conn, lane)
            .await?
            .is_some())
    }

    /// Applies `set` to the lane's row for `run`; `false` when the run moved on.
    async fn mark(&self, lane: &LaneRef, run: i64, set: &str) -> Result<bool> {
        let mut tx = self.pool.begin_write().await?;
        let done = sqlx::query(&format!(
            "UPDATE lane_oversight SET {set} WHERE lane_key = ? AND run = ?"
        ))
        .bind(&lane.key)
        .bind(run)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    /// Runs passes until dropped: at the earliest deadline, on [`super::poke`], or every minute.
    pub async fn run(&self) {
        loop {
            let next = match self.tick().await {
                Ok(next) => next,
                Err(error) => {
                    tracing::warn!(%error, "lane oversight pass failed");
                    None
                }
            };
            let wait = next_oversight_wait(next, self.clock.now_ms());
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = super::WAKE.notified() => {}
            }
        }
    }
}

pub(super) fn next_oversight_wait(next: Option<i64>, now_ms: i64) -> Duration {
    next.map_or(POLL, |at| {
        let ms = at.saturating_sub(now_ms).max(0) as u64;
        Duration::from_millis(ms.max(50)).min(POLL)
    })
}

/// Reads backend and state from the live fleet listing.
pub struct FleetLaneStates {
    pub pool: SqlitePool,
    pub control: Arc<dyn AgentControl>,
}

#[async_trait]
impl LaneStates for FleetLaneStates {
    async fn read(&self, lanes: &[LaneRef]) -> HashMap<String, LaneReading> {
        let mut hosts = vec![LOCAL_HOST_ID.to_owned()];
        for host in lanes.iter().filter_map(|lane| lane.host.clone()) {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        let entries = crate::fleet::list_persisted(
            self.control.as_ref(),
            &self.pool,
            &hosts,
            INVENTORY_TIMEOUT,
        )
        .await;
        let mut out = HashMap::with_capacity(lanes.len());
        for lane in lanes {
            let host = lane.host.as_deref().unwrap_or(LOCAL_HOST_ID);
            let Some(pane_id) = lane.pane.as_deref() else {
                continue;
            };
            let pane = entries
                .iter()
                .filter(|entry| entry.host_id == host && entry.error.is_none() && !entry.stale)
                .flat_map(|entry| entry.sessions.iter())
                .find(|pane| {
                    pane.get("sessionId").and_then(serde_json::Value::as_str) == Some(pane_id)
                });
            let Some(pane) = pane else { continue };
            out.insert(lane.key.clone(), reading_of(pane, host, pane_id));
        }
        out
    }
}

/// One fleet entry as an oversight reading. Only a provider-sourced state with a typed event
/// sequence is typed; a screen reading, or an older peer without `eventSequence`, is observe-only.
pub(super) fn reading_of(pane: &serde_json::Value, host: &str, pane_id: &str) -> LaneReading {
    let field = |key: &str| {
        pane.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    };
    let backend = Backend::of_pane(field("agent"), host == LOCAL_HOST_ID);
    let sequence = pane
        .get("eventSequence")
        .and_then(serde_json::Value::as_u64);
    let source = match (field("stateSource"), sequence) {
        ("provider", Some(_)) => StateSource::TypedEvent,
        ("screen", _) => StateSource::Screen,
        _ => StateSource::ObserveOnly,
    };
    let usage_tokens = pane
        .pointer("/usage/tokens")
        .and_then(serde_json::Value::as_i64)
        .filter(|tokens| *tokens >= 0);
    LaneReading {
        backend,
        state: AgentState::of_pane(field("state")),
        source,
        sequence,
        since_ms: pane.get("stateSince").and_then(serde_json::Value::as_i64),
        health: pane
            .get("health")
            .and_then(|health| serde_json::from_value(health.clone()).ok()),
        fault_at_ms: pane.get("faultAtMs").and_then(serde_json::Value::as_i64),
        usage_tokens,
        usage_source: Some(format!("pane:{host}:{pane_id}")),
    }
}

/// Types reminders into the lane's pane.
pub struct PaneEffects {
    pub control: Arc<dyn AgentControl>,
    pub clock: Arc<dyn Clock>,
}

#[async_trait]
impl OversightEffects for PaneEffects {
    async fn remind(&self, lane: &LaneRef, text: &str) -> bool {
        let Some(pane) = lane.pane.as_deref() else {
            return false;
        };
        let request = format!("lane-oversight-{}-{}", lane.key, self.clock.now_ms());
        matches!(
            self.control
                .send_confirmed(lane.host.as_deref(), pane, text, &request)
                .await,
            crate::goals::types::SendOutcome::Started
        )
    }

    async fn fingerprint(&self, lane: &LaneRef) -> Option<String> {
        if lane.cwd.trim().is_empty() {
            return None;
        }
        if let Some(host) = lane
            .host
            .as_deref()
            .filter(|host| crate::paired_lane::is_paired(Some(host)))
        {
            return remote_fingerprint(host, &lane.cwd).await;
        }
        let cwd = std::path::PathBuf::from(&lane.cwd);
        crate::running_bot::spawn_blocking(move || worktree_fingerprint(&cwd))
            .await
            .ok()
            .flatten()
    }
}

/// Probes worktree fingerprints for busy lanes with bounded concurrency ([`FINGERPRINT_CONCURRENCY`]).
pub(super) async fn probe_fingerprints(
    effects: &Arc<dyn OversightEffects>,
    lanes: Vec<(usize, LaneRef)>,
) -> HashMap<usize, Option<String>> {
    if lanes.is_empty() {
        return HashMap::new();
    }
    if lanes.len() == 1 {
        let mut out = HashMap::with_capacity(1);
        if let Some((idx, lane)) = lanes.into_iter().next() {
            let fp = effects.fingerprint(&lane).await;
            out.insert(idx, fp);
        }
        return out;
    }
    let semaphore = Arc::new(tokio::sync::Semaphore::new(FINGERPRINT_CONCURRENCY));
    let mut join_set = tokio::task::JoinSet::new();
    for (idx, lane) in lanes {
        let effects = Arc::clone(effects);
        let semaphore = Arc::clone(&semaphore);
        join_set.spawn(crate::running_bot::carry(async move {
            let _permit = semaphore.acquire_owned().await.ok();
            let fp = effects.fingerprint(&lane).await;
            (idx, fp)
        }));
    }
    let mut out = HashMap::new();
    while let Some(joined) = join_set.join_next().await {
        if let Ok((idx, fp)) = joined {
            out.insert(idx, fp);
        }
    }
    out
}

/// HEAD plus the porcelain v2 status (with branch OID and untracked files) of the worktree at
/// `cwd`, hashed in a single git invocation; `None` when git cannot read it. Blocking: run it off
/// the async runtime.
pub(super) fn worktree_fingerprint(cwd: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(FINGERPRINT_STATUS)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| fingerprint_of(&output.stdout))
}

const FINGERPRINT_STATUS: [&str; 5] = [
    "status",
    "--porcelain=v2",
    "--branch",
    "-z",
    "--untracked-files=normal",
];

fn fingerprint_of(status: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(status);
    format!("{:x}", hash.finalize())
}

/// [`worktree_fingerprint`] of a worktree on paired host `host`, read with a single git call there.
pub(super) async fn remote_fingerprint(host: &str, cwd: &str) -> Option<String> {
    let paired = crate::paired_lane::current();
    let argv: Vec<String> = std::iter::once("git")
        .chain(FINGERPRINT_STATUS.iter().copied())
        .map(str::to_owned)
        .collect();
    let run = paired
        .run_command(host, cwd, &argv, Duration::from_secs(30))
        .await
        .ok()?;
    if run.exit_code != Some(0) {
        return None;
    }
    Some(fingerprint_of(run.stdout.as_bytes()))
}

/// The production pass over the live fleet with the system clock.
pub async fn serve(
    pool: SqlitePool,
    runtime: Arc<crate::supervisor::SupervisorRuntime>,
    control: Arc<dyn AgentControl>,
) {
    let clock: Arc<dyn Clock> = Arc::new(crate::clock::SystemClock);
    let oversight = Oversight::new(
        pool.clone(),
        runtime,
        Arc::clone(&clock),
        Arc::new(FleetLaneStates {
            pool,
            control: Arc::clone(&control),
        }),
        Arc::new(PaneEffects { control, clock }),
    );
    oversight.run().await;
}
