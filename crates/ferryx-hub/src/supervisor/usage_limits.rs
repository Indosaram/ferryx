//! Token limits per owner command and per day, over `supervisor_usage_limits` and
//! `supervisor_run_usage`. A command's usage is its goal and every part of it. At a limit no new
//! run starts; near it the owner is told once ([`warn_near_limits`]). The day is the owner's local
//! day, and a run's whole usage counts for the day it last reported.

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
pub(crate) async fn set_limit(
    pool: &SqlitePool,
    scope: Scope,
    max_tokens: Option<i64>,
) -> Result<()> {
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
             tokens = MAX(tokens, excluded.tokens), updated_at = excluded.updated_at",
    )
    .bind(run_id)
    .bind(i64::try_from(tokens).unwrap_or(i64::MAX))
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
           FROM supervisor_run_usage u JOIN supervisor_goal_runs r ON r.run_id = u.run_id
          WHERE r.goal_id = ?1 OR r.goal_id IN
                (SELECT child_goal_id FROM supervisor_goal_parts WHERE parent_goal_id = ?1)",
    )
    .bind(root)
    .fetch_one(pool)
    .await?)
}

/// Why no new run may start for `goal_id` now, or `None` when one may.
pub async fn may_start(pool: &SqlitePool, goal_id: &str) -> Result<Option<String>> {
    if super::owner_commands::is_stopped(pool).await? {
        return Ok(Some(
            "everything is stopped until the owner says resume".to_owned(),
        ));
    }
    if let Some(max) = limit(pool, Scope::Day).await? {
        let used = used_today(pool, Utc::now()).await?;
        if used >= max {
            return Ok(Some(format!(
                "the daily usage limit is reached ({used} of {max} tokens)"
            )));
        }
    }
    if let Some(max) = limit(pool, Scope::Goal).await? {
        let used = used_by_command(pool, &command_of(pool, goal_id).await?).await?;
        if used >= max {
            return Ok(Some(format!(
                "this task's usage limit is reached ({used} of {max} tokens)"
            )));
        }
    }
    Ok(None)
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
#[cfg(test)]
pub(crate) async fn use_up_today(pool: &SqlitePool) {
    set_limit(pool, Scope::Day, Some(1)).await.unwrap();
    // Usage is read from this table alone; the run it names is not needed.
    let mut connection = pool.acquire().await.unwrap();
    for sql in [
        "PRAGMA foreign_keys = OFF",
        "INSERT INTO supervisor_run_usage(run_id, tokens, updated_at)
         VALUES('spent', 1, strftime('%Y-%m-%dT%H:%M:%SZ','now'))",
        "PRAGMA foreign_keys = ON",
    ] {
        sqlx::query(sql).execute(&mut *connection).await.unwrap();
    }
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
