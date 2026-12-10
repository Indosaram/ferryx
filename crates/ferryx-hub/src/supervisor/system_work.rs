//! The hub's own events handled by the supervisor engine (plan todo 11, GAP-8 and GAP-7).
//!
//! Lane events (the action loop, inbox alerts, cron problems, worker reports) used to run as
//! legacy Slack system turns whose tools could read and edit files but could not submit work.
//! After the cutover they run here instead: one engine conversation in the system scope
//! ([`system_scope`]) on the app's typed work-tool path ([`SystemWorkTools`]).
//!
//! - Owner 2026-12-09: a system turn only reads and reports status. Send, answer and stop are
//!   refused where the hub dispatches them (`app_work::hub_event_tool`), and a submit is admitted
//!   held in `awaiting_owner` whatever its scope (`app_work::HUB_EVENT_NEEDS_OWNER`).
//! - The actor of a system turn is the installation's owner ([`admission::installation_owner`]),
//!   with adapter [`ChannelProvider::System`], source id `system:<turn request id>` and the event
//!   text as its body.
//! - The event text is the hub's, not the owner's, so it never hands over, pauses or resumes a
//!   session and never answers or asks a project question.
//! - A system-scope request never reaches the Slack handler: the system tools answer every
//!   request of their scope themselves.
//! - Exactly one loop dispatches lane events per tick ([`lane_event_brain`]): the legacy Slack
//!   loop while the legacy intake is open and that loop runs, this one otherwise.
//! - A batch is receipted when its turn is admitted, as in the legacy loop. When the engine turn
//!   then fails, the batch's text goes to its session through the report gate as received
//!   ([`report_unhandled`]), so an owner-urgent event is never lost to an engine fault.
//!
//! Nothing here depends on `hub-slack`.
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use super::admission::{self, AdmissionError, SubmitOutcome, SubmitWork};
use super::app_work::{AppTurnGuard, AppWorkTools, OwnerChannel};
use super::cutover::{installation_intake, LegacyIntake};
use super::ChannelProvider;
use crate::chat::session::SessionKey;
use crate::meta::mhc_profile::ConversationScope;
use crate::meta::mhc_supervisor::{
    MhcSupervisor, SessionTools, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};
use crate::report_gate::{self, Decision, Report, Salience};

/// The conversation channel of the hub's own events.
pub const SYSTEM_CHANNEL: &str = "system";

/// Report source of a system turn's reply.
pub const SYSTEM_TURN_SOURCE: &str = "system_turn";

pub(crate) const SYSTEM_TURNS: OwnerChannel = OwnerChannel {
    channel_key: std::borrow::Cow::Borrowed(SYSTEM_CHANNEL),
    adapter: ChannelProvider::System,
    owner_authored: false,
};

/// The conversation scope of every system turn: no project, channel `"system"`.
pub fn system_scope() -> ConversationScope {
    SYSTEM_TURNS.scope()
}

/// The work tools of the system conversation, with an optional handler for every other scope.
pub struct SystemWorkTools(AppWorkTools);

impl SystemWorkTools {
    pub fn new(pool: SqlitePool) -> Self {
        Self(AppWorkTools::on(pool, SYSTEM_TURNS))
    }

    /// Serves the session tools (list, read, answer, send, stop) too.
    pub fn with_sessions(self, sessions: Arc<SessionTools>) -> Self {
        Self(self.0.with_sessions(sessions))
    }

    /// Answers requests of every scope but the system's (the Slack handler).
    pub fn with_fallback(self, fallback: Arc<dyn WorkToolHandler>) -> Self {
        Self(self.0.with_fallback(fallback))
    }
}

#[async_trait]
impl WorkToolHandler for SystemWorkTools {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        self.0.handle(request).await
    }
}

/// Admits hub-originated work (a cron fix) as the installation's owner with adapter `system`.
/// The source id is `system:<request_id>`, so a replay returns the same goal; `body` is the hub
/// text the work came from.
pub async fn submit(
    pool: &SqlitePool,
    request_id: &str,
    body: &str,
    work: &SubmitWork,
) -> Result<SubmitOutcome, AdmissionError> {
    let owner = admission::installation_owner(pool).await?;
    admission::submit_work(pool, &SYSTEM_TURNS.actor(&owner, request_id, body), work).await
}

/// Source id prefix (after `system:`) of a cron goal: `system:cron-problem-<problem id>`.
pub const CRON_SOURCE_PREFIX: &str = "cron-problem-";

/// Admits the fix of cron problem `problem` as hub-originated work, for the installation's
/// owner, in the project and host `place` names, starting in the job's own working directory
/// `cwd` (the owner-side choices: the hub resolved them, the model did not). `goal_id` is the id
/// the goal gets, so its verifier can name it; `hold` commits it `awaiting_owner` with that
/// typed reason. A replay for the same problem returns the goal it admitted.
#[allow(clippy::too_many_arguments)]
pub async fn submit_cron(
    pool: &SqlitePool,
    problem: i64,
    body: &str,
    work: &SubmitWork,
    place: (&str, &str),
    cwd: &str,
    goal_id: uuid::Uuid,
    hold: Option<String>,
) -> Result<SubmitOutcome, AdmissionError> {
    let owner = admission::installation_owner(pool).await?;
    let mut actor = SYSTEM_TURNS.actor(&owner, &format!("{CRON_SOURCE_PREFIX}{problem}"), body);
    actor.choices.project_id = Some(place.0.to_owned());
    actor.choices.host_id = Some(place.1.to_owned());
    actor.choices.cwd = Some(cwd.to_owned());
    admission::submit_hub_work(pool, &actor, work, goal_id, hold).await
}

/// True for a goal the hub admitted to fix a cron problem ([`submit_cron`]). Its worker edits
/// the job's live checkout, so the dispatcher starts it there and never in a task worktree.
pub async fn is_cron_goal(pool: &SqlitePool, goal_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_requests
          WHERE goal_id = ? AND source_adapter = 'system' AND source_message_id LIKE ?)",
    )
    .bind(goal_id)
    .bind(format!("{SYSTEM_CHANNEL}:{CRON_SOURCE_PREFIX}%"))
    .fetch_one(pool)
    .await
}

/// True for the lane of a cron goal ([`is_cron_goal`]): the job's live checkout, where the
/// worker's fix stays uncommitted and unpushed by design (its grant has no Commit or Push).
pub async fn is_cron_lane(pool: &SqlitePool, lane_key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_requests r
           JOIN supervisor_goals g ON g.goal_id = r.goal_id
          WHERE g.lane_key = ? AND r.source_adapter = 'system' AND r.source_message_id LIKE ?)",
    )
    .bind(lane_key)
    .bind(format!("{SYSTEM_CHANNEL}:{CRON_SOURCE_PREFIX}%"))
    .fetch_one(pool)
    .await
}

/// The supervisor project and host whose checkout contains a cron job's working directory
/// `cwd`: the deepest checkout wins, and of one checkout mapped on several hosts this machine's
/// (`local`) is taken, else the first by host id. `None` when no project contains it.
pub async fn cron_project(pool: &SqlitePool, cwd: &str) -> Result<Option<(String, String)>, sqlx::Error> {
    let hosts: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, host_id, git_common_dir FROM supervisor_project_hosts
          ORDER BY project_id, host_id",
    )
    .fetch_all(pool)
    .await?;
    let local = crate::agent_control::LOCAL_HOST_ID;
    Ok(hosts
        .into_iter()
        .filter_map(|(project, host, git_common_dir)| {
            let root = admission::checkout_root(&git_common_dir);
            admission::within(&root, cwd).then(|| (root.len(), host != local, project, host))
        })
        // Deepest checkout first, then this machine, then host id order.
        .min_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.3.cmp(&b.3)))
        .map(|(_, _, project, host)| (project, host)))
}

/// Which loop dispatches lane events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneEventBrain {
    /// The legacy Slack system turn (`chat::slack_turn::serve_lane_events`).
    Legacy,
    /// The supervisor engine ([`serve`]).
    Engine,
}

/// The one predicate both loops read, so exactly one of them dispatches per tick: the legacy
/// loop while the legacy intake is open or no engine runs (`engine_available`, the hub spawned
/// [`serve`]), the engine otherwise. A fresh install (`Idle`) has no legacy work, so its events
/// go to the engine when there is one. With no legacy loop (`legacy_available` false: a hub
/// without Slack) the engine dispatches whatever the intake says, since nothing else would.
pub async fn lane_event_brain(
    pool: &SqlitePool,
    engine_available: bool,
    legacy_available: bool,
) -> Result<LaneEventBrain, sqlx::Error> {
    if !engine_available {
        return Ok(LaneEventBrain::Legacy);
    }
    if !legacy_available {
        return Ok(LaneEventBrain::Engine);
    }
    Ok(match installation_intake(pool).await?.legacy {
        LegacyIntake::Open => LaneEventBrain::Legacy,
        LegacyIntake::Stopped | LegacyIntake::Idle => LaneEventBrain::Engine,
    })
}

/// What both lane-event loops share: whether the engine loop runs, and one lock held across
/// the predicate and the dispatch, so a cutover flip between the two loops' ticks cannot
/// dispatch the same events twice. Admission never waits on the lock (both admits spawn).
#[derive(Clone)]
pub struct LaneDispatch {
    engine_available: bool,
    legacy_available: bool,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl LaneDispatch {
    /// Assumes the legacy loop runs; see [`LaneDispatch::with_legacy_loop`].
    pub fn new(engine_available: bool) -> Self {
        Self {
            engine_available,
            legacy_available: true,
            gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Whether the hub runs the legacy loop (`chat::slack_turn::serve_lane_events`, Slack only).
    pub fn with_legacy_loop(mut self, legacy_available: bool) -> Self {
        self.legacy_available = legacy_available;
        self
    }

    /// One tick of the loop `brain`: dispatches only when [`lane_event_brain`] picks it.
    pub async fn tick<A, F>(
        &self,
        pool: &SqlitePool,
        now: chrono::DateTime<chrono::Utc>,
        brain: LaneEventBrain,
        admit: A,
    ) -> crate::Result<usize>
    where
        A: FnMut(SessionKey, String) -> F,
        F: std::future::Future<Output = bool>,
    {
        let _held = self.gate.lock().await;
        if lane_event_brain(pool, self.engine_available, self.legacy_available).await? != brain {
            return Ok(0);
        }
        crate::lanes::dispatch::dispatch_tick(pool, now, admit).await
    }
}

/// The engine's lane-event dispatcher: one system turn at a time, replies through the report
/// gate to the session the batch was addressed to.
pub struct SystemTurns {
    pool: SqlitePool,
    supervisor: MhcSupervisor,
    /// The owner DM lead: a batch addressed to it is owner-urgent.
    lead: String,
    lanes: LaneDispatch,
    busy: Arc<tokio::sync::Mutex<()>>,
}

impl SystemTurns {
    pub fn new(pool: SqlitePool, supervisor: MhcSupervisor, lead: String, lanes: LaneDispatch) -> Self {
        Self {
            pool,
            supervisor,
            lead,
            lanes,
            busy: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// One lane-event tick, when [`lane_event_brain`] picks the engine. Returns the batches
    /// admitted to a system turn: at most one. `dispatch_tick` awaits the store between
    /// batches, and a turn that ends in that gap (a failed launch) frees `busy`, so the tick
    /// itself refuses every batch after its first admission; the rest wait for the next tick.
    pub async fn tick(&self, now: chrono::DateTime<chrono::Utc>) -> crate::Result<usize> {
        let mut admitted = false;
        self.lanes
            .tick(&self.pool, now, LaneEventBrain::Engine, |key, text| {
                let admit = !admitted && self.admit(key, text);
                admitted |= admit;
                std::future::ready(admit)
            })
            .await
    }

    /// Like `chat::slack_turn::system_turn`: false without running while a system turn is in
    /// flight, otherwise the turn is spawned and this returns true at once, so the tick never
    /// waits for the engine.
    fn admit(&self, key: SessionKey, text: String) -> bool {
        let Ok(busy) = self.busy.clone().try_lock_owned() else {
            return false;
        };
        let pool = self.pool.clone();
        let supervisor = self.supervisor.clone();
        let urgent = key.storage_key() == self.lead;
        tokio::spawn(async move {
            let _busy = busy;
            let request_id = uuid::Uuid::new_v4().to_string();
            let turn = AppTurnGuard::begin_on(SYSTEM_TURNS, &request_id, &text);
            let reply = crate::usage::with_cause(
                crate::usage::CallCause::new(SYSTEM_TURN_SOURCE),
                supervisor.converse_in_turn(&system_scope(), Some(turn.token()), &text),
            )
            .await;
            drop(turn);
            match reply {
                Ok(reply) => {
                    if let Err(error) = report(&pool, &key, &text, &reply, urgent).await {
                        tracing::warn!(%error, "the system turn's reply was not queued");
                    }
                }
                Err(fault) => {
                    tracing::warn!(%fault, "the system turn failed; its events go to the owner as received");
                    if let Err(error) = report_unhandled(&pool, &key, &text, urgent).await {
                        tracing::warn!(%error, "the events of a failed system turn were not queued");
                    }
                }
            }
        });
        true
    }

    /// Waits until no system turn is in flight.
    #[cfg(test)]
    pub(crate) async fn settled(&self) {
        drop(self.busy.lock().await);
    }
}

/// Queues a system turn's `reply` to the session `key` it was addressed to: nothing for a
/// silence token, an Action report for the owner DM lead (`urgent`), an FYI for the digest
/// otherwise. `event` is the batch text, the report's topic identity.
async fn report(
    pool: &SqlitePool,
    key: &SessionKey,
    event: &str,
    reply: &str,
    urgent: bool,
) -> crate::Result<Option<Decision>> {
    if crate::chat::reply::is_explicit_silence(reply) {
        return Ok(None);
    }
    let target = key.storage_key();
    let salience = if urgent { Salience::Action } else { Salience::Fyi };
    let event_hash = report_gate::state_hash(event);
    let report = Report::new(
        uuid::Uuid::new_v4().to_string(),
        SYSTEM_TURN_SOURCE,
        format!("{SYSTEM_TURN_SOURCE}:{target}:{}", &event_hash[..16]),
        salience,
        reply.trim(),
    );
    let (decision, _) = report_gate::queue(pool, &target, &report, false).await?;
    Ok(Some(decision))
}

/// Queues the `event` batch of a failed system turn to the session `key` it was addressed to,
/// as received: an Action report for the owner DM lead (`urgent`), an FYI for the digest
/// otherwise, the same salience a reply would have had. `dispatch_tick` receipted the batch
/// when the turn was admitted, so it is never dispatched again: one failure is one report,
/// whatever the engine's health. The event text is quoted, so the leak filter reads only the
/// hub's own line.
async fn report_unhandled(
    pool: &SqlitePool,
    key: &SessionKey,
    event: &str,
    urgent: bool,
) -> crate::Result<Decision> {
    let target = key.storage_key();
    let salience = if urgent { Salience::Action } else { Salience::Fyi };
    let event_hash = report_gate::state_hash(event);
    let line = crate::locale::text(
        "엔진이 허브 이벤트를 처리하지 못해 받은 그대로 전달합니다.",
        "The supervisor engine could not handle these hub events; here they are as received.",
    );
    // Each failed batch is its own state: `dispatch_tick` already withholds a repeated fact, and
    // the same text failing again later is news the owner has not been told.
    let id = uuid::Uuid::new_v4().to_string();
    let report = Report::new(
        id.clone(),
        SYSTEM_TURN_SOURCE,
        format!("{SYSTEM_TURN_SOURCE}_unhandled:{target}:{}", &event_hash[..16]),
        salience,
        line,
    )
    .with_state(&id)
    .with_quote(event);
    let text = format!("{}\n{event}", report.body);
    let (decision, _) = report_gate::queue_delivery(pool, &target, &report, false, &text, None).await?;
    Ok(decision)
}

/// The engine's lane-event loop: every 5 s one [`SystemTurns::tick`].
pub async fn serve(pool: SqlitePool, supervisor: MhcSupervisor, lead: String, lanes: LaneDispatch) {
    let turns = SystemTurns::new(pool, supervisor, lead, lanes);
    let mut ticks = tokio::time::interval(std::time::Duration::from_secs(5));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        if let Err(error) = turns.tick(chrono::Utc::now()).await {
            tracing::warn!(%error, "system lane event tick failed; events remain queued");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::meta::mhc_supervisor::tests::{all_capabilities, Harness};
    use crate::meta::mhc_supervisor::{WorkToolCall, WorkerPreference};
    use crate::supervisor::admission::OperationClass;
    use crate::supervisor::{bind_project_host, create_project, ensure_identity};

    pub(crate) const OWNER: &str = "desktop:owner";

    /// The owner DM lead the lane events address.
    pub(crate) fn dm() -> String {
        SessionKey::new("slack", None::<String>, "D0DM", None::<String>, "U0OWNER")
            .with_bot_id("U0BOT")
            .storage_key()
    }

    /// The home channel routine events are reported to.
    fn home() -> String {
        SessionKey::new("slack", Some("T1"), "C0HOME", None::<String>, "")
            .with_bot_id("U0BOT")
            .storage_key()
    }

    /// A hub with one owner, one project on one host, and the cutover row `intake`
    /// (`(legacy, unified)`); `None` leaves a fresh install (`Idle`).
    pub(crate) async fn owner_pool(intake: Option<(&str, &str)>) -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let project = create_project(&pool, &identity.supervisor_id, "ferryx", "github.com/example/ferryx")
            .await
            .unwrap();
        bind_project_host(&pool, &project.project_id, "host-a", "/home/owner/code/ferryx/.git")
            .await
            .unwrap();
        if let Some((legacy, unified)) = intake {
            sqlx::query(
                "INSERT INTO supervisor_cutover(supervisor_id, legacy_intake, unified_intake, origin, updated_at)
                 VALUES(?, ?, ?, 'cutover', '2026-11-08T00:00:00Z')",
            )
            .bind(&identity.supervisor_id)
            .bind(legacy)
            .bind(unified)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    /// Queues one lane event for `lead`, old enough to be past the batching window.
    pub(crate) async fn queue_event(pool: &SqlitePool, lead: &str, kind: &str, body: &str) {
        let old = (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        sqlx::query("INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at) VALUES(NULL, ?, ?, ?, ?)")
            .bind(lead)
            .bind(kind)
            .bind(body)
            .bind(old)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A scripted engine whose system-scope work calls reach `SystemWorkTools`.
    pub(crate) fn engine(tag: &str, pool: &SqlitePool) -> (Harness, MhcSupervisor) {
        let harness = Harness::new(tag, all_capabilities());
        let supervisor = harness.supervisor();
        supervisor.set_work_handler(Arc::new(SystemWorkTools::new(pool.clone())));
        (harness, supervisor)
    }

    /// Prompts the engine received; every test here converses in the system scope only.
    pub(crate) fn system_prompts(harness: &Harness) -> Vec<String> {
        let scope = json!(system_scope().key());
        assert!(harness
            .peer
            .of_type("open_session")
            .iter()
            .all(|open| open["context"]["ferryx_scope"] == scope));
        harness
            .peer
            .of_type("prompt")
            .into_iter()
            .filter_map(|prompt| prompt["message"].as_str().map(str::to_owned))
            .collect()
    }

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn after_cutover_a_lane_event_runs_one_system_turn_in_the_engine() {
        let pool = owner_pool(Some(("stopped", "open"))).await;
        queue_event(&pool, &dm(), "action_loop", "WORK on the failing build").await;
        let (harness, supervisor) = engine("system-cutover", &pool);
        let turns = SystemTurns::new(pool.clone(), supervisor, dm(), LaneDispatch::new(true));
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
        turns.settled().await;
        let prompts = system_prompts(&harness);
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(prompts[0].contains("[LANE_EVENT]") && prompts[0].contains("action_loop"), "{prompts:?}");
        // The engine's submit is admitted for the installation owner as hub-originated work.
        let (adapter, source, principal): (String, String, String) = sqlx::query_as(
            "SELECT r.source_adapter, r.source_message_id, g.owner_principal
               FROM supervisor_requests r JOIN supervisor_goals g ON g.goal_id = r.goal_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((adapter.as_str(), principal.as_str()), ("system", OWNER));
        assert!(source.starts_with("system:"), "{source}");
        let reason: String = sqlx::query_scalar("SELECT delivery_reason FROM lane_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(reason, "lead_turn");
    }

    #[tokio::test]
    async fn with_the_legacy_intake_open_the_engine_loop_dispatches_nothing() {
        let pool = owner_pool(Some(("open", "closed"))).await;
        queue_event(&pool, &dm(), "action_loop", "item").await;
        let (harness, supervisor) = engine("system-legacy", &pool);
        let turns = SystemTurns::new(pool.clone(), supervisor, dm(), LaneDispatch::new(true));
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 0);
        assert!(harness.peer.of_type("prompt").is_empty());
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL").await, 1);
    }

    #[tokio::test]
    async fn without_a_legacy_loop_the_engine_dispatches_with_the_legacy_intake_open() {
        // An engine, the legacy intake open and no Slack: the legacy loop never runs, so the
        // engine is the one loop that dispatches.
        let pool = owner_pool(Some(("open", "closed"))).await;
        queue_event(&pool, &dm(), "action_loop", "item").await;
        let (harness, supervisor) = engine("system-no-slack", &pool);
        let lanes = LaneDispatch::new(true).with_legacy_loop(false);
        let turns = SystemTurns::new(pool.clone(), supervisor, dm(), lanes.clone());
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
        turns.settled().await;
        assert_eq!(system_prompts(&harness).len(), 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL").await, 0);
        // And the legacy side of the same predicate stands down.
        queue_event(&pool, &home(), "action_loop", "next").await;
        let mut legacy_admits = 0;
        let legacy = lanes
            .tick(&pool, chrono::Utc::now(), LaneEventBrain::Legacy, |_, _| {
                legacy_admits += 1;
                std::future::ready(true)
            })
            .await
            .unwrap();
        assert_eq!((legacy, legacy_admits), (0, 0));
    }

    #[tokio::test]
    async fn a_failed_engine_turn_hands_its_batch_to_the_owner_once_as_received() {
        let pool = owner_pool(Some(("stopped", "open"))).await;
        let urgent = "Ada가 보낸 메일: 오늘 마감 계약서 서명 대기";
        let routine = "nightly 빌드 재시도 완료";
        queue_event(&pool, &dm(), "inbox_urgent", urgent).await;
        queue_event(&pool, &home(), "action_loop", routine).await;
        let (harness, supervisor) = engine("system-failed", &pool);
        harness.fail_launches(true);
        let turns = SystemTurns::new(pool.clone(), supervisor, dm(), LaneDispatch::new(true));
        // A failed launch ends its turn at once; the next batch still waits for the next tick.
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
        turns.settled().await;
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
        turns.settled().await;
        assert!(harness.peer.of_type("prompt").is_empty());
        let decided: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT topic_key, salience, decision FROM report_suppressions WHERE source = 'system_turn' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let of = |target: &str| {
            decided
                .iter()
                .find(|(topic, _, _)| topic.starts_with(&format!("system_turn_unhandled:{target}:")))
                .map(|(_, salience, decision)| (salience.clone(), decision.clone()))
        };
        // The owner-urgent batch reaches the owner DM now, its text as received.
        assert_eq!(of(&dm()), Some(("action".into(), "sent".into())), "{decided:?}");
        let outbox: Vec<(String, String)> = sqlx::query_as("SELECT session_key, text FROM chat_outbox")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(outbox.len(), 1, "{outbox:?}");
        assert_eq!(outbox[0].0, dm());
        assert!(outbox[0].1.contains(urgent) && outbox[0].1.contains("inbox_urgent"), "{outbox:?}");
        // The routine batch goes to the digest, its text as received.
        assert_eq!(of(&home()), Some(("fyi".into(), "digest".into())), "{decided:?}");
        let digested: Vec<String> = sqlx::query_scalar(
            "SELECT quote FROM report_digest_pending WHERE source = 'system_turn'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(digested.len(), 1, "{digested:?}");
        assert!(digested[0].contains(routine), "{digested:?}");
        // Both batches were receipted at admission and are never dispatched again.
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL").await, 0);
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 0);
        turns.settled().await;
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM report_suppressions").await, 2);
    }

    #[tokio::test]
    async fn a_system_submit_beyond_the_baseline_waits_for_the_owner() {
        let pool = owner_pool(None).await;
        let work = SubmitWork {
            project_id: None,
            host_id: None,
            kind: None,
            title: "Fix cron nightly".into(),
            instruction: "Fix the nightly job.".into(),
            requirements: vec![crate::supervisor::app_work::requirement_spec(
                0,
                "the next run succeeds",
                &crate::lanes::signals::DoneSignal::command(vec!["cargo".into(), "test".into()]),
            )],
            cwd: None,
            operations: vec![OperationClass::Edit, OperationClass::Push],
            turn_limit: None,
        };
        let outcome = submit(&pool, "cron-nightly-1", "cron_problem: nightly failed", &work)
            .await
            .unwrap();
        let SubmitOutcome::AwaitingOwner(held) = outcome else {
            panic!("expected awaiting_owner, got {outcome:?}");
        };
        assert!(held.state_detail.as_deref().is_some_and(|detail| detail.contains("push")), "{held:?}");
        assert_eq!(held.grant, vec![OperationClass::Edit]);
        let (adapter, source): (String, String) =
            sqlx::query_as("SELECT source_adapter, source_message_id FROM supervisor_requests")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((adapter.as_str(), source.as_str()), ("system", "system:cron-nightly-1"));
    }

    #[tokio::test]
    async fn a_no_reply_answer_queues_nothing() {
        let pool = owner_pool(Some(("stopped", "open"))).await;
        queue_event(&pool, &dm(), "inbox_urgent", "SAY_NOTHING").await;
        let (harness, supervisor) = engine("system-silent", &pool);
        let turns = SystemTurns::new(pool.clone(), supervisor, dm(), LaneDispatch::new(true));
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
        turns.settled().await;
        assert_eq!(system_prompts(&harness).len(), 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 0);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM report_suppressions").await, 0);
    }

    #[tokio::test]
    async fn an_owner_urgent_reply_is_an_action_report_and_a_routine_one_a_digest_topic() {
        let pool = owner_pool(Some(("stopped", "open"))).await;
        let body = "결제 승인 요청 확인 필요 오늘 마감 계약서 서명 대기";
        queue_event(&pool, &dm(), "inbox_urgent", body).await;
        queue_event(&pool, &home(), "action_loop", body).await;
        let (_harness, supervisor) = engine("system-salience", &pool);
        let turns = SystemTurns::new(pool.clone(), supervisor, dm(), LaneDispatch::new(true));
        // One system turn at a time: the second batch waits for the next tick.
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
        turns.settled().await;
        assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
        turns.settled().await;
        let decided: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT topic_key, salience, decision FROM report_suppressions WHERE source = 'system_turn' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let of = |target: &str| {
            decided
                .iter()
                .find(|(topic, _, _)| topic.starts_with(&format!("system_turn:{target}:")))
                .map(|(_, salience, decision)| (salience.clone(), decision.clone()))
        };
        assert_eq!(of(&dm()), Some(("action".into(), "sent".into())), "{decided:?}");
        assert_eq!(of(&home()), Some(("fyi".into(), "digest".into())), "{decided:?}");
        let outbox: Vec<String> = sqlx::query_scalar("SELECT session_key FROM chat_outbox")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(outbox, vec![dm()]);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM report_digest_pending WHERE source = 'system_turn'").await, 1);
    }

    #[derive(Default)]
    struct Fallback {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl WorkToolHandler for Fallback {
        async fn handle(&self, _request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "handledBy": "fallback" }))
        }
    }

    #[tokio::test]
    async fn a_system_scope_call_never_reaches_the_fallback() {
        let pool = owner_pool(None).await;
        let fallback = Arc::new(Fallback::default());
        let tools = SystemWorkTools::new(pool.clone()).with_fallback(fallback.clone());
        let submit = WorkToolCall::Submit {
            title: "ship it".into(),
            requirements: vec!["tests pass | check: command [\"cargo\",\"test\"]".into()],
            worker: WorkerPreference::Any,
            project: None,
            cwd: None,
            checks: Vec::new(),
        };
        let request = |scope: ConversationScope, turn: Option<u64>| WorkToolRequest {
            engine_corrects: false,
            request_id: "req".into(),
            scope,
            turn,
            call: submit.clone(),
        };
        // No system turn in flight, and an app turn's token is not a system turn's.
        let app_turn = AppTurnGuard::begin("app-1", "ship it");
        for turn in [None, Some(app_turn.token())] {
            let refused = tools.handle(request(system_scope(), turn)).await.unwrap_err();
            assert_eq!(refused.code, "SUPERVISOR_WORK_SCOPE");
        }
        assert_eq!(fallback.calls.load(Ordering::SeqCst), 0);
        // Another scope is the next handler's.
        let other = ConversationScope { project_id: None, channel_key: "slack:T1:C1".into() };
        tools.handle(request(other, None)).await.unwrap();
        assert_eq!(fallback.calls.load(Ordering::SeqCst), 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await, 0);
    }
}
