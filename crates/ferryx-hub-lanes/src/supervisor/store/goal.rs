use super::*;

pub const GOAL_COLUMNS: &str = "goal_id, supervisor_id, project_id, lane_key, owner_principal, \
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

pub fn goal_from_row(row: GoalRow) -> Result<SupervisorGoal, SupervisorError> {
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

pub fn binding_from_row(row: BindingRow) -> Result<ExecutionBinding, SupervisorError> {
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
        .await
    {
        tracing::warn!(goal_id, %error, "could not report the settled goal to its origin");
    }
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
/// different session for the same generation is refused.
pub async fn attach_session(
    pool: &SqlitePool,
    goal_id: &str,
    generation: i64,
    provider_session_id: &str,
) -> Result<ExecutionBinding, SupervisorError> {
    let mut tx = pool.begin_write().await?;
    let binding = attach_session_in(&mut tx, goal_id, generation, provider_session_id).await?;
    tx.commit().await?;
    Ok(binding)
}

/// [`attach_session`] inside the caller's write transaction.
pub async fn attach_session_in(
    conn: &mut SqliteConnection,
    goal_id: &str,
    generation: i64,
    provider_session_id: &str,
) -> Result<ExecutionBinding, SupervisorError> {
    require_id("provider session id", provider_session_id, MAX_ID_CHARS)?;
    let binding = require_binding(conn, goal_id).await?;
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
    .execute(&mut *conn)
    .await?;
    Ok(ExecutionBinding {
        provider_session_id: Some(provider_session_id.to_owned()),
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
