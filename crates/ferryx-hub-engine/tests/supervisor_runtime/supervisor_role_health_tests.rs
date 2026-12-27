    use ferryx_hub_engine::supervisor::role_health::*;
    use ferryx_hub_engine::supervisor::obligations::STOPPED;
    use sqlx::SqlitePool;

    async fn call(pool: &SqlitePool, role: &str, outcome: &str, at: &str) {
        sqlx::query(
            "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
             VALUES('test', ?, 1, ?, 1, ?)",
        )
        .bind(role)
        .bind(outcome)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_role_fails_after_three_failures_since_its_last_success_and_recovers_on_one() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let idle = role(&pool, "decision").await.unwrap();
        assert_eq!((idle.state, idle.code), ("idle", None));

        call(&pool, "decision", "ok", "2026-12-09T08:00:00+00:00").await;
        call(
            &pool,
            "decision",
            "MHC_PROVIDER",
            "2026-12-09T09:00:00+00:00",
        )
        .await;
        call(
            &pool,
            "decision",
            "MHC_CANCELLED",
            "2026-12-09T09:30:00+00:00",
        )
        .await;
        call(
            &pool,
            "decision",
            "MHC_TIMEOUT",
            "2026-12-09T10:00:00+00:00",
        )
        .await;
        let two = role(&pool, "decision").await.unwrap();
        assert_eq!((two.state, two.consecutive_failures), ("ok", 2), "{two:?}");

        call(&pool, "decision", "MHC_QUOTA", "2026-12-09T11:00:00+00:00").await;
        let failing = role(&pool, "decision").await.unwrap();
        assert_eq!(failing.state, "failing");
        assert_eq!(failing.code, Some(ROLE_FAILING));
        assert_eq!(failing.consecutive_failures, 3);
        assert_eq!(failing.last_error.as_deref(), Some("MHC_QUOTA"));
        assert_eq!(
            failing.failing_since.as_deref(),
            Some("2026-12-09T09:00:00+00:00")
        );
        assert_eq!(
            failing.last_ok_at.as_deref(),
            Some("2026-12-09T08:00:00+00:00")
        );
        // Another role is untouched.
        assert_eq!(role(&pool, "conversation").await.unwrap().state, "idle");

        call(&pool, "decision", "ok", "2026-12-09T12:00:00+00:00").await;
        let recovered = role(&pool, "decision").await.unwrap();
        assert_eq!(
            (
                recovered.state,
                recovered.consecutive_failures,
                recovered.failing_since
            ),
            ("ok", 0, None)
        );
        assert_eq!(recovered.last_error, None);
    }

    #[tokio::test]
    async fn a_role_that_never_answered_is_failing_from_its_first_failure() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        for at in [
            "2026-12-09T09:00:00+00:00",
            "2026-12-09T09:05:00+00:00",
            "2026-12-09T09:10:00+00:00",
        ] {
            call(&pool, "convergence", "MHC_PROVIDER", at).await;
        }
        let health = role(&pool, "convergence").await.unwrap();
        assert_eq!(health.state, "failing");
        assert_eq!(
            health.failing_since.as_deref(),
            Some("2026-12-09T09:00:00+00:00")
        );
        assert_eq!(health.last_ok_at, None);
        let all = roles(&pool).await.unwrap();
        assert_eq!(
            all.iter()
                .map(|role| role.role.as_str())
                .collect::<Vec<_>>(),
            ROLES
        );
    }

    /// One log on entering failure and one on recovery, never one per call.
    #[test]
    fn transitions_are_reported_once_each_way() {
        let health = |state: &'static str| RoleHealth {
            role: "transition-test-role".into(),
            state,
            code: None,
            consecutive_failures: 0,
            last_error: None,
            failing_since: None,
            last_ok_at: None,
            last_call_at: None,
        };
        let observations = RoleObservations::default();
        let note = |health: &RoleHealth| observations.note(health);
        assert_eq!(
            note(&health("ok")),
            None,
            "a healthy first sighting is silent"
        );
        assert_eq!(note(&health("failing")), Some(Transition::EnteredFailure));
        assert_eq!(note(&health("failing")), None);
        assert_eq!(note(&health("ok")), Some(Transition::Recovered));
        assert_eq!(note(&health("ok")), None);
        let fresh = RoleHealth {
            role: "transition-test-fresh".into(),
            ..health("failing")
        };
        assert_eq!(
            note(&fresh),
            Some(Transition::EnteredFailure),
            "a failing first sighting logs once"
        );
        assert_eq!(note(&fresh), None);
        assert_eq!(
            RoleObservations::default().note(&fresh),
            Some(Transition::EnteredFailure),
            "another generation's observations start empty"
        );
    }

    async fn owner_lines(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM chat_outbox ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    fn at(text: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    /// The owner hears a role fail once and, once it kept answering for the settle window,
    /// recover once. Every pass after that, including the first one after a restart (nothing is
    /// kept in memory), rings nothing.
    #[tokio::test]
    async fn the_owner_is_told_once_when_a_role_fails_and_once_when_it_recovers() {
        const OWNER_DM: &str = "owner-dm";
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        call(&pool, "decision", "ok", "2026-12-09T08:00:00+00:00").await;
        call(
            &pool,
            "decision",
            "MHC_PROVIDER",
            "2026-12-09T09:00:00+00:00",
        )
        .await;
        call(
            &pool,
            "decision",
            "MHC_TIMEOUT",
            "2026-12-09T09:10:00+00:00",
        )
        .await;
        let pass = |now: &str| alert_owner_at(&pool, OWNER_DM, at(now));
        assert_eq!(
            pass("2026-12-09T09:15:00+00:00").await.unwrap(),
            0,
            "not failing yet"
        );
        assert!(owner_lines(&pool).await.is_empty());

        call(&pool, "decision", "MHC_QUOTA", "2026-12-09T09:20:00+00:00").await;
        assert_eq!(pass("2026-12-09T09:21:00+00:00").await.unwrap(), 1);
        let lines = owner_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("`decision`"), "{lines:?}");
        assert!(lines[0].contains("`MHC_QUOTA`"), "{lines:?}");

        // A restart, and another failure of the same episode: still the one line.
        assert_eq!(pass("2026-12-09T09:22:00+00:00").await.unwrap(), 0);
        call(
            &pool,
            "decision",
            "MHC_PROVIDER",
            "2026-12-09T09:30:00+00:00",
        )
        .await;
        assert_eq!(pass("2026-12-09T09:31:00+00:00").await.unwrap(), 0);
        assert_eq!(owner_lines(&pool).await.len(), 1);

        call(&pool, "decision", "ok", "2026-12-09T10:00:00+00:00").await;
        assert_eq!(
            pass("2026-12-09T10:01:00+00:00").await.unwrap(),
            0,
            "the settle window runs"
        );
        assert_eq!(
            pass("2026-12-09T10:04:00+00:00").await.unwrap(),
            0,
            "still settling"
        );
        assert_eq!(pass("2026-12-09T10:06:00+00:00").await.unwrap(), 1);
        let lines = owner_lines(&pool).await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("`decision`"), "{lines:?}");
        assert_ne!(lines[1], lines[0]);
        assert_eq!(
            pass("2026-12-09T10:07:00+00:00").await.unwrap(),
            0,
            "a restart after recovery"
        );
        assert_eq!(owner_lines(&pool).await.len(), 2);
        let stored: String = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(format!("{ALERT_KEY_PREFIX}decision"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            stored,
            format!("ok:{}", at("2026-12-09T10:06:00+00:00").timestamp_millis())
        );
    }

    /// A role that flaps (three failures, one answer, again and again) is one episode: one
    /// failing line, no recovery while it keeps flapping, whether a pass sees it failing or the
    /// flap falls between two passes, one recovery once it stayed healthy for the settle
    /// window, and no new failing line inside the cooldown after that.
    #[tokio::test]
    async fn a_flapping_role_is_told_once_and_recovers_only_after_it_settles() {
        const OWNER_DM: &str = "owner-dm";
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let minute = |m: i64| at("2026-12-09T09:00:00+00:00") + chrono::Duration::seconds(m * 60);
        let pass =
            |m: i64| alert_owner_at(&pool, OWNER_DM, minute(m) + chrono::Duration::seconds(30));
        let mut told = 0;
        for cycle in 0..6 {
            let base = cycle * 4;
            for offset in 0..3 {
                call(
                    &pool,
                    "decision",
                    "MHC_PROVIDER",
                    &minute(base + offset).to_rfc3339(),
                )
                .await;
            }
            if cycle % 2 == 0 {
                told += pass(base + 2).await.unwrap();
            }
            call(&pool, "decision", "ok", &minute(base + 3).to_rfc3339()).await;
            told += pass(base + 3).await.unwrap();
        }
        assert_eq!(told, 1, "one failing line for the whole flapping episode");
        assert_eq!(owner_lines(&pool).await.len(), 1);

        assert_eq!(
            pass(26).await.unwrap(),
            0,
            "healthy for less than the settle window"
        );
        assert_eq!(pass(29).await.unwrap(), 1, "healthy for the settle window");
        assert_eq!(owner_lines(&pool).await.len(), 2);

        for m in 30..33 {
            call(&pool, "decision", "MHC_PROVIDER", &minute(m).to_rfc3339()).await;
        }
        assert_eq!(
            pass(33).await.unwrap(),
            0,
            "inside the cooldown after the recovery line"
        );
        assert_eq!(pass(88).await.unwrap(), 0, "still inside the cooldown");
        assert_eq!(
            pass(90).await.unwrap(),
            1,
            "the role still fails after the cooldown"
        );
        assert_eq!(pass(91).await.unwrap(), 0, "a restart repeats nothing");
        assert_eq!(owner_lines(&pool).await.len(), 3);
    }

    /// The gate decisions recorded for a role's topic: (salience, decision), oldest first.
    async fn topic_reports(pool: &SqlitePool, role: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT salience, decision FROM report_suppressions WHERE topic_key = ? ORDER BY rowid",
        )
        .bind(format!("{TOPIC_PREFIX}{role}"))
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn sent(salience: &str) -> (String, String) {
        (salience.to_owned(), "sent".to_owned())
    }

    /// `minutes` after 2026-12-14T01:00 UTC.
    fn t(minutes: i64) -> chrono::DateTime<chrono::Utc> {
        at("2026-12-14T01:00:00+00:00") + chrono::Duration::minutes(minutes)
    }

    async fn call_at(pool: &SqlitePool, role: &str, outcome: &str, when: i64) {
        call(pool, role, outcome, &t(when).to_rfc3339()).await;
    }

    /// One or two faults say nothing; the third raises exactly one `action` alert under the
    /// role's own topic, with the role and its typed code, at the first pass after it (one
    /// minute, well inside five); the recovery is one `result` line.
    #[tokio::test]
    async fn supervisor_role_alert_three_faults_raise_one_action_alert_and_one_recovery() {
        const OWNER_DM: &str = "owner-dm";
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let pass = |minutes: i64| alert_owner_at(&pool, OWNER_DM, t(minutes));
        call_at(&pool, "decision", "ok", 0).await;
        call_at(&pool, "decision", "MHC_PROVIDER", 28).await;
        assert_eq!(pass(29).await.unwrap(), 0, "one fault");
        call_at(&pool, "decision", "MHC_PROVIDER", 58).await;
        assert_eq!(pass(59).await.unwrap(), 0, "two faults");
        assert!(owner_lines(&pool).await.is_empty());
        assert!(topic_reports(&pool, "decision").await.is_empty());

        call_at(&pool, "decision", "MHC_PROVIDER", 89).await;
        assert_eq!(pass(90).await.unwrap(), 1, "the third fault");
        let lines = owner_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("`decision`") && lines[0].contains("`MHC_PROVIDER`"),
            "{lines:?}"
        );
        let reports = topic_reports(&pool, "decision").await;
        assert_eq!(reports, [sent("action")]);
        for minutes in [91, 95] {
            assert_eq!(pass(minutes).await.unwrap(), 0, "one alert per episode");
        }

        call_at(&pool, "decision", "ok", 100).await;
        assert_eq!(pass(101).await.unwrap(), 0, "the settle window runs");
        assert_eq!(pass(107).await.unwrap(), 1, "the recovery");
        let reports = topic_reports(&pool, "decision").await;
        assert_eq!(reports, [sent("action"), sent("result")]);
        assert_eq!(owner_lines(&pool).await.len(), 2);
    }

    /// The third fault in a row is the transition that wakes the owner alert loop; the first two
    /// are not.
    #[tokio::test]
    async fn supervisor_role_alert_the_third_fault_wakes_the_alert_loop() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let observations = RoleObservations::default();
        call_at(&pool, "owner_ingest", "ok", 0).await;
        assert_eq!(observe(&pool, &observations, "owner_ingest").await, None);
        for (fault, when) in [(1, 61), (2, 85)] {
            call_at(&pool, "owner_ingest", "MHC_PROVIDER", when).await;
            let seen = observe(&pool, &observations, "owner_ingest").await;
            assert_eq!(seen, None, "fault {fault}");
        }
        call_at(&pool, "owner_ingest", "MHC_PROVIDER", 100).await;
        assert_eq!(
            observe(&pool, &observations, "owner_ingest").await,
            Some(Transition::EnteredFailure)
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), alert_wake().notified())
            .await
            .expect("entering failure leaves a wake for the alert loop");
    }

    /// An owner request nothing answered within its SLA is one `action` alert under
    /// `supervisor-role:owner_turn`; a stopped one does not count; once it is answered and stays
    /// so for the settle window, one `result` line.
    #[tokio::test]
    async fn supervisor_role_alert_an_owner_request_past_its_sla_is_told_once() {
        use ferryx_hub_engine::supervisor::obligations::{mark_answered, open_obligation, update_status};
        const OWNER_DM: &str = "owner-dm";
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let open = |id: &'static str| open_obligation(&pool, "slack", "c", id, None, None);
        open("m-1").await.unwrap();
        open("m-2").await.unwrap();
        sqlx::query("UPDATE owner_answer_obligations SET admitted_at = ?")
            .bind(t(60).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        update_status(&pool, "slack", "m-2", STOPPED).await.unwrap();
        let pass = |minutes: i64| alert_owner_at(&pool, OWNER_DM, t(minutes));

        assert_eq!(pass(80).await.unwrap(), 0, "inside its SLA");
        let health = owner_turns(&pool, t(91)).await.unwrap();
        assert_eq!(health.state, "failing", "{health:?}");
        assert_eq!(health.consecutive_failures, 1, "stopped ones do not count");
        assert_eq!(pass(91).await.unwrap(), 1, "past its SLA");
        let lines = owner_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(OWNER_REPLY_OVERDUE), "{lines:?}");
        assert_eq!(topic_reports(&pool, OWNER_TURN).await, [sent("action")]);
        assert_eq!(pass(93).await.unwrap(), 0, "told once");

        mark_answered(&pool, "slack", "m-1").await.unwrap();
        assert_eq!(pass(100).await.unwrap(), 0, "the settle window runs");
        assert_eq!(pass(106).await.unwrap(), 1, "answered");
        let reports = topic_reports(&pool, OWNER_TURN).await;
        assert_eq!(reports, [sent("action"), sent("result")]);
    }
