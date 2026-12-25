//! The retained mhc supervisor runtime: one owned `mhc --mode rpc --multi-session` engine over
//! stdio, with role-scoped sessions.
//!
//! - The engine is checked with `get_protocol_info` before anything else is sent. A build that
//!   lacks a required capability is a named [`SupervisorFault::Capability`] and the runtime
//!   performs no automatic action (no session, no prompt) until a relaunch passes the check.
//! - One serialized owner-ingest session learns from owner-authored text. Conversations are
//!   retained per project/channel scope with memory writes denied and the typed work tools on.
//!   [`DECISION_SLOTS`] decision slots run memory-write-denied sessions without effect tools; an
//!   occupied slot never stalls another slot or owner cancellation. A convergence check always
//!   gets a fresh context.
//! - Durable session identities are persisted and verified on resume; a resumed session that
//!   returns another identity is refused. A session the engine closed (for any reason, known or
//!   not, e.g. `idle_evicted` or `host_shutdown`) is resumed on its next use.
//! - The engine's own exit timers are disabled at launch
//!   ([`super::mhc_profile::HOST_LIFECYCLE_ENV`], one day), so the hub decides when the engine
//!   ends. The lead engine sleeps after
//!   [`MhcProfileConfig::idle_sleep`] of continuous idleness with nothing outstanding (no turn,
//!   dialog, waking message, open question or open lane): its stdin is closed, the process ends
//!   and its sessions are kept. A hub-chosen sleep is not an engine fault and schedules no
//!   backoff; the next owner message or waking event relaunches the engine and resumes the same
//!   durable sessions.
//! - Faults are typed and secret-redacted. There is no model fallback: a provider failure is
//!   reported, never answered by another model, and an engine-side model fallback is refused.
//! - Only owner turns whose prompt bytes were never written can survive an engine relaunch.
//!   Written turns have unknown outcomes and are reported, never retransmitted.
//! - One process owns the profile at a time: the exclusive OS lock `<data>/mhc-supervisor.lock`
//!   is taken before the launch and released only once the owned child is reaped. A successor
//!   (a handover's new daemon) waits a bounded time for it, then reports
//!   [`SupervisorFault::ProfileBusy`] with nothing launched or sent.
//! - Teardown: the engine lives as long as a hub generation supervises it. When that
//!   generation ends (hub stop, handover retirement) the engine's stdin is closed, it gets
//!   [`SHUTDOWN_GRACE`] to exit, then it is killed and reaped; no call relaunches it until the
//!   next generation supervises again. A process that never owned the engine (the MCP server)
//!   reports [`SupervisorFault::NotRunning`] instead of using another model.
mod compaction;
mod work_tools;

pub use work_tools::{WorkScopeKind, WorkToolRouter};

mod health;
mod install;
mod launcher;
mod lead;
mod lifecycle;
mod session;
mod sessions;
mod turn;
mod work_call;

pub use health::*;
pub use install::*;
pub use launcher::*;
pub use lead::*;
pub use sessions::*;
pub use work_call::*;

use turn::*;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use super::mhc_fault::{redact, SupervisorFault, TurnContext, TurnFault};
use super::mhc_profile::{
    profile_lock_held, ConversationScope, MhcProfile, MhcProfileConfig, PersistedSession,
    ProfileLock, RoleSpec, SessionRole, SessionStore, CLIENT_CAPABILITIES, DECISION_SLOTS,
};
use super::mhc_stdio::{
    BoxedReader, BoxedWriter, RequestError, StdioClient, WORK_REPLY_REQUEST, WORK_SEQUENCE_FIELD,
};
use super::supervisor;
use crate::error::HubError;
use crate::lanes::kibitzer::ModelTurn;
use crate::supervisor::panel_contract::{FleetSession, PendingPrompt, SessionControl, SessionRef};

/// First relaunch delay after a failed launch or an early exit; doubled per failure up to
/// [`MAX_BACKOFF`].
pub const MIN_BACKOFF: Duration = Duration::from_secs(5);
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// How long a stopping engine gets to exit after its stdin closes before it is killed.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How long a killed engine gets to be reaped before its profile lock is released anyway.
pub const KILL_WAIT: Duration = Duration::from_secs(5);
/// An engine that exits sooner than this after its launch counts as a failed launch for the
/// relaunch backoff; one that ran longer resets the backoff.
pub const STABLE_UPTIME: Duration = Duration::from_secs(60);
/// Retry interval while another supervisor holds the profile lock.
const PROFILE_LOCK_POLL: Duration = Duration::from_millis(250);
/// Work-tool requests answered at once; further requests wait in the bounded work queue.
const MAX_WORK_IN_FLIGHT: usize = 8;
/// [`SupervisorHealth::detail`] of a lead that slept after an idle stretch.
const SLEEP_DETAIL: &str = "slept after an idle stretch; its sessions are kept";
/// [`Inner::run_state`] once the engine is stopped with the hub. `0` is unsupervised use
/// (tests, a direct start); any other value is the token of the supervising generation.
const STOPPED: u64 = u64::MAX;
const MAX_TURN_TEXT_BYTES: usize = 1024 * 1024;
const MAX_TURN_EVENTS: usize = 100_000;
/// Engine calls kept in memory while no usage sink is set.
const UNRECORDED_KEPT: usize = 256;
const DIALOG_METHODS: [&str; 6] = [
    "select",
    "confirm",
    "input",
    "editor",
    "question",
    "custom_unsupported",
];

/// Live streaming event emitted while an [`MhcSupervisor`] turn runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MhcStreamEvent {
    TextDelta(String),
    ToolStart {
        call_id: String,
        name: String,
        summary: Option<String>,
    },
    ToolEnd {
        call_id: String,
        name: String,
        ok: bool,
        summary: Option<String>,
    },
}

/// How long the model picker waits for the engine's model list.
const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// One entry of the engine's `get_available_models` answer.
fn engine_model(model: &Value) -> Option<crate::harness::HarnessModel> {
    let provider = model["provider"].as_str()?;
    let id = model["id"].as_str()?;
    Some(crate::harness::HarnessModel {
        id: format!("{provider}/{id}"),
        name: model["name"].as_str().unwrap_or(id).to_owned(),
        context_tokens: model["contextWindow"].as_u64().unwrap_or_default(),
        images: model["input"]
            .as_array()
            .is_some_and(|input| input.iter().any(|kind| kind == "image")),
        efforts: Vec::new(),
        default_effort: None,
    })
}

/// What an owner's turn carries besides its text.
#[derive(Clone, Default)]
pub struct TurnExtras {
    pub images: Vec<crate::harness::TurnImage>,
    /// The model the owner chose for this turn, as `(provider, model id)`. The session returns to
    /// the default model on its next turn.
    pub model: Option<(String, String)>,
}

/// Outcome of [`MhcSupervisor::converse_stream`]: either a completed reply or a graceful
/// cancellation carrying any partial text streamed before abort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MhcStreamOutcome {
    Completed(String),
    Cancelled { partial_reply: String },
}

type StreamTurnResult = Result<MhcStreamOutcome, SupervisorFault>;

/// What can end a turn from outside the engine: the hub's cancellation, its caller going away,
/// or its deadline.
struct TurnLink<'a> {
    cancel: &'a mut watch::Receiver<u64>,
    epoch: u64,
    cancellable: bool,
    caller: &'a mut oneshot::Sender<StreamTurnResult>,
    /// The caller's deadline over the whole call; once the prompt is accepted, the earlier of
    /// it and the engine's turn limit.
    deadline: Option<tokio::time::Instant>,
}

/// Spawns `mhc` with [`super::mhc_profile::LAUNCH_ARGS`] and the hub child environment, in the
/// profile directory, with piped stdio and stderr in an owner-only log.
pub struct ProcessLauncher {
    search_path: Option<OsString>,
    pathext: Option<OsString>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitPayload {
    title: String,
    requirements: Vec<String>,
    #[serde(default)]
    worker: Option<WorkerPreference>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    /// Optional, so an engine that sends only `title`/`requirements`/`worker` still parses.
    #[serde(default)]
    checks: Vec<Value>,
    /// The parts of a `submit_plan`.
    #[serde(default)]
    parts: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StatusPayload {
    #[serde(default)]
    goal_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CorrectPayload {
    goal_id: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReadPayload {
    session_ref: String,
    #[serde(default)]
    lines: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AnswerPayload {
    session_ref: String,
    prompt_id: String,
    #[serde(default)]
    screen_revision: Option<String>,
    option_index: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SendPayload {
    session_ref: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StopPayload {
    session_ref: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RecommendPayload {
    question_id: String,
    option_index: usize,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectivePayload {
    text: String,
    #[serde(default)]
    effect: Option<Value>,
}

/// Executes the session work tools over agent control. Constructed with its dependencies like
/// the other work-tool services; the answer gate defaults to [`RefuseUnlearned`].
pub struct SessionTools {
    control: Arc<dyn SessionControl>,
    fleet: Arc<dyn FleetSource>,
    gate: Arc<dyn AnswerGate>,
}

#[derive(Debug, Clone)]
struct OpenSession {
    handle: String,
    durable_id: String,
    /// `provider/model` the hub last knows the session to be set to. The engine's own fallback
    /// inside a turn does not change it.
    model: Option<String>,
}

struct Engine {
    client: Arc<StdioClient>,
    generation: u64,
    pid: Option<u32>,
    info: ProtocolInfo,
    /// Live routing handles of durable roles.
    handles: Mutex<HashMap<String, OpenSession>>,
    /// True when there is an owned process to wait for and kill.
    owned: bool,
    /// Kills the owned process; its exit watcher reaps it.
    kill: Mutex<Option<oneshot::Sender<()>>>,
    /// Turns true when the owned process was reaped.
    exited: watch::Receiver<bool>,
    /// The cross-process profile lock, held until the owned process is reaped.
    lock: Mutex<Option<ProfileLock>>,
    launched_at: tokio::time::Instant,
}

struct EngineState {
    current: Option<Arc<Engine>>,
    generation: u64,
    last_fault: Option<SupervisorFault>,
    retry_at: Option<tokio::time::Instant>,
    backoff: Duration,
}

/// Exclusive use of one role's context for one turn, released after any abort drain.
enum Lease {
    Slot {
        _permit: OwnedSemaphorePermit,
        slot: usize,
        inner: Arc<Inner>,
    },
    /// Held only so its drop releases the role's exclusive context.
    Exclusive { _guard: OwnedMutexGuard<()> },
}

/// A turn that must be aborted, drained or closed after its caller got the outcome.
struct Cleanup {
    engine: Arc<Engine>,
    handle: String,
    events: mpsc::UnboundedReceiver<Value>,
    abort: bool,
    close: bool,
    /// The turn's outcome is unknown (a prompt that may still be accepted late, or one the
    /// engine queued or handled instead of starting): a durable role forgets its handle and
    /// the session is closed, so nothing of this turn can reach the role's next turn.
    reset: bool,
}

enum Step {
    More,
    Settled(Result<String, SupervisorFault>),
    Closed(String),
    Refuse(SupervisorFault),
}

#[derive(Default)]
struct TurnCollector {
    text: String,
    error: Option<String>,
    events: usize,
    /// Usage summed over every assistant message of the turn; unreported counts stay unknown.
    usage: crate::usage::TokenUsage,
    /// Provider and model the engine reported answering with (the last assistant message).
    provider: Option<String>,
    model: Option<String>,
    /// Owner-pinned `provider/model` of the lane, checked against the engine's report.
    pinned: Option<String>,
    /// Optional callback invoked for live text deltas and tool execution boundaries.
    on_event: Option<Arc<dyn Fn(MhcStreamEvent) + Send + Sync>>,
    /// Cumulative streamed text retained across the turn so cancellation can return partial output.
    partial_text: String,
    /// Text already emitted via incremental deltas for the assistant message currently in flight.
    message_streamed: String,
}

/// [`LeadActivity`] over the hub's SQLite pool: open lanes, open owner questions, pending
/// approvals and pending wakes. The queries read only; nothing is written by a sleep check. An
/// engine dialog is not read here: it is asked and answered inside the turn that opened it, so
/// the turn in flight ([`Awake`]) already keeps the lead awake.
#[derive(Clone)]
pub struct SqliteLeadActivity {
    pool: sqlx::SqlitePool,
}

/// One turn (and any dialog inside it) in flight: the lead never sleeps while one is, and its
/// idle clock restarts when the turn ends.
struct Awake {
    inner: Arc<Inner>,
}

struct Inner {
    profile: MhcProfile,
    launcher: Arc<dyn EngineLauncher>,
    store: Mutex<SessionStore>,
    engine: tokio::sync::Mutex<EngineState>,
    health: watch::Sender<SupervisorHealth>,
    slots: Arc<Semaphore>,
    free_slots: Mutex<Vec<usize>>,
    /// Held across a whole owner ingest (dedupe check, turn, record).
    ingest_order: tokio::sync::Mutex<()>,
    /// Held by the ingest turn until any abort drain is done.
    ingest_session: Arc<tokio::sync::Mutex<()>>,
    conversations: Mutex<HashMap<String, ConversationEntry>>,
    /// The turn each conversation is running, by conversation key.
    live: Mutex<HashMap<String, LiveTurn>>,
    turn_serial: AtomicU64,
    cancel: watch::Sender<u64>,
    /// The installed work-tool handler, with the supervisor runtime of the hub generation that
    /// installed it (whose turns its tools look a request's turn token up in).
    work: RwLock<(
        Arc<dyn WorkToolHandler>,
        Arc<crate::supervisor::SupervisorRuntime>,
    )>,
    /// Decisions waiting for a slot; mirrored in [`SupervisorHealth::queued_decisions`].
    queued: AtomicUsize,
    /// `0` unsupervised, [`STOPPED`] after teardown, otherwise the supervising token.
    run_state: AtomicU64,
    next_token: AtomicU64,
    /// Where every engine call is recorded (`supervisor_model_calls`), with the hub
    /// generation whose role health each call is observed against; set by each generation.
    usage: RwLock<Option<(sqlx::SqlitePool, Arc<crate::supervisor::SupervisorRuntime>)>>,
    /// The bounded recovery summary injected into the lead's conversation context.
    lead_recovery: RwLock<Option<String>>,
    /// Calls the sink did not take (no pool yet, or a failed write), kept for inspection.
    unrecorded: Mutex<Vec<crate::usage::ModelCall>>,
    /// The spend guard shares the usage sink's pool: offers, fences and quota blocks are
    /// persisted beside the call log. `None` (tests, direct use) refuses no turn.
    spend: RwLock<Option<sqlx::SqlitePool>>,
    /// Turns in flight; the lead never sleeps while one is.
    in_flight: AtomicUsize,
    /// Bumped by every turn start and end and by every [`MhcSupervisor::poke_lead`]: each one
    /// restarts the lead's idle window. A watcher subscribes before it checks anything, so no
    /// bump can be lost between a check and a wait.
    activity: watch::Sender<u64>,
    /// What the hub knows must keep the lead awake; `None` is nothing outstanding.
    lead_activity: RwLock<Option<Arc<dyn LeadActivity>>>,
    /// The fleet an owner message's Project picture reads its live sessions from.
    fleet: RwLock<Option<Arc<dyn FleetSource>>>,
}

/// One conversation's scope and the lock serialising its turns.
type ConversationEntry = (ConversationScope, Arc<tokio::sync::Mutex<()>>);

/// The turn a conversation is running. A work request the engine emitted after `since` (the
/// transport position read just before the turn's prompt was sent) belongs to it and carries
/// its `token`. An earlier turn of the conversation was settled or drained before this one
/// took the conversation lock, so its requests precede `since` and are refused.
struct LiveTurn {
    serial: u64,
    token: Option<u64>,
    since: Option<u64>,
}

/// Ends a conversation's live turn when its caller is done or gone; never a later turn's.
struct LiveGuard {
    inner: Arc<Inner>,
    key: String,
    serial: u64,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        let mut live = self.inner.live();
        if live
            .get(&self.key)
            .is_some_and(|turn| turn.serial == self.serial)
        {
            live.remove(&self.key);
        }
    }
}

type TurnResult = Result<String, SupervisorFault>;

/// What a caller gets from its turn's task. A task that ended without sending (it panicked, or
/// was dropped) is [`SupervisorFault::TaskLost`]: a failed call that its caller backs off from,
/// never the hub's cancellation.
#[cfg_attr(not(test), allow(dead_code))]
fn turn_outcome(received: Result<TurnResult, oneshot::error::RecvError>) -> TurnResult {
    const LOST: &str = "the turn's task ended without an outcome";
    received.unwrap_or_else(|_| Err(SupervisorFault::task_lost(LOST)))
}

fn stream_turn_outcome(
    received: Result<StreamTurnResult, oneshot::error::RecvError>,
) -> StreamTurnResult {
    const LOST: &str = "the turn's task ended without an outcome";
    received.unwrap_or_else(|_| Err(SupervisorFault::task_lost(LOST)))
}

/// Counts one decision as queued for a slot until dropped.
struct Queued<'a> {
    inner: &'a Inner,
}

impl<'a> Queued<'a> {
    fn enter(inner: &'a Inner) -> Self {
        let queued = inner.queued.fetch_add(1, Ordering::SeqCst) + 1;
        inner
            .health
            .send_modify(|health| health.queued_decisions = queued);
        Self { inner }
    }
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        let queued = self.inner.queued.fetch_sub(1, Ordering::SeqCst) - 1;
        self.inner
            .health
            .send_modify(|health| health.queued_decisions = queued);
    }
}

impl Inner {
    fn store(&self) -> MutexGuard<'_, SessionStore> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn free_slots(&self) -> MutexGuard<'_, Vec<usize>> {
        self.free_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn conversations(&self) -> MutexGuard<'_, HashMap<String, ConversationEntry>> {
        self.conversations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn live(&self) -> MutexGuard<'_, HashMap<String, LiveTurn>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work_handler(&self) -> Arc<dyn WorkToolHandler> {
        Arc::clone(&self.work.read().unwrap_or_else(PoisonError::into_inner).0)
    }

    /// Records one finished engine call. It never delays the turn's caller: the write runs in
    /// its own task. Without a sink the call is kept in memory (bounded) instead of dropped.
    fn meter(&self, call: crate::usage::ModelCall) {
        tracing::info!(
            role = %call.role,
            cause = %call.cause.cause,
            purpose = ?call.cause.purpose,
            goal = ?call.cause.goal_id,
            outcome = %call.outcome,
            input = ?call.usage.input,
            output = ?call.usage.output,
            cache_read = ?call.usage.cache_read,
            "supervisor engine call"
        );
        let pool = self
            .usage
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match pool {
            Some((pool, runtime)) => {
                crate::running_bot::spawn(async move {
                    if let Err(error) =
                        crate::usage::record_call(&pool, runtime.roles(), &call).await
                    {
                        tracing::warn!(%error, "a supervisor engine call was not recorded");
                    }
                });
            }
            None => {
                let mut kept = self
                    .unrecorded
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if kept.len() >= UNRECORDED_KEPT {
                    kept.remove(0);
                }
                kept.push(call);
            }
        }
    }

    /// The spend-guard pool, when the hub has installed one.
    fn spend_pool(&self) -> Option<sqlx::SqlitePool> {
        self.spend
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Records an mhc spend offer and fences the role at the third offer in ten minutes.
    fn record_spend_offer(&self, role: &str, refusal: crate::spend_guard::Refusal, event: &Value) {
        let Some(pool) = self.spend_pool() else {
            return;
        };
        let id = crate::spend_guard::offer_id(event);
        let detail = event
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let now = chrono::Utc::now().timestamp_millis();
        let role = role.to_owned();
        crate::running_bot::spawn(async move {
            match crate::spend_guard::record_offer(
                &pool,
                &role,
                refusal,
                id.as_deref(),
                &detail,
                now,
            )
            .await
            {
                Ok(true) => {
                    tracing::warn!(%role, kind = refusal.as_str(), "three spend offers in ten minutes; the session is fenced")
                }
                Ok(false) => {
                    tracing::info!(%role, kind = refusal.as_str(), "a spend offer was cancelled")
                }
                Err(error) => tracing::warn!(%error, %role, "a spend offer could not be recorded"),
            }
        });
    }

    /// Fences the role's session when the provider signals overage.
    fn fence_overage(&self, role: &str, event: &Value) {
        let Some(pool) = self.spend_pool() else {
            return;
        };
        let reason = event
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("overage");
        let role = role.to_owned();
        let reason = reason.to_owned();
        crate::running_bot::spawn(async move {
            let now = chrono::Utc::now().timestamp_millis();
            if let Err(error) =
                crate::spend_guard::fence_overage(&pool, &role, "overage", now).await
            {
                tracing::warn!(%error, %role, "an overage signal could not be persisted: {reason}");
            }
        });
    }

    /// Marks a role's spend session quota-blocked when the turn cannot be attributed to a lane.
    /// The role key is a supervisor session, so no lane is mislabelled.
    fn mark_quota_blocked(&self, role: &str, event: &Value) {
        let Some(pool) = self.spend_pool() else {
            return;
        };
        let reason = event
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("quota")
            .to_owned();
        let role = role.to_owned();
        crate::running_bot::spawn(async move {
            let now = chrono::Utc::now().timestamp_millis();
            match crate::spend_guard::fence_overage(&pool, &role, "quota_blocked", now).await {
                Ok(()) => {
                    tracing::warn!(%role, detail = %reason, "the provider quota is exhausted")
                }
                Err(error) => tracing::warn!(%error, %role, "a quota block could not be persisted"),
            }
        });
    }

    /// Blocks a lane when its attributed turn reports an exhausted quota. The guard emits the
    /// lead notice once; repeated signals are idempotent.
    fn mark_lane_quota_blocked(&self, lane: &str, event: &Value) {
        let Some(pool) = self.spend_pool() else {
            return;
        };
        let reason = event
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("quota")
            .to_owned();
        let lane = lane.to_owned();
        crate::running_bot::spawn(async move {
            let now = chrono::Utc::now().timestamp_millis();
            match crate::spend_guard::mark_quota_blocked(&pool, &lane, &reason, now).await {
                Ok(notice) => {
                    tracing::warn!(%lane, detail = %reason, notice, "the provider quota is exhausted")
                }
                Err(error) => {
                    tracing::warn!(%error, %lane, "a lane quota block could not be persisted")
                }
            }
        });
    }

    fn is_stopped(&self) -> bool {
        self.run_state.load(Ordering::SeqCst) == STOPPED
    }

    /// Restarts the lead's idle window: every turn start and end is activity.
    fn note_activity(&self) {
        self.activity
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }
}

/// The retained supervisor engine and its role-scoped sessions.
#[derive(Clone)]
pub struct MhcSupervisor {
    inner: Arc<Inner>,
}

impl MhcSupervisor {
    pub fn new(profile: MhcProfile, launcher: Arc<dyn EngineLauncher>) -> Self {
        let store = SessionStore::load(profile.sessions_path());
        let (health, _) = watch::channel(SupervisorHealth::stopped());
        let (cancel, _) = watch::channel(0u64);
        Self {
            inner: Arc::new(Inner {
                profile,
                launcher,
                store: Mutex::new(store),
                engine: tokio::sync::Mutex::new(EngineState {
                    current: None,
                    generation: 0,
                    last_fault: None,
                    retry_at: None,
                    backoff: MIN_BACKOFF,
                }),
                health,
                slots: Arc::new(Semaphore::new(DECISION_SLOTS)),
                free_slots: Mutex::new((0..DECISION_SLOTS).collect()),
                ingest_order: tokio::sync::Mutex::new(()),
                ingest_session: Arc::new(tokio::sync::Mutex::new(())),
                conversations: Mutex::new(HashMap::new()),
                live: Mutex::new(HashMap::new()),
                turn_serial: AtomicU64::new(0),
                cancel,
                work: RwLock::new((
                    Arc::new(UnavailableWorkTools),
                    crate::supervisor::SupervisorRuntime::new(),
                )),
                queued: AtomicUsize::new(0),
                run_state: AtomicU64::new(0),
                next_token: AtomicU64::new(1),
                usage: RwLock::new(None),
                lead_recovery: RwLock::new(None),
                unrecorded: Mutex::new(Vec::new()),
                spend: RwLock::new(None),
                in_flight: AtomicUsize::new(0),
                activity: watch::channel(0u64).0,
                lead_activity: RwLock::new(None),
                fleet: RwLock::new(None),
            }),
        }
    }

    pub fn profile(&self) -> &MhcProfile {
        &self.inner.profile
    }

    pub fn health(&self) -> SupervisorHealth {
        self.inner.health.borrow().clone()
    }

    pub fn subscribe_health(&self) -> watch::Receiver<SupervisorHealth> {
        self.inner.health.subscribe()
    }

    /// Read-only view of the engine for operators and QA: health, the profile cwd, the
    /// persisted role bindings (durable session id and session file per role key) and the
    /// session context a decision slot opens with, and the native memory identity the engine
    /// reads from the profile's `.omo/omo.jsonc` (`memoryAgent`, null when the file is absent
    /// or names none). Sends nothing to the engine, never launches it and writes no file.
    /// It waits for the engine state lock, so it never shows half of a launch or
    /// exit: every transition the engine logs under that lock (ready, degraded, exited) is
    /// visible to a snapshot taken after the log line. `retryInMs` is how long until a
    /// relaunch is allowed after a failed launch or an early exit.
    pub async fn engine_snapshot(&self) -> Value {
        let (retry_in_ms, health) = {
            let state = self.inner.engine.lock().await;
            let retry = state.retry_at.map(|at| {
                u64::try_from(
                    at.saturating_duration_since(tokio::time::Instant::now())
                        .as_millis(),
                )
                .unwrap_or(u64::MAX)
            });
            (retry, self.health())
        };
        let sessions = self.inner.store().sessions().clone();
        let decision = self.inner.profile.role_spec(&SessionRole::Decision(0));
        let memory_agent = tokio::fs::read_to_string(self.inner.profile.memory_config_path())
            .await
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|config| config.pointer("/memory/agent").cloned())
            .unwrap_or(Value::Null);
        json!({
            "state": health.state,
            "generation": health.generation,
            "pid": health.pid,
            "capabilities": health.capabilities,
            "serverVersion": health.server_version,
            "faultCode": health.fault.as_ref().map(SupervisorFault::code),
            "fault": health.fault,
            "detail": health.detail,
            "queuedDecisions": health.queued_decisions,
            "retryInMs": retry_in_ms,
            "profileCwd": self.inner.profile.cwd().to_string_lossy(),
            "sessions": sessions,
            "decisionContext": decision.context,
            "memoryAgent": memory_agent,
        })
    }

    /// Malformed engine lines the current transport skipped.
    pub async fn malformed_lines(&self) -> u64 {
        let state = self.inner.engine.lock().await;
        state
            .current
            .as_ref()
            .map_or(0, |engine| engine.client.malformed_lines())
    }

    /// Replaces the bounded recovery summary the lead's conversation is opened with.
    pub fn set_lead_recovery_context(&self, summary: impl Into<String>) {
        self.inner.set_lead_recovery(summary.into());
    }

    /// The recovery summary currently held for the lead.
    pub fn lead_recovery_context(&self) -> Option<String> {
        self.inner.lead_recovery()
    }

    /// Records every engine call in `pool` (`supervisor_model_calls`) from now on, observing
    /// role health against `runtime`, the hub generation that set the sink. The calls made
    /// before a sink existed are written before this returns.
    pub async fn set_usage_sink(
        &self,
        pool: sqlx::SqlitePool,
        runtime: Arc<crate::supervisor::SupervisorRuntime>,
    ) {
        let kept = std::mem::take(
            &mut *self
                .inner
                .unrecorded
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        *self
            .inner
            .usage
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some((pool.clone(), Arc::clone(&runtime)));
        match crate::lanes::reconcile::load_lead_recovery_summary(&pool).await {
            Ok(Some(summary)) => self.inner.set_lead_recovery(summary),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "the lead recovery summary was not loaded"),
        }
        *self
            .inner
            .spend
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(pool.clone());
        for call in kept {
            if let Err(error) = crate::usage::record_call(&pool, runtime.roles(), &call).await {
                tracing::warn!(%error, "a supervisor engine call was not recorded");
            }
        }
    }

    /// Engine calls made while no usage sink was set (bounded, oldest first).
    pub fn unrecorded_calls(&self) -> Vec<crate::usage::ModelCall> {
        self.inner
            .unrecorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Installs the supervisor service's work-tool handler (todo 7 provides it) for the hub
    /// generation whose supervisor runtime is `runtime`: the handler's tools resolve a turn
    /// token in that runtime's turns.
    pub fn set_work_handler(
        &self,
        handler: Arc<dyn WorkToolHandler>,
        runtime: Arc<crate::supervisor::SupervisorRuntime>,
    ) {
        *self
            .inner
            .work
            .write()
            .unwrap_or_else(PoisonError::into_inner) = (handler, runtime);
    }

    /// The supervisor runtime of the hub generation that installed the work-tool handler; one
    /// no generation shares until a handler is installed.
    pub fn runtime(&self) -> Arc<crate::supervisor::SupervisorRuntime> {
        Arc::clone(
            &self
                .inner
                .work
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .1,
        )
    }

    /// The turns of [`Self::runtime`]: a turn that converses through this engine registers there
    /// ([`crate::supervisor::app_work::AppTurnGuard`]), so its token is one the installed
    /// handler's tools know. A handler a later generation installs knows none of an earlier
    /// generation's tokens.
    pub fn turns(&self) -> Arc<crate::supervisor::app_work::TurnRegistry> {
        Arc::clone(self.runtime().turns())
    }

    /// Installs the source of what must keep the lead awake (open lanes, open owner questions,
    /// pending waking messages). Without one the lead sleeps after an idle stretch with nothing
    /// outstanding; the hub installs [`SqliteLeadActivity`] over its pool.
    pub fn set_lead_activity(&self, activity: Arc<dyn LeadActivity>) {
        *self
            .inner
            .lead_activity
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(activity);
    }

    /// Installs the fleet an owner message's Project picture reads its live sessions from.
    /// Without one the picture lists no sessions.
    pub fn set_fleet(&self, fleet: Arc<dyn FleetSource>) {
        *self
            .inner
            .fleet
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(fleet);
    }

    /// Why the lead must stay awake now, or `None` when nothing is outstanding. Reads only.
    pub async fn lead_outstanding(&self) -> Result<Option<&'static str>, HubError> {
        self.inner.outstanding().await
    }

    /// Tells a lead kept awake by outstanding work to look again: the hub calls it when it
    /// settles the work that was holding the lead awake (a lane ended, a question was answered).
    /// The idle window then starts afresh, so the lead sleeps once a whole idle window passes
    /// with nothing outstanding.
    pub fn poke_lead(&self) {
        self.inner.poke();
    }

    /// Launches and checks the engine now instead of on first use.
    pub async fn start(&self) -> Result<(), SupervisorFault> {
        self.inner.engine().await.map(|_| ())
    }

    async fn decision_turn(
        &self,
        prompt: &str,
        fresh: bool,
        deadline: Option<Duration>,
    ) -> TurnResult {
        let inner = &self.inner;
        let deadline = deadline.map(|limit| tokio::time::Instant::now() + limit);
        let mut cancel = inner.cancel.subscribe();
        let epoch = *cancel.borrow_and_update();
        let permit = match inner.slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let queued = Queued::enter(inner);
                let permit = tokio::select! {
                    permit = inner.slots.clone().acquire_owned() => permit
                        .map_err(|_| SupervisorFault::engine_exited("decision slots are closed"))?,
                    () = cancel_signal(&mut cancel, epoch, true) => return Err(SupervisorFault::Cancelled),
                    () = passed(deadline) => return Err(SupervisorFault::timeout("decision slot")),
                };
                drop(queued);
                permit
            }
        };
        let slot = inner.take_slot();
        let role = if fresh {
            SessionRole::Convergence
        } else {
            SessionRole::Decision(slot)
        };
        let lease = Lease::Slot {
            _permit: permit,
            slot,
            inner: inner.clone(),
        };
        inner
            .clone()
            .run(role, prompt.to_owned(), lease, cancel, epoch, deadline)
            .await
    }

    /// One judgment in a retained decision slot: memory writes denied, no effect tools.
    pub async fn decide(&self, prompt: &str) -> TurnResult {
        self.decision_turn(prompt, false, None).await
    }

    /// One judgment in a fresh context that sees only `prompt` (contract and attested evidence),
    /// never earlier assessments. The context is closed afterwards.
    pub async fn converge(&self, prompt: &str) -> TurnResult {
        self.decision_turn(prompt, true, None).await
    }

    /// One turn in the retained conversation of `scope`. The conversation may call the typed
    /// work tools; its memory writes are denied.
    pub async fn converse(&self, scope: &ConversationScope, message: &str) -> TurnResult {
        self.converse_in_turn(scope, None, message).await
    }

    /// [`Self::converse`] for a caller that tracks its own turns: every work request this turn
    /// emits reaches the work handler with `turn`, and a request emitted by an earlier turn of
    /// the conversation (one aborted while its tool call was queued) is refused. The reply never
    /// carries a record block
    /// ([`crate::supervisor::project_record::strip_record_blocks`]), whatever the scope.
    pub async fn converse_in_turn(
        &self,
        scope: &ConversationScope,
        turn: Option<u64>,
        message: &str,
    ) -> TurnResult {
        self.converse_raw(scope, turn, message)
            .await
            .map(|reply| crate::supervisor::project_record::strip_record_blocks(&reply))
    }

    /// [`Self::converse_in_turn`] with the reply as the engine wrote it, record blocks included.
    /// Only the project assistant's wake path reads it, to apply the blocks' directives.
    pub async fn converse_raw(
        &self,
        scope: &ConversationScope,
        turn: Option<u64>,
        message: &str,
    ) -> TurnResult {
        let key = self
            .inner
            .profile
            .role_spec(&SessionRole::Conversation(scope.clone()))
            .key;
        let lock = {
            let mut conversations = self.inner.conversations();
            let entry = conversations
                .entry(key.clone())
                .or_insert_with(|| (scope.clone(), Arc::new(tokio::sync::Mutex::new(()))));
            if entry.0 != *scope {
                return Err(SupervisorFault::protocol(
                    "two conversation scopes share one key; the conversation was refused",
                ));
            }
            entry.1.clone()
        };
        let guard = lock.lock_owned().await;
        let serial = self.inner.turn_serial.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.live().insert(
            key.clone(),
            LiveTurn {
                serial,
                token: turn,
                since: None,
            },
        );
        let _live = LiveGuard {
            inner: self.inner.clone(),
            key,
            serial,
        };
        let cancel = self.inner.cancel.subscribe();
        let epoch = *cancel.borrow();
        let message = self.with_owner_memory(scope, message, false).await;
        let cause = crate::usage::current_cause()
            .unwrap_or_else(|| crate::usage::CallCause::new("conversation"));
        crate::usage::with_cause(
            cause,
            self.inner.clone().run(
                SessionRole::Conversation(scope.clone()),
                message,
                Lease::Exclusive { _guard: guard },
                cancel,
                epoch,
                None,
            ),
        )
        .await
    }

    /// The models the running engine can use, and the default one, each as `provider/model`.
    /// Never launches an engine: with none running, or no open session to ask, there are none.
    pub async fn models(&self) -> (Option<String>, Vec<crate::harness::HarnessModel>) {
        let default = self.inner.profile.default_model().await;
        let default = default.map(|(provider, model)| format!("{provider}/{model}"));
        let engine = self
            .inner
            .engine
            .try_lock()
            .ok()
            .and_then(|state| state.current.clone());
        let Some(engine) = engine else {
            return (default, Vec::new());
        };
        let Some(handle) = engine.handles().values().next().map(|o| o.handle.clone()) else {
            return (default, Vec::new());
        };
        let command = json!({"type": "get_available_models", "sessionId": handle});
        let answer = engine.client.request(command, MODEL_LIST_TIMEOUT).await;
        let models = match answer {
            Ok(data) => data["models"]
                .as_array()
                .map(|models| models.iter().filter_map(engine_model).collect())
                .unwrap_or_default(),
            Err(error) => {
                let fault = request_fault("get_available_models", error);
                tracing::warn!(%fault, "the supervisor engine did not list its models");
                Vec::new()
            }
        };
        (default, models)
    }

    /// Streaming variant of [`Self::converse_in_turn`]: emits incremental deltas and tool
    /// execution events via `on_event`, aborts cleanly on `cancel` or `generation_cancel` while
    /// returning any partial text streamed so far, and optionally skips `owner_memory` injection
    /// while preserving live Project pictures. Strips `ferryx-record` blocks on completion.
    #[allow(clippy::too_many_arguments)]
    pub async fn converse_stream(
        &self,
        scope: &ConversationScope,
        turn: Option<u64>,
        message: &str,
        extras: TurnExtras,
        skip_owner_memory: bool,
        on_event: Arc<dyn Fn(MhcStreamEvent) + Send + Sync>,
        cancel: crate::supervisor_chat::cancel::TurnCancelHandle,
        generation_cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<MhcStreamOutcome, SupervisorFault> {
        if cancel.is_cancelled() || *generation_cancel.borrow() {
            return Ok(MhcStreamOutcome::Cancelled {
                partial_reply: String::new(),
            });
        }
        let key = self
            .inner
            .profile
            .role_spec(&SessionRole::Conversation(scope.clone()))
            .key;
        let lock = {
            let mut conversations = self.inner.conversations();
            let entry = conversations
                .entry(key.clone())
                .or_insert_with(|| (scope.clone(), Arc::new(tokio::sync::Mutex::new(()))));
            if entry.0 != *scope {
                return Err(SupervisorFault::protocol(
                    "two conversation scopes share one key; the conversation was refused",
                ));
            }
            entry.1.clone()
        };
        let mut gen_wait = Some(generation_cancel.clone());
        let guard = tokio::select! {
            guard = lock.lock_owned() => guard,
            () = cancel.cancelled() => {
                return Ok(MhcStreamOutcome::Cancelled {
                    partial_reply: String::new(),
                });
            }
            () = generation_cancel_signal(&mut gen_wait) => {
                return Ok(MhcStreamOutcome::Cancelled {
                    partial_reply: String::new(),
                });
            }
        };
        let serial = self.inner.turn_serial.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.live().insert(
            key.clone(),
            LiveTurn {
                serial,
                token: turn,
                since: None,
            },
        );
        let _live = LiveGuard {
            inner: self.inner.clone(),
            key,
            serial,
        };
        let hub_cancel = self.inner.cancel.subscribe();
        let epoch = *hub_cancel.borrow();
        let message = self
            .with_owner_memory(scope, message, skip_owner_memory)
            .await;
        let cause = crate::usage::current_cause()
            .unwrap_or_else(|| crate::usage::CallCause::new("conversation"));
        let outcome = crate::usage::with_cause(
            cause,
            self.inner.clone().run_stream(
                SessionRole::Conversation(scope.clone()),
                message,
                extras,
                Lease::Exclusive { _guard: guard },
                hub_cancel,
                epoch,
                None,
                Some(cancel),
                Some(generation_cancel),
                Some(on_event),
            ),
        )
        .await?;
        Ok(match outcome {
            MhcStreamOutcome::Completed(reply) => MhcStreamOutcome::Completed(
                crate::supervisor::project_record::strip_record_blocks(&reply),
            ),
            cancelled @ MhcStreamOutcome::Cancelled { .. } => cancelled,
        })
    }

    /// `message` with the hub-side owner memory relevant to it in front
    /// ([`crate::supervisor::owner_memory::conversation_message`]), unless `skip_owner_memory`
    /// is set, then a Project picture
    /// ([`crate::supervisor::project_record::project_picture`]) of each registered project it
    /// names. Text the hub wrote (the hub-event and assistant scopes, not
    /// [`crate::supervisor::assistant::is_owner_scope`]) carries neither; without the hub's
    /// pool the message is sent as it is. Owner closes are never parsed here: an owner scope
    /// also carries forwarded and continuation text.
    async fn with_owner_memory(
        &self,
        scope: &ConversationScope,
        message: &str,
        skip_owner_memory: bool,
    ) -> String {
        let pool = self
            .inner
            .usage
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(pool, _)| pool.clone());
        let Some(pool) = pool.filter(|_| crate::supervisor::assistant::is_owner_scope(scope))
        else {
            return message.to_owned();
        };
        let remembered = if skip_owner_memory {
            message.to_owned()
        } else {
            crate::supervisor::owner_memory::conversation_message(&pool, message).await
        };
        let pictures = self.project_pictures(&pool, message).await;
        if pictures.is_empty() {
            return remembered;
        }
        let memory = remembered.strip_suffix(message).unwrap_or_default();
        format!("{memory}{}\n\n{message}", pictures.join("\n\n"))
    }

    /// The Project picture of every registered project `message` names; a failed read is
    /// logged and leaves its picture out.
    async fn project_pictures(&self, pool: &sqlx::SqlitePool, message: &str) -> Vec<String> {
        use crate::supervisor::project_record::{named_projects, project_picture};
        let projects = match named_projects(pool, message).await {
            Ok(projects) if !projects.is_empty() => projects,
            Ok(_) => return Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "the projects an owner message names were not read");
                return Vec::new();
            }
        };
        let fleet = self
            .inner
            .fleet
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let sessions = match fleet {
            Some(fleet) => fleet.list().await.unwrap_or_else(|error| {
                tracing::warn!(%error, "the fleet was not read for a Project picture");
                Vec::new()
            }),
            None => Vec::new(),
        };
        let now = chrono::Utc::now();
        let mut pictures = Vec::with_capacity(projects.len());
        for project in projects {
            match project_picture(pool, &sessions, &project, now).await {
                Ok(Some(picture)) => pictures.push(picture),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "a Project picture was not built"),
            }
        }
        pictures
    }

    /// Sends authenticated owner-authored text to the serialized owner-ingest session, once per
    /// source message id. The caller has already excluded quoted/forwarded content, worker
    /// reports, supervisor replies and task-only overrides.
    pub async fn ingest_owner(
        &self,
        source_message_id: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault> {
        let source = source_message_id.trim();
        if source.is_empty() || source.len() > 256 || source.chars().any(char::is_control) {
            return Err(SupervisorFault::protocol(
                "an owner source message id must be 1-256 printable characters",
            ));
        }
        let _order = self.inner.ingest_order.lock().await;
        if self.inner.store().was_ingested(source) {
            return Ok(IngestOutcome::Duplicate);
        }
        let guard = self.inner.ingest_session.clone().lock_owned().await;
        let cancel = self.inner.cancel.subscribe();
        let epoch = *cancel.borrow();
        let cause = crate::usage::current_cause()
            .unwrap_or_else(|| crate::usage::CallCause::new("owner_ingest"))
            .events([source.to_owned()]);
        let reply = crate::usage::with_cause(
            cause,
            self.inner.clone().run(
                SessionRole::OwnerIngest,
                format!("[ferryx owner message {source}]\n{text}"),
                Lease::Exclusive { _guard: guard },
                cancel,
                epoch,
                None,
            ),
        )
        .await?;
        if let Err(error) = self.inner.store().note_ingested(source) {
            tracing::warn!(%error, "an ingested owner message id was not persisted");
        }
        Ok(IngestOutcome::Learned { reply })
    }

    /// One owner memory extension request on the owner-ingest session: `memory_receipts`
    /// (teach, get, list), `memory_forget` or `memory_correct`. Serialized with owner ingest, so
    /// a teach never interleaves with an ingest turn of the same identity. The engine is
    /// idempotent by the request's `sourceId`; a request whose answer is lost is safe to repeat
    /// with the same source id. Never sent to a memory-write-denied session.
    pub async fn owner_memory(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError> {
        if !OWNER_MEMORY_REQUESTS.contains(&name) {
            return Err(MemoryRequestError::Fault(SupervisorFault::protocol(
                &format!("{name} is not an owner memory request"),
            )));
        }
        let inner = &self.inner;
        let _order = inner.ingest_order.lock().await;
        let _session = inner.ingest_session.clone().lock_owned().await;
        // A memory request is a use of the engine: the lead never sleeps under it.
        let _awake = Awake::enter(inner.clone());
        let engine = inner.engine().await.map_err(MemoryRequestError::Fault)?;
        let spec = inner.profile.role_spec(&SessionRole::OwnerIngest);
        let open = inner
            .session(&engine, &spec, None)
            .await
            .map_err(MemoryRequestError::Fault)?;
        let command = json!({
            "type": "extension_request",
            "sessionId": open.handle,
            "name": name,
            "data": data,
        });
        match engine
            .client
            .request(command, inner.profile.config.timeouts.request)
            .await
        {
            Ok(value) => Ok(value),
            Err(RequestError::Refused {
                code: Some(code), ..
            }) if code == "unknown_session" || code == "session_closing" => {
                engine.forget(&spec.key);
                Err(MemoryRequestError::Fault(SupervisorFault::session_closed(
                    &code,
                )))
            }
            Err(RequestError::Refused {
                code: Some(code),
                error,
                ..
            }) => Err(MemoryRequestError::Refused {
                code,
                message: redact(&error),
            }),
            Err(error) => Err(MemoryRequestError::Fault(request_fault(
                "extension_request",
                error,
            ))),
        }
    }

    /// Owner cancellation: every running or queued decision ends as
    /// [`SupervisorFault::Cancelled`] and its engine turn is aborted. Never waits on a slot.
    pub fn cancel_decisions(&self) {
        self.inner.cancel.send_modify(|epoch| *epoch += 1);
    }

    /// Marks the supervisor stopped and cancels in-flight decisions without waiting on the
    /// engine lock. Call before aborting a [`Self::supervise`] task when the caller will
    /// explicitly await [`Self::stop_engine`], avoiding a redundant detached `StopOnDrop`.
    pub fn begin_stop(&self) {
        self.inner.run_state.store(STOPPED, Ordering::SeqCst);
        self.cancel_decisions();
    }

    /// Stops the retained engine explicitly so callers (such as hub generation teardown) can
    /// await shutdown with a bounded timeout instead of relying on detached `StopOnDrop`.
    pub async fn stop_engine(&self) {
        self.shutdown().await;
    }

    /// Stops the engine with the hub: decisions are cancelled, stdin is closed, the process
    /// gets [`SHUTDOWN_GRACE`] and is then killed. Nothing relaunches it until
    /// [`Self::supervise`] runs again.
    pub async fn shutdown(&self) {
        self.inner.run_state.store(STOPPED, Ordering::SeqCst);
        self.cancel_decisions();
        self.inner.stop_engine().await;
    }

    /// The [`ModelTurn`] the supervisor judge uses.
    pub fn model(&self) -> MhcModel {
        MhcModel {
            supervisor: self.clone(),
        }
    }

    /// Keeps the engine supervised: launches it, watches the owned process, retries failed
    /// launches with a 5s..300s backoff. Only an unwritten owner turn in flight when the engine exits
    /// is resent after relaunch; written turns are interrupted with an unknown outcome.
    /// After an exit the engine relaunches on its next use, and after an early exit
    /// ([`STABLE_UPTIME`]) also once its backoff ends.
    ///
    /// Calling it re-enables a stopped runtime at once (before the future is polled), so the
    /// new hub generation's first decision does not race it. Dropping the future (the hub
    /// generation's tasks are aborted on stop or handover) stops the engine, unless a newer
    /// generation has started supervising meanwhile.
    pub fn supervise(self) -> impl Future<Output = ()> + Send + 'static {
        let token = self.inner.next_token.fetch_add(1, Ordering::SeqCst);
        self.inner.run_state.store(token, Ordering::SeqCst);
        let guard = StopOnDrop {
            inner: self.inner.clone(),
            token,
        };
        async move {
            let _guard = guard;
            let mut health = self.inner.health.subscribe();
            loop {
                match self.inner.engine().await {
                    Ok(engine) => {
                        // Whichever comes first ends this engine's watch: its transport going
                        // away, or the hub's own idle sleep. A sleep is not a fault and
                        // schedules no backoff, so the next use relaunches at once.
                        match self.inner.clone().watch_lead(engine.clone()).await {
                            LeadWatch::Slept => {
                                // Health says Sleeping: nothing relaunches until a turn or a
                                // waking event asks for the engine again.
                                if health
                                    .wait_for(|current| current.state != HealthState::Sleeping)
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            LeadWatch::Ended => {
                                // A hub stop owns the engine: it takes and ends it itself.
                                if self.inner.is_stopped() {
                                    return;
                                }
                                let generation = engine.generation;
                                self.inner.engine_gone(&engine).await;
                                drop(engine);
                                // An early exit leaves its fault in health: the loop then
                                // relaunches once the backoff ends, since health alone keeps
                                // Slack turns off it.
                                let changed = health
                                    .wait_for(|current| {
                                        current.generation != generation
                                            || current.state == HealthState::Degraded
                                            || current.fault.is_some()
                                    })
                                    .await;
                                if changed.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        if self.inner.is_stopped() {
                            // An explicit shutdown: nothing is relaunched until the next
                            // supervise call.
                            return;
                        }
                        let delay = self.inner.retry_delay().await;
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
    }
}

/// Stops the engine when the supervising generation's future is dropped.
struct StopOnDrop {
    inner: Arc<Inner>,
    token: u64,
}

/// [`ModelTurn`] over the supervisor's decision slots. It never substitutes another model.
#[derive(Clone)]
pub struct MhcModel {
    supervisor: MhcSupervisor,
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod stream_tests {
    use super::*;
    use crate::supervisor::owner_memory::{self, MemoryKind, NewMemory, SOURCE_OWNER};
    use crate::supervisor::project_record::{self, NewEntry, Origin};
    use crate::supervisor_chat::cancel::TurnCancellationRegistry;

    #[tokio::test]
    async fn skip_owner_memory_preserves_project_pictures_and_skips_owner_memory() {
        let harness = tests::Harness::new("skip-owner-mem", tests::all_capabilities());
        let supervisor = harness.supervisor();
        let pool = crate::supervisor::system_work::tests::owner_pool().await;
        supervisor
            .set_usage_sink(
                pool.clone(),
                crate::supervisor::SupervisorRuntime::of_test_thread(),
            )
            .await;
        owner_memory::remember(
            &pool,
            NewMemory {
                kind: MemoryKind::Preference,
                text: "Always answer concisely about ferryx deployment status.",
                source: SOURCE_OWNER,
                source_ref: "test-skip",
                project_id: None,
            },
        )
        .await
        .unwrap();
        let project: String =
            sqlx::query_scalar("SELECT project_id FROM supervisor_projects WHERE name = 'ferryx'")
                .fetch_one(&pool)
                .await
                .unwrap();
        project_record::add(
            &pool,
            &NewEntry {
                project_id: &project,
                kind: "risk",
                text: "Disk filling",
                source: "observed",
                evidence: &[],
                follow_up_at: None,
            },
            Origin::Hub,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let scope = ConversationScope {
            project_id: None,
            channel_key: "chat:thr-mem".to_owned(),
        };

        let with_mem = supervisor
            .with_owner_memory(&scope, "where is ferryx deployment status?", false)
            .await;
        assert!(
            with_mem.contains(owner_memory::INJECTION_HEADER),
            "{with_mem}"
        );
        assert!(
            with_mem.contains("Always answer concisely about ferryx deployment status."),
            "{with_mem}"
        );
        assert!(with_mem.contains("Project picture: ferryx"), "{with_mem}");
        assert!(with_mem.contains("Disk filling"), "{with_mem}");

        let without_mem = supervisor
            .with_owner_memory(&scope, "where is ferryx deployment status?", true)
            .await;
        assert!(
            !without_mem.contains(owner_memory::INJECTION_HEADER),
            "{without_mem}"
        );
        assert!(
            !without_mem.contains("Always answer concisely about ferryx deployment status."),
            "{without_mem}"
        );
        assert!(
            without_mem.contains("Project picture: ferryx"),
            "{without_mem}"
        );
        assert!(without_mem.contains("Disk filling"), "{without_mem}");
        assert!(
            without_mem.ends_with("\n\nwhere is ferryx deployment status?"),
            "{without_mem}"
        );
    }

    #[tokio::test]
    async fn converse_stream_completes_strips_record_blocks_and_emits_deltas() {
        let harness = tests::Harness::new("stream-complete", tests::all_capabilities());
        let supervisor = harness.supervisor();
        let scope = ConversationScope {
            project_id: None,
            channel_key: "chat:thr-stream".to_owned(),
        };
        let reg = TurnCancellationRegistry::new();
        let cancel = reg.register("thr-stream", "req-1");
        let (_gen_tx, gen_rx) = watch::channel(false);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let outcome = supervisor
            .converse_stream(
                &scope,
                None,
                "RECORD_BLOCK",
                TurnExtras::default(),
                true,
                Arc::new(move |ev| sink.lock().unwrap().push(ev)),
                cancel,
                gen_rx,
            )
            .await
            .unwrap();
        assert_eq!(outcome, MhcStreamOutcome::Completed("seen".to_owned()));
        let collected = events.lock().unwrap().clone();
        assert!(
            collected
                .iter()
                .any(|ev| matches!(ev, MhcStreamEvent::TextDelta(text) if text.contains("seen"))),
            "{collected:?}"
        );
    }

    /// An owner's picture and chosen model go to the supervisor's own session, not to another
    /// model call.
    #[tokio::test]
    async fn converse_stream_sends_the_owners_images_and_model_to_the_engine() {
        let harness = tests::Harness::new("stream-extras", tests::all_capabilities());
        let supervisor = harness.supervisor();
        let scope = ConversationScope {
            project_id: None,
            channel_key: "chat:thr-extras".to_owned(),
        };
        let cancel = TurnCancellationRegistry::new().register("thr-extras", "req-1");
        let (_gen_tx, gen_rx) = watch::channel(false);
        supervisor
            .converse_stream(
                &scope,
                None,
                "what is this?",
                TurnExtras {
                    images: vec![crate::harness::TurnImage {
                        mime: "image/png".to_owned(),
                        bytes: b"png".to_vec(),
                    }],
                    model: Some(("gateway".to_owned(), "vision".to_owned())),
                },
                true,
                Arc::new(|_| {}),
                cancel,
                gen_rx,
            )
            .await
            .unwrap();
        let (_, models) = supervisor.models().await;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gateway/vision");
        assert!(models[0].images);
        let moved = harness.peer.of_type("set_model");
        assert_eq!(moved[0]["provider"], "gateway");
        assert_eq!(moved[0]["modelId"], "vision");
        assert_eq!(
            harness.peer.of_type("prompt")[0]["images"],
            serde_json::json!([{"type": "image", "data": "cG5n", "mimeType": "image/png"}])
        );
    }

    #[tokio::test]
    async fn converse_stream_cancels_on_turn_handle_and_aborts_engine() {
        let harness = tests::Harness::new("stream-cancel", tests::all_capabilities());
        let supervisor = harness.supervisor();
        let scope = ConversationScope {
            project_id: None,
            channel_key: "chat:thr-cancel".to_owned(),
        };
        let reg = TurnCancellationRegistry::new();
        let cancel = reg.register("thr-cancel", "req-cancel");
        let (_gen_tx, gen_rx) = watch::channel(false);
        let sup_task = supervisor.clone();
        let scope_task = scope.clone();
        let handle = crate::running_bot::spawn(async move {
            sup_task
                .converse_stream(
                    &scope_task,
                    None,
                    "HANG stream",
                    TurnExtras::default(),
                    true,
                    Arc::new(|_| {}),
                    cancel,
                    gen_rx,
                )
                .await
        });
        harness
            .peer
            .wait_for("prompt sent", |frames| {
                frames.iter().any(|frame| frame["type"] == "prompt")
            })
            .await;
        reg.cancel_turn("thr-cancel", "req-cancel");
        let outcome = handle.await.unwrap().unwrap();
        assert_eq!(
            outcome,
            MhcStreamOutcome::Cancelled {
                partial_reply: String::new(),
            }
        );
        harness
            .peer
            .wait_for("abort sent", |frames| {
                frames.iter().any(|frame| frame["type"] == "abort")
            })
            .await;
    }

    #[tokio::test]
    async fn converse_stream_cancels_on_generation_cancel_and_aborts_engine() {
        let harness = tests::Harness::new("stream-gen-cancel", tests::all_capabilities());
        let supervisor = harness.supervisor();
        let scope = ConversationScope {
            project_id: None,
            channel_key: "chat:thr-gen-cancel".to_owned(),
        };
        let reg = TurnCancellationRegistry::new();
        let cancel = reg.register("thr-gen-cancel", "req-gen");
        let (gen_tx, gen_rx) = watch::channel(false);
        let sup_task = supervisor.clone();
        let scope_task = scope.clone();
        let handle = crate::running_bot::spawn(async move {
            sup_task
                .converse_stream(
                    &scope_task,
                    None,
                    "HANG gen",
                    TurnExtras::default(),
                    true,
                    Arc::new(|_| {}),
                    cancel,
                    gen_rx,
                )
                .await
        });
        harness
            .peer
            .wait_for("prompt sent", |frames| {
                frames.iter().any(|frame| frame["type"] == "prompt")
            })
            .await;
        gen_tx.send(true).unwrap();
        let outcome = handle.await.unwrap().unwrap();
        assert_eq!(
            outcome,
            MhcStreamOutcome::Cancelled {
                partial_reply: String::new(),
            }
        );
        harness
            .peer
            .wait_for("abort sent", |frames| {
                frames.iter().any(|frame| frame["type"] == "abort")
            })
            .await;
    }
}
