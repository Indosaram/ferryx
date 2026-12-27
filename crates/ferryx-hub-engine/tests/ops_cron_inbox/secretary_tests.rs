    use ferryx_hub_engine::secretary::*;
    use chrono::NaiveTime;

    #[test]
    fn settings_flags_edit_and_validate() {
        let base = Settings::default();
        assert_eq!(
            base.brief_time(),
            NaiveTime::from_hms_opt(8, 30, 0).unwrap()
        );
        let words = |text: &str| {
            text.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let next = apply_settings_flags(
            &base,
            &words("--brief off --brief-time 07:45 --away-hours 4 --target app"),
        )
        .unwrap();
        assert!(!next.brief_enabled);
        assert_eq!(
            next.brief_time(),
            NaiveTime::from_hms_opt(7, 45, 0).unwrap()
        );
        assert_eq!(next.away_hours, 4);
        assert_eq!(next.brief_target, BriefTarget::App);
        assert!(apply_settings_flags(&base, &words("--brief-time 25:00")).is_err());
        assert!(apply_settings_flags(&base, &words("--away-hours 0")).is_err());
        assert!(apply_settings_flags(&base, &words("--brief maybe")).is_err());
        assert!(apply_settings_flags(&base, &words("--volume 11")).is_err());
    }

    #[tokio::test]
    async fn settings_round_trip_through_the_store() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        assert_eq!(settings(&pool).await, Settings::default());
        let changed = Settings {
            away_enabled: false,
            ..Settings::default()
        };
        save_settings(&pool, &changed).await.unwrap();
        assert_eq!(settings(&pool).await, changed);
        // The owner time zone defaults to Seoul.
        assert_eq!(DEFAULT_TIMEZONE.name(), "Asia/Seoul");
    }
