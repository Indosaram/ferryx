//! What a daemon knows of a send nobody answered. A hub that finds a claim it cannot account for
//! closes the request id: only a daemon that proves it never accepted the id makes it resendable.

use std::time::Duration;

use sqlx::SqlitePool;

use crate::agent_control::{AgentControl, AgentOp, LOCAL_HOST_ID};
use crate::error::HubError;
use crate::supervisor::pane_host::TurnOutcome;

/// How long one ask waits for its daemon.
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// How long asks may keep failing, from the first failure, before a send counts as unknown.
pub(super) const UNANSWERED_LIMIT: Duration = Duration::from_secs(120);

#[derive(Debug)]
pub(super) enum Receipt {
    /// Never accepted, and refused from now on.
    Closed,
    /// The daemon holds the message.
    Held(TurnOutcome),
    /// It may or may not have arrived.
    Unknown,
    /// This ask got no answer; asked again by the next sweep.
    Waiting(String),
}

/// A send to ask about: its request id, where it went and when typing was about to begin.
pub(super) struct Sent<'a> {
    pub request_id: &'a str,
    pub host_id: Option<&'a str>,
    pub handed_at: &'a str,
}

pub(super) async fn ask(control: &dyn AgentControl, local_host: &str, sent: Sent<'_>) -> Receipt {
    let age_ms = chrono::DateTime::parse_from_rfc3339(sent.handed_at)
        .ok()
        .and_then(|at| {
            u64::try_from(chrono::Utc::now().timestamp_millis() - at.timestamp_millis()).ok()
        });
    // A send whose time cannot be read is not dated back: nothing proves it was never dropped.
    let Some(age_ms) = age_ms else {
        return Receipt::Unknown;
    };
    let host = sent
        .host_id
        .filter(|host| !host.is_empty() && *host != LOCAL_HOST_ID && *host != local_host);
    let op = AgentOp::CloseRequest {
        request_id: sent.request_id.to_owned(),
        age_ms,
    };
    match tokio::time::timeout(ASK_TIMEOUT, control.execute(host, op)).await {
        Ok(Ok(reply)) => {
            if reply["closed"] == true {
                return Receipt::Closed;
            }
            match serde_json::from_value(reply["result"].clone()) {
                Ok(TurnOutcome::Unknown { .. } | TurnOutcome::PaneGone) | Err(_) => {
                    Receipt::Unknown
                }
                Ok(outcome) => Receipt::Held(outcome),
            }
        }
        // An older daemon or paired host does not know the request.
        Ok(Err(HubError::Unsupported(_))) => Receipt::Unknown,
        Ok(Err(error)) => Receipt::Waiting(error.to_string()),
        Err(_) => Receipt::Waiting("the daemon did not answer".to_owned()),
    }
}

/// The host a claim of `goal_id` was sent to without a pane of this queue.
pub(super) async fn bound_host(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    Ok(
        sqlx::query_scalar("SELECT host_id FROM supervisor_execution_bindings WHERE goal_id = ?")
            .bind(goal_id)
            .fetch_optional(pool)
            .await?
            .flatten(),
    )
}
