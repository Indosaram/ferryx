//! Moving the supervisor between computers (plan todo 15) and resuming its panes after a
//! restart (todo 11), on the hub's side.
//!
//! A generation that hands the supervisor on (a move, a lost lease) ends in this order: intake
//! stops, the supervisor, channel and job panes stop (and no new one starts here), then
//! [`Generation::end`] aborts the tasks, ends the open pane turns as unknown and gives every pane
//! session a new credential. Only after all of that does a move publish its checkpoint and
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

fn role_pane_host() -> Option<Arc<dyn ferryx_remote_gateway::machine_backend::MachineDaemonBackend>> {
    let launch = supervisor_launch()?;
    let services = launch.server.remote_state().machine_services.clone()?;
    Some(Arc::clone(&services.sessions))
}

/// Stops every role pane of this daemon and keeps new ones from starting. Returns the panes that
/// still run, with why.
pub async fn stop_role_panes() -> Vec<(String, String)> {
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
    pub async fn end_handing_on(self) -> Vec<(String, String)> {
        self.supervisor.cancel_generation();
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

/// What a hub start does for the pane sessions a previous hub process or daemon left: their
/// guards are taken over and renewed for this hub, and each session whose pane is gone is resumed
/// from its stored conversation (in the pane's own session id, see the daemon's `role_panes`).
/// Returns the sessions that could not be resumed now, with why; each is retried by its next
/// message under the session's backoff, and its owner is told after repeated failures. `Err`:
/// the stored sessions could not be read, and none was resumed.
pub async fn resume_role_panes(
    sessions: &ferryx_hub::supervisor::pane_session::PaneSessions,
) -> Result<
    Vec<(String, ferryx_hub::supervisor::pane_session::SessionError)>,
    ferryx_hub::supervisor::pane_session::SessionError,
> {
    use ferryx_hub::supervisor::pane_session::{Demand, SessionState};
    let mut failed = Vec::new();
    for session in sessions.adopt_guards().await? {
        tracing::warn!(%session, "a supervisor pane's guard was not renewed; its governed commands stay refused");
    }
    for (pane, error) in sessions.launcher().renew_all().await {
        tracing::warn!(%pane, %error, "a supervisor pane's guard was not renewed");
    }
    let rows = sessions.list().await?;
    for row in rows {
        if row.pane.is_none()
            || matches!(row.state, SessionState::Retired | SessionState::Refused)
        {
            continue;
        }
        let resumed = sessions
            .ensure(
                &row.session,
                Demand {
                    idle: true,
                    fresh_process: false,
                },
            )
            .await;
        match resumed {
            Ok(live) if live.started => {
                tracing::info!(session = %row.session, pane = %live.pane, "a supervisor pane was resumed");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(session = %row.session, %error, "a supervisor pane was not resumed");
                failed.push((row.session, error));
            }
        }
    }
    Ok(failed)
}

#[cfg(test)]
#[path = "supervisor_move_tests.rs"]
mod tests;
