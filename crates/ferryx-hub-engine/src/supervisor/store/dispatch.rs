use crate::supervisor::*;

pub(in crate::supervisor) const DISPATCH_COLUMNS: &str =
    "id, goal_id, goal_revision, ordinal, request_id, generation, \
     instruction, state, run_id, provider_session_id, uncertain_code, claimed_at, accepted_at, \
     started_at, settled_at, uncertain_at, owner_resolved_at, created_at";

/// The in-flight predicate over a dispatch aliased `d`; the schema's
/// `uq_supervisor_dispatches_one_in_flight` index uses the same condition.
pub(in crate::supervisor) const IN_FLIGHT: &str = "(d.state IN ('claimed','accepted','started') \
     OR (d.state = 'uncertain' AND d.owner_resolved_at IS NULL))";

pub(in crate::supervisor) fn dispatch_from_row(
    row: DispatchRow,
) -> Result<Dispatch, SupervisorError> {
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

pub(in crate::supervisor) async fn require_dispatch(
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

/// Writes the next ready intent of `goal_id` at `revision`.
pub(in crate::supervisor) async fn insert_dispatch(
    conn: &mut SqliteConnection,
    goal_id: &str,
    revision: i64,
    generation: i64,
    instruction: &str,
    now: &str,
) -> Result<Dispatch, SupervisorError> {
    let ordinal: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM supervisor_dispatches
         WHERE goal_id = ? AND goal_revision = ?",
    )
    .bind(goal_id)
    .bind(revision)
    .fetch_one(&mut *conn)
    .await?;
    let request_id = dispatch_request_id(goal_id, revision, ordinal);
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id, generation,
                instruction, state, created_at, updated_at)
         VALUES(?,?,?,?,?,?,'ready',?,?) RETURNING id",
    )
    .bind(goal_id)
    .bind(revision)
    .bind(ordinal)
    .bind(&request_id)
    .bind(generation)
    .bind(instruction)
    .bind(now)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Dispatch {
        id,
        goal_id: goal_id.to_owned(),
        goal_revision: revision,
        ordinal,
        request_id,
        generation,
        instruction: instruction.to_owned(),
        state: DispatchState::Ready,
        run_id: None,
        provider_session_id: None,
        uncertain_code: None,
        claimed_at: None,
        accepted_at: None,
        started_at: None,
        settled_at: None,
        uncertain_at: None,
        owner_resolved_at: None,
        created_at: now.to_owned(),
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

/// Writes the goal's next ready dispatch intent at `expected_revision` and the binding's
/// current generation. A goal holds at most one unsent intent.
pub async fn enqueue_dispatch(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
    instruction: &str,
) -> Result<Dispatch, SupervisorError> {
    require_text("instruction", instruction, MAX_BODY_CHARS)?;
    let mut tx = pool.begin_write().await?;
    let goal = require_goal(&mut tx, goal_id).await?;
    check_revision(&goal, expected_revision)?;
    check_open(&goal)?;
    let generation = require_binding(&mut tx, goal_id).await?.generation;
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches WHERE goal_id = ? AND state = 'ready')",
    )
    .bind(goal_id)
    .fetch_one(&mut *tx)
    .await?;
    if pending {
        return Err(SupervisorError::DispatchPending {
            goal_id: goal_id.to_owned(),
        });
    }
    let dispatch = insert_dispatch(
        &mut tx,
        goal_id,
        goal.revision,
        generation,
        instruction,
        &now_rfc3339(),
    )
    .await?;
    tx.commit().await?;
    rt.changes().announce(goal_id);
    Ok(dispatch)
}

/// Unsent intents whose goal is `ready` at the intent's revision and has no dispatch in flight,
/// oldest first: exactly the intents [`claim_dispatch`] would accept.
pub async fn ready_dispatches(
    pool: &SqlitePool,
    limit: u32,
) -> Result<Vec<Dispatch>, SupervisorError> {
    let sql = format!(
        "SELECT {DISPATCH_COLUMNS} FROM supervisor_dispatches
         WHERE state = 'ready' AND EXISTS(
            SELECT 1 FROM supervisor_goals g
            WHERE g.goal_id = supervisor_dispatches.goal_id AND g.run_state = 'ready'
              AND g.revision = supervisor_dispatches.goal_revision)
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

/// Claims a ready intent for transmission: the intent moves to `claimed` and its goal to
/// `dispatching` together. Refused unless the goal is `ready` at `expected_revision`, the
/// intent was written for that revision, and `generation` is the binding's and the intent's
/// current generation, and while another dispatch of the goal is in flight
/// (`DISPATCH_IN_FLIGHT`). At most one claimer wins; the request id is transmitted once,
/// right after [`confirm_claim_before_transmit`].
pub async fn claim_dispatch(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request_id: &str,
    expected_revision: i64,
    generation: i64,
) -> Result<Dispatch, SupervisorError> {
    require_holder(request_id)?;
    let mut tx = pool.begin_write().await?;
    let dispatch = require_dispatch(&mut tx, request_id).await?;
    let goal = require_goal(&mut tx, &dispatch.goal_id).await?;
    check_revision(&goal, expected_revision)?;
    if dispatch.state != DispatchState::Ready {
        return Err(SupervisorError::NotClaimable {
            request_id: request_id.to_owned(),
            why: format!("it is {}", dispatch.state),
        });
    }
    if dispatch.goal_revision != goal.revision {
        return Err(SupervisorError::NotClaimable {
            request_id: request_id.to_owned(),
            why: format!(
                "it was written for revision {}, the goal is at {}",
                dispatch.goal_revision, goal.revision
            ),
        });
    }
    let binding = require_binding(&mut tx, &goal.goal_id).await?;
    check_generation(binding.generation, generation)?;
    check_generation(dispatch.generation, generation)?;
    if goal.run_state != RunState::Ready {
        return Err(SupervisorError::NotClaimable {
            request_id: request_id.to_owned(),
            why: format!("the goal is {}", goal.run_state),
        });
    }
    require_nothing_in_flight(&mut tx, &goal.goal_id).await?;
    let now = now_rfc3339();
    sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'claimed', claimed_at = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(&now)
    .bind(&now)
    .bind(dispatch.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE supervisor_goals SET run_state = 'dispatching', state_detail = NULL,
                updated_at = ?
         WHERE goal_id = ?",
    )
    .bind(&now)
    .bind(&goal.goal_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    rt.changes().announce(&goal.goal_id);
    Ok(Dispatch {
        state: DispatchState::Claimed,
        claimed_at: Some(now),
        ..dispatch
    })
}

/// The dispatcher's last check, made right before it transmits a claimed dispatch and after
/// any work it did since claiming. Returns the dispatch when it is still `claimed`, the goal is
/// still `dispatching` at the dispatch's revision and the binding is still at its generation:
/// transmit then, immediately, with no other await in between. `Ok` persists nothing, so a
/// `claimed` row cannot tell whether its bytes left; restart reconciliation therefore treats
/// every `claimed` dispatch as uncertain ([`reconcile_claims_after_restart`]).
///
/// Otherwise an owner hold, correction or generation change landed after the claim; because
/// the caller has not transmitted, the dispatch is `released` (never sent, not in flight) in
/// the same transaction and `SUPERSEDED` is returned: do not transmit. A goal still
/// `dispatching` returns to `ready` only when no other dispatch is in flight. Bytes already
/// handed to the transport cannot be recalled; their receipts arrive through
/// [`record_receipt`].
pub async fn confirm_claim_before_transmit(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request_id: &str,
) -> Result<Dispatch, SupervisorError> {
    require_holder(request_id)?;
    let mut tx = pool.begin_write().await?;
    let (dispatch, goal, moved) = claim_moved(&mut tx, request_id).await?;
    let Some(why) = moved else {
        return Ok(dispatch);
    };
    let now = now_rfc3339();
    sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'released', updated_at = ?
         WHERE id = ? AND state = 'claimed'",
    )
    .bind(&now)
    .bind(dispatch.id)
    .execute(&mut *tx)
    .await?;
    if goal.run_state == RunState::Dispatching
        && in_flight_dispatch(&mut tx, &goal.goal_id).await?.is_none()
    {
        sqlx::query(
            "UPDATE supervisor_goals SET run_state = 'ready', state_detail = NULL, updated_at = ?
             WHERE goal_id = ? AND run_state = 'dispatching'",
        )
        .bind(&now)
        .bind(&goal.goal_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    rt.changes().announce(&goal.goal_id);
    Err(SupervisorError::ClaimReleased {
        request_id: request_id.to_owned(),
        why,
    })
}

/// The claimed dispatch `request_id`, its goal, and why the claim may no longer be sent (an
/// owner hold, correction or generation change landed after it), or `None` while it may.
pub(in crate::supervisor) async fn claim_moved(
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
    let why = if goal.revision != dispatch.goal_revision {
        Some(format!(
            "goal revision moved from {} to {}",
            dispatch.goal_revision, goal.revision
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

/// [`confirm_claim_before_transmit`]'s checks without its write: `Ok` while the claimed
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

/// `uncertain_code` of a dispatch that restart reconciliation found still `claimed`.
pub const CLAIM_UNCONFIRMED_AT_RESTART: &str = "CLAIM_UNCONFIRMED_AT_RESTART";

/// `uncertain_code` of a dispatch that restart reconciliation found `accepted`: the target
/// took the bytes, but no start was recorded before the restart.
pub const START_UNCONFIRMED_AT_RESTART: &str = "START_UNCONFIRMED_AT_RESTART";

/// The owner's resolution of an uncertain delivery: every unresolved `uncertain` dispatch of
/// the goal is marked resolved (row and evidence kept), so it no longer counts as in flight
/// and a resend may be claimed. From `delivery_uncertain` the goal moves to `ready`; from an
/// owner hold (`paused`, `awaiting_owner`) it stays held. Compare-and-set on
/// `expected_revision` and `expected_state`. Refused with `DISPATCH_IN_FLIGHT` while a
/// dispatch is claimed, accepted or started: those are not uncertain. A real receipt that later
/// arrives for a resolved dispatch is still recorded ([`record_receipt`]).
pub async fn resolve_uncertain_delivery(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
    expected_state: RunState,
    detail: Option<&str>,
) -> Result<SupervisorGoal, SupervisorError> {
    if !matches!(
        expected_state,
        RunState::DeliveryUncertain | RunState::Paused | RunState::AwaitingOwner
    ) {
        return Err(SupervisorError::Invalid(format!(
            "an uncertain delivery is resolved from delivery_uncertain or an owner hold, not \
             {expected_state}"
        )));
    }
    require_holder(goal_id)?;
    let mut tx = pool.begin_write().await?;
    let goal = require_goal(&mut tx, goal_id).await?;
    check_revision(&goal, expected_revision)?;
    if goal.run_state != expected_state {
        return Err(SupervisorError::StateConflict {
            goal_id: goal_id.to_owned(),
            expected: expected_state,
            actual: goal.run_state,
        });
    }
    let busy: Option<String> = sqlx::query_scalar(
        "SELECT d.request_id FROM supervisor_dispatches d
         JOIN supervisor_execution_bindings b
           ON b.goal_id = d.goal_id AND b.generation = d.generation
         WHERE d.goal_id = ? AND d.state IN ('claimed','accepted','started')
         ORDER BY d.id LIMIT 1",
    )
    .bind(goal_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(request_id) = busy {
        return Err(SupervisorError::DispatchInFlight {
            goal_id: goal_id.to_owned(),
            request_id,
        });
    }
    let now = now_rfc3339();
    mark_uncertain_resolved(&mut tx, goal_id, &now).await?;
    let to = if expected_state == RunState::DeliveryUncertain {
        RunState::Ready
    } else {
        expected_state
    };
    let moved = sqlx::query(
        "UPDATE supervisor_goals SET run_state = ?, state_detail = ?, updated_at = ?
         WHERE goal_id = ? AND revision = ? AND run_state = ?",
    )
    .bind(to.as_str())
    .bind(detail)
    .bind(&now)
    .bind(goal_id)
    .bind(expected_revision)
    .bind(expected_state.as_str())
    .execute(&mut *tx)
    .await?;
    if moved.rows_affected() != 1 {
        return Err(SupervisorError::RevisionConflict {
            goal_id: goal_id.to_owned(),
            expected: expected_revision,
            actual: goal.revision,
        });
    }
    tx.commit().await?;
    rt.changes().announce(goal_id);
    rt.poke_wakes();
    Ok(SupervisorGoal {
        run_state: to,
        state_detail: detail.map(str::to_owned),
        updated_at: now,
        ..goal
    })
}

/// Marks every unresolved `uncertain` dispatch of the goal resolved by the owner, inside the
/// caller's transaction: row, code and evidence stay, but it no longer counts as in flight.
/// Returns how many were marked.
pub(in crate::supervisor) async fn mark_uncertain_resolved(
    conn: &mut SqliteConnection,
    goal_id: &str,
    now: &str,
) -> Result<u64, SupervisorError> {
    let marked = sqlx::query(
        "UPDATE supervisor_dispatches SET owner_resolved_at = ?, updated_at = ?
         WHERE goal_id = ? AND state = 'uncertain' AND owner_resolved_at IS NULL",
    )
    .bind(now)
    .bind(now)
    .bind(goal_id)
    .execute(&mut *conn)
    .await?;
    Ok(marked.rows_affected())
}

/// Restart reconciliation, run once before any dispatcher starts: a `claimed` row cannot tell
/// whether its bytes left before the restart, so every one becomes `uncertain` with
/// [`CLAIM_UNCONFIRMED_AT_RESTART`] (still in flight until the owner resolves it or a real
/// receipt arrives), and its goal moves from `dispatching` to `delivery_uncertain`. An
/// `accepted` row (the target took the bytes, no start was recorded) becomes `uncertain` with
/// [`START_UNCONFIRMED_AT_RESTART`] the same way; neither is ever resent. A goal still
/// `dispatching` after that (the crash fell between a receipt and the goal's move) is moved
/// on from what its dispatches prove: `running` with a started one, `delivery_uncertain` with
/// an unresolved uncertain one, and `ready` when nothing is in flight, since then nothing can
/// have been transmitted. Returns the dispatches it changed.
pub async fn reconcile_claims_after_restart(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
) -> Result<Vec<Dispatch>, SupervisorError> {
    require_holder("reconciled after restart")?;
    let mut tx = pool.begin_write().await?;
    let sql = format!(
        "SELECT {DISPATCH_COLUMNS} FROM supervisor_dispatches
         WHERE state IN ('claimed','accepted') ORDER BY id"
    );
    let rows: Vec<DispatchRow> = sqlx::query_as(&sql).fetch_all(&mut *tx).await?;
    let now = now_rfc3339();
    let mut changed = Vec::with_capacity(rows.len());
    for row in rows {
        let mut dispatch = dispatch_from_row(row)?;
        let code = if dispatch.state == DispatchState::Claimed {
            CLAIM_UNCONFIRMED_AT_RESTART
        } else {
            START_UNCONFIRMED_AT_RESTART
        };
        sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'uncertain', uncertain_code = ?,
                    uncertain_at = ?, updated_at = ?
             WHERE id = ? AND state IN ('claimed','accepted')",
        )
        .bind(code)
        .bind(&now)
        .bind(&now)
        .bind(dispatch.id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE supervisor_goals SET run_state = 'delivery_uncertain', state_detail = ?,
                    updated_at = ?
             WHERE goal_id = ? AND run_state = 'dispatching'",
        )
        .bind(code)
        .bind(&now)
        .bind(&dispatch.goal_id)
        .execute(&mut *tx)
        .await?;
        dispatch.state = DispatchState::Uncertain;
        dispatch.uncertain_code = Some(code.to_owned());
        dispatch.uncertain_at = Some(now.clone());
        changed.push(dispatch);
    }
    let stranded: Vec<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals WHERE run_state = 'dispatching' ORDER BY goal_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    for goal_id in stranded {
        let flight: Option<(String, Option<String>)> = sqlx::query_as(&format!(
            "SELECT d.state, d.uncertain_code FROM supervisor_dispatches d
             JOIN supervisor_execution_bindings b
               ON b.goal_id = d.goal_id AND b.generation = d.generation
             WHERE d.goal_id = ? AND {IN_FLIGHT}
             ORDER BY d.id LIMIT 1"
        ))
        .bind(&goal_id)
        .fetch_optional(&mut *tx)
        .await?;
        let (to, detail) = match flight {
            Some((state, _)) if state == "started" => ("running", None),
            Some((_, code)) => (
                "delivery_uncertain",
                Some(code.unwrap_or_else(|| CLAIM_UNCONFIRMED_AT_RESTART.to_owned())),
            ),
            None => ("ready", None),
        };
        sqlx::query(
            "UPDATE supervisor_goals SET run_state = ?, state_detail = ?, updated_at = ?
             WHERE goal_id = ? AND run_state = 'dispatching'",
        )
        .bind(to)
        .bind(detail)
        .bind(&now)
        .bind(&goal_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    for dispatch in &changed {
        rt.changes().announce(&dispatch.goal_id);
    }
    Ok(changed)
}
