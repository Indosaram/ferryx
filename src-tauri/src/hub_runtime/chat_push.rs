//! Phone push for supervisor chat replies (plan `goat-supervisor-lease-chat-ui` rev 4, lane 12),
//! modelled on `RemoteGatewayState::spawn_goal_report_push`.
//!
//! A generation-scoped task reads the hub's chat bus and pairs each user turn with its reply
//! through [`ChatReplyWatch`]: one notification per completed assistant turn, opening
//! [`supervisor_chat_deep_link`](ferryx_hub::supervisor::push_policy::supervisor_chat_deep_link)
//! for its thread. Only a turn sent from elsewhere pushes: a paired device (phone, CarPlay; its
//! origin is `device:<id>`), another machine or an outbox delivering for one. A send made at the
//! holder's own desktop (origin = this machine) never does. A reply also stays quiet while a
//! client shows the panel (the focused holder desktop, or a phone or browser with the panel in
//! front). It is a `finished` alert: each subscription's
//! finished-turn setting decides with the measured turn length, so the default "long turns only"
//! does not repeat a short reply CarPlay already spoke.
//!
//! Only the lease holder runs a generation, so a standby never sends a duplicate.
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Instant;

use ferryx_hub::supervisor::push_policy::{ChatReplyPush, ChatReplyWatch};
use ferryx_hub::supervisor_chat::ChatStreamEvent;
use tokio::sync::broadcast;

use crate::remote::push::{AgentStateNotification, PushKind, SendOutcome};
use crate::remote::state::RemoteGatewayState;

/// Starts the generation's chat push forwarder; it ends with the generation's tasks.
pub(crate) fn spawn(
    state: &Arc<RemoteGatewayState>,
    supervisor: &ferryx_hub::supervisor::SupervisorRuntime,
) -> tokio::task::JoinHandle<()> {
    // The chat bus is the hub's own; the generation scope comes from the caller aborting this
    // task with the generation's other tasks.
    let _ = supervisor;
    // Subscribe before spawning, so a turn sent right after the generation opens is not missed.
    let events = ferryx_hub::supervisor_chat::chat_bus().subscribe();
    tokio::spawn(forward(events, GatewaySink(Arc::downgrade(state))))
}

/// Where reply pushes go: the gateway's phone subscriptions, a recorder in tests.
trait ChatPushSink: Send + Sync {
    /// Whether a client shows the panel at `now`; `None` once the gateway is gone.
    fn panel_shown(&self, now: Instant) -> Option<bool>;
    /// This machine's id as the hub stamps a send made at its own desktop.
    fn local_origin(&self) -> String;
    /// Sends `push` to every subscription that wants it; returns the sends made.
    fn deliver(&self, push: ChatReplyPush) -> impl Future<Output = usize> + Send;
}

async fn forward(mut events: broadcast::Receiver<ChatStreamEvent>, sink: impl ChatPushSink) {
    let mut watch = ChatReplyWatch::for_machine(sink.local_origin());
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "supervisor chat push lagged");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let now = Instant::now();
        let Some(panel_shown) = sink.panel_shown(now) else {
            return;
        };
        if let Some(push) = watch.observe(&event, now, panel_shown) {
            sink.deliver(push).await;
        }
    }
}

struct GatewaySink(Weak<RemoteGatewayState>);

impl ChatPushSink for GatewaySink {
    fn panel_shown(&self, now: Instant) -> Option<bool> {
        self.0.upgrade().map(|state| state.panel_shown(now))
    }

    fn local_origin(&self) -> String {
        ferryx_hub::supervisor_chat::ops::installed_machine_id()
    }

    async fn deliver(&self, push: ChatReplyPush) -> usize {
        match self.0.upgrade() {
            Some(state) => deliver(&state, &push).await,
            None => 0,
        }
    }
}

/// The notification for a reply: a `finished` alert tagged by its thread, so a newer reply in
/// the same thread replaces the older one.
fn notification(push: &ChatReplyPush) -> AgentStateNotification {
    AgentStateNotification {
        agent_id: push.thread_id.clone(),
        agent_name: "Ferryx".to_string(),
        worktree: None,
        state: PushKind::Finished.state().to_string(),
        title: push.title.to_string(),
        body: push.body.to_string(),
        url: Some(push.url.clone()),
    }
}

/// One push for a reply to every live device whose finished-turn setting admits a turn of
/// `push.turn`. Returns the sends made.
async fn deliver(state: &Arc<RemoteGatewayState>, push: &ChatReplyPush) -> usize {
    let notification = notification(push);
    let turn_ms = Some(u64::try_from(push.turn.as_millis()).unwrap_or(u64::MAX));
    let live = |device_id: &str| state.auth_manager.live_device(device_id).is_some();
    let subs: Vec<_> = state
        .push
        .store
        .list_subscriptions()
        .into_iter()
        .filter(|sub| PushKind::Finished.wanted_by(sub, turn_ms) && live(&sub.device_id))
        .collect();
    let apns = state.push.apns().await;
    let apns_subs: Vec<_> = state
        .push
        .store
        .list_apns()
        .into_iter()
        .filter(|sub| PushKind::Finished.wanted_by_apns(sub, turn_ms) && live(&sub.device_id))
        .collect();
    let mut sends: Vec<std::pin::Pin<Box<dyn Future<Output = SendOutcome> + Send + '_>>> =
        Vec::new();
    for sub in &subs {
        let notification = &notification;
        sends.push(Box::pin(
            async move { state.push.send(sub, notification).await },
        ));
    }
    if let Some(sender) = &apns {
        for sub in &apns_subs {
            let notification = &notification;
            sends.push(Box::pin(async move {
                state.push.send_apns(sender, sub, notification).await
            }));
        }
    }
    let outcomes = futures_util::future::join_all(sends).await;
    for outcome in &outcomes {
        if let SendOutcome::Failed(error) = outcome {
            tracing::warn!("supervisor chat push failed: {error}");
        }
    }
    outcomes.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::push::{FinishedMode, PushSubscribeRequest, PushSubscriptionKeys};
    use axum::{extract::State, http::StatusCode, routing::post, Router};
    use base64::Engine;
    use std::time::Duration;
    use tokio::sync::mpsc;

    const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    const WAIT: Duration = Duration::from_secs(10);

    /// A hub chat event in its wire form, so fields a later hub adds with defaults still parse.
    fn chat_event(kind: &str, thread_id: &str) -> ChatStreamEvent {
        serde_json::from_value(serde_json::json!({
            "eventType": kind,
            "threadId": thread_id,
            "parentThreadId": null,
            "turnId": null,
            "role": null,
            "content": null,
            "stampId": null,
            "createdAt": "2026-12-16T00:00:00Z",
        }))
        .unwrap()
    }

    struct Recorder {
        panel_shown: bool,
        pushes: mpsc::UnboundedSender<ChatReplyPush>,
    }

    impl ChatPushSink for Recorder {
        fn panel_shown(&self, _now: Instant) -> Option<bool> {
            Some(self.panel_shown)
        }

        fn local_origin(&self) -> String {
            "mach-holder".to_owned()
        }

        async fn deliver(&self, push: ChatReplyPush) -> usize {
            let _ = self.pushes.send(push);
            1
        }
    }

    #[tokio::test]
    async fn a_reply_on_the_bus_is_forwarded_once_with_its_thread_link() {
        let (bus, events) = broadcast::channel(16);
        let (pushes, mut received) = mpsc::unbounded_channel();
        let task = tokio::spawn(forward(
            events,
            Recorder {
                panel_shown: false,
                pushes,
            },
        ));
        bus.send(chat_event("turn_user", "thr-123")).unwrap();
        bus.send(chat_event("turn_assistant", "thr-123")).unwrap();
        bus.send(chat_event("turn_assistant", "thr-123")).unwrap();
        drop(bus);
        tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
        let push = received.try_recv().expect("one push");
        assert_eq!(push.url, "/?panel=chat&thread=thr-123");
        assert!(
            received.try_recv().is_err(),
            "a second reply without a user turn is quiet"
        );
    }

    #[tokio::test]
    async fn a_reply_to_a_send_at_the_holders_desktop_is_not_forwarded() {
        let (bus, events) = broadcast::channel(16);
        let (pushes, mut received) = mpsc::unbounded_channel();
        let task = tokio::spawn(forward(
            events,
            Recorder {
                panel_shown: false,
                pushes,
            },
        ));
        let turn = |kind: &str, request: &str, origin: &str| {
            let mut event = chat_event(kind, "thr-1");
            event.request_id = Some(request.to_owned());
            event.origin_machine_id = Some(origin.to_owned());
            event
        };
        bus.send(turn("turn_user", "r-desk", "mach-holder"))
            .unwrap();
        bus.send(turn("turn_assistant", "r-desk", "mach-holder"))
            .unwrap();
        let device = ferryx_hub::supervisor_chat::ops::device_origin("dev-1");
        bus.send(turn("turn_user", "r-phone", &device)).unwrap();
        bus.send(turn("turn_assistant", "r-phone", "mach-holder"))
            .unwrap();
        drop(bus);
        tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
        assert_eq!(
            received.try_recv().expect("the phone's reply").thread_id,
            "thr-1"
        );
        assert!(
            received.try_recv().is_err(),
            "the desktop's own send pushed nothing"
        );
    }

    #[tokio::test]
    async fn a_reply_while_the_panel_is_shown_is_not_forwarded() {
        let (bus, events) = broadcast::channel(16);
        let (pushes, mut received) = mpsc::unbounded_channel();
        let task = tokio::spawn(forward(
            events,
            Recorder {
                panel_shown: true,
                pushes,
            },
        ));
        bus.send(chat_event("turn_user", "thr-1")).unwrap();
        bus.send(chat_event("turn_assistant", "thr-1")).unwrap();
        drop(bus);
        tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn the_notification_keeps_its_chat_link_through_the_payload_allowlist() {
        let push = ChatReplyPush {
            thread_id: "thr-123".into(),
            title: "Supervisor replied",
            body: "Open Ferryx to read the reply.",
            url: ferryx_hub::supervisor::push_policy::supervisor_chat_deep_link("thr-123"),
            turn: Duration::from_secs(1),
        };
        let public = notification(&push).public();
        assert_eq!(public.url.as_deref(), Some("/?panel=chat&thread=thr-123"));
        assert_eq!(public.state, "finished");
        assert_eq!(public.agent_id, "thr-123");
        assert_eq!(public.kind(), Some(PushKind::Finished));
    }

    struct MockPush {
        addr: std::net::SocketAddr,
        bodies: mpsc::UnboundedReceiver<Vec<u8>>,
        components: ece::EcKeyComponents,
        auth: [u8; 16],
        server: tokio::task::JoinHandle<()>,
    }

    impl MockPush {
        async fn start() -> Self {
            let (tx, bodies) = mpsc::unbounded_channel::<Vec<u8>>();
            let app = Router::new()
                .route(
                    "/push/{id}",
                    post(
                        |State(tx): State<mpsc::UnboundedSender<Vec<u8>>>,
                         body: axum::body::Bytes| async move {
                            let _ = tx.send(body.to_vec());
                            StatusCode::CREATED
                        },
                    ),
                )
                .with_state(tx);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let (keypair, auth) = ece::generate_keypair_and_auth_secret().unwrap();
            Self {
                addr,
                bodies,
                components: keypair.raw_components().unwrap(),
                auth,
                server,
            }
        }

        fn subscription(&self, id: &str, mode: FinishedMode) -> PushSubscribeRequest {
            PushSubscribeRequest {
                endpoint: format!("http://{}/push/{id}", self.addr),
                keys: PushSubscriptionKeys {
                    p256dh: B64.encode(self.components.public_key()),
                    auth: B64.encode(self.auth),
                },
                phone_needs_input: true,
                phone_finished_mode: mode,
            }
        }

        fn decrypt(&self, body: &[u8]) -> serde_json::Value {
            let plain = ece::decrypt(&self.components, &self.auth, body).unwrap();
            serde_json::from_slice(&plain).unwrap()
        }
    }

    impl Drop for MockPush {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn gateway(dir: &std::path::Path) -> Arc<RemoteGatewayState> {
        let terminal = Arc::new(crate::terminal::TerminalService::new(
            Arc::new(crate::terminal::PtyManager::new()),
            Arc::new(crate::terminal::TerminalOutputHub::default()),
        ));
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            terminal,
            crate::worktree::WorkspaceRegistry::new(),
            Some(dir.join("remote-config.json")),
            Some(dir.join("remote-auth.json")),
        ));
        state.push.store.allow_loopback_endpoints();
        state.push.install_no_apns_for_test();
        state
    }

    fn paired_device(state: &RemoteGatewayState, name: &str) -> String {
        let code = state
            .auth_manager
            .create_pairing_code(crate::remote::auth::DevicePermission::Control);
        let (_, device) = state
            .auth_manager
            .exchange_pairing_code(&code, name)
            .unwrap();
        device.id
    }

    #[tokio::test]
    async fn a_reply_reaches_each_phone_its_finished_setting_admits() {
        let dir = tempfile::tempdir().unwrap();
        let state = gateway(dir.path());
        let mut mock = MockPush::start().await;
        let every = paired_device(&state, "Every turn");
        let long_only = paired_device(&state, "Long turns");
        state
            .push
            .store
            .subscribe(&every, mock.subscription("every", FinishedMode::EveryTurn))
            .unwrap();
        state
            .push
            .store
            .subscribe(
                &long_only,
                mock.subscription("long", FinishedMode::LongTurns),
            )
            .unwrap();
        let reply = |turn: Duration| ChatReplyPush {
            thread_id: "thr-123".into(),
            title: "Supervisor replied",
            body: "Open Ferryx to read the reply.",
            url: ferryx_hub::supervisor::push_policy::supervisor_chat_deep_link("thr-123"),
            turn,
        };

        assert_eq!(
            deliver(&state, &reply(Duration::from_secs(5))).await,
            1,
            "a short reply alerts only the every-turn phone"
        );
        let body = tokio::time::timeout(WAIT, mock.bodies.recv())
            .await
            .unwrap()
            .unwrap();
        let payload = mock.decrypt(&body);
        assert_eq!(payload["state"], "finished");
        assert_eq!(payload["url"], "/?panel=chat&thread=thr-123");
        assert_eq!(payload["agent_id"], "thr-123");

        assert_eq!(
            deliver(&state, &reply(crate::remote::push::LONG_TURN)).await,
            2,
            "a long reply alerts both phones"
        );
    }
}
