//! What a run's row records of its worker: the pane, whether typing began, and whether it was
//! asked to stop. Claims and resends are gated on these, so only the store writes them.

use sqlx::SqliteConnection;

use super::StoreError;

/// Where a run's pane stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneState {
    Open,
    /// Left for the owner; its worker may still be there.
    Kept,
    Closed,
}

impl PaneState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Kept => "kept",
            Self::Closed => "closed",
        }
    }
}

/// How a pane is about to be opened, recorded before it is.
#[derive(Clone, Copy, Debug)]
pub struct Launch<'a> {
    pub launch: &'a str,
    /// Set for a pane the run queue opens and reads the result of.
    pub request: Option<&'a str>,
    pub cwd: Option<&'a str>,
}

/// The pane a run is given.
#[derive(Clone, Copy, Debug)]
pub struct Pane<'a> {
    pub session: &'a str,
    pub guard: Option<&'a str>,
    pub conversation: Option<&'a str>,
}

pub async fn record_launch(
    conn: &mut SqliteConnection,
    run_id: &str,
    launch: Launch<'_>,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET pane_launch = ?, pane_request = COALESCE(?, pane_request),
                pane_cwd = COALESCE(?, pane_cwd)
          WHERE run_id = ?",
    )
    .bind(launch.launch)
    .bind(launch.request)
    .bind(launch.cwd)
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Makes `pane` the open pane of `run_id`: a kept pane handed this run's work belongs to it now.
pub async fn record_pane(
    conn: &mut SqliteConnection,
    run_id: &str,
    pane: Pane<'_>,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET pane_state = 'closed'
          WHERE fap_thread = ? AND run_id <> ? AND pane_state = 'kept'",
    )
    .bind(pane.session)
    .bind(run_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE supervisor_goal_runs SET fap_thread = ?, pane_guard = COALESCE(?, pane_guard),
                pane_state = 'open', pane_conversation = COALESCE(?, pane_conversation)
          WHERE run_id = ?",
    )
    .bind(pane.session)
    .bind(pane.guard)
    .bind(pane.conversation)
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn set_pane_state(
    conn: &mut SqliteConnection,
    run_id: &str,
    state: PaneState,
    conversation: Option<&str>,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET pane_state = ?,
                pane_conversation = COALESCE(?, pane_conversation)
          WHERE run_id = ?",
    )
    .bind(state.as_str())
    .bind(conversation)
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Records every pane of `session` closed.
pub async fn close_session(conn: &mut SqliteConnection, session: &str) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET pane_state = 'closed'
          WHERE fap_thread = ? AND pane_state IN ('open','kept')",
    )
    .bind(session)
    .execute(conn)
    .await?;
    Ok(())
}

/// Records the request a steered correction gave the run's pane. Only a pane the queue launched
/// has one: with a request, any other pane would read as the queue's own.
pub async fn record_request(
    conn: &mut SqliteConnection,
    run_id: &str,
    request: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET pane_request = ?
          WHERE run_id = ? AND pane_request IS NOT NULL",
    )
    .bind(request)
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Typing begins: after this a restart cannot know that nothing was typed.
pub async fn record_handed(
    conn: &mut SqliteConnection,
    run_id: &str,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE supervisor_goal_runs SET handed_at = ? WHERE run_id = ?")
        .bind(at)
        .bind(run_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Asks for the worker of `run_id` to be stopped; the sweep repeats it until the pane is closed.
pub async fn ask_stop(
    conn: &mut SqliteConnection,
    run_id: &str,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET stop_asked_at = ?
          WHERE run_id = ? AND stop_asked_at IS NULL",
    )
    .bind(at)
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Makes an ended row live again, so that its end can be recorded through a command: only while
/// its dispatch still awaits that end. A run that already ended as unknown is the owner's.
pub async fn reopen_ended_run(
    conn: &mut SqliteConnection,
    run_id: &str,
) -> Result<bool, StoreError> {
    Ok(sqlx::query(
        "UPDATE supervisor_goal_runs SET state = 'running'
          WHERE run_id = ?1 AND state IN ('succeeded','failed','stopped')
            AND EXISTS(SELECT 1 FROM supervisor_dispatches d
                 WHERE d.run_id = ?1 AND d.state IN ('claimed','accepted','started'))",
    )
    .bind(run_id)
    .execute(conn)
    .await?
    .rows_affected()
        == 1)
}

/// Keeps why a run's send was given back; the next choice of harness reads it.
pub async fn record_failure(
    conn: &mut SqliteConnection,
    run_id: &str,
    failure: Option<&str>,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE supervisor_goal_runs SET failure = ? WHERE run_id = ?")
        .bind(failure)
        .bind(run_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Records a pane that was opened and handed nothing as holding no worker.
pub async fn release_open(conn: &mut SqliteConnection, run_id: &str) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET pane_state = 'kept'
          WHERE run_id = ? AND pane_state = 'open'",
    )
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The stop reached the pane.
pub async fn record_stop_sent(
    conn: &mut SqliteConnection,
    run_id: &str,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET stop_sent_at = ? WHERE run_id = ? AND stop_sent_at IS NULL",
    )
    .bind(at)
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The worker had finished before any stop reached it: none is owed and none stopped it.
pub async fn finished_unstopped(
    conn: &mut SqliteConnection,
    run_id: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET stop_asked_at = NULL, pane_state = 'closed'
          WHERE run_id = ?",
    )
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The target's id of the run, which its settle readings name.
pub async fn record_target_run(
    conn: &mut SqliteConnection,
    run_id: &str,
    target_run: &str,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE supervisor_goal_runs SET target_run = ? WHERE run_id = ?")
        .bind(target_run)
        .bind(run_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Records that asking the daemon about this run's send failed at `now`, and returns when asking
/// first failed.
pub async fn record_ask_failed(
    conn: &mut SqliteConnection,
    run_id: &str,
    now: &str,
) -> Result<String, StoreError> {
    Ok(sqlx::query_scalar(
        "UPDATE supervisor_goal_runs SET ask_failed_at = COALESCE(ask_failed_at, ?)
          WHERE run_id = ? RETURNING ask_failed_at",
    )
    .bind(now)
    .bind(run_id)
    .fetch_one(conn)
    .await?)
}

/// The daemon answered: a later failure starts its own time.
pub async fn clear_ask_failed(conn: &mut SqliteConnection, run_id: &str) -> Result<(), StoreError> {
    sqlx::query("UPDATE supervisor_goal_runs SET ask_failed_at = NULL WHERE run_id = ?")
        .bind(run_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Keeps the harness and account chosen for a goal until its run is claimed.
pub async fn queue_choice(
    conn: &mut SqliteConnection,
    goal_id: &str,
    (run_id, harness_id, account_id): (&str, &str, &str),
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, account_id, state, created_at)
         SELECT ?, ?, COALESCE(MAX(attempt), 0) + 1, ?, ?, 'queued', ?
           FROM supervisor_goal_runs WHERE goal_id = ?",
    )
    .bind(run_id)
    .bind(goal_id)
    .bind(harness_id)
    .bind(account_id)
    .bind(at)
    .bind(goal_id)
    .execute(conn)
    .await?;
    Ok(())
}
