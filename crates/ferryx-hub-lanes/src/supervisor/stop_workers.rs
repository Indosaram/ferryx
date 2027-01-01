//! The workers the work store asked to stop. The request is a column of the run row, written in
//! the commit that asked, so a hub that dies or a stop that fails is repeated by the next sweep.

use ferryx_hub_work::store::pane::{self, PaneState};
use sqlx::SqlitePool;

use super::SupervisorError;
use crate::agent_control::{AgentControl, AgentOp, PaneActivity};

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
        let sent: bool = sqlx::query_scalar(
            "SELECT stop_sent_at IS NOT NULL FROM supervisor_goal_runs WHERE run_id = ?",
        )
        .bind(&run_id)
        .fetch_one(pool)
        .await?;
        // Idle before any stop reached it: the worker finished by itself.
        let finished = !sent && activity(control, host, &session).await == Some(PaneActivity::Idle);
        let mut error = control
            .execute(host, stop)
            .await
            .err()
            .map(|error| error.to_string());
        let mut conn = pool.acquire().await?;
        if error.is_none() && !finished {
            pane::record_stop_sent(&mut conn, &run_id, &chrono::Utc::now().to_rfc3339())
                .await
                .map_err(store_error)?;
        }
        // An accepted interrupt is not a stopped worker: only a pane that reads idle or blocked,
        // or that its host no longer has, holds none.
        let stopped = match &error {
            None => matches!(
                activity(control, host, &session).await,
                Some(PaneActivity::Idle | PaneActivity::Blocked)
            ),
            Some(_) => false,
        };
        if error.is_none() && finished {
            pane::finished_unstopped(&mut conn, &run_id)
                .await
                .map_err(store_error)?;
        } else if stopped || gone(control, host, &session).await {
            pane::set_pane_state(&mut conn, &run_id, PaneState::Closed, None)
                .await
                .map_err(store_error)?;
            error = None;
        } else {
            let why = error.get_or_insert_with(|| "asked to stop, still working".to_owned());
            tracing::warn!(%why, %run_id, %session, "a worker was not stopped; it is asked again");
        }
        stops.push(Stop {
            goal_id,
            session,
            error,
        });
    }
    Ok(stops)
}

fn store_error(error: ferryx_hub_work::store::StoreError) -> SupervisorError {
    SupervisorError::Storage(error.to_string())
}

/// What the pane reads as; `None` when it cannot be read, which never counts as stopped.
async fn activity(
    control: &dyn AgentControl,
    host: Option<&str>,
    session: &str,
) -> Option<PaneActivity> {
    let read = AgentOp::Read {
        session_id: session.to_owned(),
    };
    let reply = control.execute(host, read).await.ok()?;
    PaneActivity::of_read(&reply).ok()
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
