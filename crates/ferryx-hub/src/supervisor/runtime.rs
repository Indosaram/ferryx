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
//! mhc engine (`meta::mhc_supervisor`), which generations share and rebind.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;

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
}

impl SupervisorRuntime {
    /// A runtime with empty state, fresh channels and an id no earlier runtime of this process
    /// had.
    pub fn new() -> Arc<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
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
}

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
