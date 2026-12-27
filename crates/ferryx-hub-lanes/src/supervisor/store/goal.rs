use super::*;

pub const GOAL_COLUMNS: &str =
    "goal_id, supervisor_id, project_id, lane_key, owner_principal, \
     run_state, state_detail, revision, created_at, updated_at";

pub type GoalRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
    String,
    String,
);

pub fn goal_from_row(
    row: GoalRow,
) -> Result<SupervisorGoal, SupervisorError> {
    let (
        goal_id,
        supervisor_id,
        project_id,
        lane_key,
        owner_principal,
        run_state,
        state_detail,
        revision,
        created_at,
        updated_at,
    ) = row;
    Ok(SupervisorGoal {
        goal_id,
        supervisor_id,
        project_id,
        lane_key,
        owner_principal,
        run_state: run_state.parse()?,
        state_detail,
        revision,
        created_at,
        updated_at,
    })
}

pub async fn load_goal(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<Option<SupervisorGoal>, SupervisorError> {
    let sql = format!("SELECT {GOAL_COLUMNS} FROM supervisor_goals WHERE goal_id = ?");
    let row: Option<GoalRow> = sqlx::query_as(&sql)
        .bind(goal_id)
        .fetch_optional(&mut *conn)
        .await?;
    row.map(goal_from_row).transpose()
}

pub async fn require_goal(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<SupervisorGoal, SupervisorError> {
    load_goal(conn, goal_id)
        .await?
        .ok_or_else(|| SupervisorError::NotFound {
            kind: "goal",
            id: goal_id.to_owned(),
        })
}

pub type BindingRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
    String,
);

pub fn binding_from_row(
    row: BindingRow,
) -> Result<ExecutionBinding, SupervisorError> {
    let (goal_id, kind, host_id, provider_session_id, run_id, generation, updated_at) = row;
    Ok(ExecutionBinding {
        goal_id,
        kind: kind.parse()?,
        host_id,
        provider_session_id,
        run_id,
        generation,
        updated_at,
    })
}

pub async fn load_binding(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<Option<ExecutionBinding>, SupervisorError> {
    let row: Option<BindingRow> = sqlx::query_as(
        "SELECT goal_id, kind, host_id, provider_session_id, run_id, generation, updated_at
         FROM supervisor_execution_bindings WHERE goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(binding_from_row).transpose()
}

pub async fn require_binding(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<ExecutionBinding, SupervisorError> {
    load_binding(conn, goal_id)
        .await?
        .ok_or_else(|| SupervisorError::NotFound {
            kind: "execution binding",
            id: goal_id.to_owned(),
        })
}

pub async fn goal_of(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<SupervisorGoal>, SupervisorError> {
    let mut conn = pool.acquire().await?;
    load_goal(&mut conn, goal_id).await
}

/// The goal admitted for `lane_key`. `supervisor_goals.lane_key` is unique, so this is the lane's
/// one goal; `None` for a lane the supervisor never admitted (a legacy lane).
pub async fn goal_of_lane(
    pool: &SqlitePool,
    lane_key: &str,
) -> Result<Option<SupervisorGoal>, SupervisorError> {
    let goal_id: Option<String> =
        sqlx::query_scalar("SELECT goal_id FROM supervisor_goals WHERE lane_key = ?")
            .bind(lane_key)
            .fetch_optional(pool)
            .await?;
    let Some(goal_id) = goal_id else {
        return Ok(None);
    };
    goal_of(pool, &goal_id).await
}

pub async fn execution_binding_of(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<ExecutionBinding>, SupervisorError> {
    let mut conn = pool.acquire().await?;
    load_binding(&mut conn, goal_id).await
}

/// True when the goal has a started, unsettled dispatch on its binding's current generation,
/// run and provider session.
pub async fn has_live_run(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM supervisor_dispatches d
            JOIN supervisor_execution_bindings b ON b.goal_id = d.goal_id
            WHERE d.goal_id = ? AND d.state = 'started' AND d.generation = b.generation
              AND d.run_id = b.run_id AND d.provider_session_id = b.provider_session_id)",
    )
    .bind(goal_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// The request id of the goal's dispatch in flight on the binding's current generation, if
/// any. See [`Dispatch::is_in_flight`].
pub async fn in_flight_dispatch(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<Option<String>, SupervisorError> {
    let sql = format!(
        "SELECT d.request_id FROM supervisor_dispatches d
         JOIN supervisor_execution_bindings b
           ON b.goal_id = d.goal_id AND b.generation = d.generation
         WHERE d.goal_id = ? AND {IN_FLIGHT}
         ORDER BY d.id LIMIT 1"
    );
    Ok(sqlx::query_scalar(&sql)
        .bind(goal_id)
        .fetch_optional(&mut *conn)
        .await?)
}

/// Refuses with `DISPATCH_IN_FLIGHT` while the goal has a dispatch in flight.
pub async fn require_nothing_in_flight(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<(), SupervisorError> {
    match in_flight_dispatch(conn, goal_id).await? {
        Some(request_id) => Err(SupervisorError::DispatchInFlight {
            goal_id: goal_id.to_owned(),
            request_id,
        }),
        None => Ok(()),
    }
}

/// Compare-and-set of a goal's run state: moves it only when the goal is still at
/// `expected_revision` and in `expected_state` (otherwise `REVISION_CONFLICT`) and the table
/// allows the move. `dispatching` is entered only by [`claim_dispatch`]; `running` only with a
/// live run; `ready` only while no dispatch is in flight (`DISPATCH_IN_FLIGHT`), so a busy
/// worker never gets a second instruction; an unresolved uncertain delivery leaves
/// `delivery_uncertain` only through the owner's resolution ([`resolve_uncertain_delivery`],
/// the `resolve_delivery` request) or a live run. Entering an
/// owner hold (`paused`, `awaiting_owner`, `cancelled`) bumps the
/// revision and supersedes every unsent intent of an older revision, so a decision made before
/// the hold can never dispatch; cancelling also cancels pending waits. All in one transaction.
/// A dispatch already claimed when a hold lands is not superseded here, because it may be in
/// flight; the dispatcher releases it with [`confirm_claim_before_transmit`].
///
/// A terminal state (`completed`, `cancelled`) is derived from the lane: it settles the lane
/// first, in this same transaction ([`settle_lane_for_goal`], migration 0067), so a goal never
/// outruns its lane's `status`.
/// After commit it pokes its generation's wake scheduler ([`SupervisorRuntime::poke_wakes`]), so an owner pause,
/// cancel or resume is delivered without waiting for the scheduler's rescan.
pub async fn transition_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
    expected_state: RunState,
    to: RunState,
    detail: Option<&str>,
) -> Result<SupervisorGoal, SupervisorError> {
    let mut tx = pool.begin_write().await?;
    let goal = transition_goal_in(
        &mut tx,
        rt,
        goal_id,
        expected_revision,
        expected_state,
        to,
        detail,
    )
    .await?;
    tx.commit().await?;
    rt.changes().announce(goal_id);
    rt.poke_wakes();
    after_settle(pool, rt, goal_id, to).await;
    Ok(goal)
}

/// Reports a goal a transition committed in a settled state ([`is_settled`]): the
/// owner hears about a completion, a failure or a question wherever the request came from.
///
/// Every path that commits a settle calls this right after its transaction commits. A settle the
/// verifier writes inside its own transaction ([`completion`]) never passes through
/// [`transition_goal`], so the report has to be raised at the commit site to happen at all.
/// [`crate::ports::LanePorts::report_settled`] keys on the goal and its state, so calling it again for the
/// same settle writes nothing.
pub async fn after_settle(pool: &SqlitePool, rt: &SupervisorRuntime, goal_id: &str, to: RunState) {
    if !is_settled(to) {
        return;
    }
    if let Err(error) = crate::ports::ports()
        .report_settled(pool, rt, goal_id)
        .await {
        tracing::warn!(goal_id, %error, "could not report the settled goal to its origin");
    }
}

/// Holds a goal `degraded` with `detail` only while `run_id` is still the live run of the
/// started dispatch `request_id` and the goal is still `running`, checked and moved in one
/// write transaction so a settle or owner action committed meanwhile is never overwritten.
/// Returns whether the goal was held; nothing is written otherwise.
pub async fn hold_live_run(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    request_id: &str,
    run_id: &str,
    detail: &str,
) -> Result<bool, SupervisorError> {
    let mut tx = pool.begin_write().await?;
    let live: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT state, run_id FROM supervisor_dispatches WHERE request_id = ?")
            .bind(request_id)
            .fetch_optional(&mut *tx)
            .await?;
    let is_live = matches!(
        &live,
        Some((state, live_run)) if state == "started" && live_run.as_deref() == Some(run_id)
    );
    if !is_live {
        return Ok(false);
    }
    let goal = require_goal(&mut tx, goal_id).await?;
    if goal.run_state != RunState::Running {
        return Ok(false);
    }
    transition_goal_in(
        &mut tx,
        rt,
        goal_id,
        goal.revision,
        RunState::Running,
        RunState::Degraded,
        Some(detail),
    )
    .await?;
    tx.commit().await?;
    rt.changes().announce(goal_id);
    rt.poke_wakes();
    after_settle(pool, rt, goal_id, RunState::Degraded).await;
    Ok(true)
}

/// [`transition_goal`]'s checks and writes, inside the caller's transaction. Nothing is
/// written when it refuses.
pub async fn transition_goal_in(
    conn: &mut SqliteConnection,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
    expected_state: RunState,
    to: RunState,
    detail: Option<&str>,
) -> Result<SupervisorGoal, SupervisorError> {
    // Every goal settle or complete write is a supervisor side effect: re-checked here,
    // immediately before it, so a holder whose lease ran out leaves the goal as it was.
    require_holder(goal_id)?;
    if to == RunState::Dispatching {
        return Err(SupervisorError::Invalid(
            "a goal enters dispatching only by claiming its ready dispatch".into(),
        ));
    }
    let goal = require_goal(conn, goal_id).await?;
    check_revision(&goal, expected_revision)?;
    if goal.run_state != expected_state {
        return Err(SupervisorError::StateConflict {
            goal_id: goal_id.to_owned(),
            expected: expected_state,
            actual: goal.run_state,
        });
    }
    if !goal.run_state.can_transition_to(to) {
        return Err(SupervisorError::IllegalTransition {
            goal_id: goal_id.to_owned(),
            from: goal.run_state,
            to,
        });
    }
    // A terminal goal state is derived from the lane: the lane settles first, in this same
    // transaction, so migration 0067's trigger never sees a goal that outran its lane.
    if to.is_terminal() {
        settle_lane_for_goal(&mut *conn, &goal, to).await?;
    }
    if to == RunState::Running && !has_live_run(conn, goal_id).await? {
        return Err(SupervisorError::NoLiveRun {
            goal_id: goal_id.to_owned(),
        });
    }
    // Ready would allow a claim; from delivery_uncertain, verifying or waiting is only the
    // owner's `delivered` answer, which first records the uncertain dispatch settled.
    if to == RunState::Ready
        || (goal.run_state == RunState::DeliveryUncertain
            && matches!(
                to,
                RunState::Verifying | RunState::WaitingChildren | RunState::WaitingEvent
            ))
    {
        require_nothing_in_flight(conn, goal_id).await?;
    }
    let revision = if to.is_owner_hold() {
        goal.revision + 1
    } else {
        goal.revision
    };
    let now = now_rfc3339();
    let moved = sqlx::query(
        "UPDATE supervisor_goals SET run_state = ?, state_detail = ?, revision = ?, updated_at = ?
         WHERE goal_id = ? AND revision = ? AND run_state = ?",
    )
    .bind(to.as_str())
    .bind(detail)
    .bind(revision)
    .bind(&now)
    .bind(goal_id)
    .bind(expected_revision)
    .bind(expected_state.as_str())
    .execute(&mut *conn)
    .await?;
    if moved.rows_affected() != 1 {
        return Err(SupervisorError::RevisionConflict {
            goal_id: goal_id.to_owned(),
            expected: expected_revision,
            actual: goal.revision,
        });
    }
    if to.is_owner_hold() {
        sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'superseded', updated_at = ?
             WHERE goal_id = ? AND state = 'ready' AND goal_revision < ?",
        )
        .bind(&now)
        .bind(goal_id)
        .bind(revision)
        .execute(&mut *conn)
        .await?;
        revoke_claimed(conn, rt, goal_id).await?;
    }
    if to.is_terminal() {
        sqlx::query("DELETE FROM hub_meta WHERE key = ?")
            .bind(auto_retry_key(goal_id))
            .execute(&mut *conn)
            .await?;
    }
    if to == RunState::Cancelled {
        sqlx::query(
            "UPDATE supervisor_waits SET state = 'cancelled', resolved_at = ?
             WHERE goal_id = ? AND state = 'pending'",
        )
        .bind(&now)
        .bind(goal_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(SupervisorGoal {
        run_state: to,
        state_detail: detail.map(str::to_owned),
        revision,
        updated_at: now,
        ..goal
    })
}

/// Settles the lane a terminal goal needs, inside the caller's transaction, before the goal
/// itself moves ([`transition_goal_in`]).
///
/// `lanes.status` is the lifecycle authority (migration 0067): a goal may never be `completed`
/// or `cancelled` while its lane is open. `completed` needs a lane that ended done
/// (`verified_done`, or `closed`), `cancelled` needs a lane that ended badly (`failed`, or
/// `closed`); the goal path's own reason settles the lane, so the lane's history says why it
/// moved. A lane that already ended consistently is left alone.
pub async fn settle_lane_for_goal(
    conn: &mut SqliteConnection,
    goal: &SupervisorGoal,
    to: RunState,
) -> Result<(), SupervisorError> {
    use crate::lanes::state::{
        self as lane, LaneStatus, GOAL_CANCELLED_REASON, GOAL_CONVERGED_REASON,
    };

    let (target, reason) = match to {
        RunState::Completed => (LaneStatus::VerifiedDone, GOAL_CONVERGED_REASON),
        RunState::Cancelled => (LaneStatus::Failed, GOAL_CANCELLED_REASON),
        // Only a terminal state settles a lane; the caller checks that.
        _ => return Ok(()),
    };
    let stored = lane::status_of_in(&mut *conn, &goal.lane_key)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    let Some(status) = stored else {
        return Ok(());
    };
    let consistent = match to {
        RunState::Completed => {
            matches!(status, LaneStatus::VerifiedDone | LaneStatus::Closed)
        }
        RunState::Cancelled => matches!(status, LaneStatus::Failed | LaneStatus::Closed),
        _ => true,
    };
    if consistent {
        return Ok(());
    }
    if !status.can_transition_to(target, Some(reason)) {
        return Err(SupervisorError::Invalid(format!(
            "goal {} cannot be {to} while lane {} is {status}; the lane is the lifecycle authority",
            goal.goal_id, goal.lane_key
        )));
    }
    lane::transition_in(&mut *conn, &goal.lane_key, target, Some(reason))
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    Ok(())
}

/// Every goal, dispatch and receipt write is a supervisor side effect: the lease is asked
/// immediately before it, so a standby (or a holder whose lease ran out) writes nothing and
/// the row stays as it was for the holder. `subject` names the goal or dispatch held.
pub fn require_holder(subject: &str) -> Result<(), SupervisorError> {
    if crate::holder::is_holder_now() {
        return Ok(());
    }
    Err(SupervisorError::Standby {
        goal_id: subject.to_owned(),
    })
}

/// Records an owner correction: bumps the goal revision and supersedes every unsent intent
/// of an older revision, so a stale instruction is never sent. The caller enqueues the
/// corrected instruction with [`enqueue_dispatch`] at the new revision.
/// After commit it pokes its generation's wake scheduler ([`SupervisorRuntime::poke_wakes`]).
pub async fn revise_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
) -> Result<SupervisorGoal, SupervisorError> {
    let mut tx = pool.begin_write().await?;
    let goal = revise_goal_in(&mut tx, rt, goal_id, expected_revision).await?;
    tx.commit().await?;
    rt.changes().announce(goal_id);
    rt.poke_wakes();
    Ok(goal)
}

/// [`revise_goal`]'s checks and writes inside the caller's write transaction, so an owner
/// correction commits its contract, revision bump and corrected intent together. Every
/// owner correction goes through here, so this is the one place a claimed send of the goal
/// is revoked in the typing fence ([`revoke_claimed`]); the claimed row itself is left to the
/// dispatcher, whose pre-transmit check sees the moved revision and releases it untransmitted.
pub async fn revise_goal_in(
    conn: &mut SqliteConnection,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
) -> Result<SupervisorGoal, SupervisorError> {
    let goal = require_goal(conn, goal_id).await?;
    check_revision(&goal, expected_revision)?;
    check_open(&goal)?;
    let revision = goal.revision + 1;
    let now = now_rfc3339();
    let moved = sqlx::query(
        "UPDATE supervisor_goals SET revision = ?, updated_at = ? WHERE goal_id = ? AND revision = ?",
    )
    .bind(revision)
    .bind(&now)
    .bind(goal_id)
    .bind(expected_revision)
    .execute(&mut *conn)
    .await?;
    if moved.rows_affected() != 1 {
        return Err(SupervisorError::RevisionConflict {
            goal_id: goal_id.to_owned(),
            expected: expected_revision,
            actual: goal.revision,
        });
    }
    sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'superseded', updated_at = ?
         WHERE goal_id = ? AND state = 'ready' AND goal_revision < ?",
    )
    .bind(&now)
    .bind(goal_id)
    .bind(revision)
    .execute(&mut *conn)
    .await?;
    revoke_claimed(conn, rt, goal_id).await?;
    Ok(SupervisorGoal {
        revision,
        updated_at: now,
        ..goal
    })
}

/// An owner hold or correction landed while a dispatch of `goal_id` is claimed: that claim
/// may already be past its confirm call and waiting for the pane, so it is revoked in the
/// generation's typing fence ([`delivery::Revocations::check_before_typing`]) and nothing of it is typed.
pub async fn revoke_claimed(
    conn: &mut SqliteConnection,
    rt: &SupervisorRuntime,
    goal_id: &str,
) -> Result<(), SupervisorError> {
    let claimed: Vec<String> = sqlx::query_scalar(
        "SELECT request_id FROM supervisor_dispatches WHERE goal_id = ? AND state = 'claimed'",
    )
    .bind(goal_id)
    .fetch_all(&mut *conn)
    .await?;
    rt.revocations().revoke(claimed);
    Ok(())
}

/// Records the provider session of the binding's current generation (first launch). A
/// different session for the same generation is refused: rebinding needs
/// [`advance_generation`].
pub async fn attach_session(
    pool: &SqlitePool,
    goal_id: &str,
    generation: i64,
    provider_session_id: &str,
) -> Result<ExecutionBinding, SupervisorError> {
    require_id("provider session id", provider_session_id, MAX_ID_CHARS)?;
    let mut tx = pool.begin_write().await?;
    let binding = require_binding(&mut tx, goal_id).await?;
    check_generation(binding.generation, generation)?;
    match binding.provider_session_id.as_deref() {
        Some(existing) if existing == provider_session_id => return Ok(binding),
        Some(existing) => {
            return Err(SupervisorError::Invalid(format!(
                "generation {generation} of goal {goal_id} is bound to session {existing}"
            )))
        }
        None => {}
    }
    let now = now_rfc3339();
    sqlx::query(
        "UPDATE supervisor_execution_bindings SET provider_session_id = ?, updated_at = ?
         WHERE goal_id = ?",
    )
    .bind(provider_session_id)
    .bind(&now)
    .bind(goal_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ExecutionBinding {
        provider_session_id: Some(provider_session_id.to_owned()),
        updated_at: now,
        ..binding
    })
}

/// Fences the binding's current generation and starts the next one, optionally on a new
/// provider session. Receipts of the old generation are refused from now on; unsent intents
/// move to the new generation because they were never transmitted.
pub async fn advance_generation(
    pool: &SqlitePool,
    goal_id: &str,
    expected_generation: i64,
    provider_session_id: Option<&str>,
) -> Result<ExecutionBinding, SupervisorError> {
    if let Some(session) = provider_session_id {
        require_id("provider session id", session, MAX_ID_CHARS)?;
    }
    let mut tx = pool.begin_write().await?;
    let binding = require_binding(&mut tx, goal_id).await?;
    check_generation(binding.generation, expected_generation)?;
    let generation = binding.generation + 1;
    let now = now_rfc3339();
    sqlx::query(
        "UPDATE supervisor_execution_bindings SET generation = ?, provider_session_id = ?,
                run_id = NULL, updated_at = ?
         WHERE goal_id = ?",
    )
    .bind(generation)
    .bind(provider_session_id)
    .bind(&now)
    .bind(goal_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE supervisor_dispatches SET generation = ?, updated_at = ?
         WHERE goal_id = ? AND state = 'ready'",
    )
    .bind(generation)
    .bind(&now)
    .bind(goal_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ExecutionBinding {
        provider_session_id: provider_session_id.map(str::to_owned),
        run_id: None,
        generation,
        updated_at: now,
        ..binding
    })
}

/// True when the supervisor owns the lane: a supervisor goal's own lane, whose worker is
/// started only by the hub's supervisor dispatcher and whose requirements, mode and budget
/// change only through the supervisor (which bumps the goal revision), or a legacy lane an
/// admitted `adopt:<lane>` request took over, whose work continues in the adopting goal.
/// Neither is driven or changed through the legacy lane APIs.
pub async fn supervisor_owns_lane(pool: &SqlitePool, lane_key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_goals WHERE lane_key = ?)
             OR EXISTS(SELECT 1 FROM supervisor_requests WHERE source_message_id = ?)",
    )
    .bind(lane_key)
    .bind(format!("{ADOPT_MESSAGE_PREFIX}{lane_key}"))
    .fetch_one(pool)
    .await
}

/// The legacy lane-goal fence of the desktop and daemon path (`supervisor_goal`): a legacy
/// action that changes a lane the supervisor owns ([`supervisor_owns_lane`]) is refused with
/// `SUPERVISOR_OWNED`. `mutates` is false only for a read (show), which is always allowed.
pub async fn refuse_legacy_goal_action(
    pool: &SqlitePool,
    lane_key: &str,
    mutates: bool,
) -> Result<(), SupervisorError> {
    if mutates && supervisor_owns_lane(pool, lane_key).await? {
        return Err(SupervisorError::SupervisorOwned {
            lane_key: lane_key.to_owned(),
        });
    }
    Ok(())
}

/// Attaches a pane the legacy lane runner launched, in one statement that refuses a lane the
/// supervisor owns ([`supervisor_owns_lane`]): false when it was refused and nothing changed.
/// An adoption checks the lane's pane under its write lock, and this checks the adoption row
/// in the same write, so exactly one of a racing adoption and legacy launch commits.
pub async fn attach_legacy_pane(
    pool: &SqlitePool,
    lane_key: &str,
    session_id: &str,
) -> Result<bool, sqlx::Error> {
    let attached = sqlx::query(
        "UPDATE lanes SET omo_thread_id = ?, updated_at = ? WHERE key = ?
           AND NOT EXISTS(SELECT 1 FROM supervisor_goals WHERE lane_key = ?)
           AND NOT EXISTS(SELECT 1 FROM supervisor_requests WHERE source_message_id = ?)",
    )
    .bind(session_id)
    .bind(now_rfc3339())
    .bind(lane_key)
    .bind(lane_key)
    .bind(format!("{ADOPT_MESSAGE_PREFIX}{lane_key}"))
    .execute(pool)
    .await?;
    Ok(attached.rows_affected() == 1)
}

/// The operations a goal was granted at admission, read from
/// `supervisor_goals.operation_grant`. `NOT_FOUND` for an unknown goal, `INVALID_REQUEST` for
/// a grant that does not parse.
pub async fn goal_grant(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Vec<OperationClass>, SupervisorError> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT operation_grant FROM supervisor_goals WHERE goal_id = ?")
            .bind(goal_id)
            .fetch_optional(pool)
            .await?;
    let Some(stored) = stored else {
        return Err(SupervisorError::NotFound {
            kind: "goal",
            id: goal_id.to_owned(),
        });
    };
    serde_json::from_str(&stored).map_err(|error| {
        SupervisorError::Invalid(format!(
            "goal {goal_id} has an unreadable operation grant: {error}"
        ))
    })
}

/// Whether `state` is a settle the owner must hear about.
pub fn is_settled(state: RunState) -> bool {
    matches!(
        state,
        RunState::Completed | RunState::Degraded | RunState::AwaitingOwner
    )
}
