    use ferryx_hub_core::error::Result;
    use ferryx_hub_engine::secretary::brief::*;
    use chrono::DateTime;
    use chrono::TimeDelta;
    use chrono::Utc;
    use async_trait::async_trait;
    use chrono::TimeZone as _;
    use ferryx_hub_engine::secretary::watch::Probe as _;
    use ferryx_hub_engine::secretary::watch::tests::FakeProbe;

    fn now() -> DateTime<Utc> {
        ferryx_hub_engine::secretary::tools::unstamp("2026-12-09T23:30:00Z").unwrap()
    }

    #[test]
    fn the_morning_window_is_the_owner_local_day() {
        let window = calendar_window(BriefKind::Morning, now(), chrono_tz::Asia::Seoul);
        // 08:30 KST on 12/10: the day runs 12/09 15:00Z to 12/10 15:00Z.
        assert_eq!(
            window.start,
            ferryx_hub_engine::secretary::tools::unstamp("2026-12-09T15:00:00Z").unwrap()
        );
        assert_eq!(
            window.end,
            ferryx_hub_engine::secretary::tools::unstamp("2026-12-10T15:00:00Z").unwrap()
        );
        let away = calendar_window(
            BriefKind::Away { since: now() },
            now(),
            chrono_tz::Asia::Seoul,
        );
        assert_eq!(away.start, now());
    }

    #[test]
    fn the_rendering_is_deterministic_and_skips_empty_sections() {
        let facts = BriefFacts {
            events: vec!["09:00–09:30 Standup".into()],
            calendar_problems: Some(vec![]),
            goals: vec!["Fix release: 진행 중".into()],
            questions: vec![],
            cron: vec![],
            mail: vec!["Boss — Numbers".into()],
            prs: vec![],
        };
        let text = render(BriefKind::Morning, &facts, now(), chrono_tz::Asia::Seoul);
        assert_eq!(
            text,
            render(BriefKind::Morning, &facts, now(), chrono_tz::Asia::Seoul)
        );
        assert!(text.starts_with("아침 브리핑 — 12/10"), "{text}");
        assert!(
            text.contains("오늘 일정 (1)\n- 09:00–09:30 Standup"),
            "{text}"
        );
        assert!(text.contains("진행 중인 목표 (1)"), "{text}");
        assert!(text.contains("중요 메일 (1)"), "{text}");
        assert!(!text.contains("크론 문제"), "{text}");
        assert!(!text.contains("확인할 PR"), "{text}");
        let none = render(
            BriefKind::Morning,
            &BriefFacts::default(),
            now(),
            chrono_tz::Asia::Seoul,
        );
        assert!(none.contains("연결된 캘린더 없음"), "{none}");
        let english = ferryx_hub_core::locale::with(ferryx_hub_core::locale::OwnerLocale::english_utc(), || {
            render(
                BriefKind::Away {
                    since: now() - TimeDelta::minutes(200),
                },
                &facts,
                now(),
                chrono_tz::Asia::Seoul,
            )
        });
        assert!(
            english.starts_with("While you were away (3h 20m)"),
            "{english}"
        );
    }

    #[tokio::test]
    async fn gathering_reads_goals_questions_cron_mail_and_prs() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let probe = FakeProbe::default();
        probe
            .reviews
            .lock()
            .unwrap()
            .push("Bump deps (acme/app#9)".into());
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, consecutive_failures)
             VALUES('backup', '0 3 * * *', '{\"name\":\"nightly backup\"}', 1, 3),
                   ('ok', '0 3 * * *', '{}', 1, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at,
                    raw_hash, collected_at)
             VALUES('m1', 'mail', 'm1', 'Boss', 'Numbers', 's', '2026-12-09T22:00:00+00:00', 'h',
                    '2026-12-09T22:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at)
             VALUES('m1', 'owner', 'asks for numbers', 'open', '2026-12-09T22:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let facts = gather(
            &pool,
            BriefKind::Morning,
            now(),
            chrono_tz::Asia::Seoul,
            None,
            &probe,
        )
        .await
        .unwrap();
        assert_eq!(facts.calendar_problems, None);
        assert_eq!(facts.cron.len(), 1);
        assert!(facts.cron[0].contains("nightly backup"), "{:?}", facts.cron);
        assert_eq!(facts.mail, vec!["Boss — Numbers".to_owned()]);
        assert_eq!(facts.prs, vec!["Bump deps (acme/app#9)".to_owned()]);
        assert!(has_news(&facts));
        assert!(!has_news(&BriefFacts::default()));
    }

    #[tokio::test]
    async fn the_model_phraser_falls_back_to_the_assembled_text() {
        struct Model(std::result::Result<String, String>);
        #[async_trait]
        impl ferryx_hub_engine::lanes::kibitzer::ModelTurn for Model {
            async fn complete(&self, _prompt: &str) -> Result<String> {
                self.0.clone().map_err(ferryx_hub_core::error::HubError::message)
            }
        }
        let phrase = |answer: std::result::Result<String, String>| async move {
            ModelPhraser(std::sync::Arc::new(Model(answer)))
                .phrase("Today: nothing")
                .await
        };
        assert_eq!(
            phrase(Ok(" A quiet day. ".into())).await.as_deref(),
            Some("A quiet day.")
        );
        assert_eq!(phrase(Ok("  ".into())).await, None);
        assert_eq!(phrase(Err("model down".into())).await, None);
        assert_eq!(phrase(Ok("x".repeat(100))).await, None);
    }

    #[tokio::test]
    async fn the_brief_lists_todays_calendar_events() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let probe = FakeProbe::default();
        let registry = ferryx_hub_engine::secretary::tests_support::ics_registry(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:standup\r\nSUMMARY:Standup\r\nDTSTART:20261210T000000Z\r\nDTEND:20261210T003000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:tomorrow\r\nSUMMARY:Tomorrow\r\nDTSTART:20261211T000000Z\r\nDTEND:20261211T003000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        );
        let facts = gather(
            &pool,
            BriefKind::Morning,
            now(),
            chrono_tz::Asia::Seoul,
            Some(&registry.0),
            &probe,
        )
        .await
        .unwrap();
        assert_eq!(facts.events, vec!["09:00–09:30 Standup".to_owned()]);
        assert_eq!(facts.calendar_problems, Some(vec![]));
    }
