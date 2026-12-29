use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use ferryx_hub::sync::{MemoryExchangeRequest, MemoryExchangeResponse};
use serde_json::json;

use super::*;
use crate::hub_runtime::holder_link::Holder;

const THIS_MACHINE: &str = "mach-b";
const HOLDER_MACHINE: &str = "mach-a";

/// A hub that answers every op with its name and records who asked.
#[derive(Default)]
struct FakeHub {
    calls: Mutex<Vec<(&'static str, ChatCaller)>>,
}

impl FakeHub {
    fn calls(&self) -> Vec<(&'static str, ChatCaller)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChatBackend for FakeHub {
    async fn run(&self, op: ChatOp, caller: ChatCaller) -> Result<Value, RequestFailure> {
        self.calls.lock().unwrap().push((op.name(), caller));
        Ok(json!({ "answered": op.name() }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Up,
    Down,
    Outdated,
}

/// The holder as a standby reaches it: each call runs on `hub` as this machine.
struct FakeHolder {
    holder: Option<Holder>,
    link: Link,
    hub: Arc<FakeHub>,
    sent: AtomicUsize,
}

#[async_trait]
impl HolderChannel for FakeHolder {
    fn holder(&self) -> Option<Holder> {
        self.holder.clone()
    }

    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        let HolderCall::Chat(op) = call else {
            panic!("chat sends only chat calls");
        };
        match self.link {
            Link::Up => {
                self.hub
                    .run(op, ChatCaller::PeerMachine(THIS_MACHINE.to_owned()))
                    .await
            }
            Link::Down => Err(RequestFailure::new(
                "SUPERVISOR_UNAVAILABLE",
                "the supervisor holder could not be reached: PAIRED_HOST_UNREACHABLE",
            )),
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
    local: Arc<FakeHub>,
    remote: Arc<FakeHub>,
    holder: FakeHolder,
    memory: FakeMemory,
}

impl Fixture {
    fn new(holder: Option<Holder>, link: Link) -> Self {
        let remote = Arc::new(FakeHub::default());
        Self {
            local: Arc::new(FakeHub::default()),
            holder: FakeHolder {
                holder,
                link,
                hub: Arc::clone(&remote),
                sent: AtomicUsize::new(0),
            },
            remote,
            memory: FakeMemory::default(),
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
        }
    }

    fn sent(&self) -> usize {
        self.holder.sent.load(Ordering::SeqCst)
    }

    async fn run(&self, raw: Value, caller: ChatCaller) -> Result<Value, RequestFailure> {
        dispatch(&self.route(), op(raw), caller).await
    }
}

fn op(raw: Value) -> ChatOp {
    serde_json::from_value(raw).expect("a chat op")
}

#[tokio::test]
async fn the_holder_runs_every_op_on_its_own_hub_as_the_caller() {
    let fixture = Fixture::holding();
    for raw in [
        json!({"op": "listThreads"}),
        json!({"op": "threadDetail", "threadId": "thr-1"}),
    ] {
        fixture.run(raw, ChatCaller::Owner).await.expect("answered");
    }
    assert_eq!(
        fixture.local.calls(),
        vec![
            ("listThreads", ChatCaller::Owner),
            ("threadDetail", ChatCaller::Owner)
        ]
    );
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
        fixture.run(raw, ChatCaller::Owner).await.expect("forwarded");
    }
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
    assert_eq!(fixture.sent(), 3);
}

#[tokio::test]
async fn memory_ops_stay_on_this_machine_on_every_role() {
    for fixture in [Fixture::standby(Link::Up), Fixture::holding()] {
        fixture
            .run(json!({"op": "queryMemories"}), ChatCaller::Owner)
            .await
            .expect("memory");
        fixture
            .run(
                json!({"op": "forgetMemory", "memoryId": "m-1"}),
                ChatCaller::Owner,
            )
            .await
            .expect("memory");
        assert_eq!(
            *fixture.memory.ops.lock().unwrap(),
            vec!["queryMemories", "forgetMemory"]
        );
        assert_eq!(fixture.sent(), 0);
        assert!(fixture.local.calls().is_empty());
    }
}

/// An older app's chat turn, stream and outbox ops are refused on every role, from every caller,
/// and reach neither this machine's hub nor the holder: a send as not sent (`INVALID_REQUEST`,
/// which an older app gives back to its composer, with a `userMessage`), the outbox as absent
/// (`404`), a stop or stream as retired.
#[tokio::test]
async fn an_older_apps_turn_and_outbox_ops_are_refused_and_reach_no_hub() {
    for fixture in [
        Fixture::standby(Link::Up),
        Fixture::standby(Link::Down),
        Fixture::holding(),
    ] {
        for (raw, code, status) in [
            (
                json!({"op": "sendTurn", "threadId": "thr-1",
                       "input": {"prompt": "hello", "requestId": "req-1"}}),
                "INVALID_REQUEST",
                410,
            ),
            (
                json!({"op": "cancelTurn", "threadId": "thr-1", "requestId": "req-1"}),
                ops::CHAT_TURN_RETIRED,
                410,
            ),
            (
                json!({"op": "resumeStream", "threadId": "thr-1"}),
                ops::CHAT_TURN_RETIRED,
                410,
            ),
            (json!({"op": "outboxList"}), "NOT_FOUND", 404),
            (
                json!({"op": "outboxDiscard", "requestId": "req-1"}),
                "NOT_FOUND",
                404,
            ),
        ] {
            for caller in [
                ChatCaller::Owner,
                ChatCaller::Device("dev-1".into()),
                ChatCaller::PeerMachine("mach-c".into()),
            ] {
                let refused = fixture
                    .run(raw.clone(), caller)
                    .await
                    .expect_err("retired");
                assert_eq!(refused.code, code, "{raw}");
                assert_eq!(refused.status, status, "{raw}");
                assert_eq!(
                    refused.user_message.is_some(),
                    code == "INVALID_REQUEST",
                    "{raw}"
                );
            }
        }
        assert!(fixture.local.calls().is_empty());
        assert!(fixture.remote.calls().is_empty());
        assert_eq!(fixture.sent(), 0);
        assert!(fixture.memory.ops.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn an_unreachable_holder_refuses_the_op_and_nothing_runs_here() {
    let fixture = Fixture::standby(Link::Down);
    let refused = fixture
        .run(json!({"op": "listThreads"}), ChatCaller::Owner)
        .await
        .expect_err("refused");
    assert_eq!(refused.code, "SUPERVISOR_UNAVAILABLE");
    assert_eq!(fixture.sent(), 1);
    assert!(fixture.local.calls().is_empty());
}

#[tokio::test]
async fn a_refusal_from_the_holder_is_returned_and_names_the_update() {
    let fixture = Fixture::standby(Link::Outdated);
    let refused = fixture
        .run(json!({"op": "listThreads"}), ChatCaller::Owner)
        .await
        .expect_err("refused");
    assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED);
    assert!(
        refused.message.contains("Desk A") && refused.message.contains("update Ferryx"),
        "{}",
        refused.message
    );
}

#[tokio::test]
async fn a_device_cannot_write_harnesses_even_through_the_holder() {
    let fixture = Fixture::standby(Link::Up);
    let refused = fixture
        .run(
            json!({"op": "deleteHarness", "harnessId": "h-1"}),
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
async fn foreign_bot_and_unhosted_chat_are_refused() {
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
    let list = op(json!({"op": "listThreads"}));

    let err = handle_for(
        &gateway,
        list.clone(),
        ChatCaller::Owner,
        Some("default"),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    .expect_err("foreign bot must be refused");
    assert_eq!(err.code, crate::hub_runtime::SUPERVISOR_NOT_HOSTED);
    assert_eq!(err.status, 409);

    crate::hub_runtime::set_hosted_state_for_test(Some(crate::hub_runtime::HostedBot::Unhosted));
    let unhosted_err = handle_for(
        &gateway,
        list,
        ChatCaller::Owner,
        None,
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    .expect_err("an unhosted machine must be refused");
    assert_eq!(unhosted_err.code, crate::hub_runtime::SUPERVISOR_NOT_HOSTED);

    crate::hub_runtime::set_hosted_state_for_test(prev);
}
