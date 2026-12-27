    use ferryx_hub_engine::supervisor::setup::*;
    use std::collections::BTreeMap;
    use serde_json::json;
    use std::io::Write as _;

    #[test]
    fn find_secret_field_rejects_secret_keys_and_allows_clean_state() {
        let clean = serde_json::json!({
            "version": 1,
            "completedSteps": ["preflight", "provision_owner"],
            "intents": {},
            "createdResources": { "provision_owner": "sup-123" },
            "redeployNeeded": false
        });
        assert_eq!(find_secret_field(&clean), None);

        for (payload, expected_path) in [
            (serde_json::json!({"botToken": "x"}), "botToken"),
            (
                serde_json::json!({"nested": {"clientSecret": "x"}}),
                "nested.clientSecret",
            ),
            (
                serde_json::json!({"items": [{"api_key": "x"}]}),
                "items[0].api_key",
            ),
            (serde_json::json!({"db": {"password": "x"}}), "db.password"),
            (
                serde_json::json!({"ssh": {"private_key": "x"}}),
                "ssh.private_key",
            ),
        ] {
            assert_eq!(
                find_secret_field(&payload).as_deref(),
                Some(expected_path),
                "expected secret detection for {payload}"
            );
        }
    }

    #[test]
    fn setup_state_atomic_round_trip_and_secret_rejection() {
        let dir = ferryx_hub_core::test_dirs::ShortDir::new("setup-st");
        let bot_home = dir.join("bot");

        // Missing file loads as default empty state.
        let initial = SetupState::load_in(&bot_home).unwrap();
        assert_eq!(initial, SetupState::default());

        let mut state = initial;
        state.record_intent("provision_owner", "owner-pending-1");
        assert_eq!(
            state.intents.get("provision_owner").map(String::as_str),
            Some("owner-pending-1")
        );
        state.save_atomic_in(&bot_home).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(SetupState::path_in(&bot_home))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "setup-state.json must be mode 0600");
        }

        let loaded = SetupState::load_in(&bot_home).unwrap();
        assert_eq!(loaded, state);

        // Phase-2 confirmation clears pending intent and records created resource.
        let mut confirmed = loaded;
        confirmed.record_created("provision_owner", "owner-confirmed-1");
        confirmed.mark_completed("provision_owner");
        confirmed.mark_redeploy_needed(true);
        confirmed.save_atomic_in(&bot_home).unwrap();

        let reloaded = SetupState::load_in(&bot_home).unwrap();
        assert!(!reloaded.intents.contains_key("provision_owner"));
        assert_eq!(
            reloaded
                .created_resources
                .get("provision_owner")
                .map(String::as_str),
            Some("owner-confirmed-1")
        );
        assert!(reloaded.is_completed("provision_owner"));
        assert!(reloaded.redeploy_needed);

        // Secret-named step key is rejected before writing to disk.
        let mut tainted_key = reloaded.clone();
        tainted_key.record_intent("slack_bot_token", "placeholder");
        assert!(tainted_key.save_atomic_in(&bot_home).is_err());

        // Raw secret value is also rejected before writing to disk.
        let mut tainted_value = reloaded.clone();
        tainted_value.record_intent("channel_bind", "xoxb-1234567890-abcdef");
        assert!(tainted_value.save_atomic_in(&bot_home).is_err());

        // Rejected saves leave the prior committed file untouched.
        assert_eq!(SetupState::load_in(&bot_home).unwrap(), reloaded);
    }

    #[test]
    fn consumers_reverse_dependency_resume_reruns_required_producers_only() {
        let steps = vec![
            SetupStepSpec::new("auth").with_consumers(["configure_channel"]),
            SetupStepSpec::new("provision_db"),
            SetupStepSpec::new("configure_channel").with_consumers(["start_daemon"]),
            SetupStepSpec::new("start_daemon"),
        ];

        // Fresh state runs all steps in order.
        let mut state = SetupState::default();
        assert_eq!(
            steps_to_run(&steps, &state),
            vec!["auth", "provision_db", "configure_channel", "start_daemon"]
        );

        // First 3 completed, `start_daemon` interrupted: `configure_channel` and its upstream
        // producer `auth` must re-run transitively, while independent `provision_db` stays skipped.
        state.mark_completed("auth");
        state.mark_completed("provision_db");
        state.mark_completed("configure_channel");
        assert_eq!(
            steps_to_run(&steps, &state),
            vec!["auth", "configure_channel", "start_daemon"]
        );

        // Once all steps complete, nothing needs to run.
        state.mark_completed("start_daemon");
        assert!(steps_to_run(&steps, &state).is_empty());
    }

    #[tokio::test]
    async fn stop_after_hook_matches_configured_step() {
        let env = BTreeMap::from([(
            STOP_AFTER_ENV_KEY.to_owned(),
            "configure_channel".to_owned(),
        )]);
        ferryx_hub_core::hub_env::with_fallback(env, async {
            assert!(stop_after_hook_matches("configure_channel"));
            assert!(!stop_after_hook_matches("provision_db"));
            assert!(!stop_after_hook_matches(""));
        })
        .await;
    }
