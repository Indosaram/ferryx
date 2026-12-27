//! The in-process supervisor state of one hub generation.
//!
//! The daemon creates one [`SupervisorRuntime`] in each hub generation (`hub_runtime`'s
//! `spawn_generation`) and hands it, or the one part a user needs, to everything that
//! generation starts: the dispatcher, the wake scheduler, the due-claim driver, the request and
//! work-tool contexts, the change forwarder and the report push. It owns:
//!
//! - the dispatcher, wake-scheduler and due-claim wakes;
//! - the goal-change announcements ([`super::changes`]) and the phone-origin report notices
//!   ([`super::goal_report`]);
//! - the typing fence's revocations ([`super::delivery`]);
//! - the live owner-conversation turns ([`super::app_work::TurnRegistry`]);
//! - the per-role model health last observed ([`super::role_health`]).
//!
//! Nothing of it outlives its generation: a stand-down, `hub stop` or setup restart ends the
//! generation, and the next one starts with empty sets and fresh channels, so a revocation, a
//! turn token or a role observation of an earlier generation never reaches a later one. A
//! turn token names the runtime that issued it ([`SupervisorRuntime::id`]), so an old token is
//! refused by a new generation's turns even if both hold the same sequence number.
//!
//! A process that runs no generation (`ferryx-cli mcp`, the CLI) writes through a runtime of
//! its own that nothing listens to: its writes are picked up by the daemon's rescans, as before.
//! What stays process-wide on purpose is not here: compiled regex caches. Also process-wide
//! on purpose, because none of them carries state a later generation could act on wrongly:
//!
//! - `lanes::oversight::WAKE`: a wake only, the tick re-reads the store;
//! - `secretary::poke`: a wake only, the secretary tick re-reads the store;
//! - `cutover::LEGACY_TURN_SETTLED`: the one-shot startup conversion's settle signal;
//! - `chat::slack_supervisor` turns: guarded by their own generation counter;
//! - `chat::turns`: per-thread Slack turn bookkeeping keyed by thread, not by generation.
//!
//! [`SupervisorRuntime::current`] names the running generation's runtime for code reached from
//! outside any generation's context (cron recovery): it is the live generation's while one runs,
//! else [`SupervisorRuntime::fallback`], whose report notices the daemon forwards for its whole
//! life, so a phone report written between generations is still pushed.
use std::sync::atomic::{AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde::Serialize;
use tokio::sync::{broadcast, watch, Notify};

use super::changes::Changes;
use super::delivery::Revocations;
use super::turns::TurnRegistry;
use super::RunState;

/// See the module documentation.
pub struct SupervisorRuntime {
    id: u64,
    dispatch_wake: Arc<Notify>,
    wake_signal: Arc<Notify>,
    due_signal: Arc<Notify>,
    changes: Changes,
    reports: ReportNotices,
    revocations: Arc<Revocations>,
    turns: Arc<TurnRegistry>,
    roles: RoleObservations,
    generation_cancel: watch::Sender<bool>,
}

impl SupervisorRuntime {
    /// A runtime with empty state, fresh channels and an id no earlier runtime of this process
    /// had.
    pub fn new() -> Arc<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (generation_cancel, _) = watch::channel(false);
        Arc::new(Self {
            id,
            dispatch_wake: Arc::new(Notify::new()),
            wake_signal: Arc::new(Notify::new()),
            due_signal: Arc::new(Notify::new()),
            changes: Changes::new(),
            reports: ReportNotices::new(),
            revocations: Arc::new(Revocations::default()),
            turns: Arc::new(TurnRegistry::new(id)),
            roles: RoleObservations::default(),
            generation_cancel,
        })
    }

    /// This runtime's identity, unique in the process.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The dispatcher's wake ([`super::dispatcher::Dispatcher::run`]).
    pub fn dispatch_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.dispatch_wake)
    }

    /// Wakes this generation's dispatcher. Without one listening it does nothing; the
    /// dispatcher's rescan finds the durable intent instead.
    pub fn poke_dispatcher(&self) {
        self.dispatch_wake.notify_one();
    }

    /// The wake scheduler's signal ([`super::wakes::WakeScheduler::run`]).
    pub fn wake_signal(&self) -> Arc<Notify> {
        Arc::clone(&self.wake_signal)
    }

    /// Wakes this generation's wake scheduler. Without one listening it does nothing; the
    /// scheduler's rescan reads the durable rows instead.
    pub fn poke_wakes(&self) {
        self.wake_signal.notify_one();
    }

    /// The due-claim driver's wake ([`crate::lanes::settle_driver::DueDriver::run`]), notified
    /// by every recorded claim.
    pub fn due_signal(&self) -> Arc<Notify> {
        Arc::clone(&self.due_signal)
    }

    /// Goal and app transcript change announcements.
    pub fn changes(&self) -> &Changes {
        &self.changes
    }

    /// Phone-origin report notices.
    pub fn reports(&self) -> &ReportNotices {
        &self.reports
    }

    /// The typing fence's revocations.
    pub fn revocations(&self) -> &Arc<Revocations> {
        &self.revocations
    }

    /// The live owner-conversation turns.
    pub fn turns(&self) -> &Arc<TurnRegistry> {
        &self.turns
    }

    /// The per-role model health last observed.
    pub fn roles(&self) -> &RoleObservations {
        &self.roles
    }

    /// Signals every task observing this generation that the generation is ending.
    pub fn cancel_generation(&self) {
        self.generation_cancel.send_replace(true);
    }

    /// Returns a receiver that observes `true` once [`Self::cancel_generation`] is called.
    pub fn generation_cancel_rx(&self) -> watch::Receiver<bool> {
        self.generation_cancel.subscribe()
    }

    /// Returns `true` once [`Self::cancel_generation`] has been called on this runtime.
    pub fn is_generation_cancelled(&self) -> bool {
        *self.generation_cancel.borrow()
    }

    /// The running generation's runtime, else [`Self::fallback`]. See the module documentation.
    pub fn current() -> Arc<Self> {
        CURRENT.get().unwrap_or_else(Self::fallback)
    }

    /// The runtime of no generation: one per process, so whoever forwards its notices hears
    /// every write made through it.
    pub fn fallback() -> Arc<Self> {
        static FALLBACK: OnceLock<Arc<SupervisorRuntime>> = OnceLock::new();
        Arc::clone(FALLBACK.get_or_init(Self::new))
    }

    /// Publishes `runtime` as the running generation's ([`Self::current`]).
    pub fn install_current(runtime: &Arc<Self>) {
        CURRENT.set(Arc::clone(runtime));
    }

    /// Withdraws the generation `id` from [`Self::current`], unless a later one replaced it.
    pub fn clear_current(id: u64) {
        CURRENT.clear_if(|runtime| runtime.id == id);
    }
}

/// The active bot's running generation runtime ([`SupervisorRuntime::current`]), scoped per
/// [`crate::running_bot::BotScope`] opening. Empty between generations and in a process that
/// runs none, where [`SupervisorRuntime::fallback`] (created on first use, never dropped) stands
/// in.
static CURRENT: crate::running_bot::BotSlot<Arc<SupervisorRuntime>> =
    crate::running_bot::BotSlot::new();

/// Serializes the tests that install or read [`CURRENT`], which every test thread shares.
#[cfg(any(test, feature = "test-support"))]
pub static CURRENT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(any(test, feature = "test-support"))]
impl SupervisorRuntime {
    /// The runtime of the calling test's thread: the work tools a test builds and the turns it
    /// begins share it, and no other test sees it.
    pub fn of_test_thread() -> Arc<Self> {
        thread_local! {
            static RUNTIME: Arc<SupervisorRuntime> = SupervisorRuntime::new();
        }
        RUNTIME.with(Arc::clone)
    }
}

/// A report newly written for a goal that came from the phone: the daemon pushes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportNotice {
    pub goal_id: String,
    pub state: RunState,
    pub title: String,
}

/// One hub generation's phone-origin report notices (in its
/// [`super::runtime::SupervisorRuntime`]): its daemon push forwarder subscribes to them, so a
/// forwarder started with a later generation hears that generation's reports.
pub struct ReportNotices(broadcast::Sender<ReportNotice>);

impl ReportNotices {
    pub fn new() -> Self {
        Self(broadcast::channel(64).0)
    }

    /// Announces `notice`; no listening forwarder is not an error, only a debug line.
    pub fn announce(&self, notice: ReportNotice) {
        if self.0.send(notice).is_err() {
            tracing::debug!("no push forwarder is listening for goal reports");
        }
    }

    /// Receives the phone-origin reports written from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<ReportNotice> {
        self.0.subscribe()
    }
}

/// One role's model health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleHealth {
    pub role: String,
    /// `ok`, `failing` or `idle`.
    pub state: &'static str,
    /// [`ROLE_FAILING`] while failing.
    pub code: Option<&'static str>,
    /// Failed calls since the role's last success.
    pub consecutive_failures: i64,
    /// Typed outcome of the newest failed call since the last success.
    pub last_error: Option<String>,
    /// When the first of those failed calls was made: failing since then.
    pub failing_since: Option<String>,
    pub last_ok_at: Option<String>,
    pub last_call_at: Option<String>,
}

impl RoleHealth {
    pub fn failing(&self) -> bool {
        self.state == "failing"
    }
}

/// A change of a role between failing and not failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    EnteredFailure,
    Recovered,
}

/// The failing state one hub generation last observed per role (in its
/// [`super::runtime::SupervisorRuntime`]). It only decides what is logged; the owner alert is
/// deduplicated durably in `hub_meta` ([`alert_owner`]), whatever this holds.
#[derive(Default)]
pub struct RoleObservations(Mutex<BTreeMap<String, bool>>);

impl RoleObservations {
    /// Notes `health` against the state last observed for its role and returns the transition,
    /// if any. The first observation of a role in a generation is a transition only when it is
    /// failing, so a restart while a role fails logs it once and a healthy start logs nothing.
    pub fn note(&self, health: &RoleHealth) -> Option<Transition> {
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let failing = health.failing();
        let before = seen.insert(health.role.clone(), failing);
        match (before, failing) {
            (Some(false) | None, true) => Some(Transition::EnteredFailure),
            (Some(true), false) => Some(Transition::Recovered),
            _ => None,
        }
    }
}
