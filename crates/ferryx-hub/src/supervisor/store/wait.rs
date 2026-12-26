use crate::supervisor::*;

pub(in crate::supervisor) type WaitRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
);

pub(in crate::supervisor) const WAIT_COLUMNS: &str =
    "wait_id, supervisor_id, goal_id, kind, child_goal_id, event_key, state, created_at, resolved_at";

pub(in crate::supervisor) fn wait_from_row(row: WaitRow) -> Result<Wait, SupervisorError> {
    let (
        wait_id,
        supervisor_id,
        goal_id,
        kind,
        child_goal_id,
        event_key,
        state,
        created_at,
        resolved_at,
    ) = row;
    Ok(Wait {
        wait_id,
        supervisor_id,
        goal_id,
        kind: kind.parse()?,
        child_goal_id,
        event_key,
        state: state.parse()?,
        created_at,
        resolved_at,
    })
}

/// True when `child_id` already reaches `goal_id` through pending child waits.
pub(in crate::supervisor) const WAIT_CYCLE_SQL: &str = "WITH RECURSIVE reach(goal_id) AS (
        SELECT child_goal_id FROM supervisor_waits
         WHERE goal_id = ? AND state = 'pending' AND child_goal_id IS NOT NULL
        UNION
        SELECT w.child_goal_id FROM supervisor_waits w JOIN reach r ON w.goal_id = r.goal_id
         WHERE w.state = 'pending' AND w.child_goal_id IS NOT NULL
    )
    SELECT EXISTS(SELECT 1 FROM reach WHERE goal_id = ?)";

/// Makes `goal_id` wait on a child goal or a named external event. Self-waits, links to
/// another owner's goal and dependency cycles are refused before commit.
pub async fn add_wait(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    target: &WaitTarget,
) -> Result<Wait, SupervisorError> {
    add_wait_at(pool, rt, goal_id, target, None).await
}

/// [`add_wait`] with an optional compare-and-set on the goal revision inside the same write
/// transaction (`REVISION_CONFLICT` writes nothing). The revision is not bumped: a new wait
/// does not invalidate the goal's instruction, and a bump would strand its unsent intent
/// (claims only match the intent's own revision).
pub async fn add_wait_at(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    target: &WaitTarget,
    expected_revision: Option<i64>,
) -> Result<Wait, SupervisorError> {
    if let WaitTarget::ExternalEvent(key) = target {
        require_id("event key", key, MAX_ID_CHARS)?;
    }
    if matches!(target, WaitTarget::ChildGoal(child_id) if child_id == goal_id) {
        return Err(SupervisorError::SelfWait(goal_id.to_owned()));
    }
    let mut tx = pool.begin_write().await?;
    let goal = require_goal(&mut tx, goal_id).await?;
    if let Some(expected) = expected_revision {
        check_revision(&goal, expected)?;
    }
    check_open(&goal)?;
    let (kind, child_goal_id, event_key) = match target {
        WaitTarget::ChildGoal(child_id) => {
            let child = require_goal(&mut tx, child_id).await?;
            if child.supervisor_id != goal.supervisor_id
                || child.owner_principal != goal.owner_principal
            {
                return Err(SupervisorError::CrossOwner(format!("goal {child_id}")));
            }
            let cycle: bool = sqlx::query_scalar(WAIT_CYCLE_SQL)
                .bind(child_id)
                .bind(goal_id)
                .fetch_one(&mut *tx)
                .await?;
            if cycle {
                return Err(SupervisorError::WaitCycle {
                    goal: goal_id.to_owned(),
                    child: child_id.clone(),
                });
            }
            (WaitKind::ChildGoal, Some(child_id.clone()), None)
        }
        WaitTarget::ExternalEvent(key) => (WaitKind::ExternalEvent, None, Some(key.clone())),
    };
    let wait = insert_wait(
        &mut tx,
        &goal.supervisor_id,
        goal_id,
        kind,
        child_goal_id,
        event_key,
    )
    .await?;
    tx.commit().await?;
    rt.changes().announce(goal_id);
    Ok(wait)
}

/// Writes one pending wait inside the caller's transaction. The caller has checked ownership
/// and cycles.
pub(in crate::supervisor) async fn insert_wait(
    conn: &mut SqliteConnection,
    supervisor_id: &str,
    goal_id: &str,
    kind: WaitKind,
    child_goal_id: Option<String>,
    event_key: Option<String>,
) -> Result<Wait, SupervisorError> {
    let wait_id = Uuid::new_v4().to_string();
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO supervisor_waits(wait_id, supervisor_id, goal_id, kind, child_goal_id,
                event_key, state, created_at)
         VALUES(?,?,?,?,?,?,'pending',?)",
    )
    .bind(&wait_id)
    .bind(supervisor_id)
    .bind(goal_id)
    .bind(kind.as_str())
    .bind(child_goal_id.as_deref())
    .bind(event_key.as_deref())
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    Ok(Wait {
        wait_id,
        supervisor_id: supervisor_id.to_owned(),
        goal_id: goal_id.to_owned(),
        kind,
        child_goal_id,
        event_key,
        state: WaitState::Pending,
        created_at: now,
        resolved_at: None,
    })
}

/// Every wait of a goal, oldest first.
pub async fn waits_of(pool: &SqlitePool, goal_id: &str) -> Result<Vec<Wait>, SupervisorError> {
    let sql =
        format!("SELECT {WAIT_COLUMNS} FROM supervisor_waits WHERE goal_id = ? ORDER BY rowid");
    let rows: Vec<WaitRow> = sqlx::query_as(&sql).bind(goal_id).fetch_all(pool).await?;
    rows.into_iter().map(wait_from_row).collect()
}

/// Records one event for a wait, once per (wait, event). A satisfying or failing event
/// resolves a pending wait and, in the same transaction, persists the wake: a failure always
/// wakes the goal (it is not success), a satisfaction only once no other wait is pending.
pub async fn record_wait_event(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    wait_id: &str,
    event_id: &str,
    outcome: WaitOutcome,
    evidence: &[String],
) -> Result<WaitEventReceipt, SupervisorError> {
    require_id("event id", event_id, MAX_ID_CHARS)?;
    let evidence_json = serde_json::to_string(evidence)
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    let mut tx = pool.begin_write().await?;
    let sql = format!("SELECT {WAIT_COLUMNS} FROM supervisor_waits WHERE wait_id = ?");
    let row: Option<WaitRow> = sqlx::query_as(&sql)
        .bind(wait_id)
        .fetch_optional(&mut *tx)
        .await?;
    let mut wait =
        row.map(wait_from_row)
            .transpose()?
            .ok_or_else(|| SupervisorError::NotFound {
                kind: "wait",
                id: wait_id.to_owned(),
            })?;
    let now = now_rfc3339();
    let inserted = sqlx::query(
        "INSERT INTO supervisor_wait_events(wait_id, event_id, outcome, evidence_json, received_at)
         VALUES(?,?,?,?,?) ON CONFLICT(wait_id, event_id) DO NOTHING",
    )
    .bind(wait_id)
    .bind(event_id)
    .bind(outcome.as_str())
    .bind(&evidence_json)
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    let resolution = match outcome {
        WaitOutcome::Progress => None,
        WaitOutcome::Satisfied => Some((WaitState::Satisfied, WakeCause::DependencyReady)),
        WaitOutcome::Failed => Some((WaitState::Failed, WakeCause::DependencyFailed)),
    };
    let Some((state, cause)) = resolution.filter(|_| inserted && wait.state == WaitState::Pending)
    else {
        tx.commit().await?;
        return Ok(WaitEventReceipt {
            inserted,
            wait,
            wake: None,
        });
    };
    sqlx::query("UPDATE supervisor_waits SET state = ?, resolved_at = ? WHERE wait_id = ?")
        .bind(state.as_str())
        .bind(&now)
        .bind(wait_id)
        .execute(&mut *tx)
        .await?;
    wait.state = state;
    wait.resolved_at = Some(now.clone());
    let others_pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_waits WHERE goal_id = ? AND state = 'pending')",
    )
    .bind(&wait.goal_id)
    .fetch_one(&mut *tx)
    .await?;
    let wake = if cause == WakeCause::DependencyFailed || !others_pending {
        let goal = require_goal(&mut tx, &wait.goal_id).await?;
        let generation = require_binding(&mut tx, &wait.goal_id).await?.generation;
        let wake_event = format!("{wait_id}/{event_id}");
        Some(insert_wake(&mut tx, &goal, generation, cause, &wake_event, &now).await?)
    } else {
        None
    };
    tx.commit().await?;
    rt.changes().announce(&wait.goal_id);
    if wake.is_some() {
        rt.poke_wakes();
    }
    Ok(WaitEventReceipt {
        inserted,
        wait,
        wake,
    })
}
