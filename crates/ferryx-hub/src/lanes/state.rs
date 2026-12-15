// allow: SIZE_OK — indivisible lane state machine table and transitions
use std::str::FromStr;

use sqlx::{SqliteConnection, SqlitePool};
use thiserror::Error;

use crate::storage::{now_rfc3339, WriteTx};

/// Lane lifecycle. `verified_done` is reachable only from `done_claimed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneStatus {
    Queued,
    Working,
    Blocked,
    DoneClaimed,
    NotDone,
    VerifiedDone,
    Closed,
    Failed,
}

impl LaneStatus {
    pub const ALL: [LaneStatus; 8] = [
        LaneStatus::Queued,
        LaneStatus::Working,
        LaneStatus::Blocked,
        LaneStatus::DoneClaimed,
        LaneStatus::NotDone,
        LaneStatus::VerifiedDone,
        LaneStatus::Closed,
        LaneStatus::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LaneStatus::Queued => "queued",
            LaneStatus::Working => "working",
            LaneStatus::Blocked => "blocked",
            LaneStatus::DoneClaimed => "done_claimed",
            LaneStatus::NotDone => "not_done",
            LaneStatus::VerifiedDone => "verified_done",
            LaneStatus::Closed => "closed",
            LaneStatus::Failed => "failed",
        }
    }

    pub fn allowed_from(self, reason: Option<&str>) -> &'static [LaneStatus] {
        match self {
            LaneStatus::Queued => &[],
            LaneStatus::Working => &[
                LaneStatus::Queued,
                LaneStatus::Blocked,
                LaneStatus::NotDone,
                LaneStatus::Closed,
                LaneStatus::Failed,
            ],
            LaneStatus::Blocked => {
                if reason == Some("needs a verifiable done check") {
                    &[LaneStatus::Queued, LaneStatus::Working, LaneStatus::NotDone]
                } else {
                    &[LaneStatus::Working]
                }
            }
            LaneStatus::DoneClaimed => &[
                LaneStatus::Working,
                LaneStatus::Blocked,
                // A rejected claim can be settled again when new evidence arrives.
                LaneStatus::NotDone,
            ],
            LaneStatus::NotDone => &[LaneStatus::DoneClaimed],
            LaneStatus::VerifiedDone => {
                // A goal contract's blind convergence check is itself the verification, and a
                // queued lane is one whose goal completed before it ever started: migration 0067
                // repairs such a lane the same way.
                if reason == Some(GOAL_CONVERGED_REASON) {
                    &[
                        LaneStatus::Queued,
                        LaneStatus::DoneClaimed,
                        LaneStatus::Working,
                        LaneStatus::Blocked,
                        LaneStatus::NotDone,
                    ]
                } else {
                    &[LaneStatus::DoneClaimed]
                }
            }
            LaneStatus::Closed => {
                if reason.is_some_and(|reason| reason.starts_with("forced:")) {
                    &[LaneStatus::Working, LaneStatus::VerifiedDone]
                } else {
                    &[LaneStatus::VerifiedDone]
                }
            }
            LaneStatus::Failed => {
                // An owner stop is the goal's cancel: it ends the lane wherever the lane was.
                if reason == Some(GOAL_CANCELLED_REASON) {
                    &[
                        LaneStatus::Queued,
                        LaneStatus::Working,
                        LaneStatus::Blocked,
                        LaneStatus::DoneClaimed,
                        LaneStatus::NotDone,
                    ]
                } else {
                    &[LaneStatus::Queued, LaneStatus::Working, LaneStatus::Blocked]
                }
            }
        }
    }

    pub fn can_transition_to(self, to: LaneStatus, reason: Option<&str>) -> bool {
        to.allowed_from(reason).contains(&self)
    }
}

impl std::fmt::Display for LaneStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown lane status: {0}")]
pub struct UnknownLaneStatus(pub String);

/// Transition reason of a lane whose goal contract converged on Ferryx-attested evidence.
pub const GOAL_CONVERGED_REASON: &str = "goal_converged";

/// Transition reason of a lane ended by its supervisor goal's cancel: the owner stopped the goal,
/// so the lane ends as failed wherever it was in the table.
pub const GOAL_CANCELLED_REASON: &str = "goal_cancelled";

impl FromStr for LaneStatus {
    type Err = UnknownLaneStatus;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "queued" => Ok(LaneStatus::Queued),
            "working" => Ok(LaneStatus::Working),
            "blocked" => Ok(LaneStatus::Blocked),
            "done_claimed" => Ok(LaneStatus::DoneClaimed),
            "not_done" => Ok(LaneStatus::NotDone),
            "verified_done" => Ok(LaneStatus::VerifiedDone),
            "closed" => Ok(LaneStatus::Closed),
            "failed" => Ok(LaneStatus::Failed),
            other => Err(UnknownLaneStatus(other.to_owned())),
        }
    }
}

#[derive(Debug, Error)]
pub enum LaneTransitionError {
    #[error("illegal lane transition from {from:?} to {to:?} (reason: {reason:?})")]
    IllegalTransition {
        from: Option<LaneStatus>,
        to: LaneStatus,
        reason: Option<String>,
    },
    #[error("lane not found: {0}")]
    LaneNotFound(String),
    #[error("storage error: {0}")]
    Storage(String),
}

/// Free text must never equal a reason that settlement bookkeeping matches on.
pub fn safe_reason(text: &str) -> String {
    match text {
        "reopened" | "settlement_started" | "escalated" => format!("note: {text}"),
        _ => text.to_owned(),
    }
}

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

/// False only when `fence_supervisor` refused a lane the supervisor owns.
async fn apply_transition(
    pool: &SqlitePool,
    key: &str,
    to: LaneStatus,
    reason: Option<&str>,
    fence_supervisor: bool,
) -> Result<bool, LaneTransitionError> {
    let allowed = to.allowed_from(reason);
    if allowed.is_empty() {
        return illegal(pool, key, to, reason).await.map(|()| false);
    }
    let previous: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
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
    let updated = query
        .execute(pool)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    if updated.rows_affected() == 0 {
        if fence_supervisor
            && crate::supervisor::supervisor_owns_lane(pool, key)
                .await
                .map_err(|error| LaneTransitionError::Storage(error.to_string()))?
        {
            return Ok(false);
        }
        return illegal(pool, key, to, reason).await.map(|()| false);
    }
    if to == LaneStatus::Working {
        // A lane back at work has no decided close: an intent from the earlier cycle must never
        // short-circuit the next close's checks.
        sqlx::query("UPDATE lanes SET close_intent_json = NULL WHERE key = ?")
            .bind(key)
            .execute(pool)
            .await
            .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    }
    // A lane that ended (or reopened) changes what keeps the lead awake: tell it to look again,
    // so it sleeps as soon as nothing is outstanding instead of waiting out another window.
    crate::meta::mhc_supervisor::poke_installed_lead();
    sqlx::query(
        "INSERT INTO lane_history(lane_key, at, from_status, to_status, reason) VALUES(?,?,?,?,?)",
    )
    .bind(key)
    .bind(now_rfc3339())
    .bind(previous)
    .bind(to.as_str())
    .bind(reason)
    .execute(pool)
    .await
    .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(true)
}

/// The UPDATE a lane move issues: the status the table allows, the claim-retry reset on a new
/// claim, and (when fenced) the two `EXISTS` clauses that keep a supervisor-owned lane out.
fn move_sql(allowed: &[LaneStatus], fence_supervisor: bool) -> String {
    let placeholders = allowed.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let fence = if fence_supervisor {
        " AND NOT EXISTS(SELECT 1 FROM supervisor_goals WHERE lane_key = lanes.key)
          AND NOT EXISTS(SELECT 1 FROM supervisor_requests WHERE source_message_id = ? || lanes.key)"
    } else {
        ""
    };
    format!(
        "UPDATE lanes SET claim_retries = CASE WHEN status = 'not_done' AND ? = 'done_claimed' THEN 0 ELSE claim_retries END, status = ?, updated_at = ? WHERE key = ? AND status IN ({placeholders}){fence}"
    )
}

/// [`status_of`] inside the caller's transaction.
pub(crate) async fn status_of_in(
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

/// [`transition`] inside the caller's write transaction, so the lane move and its history entry
/// commit with everything else the caller writes there. This is how a terminal supervisor goal
/// settles its lane first (migration 0067 refuses the goal write otherwise): the lane's `status`
/// is the lifecycle authority and the goal's terminal state is derived from it, never the other
/// way around.
///
/// The move follows the same table and the same history row as [`transition`]; it is not fenced
/// against the supervisor, because the supervisor is the only caller.
/// [`LaneTransitionError::IllegalTransition`] when the table does not allow the move from the
/// lane's current status, [`LaneTransitionError::LaneNotFound`] for a lane that does not exist.
pub(crate) async fn transition_in(
    conn: &mut SqliteConnection,
    key: &str,
    to: LaneStatus,
    reason: Option<&str>,
) -> Result<bool, LaneTransitionError> {
    let previous: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    let Some(previous) = previous else {
        return Err(LaneTransitionError::LaneNotFound(key.to_owned()));
    };
    let from = previous
        .parse::<LaneStatus>()
        .map_err(|error: UnknownLaneStatus| LaneTransitionError::Storage(error.to_string()))?;
    let allowed = to.allowed_from(reason);
    if !allowed.contains(&from) {
        return Err(LaneTransitionError::IllegalTransition {
            from: Some(from),
            to,
            reason: reason.map(str::to_owned),
        });
    }
    let sql = move_sql(allowed, false);
    let mut query = sqlx::query(&sql)
        .bind(to.as_str())
        .bind(to.as_str())
        .bind(now_rfc3339())
        .bind(key);
    for status in allowed {
        query = query.bind(status.as_str());
    }
    let updated = query
        .execute(&mut *conn)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    if updated.rows_affected() != 1 {
        return Err(LaneTransitionError::IllegalTransition {
            from: Some(from),
            to,
            reason: reason.map(str::to_owned),
        });
    }
    if to == LaneStatus::Working {
        sqlx::query("UPDATE lanes SET close_intent_json = NULL WHERE key = ?")
            .bind(key)
            .execute(&mut *conn)
            .await
            .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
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
    .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    Ok(true)
}

/// Moves `key` to `working` inside the caller's write transaction when the lane is `queued`,
/// `blocked` or `not_done` (a run started on it); a lane already working, or one whose status a
/// start does not move (a claim under review, an ended lane), is left as it is. Errors only on
/// storage failure or a missing lane.
pub(crate) async fn project_working_in(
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
    {
        transition_in(conn, key, LaneStatus::Working, Some(reason)).await?;
    }
    Ok(())
}

async fn illegal(
    pool: &SqlitePool,
    key: &str,
    to: LaneStatus,
    reason: Option<&str>,
) -> Result<(), LaneTransitionError> {
    let row: Option<(String,)> = sqlx::query_as("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(|error| LaneTransitionError::Storage(error.to_string()))?;
    match row {
        None => Err(LaneTransitionError::LaneNotFound(key.to_owned())),
        Some((status,)) => Err(LaneTransitionError::IllegalTransition {
            from: status.parse().ok(),
            to,
            reason: reason.map(str::to_owned),
        }),
    }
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
    // A new open lane keeps the lead awake: tell it to look again, so the idle window it may be
    // inside restarts instead of ending the engine under new work.
    crate::meta::mhc_supervisor::poke_installed_lead();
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
mod tests {
    use super::*;

    #[test]
    fn every_status_pair_matches_the_ported_table() {
        for from in LaneStatus::ALL {
            for to in LaneStatus::ALL {
                let ordinary = from.can_transition_to(to, None);
                let forced = from.can_transition_to(to, Some("forced: admin requested"));
                let expected = matches!(
                    (from, to),
                    (LaneStatus::Queued, LaneStatus::Working)
                        | (LaneStatus::Queued, LaneStatus::Failed)
                        | (LaneStatus::Working, LaneStatus::Blocked)
                        | (LaneStatus::Working, LaneStatus::DoneClaimed)
                        | (LaneStatus::Working, LaneStatus::Failed)
                        | (LaneStatus::Blocked, LaneStatus::Working)
                        | (LaneStatus::Blocked, LaneStatus::DoneClaimed)
                        | (LaneStatus::Blocked, LaneStatus::Failed)
                        | (LaneStatus::DoneClaimed, LaneStatus::VerifiedDone)
                        | (LaneStatus::DoneClaimed, LaneStatus::NotDone)
                        | (LaneStatus::NotDone, LaneStatus::Working)
                        | (LaneStatus::NotDone, LaneStatus::DoneClaimed)
                        | (LaneStatus::VerifiedDone, LaneStatus::Closed)
                        | (LaneStatus::Closed, LaneStatus::Working)
                        | (LaneStatus::Failed, LaneStatus::Working)
                );
                assert_eq!(ordinary, expected, "{from:?} -> {to:?}");
                let expected_forced =
                    matches!((from, to), (LaneStatus::Working, LaneStatus::Closed)) || expected;
                assert_eq!(forced, expected_forced, "forced {from:?} -> {to:?}");
                let expected_converged = expected
                    || (to == LaneStatus::VerifiedDone
                        && matches!(
                            from,
                            LaneStatus::Queued
                                | LaneStatus::Working
                                | LaneStatus::Blocked
                                | LaneStatus::NotDone
                        ));
                assert_eq!(
                    from.can_transition_to(to, Some(GOAL_CONVERGED_REASON)),
                    expected_converged,
                    "converged {from:?} -> {to:?}"
                );
                // An owner stop ends the lane wherever it is still open.
                let expected_cancelled = expected
                    || (to == LaneStatus::Failed
                        && matches!(
                            from,
                            LaneStatus::Queued
                                | LaneStatus::Working
                                | LaneStatus::Blocked
                                | LaneStatus::DoneClaimed
                                | LaneStatus::NotDone
                        ));
                assert_eq!(
                    from.can_transition_to(to, Some(GOAL_CANCELLED_REASON)),
                    expected_cancelled,
                    "cancelled {from:?} -> {to:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn not_done_can_claim_again_but_cannot_block() {
        let pool = crate::storage::memory().await.unwrap();
        insert_lane(&pool, "retry", "retry", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        for status in [
            LaneStatus::Working,
            LaneStatus::DoneClaimed,
            LaneStatus::NotDone,
        ] {
            transition(&pool, "retry", status, None).await.unwrap();
        }
        assert!(matches!(
            transition(&pool, "retry", LaneStatus::Blocked, None).await,
            Err(LaneTransitionError::IllegalTransition { .. })
        ));
        assert_eq!(
            status_of(&pool, "retry").await.unwrap(),
            Some(LaneStatus::NotDone)
        );
        transition(
            &pool,
            "retry",
            LaneStatus::DoneClaimed,
            Some("new evidence"),
        )
        .await
        .unwrap();
        assert_eq!(
            status_of(&pool, "retry").await.unwrap(),
            Some(LaneStatus::DoneClaimed)
        );
    }

    #[test]
    fn safe_reason_prefixes_bookkeeping_words() {
        assert_eq!(safe_reason("reopened"), "note: reopened");
        assert_eq!(safe_reason("owner asked"), "owner asked");
    }

    #[tokio::test]
    async fn verified_done_is_refused_until_the_lane_is_done_claimed() {
        let pool = crate::storage::memory().await.unwrap();
        insert_lane(&pool, "lane-a", "A", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        let error = transition(&pool, "lane-a", LaneStatus::VerifiedDone, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            LaneTransitionError::IllegalTransition { .. }
        ));
        transition(&pool, "lane-a", LaneStatus::Working, None)
            .await
            .unwrap();
        transition(&pool, "lane-a", LaneStatus::DoneClaimed, Some("claim"))
            .await
            .unwrap();
        transition(&pool, "lane-a", LaneStatus::VerifiedDone, None)
            .await
            .unwrap();
        assert_eq!(
            status_of(&pool, "lane-a").await.unwrap(),
            Some(LaneStatus::VerifiedDone)
        );
    }

    #[tokio::test]
    async fn only_one_remediation_lane_can_be_live_at_a_time() {
        let pool = crate::storage::memory().await.unwrap();
        assert!(insert_lane_sole_live(
            &pool,
            "cron-fix-a-0001",
            "cron-fix-",
            "t",
            "lead",
            "/tmp",
            "done"
        )
        .await
        .unwrap());
        assert!(
            !insert_lane_sole_live(
                &pool,
                "cron-fix-b-0002",
                "cron-fix-",
                "t",
                "lead",
                "/tmp",
                "done"
            )
            .await
            .unwrap(),
            "a second problem cannot open a pane while the first lane is live"
        );
        // A lane of another kind neither takes nor frees the remediation slot.
        insert_lane(&pool, "other-0003", "t", "lead", "/tmp", "done")
            .await
            .unwrap();
        assert!(
            !insert_lane_sole_live(
                &pool,
                "cron-fix-d-0005",
                "cron-fix-",
                "t",
                "lead",
                "/tmp",
                "done"
            )
            .await
            .unwrap(),
            "an unrelated lane does not free the remediation slot"
        );
        // Settling the live lane frees the slot for the next problem. `closed` is reachable only
        // from `verified_done`, so the lane settles the way a real one does.
        for next in [
            LaneStatus::Working,
            LaneStatus::DoneClaimed,
            LaneStatus::VerifiedDone,
            LaneStatus::Closed,
        ] {
            transition(&pool, "cron-fix-a-0001", next, None)
                .await
                .unwrap();
        }
        assert!(insert_lane_sole_live(
            &pool,
            "cron-fix-c-0004",
            "cron-fix-",
            "t",
            "lead",
            "/tmp",
            "done"
        )
        .await
        .unwrap());
        assert_eq!(
            status_of(&pool, "cron-fix-a-0001").await.unwrap(),
            Some(LaneStatus::Closed)
        );
    }
}
