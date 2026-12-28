//! Handover of an agent session the hub did not start: the owner hands a running pane back
//! to the supervisor so it becomes a goal, without the supervisor ever typing into it.
//!
//! The goal is admitted as `observed` ([`AdmitTerms::observed`]): it commits as `running`,
//! bound to the handed-over pane, and its initial dispatch intent is superseded in the same
//! transaction, so the dispatcher has nothing to transmit for it. Handing over the same
//! session twice is the same admission (the source message id is
//! [`handover_source_id`]), not a second goal; the same session id on two hosts is two
//! sessions, because a provider session id only names a session on its host.
use sqlx::SqlitePool;

use super::{
    admit_request_bound, Admission, AdmitRequest, AdmitTerms, BoundSession, RunState,
    SupervisorError, SupervisorRuntime,
};

/// Prefix of every handover source message id; reserved for handover, like the adoption
/// prefixes.
pub const HANDOVER_PREFIX: &str = "handover:";

/// The source message id of the handover of one session: one session on one host is handed
/// over once.
pub fn handover_source_id(host_id: &str, backend_session_id: &str) -> String {
    format!("{HANDOVER_PREFIX}{host_id}:{backend_session_id}")
}

/// True when a goal of this hub already dispatched the pane: its execution binding names the
/// session, so the supervisor owns it and a handover of it must be refused rather than admitted
/// a second time.
pub async fn session_is_hub_dispatched(
    pool: &SqlitePool,
    host_id: &str,
    backend_session_id: &str,
) -> Result<bool, SupervisorError> {
    let dispatched: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_execution_bindings
                        WHERE host_id = ? AND provider_session_id = ?)",
    )
    .bind(host_id)
    .bind(backend_session_id)
    .fetch_one(pool)
    .await?;
    Ok(dispatched)
}

/// Admit `request` as the goal observing the already-running `session`.
///
/// A shell is not an agent session and a session the hub dispatched is already the
/// supervisor's, so both are refused. A handover the owner cancelled is never recreated by a
/// later handover of the same session: the cancelled goal is the answer.
pub async fn handover(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request: AdmitRequest,
    session: BoundSession,
    is_shell: bool,
    hub_dispatched: bool,
) -> Result<Admission, SupervisorError> {
    if is_shell {
        return Err(SupervisorError::Invalid(
            "a shell is not an agent session".into(),
        ));
    }
    if hub_dispatched {
        return Err(SupervisorError::Invalid(
            "the supervisor already owns this session".into(),
        ));
    }
    let cancelled: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM supervisor_requests r
            JOIN supervisor_goals g ON g.goal_id = r.goal_id
            WHERE r.source_message_id = ? AND g.run_state = ?)",
    )
    .bind(&request.source_message_id)
    .bind(RunState::Cancelled.as_str())
    .fetch_one(pool)
    .await?;
    if cancelled {
        return Err(SupervisorError::Invalid(format!(
            "the handover {} was cancelled",
            request.source_message_id
        )));
    }
    admit_request_bound(
        pool,
        rt,
        &request,
        &AdmitTerms {
            observed: true,
            ..Default::default()
        },
        Some(&session),
    )
    .await
}
