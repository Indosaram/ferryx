    use ferryx_hub_engine::cron::*;
    use ferryx_hub_core::agent_control::AgentOp;
    use ferryx_hub_core::agent_control::AgentControl as _;
    use ferryx_hub_core::agent_control::TaskLauncher as _;
    use ferryx_hub_core::agent_control::{FixedLauncher, RecordingControl};

    #[test]
    fn wake_agent_false_on_the_last_line_skips_the_agent() {
        assert!(!parse_wake_gate("hello\nwakeAgent: false\n"));
        assert!(!parse_wake_gate("{\"wakeAgent\":false}"));
        assert!(parse_wake_gate("hello"));
        assert!(is_cron_silence_response("NO_REPLY"));
    }

    #[tokio::test]
    async fn a_shell_job_does_not_send_and_a_new_pane_job_does() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let control = RecordingControl::default();
        let launcher = FixedLauncher::new("pane-cron");
        insert_job(
            &pool,
            &CronJob {
                id: "job-shell".into(),
                name: "echo".into(),
                target: CronTarget::Shell,
                script: "printf wakeAgent:false".into(),
                schedule: "".into(),
            },
        )
        .await
        .unwrap();
        let output = execute(&pool, "job-shell", &control, &launcher, "meta")
            .await
            .unwrap();
        assert!(
            output.contains("wakeAgent:false") || output.to_ascii_lowercase().contains("wakeagent")
        );
        assert!(control.ops().is_empty());

        insert_job(
            &pool,
            &CronJob {
                id: "job-pane".into(),
                name: "look".into(),
                target: CronTarget::NewPane,
                script: "printf ready".into(),
                schedule: "".into(),
            },
        )
        .await
        .unwrap();
        execute(&pool, "job-pane", &control, &launcher, "meta")
            .await
            .unwrap();
        assert!(matches!(control.ops()[0].1, AgentOp::Send { .. }));
        assert_eq!(launcher.launched.lock().unwrap().len(), 1);
    }
