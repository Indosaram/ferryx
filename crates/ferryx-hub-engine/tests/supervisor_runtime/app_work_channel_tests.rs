use async_trait::async_trait;
use ferryx_hub_engine::error::Result as HubResult;
use ferryx_hub_engine::goals::contract::RequirementSpec;
use ferryx_hub_engine::lanes::signals::DoneSignal;
use ferryx_hub_engine::supervisor::admission::{
    self, ActorContext, AdmissionError, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use ferryx_hub_engine::supervisor::app_work::*;
use ferryx_hub_engine::supervisor::discovery;
use ferryx_hub_engine::supervisor::orchestration::PlanPart;
use ferryx_hub_engine::supervisor::panel_contract::{
    FleetSession, PendingPrompt, SessionControl, SessionRef,
};
use ferryx_hub_engine::supervisor::plan_parts::{self, PlanError};
use ferryx_hub_engine::supervisor::scope::ConversationScope;
use ferryx_hub_engine::supervisor::session_tools::FleetSource;
use ferryx_hub_engine::supervisor::session_tools::SessionTools;
use ferryx_hub_engine::supervisor::work_call::{
    WorkToolCall, WorkToolHandler, WorkToolRejection, WorkToolRequest, WorkerPreference,
};
use ferryx_hub_engine::supervisor::{bind_project_host, create_project, ensure_identity};
use ferryx_hub_engine::supervisor::{
    goal_of, handover, identity_of, ownership, questions, request, AdmitRequest, BoundSession,
    ChannelProvider, ExecutionKind, ExecutionTarget, SupervisorRuntime,
};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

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

const OWNER: &str = "desktop:owner";

const WORK: &str = "Create result.txt containing READY. Run the verifier.";

async fn owner_pool() -> SqlitePool {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    bind_project_host(
        &pool,
        &project.project_id,
        "host-a",
        "/home/owner/code/ferryx/.git",
    )
    .await
    .unwrap();
    pool
}

fn request(scope: ConversationScope, turn: Option<u64>, call: WorkToolCall) -> WorkToolRequest {
    WorkToolRequest {
        engine_corrects: false,
        request_id: "req".into(),
        scope,
        turn,
        call,
    }
}

fn app(turn: Option<u64>, call: WorkToolCall) -> WorkToolRequest {
    request(app_scope(), turn, call)
}

fn submit() -> WorkToolCall {
    WorkToolCall::Submit {
        title: "Write result.txt".into(),
        requirements: vec![
            "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
        ],
        worker: WorkerPreference::Any,
        project: None,
        cwd: None,
        checks: Vec::new(),
    }
}

/// Three projects on two hosts, so a rule that guesses shows up as a wrong goal.
async fn many_project_pool() -> SqlitePool {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    for (name, repo) in [
        ("ferryx", "github.com/example/ferryx"),
        ("other", "github.com/example/other"),
        ("pane", "github.com/example/pane"),
    ] {
        let project = create_project(&pool, &identity.supervisor_id, name, repo)
            .await
            .unwrap();
        bind_project_host(
            &pool,
            &project.project_id,
            "host-a",
            &format!("/home/owner/code/{name}/.git"),
        )
        .await
        .unwrap();
    }
    pool
}

fn correct(goal_id: &str, text: &str) -> WorkToolCall {
    WorkToolCall::Correct {
        goal_id: goal_id.into(),
        text: text.into(),
    }
}
