//! Moving the supervisor between computers (plan todo 15) and resuming its panes after a
//! restart (todo 11), on the hub's side.
//!
//! A generation that hands the supervisor on (a move, a lost lease) ends in this order: intake
//! stops ([`Generation::stop_intake`]: the message route and the other tasks end, and nothing more
//! is handed to a pane), the supervisor, channel and job panes stop (and no new one starts here),
//! then [`Generation::end`] ends the open pane turns as unknown and gives every pane session a new
//! credential. Only after all of that does a move publish its checkpoint and
//! release the lease ([`super::checkpoint::release_generation_to`]); a pane that would not stop
//! aborts the move. Ordinary panes and delegated workers keep running: recovery tracks them.
//!
//! On a lost lease the holder is fenced before anything is stopped: the hub's holder predicate
//! already refuses every tool call and post, so the order is refuse, stop, then nothing is
//! published as final. A pane that would not stop is stopped again until it is gone or the lease
//! comes back.

use super::*;

/// A move was refused: a role pane of this computer kept running.
pub const ROLE_PANES_RUNNING: &str = "ROLE_PANES_RUNNING";

/// How often a fenced holder tries again to stop the role panes that would not stop.
pub const FENCE_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// What stopping the role panes answers on this test thread, in place of the daemon.
#[cfg(any(test, feature = "test-support"))]
pub type TestStop = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_STOP: std::cell::RefCell<Option<TestStop>> = const { std::cell::RefCell::new(None) };
}

/// Replaces the daemon's role pane stop on this test thread (`None` restores it).
#[cfg(any(test, feature = "test-support"))]
pub fn set_test_stop(stop: Option<TestStop>) {
    TEST_STOP.with(|slot| *slot.borrow_mut() = stop);
}

fn role_pane_host() -> Option<Arc<dyn ferryx_remote_gateway::machine_backend::MachineDaemonBackend>>
{
    let launch = supervisor_launch()?;
    let services = launch.server.remote_state().machine_services.clone()?;
    Some(Arc::clone(&services.sessions))
}

/// Stops every role pane of this daemon and keeps new ones from starting. Returns the panes that
/// still run, with why.
pub async fn stop_role_panes() -> Vec<(String, String)> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(stop) = TEST_STOP.with(|stop| stop.borrow().clone()) {
        return stop();
    }
    let Some(host) = role_pane_host() else {
        return Vec::new();
    };
    let unstopped = host.stop_role_panes().await;
    for (session_id, reason) in &unstopped {
        tracing::error!(%session_id, %reason, "a supervisor pane did not stop");
    }
    unstopped
}

/// This computer runs the supervisor (again): role panes may start.
pub fn resume_role_spawns() {
    if let Some(host) = role_pane_host() {
        host.resume_role_spawns();
    }
}

impl Generation {
    /// The end of a generation that hands the supervisor on. See the module notes. Returns the
    /// role panes that still run.
    pub async fn end_handing_on(mut self) -> Vec<(String, String)> {
        self.stop_intake().await;
        let unstopped = stop_role_panes().await;
        self.end().await;
        unstopped
    }
}

/// What [`stand_down_handing_on`] did.
pub struct HandedOn {
    /// A generation ran and was ended.
    pub ran: bool,
    /// The role panes that still run, with why.
    pub unstopped: Vec<(String, String)>,
}

/// [`super::lifecycle::stand_down`] for a generation that hands the supervisor on. Role panes
/// are stopped even with no generation running: one an earlier run left would otherwise outlive
/// the hold.
pub async fn stand_down_handing_on(running: &tokio::sync::Mutex<Option<Generation>>) -> HandedOn {
    let generation = running.lock().await.take();
    match generation {
        Some(generation) => HandedOn {
            ran: true,
            unstopped: generation.end_handing_on().await,
        },
        None => HandedOn {
            ran: false,
            unstopped: stop_role_panes().await,
        },
    }
}

/// The refusal of a move whose role panes kept running.
pub fn panes_running(unstopped: &[(String, String)]) -> crate::supervisor_checkpoint::MoveError {
    let named: Vec<String> = unstopped
        .iter()
        .map(|(session_id, reason)| format!("{session_id} ({reason})"))
        .collect();
    crate::supervisor_checkpoint::MoveError::new(
        500,
        ROLE_PANES_RUNNING,
        format!(
            "these supervisor panes did not stop, so the supervisor stays here: {}",
            named.join(", ")
        ),
    )
}

/// After an unexpected lease loss: stops again, every [`FENCE_RETRY`], the role panes that would
/// not stop, until none runs or this computer may run the supervisor again.
pub fn fence_until_stopped(unstopped: Vec<(String, String)>) {
    if unstopped.is_empty() {
        return;
    }
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let mut ticks = tokio::time::interval(FENCE_RETRY);
        ticks.tick().await;
        loop {
            ticks.tick().await;
            if ferryx_hub::holder::is_holder_now() {
                return;
            }
            if stop_role_panes().await.is_empty() {
                tracing::info!("the supervisor panes of a lost lease are stopped");
                return;
            }
        }
    }));
}

/// Run by `start_pane_sessions` after the reconcile and before the route is installed (it took
/// over the guards already): each session whose pane is gone is resumed from its stored conversation
/// (into the pane's own session id, see the daemon's `role_panes`) or, failing that, started
/// seeded from its records, so what waited for it is delivered. A live pane is left as it is. A
/// session not resumed now is retried by its next message under the session's backoff.
pub async fn resume_role_panes(sessions: Arc<ferryx_hub::supervisor::pane_session::PaneSessions>) {
    use ferryx_hub::supervisor::pane_session::Demand;
    let rows = match sessions.list().await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::error!(%error, "the supervisor pane sessions were not read; none is resumed before its next message");
            return;
        }
    };
    for row in rows {
        // Also resume a session whose previous hub crashed or handed over mid-launch
        // (`state = 'starting'`, `pane = NULL`, durable `launch_request` recorded): `ensure`
        // replays `launch_request` idempotently to adopt the live pane or recreate it guarded.
        let had_pane = row.pane.is_some()
            || (row.state == ferryx_hub::supervisor::pane_session::SessionState::Starting
                && row.has_pending_launch());
        if !resumes_at_start(had_pane, row.state) {
            continue;
        }
        let resumed = sessions
            .ensure(
                &row.session,
                Demand {
                    idle: false,
                    fresh_process: false,
                    start: false,
                    stop: false,
                },
            )
            .await;
        match resumed {
            Ok(live) if live.started => {
                tracing::info!(session = %row.session, pane = %live.pane, "a supervisor pane was resumed");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(session = %row.session, %error, "a supervisor pane was not resumed; its next message tries again");
            }
        }
    }
}

/// Whether a hub start resumes a session: it had a pane, and nobody ended it on purpose. A
/// session the owner stopped starts only by his Start or his own message (decision M).
pub fn resumes_at_start(
    had_pane: bool,
    state: ferryx_hub::supervisor::pane_session::SessionState,
) -> bool {
    use ferryx_hub::supervisor::pane_session::SessionState;
    had_pane
        && !matches!(
            state,
            SessionState::Retired | SessionState::Refused | SessionState::Stopped
        )
}

#[cfg(test)]
#[path = "supervisor_move_tests.rs"]
mod tests;
