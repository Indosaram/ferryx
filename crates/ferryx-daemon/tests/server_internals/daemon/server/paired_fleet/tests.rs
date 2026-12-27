use super::*;
use crate::paired_host::fleet_watcher::{AttachError, FleetTransport, HostEvents, WatchedHost};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

const WAIT: Duration = Duration::from_secs(10);

/// One paired host whose sessions are all working, with the event socket the watcher opened.
struct Host {
    id: String,
    sessions: Vec<Value>,
    socket: watch::Sender<Option<mpsc::UnboundedSender<String>>>,
}

impl Host {
    fn new(ids: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            // The desktop stream also carries other tests' panel frames; a unique host tells ours.
            id: format!("paired-fleet-{}", uuid::Uuid::new_v4()),
            sessions: ids
                .iter()
                .map(|id| {
                    json!({"sessionId": id, "state": "working", "stateSource": "provider",
                        "cwd": "/work/ferryx", "agent": "claude", "observedAt": 1_000})
                })
                .collect(),
            socket: watch::channel(None).0,
        })
    }

    fn reference(&self, id: &str) -> SessionRef {
        SessionRef::new(&self.id, id)
    }

    async fn send(&self, frame: Value) {
        let mut socket = self.socket.subscribe();
        let socket = tokio::time::timeout(WAIT, socket.wait_for(Option::is_some))
            .await
            .expect("the watcher opens the event socket")
            .expect("the socket slot is open")
            .clone()
            .expect("an open socket");
        socket
            .send(frame.to_string())
            .expect("the watcher holds the socket");
    }

    /// The socket's first inventory boundary, which seeds the host's rows with one list.
    async fn boundary(&self, ids: &[&str]) {
        let sessions: Vec<Value> = ids
            .iter()
            .map(|id| json!({"target": {"machineId": "m-1", "daemonEpoch": "1", "sessionId": id}}))
            .collect();
        self.send(json!({
            "sequence": "1", "revision": "1", "type": "inventoryInvalidated", "reason": "subscribe",
            "payload": {"completeness": "complete", "sessions": {
                "revision": "1", "completeness": "complete", "sessions": sessions,
                "unavailableWorkspaceIds": [],
            }},
        }))
        .await;
    }

    /// A slim `panel.session` frame as a peer gets it, naming the host by its own id.
    async fn slim(&self, id: &str, state: &str, extra: Value) {
        let mut frame = json!({
            "type": "panel.session", "sessionRef": format!("local:{id}"), "sessionId": id,
            "state": state, "stateSource": "provider",
        });
        if let (Some(frame), Some(extra)) = (frame.as_object_mut(), extra.as_object()) {
            frame.extend(extra.clone());
        }
        self.send(frame).await;
    }
}

#[async_trait]
impl FleetTransport for Host {
    async fn hosts(&self) -> Option<Vec<WatchedHost>> {
        Some(vec![WatchedHost {
            host_id: self.id.clone(),
            label: "Peer".into(),
            online: true,
        }])
    }

    async fn list(&self, _host_id: &str) -> Result<Value, String> {
        Ok(json!({ "sessions": self.sessions }))
    }

    async fn read(&self, _host_id: &str, _session_id: &str) -> Result<Value, String> {
        Err("NOT_FOUND".to_owned())
    }

    async fn attach(&self, _host_id: &str) -> Result<HostEvents, AttachError> {
        let (sender, receiver) = mpsc::unbounded_channel::<String>();
        self.socket.send_replace(Some(sender));
        Ok(HostEvents {
            own_host_id: None,
            frames: Box::pin(futures_util::stream::unfold(
                receiver,
                |mut receiver| async move { receiver.recv().await.map(|frame| (frame, receiver)) },
            )),
        })
    }
}

/// A daemon that never ran its server, so no hub generation and no autonomy service exist, with
/// a watcher over `host` and its forwarder. The desktop receiver is subscribed before any row.
fn watched(host: &Arc<Host>) -> (DaemonServer, broadcast::Receiver<DaemonRemoteEvent>) {
    let server = DaemonServer::new();
    let watcher =
        PairedFleetWatcher::spawn_with(Arc::clone(host) as Arc<dyn FleetTransport>, None, || true);
    assert!(server.paired_fleet.set(watcher).is_ok());
    let desktop = server.remote_event_tx.subscribe();
    server.spawn_paired_fleet_forwarder();
    (server, desktop)
}

/// The next desktop panel frame about `reference`.
async fn next_frame(
    desktop: &mut broadcast::Receiver<DaemonRemoteEvent>,
    reference: &SessionRef,
) -> Value {
    tokio::time::timeout(WAIT, async {
        loop {
            match desktop.recv().await {
                Ok(event)
                    if event.event == SUPERVISOR_PANEL_EVENT
                        && event.payload["sessionRef"] == reference.as_str() =>
                {
                    return event.payload
                }
                Ok(_) => continue,
                Err(error) => panic!("the desktop stream failed: {error}"),
            }
        }
    })
    .await
    .expect("a desktop panel frame for the session")
}

#[tokio::test]
async fn a_watcher_change_reaches_the_desktop_without_a_hub_generation() {
    let host = Host::new(&["s1"]);
    let (_server, mut desktop) = watched(&host);
    let mut owner_channel = crate::hub_runtime::subscribe_panel_events();

    host.boundary(&["s1"]).await;
    let frame = next_frame(&mut desktop, &host.reference("s1")).await;
    assert_eq!(frame["type"], "panel.session");
    assert_eq!(
        frame["session"]["sessionRef"],
        host.reference("s1").as_str()
    );
    assert_eq!(frame["session"]["hostLabel"], "Peer");
    assert_eq!(frame["session"]["hostId"], host.id.as_str());
    assert_eq!(frame["session"]["state"], "working");

    // Nothing about this host went to the owner channel, which echoes to peers: the marker
    // published now is the first frame naming it there.
    let marker = host.reference("marker");
    crate::hub_runtime::publish_panel_decision(&marker, None);
    let first = tokio::time::timeout(WAIT, async {
        loop {
            match owner_channel.recv().await {
                Ok(frame)
                    if frame["sessionRef"]
                        .as_str()
                        .is_some_and(|raw| raw.starts_with(&host.id)) =>
                {
                    return frame
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("the owner channel closed"),
            }
        }
    })
    .await
    .expect("the marker on the owner channel");
    assert_eq!(first["sessionRef"], marker.as_str());
}

#[tokio::test]
async fn a_change_the_panel_does_not_show_sends_no_frame() {
    let host = Host::new(&["s1"]);
    let (_server, mut desktop) = watched(&host);
    host.boundary(&["s1"]).await;
    let seeded = next_frame(&mut desktop, &host.reference("s1")).await;
    assert_eq!(seeded["session"]["state"], "working");

    // A screen repaint moves the watcher's row but nothing the panel shows; the same frame again
    // moves nothing at all. Neither may reach the desktop, so the next frame is the idle edge.
    host.slim("s1", "working", json!({"screenChangedAt": 555}))
        .await;
    host.slim("s1", "working", json!({"screenChangedAt": 555}))
        .await;
    host.slim("s1", "idle", json!({"completedAtMs": 60_000}))
        .await;
    let next = next_frame(&mut desktop, &host.reference("s1")).await;
    assert_eq!(next["session"]["state"], "idle", "{next}");
}

#[tokio::test]
async fn a_closed_paired_session_is_removed_from_the_desktop() {
    let host = Host::new(&["s1", "s2"]);
    let (_server, mut desktop) = watched(&host);
    host.boundary(&["s1", "s2"]).await;
    next_frame(&mut desktop, &host.reference("s1")).await;

    host.send(
        json!({"sequence": "9", "revision": "9", "type": "sessionExited",
        "workspaceId": "w-1", "sessionId": "s1", "payload": {"sessionId": "s1"}}),
    )
    .await;
    // Every frame is bounded by the wait, so a removal that never comes fails the test.
    while next_frame(&mut desktop, &host.reference("s1")).await["type"] != "panel.sessionRemoved" {}
}

#[tokio::test]
async fn a_lagging_desktop_subscriber_is_told_to_resync() {
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let server = Arc::new(DaemonServer::new());
    let (client, daemon_side) = tokio::io::duplex(1 << 20);
    tokio::spawn(Arc::clone(&server).handle_client(daemon_side));
    let (read_half, mut write_half) = tokio::io::split(client);
    let mut reader = BufReader::new(read_half);
    // On loopback transports (Windows) the first frame must carry the server's transport token;
    // Unix authenticates by socket ownership and sends the bare request.
    let mut frame = serde_json::to_value(&DaemonRequest::SubscribeRemoteEvents {
        client_capabilities: Vec::new(),
    })
    .unwrap();
    if let (Some(token), Value::Object(map)) = (server.transport_token(), &mut frame) {
        map.insert("token".into(), token.into());
    }
    write_half
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(WAIT, reader.read_line(&mut line))
        .await
        .expect("the subscription answer")
        .expect("read the answer");
    assert!(
        matches!(
            serde_json::from_str::<DaemonResponse>(line.trim()).unwrap(),
            DaemonResponse::SubscribeRemoteEventsOk
        ),
        "first response is not SubscribeRemoteEventsOk: {line}"
    );

    // The test runtime has one thread, so the subscriber cannot drain while this burst, larger
    // than the channel, is sent: it lags. The sentinel is the last event and survives the lag.
    for index in 0..200 {
        let _ = server.remote_event_tx.send(DaemonRemoteEvent {
            event: "lag_probe".into(),
            payload: json!(index),
        });
    }
    let _ = server.remote_event_tx.send(DaemonRemoteEvent {
        event: "lag_sentinel".into(),
        payload: Value::Null,
    });
    let mut resynced = false;
    loop {
        line.clear();
        let read = tokio::time::timeout(WAIT, reader.read_line(&mut line))
            .await
            .expect("a desktop event line")
            .expect("read a desktop event line");
        assert!(read > 0, "the subscription closed");
        let event: DaemonRemoteEvent = serde_json::from_str(line.trim()).unwrap();
        if event.event == "lag_sentinel" {
            break;
        }
        resynced |=
            event.event == SUPERVISOR_PANEL_EVENT && event.payload["type"] == "panel.resync";
    }
    assert!(
        resynced,
        "the lagged subscriber got no panel.resync before the sentinel"
    );
}

#[test]
fn diff_remote_fleet_sessions_publishes_only_new_or_changed_paired_sessions() {
    use ferryx_hub_proto::supervisor::panel_contract::{
        Attention, AttentionActivity, AttentionAxes, AttentionCompletion, AttentionDemand,
        AttentionOwnership, AttentionRead,
    };
    let make = |id: &str, state: &str, group_unread: bool| FleetSession {
        session_ref: SessionRef::new("https://relay.ferryx.dev/host/peer-1", id),
        host_id: "https://relay.ferryx.dev/host/peer-1".into(),
        host_label: "peer-1".into(),
        title: id.into(),
        cwd: "/work".into(),
        agent: "claude".into(),
        state: state.into(),
        state_source: "provider".into(),
        screen_readable: true,
        event_sequence: None,
        fault_id: None,
        fault_at_ms: None,
        conversation_id: None,
        agent_reported_at_ms: None,
        agent_released: None,
        agent_present: None,
        output_at_ms: None,
        screen_working: None,
        state_since_ms: Some(1),
        screen_changed_at_ms: Some(1),
        pending_prompt: None,
        last_assistant_line: None,
        updated_at_ms: 1,
        stale: false,
        health: None,
        attention: Some(Attention::of(AttentionAxes {
            demand: AttentionDemand::None,
            activity: if state == "working" {
                AttentionActivity::Working
            } else {
                AttentionActivity::Stopped
            },
            completion: if group_unread {
                AttentionCompletion::Reported
            } else {
                AttentionCompletion::None
            },
            read: AttentionRead::Unread,
            ownership: AttentionOwnership::Owner,
        })),
        reason: None,
        branch: None,
        episode_id: None,
        completed_at_ms: None,
        turn_duration_ms: None,
        last_seen_at_ms: None,
        lease_expires_at_ms: None,
        outcome: None,
        workspace_id: None,
        settled_at_ms: None,
        snooze_until_ms: None,
        triage_revision: None,
        last_action: None,
        summary_text: None,
        summary_updated_at_ms: None,
        summary_stale: None,
        account_id: None,
        account_label: None,
        host_resource_ref: None,
        delivery_state: None,
        draft_held: None,
        unsupervised: None,
    };
    let mut seen = std::collections::HashMap::new();
    let s1 = make("s1", "working", false);
    let online = std::collections::HashSet::from([s1.host_id.clone()]);
    assert_eq!(
        diff_remote_fleet_sessions(&mut seen, std::slice::from_ref(&s1), &online)
            .0
            .len(),
        1
    );
    assert!(
        diff_remote_fleet_sessions(&mut seen, std::slice::from_ref(&s1), &online)
            .0
            .is_empty()
    );

    let s1_done = make("s1", "idle", true);
    let moved = diff_remote_fleet_sessions(&mut seen, std::slice::from_ref(&s1_done), &online).0;
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].state, "idle");
    let mut heartbeat = s1.clone();
    heartbeat.lease_expires_at_ms = Some(25_000);
    assert_eq!(
        diff_remote_fleet_sessions(&mut seen, &[heartbeat.clone()], &online)
            .0
            .len(),
        1
    );
    heartbeat.lease_expires_at_ms = Some(50_000);
    assert_eq!(
        diff_remote_fleet_sessions(&mut seen, &[heartbeat], &online)
            .0
            .len(),
        1
    );
    let failed = std::collections::HashSet::new();
    assert!(diff_remote_fleet_sessions(&mut seen, &[], &failed)
        .1
        .is_empty());
    assert_eq!(seen.len(), 1, "a failed list retains its previous sessions");
    assert_eq!(
        diff_remote_fleet_sessions(&mut seen, &[], &online).1,
        vec![s1.session_ref]
    );
    assert!(seen.is_empty());
}
