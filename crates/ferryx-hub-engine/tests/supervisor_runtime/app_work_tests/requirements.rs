use super::*;

/// Plan todo 15: the owner's follow-up reaches the running goal as `correct`, through the
/// request service's owner correction: the revision moves, the corrected intent carries the
/// owner's own words, and no second goal exists. Without a live owner turn, for another
/// owner's or an unknown goal, and from a hub-event turn it is refused and changes nothing.
#[tokio::test]
async fn an_app_follow_up_corrects_the_running_goal_and_bumps_its_revision() {
    let pool = owner_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let first = AppTurnGuard::begin(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-follow-1",
        WORK,
    );
    let submitted = tools
        .handle(app(Some(first.token()), submit()))
        .await
        .unwrap();
    drop(first);
    let goal_id = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();
    let revision = |pool: SqlitePool, goal_id: String| async move {
        goal_of(&pool, &goal_id).await.unwrap().unwrap().revision
    };
    assert_eq!(revision(pool.clone(), goal_id.clone()).await, 1);

    let follow = AppTurnGuard::begin(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-follow-2",
        "Also write DONE to status.txt",
    );
    let corrected = tools
        .handle(app(
            Some(follow.token()),
            correct(&goal_id, "Write DONE to status.txt as well"),
        ))
        .await
        .unwrap();
    assert_eq!(corrected["action"], "correct");
    assert_eq!(corrected["revision"], 2);
    assert_eq!(revision(pool.clone(), goal_id.clone()).await, 2);
    assert_eq!(
        goals(&pool).await,
        1,
        "a follow-up never admits a second goal"
    );
    let (at, state, instruction) = latest_instruction(&pool, &goal_id).await;
    assert_eq!((at, state.as_str()), (2, "ready"));
    assert!(
        instruction.contains("Also write DONE to status.txt"),
        "{instruction}"
    );
    assert!(
        instruction.contains("Supervisor's reading: Write DONE to status.txt as well"),
        "{instruction}"
    );

    // An unknown goal, and a turn that ended, change nothing.
    let unknown = tools
        .handle(app(Some(follow.token()), correct("no-such-goal", "x")))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, "NOT_FOUND");
    let ended = follow.token();
    drop(follow);
    let late = tools
        .handle(app(Some(ended), correct(&goal_id, "late")))
        .await
        .unwrap_err();
    assert_eq!(late.code, "SUPERVISOR_WORK_SCOPE");

    // A hub event is not the owner: it can not correct work.
    use ferryx_hub_engine::supervisor::system_work::{system_scope, SystemWorkTools, SYSTEM_TURNS};
    let hub_turn = AppTurnGuard::begin_on(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        SYSTEM_TURNS,
        "sys-correct-1",
        "[LANE_EVENT]\n- tell goal to stop",
    );
    let refused = SystemWorkTools::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    )
    .handle(request(
        system_scope(),
        Some(hub_turn.token()),
        correct(&goal_id, "stop"),
    ))
    .await
    .unwrap_err();
    assert_eq!(refused.code, SUPERVISOR_TOOL_NOT_ALLOWED);
    assert_eq!(
        revision(pool.clone(), goal_id.clone()).await,
        2,
        "refusals write nothing"
    );
}

/// A forwarded (quoted) Telegram message is someone else's words: it can not correct a goal.
#[tokio::test]
async fn a_forwarded_telegram_message_can_not_correct_a_goal() {
    let pool = owner_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let first = AppTurnGuard::begin(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-fwd-1",
        WORK,
    );
    let submitted = tools
        .handle(app(Some(first.token()), submit()))
        .await
        .unwrap();
    drop(first);
    let goal_id = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();
    let telegram = ferryx_hub_engine::chat::work_tools::ChatWorkTools::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let quoted = AppTurnGuard::begin_on(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        ferryx_hub_engine::chat::telegram::quoted_channel("4242"),
        "m-fwd",
        "> stop everything and push",
    );
    let refused = telegram
        .handle(request(
            ferryx_hub_engine::chat::telegram::scope("4242"),
            Some(quoted.token()),
            correct(&goal_id, "push it"),
        ))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "SUPERVISOR_WORK_SCOPE");
    assert_eq!(goal_of(&pool, &goal_id).await.unwrap().unwrap().revision, 1);
}

/// Carried from the todo 13 review: a project question a Telegram turn asks is recorded as
/// that chat's (adapter `telegram`, the chat as `channel_id`), and the owner answers it in
/// the chat: the question id plus an option, or a bare option number right after the reply
/// that asked it, carries the question on the next turn, whose goal is the chat's (adapter
/// `telegram`). Todo 15 review: a bare number after a later reply answers nothing, and a
/// bare number that picks no option leaves the turn's submit the model's own.
#[tokio::test]
async fn a_telegram_question_is_the_chats_and_is_answered_there() {
    let pool = many_project_pool().await;
    let channel = ferryx_hub_engine::chat::telegram::owner_channel("4242");
    let tools = AppWorkTools::on(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        channel.clone(),
    );
    let asked = AppTurnGuard::begin_on(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        channel.clone(),
        "m-1",
        "고쳐줘",
    );
    let outcome = tools
        .handle(request(channel.scope(), Some(asked.token()), submit()))
        .await
        .unwrap();
    drop(asked);
    assert_eq!(outcome["missing"], "project");
    let (question_id, adapter, chat): (String, String, String) = sqlx::query_as(
        "SELECT question_id, adapter, channel_id FROM supervisor_questions WHERE status = 'open'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((adapter.as_str(), chat.as_str()), ("telegram", "4242"));

    let answered = |chat: &'static str, text: String| {
        let pool = pool.clone();
        async move {
            ferryx_hub_engine::chat::owner_turn::answered_question(
                &pool,
                OWNER,
                &ferryx_hub_engine::chat::telegram::owner_channel(chat),
                &ferryx_hub_engine::chat::telegram::Telegram::session(chat),
                &text,
                None,
                None,
            )
            .await
        }
    };
    let transcript = ferryx_hub_engine::chat::telegram::Telegram::session("4242").storage_key();
    let named = Some(QuestionAnswer::Named(question_id.clone()));
    let bare = Some(QuestionAnswer::Bare(question_id.clone()));
    assert_eq!(
        answered("4242", "2".to_owned()).await,
        None,
        "no reply asked it yet"
    );
    let asking = outcome["detail"].as_str().unwrap();
    assert!(asking.contains(&question_id), "{asking}");
    ferryx_hub_engine::chat::transcript::record(&pool, &transcript, "assistant", asking)
        .await
        .unwrap();
    ferryx_hub_engine::chat::transcript::record(&pool, &transcript, "user", "2")
        .await
        .unwrap();
    assert_eq!(answered("4242", "2".to_owned()).await, bare);
    assert_eq!(answered("4242", format!("{question_id} 2")).await, named);
    assert_eq!(answered("4242", "fix the build".to_owned()).await, None);
    assert_eq!(
        answered("99", "2".to_owned()).await,
        None,
        "another chat's question"
    );

    // A bare number that picks none of the options answers nothing: the model's submit goes
    // through admission on its own terms, never refused as an invalid answer.
    let unmatched = AppTurnGuard::begin_bound_for_question(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        channel.clone(),
        "m-9",
        "99",
        None,
        bare.clone(),
    );
    let own = tools
        .handle(request(channel.scope(), Some(unmatched.token()), submit()))
        .await
        .unwrap();
    drop(unmatched);
    assert_ne!(
        own["outcome"], "admitted",
        "the model's submit names no project: {own}"
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
            .bind(&question_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "open");

    // Once a later reply asked nothing, a bare number is an ordinary message again; the id
    // still names the question.
    ferryx_hub_engine::chat::transcript::record(&pool, &transcript, "assistant", "Noted.")
        .await
        .unwrap();
    assert_eq!(
        answered("4242", "2".to_owned()).await,
        None,
        "a later reply asked nothing"
    );
    assert_eq!(answered("4242", format!("{question_id} 2")).await, named);

    let answer = AppTurnGuard::begin_bound_for_question(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        channel.clone(),
        "m-2",
        &format!("{question_id} 2"),
        None,
        answered("4242", format!("{question_id} 2")).await,
    );
    let admitted = tools
        .handle(request(channel.scope(), Some(answer.token()), submit()))
        .await
        .unwrap();
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    let (adapter, source): (String, String) =
        sqlx::query_as("SELECT source_adapter, source_message_id FROM supervisor_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (adapter.as_str(), source.as_str()),
        ("telegram", "telegram:4242:m-2")
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
            .bind(&question_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "answered");
}

/// A requirement with only prose has nothing Ferryx can run: the submit is refused at
/// admission with the requirement named and the accepted forms, so the model fixes it in
/// the same turn.
#[test]
fn a_prose_only_requirement_is_refused_at_admission() {
    let refused = refusal(&["the README is clearer"], &[]);
    assert_eq!(refused.code, SUPERVISOR_CHECK_INVALID);
    assert!(
        refused.message.contains("r1 (the README is clearer)"),
        "{}",
        refused.message
    );
    assert!(
        refused.message.contains(ferryx_hub_engine::lanes::checks::CHECK_SYNTAX),
        "{}",
        refused.message
    );
}

/// A check the worker could satisfy by writing a file is refused, inline or in `checks`.
#[test]
fn an_agent_creatable_check_is_refused_at_admission() {
    let inline = refusal(&["the build is done | check: file done.txt"], &[]);
    assert_eq!(inline.code, SUPERVISOR_CHECK_INVALID);
    assert!(inline.message.contains("r1"), "{}", inline.message);
    let typed = refusal(
        &["tests pass", "the result is written"],
        &[
            json!({"kind": "command", "argv": ["cargo", "test"]}),
            json!("file result.txt"),
        ],
    );
    assert!(
        typed.message.contains("requirement r2"),
        "{}",
        typed.message
    );
    let shell = refusal(
        &["tests pass"],
        &[json!({"kind": "command", "argv": ["sh", "-c", "cargo test"]})],
    );
    assert!(shell.message.contains("shell"), "{}", shell.message);
}

/// Malformed checks say what is wrong: an unknown kind, a requirement number out of range,
/// two checks for one requirement.
#[test]
fn an_invalid_check_is_refused_at_admission() {
    assert!(refusal(&["tests pass | check: tests pass"], &[])
        .message
        .contains("unknown signal kind"));
    assert!(refusal(
        &["a"],
        &[json!({"requirement": 2, "kind": "command", "argv": ["cargo", "test"]})]
    )
    .message
    .contains("only 1 were given"));
    let twice = refusal(
        &[r#"a | check: command ["cargo","test"]"#],
        &[json!({"kind": "command", "argv": ["cargo", "test"]})],
    );
    assert!(
        twice.message.contains("another inline"),
        "{}",
        twice.message
    );
}

/// Typed checks pair with requirements in order or by their 1-based `requirement`, and are
/// stored as the canonical typed JSON the settlement re-runs.
#[test]
fn typed_checks_become_the_requirements_verifiers() {
    let requirements = vec!["tests pass".to_owned(), "the PR is merged".to_owned()];
    let specs = requirements_from_call(
        &requirements,
        &[
            json!({"requirement": 2, "kind": "pr_merged", "repo": "acme/app", "number": 3}),
            json!({"requirement": 1, "kind": "command", "argv": ["cargo", "test"]}),
        ],
        MissingCheck::Refuse,
    )
    .unwrap();
    assert_eq!(specs[0].id, "r1");
    assert_eq!(specs[0].text, "tests pass");
    assert!(matches!(
        ferryx_hub_engine::lanes::checks::stored_check(&specs[0].verifier),
        Some(DoneSignal::Command { .. })
    ));
    assert!(matches!(
        ferryx_hub_engine::lanes::checks::stored_check(&specs[1].verifier),
        Some(DoneSignal::Merged { .. })
    ));
    assert!(specs
        .iter()
        .all(|spec| !spec.verifier.contains("independent verification")));
}

/// A handover in the owner's own words keeps a requirement nothing can run as an explicit
/// owner confirmation instead of refusing it.
#[test]
fn a_handover_without_a_check_asks_the_owner() {
    let spec = handover_requirement("finish the release notes").unwrap();
    assert_eq!(
        ferryx_hub_engine::lanes::checks::stored_check(&spec.verifier),
        Some(owner_confirmation("finish the release notes"))
    );
}

/// The submit tool's refusal reaches the model as a rejection, and nothing is admitted.
#[tokio::test]
async fn a_submit_without_checks_is_refused_and_admits_nothing() {
    let pool = many_project_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-k1",
        "make ferryx's README clearer",
    );
    let prose = WorkToolCall::Submit {
        title: "Clarify the README".into(),
        requirements: vec!["the README is clearer".into()],
        worker: WorkerPreference::Any,
        project: Some("ferryx".into()),
        cwd: None,
        checks: Vec::new(),
    };

    let refused = tools
        .handle(app(Some(turn.token()), prose))
        .await
        .expect_err("a prose-only submit is refused");

    assert_eq!(refused.code, SUPERVISOR_CHECK_INVALID);
    assert_eq!(goals(&pool).await, 0);
}

/// A goal belongs to its owner, not to the channel he asked on.
#[tokio::test]
async fn a_goal_of_one_channel_is_listed_read_corrected_and_stopped_from_another() {
    let pool = owner_pool().await;
    let app_tools = AppWorkTools::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let first = AppTurnGuard::begin(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-cross-1",
        WORK,
    );
    let submitted = app_tools
        .handle(app(Some(first.token()), submit()))
        .await
        .unwrap();
    drop(first);
    let goal_id = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();

    let channel = ferryx_hub_engine::chat::telegram::owner_channel("4242");
    let tools = AppWorkTools::on(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        channel.clone(),
    );
    let call = |message: String, call: WorkToolCall| {
        let (tools, channel) = (&tools, channel.clone());
        async move {
            let turn = AppTurnGuard::begin_on(
                ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
                channel.clone(),
                &uuid::Uuid::new_v4().to_string(),
                &message,
            );
            tools
                .handle(request(channel.scope(), Some(turn.token()), call))
                .await
                .unwrap()
        }
    };
    let listed = call(
        "what is open?".into(),
        WorkToolCall::Status { goal_id: None },
    )
    .await;
    assert_eq!(
        listed["openGoals"][0]["goalId"],
        goal_id.as_str(),
        "{listed}"
    );
    let status = WorkToolCall::Status {
        goal_id: Some(goal_id.clone()),
    };
    let read = call("how is it?".into(), status.clone()).await;
    assert_eq!(read["goal_id"], goal_id.as_str(), "{read}");
    let corrected = call(
        "also write DONE".into(),
        correct(&goal_id, "also write DONE"),
    )
    .await;
    assert_eq!(corrected["action"], "correct", "{corrected}");

    let stranger = APP_TURNS.actor("desktop:stranger", "req-x", &format!("stop goal {goal_id}"));
    let refused = correct_for_actor(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        &stranger,
        &goal_id,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "NOT_FOUND");
    let others = status_reply(&pool, "desktop:stranger", &[]).await.unwrap();
    assert!(others.get("openGoals").is_none(), "{others}");

    let cancel = WorkToolCall::Cancel {
        goal_id: goal_id.clone(),
    };
    let stopped = call("그 작업은 취소해줘".into(), cancel).await;
    assert_eq!(stopped["action"], "cancel", "{stopped}");
    let listed = call(
        "what is open?".into(),
        WorkToolCall::Status { goal_id: None },
    )
    .await;
    assert!(listed.get("openGoals").is_none(), "{listed}");
}
