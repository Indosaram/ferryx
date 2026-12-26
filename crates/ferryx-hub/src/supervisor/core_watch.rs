//! A watchdog that does not use the supervisor's core: it tells the owner once when the core
//! stops and once when it is back, and sends the usage warnings and the spend guard's lines. What the owner was told is kept
//! in `hub_meta`, so a restart neither repeats nor loses a line.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::core_agent::SupervisorCore;
use crate::error::Result;

const KEY: &str = "core_watch";
/// The core must stay down this long before the owner hears of it, so a start or a quick
/// restart says nothing.
const DOWN_GRACE_SECS: i64 = 60;
/// A look asks the harness host, which probes every harness in a new process.
const INTERVAL: Duration = Duration::from_secs(60);

async fn state(pool: &SqlitePool) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(KEY)
            .fetch_optional(pool)
            .await?,
    )
}

async fn remember(pool: &SqlitePool, value: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(KEY)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

async fn forget(pool: &SqlitePool) -> Result<()> {
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(KEY)
        .execute(pool)
        .await?;
    Ok(())
}

/// One look at the core at `now`. Returns whether the owner was told something.
pub async fn tick(
    pool: &SqlitePool,
    owner_session: &str,
    core_up: bool,
    now: DateTime<Utc>,
) -> Result<bool> {
    let last = state(pool).await?;
    let last = last.as_deref().and_then(|value| value.split_once(' '));
    let text = match (core_up, last) {
        (false, None) => {
            remember(pool, &format!("down {}", now.to_rfc3339())).await?;
            return Ok(false);
        }
        (false, Some(("down", since))) => {
            let due = DateTime::parse_from_rfc3339(since)
                .ok()
                .is_none_or(|since| {
                    now.signed_duration_since(since).num_seconds() >= DOWN_GRACE_SECS
                });
            if !due {
                return Ok(false);
            }
            remember(pool, &format!("told {since}")).await?;
            crate::locale::text(
                &format!("수퍼바이저의 두뇌가 `{since}`부터 멈춰 있습니다. '상태'와 '모두 멈춰'는 계속 동작합니다."),
                &format!("The supervisor's core has been down since `{since}`. 'status' and 'stop everything' still work."),
            )
        }
        (false, Some(_)) => return Ok(false),
        (true, Some(("told", since))) => {
            forget(pool).await?;
            crate::locale::text(
                &format!("수퍼바이저의 두뇌가 다시 동작합니다 (`{since}`부터 멈춰 있었음)."),
                &format!("The supervisor's core is back (it was down since `{since}`)."),
            )
        }
        (true, Some(_)) => {
            forget(pool).await?;
            return Ok(false);
        }
        (true, None) => return Ok(false),
    };
    crate::owner_alert::notify_owner(pool, owner_session, &text).await?;
    Ok(true)
}

async fn core_up() -> bool {
    let Some(core) = super::core_agent::installed() else {
        return false;
    };
    match core.readiness().await {
        Ok(status) => status.available,
        Err(error) => {
            tracing::warn!(%error, "the core's state was not read");
            false
        }
    }
}

/// Watches the core for as long as the hub generation lives.
pub async fn serve(pool: SqlitePool, owner_session: String) {
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let core_up = core_up().await;
        let now = Utc::now();
        if let Err(error) = tick(&pool, &owner_session, core_up, now).await {
            tracing::warn!(%error, "the core watchdog pass failed");
        }
        if let Err(error) = super::usage_limits::warn_near_limits(&pool, &owner_session, now).await
        {
            tracing::warn!(%error, "usage limits were not checked");
        }
        if let Err(error) = crate::spend_guard::send_notices(&pool, &owner_session).await {
            tracing::warn!(%error, "the reasons runs did not start were not sent");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_lasting_stop_is_told_once_and_so_is_the_return() {
        let pool = crate::storage::memory().await.unwrap();
        let owner = "slack:C:U";
        let start = Utc::now();
        let at = |secs| start + chrono::Duration::seconds(secs);
        assert!(!tick(&pool, owner, false, at(0)).await.unwrap());
        assert!(!tick(&pool, owner, false, at(30)).await.unwrap());
        assert!(tick(&pool, owner, false, at(60)).await.unwrap());
        assert!(!tick(&pool, owner, false, at(600)).await.unwrap());
        assert!(tick(&pool, owner, true, at(700)).await.unwrap());
        assert!(!tick(&pool, owner, true, at(800)).await.unwrap());
    }

    #[tokio::test]
    async fn a_short_stop_says_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        let start = Utc::now();
        assert!(!tick(&pool, "slack:C:U", false, start).await.unwrap());
        assert!(!tick(&pool, "slack:C:U", true, start).await.unwrap());
        assert_eq!(state(&pool).await.unwrap(), None);
    }
}
