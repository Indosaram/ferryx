    use ferryx_hub_engine::supervisor::settings::*;
    use std::path::Path;

    #[test]
    fn omo_home_wins_and_the_fallback_is_dot_omo_under_home() {
        assert_eq!(
            owner_home(Some("/srv/omo"), Some("/home/a")).as_deref(),
            Some("/srv/omo")
        );
        let fallback = owner_home(None, Some("/home/a")).expect("fallback");
        assert_eq!(Path::new(&fallback), Path::new("/home/a").join(".omo"));
        assert_eq!(
            owner_home(Some("  "), Some("/home/a")),
            owner_home(None, Some("/home/a"))
        );
        assert_eq!(owner_home(None, None), None);
        assert_eq!(owner_home(Some(""), Some("")), None);
    }

    #[tokio::test]
    async fn a_fresh_hub_has_everything_off() {
        let pool = ferryx_hub_core::storage::memory().await.expect("hub db");
        let settings = load(&pool).await.unwrap();
        assert!(!settings.enabled);
        assert!(!settings.remove_all, "RemoveAll defaults off");
        assert!(!is_enabled(&pool, Some("/home/a/.omo")).await.unwrap());
    }

    #[tokio::test]
    async fn enablement_holds_only_for_the_owner_home_that_set_it() {
        let pool = ferryx_hub_core::storage::memory().await.expect("hub db");
        set_enabled(&pool, true, "/home/a/.omo").await.unwrap();
        assert!(is_enabled(&pool, Some("/home/a/.omo")).await.unwrap());
        assert!(
            !is_enabled(&pool, Some("/home/b/.omo")).await.unwrap(),
            "another owner home is not enabled"
        );
        assert!(
            !is_enabled(&pool, None).await.unwrap(),
            "no resolvable home is not enabled"
        );
        set_enabled(&pool, false, "/home/a/.omo").await.unwrap();
        assert!(!is_enabled(&pool, Some("/home/a/.omo")).await.unwrap());
    }

    #[tokio::test]
    async fn enabling_leaves_remove_all_off_and_the_settings_persist() {
        let pool = ferryx_hub_core::storage::memory().await.expect("hub db");
        let saved = set_enabled(&pool, true, "/home/a/.omo").await.unwrap();
        assert!(saved.enabled && !saved.remove_all);
        assert_eq!(load(&pool).await.unwrap(), saved);
        set_remove_all(&pool, true).await.unwrap();
        let after = load(&pool).await.unwrap();
        assert!(
            after.remove_all && after.enabled,
            "the two switches are independent"
        );
    }

    #[tokio::test]
    async fn missing_assistant_settings_take_the_defaults() {
        let pool = ferryx_hub_core::storage::memory().await.expect("hub db");
        let stored = r#"{"enabled":true,"removeAll":false,"ownerHome":"/home/a/.omo"}"#;
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?1, ?2)")
            .bind(SETTINGS_KEY)
            .bind(stored)
            .execute(&pool)
            .await
            .unwrap();
        let loaded = load(&pool).await.unwrap();
        assert!(loaded.enabled, "the stored fields still load");
        let assistant = loaded.assistant;
        assert_eq!(assistant, AssistantSettings::default());
        assert!(assistant.enabled);
        assert_eq!(
            (
                assistant.recheck_active_minutes,
                assistant.recheck_quiet_minutes
            ),
            (60, 240)
        );
        assert_eq!(assistant.extra_brief_times, ["13:00", "17:00"]);
        assert_eq!(
            (
                assistant.max_interrupts_per_day,
                assistant.max_wakes_per_day
            ),
            (4, 24)
        );
        assert!(assistant.validate().is_ok());

        let partial: AssistantSettings = serde_json::from_str(r#"{"maxWakesPerDay":10}"#).unwrap();
        assert_eq!(partial.max_wakes_per_day, 10);
        assert_eq!(partial.recheck_active_minutes, 60, "other fields default");
    }

    #[tokio::test]
    async fn invalid_brief_times_are_refused() {
        let pool = ferryx_hub_core::storage::memory().await.expect("hub db");
        let with_times = |times: &[&str]| AssistantSettings {
            extra_brief_times: times.iter().map(|time| time.to_string()).collect(),
            ..AssistantSettings::default()
        };
        let refused: [&[&str]; 8] = [
            &["25:00"],
            &["13:60"],
            &["9:00"],
            &["13-00"],
            &["13:00 "],
            &[""],
            &["13:00", "13:00"],
            &["09:00", "13:00", "17:00"],
        ];
        for times in refused {
            let error = set_assistant(&pool, with_times(times))
                .await
                .expect_err("refused");
            assert!(
                error.to_string().starts_with("assistant settings: "),
                "{times:?}: {error}"
            );
        }
        assert_eq!(
            load(&pool).await.unwrap().assistant,
            AssistantSettings::default(),
            "a refused change writes nothing"
        );
        for invalid in [
            AssistantSettings {
                recheck_active_minutes: 0,
                ..AssistantSettings::default()
            },
            AssistantSettings {
                recheck_quiet_minutes: MAX_RECHECK_MINUTES + 1,
                ..AssistantSettings::default()
            },
            AssistantSettings {
                max_wakes_per_day: 0,
                ..AssistantSettings::default()
            },
            AssistantSettings {
                max_interrupts_per_day: 25,
                ..AssistantSettings::default()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }

        let saved = set_assistant(
            &pool,
            AssistantSettings {
                enabled: false,
                ..with_times(&["00:00", "23:59"])
            },
        )
        .await
        .unwrap();
        assert_eq!(load(&pool).await.unwrap(), saved);
        assert!(!saved.assistant.enabled);
        assert!(!saved.enabled, "the supervisor switch is untouched");
        let none = set_assistant(&pool, with_times(&[])).await.unwrap();
        assert!(none.assistant.extra_brief_times.is_empty());
    }
