    use sqlx::SqlitePool;

    use ferryx_hub_engine::supervisor::goal_report::*;
    use ferryx_hub_engine::supervisor::ChannelProvider;
    use ferryx_hub_engine::supervisor::RunState;
    use ferryx_hub_core::storage::now_rfc3339;
    use serde_json::json;
    use std::str::FromStr as _;
    use ferryx_hub_core::storage::WriteTx as _;
    use ferryx_hub_engine::goals::contract::RequirementSpec;
    use ferryx_hub_engine::goals::types::GoalMode;
    use ferryx_hub_engine::supervisor::admission::OperationClass;
    use ferryx_hub_engine::supervisor::{
        admit_request_bound, bind_channel, bind_project_host, create_project, ensure_identity,
        transition_goal, AdmitRequest, AdmitTerms, ChannelAddress, ExecutionKind, ExecutionTarget,
    };

    const OWNER: &str = "slack:T1:U-owner";
    const HOST: &str = "host-a";
    const REPO: &str = "/home/owner/code/ferryx";

    struct Fixture {
        pool: SqlitePool,
        rt: std::sync::Arc<ferryx_hub_engine::supervisor::SupervisorRuntime>,
        supervisor_id: String,
        project_id: String,
    }

    async fn fixture() -> Fixture {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let project = create_project(
            &pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/example/ferryx",
        )
        .await
        .unwrap();
        bind_project_host(&pool, &project.project_id, HOST, &format!("{REPO}/.git"))
            .await
            .unwrap();
        Fixture {
            pool,
            rt: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            supervisor_id: identity.supervisor_id,
            project_id: project.project_id,
        }
    }

    impl Fixture {
        fn request(&self, adapter: ChannelProvider, binding: Option<String>) -> AdmitRequest {
            AdmitRequest {
                supervisor_id: self.supervisor_id.clone(),
                owner_principal: OWNER.into(),
                source_adapter: adapter,
                source_message_id: format!("{}:goal-report-1", adapter.as_str()),
                body: "Finish the fetch cache".into(),
                project_id: self.project_id.clone(),
                channel_binding_id: binding,
                target: ExecutionTarget {
                    kind: ExecutionKind::Pty,
                    host_id: HOST.into(),
                },
                title: "Finish the fetch cache".into(),
                cwd: REPO.into(),
                instruction: "Finish the fetch cache and run the verifier.".into(),
                requirements: vec![RequirementSpec {
                    id: "r1".into(),
                    text: "the fetch cache is wired".into(),
                    verifier: "cargo test -p ferryx-hub passes".into(),
                }],
                mode: GoalMode::Supervised,
                turn_limit: 5,
                operation_grant: vec![OperationClass::Edit],
            }
        }

        async fn goal(&self, request: AdmitRequest) -> String {
            let admission =
                admit_request_bound(&self.pool, &self.rt, &request, &AdmitTerms::default(), None)
                    .await
                    .unwrap();
            admission.receipt.goal_id
        }
    }

    /// Moves the goal in the table the way a settle from the run would, without a live worker.
    /// A terminal state settles its lane first, in the same write order the goal path uses
    /// (migration 0067 refuses a goal that outran its lane).
    async fn settle(pool: &SqlitePool, goal_id: &str, state: RunState, detail: Option<&str>) {
        use ferryx_hub_engine::lanes::state::{
            self as lane, LaneStatus, GOAL_CANCELLED_REASON, GOAL_CONVERGED_REASON,
        };
        if state.is_terminal() {
            let goal = ferryx_hub_engine::supervisor::goal_of(pool, goal_id)
                .await
                .unwrap()
                .unwrap();
            let (target, reason) = match state {
                RunState::Completed => (LaneStatus::VerifiedDone, GOAL_CONVERGED_REASON),
                _ => (LaneStatus::Failed, GOAL_CANCELLED_REASON),
            };
            let ended = matches!(
                lane::status_of(pool, &goal.lane_key).await.unwrap(),
                Some(LaneStatus::VerifiedDone | LaneStatus::Closed | LaneStatus::Failed)
            );
            if !ended {
                lane::transition(pool, &goal.lane_key, target, Some(reason))
                    .await
                    .unwrap();
            }
        }
        sqlx::query(
            "UPDATE supervisor_goals SET run_state = ?, state_detail = ? WHERE goal_id = ?",
        )
        .bind(state.as_str())
        .bind(detail)
        .bind(goal_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn transcripts(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_app_transcript")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn transcript_text(pool: &SqlitePool, request_id: &str) -> String {
        sqlx::query_scalar("SELECT text FROM supervisor_app_transcript WHERE request_id = ?")
            .bind(request_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_completed_desktop_goal_is_reported_in_the_app_transcript_once() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::Completed,
            Some("the fetch cache is wired"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 1);
        let text = transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::Completed)).await;
        assert!(text.starts_with("완료: Finish the fetch cache\n"), "{text}");
        assert!(text.contains("the fetch cache is wired"), "{text}");
        // The same settle again writes nothing.
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 1);
    }

    #[tokio::test]
    async fn a_degraded_phone_goal_is_reported_in_the_app_transcript() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::Degraded,
            Some("the verifier failed"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 1);
        let text = transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::Degraded)).await;
        assert!(text.starts_with("실패: Finish the fetch cache\n"), "{text}");
    }

    #[tokio::test]
    async fn an_awaiting_owner_goal_is_queued_into_its_slack_thread() {
        let fx = fixture().await;
        let address = ChannelAddress {
            provider: ChannelProvider::SLACK,
            workspace_id: "T1".into(),
            account_id: "B1".into(),
            channel_id: "C1".into(),
            thread_id: "111.222".into(),
            owner_principal: OWNER.into(),
        };
        let binding = bind_channel(&fx.pool, &fx.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let goal_id = fx
            .goal(fx.request(ChannelProvider::SLACK, Some(binding.binding_id.clone())))
            .await;
        let goal = ferryx_hub_engine::supervisor::goal_of(&fx.pool, &goal_id)
            .await
            .unwrap()
            .unwrap();
        // The transition hook is what reports a settle, so the goal moves the real way.
        transition_goal(
            &fx.pool,
            &fx.rt,
            &goal_id,
            goal.revision,
            goal.run_state,
            RunState::AwaitingOwner,
            Some("which project should this run in?"),
        )
        .await
        .unwrap();
        let session = session_of(ChannelProvider::SLACK, "C1", "111.222", OWNER).storage_key();
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox WHERE session_key = ?")
                .bind(&session)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(queued, 1);
        let text: String = sqlx::query_scalar("SELECT text FROM chat_outbox WHERE session_key = ?")
            .bind(&session)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
        assert!(
            text.starts_with("확인 필요: Finish the fetch cache\n"),
            "{text}"
        );
        assert_eq!(transcripts(&fx.pool).await, 0);
        // Reporting it again finds the same topic in the same state and queues nothing.
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
    }

    /// A goal the owner asked for in his Telegram chat reports back in that chat, posted at
    /// settle through `reply.rs` (the test transport stands in for the Bot API), not left for
    /// the outbox retry.
    #[tokio::test]
    async fn a_telegram_goal_is_reported_in_its_private_chat_at_once() {
        struct Sent(std::sync::Mutex<Vec<(String, String)>>);
        #[async_trait::async_trait]
        impl ferryx_hub_engine::chat::router::Outbound for Sent {
            async fn send(
                &self,
                session: &ferryx_hub_engine::chat::session::SessionKey,
                text: &str,
            ) -> ferryx_hub_core::error::Result<()> {
                self.0
                    .lock()
                    .unwrap()
                    .push((session.storage_key(), text.to_owned()));
                Ok(())
            }
        }
        let fx = fixture().await;
        let address = ChannelAddress {
            provider: ChannelProvider::TELEGRAM,
            workspace_id: String::new(),
            account_id: String::new(),
            channel_id: "4242".into(),
            thread_id: String::new(),
            owner_principal: OWNER.into(),
        };
        let binding = bind_channel(&fx.pool, &fx.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let goal_id = fx
            .goal(fx.request(ChannelProvider::TELEGRAM, Some(binding.binding_id)))
            .await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::Completed,
            Some("the fetch cache is wired"),
        )
        .await;
        let sent = std::sync::Arc::new(Sent(std::sync::Mutex::new(Vec::new())));
        let reported = ferryx_hub_engine::chat::reply::with_transport(
            sent.clone(),
            report_settled(&fx.pool, &fx.rt, &goal_id),
        )
        .await
        .unwrap();
        assert!(reported);
        let session = session_of(ChannelProvider::TELEGRAM, "4242", "", OWNER);
        assert_eq!(
            (
                session.platform.as_str(),
                session.channel_id.as_str(),
                session.user_id.as_str()
            ),
            ("telegram", "4242", "4242")
        );
        let posted = sent.0.lock().unwrap().clone();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert_eq!(posted[0].0, session.storage_key());
        assert!(
            posted[0].1.starts_with("완료: Finish the fetch cache\n"),
            "{}",
            posted[0].1
        );
        let (platform, delivered): (String, Option<String>) =
            sqlx::query_as("SELECT platform, delivered_at FROM chat_outbox WHERE session_key = ?")
                .bind(session.storage_key())
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(platform, "telegram");
        assert!(
            delivered.is_some(),
            "posted at settle, not left for the retry"
        );
        assert_eq!(transcripts(&fx.pool).await, 0);
    }

    #[tokio::test]
    async fn a_running_goal_reports_nothing() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(&fx.pool, &goal_id, RunState::Running, Some("working")).await;
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 0);
    }

    #[tokio::test]
    async fn a_credential_line_never_reaches_the_report() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::Degraded,
            Some("the verifier failed\n-----BEGIN PRIVATE KEY-----\nabc123"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        let text = transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::Degraded)).await;
        assert!(text.contains("the verifier failed"), "{text}");
        assert!(!text.contains("BEGIN"), "{text}");
    }

    async fn slack_goal(fx: &Fixture) -> (String, String) {
        let address = ChannelAddress {
            provider: ChannelProvider::SLACK,
            workspace_id: "T1".into(),
            account_id: "B1".into(),
            channel_id: "C1".into(),
            thread_id: "111.222".into(),
            owner_principal: OWNER.into(),
        };
        let binding = bind_channel(&fx.pool, &fx.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let goal_id = fx
            .goal(fx.request(ChannelProvider::SLACK, Some(binding.binding_id)))
            .await;
        let session = session_of(ChannelProvider::SLACK, "C1", "111.222", OWNER).storage_key();
        (goal_id, session)
    }

    async fn outbox_texts(pool: &SqlitePool, session: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM chat_outbox WHERE session_key = ? ORDER BY id")
            .bind(session)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_report_has_five_parts_and_unmet_requirements_are_checks_not_run() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap();
        let text = transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::Completed)).await;
        for part in [
            "결과: wired",
            "바뀐 것:",
            "확인한 것: 없음",
            "확인하지 못한 것: ",
            "다음:",
        ] {
            assert!(text.contains(part), "{part} missing from {text}");
        }
    }

    #[tokio::test]
    async fn a_phone_goal_reports_in_the_app_transcript_and_raises_one_push_notice() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        let mut notices = fx.rt.reports().subscribe();
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        let mut mine = Vec::new();
        while let Ok(notice) = notices.try_recv() {
            if notice.goal_id == goal_id {
                mine.push(notice);
            }
        }
        assert_eq!(mine.len(), 1, "one notice, none on replay: {mine:?}");
        assert_eq!(mine[0].state, RunState::Completed);
        assert_eq!(transcripts(&fx.pool).await, 1);
    }

    /// A push forwarder started with a later hub generation hears that generation's reports; the
    /// forwarder of an ended generation hears none of them.
    #[tokio::test]
    async fn a_report_notice_reaches_only_its_own_generations_forwarder() {
        let fx = fixture().await;
        let ended = ferryx_hub_engine::supervisor::SupervisorRuntime::new();
        let current = ferryx_hub_engine::supervisor::SupervisorRuntime::new();
        let mut ended_notices = ended.reports().subscribe();
        let mut current_notices = current.reports().subscribe();
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        assert!(report_settled(&fx.pool, &current, &goal_id).await.unwrap());
        let notice =
            tokio::time::timeout(std::time::Duration::from_secs(5), current_notices.recv())
                .await
                .expect("the current generation's notice arrives")
                .expect("the channel is open");
        assert_eq!(
            (notice.goal_id.as_str(), notice.state),
            (goal_id.as_str(), RunState::Completed)
        );
        assert!(
            ended_notices.try_recv().is_err(),
            "the ended generation's forwarder heard nothing"
        );
    }

    /// With no generation running, a report is written through the fallback runtime, whose
    /// notices the daemon forwards for its whole life: the phone push is not lost.
    #[tokio::test]
    async fn a_report_written_between_generations_reaches_the_fallback_forwarder() {
        let _current = ferryx_hub_engine::supervisor::runtime::CURRENT_TESTS.lock().await;
        let fx = fixture().await;
        let mut forwarded = ferryx_hub_engine::supervisor::SupervisorRuntime::fallback()
            .reports()
            .subscribe();
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        let between = ferryx_hub_engine::supervisor::SupervisorRuntime::current();
        assert_eq!(
            between.id(),
            ferryx_hub_engine::supervisor::SupervisorRuntime::fallback().id()
        );
        assert!(report_settled(&fx.pool, &between, &goal_id).await.unwrap());
        let notice = loop {
            let notice = tokio::time::timeout(std::time::Duration::from_secs(5), forwarded.recv())
                .await
                .expect("the notice reaches the fallback forwarder")
                .expect("the channel is open");
            if notice.goal_id == goal_id {
                break notice;
            }
        };
        assert_eq!(notice.state, RunState::Completed);
    }

    #[tokio::test]
    async fn a_desktop_goal_raises_no_push_notice() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        let mut notices = fx.rt.reports().subscribe();
        settle(&fx.pool, &goal_id, RunState::Degraded, Some("failed")).await;
        report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap();
        while let Ok(notice) = notices.try_recv() {
            assert_ne!(notice.goal_id, goal_id);
        }
    }

    #[tokio::test]
    async fn each_settle_kind_of_a_slack_goal_is_queued_in_its_thread_once() {
        for (state, headline) in [
            (RunState::Completed, "완료: Finish the fetch cache"),
            (RunState::Degraded, "실패: Finish the fetch cache"),
        ] {
            let fx = fixture().await;
            let (goal_id, session) = slack_goal(&fx).await;
            settle(&fx.pool, &goal_id, state, Some("detail")).await;
            assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
            assert!(
                !report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap(),
                "replay after a restart"
            );
            let texts = outbox_texts(&fx.pool, &session).await;
            assert_eq!(texts.len(), 1, "{texts:?}");
            assert!(texts[0].starts_with(headline), "{}", texts[0]);
            assert_eq!(
                transcripts(&fx.pool).await,
                0,
                "the report goes to the thread, not the app"
            );
        }
    }

    #[tokio::test]
    async fn a_second_owner_hold_of_a_new_revision_is_a_new_report() {
        let fx = fixture().await;
        let (goal_id, session) = slack_goal(&fx).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::AwaitingOwner,
            Some("which project?"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        sqlx::query("UPDATE supervisor_goals SET revision = 3 WHERE goal_id = ?")
            .bind(&goal_id)
            .execute(&fx.pool)
            .await
            .unwrap();
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(outbox_texts(&fx.pool, &session).await.len(), 2);
    }

    #[cfg(feature = "hub-slack")]
    async fn uncertain_report(fx: &Fixture) -> (String, i64) {
        let (goal_id, session) = slack_goal(fx).await;
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap();
        let outbox: i64 = sqlx::query_scalar("SELECT id FROM chat_outbox WHERE session_key = ?")
            .bind(&session)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
        // Slack accepted the post, the hub died before it wrote the receipt.
        sqlx::query("UPDATE chat_outbox SET send_uncertain_at = ?, send_inflight = 0 WHERE id = ?")
            .bind(now_rfc3339())
            .bind(outbox)
            .execute(&fx.pool)
            .await
            .unwrap();
        (goal_id, outbox)
    }

    #[cfg(feature = "hub-slack")]
    fn posted(calls: &ferryx_hub_engine::chat::slack_web::mock::Calls) -> usize {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .count()
    }

    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn an_uncertain_report_found_in_the_thread_is_recorded_and_never_reposted() {
        let fx = fixture().await;
        let (_, outbox) = uncertain_report(&fx).await;
        let replies = serde_json::json!({"ok": true, "messages": [
            {"ts": "111.222", "text": "Finish the fetch cache"},
            {"ts": "111.333", "text": "완료: Finish the fetch cache\n결과: wired"}]});
        let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted(
            "B1",
            vec![("conversations.replies", vec![replies])],
        )
        .await;
        ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 1);
            assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 0);
        })
        .await;
        let (delivered, ts): (bool, Option<String>) = sqlx::query_as(
            "SELECT delivered_at IS NOT NULL, posted_ts FROM chat_outbox WHERE id = ?",
        )
        .bind(outbox)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
        assert_eq!((delivered, ts.as_deref()), (true, Some("111.333")));
        assert_eq!(
            posted(&calls),
            0,
            "reconciliation reads the thread and never posts"
        );
    }

    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn an_uncertain_report_missing_from_the_thread_stays_uncertain_and_is_not_reposted() {
        let fx = fixture().await;
        let (_, outbox) = uncertain_report(&fx).await;
        let replies = serde_json::json!({"ok": true, "messages": [{"ts": "111.222", "text": "Finish the fetch cache"}]});
        let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted(
            "B1",
            vec![("conversations.replies", vec![replies])],
        )
        .await;
        ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 0);
            let sent = ferryx_hub_engine::chat::reply::flush_stale(
                &fx.pool,
                chrono::Duration::zero(),
                chrono::Duration::days(1),
            )
            .await
            .unwrap();
            assert_eq!(sent, 0, "an uncertain row is excluded from the retry");
        })
        .await;
        let status = ferryx_hub_engine::control::report_status_reply(&fx.pool, outbox).await;
        assert_eq!(status["delivery"], "uncertain");
        assert_eq!(posted(&calls), 0);
    }

    const FIVE_PARTS: [&str; 5] = [
        "결과: which project?",
        "바뀐 것:",
        "확인한 것:",
        "확인하지 못한 것:",
        "다음:",
    ];

    #[tokio::test]
    async fn an_app_needs_owner_settle_posts_one_five_part_report_and_a_replay_adds_none() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::AwaitingOwner,
            Some("which project?"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        let text =
            transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::AwaitingOwner)).await;
        assert!(
            text.starts_with("확인 필요: Finish the fetch cache\n"),
            "{text}"
        );
        for part in FIVE_PARTS {
            assert!(text.contains(part), "{part} missing from {text}");
        }
        // The same settle called again, as after a restart, writes no second row.
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 1);
    }

    #[tokio::test]
    async fn a_phone_needs_owner_settle_posts_one_report_and_one_push_notice_and_a_replay_adds_none(
    ) {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        let mut notices = fx.rt.reports().subscribe();
        settle(
            &fx.pool,
            &goal_id,
            RunState::AwaitingOwner,
            Some("which project?"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        let text =
            transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::AwaitingOwner)).await;
        for part in FIVE_PARTS {
            assert!(text.contains(part), "{part} missing from {text}");
        }
        assert_eq!(transcripts(&fx.pool).await, 1);
        let mut mine = Vec::new();
        while let Ok(notice) = notices.try_recv() {
            if notice.goal_id == goal_id {
                mine.push(notice.state);
            }
        }
        assert_eq!(
            mine,
            vec![RunState::AwaitingOwner],
            "one push notice, none on replay"
        );
    }
