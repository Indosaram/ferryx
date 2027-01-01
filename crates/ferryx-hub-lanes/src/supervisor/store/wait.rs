use ferryx_hub_work::{BlockRef, Command, Dependency};

use super::*;

pub type WaitRow = (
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

pub const WAIT_COLUMNS: &str =
    "wait_id, supervisor_id, goal_id, kind, child_goal_id, event_key, state, created_at, resolved_at";

pub fn wait_from_row(row: WaitRow) -> Result<Wait, SupervisorError> {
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
/// transaction (`REVISION_CONFLICT` writes nothing). The wait is a `child_goal` or
/// `external_event` block of the goal; a child that already ended settles it in the same commit.
pub async fn add_wait_at(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    target: &WaitTarget,
    expected_revision: Option<i64>,
) -> Result<Wait, SupervisorError> {
    let dependency = match target {
        WaitTarget::ChildGoal(child_id) => Dependency::Child(child_id.clone()),
        WaitTarget::ExternalEvent(key) => {
            require_id("event key", key, MAX_ID_CHARS)?;
            Dependency::Event(key.clone())
        }
    };
    let mut tx = pool.begin_write().await?;
    let goal = require_goal(&mut tx, goal_id).await?;
    if let Some(expected) = expected_revision {
        check_revision(&goal, expected)?;
    }
    check_open(&goal)?;
    let (child, event) = match &dependency {
        Dependency::Child(child) => (Some(child.clone()), None),
        Dependency::Event(key) => (None, Some(key.clone())),
    };
    let command = Command::OpenBlock {
        kind: dependency.block_kind(),
        reference: Some(BlockRef::Dependency(dependency)),
    };
    let applied = apply_work_in(&mut tx, rt, goal_id, command, None).await?;
    let sql = format!(
        "SELECT {WAIT_COLUMNS} FROM supervisor_waits
          WHERE goal_id = ? AND child_goal_id IS ? AND event_key IS ?
          ORDER BY rowid DESC LIMIT 1"
    );
    let row: WaitRow = sqlx::query_as(&sql)
        .bind(goal_id)
        .bind(child)
        .bind(event)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    announce_work(rt, &applied);
    wait_from_row(row)
}

/// Writes one pending wait inside the caller's transaction. The caller has checked ownership
/// and cycles.
pub async fn insert_wait(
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

/// Records one event for a wait, once per (wait, event). A satisfying or failing event ends the
/// dependency of its goal in the same transaction: the block closes and, on a failure, the goal
/// waits for the owner.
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
    let wait = row
        .map(wait_from_row)
        .transpose()?
        .ok_or_else(|| SupervisorError::NotFound {
            kind: "wait",
            id: wait_id.to_owned(),
        })?;
    let inserted = sqlx::query(
        "INSERT INTO supervisor_wait_events(wait_id, event_id, outcome, evidence_json, received_at)
         VALUES(?,?,?,?,?) ON CONFLICT(wait_id, event_id) DO NOTHING",
    )
    .bind(wait_id)
    .bind(event_id)
    .bind(outcome.as_str())
    .bind(&evidence_json)
    .bind(now_rfc3339())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    let failed = match outcome {
        WaitOutcome::Progress => None,
        WaitOutcome::Satisfied => Some(false),
        WaitOutcome::Failed => Some(true),
    };
    let dependency = wait
        .child_goal_id
        .clone()
        .map(Dependency::Child)
        .or_else(|| wait.event_key.clone().map(Dependency::Event));
    let ends = failed
        .filter(|_| inserted && wait.state == WaitState::Pending)
        .zip(dependency);
    let Some((failed, dependency)) = ends else {
        tx.commit().await?;
        return Ok(WaitEventReceipt { inserted, wait });
    };
    let command = Command::DependencyEnded { dependency, failed };
    let applied = apply_work_in(&mut tx, rt, &wait.goal_id, command, None).await?;
    let row: WaitRow = sqlx::query_as(&sql)
        .bind(wait_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    announce_work(rt, &applied);
    Ok(WaitEventReceipt {
        inserted,
        wait: wait_from_row(row)?,
    })
}
