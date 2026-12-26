use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

use ferryx_hub::supervisor_chat::ops::PutMemoryInput;
use ferryx_hub::sync::{MemoryQuery, MemoryScope, MemoryWriteInput, SyncedMemory};
use tokio::sync::mpsc;

use super::*;
use crate::hub_runtime::holder_link::Holder;

type Answer = Box<dyn Fn() -> Result<Value, RequestFailure> + Send + Sync>;

/// A holder that answers memory rounds from a script, then from `fallback`, and reports every
/// round it was sent with the (paused) time it arrived.
struct FakeChannel {
    holder: Mutex<Option<String>>,
    script: Mutex<VecDeque<Result<Value, RequestFailure>>>,
    fallback: Mutex<Answer>,
    sent: mpsc::UnboundedSender<(Instant, MemoryExchangeRequest)>,
}

#[async_trait]
impl HolderChannel for FakeChannel {
    fn holder(&self) -> Option<Holder> {
        self.holder
            .lock()
            .unwrap()
            .clone()
            .map(|machine_id| Holder {
                machine_id: Some(machine_id),
                label: None,
            })
    }

    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure> {
        let HolderCall::MemorySync(request) = call else {
            panic!("the memory driver sent a non-memory call: {call:?}");
        };
        self.sent.send((Instant::now(), request)).unwrap();
        let scripted = self.script.lock().unwrap().pop_front();
        scripted.unwrap_or_else(|| (*self.fallback.lock().unwrap())())
    }
}

/// Pushes nothing, resumes the pull where the last answer ended, counts pulled rows as applied
/// and keeps every failure it was told of. No I/O, so paused time only moves on the driver's
/// own timers.
#[derive(Default)]
struct FakeLedger {
    pulled_through: Mutex<i64>,
    failures: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl ExchangeLedger for FakeLedger {
    type Round = MemoryExchangeRequest;

    fn request(round: &MemoryExchangeRequest) -> &MemoryExchangeRequest {
        round
    }

    async fn prepare(&self, _holder: &str) -> Result<MemoryExchangeRequest, RequestFailure> {
        Ok(MemoryExchangeRequest {
            from_machine_id: "mach-standby".into(),
            pushed: Vec::new(),
            pull_since: *self.pulled_through.lock().unwrap(),
            limit: None,
            supervisor_id: None,
            agent_memory: None,
        })
    }

    async fn complete(
        &self,
        _round: MemoryExchangeRequest,
        answer: MemoryExchangeResponse,
    ) -> Result<RoundRecord, RequestFailure> {
        *self.pulled_through.lock().unwrap() = answer.rows_through;
        Ok(RoundRecord {
            applied: answer.rows.len(),
            more: answer.more,
        })
    }

    async fn fail(&self, holder: &str, error: &str) {
        self.failures
            .lock()
            .unwrap()
            .push((holder.to_owned(), error.to_owned()));
    }
}

fn row(id: &str, revision: i64, origin: &str) -> SyncedMemory {
    SyncedMemory {
        memory_id: id.into(),
        scope: MemoryScope::AllProjects,
        project_binding: None,
        thread_id: None,
        content: format!("memory {id}"),
        origin_host_id: origin.into(),
        edited_by_user: true,
        deleted: false,
        revision,
        content_sha256: String::new(),
        updated_at: "2026-12-16T00:00:00Z".into(),
    }
}

fn page(rows: usize, rows_through: i64, more: bool) -> Result<Value, RequestFailure> {
    Ok(serde_json::to_value(MemoryExchangeResponse {
        applied: 0,
        skipped: 0,
        rejected_secrets: 0,
        rows: (0..rows)
            .map(|index| {
                row(
                    &format!("mem-{rows_through}-{index}"),
                    rows_through,
                    "mach-holder",
                )
            })
            .collect(),
        rows_through,
        more,
        supervisor_id: None,
        agent_memory: None,
    })
    .unwrap())
}

fn unreachable() -> Result<Value, RequestFailure> {
    Err(RequestFailure::new(
        "UNAVAILABLE",
        "the holder is unreachable",
    ))
}

fn outdated() -> Result<Value, RequestFailure> {
    Err(RequestFailure::new(
        ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED,
        "the holder predates supervisorMemorySyncV1",
    ))
}

struct Harness {
    channel: Arc<FakeChannel>,
    ledger: Arc<FakeLedger>,
    paired: Arc<AtomicBool>,
    wake: Arc<Notify>,
    status: Arc<Mutex<SyncStatus>>,
    sent: mpsc::UnboundedReceiver<(Instant, MemoryExchangeRequest)>,
    applied: mpsc::UnboundedReceiver<usize>,
    start: Instant,
}

impl Harness {
    fn new(holder: Option<&str>, paired: bool, fallback: Answer) -> (Self, Driver<FakeLedger>) {
        let (sent_tx, sent) = mpsc::unbounded_channel();
        let (applied_tx, applied) = mpsc::unbounded_channel();
        let channel = Arc::new(FakeChannel {
            holder: Mutex::new(holder.map(str::to_owned)),
            script: Mutex::default(),
            fallback: Mutex::new(fallback),
            sent: sent_tx,
        });
        let ledger = Arc::new(FakeLedger::default());
        let paired = Arc::new(AtomicBool::new(paired));
        let wake = Arc::new(Notify::new());
        let status = Arc::new(Mutex::new(SyncStatus::default()));
        let link = Arc::clone(&paired);
        let (_stop_tx, stop) = watch::channel(false);
        let driver = Driver {
            channel: channel.clone(),
            ledger: Arc::clone(&ledger),
            paired: Box::new(move || link.load(Ordering::SeqCst)),
            on_applied: Box::new(move |count| applied_tx.send(count).unwrap()),
            wake: Arc::clone(&wake),
            status: Arc::clone(&status),
            stop,
        };
        let harness = Self {
            channel,
            ledger,
            paired,
            wake,
            status,
            sent,
            applied,
            start: Instant::now(),
        };
        (harness, driver)
    }

    fn spawn(holder: Option<&str>, paired: bool, fallback: Answer) -> Self {
        let (harness, driver) = Self::new(holder, paired, fallback);
        tokio::spawn(driver.run());
        harness
    }

    /// The next round the holder received, within a bounded (virtual) wait.
    async fn next_round(&mut self) -> (Duration, MemoryExchangeRequest) {
        let (at, request) = tokio::time::timeout(Duration::from_secs(600), self.sent.recv())
            .await
            .expect("a round within 600 s")
            .expect("driver alive");
        (at - self.start, request)
    }

    fn set_holder(&self, holder: Option<&str>) {
        *self.channel.holder.lock().unwrap() = holder.map(str::to_owned);
    }

    fn outdated(&self) -> Option<String> {
        self.status.lock().unwrap().holder_outdated.clone()
    }

    fn failures(&self) -> Vec<(String, String)> {
        self.ledger.failures.lock().unwrap().clone()
    }
}

#[tokio::test(start_paused = true)]
async fn a_standby_exchanges_at_start_after_a_debounced_local_write_and_on_the_tick() {
    let mut h = Harness::spawn(Some("mach-holder"), true, Box::new(|| page(0, 0, false)));

    let (at, request) = h.next_round().await;
    assert_eq!(
        at,
        Duration::ZERO,
        "a followed holder is exchanged with at once"
    );
    assert_eq!(request.from_machine_id, "mach-standby");

    // A burst of local writes is one round, one debounce after the first write.
    h.wake.notify_one();
    h.wake.notify_one();
    let (at, _) = h.next_round().await;
    assert_eq!(at, DEBOUNCE);

    let (at, _) = h.next_round().await;
    assert_eq!(
        at, TICK,
        "with nothing else to do the tick runs the next round"
    );
    assert!(h.failures().is_empty());
}

#[tokio::test(start_paused = true)]
async fn failed_rounds_back_off_from_one_second_doubling_to_thirty() {
    let mut h = Harness::spawn(Some("mach-holder"), true, Box::new(unreachable));

    let mut times = Vec::new();
    for _ in 0..8 {
        times.push(h.next_round().await.0.as_secs());
    }
    let gaps: Vec<u64> = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(times[0], 0);
    assert_eq!(gaps, [1, 2, 4, 8, 16, 30, 30]);
    let failures = h.failures();
    assert!(failures.len() >= 7, "{failures:?}");
    assert_eq!(
        failures[0],
        (
            "mach-holder".to_owned(),
            "UNAVAILABLE: the holder is unreachable".to_owned()
        ),
        "each failed round is recorded against the holder"
    );

    // A local write during the backoff does not jump the queue.
    h.wake.notify_one();
    let (at, _) = h.next_round().await;
    assert_eq!(at.as_secs() - times[7], 30);
}

#[tokio::test(start_paused = true)]
async fn the_holder_never_initiates_and_a_new_holder_is_exchanged_with_at_once() {
    let mut h = Harness::spawn(None, false, Box::new(|| page(0, 0, false)));

    // Holding the lease (no holder to follow): no round through two ticks or after a write.
    h.wake.notify_one();
    tokio::time::sleep(TICK * 2 + WATCH).await;
    assert!(h.sent.try_recv().is_err(), "the holder does not initiate");

    let followed_at = Instant::now() - h.start;
    h.set_holder(Some("mach-holder"));
    let (at, _) = h.next_round().await;
    assert!(
        at - followed_at <= WATCH,
        "a role change is seen within one watch"
    );

    let changed_at = Instant::now() - h.start;
    h.set_holder(Some("mach-holder-2"));
    let (at, _) = h.next_round().await;
    assert!(
        at - changed_at <= WATCH,
        "a holder change is seen within one watch"
    );
}

#[tokio::test(start_paused = true)]
async fn the_link_coming_up_runs_a_round() {
    let mut h = Harness::spawn(Some("mach-holder"), false, Box::new(|| page(0, 0, false)));
    assert_eq!(h.next_round().await.0, Duration::ZERO);

    h.paired.store(true, Ordering::SeqCst);
    let (at, _) = h.next_round().await;
    assert!(
        at <= WATCH,
        "link up is seen within one watch, not at the tick: {at:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_holder_without_the_capability_is_skipped_and_reported_once() {
    let mut h = Harness::spawn(Some("mach-old"), true, Box::new(outdated));

    assert_eq!(h.next_round().await.0, Duration::ZERO);
    h.wake.notify_one();
    tokio::time::sleep(TICK * 2 + WATCH).await;
    assert!(
        h.sent.try_recv().is_err(),
        "no retry, tick or write round reaches a holder without supervisorMemorySyncV1"
    );
    assert_eq!(h.outdated().as_deref(), Some("mach-old"));
    assert!(h.failures().is_empty(), "skipping is not a failure");

    *h.channel.fallback.lock().unwrap() = Box::new(|| page(0, 0, false));
    let changed_at = Instant::now() - h.start;
    h.set_holder(Some("mach-new"));
    let (at, _) = h.next_round().await;
    assert!(at - changed_at <= WATCH);
    assert_eq!(h.outdated(), None);
}

#[tokio::test]
async fn one_round_pages_while_more_and_emits_memory_changed_once() {
    let (mut h, driver) = Harness::new(Some("mach-holder"), true, Box::new(|| page(0, 9, false)));
    h.channel.script.lock().unwrap().extend([
        page(2, 4, true),
        page(1, 7, true),
        page(0, 7, false),
    ]);

    assert_eq!(driver.round("mach-holder").await.unwrap(), 3);
    let pulls: Vec<i64> = std::iter::from_fn(|| h.sent.try_recv().ok())
        .map(|(_, request)| request.pull_since)
        .collect();
    assert_eq!(
        pulls,
        [0, 4, 7],
        "each page resumes where the last one ended"
    );
    assert_eq!(
        h.applied.try_recv().ok(),
        Some(3),
        "one memoryChanged for the round"
    );
    assert!(h.applied.try_recv().is_err());

    assert_eq!(driver.round("mach-holder").await.unwrap(), 0);
    assert!(
        h.applied.try_recv().is_err(),
        "a round that applied nothing emits nothing"
    );
}

/// Answers like [`FakeChannel`], but the holder is someone else by the time the answer is back.
struct SwitchingChannel(Arc<FakeChannel>);

#[async_trait]
impl HolderChannel for SwitchingChannel {
    fn holder(&self) -> Option<Holder> {
        self.0.holder()
    }

    async fn send(&self, call: HolderCall) -> Result<Value, RequestFailure> {
        let answer = self.0.send(call).await;
        *self.0.holder.lock().unwrap() = Some("mach-b".into());
        answer
    }
}

#[tokio::test]
async fn an_answer_from_a_holder_that_changed_in_flight_is_not_recorded() {
    let (h, driver) = Harness::new(Some("mach-a"), true, Box::new(|| page(3, 5, false)));
    let driver = Driver {
        channel: Arc::new(SwitchingChannel(Arc::clone(&h.channel))),
        ..driver
    };

    assert_eq!(driver.round("mach-a").await.unwrap(), 0);
    assert_eq!(*h.ledger.pulled_through.lock().unwrap(), 0);
}

async fn put(store: &MemoryStore, id: &str, content: &str) -> SyncedMemory {
    sync::put_memory(
        store,
        MemoryWriteInput {
            memory_id: Some(id.into()),
            scope: MemoryScope::AllProjects,
            project_binding: None,
            thread_id: None,
            content: content.into(),
            origin_host_id: "mach-standby".into(),
            edited_by_user: true,
        },
    )
    .await
    .unwrap()
}

/// The driver's real ledger against a real holder store: pages until caught up, never sends the
/// holder's rows back, and a second round moves nothing.
#[tokio::test]
async fn the_store_ledger_converges_with_a_holder_store_in_pages() {
    let standby = MemoryStore::in_memory().await.unwrap();
    let holder = MemoryStore::in_memory().await.unwrap();
    for (id, content) in [
        ("mem-a", "likes tabs"),
        ("mem-b", "ships fridays"),
        ("mem-c", "rust 1.98"),
    ] {
        put(&standby, id, content).await;
    }
    sync::put_memory(
        &holder,
        MemoryWriteInput {
            memory_id: Some("mem-h".into()),
            scope: MemoryScope::AllProjects,
            project_binding: None,
            thread_id: None,
            content: "deploys from omarchy".into(),
            origin_host_id: "mach-holder".into(),
            edited_by_user: true,
        },
    )
    .await
    .unwrap();
    let ledger = StoreLedger::over(standby.clone(), "mach-standby", 2);

    let mut pushed = Vec::new();
    let mut applied = 0;
    for _ in 0..10 {
        let round = ledger.prepare("mach-holder").await.unwrap();
        let request = StoreLedger::request(&round).clone();
        assert!(request.pushed.len() <= 2, "one page at most");
        pushed.extend(request.pushed.iter().map(|m| m.memory_id.clone()));
        let answer = sync::apply_exchange(&holder, request).await.unwrap();
        let record = ledger.complete(round, answer).await.unwrap();
        applied += record.applied;
        if !record.more {
            break;
        }
    }
    pushed.sort();
    assert_eq!(
        pushed,
        ["mem-a", "mem-b", "mem-c"],
        "the holder's row is never sent back"
    );
    assert_eq!(applied, 1, "the holder's row was merged here");
    assert!(sync::get_memory(&standby, "mem-h").await.unwrap().is_some());
    for id in ["mem-a", "mem-b", "mem-c"] {
        assert!(
            sync::get_memory(&holder, id).await.unwrap().is_some(),
            "{id}"
        );
    }

    let round = ledger.prepare("mach-holder").await.unwrap();
    let request = StoreLedger::request(&round).clone();
    assert!(request.pushed.is_empty(), "nothing left to push");
    let answer = sync::apply_exchange(&holder, request).await.unwrap();
    assert!(answer.rows.is_empty(), "nothing left to pull");
    let record = ledger.complete(round, answer).await.unwrap();
    assert_eq!(
        record,
        RoundRecord {
            applied: 0,
            more: false
        }
    );

    ledger.fail("mach-holder", "UNAVAILABLE: gone").await;
    let peers = sync::list_sync_peers(&standby).await.unwrap();
    assert_eq!(peers[0].peer_machine_id, "mach-holder");
    assert_eq!(peers[0].last_error.as_deref(), Some("UNAVAILABLE: gone"));
}

/// A standby has no installed hub machine id (the hub's `local`), yet every memory write the
/// daemon serves is stamped with this machine's real lease id, through the hub's own function.
#[tokio::test]
async fn a_standby_stamps_memory_writes_with_its_lease_machine_id() {
    let store = MemoryStore::in_memory().await.unwrap();
    let default_bot = SupervisorId::default();
    set_store_for(&default_bot, Some(store.clone()));
    set_active_bot(Some(default_bot.clone()));
    use_test_lease_machine_id(Some("mach-standby-real"));
    let backend = StoreMemoryBackend;
    let (put, forgot) = ops::scope_machine_id(ops::UNLEASED_MACHINE_ID.to_owned(), async {
        let put = backend
            .run(
                serde_json::from_value(json!({
                    "op": "putMemory",
                    "input": {"scope": "all_projects", "content": "deploys from omarchy"}
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let id = put["memory"]["memoryId"].as_str().unwrap().to_owned();
        let forgot = backend
            .run(ChatOp::ForgetMemory { memory_id: id })
            .await
            .unwrap();
        (put, forgot)
    })
    .await;
    use_test_lease_machine_id(None);
    set_store_for(&default_bot, None);
    set_active_bot(None);

    assert_eq!(put["memory"]["originHostId"], "mach-standby-real");
    let id = put["memory"]["memoryId"].as_str().unwrap();
    assert_eq!(forgot, json!({"forgotten": true, "memoryId": id}));
    let tombstone = sync::get_memory(&store, id).await.unwrap().unwrap();
    assert!(tombstone.deleted);
    assert_eq!(tombstone.origin_host_id, "mach-standby-real");
    assert_ne!(tombstone.origin_host_id, ops::UNLEASED_MACHINE_ID);
}

/// Without a store the generation never serves the memory left in `hub.sqlite`: reads and
/// writes fail, and the open failure is in the status.
#[tokio::test]
async fn a_generation_without_a_store_serves_no_memory_from_hub_sqlite() {
    let default_bot = SupervisorId::default();
    set_store_for(&default_bot, None);
    set_active_bot(None);
    let hub_pool = ferryx_hub::storage::memory().await.unwrap();
    // The old fallback: `hub.sqlite`'s own memory table answers reads.
    let legacy = ferryx_hub::sync::MemoryStore::from_hub_pool(hub_pool.clone());
    assert!(sync::query_memories(&legacy, &Default::default())
        .await
        .is_ok());

    let served = on_generation_open(
        &hub_pool,
        &ferryx_hub::supervisor_home::SupervisorId::default(),
    )
    .await;

    let read = sync::query_memories(&served, &Default::default()).await;
    assert!(read.is_err(), "an unavailable store reads nothing");
    let failure = ops::hub_failure(read.unwrap_err());
    assert_eq!(failure.code, "STORAGE");
    let write = ops::run_memory_op(
        &served,
        serde_json::from_value(json!({
            "op": "putMemory",
            "input": {"scope": "all_projects", "content": "lost"}
        }))
        .unwrap(),
        "mach-standby",
    )
    .await
    .unwrap_err();
    assert_eq!(write.code, "STORAGE");
    let error = status().store_error.expect("the open failure is reported");
    assert_eq!(error.code, "SUPERVISOR_UNAVAILABLE");
}

/// `hub.memorySync`: the outdated holder and the peers with their last error, camelCase.
#[tokio::test]
async fn the_snapshot_reports_an_outdated_holder_and_the_sync_peers() {
    let store = MemoryStore::in_memory().await.unwrap();
    sync::record_exchange_failure(&store, "mach-holder", "SUPERVISOR_HOLDER_OUTDATED: old")
        .await
        .unwrap();
    let status = SyncStatus {
        holder_outdated: Some("mach-holder".into()),
        ..SyncStatus::default()
    };
    let memory_sync = snapshot_of(status, Some(&store)).await;
    assert_eq!(memory_sync["status"]["holderOutdated"], "mach-holder");
    assert_eq!(memory_sync["status"]["storeError"], Value::Null);
    assert_eq!(memory_sync["peers"][0]["peerMachineId"], "mach-holder");
    assert_eq!(
        memory_sync["peers"][0]["lastError"],
        "SUPERVISOR_HOLDER_OUTDATED: old"
    );
    assert_eq!(
        snapshot_of(SyncStatus::default(), None).await["peers"],
        json!([])
    );

    let hub = super::super::panel::snapshot_hub(
        json!({ "available": true }),
        &ferryx_hub::control::LiveLease::default(),
        memory_sync.clone(),
    );
    assert_eq!(hub["memorySync"], memory_sync);
    assert_eq!(hub["available"], true);
}

#[tokio::test]
async fn a_new_generation_is_handed_this_machines_store() {
    let store = MemoryStore::in_memory().await.unwrap();
    put(&store, "mem-kept", "the store, not hub.sqlite").await;
    let default_bot = SupervisorId::default();
    set_store_for(&default_bot, Some(store));
    set_active_bot(Some(default_bot.clone()));
    let hub_pool = ferryx_hub::storage::memory().await.unwrap();

    let served = on_generation_open(
        &hub_pool,
        &ferryx_hub::supervisor_home::SupervisorId::default(),
    )
    .await;
    set_store_for(&default_bot, None);
    set_active_bot(None);

    assert!(sync::get_memory(&served, "mem-kept")
        .await
        .unwrap()
        .is_some());
    put(&served, "mem-new", "written through the generation").await;
}

#[tokio::test]
async fn a_store_file_opens_owner_only_and_reopens_with_its_rows() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("data").join(STORE_FILE);
    let store = open_store_at(&path).await.unwrap();
    put(&store, "mem-disk", "survives a reopen").await;
    drop(store);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let reopened = open_store_at(&path).await.unwrap();
    assert!(sync::get_memory(&reopened, "mem-disk")
        .await
        .unwrap()
        .is_some());
}

/// Even sharing the hub directory, the staged checkpoint swap moves only `hub.sqlite*`.
#[tokio::test]
async fn a_staged_checkpoint_swap_never_moves_the_store() {
    let hub = tempfile::tempdir().unwrap();
    let live = hub.path().join("hub.sqlite");
    let incoming = hub.path().join(ferryx_hub::checkpoint_import::INCOMING_DB);
    for database in [&live, &incoming] {
        let pool = ferryx_hub::storage::connect(database).await.unwrap();
        ferryx_hub::storage::close_fully(&pool).await;
    }
    std::fs::write(hub.path().join(STORE_FILE), b"memory store").unwrap();

    let pool = ferryx_hub::checkpoint_import::open_with_staged_swap(&live, 1_800_000_000)
        .await
        .unwrap();
    ferryx_hub::storage::close_fully(&pool).await;

    assert!(!incoming.exists(), "the swap ran");
    assert_eq!(
        std::fs::read(hub.path().join(STORE_FILE)).unwrap(),
        b"memory store"
    );
}

fn bot(raw: &str) -> SupervisorId {
    SupervisorId::parse(raw).unwrap()
}

#[test]
fn store_paths_match_d23_for_default_and_named_bots() {
    let data = Path::new("/tmp/ferryx-data");
    assert_eq!(
        store_path_in(data, &SupervisorId::default()),
        data.join("supervisor-memory.sqlite")
    );
    assert_eq!(
        store_path_in(data, &bot("work")),
        data.join("supervisor-memory-work.sqlite")
    );
    assert_eq!(
        store_path_in(data, &bot("home-2")),
        data.join("supervisor-memory-home-2.sqlite")
    );
}

#[test]
fn memory_group_follows_hosted_bot_sync_group_or_refuses_bad_file() {
    let work = bot("work");
    let lab = bot("lab");
    assert_eq!(
        memory_group_from(Ok(MachineSupervisors::default())),
        MemoryGroup::Bot {
            bot: SupervisorId::default(),
            hosted: true,
        }
    );
    assert_eq!(
        memory_group_from(Ok(MachineSupervisors::single(
            Some(work.clone()),
            Some(work.clone()),
        ))),
        MemoryGroup::Bot {
            bot: work.clone(),
            hosted: true,
        }
    );
    assert_eq!(
        memory_group_from(Ok(MachineSupervisors::multi(
            vec![work.clone(), lab.clone()],
            Some(lab.clone()),
        ))),
        MemoryGroup::Bot {
            bot: lab.clone(),
            hosted: true,
        }
    );
    assert_eq!(
        memory_group_from(Ok(MachineSupervisors::single(None, Some(lab.clone())))),
        MemoryGroup::Bot {
            bot: lab,
            hosted: false,
        }
    );
    assert_eq!(
        memory_group_from(Ok(MachineSupervisors::single(None, None))),
        MemoryGroup::None
    );
    let missing = ferryx_hub::supervisor_home::load_supervisors_in(
        &tempfile::tempdir().unwrap().path().join("bad-dir"),
    );
    assert!(missing.is_ok());
    let dir = tempfile::tempdir().unwrap();
    let cfg = ferryx_hub::supervisor_home::supervisors_file_in(dir.path());
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(&cfg, "{corrupt json").unwrap();
    let corrupt = memory_group_from(ferryx_hub::supervisor_home::load_supervisors_in(dir.path()));
    assert!(matches!(
        corrupt,
        MemoryGroup::Unreadable {
            code: "SUPERVISORS_FILE_CORRUPT",
            ..
        }
    ));
}

/// Two bots write disjoint SQLite memory files on disk, and peer exchange for bot A never reads
/// bot B's rows or falls back to another bot's store.
#[tokio::test]
async fn two_bots_write_disjoint_memory_dbs_and_sync_never_crosses_bots() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let default_bot = SupervisorId::default();
    let work_bot = bot("work");
    let default_path = store_path_in(&data, &default_bot);
    let work_path = store_path_in(&data, &work_bot);
    assert_ne!(default_path, work_path);

    let default_store = open_store_at(&default_path).await.unwrap();
    let work_store = open_store_at(&work_path).await.unwrap();
    put(&default_store, "mem-default", "default secret note").await;
    put(&work_store, "mem-work", "work secret note").await;
    drop(default_store);
    drop(work_store);

    // Reopen from disk to prove the two files hold disjoint rows.
    let default_store = open_store_at(&default_path).await.unwrap();
    let work_store = open_store_at(&work_path).await.unwrap();
    assert!(sync::get_memory(&default_store, "mem-work")
        .await
        .unwrap()
        .is_none());
    assert!(sync::get_memory(&work_store, "mem-default")
        .await
        .unwrap()
        .is_none());

    set_store_for(&default_bot, Some(default_store));
    set_store_for(&work_bot, Some(work_store));
    let backend = StoreMemoryBackend;

    let work_answer = backend
        .apply_exchange(MemoryExchangeRequest {
            from_machine_id: "peer-work".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: Some("work".into()),
            agent_memory: None,
        })
        .await
        .unwrap();
    assert_eq!(work_answer.supervisor_id.as_deref(), Some("work"));
    let work_ids: Vec<&str> = work_answer
        .rows
        .iter()
        .map(|row| row.memory_id.as_str())
        .collect();
    assert_eq!(work_ids, ["mem-work"]);

    let default_answer = backend
        .apply_exchange(MemoryExchangeRequest {
            from_machine_id: "peer-default".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: None,
            agent_memory: None,
        })
        .await
        .unwrap();
    assert_eq!(default_answer.supervisor_id.as_deref(), Some("default"));
    let default_ids: Vec<&str> = default_answer
        .rows
        .iter()
        .map(|row| row.memory_id.as_str())
        .collect();
    assert_eq!(default_ids, ["mem-default"]);

    // Host holding only `default` refuses `work` with SUPERVISOR_NOT_HOSTED (409).
    set_store_for(&work_bot, None);
    let refused_work = backend
        .apply_exchange(MemoryExchangeRequest {
            from_machine_id: "peer-work".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: Some("work".into()),
            agent_memory: None,
        })
        .await
        .unwrap_err();
    assert_eq!(refused_work.code, super::super::SUPERVISOR_NOT_HOSTED);
    assert_eq!(refused_work.status, 409);

    // Host holding only `work` refuses absent (`default`) and explicit `default`.
    set_store_for(&default_bot, None);
    set_store_for(&work_bot, Some(open_store_at(&work_path).await.unwrap()));
    for req_bot in [None, Some("default".to_owned())] {
        let refused_default = backend
            .apply_exchange(MemoryExchangeRequest {
                from_machine_id: "peer-default".into(),
                pushed: Vec::new(),
                pull_since: 0,
                limit: None,
                supervisor_id: req_bot,
                agent_memory: None,
            })
            .await
            .unwrap_err();
        assert_eq!(refused_default.code, super::super::SUPERVISOR_NOT_HOSTED);
        assert_eq!(refused_default.status, 409);
    }

    let invalid = backend
        .apply_exchange(MemoryExchangeRequest {
            from_machine_id: "peer".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: Some("../bad".into()),
            agent_memory: None,
        })
        .await
        .unwrap_err();
    assert_eq!(invalid.code, "INVALID_REQUEST");
    assert_eq!(invalid.status, 400);

    set_store_for(&work_bot, None);
    set_active_bot(None);
}

#[tokio::test]
async fn driver_refuses_answer_from_another_bot_and_never_merges_it() {
    let work_bot = bot("work");
    let work_store = MemoryStore::in_memory().await.unwrap();
    let ledger = Arc::new(StoreLedger::over_bot(
        work_bot.clone(),
        work_store.clone(),
        "mach-work",
        10,
    ));
    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    let foreign_row = row("from-default", 5, "mach-default");
    let channel = Arc::new(FakeChannel {
        holder: Mutex::new(Some("mach-holder".into())),
        script: Mutex::new(VecDeque::from([
            // Older responder omitting supervisorId (treated as `default`).
            Ok(serde_json::to_value(MemoryExchangeResponse {
                applied: 0,
                skipped: 0,
                rejected_secrets: 0,
                rows: vec![foreign_row.clone()],
                rows_through: 5,
                more: false,
                supervisor_id: None,
                agent_memory: None,
            })
            .unwrap()),
            // Responder answering for a different bot.
            Ok(serde_json::to_value(MemoryExchangeResponse {
                applied: 0,
                skipped: 0,
                rejected_secrets: 0,
                rows: vec![foreign_row.clone()],
                rows_through: 5,
                more: false,
                supervisor_id: Some("home".into()),
                agent_memory: None,
            })
            .unwrap()),
            // Responder answering for the same bot.
            Ok(serde_json::to_value(MemoryExchangeResponse {
                applied: 0,
                skipped: 0,
                rejected_secrets: 0,
                rows: vec![row("from-work", 6, "mach-holder")],
                rows_through: 6,
                more: false,
                supervisor_id: Some("work".into()),
                agent_memory: None,
            })
            .unwrap()),
        ])),
        fallback: Mutex::new(Box::new(unreachable)),
        sent: sent_tx,
    });
    let (_stop_tx, stop) = watch::channel(false);
    let driver = Driver {
        channel,
        ledger,
        paired: Box::new(|| true),
        on_applied: Box::new(|_| {}),
        wake: Arc::new(Notify::new()),
        status: Arc::new(Mutex::new(SyncStatus::default())),
        stop,
    };

    for _ in 0..2 {
        let err = driver.round("mach-holder").await.unwrap_err();
        let RoundError::Failed(failure) = err else {
            panic!("expected RoundError::Failed, got {err:?}");
        };
        assert_eq!(failure.code, super::super::SUPERVISOR_NOT_HOSTED);
        let (_, sent) = sent_rx.recv().await.unwrap();
        assert_eq!(sent.supervisor_id.as_deref(), Some("work"));
    }
    assert!(sync::get_memory(&work_store, "from-default")
        .await
        .unwrap()
        .is_none());

    let applied = driver.round("mach-holder").await.unwrap();
    assert_eq!(applied, 1);
    assert!(sync::get_memory(&work_store, "from-work")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn driver_skips_holder_that_refuses_peer_too_old() {
    let too_old = || {
        Err(RequestFailure::new(
            ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD,
            "the holder predates supervisorBotsV1",
        ))
    };
    let (harness, driver) = Harness::new(Some("mach-holder"), true, Box::new(too_old));
    assert!(matches!(
        driver.round("mach-holder").await,
        Err(RoundError::Skipped)
    ));
    assert_eq!(
        harness.status.lock().unwrap().holder_outdated.as_deref(),
        Some("mach-holder")
    );
}

#[tokio::test]
async fn driver_rejects_null_non_string_and_overlong_supervisor_id_responses() {
    let overlong = "a".repeat(ferryx_hub::supervisor_home::MAX_SUPERVISOR_ID_LEN + 1);
    for bad in [
        json!(null),
        json!(123),
        json!(true),
        json!(["default"]),
        json!("../escape"),
        json!(overlong),
    ] {
        let answer = json!({
            "applied": 0,
            "skipped": 0,
            "rejectedSecrets": 0,
            "rows": [],
            "rowsThrough": 1,
            "more": false,
            "supervisorId": bad,
        });
        let (mut harness, driver) = Harness::new(
            Some("mach-holder"),
            true,
            Box::new(move || Ok(answer.clone())),
        );
        let err = driver.round("mach-holder").await.unwrap_err();
        assert!(
            matches!(err, RoundError::Failed(ref f) if f.code == "INTERNAL"),
            "bad={bad}: {err:?}"
        );
        assert!(harness.applied.try_recv().is_err());
    }
}

fn write_supervisors(home: &Path, json: Value) {
    let path = ferryx_hub::supervisor_home::supervisors_file_in(home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
}

#[tokio::test]
async fn switch_a_to_b_evicts_a_store_and_peer_exchange_for_a_gets_409_while_b_works() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let data = root.path().join("data");
    use_test_paths(Some((home.clone(), data.clone())));
    use_test_lease_machine_id(Some("mach-host"));

    let alpha = bot("alpha");
    let beta = bot("beta");
    write_supervisors(&home, json!({ "hostedBot": "alpha" }));
    reload_active_bot().await.unwrap();
    assert_eq!(active_bot(), Some(alpha.clone()));

    let backend = StoreMemoryBackend;
    backend
        .run(ChatOp::PutMemory {
            input: PutMemoryInput {
                memory_id: Some("mem-alpha".into()),
                scope: MemoryScope::AllProjects,
                project_binding: None,
                thread_id: None,
                content: "alpha only memory".into(),
                edited_by_user: true,
            },
        })
        .await
        .unwrap();
    let alpha_store_before_switch = current_store_for(&alpha).unwrap();

    // Switch alpha -> beta on disk and reload.
    write_supervisors(&home, json!({ "hostedBot": "beta" }));
    reload_active_bot().await.unwrap();
    assert_eq!(active_bot(), Some(beta.clone()));
    assert!(current_store_for(&alpha).is_none());
    assert!(current_store_for(&beta).is_some());

    backend
        .run(ChatOp::PutMemory {
            input: PutMemoryInput {
                memory_id: Some("mem-beta".into()),
                scope: MemoryScope::AllProjects,
                project_binding: None,
                thread_id: None,
                content: "beta only memory".into(),
                edited_by_user: true,
            },
        })
        .await
        .unwrap();

    // Peer exchange for the previous bot `alpha` fails closed with 409 SUPERVISOR_NOT_HOSTED.
    let err = backend
        .apply_exchange(MemoryExchangeRequest {
            from_machine_id: "peer-alpha".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: Some("alpha".into()),
            agent_memory: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, super::super::SUPERVISOR_NOT_HOSTED);
    assert_eq!(err.status, 409);

    // Peer exchange for `beta` succeeds and serves only `beta`.
    let beta_answer = backend
        .apply_exchange(MemoryExchangeRequest {
            from_machine_id: "peer-beta".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: Some("beta".into()),
            agent_memory: None,
        })
        .await
        .unwrap();
    assert_eq!(beta_answer.supervisor_id.as_deref(), Some("beta"));
    let beta_ids: Vec<&str> = beta_answer
        .rows
        .iter()
        .map(|row| row.memory_id.as_str())
        .collect();
    assert_eq!(beta_ids, ["mem-beta"]);

    // An exchange already past the store lookup finishes into its own bot's store, never beta's.
    let late_row = row("late-alpha", 9, "peer-alpha");
    sync::apply_exchange(
        &alpha_store_before_switch,
        MemoryExchangeRequest {
            from_machine_id: "peer-alpha".into(),
            pushed: vec![late_row],
            pull_since: 0,
            limit: None,
            supervisor_id: Some("alpha".into()),
            agent_memory: None,
        },
    )
    .await
    .unwrap();
    assert!(sync::get_memory(&alpha_store_before_switch, "late-alpha")
        .await
        .unwrap()
        .is_some());
    assert!(
        sync::get_memory(&current_store_for(&beta).unwrap(), "late-alpha")
            .await
            .unwrap()
            .is_none()
    );

    // Idempotent reload keeps beta active with its store intact.
    reload_active_bot().await.unwrap();
    assert_eq!(active_bot(), Some(beta.clone()));
    assert!(current_store_for(&beta).is_some());

    write_supervisors(&home, json!({ "hostedBot": null, "memorySyncGroup": null }));
    reload_active_bot().await.unwrap();
    use_test_lease_machine_id(None);
    use_test_paths(None);
}

#[tokio::test]
async fn switch_to_none_and_corrupt_file_fail_closed_after_default_was_open() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let data = root.path().join("data");
    std::fs::create_dir_all(&home).unwrap();
    use_test_paths(Some((home.clone(), data.clone())));

    let default_bot = SupervisorId::default();
    // Missing supervisors.json resolves to `default`.
    reload_active_bot().await.unwrap();
    assert_eq!(active_bot(), Some(default_bot.clone()));
    assert!(current_store().is_some());
    status_arc_for(&default_bot).lock().unwrap().holder_outdated = Some("mach-old".into());
    assert_eq!(status().holder_outdated.as_deref(), Some("mach-old"));

    // Switch to hostedBot=null, memorySyncGroup=null -> fails closed.
    write_supervisors(&home, json!({ "hostedBot": null, "memorySyncGroup": null }));
    reload_active_bot().await.unwrap();
    assert_eq!(active_bot(), None);
    assert!(current_store().is_none());
    assert!(current_store_for(&default_bot).is_none());
    assert_eq!(status(), SyncStatus::default());

    let backend = StoreMemoryBackend;
    assert!(backend
        .run(ChatOp::QueryMemories {
            query: MemoryQuery::default(),
        })
        .await
        .is_err());
    let refused = backend
        .apply_exchange(MemoryExchangeRequest {
            from_machine_id: "peer".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: None,
            agent_memory: None,
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code, super::super::SUPERVISOR_NOT_HOSTED);
    assert_eq!(refused.status, 409);

    let hub_pool = ferryx_hub::storage::memory().await.unwrap();
    let gen_store = on_generation_open(
        &hub_pool,
        &ferryx_hub::supervisor_home::SupervisorId::default(),
    )
    .await;
    assert!(sync::get_memory(&gen_store, "anything").await.is_err());

    // Re-open default by deleting supervisors.json, set outdated status, then corrupt the file.
    std::fs::remove_file(ferryx_hub::supervisor_home::supervisors_file_in(&home)).unwrap();
    reload_active_bot().await.unwrap();
    assert_eq!(active_bot(), Some(default_bot.clone()));
    status_arc_for(&default_bot).lock().unwrap().holder_outdated = Some("mach-old".into());

    let cfg = ferryx_hub::supervisor_home::supervisors_file_in(&home);
    std::fs::write(&cfg, "{corrupt json").unwrap();
    let err = reload_active_bot().await.unwrap_err();
    assert_eq!(err.code, "SUPERVISORS_FILE_CORRUPT");
    assert_eq!(active_bot(), None);
    assert!(current_store().is_none());
    assert!(current_store_for(&default_bot).is_none());
    assert_eq!(status().holder_outdated, None);
    assert_eq!(
        status().store_error.as_ref().map(|e| e.code.as_str()),
        Some("SUPERVISORS_FILE_CORRUPT")
    );
    // The memory panel learns why it is empty.
    let shown = backend
        .run(ChatOp::QueryMemories {
            query: MemoryQuery::default(),
        })
        .await
        .unwrap();
    assert_eq!(shown["memories"], json!([]));
    assert_eq!(
        shown["sync"]["status"]["storeError"]["code"],
        "SUPERVISORS_FILE_CORRUPT"
    );
    let refused = backend
        .apply_exchange(MemoryExchangeRequest {
            from_machine_id: "peer".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: None,
            agent_memory: None,
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code, super::super::SUPERVISOR_NOT_HOSTED);
    let gen_store = on_generation_open(
        &hub_pool,
        &ferryx_hub::supervisor_home::SupervisorId::default(),
    )
    .await;
    assert!(sync::get_memory(&gen_store, "anything").await.is_err());

    use_test_paths(None);
}

#[tokio::test]
async fn bot_switch_stops_old_driver_before_starting_new_driver() {
    #[derive(Debug, PartialEq, Eq)]
    enum DriverEvent {
        Started(String),
        Round(String),
        Stopped(String),
    }

    async fn next_driver_event(rx: &mut mpsc::UnboundedReceiver<DriverEvent>) -> DriverEvent {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("driver signal must arrive promptly")
            .expect("event channel open")
    }

    struct BlockingChannel {
        bot: String,
        entered: mpsc::UnboundedSender<DriverEvent>,
        gate: Arc<Notify>,
    }

    #[async_trait]
    impl HolderChannel for BlockingChannel {
        fn holder(&self) -> Option<Holder> {
            Some(Holder {
                machine_id: Some("mach-holder".into()),
                label: None,
            })
        }

        async fn send(&self, _call: HolderCall) -> Result<Value, RequestFailure> {
            let _ = self.entered.send(DriverEvent::Round(self.bot.clone()));
            self.gate.notified().await;
            Ok(serde_json::to_value(MemoryExchangeResponse {
                applied: 0,
                skipped: 0,
                rejected_secrets: 0,
                rows: Vec::new(),
                rows_through: 0,
                more: false,
                supervisor_id: Some(self.bot.clone()),
                agent_memory: None,
            })
            .unwrap())
        }
    }

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let data = root.path().join("data");
    use_test_paths(Some((home.clone(), data.clone())));

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let round_gate = Arc::new(Notify::new());
    let starter: TestDriverStarter = Arc::new({
        let events_tx = events_tx.clone();
        let round_gate = Arc::clone(&round_gate);
        move |bot_id, stop| {
            let store =
                current_store_for(&bot_id).expect("store must be open before driver starts");
            let bot_name = bot_id.as_str().to_owned();
            let events_tx = events_tx.clone();
            let channel = Arc::new(BlockingChannel {
                bot: bot_name.clone(),
                entered: events_tx.clone(),
                gate: Arc::clone(&round_gate),
            });
            let ledger = Arc::new(StoreLedger::over_bot(
                bot_id.clone(),
                store,
                "mach-self",
                10,
            ));
            let driver = Driver {
                channel,
                ledger,
                paired: Box::new(|| true),
                on_applied: Box::new(|_| {}),
                wake: wake_for(&bot_id),
                status: status_arc_for(&bot_id),
                stop,
            };
            tokio::spawn(async move {
                let _ = events_tx.send(DriverEvent::Started(bot_name.clone()));
                driver.run().await;
                let _ = events_tx.send(DriverEvent::Stopped(bot_name));
            })
        }
    });
    use_test_driver_starter(Some(starter));

    write_supervisors(&home, json!({ "hostedBot": "alpha" }));
    reload_active_bot().await.unwrap();
    assert_eq!(
        next_driver_event(&mut events_rx).await,
        DriverEvent::Started("alpha".into())
    );
    // Wait until alpha's driver is actively blocked inside `channel.send`.
    assert_eq!(
        next_driver_event(&mut events_rx).await,
        DriverEvent::Round("alpha".into())
    );

    // Idempotent reload while alpha is active must not restart its driver.
    reload_active_bot().await.unwrap();
    assert!(events_rx.try_recv().is_err());

    // Switch alpha -> beta while alpha is blocked in flight: alpha stops before beta starts.
    write_supervisors(&home, json!({ "hostedBot": "beta" }));
    reload_active_bot().await.unwrap();
    assert_eq!(
        next_driver_event(&mut events_rx).await,
        DriverEvent::Stopped("alpha".into())
    );
    assert_eq!(
        next_driver_event(&mut events_rx).await,
        DriverEvent::Started("beta".into())
    );
    assert_eq!(
        next_driver_event(&mut events_rx).await,
        DriverEvent::Round("beta".into())
    );

    // Switch beta -> none stops beta's driver cleanly.
    write_supervisors(&home, json!({ "hostedBot": null, "memorySyncGroup": null }));
    reload_active_bot().await.unwrap();
    assert_eq!(
        next_driver_event(&mut events_rx).await,
        DriverEvent::Stopped("beta".into())
    );

    use_test_driver_starter(None);
    use_test_paths(None);
}

#[tokio::test]
async fn an_unhosted_machine_in_a_sync_group_reloads_that_groups_store() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    use_test_paths(Some((home.clone(), root.path().join("data"))));
    write_supervisors(
        &home,
        json!({ "hostedBot": null, "memorySyncGroup": "alpha" }),
    );

    reload_active_bot().await.unwrap();

    assert_eq!(active_bot(), Some(bot("alpha")));
    assert!(current_store_for(&bot("alpha")).is_some());
}

#[tokio::test]
async fn a_generation_opens_the_memory_store_of_its_own_non_default_bot_only() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    use_test_paths(Some((home.clone(), root.path().join("data"))));
    write_supervisors(&home, json!({ "hostedBot": "alpha" }));
    let hub_pool = ferryx_hub::storage::memory().await.unwrap();

    let served = on_generation_open(&hub_pool, &bot("alpha")).await;
    put(&served, "mem-alpha", "alpha only").await;
    let stored = current_store_for(&bot("alpha")).unwrap();
    let rows = ferryx_hub::sync::query_memories(&stored, &MemoryQuery::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);

    // The bot changed after this generation read it: it gets no store to write to.
    let stale = on_generation_open(&hub_pool, &bot("beta")).await;
    let refused = ferryx_hub::sync::query_memories(&stale, &MemoryQuery::default()).await;
    assert!(refused.is_err());
}

/// Switches the hosted bot while the call is in flight.
struct SwitchBotMidSend {
    home: std::path::PathBuf,
}

#[async_trait::async_trait]
impl HolderChannel for SwitchBotMidSend {
    fn holder(&self) -> Option<Holder> {
        None
    }

    async fn send(&self, _call: HolderCall) -> Result<Value, RequestFailure> {
        write_supervisors(&self.home, json!({ "hostedBot": "beta" }));
        reload_active_bot().await.unwrap();
        Ok(json!({}))
    }
}

#[tokio::test]
async fn an_answer_that_arrives_after_a_bot_switch_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    use_test_paths(Some((home.clone(), root.path().join("data"))));
    write_supervisors(&home, json!({ "hostedBot": "alpha" }));
    reload_active_bot().await.unwrap();
    let channel = BotBoundHolderChannel {
        bot: bot("alpha"),
        inner: std::sync::Arc::new(SwitchBotMidSend { home }),
    };

    let refused = channel
        .send(HolderCall::Chat(ChatOp::ListThreads {
            query: Default::default(),
        }))
        .await
        .unwrap_err();

    assert_eq!(refused.code, crate::hub_runtime::SUPERVISOR_NOT_HOSTED);
}

#[tokio::test]
async fn a_machine_in_a_group_without_a_hosted_bot_runs_its_driver_until_the_group_ends() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    use_test_paths(Some((home.clone(), root.path().join("data"))));
    let (started, mut seen) = mpsc::unbounded_channel();
    use_test_driver_starter(Some(Arc::new(move |bot, mut stop| {
        started.send(bot).unwrap();
        tokio::spawn(async move { wait_stop(&mut stop).await })
    })));

    write_supervisors(
        &home,
        json!({ "hostedBot": null, "memorySyncGroup": "alpha" }),
    );
    reload_active_bot().await.unwrap();
    assert_eq!(seen.try_recv(), Ok(bot("alpha")));
    reload_active_bot().await.unwrap();
    assert!(
        seen.try_recv().is_err(),
        "the driver of the group runs already"
    );

    // Hosting the bot reaches the holder another way, so it is another driver.
    write_supervisors(&home, json!({ "hostedBot": "alpha" }));
    reload_active_bot().await.unwrap();
    assert_eq!(seen.try_recv(), Ok(bot("alpha")));

    write_supervisors(&home, json!({ "hostedBot": null, "memorySyncGroup": null }));
    reload_active_bot().await.unwrap();
    assert!(driver_running_for(None));
    use_test_driver_starter(None);
    use_test_paths(None);
}

fn agent_row(key: &str, content: &str, origin: &str) -> sync::AgentMemoryRow {
    sync::AgentMemoryRow {
        id: sync::AgentMemoryKey {
            identity_key: "p-1".into(),
            kind: "file".into(),
            key: key.into(),
        },
        content: content.into(),
        content_sha256: ferryx_hub::usage::sha256_hex(content),
        parent_sha256: None,
        deleted: false,
        origin_machine: origin.into(),
        hlc: format!("0000000000001.000000.{origin}"),
        supersedes: Vec::new(),
        revision: 1,
    }
}

async fn woken(wake: &Notify) -> bool {
    tokio::select! {
        biased;
        () = wake.notified() => true,
        () = std::future::ready(()) => false,
    }
}

/// Item 5 of todo 12: rows that arrive on either side of a round wake that side's agent driver.
#[tokio::test]
async fn agent_rows_that_arrive_wake_the_agent_driver_and_other_rounds_do_not() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    use_test_paths(Some((home.clone(), root.path().join("data"))));
    write_supervisors(&home, json!({ "hostedBot": "alpha" }));
    reload_active_bot().await.unwrap();
    let alpha = bot("alpha");
    status_arc_for(&alpha).lock().unwrap().harnesses = vec![HarnessStatus {
        harness: "fake".into(),
        enabled: true,
        ..HarnessStatus::default()
    }];
    let agent = wakes_for(&alpha).agent;
    let request = |harness: &str, rows| MemoryExchangeRequest {
        from_machine_id: "mach-b".into(),
        pushed: Vec::new(),
        pull_since: 0,
        limit: None,
        supervisor_id: Some("alpha".into()),
        agent_memory: Some(sync::AgentMemoryOffer {
            harnesses: vec![sync::AgentMemoryPush {
                harness: harness.into(),
                pull_since: 0,
                rows,
            }],
        }),
    };

    // The holder serves a peer.
    let backend = StoreMemoryBackend;
    backend
        .apply_exchange(request("fake", Vec::new()))
        .await
        .unwrap();
    backend
        .apply_exchange(request("other", vec![agent_row("x", "text", "mach-b")]))
        .await
        .unwrap();
    assert!(!woken(&agent).await);
    backend
        .apply_exchange(request("fake", vec![agent_row("x", "text", "mach-b")]))
        .await
        .unwrap();
    assert!(woken(&agent).await);

    // A member pulls from its holder.
    let holder = MemoryStore::in_memory().await.unwrap();
    let harnesses = ["fake".to_owned()];
    sync::apply_exchange_with(
        &holder,
        request("fake", vec![agent_row("y", "from c", "mach-b")]),
        &harnesses,
    )
    .await
    .unwrap();
    let ledger = StoreLedger::over_bot(
        alpha.clone(),
        current_store_for(&alpha).unwrap(),
        "mach-self",
        10,
    );
    let round = ledger.prepare("mach-holder").await.unwrap();
    let answer =
        sync::apply_exchange_with(&holder, StoreLedger::request(&round).clone(), &harnesses)
            .await
            .unwrap();
    assert_eq!(ledger.complete(round, answer).await.unwrap().applied, 1);
    assert!(woken(&agent).await);

    let shown = snapshot().await;
    assert_eq!(shown["status"]["harnesses"][0]["harness"], "fake");
    assert_eq!(shown["agentMemory"][0]["memories"], 2);
    assert_eq!(shown["status"]["holderUnsupported"], json!([]));

    // A holder that does not sync the harness, and the memory panel's read of all this.
    let round = ledger.prepare("mach-holder").await.unwrap();
    let answer = sync::apply_exchange_with(&holder, StoreLedger::request(&round).clone(), &[])
        .await
        .unwrap();
    ledger.complete(round, answer).await.unwrap();
    let panel = backend
        .run(ChatOp::QueryMemories {
            query: MemoryQuery::default(),
        })
        .await
        .unwrap();
    assert_eq!(
        panel["sync"]["status"]["holderUnsupported"],
        json!(["fake"])
    );
    assert_eq!(panel["sync"], snapshot().await);
    use_test_paths(None);
}
