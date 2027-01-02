//! The goal row and the rows that belong to it alone: binding, blocks and notices.

use sqlx::SqliteConnection;

use super::super::codec::{self, int};
use super::super::StoreError;
use crate::{
    project_run_state, Binding, Block, BlockKind, BlockRef, Evidence, Notice, Phase, Work,
};

/// Stamps a goal a command changed.
pub(in crate::store) async fn touched(
    conn: &mut SqliteConnection,
    goal_id: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let at = codec::stamp(now_ms)?;
    goal_column(conn, goal_id, "updated_at = ?", at).await
}

pub(super) async fn goal_column<T>(
    conn: &mut SqliteConnection,
    goal_id: &str,
    assignment: &str,
    value: T,
) -> Result<(), StoreError>
where
    T: for<'q> sqlx::Encode<'q, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send,
{
    let sql = format!("UPDATE supervisor_goals SET {assignment} WHERE goal_id = ?");
    sqlx::query(&sql)
        .bind(value)
        .bind(goal_id)
        .execute(conn)
        .await?;
    Ok(())
}

pub(super) async fn counters(
    conn: &mut SqliteConnection,
    goal: &str,
    (refusals, rework, setup_retries): (u32, u32, u32),
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE supervisor_goals SET refusals = ?, setup_retries = ? WHERE goal_id = ?")
        .bind(refusals)
        .bind(setup_retries)
        .bind(goal)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE lane_goal SET turns_used = ?, updated_at = ?
          WHERE lane_key = (SELECT lane_key FROM supervisor_goals WHERE goal_id = ?)",
    )
    .bind(rework)
    .bind(at)
    .bind(goal)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn evidence_of(
    conn: &mut SqliteConnection,
    goal: &str,
    evidence: &Evidence,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goals SET evidence_id = ?, evidence_revision = ?
          WHERE goal_id = ?",
    )
    .bind(&evidence.id)
    .bind(int(evidence.request_revision))
    .bind(goal)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn bind(
    conn: &mut SqliteConnection,
    goal: &str,
    binding: &Binding,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_execution_bindings SET provider_session_id = ?, updated_at = ?
          WHERE goal_id = ?",
    )
    .bind(&binding.session)
    .bind(at)
    .bind(goal)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE supervisor_dispatches SET provider_session_id = ?, updated_at = ?
          WHERE request_id = ?",
    )
    .bind(&binding.session)
    .bind(at)
    .bind(codec::request_id(goal, binding.request))
    .execute(&mut *conn)
    .await?;
    goal_column(conn, goal, "observed = ?", binding.observed).await?;
    Ok(())
}

pub(super) async fn unbind(
    conn: &mut SqliteConnection,
    goal: &str,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_execution_bindings
            SET provider_session_id = NULL, run_id = NULL, updated_at = ?
          WHERE goal_id = ?",
    )
    .bind(at)
    .bind(goal)
    .execute(&mut *conn)
    .await?;
    goal_column(conn, goal, "observed = ?", false).await?;
    Ok(())
}

pub(super) async fn open_block(
    conn: &mut SqliteConnection,
    next: &Work,
    block: &Block,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO work_blocks(block_id, goal_id, kind, releaser, ref, goal_revision,
                opened_at_ms, escalate_at_ms, notice_key) VALUES(?,?,?,?,?,?,?,?,?)",
    )
    .bind(int(block.id))
    .bind(&next.goal_id)
    .bind(codec::kind_name(block.kind))
    .bind(codec::releaser(block.kind.releaser()))
    .bind(
        block
            .reference
            .as_ref()
            .map(|reference| codec::reference(&next.goal_id, reference)),
    )
    .bind(int(next.revision))
    .bind(block.opened_at_ms)
    .bind(block.escalate_at_ms)
    .bind(&block.notice_key)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn notify(
    conn: &mut SqliteConnection,
    next: &Work,
    notice: &Notice,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO work_outbox(notice_key, goal_id, goal_revision, kind, payload,
                created_at_ms, next_attempt_at_ms) VALUES(?,?,?,?,?,?,?)",
    )
    .bind(&notice.key)
    .bind(&next.goal_id)
    .bind(int(next.revision))
    .bind(codec::notice_kind(&notice.kind))
    .bind(payload(next, &notice.key))
    .bind(notice.at_ms)
    .bind(notice.at_ms)
    .execute(conn)
    .await?;
    Ok(())
}

/// Names the goal a worker could not wait for.
fn payload(next: &Work, notice_key: &str) -> String {
    let asked = next.blocks.iter().find_map(|block| match &block.reference {
        Some(BlockRef::ImpossibleWait { goal, .. })
            if block.notice_key.as_deref() == Some(notice_key) =>
        {
            Some(goal)
        }
        _ => None,
    });
    asked.map_or_else(
        || "{}".to_owned(),
        |goal| serde_json::json!({ "goal": goal }).to_string(),
    )
}

/// The detail of the goal as it is now: what the block its state is named after is about.
pub(in crate::store) async fn describe(
    conn: &mut SqliteConnection,
    next: &Work,
) -> Result<(), StoreError> {
    let state = next.run_state();
    let named = next
        .blocks
        .iter()
        .find(|block| project_run_state(next.phase, std::slice::from_ref(*block)) == state);
    let detail = match named {
        Some(block) => {
            let words: String =
                sqlx::query_scalar("SELECT detail FROM work_blocks WHERE block_id = ?")
                    .bind(int(block.id))
                    .fetch_optional(&mut *conn)
                    .await?
                    .unwrap_or_default();
            // The words it was opened with; without any, what it is about.
            match &block.reference {
                _ if !words.is_empty() => words,
                // A bare child or event id tells the owner nothing.
                _ if matches!(block.kind, BlockKind::ChildGoal | BlockKind::ExternalEvent) => {
                    let pending = next
                        .blocks
                        .iter()
                        .filter(|b| {
                            matches!(b.kind, BlockKind::ChildGoal | BlockKind::ExternalEvent)
                        })
                        .count();
                    format!("WAITING_ON: {pending} pending dependencies")
                }
                Some(reference) => codec::reference(&next.goal_id, reference),
                None => words,
            }
        }
        // A send the pane refused waits for its delay with no block: the owner still sees why.
        None if next.phase == Phase::Queued && next.refusals > 0 => format!(
            "SEND_REFUSED_RETRY: the worker's pane refused the send, refusal {} of {}; it is sent again by itself",
            next.refusals, next.max_send_refusals
        ),
        None => String::new(),
    };
    goal_column(conn, &next.goal_id, "state_detail = ?", detail).await
}
