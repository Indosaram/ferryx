//! The hub's own events handled by the supervisor engine (plan todo 11, GAP-8 and GAP-7).
//!
//! Lane events (the action loop, inbox alerts, cron problems, worker reports) used to run as
//! legacy Slack system turns whose tools could read and edit files but could not submit work.
//! They run here instead: one engine conversation in the system scope
//! ([`system_scope`]) on the app's typed work-tool path ([`SystemWorkTools`]).
//!
//! - Owner 2026-12-09: a system turn only reads and reports status. Send, answer and stop are
//!   refused where the hub dispatches them (`app_work::hub_event_tool`), and a submit is admitted
//!   held in `awaiting_owner` whatever its scope (`app_work::HUB_EVENT_NEEDS_OWNER`).
//! - The actor of a system turn is the installation's owner ([`admission::installation_owner`]),
//!   with adapter [`ChannelProvider::SYSTEM`], source id `system:<turn request id>` and the event
//!   text as its body.
//! - The event text is the hub's, not the owner's, so it never hands over, pauses or resumes a
//!   session and never answers or asks a project question.
//! - A system-scope request never reaches the Slack handler: the system tools answer every
//!   request of their scope themselves.
//! - This is the only loop that runs lane events as model turns: the legacy Slack system-turn
//!   loop was removed with the legacy intake (hardening plan B2). A hub without an engine runs
//!   [`relay_without_engine`] instead: each batch goes to its session through the report gate as
//!   received ([`report_unhandled`]), so no event is stranded and no other model answers it.
//! - A batch is receipted when its turn is admitted. When the engine turn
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
use super::{ChannelProvider, SupervisorRuntime};
use crate::chat::owner_turn::Conversation;
use crate::chat::session::SessionKey;
use crate::report_gate::{self, Decision, Report, Salience};
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::session_tools::SessionTools;
use crate::supervisor::work_call::{WorkToolHandler, WorkToolRejection, WorkToolRequest};

/// The conversation channel of the hub's own events.
pub const SYSTEM_CHANNEL: &str = "system";

/// Report source of a system turn's reply.
pub const SYSTEM_TURN_SOURCE: &str = "system_turn";

pub const SYSTEM_TURNS: OwnerChannel = OwnerChannel {
    channel_key: std::borrow::Cow::Borrowed(SYSTEM_CHANNEL),
    adapter: ChannelProvider::SYSTEM,
    owner_authored: false,
};

/// The conversation scope of every system turn: no project, channel `"system"`.
pub fn system_scope() -> ConversationScope {
    SYSTEM_TURNS.scope()
}

/// The work tools of the system conversation. Other scopes are refused, never delegated.
pub struct SystemWorkTools(AppWorkTools);

impl SystemWorkTools {
    pub fn new(pool: SqlitePool, runtime: Arc<SupervisorRuntime>) -> Self {
        Self(AppWorkTools::on(pool, runtime, SYSTEM_TURNS))
    }

    /// Serves the session tools (list, read, answer, send, stop) too.
    pub fn with_sessions(self, sessions: Arc<SessionTools>) -> Self {
        Self(self.0.with_sessions(sessions))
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
    rt: &SupervisorRuntime,
    request_id: &str,
    body: &str,
    work: &SubmitWork,
) -> Result<SubmitOutcome, AdmissionError> {
    let owner = admission::installation_owner(pool).await?;
    admission::submit_work(
        pool,
        rt,
        &SYSTEM_TURNS.actor(&owner, request_id, body),
        work,
    )
    .await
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
    rt: &SupervisorRuntime,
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
    admission::submit_hub_work(pool, rt, &actor, work, goal_id, hold).await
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
pub async fn cron_project(
    pool: &SqlitePool,
    cwd: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let hosts: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, host_id, git_common_dir FROM supervisor_project_hosts
          ORDER BY project_id, host_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(
        deepest_checkout(&hosts, crate::agent_control::LOCAL_HOST_ID, cwd)
            .map(|(project, host)| (project.to_owned(), host.to_owned())),
    )
}

/// [`cron_project`]'s pick among the checkouts holding `cwd`: the deepest first, then
/// `host_id`'s own row, then host id order.
fn deepest_checkout<'a>(
    hosts: &'a [(String, String, String)],
    host_id: &str,
    cwd: &str,
) -> Option<(&'a str, &'a str)> {
    checkouts_holding(hosts, host_id, cwd)
        .into_iter()
        .min_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)).then(a.3.cmp(b.3)))
        .map(|(_, _, project, host)| (project.as_str(), host.as_str()))
}

/// The `(project_id, host_id)` whose checkout holds `cwd` on `host_id`, from
/// `(project_id, host_id, git_common_dir)` rows. Rows on `host_id` itself come first; only when
/// none holds `cwd` does any other host's checkout count. Within that set the deepest checkout
/// wins, then host id order. Paths compare by [`comparable_path`].
pub fn project_of<'a>(
    hosts: &'a [(String, String, String)],
    host_id: &str,
    cwd: &str,
) -> Option<(&'a str, &'a str)> {
    checkouts_holding(hosts, host_id, cwd)
        .into_iter()
        // This host first, then the deepest checkout, then host id order.
        .min_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.3.cmp(b.3)))
        .map(|(_, _, project, host)| (project.as_str(), host.as_str()))
}

/// The rows whose checkout holds `cwd`, each as (not on `host_id`, checkout root length,
/// project, host).
fn checkouts_holding<'a>(
    hosts: &'a [(String, String, String)],
    host_id: &str,
    cwd: &str,
) -> Vec<(bool, usize, &'a String, &'a String)> {
    let cwd = comparable_path(cwd);
    hosts
        .iter()
        .filter_map(|(project, host, git_common_dir)| {
            let root = comparable_path(&admission::checkout_root(git_common_dir));
            admission::within(&root, &cwd).then_some((host != host_id, root.len(), project, host))
        })
        .collect()
}

/// `path` with `/` separators, lowercased when it is a Windows-style (drive letter) path.
pub fn comparable_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        path.to_lowercase()
    } else {
        path
    }
}

/// The engine's lane-event dispatcher: one system turn at a time, replies through the report
/// gate to the session the batch was addressed to.
pub struct SystemTurns {
    pool: SqlitePool,
    supervisor: Arc<dyn Conversation>,
    /// The owner DM lead: a batch addressed to it is owner-urgent.
    lead: String,
    busy: Arc<tokio::sync::Mutex<()>>,
}

impl SystemTurns {
    pub fn new(pool: SqlitePool, supervisor: Arc<dyn Conversation>, lead: String) -> Self {
        Self {
            pool,
            supervisor,
            lead,
            busy: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// One lane-event tick. Returns the batches admitted to a system turn: at most one. `dispatch_tick` awaits the store between
    /// batches, and a turn that ends in that gap (a failed launch) frees `busy`, so the tick
    /// itself refuses every batch after its first admission; the rest wait for the next tick.
    pub async fn tick(&self, now: chrono::DateTime<chrono::Utc>) -> crate::Result<usize> {
        let mut admitted = false;
        // Lane events go to the wake service of the generation whose work tools the engine runs.
        let runtime = self.supervisor.runtime();
        crate::lanes::dispatch::dispatch_tick(&self.pool, &runtime, now, |key, text| {
            let admit = !admitted && self.admit(key, text);
            admitted |= admit;
            std::future::ready(admit)
        })
        .await
    }

    /// False without running while a system turn is in flight, otherwise the turn is spawned and
    /// this returns true at once, so the tick never waits for the engine.
    fn admit(&self, key: SessionKey, text: String) -> bool {
        let Ok(busy) = self.busy.clone().try_lock_owned() else {
            return false;
        };
        let pool = self.pool.clone();
        let supervisor = self.supervisor.clone();
        let urgent = key.storage_key() == self.lead;
        crate::running_bot::spawn(async move {
            let _busy = busy;
            let request_id = uuid::Uuid::new_v4().to_string();
            let turn = AppTurnGuard::begin_on(
                supervisor.runtime().turns(),
                SYSTEM_TURNS,
                &request_id,
                &text,
            );
            let reply = crate::usage::with_cause(
                crate::usage::CallCause::new(SYSTEM_TURN_SOURCE),
                supervisor.converse(&system_scope(), turn.token(), &text),
            )
            .await;
            drop(turn);
            match reply {
                Ok(reply) => {
                    let reply = crate::supervisor::project_record::strip_record_blocks(&reply);
                    if let Err(error) = report(&pool, &key, &text, &reply, urgent).await {
                        tracing::warn!(%error, "the system turn's reply was not queued");
                    }
                }
                Err(fault) => {
                    tracing::warn!(%fault, "the system turn failed; its events go to the owner as received");
                    if let Err(error) =
                        report_unhandled(&pool, &key, &text, urgent, ENGINE_FAILED).await
                    {
                        tracing::warn!(%error, "the events of a failed system turn were not queued");
                    }
                }
            }
        });
        true
    }

    /// Waits until no system turn is in flight.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn settled(&self) {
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
    let salience = if urgent {
        Salience::Action
    } else {
        Salience::Fyi
    };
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
    why: (&'static str, &'static str),
) -> crate::Result<Decision> {
    let target = key.storage_key();
    let salience = if urgent {
        Salience::Action
    } else {
        Salience::Fyi
    };
    let event_hash = report_gate::state_hash(event);
    let line = crate::locale::text(why.0, why.1);
    // Each failed batch is its own state: `dispatch_tick` already withholds a repeated fact, and
    // the same text failing again later is news the owner has not been told.
    let id = uuid::Uuid::new_v4().to_string();
    let report = Report::new(
        id.clone(),
        SYSTEM_TURN_SOURCE,
        format!(
            "{SYSTEM_TURN_SOURCE}_unhandled:{target}:{}",
            &event_hash[..16]
        ),
        salience,
        line,
    )
    .with_state(&id)
    .with_quote(event);
    let text = format!("{}\n{event}", report.body);
    let (decision, _) =
        report_gate::queue_delivery(pool, &target, &report, false, &text, None).await?;
    Ok(decision)
}

/// Why a batch went to the owner as received: the engine's turn failed.
const ENGINE_FAILED: (&str, &str) = (
    "엔진이 허브 이벤트를 처리하지 못해 받은 그대로 전달합니다.",
    "The supervisor engine could not handle these hub events; here they are as received.",
);

/// Why a batch went to the owner as received: this hub runs no supervisor engine.
const NO_ENGINE: (&str, &str) = (
    "이 허브에는 감독 엔진이 없어 허브 이벤트를 받은 그대로 전달합니다.",
    "No supervisor engine runs on this hub, so these hub events are delivered as received.",
);

/// One lane-event tick of a hub without an engine: every due batch goes to the session it was
/// addressed to through the report gate as received (an Action report for the owner DM lead,
/// an FYI otherwise), and is receipted only once the gate took it. A batch the gate did not
/// take stays queued for the next tick. Returns the batches delivered.
pub async fn relay_without_engine(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    lead: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> crate::Result<usize> {
    crate::lanes::dispatch::dispatch_tick(pool, rt, now, |key, text| async move {
        let urgent = key.storage_key() == lead;
        match report_unhandled(pool, &key, &text, urgent, NO_ENGINE).await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(%error, "a hub event batch was not queued for the owner; it stays queued");
                false
            }
        }
    })
    .await
}

/// The lane-event loop of a hub without an engine: every 5 s one [`relay_without_engine`].
pub async fn serve_without_engine(pool: SqlitePool, rt: Arc<SupervisorRuntime>, lead: String) {
    let mut ticks = tokio::time::interval(std::time::Duration::from_secs(5));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        if let Err(error) = relay_without_engine(&pool, &rt, &lead, chrono::Utc::now()).await {
            tracing::warn!(%error, "lane event relay tick failed; events remain queued");
        }
    }
}

/// The engine's lane-event loop: every 5 s one [`SystemTurns::tick`].
pub async fn serve(pool: SqlitePool, supervisor: Arc<dyn Conversation>, lead: String) {
    let turns = SystemTurns::new(pool, supervisor, lead);
    let mut ticks = tokio::time::interval(std::time::Duration::from_secs(5));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        if let Err(error) = turns.tick(chrono::Utc::now()).await {
            tracing::warn!(%error, "system lane event tick failed; events remain queued");
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod tests {
    use super::*;
    use crate::chat::work_tools::ChatWorkTools;
    use crate::supervisor::admission::OperationClass;
    use crate::supervisor::fake_core_host;
    use crate::supervisor::work_call::{WorkToolCall, WorkerPreference};
    use crate::supervisor::{bind_project_host, create_project, ensure_identity};

    pub const OWNER: &str = "desktop:owner";

    /// The owner DM lead the lane events address.
    pub fn dm() -> String {
        SessionKey::new("slack", None::<String>, "D0DM", None::<String>, "U0OWNER")
            .with_bot_id("U0BOT")
            .storage_key()
    }

    /// A hub with one owner and one project on one host.
    pub async fn owner_pool() -> SqlitePool {
        owner_pool_on(crate::storage::memory().await.unwrap()).await
    }

    /// [`owner_pool`] over a database the caller opened.
    pub async fn owner_pool_on(pool: SqlitePool) -> SqlitePool {
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let project = create_project(
            &pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/example/ferryx",
        )
        .await
        .unwrap();
        bind_project_host(
            &pool,
            &project.project_id,
            "host-a",
            "/home/owner/code/ferryx/.git",
        )
        .await
        .unwrap();
        pool
    }

    /// [`owner_pool`] with `ferryx` on a second host, `host-b`, and a second project, `other`.
    pub(crate) async fn two_host_pool() -> SqlitePool {
        let pool = owner_pool().await;
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let ferryx: String = sqlx::query_scalar("SELECT project_id FROM supervisor_projects")
            .fetch_one(&pool)
            .await
            .unwrap();
        bind_project_host(&pool, &ferryx, "host-b", "/srv/ferryx/.git")
            .await
            .unwrap();
        let other = create_project(
            &pool,
            &identity.supervisor_id,
            "other",
            "github.com/example/other",
        )
        .await
        .unwrap();
        bind_project_host(
            &pool,
            &other.project_id,
            "host-a",
            "/home/owner/code/other/.git",
        )
        .await
        .unwrap();
        pool
    }

    /// The project name and host of every goal, oldest first.
    pub(crate) async fn goal_targets(pool: &SqlitePool) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT p.name, b.host_id FROM supervisor_goals g
               JOIN supervisor_projects p ON p.project_id = g.project_id
               JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id
              ORDER BY g.rowid",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// Stores `text` as the newest reply of the panel chat `thread`.
    pub(crate) async fn store_chat_reply(pool: &SqlitePool, thread: &str, text: &str) {
        sqlx::query(
            "INSERT INTO supervisor_chat_turns(turn_id, thread_id, role, content, created_at)
             VALUES(?, ?, 'assistant', ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(thread)
        .bind(text)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }

    /// How many questions about `missing` are open.
    pub(crate) async fn open_questions(pool: &SqlitePool, missing: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM supervisor_questions WHERE missing = ? AND status = 'open'",
        )
        .bind(missing)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// An owner chat's engine: every turn submits work that names no project, as the model does
    /// whatever the owner wrote, or calls no work tool at all while `quiet` is set. The next
    /// turn fails after its tool calls when `cut` is set, and tells `hold` and never ends when that
    /// is set.
    pub(crate) struct Submitting {
        tools: ChatWorkTools,
        pub(crate) cut: std::sync::atomic::AtomicBool,
        pub(crate) quiet: std::sync::atomic::AtomicBool,
        pub(crate) hold: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
        /// What the next stop waits for before the engine has ended its turn.
        pub(crate) ending: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
    }

    impl Submitting {
        pub(crate) fn new(pool: &SqlitePool) -> Arc<Self> {
            let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
            Arc::new(Self {
                tools: ChatWorkTools::new(pool.clone(), runtime),
                cut: Default::default(),
                quiet: Default::default(),
                hold: Default::default(),
                ending: Default::default(),
            })
        }
    }

    #[async_trait]
    impl Conversation for Submitting {
        async fn converse(
            &self,
            scope: &ConversationScope,
            turn: u64,
            _message: &str,
        ) -> std::result::Result<String, String> {
            if !self.quiet.load(std::sync::atomic::Ordering::SeqCst) {
                let submit = WorkToolCall::Submit {
                    title: "Write result.txt".into(),
                    requirements: vec![
                        "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                    ],
                    worker: WorkerPreference::Any,
                    project: None,
                    cwd: None,
                    checks: Vec::new(),
                };
                self.tools
                    .handle(WorkToolRequest {
                        engine_corrects: false,
                        request_id: "submitting".into(),
                        scope: scope.clone(),
                        turn: Some(turn),
                        call: submit,
                    })
                    .await
                    .map_err(|rejection| rejection.message)?;
            }
            let hold = self.hold.lock().unwrap().take();
            if let Some(held) = hold {
                held.notify_one();
                std::future::pending::<()>().await;
            }
            if self.cut.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err("MHC_ENGINE_EXITED: gone".into());
            }
            self.tools.finish_turn(scope, turn).await;
            Ok("noted".into())
        }

        async fn stop(&self, _scope: &ConversationScope) {
            let ending = self.ending.lock().unwrap().take();
            if let Some(ending) = ending {
                ending.notified().await;
            }
        }

        fn runtime(&self) -> Arc<SupervisorRuntime> {
            SupervisorRuntime::of_test_thread()
        }
    }

    /// Queues one lane event for `lead`, old enough to be past the batching window.
    pub async fn queue_event(pool: &SqlitePool, lead: &str, kind: &str, body: &str) {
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

    #[cfg(test)]
    mod cases {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use serde_json::json;

        use super::super::*;
        use super::*;
        use crate::supervisor::admission::OperationClass;
        use crate::supervisor::fake_core_host;
        use crate::supervisor::work_call::{WorkToolCall, WorkerPreference};

        /// The home channel routine events are reported to.
        fn home() -> String {
            SessionKey::new("slack", Some("T1"), "C0HOME", None::<String>, "")
                .with_bot_id("U0BOT")
                .storage_key()
        }

        #[test]
        fn project_of_prefers_the_sessions_own_host_then_the_deepest_checkout() {
            let hosts = vec![
                ("p1".to_owned(), "local".to_owned(), "/a/.git".to_owned()),
                ("p2".to_owned(), "host-b".to_owned(), "/a/b/.git".to_owned()),
            ];
            assert_eq!(project_of(&hosts, "local", "/a/b/c"), Some(("p1", "local")));
            assert_eq!(
                project_of(&hosts, "host-b", "/a/b/c"),
                Some(("p2", "host-b"))
            );
            assert_eq!(
                project_of(&hosts, "host-c", "/a/b/c"),
                Some(("p2", "host-b"))
            );
            assert_eq!(project_of(&hosts, "local", "/ab"), None);
        }

        #[test]
        fn a_cron_job_takes_the_deepest_checkout_then_this_host() {
            let hosts = vec![
                ("p1".to_owned(), "local".to_owned(), "/a/.git".to_owned()),
                ("p2".to_owned(), "host-b".to_owned(), "/a/b/.git".to_owned()),
                ("p3".to_owned(), "host-a".to_owned(), "/a/b/.git".to_owned()),
            ];
            // A session prefers its own host's checkout; a cron job the deepest one.
            assert_eq!(project_of(&hosts, "local", "/a/b/c"), Some(("p1", "local")));
            assert_eq!(
                deepest_checkout(&hosts, "local", "/a/b/c"),
                Some(("p3", "host-a"))
            );
            assert_eq!(
                deepest_checkout(&hosts, "host-b", "/a/b/c"),
                Some(("p2", "host-b"))
            );
        }

        async fn count(pool: &SqlitePool, sql: &str) -> i64 {
            sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
        }

        #[tokio::test]
        async fn a_lane_event_runs_one_system_turn_in_the_engine() {
            let pool = owner_pool().await;
            queue_event(&pool, &dm(), "action_loop", "WORK on the failing build").await;
            let (core, host, _data) = fake_core_host::core(&pool).await;
            let turns = SystemTurns::new(pool.clone(), core, dm());
            assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
            turns.settled().await;
            let prompts = host.messages();
            assert_eq!(prompts.len(), 1, "{prompts:?}");
            assert!(
                prompts[0].contains("[LANE_EVENT]") && prompts[0].contains("action_loop"),
                "{prompts:?}"
            );
            let reason: String = sqlx::query_scalar("SELECT delivery_reason FROM lane_events")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(reason, "lead_turn");
        }

        #[tokio::test]
        async fn an_upgraded_hub_with_legacy_history_runs_lane_events_in_the_engine() {
            // Legacy history (an omo import) once kept lane events on the legacy Slack loop. That loop
            // is gone: the engine is the one dispatcher whatever the history.
            let pool = owner_pool().await;
            crate::supervisor::cutover::note_import(&pool)
                .await
                .unwrap();
            queue_event(&pool, &dm(), "action_loop", "item").await;
            let (core, host, _data) = fake_core_host::core(&pool).await;
            let turns = SystemTurns::new(pool.clone(), core, dm());
            assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
            turns.settled().await;
            assert_eq!(host.messages().len(), 1);
            assert_eq!(
                count(
                    &pool,
                    "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL"
                )
                .await,
                0
            );
        }

        /// A hub without an engine strands no lane event: each batch reaches its session through the
        /// report gate as received (the owner-urgent one now, the routine one in the digest), is
        /// receipted once, and no model runs.
        #[tokio::test]
        async fn without_an_engine_lane_events_reach_the_owner_as_received_once() {
            let pool = owner_pool().await;
            let urgent = "a cron job failed three times";
            let routine = "nightly build retried";
            queue_event(&pool, &dm(), "cron_problem", urgent).await;
            queue_event(&pool, &home(), "action_loop", routine).await;
            assert_eq!(
                relay_without_engine(
                    &pool,
                    &crate::supervisor::SupervisorRuntime::of_test_thread(),
                    &dm(),
                    chrono::Utc::now()
                )
                .await
                .unwrap(),
                2
            );
            let outbox: Vec<(String, String)> =
                sqlx::query_as("SELECT session_key, text FROM chat_outbox")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(outbox.len(), 1, "{outbox:?}");
            assert_eq!(outbox[0].0, dm());
            assert!(
                outbox[0].1.contains(urgent) && outbox[0].1.contains("cron_problem"),
                "{outbox:?}"
            );
            let digested: Vec<String> = sqlx::query_scalar(
                "SELECT quote FROM report_digest_pending WHERE source = 'system_turn'",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(digested.len(), 1, "{digested:?}");
            assert!(digested[0].contains(routine), "{digested:?}");
            assert_eq!(
                count(
                    &pool,
                    "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL"
                )
                .await,
                0
            );
            assert_eq!(
                relay_without_engine(
                    &pool,
                    &crate::supervisor::SupervisorRuntime::of_test_thread(),
                    &dm(),
                    chrono::Utc::now()
                )
                .await
                .unwrap(),
                0,
                "delivered once"
            );
            assert_eq!(
                count(&pool, "SELECT COUNT(*) FROM report_suppressions").await,
                2
            );
        }

        #[tokio::test]
        async fn a_failed_engine_turn_hands_its_batch_to_the_owner_once_as_received() {
            let pool = owner_pool().await;
            let urgent = "Ada가 보낸 메일: 오늘 마감 계약서 서명 대기";
            let routine = "nightly 빌드 재시도 완료";
            queue_event(&pool, &dm(), "inbox_urgent", urgent).await;
            queue_event(&pool, &home(), "action_loop", routine).await;
            let (core, host, _data) = fake_core_host::core(&pool).await;
            host.fail_runs();
            let turns = SystemTurns::new(pool.clone(), core, dm());
            // A failed launch ends its turn at once; the next batch still waits for the next tick.
            assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
            turns.settled().await;
            assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
            turns.settled().await;
            assert!(host.messages().is_empty());
            let decided: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT topic_key, salience, decision FROM report_suppressions WHERE source = 'system_turn' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
            let of = |target: &str| {
                decided
                    .iter()
                    .find(|(topic, _, _)| {
                        topic.starts_with(&format!("system_turn_unhandled:{target}:"))
                    })
                    .map(|(_, salience, decision)| (salience.clone(), decision.clone()))
            };
            // The owner-urgent batch reaches the owner DM now, its text as received.
            assert_eq!(
                of(&dm()),
                Some(("action".into(), "sent".into())),
                "{decided:?}"
            );
            let outbox: Vec<(String, String)> =
                sqlx::query_as("SELECT session_key, text FROM chat_outbox")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(outbox.len(), 1, "{outbox:?}");
            assert_eq!(outbox[0].0, dm());
            assert!(
                outbox[0].1.contains(urgent) && outbox[0].1.contains("inbox_urgent"),
                "{outbox:?}"
            );
            // The routine batch goes to the digest, its text as received.
            assert_eq!(
                of(&home()),
                Some(("fyi".into(), "digest".into())),
                "{decided:?}"
            );
            let digested: Vec<String> = sqlx::query_scalar(
                "SELECT quote FROM report_digest_pending WHERE source = 'system_turn'",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(digested.len(), 1, "{digested:?}");
            assert!(digested[0].contains(routine), "{digested:?}");
            // Both batches were receipted at admission and are never dispatched again.
            assert_eq!(
                count(
                    &pool,
                    "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL"
                )
                .await,
                0
            );
            assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 0);
            turns.settled().await;
            assert_eq!(
                count(&pool, "SELECT COUNT(*) FROM report_suppressions").await,
                2
            );
        }

        #[tokio::test]
        async fn a_system_submit_beyond_the_baseline_waits_for_the_owner() {
            let pool = owner_pool().await;
            let work = SubmitWork {
                project_id: None,
                host_id: None,
                kind: None,
                title: "Fix cron nightly".into(),
                instruction: "Fix the nightly job.".into(),
                requirements: vec![crate::supervisor::app_work::requirement_spec(
                    0,
                    "the next run succeeds",
                    &crate::lanes::signals::DoneSignal::command(vec![
                        "cargo".into(),
                        "test".into(),
                    ]),
                )],
                cwd: None,
                operations: vec![OperationClass::Edit, OperationClass::Push],
                turn_limit: None,
            };
            let outcome = submit(
                &pool,
                &crate::supervisor::SupervisorRuntime::of_test_thread(),
                "cron-nightly-1",
                "cron_problem: nightly failed",
                &work,
            )
            .await
            .unwrap();
            let SubmitOutcome::AwaitingOwner(held) = outcome else {
                panic!("expected awaiting_owner, got {outcome:?}");
            };
            assert!(
                held.state_detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("push")),
                "{held:?}"
            );
            assert_eq!(held.grant, vec![OperationClass::Edit]);
            let (adapter, source): (String, String) =
                sqlx::query_as("SELECT source_adapter, source_message_id FROM supervisor_requests")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(
                (adapter.as_str(), source.as_str()),
                ("system", "system:cron-nightly-1")
            );
        }

        #[tokio::test]
        async fn a_no_reply_answer_queues_nothing() {
            let pool = owner_pool().await;
            queue_event(&pool, &dm(), "inbox_urgent", "SAY_NOTHING").await;
            let (core, host, _data) = fake_core_host::core(&pool).await;
            let turns = SystemTurns::new(pool.clone(), core, dm());
            assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
            turns.settled().await;
            assert_eq!(host.messages().len(), 1);
            assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 0);
            assert_eq!(
                count(&pool, "SELECT COUNT(*) FROM report_suppressions").await,
                0
            );
        }

        #[tokio::test]
        async fn an_owner_urgent_reply_is_an_action_report_and_a_routine_one_a_digest_topic() {
            let pool = owner_pool().await;
            let body = "결제 승인 요청 확인 필요 오늘 마감 계약서 서명 대기";
            queue_event(&pool, &dm(), "inbox_urgent", body).await;
            queue_event(&pool, &home(), "action_loop", body).await;
            let (core, _host, _data) = fake_core_host::core(&pool).await;
            let turns = SystemTurns::new(pool.clone(), core, dm());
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
            assert_eq!(
                of(&dm()),
                Some(("action".into(), "sent".into())),
                "{decided:?}"
            );
            assert_eq!(
                of(&home()),
                Some(("fyi".into(), "digest".into())),
                "{decided:?}"
            );
            let outbox: Vec<String> = sqlx::query_scalar("SELECT session_key FROM chat_outbox")
                .fetch_all(&pool)
                .await
                .unwrap();
            assert_eq!(outbox, vec![dm()]);
            assert_eq!(
                count(
                    &pool,
                    "SELECT COUNT(*) FROM report_digest_pending WHERE source = 'system_turn'"
                )
                .await,
                1
            );
        }

        #[derive(Default)]
        struct OtherScope {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl WorkToolHandler for OtherScope {
            async fn handle(&self, _request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "handledBy": "slack" }))
            }
        }

        #[tokio::test]
        async fn router_keeps_system_scope_refusals_with_the_system_handler() {
            use crate::supervisor::work_router::{WorkScopeKind, WorkToolRouter};

            let pool = owner_pool().await;
            let other_handler = Arc::new(OtherScope::default());
            let mut tools = WorkToolRouter::default();
            tools.register(
                WorkScopeKind::System,
                Arc::new(SystemWorkTools::new(
                    pool.clone(),
                    crate::supervisor::SupervisorRuntime::of_test_thread(),
                )),
            );
            tools.register(WorkScopeKind::Chat, other_handler.clone());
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
            let app_turn = AppTurnGuard::begin(
                crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
                "app-1",
                "ship it",
            );
            for turn in [None, Some(app_turn.token())] {
                let refused = tools
                    .handle(request(system_scope(), turn))
                    .await
                    .unwrap_err();
                assert_eq!(refused.code, "SUPERVISOR_WORK_SCOPE");
            }
            assert_eq!(other_handler.calls.load(Ordering::SeqCst), 0);
            let other = ConversationScope {
                project_id: None,
                channel_key: "slack:T1:C1".into(),
            };
            tools.handle(request(other, None)).await.unwrap();
            assert_eq!(other_handler.calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await,
                0
            );
        }
    }
}
