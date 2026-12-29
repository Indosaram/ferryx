//! Token limits per owner command and per day, over `supervisor_usage_limits` and
//! `supervisor_run_usage`. A command's usage is its goal and every part of it. At a limit no new
//! run starts; near it the owner is told once ([`warn_near_limits`]). The day is the owner's local
//! day, and a run's whole usage counts for the day it last reported. A run whose agent reported
//! no usage has unknown (NULL) tokens: it is counted and named as such, never as zero.

use chrono::{DateTime, NaiveTime, Utc};
use sqlx::SqlitePool;

use crate::error::Result;
use crate::storage::now_rfc3339;

/// Share of a limit, in percent, at which the owner is warned.
const WARN_PERCENT: i64 = 80;
/// `hub_meta` key prefix of a warning already sent.
const WARNED_PREFIX: &str = "usage_warned:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Goal,
    Day,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Goal => "goal",
            Self::Day => "day",
        }
    }
}

/// Sets or, with `None`, lifts the owner's limit.
pub async fn set_limit(pool: &SqlitePool, scope: Scope, max_tokens: Option<i64>) -> Result<()> {
    match max_tokens {
        Some(max) => {
            sqlx::query(
                "INSERT INTO supervisor_usage_limits(scope, max_tokens) VALUES(?, ?)
                 ON CONFLICT(scope) DO UPDATE SET max_tokens = excluded.max_tokens",
            )
            .bind(scope.as_str())
            .bind(max)
            .execute(pool)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM supervisor_usage_limits WHERE scope = ?")
                .bind(scope.as_str())
                .execute(pool)
                .await?;
        }
    }
    // A new limit is warned about again.
    sqlx::query("DELETE FROM hub_meta WHERE key LIKE ?")
        .bind(format!("{WARNED_PREFIX}{}:%", scope.as_str()))
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn limit(pool: &SqlitePool, scope: Scope) -> Result<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT max_tokens FROM supervisor_usage_limits WHERE scope = ?")
            .bind(scope.as_str())
            .fetch_optional(pool)
            .await?,
    )
}

/// Records what `run_id` has used in total so far; a later, smaller report never lowers it.
pub async fn record_usage(pool: &SqlitePool, run_id: &str, tokens: u64) -> Result<()> {
    sqlx::query(
        "INSERT INTO supervisor_run_usage(run_id, tokens, updated_at) VALUES(?, ?, ?)
         ON CONFLICT(run_id) DO UPDATE SET
             tokens = MAX(COALESCE(tokens, 0), excluded.tokens), updated_at = excluded.updated_at",
    )
    .bind(run_id)
    .bind(i64::try_from(tokens).unwrap_or(i64::MAX))
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Records the finished turn of the message `request_id`, once: a repeat (a retry, a hub restart)
/// changes nothing. `None` tokens means the agent reported no usage; a later report that knows
/// them fills them in, without moving the turn to another day.
pub async fn record_turn(
    pool: &SqlitePool,
    request_id: &str,
    goal_id: Option<&str>,
    tokens: Option<u64>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO supervisor_run_usage(run_id, tokens, goal_id, updated_at) VALUES(?, ?, ?, ?)
         ON CONFLICT(run_id) DO UPDATE SET tokens = excluded.tokens
          WHERE supervisor_run_usage.tokens IS NULL AND excluded.tokens IS NOT NULL",
    )
    .bind(request_id)
    .bind(tokens.map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX)))
    .bind(goal_id)
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

fn day_start(now: DateTime<Utc>) -> DateTime<Utc> {
    let zone = crate::locale::current().timezone;
    now.with_timezone(&zone)
        .date_naive()
        .and_time(NaiveTime::MIN)
        .and_local_timezone(zone)
        .earliest()
        .map_or(now, |start| start.with_timezone(&Utc))
}

pub async fn used_today(pool: &SqlitePool, now: DateTime<Utc>) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(SUM(tokens), 0) FROM supervisor_run_usage
          WHERE julianday(updated_at) >= julianday(?)",
    )
    .bind(day_start(now).to_rfc3339())
    .fetch_one(pool)
    .await?)
}

/// How many of today's runs reported no usage.
pub async fn unknown_runs_today(pool: &SqlitePool, now: DateTime<Utc>) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_run_usage
          WHERE tokens IS NULL AND julianday(updated_at) >= julianday(?)",
    )
    .bind(day_start(now).to_rfc3339())
    .fetch_one(pool)
    .await?)
}

/// The owner command `goal_id` belongs to: its parent when it is a part, else itself.
async fn command_of(pool: &SqlitePool, goal_id: &str) -> Result<String> {
    let parent: Option<String> = sqlx::query_scalar(
        "SELECT parent_goal_id FROM supervisor_goal_parts WHERE child_goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?;
    Ok(parent.unwrap_or_else(|| goal_id.to_owned()))
}

async fn used_by_command(pool: &SqlitePool, root: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(SUM(u.tokens), 0)
           FROM supervisor_run_usage u LEFT JOIN supervisor_goal_runs r ON r.run_id = u.run_id
          WHERE COALESCE(u.goal_id, r.goal_id) = ?1 OR COALESCE(u.goal_id, r.goal_id) IN
                (SELECT child_goal_id FROM supervisor_goal_parts WHERE parent_goal_id = ?1)",
    )
    .bind(root)
    .fetch_one(pool)
    .await?)
}

/// Why nothing may start while the owner's "stop everything" stands.
pub const STOPPED: &str = "everything is stopped until the owner says resume";

/// Why no new run may start for `goal_id` now, or `None` when one may.
pub async fn may_start(pool: &SqlitePool, goal_id: &str) -> Result<Option<String>> {
    if crate::control_state::supervisor_stopped(pool).await? {
        return Ok(Some(STOPPED.to_owned()));
    }
    Ok(reached(pool, goal_id).await?.map(|reached| reached.why))
}

/// A limit that is used up.
struct Reached {
    /// The `hub_meta` key under which the owner is told of it once; a new limit is told again.
    told_key: String,
    why: String,
    /// What the owner is told when internal work is held at it, in his language only: a line
    /// with another language's prose in it is not posted.
    held_line: String,
}

async fn reached(pool: &SqlitePool, goal_id: &str) -> Result<Option<Reached>> {
    if let Some(max) = limit(pool, Scope::Day).await? {
        let now = Utc::now();
        let used = used_today(pool, now).await?;
        if used >= max {
            let unknown = unknown_runs_today(pool, now).await?;
            let unknown = match unknown {
                0 => String::new(),
                runs => format!(", plus {runs} runs of unknown usage"),
            };
            return Ok(Some(Reached {
                told_key: format!("{WARNED_PREFIX}day:held:{}", day_start(now).to_rfc3339()),
                why: format!("the daily usage limit is reached ({used} of {max} tokens{unknown})"),
                held_line: crate::locale::text(
                    &format!("오늘 사용량이 {used}/{max} 토큰으로 한도에 닿아 새 작업을 잠시 멈췄습니다. 한도가 풀리면 이어서 실행됩니다."),
                    &format!("Today's usage is {used} of {max} tokens, at the limit, so background work waits. It runs when the limit resets."),
                ),
            }));
        }
    }
    if let Some(max) = limit(pool, Scope::Goal).await? {
        let root = command_of(pool, goal_id).await?;
        let used = used_by_command(pool, &root).await?;
        if used >= max {
            return Ok(Some(Reached {
                told_key: format!("{WARNED_PREFIX}goal:held:{root}"),
                why: format!("this task's usage limit is reached ({used} of {max} tokens)"),
                held_line: crate::locale::text(
                    &format!("작업 {root}의 사용량이 {used}/{max} 토큰으로 한도에 닿아 이 작업을 잠시 멈췄습니다. 한도를 올리면 이어서 실행됩니다."),
                    &format!("Task {root} has used {used} of {max} tokens, at its limit, so it waits. It runs when the limit is raised."),
                ),
            }));
        }
    }
    Ok(None)
}

/// Tells the owner, once for each limit reached, that internal work is held at it. Says nothing
/// when no limit is reached.
pub async fn tell_held_once(pool: &SqlitePool, owner_session: &str, goal_id: &str) -> Result<()> {
    let Some(reached) = reached(pool, goal_id).await? else {
        return Ok(());
    };
    let told: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM hub_meta WHERE key = ?)")
        .bind(&reached.told_key)
        .fetch_one(pool)
        .await?;
    if told {
        return Ok(());
    }
    // Kept in the outbox and retried there; marked only once it is queued.
    crate::owner_alert::notify_owner(pool, owner_session, &reached.held_line).await?;
    sqlx::query("INSERT OR IGNORE INTO hub_meta(key, value) VALUES(?, ?)")
        .bind(&reached.told_key)
        .bind(now_rfc3339())
        .execute(pool)
        .await?;
    Ok(())
}

/// Tells the owner, once per day and once per command, that a limit is near. Returns how many
/// warnings were sent.
pub async fn warn_near_limits(
    pool: &SqlitePool,
    owner_session: &str,
    now: DateTime<Utc>,
) -> Result<usize> {
    let mut near = Vec::new();
    if let Some(max) = limit(pool, Scope::Day).await? {
        let used = used_today(pool, now).await?;
        if used.saturating_mul(100) >= max.saturating_mul(WARN_PERCENT) {
            let day = day_start(now).to_rfc3339();
            near.push((
                format!("{WARNED_PREFIX}day:{day}"),
                crate::locale::text(
                    &format!("오늘 사용량이 {used}/{max} 토큰입니다. 한도에 닿으면 새 작업을 시작하지 않습니다."),
                    &format!("Today's usage is {used} of {max} tokens. At the limit no new work starts."),
                ),
            ));
        }
    }
    if let Some(max) = limit(pool, Scope::Goal).await? {
        let live: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT goal_id FROM supervisor_goal_runs WHERE state IN ('queued','running')",
        )
        .fetch_all(pool)
        .await?;
        for goal_id in live {
            let root = command_of(pool, &goal_id).await?;
            let used = used_by_command(pool, &root).await?;
            let key = format!("{WARNED_PREFIX}goal:{root}");
            if used.saturating_mul(100) >= max.saturating_mul(WARN_PERCENT)
                && !near.iter().any(|(known, _)| *known == key)
            {
                near.push((
                    key,
                    crate::locale::text(
                        &format!("작업 {root}의 사용량이 {used}/{max} 토큰입니다. 한도에 닿으면 이 작업의 새 실행을 시작하지 않습니다."),
                        &format!("Task {root} has used {used} of {max} tokens. At the limit it starts no new run."),
                    ),
                ));
            }
        }
    }
    let mut sent = 0;
    for (key, text) in near {
        let new = sqlx::query("INSERT OR IGNORE INTO hub_meta(key, value) VALUES(?, ?)")
            .bind(&key)
            .bind(now.to_rfc3339())
            .execute(pool)
            .await?
            .rows_affected();
        if new == 1 {
            // Kept in the outbox and retried there when no transport takes it now.
            crate::owner_alert::notify_owner(pool, owner_session, &text).await?;
            sent += 1;
        }
    }
    Ok(sent)
}

/// Sets a daily limit that work done today already used up.
#[cfg(any(test, feature = "test-support"))]
pub async fn use_up_today(pool: &SqlitePool) {
    set_limit(pool, Scope::Day, Some(1)).await.unwrap();
    // A chat's run: no goal run has its id.
    record_usage(pool, "spent", 1).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(pool: &SqlitePool, run_id: &str, goal_id: &str, tokens: u64) {
        sqlx::query(
            "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at)
             VALUES(?, ?, 1, 'h', 'running', 'now')",
        )
        .bind(run_id)
        .bind(goal_id)
        .execute(pool)
        .await
        .unwrap();
        record_usage(pool, run_id, tokens).await.unwrap();
    }

    async fn rows(pool: &SqlitePool) -> Vec<(String, Option<i64>)> {
        sqlx::query_as("SELECT run_id, tokens FROM supervisor_run_usage ORDER BY run_id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_turn_is_recorded_once_and_unknown_usage_is_never_zero() {
        let pool = pool().await;
        record_turn(&pool, "m1", Some("child"), Some(40))
            .await
            .unwrap();
        record_turn(&pool, "m1", Some("child"), Some(40))
            .await
            .unwrap();
        record_turn(&pool, "m1", Some("child"), None).await.unwrap();
        record_turn(&pool, "m2", None, None).await.unwrap();
        record_turn(&pool, "m2", None, None).await.unwrap();
        assert_eq!(
            rows(&pool).await,
            [("m1".to_owned(), Some(40)), ("m2".to_owned(), None)]
        );
        assert_eq!(used_today(&pool, Utc::now()).await.unwrap(), 40);
        assert_eq!(unknown_runs_today(&pool, Utc::now()).await.unwrap(), 1);
        // A pane turn counts against its command without a goal run of its own.
        assert_eq!(used_by_command(&pool, "parent").await.unwrap(), 40);
        set_limit(&pool, Scope::Day, Some(40)).await.unwrap();
        let why = may_start(&pool, "").await.unwrap().unwrap();
        assert!(why.contains("1 runs of unknown usage"), "{why}");
        // A later report that knows the usage fills it in, once.
        record_turn(&pool, "m2", None, Some(5)).await.unwrap();
        record_turn(&pool, "m2", None, Some(9)).await.unwrap();
        assert_eq!(used_today(&pool, Utc::now()).await.unwrap(), 45);
        assert_eq!(unknown_runs_today(&pool, Utc::now()).await.unwrap(), 0);
    }

    /// The report gate keeps a line that reads as working narration to itself, and the owner
    /// would then never hear that work is held.
    #[tokio::test]
    async fn held_lines_are_ones_the_gate_posts_in_either_language() {
        use crate::locale::OwnerLocale;
        for owner in [OwnerLocale::korean(), OwnerLocale::english_utc()] {
            crate::locale::scope(owner, async {
                let pool = pool().await;
                set_limit(&pool, Scope::Goal, Some(1)).await.unwrap();
                run(&pool, "r1", "parent", 1).await;
                let by_goal = reached(&pool, "parent").await.unwrap().unwrap();
                set_limit(&pool, Scope::Day, Some(1)).await.unwrap();
                let by_day = reached(&pool, "parent").await.unwrap().unwrap();
                for line in [by_goal.held_line, by_day.held_line] {
                    assert!(!crate::report_gate::is_leak(&line), "{line}");
                }
            })
            .await;
        }
    }

    #[tokio::test]
    async fn unknown_runs_cannot_pass_a_limit_forever() {
        let pool = pool().await;
        set_limit(&pool, Scope::Goal, Some(10)).await.unwrap();
        for number in 0..5 {
            record_turn(&pool, &format!("u{number}"), Some("parent"), None)
                .await
                .unwrap();
        }
        assert!(may_start(&pool, "parent").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn usage_recorded_before_the_migration_is_kept() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        for migration in crate::storage::migrator().iter() {
            if migration.version == 959 {
                sqlx::raw_sql(
                    "PRAGMA foreign_keys = OFF;
                     INSERT INTO supervisor_run_usage(run_id, tokens, updated_at)
                     VALUES('old', 7, '2026-01-01T00:00:00Z')",
                )
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
        }
        assert_eq!(rows(&pool).await, [("old".to_owned(), Some(7))]);
    }

    async fn pool() -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        // Usage is read from runs and parts alone; whole goals are not needed here.
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position)
             VALUES('child', 'parent', 'a', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn parts_count_against_their_command_and_the_limit_blocks_new_runs() {
        let pool = pool().await;
        set_limit(&pool, Scope::Goal, Some(100)).await.unwrap();
        run(&pool, "r1", "parent", 40).await;
        assert_eq!(may_start(&pool, "child").await.unwrap(), None);
        run(&pool, "r2", "child", 60).await;
        assert!(may_start(&pool, "child").await.unwrap().is_some());
        assert!(may_start(&pool, "parent").await.unwrap().is_some());
        assert_eq!(may_start(&pool, "other").await.unwrap(), None);
        record_usage(&pool, "r2", 1).await.unwrap();
        assert_eq!(used_by_command(&pool, "parent").await.unwrap(), 100);
        set_limit(&pool, Scope::Goal, None).await.unwrap();
        set_limit(&pool, Scope::Day, Some(100)).await.unwrap();
        assert!(may_start(&pool, "other").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_owner_is_warned_once_near_a_limit() {
        let pool = pool().await;
        set_limit(&pool, Scope::Day, Some(100)).await.unwrap();
        run(&pool, "r1", "parent", 79).await;
        let owner = "slack:C:U";
        assert_eq!(warn_near_limits(&pool, owner, Utc::now()).await.unwrap(), 0);
        record_usage(&pool, "r1", 80).await.unwrap();
        assert_eq!(warn_near_limits(&pool, owner, Utc::now()).await.unwrap(), 1);
        assert_eq!(warn_near_limits(&pool, owner, Utc::now()).await.unwrap(), 0);
    }
}
