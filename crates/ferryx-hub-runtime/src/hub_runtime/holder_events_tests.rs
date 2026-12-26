use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::*;

const PRO: &str = "https://relay.test/host/mach-pro";
const AIR_ON_PRO: &str = "https://relay.test/host/mach-air";

fn holder(machine: &str) -> Holder {
    Holder {
        machine_id: Some(machine.to_owned()),
        label: Some(machine.to_owned()),
    }
}

/// Air (standby) paired to Pro (holder); Pro names Air `AIR_ON_PRO`.
fn names() -> HolderNames {
    HolderNames {
        holder_host: PRO.to_owned(),
        self_on_holder: Some(AIR_ON_PRO.to_owned()),
        holder_hosts: [(AIR_ON_PRO.to_owned(), "mach-air".to_owned())].into(),
        holder_inventory: true,
        own_hosts: [(PRO.to_owned(), "mach-pro".to_owned())].into(),
    }
}

/// What the fake source does on each open, in order: a socket fed by the test, or a refusal.
/// Past the plan an open never completes.
enum Open {
    Socket(mpsc::UnboundedReceiver<String>),
    Refused(&'static str),
}

struct FakeSource {
    plan: Mutex<VecDeque<Open>>,
    opened: mpsc::UnboundedSender<(Holder, Instant)>,
}

#[async_trait]
impl HolderEventSource for FakeSource {
    async fn open(&self, holder: &Holder) -> Result<HolderEvents, RequestFailure> {
        let _ = self.opened.send((holder.clone(), Instant::now()));
        let next = self.plan.lock().unwrap().pop_front();
        match next {
            Some(Open::Socket(frames)) => Ok(HolderEvents {
                names: names(),
                frames: futures_util::stream::unfold(frames, |mut frames| async move {
                    frames.recv().await.map(|frame| (Some(frame), frames))
                })
                .boxed(),
            }),
            Some(Open::Refused(code)) => Err(RequestFailure::new(code, "refused")),
            None => std::future::pending().await,
        }
    }
}

struct Harness {
    holders: watch::Sender<Option<Holder>>,
    opened: mpsc::UnboundedReceiver<(Holder, Instant)>,
    desktop: mpsc::UnboundedReceiver<(&'static str, Value)>,
}

fn start(first: Option<Holder>, plan: Vec<Open>) -> Harness {
    let (holders, followed) = watch::channel(first);
    let (opened_tx, opened) = mpsc::unbounded_channel();
    let (desktop_tx, desktop) = mpsc::unbounded_channel();
    let source = FakeSource {
        plan: Mutex::new(plan.into()),
        opened: opened_tx,
    };
    let sink = move |event: &'static str, payload: Value| {
        let _ = desktop_tx.send((event, payload));
    };
    tokio::spawn(async move { relay(followed, &source, &sink).await });
    Harness {
        holders,
        opened,
        desktop,
    }
}

fn socket() -> (mpsc::UnboundedSender<String>, Open) {
    let (tx, rx) = mpsc::unbounded_channel();
    (tx, Open::Socket(rx))
}

fn is_resync(event: &(&'static str, Value)) -> bool {
    event.0 == SUPERVISOR_PANEL_EVENT && event.1["type"] == "panel.resync"
}

#[tokio::test(start_paused = true)]
async fn holder_frames_reach_the_desktop_in_order_in_this_machines_names() {
    let (frames, open) = socket();
    let mut harness = start(Some(holder("mach-pro")), vec![open]);
    for frame in [
        json!({"type": "panel.session", "sessionRef": "local:p1", "session": {"sessionRef": "local:p1"}}),
        json!({"type": "inventoryInvalidated", "payload": {}}),
        json!({"type": "panel.session", "sessionRef": format!("{AIR_ON_PRO}:a1")}),
        json!({"type": "panel.decision", "sessionRef": format!("{AIR_ON_PRO}:a1"), "decision": {"question": "Run it?"}}),
        json!({"type": "panel.resync", "reason": "sessionUnavailable", "sessionRef": format!("{AIR_ON_PRO}:a1")}),
        json!({"sequence": "7", "type": "supervisorChanged", "payload": {"sessionId": "p1"}}),
        json!({"type": "panel.sessionRemoved", "sessionRef": "local:p2"}),
    ] {
        frames.send(frame.to_string()).unwrap();
    }
    let mut seen = Vec::new();
    for _ in 0..6 {
        seen.push(harness.desktop.recv().await.unwrap());
    }
    assert!(
        is_resync(&seen[0]),
        "a connect resyncs first: {:?}",
        seen[0]
    );
    assert_eq!(
        seen[1],
        (
            SUPERVISOR_PANEL_EVENT,
            json!({"type": "panel.session", "sessionRef": format!("{PRO}:p1"), "session": {"sessionRef": format!("{PRO}:p1")}})
        )
    );
    // Air's own pane session entry is dropped; the holder's decision and resync for it are kept.
    assert_eq!(
        seen[2],
        (
            SUPERVISOR_PANEL_EVENT,
            json!({"type": "panel.decision", "sessionRef": "local:a1", "decision": {"question": "Run it?"}})
        )
    );
    assert_eq!(
        seen[3],
        (
            SUPERVISOR_PANEL_EVENT,
            json!({"type": "panel.resync", "reason": "sessionUnavailable", "sessionRef": "local:a1"})
        )
    );
    assert_eq!(
        seen[4],
        (SUPERVISOR_CHANGED_EVENT, json!({"sessionId": "p1"}))
    );
    assert_eq!(
        seen[5],
        (
            SUPERVISOR_PANEL_EVENT,
            json!({"type": "panel.sessionRemoved", "sessionRef": format!("{PRO}:p2")})
        )
    );
    assert!(harness.desktop.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_dropped_socket_reconnects_after_the_first_backoff_and_resyncs() {
    let (first, open_first) = socket();
    let (second, open_second) = socket();
    let mut harness = start(Some(holder("mach-pro")), vec![open_first, open_second]);
    assert!(is_resync(&harness.desktop.recv().await.unwrap()));
    let (_, opened_at) = harness.opened.recv().await.unwrap();
    first
        .send(json!({"type": "panel.session", "sessionRef": "local:p1"}).to_string())
        .unwrap();
    assert_eq!(
        harness.desktop.recv().await.unwrap().1["sessionRef"],
        format!("{PRO}:p1")
    );
    drop(first);
    let (_, reopened_at) = harness.opened.recv().await.unwrap();
    assert_eq!(reopened_at - opened_at, BACKOFF_FIRST);
    assert!(
        is_resync(&harness.desktop.recv().await.unwrap()),
        "a reconnect resyncs"
    );
    second
        .send(json!({"type": "panel.session", "sessionRef": "local:p2"}).to_string())
        .unwrap();
    assert_eq!(
        harness.desktop.recv().await.unwrap().1["sessionRef"],
        format!("{PRO}:p2")
    );
}

#[tokio::test(start_paused = true)]
async fn failed_opens_back_off_doubling_to_the_cap_and_a_success_resets_it() {
    let (frames, open) = socket();
    let mut plan: Vec<Open> = (0..6)
        .map(|_| Open::Refused(holder_link::SUPERVISOR_HOLDER_REPAIR_REQUIRED))
        .collect();
    plan.push(open);
    let mut harness = start(Some(holder("mach-pro")), plan);
    let mut at = Vec::new();
    for _ in 0..7 {
        at.push(harness.opened.recv().await.unwrap().1);
    }
    let gaps: Vec<u64> = at
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).as_secs())
        .collect();
    assert_eq!(gaps, vec![1, 2, 4, 8, 16, 30]);
    let first = harness.desktop.recv().await.unwrap();
    assert!(
        is_resync(&first) && first.1["reason"] == "holderUnreachable",
        "the first refusal says so: {first:?}"
    );
    let second = harness.desktop.recv().await.unwrap();
    assert!(
        is_resync(&second) && second.1["reason"] == "holderConnected",
        "five more refusals say nothing: {second:?}"
    );
    drop(frames);
    let reopened = harness.opened.recv().await.unwrap().1;
    assert_eq!(
        reopened - at[6],
        BACKOFF_FIRST,
        "a successful open resets the backoff"
    );
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_holder_is_reported_once_per_outage_and_again_after_a_connect() {
    let (frames, open) = socket();
    let refused = || Open::Refused(holder_link::SUPERVISOR_HOLDER_REPAIR_REQUIRED);
    let mut harness = start(
        Some(holder("mach-pro")),
        vec![refused(), refused(), refused(), open, refused(), refused()],
    );
    let reason = |event: (&'static str, Value)| {
        assert!(is_resync(&event), "{event:?}");
        event.1["reason"].as_str().unwrap_or_default().to_owned()
    };
    assert_eq!(
        reason(harness.desktop.recv().await.unwrap()),
        "holderUnreachable"
    );
    assert_eq!(
        reason(harness.desktop.recv().await.unwrap()),
        "holderConnected"
    );
    drop(frames);
    assert_eq!(
        reason(harness.desktop.recv().await.unwrap()),
        "holderUnreachable"
    );
    for _ in 0..6 {
        harness.opened.recv().await.unwrap();
    }
    assert!(
        harness.desktop.try_recv().is_err(),
        "a second refusal in the same outage says nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn a_holder_change_drops_the_socket_and_reconnects_to_the_new_holder_at_once() {
    let (old, open_old) = socket();
    let (_new, open_new) = socket();
    let mut harness = start(Some(holder("mach-pro")), vec![open_old, open_new]);
    assert!(is_resync(&harness.desktop.recv().await.unwrap()));
    let (_, first_at) = harness.opened.recv().await.unwrap();
    harness.holders.send_replace(Some(holder("mach-win")));
    let (to, moved_at) = harness.opened.recv().await.unwrap();
    assert_eq!(to, holder("mach-win"));
    assert_eq!(moved_at, first_at, "a new holder is not waited for");
    old.closed().await;
    assert!(old
        .send("{\"type\":\"panel.session\",\"sessionRef\":\"local:stale\"}".into())
        .is_err());
    assert!(
        is_resync(&harness.desktop.recv().await.unwrap()),
        "the new holder's socket resyncs"
    );
}

#[tokio::test(start_paused = true)]
async fn holding_the_lease_closes_the_socket_and_relays_nothing() {
    let (frames, open) = socket();
    let (_spare, spare) = socket();
    let mut harness = start(Some(holder("mach-pro")), vec![open, spare]);
    assert!(is_resync(&harness.desktop.recv().await.unwrap()));
    harness.opened.recv().await.unwrap();
    harness.holders.send_replace(None);
    frames.closed().await;
    tokio::time::sleep(BACKOFF_MAX * 4).await;
    assert!(
        harness.opened.try_recv().is_err(),
        "a holder opens no socket"
    );
    assert!(
        harness.desktop.try_recv().is_err(),
        "a holder relays no frame"
    );
}

#[test]
fn a_frame_that_is_no_json_object_or_no_panel_frame_is_not_relayed() {
    let names = names();
    assert_eq!(relayed(&names, "not json"), None);
    assert_eq!(relayed(&names, "[]"), None);
    assert_eq!(
        relayed(&names, &json!({"type": "agentPromptChanged"}).to_string()),
        None
    );
}

/// A standby's desktop learns the holder's lane rows from this relay, and gates qualified keys
/// on `keyFormat`: the frame must reach it whole, capability included.
#[test]
fn a_holder_panel_lanes_frame_reaches_the_desktop_with_its_key_format() {
    let model = json!({
        "sections": [{"workspaceId": "mach-pro~ferryx", "rows": [{
            "worktreeKey": "w:mach-pro~ferryx/polish", "workspaceId": "mach-pro~ferryx",
            "effectiveState": "pinned",
        }]}],
        "revision": 3,
        "keyFormat": 2,
    });
    let frame = json!({"type": "panel.lanes", "model": model});
    assert_eq!(
        relayed(&names(), &frame.to_string()),
        Some((SUPERVISOR_PANEL_EVENT, frame))
    );
}

#[test]
fn only_session_entries_of_this_machines_panes_are_dropped() {
    let names = names();
    let air = format!("{AIR_ON_PRO}:a1");
    for kind in ["panel.session", "panel.sessionRemoved"] {
        assert_eq!(
            relayed(
                &names,
                &json!({"type": kind, "sessionRef": air}).to_string()
            ),
            None,
            "{kind}"
        );
    }
    let decision = relayed(
        &names,
        &json!({"type": "panel.decision", "sessionRef": air, "decision": null}).to_string(),
    );
    assert_eq!(
        decision.map(|(_, payload)| payload["sessionRef"].clone()),
        Some(json!("local:a1"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_socket_is_reopened_after_the_idle_bound() {
    let (frames, open) = socket();
    let (_second, reopen) = socket();
    let mut harness = start(Some(holder("mach-pro")), vec![open, reopen]);
    let (_, opened_at) = harness.opened.recv().await.unwrap();
    assert!(is_resync(&harness.desktop.recv().await.unwrap()));
    tokio::time::sleep(HOLDER_EVENTS_IDLE - Duration::from_secs(30)).await;
    frames
        .send(json!({"type": "panel.session", "sessionRef": "local:p1"}).to_string())
        .unwrap();
    assert_eq!(
        harness.desktop.recv().await.unwrap().1["sessionRef"],
        format!("{PRO}:p1")
    );
    let (_, reopened_at) = harness.opened.recv().await.unwrap();
    assert_eq!(
        reopened_at - opened_at,
        HOLDER_EVENTS_IDLE - Duration::from_secs(30) + HOLDER_EVENTS_IDLE + BACKOFF_FIRST,
        "a frame restarts the idle bound; silence past it reopens after the first backoff"
    );
    assert!(frames.is_closed(), "the silent socket is dropped");
    assert!(is_resync(&harness.desktop.recv().await.unwrap()));
}

fn standby_under(machine: &str) -> crate::daemon::supervisor_lease_role::Role {
    crate::daemon::supervisor_lease_role::Role::Standby {
        holder_machine_id: Some(machine.to_owned()),
        holder_label: Some(machine.to_owned()),
        fence: Some(1),
    }
}

#[tokio::test(start_paused = true)]
async fn a_lease_client_that_ends_leaves_no_holder_until_the_next_is_installed() {
    let installed = std::sync::Arc::new(tokio::sync::Notify::new());
    let slot = std::sync::Arc::new(Mutex::new(None));
    let (roles_tx, roles) = watch::channel(standby_under("mach-pro"));
    *slot.lock().unwrap() = Some(roles);
    let (holders_tx, mut holders) = watch::channel(None);
    let (follow_slot, follow_installed) = (slot.clone(), installed.clone());
    tokio::spawn(async move {
        let clients = LeaseClients {
            current: || follow_slot.lock().unwrap().take(),
            installed: &*follow_installed,
        };
        follow_roles(&holders_tx, "mach-air", &clients).await;
    });
    holders.changed().await.unwrap();
    assert_eq!(*holders.borrow_and_update(), Some(holder("mach-pro")));
    drop(roles_tx);
    holders.changed().await.unwrap();
    assert_eq!(
        *holders.borrow_and_update(),
        None,
        "an ended client names no holder"
    );
    let (_next_tx, next) = watch::channel(standby_under("mach-win"));
    *slot.lock().unwrap() = Some(next);
    installed.notify_waiters();
    holders.changed().await.unwrap();
    assert_eq!(*holders.borrow_and_update(), Some(holder("mach-win")));
}

#[test]
fn a_holder_chat_frame_reaches_the_desktop_as_a_chat_event() {
    let frame = json!({
        "type": "supervisorChat",
        "payload": {"kind": "turnAssistant", "threadId": "thr-1", "turnId": "turn-2", "createdAt": "t"}
    });
    assert_eq!(
        relayed(&names(), &frame.to_string()),
        Some((
            "supervisor_chat_event",
            json!({"kind": "turnAssistant", "threadId": "thr-1", "turnId": "turn-2", "createdAt": "t"})
        ))
    );
}

/// A standby reads the holder's owner stop when the holder says that it changed and after each
/// connect, and on nothing else.
#[test]
fn an_owner_stop_is_read_on_its_change_and_on_connect() {
    let names = names();
    let change = |payload: Value| {
        let frame = json!({"type": SUPERVISOR_CHANGED_MACHINE_EVENT, "payload": payload});
        let (event, payload) = relayed(&names, &frame.to_string()).unwrap();
        tells_of_owner_stop(event, &payload)
    };
    assert!(change(json!({ OWNER_STOP_CHANGED: true })));
    assert!(!change(json!({ "goalId": "g1" })));
    for (reason, reads) in [("holderConnected", true), ("holderUnreachable", false)] {
        let resync = json!({ "type": "panel.resync", "reason": reason });
        assert_eq!(tells_of_owner_stop(SUPERVISOR_PANEL_EVENT, &resync), reads);
    }
}

/// A standby takes the holder's stop, and hands the holder a resume that lifted it, or a stop said
/// here out of reach of it.
#[tokio::test]
async fn a_standby_and_the_holder_agree_on_the_owners_last_word() {
    use crate::hub_runtime::holder_link::tests::{host, FakeAccount, FakeHosts};
    use ferryx_hub::supervisor::owner_commands::{is_stopped, resume, stop_all, stop_state};
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let link = holder_link::HolderLink::new();
    let hosts = FakeHosts::default();
    hosts.hosts.lock().push(host(
        "mach-b",
        crate::paired_host::inventory::AuthStatus::Paired,
    ));
    let account = FakeAccount {
        session: false,
        grants: parking_lot::Mutex::new(Vec::new()),
    };
    let holder = holder_link::tests::holder();
    let route = HolderRoute {
        link: &link,
        holder: &holder,
        hosts: &hosts,
        account: &account,
    };
    let stop = json!({"known": {"pro": 1}, "stops": {"pro": 1}});
    let answers = |snapshot: Value| hosts.replies.lock().push_back(Ok(snapshot));

    // A holder of an older build says nothing of it.
    answers(json!({ "hub": { "available": true } }));
    agree_on_owner_stop(&pool, &route, || true).await.unwrap();
    // Another machine took the lease during the read.
    answers(json!({ "ownerStop": stop }));
    agree_on_owner_stop(&pool, &route, || false).await.unwrap();
    assert!(!is_stopped(&pool).await.unwrap());
    answers(json!({ "ownerStop": stop }));
    agree_on_owner_stop(&pool, &route, || true).await.unwrap();
    assert!(is_stopped(&pool).await.unwrap());
    assert_eq!(hosts.sent.lock().len(), 3, "only reads");

    resume(&pool).await.unwrap();
    answers(json!({ "ownerStop": stop }));
    agree_on_owner_stop(&pool, &route, || true).await.unwrap();
    assert!(!is_stopped(&pool).await.unwrap());
    let handed = hosts.sent.lock().last().unwrap().1.clone();
    assert_eq!(handed["kind"], OWNER_DECISION);
    assert_eq!(
        OwnerDecision::deserialize(&handed).unwrap(),
        stop_state(&pool).await.unwrap()
    );

    // Of a stop and a resume said out of reach of each other, the stop stays on either side.
    for stopped in [true, false] {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        if stopped {
            stop_all(&pool).await.unwrap();
        } else {
            resume(&pool).await.unwrap();
        }
        let mut theirs = stop.clone();
        if stopped {
            theirs["stops"] = json!({});
        }
        answers(json!({ "ownerStop": theirs }));
        agree_on_owner_stop(&pool, &route, || true).await.unwrap();
        assert!(is_stopped(&pool).await.unwrap());
        let last = stop_state(&pool).await.unwrap();
        let handed = hosts.sent.lock().last().unwrap().1.clone();
        assert_eq!(OwnerDecision::deserialize(&handed).unwrap(), last);
        // The holder has it now, so it is only read.
        let sent = hosts.sent.lock().len();
        answers(json!({ "ownerStop": last }));
        agree_on_owner_stop(&pool, &route, || true).await.unwrap();
        assert_eq!(hosts.sent.lock().len(), sent + 1);
    }
}
