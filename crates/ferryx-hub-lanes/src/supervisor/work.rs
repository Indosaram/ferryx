//! Commands to the work store from the layers above it: the context a running hub gives the
//! store, its errors as supervisor errors, and what is announced after a commit.

use ferryx_hub_work::store::{self, Applied, Context, StoreError};
use ferryx_hub_work::{Command, Phase, Refusal};
use sqlx::SqliteConnection;

use super::{RunState, SupervisorError, SupervisorRuntime};

/// Applies one command inside the caller's write transaction. Announce it after the commit.
///
/// # Errors
/// The store's refusal as a supervisor error; the caller's transaction is as it was.
pub async fn apply_work_in(
    conn: &mut SqliteConnection,
    rt: &SupervisorRuntime,
    goal_id: &str,
    command: Command,
    delivery: Option<(&str, &str)>,
) -> Result<Applied, SupervisorError> {
    let context = Context {
        revocations: rt.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery,
    };
    store::apply_in(conn, &context, goal_id, command)
        .await
        .map_err(|error| work_error(goal_id, error))
}

/// Tells the views and the drivers what a committed command changed.
pub fn announce_work(rt: &SupervisorRuntime, applied: &Applied) {
    for work in &applied.goals {
        rt.changes().announce(&work.goal_id);
    }
    if !applied.goals.is_empty() {
        rt.poke_dispatcher();
        rt.poke_wakes();
    }
}

pub fn work_error(goal_id: &str, error: StoreError) -> SupervisorError {
    let closed = |state| SupervisorError::GoalClosed {
        goal_id: goal_id.to_owned(),
        state,
    };
    match error {
        StoreError::Supervisor(error) => error,
        StoreError::Sql(error) => SupervisorError::Sql(error),
        StoreError::Refused(Refusal::InvalidPhase(Phase::Done)) => closed(RunState::Completed),
        StoreError::Refused(Refusal::InvalidPhase(Phase::Cancelled)) => closed(RunState::Cancelled),
        StoreError::Refused(refusal) => SupervisorError::Invalid(refusal.to_string()),
    }
}
