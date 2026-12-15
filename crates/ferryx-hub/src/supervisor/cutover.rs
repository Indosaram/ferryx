//! One-shot conversion of an installation from the legacy supervision intake to the unified
//! supervisor (hardening plan B2), and the engine readiness checks every chat adapter shares.
//!
//! The legacy intake (the omo app-server owner turn, the legacy lane goal loop and the kibitzer
//! lead wake) is no longer in this binary. Nothing decides between two intakes at runtime: the
//! unified supervisor (admission, the dispatcher and the wake scheduler) is the only one, and no
//! code reads `supervisor_cutover` to route work. The table and its log (migration 0027) stay as
//! the history of how each installation moved; setup status reads it ([`conversion_recorded`]),
//! and the first conversion dates an earlier binary's legacy stop from it once, to mark which
//! lanes are legacy history ([`legacy_history_lane`]). Neither routes work.
//!
//! [`convert_at_startup`] runs once at the start of every hub generation:
//!
//! 0. **The history mark.** The first conversion records which lanes the legacy intake owned
//!    ([`LEGACY_LANE_MARK`]); those lanes are fenced as history until adopted.
//! 1. **The legacy stop.** On an installation with legacy history, every supervisor identity
//!    whose row does not show the legacy intake stopped records the stop at once: from here on no
//!    legacy turn starts, and lanes that existed by then are legacy history.
//! 2. **In-flight legacy turns.** A legacy goal proposal committed `pending` was never confirmed
//!    sent: it is marked `uncertain` and never sent, as the old loop did after a crash mid-send.
//!    A `sent` proposal is a worker turn still running in its pane. No code can start a new
//!    legacy turn, and the conversion waits for the running one: the daemon's agent observer
//!    calls [`settle_legacy_turn`] when that pane goes idle after working, which clears the
//!    proposal and wakes the wait. The wait is bounded by the caller's deadline; a turn still
//!    running then is marked `uncertain`, so its lane can be adopted once its worker ends.
//! 3. **The unified open.** Each identity whose row does not show the unified intake open records
//!    it in a later commit, the same two log steps an explicit cutover wrote, so the history never
//!    shows both open. The conditional writes consult the row only to keep a restart from
//!    logging a move twice.
//!
//! A restart runs it again, finds nothing in flight and nothing to record, and writes nothing.
//! Unadopted legacy lanes are neither deleted nor revived: their lane, contract, requirements,
//! transcript, worktree ownership and receipts stay as history. Explicit adoption
//! (`admission::adopt_work`, `hub setup` adopt-all) is the only way back to supervised work, and
//! the lane runner refuses to drive them ([`crate::lanes::runner::LEGACY_LANE_HISTORICAL`]).
//!
//! There is no rollback command. Going back to the legacy intake means restoring a hub backup
//! taken before the upgrade (`docs/supervisor/unified-cutover.md`, "Disaster recovery").
use std::sync::LazyLock;
use std::time::Duration;

use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::Notify;

use super::SupervisorError;
use crate::meta::mhc_profile::REQUIRED_CAPABILITIES;
use crate::meta::mhc_supervisor::{HealthState, SupervisorHealth};
use crate::storage::{now_rfc3339, WriteTx};

/// Wakes a running [`convert_at_startup`] each time [`settle_legacy_turn`] settled a turn.
static LEGACY_TURN_SETTLED: LazyLock<Notify> = LazyLock::new(Notify::new);

/// What one startup conversion did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Conversion {
    /// Supervisor identities whose record moved to the unified intake in this run. Empty on a
    /// restart and on an installation without legacy history.
    pub converted: Vec<String>,
    /// Lanes whose legacy proposal was committed but never confirmed sent: marked `uncertain`.
    pub interrupted: Vec<String>,
    /// Lanes whose legacy turn was still running at the deadline: marked `uncertain`.
    pub expired: Vec<String>,
}

/// Converts this installation to the unified supervisor: settles or bounds every legacy turn
/// in flight, waiting at most `drain` for running ones, then records the conversion (module
/// docs). Idempotent: a second run writes nothing.
pub async fn convert_at_startup(
    pool: &SqlitePool,
    drain: Duration,
) -> Result<Conversion, SupervisorError> {
    convert_with(pool, drain, |lanes| {
        tracing::info!(
            ?lanes,
            "waiting for running legacy turns before recording the supervisor conversion"
        );
    })
    .await
}

/// [`convert_at_startup`], calling `waiting` with the lanes whose legacy turn is still running
/// each time it starts to wait for one of them to settle.
pub(crate) async fn convert_with(
    pool: &SqlitePool,
    drain: Duration,
    mut waiting: impl FnMut(&[String]),
) -> Result<Conversion, SupervisorError> {
    let deadline = tokio::time::Instant::now() + drain;
    record_history_mark(pool).await?;
    let stopped = record_stop(pool).await?;
    let mut conversion = Conversion {
        interrupted: mark_uncertain(pool, "pending").await?,
        ..Conversion::default()
    };
    loop {
        let settled = LEGACY_TURN_SETTLED.notified();
        tokio::pin!(settled);
        // Registered before the read: a settle that commits after the read still wakes the wait.
        settled.as_mut().enable();
        let running = lanes_with_proposal(pool, "sent").await?;
        if running.is_empty() {
            break;
        }
        waiting(&running);
        tokio::select! {
            _ = &mut settled => {}
            _ = tokio::time::sleep_until(deadline) => {
                conversion.expired = mark_uncertain(pool, "sent").await?;
                break;
            }
        }
    }
    let opened = record_open(pool).await?;
    conversion.converted = stopped;
    for supervisor_id in opened {
        if !conversion.converted.contains(&supervisor_id) {
            conversion.converted.push(supervisor_id);
        }
    }
    if conversion != Conversion::default() {
        tracing::info!(
            ?conversion,
            "the legacy supervision intake was converted at startup"
        );
    }
    Ok(conversion)
}

/// The pane `session_id` went idle after working: the legacy turn sent to it (the `sent`
/// proposal of a lane on that pane) has settled. Clears that proposal, as the old loop did when
/// the turn settled, and wakes a running [`convert_at_startup`]. It grades nothing, proposes
/// nothing and sends nothing. Returns whether a legacy turn settled.
pub async fn settle_legacy_turn(pool: &SqlitePool, session_id: &str) -> Result<bool, sqlx::Error> {
    let settled = sqlx::query(
        "UPDATE lane_goal SET proposal_text = NULL, proposal_gap_ids = NULL, proposal_state = NULL,
                proposal_request_id = NULL, proposal_at = NULL, updated_at = ?
          WHERE proposal_state = 'sent'
            AND lane_key IN (SELECT key FROM lanes WHERE omo_thread_id = ?)",
    )
    .bind(now_rfc3339())
    .bind(session_id)
    .execute(pool)
    .await?
    .rows_affected()
        > 0;
    if settled {
        LEGACY_TURN_SETTLED.notify_waiters();
    }
    Ok(settled)
}

async fn lanes_with_proposal(pool: &SqlitePool, state: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT lane_key FROM lane_goal WHERE proposal_state = ? ORDER BY lane_key")
        .bind(state)
        .fetch_all(pool)
        .await
}

/// Marks every legacy proposal in `state` `uncertain` in one commit; returns their lanes.
async fn mark_uncertain(pool: &SqlitePool, state: &str) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin_write().await?;
    let lanes: Vec<String> = sqlx::query_scalar(
        "SELECT lane_key FROM lane_goal WHERE proposal_state = ? ORDER BY lane_key",
    )
    .bind(state)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("UPDATE lane_goal SET proposal_state = 'uncertain', updated_at = ? WHERE proposal_state = ?")
        .bind(now_rfc3339())
        .bind(state)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(lanes)
}

const STOPPED_DETAIL: &str = "startup conversion: legacy owner turns, the legacy goal loop and the kibitzer lead wake no longer exist";
const ENABLED_DETAIL: &str =
    "startup conversion: the unified supervisor admits, dispatches and wakes";

/// The identities of an installation with legacy history, oldest first; none without history.
async fn identities_to_convert(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let history: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_legacy_history)")
            .fetch_one(pool)
            .await?;
    if !history {
        return Ok(Vec::new());
    }
    sqlx::query_scalar("SELECT supervisor_id FROM supervisor_identity ORDER BY created_at")
        .fetch_all(pool)
        .await
}

/// Records the legacy stop of every identity of an installation with legacy history. Returns
/// the identities it moved.
async fn record_stop(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let mut converted = Vec::new();
    for supervisor_id in identities_to_convert(pool).await? {
        let mut tx = pool.begin_write().await?;
        let now = now_rfc3339();
        let stopped = sqlx::query(
            "INSERT INTO supervisor_cutover(supervisor_id, legacy_intake, unified_intake, origin, updated_at)
             VALUES(?, 'stopped', 'closed', 'cutover', ?)
             ON CONFLICT(supervisor_id) DO UPDATE SET legacy_intake = 'stopped',
                 unified_intake = 'closed', origin = 'cutover', updated_at = excluded.updated_at
             WHERE supervisor_cutover.legacy_intake <> 'stopped'",
        )
        .bind(&supervisor_id)
        .bind(&now)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if stopped {
            log_step(
                &mut tx,
                &supervisor_id,
                "legacy_intake_stopped",
                STOPPED_DETAIL,
                &now,
            )
            .await?;
        }
        tx.commit().await?;
        if stopped {
            converted.push(supervisor_id);
        }
    }
    Ok(converted)
}

/// Records the unified open of every identity whose legacy stop is recorded, in a commit after
/// that stop. Returns the identities it moved.
async fn record_open(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let mut converted = Vec::new();
    for supervisor_id in identities_to_convert(pool).await? {
        let mut tx = pool.begin_write().await?;
        let now = now_rfc3339();
        let enabled = sqlx::query(
            "UPDATE supervisor_cutover SET unified_intake = 'open', origin = 'cutover', updated_at = ?
              WHERE supervisor_id = ? AND unified_intake <> 'open'",
        )
        .bind(&now)
        .bind(&supervisor_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if enabled {
            log_step(
                &mut tx,
                &supervisor_id,
                "unified_intake_enabled",
                ENABLED_DETAIL,
                &now,
            )
            .await?;
        }
        tx.commit().await?;
        if enabled {
            converted.push(supervisor_id);
        }
    }
    Ok(converted)
}

/// `hub_meta` key holding the highest lane rowid that is legacy history (see
/// [`legacy_history_lane`]). Written once, by the first conversion; never moved.
pub const LEGACY_LANE_MARK: &str = "supervisor_legacy_lane_mark";

/// On an installation with legacy history, records once which lanes are legacy history: every
/// lane created by the legacy intake's time, that is before a legacy stop an earlier binary
/// recorded, or, without one, before this first conversion. Lanes created later never are.
async fn record_history_mark(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR IGNORE INTO hub_meta(key, value)
         SELECT ?, CAST(COALESCE((SELECT MAX(l.rowid) FROM lanes l
             WHERE NOT EXISTS(SELECT 1 FROM supervisor_cutover_log WHERE step = 'legacy_intake_stopped')
                OR julianday(l.created_at) <= (SELECT julianday(MAX(created_at)) FROM supervisor_cutover_log
                                                WHERE step = 'legacy_intake_stopped')), 0) AS TEXT)
          WHERE EXISTS(SELECT 1 FROM supervisor_legacy_history)",
    )
    .bind(LEGACY_LANE_MARK)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether `lane_key` is legacy history: a lane the legacy intake owned (one that existed by the
/// mark [`convert_at_startup`] records, other than a cron remediation or tracker issue lane,
/// which the hub itself runs) that no adoption moved to the supervisor. Such a lane is never
/// driven, reopened or sent to again; only an adoption brings its work back. A hub without
/// legacy history has no mark and no such lane.
pub async fn legacy_history_lane(pool: &SqlitePool, lane_key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lanes l
          WHERE l.key = ?
            AND l.rowid <= (SELECT CAST(value AS INTEGER) FROM hub_meta WHERE key = ?)
            AND substr(l.key, 1, length(?)) <> ?
            AND substr(l.key, 1, length(?)) <> ?
            AND l.lead_session_key <> 'tracker'
            AND NOT EXISTS(SELECT 1 FROM supervisor_goals g WHERE g.lane_key = l.key)
            AND NOT EXISTS(SELECT 1 FROM supervisor_requests r WHERE r.source_message_id = ? || l.key))",
    )
    .bind(lane_key)
    .bind(LEGACY_LANE_MARK)
    .bind(super::LANE_KEY_PREFIX)
    .bind(super::LANE_KEY_PREFIX)
    .bind(crate::cron_remediate::LANE_KEY_PREFIX)
    .bind(crate::cron_remediate::LANE_KEY_PREFIX)
    .bind(super::ADOPT_MESSAGE_PREFIX)
    .fetch_one(pool)
    .await
}

async fn log_step(
    conn: &mut SqliteConnection,
    supervisor_id: &str,
    step: &str,
    detail: &str,
    at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO supervisor_cutover_log(supervisor_id, step, detail, created_at) VALUES(?,?,?,?)",
    )
    .bind(supervisor_id)
    .bind(step)
    .bind(detail)
    .bind(at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether the engine may take a new owner turn: ready with every required capability
/// ([`require_engine`]), or sleeping or cleanly exited without a fault, since the turn itself
/// relaunches it. An engine that exited early keeps its fault until its backoff ends and a launch
/// succeeds, so it takes no turn. Every chat adapter (Slack, Telegram) reads this one predicate.
pub fn takes_turns(health: Option<&SupervisorHealth>) -> bool {
    let Some(health) = health else {
        return false;
    };
    match health.state {
        HealthState::Sleeping | HealthState::Exited => health.fault.is_none(),
        _ => require_engine(Some(health)).is_ok(),
    }
}

/// Refuses new autonomy unless `health` is a ready mhc engine that advertises every required
/// capability. The error names the engine's own fault code (`MHC_CAPABILITY_MISSING`,
/// `MHC_NOT_RUNNING`, ...); there is no fallback engine and nothing else is consulted.
pub fn require_engine(health: Option<&SupervisorHealth>) -> Result<(), SupervisorError> {
    let Some(health) = health else {
        return Err(SupervisorError::EngineUnavailable {
            code: "MHC_NOT_RUNNING",
            detail: "no mhc supervisor engine is installed in this daemon (FERRYX_HUB_MHC_SUPERVISOR is off)".into(),
        });
    };
    if health.state != HealthState::Ready {
        let (code, detail) = match &health.fault {
            Some(fault) => (fault.code(), fault.to_string()),
            None => (
                "MHC_NOT_RUNNING",
                format!("the mhc supervisor engine is {:?}", health.state).to_lowercase(),
            ),
        };
        return Err(SupervisorError::EngineUnavailable { code, detail });
    }
    let missing: Vec<&str> = REQUIRED_CAPABILITIES
        .iter()
        .copied()
        .filter(|capability| !health.capabilities.iter().any(|have| have == capability))
        .collect();
    if !missing.is_empty() {
        return Err(SupervisorError::EngineUnavailable {
            code: "MHC_CAPABILITY_MISSING",
            detail: format!(
                "the mhc supervisor engine does not advertise {}",
                missing.join(", ")
            ),
        });
    }
    Ok(())
}

/// Whether the conversion of this installation is recorded: some identity's record shows the
/// legacy stop and the unified open. Read for status reporting only, never to route work.
pub async fn conversion_recorded(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_cutover
                        WHERE legacy_intake = 'stopped' AND unified_intake = 'open')",
    )
    .fetch_one(pool)
    .await
}

/// Records that this hub received legacy work by an omo import: provenance only, so the next
/// [`convert_at_startup`] records the conversion of an imported installation too.
pub async fn note_import(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR IGNORE INTO supervisor_legacy_history(id, source, detected_at) VALUES(1, 'import', ?)",
    )
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}
