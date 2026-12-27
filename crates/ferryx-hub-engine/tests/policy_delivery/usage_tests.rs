    use ferryx_hub_engine::usage::*;
    use chrono::Utc;
    use serde_json::json;
    use chrono::TimeZone;

    #[tokio::test]
    async fn yesterday_is_the_owners_local_day_and_the_line_is_in_their_language() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        // 20:00Z on Oct 22 is Oct 22 in UTC but already Oct 23 05:00 in Seoul.
        sqlx::query("INSERT INTO judge_calls(id, purpose, kind, ms, outcome, used_fallback, created_at) VALUES('late', 'inbox_class', 'choice', 1, 'hold', 0, '2026-10-22T20:00:00+00:00')")
            .execute(&pool)
            .await
            .unwrap();
        // Oct 23 12:00Z: yesterday is Oct 22 in both zones, but Seoul's Oct 22 ended at 15:00Z.
        let now = Utc.with_ymd_and_hms(2026, 10, 23, 12, 0, 0).unwrap();
        assert_eq!(yesterday(&pool, now).await.unwrap().judge_calls, 0);
        let (calls, line) =
            ferryx_hub_core::locale::scope(ferryx_hub_core::locale::OwnerLocale::english_utc(), async {
                let report = yesterday(&pool, now).await.unwrap();
                (report.judge_calls, report.digest_line())
            })
            .await;
        assert_eq!(calls, 1);
        assert_eq!(
            line,
            "Yesterday: jev 1 calls (0 fallbacks, cap reached false), inbox collected 0, 0 passed the filter"
        );
    }

    #[tokio::test]
    async fn yesterdays_judge_and_inbox_counts_make_omos_digest_line() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        // 2026-10-23 09:00 KST; yesterday is 2026-10-22 KST (2026-10-21T15:00Z..2026-10-22T15:00Z).
        let now = Utc.with_ymd_and_hms(2026, 10, 23, 0, 0, 0).unwrap();
        for (outcome, fallback, at) in [
            ("hold", 0, "2026-10-22T01:00:00+00:00"),
            ("failed", 0, "2026-10-22T02:00:00+00:00"),
            ("fyi", 1, "2026-10-22T02:00:01+00:00"),
            ("capped:wake", 0, "2026-10-22T03:00:00+00:00"),
            ("hold", 0, "2026-10-20T03:00:00+00:00"),
        ] {
            sqlx::query("INSERT INTO judge_calls(id, purpose, kind, ms, outcome, used_fallback, created_at) VALUES(?, 'inbox_class', 'choice', 1, ?, ?, ?)")
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(outcome)
                .bind(fallback)
                .bind(at)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at) VALUES('mail:1', 'mail', '1', 'hi', '2026-10-22T05:00:00+00:00', '1', '2026-10-22T05:00:00+00:00')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inbox_filter_stats(day, source, rule, count) VALUES('2026-10-22', 'mail', 'mail_otp', 3), ('2026-10-21', 'mail', 'mail_otp', 9)")
            .execute(&pool)
            .await
            .unwrap();
        let report = yesterday(&pool, now).await.unwrap();
        assert_eq!(
            report.digest_line(),
            "어제: jev 4회(폴백 1, 상한 도달 true), 인박스 수집 4건 중 필터 통과 1건"
        );
        let json = render(&pool, "2d", true, now).await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["judge_calls"], 4);
        assert_eq!(value["fallback_rate"], 0.25);
        assert_eq!(
            render(&pool, "90m", false, now).await.unwrap(),
            "jev: 0 calls, 0 fallbacks, rate 0.000, cap reached false"
        );
        assert!(render(&pool, "0h", false, now).await.is_err());
        assert!(render(&pool, "5w", false, now).await.is_err());
    }

    #[tokio::test]
    async fn supervisor_engine_rows_are_judge_calls_but_not_omo_fallbacks() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        for (kind, fallback) in [
            ("choice", 0),
            ("choice", 1),
            ("mhc_structured", 1),
            ("mhc_choice", 1),
        ] {
            sqlx::query("INSERT INTO judge_calls(id, purpose, kind, ms, outcome, used_fallback, created_at) VALUES(?, 'gap_assess', ?, 1, 'ok', ?, '2026-10-22T01:00:00+00:00')")
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(kind)
                .bind(fallback)
                .execute(&pool)
                .await
                .unwrap();
        }
        let since = Utc.with_ymd_and_hms(2026, 10, 22, 0, 0, 0).unwrap();
        let until = Utc.with_ymd_and_hms(2026, 10, 23, 0, 0, 0).unwrap();
        let report = report(&pool, since, until).await.unwrap();
        assert_eq!(report.judge_calls, 4);
        assert_eq!(report.fallback_calls, 1);
        assert_eq!(report.fallback_rate, 0.25);
        assert!(!report.cap_reached);
    }

    #[tokio::test]
    async fn engine_calls_keep_cause_and_unknown_usage_stays_unknown() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let cause = CallCause::new("wake:dependency_ready")
            .goal("g-1", Some(3))
            .events(["goal:c-1:done".to_owned(), "goal:c-2:done".to_owned()]);
        let prompt = with_delta("stable instruction", "goal g-1 evidence");
        let mut known = ModelCall::start("decision", &prompt, Some(cause.clone()));
        known.usage.input = Some(120);
        known.usage.cache_read = Some(100);
        known.usage.total = Some(250);
        known.provider = Some("anthropic".into());
        known.model = Some("claude".into());
        known.outcome = "ok".into();
        let roles = ferryx_hub_engine::supervisor::role_health::RoleObservations::default();
        record_call(&pool, &roles, &known).await.unwrap();
        // A provider that reported nothing: every count unknown, not zero.
        let mut silent = with_cause(cause, async {
            ModelCall::start("decision", "no marker", current_cause())
        })
        .await;
        silent.outcome = "ok".into();
        record_call(&pool, &roles, &silent).await.unwrap();
        let unattributed = ModelCall::start("conversation", "x", None);
        assert_eq!(unattributed.cause.cause, UNATTRIBUTED);

        let since = Utc::now() - chrono::Duration::minutes(1);
        let until = Utc::now() + chrono::Duration::minutes(1);
        let report = supervisor_calls(&pool, since, until).await.unwrap();
        let calls = report["calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["cause"], "wake:dependency_ready");
        assert_eq!(calls[0]["goalId"], "g-1");
        assert_eq!(calls[0]["goalRevision"], 3);
        assert_eq!(
            calls[0]["mergedEventIds"],
            serde_json::json!(["goal:c-1:done", "goal:c-2:done"])
        );
        assert_eq!(calls[0]["prefixSha256"], sha256_hex("stable instruction"));
        assert_eq!(calls[0]["usage"]["input"], 120);
        assert_eq!(calls[0]["usage"]["cacheRead"], 100);
        assert_eq!(calls[0]["usage"]["total"], 250);
        assert!(calls[0]["usage"]["cacheWrite"].is_null());
        assert!(calls[1]["usage"]["input"].is_null());
        assert!(calls[1]["prefixSha256"].is_null());
        assert_eq!(calls[1]["cause"], "wake:dependency_ready");
        assert_eq!(report["totals"]["input"]["known"], 120);
        assert_eq!(report["totals"]["input"]["callsUnknown"], 1);
        assert_eq!(report["totals"]["cacheWrite"]["callsUnknown"], 2);
    }
