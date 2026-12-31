//! What was sent and runs: binding, dispatches and the live run.

use sqlx::{Row, SqliteConnection};

use super::super::codec::{self, count, uint};
use super::super::StoreError;
use super::request;
use crate::{Binding, Dispatch, DispatchState, Latest, Run, RunPhase, Work};

/// A session is bound once a dispatch was delivered to it. A pane the owner chose but nothing
/// was sent to yet is not a binding. The request is the first one of the newest run in it.
pub(super) async fn binding(
    conn: &mut SqliteConnection,
    goal_id: &str,
    session: String,
    observed: bool,
) -> Result<Option<Binding>, StoreError> {
    let row = sqlx::query(
        "SELECT goal_revision, ordinal FROM supervisor_dispatches
          WHERE goal_id = ?1 AND provider_session_id = ?2
            AND run_id IS (SELECT run_id FROM supervisor_dispatches
                            WHERE goal_id = ?1 AND provider_session_id = ?2
                            ORDER BY id DESC LIMIT 1)
          ORDER BY id LIMIT 1",
    )
    .bind(goal_id)
    .bind(&session)
    .fetch_optional(&mut *conn)
    .await?;
    // A handed-over pane, or one the owner chose that nothing was sent to yet, is on no
    // dispatch: it belongs to the newest one.
    let row = match row {
        Some(row) => Some(row),
        None => {
            sqlx::query(
                "SELECT goal_revision, ordinal FROM supervisor_dispatches
                  WHERE goal_id = ?1 AND (?2 OR NOT EXISTS(
                        SELECT 1 FROM supervisor_dispatches
                         WHERE goal_id = ?1 AND provider_session_id IS NOT NULL))
                  ORDER BY id DESC LIMIT 1",
            )
            .bind(goal_id)
            .bind(observed)
            .fetch_optional(&mut *conn)
            .await?
        }
    };
    row.map(|row| {
        Ok(Binding {
            session,
            request: request(&row)?,
            observed,
        })
    })
    .transpose()
}

pub(super) async fn dispatches(
    conn: &mut SqliteConnection,
    work: &mut Work,
) -> Result<(), StoreError> {
    let rows = sqlx::query(
        "SELECT id, goal_revision, ordinal, state, generation, run_id FROM supervisor_dispatches
          WHERE goal_id = ?
            AND (state = 'ready'
                 OR (generation = ? AND (state IN ('claimed','accepted','started')
                     OR (state = 'uncertain' AND owner_resolved_at IS NULL))))
          ORDER BY id",
    )
    .bind(&work.goal_id)
    .bind(codec::int(work.generation))
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let state = match row.try_get::<&str, _>("state")? {
            "ready" => DispatchState::Ready,
            "started" => DispatchState::Started,
            "uncertain" => DispatchState::Uncertain,
            _ => DispatchState::Claimed,
        };
        let run_id: Option<String> = row.try_get("run_id")?;
        // A correction steered into a run keeps what the run had before it as superseded rows.
        let earlier = sqlx::query(
            "SELECT goal_revision, ordinal FROM supervisor_dispatches
              WHERE goal_id = ? AND run_id = ? AND state = 'superseded' AND id < ?
              ORDER BY id",
        )
        .bind(&work.goal_id)
        .bind(&run_id)
        .bind(row.try_get::<i64, _>("id")?)
        .fetch_all(&mut *conn)
        .await?;
        work.dispatches.push(Dispatch {
            request: request(&row)?,
            state,
            generation: uint(row.try_get("generation")?)?,
            run_id,
            earlier: earlier.iter().map(request).collect::<Result<_, _>>()?,
        });
    }
    let newest = sqlx::query(
        "SELECT goal_revision, ordinal,
                claimed_at IS NOT NULL AND state <> 'released' AS sent
           FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(&work.goal_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(row) = newest {
        work.latest = Some(Latest {
            request: request(&row)?,
            sent: row.try_get("sent")?,
        });
    }
    let (ordinal, ever_sent): (i64, bool) = sqlx::query_as(
        "SELECT coalesce(max(CASE WHEN goal_revision = ? THEN ordinal END), 0) + 1,
                coalesce(max(provider_session_id IS NOT NULL), 0)
           FROM supervisor_dispatches WHERE goal_id = ?",
    )
    .bind(codec::int(work.request_revision))
    .bind(&work.goal_id)
    .fetch_one(&mut *conn)
    .await?;
    work.next_ordinal = count(ordinal)?;
    // A handed-over pane has had its instruction.
    work.ever_sent = ever_sent || work.binding.as_ref().is_some_and(|b| b.observed);
    Ok(())
}

/// A queued run row no dispatch was claimed on only records which harness was asked for.
pub(super) async fn run(conn: &mut SqliteConnection, work: &mut Work) -> Result<(), StoreError> {
    let live: Option<(String, String)> = sqlx::query_as(
        "SELECT r.run_id, r.state FROM supervisor_goal_runs r
          WHERE r.goal_id = ? AND r.state IN ('queued','running')
            AND EXISTS(SELECT 1 FROM supervisor_dispatches d
                        WHERE d.goal_id = r.goal_id AND d.run_id = r.run_id
                          AND d.claimed_at IS NOT NULL)
          ORDER BY r.attempt DESC LIMIT 1",
    )
    .bind(&work.goal_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((run_id, state)) = live {
        let rows = sqlx::query(
            "SELECT goal_revision, ordinal FROM supervisor_dispatches
              WHERE goal_id = ? AND run_id = ? ORDER BY id",
        )
        .bind(&work.goal_id)
        .bind(&run_id)
        .fetch_all(&mut *conn)
        .await?;
        work.run = Some(Run {
            run_id,
            state: if state == "running" {
                RunPhase::Running
            } else {
                RunPhase::Queued
            },
            requests: rows.iter().map(request).collect::<Result<_, _>>()?,
        });
    }
    work.run_attempts = count(
        sqlx::query_scalar(
            "SELECT coalesce(max(attempt), 0) FROM supervisor_goal_runs WHERE goal_id = ?",
        )
        .bind(&work.goal_id)
        .fetch_one(&mut *conn)
        .await?,
    )?;
    Ok(())
}
