    use ferryx_hub_engine::spend_guard::*;
    use sqlx::SqlitePool;
    use serde_json::json;
    use ferryx_hub_core::storage::WriteTx as _;

    fn offer(id: &str, message: &str) -> serde_json::Value {
        serde_json::json!({"type": "extension_ui_request", "id": id,
            "method": "confirm", "title": "Provider", "message": message})
    }

    #[test]
    fn every_refusal_has_a_distinct_typed_error() {
        let kinds = [
            Refusal::QuotaReset,
            Refusal::CreditPurchase,
            Refusal::OverageEnable,
            Refusal::AccountSwitch,
            Refusal::ProviderSwitch,
            Refusal::ModelSwitch,
        ];
        let mut codes = std::collections::HashSet::new();
        for kind in kinds {
            let error = refuse(kind).unwrap_err();
            assert_eq!(error.code, kind.code());
            assert_eq!(error.message, kind.message());
            assert!(codes.insert(error.code), "each refusal has its own code");
        }
        assert_eq!(Refusal::QuotaReset.code(), "SPEND_QUOTA_RESET_REFUSED");
        assert_eq!(Refusal::OverageEnable.code(), "SPEND_OVERAGE_REFUSED");
    }

    #[test]
    fn a_spend_offer_dialog_is_detected_and_cancelled() {
        for (message, expected) in [
            ("Reset your quota now?", Refusal::QuotaReset),
            ("Buy credit to keep working", Refusal::CreditPurchase),
            ("Enable overage billing", Refusal::OverageEnable),
            ("Switch account to continue", Refusal::AccountSwitch),
            ("Switch provider to continue", Refusal::ProviderSwitch),
            ("Switch model to continue", Refusal::ModelSwitch),
        ] {
            let dialog = offer("d-1", message);
            assert_eq!(classify(&dialog), Some(expected), "{message}");
            let reply = cancel_reply(dialog.get("id"));
            assert_eq!(reply["cancelled"], true);
            assert_eq!(reply["id"], "d-1");
        }
        assert_eq!(
            classify(&serde_json::json!({"type": "message_end", "message": "hello"})),
            None
        );
    }

    #[test]
    fn an_overage_signal_is_recognized_only_when_explicit() {
        assert!(is_overage_signal(&serde_json::json!({
            "type": "provider_overage", "message": "overage billing enabled"})));
        assert!(!is_overage_signal(&serde_json::json!({
            "type": "message_end", "message": "overage billing enabled"})));
        assert!(!is_overage_signal(&serde_json::json!({
            "type": "provider_overage", "message": "rate limited"})));
    }

    #[test]
    fn two_offers_do_not_fence_but_three_do() {
        let t = 1_000_000i64;
        assert!(!fence_after(&[t, t + 1000], Some(t + 2000)));
        assert!(fence_after(&[t, t + 1000, t + 2000], Some(t + 2000)));
        // Outside the ten-minute window the oldest offer no longer counts.
        assert!(!fence_after(
            &[t, t + 1000, t + FENCE_WINDOW_MS],
            Some(t + FENCE_WINDOW_MS)
        ));
        assert!(fence_after(&[t, t + 1000, t + 2000], None));
    }

    #[tokio::test]
    async fn recorded_offers_fence_only_at_the_third_distinct_offer() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let t = 1_000_000i64;
        let dialog = |id: &str| offer(id, "Buy credit to keep working");
        for (id, expected) in [("1", false), ("2", false), ("3", true)] {
            let event = dialog(id);
            let identity = offer_id(&event);
            let fenced = record_offer(
                &pool,
                "session-1",
                Refusal::CreditPurchase,
                identity.as_deref(),
                "credit",
                t + id.parse::<i64>().unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(fenced, expected, "offer {id}");
        }
        assert_eq!(
            guard_request(&pool, "session-1").await,
            Guard::Fenced {
                reason: "credit purchase offer fence"
            }
        );
        // A replay of the third offer is not a fourth.
        let replay = dialog("3");
        let identity = offer_id(&replay);
        assert!(!record_offer(
            &pool,
            "session-1",
            Refusal::CreditPurchase,
            identity.as_deref(),
            "credit",
            t + 4
        )
        .await
        .unwrap());
        assert!(guard_request(&pool, "other-session").await.allow());
    }

    #[tokio::test]
    async fn overage_fences_before_the_next_request_and_is_idempotent() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        assert!(guard_request(&pool, "s").await.allow());
        fence_overage(&pool, "s", "overage", 10).await.unwrap();
        fence_overage(&pool, "s", "overage", 20).await.unwrap();
        assert_eq!(
            guard_request(&pool, "s").await,
            Guard::Fenced {
                reason: "provider overage fence"
            }
        );
        // Only harness fences are the owner's "resume" to lift.
        assert!(!release_harness_fences(&pool).await.unwrap());
        observe_failure(&pool, "h", None, "extra usage billing is active")
            .await
            .unwrap();
        assert!(hold(&pool, "h", None).await.unwrap().is_some());
        assert_eq!(hold(&pool, "other", None).await.unwrap(), None);
        assert!(release_harness_fences(&pool).await.unwrap());
        assert_eq!(hold(&pool, "h", None).await.unwrap(), None);
    }

    #[tokio::test]
    async fn quota_block_emits_one_lead_notice_and_marks_the_lane() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        ferryx_hub_engine::lanes::state::insert_lane(&pool, "ledger", "ledger", "lead", "/tmp", "done")
            .await
            .unwrap();
        assert!(mark_quota_blocked(&pool, "ledger", "429", 10)
            .await
            .unwrap());
        assert!(!mark_quota_blocked(&pool, "ledger", "429", 20)
            .await
            .unwrap());
        assert!(lane_quota_blocked(&pool, "ledger").await);
        assert!(session_quota_blocked(&pool, "lead").await);
        let kind: Vec<String> =
            sqlx::query_scalar("SELECT kind FROM lane_events WHERE lane_key = 'ledger'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(kind, vec![QUOTA_NOTICE_EVENT.to_owned()]);
    }

    /// A goal in a lane pinned to `model`.
    async fn pinned_goal(pool: &SqlitePool, model: &str) -> String {
        let identity = ferryx_hub_engine::supervisor::ensure_identity(pool, "owner")
            .await
            .unwrap();
        ferryx_hub_engine::supervisor::create_project(pool, &identity.supervisor_id, "repo", "git:repo")
            .await
            .unwrap();
        ferryx_hub_engine::lanes::state::insert_lane(pool, "ledger", "ledger", "lead", "/tmp", "done")
            .await
            .unwrap();
        set_pinned_model(pool, "ledger", Some(model)).await.unwrap();
        sqlx::query(
            "INSERT INTO lane_goal(lane_key, updated_at) VALUES('ledger', '2026-01-01T00:00:00Z')",
        )
        .execute(pool)
        .await
        .unwrap();
        let goal = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal, run_state, created_at, updated_at)
             SELECT ?, i.supervisor_id, p.project_id, 'ledger', i.owner_principal, 'ready', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
             FROM supervisor_identity i JOIN supervisor_projects p ON p.supervisor_id = i.supervisor_id",
        )
        .bind(&goal)
        .execute(pool)
        .await
        .unwrap();
        goal
    }

    #[tokio::test]
    async fn a_pinned_lane_requests_its_model_or_does_not_run() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        const PIN: &str = "provider/large";
        assert_eq!(model_for(&pool, None, "h", &[]).await.unwrap(), Ok(None));
        let goal = pinned_goal(&pool, PIN).await;
        let model = |listed: Vec<String>| {
            let (pool, goal) = (pool.clone(), goal.clone());
            async move { model_for(&pool, Some(&goal), "h", &listed).await.unwrap() }
        };
        assert_eq!(model(vec![PIN.into()]).await, Ok(Some(PIN.to_owned())));
        let refused = model(vec!["provider/small".into()]).await.unwrap_err();
        assert!(refused.starts_with("MODEL_PIN_MISMATCH"), "{refused}");
    }

    #[tokio::test]
    async fn a_lane_pin_is_persisted_and_read_back() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        ferryx_hub_engine::lanes::state::insert_lane(&pool, "ledger", "ledger", "lead", "/tmp", "done")
            .await
            .unwrap();
        assert_eq!(pinned_model(&pool, "ledger").await.unwrap(), None);
        set_pinned_model(&pool, "ledger", Some("mahoquot/gpt-6-astra"))
            .await
            .unwrap();
        assert_eq!(
            pinned_model(&pool, "ledger").await.unwrap().as_deref(),
            Some("mahoquot/gpt-6-astra")
        );
        set_pinned_model(&pool, "ledger", None).await.unwrap();
        assert_eq!(pinned_model(&pool, "ledger").await.unwrap(), None);
    }

    #[test]
    fn free_text_spend_offers_are_recognized() {
        assert!(text_offers_spend("please Enable overage billing now"));
        assert!(text_offers_spend("buy credit to continue"));
        assert!(!text_offers_spend("the model answered with a summary"));
    }

    #[test]
    fn account_switch_requires_owner_chain_or_manual_launch() {
        let chain = vec!["primary".to_owned(), "secondary".to_owned()];
        assert_eq!(
            authorize_account_switch("unit-test-provider", "secondary", &[], false),
            Err(Refusal::AccountSwitch)
        );
        assert_eq!(account_fallback_chain("unit-test-provider", &chain), chain);
        assert_eq!(
            authorize_account_switch("unit-test-provider", "secondary", &chain, false),
            Ok(())
        );
        assert_eq!(
            authorize_account_switch("unit-test-provider", "other", &chain, false),
            Err(Refusal::AccountSwitch)
        );
        assert_eq!(
            authorize_account_switch("unit-test-provider", "other", &[], true),
            Ok(())
        );
        assert!(refuse(Refusal::CreditPurchase).is_err());
        assert!(refuse(Refusal::QuotaReset).is_err());
        assert!(refuse(Refusal::OverageEnable).is_err());
    }

    #[tokio::test]
    async fn summary_and_account_migrations_upgrade_from_0074() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        for table in [
            "session_summaries",
            "summary_spend_ledger",
            "account_routing_state",
            "account_routing_events",
        ] {
            sqlx::query(&format!("DROP TABLE {table}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        // A database migrated by a build without 0075/0076 already ran every later migration
        // (0077+ ship on both lines): only these two are missing, and sqlx applies them out of
        // order without re-running the later ones.
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version IN (75, 76)")
            .execute(&pool)
            .await
            .unwrap();
        ferryx_hub_core::storage::migrator().run(&pool).await.unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version IN (75,76)")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 2);
        assert!(sqlx::query(
            "INSERT INTO summary_spend_ledger VALUES ('bad','2026-12-10','s',1,NULL,'invalid',0)"
        )
        .execute(&pool)
        .await
        .is_err());
        sqlx::query("INSERT INTO account_routing_state(provider, updated_at_ms) VALUES ('test',0)")
            .execute(&pool)
            .await
            .unwrap();
        let cursor: i64 =
            sqlx::query_scalar("SELECT round_robin_cursor FROM account_routing_state")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(cursor, 0);
    }

    #[tokio::test]
    async fn concurrent_summary_reservations_cannot_exceed_daily_cap() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let (a, b) = tokio::join!(
            reserve_summary_budget(&pool, "a", "2026-12-10", "s", 600_000, 0, None),
            reserve_summary_budget(&pool, "b", "2026-12-10", "s", 600_000, 0, None),
        );
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        assert!(
            matches!(a, Err(SummaryBudgetError::DailyCapExceeded))
                || matches!(b, Err(SummaryBudgetError::DailyCapExceeded))
        );
        let total: i64 =
            sqlx::query_scalar("SELECT SUM(reserved_microusd) FROM summary_spend_ledger")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(total, 600_000);
    }

    #[tokio::test]
    async fn summary_judge_cap_counts_outstanding_reservations() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        reserve_summary_budget(&pool, "a", "day", "s", 300_000, 0, Some(500_000))
            .await
            .unwrap();
        assert!(matches!(
            reserve_summary_budget(&pool, "b", "day", "s", 300_000, 0, Some(500_000)).await,
            Err(SummaryBudgetError::JudgeCapExceeded)
        ));
        release_summary_budget(&pool, "a").await.unwrap();
        reserve_summary_budget(&pool, "b", "day", "s", 300_000, 0, Some(500_000))
            .await
            .unwrap();
        assert!(matches!(
            settle_summary_budget(&pool, "b", 300_001).await,
            Err(SummaryBudgetError::InvalidReservation)
        ));
        settle_summary_budget(&pool, "b", 200_000).await.unwrap();
        release_summary_budget(&pool, "b").await.unwrap();
        let row: (String, i64) = sqlx::query_as(
            "SELECT status, settled_microusd FROM summary_spend_ledger WHERE reservation_id = 'b'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, ("settled".to_owned(), 200_000));
        assert!(matches!(
            reserve_summary_budget(&pool, "c", "day", "s", 800_001, 0, None).await,
            Err(SummaryBudgetError::DailyCapExceeded)
        ));
        reserve_summary_budget(&pool, "c", "tomorrow", "s", 800_001, 0, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unknown_summary_pricing_leaves_no_reservation() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let dispatch = async {
            let estimate = estimate_summary_cost_microusd("unknown/model", 10, 10)?;
            reserve_summary_budget(&pool, "unknown", "day", "s", estimate, 0, None).await
        }
        .await;
        assert!(matches!(
            dispatch,
            Err(SummaryBudgetError::UnknownModelPricing)
        ));
        assert_eq!(
            estimate_summary_cost_microusd("openai/gpt-4o-mini", 1_000_000, 1_000_000).unwrap(),
            750_000
        );
        assert_eq!(
            estimate_summary_cost_microusd("openai/gpt-4o-mini", 1, 0).unwrap(),
            1
        );
        assert!(matches!(
            estimate_summary_cost_microusd("openai/gpt-4o-mini", u64::MAX, u64::MAX),
            Err(SummaryBudgetError::InvalidCost)
        ));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM summary_spend_ledger")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn the_hub_wide_model_is_kept_from_a_harness_that_does_not_take_it() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let listed = ["gemini-4-neon-high".to_owned()];
        let model = |name: &str| Some(name.to_owned());
        for _ in 0..2 {
            let given = hub_model_for(&pool, "agy", &listed, model("claude-opus-5-5"));
            assert_eq!(given.await.unwrap(), None);
        }
        let given = hub_model_for(&pool, "claude", &[], model("claude-opus-5-5"));
        assert_eq!(given.await.unwrap(), model("claude-opus-5-5"));
        assert_eq!(
            hub_model_for(&pool, "agy", &listed, None).await.unwrap(),
            None
        );
        let told: Vec<String> =
            sqlx::query_scalar("SELECT value FROM hub_meta WHERE instr(key, 'hub-model:') > 0")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
    }

    #[tokio::test]
    async fn failed_reservation_rolls_back_and_releases_connection() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        reserve_summary_budget(&pool, "a", "day", "s", 1, 0, None)
            .await
            .unwrap();
        assert!(matches!(
            reserve_summary_budget(&pool, "a", "day", "s", 1, 0, None).await,
            Err(SummaryBudgetError::Database(_))
        ));
        assert!(matches!(
            reserve_summary_budget(&pool, "negative", "day", "s", -1, 0, None).await,
            Err(SummaryBudgetError::InvalidCost)
        ));
        reserve_summary_budget(&pool, "b", "day", "s", 1, 0, None)
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM summary_spend_ledger")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 2);
    }
