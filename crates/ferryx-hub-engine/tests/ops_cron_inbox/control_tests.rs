    use ferryx_hub_engine::control::*;

    /// The CLI's model edit travels to the daemon as one line and back unchanged.
    #[test]
    fn a_cron_model_edit_round_trips_through_the_control_line() {
        for model in [Some("p/m".to_owned()), None] {
            let op = ControlOp::CronModel {
                job: "nightly".into(),
                model,
            };
            assert_eq!(parse_control(&control_line(op.clone())).unwrap(), op);
        }
        assert!(parse_control("{\"op\":\"cron_model\",\"job\":\" \"}").is_err());
        assert!(parse_control("{\"op\":\"cron_model\",\"job\":\"j\",\"model\":1}").is_err());
    }

    #[test]
    fn stop_start_and_status_are_the_only_ops() {
        assert_eq!(
            parse_control("{\"op\":\"stop\"}\n").unwrap(),
            ControlOp::Stop
        );
        assert_eq!(
            parse_control("{\"op\":\"start\"}").unwrap(),
            ControlOp::Start
        );
        assert_eq!(
            parse_control("{\"op\":\"status\"}").unwrap(),
            ControlOp::Status
        );
        assert_eq!(
            parse_control(&control_line(ControlOp::Status)).unwrap(),
            ControlOp::Status
        );
        assert_eq!(
            parse_control(&control_line(ControlOp::ApproveRerun(134))).unwrap(),
            ControlOp::ApproveRerun(134)
        );
        assert!(parse_control("{\"op\":\"approve_rerun\"}").is_err());
        // The cutover, rollback and intake ops are gone with the legacy intake.
        for op in ["cutover", "rollback", "intake", "restart-daemon"] {
            assert!(
                parse_control(&format!("{{\"op\":\"{op}\"}}")).is_err(),
                "{op}"
            );
        }
    }

    #[tokio::test]
    async fn approve_rerun_without_a_remediator_fails_and_says_why() {
        let reply = approve_rerun_reply(7).await;
        assert!(!reply_ok(&reply), "{reply}");
        assert!(reply.contains("cron remediator not installed"), "{reply}");
    }

    #[tokio::test]
    async fn external_reports_are_queued_once_and_stale_cards_are_not_queued() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let input = json!({"op":"report", "source":"autopilot", "topic":"card:42",
            "salience":"action", "body":"새 공고를 확인해 주세요.", "state":"eligible"});
        let ControlOp::Report(mut request) = parse_control(&input.to_string()).unwrap() else {
            panic!("report request expected");
        };
        assert_eq!(
            parse_control(&control_line(ControlOp::Report(request.clone()))).unwrap(),
            ControlOp::Report(request.clone())
        );
        let first = report_reply(&pool, "owner", &request).await;
        assert_eq!(first["decision"], "sent");
        let retry = report_reply(&pool, "owner", &request).await;
        assert_eq!(retry["decision"], "duplicate");
        assert!(first["outbox_id"].as_i64().is_some());
        assert_eq!(retry["outbox_id"], first["outbox_id"]);
        assert!(report_reply(&pool, "other-owner", &request).await["outbox_id"].is_null());
        sqlx::query("UPDATE chat_outbox SET cancelled_at = CURRENT_TIMESTAMP WHERE id = ?")
            .bind(first["outbox_id"].as_i64().unwrap())
            .execute(&pool)
            .await
            .unwrap();
        let cancelled = report_reply(&pool, "owner", &request).await;
        assert_eq!(cancelled["decision"], "duplicate");
        assert!(cancelled["outbox_id"].is_null());
        request.topic = "card:43".into();
        request.blocked_reason = Some("provider returned preferred_only=true".into());
        assert_eq!(
            report_reply(&pool, "owner", &request).await["decision"],
            "stale"
        );
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued, 1);
    }

    #[test]
    fn external_report_boundary_rejects_missing_identity_and_unknown_salience() {
        let input = json!({"op":"report", "source":"autopilot", "topic":"card:42",
            "salience":"action", "body":"확인해 주세요.", "state":"eligible"});
        for field in ["source", "topic", "body", "state"] {
            let mut invalid = input.clone();
            invalid[field] = json!(" ");
            assert!(parse_control(&invalid.to_string()).is_err());
        }
        for blocks in [json!([]), json!(["not a block"]), json!({"type":"actions"})] {
            let mut invalid = input.clone();
            invalid["blocks"] = blocks;
            assert!(parse_control(&invalid.to_string()).is_err());
        }
        let mut invalid = input;
        invalid["salience"] = json!("urgent");
        assert!(parse_control(&invalid.to_string()).is_err());
    }

    #[tokio::test]
    async fn card_persistence_failure_rolls_back_admission() {
        // Given a valid external card and a storage failure saving its blocks.
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        sqlx::query("CREATE TRIGGER reject_blocks BEFORE UPDATE OF blocks_json ON chat_outbox BEGIN SELECT RAISE(ABORT, 'test failure'); END")
            .execute(&pool).await.unwrap();
        let input = json!({"op":"report", "source":"autopilot", "topic":"card:42",
            "salience":"decision", "body":"지원 여부를 선택해 주세요.", "state":"eligible",
            "blocks":[{"type":"actions","elements":[]}]});
        let ControlOp::Report(request) = parse_control(&input.to_string()).unwrap() else {
            panic!("report request expected");
        };

        // When the same transaction cannot persist the interactive content.
        assert_eq!(
            report_reply(&pool, "owner", &request).await["status"],
            "failed"
        );

        // Then no reservation or orphaned text-only message survives.
        for table in [
            "chat_outbox",
            "report_topics",
            "report_suppressions",
            "report_delivery_parts",
            "delivered_alerts",
        ] {
            let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 0, "{table}");
        }
    }

    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn external_card_retry_preserves_buttons_and_thread() {
        // Given a durably admitted card, without an initial transport attempt.
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let owner = ferryx_hub_engine::chat::session::SessionKey::new(
            "slack",
            None::<String>,
            "DOWNER",
            None::<String>,
            "UOWNER",
        );
        let blocks = json!([{"type":"actions","elements":[{"type":"button",
            "text":{"type":"plain_text","text":"Approve"},
            "action_id":"omon:btn:autopilot:apply:42", "value":"omon:btn:autopilot:apply:42"}]}]);
        let input = json!({"op":"report", "source":"autopilot", "topic":"card:42",
            "salience":"decision", "body":"지원 여부를 선택해 주세요.", "state":"eligible",
            "quote":"Project #42: Rust integration", "thread":"1700000000.1", "blocks":blocks});
        let ControlOp::Report(request) = parse_control(&input.to_string()).unwrap() else {
            panic!("report request expected");
        };
        let admitted = report_reply(&pool, &owner.storage_key(), &request).await;
        assert_eq!(admitted["decision"], "sent");
        let id = admitted["outbox_id"].as_i64().unwrap();
        let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;

        let scope = ferryx_hub_engine::report_rules::scope_from_alert("autopilot", None, None, Some("card:42"));
        ferryx_hub_engine::report_rules::record(
            &pool,
            &scope,
            ferryx_hub_engine::report_rules::Effect::Digest,
            "digest",
            None,
        )
        .await
        .unwrap();
        ferryx_hub_engine::chat::slack::with_test_api(base, "test-token".into(), async {
            assert_eq!(ferryx_hub_engine::chat::reply::flush_pending(&pool).await.unwrap(), 0);
            assert!(calls
                .lock()
                .unwrap()
                .iter()
                .all(|(method, _)| method != "chat.postMessage"));
            let due = (chrono::Utc::now() - chrono::Duration::minutes(3)).to_rfc3339();
            let old = (chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339();
            sqlx::query("UPDATE chat_outbox SET report_not_before=?,created_at=? WHERE id=?")
                .bind(due)
                .bind(old)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(
                ferryx_hub_engine::chat::reply::flush_stale(
                    &pool,
                    ferryx_hub_engine::chat::reply::OUTBOX_SETTLE,
                    chrono::Duration::hours(24)
                )
                .await
                .unwrap(),
                1
            );
        })
        .await;

        // Then the actual HTTP request retains the original action IDs and thread.
        let receipt = report_status_reply(&pool, id).await;
        assert_eq!(receipt["delivery"], "delivered");
        assert_eq!(receipt["channel"], "DOWNER");
        assert!(receipt["ts"].as_str().is_some_and(|ts| !ts.is_empty()));
        let calls = calls.lock().unwrap();
        let posts: Vec<_> = calls
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .collect();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].1["blocks"], blocks);
        assert_eq!(posts[0].1["thread_ts"], "1700000000.1");
        assert_eq!(posts[0].1["channel"], "DOWNER");
        assert_eq!(
            posts[0].1["text"],
            format!("{}\n\n{}", request.body, request.quote.as_deref().unwrap())
        );
    }

    #[test]
    fn report_status_requires_a_positive_outbox_identity() {
        let op = ControlOp::ReportStatus(42);
        assert_eq!(parse_control(&control_line(op.clone())).unwrap(), op);
        for id in [json!(0), json!(-1), json!(null), json!("42")] {
            assert!(
                parse_control(&json!({"op":"report_status", "outbox_id":id}).to_string()).is_err()
            );
        }
    }

    #[test]
    fn report_adoption_roundtrips_without_producer_content() {
        let input = json!({"op":"report_adopt","channel":"DOWNER","ts":"1700.1",
            "source":"autopilot","topic":"autopilot:item:42"});
        let op = parse_control(&input.to_string()).unwrap();
        assert_eq!(parse_control(&control_line(op.clone())).unwrap(), op);
        let mut invalid = input;
        invalid["blocks"] = json!([]);
        assert!(parse_control(&invalid.to_string()).is_err());
    }

    #[test]
    fn report_mutation_roundtrips_and_requires_parent_identity() {
        for change in [
            json!({"kind":"restore_actions"}),
            json!({"kind":"action_row","row":{"type":"context","elements":[{"type":"plain_text","text":"processing"}]}}),
        ] {
            let input = json!({"op":"report_mutate","outbox_id":42,
                "mutation_id":"processing:1","change":change});
            let op = parse_control(&input.to_string()).unwrap();
            assert_eq!(parse_control(&control_line(op.clone())).unwrap(), op);
            for id in [json!(0), json!(-1), json!(null)] {
                let mut invalid = input.clone();
                invalid["outbox_id"] = id;
                assert!(parse_control(&invalid.to_string()).is_err());
            }
            let mut invalid = input;
            invalid["mutation_id"] = json!("");
            assert!(parse_control(&invalid.to_string()).is_err());
            invalid["mutation_id"] = json!("processing:1");
            invalid["change"] = json!({"kind":"action_row","row":{"type":"actions",
                "elements":[{"type":"button","action_id":"unapproved"}]}});
            assert!(parse_control(&invalid.to_string()).is_err());
        }
    }

    #[tokio::test]
    async fn queued_and_cancelled_reports_never_claim_a_delivery_receipt() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let input = json!({"op":"report", "source":"autopilot", "topic":"card:42",
            "salience":"decision", "body":"지원 여부를 선택해 주세요.", "state":"eligible"});
        let ControlOp::Report(request) = parse_control(&input.to_string()).unwrap() else {
            panic!("report request expected");
        };
        let admitted = report_reply(&pool, "owner", &request).await;
        let id = admitted["outbox_id"].as_i64().unwrap();
        let pending = report_status_reply(&pool, id).await;
        assert_eq!(pending["delivery"], "pending");
        assert!(pending["channel"].is_null());
        assert!(pending["ts"].is_null());
        sqlx::query("UPDATE chat_outbox SET cancelled_at = ? WHERE id = ?")
            .bind(ferryx_hub_engine::storage::now_rfc3339())
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let cancelled = report_status_reply(&pool, id).await;
        assert_eq!(cancelled["delivery"], "cancelled");
        assert!(cancelled["ts"].is_null());
        assert_eq!(
            report_status_reply(&pool, id + 1).await["code"],
            "not_found"
        );
    }

    #[test]
    fn a_failed_reply_is_not_ok() {
        assert!(reply_ok("{\"status\":\"ok\",\"op\":\"start\"}\n"));
        assert!(!reply_ok(
            "{\"status\":\"failed\",\"error\":\"hub start was not persisted\"}"
        ));
        assert!(!reply_ok(""));
        assert!(!reply_ok("garbage"));
        assert!(!reply_healthy("{\"status\":\"ok\",\"healthy\":false}"));
        assert!(reply_healthy("{\"status\":\"ok\",\"healthy\":true}"));
    }

    fn channels(
        problem: Option<&str>,
    ) -> std::collections::BTreeMap<String, ferryx_hub_engine::chat::adapter::ChannelHealth> {
        let health = ferryx_hub_engine::chat::adapter::ChannelHealth {
            configured: true,
            state: serde_json::Map::from_iter([("connected".to_owned(), problem.is_none().into())]),
            problems: problem.into_iter().map(str::to_owned).collect(),
            warnings: vec!["m-one warning".to_owned()],
        };
        std::collections::BTreeMap::from([("m-one".to_owned(), health)])
    }

    #[tokio::test]
    async fn status_names_each_reason_the_hub_is_not_healthy() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('a','every 1m','{}',1),('b','every 1m','{}',0)")
            .execute(&pool)
            .await
            .unwrap();
        let stopped = status_report(
            &pool,
            &LiveHub {
                http_addr: "127.0.0.1:9119".into(),
                ..LiveHub::default()
            },
        )
        .await;
        assert_eq!(stopped["healthy"], false);
        assert_eq!(stopped["running"], false);
        assert_eq!(stopped["stopped_flag"], true);
        assert_eq!(stopped["cron"]["jobs"], 2);
        assert_eq!(stopped["cron"]["enabled"], 1);
        assert_eq!(stopped["problems"][0], "hub tasks are not running");
        // The measurement block is part of every status reply: seven days, oldest first, and
        // the table a person reads names the wake percentile column.
        let days = stopped["supervisor_measurements"]["days"]
            .as_array()
            .expect("measurement days");
        assert_eq!(days.len(), 7);
        let table = stopped["supervisor_measurements"]["table"]
            .as_str()
            .expect("measurement table");
        assert!(table.starts_with("day "), "{table}");
        assert!(table.contains("wake p50/p95"), "{table}");

        clear_stopped(&pool).await.unwrap();
        let mut live = LiveHub {
            running: true,
            http_addr: "127.0.0.1:9119".into(),
            http_bound: true,
            channels: channels(None),
            version: "test".into(),
            lease: None,
        };
        let up = status_report(&pool, &live).await;
        assert_eq!(up["healthy"], true, "{up}");
        assert_eq!(up["stopped_flag"], false);
        assert_eq!(up["m-one"]["configured"], true);
        assert_eq!(up["m-one"]["connected"], true);
        assert!(up["warnings"].to_string().contains("m-one warning"), "{up}");
        assert!(reply_healthy(&up.to_string()));

        live.channels = channels(Some("m-one is not connected"));
        live.http_bound = false;
        let down = status_report(&pool, &live).await;
        assert_eq!(down["healthy"], false);
        let problems = down["problems"].to_string();
        assert!(
            problems.contains("http 127.0.0.1:9119 is not bound"),
            "{problems}"
        );
        assert!(problems.contains("m-one is not connected"), "{problems}");

        live.channels = channels(None);
        live.http_bound = true;
        sqlx::query("INSERT INTO inbox_watcher_health(source, status, detail, updated_at) VALUES('imsg','failed','secret stderr','2026-10-23T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        let watcher = status_report(&pool, &live).await;
        assert_eq!(watcher["healthy"], false);
        assert_eq!(watcher["problems"][0], "inbox watcher imsg failed");
        assert!(
            !watcher.to_string().contains("secret stderr"),
            "watcher stderr is not part of status"
        );
    }

    /// A supervisor role whose model calls keep failing is named in status with its last
    /// error and since when, as a warning: `healthy` stays, `supervisorHealthy` does not.
    #[tokio::test]
    async fn status_lists_a_failing_supervisor_role_with_its_last_error_and_since_when() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let live = LiveHub {
            running: true,
            http_addr: "127.0.0.1:9119".into(),
            http_bound: true,
            version: "test".into(),
            ..LiveHub::default()
        };
        let quiet = status_report(&pool, &live).await;
        assert_eq!(quiet["supervisorRoles"][0]["role"], "conversation");
        assert_eq!(quiet["supervisorRoles"][1]["state"], "idle");
        assert_eq!(quiet["ownerMemory"]["memories"], 0);
        for (outcome, at) in [
            ("ok", "2026-12-09T08:00:00+00:00"),
            ("MHC_PROVIDER", "2026-12-09T09:00:00+00:00"),
            ("MHC_PROVIDER", "2026-12-09T09:10:00+00:00"),
            ("MHC_QUOTA", "2026-12-09T09:20:00+00:00"),
        ] {
            sqlx::query(
                "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
                 VALUES('test', 'decision', 1, ?, 1, ?)",
            )
            .bind(outcome)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        }
        let failing = status_report(&pool, &live).await;
        assert_eq!(failing["healthy"], true, "{failing}");
        assert_eq!(failing["supervisorHealthy"], false);
        let decision = &failing["supervisorRoles"][1];
        assert_eq!(decision["role"], "decision");
        assert_eq!(decision["state"], "failing");
        assert_eq!(decision["code"], "SUPERVISOR_ROLE_FAILING");
        assert_eq!(decision["lastError"], "MHC_QUOTA");
        assert_eq!(decision["failingSince"], "2026-12-09T09:00:00+00:00");
        let warnings = failing["warnings"].to_string();
        assert!(
            warnings.contains(
                "supervisor role decision model calls are failing since 2026-12-09T09:00:00+00:00"
            ),
            "{warnings}"
        );
    }

    fn core_reading(available: bool) -> ferryx_hub_engine::supervisor::setup::CoreReading {
        ferryx_hub_engine::supervisor::setup::CoreReading {
            started: true,
            unsupported: false,
            status: ferryx_hub_engine::supervisor::core_agent::CoreStatus {
                harness: Some("h".to_owned()),
                available,
                reason: (!available).then(|| "binary not found".to_owned()),
                fallback: None,
            },
        }
    }

    #[tokio::test]
    async fn a_core_that_cannot_run_is_a_problem_only_once_an_owner_exists() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        clear_stopped(&pool).await.unwrap();
        let live = LiveHub {
            running: true,
            http_addr: "127.0.0.1:9119".into(),
            http_bound: true,
            version: "test".into(),
            ..LiveHub::default()
        };
        let fresh = status_report_with(&pool, &live, &core_reading(false)).await;
        assert_eq!(fresh["healthy"], true, "{fresh}");
        assert_eq!(fresh["supervisor_setup"]["identity"], false);

        ferryx_hub_engine::supervisor::provision_identity(&pool, "local:owner")
            .await
            .unwrap();
        let down = status_report_with(&pool, &live, &core_reading(false)).await;
        assert_eq!(down["healthy"], false, "{down}");
        assert_eq!(down["supervisor_setup"]["next_action"], "fix_core");
        assert_eq!(down["supervisor_setup"]["core"]["harness"], "h");

        let ready = status_report_with(&pool, &live, &core_reading(true)).await;
        assert_eq!(ready["healthy"], true, "{ready}");
        assert_eq!(ready["supervisorHealthy"], true, "{ready}");
        assert_eq!(ready["supervisor_setup"]["intake"], "unified");
    }

    #[tokio::test]
    async fn failing_core_calls_are_named_beside_the_hub_health_not_inside_it() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        clear_stopped(&pool).await.unwrap();
        let live = LiveHub {
            running: true,
            http_addr: "127.0.0.1:9119".into(),
            http_bound: true,
            version: "test".into(),
            ..LiveHub::default()
        };
        ferryx_hub_engine::supervisor::provision_identity(&pool, "local:owner")
            .await
            .unwrap();
        // Three exits in a row make the supervisor unhealthy; the hub process stays healthy.
        for _ in 0..3 {
            sqlx::query(
                "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
                 VALUES('qa','decision',12,'MHC_ENGINE_EXITED',1,?)",
            )
            .bind(ferryx_hub_engine::storage::now_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        }
        let failing = status_report_with(&pool, &live, &core_reading(true)).await;
        assert_eq!(failing["supervisorHealthy"], false, "{failing}");
        assert_eq!(failing["healthy"], true, "{failing}");
        assert!(reply_healthy(&failing.to_string()));
        assert_eq!(failing["supervisor_setup"]["fault"], "MHC_ENGINE_EXITED");
        assert_eq!(failing["supervisor_setup"]["next_action"], "map_projects");
    }

    #[tokio::test]
    async fn a_goal_that_cannot_launch_fails_the_check() {
        use ferryx_hub_engine::goals::contract::RequirementSpec;
        use ferryx_hub_engine::supervisor::admission::{
            submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
        };
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        clear_stopped(&pool).await.unwrap();
        let live = LiveHub {
            running: true,
            http_addr: "127.0.0.1:9119".into(),
            http_bound: true,
            version: "test".into(),
            ..LiveHub::default()
        };
        let core = ferryx_hub_engine::supervisor::setup::CoreReading::default();
        ferryx_hub_engine::supervisor::provision_owner(
            &pool,
            "local:owner",
            "qa",
            "qa:qa",
            "local",
            "/work/qa/.git",
        )
        .await
        .unwrap();
        let actor = ActorContext {
            principal: "local:owner".into(),
            source_adapter: ferryx_hub_engine::supervisor::ChannelProvider::CLI,
            source_message_id: "m-1".into(),
            source_body: "Create result.txt containing READY. Run the verifier.".into(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        };
        let work = SubmitWork {
            project_id: None,
            host_id: None,
            kind: None,
            title: "Write result.txt".into(),
            instruction: "Create result.txt containing READY.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "result.txt contains READY".into(),
                verifier: "verify.sh exits 0".into(),
            }],
            cwd: None,
            operations: OperationClass::BASELINE.to_vec(),
            turn_limit: None,
        };
        let SubmitOutcome::Admitted(work) = submit_work(
            &pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            &actor,
            &work,
        )
        .await
        .unwrap() else {
            panic!("expected an admitted goal");
        };
        let set = |state: &'static str, detail: &'static str| {
            sqlx::query(
                "UPDATE supervisor_goals SET run_state = ?, state_detail = ? WHERE goal_id = ?",
            )
            .bind(state)
            .bind(detail)
            .bind(work.receipt.goal_id.clone())
            .execute(&pool)
        };

        set("degraded", "VERIFIER_FAILED: verify.sh exited 1")
            .await
            .unwrap();
        let verifier = status_report_with(&pool, &live, &core).await;
        assert_eq!(verifier["healthy"], true, "{verifier}");
        assert_eq!(verifier["supervisorHealthy"], true, "{verifier}");

        let detail =
            "LAUNCH_FAILED: FERRYX_HUB_WORKSPACE is required before the hub can launch a pane";
        set("degraded", detail).await.unwrap();
        let failed = status_report_with(&pool, &live, &core).await;
        assert_eq!(failed["supervisorHealthy"], false, "{failed}");
        assert_eq!(failed["healthy"], false, "{failed}");
        assert!(!reply_healthy(&failed.to_string()));
        assert_eq!(
            failed["problems"],
            json!([format!("1 goal(s) failed to launch: {detail}")])
        );
        assert_eq!(failed["supervisor_setup"]["fault"], "GOAL_LAUNCH_FAILED");

        set("running", detail).await.unwrap();
        let running = status_report_with(&pool, &live, &core).await;
        assert_eq!(running["healthy"], true, "{running}");
        assert_eq!(running["supervisorHealthy"], true, "{running}");
    }

    #[tokio::test]
    async fn a_stop_stays_stopped_until_start_clears_it() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        assert!(
            is_stopped(&pool).await.unwrap(),
            "a fresh hub stays down until an explicit start"
        );
        clear_stopped(&pool).await.unwrap();
        assert!(!is_stopped(&pool).await.unwrap());
        mark_stopped(&pool).await.unwrap();
        assert!(is_stopped(&pool).await.unwrap());
        clear_stopped(&pool).await.unwrap();
        assert!(!is_stopped(&pool).await.unwrap());
    }

    fn standby_lease() -> LiveLease {
        LiveLease {
            role: LeaseRole::Standby,
            holder_machine_id: Some("mach-b".into()),
            holder_label: Some("Laptop B".into()),
            holder_paired: true,
            observe_dropped: 3,
            ..LiveLease::default()
        }
    }

    #[tokio::test]
    async fn a_standby_with_a_known_holder_is_healthy_and_names_it() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let live = LiveHub {
            http_addr: "127.0.0.1:9119".into(),
            lease: Some(standby_lease()),
            ..LiveHub::default()
        };

        let report = status_report(&pool, &live).await;

        assert_eq!(report["healthy"], true, "{report}");
        assert_eq!(report["running"], false);
        let lease = &report["supervisor_lease"];
        assert_eq!(lease["role"], "standby");
        assert_eq!(lease["holderMachineId"], "mach-b");
        assert_eq!(lease["holderLabel"], "Laptop B");
        assert_eq!(lease["holderPaired"], true);
        assert_eq!(lease["observeDropped"], 3);
        assert_eq!(lease["unmappedHosts"], json!([]));
        assert_eq!(lease["unreachableHosts"], json!([]));
        assert_eq!(lease["fence"], 0);
        assert_eq!(lease["leaseExpiresIn"], 0);
        for absent in [
            "checkpointId",
            "checkpointAge",
            "promotionBlockReason",
            "adoptable",
        ] {
            assert!(lease.get(absent).is_none(), "{absent} in {lease}");
        }
        let hint = reply_status_hint(&report.to_string()).expect("a standby hint");
        assert!(hint.contains("Laptop B (mach-b)"), "{hint}");
        assert!(reply_healthy(&report.to_string()));
    }

    #[tokio::test]
    async fn a_standby_without_a_holder_past_the_ttl_is_unhealthy() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let live = LiveHub {
            lease: Some(LiveLease {
                holder_machine_id: None,
                holder_label: None,
                no_holder_past_ttl: true,
                ..standby_lease()
            }),
            ..LiveHub::default()
        };

        let report = status_report(&pool, &live).await;

        assert_eq!(report["healthy"], false);
        assert_eq!(report["problems"], json!(["no supervisor holds the lease"]));
        assert!(report["status_hint"]
            .as_str()
            .unwrap()
            .contains("no known machine"));
    }

    /// Account machines without lease support are a warning, never a problem: the line is in
    /// `warnings` and the lease object while the status stays healthy (so `--check` passes);
    /// none leaves the field off the wire.
    #[tokio::test]
    async fn machines_without_lease_support_are_a_warning_that_keeps_status_healthy() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let live = LiveHub {
            lease: Some(LiveLease {
                machines_without_lease: vec!["Desk".into(), "1 unpaired machine".into()],
                ..standby_lease()
            }),
            ..LiveHub::default()
        };

        let report = status_report(&pool, &live).await;

        assert_eq!(report["healthy"], true, "{report}");
        assert_eq!(report["problems"], json!([]));
        assert_eq!(
            report["warnings"],
            json!(["machines without lease support: Desk, 1 unpaired machine"])
        );
        assert_eq!(
            reply_warnings(&report.to_string()),
            ["machines without lease support: Desk, 1 unpaired machine"]
        );
        assert!(
            reply_healthy(&report.to_string()),
            "a warning never fails --check"
        );
        assert_eq!(
            report["supervisor_lease"]["machinesWithoutLease"],
            json!(["Desk", "1 unpaired machine"])
        );

        let clean = status_report(
            &pool,
            &LiveHub {
                lease: Some(standby_lease()),
                ..LiveHub::default()
            },
        )
        .await;
        assert_eq!(clean["healthy"], true, "{clean}");
        assert_eq!(clean["warnings"], json!([]));
        assert!(clean["supervisor_lease"]
            .get("machinesWithoutLease")
            .is_none());
    }

    /// A standby's own job table is empty: its status says standby and names the holder
    /// instead of reporting zero jobs.
    #[tokio::test]
    async fn a_standby_status_reply_names_the_holder_instead_of_zero_jobs() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let live = LiveHub {
            lease: Some(standby_lease()),
            ..LiveHub::default()
        };

        let report = status_report(&pool, &live).await;

        assert_eq!(
            report["cron"],
            json!({"jobs": null, "enabled": null, "standby": true, "holder": "Laptop B"})
        );
        let holder = status_report(
            &pool,
            &LiveHub {
                lease: None,
                ..LiveHub::default()
            },
        )
        .await;
        assert_eq!(
            holder["cron"],
            json!({"jobs": 0, "enabled": 0, "unsettled": null, "claim_hold": null, "definitions_stale": null}),
            "a holder still counts"
        );
    }

    #[tokio::test]
    async fn a_stop_records_the_job_count_the_next_start_compares_with() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        mark_stopped(&pool).await.unwrap();
        let empty: Option<String> =
            sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = 'last_job_count'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        // An empty table is recorded too: a start after it is not missing jobs.
        assert_eq!(empty.as_deref(), Some("0"));
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('a','every 1m','{}',1),('b','every 1m','{}',0)")
            .execute(&pool).await.unwrap();
        mark_stopped(&pool).await.unwrap();
        let count: String =
            sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = 'last_job_count'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, "2");
    }

    #[tokio::test]
    async fn an_enrolled_machine_without_relay_mode_reports_the_lease_unavailable() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let live = LiveHub {
            lease: Some(LiveLease {
                holder_machine_id: None,
                holder_label: None,
                lease_unavailable: Some(PromotionBlock {
                    code: "RELAY_MODE_OFF".into(),
                    message: "relay mode off".into(),
                }),
                ..standby_lease()
            }),
            ..LiveHub::default()
        };

        let report = status_report(&pool, &live).await;

        assert_eq!(report["healthy"], false);
        assert_eq!(
            report["problems"],
            json!(["lease unavailable: relay mode off"])
        );
        assert_eq!(
            report["supervisor_lease"]["leaseUnavailable"]["code"],
            "RELAY_MODE_OFF"
        );
    }

    #[tokio::test]
    async fn a_holder_reports_its_lease_and_no_hint() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let live = LiveHub {
            lease: Some(LiveLease {
                role: LeaseRole::Holder,
                fence: 7,
                lease_expires_in: 90,
                unreachable_hosts: vec![UnreachableHost {
                    host: Some("machine:mach-c".into()),
                    reason: "timed out".into(),
                }],
                ..LiveLease::default()
            }),
            ..LiveHub::default()
        };

        let report = status_report(&pool, &live).await;

        assert_eq!(
            report["problems"][0], "hub tasks are not running",
            "a stopped holder stays unhealthy"
        );
        let lease = &report["supervisor_lease"];
        assert_eq!(lease["role"], "holder");
        assert_eq!(lease["fence"], 7);
        assert_eq!(lease["leaseExpiresIn"], 90);
        assert_eq!(
            lease["unreachableHosts"],
            json!([{"host": "machine:mach-c", "reason": "timed out"}])
        );
        assert!(report["status_hint"].is_null());
        assert!(reply_status_hint(&report.to_string()).is_none());
    }

    #[tokio::test]
    async fn unmapped_hosts_lists_each_unscoped_host_once() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO fleet_inventory_cache(host_id, sessions, updated_at) VALUES('unmapped:stranger','[]','t'),('machine:mach-a','[]','t')")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(unmapped_hosts(&pool).await, ["unmapped:stranger"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_reaches_the_socket_and_the_reply_names_the_op() {
        // Unix socket paths are capped at 104 bytes on macOS, so the socket tree grows under a
        // short directory, never under `TMPDIR`.
        let dir = ferryx_hub_core::test_dirs::ShortDir::new("control");
        let path = dir.join("control.sock");
        let listener = ferryx_hub_engine::schedule::bind_native_socket(&path).await.unwrap();
        let path_for_client = path.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            reader.read_line(&mut line).await.unwrap();
            let op = parse_control(&line).unwrap();
            let mut stream = reader.into_inner();
            stream
                .write_all(format!("{{\"status\":\"ok\",\"op\":\"{:?}\"}}\n", op).as_bytes())
                .await
                .unwrap();
        });
        let reply = send_control(&path_for_client, ControlOp::Stop)
            .await
            .unwrap();
        server.await.unwrap();
        assert!(reply.contains("Stop"));
    }

    #[tokio::test]
    async fn the_pause_flag_defaults_off_and_persists_each_change() {
        let pool = ferryx_hub_engine::storage::memory().await.expect("hub db");
        assert!(
            !is_paused(&pool).await.unwrap(),
            "a fresh hub is not paused"
        );
        set_paused(&pool, true).await.unwrap();
        assert!(is_paused(&pool).await.unwrap());
        set_paused(&pool, false).await.unwrap();
        assert!(!is_paused(&pool).await.unwrap());
    }
