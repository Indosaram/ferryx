use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::*;

const PRO: &str = "https://relay.test/host/mach-pro";
const AIR_ON_PRO: &str = "https://relay.test/host/mach-air";

fn holder(machine: &str) -> Holder {
    Holder { machine_id: Some(machine.to_owned()), label: Some(machine.to_owned()) }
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
                    frames.recv().await.map(|frame| (frame, frames))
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
    let source = FakeSource { plan: Mutex::new(plan.into()), opened: opened_tx };
    let sink = move |event: &'static str, payload: Value| {
        let _ = desktop_tx.send((event, payload));
    };
    tokio::spawn(async move { relay(followed, &source, &sink).await });
    Harness { holders, opened, desktop }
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
        json!({"type": "panel.decision", "decision": {"sessionRef": format!("{AIR_ON_PRO}:a1")}}),
        json!({"sequence": "7", "type": "supervisorChanged", "payload": {"sessionId": "p1"}}),
        json!({"type": "panel.sessionRemoved", "sessionRef": "local:p2"}),
    ] {
        frames.send(frame.to_string()).unwrap();
    }
    let mut seen = Vec::new();
    for _ in 0..5 {
        seen.push(harness.desktop.recv().await.unwrap());
    }
    assert!(is_resync(&seen[0]), "a connect resyncs first: {:?}", seen[0]);
    assert_eq!(seen[1], (SUPERVISOR_PANEL_EVENT, json!({"type": "panel.session", "sessionRef": format!("{PRO}:p1"), "session": {"sessionRef": format!("{PRO}:p1")}})));
    // Air's own pane session frame is dropped; a holder decision naming it is kept, localized.
    assert_eq!(seen[2], (SUPERVISOR_PANEL_EVENT, json!({"type": "panel.decision", "decision": {"sessionRef": "local:a1"}})));
    assert_eq!(seen[3], (SUPERVISOR_CHANGED_EVENT, json!({"sessionId": "p1"})));
    assert_eq!(seen[4], (SUPERVISOR_PANEL_EVENT, json!({"type": "panel.sessionRemoved", "sessionRef": format!("{PRO}:p2")})));
    assert!(harness.desktop.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_dropped_socket_reconnects_after_the_first_backoff_and_resyncs() {
    let (first, open_first) = socket();
    let (second, open_second) = socket();
    let mut harness = start(Some(holder("mach-pro")), vec![open_first, open_second]);
    assert!(is_resync(&harness.desktop.recv().await.unwrap()));
    let (_, opened_at) = harness.opened.recv().await.unwrap();
    first.send(json!({"type": "panel.session", "sessionRef": "local:p1"}).to_string()).unwrap();
    assert_eq!(harness.desktop.recv().await.unwrap().1["sessionRef"], format!("{PRO}:p1"));
    drop(first);
    let (_, reopened_at) = harness.opened.recv().await.unwrap();
    assert_eq!(reopened_at - opened_at, BACKOFF_FIRST);
    assert!(is_resync(&harness.desktop.recv().await.unwrap()), "a reconnect resyncs");
    second.send(json!({"type": "panel.session", "sessionRef": "local:p2"}).to_string()).unwrap();
    assert_eq!(harness.desktop.recv().await.unwrap().1["sessionRef"], format!("{PRO}:p2"));
}

#[tokio::test(start_paused = true)]
async fn failed_opens_back_off_doubling_to_the_cap_and_a_success_resets_it() {
    let (frames, open) = socket();
    let mut plan: Vec<Open> = (0..6).map(|_| Open::Refused(holder_link::SUPERVISOR_HOLDER_REPAIR_REQUIRED)).collect();
    plan.push(open);
    let mut harness = start(Some(holder("mach-pro")), plan);
    let mut at = Vec::new();
    for _ in 0..7 {
        at.push(harness.opened.recv().await.unwrap().1);
    }
    let gaps: Vec<u64> = at.windows(2).map(|pair| (pair[1] - pair[0]).as_secs()).collect();
    assert_eq!(gaps, vec![1, 2, 4, 8, 16, 30]);
    let first = harness.desktop.recv().await.unwrap();
    assert!(is_resync(&first), "a refused open relays nothing: {first:?}");
    drop(frames);
    let reopened = harness.opened.recv().await.unwrap().1;
    assert_eq!(reopened - at[6], BACKOFF_FIRST, "a successful open resets the backoff");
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
    assert!(old.send("{\"type\":\"panel.session\",\"sessionRef\":\"local:stale\"}".into()).is_err());
    assert!(is_resync(&harness.desktop.recv().await.unwrap()), "the new holder's socket resyncs");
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
    assert!(harness.opened.try_recv().is_err(), "a holder opens no socket");
    assert!(harness.desktop.try_recv().is_err(), "a holder relays no frame");
}

#[test]
fn a_frame_that_is_no_json_object_or_no_panel_frame_is_not_relayed() {
    let names = names();
    assert_eq!(relayed(&names, "not json"), None);
    assert_eq!(relayed(&names, "[]"), None);
    assert_eq!(relayed(&names, &json!({"type": "agentPromptChanged"}).to_string()), None);
}
