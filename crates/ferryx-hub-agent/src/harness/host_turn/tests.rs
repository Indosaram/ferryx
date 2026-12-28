use std::sync::PoisonError;

use async_trait::async_trait;
use tokio::sync::Notify;

use super::*;
use crate::supervisor::fap_host::{McpServer, EFFORT_UNSUPPORTED, PERMISSION_UNSUPPORTED};
use crate::supervisor::orchestration::{AgentHost, HarnessInfo};
use crate::supervisor_chat::cancel::TurnCancellationRegistry;

/// Replays the scripted events of one run and records what it was asked.
#[derive(Default)]
struct Fake {
    script: Mutex<Vec<RunEvent>>,
    refuse: Option<&'static str>,
    runs: Mutex<Vec<RunRequest>>,
    answers: Mutex<Vec<Value>>,
    closed: Mutex<Vec<String>>,
    closing: Notify,
    events: Mutex<Option<mpsc::Sender<RunEvent>>>,
}

fn locked<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

#[async_trait]
impl AgentHost for Fake {
    async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
        Ok(Vec::new())
    }
    async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        locked(&self.runs).push(request);
        if let Some(code) = self.refuse {
            return Err(HubError::Agent {
                code,
                message: "refused".to_owned(),
            });
        }
        let (sender, receiver) = mpsc::channel(16);
        for event in locked(&self.script).drain(..) {
            sender.try_send(event).expect("room");
        }
        *locked(&self.events) = Some(sender);
        Ok(receiver)
    }
    async fn steer(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn answer(&self, _: &str, _: &str, answer: Value) -> Result<()> {
        locked(&self.answers).push(answer);
        let sender = locked(&self.events).clone().expect("a run");
        sender.try_send(ended("went on")).expect("room");
        Ok(())
    }
    async fn stop(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn close(&self, thread: &str) -> Result<()> {
        locked(&self.closed).push(thread.to_owned());
        self.closing.notify_one();
        Ok(())
    }
}

#[async_trait]
impl CoreHost for Fake {
    async fn run_with_mcp(
        &self,
        request: RunRequest,
        _: &[McpServer],
    ) -> Result<mpsc::Receiver<RunEvent>> {
        self.run(request).await
    }
    async fn default_model(&self, _: &str) -> Option<String> {
        None
    }
}

fn started() -> RunEvent {
    RunEvent::Started {
        thread: "th".to_owned(),
    }
}

fn ended(response: &str) -> RunEvent {
    RunEvent::Ended(RunEnd::Succeeded {
        response: response.to_owned(),
    })
}

fn fake(script: Vec<RunEvent>) -> Arc<Fake> {
    Arc::new(Fake {
        script: Mutex::new(script),
        ..Fake::default()
    })
}

/// One turn of chat `chat`; the generation is cancelled at the first streamed text if `cancel`.
async fn turn(
    host: &Arc<Fake>,
    chat: &str,
    prompt: &str,
    images: &[PathBuf],
    cancel: bool,
    idle: Duration,
) -> (Result<CliExecutionOutcome>, Vec<HarnessStreamEvent>) {
    let req = HarnessTurnRequest {
        thread_id: chat.to_owned(),
        turn_id: uuid::Uuid::new_v4().to_string(),
        request_id: None,
        prompt: prompt.to_owned(),
        system_context: None,
        core_harness: None,
        model_override: None,
        effort_override: Some("high".to_owned()),
        permission_override: None,
        workspace_path: None,
        host_id: "local".to_owned(),
        timeout: Duration::from_secs(30),
        images: Vec::new(),
        tainted: false,
    };
    let kind = HarnessKind::Registered("h".to_owned());
    let handle = TurnCancellationRegistry::new().register(chat, &req.turn_id);
    let (stop, generation) = watch::channel(false);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let on_event = Arc::new(move |event: HarnessStreamEvent| {
        locked(&sink).push(event);
        if cancel {
            stop.send_replace(true);
        }
    });
    let pool = crate::storage::memory().await.expect("pool");
    let (core, _, _data) = crate::supervisor::fake_core_host::core(&pool).await;
    let outcome = execute(
        HostTurn {
            core: &core,
            host: host.clone(),
            cwd: "work",
            idle,
            kind: &kind,
            req: &req,
            model: None,
            permission: PermissionMode::Supervised,
            byok_env_var: None,
            images,
        },
        handle,
        generation,
        on_event,
    )
    .await;
    let seen = locked(&seen).clone();
    (outcome, seen)
}

fn reply(outcome: Result<CliExecutionOutcome>) -> String {
    match outcome.expect("turn") {
        CliExecutionOutcome::Completed { reply, .. } => reply,
        CliExecutionOutcome::Cancelled { .. } => panic!("cancelled"),
    }
}

#[tokio::test]
async fn text_streams_images_are_sent_and_the_thread_is_closed() {
    let host = fake(vec![
        started(),
        RunEvent::Text("hi".to_owned()),
        ended("hi"),
    ]);
    let images = [PathBuf::from("a.png")];
    let (outcome, seen) = turn(&host, "stream", "p", &images, false, ANSWER_IDLE).await;
    assert_eq!(reply(outcome), "hi");
    assert_eq!(seen, [HarnessStreamEvent::TextDelta("hi".to_owned())]);
    let runs = locked(&host.runs);
    assert_eq!(runs[0].image_paths, ["a.png"]);
    assert_eq!(runs[0].effort.as_deref(), Some("high"));
    assert_eq!(runs[0].permission.as_deref(), Some("read-only"));
    assert_eq!(*locked(&host.closed), ["th"]);
}

#[tokio::test]
async fn a_cancelled_turn_keeps_its_partial_reply_and_closes_the_thread() {
    let host = fake(vec![started(), RunEvent::Text("part".to_owned())]);
    let (outcome, _) = turn(&host, "cancel", "p", &[], true, ANSWER_IDLE).await;
    assert!(matches!(
        outcome.expect("turn"),
        CliExecutionOutcome::Cancelled { partial_reply, .. } if partial_reply == "part"
    ));
    assert_eq!(*locked(&host.closed), ["th"]);
}

#[tokio::test]
async fn the_next_message_answers_the_question_on_the_same_thread() {
    let question = RunEvent::NeedsAnswer {
        request_id: "q".to_owned(),
        prompt: json!({"title": "Which?", "options": [{"optionId": "b1", "label": "Blue"}]}),
    };
    let host = fake(vec![started(), question]);
    let (first, _) = turn(&host, "ask", "p", &[], false, ANSWER_IDLE).await;
    assert_eq!(reply(first), "Which?\n- Blue");
    assert!(locked(&host.closed).is_empty());
    let (second, _) = turn(&host, "ask", "blue", &[], false, ANSWER_IDLE).await;
    assert_eq!(reply(second), "went on");
    assert_eq!(*locked(&host.answers), [json!({"optionId": "b1"})]);
    assert_eq!(locked(&host.runs).len(), 1);
    assert_eq!(*locked(&host.closed), ["th"]);
}

#[tokio::test]
async fn an_unanswered_thread_is_closed_after_the_idle_time() {
    let question = RunEvent::NeedsAnswer {
        request_id: "q".to_owned(),
        prompt: json!({"title": "Which?"}),
    };
    let host = fake(vec![started(), question]);
    let (first, _) = turn(&host, "idle", "p", &[], false, Duration::ZERO).await;
    reply(first);
    tokio::time::timeout(Duration::from_secs(5), host.closing.notified())
        .await
        .expect("closed");
    assert_eq!(*locked(&host.closed), ["th"]);
}

/// A panel chat turn that fails after its core started work completes with that work named.
#[tokio::test]
async fn a_failed_chat_turn_names_the_work_it_started() {
    use crate::supervisor::app_work::SupervisorChatWorkTools;
    use crate::supervisor::scope::ConversationScope;
    use crate::supervisor::work_call::{
        WorkToolCall, WorkToolHandler, WorkToolRequest, WorkerPreference,
    };
    let pool = crate::supervisor::system_work::tests::owner_pool().await;
    let (core, host, _data) = crate::supervisor::fake_core_host::core(&pool).await;
    host.hold("README");
    let runtime = core.runtime();
    let bot = crate::running_bot::BotScope::open(Default::default(), None);
    bot.scope_sync(|| crate::supervisor::core_agent::install(core));
    let req = HarnessTurnRequest {
        thread_id: "thr-broken".to_owned(),
        turn_id: "turn-broken".to_owned(),
        request_id: Some("req-broken".to_owned()),
        prompt: "fix the README".to_owned(),
        system_context: None,
        core_harness: None,
        model_override: None,
        effort_override: None,
        permission_override: None,
        workspace_path: None,
        host_id: "local".to_owned(),
        timeout: Duration::from_secs(30),
        images: Vec::new(),
        tainted: false,
    };
    let handle = TurnCancellationRegistry::new().register(&req.thread_id, &req.turn_id);
    let (_stop, generation) = watch::channel(false);
    let turn = super::super::core_turn::execute(
        &req,
        None,
        &[],
        handle,
        generation,
        Arc::new(|_: HarnessStreamEvent| {}),
    );
    let tools = SupervisorChatWorkTools::new(pool, Arc::clone(&runtime));
    let breaks = async {
        host.asked().await;
        let submit = WorkToolRequest {
            engine_corrects: false,
            request_id: "chat-submit".to_owned(),
            scope: ConversationScope {
                project_id: None,
                channel_key: "chat:thr-broken".to_owned(),
            },
            turn: Some(runtime.turns().only_live()),
            call: WorkToolCall::Submit {
                title: "Fix the README".to_owned(),
                requirements: vec![
                    "the tests pass | check: command [\"cargo\",\"test\"]".to_owned()
                ],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
            },
        };
        let submitted = tools.handle(submit).await.expect("the work is registered");
        host.fail_held();
        submitted["receipt"]["goal_id"].as_str().unwrap().to_owned()
    };
    let (outcome, goal_id) = bot.scope(async { tokio::join!(turn, breaks) }).await;
    let shown = reply(outcome);
    assert!(shown.contains(&goal_id), "{shown}");
}

/// A panel chat turn ends once its harness took the stop, also when the run goes on.
#[tokio::test]
async fn a_stopped_chat_turn_does_not_wait_for_its_run_to_end() {
    let pool = crate::supervisor::system_work::tests::owner_pool().await;
    let (core, host, _data) = crate::supervisor::fake_core_host::core(&pool).await;
    host.hold("README");
    let bot = crate::running_bot::BotScope::open(Default::default(), None);
    bot.scope_sync(|| crate::supervisor::core_agent::install(core.clone()));
    let req = HarnessTurnRequest {
        thread_id: "thr-held".to_owned(),
        turn_id: "turn-held".to_owned(),
        request_id: Some("req-held".to_owned()),
        prompt: "fix the README".to_owned(),
        system_context: None,
        core_harness: None,
        model_override: None,
        effort_override: None,
        permission_override: None,
        workspace_path: None,
        host_id: "local".to_owned(),
        timeout: Duration::from_secs(600),
        images: Vec::new(),
        tainted: false,
    };
    let registry = TurnCancellationRegistry::new();
    let handle = registry.register(&req.thread_id, &req.turn_id);
    let (_stop, generation) = watch::channel(false);
    let working = Arc::new(Notify::new());
    let on_event = {
        let working = Arc::clone(&working);
        Arc::new(move |_: HarnessStreamEvent| working.notify_one())
    };
    let turn = super::super::core_turn::execute(&req, None, &[], handle, generation, on_event);
    let stops = async {
        host.asked().await;
        host.start_held();
        host.work_held();
        working.notified().await;
        assert!(registry.cancel_turn(&req.thread_id, &req.turn_id).cancelled);
    };
    let ended = bot.scope(async { tokio::join!(turn, stops) });
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(60), ended)
        .await
        .expect("the turn ends with the stop");
    assert!(matches!(
        outcome.unwrap(),
        CliExecutionOutcome::Cancelled { .. }
    ));
    assert_eq!(host.stopped(), ["held"]);
    assert!(core.stop_running_turns().await.is_empty());
    assert_eq!(host.stopped(), ["held"], "nothing is left to stop");
}

#[tokio::test]
async fn a_refused_permission_or_effort_reaches_the_caller() {
    for code in [PERMISSION_UNSUPPORTED, EFFORT_UNSUPPORTED] {
        let host = Arc::new(Fake {
            refuse: Some(code),
            ..Fake::default()
        });
        let (outcome, _) = turn(&host, code, "p", &[], false, ANSWER_IDLE).await;
        assert_eq!(outcome.err().and_then(|error| error.code()), Some(code));
    }
}
