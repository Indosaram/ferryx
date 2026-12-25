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
//! What stays process-wide on purpose is not here: compiled regex caches and the one retained
//! mhc engine (`meta::mhc_supervisor`), which generations share and rebind. Also process-wide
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
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use tokio::sync::{watch, Notify};

use super::app_work::TurnRegistry;
use super::changes::Changes;
use super::delivery::Revocations;
use super::goal_report::ReportNotices;
use super::role_health::RoleObservations;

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

    /// Goal-change announcements.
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
        CURRENT
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(Self::fallback)
    }

    /// The runtime of no generation: one per process, so whoever forwards its notices hears
    /// every write made through it.
    pub fn fallback() -> Arc<Self> {
        static FALLBACK: OnceLock<Arc<SupervisorRuntime>> = OnceLock::new();
        Arc::clone(FALLBACK.get_or_init(Self::new))
    }

    /// Publishes `runtime` as the running generation's ([`Self::current`]).
    pub fn install_current(runtime: &Arc<Self>) {
        *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(runtime));
    }

    /// Withdraws the generation `id` from [`Self::current`], unless a later one replaced it.
    pub fn clear_current(id: u64) {
        let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
        if current.as_ref().is_some_and(|runtime| runtime.id == id) {
            *current = None;
        }
    }
}

/// The running generation's runtime ([`SupervisorRuntime::current`]). Process-wide on purpose:
/// code outside any generation's context (cron recovery, a rerun, the native cron socket) must
/// reach the generation that is running now. Lifecycle: `hub_runtime`'s `spawn_generation`
/// installs its runtime before it starts any task; `Generation::end` withdraws it after its
/// tasks finished, only while it is still this one, so an overlapping newer generation keeps
/// its own. Empty between generations and in a process that runs none, where
/// [`SupervisorRuntime::fallback`] (created on first use, never dropped) stands in.
static CURRENT: RwLock<Option<Arc<SupervisorRuntime>>> = RwLock::new(None);

/// Serializes the tests that install or read [`CURRENT`], which every test thread shares.
#[cfg(test)]
pub(crate) static CURRENT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
impl SupervisorRuntime {
    /// The runtime of the calling test's thread: the work tools a test builds and the turns it
    /// begins share it, and no other test sees it.
    pub(crate) fn of_test_thread() -> Arc<Self> {
        thread_local! {
            static RUNTIME: Arc<SupervisorRuntime> = SupervisorRuntime::new();
        }
        RUNTIME.with(Arc::clone)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::supervisor::app_work::{live_turn_channel, AppTurnGuard};
    use crate::supervisor::role_health::{RoleHealth, Transition};

    const BOUND: Duration = Duration::from_secs(5);

    fn failing(role: &str) -> RoleHealth {
        RoleHealth {
            role: role.to_owned(),
            state: "failing",
            code: None,
            consecutive_failures: 3,
            last_error: None,
            failing_since: None,
            last_ok_at: None,
            last_call_at: None,
        }
    }

    /// Generation 1 records a revocation, a live turn, a role observation and a change, then a
    /// stand-down ends it and generation 2 starts in the same process: generation 2 sees none
    /// of it, and what generation 1 left behind (its turn token, its turn guard) cannot act on
    /// generation 2.
    #[tokio::test]
    async fn a_later_generation_starts_with_none_of_an_earlier_ones_state() {
        let first = SupervisorRuntime::new();
        first.revocations().revoke(["sv-goal-g1-r1-d1"]);
        let old_turn = AppTurnGuard::begin(first.turns(), "g1-message", "first generation");
        let old_token = old_turn.token();
        assert!(live_turn_channel(first.turns(), Some(old_token)).is_some());
        assert_eq!(
            first.roles().note(&failing("decision")),
            Some(Transition::EnteredFailure)
        );
        let mut first_changes = first.changes().subscribe();
        first.changes().announce("goal-g1");

        let second = SupervisorRuntime::new();
        assert_ne!(second.id(), first.id());
        assert!(
            second
                .revocations()
                .check_before_typing("sv-goal-g1-r1-d1")
                .is_ok(),
            "generation 1's revocation does not refuse a generation 2 send"
        );
        assert!(
            live_turn_channel(second.turns(), Some(old_token)).is_none(),
            "generation 1's turn token names no turn of generation 2"
        );
        let new_turn = AppTurnGuard::begin(second.turns(), "g2-message", "second generation");
        assert_eq!(
            new_turn.token() & 0xffff_ffff,
            old_token & 0xffff_ffff,
            "both turns have sequence 1"
        );
        assert!(
            live_turn_channel(second.turns(), Some(old_token)).is_none(),
            "the old token is refused even while a turn with its sequence is live"
        );
        drop(old_turn);
        assert!(
            live_turn_channel(second.turns(), Some(new_turn.token())).is_some(),
            "the old guard's drop removed nothing from generation 2"
        );
        assert!(
            live_turn_channel(first.turns(), Some(old_token)).is_none(),
            "it removed its own turn"
        );
        assert_eq!(
            second.roles().note(&failing("decision")),
            Some(Transition::EnteredFailure),
            "generation 2 has not seen generation 1's observation of the role"
        );

        let mut second_changes = second.changes().subscribe();
        first.changes().announce("goal-g1-late");
        second.changes().announce("goal-g2");
        let heard = tokio::time::timeout(BOUND, second_changes.recv())
            .await
            .expect("generation 2's change arrives")
            .expect("the channel is open");
        assert_eq!(heard, "goal-g2");
        assert!(
            second_changes.try_recv().is_err(),
            "nothing of generation 1 reached it"
        );
        let mut first_heard = Vec::new();
        while let Ok(goal_id) = first_changes.try_recv() {
            first_heard.push(goal_id);
        }
        assert_eq!(
            first_heard,
            ["goal-g1", "goal-g1-late"],
            "and generation 1 heard none of generation 2"
        );
    }

    #[tokio::test]
    async fn generation_cancel_notifies_receivers_and_persists_without_waiters() {
        let runtime = SupervisorRuntime::new();
        assert!(!runtime.is_generation_cancelled());
        let mut rx = runtime.generation_cancel_rx();
        assert!(!*rx.borrow());

        runtime.cancel_generation();
        assert!(runtime.is_generation_cancelled());
        rx.changed().await.expect("cancel signal arrives");
        assert!(*rx.borrow());

        let late = SupervisorRuntime::new();
        late.cancel_generation();
        assert!(late.is_generation_cancelled());
        assert!(*late.generation_cancel_rx().borrow());
    }
}
