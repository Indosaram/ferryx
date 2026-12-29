//! A watchdog that does not use the supervisor's core: it tells the owner once when the core
//! stops and once when it is back, and sends the usage warnings and the spend guard's lines. What the owner was told is kept
//! in `hub_meta`, so a restart neither repeats nor loses a line.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::error::Result;

const KEY: &str = "core_watch";
/// The core must stay down this long before the owner hears of it, so a start or a quick
/// restart says nothing.
const DOWN_GRACE_SECS: i64 = 60;
/// How often the watchdog looks.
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

/// One look at the core at `now`; `why` is the reason it is down, when known. Returns whether
/// the owner was told something.
pub async fn tick(
    pool: &SqlitePool,
    owner_session: &str,
    core_up: bool,
    why: Option<&str>,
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
            let why = why.unwrap_or("its reason is not known");
            crate::locale::text(
                &format!("수퍼바이저의 두뇌가 `{since}`부터 멈춰 있습니다. 이유: {why}. 수퍼바이저 설정에서 두뇌 에이전트를 확인해 주세요. '상태'와 '모두 멈춰'는 계속 동작합니다."),
                &format!("The supervisor's core has been down since `{since}`: {why}. Check the core agent in the supervisor settings. 'status' and 'stop everything' still work."),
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

/// Whether the supervisor is up, and why not when it is down: the one answer every screen gives
/// ([`super::core_agent::pane_status`]).
async fn core_state(pool: &SqlitePool) -> Result<(bool, Option<String>)> {
    let host = super::pane_host::installed().map(|launcher| std::sync::Arc::clone(launcher.host()));
    let status = super::core_agent::pane_status(pool, host.as_deref()).await?;
    Ok((status.available, status.reason))
}

/// One watchdog look at the owner's supervisor session at `now`. Returns whether the owner was
/// told something.
pub async fn pass(pool: &SqlitePool, owner_session: &str, now: DateTime<Utc>) -> Result<bool> {
    let (up, why) = core_state(pool).await?;
    tick(pool, owner_session, up, why.as_deref(), now).await
}

const GUARD_KEY: &str = "guard_watch";

/// Tells the owner once that goals cannot start because no command guard can be armed (R2A-6),
/// and forgets it once they can, so a later outage is told again. Returns whether he was told.
pub async fn guard_tick(pool: &SqlitePool, owner_session: &str) -> Result<bool> {
    let told: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(GUARD_KEY)
        .fetch_optional(pool)
        .await?;
    let stalled = super::run_queue::guard_stalled(pool).await?;
    match (stalled, told) {
        (Some(why), None) => {
            sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?, 'told')")
                .bind(GUARD_KEY)
                .execute(pool)
                .await?;
            let text = crate::locale::text(
                &format!("작업이 시작되지 못하고 있습니다. 에이전트의 명령 검사(command guard)를 켤 수 없습니다: {why}. 작업은 점점 긴 간격으로 다시 시도되고, 'hub status'에 원인이 나옵니다."),
                &format!("Work cannot start: no agent can be started with its command guard ({why}). It is tried again at growing intervals; 'hub status' shows the cause."),
            );
            crate::owner_alert::notify_owner(pool, owner_session, &text).await?;
            Ok(true)
        }
        (None, Some(_)) => {
            sqlx::query("DELETE FROM hub_meta WHERE key = ?")
                .bind(GUARD_KEY)
                .execute(pool)
                .await?;
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// Watches the core for as long as the hub generation lives.
pub async fn serve(pool: SqlitePool, owner_session: String) {
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let now = Utc::now();
        if let Err(error) = pass(&pool, &owner_session, now).await {
            tracing::warn!(%error, "the core watchdog pass failed");
        }
        if let Err(error) = guard_tick(&pool, &owner_session).await {
            tracing::warn!(%error, "goals waiting for a command guard were not checked");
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
        assert!(!tick(&pool, owner, false, None, at(0)).await.unwrap());
        assert!(!tick(&pool, owner, false, None, at(30)).await.unwrap());
        assert!(tick(&pool, owner, false, None, at(60)).await.unwrap());
        assert!(!tick(&pool, owner, false, None, at(600)).await.unwrap());
        assert!(tick(&pool, owner, true, None, at(700)).await.unwrap());
        assert!(!tick(&pool, owner, true, None, at(800)).await.unwrap());
    }

    /// Writes the owner's pane session as the hub does: `updated_at` in RFC 3339, the form
    /// `core_agent::start_overdue` reads (a time it cannot read counts as a start that hangs).
    async fn owner_session_in(pool: &SqlitePool, state: &str, last_error: Option<&str>) {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO supervisor_pane_sessions(session, kind, title, agent, wanted_agent, cwd,
                 state, last_error, created_at, updated_at)
             VALUES('default', 'owner', 'Supervisor', 'maho', 'maho', '/tmp', ?, ?, ?, ?)
             ON CONFLICT(session) DO UPDATE SET state = excluded.state,
                 last_error = excluded.last_error, updated_at = excluded.updated_at",
        )
        .bind(state)
        .bind(last_error)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A pane session that is starting, working or waiting is not a core that is down, whatever
    /// the old harness host lists; one that cannot run is, with its own reason.
    #[tokio::test]
    async fn the_core_is_the_owners_pane_session() {
        let pool = crate::storage::memory().await.unwrap();
        use crate::supervisor::core_agent::{save_settings, CoreChoice, CoreSettings};
        let settings = CoreSettings {
            core: CoreChoice {
                harness: "omo-compatible".to_owned(),
                model: None,
            },
            fallback: None,
        };
        save_settings(&pool, &settings).await.unwrap();
        let owner = "slack:C:U";
        let start = Utc::now();
        let at = |secs| start + chrono::Duration::seconds(secs);
        assert!(!pass(&pool, owner, at(0)).await.unwrap(), "no session yet");
        for (state, secs) in [
            ("starting", 60),
            ("live", 120),
            ("idle", 180),
            ("stopped", 240),
        ] {
            owner_session_in(&pool, state, None).await;
            assert!(!pass(&pool, owner, at(secs)).await.unwrap(), "{state}");
        }
        assert_eq!(state(&pool).await.unwrap(), None, "never counted as down");

        owner_session_in(
            &pool,
            "failing",
            Some("PANE_LAUNCH_FAILED: no such program"),
        )
        .await;
        assert!(
            !pass(&pool, owner, at(300)).await.unwrap(),
            "a start that failed once"
        );
        assert!(
            pass(&pool, owner, at(360)).await.unwrap(),
            "one that keeps failing is told"
        );
        owner_session_in(&pool, "live", None).await;
        assert!(pass(&pool, owner, at(420)).await.unwrap(), "and its return");
    }

    #[tokio::test]
    async fn a_short_stop_says_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        let start = Utc::now();
        assert!(!tick(&pool, "slack:C:U", false, None, start).await.unwrap());
        assert!(!tick(&pool, "slack:C:U", true, None, start).await.unwrap());
        assert_eq!(state(&pool).await.unwrap(), None);
    }
}
