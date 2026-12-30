use super::*;

/// The model, not the hub, recommends an option: a question asks with none, a valid
/// recommendation marks its option and shows the reason, and a bad index, a multi-line
/// reason or another owner's question is refused.
#[tokio::test]
async fn only_the_models_validated_recommendation_marks_a_question_option() {
    use crate::supervisor::questions::{
        ask, recommend, QuestionDraft, QuestionOption, RecommendError,
    };
    let (pool, supervisor_id, _, _) = multi_project_pool().await;
    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: crate::chat::slack::PROVIDER,
        source_message_id: "slack:D9/1".into(),
        source_body: WORK.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let draft = QuestionDraft {
        work: crate::supervisor::app_work::submit_from_call(
            "t",
            &[],
            &[],
            WorkerPreference::Any,
            &actor,
        )
        .unwrap(),
        supervisor_id,
        owner_principal: OWNER.into(),
        adapter: crate::chat::slack::PROVIDER,
        conversation_id: "slack:T1:UBOT:D9:".into(),
        channel_id: "D9".into(),
        thread_id: "".into(),
        missing: "project".into(),
        parts: Vec::new(),
        asked_by: None,
        follows: None,
    };
    let options = [
        QuestionOption {
            id: "p1".into(),
            name: "ferryx".into(),
            path: None,
        },
        QuestionOption {
            id: "p2".into(),
            name: "site".into(),
            path: None,
        },
    ];
    let (question, asked) = ask(&pool, &draft, &options).await.unwrap();
    assert!(!asked.contains("(recommended)"), "{asked}");
    for (option, reason) in [(0, "fine"), (3, "fine"), (2, ""), (2, "two\nlines")] {
        let refused = recommend(&pool, OWNER, &question, option, reason)
            .await
            .unwrap_err();
        assert!(
            matches!(
                refused,
                RecommendError::OptionOutOfRange { options: 2 } | RecommendError::Reason
            ),
            "{option} {reason:?}: {refused:?}"
        );
    }
    assert_eq!(
        recommend(&pool, "someone-else", &question, 2, "fine")
            .await
            .unwrap_err(),
        RecommendError::NotFound
    );
    let (shown, now) = recommend(&pool, OWNER, &question, 2, "it has the failing test")
        .await
        .unwrap();
    assert_eq!(shown, asked);
    assert!(now.contains("2. site (recommended)"), "{now}");
    assert!(!now.contains("1. ferryx (recommended)"), "{now}");
    assert!(now.contains("it has the failing test"), "{now}");
    let stored: (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT recommended_index, recommendation_reason FROM supervisor_questions WHERE question_id = ?",
    )
    .bind(&question)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (Some(2), Some("it has the failing test".to_owned()))
    );
    // A reply that already carries the question shows the recommendation instead.
    let mut outcomes = vec![SubmitOutcome::NeedsChoice {
        missing: "project".into(),
        detail: asked.clone(),
    }];
    assert!(crate::supervisor::questions::show_recommendation(
        &mut outcomes,
        &shown,
        &now
    ));
    assert!(matches!(&outcomes[0], SubmitOutcome::NeedsChoice { detail, .. } if detail == &now));
}

/// Plan todo 15: the owner's follow-up in a Slack thread corrects the running goal through
/// the same request service as the app (`correct_goal`): the revision moves, the record
/// names the correction, and the reply says where it went instead of claiming nothing ran.
#[tokio::test]
async fn a_slack_follow_up_corrects_the_running_goal() {
    let (pool, _, _) = owner_pool().await;
    let tools = ChatWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let scope = ConversationScope {
        project_id: None,
        channel_key: "slack:T1:UBOT:D16:".into(),
    };
    let actor = |id: &str, body: &str| ActorContext {
        principal: OWNER.into(),
        source_adapter: crate::chat::slack::PROVIDER,
        source_message_id: id.into(),
        source_body: body.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let first = slack_turn(&scope, actor("D16/1.1", WORK), None);
    let submitted = tools
        .handle(WorkToolRequest {
            engine_corrects: false,
            request_id: "req-w".into(),
            scope: scope.clone(),
            turn: Some(first.token()),
            call: WorkToolCall::Submit {
                title: "Write result.txt".into(),
                requirements: vec![
                    "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                ],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
            },
        })
        .await
        .unwrap();
    drop(first);
    let goal_id = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();
    let follow = slack_turn(&scope, actor("D16/1.2", "Use DONE instead of READY"), None);
    let corrected = tools
        .handle(WorkToolRequest {
            engine_corrects: false,
            request_id: "req-c".into(),
            scope: scope.clone(),
            turn: Some(follow.token()),
            call: WorkToolCall::Correct {
                goal_id: goal_id.clone(),
                text: "Use DONE instead of READY".into(),
            },
        })
        .await
        .unwrap();
    assert_eq!(corrected["revision"], 2);
    let record = follow.record();
    assert_eq!(record.corrected, vec![(goal_id.clone(), 2)]);
    assert_eq!(goals(&pool).await, 1);
    let shown = render_reply("Passed it on.", &record);
    assert!(shown.starts_with("Passed it on."), "{shown}");
    assert!(
        shown.contains(&format!(
            "Sent to goal {goal_id} as a correction (revision 2)."
        )),
        "{shown}"
    );
    assert!(!shown.contains(NO_GOAL_NOTICE), "{shown}");
    drop(follow);

    // A refused correction reached no goal: the record keeps its code, so the reply shows
    // the refusal instead of the model's claim alone.
    let refused_turn = slack_turn(&scope, actor("D16/1.3", "Also log it"), None);
    let refused = tools
        .handle(WorkToolRequest {
            engine_corrects: false,
            request_id: "req-n".into(),
            scope: scope.clone(),
            turn: Some(refused_turn.token()),
            call: WorkToolCall::Correct {
                goal_id: "goal-missing".into(),
                text: "Also log it".into(),
            },
        })
        .await
        .unwrap_err();
    let record = refused_turn.record();
    assert_eq!(record.rejected, vec![refused.code.clone()]);
    assert!(record.corrected.is_empty());
    let shown = render_reply("Sent it to the running work.", &record);
    assert!(
        shown.contains(&format!("refused ({})", refused.code)),
        "{shown}"
    );
    assert_eq!(goal_of(&pool, &goal_id).await.unwrap().unwrap().revision, 2);
}

fn slack_actor(id: &str, body: &str) -> ActorContext {
    ActorContext {
        principal: OWNER.into(),
        source_adapter: crate::chat::slack::PROVIDER,
        source_message_id: id.into(),
        source_body: body.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    }
}

/// The message and the thread of the question [`ask_for_project`] asks.
const QUESTION_TS: &str = "9.2";
const QUESTION_THREAD: &str = "9.1";

/// Asks which project "Write done.txt" belongs to, with `project_id` as option 1.
async fn ask_for_project(
    pool: &SqlitePool,
    supervisor_id: String,
    project_id: String,
    scope: &ConversationScope,
) -> String {
    use crate::chat::session::SessionKey;
    use crate::supervisor::questions::{ask, QuestionDraft, QuestionOption};
    let requirements = ["done.txt contains DONE | check: command [\"cargo\",\"test\"]".to_owned()];
    let draft = QuestionDraft {
        work: crate::supervisor::app_work::submit_from_call(
            "Write done.txt",
            &requirements,
            &[],
            WorkerPreference::Any,
            &slack_actor("D17/9.1", WORK),
        )
        .unwrap(),
        supervisor_id,
        owner_principal: OWNER.into(),
        adapter: crate::chat::slack::PROVIDER,
        conversation_id: scope.key(),
        channel_id: "D17".into(),
        thread_id: QUESTION_THREAD.into(),
        missing: "project".into(),
        parts: Vec::new(),
        asked_by: None,
        follows: None,
    };
    let options = [QuestionOption {
        id: project_id,
        name: "ferryx".into(),
        path: None,
    }];
    let (question_id, shown) = ask(pool, &draft, &options).await.unwrap();
    let thread = Some(QUESTION_THREAD);
    let session = SessionKey::new("slack", Some("T1"), "D17", thread, "UOWNER");
    crate::chat::reply::store_posted(pool, &session, &shown).await;
    let asked = std::slice::from_ref(&question_id);
    crate::chat::posts::store_shown(pool, "slack", "D17", thread, QUESTION_TS, asked).await;
    question_id
}

async fn question_status(pool: &SqlitePool, question_id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
        .bind(question_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn work_call(scope: &ConversationScope, turn: u64, call: WorkToolCall) -> WorkToolRequest {
    WorkToolRequest {
        engine_corrects: false,
        request_id: "req-w".into(),
        scope: scope.clone(),
        turn: Some(turn),
        call,
    }
}

fn submit_result() -> WorkToolCall {
    WorkToolCall::Submit {
        title: "Write result.txt".into(),
        requirements: vec![
            "result.txt contains READY | check: command [\"cargo\",\"test\"]".to_owned(),
        ],
        worker: WorkerPreference::Any,
        project: None,
        cwd: None,
        checks: Vec::new(),
    }
}

/// A run cut off after it marked a question answered, whose next run calls `correct` first. A
/// message that did not reply to the question goes to the running goal, and the work the question
/// held is not admitted on top of it. A reply to the question, or in its thread, starts that work
/// as the first run would have.
#[tokio::test]
async fn a_cut_off_slack_answer_that_corrects_first_is_finished_only_for_a_reply() {
    for (reference, starts) in [
        (None, false),
        (Some("8.1"), false),
        (Some(QUESTION_TS), true),
        (Some(QUESTION_THREAD), true),
    ] {
        let (pool, supervisor_id, project_id) = owner_pool().await;
        let tools = ChatWorkTools::new(
            pool.clone(),
            crate::supervisor::SupervisorRuntime::of_test_thread(),
        );
        let scope = ConversationScope {
            project_id: None,
            channel_key: "slack:T1:UBOT:D17:cut".into(),
        };
        let first = slack_turn(&scope, slack_actor("D17/1.1", WORK), None);
        let submitted = tools
            .handle(work_call(&scope, first.token(), submit_result()))
            .await
            .unwrap();
        drop(first);
        let goal_id = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();

        let question_id = ask_for_project(&pool, supervisor_id, project_id, &scope).await;
        let answer = slack_actor("D17/1.2", "1");
        crate::supervisor::questions::answer_question(&pool, &answer, &question_id, "1")
            .await
            .unwrap()
            .expect("option 1 answers the question");

        let again = slack_turn(&scope, answer, reference.map(str::to_owned));
        let correct = WorkToolCall::Correct {
            goal_id: goal_id.clone(),
            text: "Take option 1".into(),
        };
        let reply = tools
            .handle(work_call(&scope, again.token(), correct))
            .await
            .unwrap();
        // A later call of the turn changes nothing.
        let status = WorkToolCall::Status { goal_id: None };
        tools
            .handle(work_call(&scope, again.token(), status))
            .await
            .unwrap();
        tools.finish_turn(&scope, again.token()).await;
        let revision = goal_of(&pool, &goal_id).await.unwrap().unwrap().revision;
        let status = question_status(&pool, &question_id).await;
        if starts {
            assert_eq!(reply["outcome"], "admitted", "{reference:?}: {reply}");
            assert_eq!(again.record().outcomes.len(), 1);
            assert_eq!(goals(&pool).await, 2);
            assert_eq!((revision, status.as_str()), (1, "answered"));
        } else {
            assert_eq!(reply["revision"], 2, "{reference:?}: {reply}");
            assert!(again.record().outcomes.is_empty());
            assert_eq!(goals(&pool).await, 1);
            assert_eq!((revision, status.as_str()), (2, "superseded"));
        }
    }
}

/// A Slack turn stopped before its answer is recorded, while its tool call runs on, starts no goal
/// and leaves its question open, for a reply, a message in the thread and a bare number.
#[tokio::test]
async fn a_stop_before_a_slack_answer_is_recorded_starts_no_goal() {
    for reference in [Some(QUESTION_TS), Some(QUESTION_THREAD), None] {
        let (pool, supervisor_id, project_id) = owner_pool().await;
        let tools = ChatWorkTools::new(
            pool.clone(),
            crate::supervisor::SupervisorRuntime::of_test_thread(),
        );
        let scope = ConversationScope {
            project_id: None,
            channel_key: format!("slack:T1:UBOT:D17:{QUESTION_THREAD}"),
        };
        let question_id = ask_for_project(&pool, supervisor_id, project_id, &scope).await;
        let reference = reference.map(str::to_owned);
        let turn = slack_turn(&scope, slack_actor("D17/4.1", "1"), reference.clone());
        let generation = turn.token();
        // The turn is gone by the time the call's first write to the question returns.
        let mut stopped = Some(turn);
        {
            let mut conn = pool.acquire().await.unwrap();
            let mut handle = conn.lock_handle().await.unwrap();
            handle.set_update_hook(move |change| {
                if change.table == "supervisor_questions" {
                    drop(stopped.take());
                }
            });
        }
        let refused = tools
            .handle(work_call(&scope, generation, submit_result()))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_WORK_STALE", "{reference:?}");
        assert_eq!(goals(&pool).await, 0);
        assert_eq!(question_status(&pool, &question_id).await, "open");

        let next = slack_turn(
            &scope,
            slack_actor("D17/4.2", "1"),
            Some(QUESTION_TS.to_owned()),
        );
        let admitted = tools
            .handle(work_call(&scope, next.token(), submit_result()))
            .await
            .unwrap();
        assert_eq!(admitted["outcome"], "admitted", "{admitted}");
        assert_eq!(goals(&pool).await, 1);
    }
}

/// The owner's message a profile routes to a lane pane keeps that routing, and it gets a
/// read receipt, an obligation and an answer in its thread.
#[tokio::test]
async fn an_owner_message_routed_to_a_lane_is_acknowledged_and_answered() {
    let (pool, _, _) = owner_pool().await;
    let frame = json!({"payload": {"team_id": "T1", "event": {
        "type": "message", "team": "T1", "user": "UOWNER", "channel": "CLANE",
        "ts": "7941.000001", "text": "run the tests"}}});
    let inbound = |user: &str| super::super::router::Inbound {
        platform: "slack".into(),
        guild_id: None,
        channel_id: "CLANE".into(),
        thread_id: None,
        user_id: user.into(),
        text: "run the tests".into(),
        parent_chat_id: None,
        reply_to_message_id: None,
        event_id: None,
    };
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let (stranger, failed) = with_test_api(base, "xoxb-test".into(), async {
        let stranger = begin_lane_message(&pool, &frame, &inbound("UOTHER"), "lane-1").await;
        let lane = begin_lane_message(&pool, &frame, &inbound("UOWNER"), "lane-1")
            .await
            .expect("the owner's lane message");
        assert_eq!(
            unanswered(&pool).await,
            1,
            "an obligation is open while it is routed"
        );
        finish_lane_message(&lane, Some("pane gone")).await;
        (stranger.is_none(), unanswered(&pool).await)
    })
    .await;
    assert!(stranger, "another author gets nothing");
    assert_eq!(failed, 1, "a message that reached no pane is not answered");
    let replies = posted(&calls);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["thread_ts"], "7941.000001");
    assert!(
        replies[0]["text"].as_str().unwrap().contains("pane gone"),
        "{replies:?}"
    );
    let reactions: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "reactions.add")
        .filter_map(|(_, body)| body["name"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(reactions, ["eyes", "x"]);

    // An upgraded hub (legacy history) acknowledges the owner's lane message the same way.
    crate::supervisor::cutover::note_import(&pool)
        .await
        .unwrap();
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    let upgraded = with_test_api(base, "xoxb-test".into(), async {
        begin_lane_message(&pool, &frame, &inbound("UOWNER"), "lane-1").await
    })
    .await;
    assert!(
        upgraded.is_some(),
        "the owner's lane message is still acknowledged"
    );
}
