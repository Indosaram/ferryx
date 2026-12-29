//! Phone push for supervisor chat replies (plan `goat-supervisor-lease-chat-ui` rev 4, lane 12),
//! modelled on `RemoteGatewayState::spawn_goal_report_push`.
//!
//! A generation-scoped task reads the hub's chat bus and pairs each user turn with its reply
//! through [`ChatReplyWatch`]: one notification per completed assistant turn, opening
//! [`supervisor_chat_deep_link`](ferryx_hub::supervisor::push_policy::supervisor_chat_deep_link)
//! for its thread. Only a turn sent from elsewhere pushes: a paired device (phone, CarPlay; its
//! origin is `device:<id>`), another machine or an outbox delivering for one. A send made at the
//! holder's own desktop (origin = this machine) never does. A reply also stays quiet while a
//! client shows the panel (the focused holder desktop, or a paired client with the panel in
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

use crate::remote::push::{AgentStateNotification, PushKind};
use crate::remote::state::RemoteGatewayState;

/// Starts the generation's chat push forwarder; it ends with the generation's tasks.
pub fn spawn(
    state: &Arc<RemoteGatewayState>,
    supervisor: &ferryx_hub::supervisor::SupervisorRuntime,
) -> tokio::task::JoinHandle<()> {
    // The chat bus is the hub's own; the generation scope comes from the caller aborting this
    // task with the generation's other tasks.
    let _ = supervisor;
    // Subscribe before spawning, so a turn sent right after the generation opens is not missed.
    let events = ferryx_hub::supervisor_chat::chat_bus().subscribe();
    let sink = Arc::downgrade(state);
    ferryx_foundation::task::spawn(async move {
        tokio::join!(
            forward(events, GatewaySink(sink.clone())),
            forward_panes(GatewaySink(sink))
        );
    })
}

/// Pushes the replies of the pane sessions, which do not pass the chat bus.
async fn forward_panes(sink: GatewaySink) {
    use ferryx_hub::supervisor::messages::{installed, MessageEvent};
    // The route is installed while the generation opens, possibly after this task starts.
    let messages = loop {
        match installed() {
            Some(messages) => break messages,
            None => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
        }
    };
    let mut events = messages.subscribe();
    loop {
        match events.recv().await {
            Ok(MessageEvent::Delivered(delivery)) => {
                if sink.panel_shown(Instant::now()) != Some(false) {
                    continue;
                }
                sink.deliver(ChatReplyPush {
                    thread_id: delivery.request_id.clone(),
                    title: "Ferryx",
                    body: "Your supervisor replied",
                    url: ferryx_hub::supervisor::push_policy::pane_chat_deep_link(
                        &delivery.session,
                        &delivery.request_id,
                    ),
                    turn: delivery
                        .turn_ms
                        .map_or(std::time::Duration::ZERO, std::time::Duration::from_millis),
                })
                .await;
            }
            Ok(MessageEvent::Progress(_) | MessageEvent::Claims(_)) => {}
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "supervisor pane push lagged");
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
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
#[cfg(test)]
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

/// Forwards a supervisor chat reply into [`PushActor`](crate::remote::push_actor::PushActor)
/// so `CaptureGuard`, `MuteStore`, `AlertLoudness`, and at-most-once claims apply uniformly.
async fn deliver(state: &Arc<RemoteGatewayState>, push: &ChatReplyPush) -> usize {
    state
        .push_actor
        .dispatch_chat_reply(state, push, Instant::now())
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::apns::ApnsEnvironment;
    use crate::remote::push::{FinishedMode, PushPreferences};
    use axum::{extract::State, http::StatusCode, routing::post, Router};
    use std::time::Duration;
    use tokio::sync::mpsc;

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

    /// A local stand-in for Apple's push host that records each send's token and payload.
    struct MockApns {
        base_url: String,
        sends: mpsc::UnboundedReceiver<(String, serde_json::Value)>,
        server: tokio::task::JoinHandle<()>,
    }

    impl MockApns {
        async fn start() -> Self {
            let (tx, sends) = mpsc::unbounded_channel::<(String, serde_json::Value)>();
            let app = Router::new()
                .route(
                    "/3/device/{token}",
                    post(
                        |State(tx): State<mpsc::UnboundedSender<(String, serde_json::Value)>>,
                         axum::extract::Path(token): axum::extract::Path<String>,
                         axum::Json(payload): axum::Json<serde_json::Value>| async move {
                            let _ = tx.send((token, payload));
                            StatusCode::OK
                        },
                    ),
                )
                .with_state(tx);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self {
                base_url: format!("http://{addr}"),
                sends,
                server,
            }
        }

        /// Points `state`'s APNs sender at this mock. Must run before the first send.
        fn install(&self, state: &RemoteGatewayState) {
            use jwt_simple::algorithms::ES256KeyPair;
            let credentials = crate::remote::apns::ApnsCredentials::for_test(
                ES256KeyPair::generate().to_pem().unwrap(),
                "HLC2K69Y8G",
                "5DUM8WPB4C",
            );
            let sender = crate::remote::apns::ApnsSender::for_test(
                credentials,
                "com.ferryx.mobile".to_string(),
                reqwest::Client::builder().no_proxy().build().unwrap(),
                self.base_url.clone(),
            );
            state.push.install_apns_for_test(Arc::new(sender));
        }
    }

    impl Drop for MockApns {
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
        state
    }

    fn paired_device(state: &RemoteGatewayState, name: &str) -> String {
        let code = state
            .auth_manager
            .issue_test_grant(
                crate::remote::auth::DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Machine,
            )
            .unwrap();
        let (_, device) = state
            .auth_manager
            .exchange_pairing_code(&code, name)
            .unwrap();
        device.id
    }

    fn paired_mirror_device(state: &RemoteGatewayState, name: &str) -> String {
        let code = state
            .auth_manager
            .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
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
        let mut mock = MockApns::start().await;
        mock.install(&state);
        let register = |name: &str, token: &str, mode: FinishedMode| {
            let device = paired_device(&state, name);
            state
                .push
                .store
                .subscribe_apns(&device, token, ApnsEnvironment::Sandbox, true)
                .unwrap();
            state
                .push
                .store
                .set_preferences(
                    &device,
                    &PushPreferences {
                        phone_finished_mode: Some(mode),
                        ..PushPreferences::default()
                    },
                )
                .unwrap();
        };
        let every = "a".repeat(64);
        register("Every turn", &every, FinishedMode::EveryTurn);
        register("Long turns", &"b".repeat(64), FinishedMode::LongTurns);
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
        let (token, payload) = tokio::time::timeout(WAIT, mock.sends.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token, every);
        assert_eq!(payload["url"], "/?panel=chat&thread=thr-123");
        assert_eq!(payload["agent_id"], "thr-123");

        assert_eq!(
            deliver(&state, &reply(crate::remote::push::LONG_TURN)).await,
            2,
            "a long reply alerts both phones"
        );
    }

    #[tokio::test]
    async fn capture_guard_suppresses_chat_reply_push() {
        use crate::notification::capture_guard::CaptureGuard;
        let dir = tempfile::tempdir().unwrap();
        let state = gateway(dir.path());
        let mut mock = MockApns::start().await;
        mock.install(&state);

        let dev_cap = paired_device(&state, "Captured");
        let dev_priv = paired_device(&state, "Silenced");
        let dev_ok = paired_device(&state, "Allowed");
        for (dev, token) in [
            (&dev_cap, "c".repeat(64)),
            (&dev_priv, "e".repeat(64)),
            (&dev_ok, "d".repeat(64)),
        ] {
            state
                .push
                .store
                .subscribe_apns(dev, &token, ApnsEnvironment::Sandbox, true)
                .unwrap();
            state
                .push
                .store
                .set_preferences(
                    dev,
                    &PushPreferences {
                        phone_finished_mode: Some(FinishedMode::EveryTurn),
                        ..PushPreferences::default()
                    },
                )
                .unwrap();
        }
        state.set_panel_presence(&dev_cap, false, CaptureGuard::from_report(Some(true), None));
        state.set_panel_presence(
            &dev_priv,
            false,
            CaptureGuard::from_report(None, Some(true)),
        );
        state.set_panel_presence(&dev_ok, false, CaptureGuard::default());

        let reply = ChatReplyPush {
            thread_id: "thr-cap".into(),
            title: "Supervisor replied",
            body: "Open Ferryx to read the reply.",
            url: ferryx_hub::supervisor::push_policy::supervisor_chat_deep_link("thr-cap"),
            turn: Duration::from_secs(5),
        };
        assert_eq!(deliver(&state, &reply).await, 1);
        let (token, _) = tokio::time::timeout(WAIT, mock.sends.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token, "d".repeat(64));
        assert!(mock.sends.try_recv().is_err());
    }

    #[tokio::test]
    async fn mirror_scoped_device_receives_no_chat_reply_push() {
        let dir = tempfile::tempdir().unwrap();
        let state = gateway(dir.path());
        let mut mock = MockApns::start().await;
        mock.install(&state);

        let mirror = paired_mirror_device(&state, "MirrorPhone");
        let machine = paired_device(&state, "MachinePhone");
        let mirror_token = "1".repeat(64);
        let machine_token = "2".repeat(64);
        for (dev, token) in [(&mirror, &mirror_token), (&machine, &machine_token)] {
            state
                .push
                .store
                .subscribe_apns(dev, token, ApnsEnvironment::Sandbox, true)
                .unwrap();
            state
                .push
                .store
                .set_preferences(
                    dev,
                    &PushPreferences {
                        phone_finished_mode: Some(FinishedMode::EveryTurn),
                        ..PushPreferences::default()
                    },
                )
                .unwrap();
        }

        let reply = ChatReplyPush {
            thread_id: "thr-scope".into(),
            title: "Supervisor replied",
            body: "Open Ferryx to read the reply.",
            url: ferryx_hub::supervisor::push_policy::supervisor_chat_deep_link("thr-scope"),
            turn: Duration::from_secs(5),
        };
        assert_eq!(deliver(&state, &reply).await, 1);
        let (token, _) = tokio::time::timeout(WAIT, mock.sends.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token, machine_token);
        assert!(mock.sends.try_recv().is_err());
    }
}
