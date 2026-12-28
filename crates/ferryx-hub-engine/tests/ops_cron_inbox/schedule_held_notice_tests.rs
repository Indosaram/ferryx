//! A waiting one-time job, told through the policy crate's notices.
use chrono::{TimeDelta, Utc};
use ferryx_hub_engine::schedule::{claim_due_as, finish_run, held_once_jobs, SKIPPED_ONCE_RETRY};

/// Each computer runs its own jobs, also a standby, whose waits nobody else sees: it hands over
/// one event a day. Whichever computer holds the bot in between, the owner reads it once.
#[tokio::test]
async fn a_one_time_job_held_on_a_standby_is_told_once() {
    use ferryx_hub_engine::spend_guard::{notice_sent, send_notices, waiting_notices};
    for told_as_holder in [false, true] {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at)
             VALUES('once', 'once:2026-12-08T00:00:00Z', '{}', 1, '2026-12-08T00:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let held = format!(
            "{}limit",
            ferryx_hub_engine::supervisor::restricted::JOB_HELD
        );
        let pinning = ferryx_hub_engine::cron_pin::Pinning::default();
        let hold = async |holder: bool, tries: i32| {
            let at = Utc::now() + SKIPPED_ONCE_RETRY * tries + TimeDelta::minutes(tries.into());
            let due = claim_due_as(&pool, at, std::process::id(), &pinning).await;
            let job = due.unwrap().remove(0);
            let ended = finish_run(&pool, &job.id, &job.run_id, false, Some(&held), "", None);
            ferryx_hub_engine::holder::scope(std::sync::Arc::new(move || holder), ended)
                .await
                .unwrap();
        };
        let day = Utc::now().date_naive();
        hold(told_as_holder, 0).await;
        let events = waiting_notices(&pool).await.unwrap();
        assert_eq!(events.len(), usize::from(!told_as_holder), "{events:?}");
        if told_as_holder {
            assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
            sqlx::query("UPDATE chat_outbox SET delivered_at = 'x'")
                .execute(&pool)
                .await
                .unwrap();
        } else {
            notice_sent(&pool, &events[0].0).await.unwrap();
        }
        hold(false, 1).await;
        // This computer holds the bot again, and the job still waits.
        let again = waiting_notices(&pool).await.unwrap();
        let sent = send_notices(&pool, "slack:C:U").await.unwrap();
        // Midnight may fall in between.
        if Utc::now().date_naive() == day {
            assert!(again.is_empty(), "{again:?}");
            assert_eq!(sent, 0, "{told_as_holder}");
        }
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(held_once_jobs(&mut conn).await.unwrap().len(), 1);
    }
}
