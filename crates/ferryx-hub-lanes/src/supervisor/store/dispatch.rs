use super::*;

pub const DISPATCH_COLUMNS: &str = "id, goal_id, goal_revision, ordinal, request_id, generation, \
     instruction, state, run_id, provider_session_id, uncertain_code, claimed_at, accepted_at, \
     started_at, settled_at, uncertain_at, owner_resolved_at, created_at";

/// The in-flight predicate over a dispatch aliased `d`; the schema's
/// `uq_supervisor_dispatches_one_in_flight` index uses the same condition.
pub const IN_FLIGHT: &str = "(d.state IN ('claimed','accepted','started') \
     OR (d.state = 'uncertain' AND d.owner_resolved_at IS NULL))";

pub fn dispatch_from_row(row: DispatchRow) -> Result<Dispatch, SupervisorError> {
    Ok(Dispatch {
        id: row.id,
        goal_id: row.goal_id,
        goal_revision: row.goal_revision,
        ordinal: row.ordinal,
        request_id: row.request_id,
        generation: row.generation,
        instruction: row.instruction,
        state: row.state.parse()?,
        run_id: row.run_id,
        provider_session_id: row.provider_session_id,
        uncertain_code: row.uncertain_code,
        claimed_at: row.claimed_at,
        accepted_at: row.accepted_at,
        started_at: row.started_at,
        settled_at: row.settled_at,
        uncertain_at: row.uncertain_at,
        owner_resolved_at: row.owner_resolved_at,
        created_at: row.created_at,
    })
}

pub async fn require_dispatch(
    conn: &mut SqliteConnection,
    request_id: &str,
) -> Result<Dispatch, SupervisorError> {
    let sql = format!("SELECT {DISPATCH_COLUMNS} FROM supervisor_dispatches WHERE request_id = ?");
    let row: Option<DispatchRow> = sqlx::query_as(&sql)
        .bind(request_id)
        .fetch_optional(&mut *conn)
        .await?;
    row.map(dispatch_from_row)
        .transpose()?
        .ok_or_else(|| SupervisorError::NotFound {
            kind: "dispatch",
            id: request_id.to_owned(),
        })
}

/// Every dispatch of `goal_id`, oldest first, with its receipts. Read-only.
pub async fn dispatches_of(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Vec<Dispatch>, SupervisorError> {
    let sql = format!(
        "SELECT {DISPATCH_COLUMNS} FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id"
    );
    let rows: Vec<DispatchRow> = sqlx::query_as(&sql).bind(goal_id).fetch_all(pool).await?;
    rows.into_iter().map(dispatch_from_row).collect()
}

/// Unsent intents whose goal is `ready` at the intent's revision and has no dispatch in flight,
/// oldest first: exactly the intents a claim would accept.
#[cfg(any(test, feature = "test-support"))]
pub async fn ready_dispatches(
    pool: &SqlitePool,
    limit: u32,
) -> Result<Vec<Dispatch>, SupervisorError> {
    let sql = format!(
        "SELECT {DISPATCH_COLUMNS} FROM supervisor_dispatches
         WHERE state = 'ready' AND EXISTS(
            SELECT 1 FROM supervisor_goals g
            WHERE g.goal_id = supervisor_dispatches.goal_id AND g.run_state = 'ready'
              AND g.request_revision = supervisor_dispatches.goal_revision)
           AND NOT EXISTS(
            SELECT 1 FROM supervisor_dispatches d
            JOIN supervisor_execution_bindings b
              ON b.goal_id = d.goal_id AND b.generation = d.generation
            WHERE d.goal_id = supervisor_dispatches.goal_id AND {IN_FLIGHT})
         ORDER BY created_at, id LIMIT ?"
    );
    let rows: Vec<DispatchRow> = sqlx::query_as(&sql)
        .bind(i64::from(limit))
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(dispatch_from_row).collect()
}

/// The claimed dispatch `request_id`, its goal, and why the claim may no longer be sent (an
/// owner hold, correction or generation change landed after it), or `None` while it may.
pub async fn claim_moved(
    conn: &mut SqliteConnection,
    request_id: &str,
) -> Result<(Dispatch, SupervisorGoal, Option<String>), SupervisorError> {
    let dispatch = require_dispatch(conn, request_id).await?;
    if dispatch.state != DispatchState::Claimed {
        return Err(SupervisorError::NotClaimable {
            request_id: request_id.to_owned(),
            why: format!("it is {}, not claimed", dispatch.state),
        });
    }
    let goal = require_goal(conn, &dispatch.goal_id).await?;
    let binding = require_binding(conn, &dispatch.goal_id).await?;
    let request_revision: i64 =
        sqlx::query_scalar("SELECT request_revision FROM supervisor_goals WHERE goal_id = ?")
            .bind(&dispatch.goal_id)
            .fetch_one(&mut *conn)
            .await?;
    let why = if request_revision != dispatch.goal_revision {
        Some(format!(
            "request revision moved from {} to {request_revision}",
            dispatch.goal_revision
        ))
    } else if goal.run_state != RunState::Dispatching {
        Some(format!("goal is {}, not dispatching", goal.run_state))
    } else if binding.generation != dispatch.generation {
        Some(format!(
            "execution generation moved from {} to {}",
            dispatch.generation, binding.generation
        ))
    } else {
        None
    };
    Ok((dispatch, goal, why))
}

/// The pre-transmit checks, writing nothing: `Ok` while the claimed
/// dispatch `request_id` may still be sent, else `NotClaimable` saying why. Nothing is
/// released here; the dispatcher's one confirm call does that once the transport refuses.
/// The daemon asks it right before it hands a claimed dispatch to a paired host, which has no
/// typing fence of this hub's ([`delivery`]); it is never asked after a send.
pub async fn claim_still_current(
    pool: &SqlitePool,
    request_id: &str,
) -> Result<(), SupervisorError> {
    // One read transaction, so the dispatch, goal and binding are read from the same snapshot.
    let mut snapshot = pool.begin().await?;
    match claim_moved(&mut snapshot, request_id).await? {
        (_, _, None) => Ok(()),
        (_, _, Some(why)) => Err(SupervisorError::NotClaimable {
            request_id: request_id.to_owned(),
            why,
        }),
    }
}
