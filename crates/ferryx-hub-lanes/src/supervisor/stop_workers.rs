//! The workers the work store asked to stop. The request is a column of the run row, written in
//! the commit that asked, so a hub that dies or a stop that fails is repeated by the next sweep.

use ferryx_hub_work::store::pane::{self, PaneState};
use sqlx::SqlitePool;

use super::SupervisorError;
use crate::agent_control::{AgentControl, AgentOp};

/// One stop that was sent, or why it could not be.
pub struct Stop {
    pub goal_id: String,
    pub session: String,
    pub error: Option<String>,
}

/// Closes every pane whose worker was asked to stop, on this machine and on paired hosts, and
/// records it closed. With `only` just that attempt's pane, unless the run queue opened it and
/// stops it itself. An observed session is the owner's own and is never stopped.
///
/// # Errors
/// Storage errors. A stop that fails is reported and left for the next call.
pub async fn stop_asked_workers(
    pool: &SqlitePool,
    control: &dyn AgentControl,
    local_host_id: &str,
    only: Option<&str>,
) -> Result<Vec<Stop>, SupervisorError> {
    let asked: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT r.goal_id, r.run_id, r.fap_thread, coalesce(b.host_id, ?1)
           FROM supervisor_goal_runs r
           LEFT JOIN supervisor_execution_bindings b ON b.goal_id = r.goal_id
           JOIN supervisor_goals g ON g.goal_id = r.goal_id
          WHERE r.stop_asked_at IS NOT NULL AND r.pane_state IN ('open','kept')
            AND r.fap_thread IS NOT NULL AND g.observed = 0
            AND (?2 IS NULL OR (r.run_id = ?2
                 AND r.pane_request IS NULL AND r.pane_guard IS NULL))
            AND NOT EXISTS(SELECT 1 FROM supervisor_goal_runs n
                 WHERE n.fap_thread = r.fap_thread AND n.run_id <> r.run_id
                   AND n.state IN ('queued','running') AND n.stop_asked_at IS NULL)",
    )
    .bind(local_host_id)
    .bind(only)
    .fetch_all(pool)
    .await?;
    let mut stops = Vec::new();
    for (goal_id, run_id, session, host) in asked {
        let host = (host != local_host_id).then_some(host.as_str());
        let stop = AgentOp::Stop {
            session_id: session.clone(),
            request_id: format!("work-stop:{run_id}"),
        };
        let mut error = control
            .execute(host, stop)
            .await
            .err()
            .map(|error| error.to_string());
        // A pane its host no longer has cannot be stopped, and holds no worker either.
        if error.is_some() && gone(control, host, &session).await {
            error = None;
        }
        match &error {
            None => {
                let mut conn = pool.acquire().await?;
                pane::set_pane_state(&mut conn, &run_id, PaneState::Closed, None)
                    .await
                    .map_err(|error| SupervisorError::Storage(error.to_string()))?;
            }
            Some(error) => {
                tracing::warn!(%error, %run_id, %session, "a worker was not stopped; it is asked again");
            }
        }
        stops.push(Stop {
            goal_id,
            session,
            error,
        });
    }
    Ok(stops)
}

/// Whether `host` answers that it has no pane `session`.
async fn gone(control: &dyn AgentControl, host: Option<&str>, session: &str) -> bool {
    let Ok(listed) = control.execute(host, AgentOp::List).await else {
        return false;
    };
    listed
        .get("sessions")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|sessions| {
            sessions.iter().all(|listed| {
                listed.get("sessionId").and_then(serde_json::Value::as_str) != Some(session)
            })
        })
}
