use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use ferryx_hub::sync::{MemoryExchangeRequest, MemoryExchangeResponse};
use serde_json::json;

use super::*;
use crate::hub_runtime::chat_outbox::{drain, Delivery};
use crate::hub_runtime::holder_link::Holder;

const THIS_MACHINE: &str = "mach-b";
const HOLDER_MACHINE: &str = "mach-a";

/// A hub that runs each `requestId` once and replays the stored answer after, as lane 2's does.
#[derive(Default)]
struct FakeHub {
    runs: Mutex<HashMap<String, usize>>,
    calls: Mutex<Vec<(&'static str, ChatCaller)>>,
    missing_threads: Mutex<Vec<String>>,
}

impl FakeHub {
    fn runs_of(&self, request_id: &str) -> usize {
        self.runs
            .lock()
            .unwrap()
            .get(request_id)
            .copied()
            .unwrap_or(0)
    }

    fn calls(&self) -> Vec<(&'static str, ChatCaller)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChatBackend for FakeHub {
    async fn run(&self, op: ChatOp, caller: ChatCaller) -> Result<Value, RequestFailure> {
        self.calls.lock().unwrap().push((op.name(), caller));
        let ChatOp::SendTurn { thread_id, input } = op else {
            return Ok(json!({ "answered": op.name() }));
        };
        if self.missing_threads.lock().unwrap().contains(&thread_id) {
            return Err(RequestFailure::new(
                "NOT_FOUND",
                format!("thread not found: {thread_id}"),
            ));
        }
        let request_id = input
            .request_id
            .expect("a forwarded send names its requestId");
        let mut runs = self.runs.lock().unwrap();
        let ran = runs.entry(request_id.clone()).or_default();
        let replayed = *ran > 0;
        if !replayed {
            *ran += 1;
        }
        Ok(json!({
            "threadId": thread_id,
            "requestId": request_id,
            "status": "completed",
            "replayed": replayed,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Up,
    Down,
    /// The holder runs the next call, and its answer never arrives.
    LoseNextAnswer,
    Outdated,
}

/// The holder as a standby reaches it: each call runs on `hub` as this machine.
struct FakeHolder {
    holder: Mutex<Option<Holder>>,
    link: Mutex<Link>,
    hub: Arc<FakeHub>,
    sent: AtomicUsize,
}

fn unreachable_holder() -> RequestFailure {
    RequestFailure::new(
        "SUPERVISOR_UNAVAILABLE",
        "the supervisor holder could not be reached: PAIRED_HOST_UNREACHABLE",
    )
}

#[async_trait]
impl HolderChannel for FakeHolder {
    fn holder(&self) -> Option<Holder> {
        self.holder.lock().unwrap().clone()
    }

    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        let HolderCall::Chat(op) = call else {
            panic!("chat sends only chat calls");
        };
        let link = *self.link.lock().unwrap();
        let peer = ChatCaller::PeerMachine(THIS_MACHINE.to_owned());
        match link {
            Link::Up => self.hub.run(op, peer).await,
            Link::Down => Err(unreachable_holder()),
            Link::LoseNextAnswer => {
                *self.link.lock().unwrap() = Link::Up;
                let _lost = self.hub.run(op, peer).await;
                Err(unreachable_holder())
            }
            Link::Outdated => {
                let mut failure = RequestFailure::new(
                    ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED,
                    "the supervisor holder runs an older Ferryx without standby desktop support; update it",
                );
                failure.holder = Some((Some(HOLDER_MACHINE.into()), Some("Desk A".into())));
                Err(failure)
            }
        }
    }
}

#[derive(Default)]
struct FakeMemory {
    ops: Mutex<Vec<&'static str>>,
}

#[async_trait]
impl MemoryBackend for FakeMemory {
    async fn run(&self, op: ChatOp) -> Result<Value, RequestFailure> {
        self.ops.lock().unwrap().push(op.name());
        Ok(json!({ "memories": [] }))
    }

    async fn apply_exchange(
        &self,
        request: MemoryExchangeRequest,
    ) -> Result<MemoryExchangeResponse, RequestFailure> {
        let _ = request;
        Err(RequestFailure::new(
            "INVALID_REQUEST",
            "chat never exchanges memory",
        ))
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    outbox: Outbox,
    local: Arc<FakeHub>,
    remote: Arc<FakeHub>,
    holder: FakeHolder,
    memory: FakeMemory,
    events: Arc<Mutex<Vec<ChatEvent>>>,
    sink: Box<EventSink<'static>>,
}

impl Fixture {
    fn new(holder: Option<Holder>, link: Link) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let outbox = Outbox::at(dir.path().join("supervisor-chat/chat-outbox.json"));
        let remote = Arc::new(FakeHub::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        Self {
            _dir: dir,
            outbox,
            local: Arc::new(FakeHub::default()),
            holder: FakeHolder {
                holder: Mutex::new(holder),
                link: Mutex::new(link),
                hub: Arc::clone(&remote),
                sent: AtomicUsize::new(0),
            },
            remote,
            memory: FakeMemory::default(),
            events,
            sink: Box::new(move |event| seen.lock().unwrap().push(event)),
        }
    }

    fn standby(link: Link) -> Self {
        Self::new(
            Some(Holder {
                machine_id: Some(HOLDER_MACHINE.into()),
                label: Some("Desk A".into()),
            }),
            link,
        )
    }

    fn holding() -> Self {
        Self::new(None, Link::Down)
    }

    fn route(&self) -> ChatRoute<'_> {
        ChatRoute {
            chat: &*self.local,
            memory: &self.memory,
            holder: &self.holder,
            outbox: &self.outbox,
            machine_id: THIS_MACHINE.to_owned(),
            events: &*self.sink,
        }
    }

    fn set_link(&self, link: Link) {
        *self.link() = link;
    }

    fn link(&self) -> std::sync::MutexGuard<'_, Link> {
        self.holder.link.lock().unwrap()
    }

    fn sent(&self) -> usize {
        self.holder.sent.load(Ordering::SeqCst)
    }

    async fn send(
        &self,
        thread_id: &str,
        request_id: Option<&str>,
    ) -> Result<Value, RequestFailure> {
        dispatch(
            &self.route(),
            send_turn(thread_id, request_id),
            ChatCaller::Owner,
        )
        .await
    }

    async fn entries(&self) -> Vec<ferryx_hub::supervisor_chat::ops::OutboxEntry> {
        self.outbox.entries().await.expect("outbox")
    }

    fn last_outbox_event(&self) -> Option<ChatEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|event| matches!(event, ChatEvent::OutboxChanged { .. }))
            .cloned()
    }
}

fn send_turn(thread_id: &str, request_id: Option<&str>) -> ChatOp {
    serde_json::from_value(json!({
        "op": "sendTurn",
        "threadId": thread_id,
        "input": { "prompt": format!("hello {thread_id}"), "requestId": request_id },
    }))
    .expect("a sendTurn op")
}

fn op(raw: Value) -> ChatOp {
    serde_json::from_value(raw).expect("a chat op")
}

#[tokio::test]
async fn the_holder_runs_every_op_on_its_own_hub_as_the_caller() {
    let fixture = Fixture::holding();
    dispatch(
        &fixture.route(),
        op(json!({"op": "listThreads"})),
        ChatCaller::Owner,
    )
    .await
    .expect("listed");
    let sent = fixture.send("thr-1", Some("req-1")).await.expect("sent");
    assert_eq!(sent["status"], "completed");
    assert_eq!(
        fixture.local.calls(),
        vec![
            ("listThreads", ChatCaller::Owner),
            ("sendTurn", ChatCaller::Owner)
        ]
    );
    assert_eq!(fixture.local.runs_of("req-1"), 1);
    assert_eq!(fixture.sent(), 0, "the holder forwards nothing");
}

#[tokio::test]
async fn a_standby_forwards_to_the_holder_without_touching_its_own_hub() {
    let fixture = Fixture::standby(Link::Up);
    for raw in [
        json!({"op": "listThreads"}),
        json!({"op": "threadDetail", "threadId": "thr-1"}),
        json!({"op": "runtimeStamps"}),
    ] {
        dispatch(&fixture.route(), op(raw), ChatCaller::Owner)
            .await
            .expect("forwarded");
    }
    let sent = fixture.send("thr-1", None).await.expect("sent");
    let request_id = sent["requestId"].as_str().expect("a generated requestId");
    assert!(!request_id.is_empty());
    assert_eq!(fixture.remote.runs_of(request_id), 1);
    assert!(
        fixture.local.calls().is_empty(),
        "the standby's hub is never reached"
    );
    let peer = ChatCaller::PeerMachine(THIS_MACHINE.to_owned());
    assert!(
        fixture
            .remote
            .calls()
            .iter()
            .all(|(_, caller)| *caller == peer),
        "the holder runs each op as this machine: {:?}",
        fixture.remote.calls()
    );
    assert_eq!(fixture.sent(), 4);
    assert!(fixture.entries().await.is_empty(), "nothing was queued");
}

#[tokio::test]
async fn memory_and_outbox_ops_stay_on_this_machine_on_every_role() {
    for fixture in [Fixture::standby(Link::Up), Fixture::holding()] {
        let route = fixture.route();
        dispatch(
            &route,
            op(json!({"op": "queryMemories"})),
            ChatCaller::Owner,
        )
        .await
        .expect("memory");
        dispatch(
            &route,
            op(json!({"op": "forgetMemory", "memoryId": "m-1"})),
            ChatCaller::Owner,
        )
        .await
        .expect("memory");
        let listed = dispatch(&route, op(json!({"op": "outboxList"})), ChatCaller::Owner)
            .await
            .expect("outbox");
        assert_eq!(listed, json!({"machineId": THIS_MACHINE, "entries": []}));
        assert_eq!(
            *fixture.memory.ops.lock().unwrap(),
            vec!["queryMemories", "forgetMemory"]
        );
        assert_eq!(fixture.sent(), 0);
        assert!(fixture.local.calls().is_empty());
    }
}

#[tokio::test]
async fn an_unreachable_holder_queues_a_send_and_refuses_everything_else() {
    let fixture = Fixture::standby(Link::Down);
    let answer = fixture.send("thr-1", Some("req-1")).await.expect("queued");
    assert_eq!(answer["status"], "queued");
    assert_eq!(answer["requestId"], "req-1");
    assert_eq!(answer["holderMachineId"], HOLDER_MACHINE);
    let entries = fixture.entries().await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].request_id, "req-1");
    assert_eq!(entries[0].thread_id, "thr-1");
    assert_eq!(entries[0].prompt, "hello thr-1");
    assert_eq!(entries[0].origin_machine_id, THIS_MACHINE);
    assert_eq!(entries[0].state, ops::OutboxState::Queued);
    assert_eq!(
        fixture.last_outbox_event(),
        Some(ChatEvent::OutboxChanged {
            machine_id: THIS_MACHINE.into(),
            queued: 1,
            failed: 0
        })
    );

    let read = dispatch(
        &fixture.route(),
        op(json!({"op": "listThreads"})),
        ChatCaller::Owner,
    )
    .await
    .expect_err("a read needs the holder");
    assert_eq!(read.code, "SUPERVISOR_UNAVAILABLE");
    assert_eq!(fixture.entries().await.len(), 1, "only a send is queued");
}

#[tokio::test]
async fn a_send_with_images_is_refused_instead_of_queued() {
    let fixture = Fixture::standby(Link::Down);
    let send = op(json!({
        "op": "sendTurn",
        "threadId": "thr-1",
        "input": {
            "prompt": "look",
            "requestId": "req-img",
            "attachments": [{ "name": "a.png", "mime": "image/png", "data": "UE5H" }],
        },
    }));
    let refused = dispatch(&fixture.route(), send, ChatCaller::Owner)
        .await
        .expect_err("an image send is not queued");
    assert_eq!(refused.code, ops::CHAT_ATTACHMENTS_NOT_QUEUEABLE);
    assert_eq!(fixture.sent(), 1, "the holder was tried first");
    assert!(fixture.entries().await.is_empty());
    assert!(fixture.last_outbox_event().is_none());
}

#[tokio::test]
async fn with_no_holder_known_a_send_is_queued_without_sending() {
    let fixture = Fixture::new(
        Some(Holder {
            machine_id: None,
            label: None,
        }),
        Link::Up,
    );
    let answer = fixture.send("thr-1", Some("req-1")).await.expect("queued");
    assert_eq!(answer["status"], "queued");
    assert!(answer.get("holderMachineId").is_none(), "{answer}");
    assert_eq!(fixture.sent(), 0);
}

#[tokio::test]
async fn a_queued_send_is_forwarded_once_when_the_holder_returns() {
    let fixture = Fixture::standby(Link::Down);
    fixture.send("thr-1", Some("req-1")).await.expect("queued");

    let first = drain(&fixture.route()).await.expect("pass");
    assert!(matches!(first.as_slice(), [(id, Delivery::Waiting(_))] if id == "req-1"));
    let waiting = fixture.entries().await;
    assert_eq!(waiting[0].state, ops::OutboxState::Queued);
    assert!(
        waiting[0].last_error.is_some(),
        "the entry says why it waits"
    );
    assert_eq!(fixture.remote.runs_of("req-1"), 0);

    fixture.set_link(Link::Up);
    let second = drain(&fixture.route()).await.expect("pass");
    assert_eq!(second, vec![("req-1".to_owned(), Delivery::Delivered)]);
    assert!(fixture.entries().await.is_empty());
    assert_eq!(fixture.remote.runs_of("req-1"), 1);
    assert_eq!(
        fixture.last_outbox_event(),
        Some(ChatEvent::OutboxChanged {
            machine_id: THIS_MACHINE.into(),
            queued: 0,
            failed: 0
        })
    );

    let sent = fixture.sent();
    assert!(drain(&fixture.route()).await.expect("pass").is_empty());
    assert_eq!(
        fixture.sent(),
        sent,
        "a delivered entry is never sent again"
    );
}

#[tokio::test]
async fn a_lost_answer_is_resent_and_the_holder_runs_the_turn_once() {
    let fixture = Fixture::standby(Link::LoseNextAnswer);
    let answer = fixture.send("thr-1", Some("req-2")).await.expect("queued");
    assert_eq!(
        answer["status"], "queued",
        "a lost answer is a transport failure"
    );
    assert_eq!(
        fixture.remote.runs_of("req-2"),
        1,
        "the holder ran it before the answer was lost"
    );

    let delivered = drain(&fixture.route()).await.expect("pass");
    assert_eq!(delivered, vec![("req-2".to_owned(), Delivery::Delivered)]);
    assert_eq!(fixture.sent(), 2, "the send went out again");
    assert_eq!(
        fixture.remote.runs_of("req-2"),
        1,
        "and the holder replayed it"
    );
    assert!(fixture.entries().await.is_empty());
}

#[tokio::test]
async fn after_this_machine_becomes_the_holder_the_outbox_drains_locally() {
    let fixture = Fixture::standby(Link::Down);
    fixture.send("thr-1", Some("req-3")).await.expect("queued");
    *fixture.holder.holder.lock().unwrap() = None;

    let delivered = drain(&fixture.route()).await.expect("pass");
    assert_eq!(delivered, vec![("req-3".to_owned(), Delivery::Delivered)]);
    assert_eq!(fixture.local.runs_of("req-3"), 1);
    assert_eq!(fixture.local.calls(), vec![("sendTurn", ChatCaller::Owner)]);
    assert_eq!(fixture.sent(), 1, "only the first, failed forward went out");
    assert!(fixture.entries().await.is_empty());
}

#[tokio::test]
async fn a_send_to_a_thread_the_holder_no_longer_has_fails_instead_of_looping() {
    let fixture = Fixture::standby(Link::Down);
    fixture
        .send("thr-gone", Some("req-4"))
        .await
        .expect("queued");
    fixture.send("thr-2", Some("req-5")).await.expect("queued");
    fixture
        .remote
        .missing_threads
        .lock()
        .unwrap()
        .push("thr-gone".into());
    fixture.set_link(Link::Up);

    let pass = drain(&fixture.route()).await.expect("pass");
    assert!(
        matches!(pass.as_slice(), [(a, Delivery::Failed(error)), (b, Delivery::Delivered)]
            if a == "req-4" && error.contains("thread not found") && b == "req-5"),
        "{pass:?}"
    );
    let entries = fixture.entries().await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].state, ops::OutboxState::Failed);
    assert!(entries[0]
        .last_error
        .as_deref()
        .is_some_and(|error| error.contains("thread not found")));
    assert_eq!(
        fixture.last_outbox_event(),
        Some(ChatEvent::OutboxChanged {
            machine_id: THIS_MACHINE.into(),
            queued: 0,
            failed: 1
        })
    );

    let sent = fixture.sent();
    assert!(drain(&fixture.route()).await.expect("pass").is_empty());
    assert_eq!(fixture.sent(), sent, "a failed entry is not retried");

    let discarded = dispatch(
        &fixture.route(),
        op(json!({"op": "outboxDiscard", "requestId": "req-4"})),
        ChatCaller::Owner,
    )
    .await
    .expect("discarded");
    assert_eq!(discarded, json!({"discarded": true, "requestId": "req-4"}));
    assert!(fixture.entries().await.is_empty());
}

#[tokio::test]
async fn a_refusal_from_the_holder_is_returned_and_names_the_update() {
    let fixture = Fixture::standby(Link::Outdated);
    let refused = fixture
        .send("thr-1", Some("req-1"))
        .await
        .expect_err("refused");
    assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED);
    assert!(
        refused.message.contains("Desk A") && refused.message.contains("update Ferryx"),
        "{}",
        refused.message
    );
    assert!(
        fixture.entries().await.is_empty(),
        "a refusal is never queued"
    );
}

#[tokio::test]
async fn a_send_waits_behind_earlier_queued_sends_to_its_thread() {
    let fixture = Fixture::standby(Link::Down);
    fixture.send("thr-1", Some("req-6")).await.expect("queued");
    fixture.set_link(Link::Up);

    let behind = fixture.send("thr-1", Some("req-7")).await.expect("queued");
    assert_eq!(behind["status"], "queued");
    assert_eq!(
        fixture.remote.runs_of("req-7"),
        0,
        "not sent ahead of req-6"
    );
    let other = fixture.send("thr-2", Some("req-8")).await.expect("sent");
    assert_eq!(other["status"], "completed");

    let pass = drain(&fixture.route()).await.expect("pass");
    let order: Vec<_> = pass.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(order, ["req-6", "req-7"]);
    assert_eq!(fixture.remote.runs_of("req-6"), 1);
    assert_eq!(fixture.remote.runs_of("req-7"), 1);
}

#[tokio::test]
async fn a_repeated_queued_request_id_is_kept_once() {
    let fixture = Fixture::standby(Link::Down);
    fixture.send("thr-1", Some("req-9")).await.expect("queued");
    fixture.send("thr-1", Some("req-9")).await.expect("queued");
    assert_eq!(fixture.entries().await.len(), 1);
}

#[tokio::test]
async fn a_device_cannot_write_harnesses_even_through_the_holder() {
    let fixture = Fixture::standby(Link::Up);
    let refused = dispatch(
        &fixture.route(),
        op(json!({"op": "deleteHarness", "harnessId": "h-1"})),
        ChatCaller::Device("dev-1".into()),
    )
    .await
    .expect_err("refused");
    assert_eq!(refused.code, "FORBIDDEN");
    assert_eq!(fixture.sent(), 0, "the holder would run it as this machine");
}

#[tokio::test]
async fn the_generation_backend_refuses_on_a_standby_and_serves_the_running_hub() {
    let pool = ferryx_hub::storage::memory().await.expect("hub db");
    let memory = MemoryStore::in_memory().await.expect("memory");
    use_test_stores(Some((pool, memory)));

    crate::hub_runtime::stand_by_for_test(Some((HOLDER_MACHINE, "Desk A")));
    let refused = GenerationChatBackend
        .run(op(json!({"op": "listThreads"})), ChatCaller::Owner)
        .await
        .expect_err("a standby serves no hub");
    crate::hub_runtime::stand_by_for_test(None);
    assert_eq!(refused.code, ops::SUPERVISOR_STANDBY);
    assert_eq!(
        refused.holder,
        Some((Some(HOLDER_MACHINE.into()), Some("Desk A".into())))
    );

    let listed = GenerationChatBackend
        .run(op(json!({"op": "listThreads"})), ChatCaller::Owner)
        .await
        .expect("the holder's hub answers");
    assert_eq!(listed, json!({"threads": []}));
    use_test_stores(None);

    let closed = GenerationChatBackend
        .run(op(json!({"op": "listThreads"})), ChatCaller::Owner)
        .await
        .expect_err("no hub open");
    assert_eq!(closed.code, "SUPERVISOR_UNAVAILABLE");
}

#[tokio::test]
async fn foreign_bot_and_unhosted_chat_are_refused_and_never_queued_in_outbox() {
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(
        crate::hub_runtime::HostedBot::Bot(work.clone()),
    ));
    let root = tempfile::tempdir().expect("tempdir");
    let server = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    let gateway = Arc::clone(server.remote_state());
    let send = send_turn("thr-1", Some("req-foreign-1"));
    let work_outbox = crate::hub_runtime::chat_outbox::daemon_outbox_for(&work).unwrap();
    let default_bot = ferryx_hub::supervisor_home::SupervisorId::default();
    let default_outbox = crate::hub_runtime::chat_outbox::daemon_outbox_for(&default_bot).unwrap();
    let before_work = work_outbox.entries().await.unwrap().len();
    let before_default = default_outbox.entries().await.unwrap().len();

    let err = handle_for(
        &gateway,
        send.clone(),
        ChatCaller::Owner,
        Some("default"),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    .expect_err("foreign bot must be refused");
    assert_eq!(err.code, crate::hub_runtime::SUPERVISOR_NOT_HOSTED);
    assert_eq!(err.status, 409);
    assert_eq!(work_outbox.entries().await.unwrap().len(), before_work);
    assert_eq!(
        default_outbox.entries().await.unwrap().len(),
        before_default
    );

    crate::hub_runtime::set_hosted_state_for_test(Some(crate::hub_runtime::HostedBot::Unhosted));
    let unhosted_err = handle_for(
        &gateway,
        send,
        ChatCaller::Owner,
        None,
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    .expect_err("unhosted machine must be refused without queuing");
    assert_eq!(unhosted_err.code, crate::hub_runtime::SUPERVISOR_NOT_HOSTED);
    assert_eq!(work_outbox.entries().await.unwrap().len(), before_work);
    assert_eq!(
        default_outbox.entries().await.unwrap().len(),
        before_default
    );

    crate::hub_runtime::set_hosted_state_for_test(prev);
}

#[tokio::test]
async fn holder_unreachable_is_refused_without_queuing_in_outbox() {
    let fixture = Fixture::standby(Link::Up);
    let route = fixture.route();
    // Simulate a foreign-bot lookup failure (`SUPERVISOR_HOLDER_UNREACHABLE`, HTTP 503):
    // must NOT be queued into the chat outbox despite status >= 500.
    assert!(!unreachable(&RequestFailure::new(
        ferryx_hub::holder::SUPERVISOR_HOLDER_UNREACHABLE,
        "holder unreachable"
    )));
    assert!(!unreachable(&RequestFailure::new(
        ferryx_hub::holder::SUPERVISOR_NOT_HOSTED,
        "not hosted"
    )));
    assert_eq!(route.outbox.entries().await.unwrap().len(), 0);
}

#[tokio::test]
async fn a_delivery_pass_bound_to_another_bot_sends_nothing() {
    let fixture = Fixture::standby(Link::Down);
    fixture
        .send("thr-1", Some("req-bound"))
        .await
        .expect("queued");
    let sent_before = fixture.sent();
    let other = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();

    let done = crate::hub_runtime::chat_outbox::drain_for(&fixture.route(), other)
        .await
        .expect("pass");

    assert!(done.is_empty());
    assert_eq!(fixture.sent(), sent_before);
    assert_eq!(fixture.entries().await.len(), 1);
}
