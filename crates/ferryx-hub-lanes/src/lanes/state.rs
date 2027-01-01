// allow: SIZE_OK — indivisible lane state machine table and transitions
use sqlx::{SqliteConnection, SqlitePool};

use crate::storage::{now_rfc3339, WriteTx};

pub use crate::lane_state::{
    safe_reason, LaneStatus, LaneTransitionError, UnknownLaneStatus, GOAL_CANCELLED_REASON,
    GOAL_CONVERGED_REASON,
};

pub async fn transition(
    pool: &SqlitePool,
    key: &str,
    to: LaneStatus,
    reason: Option<&str>,
) -> Result<(), LaneTransitionError> {
    apply_transition(pool, key, to, reason, false)
        .await
        .map(drop)
}

/// [`transition`] to `Working` for a legacy path that reopens an ended lane and then sends to
/// its pane (an owner reply, a tracker move). The UPDATE itself also refuses a lane the
/// supervisor owns ([`crate::supervisor::supervisor_owns_lane`]): false when it was refused
/// and nothing changed. An adoption refuses, under its write lock, a lane that has not ended
/// while a pane is attached, so of a racing adoption and a legacy reopen exactly one commits.
pub async fn reopen_unless_supervised(
    pool: &SqlitePool,
    key: &str,
    reason: Option<&str>,
) -> Result<bool, LaneTransitionError> {
    transition_unless_supervised(pool, key, LaneStatus::Working, reason).await
}

/// [`transition`] whose UPDATE also refuses a lane the supervisor owns, as
/// [`reopen_unless_supervised`] does: false when it was refused and nothing changed.
pub async fn transition_unless_supervised(
    pool: &SqlitePool,
    key: &str,
    to: LaneStatus,
    reason: Option<&str>,
) -> Result<bool, LaneTransitionError> {
    apply_transition(pool, key, to, reason, true).await
}

/// One transaction. False only when `fence_supervisor` refused a lane the supervisor owns.
async fn apply_transition(
    pool: &SqlitePool,
    key: &str,
    to: LaneStatus,
    reason: Option<&str>,
    fence_supervisor: bool,
) -> Result<bool, LaneTransitionError> {
    let mut tx = pool.begin_write().await.map_err(storage)?;
    let moved = move_in(&mut tx, key, to, reason, fence_supervisor).await?;
    tx.commit().await.map_err(storage)?;
    Ok(moved)
}

fn storage(error: sqlx::Error) -> LaneTransitionError {
    LaneTransitionError::Storage(error.to_string())
}

/// The UPDATE a lane move issues: the status the table allows, the claim-retry reset on a new
/// claim, and the `EXISTS` clauses that keep it off a goal's lane (its status shows the goal's
/// work and only `ferryx_hub_work` writes it) and, when fenced, off an adopted one.
fn move_sql(allowed: &[LaneStatus], fence_supervisor: bool) -> String {
    let placeholders = allowed.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let fence = if fence_supervisor {
        " AND NOT EXISTS(SELECT 1 FROM supervisor_requests WHERE source_message_id = ? || lanes.key)"
    } else {
        ""
    };
    format!(
        "UPDATE lanes SET claim_retries = CASE WHEN status = 'not_done' AND ? = 'done_claimed' THEN 0 ELSE claim_retries END, status = ?, updated_at = ? WHERE key = ? AND status IN ({placeholders}) AND NOT EXISTS(SELECT 1 FROM supervisor_goals WHERE lane_key = lanes.key){fence}"
    )
}

async fn move_in(
    conn: &mut SqliteConnection,
    key: &str,
    to: LaneStatus,
    reason: Option<&str>,
    fence_supervisor: bool,
) -> Result<bool, LaneTransitionError> {
    let previous: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(storage)?;
    let Some(previous) = previous else {
        return Err(LaneTransitionError::LaneNotFound(key.to_owned()));
    };
    let from = previous
        .parse::<LaneStatus>()
        .map_err(|error: UnknownLaneStatus| LaneTransitionError::Storage(error.to_string()))?;
    let refused = || LaneTransitionError::IllegalTransition {
        from: Some(from),
        to,
        reason: reason.map(str::to_owned),
    };
    let allowed = to.allowed_from(reason);
    if allowed.is_empty() {
        return Err(refused());
    }
    let sql = move_sql(allowed, fence_supervisor);
    let mut query = sqlx::query(&sql)
        .bind(to.as_str())
        .bind(to.as_str())
        .bind(now_rfc3339())
        .bind(key);
    for status in allowed {
        query = query.bind(status.as_str());
    }
    if fence_supervisor {
        query = query.bind(crate::supervisor::ADOPT_MESSAGE_PREFIX);
    }
    if query
        .execute(&mut *conn)
        .await
        .map_err(storage)?
        .rows_affected()
        != 1
    {
        if fence_supervisor {
            let owned: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM supervisor_goals WHERE lane_key = ?)
                     OR EXISTS(SELECT 1 FROM supervisor_requests WHERE source_message_id = ?)",
            )
            .bind(key)
            .bind(format!("{}{key}", crate::supervisor::ADOPT_MESSAGE_PREFIX))
            .fetch_one(&mut *conn)
            .await
            .map_err(storage)?;
            if owned {
                return Ok(false);
            }
        }
        return Err(refused());
    }
    if to == LaneStatus::Working {
        // A lane back at work has no decided close: an intent from the earlier cycle must never
        // short-circuit the next close's checks.
        sqlx::query("UPDATE lanes SET close_intent_json = NULL WHERE key = ?")
            .bind(key)
            .execute(&mut *conn)
            .await
            .map_err(storage)?;
    }
    sqlx::query(
        "INSERT INTO lane_history(lane_key, at, from_status, to_status, reason) VALUES(?,?,?,?,?)",
    )
    .bind(key)
    .bind(now_rfc3339())
    .bind(previous)
    .bind(to.as_str())
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(storage)?;
    Ok(true)
}

/// [`status_of`] inside the caller's transaction.
pub async fn status_of_in(
    conn: &mut SqliteConnection,
    key: &str,
) -> Result<Option<LaneStatus>, LaneTransitionError> {
    let row: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    row.map(|status| {
        status
            .parse()
            .map_err(|error: UnknownLaneStatus| LaneTransitionError::Storage(error.to_string()))
    })
    .transpose()
}

/// Ends a lane without a goal along a move the transition table does not hold (cron expiring an
/// abandoned lane, or closing one whose job recovered), in the caller's write transaction. False,
/// with nothing written, when the lane left `from` or a goal owns it.
pub async fn end_without_goal_in(
    conn: &mut SqliteConnection,
    key: &str,
    from: LaneStatus,
    to: LaneStatus,
    reason: &str,
) -> Result<bool, LaneTransitionError> {
    let now = now_rfc3339();
    let storage = |error: sqlx::Error| LaneTransitionError::Storage(error.to_string());
    let updated = sqlx::query(
        "UPDATE lanes SET status = ?, updated_at = ? WHERE key = ? AND status = ?
            AND NOT EXISTS(SELECT 1 FROM supervisor_goals WHERE lane_key = lanes.key)",
    )
    .bind(to.as_str())
    .bind(&now)
    .bind(key)
    .bind(from.as_str())
    .execute(&mut *conn)
    .await
    .map_err(storage)?;
    if updated.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO lane_history(lane_key, at, from_status, to_status, reason) VALUES(?,?,?,?,?)",
    )
    .bind(key)
    .bind(now)
    .bind(from.as_str())
    .bind(to.as_str())
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(storage)?;
    Ok(true)
}

/// [`transition`] inside the caller's write transaction, so the lane move and its history entry
/// commit with everything else the caller writes there. It is for a lane without a goal: a goal's
/// lane is refused, as [`transition`] refuses it.
/// [`LaneTransitionError::IllegalTransition`] when the move is not allowed,
/// [`LaneTransitionError::LaneNotFound`] for a lane that does not exist.
pub async fn transition_in(
    conn: &mut SqliteConnection,
    key: &str,
    to: LaneStatus,
    reason: Option<&str>,
) -> Result<bool, LaneTransitionError> {
    move_in(conn, key, to, reason, false).await
}

/// Moves a lane without a goal to `working` inside the caller's write transaction when it is `queued`,
/// `blocked` or `not_done` (a run started on it); a lane already working, or one whose status a
/// start does not move (a claim under review, an ended lane), and a goal's lane are left as they
/// are. Errors only on
/// storage failure or a missing lane.
pub async fn project_working_in(
    conn: &mut SqliteConnection,
    key: &str,
    reason: &str,
) -> Result<(), LaneTransitionError> {
    let Some(current) = status_of_in(conn, key).await? else {
        return Err(LaneTransitionError::LaneNotFound(key.to_owned()));
    };
    if matches!(
        current,
        LaneStatus::Queued | LaneStatus::Blocked | LaneStatus::NotDone
    ) && LaneStatus::Working
        .allowed_from(Some(reason))
        .contains(&current)
        && crate::lanes::pause::goal_of(conn, key)
            .await
            .map_err(|error| LaneTransitionError::Storage(error.to_string()))?
            .is_none()
    {
        transition_in(conn, key, LaneStatus::Working, Some(reason)).await?;
    }
    Ok(())
}

pub async fn insert_lane(
    pool: &SqlitePool,
    key: &str,
    title: &str,
    lead: &str,
    cwd: &str,
    done_signals: &str,
) -> Result<(), LaneTransitionError> {
    if !valid_key(key) {
        return Err(LaneTransitionError::Storage(format!(
            "invalid lane key {key}"
        )));
    }
    sqlx::query(
        "INSERT INTO lanes(key,title,lead_session_key,cwd,session_key,status,done_signals,last_activity_at) VALUES(?,?,?,?,?,'queued',?,?)",
    )
    .bind(key)
    .bind(title)
    .bind(lead)
    .bind(cwd)
    .bind(lead)
    .bind(done_signals)
    .bind(now_rfc3339())
    .execute(pool)
    .await
    .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(())
}

pub fn valid_key(key: &str) -> bool {
    (1..=48).contains(&key.len())
        && key
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

/// Inserts a lane only when no other lane whose key starts with `prefix` is still live. The
/// predicate and the insert share one write transaction, so two concurrent callers (a racing
/// tick, an MCP call, a restart) can never both reserve the slot. False means the slot is taken.
pub async fn insert_lane_sole_live(
    pool: &SqlitePool,
    key: &str,
    prefix: &str,
    title: &str,
    lead: &str,
    cwd: &str,
    done_signals: &str,
) -> Result<bool, LaneTransitionError> {
    if !valid_key(key) {
        return Err(LaneTransitionError::Storage(format!(
            "invalid lane key {key}"
        )));
    }
    let mut tx = pool
        .begin_write()
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lanes WHERE key LIKE ? || '%' AND key <> ? AND status NOT IN ('verified_done','closed','failed'))",
    )
    .bind(prefix)
    .bind(key)
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    if taken {
        tx.rollback()
            .await
            .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO lanes(key,title,lead_session_key,cwd,session_key,status,done_signals,last_activity_at) VALUES(?,?,?,?,?,'queued',?,?)",
    )
    .bind(key)
    .bind(title)
    .bind(lead)
    .bind(cwd)
    .bind(lead)
    .bind(done_signals)
    .bind(now_rfc3339())
    .execute(&mut *tx)
    .await
    .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    tx.commit()
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(true)
}

pub async fn status_of(
    pool: &SqlitePool,
    key: &str,
) -> Result<Option<LaneStatus>, LaneTransitionError> {
    let row: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    row.map(|status| {
        status
            .parse()
            .map_err(|error: UnknownLaneStatus| LaneTransitionError::Storage(error.to_string()))
    })
    .transpose()
}

pub async fn set_pane(
    pool: &SqlitePool,
    key: &str,
    session_id: &str,
) -> Result<(), LaneTransitionError> {
    sqlx::query("UPDATE lanes SET omo_thread_id = ?, updated_at = ? WHERE key = ?")
        .bind(session_id)
        .bind(now_rfc3339())
        .bind(key)
        .execute(pool)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(())
}

/// The paired host a lane runs on; `None` is this machine.
pub async fn lane_host(
    pool: &SqlitePool,
    key: &str,
) -> Result<Option<String>, LaneTransitionError> {
    let host: Option<Option<String>> =
        sqlx::query_scalar("SELECT host_id FROM lanes WHERE key = ?")
            .bind(key)
            .fetch_optional(pool)
            .await
            .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(host.flatten().filter(|host| !host.is_empty()))
}

pub async fn set_host(pool: &SqlitePool, key: &str, host: &str) -> Result<(), LaneTransitionError> {
    sqlx::query("UPDATE lanes SET host_id = ?, updated_at = ? WHERE key = ?")
        .bind(host)
        .bind(now_rfc3339())
        .bind(key)
        .execute(pool)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(())
}

/// Lanes holding a pane on this machine, for the launch guard's lane budget.
pub async fn local_active_lanes(pool: &SqlitePool) -> Result<u64, LaneTransitionError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM lanes WHERE status IN ('working','blocked','done_claimed','not_done') AND (host_id IS NULL OR host_id = '')",
    )
    .fetch_one(pool)
    .await
    .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(count.max(0) as u64)
}

pub async fn set_claim(
    pool: &SqlitePool,
    key: &str,
    evidence: &str,
) -> Result<(), LaneTransitionError> {
    sqlx::query("UPDATE lanes SET claim_evidence = ?, claim_at = ?, updated_at = ? WHERE key = ?")
        .bind(evidence)
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .bind(key)
        .execute(pool)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod goalless_tests {
    use super::*;

    #[tokio::test]
    async fn a_goal_lane_is_refused_by_the_goalless_end_and_stays_as_it_was() {
        let pool = crate::storage::memory().await.unwrap();
        ferryx_hub_work::testkit::admit(&pool, "owned")
            .await
            .unwrap();
        let key: String = sqlx::query_scalar("SELECT lane_key FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        let snapshot = || async {
            sqlx::query_as::<_, (String, i64)>(
                "SELECT status, (SELECT COUNT(*) FROM lane_history WHERE lane_key = lanes.key)
                   FROM lanes WHERE key = ?",
            )
            .bind(&key)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let before = snapshot().await;
        let mut conn = pool.acquire().await.unwrap();

        let ended = end_without_goal_in(
            &mut conn,
            &key,
            LaneStatus::Queued,
            LaneStatus::Closed,
            "test",
        )
        .await
        .unwrap();

        drop(conn);
        assert!(!ended);
        assert_eq!(snapshot().await, before);
    }
}
