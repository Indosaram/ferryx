//! Dispatch rows.

use sqlx::SqliteConnection;

use super::super::codec::{self, int};
use super::super::StoreError;
use crate::{DispatchEnd, DispatchMark, RequestId};

/// The one instruction a dispatch composed from `compose` carries.
pub(in crate::store) async fn composed(
    conn: &mut SqliteConnection,
    goal_id: &str,
    compose: &[crate::TextSource],
) -> Result<String, StoreError> {
    let mut texts = Vec::with_capacity(compose.len());
    for source in compose {
        texts.push(match source {
            crate::TextSource::New(text) => text.clone(),
            crate::TextSource::Dispatch(earlier) => {
                sqlx::query_scalar(
                    "SELECT instruction FROM supervisor_dispatches WHERE request_id = ?",
                )
                .bind(codec::request_id(goal_id, *earlier))
                .fetch_one(&mut *conn)
                .await?
            }
        });
    }
    Ok(texts
        .iter()
        .map(|text| text.trim_end())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

pub(super) async fn create_dispatch(
    conn: &mut SqliteConnection,
    goal_id: &str,
    request: RequestId,
    compose: &[crate::TextSource],
    at: &str,
) -> Result<(), StoreError> {
    let instruction = composed(conn, goal_id, compose).await?;
    sqlx::query(
        "INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id,
                generation, instruction, state, created_at, updated_at)
         SELECT ?, ?, ?, ?, generation, ?, 'ready', ?, ?
           FROM supervisor_execution_bindings WHERE goal_id = ?",
    )
    .bind(goal_id)
    .bind(int(request.revision))
    .bind(request.ordinal)
    .bind(codec::request_id(goal_id, request))
    .bind(instruction)
    .bind(at)
    .bind(at)
    .bind(goal_id)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn claim_dispatch(
    conn: &mut SqliteConnection,
    goal: &str,
    request: RequestId,
    (run_id, generation): (&str, u64),
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'claimed', run_id = ?, generation = ?,
                claimed_at = ?, updated_at = ? WHERE request_id = ?",
    )
    .bind(run_id)
    .bind(int(generation))
    .bind(at)
    .bind(at)
    .bind(codec::request_id(goal, request))
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn set_dispatch(
    conn: &mut SqliteConnection,
    goal_id: &str,
    request: RequestId,
    to: &DispatchMark,
    at: &str,
) -> Result<(), StoreError> {
    let request_id = codec::request_id(goal_id, request);
    match to {
        DispatchMark::Started { run_id, session } => {
            sqlx::query(
                "UPDATE supervisor_dispatches SET state = 'started', run_id = ?,
                        provider_session_id = ?, started_at = ?, updated_at = ?
                  WHERE request_id = ?",
            )
            .bind(run_id)
            .bind(session)
            .bind(at)
            .bind(at)
            .bind(request_id)
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "UPDATE supervisor_execution_bindings SET run_id = ?, updated_at = ?
                  WHERE goal_id = ?",
            )
            .bind(run_id)
            .bind(at)
            .bind(goal_id)
            .execute(conn)
            .await?;
        }
        DispatchMark::Uncertain { code } => {
            sqlx::query(
                "UPDATE supervisor_dispatches SET state = 'uncertain', uncertain_code = ?,
                        uncertain_at = ?, updated_at = ? WHERE request_id = ?",
            )
            .bind(code)
            .bind(at)
            .bind(at)
            .bind(request_id)
            .execute(conn)
            .await?;
        }
    }
    Ok(())
}

pub(super) async fn forget_earlier(
    conn: &mut SqliteConnection,
    goal: &str,
    request: RequestId,
    at: &str,
) -> Result<(), StoreError> {
    // Delivered in a run that succeeded, so a next attempt no longer carries them.
    sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'settled', settled_at = ?, updated_at = ?
          WHERE goal_id = ? AND state = 'superseded'
            AND run_id = (SELECT run_id FROM supervisor_dispatches WHERE request_id = ?)
            AND id < (SELECT id FROM supervisor_dispatches WHERE request_id = ?)",
    )
    .bind(at)
    .bind(at)
    .bind(goal)
    .bind(codec::request_id(goal, request))
    .bind(codec::request_id(goal, request))
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn close_dispatch(
    conn: &mut SqliteConnection,
    goal_id: &str,
    request: RequestId,
    end: &DispatchEnd,
    at: &str,
) -> Result<(), StoreError> {
    let request_id = codec::request_id(goal_id, request);
    let query = match end {
        DispatchEnd::Settled { run_id, session } => sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'settled', run_id = ?,
                    provider_session_id = ?, settled_at = ?, updated_at = ? WHERE request_id = ?",
        )
        .bind(run_id)
        .bind(session)
        .bind(at)
        .bind(at),
        DispatchEnd::Superseded => sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'superseded', updated_at = ?
              WHERE request_id = ?",
        )
        .bind(at),
        DispatchEnd::Released => sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'released', updated_at = ?
              WHERE request_id = ?",
        )
        .bind(at),
    };
    query.bind(request_id).execute(conn).await?;
    Ok(())
}
