//! Storage retention, ported from omo-gateway (`storage/retention.rs`, `cron/store.rs`).
//! Without it the action-loop bookkeeping, watch notices, cron run history and the hub log
//! grow forever. Runs at boot and once a day.
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};

pub const DEFAULT_RETENTION_DAYS: i64 = 30;
pub const RETENTION_DAYS_ENV: &str = "OMON_STORAGE_RETENTION_DAYS";
pub const DEFAULT_CRON_RUNS_RETENTION_DAYS: i64 = 14;
pub const CRON_RUNS_RETENTION_DAYS_ENV: &str = "CRON_RUNS_RETENTION_DAYS";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub action_loop_seen: u64,
    pub action_loop_outcomes: u64,
    pub session_watch_notices: u64,
    pub watch_notice_bindings: u64,
    pub chat_outbox: u64,
    pub hub_log: u64,
    pub cron_runs: u64,
    /// Settled rows of [`SETTLED_LEDGERS`].
    pub ledgers: u64,
}

/// Ledgers whose rows end by themselves, with the time column their age is read from and the
/// condition under which a row is over.
const SETTLED_LEDGERS: [(&str, &str, &str); 8] = [
    ("outbound_overflow", "created_at", "flushed_at IS NOT NULL"),
    // A post that shows a question is what a reply to it is read by, and one after an open
    // question says that a bare number is no longer for it.
    (
        "chat_posts",
        "posted_at",
        "asks_json = '[]' AND NOT EXISTS (
            SELECT 1 FROM supervisor_questions q
             WHERE q.status = 'open' AND q.adapter = chat_posts.platform
               AND q.channel_id = chat_posts.channel_id
               AND julianday(q.created_at) <= julianday(chat_posts.posted_at))",
    ),
    ("judge_calls", "created_at", "1"),
    ("supervisor_model_calls", "created_at", "1"),
    // A pane turn's row (it names a harness) is what refuses a late retry of its message.
    ("supervisor_run_usage", "updated_at", "harness IS NULL"),
    ("supervisor_held_work", "held_at", "state = 'handed'"),
    ("report_suppressions", "created_at", "1"),
    ("owner_answer_obligations", "admitted_at", "1"),
];

/// Scratch directories a crash leaves behind in the hub directory.
const SCRATCH_PREFIXES: [&str; 2] = [".adopt-read-", ".checkpoint-staging-"];
/// Copies the engine makes of the supervisor profile's config each time it rewrites it.
const CONFIG_BACKUP_PREFIX: &str = "omo.jsonc.bak.";
const CONFIG_BACKUPS_KEPT: usize = 5;
/// Archived hub snapshots left by lease handovers (`hub.sqlite.pre-lease-<ts>`).
const PRE_LEASE_SUFFIX: &str = ".pre-lease-";
const PRE_LEASE_BACKUPS_KEPT: usize = 2;

impl PruneReport {
    pub fn total(&self) -> u64 {
        self.action_loop_seen
            + self.action_loop_outcomes
            + self.session_watch_notices
            + self.watch_notice_bindings
            + self.chat_outbox
            + self.hub_log
            + self.cron_runs
            + self.ledgers
    }
}

/// `OMON_STORAGE_RETENTION_DAYS`: a whole number of days, at least 1. Unset means 30.
pub fn parse_retention_days(value: Option<&str>) -> Result<i64> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(DEFAULT_RETENTION_DAYS);
    };
    match value.parse::<i64>() {
        Ok(days) if days >= 1 => Ok(days),
        _ => Err(HubError::message(format!(
            "{RETENTION_DAYS_ENV} must be a whole number of days of at least 1, got `{value}`"
        ))),
    }
}

/// `CRON_RUNS_RETENTION_DAYS`: a non-negative integer. Unset means 14; 0 keeps only live runs.
pub fn parse_cron_runs_retention_days(value: Option<&str>) -> Result<i64> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(DEFAULT_CRON_RUNS_RETENTION_DAYS);
    };
    match value.parse::<i64>() {
        Ok(days) if days >= 0 => Ok(days),
        _ => Err(HubError::message(format!(
            "{CRON_RUNS_RETENTION_DAYS_ENV} must be a non-negative integer, got `{value}`"
        ))),
    }
}

fn cutoff(now: DateTime<Utc>, days: i64) -> Result<String> {
    TimeDelta::try_days(days)
        .and_then(|span| now.checked_sub_signed(span))
        .map(|at| at.to_rfc3339())
        .ok_or_else(|| HubError::message(format!("retention of {days} days is out of range")))
}

/// Conservative ISO-8601 upper-bound string (`cutoff + 15h` in UTC `Z` format) used as an
/// index-friendly range pre-filter before `julianday(col) < julianday(?)`. Covers every Earth
/// timezone offset (up to UTC+14) and space-separated SQLite `datetime()` strings while keeping
/// exact semantic parity with `julianday(col) < julianday(cutoff)` across mixed timezones.
fn cutoff_upper_bound(now: DateTime<Utc>, days: i64) -> Result<String> {
    let span = TimeDelta::try_days(days)
        .ok_or_else(|| HubError::message(format!("retention of {days} days is out of range")))?;
    let pad = TimeDelta::try_hours(15)
        .ok_or_else(|| HubError::message("retention upper bound padding overflow"))?;
    now.checked_sub_signed(span)
        .and_then(|at| at.checked_add_signed(pad))
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .ok_or_else(|| HubError::message(format!("retention of {days} days is out of range")))
}

async fn delete_before(pool: &SqlitePool, sql: &str, cutoff: &str) -> Result<u64> {
    Ok(sqlx::query(sql)
        .bind(cutoff)
        .execute(pool)
        .await?
        .rows_affected())
}

async fn delete_before_indexed(
    pool: &SqlitePool,
    sql: &str,
    upper_bound: &str,
    cutoff: &str,
) -> Result<u64> {
    Ok(sqlx::query(sql)
        .bind(upper_bound)
        .bind(cutoff)
        .execute(pool)
        .await?
        .rows_affected())
}

pub async fn prune_older_than(
    pool: &SqlitePool,
    retention_days: i64,
    cron_runs_days: i64,
    now: DateTime<Utc>,
) -> Result<PruneReport> {
    if retention_days < 1 {
        return Err(HubError::message(format!(
            "storage retention days must be at least 1, got {retention_days}"
        )));
    }
    if cron_runs_days < 0 {
        return Err(HubError::message(
            "cron run retention days must be non-negative",
        ));
    }
    let cut = cutoff(now, retention_days)?;
    let cut_hi = cutoff_upper_bound(now, retention_days)?;
    // Only seen-markers whose inbox row is gone; a live row keeps its marker so it is
    // never surfaced twice.
    let action_loop_seen = delete_before_indexed(
        pool,
        "DELETE FROM action_loop_seen
          WHERE seen_at < ? AND julianday(seen_at) < julianday(?)
            AND (
              (item_key LIKE 'inbox:%' AND NOT EXISTS (
                  SELECT 1 FROM inbox_items i WHERE action_loop_seen.item_key = 'inbox:' || i.id))
              OR (item_key LIKE 'lane_event:%' AND NOT EXISTS (
                  SELECT 1 FROM lane_events e WHERE action_loop_seen.item_key = 'lane_event:' || e.id))
            )",
        &cut_hi,
        &cut,
    )
    .await?;
    let action_loop_outcomes = delete_before_indexed(
        pool,
        "DELETE FROM action_loop_outcomes
          WHERE status IN ('verified', 'failed')
            AND updated_at < ? AND julianday(updated_at) < julianday(?)",
        &cut_hi,
        &cut,
    )
    .await?;
    let session_watch_notices = delete_before_indexed(
        pool,
        "DELETE FROM session_watch_notices
          WHERE sent_at < ? AND julianday(sent_at) < julianday(?)",
        &cut_hi,
        &cut,
    )
    .await?;
    let watch_notice_bindings = delete_before_indexed(
        pool,
        "DELETE FROM watch_notice_bindings
          WHERE created_at < ? AND julianday(created_at) < julianday(?)",
        &cut_hi,
        &cut,
    )
    .await?;
    let chat_outbox = delete_before_indexed(
        pool,
        "DELETE FROM chat_outbox
          WHERE (delivered_at IS NOT NULL OR cancelled_at IS NOT NULL OR failed_at IS NOT NULL
                 OR send_uncertain_at IS NOT NULL)
            AND created_at < ? AND julianday(created_at) < julianday(?)
            AND NOT EXISTS (SELECT 1 FROM turn_failure_notices t WHERE t.outbox_id = chat_outbox.id)
            AND NOT EXISTS (SELECT 1 FROM supervisor_goal_reports g WHERE g.outbox_id = chat_outbox.id)",
        &cut_hi,
        &cut,
    )
    .await?;
    let mut ledgers = 0;
    for (table, at, over) in SETTLED_LEDGERS {
        ledgers += delete_before_indexed(
            pool,
            &format!(
                "DELETE FROM {table} WHERE {over} AND {at} < ? AND julianday({at}) < julianday(?)"
            ),
            &cut_hi,
            &cut,
        )
        .await?;
    }
    let hub_log = delete_before_indexed(
        pool,
        "DELETE FROM hub_log WHERE at < ? AND julianday(at) < julianday(?)",
        &cut_hi,
        &cut,
    )
    .await?;
    let cron_runs = delete_before(
        pool,
        "DELETE FROM cron_runs
          WHERE status IN ('succeeded', 'failed')
            AND julianday(COALESCE(finished_at, started_at)) < julianday(?)",
        &cutoff(now, cron_runs_days)?,
    )
    .await?;
    Ok(PruneReport {
        action_loop_seen,
        action_loop_outcomes,
        session_watch_notices,
        watch_notice_bindings,
        chat_outbox,
        hub_log,
        cron_runs,
        ledgers,
    })
}

/// Removes what crashes and engine launches leave in `hub_dir`: scratch directories older than
/// a day, old `hub.sqlite.pre-move-*` / `hub.sqlite.pre-lease-*` backup groups beyond the newest
/// retained copies, and all but the newest [`CONFIG_BACKUPS_KEPT`] config backups. Blocking.
fn sweep_files(hub_dir: &Path, now: std::time::SystemTime) -> std::io::Result<usize> {
    let mut removed = 0;
    for entry in std::fs::read_dir(hub_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let scratch = SCRATCH_PREFIXES
            .iter()
            .any(|prefix| name.to_string_lossy().starts_with(prefix));
        let old = now
            .duration_since(entry.metadata()?.modified()?)
            .is_ok_and(|age| age > std::time::Duration::from_secs(24 * 60 * 60));
        if scratch && old {
            std::fs::remove_dir_all(entry.path())?;
            removed += 1;
        }
    }
    let live_db = hub_dir.join("hub.sqlite");
    removed += ferryx_hub_core::staged_swap::prune_pre_move_backups(
        &live_db,
        ferryx_hub_core::staged_swap::PRE_MOVE_BACKUPS_KEPT,
    )?;
    removed += ferryx_hub_core::staged_swap::prune_stamped_backups(
        &live_db,
        PRE_LEASE_SUFFIX,
        PRE_LEASE_BACKUPS_KEPT,
    )?;
    let profile = hub_dir
        .join(crate::supervisor::legacy_profile::PROFILE_DIRNAME)
        .join(".omo");
    let mut backups: Vec<PathBuf> = match std::fs::read_dir(&profile) {
        Ok(entries) => entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(CONFIG_BACKUP_PREFIX))
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(removed),
        Err(error) => return Err(error),
    };
    // The name ends in the time it was made, so it sorts by age.
    backups.sort();
    for path in backups.iter().rev().skip(CONFIG_BACKUPS_KEPT) {
        std::fs::remove_file(path)?;
        removed += 1;
    }
    Ok(removed)
}

/// One sweep with the configured windows. A bad env value is reported, not guessed around.
pub async fn prune(pool: &SqlitePool, now: DateTime<Utc>) -> Result<PruneReport> {
    let days = parse_retention_days(crate::hub_env::var(RETENTION_DAYS_ENV).ok().as_deref())?;
    let runs = parse_cron_runs_retention_days(
        crate::hub_env::var(CRON_RUNS_RETENTION_DAYS_ENV)
            .ok()
            .as_deref(),
    )?;
    prune_older_than(pool, days, runs, now).await
}

/// Boot sweep, then one a day, for the life of the hub.
pub async fn serve(pool: SqlitePool, hub_dir: PathBuf) {
    loop {
        let dir = hub_dir.clone();
        let swept = crate::running_bot::spawn_blocking(move || {
            sweep_files(&dir, std::time::SystemTime::now())
        })
        .await;
        match swept.map_err(std::io::Error::other).and_then(|swept| swept) {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "leftover hub files removed"),
            Err(error) => tracing::warn!(%error, "leftover hub files were not removed"),
        }
        match prune(&pool, Utc::now()).await {
            Ok(report) => {
                tracing::info!(
                    total = report.total(),
                    action_loop = report.action_loop_seen,
                    outcomes = report.action_loop_outcomes,
                    notices = report.session_watch_notices,
                    outbox = report.chat_outbox,
                    hub_log = report.hub_log,
                    cron_runs = report.cron_runs,
                    ledgers = report.ledgers,
                    "storage retention sweep"
                );
                if report.total() > 0 {
                    if let Err(error) = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
                        .execute(&pool)
                        .await
                    {
                        tracing::warn!(%error, "post-retention wal_checkpoint failed");
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "storage retention sweep failed"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_values_follow_omo() {
        assert_eq!(parse_retention_days(None).unwrap(), 30);
        assert_eq!(parse_retention_days(Some("90")).unwrap(), 90);
        for bad in ["0", "-1", "x", "1.5"] {
            assert!(parse_retention_days(Some(bad)).is_err(), "{bad}");
        }
        assert_eq!(parse_cron_runs_retention_days(None).unwrap(), 14);
        assert_eq!(parse_cron_runs_retention_days(Some("0")).unwrap(), 0);
        assert!(parse_cron_runs_retention_days(Some("-1")).is_err());
    }

    #[tokio::test]
    async fn finished_digest_rows_are_pruned_without_losing_pending_delivery() {
        // Given old delivered, cancelled, and pending digests with child receipts.
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let old = (now - TimeDelta::days(40)).to_rfc3339();
        let mut pending = 0;
        for (day, delivered, cancelled) in [
            ("2026-09-18", Some(&old), None),
            ("2026-09-19", None, Some(&old)),
            ("2026-09-20", None, None),
        ] {
            let id = sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at, delivered_at, cancelled_at) VALUES('owner', 'slack', 'digest', ?, ?, ?)")
                .bind(&old).bind(delivered).bind(cancelled).execute(&pool).await.unwrap().last_insert_rowid();
            sqlx::query("INSERT INTO report_digest_deliveries(day, outbox_id) VALUES(?, ?)")
                .bind(day)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO report_delivery_parts(outbox_id, report_id, report_json) VALUES(?, ?, '{}')")
                .bind(id).bind(day).execute(&pool).await.unwrap();
            if delivered.is_none() && cancelled.is_none() {
                pending = id;
            }
        }

        // When retention removes finished rows.
        let report = prune_older_than(&pool, 30, 14, now).await.unwrap();

        // Then both finished digests and their children are gone; pending work remains.
        assert_eq!(report.chat_outbox, 2);
        let outbox: Vec<i64> = sqlx::query_scalar("SELECT id FROM chat_outbox")
            .fetch_all(&pool)
            .await
            .unwrap();
        let receipts: Vec<i64> =
            sqlx::query_scalar("SELECT outbox_id FROM report_digest_deliveries")
                .fetch_all(&pool)
                .await
                .unwrap();
        let parts: Vec<i64> = sqlx::query_scalar("SELECT outbox_id FROM report_delivery_parts")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(outbox, vec![pending]);
        assert_eq!(receipts, vec![pending]);
        assert_eq!(parts, vec![pending]);
    }

    #[tokio::test]
    async fn a_turn_recorded_before_cleanup_is_not_counted_again() {
        use crate::supervisor::usage_limits::{record_turn, today};
        let pool = crate::storage::memory().await.unwrap();
        record_turn(&pool, "m1", None, "h", Some(40)).await.unwrap();
        sqlx::query("UPDATE supervisor_run_usage SET updated_at = '2000-01-01T00:00:00Z'")
            .execute(&pool)
            .await
            .unwrap();
        prune_older_than(&pool, 30, 14, Utc::now()).await.unwrap();
        record_turn(&pool, "m1", None, "h", Some(40)).await.unwrap();
        assert_eq!(today(&pool, Utc::now()).await.unwrap().total(), 0);
    }

    #[tokio::test]
    async fn only_finished_old_rows_are_pruned() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        let old = (now - TimeDelta::days(40)).to_rfc3339();
        let mid = (now - TimeDelta::days(20)).to_rfc3339();
        let new = now.to_rfc3339();
        for (id, status, started) in [
            ("old-ok", "succeeded", &old),
            ("old-running", "running", &old),
            ("mid-failed", "failed", &mid),
            ("new-ok", "succeeded", &new),
        ] {
            sqlx::query(
                "INSERT INTO cron_runs(id, job_id, status, started_at) VALUES(?, 'j', ?, ?)",
            )
            .bind(id)
            .bind(status)
            .bind(started)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO action_loop_outcomes(item_key, kind, source, line, status, enqueued_at, updated_at) VALUES('inbox:a','k','mail','l','verified',?,?), ('inbox:b','k','mail','l','enqueued',?,?)")
            .bind(&old).bind(&old).bind(&old).bind(&old)
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO action_loop_seen(item_key, seen_at) VALUES('inbox:gone', ?), ('other:x', ?)")
            .bind(&old).bind(&old)
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO session_watch_notices(dedupe_key, target, kind, sent_at) VALUES('d1','t','k',?), ('d2','t','k',?)")
            .bind(&old).bind(&new)
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO watch_notice_bindings(alert_ref, target, kind, created_at) VALUES('old','t','k',?), ('new','t','k',?)")
            .bind(&old).bind(&new)
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at, delivered_at) VALUES('k','slack','sent',?,?), ('k','slack','unsent',?,NULL)")
            .bind(&old).bind(&old).bind(&old)
            .execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO hub_log(at, level, message) VALUES(?, 'info', 'old'), (?, 'info', 'new')",
        )
        .bind(&old)
        .bind(&new)
        .execute(&pool)
        .await
        .unwrap();

        let report = prune_older_than(&pool, 30, 14, now).await.unwrap();
        assert_eq!(
            report,
            PruneReport {
                action_loop_seen: 1,
                action_loop_outcomes: 1,
                session_watch_notices: 1,
                watch_notice_bindings: 1,
                chat_outbox: 1,
                hub_log: 1,
                cron_runs: 2,
                ledgers: 0,
            }
        );
        let runs: Vec<String> = sqlx::query_scalar("SELECT id FROM cron_runs ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(runs, vec!["new-ok", "old-running"]);
        let unsent: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox WHERE delivered_at IS NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(unsent, 1, "an undelivered reply is never pruned");
    }

    #[tokio::test]
    async fn prune_handles_mixed_timezones_and_space_datetimes_accurately() {
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // Cutoff is 2026-09-30T12:00:00Z (30 days prior).
        let cases = [
            // Strictly older across UTC Z, +00:00, +09:00, -09:00, and SQLite space format:
            ("2026-09-30T11:59:59Z", "old-utc-z"),
            ("2026-09-30T11:59:59+00:00", "old-utc-offset"),
            ("2026-09-30T20:59:59+09:00", "old-kst"),
            ("2026-09-30T02:59:59-09:00", "old-akdt"),
            ("2026-09-30 11:59:59", "old-space"),
            // Strictly newer across negative offset (lexicographically earlier date!), +09:00, and 'now':
            ("2026-09-30T03:00:01-09:00", "new-akdt"),
            ("2026-09-30T21:00:01+09:00", "new-kst"),
            ("2026-09-30T12:00:01+00:00", "new-utc-offset"),
            ("now", "literal-now"),
        ];
        for (at, msg) in cases {
            sqlx::query("INSERT INTO hub_log(at, level, message) VALUES(?, 'info', ?)")
                .bind(at)
                .bind(msg)
                .execute(&pool)
                .await
                .unwrap();
        }
        let report = prune_older_than(&pool, 30, 14, now).await.unwrap();
        assert_eq!(report.hub_log, 5);
        let remaining: Vec<String> =
            sqlx::query_scalar("SELECT message FROM hub_log ORDER BY message")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            remaining,
            vec!["literal-now", "new-akdt", "new-kst", "new-utc-offset"]
        );
    }

    #[test]
    fn sweep_files_prunes_old_pre_move_and_pre_lease_keeping_safety_copies() {
        let dir =
            std::env::temp_dir().join(format!("ferryx-retention-sweep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for stamp in ["100", "200", "300", "400"] {
            std::fs::write(dir.join(format!("hub.sqlite.pre-move-{stamp}")), b"m").unwrap();
            std::fs::write(dir.join(format!("hub.sqlite.pre-lease-{stamp}")), b"l").unwrap();
        }
        let removed = sweep_files(&dir, std::time::SystemTime::now()).unwrap();
        assert_eq!(removed, 4);
        assert!(dir.join("hub.sqlite.pre-move-300").exists());
        assert!(dir.join("hub.sqlite.pre-move-400").exists());
        assert!(!dir.join("hub.sqlite.pre-move-100").exists());
        assert!(!dir.join("hub.sqlite.pre-move-200").exists());
        assert!(dir.join("hub.sqlite.pre-lease-300").exists());
        assert!(dir.join("hub.sqlite.pre-lease-400").exists());
        assert!(!dir.join("hub.sqlite.pre-lease-100").exists());
        assert!(!dir.join("hub.sqlite.pre-lease-200").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_retention_prune_100k_rows() {
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut tx = pool.begin().await.unwrap();
        for i in 0..100_000i64 {
            let days_ago = if i < 200 { 45 } else { i % 20 };
            let at = (now - TimeDelta::days(days_ago)).to_rfc3339();
            sqlx::query("INSERT INTO hub_log(at, level, message) VALUES(?, 'info', 'x')")
                .bind(at)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        let start = std::time::Instant::now();
        let report = prune_older_than(&pool, 30, 14, now).await.unwrap();
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH hub_retention_prune_100k total_ms={elapsed_ms:.3} pruned={}",
            report.hub_log
        );
        assert_eq!(report.hub_log, 200);
    }
}
