    use ferryx_hub_core::error::Result;
    use ferryx_hub_engine::lanes::reconcile::*;
    use std::sync::Arc;
    use ferryx_hub_core::error::HubError;
    use std::sync::Mutex;
    use std::sync::PoisonError;
    use ferryx_hub_engine::lanes::settle_stop::SessionStopper;
    use sqlx::SqlitePool;
    use ferryx_hub_engine::lanes::pause;
    use ferryx_hub_engine::lanes::state;
    use serde_json::json;
    use async_trait::async_trait;
    use ferryx_hub_core::agent_control::AgentControl as _;

    #[derive(Default)]
    struct FakeProbe {
        alive: Vec<String>,
        fail: bool,
    }

    impl FakeProbe {
        fn with_alive(ids: &[&str]) -> Self {
            Self {
                alive: ids.iter().map(|id| (*id).to_owned()).collect(),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                alive: Vec::new(),
                fail: true,
            }
        }
    }

    #[async_trait]
    impl LaneProbe for FakeProbe {
        async fn alive(&self, _host: Option<&str>, session_id: &str) -> Result<bool> {
            if self.fail {
                return Err(HubError::message("agent control is down"));
            }
            Ok(self.alive.iter().any(|id| id == session_id))
        }
    }

    #[derive(Default)]
    struct RecordedStopper(Mutex<Vec<String>>);

    #[async_trait]
    impl SessionStopper for RecordedStopper {
        async fn stop(&self, _host: Option<&str>, session_id: &str, _lane: &str) -> Result<()> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(session_id.to_owned());
            Ok(())
        }
    }

    async fn lane(pool: &SqlitePool, key: &str, status: &str, session: Option<&str>, cwd: &str) {
        state::insert_lane(pool, key, "a title", "lead-1", cwd, "[]")
            .await
            .unwrap();
        sqlx::query("UPDATE lanes SET status = ?, omo_thread_id = ? WHERE key = ?")
            .bind(status)
            .bind(session)
            .bind(key)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn status(pool: &SqlitePool, key: &str) -> String {
        sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
            .bind(key)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn events(pool: &SqlitePool, key: &str) -> Vec<(String, String)> {
        sqlx::query_as("SELECT kind, body FROM lane_events WHERE lane_key = ? ORDER BY id")
            .bind(key)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    fn intent() -> String {
        serde_json::json!({
            "at": "2026-01-02T00:00:00Z",
            "evidence": "done",
            "close_at": "2026-01-02T00:00:00Z",
            "claim_at": null,
            "contract_revision": null,
        })
        .to_string()
    }

    #[tokio::test]
    async fn an_alive_session_is_reattached_and_keeps_its_status() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "w-a", "working", Some("s1"), "/work/a").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::with_alive(&["s1"]), None)
            .await
            .unwrap();
        assert_eq!(report.reattached, 1);
        assert_eq!(report.lost, 0);
        assert_eq!(status(&pool, "w-a").await, "working");
        assert!(events(&pool, "w-a").await.is_empty());
        let stamped: Option<String> =
            sqlx::query_scalar("SELECT last_reconciled_at FROM lanes WHERE key = 'w-a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(stamped.is_some());
    }

    #[tokio::test]
    async fn a_gone_session_fails_once_with_the_transcript_tail() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let dir =
            std::env::temp_dir().join(format!("ferryx-reconcile-lost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("work.txt"), "kept").unwrap();
        lane(
            &pool,
            "w-lost",
            "working",
            Some("s-gone"),
            &dir.to_string_lossy(),
        )
        .await;
        for line in 1..=7 {
            sqlx::query("INSERT INTO lane_transcript(lane_key, at, role, text) VALUES(?,?,?,?)")
                .bind("w-lost")
                .bind("2026-01-02T00:00:00Z")
                .bind("thread_post")
                .bind(format!("line-{line}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        let report = reconcile_open_lanes(&pool, &FakeProbe::default(), None)
            .await
            .unwrap();
        assert_eq!(report.lost, 1);
        assert_eq!(status(&pool, "w-lost").await, "failed");
        let evs = events(&pool, "w-lost").await;
        assert_eq!(evs.len(), 1, "one lost event");
        assert_eq!(evs[0].0, LOST_KIND);
        assert!(evs[0].1.contains("session s-gone is no longer alive"));
        assert!(evs[0].1.contains("line-7"), "tail keeps the newest line");
        assert!(!evs[0].1.contains("line-1"), "tail keeps only five lines");
        assert!(dir.join("work.txt").exists(), "the worktree is left intact");
        let again = reconcile_open_lanes(&pool, &FakeProbe::default(), None)
            .await
            .unwrap();
        assert_eq!(again.lost, 0, "a failed lane is not open");
        assert_eq!(events(&pool, "w-lost").await.len(), 1, "no second event");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_queued_lane_without_a_kickoff_fails_without_retry() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "w-q", "queued", None, "/work/q").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::failing(), None)
            .await
            .unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(report.lost, 0);
        assert_eq!(status(&pool, "w-q").await, "failed");
        let evs = events(&pool, "w-q").await;
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, UNCONFIRMED_KIND);
        assert!(evs[0].1.contains("No automatic retry"));
        let again = reconcile_open_lanes(&pool, &FakeProbe::failing(), None)
            .await
            .unwrap();
        assert_eq!(again.failed, 0, "the failed lane is not retried");
        assert_eq!(events(&pool, "w-q").await.len(), 1);
    }

    #[tokio::test]
    async fn a_recorded_close_intent_is_finished() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "w-close", "working", Some("s1"), "/work/close").await;
        sqlx::query("UPDATE lanes SET close_intent_json = ? WHERE key = 'w-close'")
            .bind(intent())
            .execute(&pool)
            .await
            .unwrap();
        let stopper = RecordedStopper::default();
        let report = reconcile_open_lanes(&pool, &FakeProbe::default(), Some(&stopper))
            .await
            .unwrap();
        assert_eq!(report.resumed, 1);
        assert_eq!(status(&pool, "w-close").await, "verified_done");
        assert_eq!(
            stopper.0.lock().unwrap().clone(),
            vec!["s1".to_owned()],
            "the closing lane's session is stopped"
        );
    }

    #[tokio::test]
    async fn a_paused_lane_is_left_parked() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "w-pause", "working", Some("s1"), "/work/pause").await;
        pause::pause(
            &pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            "w-pause",
            "lead-1",
        )
        .await
        .unwrap();
        let report = reconcile_open_lanes(&pool, &FakeProbe::with_alive(&["s1"]), None)
            .await
            .unwrap();
        assert_eq!(report.parked, 1);
        assert_eq!(report.reattached, 0);
        assert_eq!(status(&pool, "w-pause").await, "working");
        assert!(events(&pool, "w-pause").await.is_empty());
    }

    #[tokio::test]
    async fn an_unknown_identity_leaves_the_lane_alone() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "w-unknown", "working", Some("s1"), "/work/u").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::failing(), None)
            .await
            .unwrap();
        assert_eq!(report.left, 1);
        assert_eq!(report.lost, 0);
        assert_eq!(status(&pool, "w-unknown").await, "working");
        assert!(events(&pool, "w-unknown").await.is_empty());
    }

    #[tokio::test]
    async fn a_done_claim_is_left_to_the_settlement_driver() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "w-claim", "done_claimed", Some("s1"), "/work/c").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::failing(), None)
            .await
            .unwrap();
        assert_eq!(report.left, 1);
        assert_eq!(status(&pool, "w-claim").await, "done_claimed");
    }

    /// A blocked lane stays blocked and gets no event, but a pane id it records for a pane that
    /// is gone is cleared; an alive pane, or one the probe cannot answer for, is kept.
    #[tokio::test]
    async fn a_blocked_lane_keeps_its_status_and_loses_only_a_dead_pane_id() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "w-stale", "blocked", Some("s-gone"), "/work/stale").await;
        lane(&pool, "w-live", "blocked", Some("s-live"), "/work/live").await;
        let report = reconcile_open_lanes(&pool, &FakeProbe::with_alive(&["s-live"]), None)
            .await
            .unwrap();
        assert_eq!(report.left, 2);
        let panes: Vec<(String, String, Option<String>)> =
            sqlx::query_as("SELECT key, status, omo_thread_id FROM lanes ORDER BY key")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            panes,
            [
                (
                    "w-live".to_owned(),
                    "blocked".to_owned(),
                    Some("s-live".to_owned())
                ),
                ("w-stale".to_owned(), "blocked".to_owned(), None),
            ]
        );
        assert!(events(&pool, "w-stale").await.is_empty());

        lane(&pool, "w-unknown", "blocked", Some("s1"), "/work/unknown").await;
        assert!(!detach_dead_pane(&pool, "w-unknown", &FakeProbe::failing())
            .await
            .unwrap());
        let kept: Option<String> =
            sqlx::query_scalar("SELECT omo_thread_id FROM lanes WHERE key = 'w-unknown'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            kept.as_deref(),
            Some("s1"),
            "an unanswered probe never reads as gone"
        );
    }

    #[tokio::test]
    async fn the_summary_is_capped_on_a_utf8_boundary() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let title = "é".repeat(300);
        for index in 0..60 {
            state::insert_lane(
                &pool,
                &format!("w-many-{index}"),
                &title,
                "lead-1",
                "/work/many",
                "[]",
            )
            .await
            .unwrap();
        }
        let summary = build_lead_recovery_summary(&pool).await.unwrap();
        assert!(summary.len() <= RECOVERY_SUMMARY_MAX_BYTES);
        assert!(summary.is_char_boundary(summary.len()));
        assert!(summary.contains("OPEN LANES"));
        assert!(summary.ends_with("[summary truncated]\n"));
        assert!(!summary.contains('\u{fffd}'));
    }

    #[tokio::test]
    async fn the_summary_lists_open_lanes_and_damaged_records() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "w-open", "working", Some("s1"), "/work/open").await;
        sqlx::query("UPDATE lanes SET close_intent_json = '{not json' WHERE key = 'w-open'")
            .execute(&pool)
            .await
            .unwrap();
        let summary = build_lead_recovery_summary(&pool).await.unwrap();
        assert!(summary.contains("w-open [working] a title"));
        assert!(summary.contains("OPEN REQUESTS\n(none)"));
        assert!(summary.contains("OPEN QUESTIONS\n(none)"));
        assert!(summary.contains("lane w-open: close_intent_json is not valid JSON"));
    }

    #[tokio::test]
    async fn the_summary_round_trips_through_hub_meta() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        assert_eq!(load_lead_recovery_summary(&pool).await.unwrap(), None);
        persist_lead_recovery_summary(&pool, "first").await.unwrap();
        persist_lead_recovery_summary(&pool, "second")
            .await
            .unwrap();
        assert_eq!(
            load_lead_recovery_summary(&pool).await.unwrap().as_deref(),
            Some("second")
        );
    }

    #[tokio::test]
    async fn admission_waits_for_the_latch() {
        let latch = StartupLatch::closed();
        assert!(latch.check().is_err());
        let waiter = Arc::clone(&latch);
        let admitted = tokio::spawn(async move {
            waiter.wait_ready().await;
            true
        });
        tokio::task::yield_now().await;
        assert!(!admitted.is_finished(), "admission is still blocked");
        latch.mark_ready();
        let admitted = tokio::time::timeout(std::time::Duration::from_secs(1), admitted)
            .await
            .expect("the waiter is released")
            .unwrap();
        assert!(admitted);
        assert!(latch.check().is_ok());
    }

    #[tokio::test]
    async fn session_alive_rejects_a_reply_without_sessions() {
        assert!(session_alive(&serde_json::json!({}), "s1").is_err());
        assert!(!session_alive(&serde_json::json!({"sessions": []}), "s1").unwrap());
        assert!(session_alive(
            &serde_json::json!({"sessions": [{"sessionId": "s1", "state": "working"}]}),
            "s1"
        )
        .unwrap());
        assert!(!session_alive(
            &serde_json::json!({"sessions": [{"sessionId": "s1", "state": "exited"}]}),
            "s1"
        )
        .unwrap());
    }
