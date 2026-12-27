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
/// that chat's (adapter `telegram`, the chat as `channel_id`), and the owner answers it in the
/// chat, by its id plus an option also after later messages, or, as the newest post, by an option
/// alone. The goal is the chat's. A number in another chat, and one that picks no option, leave the
/// question open and the turn's submit the model's own.
#[tokio::test]
async fn a_telegram_question_is_the_chats_and_is_answered_there() {
    use ferryx_hub_engine::chat::session::SessionKey;
    let pool = many_project_pool().await;
    let runtime = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
    let say = |chat: &'static str, message_id: &'static str, text: String| {
        let (pool, runtime) = (pool.clone(), Arc::clone(&runtime));
        async move {
            let channel = ferryx_hub_engine::chat::telegram::owner_channel(chat);
            let tools = AppWorkTools::on(pool, Arc::clone(&runtime), channel.clone());
            let turn = AppTurnGuard::begin_on(runtime.turns(), channel.clone(), message_id, &text);
            let outcome = tools
                .handle(request(channel.scope(), Some(turn.token()), submit()))
                .await
                .unwrap();
            let reply = outcome["detail"].as_str().unwrap_or("Done.");
            let session = SessionKey::new("telegram", None::<String>, chat, None::<String>, chat);
            ferryx_hub_engine::chat::reply::store_posted(&tools.pool, &session, reply).await;
            outcome
        }
    };
    let status = |question_id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM supervisor_questions WHERE question_id = ?",
            )
            .bind(question_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let asked = say("4242", "m-1", "고쳐줘".into()).await;
    assert_eq!(asked["missing"], "project");
    let (question_id, adapter, chat): (String, String, String) = sqlx::query_as(
        "SELECT question_id, adapter, channel_id FROM supervisor_questions WHERE status = 'open'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((adapter.as_str(), chat.as_str()), ("telegram", "4242"));
    assert!(asked["detail"].as_str().unwrap().contains(&question_id));

    for (chat, message_id, text) in [
        ("99", "m-2", "2".to_owned()),
        ("99", "m-3", format!("{question_id} 2")),
        ("4242", "m-4", "99".to_owned()),
    ] {
        let own = say(chat, message_id, text).await;
        assert_eq!(own["outcome"], "needs_choice", "{message_id}: {own}");
        assert_eq!(status(question_id.clone()).await, "open", "{message_id}");
    }
    assert_eq!(goals(&pool).await, 0);

    // An option's own id answers the question of `m-4`; the question id then picks the older one.
    let option_id = projects(&pool).await[0].0.clone();
    let admitted = say("4242", "m-5", option_id).await;
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    assert_eq!(status(question_id.clone()).await, "open");
    let admitted = say("4242", "m-6", format!("{question_id} 2")).await;
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    assert_eq!(status(question_id).await, "answered");
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT source_message_id FROM supervisor_requests
          WHERE source_adapter = 'telegram' ORDER BY rowid",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(sources, ["telegram:4242:m-5", "telegram:4242:m-6"]);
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

async fn goals(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn projects(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT project_id, name FROM supervisor_projects ORDER BY name")
        .fetch_all(pool)
        .await
        .unwrap()
}
