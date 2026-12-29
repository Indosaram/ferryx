//! The one question asked before a message is typed or a worker is launched: may it start now?
//! What a person sent is refused with the reason, as a core turn is. Work the hub made itself is
//! held in `supervisor_held_work`, survives a restart, and is listed by [`ready`] once it may
//! start; the owner is told once when a usage limit is what holds it.

use sqlx::SqlitePool;

use super::usage_limits;
use crate::error::Result;
use crate::storage::now_rfc3339;

/// Who the work comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Someone sent it and reads the answer to it.
    Person,
    /// The hub made it itself.
    Internal,
}

#[derive(Debug, Clone, Copy)]
pub struct Work<'a> {
    pub request_id: &'a str,
    pub goal_id: Option<&'a str>,
    pub harness: &'a str,
    pub origin: Origin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Start,
    /// Kept until it may start.
    Held(String),
    Refused(String),
}

/// Whether `work` may start now: no stop, usage limit or fence holds it. An error means it may
/// not be started either.
pub async fn admit(pool: &SqlitePool, owner_session: &str, work: Work<'_>) -> Result<Admission> {
    let Some(why) = crate::spend_guard::hold(pool, work.harness, work.goal_id).await? else {
        forget(pool, work.request_id).await?;
        return Ok(Admission::Start);
    };
    if work.origin == Origin::Person {
        return Ok(Admission::Refused(why));
    }
    sqlx::query(
        "INSERT OR IGNORE INTO supervisor_held_work(request_id, goal_id, harness, held_at)
         VALUES(?, ?, ?, ?)",
    )
    .bind(work.request_id)
    .bind(work.goal_id)
    .bind(work.harness)
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    // A stop is the owner's own, and a fence has told him already.
    if !crate::control_state::supervisor_stopped(pool).await? {
        usage_limits::tell_held_once(pool, owner_session, work.goal_id.unwrap_or_default()).await?;
    }
    Ok(Admission::Held(why))
}

/// The held requests that may start now, the longest held first. Each stays held until [`admit`]
/// starts it or [`forget`] drops it.
pub async fn ready(pool: &SqlitePool) -> Result<Vec<String>> {
    let held: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT request_id, goal_id, harness FROM supervisor_held_work
          ORDER BY held_at, request_id",
    )
    .fetch_all(pool)
    .await?;
    let mut ready = Vec::new();
    for (request_id, goal_id, harness) in held {
        if crate::spend_guard::hold(pool, &harness, goal_id.as_deref())
            .await?
            .is_none()
        {
            ready.push(request_id);
        }
    }
    Ok(ready)
}

/// Drops a held request that started or is not wanted any more.
pub async fn forget(pool: &SqlitePool, request_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM supervisor_held_work WHERE request_id = ?")
        .bind(request_id)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::usage_limits::{set_limit, use_up_today, Scope};
    use super::*;

    const OWNER: &str = "slack:C:U";

    fn work(request_id: &str, origin: Origin) -> Work<'_> {
        Work {
            request_id,
            goal_id: None,
            harness: "h",
            origin,
        }
    }

    async fn told(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox WHERE session_key = ?")
            .bind(OWNER)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn hold_one(pool: &SqlitePool, request_id: &str) {
        admit(pool, OWNER, work(request_id, Origin::Internal))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_limit_set_again_is_told_again() {
        let pool = crate::storage::memory().await.unwrap();
        use_up_today(&pool).await;
        hold_one(&pool, "a").await;
        set_limit(&pool, Scope::Day, Some(1)).await.unwrap();
        hold_one(&pool, "b").await;
        hold_one(&pool, "c").await;
        assert_eq!(told(&pool).await, 2);
    }

    #[tokio::test]
    async fn a_notice_the_gate_withheld_is_not_marked_as_told() {
        let pool = crate::storage::memory().await.unwrap();
        use_up_today(&pool).await;
        sqlx::query(
            "INSERT INTO owner_report_rules(id, source, effect, owner_words, created_at)
             VALUES('quiet', 'hub', 'mute', 'quiet', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        hold_one(&pool, "a").await;
        assert_eq!(told(&pool).await, 0);
        sqlx::query("DELETE FROM owner_report_rules")
            .execute(&pool)
            .await
            .unwrap();
        hold_one(&pool, "b").await;
        assert_eq!(told(&pool).await, 1);
    }

    #[tokio::test]
    async fn two_consumers_never_both_start_one_request() {
        let pool = crate::storage::memory().await.unwrap();
        let first = admit(&pool, OWNER, work("m", Origin::Internal))
            .await
            .unwrap();
        let second = admit(&pool, OWNER, work("m", Origin::Internal))
            .await
            .unwrap();
        assert_eq!(first, Admission::Start);
        assert_ne!(second, Admission::Start);
    }

    #[tokio::test]
    async fn internal_work_is_held_over_a_restart_and_runs_after_reset() {
        let folder = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&folder).unwrap();
        let database = folder.join("hub.db");
        let pool = crate::storage::connect(&database).await.unwrap();
        use_up_today(&pool).await;
        for request in ["m1", "m2", "m1"] {
            let held = admit(&pool, OWNER, work(request, Origin::Internal))
                .await
                .unwrap();
            assert!(matches!(held, Admission::Held(_)), "{held:?}");
        }
        let refused = admit(&pool, OWNER, work("m3", Origin::Person))
            .await
            .unwrap();
        assert!(matches!(refused, Admission::Refused(_)), "{refused:?}");
        let gate: Vec<(String, String)> =
            sqlx::query_as("SELECT decision, source FROM report_suppressions")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(told(&pool).await, 1, "{gate:?}");
        pool.close().await;

        let pool = crate::storage::connect(&database).await.unwrap();
        assert!(ready(&pool).await.unwrap().is_empty());
        // The day the usage counts for is over.
        sqlx::query("UPDATE supervisor_run_usage SET updated_at = '2000-01-01T00:00:00Z'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(ready(&pool).await.unwrap(), ["m1", "m2"]);
        let started = admit(&pool, OWNER, work("m1", Origin::Internal))
            .await
            .unwrap();
        assert_eq!(started, Admission::Start);
        forget(&pool, "m2").await.unwrap();
        assert!(ready(&pool).await.unwrap().is_empty());
        assert_eq!(told(&pool).await, 1);
        // A new limit is told again.
        set_limit(&pool, Scope::Day, Some(1)).await.unwrap();
        usage_limits::record_turn(&pool, "again", None, Some(2))
            .await
            .unwrap();
        admit(&pool, OWNER, work("m4", Origin::Internal))
            .await
            .unwrap();
        assert_eq!(told(&pool).await, 2);
        pool.close().await;
        std::fs::remove_dir_all(folder).unwrap();
    }
}
