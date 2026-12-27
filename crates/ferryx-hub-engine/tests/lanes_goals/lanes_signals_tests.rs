    use ferryx_hub_engine::lanes::signals::*;
    use std::path::Path;
    use serde_json::json;

    #[test]
    fn parses_a_file_signal_and_rejects_an_uncheckable_true_command() {
        let signals = parse_signals("done = file \"/tmp/marker\"; merged acme/app#12").unwrap();
        assert!(matches!(signals[0], DoneSignal::File { .. }));
        assert!(matches!(
            signals[1],
            DoneSignal::Merged {
                pr_number: Some(12),
                ..
            }
        ));
        let error = parse_signals(r#"command ["true"]"#).unwrap_err();
        assert!(matches!(error, SignalParseError::UncheckableCommand(_)));
    }

    #[tokio::test]
    async fn a_paired_lane_check_runs_on_its_host_or_fails_closed() {
        use ferryx_hub_engine::paired_lane::{fake::FakeHost, scoped, HostRefusal};
        use ferryx_hub_engine::supervisor::completion::REMOTE_CHECK_UNAVAILABLE;
        use std::sync::Arc;
        let tree = Path::new("/srv/app/.ferryx-worktrees/ws/lane-1");
        let signals: Vec<DoneSignal> = serde_json::from_value(serde_json::json!([
            {"kind": "command", "argv": ["cargo", "test"], "stdout_regex": "ok", "timeout_secs": 900},
            {"kind": "command", "argv": ["make"], "cwd": "sub"},
            {"kind": "file_hash", "path": "out.txt",
             "sha256": "8a2ea5f4cd3bc0de7a1e2ce1f6b29f1b9ec6b0ff4b8e42a8b5cfbe2b3c0d1e01"},
            {"kind": "json_field", "path": "report.json", "pointer": "/status", "equals": "ok"},
            {"kind": "file_hash", "path": "../escape.txt", "sha256": "00"},
        ]))
        .unwrap();
        // No transport: each worktree check fails typed; nothing runs on this machine.
        let unwired = check_signals_for_host(&signals, tree, Some("far")).await;
        assert!(unwired.iter().all(|result| !result.passed), "{unwired:?}");
        assert!(
            unwired[0].detail.starts_with(REMOTE_CHECK_UNAVAILABLE),
            "{unwired:?}"
        );

        let host = Arc::new(FakeHost::default());
        host.answer("cargo test", 0, "test result: ok");
        host.answer("make", 2, "");
        host.files
            .lock()
            .unwrap()
            .insert("out.txt".into(), b"READY".to_vec());
        host.files
            .lock()
            .unwrap()
            .insert("report.json".into(), br#"{"status":"ok"}"#.to_vec());
        let results = scoped(
            host.clone(),
            check_signals_for_host(&signals, tree, Some("far")),
        )
        .await;
        assert!(results[0].passed, "{results:?}");
        assert_eq!(
            (results[1].passed, results[1].detail.as_str()),
            (false, "exit 2")
        );
        // The hash is checked here, of the host's bytes.
        assert!(!results[2].passed);
        assert!(results[3].passed, "{results:?}");
        assert!(
            results[4].detail.contains("outside the lane worktree"),
            "{results:?}"
        );
        let root = tree.to_string_lossy();
        let calls = host.calls();
        // Clamped to 120 s, no shell, run in the worktree (or its subdirectory) on the host.
        assert!(
            calls.contains(&format!("run far {root} cargo test 120s")),
            "{calls:?}"
        );
        assert!(
            calls.contains(&format!("run far {} make 120s", tree.join("sub").display())),
            "{calls:?}"
        );
        assert!(
            calls.iter().all(|call| !call.contains("escape")),
            "{calls:?}"
        );

        // A host that cannot run checks says so, per check.
        *host.no_checks.lock().unwrap() = Some(HostRefusal::new(
            "PAIRED_HOST_CAPABILITY_UNAVAILABLE",
            "old host",
        ));
        let refused = scoped(
            host,
            check_signals_for_host(&signals[..1], tree, Some("far")),
        )
        .await;
        assert!(
            refused[0].detail.starts_with(REMOTE_CHECK_UNAVAILABLE),
            "{refused:?}"
        );
        assert!(refused[0].detail.contains("old host"), "{refused:?}");
    }

    #[tokio::test]
    async fn a_file_signal_passes_only_when_the_file_exists() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-sig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker"), "ok").unwrap();
        let signals = parse_signals("file marker").unwrap();
        let results = check_signals(&signals, &dir).await;
        assert!(results[0].passed, "{results:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
