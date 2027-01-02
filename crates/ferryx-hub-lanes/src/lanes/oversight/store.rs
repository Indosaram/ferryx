//! Persistence of lane oversight: the run row, its deadline, usage totals and status.
use ferryx_hub_work::store::Applied;
use sqlx::{SqliteConnection, SqlitePool};

use super::{deadline, Backend, Ceilings, LaneRef, Snapshot, Total, Totals};
use crate::error::Result;
use crate::lane_state::stop_clocks_in;
use crate::storage::WriteTx;

/// A persisted oversight row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub run: i64,
    pub backend: Backend,
    pub ended: bool,
    pub deadline_at_ms: Option<i64>,
    /// Since when the run's clocks stand still ([`stop_clocks_in`]).
    pub stopped_at_ms: Option<i64>,
    pub snapshot: Snapshot,
}

type RawRow = (
    (i64, String, i64, i64, i64, i64, i64, i64, i64),
    (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        i64,
        Option<i64>,
        Option<i64>,
    ),
);

const ROW_SQL: &str = "SELECT run, backend, ended, run_started_at_ms, last_progress_at_ms, reminders_sent,
    stall_alerted, ceiling_reported, waiting_on_owner, deadline_at_ms, wall_ceiling_min, token_ceiling,
    cost_ceiling_micros, stuck_alerted, fingerprint_at_ms, clocks_stopped_at_ms FROM lane_oversight WHERE lane_key = ?";

type FlatRow = (
    i64,
    String,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    i64,
    Option<i64>,
    Option<i64>,
);

fn split(flat: FlatRow) -> RawRow {
    let (a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p) = flat;
    ((a, b, c, d, e, f, g, h, i), (j, k, l, m, n, o, p))
}

fn row_of(raw: RawRow) -> Row {
    let (
        (run, backend, ended, started, progress, reminders, stall, ceiling, waiting),
        (deadline_at_ms, wall, tokens, cost, stuck, fingerprint_at, stopped_at_ms),
    ) = raw;
    Row {
        run,
        backend: Backend::parse(&backend),
        ended: ended != 0,
        deadline_at_ms,
        stopped_at_ms,
        snapshot: Snapshot {
            run_started_at_ms: started,
            last_progress_at_ms: progress,
            reminders_sent: reminders,
            stall_alerted: stall != 0,
            ceiling_reported: ceiling != 0,
            waiting_on_owner: waiting != 0,
            ceilings: Ceilings {
                wall_minutes: wall,
                tokens,
                cost_micros: cost,
            },
            stuck_alerted: stuck != 0,
            fingerprint_at_ms: fingerprint_at,
        },
    }
}

pub(super) async fn load(pool: &SqlitePool, lane: &str) -> sqlx::Result<Option<Row>> {
    let raw: Option<FlatRow> = sqlx::query_as(ROW_SQL)
        .bind(lane)
        .fetch_optional(pool)
        .await?;
    Ok(raw.map(split).map(row_of))
}

pub(super) async fn load_in(conn: &mut SqliteConnection, lane: &str) -> sqlx::Result<Option<Row>> {
    let raw: Option<FlatRow> = sqlx::query_as(ROW_SQL)
        .bind(lane)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(raw.map(split).map(row_of))
}

/// The current run of `lane`, creating run 1 with the default ceilings on first sight.
pub async fn ensure_run_in(
    conn: &mut SqliteConnection,
    lane: &str,
    now_ms: i64,
) -> sqlx::Result<i64> {
    sqlx::query(
        "INSERT INTO lane_oversight(lane_key, run, run_started_at_ms, last_progress_at_ms) VALUES(?, 1, ?, ?)
         ON CONFLICT(lane_key) DO NOTHING",
    )
    .bind(lane).bind(now_ms).bind(now_ms)
    .execute(&mut *conn)
    .await?;
    sqlx::query_scalar("SELECT run FROM lane_oversight WHERE lane_key = ?")
        .bind(lane)
        .fetch_one(&mut *conn)
        .await
}

/// Starts a new run of `lane` with the ceilings set at open: a fresh quiet clock and evidence set.
#[cfg(any(test, feature = "test-support"))]
pub async fn start_run(
    pool: &SqlitePool,
    lane: &str,
    ceilings: Ceilings,
    now_ms: i64,
) -> Result<i64> {
    let mut tx = pool.begin_write().await?;
    let run: i64 = sqlx::query_scalar(
        "INSERT INTO lane_oversight(lane_key, run, run_started_at_ms, last_progress_at_ms, wall_ceiling_min, token_ceiling, cost_ceiling_micros)
         VALUES(?, 1, ?, ?, ?, ?, ?)
         ON CONFLICT(lane_key) DO UPDATE SET run = run + 1, run_started_at_ms = excluded.run_started_at_ms,
             last_progress_at_ms = excluded.last_progress_at_ms, reminders_sent = 0, stall_alerted = 0,
             ceiling_reported = 0, waiting_on_owner = 0, ended = 0, deadline_at_ms = NULL, clocks_stopped_at_ms = NULL,
             stuck_alerted = 0, fingerprint = NULL, fingerprint_at_ms = NULL,
             wall_ceiling_min = excluded.wall_ceiling_min, token_ceiling = excluded.token_ceiling,
             cost_ceiling_micros = excluded.cost_ceiling_micros, token_allowance = NULL,
             cost_allowance_micros = NULL
         RETURNING run",
    )
    .bind(lane).bind(now_ms).bind(now_ms)
    .bind(ceilings.wall_minutes).bind(ceilings.tokens).bind(ceilings.cost_micros)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    super::poke();
    Ok(run)
}

/// Applies a report: new evidence restarts the quiet clock and re-arms reminders and the stall
/// alert; `waiting` marks the lane as waiting on the owner until the next report; `stopped` and
/// `finished` end oversight of the run. Recomputes the lane's one deadline. Returns the run's
/// last progress time.
pub async fn note_report_in(
    conn: &mut SqliteConnection,
    lane: &str,
    kind: crate::lanes::evidence::ReportKind,
    progress: bool,
    now_ms: i64,
) -> sqlx::Result<i64> {
    use crate::lanes::evidence::ReportKind;
    let waiting = kind == ReportKind::Waiting;
    let ended = matches!(kind, ReportKind::Stopped | ReportKind::Finished);
    if progress {
        sqlx::query(
            "UPDATE lane_oversight SET last_progress_at_ms = ?, reminders_sent = 0, stall_alerted = 0, stuck_alerted = 0
              WHERE lane_key = ?",
        )
        .bind(now_ms).bind(lane)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query("UPDATE lane_oversight SET waiting_on_owner = ?, ended = ? WHERE lane_key = ?")
        .bind(waiting)
        .bind(ended)
        .bind(lane)
        .execute(&mut *conn)
        .await?;
    let row = load_in(conn, lane).await?.ok_or(sqlx::Error::RowNotFound)?;
    store_deadline_in(conn, lane, &row, now_ms).await?;
    Ok(row.snapshot.last_progress_at_ms)
}

/// Stops the clocks of every run that is not one of `watched`.
pub(super) async fn stop_clocks_except(
    pool: &SqlitePool,
    watched: &[LaneRef],
    now_ms: i64,
) -> Result<()> {
    let going: Vec<String> = sqlx::query_scalar(
        "SELECT lane_key FROM lane_oversight
          WHERE ended = 0 AND clocks_stopped_at_ms IS NULL",
    )
    .fetch_all(pool)
    .await?;
    let unwatched: Vec<String> = going
        .into_iter()
        .filter(|key| !watched.iter().any(|lane| lane.key == *key))
        .collect();
    if unwatched.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin_write().await?;
    for lane in &unwatched {
        stop_clocks_in(&mut tx, lane, now_ms).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `hub_meta` key of the time of a recent pass, in epoch ms.
const PASS_KEY: &str = "lane_oversight_pass_at_ms";
/// How often the time of a pass is noted. Passes that noted nothing for twice as long did not run.
const PASS_NOTED_MS: i64 = 5 * super::MINUTE_MS;

/// Notes that a pass runs. When none ran for a while (the daemon or the computer was off, or the
/// hub moved to another one), the clocks of every run stand still since the last one noted.
/// Returns the releases of held lanes ([`release_ceiling_holds_in`]), to announce.
pub(super) async fn note_pass(pool: &SqlitePool, now_ms: i64) -> Result<Vec<Applied>> {
    let last: Option<i64> =
        sqlx::query_scalar("SELECT CAST(value AS INTEGER) FROM hub_meta WHERE key = ?")
            .bind(PASS_KEY)
            .fetch_optional(pool)
            .await?;
    if last.is_some_and(|last| (last..last + PASS_NOTED_MS).contains(&now_ms)) {
        return Ok(Vec::new());
    }
    let mut tx = pool.begin_write().await?;
    let released = match last {
        None => release_ceiling_holds_in(&mut tx, now_ms).await?,
        Some(last) if now_ms - last > 2 * PASS_NOTED_MS => {
            sqlx::query(
                "UPDATE lane_oversight
                    SET clocks_stopped_at_ms = MAX(?, run_started_at_ms), deadline_at_ms = NULL
                  WHERE ended = 0 AND clocks_stopped_at_ms IS NULL",
            )
            .bind(last)
            .execute(&mut *tx)
            .await?;
            Vec::new()
        }
        Some(_) => Vec::new(),
    };
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(PASS_KEY)
    .bind(now_ms.to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(released)
}

/// Releases the lanes an earlier build held at their ceiling while nothing of theirs ran: it
/// counted the time a goal waited for its grading or its next instruction. Only the first pass
/// on a database does this, as such a hold cannot be told from one after spent time. A released
/// run starts its time anew; the reminders it had stay sent. A goal that cannot be released stays
/// held and is logged; the others are released.
async fn release_ceiling_holds_in(
    conn: &mut SqliteConnection,
    now_ms: i64,
) -> Result<Vec<Applied>> {
    let held: Vec<(String, String)> = sqlx::query_as(
        "SELECT g.goal_id, g.lane_key FROM supervisor_goals g
           JOIN work_blocks b ON b.goal_id = g.goal_id
            AND b.kind = 'ceiling_pause' AND b.closed_at_ms IS NULL
          WHERE g.phase IN ('checking', 'queued')
            AND NOT EXISTS(SELECT 1 FROM work_blocks o WHERE o.goal_id = g.goal_id
                    AND o.kind = 'owner_pause' AND o.closed_at_ms IS NULL)",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut released = Vec::new();
    for (goal, lane) in &held {
        let mut one = sqlx::Connection::begin(&mut *conn).await?;
        match release_ceiling_hold(&mut one, lane, now_ms).await {
            Ok(applied) => {
                one.commit().await?;
                released.extend(applied);
            }
            Err(error) => {
                one.rollback().await?;
                tracing::warn!(%error, %goal, %lane, "a ceiling hold was not released");
            }
        }
    }
    Ok(released)
}

async fn release_ceiling_hold(
    conn: &mut SqliteConnection,
    lane: &str,
    now_ms: i64,
) -> Result<Option<Applied>> {
    let applied = crate::lanes::pause::resume_in(conn, lane).await?;
    crate::supervisor::hold::clear_active_in(conn, lane).await?;
    sqlx::query(
        "UPDATE lane_oversight SET run_started_at_ms = ?1, last_progress_at_ms = ?1,
                fingerprint = NULL, fingerprint_at_ms = NULL, ceiling_reported = 0,
                deadline_at_ms = NULL, clocks_stopped_at_ms = NULL
          WHERE lane_key = ?2",
    )
    .bind(now_ms)
    .bind(lane)
    .execute(conn)
    .await?;
    Ok(applied)
}

/// Gives a continued run its time anew and arms its ceiling again. A token or cost ceiling the run
/// has reached becomes the use so far plus what that ceiling first allowed.
pub(super) async fn rearm_ceiling(
    pool: &SqlitePool,
    lane: &str,
    run: i64,
    now_ms: i64,
) -> Result<Row> {
    let totals = totals(pool, lane, run).await?;
    let spent = |total| match total {
        Total::Known(spent) => Some(spent),
        Total::Unknown => None,
    };
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "UPDATE lane_oversight SET ceiling_reported = 0, run_started_at_ms = ?1, deadline_at_ms = NULL,
             clocks_stopped_at_ms = NULL,
             token_allowance = COALESCE(token_allowance, token_ceiling),
             token_ceiling = CASE WHEN token_ceiling <= ?2
                 THEN ?2 + COALESCE(token_allowance, token_ceiling) ELSE token_ceiling END,
             cost_allowance_micros = COALESCE(cost_allowance_micros, cost_ceiling_micros),
             cost_ceiling_micros = CASE WHEN cost_ceiling_micros <= ?3
                 THEN ?3 + COALESCE(cost_allowance_micros, cost_ceiling_micros)
                 ELSE cost_ceiling_micros END
          WHERE lane_key = ?4",
    )
    .bind(now_ms)
    .bind(spent(totals.tokens))
    .bind(spent(totals.cost_micros))
    .bind(lane)
    .execute(&mut *tx)
    .await?;
    let row = load_in(&mut tx, lane)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    tx.commit().await?;
    Ok(row)
}

/// Lets the stopped clocks of `lane`'s run go on: each moves by the time it stood still. One that
/// was set during the stop starts now.
pub(super) async fn restart_clocks(pool: &SqlitePool, lane: &str, now_ms: i64) -> Result<Row> {
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "UPDATE lane_oversight SET
             run_started_at_ms = MIN(?1, run_started_at_ms + ?1 - clocks_stopped_at_ms),
             last_progress_at_ms = MIN(?1, last_progress_at_ms + ?1 - clocks_stopped_at_ms),
             fingerprint_at_ms = MIN(?1, fingerprint_at_ms + ?1 - clocks_stopped_at_ms),
             clocks_stopped_at_ms = NULL
          WHERE lane_key = ?2 AND clocks_stopped_at_ms IS NOT NULL",
    )
    .bind(now_ms)
    .bind(lane)
    .execute(&mut *tx)
    .await?;
    let row = load_in(&mut tx, lane)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    tx.commit().await?;
    Ok(row)
}

pub(super) async fn store_deadline_in(
    conn: &mut SqliteConnection,
    lane: &str,
    row: &Row,
    now_ms: i64,
) -> sqlx::Result<Option<i64>> {
    let at = if row.ended {
        None
    } else if row.stopped_at_ms.is_some() {
        return Ok(None);
    } else {
        deadline(&row.snapshot, row.backend, now_ms)
    };
    if row.deadline_at_ms != at {
        sqlx::query("UPDATE lane_oversight SET deadline_at_ms = ? WHERE lane_key = ? AND deadline_at_ms IS NOT ?")
            .bind(at).bind(lane).bind(at)
            .execute(&mut *conn)
            .await?;
    }
    Ok(at)
}

/// Usage totals of a run. No record, or any record without the figure, is unknown.
pub async fn totals(pool: &SqlitePool, lane: &str, run: i64) -> Result<Totals> {
    let (rows, tokens_known, tokens, cost_known, cost): (i64, i64, Option<i64>, i64, Option<i64>) =
        sqlx::query_as(
            "SELECT COUNT(*), COUNT(tokens), SUM(tokens), COUNT(cost_micros), SUM(cost_micros)
           FROM lane_usage WHERE lane_key = ? AND run = ?",
        )
        .bind(lane)
        .bind(run)
        .fetch_one(pool)
        .await?;
    let total = |known: i64, sum: Option<i64>| match sum {
        Some(sum) if rows > 0 && known == rows => Total::Known(sum),
        _ => Total::Unknown,
    };
    Ok(Totals {
        tokens: total(tokens_known, tokens),
        cost_micros: total(cost_known, cost),
    })
}

/// Records a worker usage figure for the lane's current run. `None` is an unknown figure.
pub async fn record_usage(
    pool: &SqlitePool,
    lane: &str,
    tokens: Option<i64>,
    cost_micros: Option<i64>,
    now_ms: i64,
) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    let run = ensure_run_in(&mut tx, lane, now_ms).await?;
    sqlx::query("INSERT INTO lane_usage(lane_key, run, tokens, cost_micros, recorded_at_ms) VALUES(?,?,?,?,?)")
        .bind(lane).bind(run).bind(tokens).bind(cost_micros).bind(now_ms)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    super::poke();
    Ok(())
}

/// Records a typed cumulative usage reading of `source` (an agent transcript's own usage records,
/// an mhc RPC usage event) for the lane's current run, replacing that source's earlier reading.
/// `None` is an unknown figure: the run's total becomes unknown, never under a ceiling.
pub async fn record_usage_total(
    pool: &SqlitePool,
    lane: &str,
    source: &str,
    tokens: Option<i64>,
    cost_micros: Option<i64>,
    now_ms: i64,
) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    let run = ensure_run_in(&mut tx, lane, now_ms).await?;
    let changed = sqlx::query(
        "INSERT INTO lane_usage(lane_key, run, tokens, cost_micros, recorded_at_ms, source) VALUES(?,?,?,?,?,?)
         ON CONFLICT(lane_key, run, source) WHERE source IS NOT NULL DO UPDATE SET
             tokens = excluded.tokens, cost_micros = excluded.cost_micros, recorded_at_ms = excluded.recorded_at_ms
          WHERE lane_usage.tokens IS NOT excluded.tokens OR lane_usage.cost_micros IS NOT excluded.cost_micros",
    )
    .bind(lane).bind(run).bind(tokens).bind(cost_micros).bind(now_ms).bind(source)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    if changed > 0 {
        super::poke();
    }
    Ok(())
}

/// Stores the worktree fingerprint read this pass. A changed (or first) fingerprint restarts the
/// stuck rule's fingerprint window; `None` (unreadable) makes it unknown, which is never stuck.
pub(super) async fn note_fingerprint(
    pool: &SqlitePool,
    lane: &str,
    run: i64,
    fingerprint: Option<&str>,
    now_ms: i64,
) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    match fingerprint {
        Some(fingerprint) => {
            sqlx::query(
                "UPDATE lane_oversight SET fingerprint = ?, fingerprint_at_ms = ?
                  WHERE lane_key = ? AND run = ? AND (fingerprint IS NOT ? OR fingerprint_at_ms IS NULL)",
            )
            .bind(fingerprint).bind(now_ms).bind(lane).bind(run).bind(fingerprint)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            sqlx::query(
                "UPDATE lane_oversight SET fingerprint = NULL, fingerprint_at_ms = NULL
                  WHERE lane_key = ? AND run = ? AND (fingerprint IS NOT NULL OR fingerprint_at_ms IS NOT NULL)",
            )
                .bind(lane).bind(run)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// The oversight status of `lane`, or `None` before its first run.
pub async fn status(
    pool: &SqlitePool,
    lane: &str,
    now_ms: i64,
) -> Result<Option<super::OversightStatus>> {
    let mut conn = pool.acquire().await?;
    let Some(row) = load_in(&mut conn, lane).await? else {
        return Ok(None);
    };
    drop(conn);
    let totals = totals(pool, lane, row.run).await?;
    Ok(Some(super::status_of(&row, &totals, now_ms)))
}
