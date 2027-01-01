//! Run, usage and wait rows.

use ferryx_hub_core::supervisor::require_id;
use ferryx_hub_core::supervisor::SupervisorError;
use ferryx_hub_core::supervisor::MAX_ID_CHARS;
use sqlx::SqliteConnection;
use uuid::Uuid;

use super::super::codec::{self, int};
use super::super::StoreError;
use crate::{Dependency, RequestId, RunEnd, Wait};

pub(super) async fn open_run(
    conn: &mut SqliteConnection,
    goal: &str,
    (run_id, harness_id, account_id, attempt): (&str, &str, &str, u32),
    at: &str,
) -> Result<(), StoreError> {
    drop_choice(conn, goal, Some(run_id)).await?;
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id,
                account_id, state, created_at) VALUES(?,?,?,?,?,'queued',?)",
    )
    .bind(run_id)
    .bind(goal)
    .bind(attempt)
    .bind(harness_id)
    .bind(account_id)
    .bind(at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Removes a queued row that no attempt names: it only records the harness and account chosen
/// for the next run. The claim that opens `opening` consumes it, under that id or a new one, and
/// finished work has no next run.
pub(super) async fn drop_choice(
    conn: &mut SqliteConnection,
    goal: &str,
    opening: Option<&str>,
) -> Result<(), StoreError> {
    sqlx::query(
        "DELETE FROM supervisor_goal_runs
          WHERE goal_id = ?1 AND state = 'queued' AND instr(run_id, 'review:') <> 1
            AND (run_id = ?2 OR run_id NOT IN
                 (SELECT run_id FROM supervisor_dispatches
                   WHERE goal_id = ?1 AND run_id IS NOT NULL))",
    )
    .bind(goal)
    .bind(opening)
    .execute(conn)
    .await?;
    Ok(())
}

/// The run's row, the binding's live run and, after a success, the response the check reads.
pub(super) async fn end_run(
    conn: &mut SqliteConnection,
    goal_id: &str,
    run_id: &str,
    end: &RunEnd,
    at: &str,
) -> Result<(), StoreError> {
    let (state, failure) = end.row();
    let failure = failure.map(|failure| {
        if failure.text.is_empty() {
            failure.code
        } else {
            format!("{}: {}", failure.code, failure.text)
        }
    });
    sqlx::query(
        "UPDATE supervisor_goal_runs SET state = ?, failure = ?, ended_at = ?, target_run = NULL
          WHERE run_id = ?",
    )
    .bind(state.as_str())
    .bind(failure)
    .bind(at)
    .bind(run_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE supervisor_execution_bindings SET run_id = NULL, updated_at = ?
          WHERE goal_id = ? AND run_id = ?",
    )
    .bind(at)
    .bind(goal_id)
    .bind(run_id)
    .execute(&mut *conn)
    .await?;
    if let RunEnd::Succeeded {
        response: Some(response),
    } = end
    {
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(format!("run_response:{goal_id}"))
        .bind(response)
        .execute(conn)
        .await?;
    }
    Ok(())
}

pub(super) async fn record_usage(
    conn: &mut SqliteConnection,
    goal: &str,
    request: RequestId,
    tokens: Option<u64>,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO supervisor_run_usage(run_id, tokens, updated_at)
         SELECT run_id, ?, ? FROM supervisor_dispatches
          WHERE request_id = ? AND run_id IS NOT NULL
         ON CONFLICT(run_id) DO UPDATE SET
            tokens = max(coalesce(tokens, excluded.tokens), coalesce(excluded.tokens, tokens)),
            updated_at = excluded.updated_at",
    )
    .bind(tokens.map(int))
    .bind(at)
    .bind(codec::request_id(goal, request))
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn record_delivery(
    conn: &mut SqliteConnection,
    goal: &str,
    delivery: Option<(&str, &str)>,
    at: &str,
) -> Result<(), StoreError> {
    if let Some((mode, head)) = delivery {
        sqlx::query(
            "INSERT INTO supervisor_deliveries(goal_id, mode, state, head, created_at,
                    updated_at) VALUES(?, ?, 'pending', ?, ?, ?)
             ON CONFLICT(goal_id) DO NOTHING",
        )
        .bind(goal)
        .bind(mode)
        .bind(head)
        .bind(at)
        .bind(at)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// Why `goal_id` cannot wait for the goal `child`, if it cannot.
pub(in crate::store) async fn child_refusal(
    conn: &mut SqliteConnection,
    goal_id: &str,
    child: &str,
) -> Result<Option<SupervisorError>, StoreError> {
    if child == goal_id {
        return Ok(Some(SupervisorError::SelfWait(goal_id.to_owned())));
    }
    let same_owner: Option<bool> = sqlx::query_scalar(
        "SELECT c.supervisor_id = g.supervisor_id AND c.owner_principal = g.owner_principal
           FROM supervisor_goals c, supervisor_goals g
          WHERE c.goal_id = ? AND g.goal_id = ?",
    )
    .bind(child)
    .bind(goal_id)
    .fetch_optional(&mut *conn)
    .await?;
    match same_owner {
        None => {
            return Ok(Some(SupervisorError::NotFound {
                kind: "goal",
                id: child.to_owned(),
            }))
        }
        Some(false) => return Ok(Some(SupervisorError::CrossOwner(format!("goal {child}")))),
        Some(true) => {}
    }
    let cycle: bool = sqlx::query_scalar(
        "WITH RECURSIVE reach(goal_id) AS (
            SELECT child_goal_id FROM supervisor_waits
             WHERE goal_id = ? AND state = 'pending' AND child_goal_id IS NOT NULL
            UNION
            SELECT w.child_goal_id FROM supervisor_waits w JOIN reach r ON w.goal_id = r.goal_id
             WHERE w.state = 'pending' AND w.child_goal_id IS NOT NULL
        )
        SELECT EXISTS(SELECT 1 FROM reach WHERE goal_id = ?)",
    )
    .bind(child)
    .bind(goal_id)
    .fetch_one(&mut *conn)
    .await?;
    if cycle {
        return Ok(Some(SupervisorError::WaitCycle {
            goal: goal_id.to_owned(),
            child: child.to_owned(),
        }));
    }
    Ok(None)
}

/// Refuses a wait on itself, on another owner's goal and one that would close a cycle.
pub(super) async fn open_wait(
    conn: &mut SqliteConnection,
    goal_id: &str,
    wait: &Wait,
    at: &str,
) -> Result<(), StoreError> {
    let (kind, child, event) = match &wait.dependency {
        Dependency::Child(child) => ("child_goal", Some(child.as_str()), None),
        Dependency::Event(key) => ("external_event", None, Some(key.as_str())),
    };
    if let Some(key) = event {
        require_id("event key", key, MAX_ID_CHARS)?;
    }
    if let Some(child) = child {
        if let Some(refusal) = child_refusal(conn, goal_id, child).await? {
            return Err(refusal.into());
        }
    }
    sqlx::query(
        "INSERT INTO supervisor_waits(rowid, wait_id, supervisor_id, goal_id, kind,
                child_goal_id, event_key, state, created_at)
         SELECT ?, ?, supervisor_id, goal_id, ?, ?, ?, 'pending', ?
           FROM supervisor_goals WHERE goal_id = ?",
    )
    .bind(int(wait.id))
    .bind(Uuid::new_v4().to_string())
    .bind(kind)
    .bind(child)
    .bind(event)
    .bind(at)
    .bind(goal_id)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn end_wait(
    conn: &mut SqliteConnection,
    id: u64,
    state: &str,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE supervisor_waits SET state = ?, resolved_at = ? WHERE rowid = ?")
        .bind(state)
        .bind(at)
        .bind(int(id))
        .execute(conn)
        .await?;
    Ok(())
}
