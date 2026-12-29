use super::*;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::owner_turn::Conversation;
use crate::chat::owner_reply::{claims_acceptance, render_reply, stalled_goal, NO_GOAL_NOTICE};
use crate::chat::work_tools::ChatWorkTools;
use crate::supervisor::admission::{ActorContext, OwnerChoices, SubmitOutcome};
use crate::supervisor::app_work::{
    AppTurnGuard, OwnerChannel, RetryStatus, TurnOrigin, TurnRecord,
};
use crate::supervisor::work_call::{WorkToolCall, WorkToolHandler, WorkToolRequest};
use crate::supervisor::{goal_of, RunState};

use crate::chat::owner_turn::{ENGINE_UNAVAILABLE_NOTICE, TEST_CONVERSATION};
use crate::chat::slack::with_test_api;
use crate::chat::slack_turn::{admit, handle, AllowBots};
use crate::chat::slack_web::mock::{serve_scripted, Calls};
use crate::lanes::state::{insert_lane, transition as transition_lane, LaneStatus};
use crate::supervisor::work_call::WorkerPreference;
use crate::supervisor::{
    bind_channel, bind_project_host, create_project, ensure_identity, ChannelAddress,
};

/// Registers the turn of `actor`'s message in the Slack conversation `scope`, as the adapter
/// does.
fn slack_turn(
    scope: &ConversationScope,
    actor: ActorContext,
    reference: Option<String>,
) -> AppTurnGuard {
    let part = |index| scope.channel_key.split(':').nth(index).unwrap_or_default();
    AppTurnGuard::begin_from(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        OwnerChannel {
            channel_key: scope.channel_key.clone().into(),
            adapter: crate::chat::slack::PROVIDER,
            owner_authored: true,
        },
        &actor.source_message_id,
        &actor.source_body,
        actor.channel_binding_id,
        reference.map(crate::supervisor::questions::Reference::Message),
        TurnOrigin {
            principal: Some(actor.principal),
            source_message_id: Some(actor.source_message_id.clone()),
            original_body: actor.original_body,
            project_id: scope.project_id.clone(),
            thread: Some((part(3).to_owned(), part(4).to_owned())),
            conversation_id: Some(scope.key()),
        },
    )
}

const OWNER: &str = "slack:T1:UOWNER";
const WORK: &str = "Create result.txt containing READY. Run the verifier.";
fn slack_config(allow_all_users: bool) -> SlackTurnConfig {
    SlackTurnConfig {
        owner: Some("UOWNER".into()),
        allowed_users: vec!["UOWNER".into()],
        free_channels: Vec::new(),
        allowed_channels: Vec::new(),
        ignored_channels: Vec::new(),
        thread_require_mention: false,
        auto_thread: true,
        allow_bots: AllowBots::None,
        allow_all_users,
    }
}

/// An owner identity with one project on one host, so admission needs no further choice.
/// Returns (supervisor id, project id).
async fn owner_pool() -> (SqlitePool, String, String) {
    owner_pool_of(OWNER).await
}

/// [`owner_pool`] whose identity is `owner`.
async fn owner_pool_of(owner: &str) -> (SqlitePool, String, String) {
    let pool = crate::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, owner).await.unwrap();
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
    (pool, identity.supervisor_id, project.project_id)
}

fn mention(user: &str, channel: &str, ts: &str, text: &str) -> Value {
    json!({"team_id": "T1", "authorizations": [{"user_id": "UBOT"}], "event": {
        "type": "app_mention", "team": "T1", "user": user,
        "channel": channel, "ts": ts, "text": format!("<@UBOT> {text}")}})
}

async fn goals(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn posted(calls: &Calls) -> Vec<Value> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .map(|(_, body)| body.clone())
        .collect()
}

/// (channel, thread) of every channel binding.
async fn bindings(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT channel_id, thread_id FROM supervisor_channel_bindings ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn thread_message(user: &str, channel: &str, ts: &str, root: &str, text: &str) -> Value {
    json!({"team_id": "T1", "authorizations": [{"user_id": "UBOT"}], "event": {
        "type": "message", "team": "T1", "user": user, "channel": channel,
        "ts": ts, "thread_ts": root, "parent_user_id": "UOWNER", "text": text}})
}

/// A goal admitted from the owner's Slack thread `root` of `channel`, then moved to
/// `state` with `detail`. Returns its id.
async fn thread_goal(
    pool: &SqlitePool,
    channel: &str,
    root: &str,
    state: RunState,
    detail: Option<&str>,
) -> String {
    let (supervisor_id, project_id): (String, String) =
        sqlx::query_as("SELECT supervisor_id, project_id FROM supervisor_projects LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
    let binding = bind_channel(
        pool,
        &supervisor_id,
        &ChannelAddress {
            provider: crate::chat::slack::PROVIDER,
            workspace_id: "T1".into(),
            account_id: "UBOT".into(),
            channel_id: channel.into(),
            thread_id: root.into(),
            owner_principal: OWNER.into(),
        },
        Some(&project_id),
        None,
    )
    .await
    .unwrap();
    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: crate::chat::slack::PROVIDER,
        source_message_id: format!("{channel}/{root}"),
        source_body: WORK.into(),
        original_body: None,
        channel_binding_id: Some(binding.binding_id),
        choices: OwnerChoices::default(),
    };
    let work = crate::supervisor::admission::SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Write result.txt".into(),
        instruction: WORK.into(),
        requirements: vec![crate::goals::contract::RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: crate::supervisor::admission::OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    let goal_id = match crate::supervisor::admission::submit_work(
        pool,
        &crate::supervisor::SupervisorRuntime::of_test_thread(),
        &actor,
        &work,
    )
    .await
    .unwrap()
    {
        SubmitOutcome::Admitted(work) => work.receipt.goal_id,
        other => panic!("expected an admitted goal, got {other:?}"),
    };
    sqlx::query("UPDATE supervisor_goals SET run_state = ?, state_detail = ? WHERE goal_id = ?")
        .bind(state.as_str())
        .bind(detail)
        .bind(&goal_id)
        .execute(pool)
        .await
        .unwrap();
    goal_id
}

async fn set_retry_count(pool: &SqlitePool, goal_id: &str, count: u32) {
    sqlx::query("INSERT OR REPLACE INTO hub_meta(key, value) VALUES(?, ?)")
        .bind(format!("supervisor.auto_retry.{goal_id}"))
        .bind(json!({"count": count, "lastAt": "2000-01-01T00:00:00+00:00"}).to_string())
        .execute(pool)
        .await
        .unwrap();
}

async fn multi_project_pool() -> (SqlitePool, String, String, String) {
    let (pool, supervisor_id, ferryx) = owner_pool().await;
    let other = create_project(&pool, &supervisor_id, "other", "github.com/example/other")
        .await
        .unwrap();
    bind_project_host(
        &pool,
        &other.project_id,
        "host-a",
        "/home/owner/code/other/.git",
    )
    .await
    .unwrap();
    (pool, supervisor_id, ferryx, other.project_id)
}

async fn unanswered(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM owner_answer_obligations WHERE answered_at IS NULL")
        .fetch_one(pool)
        .await
        .unwrap()
}

mod pure;
mod routing;
mod turns;
