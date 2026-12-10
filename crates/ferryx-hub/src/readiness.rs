//! Disk pressure, matching the omo-gateway health classes.
pub const DISK_DEGRADED_PERCENT: f64 = 90.0;
pub const DISK_BYTES_PER_MB: u64 = 1024 * 1024;
pub const DISK_CRITICAL_FREE_FLOOR_MB: u64 = 256;
pub const DISK_CRITICAL_PERCENT_FLOOR: f64 = 95.0;
pub const DISK_CRITICAL_HEADROOM_MB: u64 = 1024;
pub const DISK_ELEVATED_FREE_FLOOR_MB: u64 = 512;
pub const DISK_ELEVATED_PERCENT_FLOOR: f64 = 85.0;
pub const DISK_ELEVATED_HEADROOM_MB: u64 = 4096;

/// `ok`, `elevated`, `critical`, or `unknown`. Unreadable or zero-capacity disks are unknown.
pub fn classify_disk_pressure(total_bytes: Option<u64>, free_bytes: Option<u64>) -> &'static str {
    let (Some(total), Some(free)) = (total_bytes, free_bytes) else {
        return "unknown";
    };
    if total == 0 || free > total {
        return "unknown";
    }
    let total_mb = total / DISK_BYTES_PER_MB;
    let free_mb = free / DISK_BYTES_PER_MB;
    if total_mb == 0 || free_mb > total_mb {
        return "unknown";
    }
    let used_percent = (1.0 - (free_mb as f64 / total_mb as f64)) * 100.0;
    if free_mb < DISK_CRITICAL_FREE_FLOOR_MB
        || (used_percent >= DISK_CRITICAL_PERCENT_FLOOR && free_mb < DISK_CRITICAL_HEADROOM_MB)
    {
        "critical"
    } else if free_mb < DISK_ELEVATED_FREE_FLOOR_MB
        || (used_percent >= DISK_ELEVATED_PERCENT_FLOOR && free_mb < DISK_ELEVATED_HEADROOM_MB)
    {
        "elevated"
    } else {
        "ok"
    }
}

/// `statvfs` is POSIX-only, so non-unix targets report no sample and the caller
/// classifies the disk as `unknown`, matching the `/proc`-based load and memory
/// probes in `lanes::guard`.
#[cfg(not(unix))]
pub fn disk_sample(_path: &std::ffi::CStr) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
pub fn disk_sample(path: &std::ffi::CStr) -> Option<(u64, u64)> {
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    let rc = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    // `fsblkcnt_t` is already `u64` on Linux and narrower on other targets.
    #[allow(clippy::unnecessary_cast)]
    let frsize = stat.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)]
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    #[allow(clippy::unnecessary_cast)]
    let free = (stat.f_bavail as u64).saturating_mul(frsize);
    Some((total, free))
}

// ---------------------------------------------------------------------------------------
// Liveness: pipelines that take work in and never complete it
// ---------------------------------------------------------------------------------------

/// Claims older than this count toward `SUPERVISOR_DISPATCH_STALLED`.
pub const DISPATCH_STALL_WINDOW_DAYS: i64 = 7;
/// A claim this fresh may still be starting, so it is not evidence of a stall yet.
pub const DISPATCH_START_GRACE_MINUTES: i64 = 15;
/// An enabled cron job with at least this many failures in a row is `CRON_JOB_FAILING`.
pub const CRON_FAILING_THRESHOLD: i64 = 3;
/// An action-loop item still `enqueued` after this long is `ACTION_LOOP_UNDELIVERED`.
pub const ACTION_LOOP_UNDELIVERED_HOURS: i64 = 24;

pub const SUPERVISOR_DISPATCH_STALLED: &str = "SUPERVISOR_DISPATCH_STALLED";
pub const CRON_JOB_PAUSED: &str = "CRON_JOB_PAUSED";
pub const CRON_JOB_FAILING: &str = "CRON_JOB_FAILING";
pub const ACTION_LOOP_UNDELIVERED: &str = "ACTION_LOOP_UNDELIVERED";
pub const MODEL_FALLBACK_SAME_AS_PRIMARY: &str = "MODEL_FALLBACK_SAME_AS_PRIMARY";

/// One failing liveness check: a stable code, the number of rows (or models) behind it, and a
/// one-line explanation for the owner.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LivenessIssue {
    pub code: &'static str,
    pub count: i64,
    pub detail: String,
}

/// Every liveness check: the database pipelines and the model fallback chain. An empty list
/// means nothing is stuck; any entry makes hub status `degraded`.
pub async fn liveness(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<LivenessIssue> {
    let mut issues = pipeline_issues(pool, now).await;
    issues.extend(model_fallback_issue());
    issues
}

/// The database checks. A query that fails (a table missing on an old schema) skips its check
/// and is logged: readiness never turns a read error into a false alarm or a panic.
pub async fn pipeline_issues(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<LivenessIssue> {
    let mut issues = Vec::new();
    match dispatch_stall(pool, now).await {
        Ok(issue) => issues.extend(issue),
        Err(error) => tracing::warn!(%error, "readiness: supervisor dispatch check skipped"),
    }
    match cron_issues(pool).await {
        Ok(found) => issues.extend(found),
        Err(error) => tracing::warn!(%error, "readiness: cron check skipped"),
    }
    match action_loop_undelivered(pool, now).await {
        Ok(issue) => issues.extend(issue),
        Err(error) => tracing::warn!(%error, "readiness: action loop check skipped"),
    }
    issues
}

/// Dispatches claimed in the last seven days (outside the start grace) of which none reached
/// `started` or `settled`.
async fn dispatch_stall(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<LivenessIssue>, sqlx::Error> {
    let since = (now - chrono::Duration::days(DISPATCH_STALL_WINDOW_DAYS)).to_rfc3339();
    let settled_by = (now - chrono::Duration::minutes(DISPATCH_START_GRACE_MINUTES)).to_rfc3339();
    let (claimed, reached): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*),
                COALESCE(SUM(started_at IS NOT NULL OR settled_at IS NOT NULL
                             OR state IN ('started','settled')), 0)
           FROM supervisor_dispatches
          WHERE claimed_at IS NOT NULL AND claimed_at >= ? AND claimed_at < ?",
    )
    .bind(&since)
    .bind(&settled_by)
    .fetch_one(pool)
    .await?;
    Ok((claimed > 0 && reached == 0).then(|| LivenessIssue {
        code: SUPERVISOR_DISPATCH_STALLED,
        count: claimed,
        detail: format!(
            "{claimed} supervisor dispatch(es) claimed in the last 7 days and none started"
        ),
    }))
}

/// Jobs the breaker paused, and enabled jobs failing in a row.
async fn cron_issues(pool: &sqlx::SqlitePool) -> Result<Vec<LivenessIssue>, sqlx::Error> {
    let (paused, failing): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(COALESCE(
                    CASE WHEN json_valid(payload_json)
                         THEN json_extract(payload_json, '$.paused_reason') END, '') <> ''), 0),
                COALESCE(SUM(enabled = 1 AND consecutive_failures >= ?), 0)
           FROM scheduled_jobs",
    )
    .bind(CRON_FAILING_THRESHOLD)
    .fetch_one(pool)
    .await?;
    let mut issues = Vec::new();
    if paused > 0 {
        issues.push(LivenessIssue {
            code: CRON_JOB_PAUSED,
            count: paused,
            detail: format!("{paused} cron job(s) paused by the failure breaker"),
        });
    }
    if failing > 0 {
        issues.push(LivenessIssue {
            code: CRON_JOB_FAILING,
            count: failing,
            detail: format!(
                "{failing} enabled cron job(s) failed {CRON_FAILING_THRESHOLD} or more times in a row"
            ),
        });
    }
    Ok(issues)
}

/// Action-loop items still `enqueued` (never delivered) after 24 h.
async fn action_loop_undelivered(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<LivenessIssue>, sqlx::Error> {
    let cutoff = (now - chrono::Duration::hours(ACTION_LOOP_UNDELIVERED_HOURS)).to_rfc3339();
    let stale: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM action_loop_outcomes WHERE status = 'enqueued' AND enqueued_at < ?",
    )
    .bind(&cutoff)
    .fetch_one(pool)
    .await?;
    Ok((stale > 0).then(|| LivenessIssue {
        code: ACTION_LOOP_UNDELIVERED,
        count: stale,
        detail: format!("{stale} action-loop item(s) enqueued for more than 24h without delivery"),
    }))
}

/// `MODEL_FALLBACK_SAME_AS_PRIMARY` from the hub environment.
fn model_fallback_issue() -> Option<LivenessIssue> {
    // TODO(merge): use model_policy::fallback_is_degenerate
    let read = |key: &str| crate::hub_env::var(key).ok();
    let fallbacks = read("OMON_OMO_FALLBACK_MODEL").unwrap_or_default();
    let count = fallback_models(&fallbacks).len() as i64;
    fallback_is_degenerate_from(
        read("OMON_DEFAULT_MODEL").as_deref(),
        read("OMON_BACKGROUND_MODEL").as_deref(),
        &fallbacks,
    )
    .then(|| LivenessIssue {
        code: MODEL_FALLBACK_SAME_AS_PRIMARY,
        count,
        detail: "every OMON_OMO_FALLBACK_MODEL entry equals the primary or background model"
            .to_owned(),
    })
}

fn fallback_models(raw: &str) -> Vec<&str> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect()
}

/// True when fallbacks are configured and every one of them is the primary
/// (`OMON_DEFAULT_MODEL`) or the background model, so a fallback never reaches another model.
fn fallback_is_degenerate_from(
    primary: Option<&str>,
    background: Option<&str>,
    fallbacks: &str,
) -> bool {
    let known: Vec<&str> = [primary, background]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    let configured = fallback_models(fallbacks);
    !configured.is_empty() && configured.iter().all(|model| known.contains(model))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn liveness_pool() -> sqlx::SqlitePool {
        let pool = crate::storage::memory().await.expect("memory migrations apply");
        // One connection: seed dispatches without the goal/supervisor/project chain.
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .expect("foreign keys off");
        pool
    }

    fn codes(issues: &[LivenessIssue]) -> Vec<&'static str> {
        issues.iter().map(|issue| issue.code).collect()
    }

    async fn seed_dispatch(
        pool: &sqlx::SqlitePool,
        ordinal: i64,
        state: &str,
        claimed_at: &str,
        started_at: Option<&str>,
    ) {
        let (run, session) = if matches!(state, "started" | "settled") {
            (Some("run"), Some("session"))
        } else {
            (None, None)
        };
        sqlx::query(
            "INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id,
                    generation, instruction, state, run_id, provider_session_id, claimed_at,
                    started_at, created_at, updated_at)
             VALUES('g1', 1, ?, ?, ?, 'do it', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(ordinal)
        .bind(format!("req-{ordinal}"))
        .bind(ordinal)
        .bind(state)
        .bind(run)
        .bind(session)
        .bind(claimed_at)
        .bind(started_at)
        .bind(claimed_at)
        .bind(claimed_at)
        .execute(pool)
        .await
        .expect("seed dispatch");
    }

    async fn seed_job(pool: &sqlx::SqlitePool, id: &str, enabled: i64, failures: i64, payload: &str) {
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, consecutive_failures)
             VALUES(?, 'every 2h', ?, ?, ?)",
        )
        .bind(id)
        .bind(payload)
        .bind(enabled)
        .bind(failures)
        .execute(pool)
        .await
        .expect("seed job");
    }

    async fn seed_outcome(pool: &sqlx::SqlitePool, key: &str, status: &str, enqueued_at: &str) {
        sqlx::query(
            "INSERT INTO action_loop_outcomes(item_key, kind, source, line, status, attempts, enqueued_at, updated_at)
             VALUES(?, 'pr', 'github', 'line', ?, 1, ?, ?)",
        )
        .bind(key)
        .bind(status)
        .bind(enqueued_at)
        .bind(enqueued_at)
        .execute(pool)
        .await
        .expect("seed outcome");
    }

    fn ago(now: chrono::DateTime<chrono::Utc>, minutes: i64) -> String {
        (now - chrono::Duration::minutes(minutes)).to_rfc3339()
    }

    #[tokio::test]
    async fn a_clean_database_reports_no_liveness_issue() {
        let pool = liveness_pool().await;
        assert!(pipeline_issues(&pool, chrono::Utc::now()).await.is_empty());
    }

    #[tokio::test]
    async fn dispatches_that_never_start_are_stalled() {
        let pool = liveness_pool().await;
        let now = chrono::Utc::now();
        seed_dispatch(&pool, 1, "released", &ago(now, 60 * 24), None).await;
        seed_dispatch(&pool, 2, "released", &ago(now, 60), None).await;
        // Older than the window and inside the start grace: neither is evidence.
        seed_dispatch(&pool, 3, "released", &ago(now, 60 * 24 * 8), None).await;
        seed_dispatch(&pool, 4, "claimed", &ago(now, 1), None).await;
        let issues = pipeline_issues(&pool, now).await;
        assert_eq!(codes(&issues), vec![SUPERVISOR_DISPATCH_STALLED]);
        assert_eq!(issues[0].count, 2);

        // One dispatch that started clears the stall.
        let claimed = ago(now, 30);
        seed_dispatch(&pool, 5, "started", &claimed, Some(&claimed)).await;
        assert!(pipeline_issues(&pool, now).await.is_empty());
    }

    #[tokio::test]
    async fn paused_and_failing_cron_jobs_are_reported() {
        let pool = liveness_pool().await;
        seed_job(&pool, "healthy", 1, 0, "{}").await;
        seed_job(&pool, "flaky", 1, 2, "{}").await;
        seed_job(&pool, "owner-paused", 0, 9, "{}").await;
        seed_job(&pool, "bad-json", 1, 0, "not json").await;
        let now = chrono::Utc::now();
        assert!(pipeline_issues(&pool, now).await.is_empty());

        seed_job(
            &pool,
            "publish",
            0,
            5,
            r#"{"paused_reason":"uncertain_publish","paused_at":"2026-12-10T00:00:00+00:00"}"#,
        )
        .await;
        seed_job(&pool, "failing", 1, 3, "{}").await;
        let issues = pipeline_issues(&pool, now).await;
        assert_eq!(codes(&issues), vec![CRON_JOB_PAUSED, CRON_JOB_FAILING]);
        assert!(issues.iter().all(|issue| issue.count == 1));
    }

    #[tokio::test]
    async fn action_loop_items_enqueued_past_a_day_are_undelivered() {
        let pool = liveness_pool().await;
        let now = chrono::Utc::now();
        seed_outcome(&pool, "fresh", "enqueued", &ago(now, 60)).await;
        seed_outcome(&pool, "delivered", "executed", &ago(now, 60 * 48)).await;
        assert!(pipeline_issues(&pool, now).await.is_empty());

        seed_outcome(&pool, "stale-1", "enqueued", &ago(now, 60 * 25)).await;
        seed_outcome(&pool, "stale-2", "enqueued", &ago(now, 60 * 48)).await;
        let issues = pipeline_issues(&pool, now).await;
        assert_eq!(codes(&issues), vec![ACTION_LOOP_UNDELIVERED]);
        assert_eq!(issues[0].count, 2);
    }

    #[test]
    fn a_fallback_that_only_repeats_the_primary_or_background_is_degenerate() {
        let primary = Some("p/main");
        let background = Some("p/small");
        assert!(fallback_is_degenerate_from(primary, background, "p/small"));
        assert!(fallback_is_degenerate_from(primary, background, " p/main , p/small "));
        assert!(!fallback_is_degenerate_from(primary, background, "p/small, other/model"));
        assert!(!fallback_is_degenerate_from(primary, background, ""));
        assert!(!fallback_is_degenerate_from(primary, background, " , "));
        assert!(!fallback_is_degenerate_from(None, None, "other/model"));
        assert!(fallback_is_degenerate_from(Some(" p/main "), None, "p/main"));
    }

    #[test]
    fn disk_pressure_matches_the_gateway_floors() {
        assert_eq!(classify_disk_pressure(None, Some(1)), "unknown");
        assert_eq!(classify_disk_pressure(Some(0), Some(0)), "unknown");
        let critical = 200 * DISK_BYTES_PER_MB;
        let total = 1000 * DISK_BYTES_PER_MB;
        assert_eq!(
            classify_disk_pressure(Some(total), Some(critical)),
            "critical"
        );
        let healthy_free = 50_000 * DISK_BYTES_PER_MB;
        let healthy_total = 100_000 * DISK_BYTES_PER_MB;
        assert_eq!(
            classify_disk_pressure(Some(healthy_total), Some(healthy_free)),
            "ok"
        );
        let _ = DISK_DEGRADED_PERCENT;
        let _ = DISK_ELEVATED_HEADROOM_MB;
    }
}
