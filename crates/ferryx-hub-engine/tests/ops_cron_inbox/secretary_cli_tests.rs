    use ferryx_hub_engine::secretary::cli::*;
    use ferryx_hub_engine::secretary::store;
    use serde_json::json;
    use ferryx_hub_engine::secretary::tools;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn no_calendar() -> Result<ferryx_calendar::Registry, String> {
        Err("no calendar in this test".into())
    }

    #[test]
    fn commands_parse() {
        assert_eq!(
            parse(&words("jobs --all")),
            Some(Command::Jobs { all: true })
        );
        assert_eq!(
            parse(&words("cancel rem-1")),
            Some(Command::Cancel("rem-1".into()))
        );
        assert_eq!(
            parse(&words("approve cal-1")),
            Some(Command::Decide {
                id: "cal-1".into(),
                approve: true
            })
        );
        assert_eq!(
            parse(&words("settings --brief off")),
            Some(Command::Settings(words("--brief off")))
        );
        assert_eq!(parse(&words("approve")), None);
        assert_eq!(parse(&words("remind me")), None);
    }

    #[tokio::test]
    async fn settings_jobs_cancel_and_decline_run_on_the_store() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let shown = run(&pool, Command::Settings(words("--away off")), no_calendar)
            .await
            .unwrap();
        assert!(shown.contains("\"awayEnabled\": false"), "{shown}");
        assert!(!ferryx_hub_engine::secretary::store::settings(&pool).await.away_enabled);
        assert_eq!(
            run(&pool, Command::Jobs { all: false }, no_calendar)
                .await
                .unwrap(),
            "No secretary jobs."
        );
        let now = chrono::Utc::now();
        let origin = store::Origin {
            principal: "desktop:owner".into(),
            adapter: "desktop".into(),
            message_id: "app:1".into(),
            binding_id: None,
        };
        let remind = tools::parse(
            "remind",
            serde_json::json!({ "text": "tea", "inSeconds": 600 }),
        )
        .unwrap();
        let job = tools::plan(&remind, "app:1", now, chrono_tz::Asia::Seoul)
            .unwrap()
            .unwrap();
        store::insert(&pool, &job, &origin, now).await.unwrap();
        let listed = run(&pool, Command::Jobs { all: false }, no_calendar)
            .await
            .unwrap();
        assert!(listed.starts_with(&job.job_id), "{listed}");
        assert_eq!(
            run(&pool, Command::Cancel(job.job_id.clone()), no_calendar)
                .await
                .unwrap(),
            format!("Cancelled {}.", job.job_id)
        );
        assert!(run(&pool, Command::Cancel(job.job_id.clone()), no_calendar)
            .await
            .is_err());
        let propose = tools::parse(
            "calendar_propose_event",
            serde_json::json!({ "title": "Dentist", "start": "2099-12-11 09:00", "end": "2099-12-11 10:00" }),
        )
        .unwrap();
        let proposal = tools::plan(&propose, "app:2", now, chrono_tz::Asia::Seoul)
            .unwrap()
            .unwrap();
        store::insert(&pool, &proposal, &origin, now).await.unwrap();
        let declined = run(
            &pool,
            Command::Decide {
                id: proposal.job_id.clone(),
                approve: false,
            },
            no_calendar,
        )
        .await
        .unwrap();
        assert_eq!(declined, format!("Declined {}.", proposal.job_id));
        // A decided proposal is not pending any more: approving it writes nothing.
        assert!(run(
            &pool,
            Command::Decide {
                id: proposal.job_id,
                approve: true
            },
            no_calendar
        )
        .await
        .is_err());
    }
