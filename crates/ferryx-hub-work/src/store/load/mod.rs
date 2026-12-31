//! The work as the tables hold it.

mod delivery;

use ferryx_hub_core::supervisor::SupervisorError;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};

use self::delivery::{binding, dispatches, run};
use super::codec::{self, count, uint};
use super::StoreError;
use crate::{
    project_lane_status, Block, CloseIntent, Dependency, Evidence, Lane, LaneClaim, RequestId,
    Wait, Work,
};

/// Loads one goal. Inside a write transaction nothing can move under it.
///
/// # Errors
/// `NOT_FOUND` for an unknown goal, and unreadable rows.
pub async fn load(conn: &mut SqliteConnection, goal_id: &str) -> Result<Work, StoreError> {
    let goal = sqlx::query(
        "SELECT g.lane_key, g.phase, g.revision, g.request_revision, g.attempt_revision,
                g.observed, g.refusals, g.setup_retries, g.phase_deadline_ms,
                g.retry_not_before_ms, g.evidence_id, g.evidence_revision,
                b.generation, b.provider_session_id, l.turns_used, l.turn_limit
           FROM supervisor_goals g
           JOIN lane_goal l ON l.lane_key = g.lane_key
           LEFT JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id
          WHERE g.goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| SupervisorError::NotFound {
        kind: "goal",
        id: goal_id.to_owned(),
    })?;
    let mut work = Work::new(goal_id);
    work.phase = codec::phase(goal.try_get("phase")?)?;
    work.revision = uint(goal.try_get("revision")?)?;
    work.request_revision = uint(goal.try_get("request_revision")?)?;
    work.attempt_revision = uint(
        goal.try_get::<Option<i64>, _>("attempt_revision")?
            .unwrap_or(0),
    )?;
    work.generation = uint(goal.try_get::<Option<i64>, _>("generation")?.unwrap_or(1))?;
    work.refusals = count(goal.try_get("refusals")?)?;
    work.setup_retries = count(goal.try_get("setup_retries")?)?;
    work.rework = count(goal.try_get("turns_used")?)?;
    work.max_rework = count(goal.try_get("turn_limit")?)?;
    work.phase_deadline_ms = goal.try_get("phase_deadline_ms")?;
    work.retry_not_before_ms = goal.try_get("retry_not_before_ms")?;
    if let (Some(id), Some(revision)) = (
        goal.try_get::<Option<String>, _>("evidence_id")?,
        goal.try_get::<Option<i64>, _>("evidence_revision")?,
    ) {
        work.evidence = Some(Evidence {
            id,
            request_revision: uint(revision)?,
        });
    }
    if let Some(session) = goal.try_get::<Option<String>, _>("provider_session_id")? {
        work.binding = binding(conn, goal_id, session, goal.try_get("observed")?).await?;
    }
    parts(conn, &mut work).await?;
    blocks(conn, &mut work).await?;
    dispatches(conn, &mut work).await?;
    run(conn, &mut work).await?;
    waits(conn, &mut work).await?;
    lane(conn, goal.try_get("lane_key")?, &mut work).await?;
    Ok(work)
}

pub(super) fn request(row: &SqliteRow) -> Result<RequestId, StoreError> {
    Ok(RequestId {
        revision: uint(row.try_get("goal_revision")?)?,
        ordinal: count(row.try_get("ordinal")?)?,
    })
}

async fn parts(conn: &mut SqliteConnection, work: &mut Work) -> Result<(), StoreError> {
    work.parent = sqlx::query_scalar(
        "SELECT parent_goal_id FROM supervisor_goal_parts WHERE child_goal_id = ?",
    )
    .bind(&work.goal_id)
    .fetch_optional(&mut *conn)
    .await?;
    work.parts = sqlx::query_scalar(
        "SELECT p.child_goal_id FROM supervisor_goal_parts p
           JOIN supervisor_goals g ON g.goal_id = p.child_goal_id
          WHERE p.parent_goal_id = ? AND g.phase NOT IN ('done','cancelled')
          ORDER BY p.position, p.child_goal_id",
    )
    .bind(&work.goal_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(())
}

/// The open blocks, oldest first.
pub(super) async fn blocks(conn: &mut SqliteConnection, work: &mut Work) -> Result<(), StoreError> {
    let rows = sqlx::query(
        "SELECT b.block_id, b.kind, b.ref, b.opened_at_ms, b.escalate_at_ms, b.notice_key,
                (SELECT o.created_at_ms FROM work_outbox o
                  WHERE o.goal_id = b.goal_id
                    AND o.notice_key LIKE '%:' || b.block_id || ':late') AS late_at,
                EXISTS(SELECT 1 FROM work_outbox o
                  WHERE o.goal_id = b.goal_id
                    AND o.notice_key LIKE '%:' || b.block_id || ':reminder') AS reminded
           FROM work_blocks b
          WHERE b.goal_id = ? AND b.closed_at_ms IS NULL
          ORDER BY b.block_id",
    )
    .bind(&work.goal_id)
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let kind = codec::kind(row.try_get("kind")?)?;
        let opened_at_ms = row.try_get("opened_at_ms")?;
        let late_at: Option<i64> = row.try_get("late_at")?;
        work.blocks.push(Block {
            id: uint(row.try_get("block_id")?)?,
            kind,
            reference: row
                .try_get::<Option<String>, _>("ref")?
                .and_then(|text| codec::parse_reference(&work.goal_id, kind, text)),
            opened_at_ms,
            escalate_at_ms: row.try_get("escalate_at_ms")?,
            told_at_ms: if kind.is_owner_notified() {
                Some(opened_at_ms)
            } else {
                late_at
            },
            reminded: row.try_get("reminded")?,
            notice_key: row.try_get("notice_key")?,
        });
    }
    work.next_block_id = uint(
        sqlx::query_scalar(
            "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name = 'work_blocks'), 0) + 1",
        )
        .fetch_one(&mut *conn)
        .await?,
    )?;
    Ok(())
}

async fn waits(conn: &mut SqliteConnection, work: &mut Work) -> Result<(), StoreError> {
    let rows: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT rowid, child_goal_id, event_key FROM supervisor_waits
          WHERE goal_id = ? AND state = 'pending' ORDER BY rowid",
    )
    .bind(&work.goal_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, child, event) in rows {
        let dependency = child
            .map(Dependency::Child)
            .or(event.map(Dependency::Event));
        if let Some(dependency) = dependency {
            work.waits.push(Wait {
                id: uint(id)?,
                dependency,
            });
        }
    }
    work.next_wait_id = uint(
        sqlx::query_scalar("SELECT coalesce(max(rowid), 0) + 1 FROM supervisor_waits")
            .fetch_one(&mut *conn)
            .await?,
    )?;
    Ok(())
}

async fn lane(
    conn: &mut SqliteConnection,
    lane_key: &str,
    work: &mut Work,
) -> Result<(), StoreError> {
    let row = sqlx::query(
        "SELECT status, claim_evidence, claim_at, claim_objection_until, close_intent_json
           FROM lanes WHERE key = ?",
    )
    .bind(lane_key)
    .fetch_one(&mut *conn)
    .await?;
    let claim = match (
        row.try_get::<Option<String>, _>("claim_evidence")?,
        row.try_get::<Option<String>, _>("claim_at")?,
        row.try_get::<Option<String>, _>("claim_objection_until")?,
    ) {
        (Some(evidence_id), Some(at), Some(until)) => Some(LaneClaim {
            evidence_id,
            claimed_at_ms: codec::millis(&at)?,
            objection_until_ms: codec::millis(&until)?,
        }),
        _ => None,
    };
    let close = row
        .try_get::<Option<String>, _>("close_intent_json")?
        .map(|text| close_intent(&text))
        .transpose()?;
    // A lane closed on purpose, or left in a status work never gives, shows what the work is.
    let status = codec::lane(row.try_get("status")?)
        .unwrap_or_else(|| project_lane_status(work.phase, &work.blocks, work.ever_sent));
    work.lane = Lane {
        status,
        claim,
        close,
    };
    Ok(())
}

fn close_intent(text: &str) -> Result<CloseIntent, SupervisorError> {
    let damaged = || SupervisorError::Storage(format!("unreadable close intent {text}"));
    let intent: serde_json::Value = serde_json::from_str(text).map_err(|_| damaged())?;
    let field = |name: &str| intent.get(name).and_then(serde_json::Value::as_str);
    Ok(CloseIntent {
        evidence_id: field("evidence").ok_or_else(damaged)?.to_owned(),
        close_at_ms: codec::millis(field("close_at").ok_or_else(damaged)?)?,
    })
}
