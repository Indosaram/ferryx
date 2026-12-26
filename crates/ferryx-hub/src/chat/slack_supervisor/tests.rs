use super::*;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::chat::slack::with_test_api;
use crate::chat::slack_turn::{admit, handle, AllowBots};
use crate::chat::slack_web::mock::{serve_scripted, Calls};
use crate::lanes::state::{insert_lane, transition as transition_lane, LaneStatus};
use crate::meta::mhc_supervisor::WorkerPreference;
use crate::meta::omo_client::OmoClientConfig;
use crate::supervisor::{
    bind_channel, bind_project_host, create_project, ensure_identity, ChannelAddress,
};

const OWNER: &str = "slack:T1:UOWNER";
const WORK: &str = "Create result.txt containing READY. Run the verifier.";
const CLAIM: &str = "Done, I registered the task and started work.";

fn pinned_capabilities() -> Vec<String> {
    crate::meta::mhc_profile::PINNED_ENGINE_CAPABILITIES
        .iter()
        .map(|capability| (*capability).to_owned())
        .collect()
}

/// An engine older than the pinned one: the pinned set without
/// [`crate::meta::mhc_profile::WORK_CORRECT_CAPABILITY`], so it has no tool that sends
/// `correct`.
fn older_capabilities() -> Vec<String> {
    pinned_capabilities()
        .into_iter()
        .filter(|name| name != crate::meta::mhc_profile::WORK_CORRECT_CAPABILITY)
        .collect()
}

/// The retained conversation as a stand-in: it records every turn and owner-ingest call,
/// and when `submit` is set it calls the typed `submit` work tool the way the engine does.
struct FakeConversation {
    tools: SlackWorkTools,
    submit: bool,
    /// Whether a turn asks for its own status, before any submit.
    status: bool,
    /// What the engine advertised at its handshake: an older, non-correcting engine's set
    /// unless the test builds a [`Self::correcting`] one.
    capabilities: Vec<String>,
    reply: String,
    fail: AtomicBool,
    error: Mutex<Option<String>>,
    /// When set, a turn signals it started and then runs until it is stopped.
    block: Option<Arc<tokio::sync::Notify>>,
    /// When set, after a submit that asked a question the turn recommends this option.
    recommend: Option<usize>,
    /// When set, a turn signals it once its tool calls are done and then runs until it is stopped.
    hold: Option<Arc<tokio::sync::Notify>>,
    /// Whether a turn fails once its tool calls are done.
    fail_after: bool,
    turns: AtomicUsize,
    messages: Mutex<Vec<String>>,
    ingested: Mutex<Vec<(String, String)>>,
}

impl FakeConversation {
    fn new(pool: &SqlitePool, submit: bool, reply: &str) -> Arc<Self> {
        Arc::new(Self {
            tools: SlackWorkTools::new(
                pool.clone(),
                crate::supervisor::SupervisorRuntime::of_test_thread(),
            ),
            submit,
            status: false,
            capabilities: older_capabilities(),
            reply: reply.into(),
            fail: AtomicBool::new(false),
            error: Mutex::new(None),
            block: None,
            recommend: None,
            hold: None,
            fail_after: false,
            turns: AtomicUsize::new(0),
            messages: Mutex::new(Vec::new()),
            ingested: Mutex::new(Vec::new()),
        })
    }

    /// A submitting conversation on the pinned engine, which advertises
    /// [`crate::meta::mhc_profile::WORK_CORRECT_CAPABILITY`].
    fn correcting(pool: &SqlitePool, reply: &str) -> Arc<Self> {
        let capabilities = pinned_capabilities();
        assert!(crate::meta::mhc_profile::engine_corrects(&capabilities));
        Arc::new(Self {
            capabilities,
            ..Arc::into_inner(Self::new(pool, true, reply)).unwrap()
        })
    }

    fn with_error(pool: &SqlitePool, error: &str) -> Arc<Self> {
        Arc::new(Self {
            tools: SlackWorkTools::new(
                pool.clone(),
                crate::supervisor::SupervisorRuntime::of_test_thread(),
            ),
            submit: false,
            status: false,
            capabilities: older_capabilities(),
            reply: String::new(),
            fail: AtomicBool::new(false),
            error: Mutex::new(Some(error.to_owned())),
            block: None,
            recommend: None,
            hold: None,
            fail_after: false,
            turns: AtomicUsize::new(0),
            messages: Mutex::new(Vec::new()),
            ingested: Mutex::new(Vec::new()),
        })
    }

    /// A conversation whose turns never finish on their own; `started` fires per turn.
    fn blocking(pool: &SqlitePool, started: Arc<tokio::sync::Notify>) -> Arc<Self> {
        Arc::new(Self {
            tools: SlackWorkTools::new(
                pool.clone(),
                crate::supervisor::SupervisorRuntime::of_test_thread(),
            ),
            submit: false,
            status: false,
            capabilities: older_capabilities(),
            reply: String::new(),
            fail: AtomicBool::new(false),
            error: Mutex::new(None),
            block: Some(started),
            recommend: None,
            hold: None,
            fail_after: false,
            turns: AtomicUsize::new(0),
            messages: Mutex::new(Vec::new()),
            ingested: Mutex::new(Vec::new()),
        })
    }

    fn turns(&self) -> usize {
        self.turns.load(Ordering::SeqCst)
    }

    fn ingested(&self) -> Vec<(String, String)> {
        self.ingested.lock().unwrap().clone()
    }

    fn messages(&self) -> Vec<String> {
        self.messages.lock().unwrap().clone()
    }
}

#[async_trait]
impl SupervisorConversation for FakeConversation {
    async fn converse(
        &self,
        scope: &ConversationScope,
        turn: u64,
        message: &str,
    ) -> Result<String, String> {
        self.turns.fetch_add(1, Ordering::SeqCst);
        self.messages.lock().unwrap().push(message.to_owned());
        if let Some(err) = self.error.lock().unwrap().clone() {
            return Err(err);
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err("provider: unavailable".into());
        }
        if let Some(started) = &self.block {
            started.notify_one();
            std::future::pending::<()>().await;
        }
        if self.status {
            self.tools
                .handle(WorkToolRequest {
                    engine_corrects: crate::meta::mhc_profile::engine_corrects(&self.capabilities),
                    request_id: "req-0".into(),
                    scope: scope.clone(),
                    turn: Some(turn),
                    call: WorkToolCall::Status { goal_id: None },
                })
                .await
                .map_err(|rejection| rejection.message)?;
        }
        if self.submit {
            self.tools
                .handle(WorkToolRequest {
                    engine_corrects: crate::meta::mhc_profile::engine_corrects(&self.capabilities),
                    request_id: "req-1".into(),
                    scope: scope.clone(),
                    turn: Some(turn),
                    call: WorkToolCall::Submit {
                        title: "Write result.txt".into(),
                        requirements: vec![
                            "result.txt contains READY | check: command [\"cargo\",\"test\"]"
                                .into(),
                        ],
                        worker: WorkerPreference::Any,
                        project: None,
                        cwd: None,
                        checks: Vec::new(),
                    },
                })
                .await
                .map_err(|rejection| rejection.message)?;
            if let Some(option_index) = self.recommend {
                let question_id: String = sqlx::query_scalar(
                    "SELECT question_id FROM supervisor_questions WHERE status = 'open' ORDER BY created_at DESC LIMIT 1",
                )
                .fetch_one(&self.tools.pool)
                .await
                .map_err(|error| error.to_string())?;
                self.tools
                    .handle(WorkToolRequest {
                        engine_corrects: false,
                        request_id: "req-2".into(),
                        scope: scope.clone(),
                        turn: Some(turn),
                        call: WorkToolCall::RecommendOption {
                            question_id,
                            option_index,
                            reason: "it holds the code".into(),
                        },
                    })
                    .await
                    .map_err(|rejection| rejection.message)?;
            }
        }
        if let Some(done) = &self.hold {
            done.notify_one();
            std::future::pending::<()>().await;
        }
        if self.fail_after {
            return Err("provider: unavailable".into());
        }
        // As the engine does at the end of a turn.
        self.tools.finish_turn(scope, turn).await;
        Ok(self.reply.clone())
    }

    async fn ingest_owner(&self, source_message_id: &str, text: &str) -> Result<(), String> {
        self.ingested
            .lock()
            .unwrap()
            .push((source_message_id.to_owned(), text.to_owned()));
        Ok(())
    }

    fn runtime(&self) -> Arc<crate::supervisor::SupervisorRuntime> {
        crate::supervisor::SupervisorRuntime::of_test_thread()
    }
}

fn slack_config(allow_all_users: bool) -> SlackTurnConfig {
    SlackTurnConfig {
        omo: OmoClientConfig::new("ws://127.0.0.1:9"),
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

/// Each test uses its own DM channel: turns in flight are registered per conversation
/// scope process-wide, and tests run concurrently.
fn dm(user: &str, channel: &str, ts: &str, text: &str) -> Value {
    json!({"team_id": "T1", "authorizations": [{"user_id": "UBOT"}], "event": {
        "type": "message", "channel_type": "im", "team": "T1", "user": user,
        "channel": channel, "ts": ts, "text": text}})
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

const THREAD_ROOT: &str = "yakugaku에서 과거문 수집해줘";
const THREAD_REPLY: &str = "project 폴더 밑에 있어";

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
            provider: ChannelProvider::Slack,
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
        source_adapter: ChannelProvider::Slack,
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

async fn reply_in_thread(
    pool: &SqlitePool,
    channel: &str,
    root: &str,
    ts: &str,
    model: &str,
) -> String {
    let config = slack_config(false);
    let fake = FakeConversation::new(pool, false, model);
    let admitted = admit(
        &config,
        &thread_message("UOWNER", channel, ts, root, "어떻게 되고 있어?"),
        "UBOT",
        true,
    )
    .expect("owner thread reply admitted");
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        try_handle(
            &config,
            pool,
            &admitted,
            "어떻게 되고 있어?",
            None,
            fake.as_ref(),
        )
        .await
    })
    .await
    .expect("supervised")
}

/// The owner's mention in `channel` at `<ts>.000001`, then a follow-up in its thread, both
/// through `fake`. Each test takes its own channel: turns are registered per scope.
async fn mention_then_follow_up(
    pool: &SqlitePool,
    fake: Arc<FakeConversation>,
    channel: &str,
    ts: &str,
) -> (Routed, Routed, Calls) {
    let config = slack_config(false);
    let conversation: Arc<dyn SupervisorConversation> = fake;
    let root_ts = format!("{ts}.000001");
    let root = mention("UOWNER", channel, &root_ts, WORK);
    let follow = thread_message(
        "UOWNER",
        channel,
        &format!("{ts}.000002"),
        &root_ts,
        "and the tests too",
    );
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let (first, second) = with_test_api(base, "xoxb-test".into(), async {
        TEST_CONVERSATION
            .scope(conversation, async {
                let first = admit(&config, &root, "UBOT", false).expect("owner mention");
                let first_route = route(pool, &first).await.expect("owner-led thread");
                assert!(handle(&config, pool, first).await);
                let known = crate::chat::slack_turn::known_thread(pool, &follow).await;
                let second = admit(&config, &follow, "UBOT", known).expect("thread reply");
                let second_route = route(pool, &second).await.expect("bound thread");
                assert!(handle(&config, pool, second).await);
                (first_route, second_route)
            })
            .await
    })
    .await;
    (first, second, calls)
}

async fn thread_sources(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT source_message_id FROM supervisor_requests ORDER BY source_message_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn engine_health(
    state: crate::meta::mhc_supervisor::HealthState,
    drop: Option<&str>,
) -> crate::meta::mhc_supervisor::SupervisorHealth {
    crate::meta::mhc_supervisor::SupervisorHealth {
        state,
        generation: 1,
        pid: None,
        capabilities: crate::meta::mhc_profile::REQUIRED_CAPABILITIES
            .iter()
            .filter(|capability| Some(**capability) != drop)
            .map(|capability| (*capability).to_owned())
            .collect(),
        server_version: None,
        fault: None,
        detail: None,
        queued_decisions: 0,
    }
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
