//! Scenarios A-K of the pane continuity plan, and L of the device continuity plan.

use crate::harness::{
    bounded, pane_records, step, Pair, Stub, PROPAGATION, STUB_IGNORE_HUP_ENV, WAIT, WORKSPACE,
};
use ferryx_daemon::daemon::protocol::{DaemonRemoteEvent, DaemonResponse, DaemonStreamMessage};
use ferryx_daemon_client::remote::machine_protocol::LayoutBase;
use ferryx_paired_host_runtime::fleet_watcher::PAIRED_WORKSPACE_LAYOUT_CHANGED_EVENT;
use rand::{rngs::StdRng, Rng as _, SeedableRng as _};
use serde_json::{json, Value};
use std::time::Duration;

/// Test switches the daemon reads in `test-support` builds.
const SKIP_RESUME_CLAIM_ENV: &str = "FERRYX_TEST_SKIP_RESUME_CLAIM";
/// The daemon starts one queued restore and keeps the rest queued for as long as it lives.
const RESTORE_ONE_THEN_HOLD_ENV: &str = "FERRYX_TEST_RESTORE_ONE_THEN_HOLD";
const WITHOUT_CONTINUITY_ENV: &str = "FERRYX_TEST_WITHOUT_PANE_CONTINUITY";

/// The UI's own operation JSON; the layout long poll below starts from it.
const OPERATIONS: &str =
    include_str!("../../../../docs/evidence/paired-daemon/fixtures/revision-operations.json");

pub struct Pane {
    leaf: String,
    pub session: String,
    pub conversation: Option<String>,
    /// The stub that started for this pane.
    pid: u64,
}

/// A transcript the daemon can prove the conversation from.
fn write_transcript(pair: &Pair, id: &str) {
    let cwd = pair.owner.project().canonicalize().unwrap();
    // Windows canonical paths are verbatim (`\\?\C:\...`); the agent's store names the plain one.
    let cwd_text = cwd.to_string_lossy();
    let cwd = cwd_text.strip_prefix(r"\\?\").unwrap_or(&cwd_text);
    let encoded: String = cwd
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let dir = pair.owner.root.join("home/.claude/projects").join(encoded);
    std::fs::create_dir_all(&dir).unwrap();
    let line = json!({"type": "user", "sessionId": id, "cwd": cwd,
        "message": {"role": "user", "content": "continuity"}});
    std::fs::write(dir.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
}

/// What a client sends to resume `conversation` in a new pane.
fn resume_request(pair: &Pair, conversation: &str) -> Value {
    spawn_request(
        pair,
        json!({"kind": "agentResume", "agentType": "claude",
            "providerSession": {"key": "session_id", "id": conversation}}),
    )
}

fn spawn_request(pair: &Pair, startup: Value) -> Value {
    json!({"type": "spawn", "clientRequestId": uuid::Uuid::new_v4(),
        "workspaceId": WORKSPACE, "cwd": pair.owner.project(), "cols": 80, "rows": 24,
        "startup": startup})
}

pub async fn spawn(pair: &Pair, leaf: &str, agent: Option<u32>) -> Pane {
    let conversation = agent.map(|index| pair.conversation(index));
    let request = match &conversation {
        Some(id) => {
            write_transcript(pair, id);
            resume_request(pair, id)
        }
        None => spawn_request(pair, Value::Null),
    };
    let before = pair.stubs.all().len();
    let response = pair.owner.request(request).await;
    let DaemonResponse::SpawnOk { session_id, .. } = response else {
        panic!("spawn {leaf}: {response:?}");
    };
    let pid = started(pair, leaf, before, conversation.as_deref(), &session_id).await;
    Pane {
        leaf: leaf.to_string(),
        session: session_id,
        conversation,
        pid,
    }
}

/// Waits for the stub of one new pane: the process running `conversation`, or a shell in the
/// project. Other processes a spawn may start are not it.
async fn started(
    pair: &Pair,
    what: &str,
    before: usize,
    conversation: Option<&str>,
    session: &str,
) -> u64 {
    #[cfg(windows)]
    if conversation.is_none() {
        return real_shell(pair, what, session).await;
    }
    #[cfg(not(windows))]
    let _ = session;
    let project = pair.owner.project().canonicalize().ok();
    let pane_stub = |stub: &Stub| {
        stub.alive
            && match conversation {
                Some(id) => stub.args.contains(id),
                None => {
                    stub.role == "shell"
                        && std::path::Path::new(&stub.cwd).canonicalize().ok() == project
                }
            }
    };
    pair.stubs
        .until(what, |stubs| stubs.iter().skip(before).any(pane_stub))
        .await;
    let all = pair.stubs.all();
    all.iter()
        .skip(before)
        .find(|stub| pane_stub(stub))
        .unwrap_or_else(|| panic!("the process of {what} ended at once: {all:?}"))
        .pid
}

/// The live stub of a pane: by conversation, which survives a restore, or by its own process.
pub fn process(pair: &Pair, pane: &Pane) -> Stub {
    let all = pair.stubs.all();
    all.iter()
        .rev()
        .find(|stub| {
            stub.alive
                && match &pane.conversation {
                    Some(id) => stub.args.contains(id),
                    None => stub.pid == pane.pid,
                }
        })
        .cloned()
        .unwrap_or_else(|| panic!("no live process for {}: {all:?}", pane.leaf))
}

/// A killed daemon's panes hang up after it; a restart before they ended would find survivors.
async fn panes_hung_up(pair: &Pair) {
    pair.stubs
        .until("the killed daemon's processes to end", |stubs| {
            stubs.iter().all(|stub| !stub.alive)
        })
        .await;
}

/// The shell process of a Windows pane, taken from the owner's record and watched from then on.
#[cfg(windows)]
async fn real_shell(pair: &Pair, what: &str, session: &str) -> u64 {
    let project = pair.owner.project().canonicalize().ok();
    let record = record_until(pair, what, session, |record| {
        record["processes"][0]["pid"].is_u64()
            && record["cwd"]
                .as_str()
                .is_some_and(|cwd| std::path::Path::new(cwd).canonicalize().ok() == project)
    })
    .await;
    let pid = record["processes"][0]["pid"].as_u64().unwrap();
    pair.stubs
        .watch(pid, record["cwd"].as_str().unwrap().to_string());
    pid
}

/// The owner's pane record of `session` once `done` holds for it. The records file has no change
/// feed, so it is re-read.
async fn record_until(
    pair: &Pair,
    what: &str,
    session: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    fn find(dir: &std::path::Path) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_name() == "pane-records.v1.json" {
                return Some(path);
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if let Some(found) = find(&path) {
                    return Some(found);
                }
            }
        }
        None
    }
    step(what);
    let mut last = Value::Null;
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    let found = tokio::time::timeout(WAIT, async {
        loop {
            tick.tick().await;
            let file = find(&pair.owner.root).and_then(|path| std::fs::read(path).ok());
            if let Some(file) = file {
                let file: Value = serde_json::from_slice(&file).unwrap_or_default();
                last = file["records"][session].clone();
                if done(&last) {
                    return;
                }
            }
        }
    })
    .await;
    found.unwrap_or_else(|_| panic!("timed out waiting for {what}: {last}"));
    last
}

fn leaf(pane: &Pane) -> Value {
    json!({"type": "leaf", "leafId": pane.leaf, "backendSessionId": pane.session})
}

fn tab(id: &str, kind: &str, tree: Value) -> Value {
    json!({"id": id, "kind": kind, "label": id, "pinned": false, "paneTree": tree})
}

/// A file or browser tab, which owns no pane.
fn content_tab(id: &str, kind: &str, content: Value) -> Value {
    let mut tab = tab(id, kind, Value::Null);
    tab["content"] = content;
    tab
}

/// What a tab looks like beyond its sessions: order, label, pin, and every split.
fn shape(tabs: &Value) -> Value {
    fn node(tree: &Value) -> Value {
        match tree["type"].as_str() {
            Some("split") => json!([
                tree["direction"],
                tree["ratio"].as_f64(),
                node(&tree["first"]),
                node(&tree["second"]),
            ]),
            _ => tree["leafId"].clone(),
        }
    }
    let tabs = tabs.as_array().into_iter().flatten();
    tabs.map(|tab| {
        json!([
            tab["id"],
            tab["label"],
            tab["pinned"].as_bool().unwrap_or(false),
            node(&tab["paneTree"]),
        ])
    })
    .collect()
}

/// `(tab id, standalone content)` in display order.
fn contents(tabs: &Value) -> Vec<(Value, Value)> {
    tabs.as_array()
        .into_iter()
        .flatten()
        .map(|tab| (tab["id"].clone(), tab["content"].clone()))
        .collect()
}

fn split(first: Value, second: Value) -> Value {
    json!({"type": "split", "direction": "horizontal", "ratio": 0.5,
        "first": first, "second": second})
}

async fn owner_layout(pair: &Pair, after: Option<u64>) -> (u64, Value) {
    let client = pair.owner.client();
    let get = client.layout_get(WORKSPACE, None, after, Vec::new());
    let layout = bounded("the owner layout", get)
        .await
        .expect("owner layout");
    (layout.revision, serde_json::to_value(layout.tabs).unwrap())
}

/// The second machine's long poll, built from the UI's own `layoutGet` with a revision.
async fn viewer_layout(pair: &Pair, after: Option<u64>) -> (u64, Value) {
    let fixtures: Vec<Value> = serde_json::from_str(OPERATIONS).unwrap();
    let mut operation = fixtures
        .into_iter()
        .find(|operation| operation["kind"] == "layoutGet")
        .expect("a layoutGet with a revision");
    assert!(operation["afterRevision"].is_u64(), "{operation}");
    operation["workspaceId"] = json!(WORKSPACE);
    operation["worktreeKey"] = Value::Null;
    operation["afterRevision"] = json!(after);
    let response = pair.operation(operation).await.expect("viewer layout");
    let layout = find_object(&response, "tabs").expect("a layout in the answer");
    (
        layout["revision"].as_u64().expect("revision"),
        layout["tabs"].clone(),
    )
}

pub fn find_object<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) if map.contains_key(key) => Some(value),
        Value::Object(map) => map.values().find_map(|value| find_object(value, key)),
        Value::Array(items) => items.iter().find_map(|value| find_object(value, key)),
        _ => None,
    }
}

async fn publish_from_owner(pair: &Pair, tabs: Value) -> u64 {
    let (base, _) = owner_layout(pair, None).await;
    let client = pair.owner.client();
    let put = client.layout_put(WORKSPACE, None, base, serde_json::from_value(tabs).unwrap());
    let outcome = bounded("the owner layout put", put)
        .await
        .expect("layout put");
    assert!(!outcome.conflict);
    outcome.layout.revision
}

async fn publish_from_viewer(pair: &Pair, tabs: &Value) {
    let (base, _) = viewer_layout(pair, None).await;
    pair.operation(
        json!({"kind": "layoutPut", "workspaceId": WORKSPACE, "worktreeKey": null,
        "baseRevision": base, "tabs": tabs}),
    )
    .await
    .expect("viewer layout put");
}

/// `(tab id, leaf id, session id)` in display order.
fn leaves(tabs: &Value) -> Vec<(String, String, String)> {
    fn walk(tab: &str, node: &Value, out: &mut Vec<(String, String, String)>) {
        if node["type"] == "split" {
            walk(tab, &node["first"], out);
            walk(tab, &node["second"], out);
        } else if node["type"] == "leaf" {
            out.push((
                tab.to_string(),
                node["leafId"].as_str().unwrap_or_default().to_string(),
                node["backendSessionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            ));
        }
    }
    let mut out = Vec::new();
    for tab in tabs.as_array().into_iter().flatten() {
        walk(
            tab["id"].as_str().unwrap_or_default(),
            &tab["paneTree"],
            &mut out,
        );
    }
    out
}

fn positions(tabs: &Value) -> Vec<(String, String)> {
    leaves(tabs)
        .into_iter()
        .map(|(tab, leaf, _)| (tab, leaf))
        .collect()
}

fn session_of(tabs: &Value, leaf: &str) -> String {
    leaves(tabs)
        .into_iter()
        .find(|row| row.1 == leaf)
        .unwrap_or_else(|| panic!("no leaf {leaf} in {tabs}"))
        .2
}

/// Re-reads the owner's layout on each new revision until `done` holds.
async fn owner_layout_until(pair: &Pair, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    step(what);
    tokio::time::timeout(WAIT, async {
        let (mut revision, mut tabs) = owner_layout(pair, None).await;
        while !done(&tabs) {
            (revision, tabs) = owner_layout(pair, Some(revision)).await;
        }
        tabs
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for layout: {what}"))
}

/// Session rows have no change feed on this route, so the observable state is re-read.
async fn session_row_until(pair: &Pair, session: &str, done: impl Fn(&Value) -> bool) -> Value {
    step(&format!("session row {session}"));
    let mut last = Value::Null;
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    let found = tokio::time::timeout(WAIT, async {
        loop {
            tick.tick().await;
            let (_, body) = pair.gateway("/api/v1/sessions").await;
            last = body;
            let row = last["sessions"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["target"]["sessionId"] == session);
            if let Some(row) = row.filter(|row| done(row)) {
                return row.clone();
            }
        }
    })
    .await;
    found.unwrap_or_else(|_| panic!("timed out waiting for session {session}: {last}"))
}

async fn session_ids(pair: &Pair) -> Vec<String> {
    bounded("the session list", pair.owner.client().list_sessions())
        .await
        .expect("sessions")
}

/// Two tabs: a split of one agent and one shell, and a second agent.
async fn standard_layout(pair: &Pair) -> (Vec<Pane>, Value) {
    let panes = vec![
        spawn(pair, "agent-1", Some(1)).await,
        spawn(pair, "shell-1", None).await,
        spawn(pair, "agent-2", Some(2)).await,
    ];
    let tabs = json!([
        tab("t1", "terminal", split(leaf(&panes[0]), leaf(&panes[1]))),
        tab("t2", "terminal", leaf(&panes[2])),
    ]);
    publish_from_owner(pair, tabs.clone()).await;
    (panes, tabs)
}

/// Waits for the replacement ids, the resumed agents and the reopened shell.
async fn assert_restored(pair: &Pair, panes: &[Pane], before: &Value) -> Value {
    let tabs = owner_layout_until(pair, "replacement ids", |tabs| {
        leaves(tabs)
            .iter()
            .all(|(_, leaf, session)| *session != session_of(before, leaf))
    })
    .await;
    assert_eq!(
        positions(&tabs),
        positions(before),
        "same tabs and leaf ids"
    );
    for pane in panes {
        let session = session_of(&tabs, &pane.leaf);
        match &pane.conversation {
            Some(id) => {
                pair.stubs
                    .until("resumed agent", |_| pair.stubs.live(id).len() == 1)
                    .await;
                let row = session_row_until(pair, &session, |row| {
                    row["continuity"]["state"] == "restored"
                })
                .await;
                assert_eq!(row["continuity"]["owned"], true, "{row}");
            }
            None => {
                let row = session_row_until(pair, &session, |row| {
                    row["continuity"]["state"] == "interrupted"
                })
                .await;
                assert_eq!(row["running"], true, "a reopened shell runs: {row}");
                let client = pair.owner.client();
                let shown = bounded(
                    "the reopened shell's history",
                    client.attach(&session, None),
                )
                .await
                .expect("attach");
                let history = String::from_utf8_lossy(&shown.history).into_owned();
                assert!(
                    history.contains("[Ferryx:") && history.contains("interrupted"),
                    "no notice in the reopened shell: {history:?}"
                );
                assert_eq!(
                    row["continuity"]["recoveredFrom"],
                    session_of(before, &pane.leaf).as_str()
                );
                #[cfg(windows)]
                real_shell(pair, "the reopened shell", &session).await;
                pair.stubs
                    .until("reopened shell in its directory", |stubs| {
                        stubs.iter().any(|stub| {
                            stub.alive
                                && stub.role == "shell"
                                && std::path::Path::new(&stub.cwd).canonicalize().ok()
                                    == pair.owner.project().canonicalize().ok()
                        })
                    })
                    .await;
            }
        }
    }
    tabs
}

async fn assert_gone_everywhere(pair: &Pair, session: &str, pid: u64) {
    pair.stubs
        .until("closed process to end", |stubs| {
            stubs.iter().all(|stub| stub.pid != pid || !stub.alive)
        })
        .await;
    let absent = |tabs: &Value| leaves(tabs).iter().all(|row| row.2 != session);
    owner_layout_until(pair, "closed session to leave every tab", absent).await;
    let (_, seen) = viewer_layout(pair, None).await;
    assert!(
        absent(&seen),
        "second machine still shows {session}: {seen}"
    );
    assert!(!session_ids(pair).await.iter().any(|id| id == session));
}

async fn within_propagation<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(PROPAGATION, future)
        .await
        .unwrap_or_else(|_| panic!("{what} took more than {PROPAGATION:?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_a_layout_changes_propagate_both_directions() {
    let pair = Pair::start().await;
    let first = spawn(&pair, "shell-1", None).await;
    let second = spawn(&pair, "shell-2", None).await;
    let file = content_tab(
        "f",
        "file",
        json!({"paneKind": "file", "fileRelPath": "README.md"}),
    );
    let browser = content_tab(
        "b",
        "browser",
        json!({"paneKind": "browser", "url": "https://example.com/"}),
    );
    let terminal = tab("t1", "terminal", split(leaf(&first), leaf(&second)));
    let mut arranged = terminal.clone();
    arranged["label"] = json!("renamed");
    arranged["pinned"] = json!(true);
    arranged["paneTree"]["direction"] = json!("vertical");
    arranged["paneTree"]["ratio"] = json!(0.25);
    let steps = [
        json!([tab("t1", "terminal", leaf(&first))]),
        json!([terminal.clone()]),
        json!([arranged]),
        json!([terminal.clone(), file.clone(), browser.clone()]),
        json!([browser.clone(), terminal.clone(), file.clone()]),
        json!([browser, file]),
    ];
    // Twice, the second time with the sides swapped: every kind of change goes both ways.
    let both = (0..2).flat_map(|pass| steps.iter().enumerate().map(move |step| (pass, step)));
    for (pass, (index, tabs)) in both {
        let (revision, _) = viewer_layout(&pair, None).await;
        let from_owner = (index + pass) % 2 == 0;
        let seen = if from_owner {
            let poll = viewer_layout(&pair, Some(revision));
            within_propagation("owner to viewer", async {
                tokio::join!(poll, publish_from_owner(&pair, tabs.clone())).0
            })
            .await
        } else {
            let poll = owner_layout(&pair, Some(revision));
            within_propagation("viewer to owner", async {
                tokio::join!(poll, publish_from_viewer(&pair, tabs)).0
            })
            .await
        };
        assert_eq!(leaves(&seen.1), leaves(tabs), "step {index}");
        assert_eq!(contents(&seen.1), contents(tabs), "step {index}");
        assert_eq!(shape(&seen.1), shape(tabs), "step {index}");
    }
}

async fn forced_kill(ignore_hangup: bool, wait_for_record: bool) {
    let mut pair = Pair::start().await;
    if ignore_hangup {
        // Takes effect for the daemon started here and every process it spawns.
        pair.owner.switch_on(STUB_IGNORE_HUP_ENV);
        pair.owner.kill();
        pair.restart_owner().await;
    }
    let (panes, before) = standard_layout(&pair).await;
    let mut layout = before.clone();
    pair.viewer.kill();
    if wait_for_record {
        // A survivor is known by the agent process the daemon observed beside the pane's child.
        for pane in panes.iter().filter(|pane| pane.conversation.is_some()) {
            record_until(
                &pair,
                "the agent process to be recorded",
                &pane.session,
                |record| {
                    record["processes"]
                        .as_array()
                        .is_some_and(|list| list.len() > 1)
                },
            )
            .await;
        }
    }
    for round in 1..=2 {
        pair.owner.kill();
        if !ignore_hangup {
            panes_hung_up(&pair).await;
        }
        pair.restart_owner().await;
        if ignore_hangup {
            // A survivor keeps the conversation: it must never be resumed beside itself.
            for pane in &panes {
                let Some(id) = &pane.conversation else {
                    continue;
                };
                let session = session_of(&owner_layout(&pair, None).await.1, &pane.leaf);
                session_row_until(&pair, &session, |row| {
                    row["continuity"]["state"] == "interrupted"
                })
                .await;
                // Nor at a client's request, while the old process still runs it.
                let response = pair.owner.request(resume_request(&pair, id)).await;
                let live = pair.stubs.live(id);
                assert_eq!(live.len(), 1, "round {round}");
                let DaemonResponse::Error { code, details, .. } = &response else {
                    panic!("expected a conflict naming {session}, round {round}: {response:?}");
                };
                assert_eq!(
                    code.as_deref(),
                    Some("AGENT_SESSION_CONFLICT"),
                    "{response:?}"
                );
                let details = details.as_ref().expect("conflict details");
                assert_eq!(
                    details["existingSessionId"],
                    session.as_str(),
                    "{response:?}"
                );
                assert_eq!(details["survivorPid"], live[0].pid, "{response:?}");
                assert_eq!(pair.stubs.starts(id), 1, "resumed twice, round {round}");
            }
        } else {
            layout = assert_restored(&pair, &panes, &layout).await;
            for id in panes.iter().filter_map(|pane| pane.conversation.as_ref()) {
                // A resumed process connects after its row already reads `restored`.
                pair.stubs
                    .until("the resume of this round", |stubs| {
                        stubs.iter().filter(|stub| stub.args.contains(id)).count() > round
                    })
                    .await;
                assert_eq!(pair.stubs.starts(id), 1 + round, "one resume per loss");
            }
        }
    }
    // A client that was never connected before now sees everything.
    pair.viewer.start().await;
    let (_, seen) = viewer_layout(&pair, None).await;
    assert_eq!(positions(&seen), positions(&before));
    assert_eq!(leaves(&seen), leaves(&owner_layout(&pair, None).await.1));
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_b_forced_kill_restores_for_a_first_time_client() {
    forced_kill(false, false).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn scenario_b_sighup_ignoring_agent_is_not_resumed_twice() {
    forced_kill(true, true).await;
}

/// The daemon dies before it may have observed the agent, which recovery then finds itself.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn scenario_b_sighup_ignoring_agent_killed_before_its_record_is_not_resumed_twice() {
    forced_kill(true, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_c_offline_client_returns_after_recovery() {
    let mut pair = Pair::start().await;
    let (panes, before) = standard_layout(&pair).await;
    assert_eq!(leaves(&viewer_layout(&pair, None).await.1), leaves(&before));
    pair.viewer.kill();
    pair.owner.kill();
    panes_hung_up(&pair).await;
    pair.restart_owner().await;
    let restored = assert_restored(&pair, &panes, &before).await;
    pair.viewer.start().await;
    assert_eq!(
        leaves(&viewer_layout(&pair, None).await.1),
        leaves(&restored)
    );
    for pane in &panes {
        let (status, body) = pair
            .gateway(&format!("/api/v1/sessions/{}", pane.session))
            .await;
        assert_eq!(status, 404, "{body}");
        let replacement = find_object(&body, "replacementSessionId")
            .unwrap_or_else(|| panic!("no replacement named: {body}"));
        assert_eq!(
            replacement["replacementSessionId"],
            session_of(&restored, &pane.leaf).as_str()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_d_closed_and_exited_panes_stay_gone() {
    let mut pair = Pair::start().await;
    let closed = spawn(&pair, "closed", Some(1)).await;
    // A shell: an agent's pane goes on to a return shell when the agent exits.
    let exited = spawn(&pair, "exited", None).await;
    // An agent that quit while its shell stays open.
    let quit_conversation = pair.conversation(3);
    write_transcript(&pair, &quit_conversation);
    let quit = spawn(&pair, "quit", Some(3)).await;
    let kept = spawn(&pair, "kept", None).await;
    publish_from_owner(
        &pair,
        json!([
            tab("a", "terminal", leaf(&closed)),
            tab("b", "terminal", leaf(&exited)),
            tab("c", "terminal", leaf(&quit)),
            tab("d", "terminal", leaf(&kept))
        ]),
    )
    .await;
    record_until(&pair, "the agent to be observed", &quit.session, |record| {
        record["processes"]
            .as_array()
            .is_some_and(|list| list.len() > 1)
    })
    .await;
    pair.stubs.tell(quit.pid, "exit 0");
    record_until(
        &pair,
        "the agent's quit to be recorded",
        &quit.session,
        |record| record["kind"] == "shell" && record["agentEndedAtMs"].is_number(),
    )
    .await;
    let response = pair
        .owner
        .request(json!({"type": "close", "sessionId": closed.session, "removePanes": true}))
        .await;
    assert!(
        !matches!(response, DaemonResponse::Error { .. }),
        "{response:?}"
    );
    end_shell(&pair, &exited, 0).await;
    owner_layout_until(&pair, "daemon to see the close and the exit", |tabs| {
        leaves(tabs).iter().all(|row| row.2 != closed.session)
    })
    .await;
    record_until(
        &pair,
        "the exit to be recorded",
        &exited.session,
        |record| record["state"] == "exited",
    )
    .await;
    // Rebooted within 30 s of the exit.
    pair.owner.kill();
    panes_hung_up(&pair).await;
    pair.owner.reboot_clock();
    pair.restart_owner().await;
    let tabs = owner_layout_until(&pair, "kept shell to be replaced", |tabs| {
        leaves(tabs)
            .iter()
            .any(|row| row.1 == "kept" && row.2 != kept.session)
    })
    .await;
    for gone in ["closed", "exited"] {
        assert!(
            leaves(&tabs).iter().all(|row| row.1 != gone),
            "{gone}: {tabs}"
        );
    }
    assert_eq!(pair.stubs.starts(&pair.conversation(1)), 1);
    let session = session_of(&tabs, "quit");
    let row = session_row_until(&pair, &session, |row| {
        row["continuity"]["state"] == "interrupted"
    })
    .await;
    assert_eq!(pair.stubs.starts(&quit_conversation), 1, "resumed, {row}");
}

/// The whole process group is killed, the panes a moment before the daemon, which still records
/// their ends. No marker, no reboot.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_d_panes_killed_with_the_daemon_keep_their_tabs() {
    let mut pair = Pair::start().await;
    let agent = spawn(&pair, "agent", Some(1)).await;
    let killed = spawn(&pair, "killed", None).await;
    let done = spawn(&pair, "done", None).await;
    let closed = spawn(&pair, "closed", None).await;
    publish_from_owner(
        &pair,
        json!([
            tab("a", "terminal", leaf(&agent)),
            tab("b", "terminal", leaf(&killed)),
            tab("c", "terminal", leaf(&done)),
            tab("d", "terminal", leaf(&closed))
        ]),
    )
    .await;
    record_until(
        &pair,
        "the agent to be observed",
        &agent.session,
        |record| {
            record["processes"]
                .as_array()
                .is_some_and(|list| list.len() > 1)
        },
    )
    .await;
    let response = pair
        .owner
        .request(json!({"type": "close", "sessionId": closed.session, "removePanes": true}))
        .await;
    assert!(
        !matches!(response, DaemonResponse::Error { .. }),
        "{response:?}"
    );
    end_shell(&pair, &done, 0).await;
    record_until(&pair, "the exit to be recorded", &done.session, |record| {
        record["state"] == "exited"
    })
    .await;
    // The agent first: the daemon may take half a minute to see that it left its pane.
    #[cfg(unix)]
    let kill = |pid: u64| {
        // SAFETY: signals a stub process of this test.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    };
    #[cfg(unix)]
    kill(agent.pid);
    #[cfg(windows)]
    pair.stubs.tell(agent.pid, "exit 1");
    record_until(
        &pair,
        "the agent's end to be recorded",
        &agent.session,
        |record| record["agentEndedAtMs"].is_number() || record["state"] == "exited",
    )
    .await;
    #[cfg(unix)]
    kill(killed.pid);
    #[cfg(windows)]
    end_shell(&pair, &killed, 1).await;
    record_until(
        &pair,
        "the kill to be recorded",
        &killed.session,
        |record| record["state"] == "exited",
    )
    .await;
    pair.owner.kill();
    panes_hung_up(&pair).await;
    pair.restart_owner().await;

    for pane in [&agent, &killed] {
        session_row_until(&pair, &pane.session, |row| {
            row["continuity"]["state"] == "interrupted"
        })
        .await;
    }
    // On the owner, and on the other machine that shows its tabs.
    let kept =
        |tabs: &Value| -> Vec<String> { leaves(tabs).into_iter().map(|row| row.1).collect() };
    assert_eq!(
        kept(&owner_layout(&pair, None).await.1),
        ["agent", "killed"]
    );
    assert_eq!(
        kept(&viewer_layout(&pair, None).await.1),
        ["agent", "killed"]
    );
    assert_eq!(pair.stubs.starts(&pair.conversation(1)), 1, "not resumed");

    for pane in [&agent, &killed] {
        let response = pair
            .owner
            .request(json!({"type": "retryPaneRestore", "sessionId": pane.session}))
            .await;
        assert!(
            matches!(response, DaemonResponse::RetryPaneRestoreOk),
            "{response:?}"
        );
    }
    let id = pair.conversation(1);
    pair.stubs
        .until("the agent to be resumed once", |stubs| {
            stubs
                .iter()
                .any(|stub| stub.alive && stub.args.contains(&id))
        })
        .await;
    assert_eq!(pair.stubs.starts(&id), 2);
}

/// Ends the shell of `pane` with `code` and waits until it is gone.
async fn end_shell(pair: &Pair, pane: &Pane, code: i32) {
    #[cfg(not(windows))]
    pair.stubs.tell(pane.pid, &format!("exit {code}"));
    // A real shell takes it on its terminal.
    #[cfg(windows)]
    {
        use base64::Engine as _;
        let line = base64::engine::general_purpose::STANDARD.encode(format!("exit {code}\r"));
        let response = pair
            .owner
            .request(json!({"type": "write", "sessionId": pane.session, "data": line}))
            .await;
        assert!(
            !matches!(response, DaemonResponse::Error { .. }),
            "{response:?}"
        );
    }
    pair.stubs
        .until(&format!("exit {code}"), |stubs| {
            stubs.iter().all(|stub| stub.pid != pane.pid || !stub.alive)
        })
        .await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn scenario_e_reboot_terminates_panes_then_the_daemon() {
    let mut pair = Pair::start().await;
    let (panes, before) = standard_layout(&pair).await;
    for stub in pair.stubs.all() {
        // SAFETY: signals a stub process of this test.
        unsafe { libc::kill(stub.pid as i32, libc::SIGTERM) };
    }
    pair.owner.terminate();
    pair.stubs
        .until("panes to end", |stubs| stubs.iter().all(|stub| !stub.alive))
        .await;
    pair.owner.reboot_clock();
    pair.restart_owner().await;
    assert_restored(&pair, &panes, &before).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_f_network_cut_keeps_the_process() {
    let pair = Pair::start().await;
    let pane = spawn(&pair, "agent", Some(1)).await;
    publish_from_owner(&pair, json!([tab("t", "terminal", leaf(&pane))])).await;
    let (revision, seen) = viewer_layout(&pair, None).await;
    let pid = process(&pair, &pane).pid;
    let proxy = attach(&pair, &pane.session).await;
    let client = pair.viewer.client();
    let attached = bounded("the viewer's attach", client.attach(&proxy, None)).await;
    let mut stream = attached.expect("attach the proxy").messages;
    let generation = connection_until(&mut stream, "the proxy to connect", "Connected").await;
    probe(&pair, &proxy, generation, &mut stream, "probe before-cut").await;
    pair.route.cut.send_replace(true);
    message_until(&mut stream, "the proxy to report the loss", |message| {
        matches!(message, DaemonStreamMessage::RemoteStatus { state, .. }
            if format!("{state:?}") != "Connected")
    })
    .await;
    let request = json!({"kind": "layoutGet", "workspaceId": WORKSPACE, "worktreeKey": null,
        "afterRevision": null});
    assert!(pair.operation(request).await.is_err(), "the route is cut");
    pair.route.cut.send_replace(false);
    let generation = connection_until(&mut stream, "the proxy to reconnect", "Connected").await;
    probe(&pair, &proxy, generation, &mut stream, "probe after-cut").await;
    let (after, again) = viewer_layout(&pair, None).await;
    assert_eq!((after, leaves(&again)), (revision, leaves(&seen)));
    assert_eq!(process(&pair, &pane).pid, pid);
    assert_eq!(pair.stubs.starts(&pair.conversation(1)), 1);
}

type Events = tokio::sync::mpsc::Receiver<DaemonRemoteEvent>;

/// The next event about a paired host's layouts that the viewer's daemon sends its windows.
async fn paired_layout_event(events: &mut Events, what: &str) -> Value {
    bounded(what, async {
        loop {
            let event = events.recv().await.expect("the event stream is open");
            if event.event == PAIRED_WORKSPACE_LAYOUT_CHANGED_EVENT {
                return event.payload;
            }
        }
    })
    .await
}

/// Waits for the "read again" of a new connection, then puts on the owner until the viewer hears
/// of that very put. Only another "read again" excuses one it does not hear of.
async fn hears_puts_again(pair: &Pair, events: &mut Events, label: &str) {
    let read_again = json!({"hostId": pair.host_id(), "workspaceId": null});
    let mut event = paired_layout_event(events, "the read again of a connection").await;
    assert_eq!(event, read_again, "a connection starts with a read again");
    for put in 0.. {
        let mut file = content_tab(
            "f",
            "file",
            json!({"paneKind": "file", "fileRelPath": "README.md"}),
        );
        file["label"] = json!(format!("{label} {put}"));
        let revision = publish_from_owner(pair, json!([file])).await;
        let change = json!({"hostId": pair.host_id(), "workspaceId": WORKSPACE,
            "worktreeKey": null, "revision": revision.to_string()});
        event = paired_layout_event(events, "the owner's put at the viewer").await;
        if event == change {
            return;
        }
        assert_eq!(event, read_again, "expected {change}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_l_an_owner_layout_put_reaches_the_viewers_windows_and_a_cut_is_made_up_for() {
    let pair = Pair::start().await;
    // Subscribed while no connection can stand, so that the next one is heard from its start.
    pair.cut_route().await;
    let client = pair.viewer.client();
    let subscribed = bounded("the event stream", client.subscribe_remote_events()).await;
    let mut events = subscribed.expect("subscribe as a window does");
    pair.route.cut.send_replace(false);
    hears_puts_again(&pair, &mut events, "connected").await;

    pair.cut_route().await;
    let browser = content_tab(
        "b",
        "browser",
        json!({"paneKind": "browser", "url": "https://example.com/"}),
    );
    publish_from_owner(&pair, json!([browser])).await;
    pair.route.cut.send_replace(false);
    // The put during the cut is not named, only covered by the read again that comes first.
    hears_puts_again(&pair, &mut events, "healed").await;
}

type Messages = tokio::sync::mpsc::Receiver<DaemonStreamMessage<'static>>;

async fn message_until(
    stream: &mut Messages,
    what: &str,
    mut done: impl FnMut(&DaemonStreamMessage<'static>) -> bool,
) {
    bounded(what, async {
        loop {
            let message = stream.recv().await;
            let message = message.unwrap_or_else(|| panic!("the stream ended before {what}"));
            if done(&message) {
                return;
            }
        }
    })
    .await;
}

/// Waits for the proxy to report `wanted` and returns its control generation.
async fn connection_until(stream: &mut Messages, what: &str, wanted: &str) -> u64 {
    let mut found = 0;
    message_until(stream, what, |message| match message {
        DaemonStreamMessage::RemoteStatus {
            state, generation, ..
        } if format!("{state:?}") == wanted => {
            found = *generation;
            true
        }
        _ => false,
    })
    .await;
    found
}

/// Types `line` into the proxy and waits for the pane's process to answer it.
async fn probe(pair: &Pair, proxy: &str, generation: u64, stream: &mut Messages, line: &str) {
    let client = pair.viewer.client();
    let input = format!("{line}\r").into_bytes();
    let write = client.write_terminal_at_generation(proxy, Some(generation), input);
    bounded("input through the proxy", write)
        .await
        .expect("write through the proxy");
    let answer = format!("got {line}");
    let mut seen = Vec::new();
    message_until(stream, &answer, |message| {
        match message {
            DaemonStreamMessage::Output { data, .. } => seen.extend_from_slice(data),
            DaemonStreamMessage::Lagged { history, .. } => seen.extend_from_slice(history),
            _ => {}
        }
        String::from_utf8_lossy(&seen).contains(&answer)
    })
    .await;
}

#[cfg(unix)]
async fn worktree_order(pair: &Pair) -> Value {
    let client = pair.owner.client();
    let view = bounded(
        "the workspace view",
        client.workspace_view_get(WORKSPACE, None),
    )
    .await
    .expect("view");
    serde_json::to_value(view).unwrap()
}

/// Puts a worktree order in place and makes the agent of `pane` raise an unread mark.
#[cfg(unix)]
async fn order_and_mark(pair: &Pair, pane: &Pane) -> Value {
    let view = worktree_order(pair).await;
    let client = pair.owner.client();
    let put = client.workspace_view_put(
        WORKSPACE,
        view["revision"].as_u64().unwrap(),
        Some(vec!["wt:second".into(), "main".into()]),
        Vec::new(),
    );
    bounded("the workspace view put", put)
        .await
        .expect("view put");
    let pid = process(pair, pane).pid;
    pair.stubs.tell(pid, "osc working:app=claude");
    pair.stubs.tell(pid, "osc done:app=claude");
    let mut revision = None;
    step("an unread mark");
    tokio::time::timeout(WAIT, async {
        loop {
            let view = pair
                .owner
                .client()
                .workspace_view_get(WORKSPACE, revision)
                .await
                .expect("view");
            revision = Some(view.revision);
            if !view.marks.is_empty() {
                return serde_json::to_value(view).unwrap();
            }
        }
    })
    .await
    .expect("timed out waiting for an unread mark")
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn scenario_g_handover_keeps_ids_layout_and_marks() {
    let mut pair = Pair::start().await;
    let (panes, before) = standard_layout(&pair).await;
    let view = order_and_mark(&pair, &panes[0]).await;
    let own: Vec<(&str, u64)> = panes
        .iter()
        .map(|pane| (pane.leaf.as_str(), process(&pair, pane).pid))
        .collect();
    let seen = pair.stubs.all().len();
    pair.handover_owner().await;
    assert_eq!(leaves(&owner_layout(&pair, None).await.1), leaves(&before));
    let after = worktree_order(&pair).await;
    assert_eq!(after["worktreeOrder"], view["worktreeOrder"]);
    assert_eq!(after["marks"], view["marks"]);
    let all = pair.stubs.all();
    for (leaf, pid) in own {
        let stub = all.iter().find(|stub| stub.pid == pid);
        assert!(
            stub.is_some_and(|stub| stub.alive),
            "handover lost the process of {leaf}: {stub:?}"
        );
    }
    assert_eq!(
        all.len(),
        seen,
        "handover started a process: {:?}",
        &all[seen..]
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn scenario_g_handover_while_restores_are_queued() {
    let mut pair = Pair::start().await;
    // More panes than are restored at once, so some are still queued at readiness.
    let mut panes = Vec::new();
    for index in 1..=7 {
        panes.push(spawn(&pair, &format!("agent-{index}"), Some(index)).await);
    }
    let tabs: Vec<Value> = panes
        .iter()
        .map(|pane| tab(&pane.leaf, "terminal", leaf(pane)))
        .collect();
    publish_from_owner(&pair, json!(tabs)).await;
    let before = owner_layout(&pair, None).await.1;
    pair.owner.switch_on(RESTORE_ONE_THEN_HOLD_ENV);
    pair.owner.kill();
    panes_hung_up(&pair).await;
    pair.restart_owner().await;
    let planned = owner_layout(&pair, None).await.1;
    pair.stubs
        .until("the one restore the daemon starts", |_| {
            panes
                .iter()
                .filter_map(|pane| pane.conversation.as_ref())
                .any(|id| pair.stubs.starts(id) == 2)
        })
        .await;
    let queued = panes
        .iter()
        .filter_map(|pane| pane.conversation.as_ref())
        .filter(|id| pair.stubs.starts(id) == 1)
        .count();
    assert_eq!(queued, panes.len() - 1, "restores queued at the handover");
    pair.owner.switch_off(RESTORE_ONE_THEN_HOLD_ENV);
    pair.handover_owner().await;
    let restored = assert_restored(&pair, &panes, &before).await;
    assert_eq!(leaves(&restored), leaves(&planned), "handover changed ids");
    for pane in panes.iter().filter_map(|pane| pane.conversation.as_ref()) {
        assert_eq!(pair.stubs.live(pane).len(), 1);
        assert_eq!(pair.stubs.starts(pane), 2, "one start per loss");
    }
}

/// An SSH route is the owner's socket carried by a byte forwarder, so it is one here.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn scenario_h_layout_and_marks_through_a_forwarded_route() {
    let pair = Pair::start().await;
    let (panes, before) = standard_layout(&pair).await;
    let view = order_and_mark(&pair, &panes[0]).await;
    let forwarded = pair.viewer.root.join("fwd.sock");
    let listener = tokio::net::UnixListener::bind(&forwarded).unwrap();
    let target = pair.owner.socket();
    let forwarder = tokio::spawn(async move {
        loop {
            let (mut near, _) = listener.accept().await.unwrap();
            let target = target.clone();
            tokio::spawn(async move {
                let mut far = tokio::net::UnixStream::connect(target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
            });
        }
    });
    let client = ferryx_daemon::daemon::client::DaemonClient::new_with_socket(forwarded);
    let get = client.layout_get(WORKSPACE, None, None, Vec::new());
    let layout = bounded("the forwarded layout", get).await.expect("layout");
    let tabs = serde_json::to_value(&layout.tabs).unwrap();
    assert_eq!(leaves(&tabs), leaves(&before));
    let get = client.workspace_view_get(WORKSPACE, None);
    let seen = bounded("the forwarded view", get).await.unwrap();
    let seen = serde_json::to_value(seen).unwrap();
    assert_eq!(seen["worktreeOrder"], view["worktreeOrder"]);
    assert_eq!(seen["marks"], view["marks"]);
    let reversed: Vec<_> = layout.tabs.iter().cloned().rev().collect();
    let another = LayoutBase {
        revision: layout.revision,
        start_id: Some("another".into()),
    };
    let put = client.layout_put(WORKSPACE, None, another, reversed.clone());
    let refused = bounded("the put of another start", put).await.unwrap();
    assert!(refused.conflict);
    let put = client.layout_put(WORKSPACE, None, &layout, reversed);
    bounded("the forwarded layout put", put)
        .await
        .expect("layout put");
    let mut expected = leaves(&before);
    expected.rotate_right(1);
    assert_eq!(leaves(&owner_layout(&pair, None).await.1), expected);
    forwarder.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_i_old_requests_and_a_host_without_the_capability() {
    let pair = Pair::start().await;
    // An older client sends neither the new request fields nor reads the new answers.
    let pane = spawn(&pair, "shell", None).await;
    let tabs = json!([tab("t", "terminal", leaf(&pane))]);
    publish_from_viewer(&pair, &tabs).await;
    // An older desktop's long poll names no pending leaves.
    let old = pair
        .owner
        .request(json!({"type": "layoutGet", "workspaceId": WORKSPACE}))
        .await;
    let DaemonResponse::LayoutOk { layout } = old else {
        panic!("layoutGet without pendingLeaves: {old:?}");
    };
    assert_eq!(
        leaves(&serde_json::to_value(layout.tabs).unwrap()),
        leaves(&tabs)
    );
    let capabilities = pair
        .operation(json!({"kind": "capabilities"}))
        .await
        .expect("capabilities");
    assert!(
        capabilities.to_string().contains("paneContinuityV1"),
        "the owner does not advertise continuity: {capabilities}"
    );
    // A row from an older host carries no `continuity`, and must still be accepted.
    let (_, sessions) = pair.gateway("/api/v1/sessions").await;
    let mut row = sessions["sessions"][0].clone();
    row.as_object_mut().unwrap().remove("continuity");
    serde_json::from_value::<ferryx_daemon_client::remote::machine_protocol::Session>(row)
        .expect("a row from an older host");
    // An older desktop closes a paired pane with two requests, neither with `removePanes`: the
    // owner is asked to end its session, then the local proxy is closed. The layout is left for
    // that client to publish.
    let closed = device_pane(&pair).await;
    publish_from_owner(&pair, json!([tab("old", "terminal", leaf(&closed))])).await;
    let proxy = attach(&pair, &closed.session).await;
    let row = session_row_until(&pair, &closed.session, |_| true).await;
    pair.operation(
        json!({"kind": "closeSession", "sessionId": closed.session, "request": {
        "requestId": uuid::Uuid::new_v4(), "daemonEpoch": row["target"]["daemonEpoch"]}}),
    )
    .await
    .expect("an older client's close on the owner");
    let response = pair
        .viewer
        .request(json!({"type": "close", "sessionId": proxy}))
        .await;
    assert!(
        !matches!(response, DaemonResponse::Error { .. }),
        "{response:?}"
    );
    pair.stubs
        .until("closed process to end", |stubs| {
            stubs
                .iter()
                .all(|stub| stub.pid != closed.pid || !stub.alive)
        })
        .await;
    let (_, tabs) = owner_layout(&pair, None).await;
    assert_eq!(session_of(&tabs, &closed.leaf), closed.session, "{tabs}");
}

/// The second machine's desktop asks for `removePanes`; a host that does not advertise the
/// capability refuses that key, so its client must send a bare close.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_i_new_client_closes_on_a_host_without_the_capability() {
    let mut pair = Pair::start().await;
    pair.owner.switch_on(WITHOUT_CONTINUITY_ENV);
    pair.owner.kill();
    pair.restart_owner().await;
    let capabilities = pair
        .operation(json!({"kind": "capabilities"}))
        .await
        .expect("capabilities");
    assert!(
        !capabilities.to_string().contains("paneContinuityV1"),
        "the switch did not take: {capabilities}"
    );
    // Created by the second machine: a bare close is only for the device that owns a session.
    let pane = device_pane(&pair).await;
    publish_from_owner(&pair, json!([tab("t", "terminal", leaf(&pane))])).await;
    let pid = process(&pair, &pane).pid;
    let proxy = attach(&pair, &pane.session).await;
    close_on_viewer(&pair, &proxy).await;
    pair.stubs
        .until("closed process to end", |stubs| {
            stubs.iter().all(|stub| stub.pid != pid || !stub.alive)
        })
        .await;
    // Only a close with `removePanes` edits the owner's layout.
    let (_, tabs) = owner_layout(&pair, None).await;
    assert_eq!(session_of(&tabs, &pane.leaf), pane.session, "{tabs}");
}

/// A shell the second machine creates on the owner.
async fn device_pane(pair: &Pair) -> Pane {
    let before = pair.stubs.all().len();
    let created = pair
        .operation(json!({"kind": "createSession", "request": {
            "requestId": uuid::Uuid::new_v4(), "workspaceId": WORKSPACE,
            "worktree": null, "inheritFromSessionId": null, "cwdRelative": null,
            "cols": 80, "rows": 24, "startup": {"kind": "shell"}}}))
        .await
        .expect("device-created pane");
    let target = find_object(&created, "sessionId").expect("a session id");
    let session = target["sessionId"].as_str().unwrap().to_string();
    let pid = started(pair, "device pane", before, None, &session).await;
    Pane {
        leaf: "shared".into(),
        session,
        conversation: None,
        pid,
    }
}

pub async fn attach(pair: &Pair, session: &str) -> String {
    let row = session_row_until(pair, session, |_| true).await;
    pair.attach_on_viewer(&row["target"]).await
}

/// The second machine's user closes the pane: its daemon records the intent and asks the owner.
async fn close_on_viewer(pair: &Pair, proxy: &str) {
    let response = pair
        .viewer
        .request(json!({"type": "close", "sessionId": proxy, "removePanes": true}))
        .await;
    assert!(
        !matches!(response, DaemonResponse::Error { .. }),
        "{response:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_j_thirty_kills_never_duplicate_or_resurrect() {
    let seed: u64 = std::env::var("PANE_CONTINUITY_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(rand::random);
    println!("scenario J seed {seed}");
    let mut random = StdRng::seed_from_u64(seed);
    let mut pair = Pair::start().await;
    let mut agents = 0;
    // Closed panes, with how often their conversation had started when they were closed.
    let mut closed: Vec<(String, u32, usize)> = Vec::new();
    for round in 0..30 {
        step(&format!("round {round}"));
        pair.stubs
            .round
            .store(round, std::sync::atomic::Ordering::SeqCst);
        // A pane restored twice is parked by the product, so fresh ones keep arriving. The odd
        // rounds spawn nothing: their kill follows the last restart closely.
        if round % 2 == 0 {
            for _ in 0..2 {
                agents += 1;
                add_agent(&pair, agents).await;
            }
        }
        let closing = round % 10 == 5;
        if closing {
            pair.owner.switch_on(RESTORE_ONE_THEN_HOLD_ENV);
        }
        // Kill after a random number of further process events, so kills land mid-restore.
        let target = pair.stubs.all().len() + random.gen_range(0..=2);
        let _ = tokio::time::timeout(
            Duration::from_millis(random.gen_range(0..1500)),
            pair.stubs
                .until("process events", |stubs| stubs.len() >= target),
        )
        .await;
        let tabs = owner_layout(&pair, None).await.1;
        if let Some(broken) = violation(&pair, &closed, &tabs) {
            panic!("seed {seed} round {round}, before the kill: {broken}");
        }
        pair.owner.kill();
        panes_hung_up(&pair).await;
        // Read while no daemon runs, so that it disturbs no write.
        step(&format!("records left:{}", verdicts(&pair.owner.root)));
        let mark = pair.stubs.all().len();
        pair.restart_owner().await;
        pair.stubs
            .until("a restore of this round", |stubs| {
                stubs
                    .iter()
                    .skip(mark)
                    .any(|stub| conversation_of(stub).is_some())
            })
            .await;
        if closing {
            // One restore was started and the rest are held: a pane without a new process is in
            // flight.
            let tabs = owner_layout(&pair, None).await.1;
            let new = pair.stubs.all().split_off(mark);
            let (name, index) = (1..=agents)
                .rev()
                .map(|index| (format!("agent-{index}"), index))
                .find(|(name, index)| {
                    let id = pair.conversation(*index);
                    closed.iter().all(|(gone, ..)| gone != name)
                        && leaves(&tabs).iter().any(|row| row.1 == *name)
                        && !new.iter().any(|stub| stub.args.contains(&id))
                })
                .expect("a queued pane");
            let session = session_of(&tabs, &name);
            session_row_until(&pair, &session, |row| {
                row["continuity"]["state"] == "restoring"
            })
            .await;
            let starts = pair.stubs.starts(&pair.conversation(index));
            let response = pair
                .owner
                .request(json!({"type": "close", "sessionId": session, "removePanes": true}))
                .await;
            assert!(
                !matches!(response, DaemonResponse::Error { .. }),
                "{response:?}"
            );
            closed.push((name, index, starts));
            pair.owner.switch_off(RESTORE_ONE_THEN_HOLD_ENV);
        }
        let tabs = owner_layout(&pair, None).await.1;
        if let Some(broken) = violation(&pair, &closed, &tabs) {
            panic!("seed {seed} round {round}: {broken}");
        }
    }
    assert_eq!(closed.len(), 3, "seed {seed}");
    for (name, index, starts) in closed {
        let now = pair.stubs.starts(&pair.conversation(index));
        assert_eq!(
            now, starts,
            "seed {seed}: closed pane {name} was started again"
        );
    }
}

/// Spawns agent `index` and adds its tab to the layout, which restores rewrite meanwhile.
async fn add_agent(pair: &Pair, index: u32) {
    let pane = spawn(pair, &format!("agent-{index}"), Some(index)).await;
    let added = tab(&pane.leaf, "terminal", leaf(&pane));
    bounded("the layout to take a new agent", async {
        loop {
            let (base, mut tabs) = owner_layout(pair, None).await;
            tabs.as_array_mut().unwrap().push(added.clone());
            let client = pair.owner.client();
            let tabs = serde_json::from_value(tabs).unwrap();
            let outcome = client.layout_put(WORKSPACE, None, base, tabs).await;
            if !outcome.expect("layout put").conflict {
                return;
            }
        }
    })
    .await;
}

fn conversation_of(stub: &Stub) -> Option<&str> {
    let at = stub.args.find("c0ffee00-")?;
    stub.args.get(at..at + 36)
}

/// State and recorded processes of every pane record of `conversation`.
fn records_of(root: &std::path::Path, conversation: &str) -> String {
    pane_records(root)
        .into_iter()
        .filter(|(_, record)| record["providerSession"]["id"] == conversation)
        .map(|(id, record)| {
            format!(
                "\n  record {id} state {} processes {}",
                record["state"], record["processes"]
            )
        })
        .collect()
}

/// The state, attempts and reason of every pane that was not closed, by the end of its
/// conversation id.
fn verdicts(root: &std::path::Path) -> String {
    pane_records(root)
        .into_iter()
        .filter(|(_, record)| record["replacementId"].is_null() && record["state"] != "closed")
        .map(|(id, record)| {
            let conversation = record["providerSession"]["id"].as_str().unwrap_or(&id);
            format!(
                " {}={}/{}{}",
                &conversation[conversation.len().saturating_sub(3)..],
                record["state"].as_str().unwrap_or("?"),
                record["attempts"],
                record["continuity"]["reason"]
                    .as_str()
                    .map(|reason| format!("/{reason}"))
                    .unwrap_or_default(),
            )
        })
        .collect()
}

/// A broken rule of scenario J, and what helps to find out why.
struct Violation {
    rule: String,
    detail: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}{}", self.rule, self.detail)
    }
}

/// A stub of `stub`'s conversation that still ran when `stub` connected.
fn overlapped<'a>(all: &'a [Stub], stub: &Stub) -> Option<&'a Stub> {
    let id = conversation_of(stub)?;
    stub.beside
        .iter()
        .map(|&place| &all[place])
        .find(|other| conversation_of(other) == Some(id))
}

#[test]
fn an_overlap_is_told_by_the_process_and_not_by_its_reused_pid() {
    let stub = |pid, conversation: u32, beside: &[usize]| Stub {
        pid,
        role: "agent".into(),
        args: format!("--resume c0ffee00-0000-4000-8000-{conversation:012}"),
        cwd: String::new(),
        alive: true,
        beside: beside.to_vec(),
        round: 0,
        detail: Default::default(),
    };
    // Conversation 12 ended; its pid then went to conversation 11, which runs beside its resume.
    let all = [
        stub(3244, 12, &[]),
        stub(3244, 11, &[]),
        stub(8732, 12, &[1]),
    ];
    assert!(all.iter().all(|one| overlapped(&all, one).is_none()));
    // The same processes with the first one still running.
    let all = [
        stub(3244, 12, &[]),
        stub(3245, 11, &[0]),
        stub(8732, 12, &[0, 1]),
    ];
    assert_eq!(overlapped(&all, &all[2]).map(|other| other.pid), Some(3244));
}

/// The first rule of scenario J that does not hold: a conversation that ever had two live
/// processes, or a closed pane in the layout again.
fn violation(pair: &Pair, closed: &[(String, u32, usize)], tabs: &Value) -> Option<Violation> {
    let all = pair.stubs.all();
    for stub in &all {
        let Some(id) = conversation_of(stub) else {
            continue;
        };
        if let Some(other) = overlapped(&all, stub) {
            let index: u64 = id[24..].parse().unwrap();
            let mut detail = String::new();
            for one in [other, stub] {
                detail += &format!(
                    "\n  pid {} round {} alive {}: {}",
                    one.pid,
                    one.round,
                    one.alive,
                    one.detail.lock().unwrap()
                );
            }
            detail += &records_of(&pair.owner.root, id);
            return Some(Violation {
                rule: format!("two live processes of conversation {index}"),
                detail,
            });
        }
    }
    closed
        .iter()
        .find(|(name, ..)| leaves(tabs).iter().any(|row| row.1 == *name))
        .map(|(name, ..)| Violation {
            rule: format!("closed pane {name} returned"),
            detail: String::new(),
        })
}

/// Shows that J's checker catches what the resume claim prevents.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_j_without_the_resume_claim_the_duplicate_is_detected() {
    let mut pair = Pair::start().await;
    pair.owner.switch_on(SKIP_RESUME_CLAIM_ENV);
    pair.owner.kill();
    pair.restart_owner().await;
    let pane = spawn(&pair, "agent-1", Some(1)).await;
    publish_from_owner(&pair, json!([tab("t", "terminal", leaf(&pane))])).await;
    pair.owner.kill();
    panes_hung_up(&pair).await;
    pair.restart_owner().await;
    let id = pair.conversation(1);
    pair.stubs
        .until("restored agent", |_| pair.stubs.live(&id).len() == 1)
        .await;
    spawn(&pair, "again", Some(1)).await;
    let tabs = owner_layout(&pair, None).await.1;
    assert_eq!(
        violation(&pair, &[], &tabs)
            .map(|broken| broken.rule)
            .as_deref(),
        Some("two live processes of conversation 1")
    );
}

#[derive(Clone, Copy, Debug)]
enum Origin {
    Desktop,
    Restored,
    Device,
}

async fn close_everywhere(origin: Origin, from_viewer: bool) {
    let mut pair = Pair::start().await;
    let pane = match origin {
        Origin::Desktop => spawn(&pair, "shared", Some(1)).await,
        Origin::Restored => {
            let pane = spawn(&pair, "shared", Some(1)).await;
            publish_from_owner(&pair, json!([tab("seed", "terminal", leaf(&pane))])).await;
            pair.owner.kill();
            panes_hung_up(&pair).await;
            pair.restart_owner().await;
            let tabs = owner_layout_until(&pair, "restore", |tabs| {
                session_of(tabs, "shared") != pane.session
            })
            .await;
            let id = pair.conversation(1);
            pair.stubs
                .until("resumed", |_| pair.stubs.live(&id).len() == 1)
                .await;
            Pane {
                session: session_of(&tabs, "shared"),
                ..pane
            }
        }
        Origin::Device => device_pane(&pair).await,
    };
    publish_from_owner(
        &pair,
        json!([
            tab("one", "terminal", leaf(&pane)),
            tab("two", "terminal", leaf(&pane))
        ]),
    )
    .await;
    assert_eq!(
        viewer_layout(&pair, None).await.1.as_array().unwrap().len(),
        2
    );
    let pid = process(&pair, &pane).pid;
    let proxy = attach(&pair, &pane.session).await;
    let viewer = pair.viewer.client();
    let attached = bounded("the viewer's attach", viewer.attach(&proxy, None)).await;
    let mut stream = attached.expect("attach the proxy").messages;
    connection_until(&mut stream, "the proxy to connect", "Connected").await;
    if from_viewer {
        close_on_viewer(&pair, &proxy).await;
    } else {
        let response = pair
            .owner
            .request(json!({"type": "close", "sessionId": pane.session, "removePanes": true}))
            .await;
        assert!(
            !matches!(response, DaemonResponse::Error { .. }),
            "{response:?}"
        );
    }
    assert_gone_everywhere(&pair, &pane.session, pid).await;
    if from_viewer {
        let client = pair.viewer.client();
        let listed = bounded("the viewer's session list", client.list_sessions())
            .await
            .expect("sessions");
        assert!(
            !listed.contains(&proxy),
            "the proxy outlived the close: {listed:?}"
        );
    } else {
        message_until(
            &mut stream,
            "the second machine's pane to end",
            |message| match message {
                DaemonStreamMessage::Exit { .. } => true,
                DaemonStreamMessage::RemoteStatus { state, .. } => {
                    format!("{state:?}") == "Expired"
                }
                _ => false,
            },
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_k_close_from_the_owner_removes_every_copy() {
    for origin in [Origin::Desktop, Origin::Restored, Origin::Device] {
        println!("scenario K owner {origin:?}");
        close_everywhere(origin, false).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_k_close_from_the_second_machine_removes_every_copy() {
    for origin in [Origin::Desktop, Origin::Restored, Origin::Device] {
        println!("scenario K second machine {origin:?}");
        close_everywhere(origin, true).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_l_close_while_the_owner_is_cut_off_survives_a_viewer_restart() {
    let mut pair = Pair::start().await;
    let closed = spawn(&pair, "closed", Some(1)).await;
    let kept = spawn(&pair, "kept", Some(2)).await;
    let tabs = json!([
        tab("one", "terminal", leaf(&closed)),
        tab("two", "terminal", leaf(&kept))
    ]);
    publish_from_owner(&pair, tabs).await;
    let pid = process(&pair, &closed).pid;
    let proxy = attach(&pair, &closed.session).await;
    let client = pair.viewer.client();
    let attached = bounded("the viewer's attach", client.attach(&proxy, None)).await;
    let mut stream = attached.expect("attach the proxy").messages;
    connection_until(&mut stream, "the proxy to connect", "Connected").await;
    pair.route.cut.send_replace(true);
    message_until(&mut stream, "the proxy to report the loss", |message| {
        matches!(message, DaemonStreamMessage::RemoteStatus { state, .. }
            if format!("{state:?}") != "Connected")
    })
    .await;

    close_on_viewer(&pair, &proxy).await;
    drop(stream);
    pair.viewer.kill();
    pair.viewer.start().await;
    let (_, still) = owner_layout(&pair, None).await;
    assert_eq!(session_of(&still, "closed"), closed.session);
    assert_eq!(process(&pair, &closed).pid, pid);

    pair.route.cut.send_replace(false);
    assert_gone_everywhere(&pair, &closed.session, pid).await;
    let (_, seen) = viewer_layout(&pair, None).await;
    assert_eq!(session_of(&seen, "kept"), kept.session);
    let (_, held) = owner_layout(&pair, None).await;
    assert_eq!(session_of(&held, "kept"), kept.session);
    process(&pair, &kept);
}
