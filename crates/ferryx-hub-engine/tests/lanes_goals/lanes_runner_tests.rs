    use ferryx_hub_core::error::Result;
    use ferryx_hub_engine::lanes::runner::*;
    use ferryx_hub_engine::lanes::guard::{BUILD_LANES_FULL, MAX_BUILD_LANES_KEY};
    use ferryx_hub_core::agent_control::AgentControl;
    use ferryx_hub_core::agent_control::AgentOp;
    use ferryx_hub_engine::lanes::guard::GuardThresholds;
    use ferryx_hub_engine::lanes::guard::HostLoad;
    use ferryx_hub_core::error::HubError;
    use ferryx_hub_engine::lanes::state::LaneStatus;
    use sqlx::SqlitePool;
    use ferryx_hub_core::agent_control::TaskLauncher;
    use ferryx_hub_engine::lanes::state;
    use ferryx_hub_engine::lanes::state::transition;
    use ferryx_hub_core::agent_control::{FixedLauncher, RecordingControl};
    use ferryx_hub_engine::lanes::settle::{settle_claim, SettleTarget};
    use ferryx_hub_engine::lanes::state::set_claim;
    use serde_json::json;
    use std::sync::Arc;

    /// The lane's claim window has passed: settle it the way its scheduled wake would.
    async fn settle_after_the_window(pool: &SqlitePool, key: &str, cwd: &str) -> LaneStatus {
        sqlx::query(
            "UPDATE lanes SET claim_objection_until = '2020-01-01T00:00:00Z' WHERE key = ?",
        )
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
        settle_claim(
            pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            SettleTarget { key, cwd },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        state::status_of(pool, key).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_claim_line_on_the_screen_or_in_history_never_claims_the_lane() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-lane-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker"), "ok").unwrap();
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        state::insert_lane(
            &pool,
            "lane-g4",
            "prove the marker",
            "lead",
            dir.to_str().unwrap(),
            "file marker",
        )
        .await
        .unwrap();
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() = json!({
            "session": {"screen": {"text": "[CLAIM_DONE] lane-g4 | marker exists\n", "revision": "7"}}
        });
        let runner = LaneRunner {
            pool: pool.clone(),
            runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: Arc::new(FixedLauncher::new("pane-g4")),
            load: HostLoad {
                load: 0.1,
                mem_free_pct: 50,
                disk_free_gb: 100,
                active_lanes: 0,
            },
            thresholds: GuardThresholds {
                load_alert: 10.0,
                mem_free_min_pct: 10,
                disk_free_min_gb: 1,
                lanes_max: 4,
                build_lanes_max: 2,
            },
        };
        // A paused lane is not driven: no launch, no read.
        ferryx_hub_engine::lanes::pause::pause(
            &pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            "lane-g4",
            "session:lead",
        )
        .await
        .unwrap();
        assert!(runner.drive("lane-g4").await.is_err());
        assert!(control.ops().is_empty());
        ferryx_hub_engine::lanes::pause::resume(&pool, "lane-g4").await.unwrap();
        let report = runner.drive("lane-g4").await.unwrap();
        assert_eq!(report.session_id, "pane-g4");
        // Screen text is never evidence: a claim line on the pane claims nothing.
        assert_eq!(report.status, LaneStatus::Working);
        let claim: Option<String> =
            sqlx::query_scalar("SELECT claim_evidence FROM lanes WHERE key = 'lane-g4'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(claim, None);
        let ops = control.ops();
        assert!(ops.iter().any(|(_, op)| matches!(op, AgentOp::Send { .. })));
        assert!(
            !ops.iter().any(|(_, op)| matches!(op, AgentOp::Read { .. })),
            "the pane is never read for a claim"
        );
        // Nor does a claim line in the pane's history.
        *control.result.lock().unwrap() = json!({
            "session": {"history": ["[CLAIM_DONE] lane-g4 | marker exists"]}
        });
        assert_eq!(
            runner.drive("lane-g4").await.unwrap().status,
            LaneStatus::Working
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn interrupted_claims_are_rechecked_without_a_pane_claim() {
        let dir =
            std::env::temp_dir().join(format!("ferryx-hub-interrupted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker"), "ok").unwrap();
        for (key, signals, evidence, expected) in [
            (
                "recheck-ok",
                "file marker",
                Some("marker exists"),
                LaneStatus::DoneClaimed,
            ),
            (
                "recheck-failed",
                "file absent",
                Some("marker exists"),
                LaneStatus::DoneClaimed,
            ),
            ("recheck-empty", "file marker", None, LaneStatus::NotDone),
        ] {
            let pool = ferryx_hub_core::storage::memory().await.unwrap();
            state::insert_lane(&pool, key, "check", "lead", dir.to_str().unwrap(), signals)
                .await
                .unwrap();
            transition(&pool, key, LaneStatus::Working, None)
                .await
                .unwrap();
            if let Some(evidence) = evidence {
                set_claim(&pool, key, evidence).await.unwrap();
            }
            transition(&pool, key, LaneStatus::DoneClaimed, Some("claim"))
                .await
                .unwrap();
            let control = Arc::new(RecordingControl::default());
            let runner = full_runner(
                pool.clone(),
                control.clone(),
                Arc::new(RemoteLauncher::default()),
            );
            assert_eq!(runner.drive(key).await.unwrap().status, expected, "{key}");
            assert_eq!(state::status_of(&pool, key).await.unwrap(), Some(expected));
            assert!(
                control.ops().is_empty(),
                "recovery must not depend on a pane"
            );
            // After the window the live checks decide: the passing one closes, the failing one
            // is objected to, and the evidence-less claim was refused before any window.
            if let Some(evidence) = evidence {
                let expected = if key == "recheck-ok" {
                    LaneStatus::VerifiedDone
                } else {
                    LaneStatus::NotDone
                };
                assert_eq!(
                    settle_after_the_window(&pool, key, dir.to_str().unwrap()).await,
                    expected,
                    "{key}"
                );
                assert!(evidence.contains("marker"));
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Opens remote panes on whichever host it is asked for and records the requests.
    #[derive(Default)]
    struct RemoteLauncher {
        remote: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl TaskLauncher for RemoteLauncher {
        async fn launch_pane(&self, _cwd: &str, _command: &[String]) -> Result<String> {
            Err(HubError::message("this machine is full"))
        }
        async fn remote_hosts(&self) -> Result<Vec<String>> {
            Ok(vec!["mac".into(), "linux".into()])
        }
        async fn launch_remote_pane(
            &self,
            host_id: &str,
            _cwd: &str,
            lane_key: &str,
        ) -> Result<ferryx_hub_core::agent_control::RemotePane> {
            self.remote
                .lock()
                .unwrap()
                .push((host_id.into(), lane_key.into()));
            Ok(ferryx_hub_core::agent_control::RemotePane {
                session_id: "remote-pane".into(),
                cwd: "/remote/lane".into(),
            })
        }
    }

    fn full_runner(
        pool: SqlitePool,
        control: Arc<RecordingControl>,
        launcher: Arc<RemoteLauncher>,
    ) -> LaneRunner {
        LaneRunner {
            pool,
            runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            control,
            launcher,
            load: HostLoad {
                load: 0.1,
                mem_free_pct: 50,
                disk_free_gb: 100,
                active_lanes: 4,
            },
            thresholds: GuardThresholds {
                load_alert: 10.0,
                mem_free_min_pct: 10,
                disk_free_min_gb: 1,
                lanes_max: 4,
                build_lanes_max: 2,
            },
        }
    }

    #[tokio::test]
    async fn a_refused_lane_runs_on_a_paired_host_and_is_driven_there() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        state::insert_lane(
            &pool,
            "lane-r",
            "ship it",
            "lead",
            "/repo",
            "merged acme/app#12",
        )
        .await
        .unwrap();
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() = json!({"sessions": []});
        // A fresh, healthy sample whose load average would have refused it under the old gate.
        *control.host_resources.lock().unwrap() = Some(json!({
            "sampledAtMs": chrono::Utc::now().timestamp_millis(),
            "cpuCount": 8,
            "cpuIdleRatio": 0.9,
            "loadAverage1m": 99.0,
            "memoryPressure": "Nominal",
            "diskFreeBytes": 200u64 * 1_073_741_824,
        }));
        control.fail_hosts.lock().unwrap().insert("mac".into());
        let launcher = Arc::new(RemoteLauncher::default());
        let runner = full_runner(pool.clone(), control.clone(), launcher.clone());
        let report = runner.drive("lane-r").await.unwrap();
        assert_eq!(report.session_id, "remote-pane");
        assert_eq!(report.status, LaneStatus::Working);
        assert_eq!(
            *launcher.remote.lock().unwrap(),
            vec![("linux".to_owned(), "lane-r".to_owned())]
        );
        assert_eq!(
            state::lane_host(&pool, "lane-r").await.unwrap().as_deref(),
            Some("linux")
        );
        // The brief goes to the host the lane runs on; the pane is never read for a claim.
        let ops = control.ops();
        for (host, op) in &ops {
            if matches!(op, AgentOp::Send { .. } | AgentOp::Read { .. }) {
                assert_eq!(host.as_deref(), Some("linux"), "{op:?}");
            }
        }
        assert!(ops.iter().any(|(_, op)| matches!(op, AgentOp::Send { .. })));
        assert!(
            !ops.iter().any(|(_, op)| matches!(op, AgentOp::Read { .. })),
            "the pane is never read for a claim"
        );
        assert!(
            ops.iter().any(|(host, op)| host.as_deref() == Some("linux")
                && matches!(op, AgentOp::HostResources)),
            "placement read the host's resources: {ops:?}"
        );
        assert_eq!(
            ferryx_hub_engine::lanes::placement::seat_ledger().reserved("linux"),
            0,
            "the seat is given back"
        );
        assert_eq!(state::local_active_lanes(&pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_lane_with_local_signals_is_refused_instead_of_moved() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        state::insert_lane(&pool, "lane-f", "write it", "lead", "/repo", "file marker")
            .await
            .unwrap();
        let control = Arc::new(RecordingControl::default());
        let launcher = Arc::new(RemoteLauncher::default());
        let runner = full_runner(pool.clone(), control.clone(), launcher.clone());
        let error = runner.drive("lane-f").await.unwrap_err();
        assert!(error.to_string().contains("guard refused"), "{error}");
        assert!(launcher.remote.lock().unwrap().is_empty());
        assert!(control.ops().is_empty());
        assert_eq!(
            state::status_of(&pool, "lane-f").await.unwrap(),
            Some(LaneStatus::Queued)
        );
    }

    #[tokio::test]
    async fn lanes_under_a_legacy_goal_are_history_and_never_driven() {
        use ferryx_hub_engine::goals::contract::{set_contract, RequirementSpec};
        use ferryx_hub_engine::goals::types::GoalMode;
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        for key in ["lane-goal", "lane-cron"] {
            state::insert_lane(&pool, key, "work", "lead", "/repo", "merged acme/app#1")
                .await
                .unwrap();
        }
        set_contract(
            &pool,
            "lane-goal",
            &[RequirementSpec {
                id: "r1".into(),
                text: "ship".into(),
                verifier: "cargo test".into(),
            }],
            GoalMode::Supervised,
            5,
        )
        .await
        .unwrap();
        // No intake record at all (a fresh install): the refusal is permanent, not a cutover's.
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() =
            json!({"session": {"screen": {"text": "", "revision": "1"}}});
        let runner = LaneRunner {
            pool: pool.clone(),
            runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: Arc::new(FixedLauncher::new("pane-x")),
            load: HostLoad {
                load: 0.1,
                mem_free_pct: 50,
                disk_free_gb: 100,
                active_lanes: 0,
            },
            thresholds: GuardThresholds {
                load_alert: 10.0,
                mem_free_min_pct: 10,
                disk_free_min_gb: 1,
                lanes_max: 4,
                build_lanes_max: 2,
            },
        };
        let refused = runner.drive("lane-goal").await.unwrap_err();
        assert!(
            matches!(refused, HubError::LegacyLaneHistorical(_)),
            "{refused:?}"
        );
        assert_eq!(refused.code(), Some(LEGACY_LANE_HISTORICAL));
        assert!(control.ops().is_empty(), "nothing was launched or sent");
        assert_eq!(
            state::status_of(&pool, "lane-goal").await.unwrap(),
            Some(LaneStatus::Queued)
        );
        // A lane without a legacy goal (a cron remediation lane) still runs.
        let report = runner.drive("lane-cron").await.unwrap();
        assert_eq!(report.status, LaneStatus::Working);
    }

    /// The device's lanes carry no legacy goal: a lane of legacy origin (it existed when the
    /// startup conversion marked the history) is refused, typed, until adopted, while a lane
    /// created after the conversion runs.
    #[tokio::test]
    async fn a_legacy_origin_lane_without_a_goal_is_history_and_a_later_lane_runs() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        state::insert_lane(
            &pool,
            "lane-old",
            "work",
            "lead",
            "/repo",
            "merged acme/app#1",
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT OR IGNORE INTO supervisor_legacy_history(id, source, detected_at) VALUES(1, 'upgrade', ?)",
        )
        .bind(ferryx_hub_core::storage::now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        ferryx_hub_engine::supervisor::cutover::convert_at_startup(&pool, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        state::insert_lane(
            &pool,
            "lane-new",
            "work",
            "lead",
            "/repo",
            "merged acme/app#1",
        )
        .await
        .unwrap();
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() =
            json!({"session": {"screen": {"text": "", "revision": "1"}}});
        let runner = LaneRunner {
            pool: pool.clone(),
            runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: Arc::new(FixedLauncher::new("pane-x")),
            load: HostLoad {
                load: 0.1,
                mem_free_pct: 50,
                disk_free_gb: 100,
                active_lanes: 0,
            },
            thresholds: GuardThresholds {
                load_alert: 10.0,
                mem_free_min_pct: 10,
                disk_free_min_gb: 1,
                lanes_max: 4,
                build_lanes_max: 2,
            },
        };
        let refused = runner.drive("lane-old").await.unwrap_err();
        assert_eq!(refused.code(), Some(LEGACY_LANE_HISTORICAL), "{refused:?}");
        assert!(control.ops().is_empty(), "nothing was launched or sent");
        assert_eq!(
            state::status_of(&pool, "lane-old").await.unwrap(),
            Some(LaneStatus::Queued)
        );
        let report = runner.drive("lane-new").await.unwrap();
        assert_eq!(report.status, LaneStatus::Working);
    }

    /// Two build lanes work on this machine: a third stays queued with its reason, a lane that
    /// builds nothing still launches, and a build lane leaving `working` frees its seat.
    #[tokio::test]
    async fn a_third_build_lane_stays_queued_with_a_visible_reason() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        for (key, title) in [
            ("build-a", "cargo build --release"),
            ("build-b", "run cargo test -p ferryx-hub"),
            ("build-c", "bun run build the site"),
            ("docs-d", "write the docs"),
        ] {
            state::insert_lane(&pool, key, title, "lead", "/repo", "merged acme/app#1")
                .await
                .unwrap();
        }
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() =
            json!({"session": {"screen": {"text": "", "revision": "1"}}});
        let runner = LaneRunner {
            pool: pool.clone(),
            runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: Arc::new(FixedLauncher::new("pane-build")),
            load: HostLoad {
                load: 0.1,
                mem_free_pct: 50,
                disk_free_gb: 100,
                active_lanes: 0,
            },
            thresholds: GuardThresholds {
                load_alert: 10.0,
                mem_free_min_pct: 10,
                disk_free_min_gb: 1,
                lanes_max: 10,
                build_lanes_max: 2,
            },
        };
        assert_eq!(
            runner.drive("build-a").await.unwrap().status,
            LaneStatus::Working
        );
        assert_eq!(
            runner.drive("build-b").await.unwrap().status,
            LaneStatus::Working
        );
        let launched = control.ops().len();
        let held = runner.drive("build-c").await.unwrap_err().to_string();
        assert!(held.starts_with(BUILD_LANES_FULL), "{held}");
        assert!(
            held.contains("2 build lanes") && held.contains(MAX_BUILD_LANES_KEY),
            "{held}"
        );
        assert_eq!(
            state::status_of(&pool, "build-c").await.unwrap(),
            Some(LaneStatus::Queued)
        );
        assert_eq!(
            queued_reason(&pool, "build-c").await.as_deref(),
            Some(held.as_str())
        );
        assert_eq!(
            control.ops().len(),
            launched,
            "nothing was launched or sent for the held lane"
        );
        assert_eq!(
            runner.drive("docs-d").await.unwrap().status,
            LaneStatus::Working
        );
        transition(
            &pool,
            "build-a",
            LaneStatus::Blocked,
            Some("waiting on review"),
        )
        .await
        .unwrap();
        assert_eq!(
            runner.drive("build-c").await.unwrap().status,
            LaneStatus::Working
        );
        assert_eq!(
            queued_reason(&pool, "build-c").await,
            None,
            "a launched lane has no queued reason"
        );
    }

    async fn queued_reason(pool: &SqlitePool, key: &str) -> Option<String> {
        sqlx::query_scalar("SELECT queued_reason FROM lanes WHERE key = ?")
            .bind(key)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Two concurrent drives of build lanes with one free slot launch exactly one.
    #[tokio::test]
    async fn concurrent_build_drives_never_exceed_the_limit() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        for key in ["race-a", "race-b"] {
            state::insert_lane(
                &pool,
                key,
                "cargo build",
                "lead",
                "/repo",
                "merged acme/app#1",
            )
            .await
            .unwrap();
        }
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() =
            json!({"session": {"screen": {"text": "", "revision": "1"}}});
        let runner = LaneRunner {
            pool: pool.clone(),
            runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            control,
            launcher: Arc::new(FixedLauncher::new("pane-race")),
            load: HostLoad {
                load: 0.1,
                mem_free_pct: 50,
                disk_free_gb: 100,
                active_lanes: 0,
            },
            thresholds: GuardThresholds {
                load_alert: 10.0,
                mem_free_min_pct: 10,
                disk_free_min_gb: 1,
                lanes_max: 10,
                build_lanes_max: 1,
            },
        };
        let (a, b) = tokio::join!(runner.drive("race-a"), runner.drive("race-b"));
        assert_eq!(
            usize::from(a.is_ok()) + usize::from(b.is_ok()),
            1,
            "{a:?} {b:?}"
        );
        let held = a.err().or(b.err()).unwrap().to_string();
        assert!(held.starts_with(BUILD_LANES_FULL), "{held}");
    }

    async fn brief_lane(
        name: &str,
    ) -> (
        SqlitePool,
        LaneRunner,
        Arc<RecordingControl>,
        std::path::PathBuf,
    ) {
        let dir =
            std::env::temp_dir().join(format!("ferryx-hub-brief-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let brief = dir.join("brief.md");
        std::fs::write(&brief, "fix the cron job").unwrap();
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        state::insert_lane(
            &pool,
            "lane-b",
            "remediate",
            "lead",
            dir.to_str().unwrap(),
            "merged acme/app#1",
        )
        .await
        .unwrap();
        sqlx::query("UPDATE lanes SET brief_path = ? WHERE key = 'lane-b'")
            .bind(brief.to_str().unwrap())
            .execute(&pool)
            .await
            .unwrap();
        let control = Arc::new(RecordingControl::default());
        let runner = LaneRunner {
            pool: pool.clone(),
            runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: Arc::new(FixedLauncher::new("pane-b")),
            load: HostLoad {
                load: 0.1,
                mem_free_pct: 50,
                disk_free_gb: 100,
                active_lanes: 0,
            },
            thresholds: GuardThresholds {
                load_alert: 10.0,
                mem_free_min_pct: 10,
                disk_free_min_gb: 1,
                lanes_max: 4,
                build_lanes_max: 2,
            },
        };
        (pool, runner, control, brief)
    }

    async fn brief_ack(pool: &SqlitePool) -> (Option<String>, Option<String>, Option<String>) {
        sqlx::query_as("SELECT brief_ack_path, brief_ack_sha256, brief_escalation FROM lanes WHERE key = 'lane-b'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn brief_sends(control: &RecordingControl) -> usize {
        control
            .ops()
            .iter()
            .filter(|(_, op)| matches!(op, AgentOp::Send { request_id, .. } if request_id == "lane-lane-b-brief"))
            .count()
    }

    #[tokio::test]
    async fn a_first_drive_records_the_brief_path_and_sha256() {
        let (pool, runner, control, brief) = brief_lane("first").await;
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 1);
        let (path, sha, escalation) = brief_ack(&pool).await;
        assert_eq!(path.as_deref(), brief.to_str());
        assert_eq!(sha, Some(brief_sha256("fix the cron job")));
        assert_eq!(sha.unwrap().len(), 64);
        assert!(escalation.is_none());
    }

    #[tokio::test]
    async fn a_redrive_with_a_missing_ack_resends_the_brief() {
        let (pool, runner, control, brief) = brief_lane("missing").await;
        runner.drive("lane-b").await.unwrap();
        sqlx::query(
            "UPDATE lanes SET brief_ack_path = NULL, brief_ack_sha256 = NULL WHERE key = 'lane-b'",
        )
        .execute(&pool)
        .await
        .unwrap();
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 2);
        let (path, sha, _) = brief_ack(&pool).await;
        assert_eq!(path.as_deref(), brief.to_str());
        assert_eq!(sha, Some(brief_sha256("fix the cron job")));
    }

    #[tokio::test]
    async fn a_redrive_with_a_matching_ack_does_not_resend() {
        let (pool, runner, control, brief) = brief_lane("matching").await;
        runner.drive("lane-b").await.unwrap();
        let (path, sha, _) = brief_ack(&pool).await;
        assert_eq!(path.as_deref(), brief.to_str());
        assert_eq!(sha, Some(brief_sha256("fix the cron job")));
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 1);
    }

    #[tokio::test]
    async fn a_stale_ack_then_ambiguous_send_then_revert_resends() {
        let (pool, runner, control, brief) = brief_lane("revert").await;
        runner.drive("lane-b").await.unwrap();
        assert!(brief_ack(&pool).await.1.is_some());
        std::fs::write(&brief, "changed brief").unwrap();
        *control.result.lock().unwrap() = json!({"queued": true});
        runner.drive("lane-b").await.unwrap();
        let (path, sha, escalation) = brief_ack(&pool).await;
        assert!(path.is_none() && sha.is_none());
        assert!(escalation.is_some());
        let at: Option<String> =
            sqlx::query_scalar("SELECT brief_ack_at FROM lanes WHERE key = 'lane-b'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(at.is_none());
        std::fs::write(&brief, "fix the cron job").unwrap();
        *control.result.lock().unwrap() = json!({"ok": true});
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 3);
        let (path, sha, escalation) = brief_ack(&pool).await;
        assert_eq!(path.as_deref(), brief.to_str());
        assert_eq!(sha, Some(brief_sha256("fix the cron job")));
        assert!(escalation.is_none());
    }

    struct HeldBriefControl {
        inner: Arc<RecordingControl>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
    }

    #[async_trait::async_trait]
    impl AgentControl for HeldBriefControl {
        async fn execute(&self, host: Option<&str>, op: AgentOp) -> Result<serde_json::Value> {
            let is_send = matches!(&op, AgentOp::Send { .. });
            let result = self.inner.execute(host, op).await;
            if is_send {
                self.entered.notify_one();
                self.release.acquire().await.unwrap().forget();
            }
            result
        }
    }

    #[tokio::test]
    async fn two_concurrent_drives_send_the_brief_once() {
        let (pool, mut runner, control, _brief) = brief_lane("concurrent").await;
        sqlx::query(
            "UPDATE lanes SET status = 'working', omo_thread_id = 'pane-b' WHERE key = 'lane-b'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let held = Arc::new(HeldBriefControl {
            inner: control.clone(),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        runner.control = held.clone();
        // Subscribe before driving; keep the first send pending until the competing
        // drive has returned. A missing reservation deterministically times out.
        let entered = held.entered.notified();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let first = runner.drive("lane-b");
            let second = async {
                entered.await;
                runner.drive("lane-b").await.unwrap();
                held.release.add_permits(1);
            };
            let (first, ()) = tokio::join!(first, second);
            first.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(brief_sends(&control), 1);
        assert!(brief_ack(&pool).await.1.is_some());
    }

    #[tokio::test]
    async fn an_ambiguous_brief_send_is_escalated_not_recorded_as_sent() {
        let (pool, runner, control, _brief) = brief_lane("ambiguous").await;
        // No success marker in the send result.
        *control.result.lock().unwrap() = json!({"queued": true});
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 1);
        let (path, sha, escalation) = brief_ack(&pool).await;
        assert!(path.is_none() && sha.is_none());
        let at: Option<String> =
            sqlx::query_scalar("SELECT brief_ack_at FROM lanes WHERE key = 'lane-b'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(at.is_none());
        assert!(escalation.unwrap().starts_with(BRIEF_SEND_AMBIGUOUS));
        // The ack is still absent, so the next drive tries again.
        *control.result.lock().unwrap() = json!({"ok": true});
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 2);
        assert!(brief_ack(&pool).await.1.is_some());
    }

    fn production_receipt(stage: &str) -> serde_json::Value {
        json!({"receipt": {
            "requestId": "lane-lane-b-brief",
            "target": {"hostId": "local", "sessionId": "pane-b"},
            "stage": stage,
        }})
    }

    #[tokio::test]
    async fn a_production_receipt_without_ok_records_the_ack() {
        let (pool, runner, control, brief) = brief_lane("production").await;
        *control.result.lock().unwrap() = production_receipt("accepted");
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 1);
        let (path, sha, escalation) = brief_ack(&pool).await;
        assert_eq!(path.as_deref(), brief.to_str());
        assert_eq!(sha, Some(brief_sha256("fix the cron job")));
        assert!(escalation.is_none());
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 1);
    }

    #[tokio::test]
    async fn a_cli_wrapped_ok_result_records_the_ack() {
        let (pool, runner, control, brief) = brief_lane("cli").await;
        let mut wrapped = production_receipt("accepted");
        wrapped["ok"] = json!(true);
        *control.result.lock().unwrap() = wrapped;
        runner.drive("lane-b").await.unwrap();
        let (path, sha, escalation) = brief_ack(&pool).await;
        assert_eq!(path.as_deref(), brief.to_str());
        assert_eq!(sha, Some(brief_sha256("fix the cron job")));
        assert!(escalation.is_none());
    }

    struct UnknownOutcomeControl(Arc<RecordingControl>);

    #[async_trait::async_trait]
    impl AgentControl for UnknownOutcomeControl {
        async fn execute(&self, host: Option<&str>, op: AgentOp) -> Result<serde_json::Value> {
            let is_send = matches!(&op, AgentOp::Send { .. });
            let result = self.0.execute(host, op).await;
            if is_send {
                return Err(ferryx_hub_core::error::HubError::message(format!(
                    "{} the writer did not answer",
                    ferryx_hub_core::agent_control::OPERATION_OUTCOME_UNKNOWN
                )));
            }
            result
        }
    }

    #[tokio::test]
    async fn an_unknown_outcome_send_stays_ambiguous() {
        let (pool, mut runner, control, _brief) = brief_lane("unknown").await;
        runner.control = Arc::new(UnknownOutcomeControl(control.clone()));
        runner.drive("lane-b").await.unwrap();
        assert_eq!(brief_sends(&control), 1);
        let (path, sha, escalation) = brief_ack(&pool).await;
        assert!(path.is_none() && sha.is_none());
        assert!(escalation.unwrap().starts_with(BRIEF_SEND_AMBIGUOUS));
    }

    #[tokio::test]
    async fn a_negative_or_unidentified_marker_stays_ambiguous() {
        for (name, result) in [
            ("ok-false", json!({"ok": false})),
            ("ok-false-receipt", {
                let mut r = production_receipt("accepted");
                r["ok"] = json!(false);
                r
            }),
            ("staged", production_receipt("staged")),
            (
                "other-request",
                json!({"receipt": {"requestId": "other", "stage": "accepted"}}),
            ),
        ] {
            let (pool, runner, control, _brief) = brief_lane(name).await;
            *control.result.lock().unwrap() = result;
            runner.drive("lane-b").await.unwrap();
            let (path, sha, escalation) = brief_ack(&pool).await;
            assert!(path.is_none() && sha.is_none(), "{name}");
            assert!(
                escalation.unwrap().starts_with(BRIEF_SEND_AMBIGUOUS),
                "{name}"
            );
        }
    }
