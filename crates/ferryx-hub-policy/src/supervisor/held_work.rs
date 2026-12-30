//! The one question asked before a message is typed or a worker is launched: may it start now?
//! What a person sent is refused with the reason, as a core turn is. Work the hub made itself is
//! held in `supervisor_held_work`, survives a restart, and is listed by [`ready`] once it may
//! start; the owner is told once when a usage limit is what holds it.
//!
//! A start is a claim: [`admit`] gives one consumer `Start`, [`confirm`] records that the request
//! reached its queue, and a claim left by a hub process that died is ready again. The request id
//! decides what already started.

use sqlx::{SqliteExecutor, SqlitePool};

use super::usage_limits;
use crate::error::Result;
use crate::storage::{now_rfc3339, WriteTx};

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
    /// Names the hub process asking, the same for all it asks and new after a restart.
    pub claimant: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// The caller, and nobody else, starts it now.
    Start,
    /// Kept until it may start.
    Held(String),
    Refused(String),
    /// Another consumer is starting it, or it already reached its queue.
    Taken,
}

/// Whether `work` may start now: no stop, usage limit or fence holds it. An error means it may
/// not be started either.
pub async fn admit(pool: &SqlitePool, owner_session: &str, work: Work<'_>) -> Result<Admission> {
    let why = crate::spend_guard::hold(pool, work.harness, work.goal_id).await?;
    let mut tx = pool.begin_write().await?;
    let known: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT state, claimed_by FROM supervisor_held_work WHERE request_id = ?")
            .bind(work.request_id)
            .fetch_optional(&mut *tx)
            .await?;
    if known.is_some_and(|(state, claimed_by)| {
        state == "handed" || claimed_by.as_deref() == Some(work.claimant)
    }) {
        return Ok(Admission::Taken);
    }
    if let (Some(why), Origin::Person) = (&why, work.origin) {
        sqlx::query("DELETE FROM supervisor_held_work WHERE request_id = ?")
            .bind(work.request_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(Admission::Refused(why.clone()));
    }
    let (state, claimed_by) = match why {
        None => ("starting", Some(work.claimant)),
        Some(_) => ("held", None),
    };
    sqlx::query(
        "INSERT INTO supervisor_held_work(request_id, goal_id, harness, state, claimed_by, held_at)
         VALUES(?, ?, ?, ?, ?, ?)
         ON CONFLICT(request_id) DO UPDATE SET
             state = excluded.state, claimed_by = excluded.claimed_by",
    )
    .bind(work.request_id)
    .bind(work.goal_id)
    .bind(work.harness)
    .bind(state)
    .bind(claimed_by)
    .bind(now_rfc3339())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(why) = why else {
        return Ok(Admission::Start);
    };
    // A stop is the owner's own, and a fence has told him already.
    if !crate::control_state::supervisor_stopped(pool).await? {
        usage_limits::tell_held_once(pool, owner_session, work.goal_id.unwrap_or_default()).await?;
    }
    Ok(Admission::Held(why))
}

/// The requests `claimant` may [`admit`] now, the longest kept first: the held ones nothing holds
/// any more, and those a dead hub process was starting.
pub async fn ready(pool: &SqlitePool, claimant: &str) -> Result<Vec<String>> {
    let kept: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT request_id, goal_id, harness FROM supervisor_held_work
          WHERE state = 'held' OR (state = 'starting' AND claimed_by IS NOT ?)
          ORDER BY held_at, request_id",
    )
    .bind(claimant)
    .fetch_all(pool)
    .await?;
    let mut ready = Vec::new();
    for (request_id, goal_id, harness) in kept {
        if crate::spend_guard::hold(pool, &harness, goal_id.as_deref())
            .await?
            .is_none()
        {
            ready.push(request_id);
        }
    }
    Ok(ready)
}

/// Records that the claimed request reached its queue: it never starts again. Run it in the
/// transaction that writes the queue row, keyed by the same request id.
pub async fn confirm<'e>(executor: impl SqliteExecutor<'e>, request_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE supervisor_held_work SET state = 'handed', claimed_by = NULL, held_at = ?
          WHERE request_id = ?",
    )
    .bind(now_rfc3339())
    .bind(request_id)
    .execute(executor)
    .await?;
    Ok(())
}

/// Gives a claim back after a start that failed, so the request is tried again.
pub async fn release(pool: &SqlitePool, request_id: &str, claimant: &str) -> Result<()> {
    sqlx::query(
        "UPDATE supervisor_held_work SET state = 'held', claimed_by = NULL
          WHERE request_id = ? AND state = 'starting' AND claimed_by = ?",
    )
    .bind(request_id)
    .bind(claimant)
    .execute(pool)
    .await?;
    Ok(())
}

/// Takes back a [`confirm`]: the queue refused the request and nothing of it reached anyone, so
/// it may start again.
pub async fn reopen(pool: &SqlitePool, request_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM supervisor_held_work WHERE request_id = ? AND state = 'handed'")
        .bind(request_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drops a request that is not wanted any more; one that reached its queue stays recorded.
pub async fn forget(pool: &SqlitePool, request_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM supervisor_held_work WHERE request_id = ? AND state != 'handed'")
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
            claimant: "hub-a",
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
    async fn a_claim_survives_a_crash_and_is_started_once() {
        let pool = crate::storage::memory().await.unwrap();
        let by = |claimant| Work {
            claimant,
            ..work("m", Origin::Person)
        };
        assert_eq!(
            admit(&pool, OWNER, by("a")).await.unwrap(),
            Admission::Start
        );
        assert!(ready(&pool, "a").await.unwrap().is_empty());
        // Hub a dies before the hand-over.
        assert_eq!(ready(&pool, "b").await.unwrap(), ["m"]);
        assert_eq!(
            admit(&pool, OWNER, by("b")).await.unwrap(),
            Admission::Start
        );
        // A start that failed is tried again.
        release(&pool, "m", "b").await.unwrap();
        assert_eq!(
            admit(&pool, OWNER, by("b")).await.unwrap(),
            Admission::Start
        );
        confirm(&pool, "m").await.unwrap();
        // Hub b dies after it: the request id decides.
        assert!(ready(&pool, "c").await.unwrap().is_empty());
        assert_eq!(
            admit(&pool, OWNER, by("c")).await.unwrap(),
            Admission::Taken
        );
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
        // `Pool::close` may return with a connection still open, which keeps the file in use
        // on Windows (OS error 32 at the removal below).
        crate::storage::close_fully(&pool).await;

        let pool = crate::storage::connect(&database).await.unwrap();
        assert!(ready(&pool, "hub-b").await.unwrap().is_empty());
        // The day the usage counts for is over.
        sqlx::query("UPDATE supervisor_run_usage SET updated_at = '2000-01-01T00:00:00Z'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(ready(&pool, "hub-a").await.unwrap(), ["m1", "m2"]);
        let started = admit(&pool, OWNER, work("m1", Origin::Internal))
            .await
            .unwrap();
        assert_eq!(started, Admission::Start);
        forget(&pool, "m2").await.unwrap();
        confirm(&pool, "m1").await.unwrap();
        assert!(ready(&pool, "hub-b").await.unwrap().is_empty());
        assert_eq!(told(&pool).await, 1);
        // A new limit is told again.
        set_limit(&pool, Scope::Day, Some(1)).await.unwrap();
        usage_limits::record_turn(&pool, "again", None, "h", Some(2))
            .await
            .unwrap();
        admit(&pool, OWNER, work("m4", Origin::Internal))
            .await
            .unwrap();
        assert_eq!(told(&pool).await, 2);
        // `Pool::close` may return with a connection still open, which keeps the file in use
        // on Windows (OS error 32 at the removal below).
        crate::storage::close_fully(&pool).await;
        std::fs::remove_dir_all(folder).unwrap();
    }
}
