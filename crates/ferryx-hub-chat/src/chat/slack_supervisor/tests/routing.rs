use super::*;

#[tokio::test]
async fn a_degraded_goal_reports_its_retry_status() {
    let (pool, _, _) = owner_pool().await;
    let config_detail = format!(
        "{}: no coding agent is installed",
        crate::supervisor::dispatcher::LAUNCH_FAILED_CONFIG
    );
    let config = thread_goal(
        &pool,
        "CRETRY",
        "9201.000001",
        RunState::Degraded,
        Some(&config_detail),
    )
    .await;
    thread_goal(
        &pool,
        "CRETRY",
        "9202.000001",
        RunState::Degraded,
        Some(crate::supervisor::dispatcher::LEGACY_WORKSPACE_LAUNCH_FAILURE),
    )
    .await;
    let other = thread_goal(
        &pool,
        "CRETRY",
        "9203.000001",
        RunState::Degraded,
        Some("VERIFIER_FAILED: r1"),
    )
    .await;
    let stalled = |root: &'static str| {
        let pool = pool.clone();
        async move {
            stalled_goal(
                &pool,
                OWNER,
                &[],
                crate::chat::slack::PROVIDER,
                Some(("CRETRY", root)),
            )
            .await
            .expect("degraded goal")
        }
    };
    set_retry_count(&pool, &config, 1).await;
    let shown = stalled("9201.000001").await;
    assert_eq!(
        (shown.detail.as_str(), shown.retry),
        (config_detail.as_str(), RetryStatus::Automatic)
    );
    set_retry_count(&pool, &config, crate::supervisor::AUTO_RETRY_LIMIT).await;
    assert_eq!(stalled("9201.000001").await.retry, RetryStatus::UsedUp);
    assert_eq!(
        stalled("9202.000001").await.retry,
        RetryStatus::Automatic,
        "no record yet"
    );
    let shown = stalled("9203.000001").await;
    assert_eq!(
        (shown.detail.as_str(), shown.retry),
        ("VERIFIER_FAILED: r1", RetryStatus::OwnerOnly)
    );
    // A goal the reply cites is found without any thread.
    let cited = goal_of(&pool, &other).await.unwrap().unwrap();
    assert_eq!(
        stalled_goal(&pool, OWNER, &[cited], crate::chat::slack::PROVIDER, None)
            .await
            .unwrap()
            .retry,
        RetryStatus::OwnerOnly
    );
    // Another owner's goals and an unbound thread report nothing.
    assert_eq!(
        stalled_goal(
            &pool,
            "slack:T1:USOMEONE",
            &[],
            crate::chat::slack::PROVIDER,
            Some(("CRETRY", "9203.000001"))
        )
        .await,
        None
    );
    assert_eq!(
        stalled_goal(
            &pool,
            OWNER,
            &[],
            crate::chat::slack::PROVIDER,
            Some(("CRETRY", "9999.000001"))
        )
        .await,
        None
    );

    // The rendered note carries the code; a non-claim body stays in front of it.
    let record = TurnRecord {
        stalled: Some(stalled("9203.000001").await),
        ..TurnRecord::default()
    };
    let shown = render_reply("Here is the status.", &record);
    assert!(shown.starts_with("Here is the status."), "{shown}");
    assert!(shown.contains("VERIFIER_FAILED"), "{shown}");
}

#[tokio::test]
async fn owner_threads_admit_no_one_else_and_new_threads_get_their_own_binding() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(true);
    let admitted = |payload: &Value, known: bool| admit(&config, payload, "UBOT", known).unwrap();
    // A foreign user's mention binds nothing.
    let foreign = admitted(&mention("UOTHER", "CLED2", "7911.000001", WORK), false);
    assert_eq!(route(&pool, &foreign).await, None);
    assert!(bindings(&pool).await.is_empty(), "a stranger binds nothing");
    // The owner's mention binds its thread only.
    let root = admitted(&mention("UOWNER", "CLED2", "7911.000002", WORK), false);
    assert!(route(&pool, &root).await.is_some());
    // A foreign reply, mentioned or not, in the owner's thread is not routed.
    let mut foreign_mention = thread_message(
        "UOTHER",
        "CLED2",
        "7911.000003",
        "7911.000002",
        "<@UBOT> do it",
    );
    foreign_mention["event"]["type"] = json!("app_mention");
    let foreign_reply = admitted(&foreign_mention, true);
    assert_eq!(route(&pool, &foreign_reply).await, None);
    let foreign_plain = admitted(
        &thread_message("UOTHER", "CLED2", "7911.000004", "7911.000002", "do it"),
        true,
    );
    assert_eq!(route(&pool, &foreign_plain).await, None);
    // A different thread gets its own binding without requiring an owner-led root.
    let other_thread = admitted(
        &thread_message("UOWNER", "CLED2", "7911.000006", "7911.000005", "more"),
        true,
    );
    assert!(route(&pool, &other_thread).await.is_some());
    // Even a thread whose root author is unknown is owned by the authenticated sender.
    let mut unknown_root = thread_message(
        "UOWNER",
        "CLED2",
        "7911.000008",
        "7911.000007",
        "<@UBOT> pick this up",
    );
    unknown_root["event"]["type"] = json!("app_mention");
    unknown_root["event"]
        .as_object_mut()
        .unwrap()
        .remove("parent_user_id");
    assert!(route(&pool, &admitted(&unknown_root, false))
        .await
        .is_some());
    assert_eq!(
        bindings(&pool).await,
        vec![
            ("CLED2".to_owned(), "7911.000002".to_owned()),
            ("CLED2".to_owned(), "7911.000005".to_owned()),
            ("CLED2".to_owned(), "7911.000007".to_owned()),
        ]
    );
}

#[tokio::test]
async fn on_an_upgraded_hub_an_owner_mention_is_the_supervisors_and_binds_its_thread() {
    let (pool, _, _) = owner_pool().await;
    // Legacy work on the hub (an omo import) once kept the owner on the legacy turn.
    crate::supervisor::cutover::note_import(&pool)
        .await
        .unwrap();
    let config = slack_config(false);
    let root = admit(
        &config,
        &mention("UOWNER", "CLED3", "7921.000001", WORK),
        "UBOT",
        false,
    )
    .unwrap();
    assert!(route(&pool, &root).await.is_some());
    assert_eq!(
        bindings(&pool).await,
        vec![("CLED3".to_owned(), "7921.000001".to_owned())]
    );
    assert_eq!(goals(&pool).await, 0);
}

#[tokio::test]
async fn a_slack_plan_infers_its_project_from_the_message_like_a_single_submit() {
    let (pool, _, _, _) = multi_project_pool().await;
    let tools = ChatWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let scope = ConversationScope {
        project_id: None,
        channel_key: "slack:T1:UBOT:D10:".into(),
    };
    let guard = slack_turn(
        &scope,
        ActorContext {
            principal: OWNER.into(),
            source_adapter: crate::chat::slack::PROVIDER,
            source_message_id: "D10/2.1".into(),
            source_body: "Create result.txt containing READY in ferryx.".into(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        },
        None,
    );
    let submitted = tools
        .handle(WorkToolRequest {
            engine_corrects: false,
            request_id: "req-plan".into(),
            scope,
            turn: Some(guard.token()),
            call: WorkToolCall::SubmitPlan {
                title: "Write result.txt".into(),
                requirements: vec![
                    "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                ],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
                parts: vec![json!({
                    "key": "write",
                    "title": "Write result.txt",
                    "requirements": [
                        "result.txt contains READY | check: command [\"cargo\",\"test\"]"
                    ],
                })],
            },
        })
        .await
        .unwrap();
    assert_eq!(submitted["outcome"], "admitted", "{submitted}");
}
