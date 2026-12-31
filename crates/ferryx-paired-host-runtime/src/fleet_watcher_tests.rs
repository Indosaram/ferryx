use super::*;
use ferryx_hub_proto::supervisor::panel_contract::{
    Attention, AttentionAxes, AttentionGroup, AttentionOwnership,
};
use serde_json::json;
use std::collections::VecDeque;
use std::path::Path;
use tokio::sync::{mpsc, Semaphore};

const HOST: &str = "https://relay.ferryx.dev/host/peer-1";
const LABEL: &str = "Peer One";
const OWN: &str = "peer-own";
const WAIT: Duration = Duration::from_secs(600);

enum Plan {
    Accept,
    Refuse(AttachError),
    Hang,
}

struct Fake {
    hosts: parking_lot::Mutex<Option<Vec<WatchedHost>>>,
    sessions: parking_lot::Mutex<Vec<Value>>,
    reads: parking_lot::Mutex<HashMap<String, Value>>,
    list_gate: parking_lot::Mutex<Option<Arc<Semaphore>>>,
    list_refusal: parking_lot::Mutex<Option<String>>,
    read_gate: parking_lot::Mutex<Option<Arc<Semaphore>>>,
    plans: parking_lot::Mutex<VecDeque<Plan>>,
    refuse_all: parking_lot::Mutex<Option<AttachError>>,
    sockets: parking_lot::Mutex<Vec<mpsc::UnboundedSender<String>>>,
    list_calls: watch::Sender<usize>,
    read_calls: watch::Sender<Vec<String>>,
    attaches: watch::Sender<Vec<Instant>>,
}

impl Fake {
    fn new(sessions: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            hosts: parking_lot::Mutex::new(Some(vec![WatchedHost {
                host_id: HOST.into(),
                label: LABEL.into(),
                online: true,
            }])),
            sessions: parking_lot::Mutex::new(sessions),
            reads: parking_lot::Mutex::new(HashMap::new()),
            list_gate: parking_lot::Mutex::new(None),
            list_refusal: parking_lot::Mutex::new(None),
            read_gate: parking_lot::Mutex::new(None),
            plans: parking_lot::Mutex::new(VecDeque::new()),
            refuse_all: parking_lot::Mutex::new(None),
            sockets: parking_lot::Mutex::new(Vec::new()),
            list_calls: watch::channel(0).0,
            read_calls: watch::channel(Vec::new()).0,
            attaches: watch::channel(Vec::new()).0,
        })
    }

    fn set_online(&self, online: bool) {
        if let Some(hosts) = self.hosts.lock().as_mut() {
            hosts[0].online = online;
        }
    }

    fn send(&self, frame: Value) {
        self.send_text(frame.to_string());
    }

    fn send_text(&self, text: String) {
        self.sockets
            .lock()
            .last()
            .expect("an open socket")
            .send(text)
            .expect("the watcher holds the socket");
    }

    fn close_newest_socket(&self) {
        self.sockets.lock().pop();
    }

    async fn attached(&self, count: usize) -> Instant {
        let mut attaches = self.attaches.subscribe();
        let attaches = tokio::time::timeout(WAIT, attaches.wait_for(|at| at.len() >= count))
            .await
            .expect("the attach within the wait")
            .expect("open");
        attaches[count - 1]
    }

    async fn listed(&self, count: usize) {
        let mut calls = self.list_calls.subscribe();
        tokio::time::timeout(WAIT, calls.wait_for(|calls| *calls >= count))
            .await
            .expect("the list within the wait")
            .expect("open");
    }

    fn lists(&self) -> usize {
        *self.list_calls.borrow()
    }

    fn read_ids(&self) -> Vec<String> {
        self.read_calls.borrow().clone()
    }
}

async fn pass(gate: Option<Arc<Semaphore>>) -> Result<(), String> {
    if let Some(gate) = gate {
        drop(gate.acquire().await.map_err(|_| "closed".to_owned())?);
    }
    Ok(())
}

#[async_trait]
impl FleetTransport for Fake {
    async fn hosts(&self) -> Option<Vec<WatchedHost>> {
        self.hosts.lock().clone()
    }

    async fn list(&self, host_id: &str) -> Result<Value, String> {
        assert_eq!(host_id, HOST);
        self.list_calls.send_modify(|calls| *calls += 1);
        let gate = self.list_gate.lock().clone();
        pass(gate).await?;
        if let Some(code) = self.list_refusal.lock().clone() {
            return Err(code);
        }
        let sessions = self.sessions.lock().clone();
        Ok(json!({ "sessions": sessions }))
    }

    async fn read(&self, host_id: &str, session_id: &str) -> Result<Value, String> {
        assert_eq!(host_id, HOST);
        self.read_calls
            .send_modify(|calls| calls.push(session_id.to_owned()));
        let gate = self.read_gate.lock().clone();
        pass(gate).await?;
        let session = self.reads.lock().get(session_id).cloned();
        session
            .map(|session| json!({ "session": session }))
            .ok_or_else(|| "NOT_FOUND".to_owned())
    }

    async fn attach(&self, host_id: &str) -> Result<HostEvents, AttachError> {
        assert_eq!(host_id, HOST);
        self.attaches.send_modify(|at| at.push(Instant::now()));
        let refuse_all = self.refuse_all.lock().clone();
        let plan = self.plans.lock().pop_front();
        let plan = plan.unwrap_or_else(|| refuse_all.map_or(Plan::Accept, Plan::Refuse));
        match plan {
            Plan::Accept => {}
            Plan::Refuse(error) => return Err(error),
            Plan::Hang => std::future::pending::<()>().await,
        }
        let (sender, receiver) = mpsc::unbounded_channel::<String>();
        self.sockets.lock().push(sender);
        Ok(HostEvents {
            own_host_id: Some(OWN.into()),
            frames: Box::pin(futures_util::stream::unfold(
                receiver,
                |mut receiver| async move { receiver.recv().await.map(|frame| (frame, receiver)) },
            )),
        })
    }
}

fn entry(id: &str, state: &str, prompt: Option<&str>) -> Value {
    let attention = Attention::of(AttentionAxes {
        demand: if prompt.is_some() {
            AttentionDemand::Question
        } else {
            AttentionDemand::None
        },
        activity: if state == "working" {
            AttentionActivity::Working
        } else {
            AttentionActivity::Stopped
        },
        completion: AttentionCompletion::None,
        read: AttentionRead::Unread,
        ownership: AttentionOwnership::Owner,
    });
    let mut value = json!({
        "sessionId": id, "state": state, "stateSource": "provider", "cwd": "/work/ferryx",
        "agent": "claude", "observedAt": 1_000, "attention": attention,
    });
    if let Some(prompt) = prompt {
        value["pending"] = json!({
            "id": prompt, "kind": "question", "question": format!("Question {prompt}?"),
            "options": [{"label": "Yes"}, {"label": "No"}],
        });
    }
    value
}

fn slim(host: &str, id: &str, state: &str, prompt: Option<&str>) -> Value {
    json!({
        "type": "panel.session", "sequence": 7, "sessionRef": format!("{host}:{id}"),
        "sessionId": id, "state": state, "stateSource": "provider", "tier": "native",
        "promptId": prompt, "kind": null, "screenRevision": null, "stateSince": 100,
        "screenChangedAt": null, "read": false, "completedAtMs": null, "lastSeenAtMs": null,
        "leaseExpiresAtMs": null,
    })
}

fn boundary_of(ids: &[&str], completeness: &str) -> Value {
    let sessions: Vec<Value> = ids
        .iter()
        .map(|id| json!({"target": {"machineId": "m-1", "daemonEpoch": "1", "sessionId": id}}))
        .collect();
    json!({
        "sequence": "1", "revision": "1", "type": "inventoryInvalidated", "reason": "subscribe",
        "payload": {"completeness": completeness, "sessions": {
            "revision": "1", "completeness": completeness, "sessions": sessions,
            "unavailableWorkspaceIds": [],
        }},
    })
}

fn boundary(ids: &[&str]) -> Value {
    boundary_of(ids, "complete")
}

fn reference(id: &str) -> SessionRef {
    SessionRef::new(HOST, id)
}

fn start(fake: &Arc<Fake>) -> Arc<PairedFleetWatcher> {
    PairedFleetWatcher::spawn_with(Arc::clone(fake) as Arc<dyn FleetTransport>, None, || true)
}

async fn next(changes: &mut broadcast::Receiver<FleetChange>) -> FleetChange {
    tokio::time::timeout(WAIT, changes.recv())
        .await
        .expect("a change within the wait")
        .expect("the change feed is open")
}

async fn upserted(changes: &mut broadcast::Receiver<FleetChange>) -> FleetSession {
    match next(changes).await {
        FleetChange::Upserted(session) => session,
        other => panic!("expected an upsert, got {other:?}"),
    }
}

async fn connect(
    fake: &Arc<Fake>,
    watcher: &Arc<PairedFleetWatcher>,
    ids: &[&str],
) -> broadcast::Receiver<FleetChange> {
    let mut changes = watcher.subscribe();
    fake.attached(1).await;
    fake.send(boundary(ids));
    for _ in ids {
        let row = upserted(&mut changes).await;
        assert!(!row.stale, "a seeded row is fresh: {row:?}");
    }
    changes
}

fn ids(watcher: &PairedFleetWatcher) -> Vec<String> {
    let mut ids: Vec<String> = watcher
        .snapshot()
        .iter()
        .map(|row| row.session_ref.backend_session_id().to_owned())
        .collect();
    ids.sort();
    ids
}

fn drain(changes: &mut broadcast::Receiver<FleetChange>) -> Vec<FleetChange> {
    std::iter::from_fn(|| changes.try_recv().ok()).collect()
}

/// Paused time fires timers on whole milliseconds, so a delay may land up to a tick late.
fn assert_near(actual: Duration, expected: Duration) {
    assert!(
        actual >= expected && actual <= expected + Duration::from_millis(10),
        "expected {expected:?}, got {actual:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn slim_heartbeat_updates_the_row_in_place_without_a_read() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    let mut heartbeat = slim("local", "s1", "working", None);
    heartbeat["leaseExpiresAtMs"] = json!(50_000);
    fake.send(heartbeat.clone());
    let row = upserted(&mut changes).await;
    assert_eq!(row.lease_expires_at_ms, Some(50_000));
    assert_eq!(row.state, "working");

    // The same heartbeat again changes nothing, so the next change is the longer lease.
    fake.send(heartbeat.clone());
    heartbeat["leaseExpiresAtMs"] = json!(55_000);
    fake.send(heartbeat);
    let row = upserted(&mut changes).await;
    assert_eq!(row.lease_expires_at_ms, Some(55_000));
    assert!(
        fake.read_ids().is_empty(),
        "a heartbeat is never read: {:?}",
        fake.read_ids()
    );

    let mut idle = slim("local", "s1", "idle", None);
    idle["leaseExpiresAtMs"] = json!(55_000);
    idle["completedAtMs"] = json!(60_000);
    fake.send(idle);
    let row = upserted(&mut changes).await;
    assert_eq!(row.state, "idle");
    assert_eq!(row.completed_at_ms, Some(60_000));
    assert_eq!(
        row.attention.expect("attention").group,
        AttentionGroup::Unread
    );
    assert_eq!(fake.lists(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_new_prompt_id_reads_the_session_once() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    fake.reads
        .lock()
        .insert("s1".into(), entry("s1", "blocked", Some("p1")));
    let gate = Arc::new(Semaphore::new(0));
    *fake.read_gate.lock() = Some(Arc::clone(&gate));
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    fake.send(slim("local", "s1", "blocked", Some("p1")));
    let row = upserted(&mut changes).await;
    assert_eq!(
        row.state, "blocked",
        "the slim fields apply while the read runs"
    );
    // The same prompt again, and a heartbeat on it, while the read is in flight.
    fake.send(slim("local", "s1", "blocked", Some("p1")));
    let mut heartbeat = slim("local", "s1", "blocked", Some("p1"));
    heartbeat["leaseExpiresAtMs"] = json!(70_000);
    fake.send(heartbeat.clone());
    assert_eq!(
        upserted(&mut changes).await.lease_expires_at_ms,
        Some(70_000)
    );
    let mut current = entry("s1", "blocked", Some("p1"));
    current["leaseExpiresAtMs"] = json!(70_000);
    fake.reads.lock().insert("s1".into(), current);
    gate.add_permits(2);
    let row = loop {
        let row = upserted(&mut changes).await;
        if fake.read_ids().len() == 2 && row.pending_prompt.is_some() {
            break row;
        }
    };
    let prompt = row.pending_prompt.expect("the read brings the prompt");
    assert_eq!(prompt.prompt_id, "p1");
    assert_eq!(prompt.question, "Question p1?");
    assert_eq!(
        row.lease_expires_at_ms,
        Some(70_000),
        "the newer heartbeat survives the read"
    );
    assert_eq!(
        fake.read_ids(),
        vec!["s1", "s1"],
        "frames during a read cost one more read"
    );
    *fake.read_gate.lock() = None;

    // A frame on the prompt the row already has is not read again; a new prompt is.
    fake.send(heartbeat);
    fake.reads
        .lock()
        .insert("s1".into(), entry("s1", "blocked", Some("p2")));
    fake.send(slim("local", "s1", "blocked", Some("p2")));
    loop {
        let row = upserted(&mut changes).await;
        if row
            .pending_prompt
            .is_some_and(|prompt| prompt.prompt_id == "p2")
        {
            break;
        }
    }
    assert_eq!(fake.read_ids(), vec!["s1", "s1", "s1"]);
}

#[tokio::test(start_paused = true)]
async fn frames_are_remapped_to_the_inventory_host_and_foreign_hosts_are_dropped() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    fake.reads
        .lock()
        .insert("s2".into(), entry("s2", "working", None));
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    // An unseen session on `local` is read once and filed under the inventory host.
    fake.send(slim("local", "s2", "working", None));
    let row = upserted(&mut changes).await;
    assert_eq!(row.session_ref, reference("s2"));
    assert_eq!(row.host_id, HOST);
    assert_eq!(row.host_label, LABEL);

    fake.send(slim("stranger", "s3", "working", None));
    // An owner frame naming the host's own id is taken whole and remapped.
    let labels = HashMap::from([(OWN.to_owned(), "This computer".to_owned())]);
    let owned = |id: &str| {
        merge_sessions(
            &labels,
            &[InventoryEntry {
                host_id: OWN.into(),
                sessions: vec![entry(id, "working", None)],
                error: None,
                stale: false,
            }],
            1,
        )
        .remove(0)
    };
    fake.send(
        json!({"type": "panel.session", "sessionRef": format!("{OWN}:s4"),
        "sessionId": "s4", "state": "working", "session": owned("s4")}),
    );
    let row = upserted(&mut changes).await;
    assert_eq!(row.session_ref, reference("s4"));
    assert_eq!(row.host_label, LABEL);
    fake.send(json!({"type": "panel.session", "sessionRef": "stranger:s5",
        "sessionId": "s5", "state": "working", "session": owned("s5")}));
    fake.send(slim("stranger", "s1", "idle", None));

    let mut marker = slim("local", "s1", "working", None);
    marker["leaseExpiresAtMs"] = json!(1);
    fake.send(marker);
    let row = upserted(&mut changes).await;
    assert_eq!(row.session_ref, reference("s1"));
    assert_eq!(
        row.state, "working",
        "a foreign frame naming s1 changed nothing"
    );
    assert_eq!(row.lease_expires_at_ms, Some(1));
    assert_eq!(fake.read_ids(), vec!["s2"]);
    assert_eq!(ids(&watcher), vec!["s1", "s2", "s4"]);
}

#[tokio::test(start_paused = true)]
async fn a_closed_pane_is_removed_within_two_seconds() {
    let fake = Fake::new(vec![
        entry("s1", "working", None),
        entry("s2", "idle", None),
    ]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1", "s2"]).await;

    let closed = Instant::now();
    fake.send(
        json!({"sequence": "9", "revision": "9", "type": "sessionExited",
        "workspaceId": "w-1", "sessionId": "s1", "payload": {"sessionId": "s1"}}),
    );
    let change = tokio::time::timeout(Duration::from_secs(2), changes.recv())
        .await
        .expect("removed within 2 s")
        .expect("open");
    assert_eq!(change, FleetChange::Removed(reference("s1")));
    assert!(closed.elapsed() < Duration::from_secs(2));
    assert_eq!(ids(&watcher), vec!["s2"]);
}

/// A desktop that another device keeps out of the pane has no other signal of its end, and one that
/// did not open it none of its start.
#[tokio::test(start_paused = true)]
async fn a_pane_that_started_or_ended_is_announced_as_a_pane_change() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let (announce, mut announced) = mpsc::unbounded_channel();
    watcher.set_inventory_sink(Arc::new(move |host_id| {
        let _ = announce.send(host_id.to_owned());
    }));
    let _changes = connect(&fake, &watcher, &["s1"]).await;
    let boundary = tokio::time::timeout(WAIT, announced.recv())
        .await
        .expect("the boundary is announced");
    assert_eq!(boundary.as_deref(), Some(HOST));

    for kind in ["sessionStarted", "sessionExited"] {
        fake.send(json!({"sequence": "9", "revision": "9", "type": kind,
            "workspaceId": "w-1", "sessionId": "s1", "payload": {"sessionId": "s1"}}));
        let change = tokio::time::timeout(Duration::from_secs(2), announced.recv())
            .await
            .expect("announced within 2 s");
        assert_eq!(change.as_deref(), Some(HOST), "{kind}");
    }
}

type Layouts = mpsc::UnboundedReceiver<(String, Option<PairedLayoutChange>)>;

fn layouts(watcher: &PairedFleetWatcher) -> Layouts {
    let (announce, announced) = mpsc::unbounded_channel();
    watcher.set_layout_sink(Arc::new(move |host_id, change| {
        let _ = announce.send((host_id.to_owned(), change));
    }));
    announced
}

/// The next announcement: a document, or `None` for "read every document again".
async fn announced(layouts: &mut Layouts) -> Option<PairedLayoutChange> {
    let (host_id, change) = tokio::time::timeout(WAIT, layouts.recv())
        .await
        .expect("a layout announcement within the wait")
        .expect("the watcher keeps its sink");
    assert_eq!(host_id, HOST);
    change
}

fn layout_frame(payload: Value) -> Value {
    json!({"sequence": "9", "revision": "9", "type": "workspaceLayoutChanged",
        "workspaceId": "w-1", "sessionId": null, "payload": payload})
}

fn layout(worktree_key: Option<&str>, revision: u64) -> Option<PairedLayoutChange> {
    Some(PairedLayoutChange {
        workspace_id: "w-1".into(),
        worktree_key: worktree_key.map(str::to_owned),
        revision,
    })
}

#[tokio::test(start_paused = true)]
async fn a_layout_the_host_wrote_is_relayed_with_its_host_workspace_key_and_revision() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut layouts = layouts(&watcher);
    let _changes = connect(&fake, &watcher, &["s1"]).await;
    assert_eq!(announced(&mut layouts).await, None, "the connection");

    fake.send(layout_frame(
        json!({"worktreeKey": "wt:feature", "revision": "7"}),
    ));
    assert_eq!(announced(&mut layouts).await, layout(Some("wt:feature"), 7));
    fake.send(layout_frame(json!({"worktreeKey": null, "revision": "0"})));
    assert_eq!(announced(&mut layouts).await, layout(None, 0));
    assert_eq!(fake.lists(), 1, "a layout costs no list");
}

#[tokio::test(start_paused = true)]
async fn a_malformed_layout_change_is_ignored_and_the_socket_stays_open() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut layouts = layouts(&watcher);
    let _changes = connect(&fake, &watcher, &["s1"]).await;
    assert_eq!(announced(&mut layouts).await, None, "the connection");

    for payload in [
        json!({"revision": "7"}),
        json!({"worktreeKey": 7, "revision": "7"}),
        json!({"worktreeKey": null}),
        json!({"worktreeKey": null, "revision": "seven"}),
        json!({"worktreeKey": null, "revision": "-1"}),
        json!({"worktreeKey": null, "revision": 7.5}),
        json!(null),
    ] {
        fake.send(layout_frame(payload));
    }
    let mut nowhere = layout_frame(json!({"worktreeKey": null, "revision": "7"}));
    nowhere["workspaceId"] = Value::Null;
    fake.send(nowhere);
    fake.send(json!({"type": "workspaceLayoutChanged"}));

    // Frames are applied in order, so this one being next means that all of those said nothing.
    fake.send(layout_frame(json!({"worktreeKey": null, "revision": "8"})));
    assert_eq!(announced(&mut layouts).await, layout(None, 8));
    assert_eq!(fake.attaches.borrow().len(), 1, "the socket stays open");
}

/// The host skips the events it queued before a boundary, so not only a new connection may have
/// missed one.
#[tokio::test(start_paused = true)]
async fn every_boundary_and_every_reconnect_asks_for_all_layouts_again() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut layouts = layouts(&watcher);
    let _changes = connect(&fake, &watcher, &["s1"]).await;
    assert_eq!(announced(&mut layouts).await, None, "the connection");
    fake.send(boundary(&["s1"]));
    assert_eq!(announced(&mut layouts).await, None, "a later boundary");

    fake.close_newest_socket();
    fake.attached(2).await;
    fake.send(boundary(&["s1"]));
    assert_eq!(announced(&mut layouts).await, None, "the reconnect");
    fake.send(layout_frame(json!({"worktreeKey": null, "revision": "3"})));
    assert_eq!(announced(&mut layouts).await, layout(None, 3));
}

/// A host from before the event, on whose changes the desktop hears as late as it did before.
#[tokio::test(start_paused = true)]
async fn an_older_host_that_sends_no_layout_event_is_read_only_on_connection() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut layouts = layouts(&watcher);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;
    assert_eq!(announced(&mut layouts).await, None, "the connection");

    fake.send(
        json!({"sequence": "9", "revision": "9", "type": "sessionStarted",
        "workspaceId": "w-1", "sessionId": "s2", "payload": {"sessionId": "s2"}}),
    );
    fake.send(slim("local", "s1", "idle", None));
    assert_eq!(upserted(&mut changes).await.state, "idle");
    assert!(
        layouts.try_recv().is_err(),
        "nothing about layouts was said"
    );
    assert_eq!(fake.attaches.borrow().len(), 1, "the socket stays open");
}

/// Agent control is off on a new install, and layouts need only the pairing.
#[tokio::test(start_paused = true)]
async fn a_host_that_refuses_agent_control_still_relays_its_layouts() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    *fake.list_refusal.lock() = Some("FORBIDDEN".into());
    let watcher = start(&fake);
    let mut layouts = layouts(&watcher);
    let mut changes = watcher.subscribe();
    fake.attached(1).await;
    fake.send(boundary(&["s1"]));
    assert_eq!(announced(&mut layouts).await, None, "the connection");
    fake.listed(3).await;
    fake.send(slim("local", "s1", "working", None));
    fake.send(layout_frame(json!({"worktreeKey": null, "revision": "4"})));
    assert_eq!(announced(&mut layouts).await, layout(None, 4));
    assert!(fake.read_ids().is_empty(), "a read would be refused too");
    assert!(watcher.snapshot().is_empty());

    // Allowed later: the rows come on the same socket, and slim frames move them.
    *fake.list_refusal.lock() = None;
    assert_eq!(upserted(&mut changes).await.state, "working");
    fake.send(slim("local", "s1", "idle", None));
    assert_eq!(upserted(&mut changes).await.state, "idle");
    assert_eq!(fake.attaches.borrow().len(), 1, "the socket stays open");
}

/// A local close on the host reaches the peer as an `unknown` reading and then as
/// `panel.sessionRemoved`; the row goes at once, without waiting for a resync.
#[tokio::test(start_paused = true)]
async fn a_session_the_host_removed_goes_at_once_and_foreign_refs_are_ignored() {
    let fake = Fake::new(vec![
        entry("s1", "working", None),
        entry("s2", "idle", None),
    ]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1", "s2"]).await;

    fake.send(slim("local", "s1", "unknown", None));
    assert_eq!(upserted(&mut changes).await.state, "unknown");
    fake.send(json!({"type": "panel.sessionRemoved", "sessionRef": "elsewhere:s2"}));
    let closed = Instant::now();
    fake.send(json!({"type": "panel.sessionRemoved", "sessionRef": "local:s1"}));
    assert_eq!(
        next(&mut changes).await,
        FleetChange::Removed(reference("s1"))
    );
    assert!(closed.elapsed() < Duration::from_secs(2));
    assert_eq!(
        ids(&watcher),
        vec!["s2"],
        "a ref naming another host removes nothing"
    );
    fake.send(json!({"type": "panel.sessionRemoved", "sessionRef": format!("{OWN}:s2")}));
    assert_eq!(
        next(&mut changes).await,
        FleetChange::Removed(reference("s2"))
    );
    assert!(watcher.snapshot().is_empty());
    assert_eq!(fake.lists(), 1, "removed without a resync");
}

/// A socket that heard nothing for three heartbeats marks the rows stale at once, with no grace on
/// top, keeps them, and the next pong or frame makes them fresh on the same socket.
#[tokio::test(start_paused = true)]
async fn a_silent_socket_marks_the_rows_stale_at_once_and_the_next_frame_makes_them_fresh() {
    let fake = Fake::new(vec![
        entry("s1", "working", None),
        entry("s2", "idle", None),
    ]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1", "s2"]).await;

    let silent = Instant::now();
    fake.send_text(SILENT_FRAME.to_owned());
    assert!(upserted(&mut changes).await.stale);
    assert!(upserted(&mut changes).await.stale);
    assert!(silent.elapsed() < CUT_GRACE, "{:?}", silent.elapsed());
    assert_eq!(watcher.snapshot().len(), 2, "stale rows are kept");
    assert!(watcher.hosts().iter().all(|host| host.stale));

    fake.send_text(HEARD_FRAME.to_owned());
    assert!(!upserted(&mut changes).await.stale);
    assert!(!upserted(&mut changes).await.stale);
    assert!(watcher.snapshot().iter().all(|row| !row.stale));
    assert!(watcher.hosts().iter().all(|host| !host.stale));

    // A text frame ends a silence as well.
    fake.send_text(SILENT_FRAME.to_owned());
    assert!(upserted(&mut changes).await.stale);
    assert!(upserted(&mut changes).await.stale);
    fake.send(slim("local", "s1", "idle", None));
    let rows = [
        upserted(&mut changes).await,
        upserted(&mut changes).await,
        upserted(&mut changes).await,
    ];
    assert!(rows.iter().all(|row| !row.stale), "{rows:?}");
    assert_eq!(rows[2].session_ref, reference("s1"));
    assert_eq!(rows[2].state, "idle");
    assert_eq!(
        fake.lists(),
        1,
        "a socket that only went quiet needs no new list"
    );
    assert_eq!(fake.attaches.borrow().len(), 1, "the socket stays open");
}

#[tokio::test(start_paused = true)]
async fn a_session_missing_from_the_next_complete_boundary_is_removed() {
    let fake = Fake::new(vec![
        entry("s1", "working", None),
        entry("s2", "idle", None),
    ]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1", "s2"]).await;

    // A partial boundary proves nothing about what is gone.
    fake.send(boundary_of(&["s2"], "partial"));
    fake.send(boundary(&["s2"]));
    assert_eq!(
        next(&mut changes).await,
        FleetChange::Removed(reference("s1"))
    );
    assert_eq!(ids(&watcher), vec!["s2"]);
    assert_eq!(fake.lists(), 1, "a later boundary is a diff, not a list");
}

#[tokio::test(start_paused = true)]
async fn a_resync_reseeds_from_the_list() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    *fake.sessions.lock() = vec![entry("s7", "working", None)];
    fake.send(
        json!({"type": "panel.resync", "reason": "lagged", "skipped": 3, "sessionRef": null}),
    );
    let mut seen = vec![next(&mut changes).await, next(&mut changes).await];
    seen.sort_by_key(|change| matches!(change, FleetChange::Upserted(_)));
    assert_eq!(seen[0], FleetChange::Removed(reference("s1")));
    assert!(matches!(&seen[1], FleetChange::Upserted(row) if row.session_ref == reference("s7")));
    assert_eq!(fake.lists(), 2);
    assert_eq!(ids(&watcher), vec!["s7"]);
}

#[tokio::test(start_paused = true)]
async fn a_host_without_panel_session_events_is_polled_every_ten_seconds() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    *fake.refuse_all.lock() = Some(AttachError::Unsupported);
    let watcher = start(&fake);
    let mut changes = watcher.subscribe();
    let first = fake.attached(1).await;
    fake.listed(4).await;
    assert_near(first.elapsed(), FALLBACK_POLL_INTERVAL * 3);
    assert_eq!(
        fake.attaches.borrow().len(),
        1,
        "the socket is not retried while polling"
    );
    assert!(
        matches!(next(&mut changes).await, FleetChange::Upserted(row) if row.state == "working")
    );

    let changed = Instant::now();
    *fake.sessions.lock() = vec![entry("s1", "idle", None)];
    let row = upserted(&mut changes).await;
    assert_eq!(row.state, "idle");
    assert!(changed.elapsed() <= FALLBACK_POLL_INTERVAL);
}

#[tokio::test(start_paused = true)]
async fn a_host_with_panel_session_events_makes_no_list_call_after_its_seed() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    for tick in 0..12_i64 {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let mut heartbeat = slim("local", "s1", "working", None);
        heartbeat["leaseExpiresAtMs"] = json!(tick);
        fake.send(heartbeat);
        assert_eq!(upserted(&mut changes).await.lease_expires_at_ms, Some(tick));
    }
    fake.send(boundary(&["s1"]));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(
        fake.lists(),
        1,
        "push works: zero list calls after the seed"
    );
    assert!(fake.read_ids().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_hourly_relay_cut_reconnects_without_going_stale_within_grace() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    tokio::time::sleep(Duration::from_secs(3600)).await;
    let cut = Instant::now();
    fake.close_newest_socket();
    let reattached = fake.attached(2).await;
    assert!(
        reattached - cut <= RECONNECT_JITTER_MAX,
        "jittered reconnect: {:?}",
        reattached - cut
    );
    fake.send(boundary(&["s1"]));
    fake.listed(2).await;
    tokio::time::sleep(CUT_GRACE + Duration::from_secs(5)).await;
    for change in drain(&mut changes) {
        assert!(
            !matches!(change, FleetChange::Upserted(ref row) if row.stale),
            "{change:?}"
        );
    }
    assert!(watcher.snapshot().iter().all(|row| !row.stale));
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_host_goes_stale_only_after_the_grace() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    *fake.refuse_all.lock() = Some(AttachError::Failed("HOST_UNAVAILABLE".into()));
    let cut = Instant::now();
    fake.close_newest_socket();
    let row = upserted(&mut changes).await;
    assert!(row.stale);
    assert_near(cut.elapsed(), CUT_GRACE);
}

#[tokio::test(start_paused = true)]
async fn a_socket_closed_before_its_boundary_backs_off_exponentially() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let _watcher = start(&fake);
    let mut attempts = Vec::new();
    for count in 1..=9 {
        attempts.push(fake.attached(count).await);
        fake.close_newest_socket();
    }
    let gaps: Vec<u64> = attempts
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).as_secs())
        .collect();
    assert_eq!(gaps, vec![1, 2, 4, 8, 16, 32, 60, 60]);
    assert_eq!(
        fake.lists(),
        0,
        "a socket without a boundary is never seeded"
    );
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_attach_waits_out_retry_after() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    fake.plans
        .lock()
        .push_back(Plan::Refuse(AttachError::RateLimited {
            retry_after: Duration::from_secs(30),
        }));
    let _watcher = start(&fake);
    let first = fake.attached(1).await;
    let second = fake.attached(2).await;
    assert_near(second - first, Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn failure_and_rate_limit_backoffs_add_up_to_a_quarter_of_jitter() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    fake.plans
        .lock()
        .push_back(Plan::Refuse(AttachError::RateLimited {
            retry_after: Duration::from_secs(30),
        }));
    let _watcher = PairedFleetWatcher::spawn_jittered(
        Arc::clone(&fake) as Arc<dyn FleetTransport>,
        None,
        || true,
        || 1.0,
    );
    let mut attempts = Vec::new();
    for count in 1..=9 {
        attempts.push(fake.attached(count).await);
        fake.close_newest_socket();
    }
    let expected = [37_500, 2_500, 5_000, 10_000, 20_000, 40_000, 75_000, 75_000];
    for (pair, millis) in attempts.windows(2).zip(expected) {
        assert_near(pair[1] - pair[0], Duration::from_millis(millis));
    }
}

#[tokio::test(start_paused = true)]
async fn a_hung_attach_and_a_hung_list_are_bounded() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    fake.plans.lock().push_back(Plan::Hang);
    *fake.list_gate.lock() = Some(Arc::new(Semaphore::new(0)));
    let _watcher = start(&fake);
    let hung = fake.attached(1).await;
    let opened = fake.attached(2).await;
    assert_near(opened - hung, ATTACH_TIMEOUT + BACKOFF_MIN);
    fake.send(boundary(&["s1"]));
    fake.listed(1).await;
    let retried = fake.attached(3).await;
    assert_near(retried - opened, AGENT_CALL_TIMEOUT + BACKOFF_MIN * 2);
}

#[tokio::test(start_paused = true)]
async fn an_offline_host_marks_its_rows_stale_and_recovers_fresh() {
    let fake = Fake::new(vec![
        entry("s1", "working", None),
        entry("s2", "idle", None),
    ]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1", "s2"]).await;

    fake.set_online(false);
    assert!(upserted(&mut changes).await.stale);
    assert!(upserted(&mut changes).await.stale);
    assert!(watcher.snapshot().iter().all(|row| row.stale));
    assert_eq!(
        watcher.snapshot().len(),
        2,
        "an offline host keeps its rows"
    );

    fake.set_online(true);
    fake.attached(2).await;
    fake.send(boundary(&["s1", "s2"]));
    assert!(!upserted(&mut changes).await.stale);
    assert!(!upserted(&mut changes).await.stale);
    assert!(watcher.snapshot().iter().all(|row| !row.stale));
}

#[tokio::test(start_paused = true)]
async fn a_forgotten_host_loses_its_rows() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;
    *fake.hosts.lock() = Some(Vec::new());
    assert_eq!(
        next(&mut changes).await,
        FleetChange::Removed(reference("s1"))
    );
    assert!(watcher.snapshot().is_empty());
}

/// `hosts` lists every followed host, one with no session too: stale while it is offline, fresh
/// once it answers again, gone once it is forgotten.
#[tokio::test(start_paused = true)]
async fn hosts_lists_every_followed_host_with_its_reachability() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;
    let view = |watcher: &PairedFleetWatcher| -> Vec<(String, bool, usize)> {
        watcher
            .hosts()
            .into_iter()
            .map(|host| (host.host_id, host.stale, host.sessions.len()))
            .collect()
    };
    assert_eq!(view(&watcher), vec![(HOST.to_owned(), false, 1)]);

    fake.set_online(false);
    assert!(upserted(&mut changes).await.stale);
    assert_eq!(view(&watcher), vec![(HOST.to_owned(), true, 1)]);

    // Back online with no session left: the host is still followed, fresh and empty.
    fake.sessions.lock().clear();
    fake.set_online(true);
    fake.attached(2).await;
    fake.send(boundary(&[]));
    assert_eq!(
        next(&mut changes).await,
        FleetChange::Removed(reference("s1"))
    );
    assert_eq!(view(&watcher), vec![(HOST.to_owned(), false, 0)]);

    // The paused clock runs the next inventory refresh before this sleep returns.
    *fake.hosts.lock() = Some(Vec::new());
    tokio::time::sleep(HOST_REFRESH * 2).await;
    assert!(
        watcher.hosts().is_empty(),
        "a forgotten host is not followed"
    );
}

#[tokio::test(start_paused = true)]
async fn touch_announces_a_held_row_again_and_nothing_for_an_unknown_one() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    watcher.touch(&reference("s9"));
    watcher.touch(&reference("s1"));
    let row = upserted(&mut changes).await;
    assert_eq!(row.session_ref, reference("s1"));
    assert_eq!(
        row,
        watcher.snapshot().remove(0),
        "the row is announced unchanged"
    );
    assert!(drain(&mut changes).is_empty());
}

#[tokio::test(start_paused = true)]
async fn no_eligible_host_opens_no_socket() {
    let fake = Fake::new(Vec::new());
    *fake.hosts.lock() = Some(Vec::new());
    let watcher = start(&fake);
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(fake.attaches.borrow().is_empty());
    assert_eq!(fake.lists(), 0);
    assert!(watcher.snapshot().is_empty());
}

#[tokio::test(start_paused = true)]
async fn malformed_and_unknown_frames_are_ignored() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    fake.send_text("not json".into());
    fake.send_text("{}".into());
    fake.send_text("x".repeat(3 * 1024 * 1024));
    fake.send_text(format!(
        r#"{{"type":"panel.session","sessionRef":"local:s1","state":"idle","pad":"{}"}}"#,
        "y".repeat(3 * 1024 * 1024)
    ));
    for frame in [
        json!({"type": "panel.session"}),
        json!({"type": "panel.session", "sessionRef": "no-colon"}),
        json!({"type": "panel.session", "sessionRef": "local:"}),
        json!({"type": "panel.session", "sessionRef": "local:s1", "state": 42, "read": "yes"}),
        json!({"type": "panel.session", "sessionRef": "local:s1", "session": {"bogus": true}}),
        json!({"type": "somethingNew", "payload": [1, 2, 3]}),
        json!({"type": "sessionExited"}),
        json!({"type": "inventoryInvalidated", "reason": "lag", "payload": "garbage"}),
        json!([1, 2, 3]),
        json!(null),
    ] {
        fake.send(frame);
    }
    let mut marker = slim("local", "s1", "working", None);
    marker["leaseExpiresAtMs"] = json!(5);
    fake.send(marker);
    let row = upserted(&mut changes).await;
    assert_eq!(
        row.lease_expires_at_ms,
        Some(5),
        "the first change is the valid frame"
    );
    assert_eq!(row.state, "working");
    assert!(fake.read_ids().is_empty());
    assert_eq!(fake.lists(), 1);
    assert_eq!(ids(&watcher), vec!["s1"]);
}

#[tokio::test(start_paused = true)]
async fn a_socket_dropped_mid_seed_reseeds_on_reconnect() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let gate = Arc::new(Semaphore::new(0));
    *fake.list_gate.lock() = Some(Arc::clone(&gate));
    let watcher = start(&fake);
    let mut changes = watcher.subscribe();
    fake.attached(1).await;
    fake.send(boundary(&["s1"]));
    fake.listed(1).await;
    fake.close_newest_socket();
    gate.add_permits(1);
    assert!(!upserted(&mut changes).await.stale);

    let cut = Instant::now();
    let reattached = fake.attached(2).await;
    assert!(reattached - cut <= RECONNECT_JITTER_MAX);
    fake.send(boundary(&["s1"]));
    fake.listed(2).await;
    assert_eq!(ids(&watcher), vec!["s1"]);
    assert!(watcher.snapshot().iter().all(|row| !row.stale));
}

#[tokio::test(start_paused = true)]
async fn a_restart_restores_persisted_rows_as_stale() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join(SNAPSHOT_FILE_NAME);
    let fake = Fake::new(vec![
        entry("s1", "working", None),
        entry("s2", "idle", None),
    ]);
    let watcher = PairedFleetWatcher::spawn_with(
        Arc::clone(&fake) as Arc<dyn FleetTransport>,
        Some(path.clone()),
        || true,
    );
    let mut writes = watcher.persisted_writes();
    let mut changes = connect(&fake, &watcher, &["s1", "s2"]).await;
    tokio::time::timeout(WAIT, writes.wait_for(|count| *count >= 1))
        .await
        .expect("first write")
        .expect("open");
    let first = Instant::now();

    for lease in [1_i64, 2] {
        let mut heartbeat = slim("local", "s1", "working", None);
        heartbeat["leaseExpiresAtMs"] = json!(lease);
        fake.send(heartbeat);
        assert_eq!(
            upserted(&mut changes).await.lease_expires_at_ms,
            Some(lease)
        );
    }
    tokio::time::timeout(WAIT, writes.wait_for(|count| *count >= 2))
        .await
        .expect("second write")
        .expect("open");
    assert!(
        first.elapsed() >= PERSIST_MIN_GAP,
        "at most one write per {PERSIST_MIN_GAP:?}"
    );
    let written: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("snapshot")).expect("json");
    assert_eq!(written["hosts"][HOST].as_array().map(Vec::len), Some(2));
    watcher.stop();

    let unreachable = Fake::new(Vec::new());
    *unreachable.refuse_all.lock() = Some(AttachError::Failed("HOST_UNAVAILABLE".into()));
    let restarted = PairedFleetWatcher::spawn_with(
        Arc::clone(&unreachable) as Arc<dyn FleetTransport>,
        Some(path),
        || true,
    );
    let mut restored = restarted.subscribe();
    let rows = [upserted(&mut restored).await, upserted(&mut restored).await];
    assert!(rows.iter().all(|row| row.stale && row.host_label == LABEL));
    unreachable.attached(3).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(ids(&restarted), vec!["s1", "s2"]);
    assert!(
        restarted.snapshot().iter().all(|row| row.stale),
        "restored rows never turn fresh unseen"
    );
    let s1 = restarted
        .snapshot()
        .into_iter()
        .find(|row| row.session_ref == reference("s1"))
        .expect("s1");
    assert_eq!(s1.lease_expires_at_ms, Some(2));
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn the_persisted_rows_are_owner_only_and_leave_no_staging_file() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join(SNAPSHOT_FILE_NAME);
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    let watcher = PairedFleetWatcher::spawn_with(
        Arc::clone(&fake) as Arc<dyn FleetTransport>,
        Some(path.clone()),
        || true,
    );
    let mut writes = watcher.persisted_writes();
    let _changes = connect(&fake, &watcher, &["s1"]).await;
    tokio::time::timeout(WAIT, writes.wait_for(|count| *count >= 1))
        .await
        .expect("first write")
        .expect("open");
    let mode = std::fs::metadata(&path)
        .expect("snapshot")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "{mode:o}");
    let staged: Vec<_> = std::fs::read_dir(directory.path())
        .expect("dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(staged.is_empty(), "{staged:?}");
    watcher.stop();
}

#[tokio::test(start_paused = true)]
async fn a_corrupt_snapshot_starts_empty() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join(SNAPSHOT_FILE_NAME);
    std::fs::write(&path, b"{not json").expect("write");
    let fake = Fake::new(Vec::new());
    *fake.refuse_all.lock() = Some(AttachError::Failed("HOST_UNAVAILABLE".into()));
    let watcher = PairedFleetWatcher::spawn_with(
        Arc::clone(&fake) as Arc<dyn FleetTransport>,
        Some(path),
        || true,
    );
    fake.attached(1).await;
    assert!(watcher.snapshot().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_frame_during_a_read_is_not_lost_to_the_older_answer() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    fake.reads
        .lock()
        .insert("s9".into(), entry("s9", "working", None));
    let gate = Arc::new(Semaphore::new(0));
    *fake.read_gate.lock() = Some(Arc::clone(&gate));
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    fake.send(slim("local", "s9", "working", None));
    let mut idle = slim("local", "s9", "idle", None);
    idle["completedAtMs"] = json!(60_000);
    fake.send(idle);
    let mut marker = slim("local", "s1", "working", None);
    marker["leaseExpiresAtMs"] = json!(3);
    fake.send(marker);
    assert_eq!(upserted(&mut changes).await.lease_expires_at_ms, Some(3));
    let mut now_idle = entry("s9", "idle", None);
    now_idle["completedAtMs"] = json!(60_000);
    fake.reads.lock().insert("s9".into(), now_idle);
    gate.add_permits(2);
    loop {
        let row = upserted(&mut changes).await;
        if row.session_ref == reference("s9") && row.state == "idle" {
            assert_eq!(row.completed_at_ms, Some(60_000));
            break;
        }
    }
    assert_eq!(
        fake.read_ids(),
        vec!["s9", "s9"],
        "one read at a time, then one more"
    );
}

#[tokio::test(start_paused = true)]
async fn watchers_from_spawn_with_are_independent_of_each_other() {
    let first_host = Fake::new(vec![entry("s1", "working", None)]);
    let second_host = Fake::new(vec![entry("s2", "idle", None)]);
    let first = start(&first_host);
    let second = start(&second_host);
    let _first_changes = connect(&first_host, &first, &["s1"]).await;
    let mut second_changes = connect(&second_host, &second, &["s2"]).await;
    assert_eq!(ids(&first), vec!["s1"]);
    assert_eq!(ids(&second), vec!["s2"]);

    first.stop();
    let mut heartbeat = slim("local", "s2", "idle", None);
    heartbeat["leaseExpiresAtMs"] = json!(9);
    second_host.send(heartbeat);
    assert_eq!(
        upserted(&mut second_changes).await.lease_expires_at_ms,
        Some(9)
    );
    assert_eq!(
        ids(&first),
        vec!["s1"],
        "a stopped watcher keeps its rows readable"
    );
}

#[test]
fn a_host_without_panel_session_events_is_polled_and_others_back_off() {
    assert_eq!(
        attach_error(
            "PAIRED_HOST_CAPABILITY_UNAVAILABLE".into(),
            "https://a.example"
        ),
        AttachError::Unsupported
    );
    assert_eq!(
        attach_error("HOST_UNAVAILABLE".into(), "https://a.example"),
        AttachError::Failed("HOST_UNAVAILABLE".into())
    );
}

#[test]
fn a_rate_limited_attach_waits_for_the_relays_own_gate() {
    let origin = "https://fleet-watcher-gate.example";
    assert_eq!(
        attach_error("RATE_LIMITED".into(), origin),
        AttachError::RateLimited {
            retry_after: BACKOFF_MIN
        },
        "an open gate falls back to the shortest backoff"
    );
    super::super::secure_http::record_rate_limit(origin, Some("30"), std::time::Instant::now());
    let AttachError::RateLimited { retry_after } = attach_error("RATE_LIMITED".into(), origin)
    else {
        panic!("a 429 stays rate limited");
    };
    assert!(
        retry_after > Duration::from_secs(25) && retry_after <= Duration::from_secs(30),
        "{retry_after:?}"
    );
}

async fn socket_pair() -> (
    tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
    tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
) {
    use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};
    let (client, server) = tokio::io::duplex(64 * 1024);
    (
        WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        WebSocketStream::from_raw_socket(server, Role::Server, None).await,
    )
}

#[tokio::test(start_paused = true)]
async fn a_half_open_event_socket_goes_silent_after_three_missed_pings_then_ends() {
    use futures_util::SinkExt;
    let (client, mut server) = socket_pair().await;
    let (_cancel, cancelled) = watch::channel(false);
    let mut frames = live_text_frames(client, (), cancelled, false);
    server
        .send(tungstenite::Message::Text("hello".into()))
        .await
        .expect("send");
    assert_eq!(frames.next().await.as_deref(), Some("hello"));
    let heard = Instant::now();
    // The peer never reads again, so no pong comes back.
    let silent = tokio::time::timeout(WAIT, frames.next())
        .await
        .expect("the silence is reported");
    assert_eq!(silent.as_deref(), Some(SILENT_FRAME));
    assert_near(heard.elapsed(), LIVENESS_LIMIT);
    assert_eq!(LIVENESS_LIMIT, PING_INTERVAL * 3);
    let ended = tokio::time::timeout(WAIT, frames.next())
        .await
        .expect("the stream ends");
    assert_eq!(ended, None);
    assert_near(heard.elapsed(), SILENCE_LIMIT);
    drop(server);
}

/// Through a relay, WebSocket pings are answered by the relay itself. With the host's text
/// heartbeat, those pongs do not count: a silent host's rows go stale within three heartbeats,
/// and the host's own heartbeat reply ends the silence.
#[tokio::test(start_paused = true)]
async fn a_relay_that_pongs_for_a_silent_host_still_goes_silent_with_the_heartbeat() {
    use ferryx_daemon_client::remote::machine_protocol::{
        MACHINE_EVENTS_HEARTBEAT_PING, MACHINE_EVENTS_HEARTBEAT_PONG,
    };
    use futures_util::SinkExt;
    let (client, mut relay) = socket_pair().await;
    let (_cancel, cancelled) = watch::channel(false);
    let mut frames = live_text_frames(client, (), cancelled, true);
    let (answer, answering) = watch::channel(false);
    let (pings, mut pinged) = watch::channel(0_usize);
    let leg = tokio::spawn(async move {
        while let Some(Ok(message)) = relay.next().await {
            if message
                .to_text()
                .is_ok_and(|text| text == MACHINE_EVENTS_HEARTBEAT_PING)
            {
                pings.send_modify(|count| *count += 1);
                // The relay keeps its own leg alive; the host answers only once it is back.
                let reply = if *answering.borrow() {
                    tungstenite::Message::Text(MACHINE_EVENTS_HEARTBEAT_PONG.into())
                } else {
                    tungstenite::Message::Pong(Vec::new().into())
                };
                if relay.send(reply).await.is_err() {
                    return;
                }
            }
        }
    });
    let opened = Instant::now();
    let silent = tokio::time::timeout(WAIT, frames.next())
        .await
        .expect("the silence is reported");
    assert_eq!(silent.as_deref(), Some(SILENT_FRAME));
    assert_near(opened.elapsed(), LIVENESS_LIMIT);
    assert!(*pinged.borrow_and_update() >= 2, "text heartbeats went out");

    answer.send_replace(true);
    let heard = tokio::time::timeout(WAIT, frames.next())
        .await
        .expect("heard again");
    assert_eq!(heard.as_deref(), Some(HEARD_FRAME));
    assert!(opened.elapsed() < SILENCE_LIMIT, "{:?}", opened.elapsed());
    leg.abort();
}

#[tokio::test(start_paused = true)]
async fn a_quiet_event_socket_reports_its_silence_and_the_next_pong_ends_it() {
    let (client, mut server) = socket_pair().await;
    let (_cancel, cancelled) = watch::channel(false);
    let mut frames = live_text_frames(client, (), cancelled, false);
    let opened = Instant::now();
    let silent = tokio::time::timeout(WAIT, frames.next())
        .await
        .expect("the silence is reported");
    assert_eq!(silent.as_deref(), Some(SILENT_FRAME));
    assert_near(opened.elapsed(), LIVENESS_LIMIT);
    // The host reads again: its pongs to the pings it missed end the silence.
    let peer = tokio::spawn(async move { while let Some(Ok(_)) = server.next().await {} });
    let heard = tokio::time::timeout(WAIT, frames.next())
        .await
        .expect("heard again");
    assert_eq!(heard.as_deref(), Some(HEARD_FRAME));
    assert!(opened.elapsed() < SILENCE_LIMIT, "{:?}", opened.elapsed());
    assert!(
        tokio::time::timeout(SILENCE_LIMIT * 2, frames.next())
            .await
            .is_err(),
        "an answering socket stays open and says nothing more"
    );
    peer.abort();
}

#[tokio::test(start_paused = true)]
async fn an_answering_event_socket_stays_open_past_the_silence_limit() {
    let (client, mut server) = socket_pair().await;
    let (_cancel, cancelled) = watch::channel(false);
    let mut frames = live_text_frames(client, (), cancelled, false);
    let pings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&pings);
    let peer = tokio::spawn(async move {
        while let Some(Ok(message)) = server.next().await {
            if message.is_ping() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    });
    assert!(
        tokio::time::timeout(SILENCE_LIMIT * 4, frames.next())
            .await
            .is_err(),
        "pongs keep the socket open"
    );
    assert!(pings.load(std::sync::atomic::Ordering::SeqCst) >= 5);
    peer.abort();
}

#[tokio::test(start_paused = true)]
async fn a_read_answer_older_than_an_applied_frame_is_dropped() {
    let fake = Fake::new(vec![entry("s1", "working", None)]);
    fake.reads
        .lock()
        .insert("s1".into(), entry("s1", "blocked", Some("p1")));
    let gate = Arc::new(Semaphore::new(0));
    *fake.read_gate.lock() = Some(Arc::clone(&gate));
    let watcher = start(&fake);
    let mut changes = connect(&fake, &watcher, &["s1"]).await;

    fake.send(slim("local", "s1", "blocked", Some("p1")));
    assert_eq!(upserted(&mut changes).await.state, "blocked");
    let mut idle = slim("local", "s1", "idle", None);
    idle["completedAtMs"] = json!(60_000);
    fake.send(idle);
    assert_eq!(upserted(&mut changes).await.state, "idle");
    // The first read answers with the older blocked row; the follow-up read then fails, so only
    // that older answer could change the row. A gate hands its permit back, so the follow-up read
    // waits on a gate of its own.
    let follow_up = Arc::new(Semaphore::new(0));
    *fake.read_gate.lock() = Some(Arc::clone(&follow_up));
    let mut reads = fake.read_calls.subscribe();
    gate.add_permits(1);
    tokio::time::timeout(WAIT, reads.wait_for(|calls| calls.len() >= 2))
        .await
        .expect("the follow-up read")
        .expect("open");
    fake.reads.lock().remove("s1");
    follow_up.add_permits(1);
    tokio::time::sleep(AGENT_CALL_TIMEOUT * 2).await;
    for change in drain(&mut changes) {
        assert!(
            !matches!(change, FleetChange::Upserted(ref row) if row.state != "idle"),
            "{change:?}"
        );
    }
    let row = watcher.snapshot().remove(0);
    assert_eq!(row.state, "idle");
    assert_eq!(row.completed_at_ms, Some(60_000));
    assert!(row.pending_prompt.is_none());
}

fn cloud_box(root: &Path) -> crate::inventory::HostView {
    use crate::inventory::{GrantScope, Inventory, Pairing};
    Inventory::open(root)
        .unwrap()
        .pair(&Pairing {
            relay_origin: "https://relay.example".into(),
            machine_id: "cloud-box".into(),
            display_label: "Cloud box".into(),
            grant_scope: GrantScope::Machine,
            device_token: "fixture-token-cloud-box".into(),
        })
        .unwrap()
}

fn daemon_transport(root: &Path) -> DaemonTransport {
    DaemonTransport {
        service: PairedHostService::open(root.to_path_buf()),
        client: MachineClient::new(),
    }
}

/// The daemon's watcher reads its hosts from the paired-host service on every refresh, so a
/// host another process pairs (`ferryx-cli cloud`) is followed without a restart. A fenced
/// inventory answers nothing, so the rows stay, and it comes back as soon as the file is valid
/// again; a host another process forgets leaves the list.
#[tokio::test]
async fn the_daemon_transport_follows_hosts_another_process_writes() {
    use crate::inventory::Inventory;
    let root = tempfile::tempdir().expect("temp dir");
    let file = root.path().join("paired-hosts.v1.json");
    let transport = daemon_transport(root.path());
    let followed = |hosts: Option<Vec<WatchedHost>>| -> Vec<String> {
        hosts
            .expect("the inventory is readable")
            .into_iter()
            .map(|host| host.host_id)
            .collect()
    };
    assert_eq!(followed(transport.hosts().await), Vec::<String>::new());

    let host = cloud_box(root.path());
    assert_eq!(
        followed(transport.hosts().await),
        vec![host.host_id.clone()]
    );

    let valid = std::fs::read(&file).unwrap();
    std::fs::write(&file, b"{not json").unwrap();
    assert_eq!(
        transport.hosts().await,
        None,
        "a fenced inventory says nothing about which hosts are gone"
    );
    std::fs::write(&file, &valid).unwrap();
    assert_eq!(
        followed(transport.hosts().await),
        vec![host.host_id.clone()]
    );

    Inventory::open(root.path())
        .unwrap()
        .forget(&host.host_id, host.generation)
        .unwrap();
    assert_eq!(
        followed(transport.hosts().await),
        Vec::<String>::new(),
        "a forgotten host leaves the fleet"
    );
}

/// Counts the host reads of the daemon transport it wraps.
struct CountingHosts {
    inner: DaemonTransport,
    calls: watch::Sender<usize>,
}

#[async_trait]
impl FleetTransport for CountingHosts {
    async fn hosts(&self) -> Option<Vec<WatchedHost>> {
        let hosts = self.inner.hosts().await;
        self.calls.send_modify(|calls| *calls += 1);
        hosts
    }

    async fn list(&self, host_id: &str) -> Result<Value, String> {
        self.inner.list(host_id).await
    }

    async fn read(&self, host_id: &str, session_id: &str) -> Result<Value, String> {
        self.inner.read(host_id, session_id).await
    }

    async fn attach(&self, host_id: &str) -> Result<HostEvents, AttachError> {
        self.inner.attach(host_id).await
    }
}

/// A fenced inventory (another process wrote an invalid file) keeps the paired rows, stale,
/// instead of removing every host and persisting an empty fleet.
#[tokio::test(start_paused = true)]
async fn a_fenced_inventory_keeps_the_rows_stale() {
    let root = tempfile::tempdir().expect("temp dir");
    let host = cloud_box(root.path());
    let transport = daemon_transport(root.path());
    assert!(
        transport.hosts().await.is_some(),
        "the inventory is loaded and readable"
    );
    std::fs::write(root.path().join("paired-hosts.v1.json"), b"{not json").unwrap();

    let watched = WatchedHost {
        host_id: host.host_id.clone(),
        label: "Cloud box".into(),
        online: true,
    };
    let snapshot = root.path().join(SNAPSHOT_FILE_NAME);
    let persisted = PersistedFleet {
        version: SNAPSHOT_VERSION,
        hosts: BTreeMap::from([(
            host.host_id.clone(),
            rows_of(&watched, vec![entry("s1", "working", None)]),
        )]),
    };
    std::fs::write(&snapshot, serde_json::to_vec(&persisted).unwrap()).unwrap();

    let (calls, mut counted) = watch::channel(0);
    let counting = Arc::new(CountingHosts {
        inner: transport,
        calls,
    });
    let watcher =
        PairedFleetWatcher::spawn_with(counting as Arc<dyn FleetTransport>, Some(snapshot), || {
            true
        });
    let mut changes = watcher.subscribe();
    // The second read starts only after the first answer was applied.
    tokio::time::timeout(WAIT, counted.wait_for(|calls| *calls >= 2))
        .await
        .expect("two inventory reads")
        .expect("open");
    let removed: Vec<_> = drain(&mut changes)
        .into_iter()
        .filter(|change| matches!(change, FleetChange::Removed(_)))
        .collect();
    assert!(removed.is_empty(), "{removed:?}");
    let rows = watcher.snapshot();
    assert_eq!(rows.len(), 1, "a fenced inventory blanks no host: {rows:?}");
    assert_eq!(rows[0].session_ref, SessionRef::new(&host.host_id, "s1"));
    assert!(rows[0].stale);
    watcher.stop();
}

#[test]
fn a_slim_frame_carries_the_signs_of_a_running_turn() {
    let watched = WatchedHost {
        host_id: HOST.into(),
        label: LABEL.into(),
        online: true,
    };
    let mut working = entry("s1", "working", None);
    working["agentReportedAtMs"] = json!(1);
    working["outputAtMs"] = json!(1);
    working["screenWorking"] = json!(true);
    working["agentReleased"] = json!(false);
    working["agentPresent"] = json!(true);
    let mut row = rows_of(&watched, vec![working]).remove(0);
    let signs = |row: &FleetSession| {
        (
            row.agent_reported_at_ms,
            row.output_at_ms,
            row.screen_working,
            row.agent_released,
            row.agent_present,
        )
    };
    assert_eq!(
        signs(&row),
        (Some(1), Some(1), Some(true), Some(false), Some(true))
    );
    let mut frame = slim(HOST, "s1", "working", None);
    frame["agentReportedAtMs"] = json!(2);
    frame["outputAtMs"] = json!(3);
    frame["screenWorking"] = json!(false);
    frame["agentReleased"] = json!(true);
    frame["agentPresent"] = json!(false);
    apply_slim(&mut row, &frame);
    assert_eq!(
        signs(&row),
        (Some(2), Some(3), Some(false), Some(true), Some(false))
    );
    // An older host's frame says nothing of them: what an earlier read said is not current.
    apply_slim(&mut row, &slim(HOST, "s1", "working", None));
    assert_eq!(signs(&row), (None, None, None, None, None));
}

#[test]
fn the_failed_turn_of_an_agent_that_left_is_no_fault_of_its_pane() {
    let watched = WatchedHost {
        host_id: HOST.into(),
        label: LABEL.into(),
        online: true,
    };
    let mut frame = slim(HOST, "s1", "idle", None);
    frame["agentReleased"] = json!(true);
    let row_with = |health: Value| {
        let mut failed = entry("s1", "idle", None);
        failed["health"] = health;
        failed["faultId"] = json!("f1");
        rows_of(&watched, vec![failed]).remove(0)
    };
    let mut fault = row_with(json!({"type": "upstreamError", "status": 503}));
    apply_slim(&mut fault, &frame);
    assert_eq!((fault.health, fault.fault_id), (None, None));
    // That the agent died in the middle of a turn stays.
    let mut died = row_with(json!({"type": "failed", "reason": "exit"}));
    apply_slim(&mut died, &frame);
    assert!(matches!(died.health, Some(HealthKind::Failed { .. })));
}

#[test]
fn a_rows_fault_id_leaves_with_its_fault() {
    let watched = WatchedHost {
        host_id: HOST.into(),
        label: LABEL.into(),
        online: true,
    };
    let mut failed = entry("s1", "idle", None);
    failed["health"] = json!({"type": "upstreamError", "status": 503});
    failed["faultId"] = json!("f1");
    failed["faultAtMs"] = json!(900);
    let mut row = rows_of(&watched, vec![failed]).remove(0);
    assert_eq!(row.fault_id.as_deref(), Some("f1"));
    apply_slim(&mut row, &slim(HOST, "s1", "idle", None));
    assert_eq!(row.fault_id.as_deref(), Some("f1"));
    assert_eq!(row.fault_at_ms, Some(900));
    apply_slim(&mut row, &slim(HOST, "s1", "working", None));
    assert_eq!(
        (row.health, row.fault_id, row.fault_at_ms),
        (None, None, None)
    );
}

#[test]
fn a_slim_frame_keeps_the_hosts_clock_domain() {
    let watched = WatchedHost {
        host_id: HOST.into(),
        label: LABEL.into(),
        online: true,
    };
    let mut row = rows_of(&watched, vec![entry("s1", "working", None)]).remove(0);
    assert_eq!(
        row.updated_at_ms, 1_000,
        "a full row carries the host's observedAt"
    );
    // A slim frame without its own stamp lands one past the row, never on the watcher's clock,
    // so the host's next full row (observedAt 1_002) still replaces it.
    apply_slim(&mut row, &slim(HOST, "s1", "idle", None));
    assert_eq!(row.updated_at_ms, 1_001);
    let mut stamped = slim(HOST, "s1", "working", None);
    stamped["observedAt"] = json!(5_000);
    apply_slim(&mut row, &stamped);
    assert_eq!(row.updated_at_ms, 5_000);
    stamped["observedAt"] = json!(4_000);
    apply_slim(&mut row, &stamped);
    assert_eq!(
        row.updated_at_ms, 5_001,
        "an older stamp never moves the row back"
    );
}
