//! Two daemons end to end (plan `goat-supervisor-lease-chat-ui` rev 4, Task 13): a holder and a
//! standby, each with its own data directory, chat outbox and memory store file, joined by an
//! in-memory paired link. Chat runs on the holder's real hub through the production backend
//! (`GenerationChatBackend`) and the holder's peer handler (`run_for_peer`); memory moves through
//! the production exchange driver (`memory_sync::Driver` over `StoreLedger`); a takeover imports a
//! real checkpoint (`checkpoint::export` then `checkpoint_import::import` and the staged open).
//! There is no hub HTTP between machines, as in production.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::goals::SqlitePool;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{self, ChatCaller, ChatEvent, ChatOp};
use ferryx_hub::sync::{
    self, MemoryExchangeRequest, MemoryExchangeResponse, MemoryQuery, MemoryStore,
    PreparedExchange, SyncedMemory,
};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::hub_runtime::chat_dispatch::{
    dispatch, use_test_stores, ChatRoute, EventSink, GenerationChatBackend,
};
use crate::hub_runtime::chat_outbox::{drain, Delivery, Outbox};
use crate::hub_runtime::chat_seams::{ChatBackend, HolderChannel, MemoryBackend};
use crate::hub_runtime::holder_forward::HolderCall;
use crate::hub_runtime::holder_link::Holder;
use crate::hub_runtime::memory_sync::{
    self, Driver, ExchangeLedger, RoundRecord, StoreLedger, SyncStatus,
};
use crate::remote::server::supervisor_chat_peer_api::run_for_peer;

const A: &str = "mach-a";
const B: &str = "mach-b";
const NOW: i64 = 1_800_000_000;
/// Bound on every wait for the exchange driver (its link watch runs each second).
const CONVERGE: Duration = Duration::from_secs(30);

/// One machine's own files: memory store, chat outbox and (while it holds the lease) hub.
struct Machine {
    id: &'static str,
    label: &'static str,
    data: PathBuf,
    memory: MemoryStore,
    outbox: Outbox,
    hub: Mutex<Option<SqlitePool>>,
}

impl Machine {
    async fn new(root: &Path, id: &'static str, label: &'static str) -> Arc<Self> {
        let data = root.join(id);
        let memory = memory_sync::open_store_at(&data.join(memory_sync::STORE_FILE))
            .await
            .expect("memory store");
        Arc::new(Self {
            id,
            label,
            outbox: Outbox::at(data.join("supervisor-chat").join("chat-outbox.json")),
            data,
            memory,
            hub: Mutex::new(None),
        })
    }

    fn hub_dir(&self) -> PathBuf {
        self.data.join("hub")
    }

    fn hub_pool(&self) -> Option<SqlitePool> {
        self.hub.lock().unwrap().clone()
    }

    /// Opens `hub.sqlite` the way the daemon's hub open does (applying a staged import), then
    /// moves any memory rows left in it into the store, as a new generation does.
    async fn open_hub(&self) -> SqlitePool {
        std::fs::create_dir_all(self.hub_dir()).unwrap();
        let pool = ferryx_hub::checkpoint_import::open_with_staged_swap(
            &self.hub_dir().join("hub.sqlite"),
            NOW,
        )
        .await
        .expect("hub open");
        let moved = sync::import_from_hub(&pool, &self.memory)
            .await
            .expect("hub memory rows moved");
        assert_eq!(moved.applied, 0, "no memory lives in hub.sqlite");
        *self.hub.lock().unwrap() = Some(pool.clone());
        pool
    }

    async fn close_hub(&self) {
        let pool = self.hub.lock().unwrap().take();
        if let Some(pool) = pool {
            pool.close().await;
        }
    }
}

/// This machine's hub as the production backend runs it: the running generation's pool and
/// memory store, the lease held, `RuntimeStamp.hostId` this machine. A machine without a hub
/// answers as a standby does.
struct HubOf(Arc<Machine>);

#[async_trait]
impl ChatBackend for HubOf {
    async fn run(&self, op: ChatOp, caller: ChatCaller) -> Result<Value, RequestFailure> {
        let Some(pool) = self.0.hub_pool() else {
            return Err(ferryx_hub::holder::standby_failure(None, None));
        };
        use_test_stores(Some((pool, self.0.memory.clone())));
        let holding: ferryx_hub::holder::HolderGate = Arc::new(|| true);
        let answer = ferryx_hub::holder::scope(
            holding,
            ops::scope_machine_id(self.0.id.to_owned(), GenerationChatBackend.run(op, caller)),
        )
        .await;
        use_test_stores(None);
        answer
    }
}

/// This machine's memory store, written as this machine.
struct MemoryOf(Arc<Machine>);

#[async_trait]
impl MemoryBackend for MemoryOf {
    async fn run(&self, op: ChatOp) -> Result<Value, RequestFailure> {
        memory_sync::run_memory_op(&self.0.memory, op, self.0.id)
            .await
            .map(|answer| answer.value)
    }

    async fn apply_exchange(
        &self,
        request: MemoryExchangeRequest,
    ) -> Result<MemoryExchangeResponse, RequestFailure> {
        sync::apply_exchange(&self.0.memory, request)
            .await
            .map_err(ops::hub_failure)
    }
}

fn link_cut() -> RequestFailure {
    RequestFailure::new(
        "SUPERVISOR_UNAVAILABLE",
        "the supervisor holder could not be reached: PAIRED_HOST_UNREACHABLE",
    )
}

/// The paired end-to-end channel from `from` to the holder it follows. The holder side runs
/// what its peer routes run: `run_for_peer` for chat, `apply_exchange` for memory, both as the
/// machine the pairing vouches for.
struct PairedLink {
    from: Arc<Machine>,
    holder: Mutex<Option<Arc<Machine>>>,
    up: AtomicBool,
    /// The holder runs the next call, and its answer never arrives.
    lose_next_answer: AtomicBool,
}

impl PairedLink {
    fn new(from: &Arc<Machine>) -> Arc<Self> {
        Arc::new(Self {
            from: Arc::clone(from),
            holder: Mutex::new(None),
            up: AtomicBool::new(true),
            lose_next_answer: AtomicBool::new(false),
        })
    }

    fn follow(&self, holder: Option<&Arc<Machine>>) {
        *self.holder.lock().unwrap() = holder.cloned();
    }

    fn set_up(&self, up: bool) {
        self.up.store(up, Ordering::SeqCst);
    }
}

async fn answer_of(response: axum::response::Response) -> Result<Value, RequestFailure> {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("peer answer body");
    let body: Value = serde_json::from_slice(&bytes).expect("peer answer json");
    if status.is_success() {
        return Ok(body);
    }
    let code = body["error"]["code"].as_str().expect("an error code");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    Err(RequestFailure::new(code, message.to_owned()))
}

#[async_trait]
impl HolderChannel for PairedLink {
    fn holder(&self) -> Option<Holder> {
        self.holder.lock().unwrap().as_ref().map(|holder| Holder {
            machine_id: Some(holder.id.to_owned()),
            label: Some(holder.label.to_owned()),
        })
    }

    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure> {
        let holder = self
            .holder
            .lock()
            .unwrap()
            .clone()
            .expect("only a standby sends to a holder");
        if !self.up.load(Ordering::SeqCst) {
            return Err(link_cut());
        }
        let answer = match call {
            HolderCall::Chat(op) => {
                answer_of(run_for_peer(&HubOf(holder), self.from.id.to_owned(), op).await).await
            }
            HolderCall::MemorySync(mut request) => {
                request.from_machine_id = self.from.id.to_owned();
                MemoryOf(holder)
                    .apply_exchange(request)
                    .await
                    .map(|answer| serde_json::to_value(answer).expect("exchange answer"))
            }
            other => panic!("supervisor chat and memory send no {other:?}"),
        };
        if self.lose_next_answer.swap(false, Ordering::SeqCst) {
            return Err(link_cut());
        }
        answer
    }
}

/// One daemon: its machine, the backends its chat route reaches and its link to the holder.
struct Node {
    machine: Arc<Machine>,
    hub: HubOf,
    memory: MemoryOf,
    link: Arc<PairedLink>,
    events: Arc<Mutex<Vec<ChatEvent>>>,
    sink: Box<EventSink<'static>>,
}

impl Node {
    async fn new(root: &Path, id: &'static str, label: &'static str) -> Self {
        let machine = Machine::new(root, id, label).await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        Self {
            hub: HubOf(Arc::clone(&machine)),
            memory: MemoryOf(Arc::clone(&machine)),
            link: PairedLink::new(&machine),
            machine,
            events,
            sink: Box::new(move |event| seen.lock().unwrap().push(event)),
        }
    }

    fn route(&self) -> ChatRoute<'_> {
        ChatRoute {
            chat: &self.hub,
            memory: &self.memory,
            holder: &*self.link,
            outbox: &self.machine.outbox,
            machine_id: self.machine.id.to_owned(),
            events: &*self.sink,
        }
    }

    async fn op(&self, raw: Value) -> Result<Value, RequestFailure> {
        let op: ChatOp = serde_json::from_value(raw).expect("a chat op");
        dispatch(&self.route(), op, ChatCaller::Owner).await
    }

    async fn send(&self, thread_id: &str, request_id: &str) -> Result<Value, RequestFailure> {
        self.op(json!({
            "op": "sendTurn",
            "threadId": thread_id,
            "input": {"prompt": format!("prompt {request_id}"), "requestId": request_id, "timeoutSecs": 30},
        }))
        .await
    }

    async fn remember(&self, memory_id: &str, content: &str) -> Value {
        self.op(json!({
            "op": "putMemory",
            "input": {"memoryId": memory_id, "scope": "all_projects", "content": content},
        }))
        .await
        .expect("memory written")
    }

    async fn queued(&self) -> Vec<String> {
        self.machine
            .outbox
            .entries()
            .await
            .expect("outbox")
            .into_iter()
            .map(|entry| entry.request_id)
            .collect()
    }

    /// `(hostId of the stamp, content)` of every assistant turn in `thread_id`, oldest first.
    async fn assistant_turns(&self, thread_id: &str) -> Vec<(String, String)> {
        let detail = self
            .op(json!({"op": "threadDetail", "threadId": thread_id}))
            .await
            .expect("thread detail");
        detail["turns"]
            .as_array()
            .expect("turns")
            .iter()
            .filter(|turn| turn["role"] == "assistant")
            .map(|turn| {
                (
                    turn["stamp"]["hostId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    turn["content"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }
}

/// Two machines under one temp root, `a` holding the lease with a real hub, a `/bin/sh` harness
/// that logs each run to `runs` and echoes its prompt and memory context, and one thread.
struct Pair {
    _root: tempfile::TempDir,
    runs: PathBuf,
    a: Node,
    b: Node,
    thread_id: String,
}

impl Pair {
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let runs = root.path().join("harness-runs.log");
        let a = Node::new(root.path(), A, "Desk A").await;
        let b = Node::new(root.path(), B, "Desk B").await;
        a.machine.open_hub().await;
        b.link.follow(Some(&a.machine));
        a.op(json!({
            "op": "upsertHarness",
            "input": {
                "id": "echo", "name": "Echo", "kind": "custom", "command": "/bin/sh",
                "args": [
                    "-c",
                    "echo \"$FERRYX_SUPERVISOR_TURN_ID\" >> \"$0\"; cat; printf '\\n%s' \"$FERRYX_SUPERVISOR_SYSTEM_CONTEXT\"",
                    runs.to_string_lossy(),
                ],
            },
        }))
        .await
        .expect("harness registered on the holder");
        let thread = a
            .op(json!({"op": "createThread", "input": {"title": "Chat", "harnessId": "echo"}}))
            .await
            .expect("thread created on the holder");
        let thread_id = thread["threadId"].as_str().expect("threadId").to_owned();
        Self {
            _root: root,
            runs,
            a,
            b,
            thread_id,
        }
    }

    /// Harness processes started so far, on any machine.
    fn harness_runs(&self) -> usize {
        std::fs::read_to_string(&self.runs)
            .map(|log| log.lines().count())
            .unwrap_or(0)
    }
}

async fn memories(store: &MemoryStore) -> Vec<SyncedMemory> {
    sync::query_memories(
        store,
        &MemoryQuery {
            include_deleted: true,
            limit: Some(500),
            ..MemoryQuery::default()
        },
    )
    .await
    .expect("memories")
}

async fn has_memory(store: &MemoryStore, memory_id: &str) -> bool {
    sync::get_memory(store, memory_id)
        .await
        .expect("memory read")
        .is_some()
}

/// The driver's real ledger, telling the test each time a round's answer was recorded here.
struct SignalledLedger {
    inner: StoreLedger,
    completed: Arc<Notify>,
}

#[async_trait]
impl ExchangeLedger for SignalledLedger {
    type Round = PreparedExchange;

    fn request(round: &PreparedExchange) -> &MemoryExchangeRequest {
        StoreLedger::request(round)
    }

    async fn prepare(&self, holder: &str) -> Result<PreparedExchange, RequestFailure> {
        self.inner.prepare(holder).await
    }

    async fn complete(
        &self,
        round: PreparedExchange,
        answer: MemoryExchangeResponse,
    ) -> Result<RoundRecord, RequestFailure> {
        let record = self.inner.complete(round, answer).await;
        self.completed.notify_one();
        record
    }

    async fn fail(&self, holder: &str, error: &str) {
        self.inner.fail(holder, error).await;
    }
}

/// Starts `node`'s memory exchange driver over its link; the returned `Notify` fires after each
/// recorded round.
fn spawn_driver(node: &Node) -> (tokio::task::JoinHandle<()>, Arc<Notify>) {
    let completed = Arc::new(Notify::new());
    let link = Arc::clone(&node.link);
    let (_, stop) = tokio::sync::watch::channel(false);
    let driver = Driver {
        channel: Arc::clone(&node.link) as Arc<dyn HolderChannel>,
        ledger: Arc::new(SignalledLedger {
            inner: StoreLedger::over(node.machine.memory.clone(), node.machine.id, 50),
            completed: Arc::clone(&completed),
        }),
        paired: Box::new(move || link.up.load(Ordering::SeqCst)),
        on_applied: Box::new(|_| {}),
        wake: Arc::new(Notify::new()),
        status: Arc::new(Mutex::new(SyncStatus::default())),
        stop,
    };
    (tokio::spawn(driver.run()), completed)
}

async fn all_present(stores: &[&MemoryStore], ids: &[&str]) -> bool {
    for store in stores {
        for id in ids {
            if !has_memory(store, id).await {
                return false;
            }
        }
    }
    true
}

/// Waits (bounded) until every store in `stores` has every memory in `ids`.
async fn converge(completed: &Notify, stores: &[&MemoryStore], ids: &[&str]) {
    tokio::time::timeout(CONVERGE, async {
        while !all_present(stores, ids).await {
            completed.notified().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("memories {ids:?} did not converge within {CONVERGE:?}"));
}

#[tokio::test]
async fn a_standby_send_runs_on_the_holder_and_a_queued_send_is_delivered_once() {
    let pair = Pair::new().await;

    let sent = pair
        .b
        .send(&pair.thread_id, "req-live")
        .await
        .expect("sent");
    assert_eq!(sent["status"], "completed", "{sent}");
    assert_eq!(sent["replayed"], false);
    assert_eq!(sent["stamp"]["hostId"], A, "the holder executed the turn");
    assert_eq!(pair.harness_runs(), 1);
    assert!(
        !pair.b.machine.hub_dir().join("hub.sqlite").exists(),
        "the standby never opened a hub"
    );
    let reply = sent["assistantTurn"]["content"].as_str().expect("a reply");
    assert!(reply.contains("prompt req-live"), "{reply}");
    assert_eq!(
        pair.a.assistant_turns(&pair.thread_id).await,
        vec![(A.to_owned(), reply.to_owned())]
    );

    pair.b.link.set_up(false);
    let queued = pair
        .b
        .send(&pair.thread_id, "req-cut")
        .await
        .expect("queued");
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["holderMachineId"], A);
    assert_eq!(pair.b.queued().await, ["req-cut"]);
    let waiting = drain(&pair.b.route()).await.expect("drain while cut");
    assert!(
        matches!(waiting.as_slice(), [(id, Delivery::Waiting(_))] if id == "req-cut"),
        "{waiting:?}"
    );
    assert_eq!(pair.harness_runs(), 1, "nothing ran while the link was cut");

    pair.b.link.set_up(true);
    let delivered = drain(&pair.b.route()).await.expect("drain");
    assert_eq!(delivered, vec![("req-cut".to_owned(), Delivery::Delivered)]);
    assert!(pair.b.queued().await.is_empty());
    assert_eq!(pair.harness_runs(), 2);
    assert!(
        drain(&pair.b.route()).await.expect("drain").is_empty(),
        "a delivered send is not sent again"
    );
    assert_eq!(pair.harness_runs(), 2);
    let turns = pair.a.assistant_turns(&pair.thread_id).await;
    assert_eq!(turns.len(), 2);
    assert!(turns.iter().all(|(host, _)| host == A), "{turns:?}");
    assert!(
        pair.b.events.lock().unwrap().iter().any(|event| *event
            == ChatEvent::OutboxChanged {
                machine_id: B.into(),
                queued: 0,
                failed: 0,
            }),
        "the standby's outbox announced it emptied"
    );
}

#[tokio::test]
async fn a_lost_answer_is_redelivered_and_replayed_without_running_the_harness_again() {
    let pair = Pair::new().await;
    pair.b.link.lose_next_answer.store(true, Ordering::SeqCst);

    let answer = pair
        .b
        .send(&pair.thread_id, "req-lost")
        .await
        .expect("queued");
    assert_eq!(
        answer["status"], "queued",
        "a lost answer reads as a cut link"
    );
    assert_eq!(
        pair.harness_runs(),
        1,
        "the holder ran it before the answer was lost"
    );

    let delivered = drain(&pair.b.route()).await.expect("drain");
    assert_eq!(
        delivered,
        vec![("req-lost".to_owned(), Delivery::Delivered)]
    );
    assert_eq!(
        pair.harness_runs(),
        1,
        "the redelivery was replayed, not run"
    );
    assert_eq!(pair.a.assistant_turns(&pair.thread_id).await.len(), 1);

    let again = pair
        .b
        .send(&pair.thread_id, "req-lost")
        .await
        .expect("replayed");
    assert_eq!(again["status"], "completed");
    assert_eq!(again["replayed"], true);
    assert_eq!(pair.harness_runs(), 1);
}

#[tokio::test]
async fn memory_written_on_a_cut_standby_converges_when_the_link_returns() {
    let pair = Pair::new().await;
    pair.b.link.set_up(false);
    let (driver, completed) = spawn_driver(&pair.b);

    let written = pair.b.remember("mem-standby", "ships on fridays").await;
    assert_eq!(written["memory"]["originHostId"], B);
    pair.a.remember("mem-holder", "deploys from omarchy").await;
    let found = pair
        .b
        .op(json!({"op": "queryMemories", "query": {"q": "fridays"}}))
        .await
        .expect("a cut standby still reads its memory");
    assert_eq!(found["memories"][0]["memoryId"], "mem-standby");
    assert!(!has_memory(&pair.a.machine.memory, "mem-standby").await);

    pair.b.link.set_up(true);
    converge(
        &completed,
        &[&pair.a.machine.memory, &pair.b.machine.memory],
        &["mem-standby", "mem-holder"],
    )
    .await;
    driver.abort();

    let on_holder = sync::get_memory(&pair.a.machine.memory, "mem-standby")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        on_holder.origin_host_id, B,
        "the writer travels with the row"
    );
    assert_eq!(on_holder.content, "ships on fridays");
}

#[tokio::test]
async fn a_takeover_after_a_checkpoint_import_drains_locally_and_memory_survives_both_ways() {
    let pair = Pair::new().await;
    let first = pair
        .b
        .send(&pair.thread_id, "req-before")
        .await
        .expect("sent");
    assert_eq!(first["stamp"]["hostId"], A);

    // The holder becomes unreachable; the standby keeps queuing and remembering.
    pair.b.link.set_up(false);
    pair.b
        .remember("mem-standby", "prefers short answers")
        .await;
    let queued = pair
        .b
        .send(&pair.thread_id, "req-queued")
        .await
        .expect("queued");
    assert_eq!(queued["status"], "queued");

    // The holder's last checkpoint, then memory it writes after that checkpoint.
    let archive = pair.a.machine.data.join("checkpoint.tar.zst");
    let pool_a = pair.a.machine.hub_pool().expect("the holder's hub");
    ferryx_hub::checkpoint::export(
        &pool_a,
        &ferryx_hub::checkpoint::ExportRequest::new(
            pair.a.machine.hub_dir(),
            A.to_owned(),
            archive.clone(),
            ferryx_hub::checkpoint_import::default_private_writer(),
        ),
    )
    .await
    .expect("checkpoint exported");
    pair.a
        .remember("mem-after-checkpoint", "release on tuesdays")
        .await;
    pair.a.machine.close_hub().await;

    // The standby is promoted with that checkpoint.
    let before_import = memories(&pair.b.machine.memory).await;
    std::fs::create_dir_all(pair.b.machine.hub_dir()).unwrap();
    ferryx_hub::checkpoint_import::import(
        &archive,
        &pair.b.machine.hub_dir(),
        B,
        &[ferryx_hub::checkpoint::PairedHostMapping {
            host_id: "paired-a".into(),
            machine_id: A.into(),
        }],
        ferryx_hub::checkpoint_import::ImportOptions {
            memory_root: pair.b.machine.data.join("memory-agents"),
            env_file: pair.b.machine.hub_dir().join("env"),
            profile_omo_jsonc: None,
            now_ts: NOW,
            write_private: ferryx_hub::checkpoint_import::default_private_writer(),
        },
    )
    .await
    .expect("checkpoint imported");
    pair.b.machine.open_hub().await;
    pair.b.link.follow(None);
    assert_eq!(
        memories(&pair.b.machine.memory).await,
        before_import,
        "the import and the hub open left the memory store as it was"
    );
    assert_eq!(
        pair.b.queued().await,
        ["req-queued"],
        "the outbox outlived the import"
    );

    let drained = drain(&pair.b.route()).await.expect("drain");
    assert_eq!(
        drained,
        vec![("req-queued".to_owned(), Delivery::Delivered)]
    );
    assert!(pair.b.queued().await.is_empty());
    let turns = pair.b.assistant_turns(&pair.thread_id).await;
    let hosts: Vec<&str> = turns.iter().map(|(host, _)| host.as_str()).collect();
    assert_eq!(
        hosts,
        [A, B],
        "the checkpoint brought the holder's turn; the queued one ran here"
    );

    let next = pair
        .b
        .send(&pair.thread_id, "req-next")
        .await
        .expect("sent");
    assert_eq!(next["status"], "completed", "{next}");
    assert_eq!(next["stamp"]["hostId"], B, "the new holder executed it");
    let recalled: Vec<&str> = next["recalledMemories"]
        .as_array()
        .expect("recalledMemories")
        .iter()
        .filter_map(|memory| memory["memoryId"].as_str())
        .collect();
    assert!(recalled.contains(&"mem-standby"), "{recalled:?}");
    assert!(
        next["assistantTurn"]["content"]
            .as_str()
            .is_some_and(|reply| reply.contains("prefers short answers")),
        "the harness was handed the memory: {next}"
    );
    assert_eq!(
        pair.harness_runs(),
        3,
        "before, queued and next ran once each"
    );

    // The old holder comes back as a standby of the new one.
    pair.a.link.follow(Some(&pair.b.machine));
    pair.a.link.set_up(true);
    let (driver, completed) = spawn_driver(&pair.a);
    converge(
        &completed,
        &[&pair.a.machine.memory, &pair.b.machine.memory],
        &["mem-after-checkpoint", "mem-standby"],
    )
    .await;
    driver.abort();
    let arrived = sync::get_memory(&pair.b.machine.memory, "mem-after-checkpoint")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(arrived.origin_host_id, A);
    assert!(
        pair.a.machine.hub_pool().is_none(),
        "the old holder rejoined without a hub"
    );
}
