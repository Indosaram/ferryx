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
pub use crate::runtime_signals::disk_sample;

// ---------------------------------------------------------------------------------------
// Disk watermark: one alert per crossing below the low level, re-armed only above a higher one
// ---------------------------------------------------------------------------------------

/// Below this share of free space (or [`DISK_LOW_FREE_GB`]) the hub data volume is low.
pub const DISK_LOW_FREE_PERCENT: u64 = 10;
pub const DISK_LOW_FREE_GB: u64 = 15;
/// A low volume re-arms its alert only once free space is above both of these.
pub const DISK_REARM_FREE_PERCENT: u64 = 15;
pub const DISK_REARM_FREE_GB: u64 = 25;
/// How often [`serve_disk_watch`] samples the hub data volume.
pub const DISK_WATCH_EVERY: std::time::Duration = std::time::Duration::from_secs(300);
/// The `outages` subject and cause of a low hub data volume.
pub const DISK_OUTAGE_SUBJECT: &str = "hub-data-disk";
const DISK_OUTAGE_CAUSE: &str = "low free space";
const DISK_GB: u64 = 1_000_000_000;

/// Where a disk sample sits against the watermarks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskLevel {
    /// Free space below [`DISK_LOW_FREE_PERCENT`] or [`DISK_LOW_FREE_GB`]: alert.
    Low,
    /// Between the two levels: neither alerts nor re-arms.
    Holding,
    /// Free space above [`DISK_REARM_FREE_PERCENT`] and [`DISK_REARM_FREE_GB`]: re-arm.
    Clear,
}

/// The level of a `(total, free)` sample in bytes; `None` for an unreadable one.
pub fn disk_level(total: u64, free: u64) -> Option<DiskLevel> {
    if total == 0 || free > total {
        return None;
    }
    let (total, free) = (u128::from(total), u128::from(free));
    let below = |percent: u64, gb: u64| {
        free * 100 < total * u128::from(percent) || free < u128::from(gb * DISK_GB)
    };
    let above = |percent: u64, gb: u64| {
        free * 100 > total * u128::from(percent) && free > u128::from(gb * DISK_GB)
    };
    Some(if below(DISK_LOW_FREE_PERCENT, DISK_LOW_FREE_GB) {
        DiskLevel::Low
    } else if above(DISK_REARM_FREE_PERCENT, DISK_REARM_FREE_GB) {
        DiskLevel::Clear
    } else {
        DiskLevel::Holding
    })
}

fn disk_watch_text(state: crate::outages::OutageState, total: u64, free: u64) -> String {
    let gb = format!("{:.1} GB", free as f64 / DISK_GB as f64);
    let percent = u128::from(free) * 100 / u128::from(total.max(1));
    match state {
        crate::outages::OutageState::Active => crate::locale::text(
            &format!(
                "⚠️ 허브 데이터 디스크의 여유 공간이 {gb} ({percent}%)로 부족합니다. 여유 공간이 {DISK_REARM_FREE_PERCENT}%와 {DISK_REARM_FREE_GB} GB를 넘을 때까지 다시 알리지 않습니다."
            ),
            &format!(
                "⚠️ The hub data disk is low on space: {gb} ({percent}%) free. I will not alert again until free space is above {DISK_REARM_FREE_PERCENT}% and {DISK_REARM_FREE_GB} GB."
            ),
        ),
        crate::outages::OutageState::Recovered => crate::locale::text(
            &format!("허브 데이터 디스크의 여유 공간이 {gb} ({percent}%)로 회복됐습니다."),
            &format!("The hub data disk has space again: {gb} ({percent}%) free."),
        ),
    }
}

/// One disk sample of the hub data volume. A [`DiskLevel::Low`] sample opens the volume's outage
/// at once and a [`DiskLevel::Clear`] one recovers it at once; a holding or unreadable sample
/// changes nothing. [`crate::outages`] keeps it to one alert per crossing and one recovery, and a
/// relapse inside its flap window edits the first alert instead of posting. Returns the state
/// the owner was told, if any.
pub async fn watch_disk(
    pool: &sqlx::SqlitePool,
    owner_session: &str,
    sample: Option<(u64, u64)>,
    now: chrono::DateTime<chrono::Utc>,
) -> crate::error::Result<Option<crate::outages::OutageState>> {
    let Some((total, free)) = sample else {
        return Ok(None);
    };
    let failing = match disk_level(total, free) {
        Some(DiskLevel::Low) => true,
        Some(DiskLevel::Clear) => false,
        Some(DiskLevel::Holding) | None => return Ok(None),
    };
    let notice = crate::outages::observe_final(
        pool,
        DISK_OUTAGE_SUBJECT,
        DISK_OUTAGE_CAUSE,
        failing,
        true,
        now,
    )
    .await?;
    let Some(notice) = notice else {
        return Ok(None);
    };
    // The topic is the outage's, so a flap finds and edits this alert; the state is the crossing,
    // so a later episode is a new line rather than a duplicate of the first.
    let report = crate::report_gate::Report::new(
        uuid::Uuid::new_v4().to_string(),
        "hub",
        crate::outages::alert_topic(DISK_OUTAGE_SUBJECT),
        crate::report_gate::Salience::Action,
        disk_watch_text(notice.state, total, free),
    )
    .with_state(&format!("{}:{}", notice.state.as_str(), now.to_rfc3339()));
    crate::owner_alert::notify_report(pool, owner_session, &report).await?;
    Ok(Some(notice.state))
}

/// Samples the volume of the hub database every [`DISK_WATCH_EVERY`] for the life of the hub
/// and tells the owner of each low crossing and recovery ([`watch_disk`]).
pub async fn serve_disk_watch(pool: sqlx::SqlitePool, owner_session: String) {
    let database = crate::hub::database_path_for(&crate::hub_env::active_bot());
    let volume = database
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    let Some(volume) = volume
        .to_str()
        .and_then(|path| std::ffi::CString::new(path).ok())
    else {
        tracing::warn!(path = %volume.display(), "hub data volume path is not sampleable; disk watch is off");
        return;
    };
    let mut ticks = tokio::time::interval(DISK_WATCH_EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let path = volume.clone();
        let sample = match crate::running_bot::spawn_blocking(move || disk_sample(&path)).await {
            Ok(sample) => sample,
            Err(error) => {
                tracing::warn!(%error, "hub data disk sample failed");
                None
            }
        };
        if let Err(error) = watch_disk(&pool, &owner_session, sample, chrono::Utc::now()).await {
            tracing::warn!(%error, "hub data disk watermark was not recorded");
        }
    }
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
/// An action-loop item still `enqueued` and undelivered after this long is
/// `ACTION_LOOP_UNDELIVERED`; so is one closed as `unanswered`.
pub const ACTION_LOOP_UNDELIVERED_HOURS: i64 = 24;
/// An owner notice not accepted after this long is `NOTICE_UNDELIVERED`.
pub const NOTICE_UNDELIVERED_MINUTES: i64 = 15;

pub const SUPERVISOR_DISPATCH_STALLED: &str = "SUPERVISOR_DISPATCH_STALLED";
pub const CRON_JOB_PAUSED: &str = "CRON_JOB_PAUSED";
pub const CRON_JOB_FAILING: &str = "CRON_JOB_FAILING";
pub const ACTION_LOOP_UNDELIVERED: &str = "ACTION_LOOP_UNDELIVERED";
pub const WORK_RULE_BROKEN: &str = "WORK_RULE_BROKEN";
pub const WORK_STUCK: &str = "WORK_STUCK";
pub const NOTICE_UNDELIVERED: &str = "NOTICE_UNDELIVERED";

/// One failing liveness check: a stable code, the number of rows behind it, and a
/// one-line explanation for the owner.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LivenessIssue {
    pub code: &'static str,
    pub count: i64,
    pub detail: String,
}

/// Every liveness check: the database pipelines and the watchdog's work-rule violations. Model
/// choice and fallback are the core's settings, which setup status reports, so nothing here judges
/// them. An empty list means nothing is stuck; any entry makes hub status `degraded`.
pub async fn liveness(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<LivenessIssue> {
    let mut issues = pipeline_issues(pool, now).await;
    issues.extend(rule_break_issue(&crate::supervisor::watchdog::rule_breaks()));
    issues
}

/// Goals the watchdog last found breaking a work rule, as `(goal_id, rule)` pairs.
fn rule_break_issue(breaks: &[(String, String)]) -> Option<LivenessIssue> {
    let listed: Vec<String> = breaks
        .iter()
        .map(|(goal_id, rule)| format!("{goal_id}: {rule}"))
        .collect();
    (!listed.is_empty()).then(|| LivenessIssue {
        code: WORK_RULE_BROKEN,
        count: listed.len() as i64,
        detail: format!("work rule(s) broken: {}", listed.join(", ")),
    })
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
    match work_stuck(pool, now).await {
        Ok(issue) => issues.extend(issue),
        Err(error) => tracing::warn!(%error, "readiness: stuck work check skipped"),
    }
    match notice_undelivered(pool, now).await {
        Ok(issue) => issues.extend(issue),
        Err(error) => tracing::warn!(%error, "readiness: work notice check skipped"),
    }
    issues
}

/// Open blocks past their limit that do not wait for the owner, counted by kind. A due
/// objection window is not stuck work: it finishes the goal.
async fn work_stuck(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<LivenessIssue>, sqlx::Error> {
    let kinds: Vec<(String, i64)> = sqlx::query_as(
        "SELECT kind, COUNT(*) FROM work_blocks
          WHERE closed_at_ms IS NULL AND releaser <> 'owner' AND kind <> 'objection_window'
            AND escalate_at_ms < ?
          GROUP BY kind ORDER BY kind",
    )
    .bind(now.timestamp_millis())
    .fetch_all(pool)
    .await?;
    let count: i64 = kinds.iter().map(|(_, count)| count).sum();
    let listed: Vec<String> = kinds
        .iter()
        .map(|(kind, count)| format!("{kind} {count}"))
        .collect();
    Ok((count > 0).then(|| LivenessIssue {
        code: WORK_STUCK,
        count,
        detail: format!("work block(s) past their limit: {}", listed.join(", ")),
    }))
}

/// Owner notices still not accepted 15 minutes after they were written.
async fn notice_undelivered(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<LivenessIssue>, sqlx::Error> {
    let cutoff = now - chrono::Duration::minutes(NOTICE_UNDELIVERED_MINUTES);
    let late: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM work_outbox WHERE accepted_at_ms IS NULL AND created_at_ms < ?",
    )
    .bind(cutoff.timestamp_millis())
    .fetch_one(pool)
    .await?;
    Ok((late > 0).then(|| LivenessIssue {
        code: NOTICE_UNDELIVERED,
        count: late,
        detail: format!(
            "{late} owner notice(s) undelivered for more than {NOTICE_UNDELIVERED_MINUTES} minutes"
        ),
    }))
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

/// Action-loop items still `enqueued` and never delivered after 24 h, and those the lead was
/// handed twice without a result (closed as `unanswered`, until retention drops them).
async fn action_loop_undelivered(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<LivenessIssue>, sqlx::Error> {
    let cutoff = (now - chrono::Duration::hours(ACTION_LOOP_UNDELIVERED_HOURS)).to_rfc3339();
    let (stale, unanswered): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(status = 'enqueued' AND delivered_at_ms IS NULL
                             AND enqueued_at < ?), 0),
                COALESCE(SUM(status = 'failed' AND result IS 'unanswered'), 0)
           FROM action_loop_outcomes",
    )
    .bind(&cutoff)
    .fetch_one(pool)
    .await?;
    let count = stale + unanswered;
    Ok((count > 0).then(|| LivenessIssue {
        code: ACTION_LOOP_UNDELIVERED,
        count,
        detail: format!(
            "{stale} action-loop item(s) enqueued for more than 24h without delivery, \
             {unanswered} closed unanswered"
        ),
    }))
}

// ---------------------------------------------------------------------------------------
// Start self-check: what a starting hub needs, told to the owner once per change
// ---------------------------------------------------------------------------------------

/// No owner id is configured for the home platform: owner notices have nowhere to go.
pub const BOOT_OWNER_MISSING: &str = "BOOT_OWNER_MISSING";
/// No daemon workspace resolves for the supervisor's panes (`FERRYX_HUB_WORKSPACE`).
pub const BOOT_WORKSPACE_UNRESOLVED: &str = "BOOT_WORKSPACE_UNRESOLVED";
/// The hub had scheduled jobs before it stopped and has none now (a lost or swapped database).
pub const BOOT_JOBS_MISSING: &str = "BOOT_JOBS_MISSING";
/// The supervisor lease cannot be arbitrated.
pub const BOOT_LEASE_UNAVAILABLE: &str = "BOOT_LEASE_UNAVAILABLE";
/// This standby reports that no machine has held the supervisor lease past its TTL. A code of
/// its own, about one span ([`BootFacts::no_holder_span`]): each span is told in one line, kept
/// in [`BOOT_NO_HOLDER_TOLD_KEY`] apart from the announced outcome, so neither a restart nor an
/// outcome in between (the relay session down for a moment) tells it again ([`queue_self_check`]).
pub const BOOT_NO_HOLDER: &str = "BOOT_NO_HOLDER";

/// `hub_meta`: how many scheduled jobs the hub had the last time it had any (start or stop).
pub use crate::control_state::LAST_JOB_COUNT_KEY;
/// `hub_meta`: the self-check outcome last announced ([`BootCheck::state`]; `ok` is silent).
pub const BOOT_CHECK_STATE_KEY: &str = "boot_check_state";
/// `hub_meta`: the no-holder span last told and the outbox id of its line, `<fence>:<since>|<id>`.
pub const BOOT_NO_HOLDER_TOLD_KEY: &str = "boot_no_holder_told";
/// Report topic of the self-check line.
pub const BOOT_CHECK_TOPIC: &str = "hub:boot-check";

/// What the daemon knows at hub start that the hub database does not.
#[derive(Debug, Clone)]
pub struct BootFacts {
    /// The variable that would set the home platform's missing owner id
    /// ([`crate::hub::Hub::missing_owner_variable`]); `None` when an owner is set.
    pub owner_missing: Option<&'static str>,
    /// The supervisor pane's workspace resolved, or why it did not; `Ok` when no pane is armed.
    pub workspace: std::result::Result<(), String>,
    /// This daemon's supervisor lease; `None` for an unleased hub.
    pub lease: Option<crate::control::LiveLease>,
    /// The relay's anchor of the current span without a lease holder: the free row's fence and
    /// when it went free, relay time. `None` while a holder is known, or from a relay that
    /// predates it.
    pub no_holder_span: Option<(u64, u64)>,
}

/// The outcome of one start self-check. A standby behind a holder is healthy: which machine runs
/// the supervisor is no news for the owner, so it is neither part of the outcome nor of its line
/// (`hub status` and the settings name the holder).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootCheck {
    pub issues: Vec<LivenessIssue>,
    /// The no-holder span a [`BOOT_NO_HOLDER`] issue is about ([`BootFacts::no_holder_span`]).
    pub no_holder_span: Option<(u64, u64)>,
}

impl BootCheck {
    /// The outcome's identity: the same outcome is announced once, a different one again. A
    /// no-holder issue carries its span, so a later span is a new outcome.
    pub fn state(&self) -> String {
        let parts: Vec<String> = self
            .issues
            .iter()
            .map(|issue| match (issue.code, self.no_holder_span) {
                (BOOT_NO_HOLDER, Some((fence, since))) => {
                    format!("{BOOT_NO_HOLDER}@{fence}:{since}")
                }
                (code, _) => code.to_owned(),
            })
            .collect();
        if parts.is_empty() {
            "ok".to_owned()
        } else {
            parts.join("|")
        }
    }

    /// The one home-channel line, in the owner's language; `None` when nothing failed.
    pub fn line(&self) -> Option<String> {
        if self.issues.is_empty() {
            return None;
        }
        let details: Vec<&str> = self
            .issues
            .iter()
            .map(|issue| issue.detail.as_str())
            .collect();
        let details = details.join("; ");
        Some(crate::locale::text(
            &format!("⚠️ 허브 시작 점검 실패: {details}"),
            &format!("⚠️ Hub start check failed: {details}"),
        ))
    }
}

pub use crate::control_state::{job_count, record_job_count, store_job_count};

/// Jobs that were there at the last stop or start and are gone now. A count with jobs becomes
/// the next baseline; an empty table never replaces a positive one, so every later self-check
/// (a lease-change rerun before the line was delivered) still reports the loss until jobs come
/// back or a stop records the empty table.
async fn jobs_missing(
    conn: &mut sqlx::SqliteConnection,
) -> Result<Option<LivenessIssue>, sqlx::Error> {
    let before: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(LAST_JOB_COUNT_KEY)
        .fetch_optional(&mut *conn)
        .await?;
    let before = before
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let now = job_count(conn).await?;
    if now > 0 || before == 0 {
        store_job_count(conn, now).await?;
    }
    Ok((before > 0 && now == 0).then(|| LivenessIssue {
        code: BOOT_JOBS_MISSING,
        count: before,
        detail: crate::locale::text(
            &format!("예약 작업이 0개예요(중지 전 {before}개)"),
            &format!("no scheduled jobs (there were {before} before the stop)"),
        ),
    }))
}

/// The start self-check: owner, workspace, jobs and the supervisor lease. A database read that
/// fails skips its check and is logged, like [`pipeline_issues`].
pub async fn boot_check(
    pool: &sqlx::SqlitePool,
    facts: &BootFacts,
) -> crate::error::Result<BootCheck> {
    use crate::storage::WriteTx;
    let mut tx = pool.begin_write().await?;
    let check = boot_check_in(&mut tx, facts).await;
    tx.commit().await?;
    Ok(check)
}

async fn boot_check_in(conn: &mut sqlx::SqliteConnection, facts: &BootFacts) -> BootCheck {
    let mut check = BootCheck::default();
    if let Some(variable) = facts.owner_missing {
        check.issues.push(LivenessIssue {
            code: BOOT_OWNER_MISSING,
            count: 1,
            detail: crate::locale::text(
                &format!("오너 ID가 설정되지 않았어요({variable})"),
                &format!("no owner id is set ({variable})"),
            ),
        });
    }
    if let Err(reason) = &facts.workspace {
        check.issues.push(LivenessIssue {
            code: BOOT_WORKSPACE_UNRESOLVED,
            count: 1,
            detail: crate::locale::text(
                &format!("작업 공간을 찾지 못했어요: `{reason}`"),
                &format!("no workspace resolved: `{reason}`"),
            ),
        });
    }
    match jobs_missing(conn).await {
        Ok(issue) => check.issues.extend(issue),
        Err(error) => tracing::warn!(%error, "readiness: start job check skipped"),
    }
    if let Some(lease) = &facts.lease {
        use crate::control::LeaseRole;
        let unavailable = lease
            .lease_unavailable
            .as_ref()
            .map(|block| block.message.clone())
            .or_else(|| {
                (lease.role == LeaseRole::Unleased)
                    .then(|| "the relay cannot arbitrate the lease".to_owned())
            });
        if let Some(reason) = unavailable {
            check.issues.push(LivenessIssue {
                code: BOOT_LEASE_UNAVAILABLE,
                count: 1,
                detail: crate::locale::text(
                    &format!("supervisor lease를 확인할 수 없어요: `{reason}`"),
                    &format!("the supervisor lease is unavailable: `{reason}`"),
                ),
            });
        } else if lease.role == LeaseRole::Standby && lease.no_holder_past_ttl {
            check.issues.push(LivenessIssue {
                code: BOOT_NO_HOLDER,
                count: 1,
                detail: crate::locale::text(
                    "supervisor를 맡은 머신이 없어요",
                    "no machine holds the supervisor lease",
                ),
            });
            check.no_holder_span = facts.no_holder_span;
        }
    }
    check
}

/// What [`queue_self_check`] recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelfCheckLines {
    /// The no-holder line of the current span (new, or told already, so the caller can still
    /// report exactly that line), else the line this run queued.
    pub line: Option<i64>,
    /// Every self-check line that still has to go out, oldest first: neither delivered nor
    /// cancelled, and not posted with an unknown outcome.
    pub unsent: Vec<i64>,
    /// The line this run queued, with its text.
    pub queued: Option<(i64, String)>,
}

/// Runs [`boot_check`] and queues its line for `home_session` when the outcome differs from the
/// last one announced. A healthy outcome is silent; it only resets the record so the next
/// failure is told again. A line an earlier outcome queued and nobody posted is cancelled, so a
/// promoted standby never flushes a stale line.
///
/// A no-holder span is told once: while its line ([`BOOT_NO_HOLDER_TOLD_KEY`]) stands (queued
/// or delivered, not cancelled), a later outcome with the same span leaves it out of any new
/// line, whatever was announced in between. Everything runs in one write transaction, so a
/// concurrent run cannot hand back a line it replaced. Nothing is posted: a holder calls
/// [`post_queued_line`], a standby's daemon [`deliver_self_check_line`].
pub async fn queue_self_check(
    pool: &sqlx::SqlitePool,
    home_session: &str,
    facts: &BootFacts,
) -> crate::error::Result<SelfCheckLines> {
    use crate::storage::WriteTx;
    // One write transaction from the job count to the recorded state: a concurrent run (an old
    // and a new lease client during a rebind) waits for it and then finds the state told.
    let mut tx = pool.begin_write().await?;
    let mut check = boot_check_in(&mut tx, facts).await;
    let state = check.state();
    let span = check
        .issues
        .iter()
        .any(|issue| issue.code == BOOT_NO_HOLDER)
        .then_some(check.no_holder_span)
        .flatten()
        .map(|(fence, since)| format!("{fence}:{since}"));
    let recorded = recorded_no_holder_line(&mut tx).await?;
    let told_line = recorded
        .as_ref()
        .filter(|(told, _)| span.as_deref() == Some(told.as_str()))
        .map(|(_, id)| *id);
    // While the lease cannot be seen (the relay session dropped for a moment) the span's line
    // is kept for the retry, not cancelled with the other unsent lines.
    let unseen = check
        .issues
        .iter()
        .any(|issue| issue.code == BOOT_LEASE_UNAVAILABLE);
    let kept = told_line.or(recorded.filter(|_| unseen).map(|(_, id)| id));
    let told: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(BOOT_CHECK_STATE_KEY)
        .fetch_optional(&mut *tx)
        .await?;
    if told.as_deref() == Some(state.as_str()) {
        let unsent = unsent_self_check_lines(&mut tx).await?;
        tx.commit().await?;
        return Ok(SelfCheckLines {
            line: told_line,
            unsent,
            queued: None,
        });
    }
    if told_line.is_some() {
        // This span is told already: any new line says only what else changed.
        check.issues.retain(|issue| issue.code != BOOT_NO_HOLDER);
    }
    let now = crate::storage::now_rfc3339();
    sqlx::query(
        "UPDATE chat_outbox SET cancelled_at = ?
          WHERE delivered_at IS NULL AND cancelled_at IS NULL AND id IS NOT ?
            AND id IN (SELECT outbox_id FROM report_delivery_parts
                        WHERE json_extract(report_json, '$.topic_key') = ?)",
    )
    .bind(&now)
    .bind(kept)
    .bind(BOOT_CHECK_TOPIC)
    .execute(&mut *tx)
    .await?;
    let queued = match check.line() {
        Some(line) => {
            tracing::warn!(state = %state, "hub start self-check: {line}");
            // The gate state carries the report id: this function already decided the outcome
            // is new, so an outcome that returns after a change must not read as a repeat.
            let id = uuid::Uuid::new_v4().to_string();
            let report = crate::report_gate::Report::new(
                id.clone(),
                "hub",
                BOOT_CHECK_TOPIC,
                crate::report_gate::Salience::Action,
                &line,
            )
            .with_state(&format!("{state}@{id}"));
            crate::report_gate::queue_delivery_in(
                &mut tx,
                home_session,
                &report,
                false,
                &line,
                None,
            )
            .await?
            .1
            .map(|id| (id, line))
        }
        None => None,
    };
    if let (Some(span), None, Some((id, _))) = (&span, told_line, &queued) {
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(BOOT_NO_HOLDER_TOLD_KEY)
        .bind(format!("{span}|{id}"))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(BOOT_CHECK_STATE_KEY)
    .bind(&state)
    .execute(&mut *tx)
    .await?;
    let unsent = unsent_self_check_lines(&mut tx).await?;
    tx.commit().await?;
    Ok(SelfCheckLines {
        line: told_line.or(queued.as_ref().map(|(id, _)| *id)),
        unsent,
        queued,
    })
}

/// The self-check lines still to be posted, oldest first ([`SelfCheckLines::unsent`]).
async fn unsent_self_check_lines(
    conn: &mut sqlx::SqliteConnection,
) -> crate::error::Result<Vec<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM chat_outbox
          WHERE delivered_at IS NULL AND cancelled_at IS NULL AND send_uncertain_at IS NULL
            AND id IN (SELECT outbox_id FROM report_delivery_parts
                        WHERE json_extract(report_json, '$.topic_key') = ?)
          ORDER BY id",
    )
    .bind(BOOT_CHECK_TOPIC)
    .fetch_all(&mut *conn)
    .await?)
}

/// Posts the line `lines` queued, if any, right after [`queue_self_check`].
///
/// A standby's chat sends wait for the lease holder, but this line is about this machine, so it
/// is posted under a holder gate of its own: at most once per outcome, never for anything else.
pub async fn post_queued_line(pool: &sqlx::SqlitePool, home_session: &str, lines: &SelfCheckLines) {
    let Some((id, line)) = &lines.queued else {
        return;
    };
    match post_line(pool, *id, home_session, line).await {
        Ok(true) => {}
        Ok(false) => tracing::warn!("hub self-check line is queued; no transport took it"),
        Err(error) => tracing::warn!(%error, "hub self-check line not posted; retried later"),
    }
}

/// The last told no-holder span (`<fence>:<since>`) and its line, while that line stands:
/// recorded in [`BOOT_NO_HOLDER_TOLD_KEY`] and not cancelled.
async fn recorded_no_holder_line(
    conn: &mut sqlx::SqliteConnection,
) -> crate::error::Result<Option<(String, i64)>> {
    let record: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(BOOT_NO_HOLDER_TOLD_KEY)
        .fetch_optional(&mut *conn)
        .await?;
    let Some((span, id)) = record
        .as_deref()
        .and_then(|record| record.split_once('|'))
        .and_then(|(span, id)| Some((span.to_owned(), id.parse::<i64>().ok()?)))
    else {
        return Ok(None);
    };
    let standing: Option<i64> =
        sqlx::query_scalar("SELECT id FROM chat_outbox WHERE id = ? AND cancelled_at IS NULL")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(standing.map(|id| (span, id)))
}

/// Posts the self-check line in outbox row `id` under a holder gate of its own (the line is
/// about this machine, a standby's included); true when a transport took it.
async fn post_line(
    pool: &sqlx::SqlitePool,
    id: i64,
    home_session: &str,
    line: &str,
) -> crate::error::Result<bool> {
    let own_line: crate::holder::HolderGate = std::sync::Arc::new(|| true);
    let posted = crate::holder::scope(
        own_line,
        crate::chat::reply::deliver_stored_posted(pool, id, home_session, line),
    )
    .await?;
    let Some(posted) = posted else {
        return Ok(false);
    };
    crate::report_feedback::posted_from_outbox(pool, id, &posted).await?;
    Ok(true)
}

/// Where a self-check line stands ([`deliver_self_check_line`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineDelivery {
    /// It reached its channel.
    Delivered,
    /// It is still queued: no transport took it yet.
    Pending,
    /// Nothing left to post: no such self-check line, it was cancelled (a newer outcome
    /// replaced it), or a post of it ended with an unknown outcome and is never repeated.
    Missing,
}

/// Posts self-check line `id` (an outbox id of [`SelfCheckLines`]) when it is still queued,
/// under its own holder gate like [`post_queued_line`]: the daemon delivers a standby's line
/// this way, since a standby never runs the holder's flush of queued replies. Only that exact
/// row counts, never another self-check line delivered earlier. A queued line first waits for
/// `ready`; one queued before this machine knew its home channel goes to `home_session`.
/// Reports where it stands.
pub async fn deliver_self_check_line(
    pool: &sqlx::SqlitePool,
    id: i64,
    home_session: &str,
    ready: impl std::future::Future<Output = ()>,
) -> crate::error::Result<LineDelivery> {
    let row: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT session_key, text, delivered_at IS NOT NULL FROM chat_outbox
          WHERE id = ? AND cancelled_at IS NULL
            AND (delivered_at IS NOT NULL OR send_uncertain_at IS NULL)
            AND id IN (SELECT outbox_id FROM report_delivery_parts
                        WHERE json_extract(report_json, '$.topic_key') = ?)",
    )
    .bind(id)
    .bind(BOOT_CHECK_TOPIC)
    .fetch_optional(pool)
    .await?;
    let Some((mut session, line, delivered)) = row else {
        return Ok(LineDelivery::Missing);
    };
    if delivered {
        return Ok(LineDelivery::Delivered);
    }
    let addressed = |key: &str| {
        crate::chat::session::SessionKey::from_storage_key(key)
            .is_ok_and(|session| !session.channel_id.trim().is_empty())
    };
    if !addressed(&session) && addressed(home_session) {
        sqlx::query("UPDATE chat_outbox SET session_key = ? WHERE id = ?")
            .bind(home_session)
            .bind(id)
            .execute(pool)
            .await?;
        session = home_session.to_owned();
    }
    ready.await;
    match post_line(pool, id, &session, &line).await {
        Ok(true) => Ok(LineDelivery::Delivered),
        Ok(false) => Ok(LineDelivery::Pending),
        Err(error) => {
            tracing::warn!(%error, "hub self-check line not posted; retried later");
            Ok(LineDelivery::Pending)
        }
    }
}

// ---------------------------------------------------------------------------------------
// Structured single-pass preflight checks (zero stdout output)
// ---------------------------------------------------------------------------------------

/// Outcome severity for a single [`PreflightCheck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightStatus {
    Ok,
    Warn,
    Fail,
}

/// One structured diagnostic produced by [`preflight`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightCheck {
    pub id: String,
    pub status: PreflightStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub then_run: Option<String>,
}

/// Aggregated result of running every [`preflight`] check in a single pass.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightReport {
    pub checks: Vec<PreflightCheck>,
    pub ok: bool,
}

/// Runs every hub preflight check in a single pass without stopping at the first failure and
/// without writing to stdout. Environment diagnostics report **key names only**, never values.
pub async fn preflight(pool: &sqlx::SqlitePool) -> PreflightReport {
    let checks = vec![
        preflight_sqlite_integrity(pool).await,
        preflight_local_harnesses().await,
        preflight_harness_byok_env(pool).await,
        preflight_channel_tokens(),
        preflight_disk_pressure().await,
    ];
    let ok = checks
        .iter()
        .all(|check| check.status != PreflightStatus::Fail);
    PreflightReport { checks, ok }
}

async fn preflight_sqlite_integrity(pool: &sqlx::SqlitePool) -> PreflightCheck {
    let id = "sqlite_integrity".to_owned();
    match sqlx::query_scalar::<_, String>("PRAGMA quick_check")
        .fetch_all(pool)
        .await
    {
        Ok(rows) if rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok") => PreflightCheck {
            id,
            status: PreflightStatus::Ok,
            summary: "SQLite database integrity check passed".to_owned(),
            why: None,
            fix: None,
            then_run: None,
        },
        Ok(rows) => PreflightCheck {
            id,
            status: PreflightStatus::Fail,
            summary: "SQLite database integrity check reported issues".to_owned(),
            why: Some(format!(
                "PRAGMA quick_check returned: {}",
                rows.join("; ")
            )),
            fix: Some(
                "Back up the hub SQLite database and recover or reinitialize it before starting the hub"
                    .to_owned(),
            ),
            then_run: Some("ferryx hub doctor".to_owned()),
        },
        Err(error) => PreflightCheck {
            id,
            status: PreflightStatus::Fail,
            summary: "SQLite database integrity check failed to execute".to_owned(),
            why: Some(error.to_string()),
            fix: Some("Verify the hub database file is readable and not locked exclusively".to_owned()),
            then_run: Some("ferryx hub doctor".to_owned()),
        },
    }
}

async fn preflight_local_harnesses() -> PreflightCheck {
    let id = "local_harnesses".to_owned();
    match crate::harness::discover_local_harnesses().await {
        Ok(candidates) => {
            let available: Vec<String> = candidates
                .into_iter()
                .filter(|candidate| candidate.available)
                .map(|candidate| candidate.command)
                .collect();
            if available.is_empty() {
                PreflightCheck {
                    id,
                    status: PreflightStatus::Warn,
                    summary: "No harness is available on this computer".to_owned(),
                    why: Some(
                        "The harness host reports none of its harnesses as available".to_owned(),
                    ),
                    fix: Some("Install a harness and sign in to it".to_owned()),
                    then_run: Some("ferryx hub doctor".to_owned()),
                }
            } else {
                PreflightCheck {
                    id,
                    status: PreflightStatus::Ok,
                    summary: format!(
                        "Discovered {} local harness CLI(s): {}",
                        available.len(),
                        available.join(", ")
                    ),
                    why: None,
                    fix: None,
                    then_run: None,
                }
            }
        }
        Err(error) => PreflightCheck {
            id,
            status: PreflightStatus::Warn,
            summary: "Harnesses could not be listed".to_owned(),
            why: Some(error.to_string()),
            fix: Some("Start the hub, then run the preflight again".to_owned()),
            then_run: Some("ferryx hub doctor".to_owned()),
        },
    }
}

async fn preflight_harness_byok_env(pool: &sqlx::SqlitePool) -> PreflightCheck {
    let id = "harness_byok_env".to_owned();
    let profiles = match crate::harness::list_harnesses(pool).await {
        Ok(profiles) => profiles,
        Err(error) => {
            return PreflightCheck {
                id,
                status: PreflightStatus::Warn,
                summary: "Could not inspect registered harness BYOK environment variables"
                    .to_owned(),
                why: Some(error.to_string()),
                fix: Some(
                    "Run database migrations and verify supervisor_harnesses exists".to_owned(),
                ),
                then_run: Some("ferryx hub doctor".to_owned()),
            };
        }
    };

    let mut configured = std::collections::BTreeSet::new();
    let mut missing = std::collections::BTreeSet::new();
    for profile in profiles.into_iter().filter(|profile| profile.enabled) {
        let env_var = profile
            .byok_env_var
            .or_else(|| profile.kind.default_byok_env_var().map(str::to_owned));
        let Some(var_name) = env_var else {
            continue;
        };
        let present = crate::hub_env::var(&var_name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        if present {
            configured.insert(var_name);
        } else {
            missing.insert(var_name);
        }
    }

    if configured.is_empty() && missing.is_empty() {
        PreflightCheck {
            id,
            status: PreflightStatus::Ok,
            summary: "No enabled harnesses require a BYOK environment variable".to_owned(),
            why: None,
            fix: None,
            then_run: None,
        }
    } else if missing.is_empty() {
        let keys: Vec<String> = configured.into_iter().collect();
        PreflightCheck {
            id,
            status: PreflightStatus::Ok,
            summary: format!("Configured harness BYOK key(s): {}", keys.join(", ")),
            why: None,
            fix: None,
            then_run: None,
        }
    } else {
        let missing_keys: Vec<String> = missing.into_iter().collect();
        PreflightCheck {
            id,
            status: PreflightStatus::Warn,
            summary: format!(
                "Missing {} harness BYOK environment variable(s): {}",
                missing_keys.len(),
                missing_keys.join(", ")
            ),
            why: Some(format!(
                "Enabled harness profile(s) reference unset BYOK key(s): {}",
                missing_keys.join(", ")
            )),
            fix: Some(format!(
                "Set {} in the bot env file (mode 0600) or daemon environment",
                missing_keys.join(", ")
            )),
            then_run: Some("ferryx hub doctor".to_owned()),
        }
    }
}

fn preflight_channel_tokens() -> PreflightCheck {
    let id = "channel_tokens".to_owned();
    let has_slack_app = crate::config::configured_secret("SLACK_APP_TOKEN").is_some();
    let has_slack_bot = crate::config::configured_secret("SLACK_BOT_TOKEN").is_some();
    let has_discord = crate::config::configured_secret("DISCORD_BOT_TOKEN").is_some();
    let has_telegram = crate::config::configured_secret("FERRYX_HUB_TELEGRAM_TOKEN").is_some();

    let mut present_keys = Vec::new();
    if has_slack_app {
        present_keys.push("SLACK_APP_TOKEN");
    }
    if has_slack_bot {
        present_keys.push("SLACK_BOT_TOKEN");
    }
    if has_discord {
        present_keys.push("DISCORD_BOT_TOKEN");
    }
    if has_telegram {
        present_keys.push("FERRYX_HUB_TELEGRAM_TOKEN");
    }

    let slack_partial = has_slack_app ^ has_slack_bot;
    let any_complete = (has_slack_app && has_slack_bot) || has_discord || has_telegram;

    if slack_partial {
        let missing_key = if has_slack_app {
            "SLACK_BOT_TOKEN"
        } else {
            "SLACK_APP_TOKEN"
        };
        return PreflightCheck {
            id,
            status: PreflightStatus::Warn,
            summary: format!(
                "Slack token configuration is incomplete (missing {missing_key}; present: {})",
                present_keys.join(", ")
            ),
            why: Some(format!(
                "Slack Socket Mode requires both SLACK_APP_TOKEN and SLACK_BOT_TOKEN, but {missing_key} is unset"
            )),
            fix: Some(format!(
                "Configure {missing_key} in the bot env file (mode 0600) or secrets directory"
            )),
            then_run: Some("ferryx hub doctor".to_owned()),
        };
    }

    if any_complete {
        PreflightCheck {
            id,
            status: PreflightStatus::Ok,
            summary: format!(
                "Configured channel token key(s): {}",
                present_keys.join(", ")
            ),
            why: None,
            fix: None,
            then_run: None,
        }
    } else {
        PreflightCheck {
            id,
            status: PreflightStatus::Warn,
            summary: "No chat channel tokens are configured".to_owned(),
            why: Some(
                "None of SLACK_APP_TOKEN/SLACK_BOT_TOKEN, DISCORD_BOT_TOKEN, or FERRYX_HUB_TELEGRAM_TOKEN are set"
                    .to_owned(),
            ),
            fix: Some(
                "Configure at least one channel token in the bot env file (mode 0600) or run hub setup"
                    .to_owned(),
            ),
            then_run: Some("ferryx hub setup".to_owned()),
        }
    }
}

async fn preflight_disk_pressure() -> PreflightCheck {
    let id = "disk_pressure".to_owned();
    let database = crate::hub::database_path_for(&crate::hub_env::active_bot());
    let mut probe_dir = database
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    while !probe_dir.exists() {
        match probe_dir.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe_dir = parent.to_path_buf(),
            _ => {
                probe_dir = std::path::PathBuf::from(".");
                break;
            }
        }
    }

    let sample = match probe_dir
        .to_str()
        .and_then(|path| std::ffi::CString::new(path).ok())
    {
        Some(cpath) => crate::running_bot::spawn_blocking(move || disk_sample(&cpath))
            .await
            .ok()
            .flatten(),
        None => None,
    };

    let (total, free) = match sample {
        Some((t, f)) => (Some(t), Some(f)),
        None => (None, None),
    };
    match classify_disk_pressure(total, free) {
        "ok" => {
            let free_mb = free.unwrap_or(0) / DISK_BYTES_PER_MB;
            PreflightCheck {
                id,
                status: PreflightStatus::Ok,
                summary: format!("Disk free space is healthy ({free_mb} MiB available)"),
                why: None,
                fix: None,
                then_run: None,
            }
        }
        "elevated" => {
            let free_mb = free.unwrap_or(0) / DISK_BYTES_PER_MB;
            PreflightCheck {
                id,
                status: PreflightStatus::Warn,
                summary: format!("Disk pressure is elevated ({free_mb} MiB available)"),
                why: Some(format!("Hub data volume has only {free_mb} MiB free")),
                fix: Some(
                    "Free disk space on the hub data volume to avoid WAL/checkpoint failures"
                        .to_owned(),
                ),
                then_run: Some("ferryx hub doctor".to_owned()),
            }
        }
        "critical" => {
            let free_mb = free.unwrap_or(0) / DISK_BYTES_PER_MB;
            PreflightCheck {
                id,
                status: PreflightStatus::Fail,
                summary: format!("Disk pressure is critical ({free_mb} MiB available)"),
                why: Some(format!(
                    "Hub data volume has critically low free space ({free_mb} MiB free)"
                )),
                fix: Some("Free disk space immediately before running the hub".to_owned()),
                then_run: Some("ferryx hub doctor".to_owned()),
            }
        }
        _ => PreflightCheck {
            id,
            status: PreflightStatus::Warn,
            summary: "Disk pressure could not be sampled on this platform/path".to_owned(),
            why: Some(format!(
                "Could not sample free space for {}",
                probe_dir.display()
            )),
            fix: Some("Verify the hub data directory exists and is accessible".to_owned()),
            then_run: Some("ferryx hub doctor".to_owned()),
        },
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    async fn liveness_pool() -> sqlx::SqlitePool {
        let pool = crate::storage::memory()
            .await
            .expect("memory migrations apply");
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

    async fn seed_job(
        pool: &sqlx::SqlitePool,
        id: &str,
        enabled: i64,
        failures: i64,
        payload: &str,
    ) {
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

    #[tokio::test]
    async fn delivered_items_are_not_undelivered_but_unanswered_ones_count() {
        let pool = liveness_pool().await;
        let now = chrono::Utc::now();
        seed_outcome(&pool, "with-lead", "enqueued", &ago(now, 60 * 25)).await;
        sqlx::query("UPDATE action_loop_outcomes SET delivered_at_ms = ?")
            .bind(now.timestamp_millis())
            .execute(&pool)
            .await
            .unwrap();
        assert!(pipeline_issues(&pool, now).await.is_empty());

        seed_outcome(&pool, "ignored", "failed", &ago(now, 60)).await;
        sqlx::query(
            "UPDATE action_loop_outcomes SET result = 'unanswered' WHERE item_key = 'ignored'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let issues = pipeline_issues(&pool, now).await;
        assert_eq!(codes(&issues), vec![ACTION_LOOP_UNDELIVERED]);
        assert_eq!(issues[0].count, 1);
    }

    async fn seed_block(pool: &sqlx::SqlitePool, goal: &str, kind: &str, releaser: &str, at: i64) {
        sqlx::query(
            "INSERT INTO work_blocks(goal_id, kind, releaser, goal_revision, opened_at_ms,
                    escalate_at_ms, notice_key)
             VALUES(?, ?, ?, 1, 0, ?, ?)",
        )
        .bind(goal)
        .bind(kind)
        .bind(releaser)
        .bind(at)
        .bind(goal)
        .execute(pool)
        .await
        .expect("seed block");
    }

    #[tokio::test]
    async fn overdue_blocks_are_stuck_by_kind_unless_the_owner_or_the_window_releases_them() {
        let pool = liveness_pool().await;
        let now = chrono::Utc::now();
        let past = now.timestamp_millis() - 1;
        seed_block(&pool, "g1", "owner_pause", "owner", past).await;
        seed_block(&pool, "g2", "objection_window", "clock", past).await;
        seed_block(
            &pool,
            "g3",
            "capacity",
            "capacity",
            now.timestamp_millis() + 60_000,
        )
        .await;
        assert!(pipeline_issues(&pool, now).await.is_empty());

        seed_block(&pool, "g4", "capacity", "capacity", past).await;
        seed_block(&pool, "g5", "child_goal", "dependency", past).await;
        seed_block(&pool, "g6", "child_goal", "dependency", past).await;
        let issues = pipeline_issues(&pool, now).await;
        assert_eq!(codes(&issues), vec![WORK_STUCK]);
        assert_eq!(issues[0].count, 3);
        assert!(issues[0].detail.ends_with("capacity 1, child_goal 2"));
    }

    #[tokio::test]
    async fn a_notice_unaccepted_past_the_limit_is_undelivered() {
        let pool = liveness_pool().await;
        let now = chrono::Utc::now();
        let old =
            (now - chrono::Duration::minutes(NOTICE_UNDELIVERED_MINUTES + 1)).timestamp_millis();
        for (key, created, accepted) in [
            ("fresh", now.timestamp_millis(), None),
            ("accepted", old, Some(old)),
            ("late", old, None),
        ] {
            sqlx::query(
                "INSERT INTO work_outbox(notice_key, goal_id, goal_revision, kind, payload,
                        created_at_ms, next_attempt_at_ms, accepted_at_ms)
                 VALUES(?, 'g1', 1, 'done', '{}', ?, ?, ?)",
            )
            .bind(key)
            .bind(created)
            .bind(created)
            .bind(accepted)
            .execute(&pool)
            .await
            .expect("seed notice");
        }
        let issues = pipeline_issues(&pool, now).await;
        assert_eq!(codes(&issues), vec![NOTICE_UNDELIVERED]);
        assert_eq!(issues[0].count, 1);
    }

    #[test]
    fn broken_work_rules_name_their_goals() {
        assert_eq!(rule_break_issue(&[]), None);
        let issue = rule_break_issue(&[("g1".to_owned(), "ready_rule".to_owned())])
            .expect("one broken rule");
        assert_eq!((issue.code, issue.count), (WORK_RULE_BROKEN, 1));
        assert!(issue.detail.contains("g1: ready_rule"));
    }

    // -----------------------------------------------------------------------------------
    // Start self-check
    // -----------------------------------------------------------------------------------

    struct Sent(std::sync::Mutex<Vec<String>>, bool);

    #[async_trait::async_trait]
    impl crate::chat::router::Outbound for Sent {
        async fn send(
            &self,
            _session: &crate::chat::session::SessionKey,
            text: &str,
        ) -> crate::error::Result<()> {
            if !self.1 {
                return Err(crate::HubError::message("transport down"));
            }
            self.0.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }

    fn sent(up: bool) -> std::sync::Arc<Sent> {
        std::sync::Arc::new(Sent(std::sync::Mutex::new(Vec::new()), up))
    }

    fn home() -> String {
        crate::chat::session::SessionKey::new(
            "slack",
            None::<String>,
            "CHOME",
            None::<String>,
            "UOWNER",
        )
        .storage_key()
    }

    fn healthy() -> BootFacts {
        BootFacts {
            owner_missing: None,
            workspace: Ok(()),
            lease: None,
            no_holder_span: None,
        }
    }

    fn standby(label: Option<&str>) -> crate::control::LiveLease {
        crate::control::LiveLease {
            role: crate::control::LeaseRole::Standby,
            holder_machine_id: label.map(|_| "mach-b".to_owned()),
            holder_label: label.map(str::to_owned),
            ..crate::control::LiveLease::default()
        }
    }

    /// One start: the check runs with `transport` and, around it, a holder gate that says
    /// `holder`.
    async fn start(
        pool: &sqlx::SqlitePool,
        transport: &std::sync::Arc<Sent>,
        facts: &BootFacts,
        holder: bool,
    ) -> bool {
        start_id(pool, transport, facts, holder).await.is_some()
    }

    /// [`start`] returning the outbox id of the line it queued.
    async fn start_id(
        pool: &sqlx::SqlitePool,
        transport: &std::sync::Arc<Sent>,
        facts: &BootFacts,
        holder: bool,
    ) -> Option<i64> {
        let gate: crate::holder::HolderGate = std::sync::Arc::new(move || holder);
        crate::chat::reply::with_transport(
            transport.clone(),
            crate::holder::scope(gate, async {
                let lines = queue_self_check(pool, &home(), facts).await?;
                post_queued_line(pool, &home(), &lines).await;
                crate::error::Result::Ok(lines.line)
            }),
        )
        .await
        .expect("self-check")
    }

    async fn deliver(
        pool: &sqlx::SqlitePool,
        transport: &std::sync::Arc<Sent>,
        id: i64,
    ) -> LineDelivery {
        let ready = std::future::ready(());
        crate::chat::reply::with_transport(
            transport.clone(),
            deliver_self_check_line(pool, id, &home(), ready),
        )
        .await
        .expect("delivery pass")
    }

    /// A line the owner has not got is handed back though its outcome was told already (a
    /// restarted daemon), until it is delivered.
    #[tokio::test]
    async fn an_unsent_line_of_a_told_outcome_is_handed_back() {
        let pool = crate::storage::memory().await.unwrap();
        let facts = BootFacts {
            owner_missing: Some("FERRYX_HUB_SLACK_OWNER"),
            lease: Some(standby(Some("Laptop B"))),
            ..healthy()
        };
        let first = queue_self_check(&pool, &home(), &facts).await.unwrap();
        let id = first.line.expect("queued");
        assert_eq!(first.unsent, [id]);
        let again = queue_self_check(&pool, &home(), &facts).await.unwrap();
        assert_eq!((again.line, again.queued), (None, None));
        assert_eq!(again.unsent, [id]);
        assert_eq!(
            deliver(&pool, &sent(true), id).await,
            LineDelivery::Delivered
        );
        let told = queue_self_check(&pool, &home(), &facts).await.unwrap();
        assert_eq!(told, SelfCheckLines::default());
    }

    /// A line queued before the checkpoint gave this machine a channel goes to the channel it
    /// knows now; a post with an unknown outcome is never repeated.
    #[tokio::test]
    async fn a_line_without_a_channel_goes_to_the_home_known_later() {
        let pool = crate::storage::memory().await.unwrap();
        let nowhere =
            crate::chat::session::SessionKey::new("slack", None::<String>, "", None::<String>, "");
        let facts = BootFacts {
            owner_missing: Some("FERRYX_HUB_SLACK_OWNER"),
            lease: Some(standby(Some("Laptop B"))),
            ..healthy()
        };
        let lines = queue_self_check(&pool, &nowhere.storage_key(), &facts).await;
        let id = lines.unwrap().line.expect("queued");
        assert_eq!(
            deliver(&pool, &sent(false), id).await,
            LineDelivery::Pending
        );
        let key: String = sqlx::query_scalar("SELECT session_key FROM chat_outbox WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(key, home());
        sqlx::query("UPDATE chat_outbox SET send_uncertain_at = 'now' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(deliver(&pool, &sent(true), id).await, LineDelivery::Missing);
    }

    async fn queued_lines(pool: &sqlx::SqlitePool) -> Vec<(String, bool)> {
        sqlx::query_as::<_, (String, bool)>(
            "SELECT text, cancelled_at IS NOT NULL FROM chat_outbox ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_healthy_start_is_silent() {
        let pool = liveness_pool().await;
        seed_job(&pool, "daily", 1, 0, "{}").await;
        let transport = sent(true);
        assert!(!start(&pool, &transport, &healthy(), true).await);
        assert!(!start(&pool, &transport, &healthy(), true).await);
        assert!(transport.0.lock().unwrap().is_empty());
        assert!(queued_lines(&pool).await.is_empty());
        let recorded: String = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(LAST_JOB_COUNT_KEY)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(recorded, "1");
    }

    #[tokio::test]
    async fn a_missing_owner_is_told_once_per_change() {
        let pool = liveness_pool().await;
        let transport = sent(true);
        let no_owner = BootFacts {
            owner_missing: Some("FERRYX_HUB_SLACK_OWNER"),
            ..healthy()
        };

        assert!(start(&pool, &transport, &no_owner, true).await);
        // The same state on the next start (and the one after) says nothing more.
        assert!(!start(&pool, &transport, &no_owner, true).await);
        assert!(!start(&pool, &transport, &no_owner, true).await);
        {
            let posts = transport.0.lock().unwrap();
            assert_eq!(posts.len(), 1, "{posts:?}");
            assert!(
                posts[0].starts_with("⚠️ 허브 시작 점검 실패: 오너 ID가 설정되지 않았어요"),
                "{}",
                posts[0]
            );
        }

        // Fixed: silent. Broken again: told again, because the state changed in between.
        assert!(!start(&pool, &transport, &healthy(), true).await);
        assert!(start(&pool, &transport, &no_owner, true).await);
        assert_eq!(transport.0.lock().unwrap().len(), 2);
    }

    /// A standby with no holder because no relay client exists (the remote gateway is down)
    /// is not a settling standby: the owner hears the missing relay once, even on a standby.
    #[tokio::test]
    async fn a_standby_without_a_relay_client_is_told_once() {
        let pool = liveness_pool().await;
        let transport = sent(true);
        let no_relay = BootFacts {
            lease: Some(crate::control::LiveLease {
                lease_unavailable: Some(crate::control::PromotionBlock {
                    code: "RELAY_CLIENT_MISSING".into(),
                    message: "relay mode on, but no relay client".into(),
                }),
                ..standby(None)
            }),
            ..healthy()
        };
        let check = boot_check(&pool, &no_relay).await.unwrap();
        assert_eq!(codes(&check.issues), vec![BOOT_LEASE_UNAVAILABLE]);

        assert!(start(&pool, &transport, &no_relay, false).await);
        assert!(!start(&pool, &transport, &no_relay, false).await);
        let posts = transport.0.lock().unwrap();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(
            posts[0].contains("`relay mode on, but no relay client`"),
            "{}",
            posts[0]
        );
    }

    #[tokio::test]
    async fn every_failing_check_is_one_line() {
        let pool = liveness_pool().await;
        seed_job(&pool, "daily", 1, 0, "{}").await;
        let transport = sent(true);
        assert!(!start(&pool, &transport, &healthy(), true).await);
        sqlx::query("DELETE FROM scheduled_jobs")
            .execute(&pool)
            .await
            .unwrap();
        let broken = BootFacts {
            owner_missing: Some("FERRYX_HUB_DISCORD_OWNER"),
            workspace: Err("FERRYX_HUB_WORKSPACE is unset".into()),
            lease: Some(crate::control::LiveLease {
                role: crate::control::LeaseRole::Unleased,
                ..crate::control::LiveLease::default()
            }),
            no_holder_span: None,
        };
        let check = boot_check(&pool, &broken).await.unwrap();
        assert_eq!(
            codes(&check.issues),
            vec![
                BOOT_OWNER_MISSING,
                BOOT_WORKSPACE_UNRESOLVED,
                BOOT_JOBS_MISSING,
                BOOT_LEASE_UNAVAILABLE
            ]
        );
        assert!(check.line().unwrap().contains("FERRYX_HUB_DISCORD_OWNER"));
        // That check kept the count before the stop, so the start below still finds it.
        assert!(start(&pool, &transport, &broken, true).await);
        let posts = transport.0.lock().unwrap();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(posts[0].lines().count(), 1, "{}", posts[0]);
        assert!(
            posts[0].contains("예약 작업이 0개예요(중지 전 1개)"),
            "{}",
            posts[0]
        );
        assert!(
            posts[0].contains("`FERRYX_HUB_WORKSPACE is unset`"),
            "{}",
            posts[0]
        );
    }

    /// Which machine runs the supervisor is no news for the owner: a standby says nothing, however
    /// often the holder changes, and a failure told once is not told again for a new holder.
    #[tokio::test]
    async fn a_standby_never_tells_the_owner_which_machine_holds_the_supervisor() {
        let pool = liveness_pool().await;
        let transport = sent(true);
        let behind = |label| BootFacts {
            lease: Some(standby(label)),
            ..healthy()
        };
        for label in [None, Some("Laptop B"), Some("Desk"), Some("Laptop B")] {
            assert!(!start(&pool, &transport, &behind(label), false).await);
            assert!(!start(&pool, &transport, &healthy(), true).await);
        }
        assert!(queued_lines(&pool).await.is_empty());

        let no_owner = |label| BootFacts {
            owner_missing: Some("FERRYX_HUB_SLACK_OWNER"),
            ..behind(Some(label))
        };
        assert!(start(&pool, &transport, &no_owner("Laptop B"), false).await);
        assert!(!start(&pool, &transport, &no_owner("Desk"), false).await);
        let posts = transport.0.lock().unwrap();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(!posts[0].contains("Laptop B"), "{}", posts[0]);
    }

    /// The first check after an update from a build that announced the holder drops that build's
    /// unsent line, and a promoted standby drops its own, before any flush.
    #[tokio::test]
    async fn a_stale_unsent_line_is_cancelled_before_any_flush() {
        let pool = liveness_pool().await;
        let no_owner = BootFacts {
            owner_missing: Some("FERRYX_HUB_SLACK_OWNER"),
            lease: Some(standby(Some("Desk"))),
            ..healthy()
        };
        assert!(start(&pool, &sent(false), &no_owner, false).await);
        sqlx::query("UPDATE hub_meta SET value = 'standby:Desk' WHERE key = ?")
            .bind(BOOT_CHECK_STATE_KEY)
            .execute(&pool)
            .await
            .unwrap();
        let standing_by = BootFacts {
            owner_missing: None,
            ..no_owner.clone()
        };
        assert!(!start(&pool, &sent(true), &standing_by, false).await);
        assert!(start(&pool, &sent(false), &no_owner, false).await);
        assert!(!start(&pool, &sent(true), &healthy(), true).await);
        let lines = queued_lines(&pool).await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines.iter().all(|(_, cancelled)| *cancelled), "{lines:?}");
        assert_eq!(crate::chat::reply::flush_pending(&pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_job_table_emptied_before_a_stop_is_not_missing_jobs() {
        let pool = liveness_pool().await;
        seed_job(&pool, "daily", 1, 0, "{}").await;
        let transport = sent(true);
        assert!(!start(&pool, &transport, &healthy(), true).await);

        // The owner deletes every job, then the hub stops: the stop records zero.
        sqlx::query("DELETE FROM scheduled_jobs")
            .execute(&pool)
            .await
            .unwrap();
        crate::control::mark_stopped(&pool).await.unwrap();
        let check = boot_check(&pool, &healthy()).await.unwrap();
        assert!(check.issues.is_empty(), "{check:?}");
        assert!(!start(&pool, &transport, &healthy(), true).await);
        assert!(transport.0.lock().unwrap().is_empty());

        // Jobs again, a stop with them, and a start that finds none: that is told, once.
        seed_job(&pool, "again", 1, 0, "{}").await;
        crate::control::mark_stopped(&pool).await.unwrap();
        sqlx::query("DELETE FROM scheduled_jobs")
            .execute(&pool)
            .await
            .unwrap();
        assert!(start(&pool, &transport, &healthy(), true).await);
        assert!(!start(&pool, &transport, &healthy(), true).await);
        let posts = transport.0.lock().unwrap();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(
            posts[0].contains("예약 작업이 0개예요(중지 전 1개)"),
            "{}",
            posts[0]
        );
    }

    #[tokio::test]
    async fn a_lost_job_table_is_still_told_after_a_second_check_before_delivery() {
        let pool = liveness_pool().await;
        seed_job(&pool, "daily", 1, 0, "{}").await;
        assert!(!start(&pool, &sent(true), &healthy(), true).await);
        sqlx::query("DELETE FROM scheduled_jobs")
            .execute(&pool)
            .await
            .unwrap();

        // The boot check queues the line, but no transport takes it.
        assert!(start(&pool, &sent(false), &healthy(), true).await);
        let lines = queued_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].1, "{lines:?}");

        // The lease changes before delivery: the rerun still finds the jobs missing and hands
        // the same line back for delivery.
        let transport = sent(true);
        let standby_now = BootFacts {
            lease: Some(standby(Some("Laptop B"))),
            ..healthy()
        };
        let rerun = queue_self_check(&pool, &home(), &standby_now)
            .await
            .unwrap();
        assert_eq!(rerun.queued, None);
        assert_eq!(rerun.unsent.len(), 1, "{rerun:?}");
        assert_eq!(
            deliver(&pool, &transport, rerun.unsent[0]).await,
            LineDelivery::Delivered
        );
        let posts = transport.0.lock().unwrap().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(
            posts[0].contains("예약 작업이 0개예요(중지 전 1개)"),
            "{}",
            posts[0]
        );
        let live: Vec<_> = queued_lines(&pool)
            .await
            .into_iter()
            .filter(|(_, cancelled)| !cancelled)
            .collect();
        assert_eq!(live.len(), 1, "{live:?}");
        assert!(live[0].0.contains("예약 작업이 0개예요"), "{live:?}");
        let baseline: String = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(LAST_JOB_COUNT_KEY)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(baseline, "1", "a positive baseline is never replaced by 0");
    }

    /// A standby's no-holder line no transport took stays queued; a delivery pass for exactly
    /// that line is not satisfied by an older self-check line that was delivered (a missing
    /// owner), posts it once a transport is up, and then reports it delivered without posting it
    /// again. A cancelled line is missing.
    #[tokio::test]
    async fn a_queued_no_holder_line_is_delivered_by_its_own_id_only() {
        let pool = crate::storage::memory().await.unwrap();
        let owner_line = BootFacts {
            owner_missing: Some("FERRYX_HUB_SLACK_OWNER"),
            lease: Some(standby(Some("Laptop B"))),
            ..healthy()
        };
        let older = start_id(&pool, &sent(true), &owner_line, false)
            .await
            .expect("owner line queued");
        let no_holder = BootFacts {
            lease: Some(crate::control::LiveLease {
                no_holder_past_ttl: true,
                ..standby(None)
            }),
            ..healthy()
        };
        let id = start_id(&pool, &sent(false), &no_holder, false)
            .await
            .expect("no-holder line queued");
        assert_ne!(id, older);
        let retry = |transport: std::sync::Arc<Sent>| {
            let pool = pool.clone();
            async move { deliver(&pool, &transport, id).await }
        };
        assert_eq!(
            retry(sent(false)).await,
            LineDelivery::Pending,
            "the delivered owner line does not count"
        );
        let transport = sent(true);
        assert_eq!(retry(transport.clone()).await, LineDelivery::Delivered);
        assert_eq!(retry(transport.clone()).await, LineDelivery::Delivered);
        let posts = transport.0.lock().unwrap().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].contains("no machine holds") || posts[0].contains("맡은 머신이 없어요"));

        sqlx::query("UPDATE chat_outbox SET cancelled_at = 'now'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(retry(sent(true)).await, LineDelivery::Missing);
    }

    /// A no-holder line is bound to its span. A restart in the same span gets the line queued
    /// for it back (to post it, or to report it delivered); a restart in a later span queues a
    /// new line and never hands back the earlier span's, delivered or not.
    #[tokio::test]
    async fn a_no_holder_line_is_handed_back_only_for_its_own_span() {
        let pool = crate::storage::memory().await.unwrap();
        let no_holder = |since| BootFacts {
            lease: Some(crate::control::LiveLease {
                no_holder_past_ttl: true,
                ..standby(None)
            }),
            no_holder_span: Some((3, since)),
            ..healthy()
        };
        let first = start_id(&pool, &sent(false), &no_holder(100), false)
            .await
            .expect("queued");
        // The restarted daemon's self-check in the same span: the same, undelivered line.
        assert_eq!(
            start_id(&pool, &sent(false), &no_holder(100), false).await,
            Some(first)
        );
        let transport = sent(true);
        deliver(&pool, &transport, first).await;
        assert_eq!(
            start_id(&pool, &transport, &no_holder(100), false).await,
            Some(first),
            "delivered: handed back to be reported, not posted again"
        );
        assert_eq!(transport.0.lock().unwrap().len(), 1);

        // Down while another machine held the lease; back in the span after it.
        let second = start_id(&pool, &transport, &no_holder(900), false)
            .await
            .expect("a later span is a new line");
        assert_ne!(second, first);
        assert_eq!(transport.0.lock().unwrap().len(), 2);

        let standby_line = BootFacts {
            lease: Some(standby(Some("Laptop B"))),
            ..healthy()
        };
        start_id(&pool, &sent(true), &standby_line, false).await;
        assert_eq!(
            start_id(&pool, &sent(true), &standby_line, false).await,
            None,
            "only a no-holder outcome hands its line back"
        );
    }

    /// The relay session drops and comes back inside one no-holder span: the outcome in between
    /// (lease unavailable) is told, but the span's line is neither cancelled nor told again; a
    /// regrant and release in the same second is another span (another fence), told anew.
    #[tokio::test]
    async fn a_relay_flap_never_tells_a_no_holder_span_twice() {
        let pool = crate::storage::memory().await.unwrap();
        let no_holder = |span| BootFacts {
            lease: Some(crate::control::LiveLease {
                no_holder_past_ttl: true,
                ..standby(None)
            }),
            no_holder_span: Some(span),
            ..healthy()
        };
        let session_down = BootFacts {
            lease: Some(crate::control::LiveLease {
                lease_unavailable: Some(crate::control::PromotionBlock {
                    code: "LEASE_RELAY_SESSION_DOWN".into(),
                    message: "relay session down".into(),
                }),
                ..standby(None)
            }),
            ..healthy()
        };
        let transport = sent(true);
        let line = start_id(&pool, &transport, &no_holder((3, 100)), false)
            .await
            .expect("told");
        assert!(start(&pool, &transport, &session_down, false).await);
        assert_eq!(
            start_id(&pool, &transport, &no_holder((3, 100)), false).await,
            Some(line),
            "the same span hands back its line"
        );
        assert_eq!(
            start_id(&pool, &transport, &no_holder((3, 100)), false).await,
            Some(line)
        );
        {
            let posts = transport.0.lock().unwrap();
            assert_eq!(
                posts.len(),
                2,
                "the span once, the session drop once: {posts:?}"
            );
        }

        // Undelivered and the session drops: the line stays queued for the retry.
        let quiet = sent(false);
        let undelivered = start_id(&pool, &quiet, &no_holder((5, 100)), false)
            .await
            .expect("same second, another fence: a new span");
        assert_ne!(undelivered, line);
        assert!(start(&pool, &quiet, &session_down, false).await);
        assert_eq!(
            start_id(&pool, &quiet, &no_holder((5, 100)), false).await,
            Some(undelivered)
        );
        let live: Vec<_> = queued_lines(&pool)
            .await
            .into_iter()
            .filter(|(_, cancelled)| !cancelled)
            .collect();
        assert!(
            live.iter()
                .any(|(text, _)| text.contains("맡은 머신이 없어요")
                    || text.contains("no machine holds")),
            "{live:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_self_checks_post_one_line() {
        let pool = crate::storage::memory().await.unwrap();
        let transport = sent(true);
        let no_owner = BootFacts {
            owner_missing: Some("FERRYX_HUB_TELEGRAM_OWNER"),
            ..healthy()
        };
        let runs: Vec<_> = (0..8)
            .map(|_| {
                let pool = pool.clone();
                let transport = transport.clone();
                let facts = no_owner.clone();
                tokio::spawn(async move { start(&pool, &transport, &facts, true).await })
            })
            .collect();
        let mut queued = 0;
        for run in runs {
            queued += usize::from(run.await.unwrap());
        }
        assert_eq!(queued, 1);
        let posts = transport.0.lock().unwrap().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(
            posts[0].contains("FERRYX_HUB_TELEGRAM_OWNER"),
            "{}",
            posts[0]
        );
        assert_eq!(queued_lines(&pool).await.len(), 1);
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

    const TB: u64 = 1_000 * DISK_GB;

    fn at_hour(hour: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-12-14T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc)
            + chrono::Duration::hours(hour)
    }

    async fn disk_alert_lines(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM chat_outbox WHERE cancelled_at IS NULL ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[test]
    fn disk_levels_follow_the_percent_and_gigabyte_watermarks() {
        assert_eq!(disk_level(TB, TB / 100 * 9), Some(DiskLevel::Low));
        assert_eq!(disk_level(TB, TB / 100 * 12), Some(DiskLevel::Holding));
        assert_eq!(
            disk_level(TB, TB / 100 * 15),
            Some(DiskLevel::Holding),
            "re-arm is above 15%"
        );
        assert_eq!(disk_level(TB, TB / 100 * 16), Some(DiskLevel::Clear));
        // A small volume: the gigabyte levels decide although the share is high.
        let small = 100 * DISK_GB;
        assert_eq!(disk_level(small, 14 * DISK_GB), Some(DiskLevel::Low));
        assert_eq!(disk_level(small, 20 * DISK_GB), Some(DiskLevel::Holding));
        assert_eq!(disk_level(small, 30 * DISK_GB), Some(DiskLevel::Clear));
        assert_eq!(disk_level(0, 0), None);
        assert_eq!(disk_level(small, small + 1), None);
    }

    /// 9%, 9%, 12%, 16%, 9% free is two alerts: the first crossing, then the one after the
    /// volume re-armed above 15%; the repeat and the holding sample say nothing.
    #[tokio::test]
    async fn a_low_disk_alerts_once_per_crossing_and_rearms_only_above_the_higher_level() {
        use crate::outages::OutageState::{Active, Recovered};
        let pool = crate::storage::memory().await.unwrap();
        let mut told = Vec::new();
        for (step, percent) in [9u64, 9, 12, 16, 9].into_iter().enumerate() {
            let sample = Some((TB, TB / 100 * percent));
            let hour = 2 * i64::try_from(step).unwrap();
            told.push(
                watch_disk(&pool, "owner-dm", sample, at_hour(hour))
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(
            told,
            vec![Some(Active), None, None, Some(Recovered), Some(Active)]
        );
        let lines = disk_alert_lines(&pool).await;
        assert_eq!(
            lines.iter().filter(|line| line.contains("⚠️")).count(),
            2,
            "{lines:?}"
        );
        assert_eq!(lines.len(), 3, "two alerts and one recovery: {lines:?}");
        // An unreadable sample changes nothing.
        assert_eq!(
            watch_disk(&pool, "owner-dm", None, at_hour(12))
                .await
                .unwrap(),
            None
        );
        assert_eq!(disk_alert_lines(&pool).await.len(), 3);
    }

    /// A relapse inside the outage flap window edits the first alert instead of posting again.
    #[tokio::test]
    async fn a_quick_disk_relapse_edits_the_first_alert() {
        use crate::outages::OutageState::{Active, Recovered};
        let pool = crate::storage::memory().await.unwrap();
        let start = at_hour(0);
        let low = Some((TB, TB / 100 * 9));
        assert_eq!(
            watch_disk(&pool, "owner-dm", low, start).await.unwrap(),
            Some(Active)
        );
        let clear = Some((TB, TB / 100 * 20));
        let later = start + chrono::Duration::minutes(10);
        assert_eq!(
            watch_disk(&pool, "owner-dm", clear, later).await.unwrap(),
            Some(Recovered)
        );
        let relapse = start + chrono::Duration::minutes(20);
        assert_eq!(
            watch_disk(&pool, "owner-dm", low, relapse).await.unwrap(),
            None
        );
        let lines = disk_alert_lines(&pool).await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("🔁"),
            "the first alert carries the flap line: {lines:?}"
        );
    }

    #[tokio::test]
    async fn preflight_collects_all_checks_and_never_leaks_secret_values() {
        let pool = crate::storage::memory().await.unwrap();
        crate::harness::upsert_harness(
            &pool,
            crate::harness::HarnessUpsert {
                id: Some("preflight-test-harness".to_owned()),
                name: "Preflight Test Harness".to_owned(),
                kind: crate::harness::HarnessKind::Custom,
                command: "echo".to_owned(),
                args: vec![],
                default_model: None,
                byok_provider: Some("test".to_owned()),
                byok_env_var: Some("FERRYX_TEST_BYOK_KEY".to_owned()),
                permission_mode: crate::harness::PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();

        let byok_secret = "sk-super-secret-byok-value-9999";
        let tg_secret = "999999:telegram-super-secret-token";
        let env = std::collections::BTreeMap::from([
            ("FERRYX_TEST_BYOK_KEY".to_owned(), byok_secret.to_owned()),
            ("FERRYX_HUB_TELEGRAM_TOKEN".to_owned(), tg_secret.to_owned()),
        ]);

        let report = crate::hub_env::with_fallback(env, preflight(&pool)).await;
        let ids: Vec<&str> = report.checks.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "sqlite_integrity",
                "local_harnesses",
                "harness_byok_env",
                "channel_tokens",
                "disk_pressure",
            ]
        );

        let check = |name: &str| {
            report
                .checks
                .iter()
                .find(|c| c.id == name)
                .unwrap_or_else(|| panic!("missing check {name}"))
        };
        assert_eq!(check("sqlite_integrity").status, PreflightStatus::Ok);
        assert_eq!(check("harness_byok_env").status, PreflightStatus::Ok);
        assert_eq!(check("channel_tokens").status, PreflightStatus::Ok);

        let serialized = serde_json::to_string(&report).unwrap();
        assert!(serialized.contains("FERRYX_TEST_BYOK_KEY"));
        assert!(serialized.contains("FERRYX_HUB_TELEGRAM_TOKEN"));
        assert!(
            !serialized.contains(byok_secret),
            "preflight must never leak BYOK secret values"
        );
        assert!(
            !serialized.contains(tg_secret),
            "preflight must never leak channel token values"
        );
    }

    #[tokio::test]
    async fn preflight_warns_on_missing_byok_key_without_short_circuiting() {
        let pool = crate::storage::memory().await.unwrap();
        crate::harness::upsert_harness(
            &pool,
            crate::harness::HarnessUpsert {
                id: Some("preflight-missing-key".to_owned()),
                name: "Missing Key Harness".to_owned(),
                kind: crate::harness::HarnessKind::Custom,
                command: "echo".to_owned(),
                args: vec![],
                default_model: None,
                byok_provider: Some("test".to_owned()),
                byok_env_var: Some("FERRYX_MISSING_PREFLIGHT_TEST_KEY".to_owned()),
                permission_mode: crate::harness::PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();

        let report = preflight(&pool).await;
        assert_eq!(report.checks.len(), 5);
        let byok = report
            .checks
            .iter()
            .find(|c| c.id == "harness_byok_env")
            .unwrap();
        assert_eq!(byok.status, PreflightStatus::Warn);
        assert!(byok.summary.contains("FERRYX_MISSING_PREFLIGHT_TEST_KEY"));
        assert!(byok.why.is_some());
        assert!(byok.fix.is_some());
        assert!(byok.then_run.is_some());
    }
}
