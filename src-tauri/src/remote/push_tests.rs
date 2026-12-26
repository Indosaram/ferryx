//! Phone push against a local stand-in for Apple's push host (an axum server on loopback).
use super::*;
use crate::remote::apns::{ApnsEnvironment, ApnsSubscription};
use crate::remote::state::RemoteGatewayState;
use axum::{
    extract::State as AxState, http::StatusCode, response::IntoResponse, routing::post, Router,
};
use ferryx_hub_proto::supervisor::push_policy::{DECISION_BATCH_WINDOW, PANEL_PRESENCE_STALE};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

/// One send the mock received.
struct ApnsSend {
    token: String,
    authorization: Option<String>,
    payload: serde_json::Value,
}

fn gateway(dir: &std::path::Path) -> Arc<RemoteGatewayState> {
    let terminal = Arc::new(crate::terminal::TerminalService::new(
        Arc::new(crate::terminal::PtyManager::new()),
        Arc::new(crate::terminal::TerminalOutputHub::default()),
    ));
    Arc::new(RemoteGatewayState::new_with_paths(
        terminal,
        crate::worktree::WorkspaceRegistry::new(),
        Some(dir.join("remote-config.json")),
        Some(dir.join("remote-auth.json")),
    ))
}

/// What the mock APNs router carries: where to report each send, the fixed answer, and why.
type MockApnsState = (
    mpsc::UnboundedSender<ApnsSend>,
    StatusCode,
    Option<&'static str>,
);

/// A local stand-in for Apple's push host. `POST /3/device/{token}` records the token, the
/// `authorization` header and the payload, and answers the configured status plus an optional
/// `reason` body, so the whole delivery path (JWT, headers, gone-token mapping) runs without
/// reaching Apple.
struct MockApns {
    base_url: String,
    sends: mpsc::UnboundedReceiver<ApnsSend>,
    tasks: tokio::task::JoinSet<()>,
}

impl MockApns {
    /// `status`/`reason` are fixed, so a test asserts an outcome without racing the mock.
    async fn start(status: StatusCode, reason: Option<&'static str>) -> Self {
        let (tx, sends) = mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/3/device/{token}",
                post(
                    |AxState((tx, status, reason)): AxState<MockApnsState>,
                     axum::extract::Path(token): axum::extract::Path<String>,
                     headers: axum::http::HeaderMap,
                     axum::Json(payload): axum::Json<serde_json::Value>| async move {
                        let authorization = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string);
                        let _ = tx.send(ApnsSend {
                            token,
                            authorization,
                            payload,
                        });
                        match reason {
                            Some(reason) => {
                                (status, axum::Json(serde_json::json!({ "reason": reason })))
                                    .into_response()
                            }
                            None => status.into_response(),
                        }
                    },
                ),
            )
            .with_state((tx, status, reason));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base_url: format!("http://{addr}"),
            sends,
            tasks,
        }
    }

    /// Points `state`'s APNs sender at this mock. Must run before the first send.
    fn install(&self, state: &Arc<RemoteGatewayState>) {
        let credentials = crate::remote::apns::ApnsCredentials::for_test(
            test_key_pem(),
            "HLC2K69Y8G",
            "5DUM8WPB4C",
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let sender = crate::remote::apns::ApnsSender::for_test(
            credentials,
            "com.ferryx.mobile".to_string(),
            client,
            self.base_url.clone(),
        );
        state.push.install_apns_for_test(Arc::new(sender));
    }

    /// The sends already received. Callers await the send first, so nothing is in flight.
    fn received(&mut self) -> Vec<ApnsSend> {
        let mut out = Vec::new();
        while let Ok(send) = self.sends.try_recv() {
            out.push(send);
        }
        out
    }

    /// Drains all in-flight per-device outbound APNs queues before returning received sends.
    async fn flush_and_receive(&mut self, state: &RemoteGatewayState) -> Vec<ApnsSend> {
        state.push_actor.flush_outbound_for_test().await;
        self.received()
    }
}

impl Drop for MockApns {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}

/// A throwaway P-256 key in PKCS#8 PEM: the shape Apple's `.p8` has, and enough for the JWT the
/// mock host accepts.
fn test_key_pem() -> String {
    use jwt_simple::algorithms::ES256KeyPair;
    ES256KeyPair::generate().to_pem().unwrap()
}

fn paired_device(state: &RemoteGatewayState) -> String {
    let code = state
        .auth_manager
        .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
    let (_, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "Phone")
        .unwrap();
    device.id
}

fn paired_machine_device(state: &RemoteGatewayState) -> String {
    let code = state
        .auth_manager
        .issue_test_grant(
            crate::remote::auth::DevicePermission::Control,
            crate::remote::auth::DeviceAccessScope::Machine,
        )
        .unwrap();
    let (_, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "MachinePhone")
        .unwrap();
    device.id
}

const REF: &str = "mac:s1";

fn panel_frame(session_ref: &str, prompt_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "panel.decision",
        "sessionRef": session_ref,
        "decision": {
            "sessionRef": session_ref,
            "prompt": {
                "promptId": prompt_id,
                "kind": "approval",
                "question": "Run the migration?",
                "command": null,
                "options": ["Yes", "No"],
                "screenRevision": null
            },
            "recommendedIndex": 1,
            "reason": "It touches a remote database.",
            "createdAtMs": 1
        }
    })
}

/// Registers `token` for `device`, alerting on needs-input and on finished turns per `mode`.
fn register(state: &RemoteGatewayState, device: &str, token: &str, mode: FinishedMode) {
    state
        .push
        .store
        .subscribe_apns(device, token, ApnsEnvironment::Sandbox, true)
        .unwrap();
    state
        .push
        .store
        .set_preferences(
            device,
            &PushPreferences {
                phone_finished_mode: Some(mode),
                ..Default::default()
            },
        )
        .unwrap();
}

fn subscribed_phone(state: &Arc<RemoteGatewayState>, mock: &MockApns) {
    mock.install(state);
    register(
        state,
        &paired_device(state),
        &"a".repeat(64),
        FinishedMode::Off,
    );
}

#[tokio::test]
async fn a_new_escalation_with_no_focused_client_sends_one_push_with_a_deep_link() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);

    assert_eq!(state.handle_panel_frame(&panel_frame(REF, "p1")).await, 1);
    // The same card announced again is not a second push.
    assert_eq!(state.handle_panel_frame(&panel_frame(REF, "p1")).await, 0);

    let received = mock.flush_and_receive(&state).await;
    assert_eq!(received.len(), 1, "exactly one POST");
    let payload = &received[0].payload;
    assert_eq!(payload["aps"]["alert"]["title"], "Decision needed");
    assert_eq!(payload["agent_id"], REF);
    assert_eq!(payload["url"], "/?panel=decision&session=mac%3As1");
    for key in payload.as_object().unwrap().keys() {
        assert!(
            ["aps", "url", "agent_id"].contains(&key.as_str()),
            "unexpected payload field {key}"
        );
    }
    assert_eq!(
        payload["aps"]["interruption-level"], "time-sensitive",
        "a decision is time-sensitive by default"
    );
}

#[tokio::test]
async fn a_focused_desktop_sends_no_decision_push_and_a_stale_report_counts_as_unfocused() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);

    state.set_desktop_window_focused(true);
    assert_eq!(state.handle_panel_frame(&panel_frame(REF, "p1")).await, 0);
    assert!(
        mock.flush_and_receive(&state).await.is_empty(),
        "a focused desktop suppresses the push"
    );

    let now = Instant::now();
    assert!(desktop_focus_suppresses(
        Some((true, now)),
        now + Duration::from_secs(119)
    ));
    assert!(!desktop_focus_suppresses(
        Some((true, now)),
        now + DESKTOP_FOCUS_STALE
    ));
    assert!(!desktop_focus_suppresses(Some((false, now)), now));
    assert!(!desktop_focus_suppresses(None, now));

    state.set_desktop_window_focused(false);
    assert_eq!(state.handle_panel_frame(&panel_frame(REF, "p2")).await, 1);
    assert_eq!(mock.flush_and_receive(&state).await.len(), 1);
}

#[tokio::test]
async fn retries_progress_finished_sessions_and_resolved_cards_send_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);

    let frames = [
        // A recovery retry and its in-place updates.
        serde_json::json!({"type": "panel.action", "action": {"id": "a1", "sessionRef": REF, "kind": "retry"}}),
        // A session that finished, or whose state changed.
        serde_json::json!({"type": "panel.session", "session": {"sessionRef": REF, "state": "idle"}}),
        serde_json::json!({"type": "panel.rules", "rules": []}),
        // A card that was answered or withdrawn.
        serde_json::json!({"type": "panel.decision", "sessionRef": REF, "decision": null}),
        // A decision frame with no usable escalation.
        serde_json::json!({"type": "panel.decision", "sessionRef": REF, "decision": {"reason": "x"}}),
        serde_json::json!({"type": "supervisorChanged"}),
    ];
    for frame in &frames {
        assert_eq!(state.handle_panel_frame(frame).await, 0, "{frame}");
    }
    assert!(mock.received().is_empty());

    // A resolved card re-arms its session: the next escalation with the same prompt id is new.
    assert_eq!(state.handle_panel_frame(&panel_frame(REF, "p1")).await, 1);
    let resolved =
        serde_json::json!({"type": "panel.decision", "sessionRef": REF, "decision": null});
    assert_eq!(state.handle_panel_frame(&resolved).await, 0);
    assert!(
        state.decision_gate.is_new_card(REF, "p1"),
        "a resolved card re-arms its session"
    );
}

#[tokio::test]
async fn a_held_push_is_withdrawn_when_its_session_leaves_needs_you() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);

    let t0 = Instant::now();
    assert_eq!(state.push_decision("mac:s1", "p1", t0).await, 1);
    assert_eq!(
        state
            .push_decision("mac:s2", "p1", t0 + Duration::from_secs(1))
            .await,
        0,
        "held"
    );
    assert_eq!(
        state
            .push_decision("mac:s3", "p1", t0 + Duration::from_secs(2))
            .await,
        0,
        "held"
    );

    // The owner acknowledged s2 on another device: its panel.session frame is no longer needsYou.
    let left = serde_json::json!({"type": "panel.session", "sessionRef": "mac:s2", "session": {
        "sessionRef": "mac:s2", "state": "blocked",
        "attention": {"axes": {"demand": "question", "activity": "stopped", "completion": "none",
                               "read": "read", "ownership": "owner"}, "group": "seen"}}});
    assert_eq!(state.handle_panel_frame(&left).await, 0);

    assert_eq!(
        state.flush_decision_batch(t0 + DECISION_BATCH_WINDOW).await,
        1
    );
    let received = mock.flush_and_receive(&state).await;
    assert_eq!(received.len(), 2);
    let payload = &received[1].payload;
    assert_eq!(
        payload["url"], "/?panel=decision&session=mac%3As3",
        "only the session still waiting pushes"
    );
}

#[tokio::test]
async fn a_muted_session_sends_no_push_and_the_mute_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);

    state.set_session_push_muted(REF, true).await.unwrap();
    assert_eq!(state.handle_panel_frame(&panel_frame(REF, "p1")).await, 0);
    assert!(mock.received().is_empty(), "a muted session gets no push");

    let reloaded = PushStore::load(Some(dir.path().join(PUSH_SUBSCRIPTIONS_FILE)));
    assert!(
        reloaded.is_session_muted(REF),
        "the mute is persisted beside the subscriptions"
    );
    assert_eq!(
        reloaded.list_apns().len(),
        1,
        "muting keeps the subscriptions"
    );

    // Another session still pushes.
    assert_eq!(
        state.handle_panel_frame(&panel_frame("mac:s2", "p1")).await,
        1
    );

    state.set_session_push_muted(REF, false).await.unwrap();
    assert!(!state.push.store.is_session_muted(REF));
    assert!(!PushStore::load(Some(dir.path().join(PUSH_SUBSCRIPTIONS_FILE))).is_session_muted(REF));
    assert!(
        state
            .set_session_push_muted("no-colon", true)
            .await
            .is_err(),
        "a malformed ref is refused"
    );
}

#[tokio::test]
async fn a_second_card_inside_the_window_is_held_and_flushed_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);

    let t0 = Instant::now();
    assert_eq!(state.push_decision("mac:s1", "p1", t0).await, 1);
    assert_eq!(
        state
            .push_decision("mac:s2", "p1", t0 + Duration::from_secs(5))
            .await,
        0,
        "held"
    );
    assert_eq!(
        state
            .push_decision("mac:s3", "p1", t0 + Duration::from_secs(6))
            .await,
        0,
        "held"
    );
    assert_eq!(mock.flush_and_receive(&state).await.len(), 1);

    assert_eq!(
        state.flush_decision_batch(t0 + DECISION_BATCH_WINDOW).await,
        1
    );
    let received = mock.flush_and_receive(&state).await;
    assert_eq!(received.len(), 1, "the held cards go out as one push");
    let payload = &received[0].payload;
    assert_eq!(payload["url"], "/?panel=decision");
    assert_eq!(
        payload["aps"]["alert"]["body"],
        "2 sessions need a decision"
    );
    assert_eq!(
        state.flush_decision_batch(t0 + DECISION_BATCH_WINDOW).await,
        0,
        "nothing left to flush"
    );
}

#[tokio::test]
async fn a_phone_showing_the_panel_holds_the_push_and_the_card_never_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);
    let phone = paired_device(&state);

    state.set_panel_visible(&phone, true);
    assert_eq!(
        state.handle_panel_frame(&panel_frame(REF, "p1")).await,
        0,
        "the panel is in front of the owner"
    );
    assert!(mock.received().is_empty());

    // Leaving the panel does not turn the card the owner already saw into a push.
    state.set_panel_visible(&phone, false);
    assert_eq!(state.handle_panel_frame(&panel_frame(REF, "p1")).await, 0);
    assert!(mock.received().is_empty());
    // A different card does push once nobody shows the panel.
    assert_eq!(
        state.handle_panel_frame(&panel_frame("mac:s2", "p1")).await,
        1
    );
    assert_eq!(mock.flush_and_receive(&state).await.len(), 1);
}

#[tokio::test]
async fn any_one_client_showing_the_panel_is_enough_and_a_stale_report_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);
    let now = Instant::now();

    state.panel_presence.report("phone", true, now);
    state.panel_presence.report("tablet", true, now);
    state.panel_presence.report("phone", false, now);
    assert!(state.panel_shown(now), "the tablet still shows the panel");
    assert!(state
        .panel_presence
        .shown(now + PANEL_PRESENCE_STALE - Duration::from_secs(1)));
    assert!(
        !state.panel_presence.shown(now + PANEL_PRESENCE_STALE),
        "a silent client stops counting"
    );

    // The desktop window counts as a client too.
    let quiet = gateway(dir.path());
    assert!(!quiet.panel_shown(now));
    quiet.set_desktop_window_focused(true);
    assert!(quiet.panel_shown(Instant::now()));
}

#[tokio::test]
async fn a_card_held_by_the_window_is_dropped_if_the_panel_is_shown_at_the_flush() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);
    let phone = paired_device(&state);

    let t0 = Instant::now();
    assert_eq!(state.push_decision("mac:s1", "p1", t0).await, 1);
    assert_eq!(
        state
            .push_decision("mac:s2", "p1", t0 + Duration::from_secs(5))
            .await,
        0,
        "held"
    );
    state.set_panel_visible(&phone, true);
    assert_eq!(
        state
            .flush_decision_batch(Instant::now() + DECISION_BATCH_WINDOW)
            .await,
        0
    );
    assert_eq!(
        mock.flush_and_receive(&state).await.len(),
        1,
        "only the first push went out"
    );
}

#[tokio::test]
async fn a_card_muted_while_held_is_dropped_at_the_flush_and_the_rest_still_go() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);

    let t0 = Instant::now();
    assert_eq!(state.push_decision("mac:s1", "p1", t0).await, 1);
    assert_eq!(
        state
            .push_decision("mac:s2", "p1", t0 + Duration::from_secs(5))
            .await,
        0
    );
    assert_eq!(
        state
            .push_decision("mac:s3", "p1", t0 + Duration::from_secs(6))
            .await,
        0
    );
    state.set_session_push_muted("mac:s2", true).await.unwrap();
    assert_eq!(
        state.flush_decision_batch(t0 + DECISION_BATCH_WINDOW).await,
        1
    );
    let received = mock.flush_and_receive(&state).await;
    assert_eq!(received.len(), 2);
    let payload = &received[1].payload;
    assert_eq!(
        payload["agent_id"], "mac:s3",
        "the flush names the one card left, not the muted one"
    );
    assert_eq!(payload["url"], "/?panel=decision&session=mac%3As3");
}

/// The consumer loop: frames on the panel channel reach push with no test shim. The muted
/// session's frame comes first and one consumer handles frames in order, so the first delivery
/// being the second session proves the muted one sent nothing; the extra frame kinds in between
/// (rules, retry action, finished session) must not send either.
#[tokio::test]
async fn the_panel_channel_feeds_push_and_a_muted_session_stays_silent() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);
    state
        .set_session_push_muted("chan:muted", true)
        .await
        .unwrap();
    let (frames, source) = tokio::sync::broadcast::channel(16);
    state.start_panel_push_from(source);
    // A second start is a no-op: one consumer, so nothing is delivered twice.
    state.start_panel_push_from(frames.subscribe());

    frames
        .send(serde_json::json!({"type": "panel.rules", "rules": []}))
        .unwrap();
    frames
        .send(serde_json::json!({"type": "panel.action", "action": {"id": 1, "sessionRef": "chan:loud", "kind": "retried"}}))
        .unwrap();
    frames
        .send(serde_json::json!({"type": "panel.session", "session": {"sessionRef": "chan:loud", "state": "idle"}}))
        .unwrap();
    frames.send(panel_frame("chan:muted", "p1")).unwrap();
    frames.send(panel_frame("chan:loud", "p1")).unwrap();

    let delivery = tokio::time::timeout(Duration::from_secs(10), mock.sends.recv())
        .await
        .expect("the panel channel reaches push")
        .expect("mock alive");
    let payload = &delivery.payload;
    assert_eq!(payload["agent_id"], "chan:loud");
    assert_eq!(payload["url"], "/?panel=decision&session=chan%3Aloud");
    assert!(mock.received().is_empty(), "nothing else was sent");
}

#[test]
fn deep_links_open_the_card_and_name_no_terminal_content() {
    assert_eq!(
        ferryx_hub_proto::supervisor::push_policy::decision_deep_link("mac:s1"),
        "/?panel=decision&session=mac%3As1"
    );
    let one = decision_notification(&["mac:s1".to_string()], "Claude Code", Some("feature-x"));
    assert_eq!(one.state, "decision");
    assert_eq!(one.body, "Claude Code in feature-x");
    assert_eq!(
        one.url.as_deref(),
        Some("/?panel=decision&session=mac%3As1")
    );
    let many = decision_notification(&["mac:s1".to_string(), "win:s2".to_string()], "", None);
    assert_eq!(many.url.as_deref(), Some("/?panel=decision"));
    assert_eq!(many.agent_id, "");
}

#[tokio::test]
async fn an_expired_device_gets_no_push() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    register(&state, &device, &"a".repeat(64), FinishedMode::Off);

    // Idle past the expiry: the device is no longer paired, though nothing revoked it.
    let later = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + crate::remote::auth::DEVICE_IDLE_EXPIRY_SECS
        + 60;
    state.auth_manager.set_test_clock(later);
    assert!(state.auth_manager.live_device(&device).is_none());
    assert_eq!(state.dispatch_decision_push(&[REF.to_string()]).await, 0);
    assert!(mock.received().is_empty(), "no POST for an unpaired device");
}

#[tokio::test]
async fn fan_out_follows_session_visibility_per_access_scope() {
    use crate::remote::auth::{DeviceAccessScope, DevicePermission};
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let mirror = paired_device(&state);
    let pin = state
        .auth_manager
        .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
        .unwrap();
    let (_, machine) = state
        .auth_manager
        .exchange_pairing_code(&pin, "Machine phone")
        .unwrap();
    assert_eq!(machine.access_scope, DeviceAccessScope::Machine);
    let mirror_token = "a".repeat(64);
    let machine_token = "b".repeat(64);
    register(&state, &mirror, &mirror_token, FinishedMode::Off);
    register(&state, &machine.id, &machine_token, FinishedMode::Off);
    *state.machine_owned_override.write() = Some(Arc::new(|id: &str| id.starts_with("machine-")));
    // `received()` drains, so each list is what arrived since the previous check.
    let mut reached =
        || -> Vec<String> { mock.received().into_iter().map(|send| send.token).collect() };

    assert_eq!(
        state
            .dispatch_decision_push(&["mac:machine-1".to_string()])
            .await,
        1
    );
    assert_eq!(
        reached(),
        [machine_token.clone()],
        "only a Machine Control device gets a machine session"
    );

    assert_eq!(
        state
            .dispatch_decision_push(&["mac:desktop-1".to_string()])
            .await,
        1
    );
    assert_eq!(
        reached(),
        [mirror_token],
        "only a Mirror device gets a mirrored session"
    );

    // Paired-host sessions named by relay host URL belong to a remote machine, so Machine-scope
    // devices receive their decision pushes even though the session id is not in this host's local
    // machine journal.
    let remote_ref = "https://relay.ferryx.dev/host/peer-1:remote-sess-1".to_string();
    assert_eq!(state.dispatch_decision_push(&[remote_ref]).await, 1);
    assert_eq!(
        reached(),
        [machine_token],
        "only a Machine Control device receives paired-host decision pushes"
    );
}

#[test]
fn preferences_update_only_the_callers_subscriptions() {
    let store = PushStore::new();
    let token = |digit: &str| digit.repeat(64);
    store
        .subscribe_apns("d1", &token("a"), ApnsEnvironment::Sandbox, true)
        .unwrap();
    store
        .subscribe_apns("d2", &token("b"), ApnsEnvironment::Sandbox, true)
        .unwrap();
    let prefs = PushPreferences {
        phone_needs_input: Some(false),
        phone_finished_mode: Some(FinishedMode::EveryTurn),
        ..Default::default()
    };
    assert_eq!(store.set_preferences("d1", &prefs).unwrap(), 1);
    let d1 = &store.apns_for_device("d1")[0];
    assert!(!d1.needs_input);
    assert_eq!(d1.finished_mode, FinishedMode::EveryTurn);
    let d2 = &store.apns_for_device("d2")[0];
    assert!(d2.needs_input);
    assert_eq!(d2.finished_mode, FinishedMode::LongTurns);
    let body: PushApnsSubscribeRequest =
        serde_json::from_value(serde_json::json!({ "token": token("c") })).unwrap();
    assert!(body.phone_needs_input);
    assert!(!body.sandbox);
}

/// A push store written while browser Web Push existed still loads: its APNs rows and mutes are
/// kept, and the retired `subscriptions` list is dropped at the next write.
#[test]
fn a_store_file_with_retired_browser_subscriptions_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let token = "ab".repeat(32);
    std::fs::write(
        &path,
        serde_json::json!({
            "subscriptions": [{
                "deviceId": "d1",
                "endpoint": "https://fcm.googleapis.com/fcm/send/a",
                "keys": { "p256dh": "k", "auth": "a" },
                "needsInput": true,
                "finishedMode": "longTurns"
            }],
            "apns": [{ "deviceId": "d1", "token": token }],
            "muted_sessions": ["mac:s1"]
        })
        .to_string(),
    )
    .unwrap();

    let store = PushStore::load(Some(path.clone()));
    assert_eq!(store.list_apns()[0].token, token);
    assert!(store.is_session_muted("mac:s1"));

    store.set_session_muted("mac:s2", true).unwrap();
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(written.get("subscriptions").is_none());
    assert_eq!(written["apns"][0]["token"], token.as_str());
}

/// Persistence and ownership rules of the store: an APNs row round-trips through the file, one
/// token cannot be adopted or removed by another device, and a gone token is dropped from disk.
#[test]
fn apns_subscriptions_persist_and_keep_one_owner_per_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let store = PushStore::load(Some(path.clone()));
    let token = "ab".repeat(32);

    store
        .subscribe_apns("d1", &token, ApnsEnvironment::Sandbox, true)
        .unwrap();

    assert_eq!(store.list_apns().len(), 1);
    let reloaded = PushStore::load(Some(path.clone()));
    assert_eq!(
        reloaded.list_apns()[0].environment,
        ApnsEnvironment::Sandbox
    );
    assert_eq!(reloaded.list_apns()[0].token, token);

    // Re-subscribing the same token must replace the stored environment rather than duplicate
    // it: a phone that moved to a distribution build has to start receiving production pushes.
    store
        .subscribe_apns("d1", &token, ApnsEnvironment::Production, false)
        .unwrap();
    let stored = store.list_apns();
    assert_eq!(stored.len(), 1, "one row per token");
    assert_eq!(stored[0].environment, ApnsEnvironment::Production);
    assert!(!stored[0].needs_input, "the latest preference wins");

    // Another device may not adopt a token it does not own, and its removal must not succeed.
    assert!(store
        .subscribe_apns("d2", &token, ApnsEnvironment::Production, true)
        .is_err());
    assert!(store.unsubscribe_apns("d2", &token).is_err());
    assert_eq!(store.list_apns().len(), 1);

    // A gone token is dropped, and the drop survives a reload.
    store.remove_gone_apns(&token).unwrap();
    assert!(store.list_apns().is_empty());
    assert!(PushStore::load(Some(path)).list_apns().is_empty());
}

/// The send names the registered token and carries Apple's provider JWT.
#[tokio::test]
async fn an_apns_only_device_receives_the_decision_push() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    let token = "ab".repeat(32);
    state
        .push
        .store
        .subscribe_apns(&device, &token, ApnsEnvironment::Sandbox, true)
        .unwrap();

    assert_eq!(state.dispatch_decision_push(&[REF.to_string()]).await, 1);
    let received = mock.received();
    assert_eq!(
        received.len(),
        1,
        "the APNs token is a delivery target on its own"
    );
    assert_eq!(
        received[0].token, token,
        "the request names the registered token"
    );
    assert!(
        received[0]
            .authorization
            .as_deref()
            .is_some_and(|auth| auth.starts_with("bearer ")),
        "Apple authenticates the send with a provider JWT: {:?}",
        received[0].authorization
    );
}

/// Apple answers 410 (or 400 `BadDeviceToken`/`Unregistered`) for a token that can never be
/// delivered again. That row must be deleted, or every later fan-out keeps posting to a dead
/// token; the deletion must also reach the file, since a restart reloads from it.
#[tokio::test]
async fn a_gone_apns_token_is_deleted_and_the_deletion_is_persisted() {
    for (status, reason) in [
        (StatusCode::GONE, None),
        (StatusCode::BAD_REQUEST, Some("BadDeviceToken")),
        (StatusCode::BAD_REQUEST, Some("Unregistered")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let state = gateway(dir.path());
        let mut mock = MockApns::start(status, reason).await;
        mock.install(&state);
        let device = paired_device(&state);
        let token = "cd".repeat(32);
        state
            .push
            .store
            .subscribe_apns(&device, &token, ApnsEnvironment::Sandbox, true)
            .unwrap();

        assert_eq!(state.dispatch_decision_push(&[REF.to_string()]).await, 1);
        assert_eq!(mock.received().len(), 1);
        assert!(
            state.push.store.list_apns().is_empty(),
            "{status} {reason:?} must delete the token"
        );
        let reloaded = PushStore::load(Some(dir.path().join(PUSH_SUBSCRIPTIONS_FILE)));
        assert!(
            reloaded.list_apns().is_empty(),
            "{status} {reason:?} deletion must be persisted"
        );
    }
}

/// A token Apple still accepts must survive, so the test above cannot pass by deleting every row.
#[tokio::test]
async fn a_delivered_apns_token_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    let token = "ef".repeat(32);
    state
        .push
        .store
        .subscribe_apns(&device, &token, ApnsEnvironment::Sandbox, true)
        .unwrap();

    assert_eq!(state.dispatch_decision_push(&[REF.to_string()]).await, 1);
    assert_eq!(mock.received().len(), 1);
    assert_eq!(
        state.push.store.list_apns().len(),
        1,
        "a delivered token stays registered"
    );
}

/// A revoke is the owner deleting the device, so its token must go, and only its token.
#[tokio::test]
async fn revoke_removes_the_device_apns_token_too() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let device = paired_device(&state);
    let other = paired_device(&state);
    let mine = "11".repeat(32);
    let theirs = "22".repeat(32);
    state
        .push
        .store
        .subscribe_apns(&device, &mine, ApnsEnvironment::Sandbox, true)
        .unwrap();
    state
        .push
        .store
        .subscribe_apns(&other, &theirs, ApnsEnvironment::Sandbox, true)
        .unwrap();

    assert!(state.auth_manager.revoke_device(&device).unwrap());
    let left = state.push.store.list_apns();
    assert_eq!(left.len(), 1, "only the revoked device's token is dropped");
    assert_eq!(left[0].device_id, other);
    let reloaded = PushStore::load(Some(dir.path().join(PUSH_SUBSCRIPTIONS_FILE)));
    assert_eq!(reloaded.list_apns(), left, "the revocation is persisted");
}

/// The restart-time prune runs before any send: an unpaired device loses its token.
#[tokio::test]
async fn an_unpaired_device_loses_its_apns_token_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let device = paired_device(&state);
    state
        .push
        .store
        .subscribe_apns(&device, &"33".repeat(32), ApnsEnvironment::Sandbox, true)
        .unwrap();
    drop(state);
    // The auth store is gone, so the device is unpaired; only the push store still names it.
    std::fs::remove_file(dir.path().join("remote-auth.json")).unwrap();

    let restarted = gateway(dir.path());
    assert!(
        restarted.push.store.list_apns().is_empty(),
        "the APNs token of an unpaired device is pruned"
    );
    assert!(
        PushStore::load(Some(dir.path().join(PUSH_SUBSCRIPTIONS_FILE)))
            .list_apns()
            .is_empty()
    );
}

/// Preferences are the owner's single switch panel, and an iOS install's only row is its APNs
/// token, so turning "needs input" off has to reach that row: otherwise the switch saves nothing
/// and the phone keeps alerting.
#[tokio::test]
async fn preferences_reach_the_apns_row_and_persist() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let device = paired_device(&state);
    let token = "44".repeat(32);
    state
        .push
        .store
        .subscribe_apns(&device, &token, ApnsEnvironment::Sandbox, true)
        .unwrap();

    let updated = state
        .push
        .store
        .set_preferences(
            &device,
            &PushPreferences {
                phone_needs_input: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated, 1, "the APNs row counts as one subscription");
    assert!(!state.push.store.list_apns()[0].needs_input);
    assert!(
        !PushStore::load(Some(dir.path().join(PUSH_SUBSCRIPTIONS_FILE))).list_apns()[0].needs_input,
        "the preference is persisted"
    );

    // And the fan-out honours it: a token with needs_input off gets no decision alert.
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    assert_eq!(state.dispatch_decision_push(&[REF.to_string()]).await, 0);
    assert!(mock.received().is_empty());
}

/// The settings "test alert" reaches APNs for the calling device; the test goes through the real
/// route to prove the phone sees a 200.
#[tokio::test]
async fn push_test_sends_through_apns_for_an_apns_only_device() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let code = state
        .auth_manager
        .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "iPhone")
        .unwrap();
    let apns_token = "55".repeat(32);
    state
        .push
        .store
        .subscribe_apns(&device.id, &apns_token, ApnsEnvironment::Sandbox, true)
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::remote::server::create_remote_router(state))
            .await
            .unwrap();
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = http
        .post(format!("http://{addr}/api/v1/push/test"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "an iOS install is a valid test target"
    );
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["sent"], 1);
    assert_eq!(body["delivered"], 1);
    let received = mock.received();
    assert_eq!(received.len(), 1, "the test alert reached APNs");
    assert_eq!(received[0].token, apns_token);
    server.abort();
}

/// A device with no registration gets 404: an unregistered phone never sees a 200.
#[tokio::test]
async fn push_test_still_answers_404_without_any_subscription() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let code = state
        .auth_manager
        .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&code, "iPhone")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::remote::server::create_remote_router(state))
            .await
            .unwrap();
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = http
        .post(format!("http://{addr}/api/v1/push/test"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    server.abort();
}

/// A token is registered but this daemon holds no Apple key, so the alert cannot be sent. Saying
/// 200 here would tell the phone its alerts work when nothing left the machine.
#[tokio::test]
async fn push_test_reports_a_missing_apple_key_instead_of_success() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let code = state
        .auth_manager
        .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "iPhone")
        .unwrap();
    state
        .push
        .store
        .subscribe_apns(&device.id, &"66".repeat(32), ApnsEnvironment::Sandbox, true)
        .unwrap();
    // No APNs sender: pinned so the assertion does not depend on this machine's environment.
    state.push.install_no_apns_for_test();
    assert!(
        state.push.apns().await.is_none(),
        "this test needs APNs to be unconfigured"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::remote::server::create_remote_router(state))
            .await
            .unwrap();
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = http
        .post(format!("http://{addr}/api/v1/push/test"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    server.abort();
}

#[cfg(feature = "hub")]
#[tokio::test]
async fn a_settled_phone_goal_sends_one_report_push_unless_the_panel_is_shown() {
    use ferryx_hub::supervisor::goal_report::ReportNotice;
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    register(
        &state,
        &paired_machine_device(&state),
        &"a".repeat(64),
        FinishedMode::Off,
    );
    let notice = ReportNotice {
        goal_id: "g1".into(),
        state: ferryx_hub::supervisor::RunState::Completed,
        title: "Fix cache".into(),
    };
    let t0 = Instant::now();
    assert_eq!(state.push_goal_report(&notice, t0).await, 1);
    assert_eq!(
        mock.flush_and_receive(&state).await.len(),
        1,
        "exactly one POST"
    );
    state.set_panel_visible("phone", true);
    assert_eq!(
        state.push_goal_report(&notice, Instant::now()).await,
        0,
        "the panel is shown"
    );
    assert!(mock.flush_and_receive(&state).await.is_empty());
}

fn registration(
    needs_input: bool,
    finished_mode: FinishedMode,
    error_enabled: bool,
) -> ApnsSubscription {
    ApnsSubscription {
        device_id: "d".into(),
        token: "a".repeat(64),
        environment: ApnsEnvironment::Sandbox,
        needs_input,
        finished_mode,
        error_enabled,
        loudness: LoudnessOverrides::default(),
    }
}

#[test]
fn finished_pushes_follow_the_finished_mode_and_errors_default_on() {
    assert_eq!(
        FinishedMode::default(),
        FinishedMode::LongTurns,
        "the default never changes"
    );
    let long = Some(LONG_TURN.as_millis() as u64);
    let short = Some(LONG_TURN.as_millis() as u64 - 1);
    let off = registration(true, FinishedMode::Off, true);
    for turn in [None, short, long] {
        assert!(
            !PushKind::Finished.wanted_by_apns(&off, turn),
            "Off emits no finished push"
        );
    }
    let long_turns = registration(true, FinishedMode::LongTurns, true);
    assert!(
        !PushKind::Finished.wanted_by_apns(&long_turns, short),
        "a short turn is not long"
    );
    assert!(
        !PushKind::Finished.wanted_by_apns(&long_turns, None),
        "an unmeasured turn is not long"
    );
    assert!(PushKind::Finished.wanted_by_apns(&long_turns, long));
    let every = registration(false, FinishedMode::EveryTurn, true);
    assert!(
        PushKind::Finished.wanted_by_apns(&every, short)
            && PushKind::Finished.wanted_by_apns(&every, None)
    );
    assert!(
        !PushKind::Decision.wanted_by_apns(&every, None),
        "needs-input still gates decisions"
    );
    assert!(PushKind::Error.wanted_by_apns(&every, None));
    assert!(
        !PushKind::Error.wanted_by_apns(&registration(true, FinishedMode::EveryTurn, false), None)
    );
    // An older stored registration has no error switch: errors are on.
    let old: ApnsSubscription = serde_json::from_value(serde_json::json!({
        "deviceId": "d", "token": "a", "needsInput": true, "finishedMode": "longTurns"
    }))
    .unwrap();
    assert!(old.error_enabled);
    assert_eq!(old.loudness, LoudnessOverrides::default());
}

#[test]
fn loudness_preferences_change_loudness_only_and_survive_a_resubscribe() {
    let store = PushStore::new();
    let token = "a".repeat(64);
    let subscribe = || {
        store
            .subscribe_apns("d1", &token, ApnsEnvironment::Sandbox, true)
            .unwrap()
    };
    subscribe();
    let prefs = PushPreferences {
        phone_error_enabled: Some(false),
        phone_loudness: Some(
            LoudnessOverrides {
                finished: Some(AlertLoudness::Active),
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    };
    assert_eq!(store.set_preferences("d1", &prefs).unwrap(), 1);
    subscribe();
    let sub = &store.apns_for_device("d1")[0];
    assert!(!sub.error_enabled);
    assert_eq!(
        sub.loudness.resolve(PushKind::Finished),
        AlertLoudness::Active
    );
    assert_eq!(
        sub.loudness.resolve(PushKind::Decision),
        AlertLoudness::TimeSensitive
    );
    // The alert keeps its severity: the state a client badges does not follow loudness.
    let notification =
        attention_notification(PushKind::Finished, &["mac:s1".to_string()], "Claude", None);
    assert_eq!(notification.state, "finished");
    assert_eq!(notification.loudness(&sub.loudness), AlertLoudness::Active);
}

#[test]
fn finished_and_error_alerts_open_the_session_row_by_its_canonical_link() {
    let one = attention_notification(
        PushKind::Error,
        &["mac:s1".to_string()],
        "Claude Code",
        Some("feature-x"),
    );
    assert_eq!(one.state, "error");
    assert_eq!(one.body, "Claude Code in feature-x");
    assert_eq!(one.url.as_deref(), Some("/?panel=session&session=mac%3As1"));
    let many = attention_notification(
        PushKind::Finished,
        &["mac:s1".to_string(), "win:s2".to_string()],
        "",
        None,
    );
    assert_eq!(many.url.as_deref(), Some("/?panel=session"));
    assert_eq!(many.body, "2 sessions finished");
    assert_eq!(many.agent_id, "");
}

#[test]
fn the_payload_allowlist_strips_paths_secrets_pins_and_hidden_characters() {
    let raw = AgentStateNotification {
        agent_id: "mac:s1\u{202e}".into(),
        agent_name: "Claude\u{0007} Code".into(),
        worktree: Some("/Users/someone/private/repo".into()),
        state: "error".into(),
        title: "Failed with Bearer abc.def.ghi".into(),
        body: "see https://user:pw@example.com/x?token=s3cret#frag code 123456\u{2028}next".into(),
        url: Some("https://evil.example/".into()),
    };
    let public = raw.public();
    assert_eq!(public.agent_id, "mac:s1");
    assert_eq!(public.agent_name, "Claude Code");
    assert!(
        !public.worktree.as_deref().unwrap_or("").contains("/Users/"),
        "{:?}",
        public.worktree
    );
    assert!(!public.title.contains("abc.def.ghi"), "{}", public.title);
    for secret in [
        "user", "pw@", "token=", "s3cret", "frag", "123456", "\u{2028}",
    ] {
        assert!(!public.body.contains(secret), "{secret} in {}", public.body);
    }
    assert!(public.body.contains("https://example.com/x"));
    assert_eq!(public.url, None, "only our own panel links are tap targets");
    let long = scrub_push_text(&"x".repeat(500));
    assert!(long.chars().count() <= 123);
    let ours = AgentStateNotification {
        url: Some("/?panel=session&session=mac%3As1".into()),
        ..raw
    };
    assert_eq!(
        ours.public().url.as_deref(),
        Some("/?panel=session&session=mac%3As1")
    );
}

fn edge_frame(
    episode: &str,
    demand: &str,
    completion: &str,
    duration_ms: Option<u64>,
) -> serde_json::Value {
    let group = if demand == "none" {
        "unread"
    } else {
        "needsYou"
    };
    let mut session = serde_json::json!({
        "sessionRef": REF,
        "state": "idle",
        "episodeId": episode,
        "attention": {
            "axes": {"demand": demand, "activity": "stopped", "completion": completion,
                     "read": "unread", "ownership": "owner"},
            "group": group,
        },
    });
    if let Some(duration_ms) = duration_ms {
        session["turnDurationMs"] = serde_json::json!(duration_ms);
    }
    serde_json::json!({"type": "panel.session", "sessionRef": REF, "session": session})
}

#[tokio::test]
async fn an_error_edge_pushes_once_and_a_finished_edge_obeys_the_mode() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    register(
        &state,
        &paired_device(&state),
        &"a".repeat(64),
        FinishedMode::LongTurns,
    );

    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("err:1", "error", "none", None))
            .await,
        1
    );
    let received = mock.flush_and_receive(&state).await;
    assert_eq!(received.len(), 1);
    let payload = &received[0].payload;
    assert_eq!(
        payload["aps"]["alert"]["title"],
        "Agent stopped with an error"
    );
    assert_eq!(payload["aps"]["interruption-level"], "active");
    assert_eq!(payload["url"], "/?panel=session&session=mac%3As1");
    // The same episode again is not a second surface.
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("err:1", "error", "none", None))
            .await,
        0
    );

    // A short turn under LongTurns emits nothing; neither does an unmeasured one.
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("done:1", "none", "reported", Some(5_000)))
            .await,
        0
    );
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("done:2", "none", "reported", None))
            .await,
        0
    );
    assert!(mock.received().is_empty());
}

#[tokio::test]
async fn finished_mode_off_emits_no_finished_push_even_for_a_long_turn() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("done:1", "none", "reported", Some(600_000)))
            .await,
        0
    );
    assert!(mock.received().is_empty());
}

#[tokio::test]
async fn screen_capture_and_privacy_silence_suppress_every_surface() {
    use crate::notification::capture_guard::CaptureGuard;
    use ferryx_notify::arbitrator::{MobileDeliveryDecision, SuppressReason};
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    let token = "a".repeat(64);
    register(&state, &device, &token, FinishedMode::EveryTurn);

    // In the foreground and in the background, CaptureGuard suppresses every alert.
    for visible in [true, false] {
        let episode = format!("cap:{visible}");
        state.set_panel_presence(
            &device,
            visible,
            CaptureGuard::from_report(Some(true), None),
        );
        assert_eq!(
            state
                .handle_panel_frame(&edge_frame(&episode, "error", "none", None))
                .await,
            0
        );
        assert_eq!(
            state.push_actor.last_decision(&episode, &device).await,
            Some(MobileDeliveryDecision::Suppress {
                reason: SuppressReason::ScreenCaptured
            })
        );
        let episode = format!("priv:{visible}");
        state.set_panel_presence(
            &device,
            visible,
            CaptureGuard::from_report(None, Some(true)),
        );
        assert_eq!(
            state
                .handle_panel_frame(&edge_frame(&episode, "none", "reported", None))
                .await,
            0
        );
        assert_eq!(
            state.push_actor.last_decision(&episode, &device).await,
            Some(MobileDeliveryDecision::Suppress {
                reason: SuppressReason::PrivacySilence
            })
        );
    }
    assert!(mock.received().is_empty());
}

#[tokio::test]
async fn a_foreground_chip_claims_the_episode_so_backgrounding_never_also_pushes() {
    use crate::notification::capture_guard::CaptureGuard;
    use ferryx_notify::arbitrator::{MobileDeliveryDecision, SuppressReason};
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    let token = "a".repeat(64);
    register(&state, &device, &token, FinishedMode::EveryTurn);

    state.set_panel_presence(&device, true, CaptureGuard::default());
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("ep", "error", "none", None))
            .await,
        0,
        "foreground device renders live snapshot directly; no push and no dead alertChip"
    );
    assert_eq!(
        state.push_actor.last_decision("ep", &device).await,
        Some(MobileDeliveryDecision::Suppress {
            reason: SuppressReason::DeviceForeground
        })
    );

    // The app went to the background and the same episode is dispatched again.
    state.set_panel_presence(&device, false, CaptureGuard::default());
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("ep", "error", "none", None))
            .await,
        0
    );
    assert_eq!(
        state.push_actor.last_decision("ep", &device).await,
        Some(MobileDeliveryDecision::Suppress {
            reason: SuppressReason::AlreadyClaimed
        })
    );
    assert!(
        mock.received().is_empty(),
        "never push an episode already seen in foreground"
    );
}

/// Relays run concurrently: an older "working" read delivered after the newer "needs you" one
/// must not withdraw the push that one holds.
#[tokio::test]
async fn an_older_panel_frame_does_not_withdraw_the_newer_frames_held_push() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let now = Instant::now();
    state
        .decision_gate
        .admit("mac:first", "p1", false, false, now);
    state.decision_gate.admit("mac:s2", "p2", false, false, now);
    let frame = |stamp: i64, group: &str, demand: &str, activity: &str| {
        serde_json::json!({"type": "panel.session", "sessionRef": "mac:s2", "session": {
            "sessionRef": "mac:s2", "updatedAtMs": stamp,
            "attention": {"axes": {"demand": demand, "activity": activity, "completion": "none",
                                   "read": "unread", "ownership": "owner"}, "group": group}}})
    };
    state
        .handle_panel_frame(&frame(200, "needsYou", "question", "stopped"))
        .await;
    state
        .handle_panel_frame(&frame(100, "working", "none", "working"))
        .await;
    assert!(!state
        .decision_gate
        .flush(now + DECISION_BATCH_WINDOW, |_| false, false)
        .is_empty());
}

#[test]
fn desktop_presence_multiplexed_window_a_blur_does_not_clear_window_b_focus() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());

    state.set_desktop_window_focus("win-A", true);
    assert!(state.desktop_window_focus_suppresses_push());

    state.set_desktop_window_focus("win-B", true);
    assert!(state.desktop_window_focus_suppresses_push());

    // Late blur from Window A after Window B already gained focus must keep desktop focused.
    state.set_desktop_window_focus("win-A", false);
    assert!(state.desktop_window_focus_suppresses_push());

    // Only when Window B also blurs does desktop become unfocused.
    state.set_desktop_window_focus("win-B", false);
    assert!(!state.desktop_window_focus_suppresses_push());

    // Authoritative multi-window DesktopPresenceUpdate also keeps presence multiplexed.
    let mut map = ferryx_notify::DesktopPresenceMap::new();
    map.set_focus("win-A", false, 100);
    map.set_focus("win-B", true, 200);
    state.update_desktop_presence(crate::daemon::protocol::DesktopPresenceUpdate {
        any_focused: true,
        active_recently: true,
        observed_session: Some("mac:s1".into()),
        windows: map,
        privacy_silence: false,
    });
    assert!(state.desktop_window_focus_suppresses_push());

    state.remove_desktop_window("win-B");
    assert!(!state.desktop_window_focus_suppresses_push());
}

#[cfg(feature = "hub")]
#[tokio::test]
async fn capture_guard_suppresses_decision_attention_and_goal_report_paths() {
    use crate::notification::capture_guard::CaptureGuard;
    use ferryx_hub::supervisor::goal_report::ReportNotice;

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);

    let dev_cap = paired_device(&state);
    let dev_priv = paired_device(&state);
    let mach_cap = paired_machine_device(&state);
    let mach_priv = paired_machine_device(&state);
    register(&state, &dev_cap, &"1".repeat(64), FinishedMode::EveryTurn);
    register(&state, &dev_priv, &"2".repeat(64), FinishedMode::EveryTurn);
    register(&state, &mach_cap, &"3".repeat(64), FinishedMode::EveryTurn);
    register(&state, &mach_priv, &"4".repeat(64), FinishedMode::EveryTurn);

    state.set_panel_presence(&dev_cap, false, CaptureGuard::from_report(Some(true), None));
    state.set_panel_presence(
        &dev_priv,
        false,
        CaptureGuard::from_report(None, Some(true)),
    );
    state.set_panel_presence(
        &mach_cap,
        false,
        CaptureGuard::from_report(Some(true), None),
    );
    state.set_panel_presence(
        &mach_priv,
        false,
        CaptureGuard::from_report(None, Some(true)),
    );

    // 1. Decision path
    assert_eq!(state.handle_panel_frame(&panel_frame(REF, "p-cg")).await, 0);
    // 2. Attention Error path
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("err-cg", "error", "none", None))
            .await,
        0
    );
    // 3. Attention Finished path
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("fin-cg", "none", "reported", Some(5_000)))
            .await,
        0
    );
    // 4. GoalReport path
    let notice = ReportNotice {
        goal_id: "g-cg".into(),
        state: ferryx_hub::supervisor::RunState::Completed,
        title: "Goal done".into(),
    };
    assert_eq!(state.push_goal_report(&notice, Instant::now()).await, 0);
    assert!(mock.received().is_empty());
}

#[tokio::test]
async fn acknowledge_cancels_held_batch_and_dispatches_clear_sealed_push() {
    use crate::remote::push_seal::{decode_key_b64, unseal_with_ledger, SealedEnvelope, SeqLedger};

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    let token = "a".repeat(64);
    register(&state, &device, &token, FinishedMode::EveryTurn);

    let seal_key_b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    state
        .push
        .store
        .set_device_seal_key(&device, Some(seal_key_b64.to_string()))
        .unwrap();

    let t0 = Instant::now();
    // First decision goes out immediately as a sealed push.
    assert_eq!(state.push_decision("mac:s1", "p1", t0).await, 1);
    // Second decision within the 30s batch window is held.
    assert_eq!(
        state
            .push_decision("mac:s2", "p2", t0 + Duration::from_secs(2))
            .await,
        0
    );

    let sent = mock.flush_and_receive(&state).await;
    assert_eq!(sent.len(), 1);
    let alert_payload = &sent[0].payload;
    assert_eq!(alert_payload["aps"]["alert"]["title"], "Ferryx");
    assert_eq!(alert_payload["aps"]["alert"]["body"], "New notification");
    assert_eq!(alert_payload["aps"]["mutable-content"], 1);
    let alert_env: SealedEnvelope =
        serde_json::from_value(alert_payload["envelope"].clone()).unwrap();
    assert_eq!(alert_payload["aps"]["thread-id"], alert_env.structural_key);
    assert_eq!(alert_env.seq, 1);

    let master_key = decode_key_b64(seal_key_b64).unwrap();
    let expected_wire_skey = crate::remote::push_seal::opaque_structural_key(
        &master_key,
        &crate::remote::push_seal::structural_key("decision", "mac:s1", "decision"),
    );
    assert_eq!(alert_env.structural_key, expected_wire_skey);
    assert!(alert_env.structural_key.starts_with("sk:"));
    assert!(!alert_env.structural_key.contains("mac"));
    assert!(!alert_env.structural_key.contains("s1"));
    let mut ledger = SeqLedger::new();
    let pt = unseal_with_ledger(&master_key, &alert_env, &mut ledger).unwrap();
    let pt_json: serde_json::Value = serde_json::from_slice(&pt).unwrap();
    assert_eq!(pt_json["url"], "/?panel=decision&session=mac%3As1");
    assert_eq!(pt_json["loudness"], "timeSensitive");

    // Acknowledging mac:s2 cancels its held 30s batch entry.
    assert_eq!(
        state
            .handle_panel_frame(&serde_json::json!({
                "type": "panel.sessionRemoved",
                "sessionRef": "mac:s2"
            }))
            .await,
        0
    );
    assert_eq!(
        state.flush_decision_batch(t0 + DECISION_BATCH_WINDOW).await,
        0,
        "held decision for mac:s2 must be cancelled on ack"
    );

    // Resolving/acknowledging mac:s1 dispatches a silent kind: "clear" sealed push.
    assert_eq!(
        state
            .handle_panel_frame(&serde_json::json!({
                "type": "panel.decision",
                "sessionRef": "mac:s1",
                "decision": null
            }))
            .await,
        0
    );

    let clear_sent = mock.flush_and_receive(&state).await;
    assert_eq!(clear_sent.len(), 1, "clear withdrawal must be dispatched");
    let clear_payload = &clear_sent[0].payload;
    assert!(clear_payload["aps"].get("alert").is_none());
    assert!(clear_payload["aps"].get("sound").is_none());
    assert_eq!(clear_payload["aps"]["content-available"], 1);
    assert!(
        clear_payload["aps"].get("mutable-content").is_none(),
        "silent clear APNs payload must not set mutable-content"
    );
    assert_eq!(clear_payload["aps"]["thread-id"], alert_env.structural_key);

    let clear_env: SealedEnvelope =
        serde_json::from_value(clear_payload["envelope"].clone()).unwrap();
    assert_eq!(clear_env.kind, "clear");
    assert_eq!(clear_env.structural_key, alert_env.structural_key);
    assert_eq!(clear_env.seq, 2);
    let clear_pt = unseal_with_ledger(&master_key, &clear_env, &mut ledger).unwrap();
    assert_eq!(
        std::str::from_utf8(&clear_pt).unwrap(),
        r#"{"state":"clear"}"#
    );
}

#[test]
fn seal_seqs_persist_atomically_across_push_store_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    let key2 = "Hh0bGhkYFxUUExIREA8ODQwLCgoJCAcGBQQDAgEA_wA";

    let store = PushStore::load(Some(path.clone()));
    store
        .set_device_seal_key("dev-1", Some(key1.to_string()))
        .unwrap();
    assert_eq!(store.next_seal_seq("dev-1").unwrap(), 1);
    assert_eq!(store.next_seal_seq("dev-1").unwrap(), 2);
    drop(store);

    // Reloading must continue at seq=3, never reusing seq=1.
    let reloaded = PushStore::load(Some(path.clone()));
    assert_eq!(reloaded.next_seal_seq("dev-1").unwrap(), 3);

    // Re-registering the same seal key keeps the monotonic sequence floor.
    reloaded
        .set_device_seal_key("dev-1", Some(key1.to_string()))
        .unwrap();
    assert_eq!(reloaded.next_seal_seq("dev-1").unwrap(), 4);

    // Rotating to a different seal key resets the sequence counter to 1.
    reloaded
        .set_device_seal_key("dev-1", Some(key2.to_string()))
        .unwrap();
    assert_eq!(reloaded.next_seal_seq("dev-1").unwrap(), 1);

    let reloaded2 = PushStore::load(Some(path));
    assert_eq!(reloaded2.next_seal_seq("dev-1").unwrap(), 2);
}

#[test]
fn next_seal_seq_fails_closed_and_rolls_back_on_persist_error() {
    let dir = tempfile::tempdir().unwrap();
    let sub_dir = dir.path().join("store-dir");
    let path = sub_dir.join(PUSH_SUBSCRIPTIONS_FILE);
    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    let store = PushStore::load(Some(path.clone()));
    store
        .set_device_seal_key("dev-1", Some(key1.to_string()))
        .unwrap();
    assert_eq!(store.next_seal_seq("dev-1").unwrap(), 1);

    // Replace parent directory with a regular file so atomic persist fails (ENOTDIR even as root).
    let backup_dir = dir.path().join("store-dir-bak");
    std::fs::rename(&sub_dir, &backup_dir).unwrap();
    std::fs::write(&sub_dir, b"not-a-directory").unwrap();

    assert!(store.next_seal_seq("dev-1").is_err());

    // Restore directory and verify neither in-memory nor persisted seq skipped past 1.
    std::fs::remove_file(&sub_dir).unwrap();
    std::fs::rename(&backup_dir, &sub_dir).unwrap();
    assert_eq!(store.next_seal_seq("dev-1").unwrap(), 2);

    let reloaded = PushStore::load(Some(path));
    assert_eq!(reloaded.next_seal_seq("dev-1").unwrap(), 3);
}

#[test]
fn sealed_push_matches_contracts_notification_wire_vectors() {
    use crate::remote::apns::ApnsPayload;
    use crate::remote::push_seal::{
        decode_key_b64, seal_push_envelope_with_nonce, unseal_push_envelope,
    };
    use base64::Engine as _;

    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/notification-wire-vectors.json"
    ))
    .unwrap();
    let sealed = &vectors["sealedPush"];
    let master_key = decode_key_b64(sealed["masterKeyB64url"].as_str().unwrap()).unwrap();

    // Validate alert envelope generation against the vector nonce & plaintext.
    let alert_nonce_vec = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            sealed["alert"]["apns"]["envelope"]["nonce"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
    let alert_nonce: [u8; 12] = alert_nonce_vec.try_into().unwrap();
    let notif = AgentStateNotification {
        agent_id: "mac:sess-abc".into(),
        agent_name: "Claude".into(),
        worktree: Some("feature-x".into()),
        state: "decision".into(),
        title: "Decision needed".into(),
        body: "Claude in feature-x".into(),
        url: Some("/?panel=decision&session=mac%3Asess-abc".into()),
    };
    let pt = format_agent_push_payload_with_loudness(&notif, AlertLoudness::TimeSensitive).unwrap();
    assert_eq!(pt, sealed["alert"]["plaintext"].as_str().unwrap());

    let alert_skey = sealed["alert"]["apns"]["envelope"]["structural_key"]
        .as_str()
        .unwrap();
    let env = seal_push_envelope_with_nonce(
        &master_key,
        "dev-grant-01",
        "notif-0001",
        "decision",
        42,
        alert_skey,
        &alert_nonce,
        pt.as_bytes(),
    )
    .unwrap();
    let apns = ApnsPayload::sealed(env, AlertLoudness::TimeSensitive);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&apns.to_json().unwrap()).unwrap(),
        sealed["alert"]["apns"]
    );

    // Validate clear envelope generation against the vector nonce & plaintext.
    let clear_nonce_vec = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            sealed["clear"]["apns"]["envelope"]["nonce"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
    let clear_nonce: [u8; 12] = clear_nonce_vec.try_into().unwrap();
    let clear_skey = sealed["clear"]["apns"]["envelope"]["structural_key"]
        .as_str()
        .unwrap();
    let clear_env = seal_push_envelope_with_nonce(
        &master_key,
        "dev-grant-01",
        "notif-0002",
        "clear",
        43,
        clear_skey,
        &clear_nonce,
        sealed["clear"]["plaintext"].as_str().unwrap().as_bytes(),
    )
    .unwrap();
    let clear_apns = ApnsPayload::clear(clear_env.clone());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&clear_apns.to_json().unwrap()).unwrap(),
        sealed["clear"]["apns"]
    );
    assert_eq!(
        String::from_utf8(unseal_push_envelope(&master_key, &clear_env).unwrap()).unwrap(),
        sealed["clear"]["plaintext"].as_str().unwrap()
    );
}

#[tokio::test]
async fn push_apns_seal_key_preferences_and_panel_presence_http_routes() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);

    let code = state
        .auth_manager
        .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "iPhone")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn({
        let router = crate::remote::server::create_remote_router(Arc::clone(&state));
        async move { axum::serve(listener, router).await.unwrap() }
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. POST /api/v1/push/apns returns 200 OK { ok: true, grant } and accepts optional sealKeyB64.
    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    let res = http
        .post(format!("http://{addr}/api/v1/push/apns"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "token": "77".repeat(32),
            "sandbox": true,
            "phoneNeedsInput": true,
            "phoneFinishedMode": "everyTurn",
            "phoneErrorEnabled": true,
            "sealKeyB64": key1,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["grant"], device.id);
    assert_eq!(
        state.push.store.device_seal_key(&device.id).as_deref(),
        Some(key1)
    );

    // 2. POST /api/v1/push/seal-key rejects unauthenticated and invalid keys, and updates valid ones.
    let anon = http
        .post(format!("http://{addr}/api/v1/push/seal-key"))
        .json(&serde_json::json!({ "sealKeyB64": key1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);

    let bad = http
        .post(format!("http://{addr}/api/v1/push/seal-key"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "sealKeyB64": "short" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    let key2 = "Hh0bGhkYFxUUExIREA8ODQwLCgoJCAcGBQQDAgEA_wA";
    let rotated = http
        .post(format!("http://{addr}/api/v1/push/seal-key"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "sealKeyB64": key2 }))
        .send()
        .await
        .unwrap();
    assert_eq!(rotated.status(), StatusCode::OK);
    let rot_body: serde_json::Value = rotated.json().await.unwrap();
    assert_eq!(rot_body["ok"], true);
    assert_eq!(rot_body["grant"], device.id);
    assert_eq!(
        state.push.store.device_seal_key(&device.id).as_deref(),
        Some(key2)
    );

    // 3. POST /api/v1/push/preferences updates phoneErrorEnabled and phoneLoudness.
    let prefs_res = http
        .post(format!("http://{addr}/api/v1/push/preferences"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "phoneErrorEnabled": false,
            "phoneLoudness": {
                "decision": "active",
                "finished": "timeSensitive",
                "error": "passive"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(prefs_res.status(), StatusCode::NO_CONTENT);
    let sub = &state.push.store.apns_for_device(&device.id)[0];
    assert!(!sub.error_enabled);
    assert_eq!(sub.loudness.decision, Some(AlertLoudness::Active));
    assert_eq!(sub.loudness.finished, Some(AlertLoudness::TimeSensitive));
    assert_eq!(sub.loudness.error, Some(AlertLoudness::Passive));

    // Error alert is suppressed when phoneErrorEnabled == false.
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("err-off", "error", "none", None))
            .await,
        0
    );

    // Finished alert uses the overridden timeSensitive loudness.
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("fin-loud", "none", "reported", Some(1_000)))
            .await,
        1
    );
    let received = mock.flush_and_receive(&state).await;
    assert_eq!(received.len(), 1);
    assert_eq!(
        received[0].payload["aps"]["interruption-level"],
        "time-sensitive"
    );

    // 4. POST /api/v1/push/panel-presence with privacySilence suppresses subsequent pushes.
    let presence_res = http
        .post(format!("http://{addr}/api/v1/push/panel-presence"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "visible": false,
            "privacySilence": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(presence_res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("fin-silenced", "none", "reported", Some(1_000)))
            .await,
        0
    );
    assert!(mock.received().is_empty());

    server.abort();
}

#[tokio::test]
async fn bare_session_id_acknowledge_cancels_held_decision_gate_entry() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    register(&state, &device, &"a".repeat(64), FinishedMode::EveryTurn);

    let t0 = Instant::now();
    assert_eq!(state.push_decision("local:s1", "p1", t0).await, 1);
    assert_eq!(
        state
            .push_decision("local:s2", "p2", t0 + Duration::from_secs(2))
            .await,
        0
    );

    // Acknowledge with bare local session ID (without "local:" host prefix).
    state.acknowledge_push("s2").await;

    assert_eq!(
        state
            .flush_decision_batch(t0 + Duration::from_secs(35))
            .await,
        0
    );
    assert_eq!(mock.flush_and_receive(&state).await.len(), 1);

    // Subsequent decision prompt on local:s2 after the batch window must still deliver.
    assert_eq!(
        state
            .push_decision("local:s2", "p3", t0 + Duration::from_secs(40))
            .await,
        1
    );
    assert_eq!(mock.flush_and_receive(&state).await.len(), 1);
}

#[cfg(feature = "hub")]
#[tokio::test]
async fn delivered_structural_keys_stay_bounded_at_capacity() {
    use ferryx_hub::supervisor::goal_report::ReportNotice;

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_machine_device(&state);
    register(&state, &device, &"b".repeat(64), FinishedMode::EveryTurn);

    let t0 = Instant::now();
    for idx in 0..4200usize {
        let notice = ReportNotice {
            goal_id: format!("goal-{idx}"),
            state: ferryx_hub::supervisor::RunState::Completed,
            title: "Done".into(),
        };
        assert_eq!(state.push_goal_report(&notice, t0).await, 1);
    }

    let (delivered_len, session_map_len) = state.push_actor.tracked_structural_key_counts().await;
    assert_eq!(delivered_len, 4096);
    assert!(
        session_map_len <= 4096,
        "session map exceeded capacity: {session_map_len}"
    );
}

#[tokio::test]
async fn intervening_foreground_visit_during_hold_suppresses_alert_batch_flush() {
    use crate::notification::capture_guard::CaptureGuard;
    use ferryx_hub_proto::supervisor::push_policy::{AlertKind, AttentionEdge};
    use ferryx_notify::arbitrator::{MobileDeliveryDecision, SuppressReason};

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    let token = "c".repeat(64);
    register(&state, &device, &token, FinishedMode::EveryTurn);

    let t0 = Instant::now();
    let edge1 = AttentionEdge {
        episode_id: "ep-fg-1".into(),
        session_ref: "mac:s1".into(),
        kind: AlertKind::Finished,
        turn_duration_ms: Some(1_000),
    };
    assert_eq!(state.push_attention(&edge1, t0).await, 1);

    let edge2 = AttentionEdge {
        episode_id: "ep-fg-2".into(),
        session_ref: "mac:s2".into(),
        kind: AlertKind::Finished,
        turn_duration_ms: Some(1_000),
    };
    assert_eq!(
        state
            .push_attention(&edge2, t0 + Duration::from_secs(2))
            .await,
        0
    );

    // Phone briefly visits foreground while ep-fg-2 is held in the 30s batch window, then backgrounds.
    state.set_panel_presence(&device, true, CaptureGuard::default());
    state.set_panel_presence(&device, false, CaptureGuard::default());

    assert_eq!(
        state
            .flush_alert_batch(&format!("apns:{token}"), t0 + Duration::from_secs(35))
            .await,
        0
    );
    assert_eq!(mock.flush_and_receive(&state).await.len(), 1);
    assert_eq!(
        state.push_actor.last_decision("ep-fg-2", &device).await,
        Some(MobileDeliveryDecision::Suppress {
            reason: SuppressReason::DeviceForeground,
        })
    );

    // Because foreground visit claimed ep-fg-2, a duplicate edge after window must remain suppressed.
    assert_eq!(
        state
            .push_attention(&edge2, t0 + Duration::from_secs(70))
            .await,
        0
    );
    assert_eq!(
        state.push_actor.last_decision("ep-fg-2", &device).await,
        Some(MobileDeliveryDecision::Suppress {
            reason: SuppressReason::AlreadyClaimed,
        })
    );
    assert!(mock.received().is_empty());
}

#[tokio::test]
async fn push_test_dispatches_multiple_tokens_sequentially_with_monotonic_seal_seqs() {
    use crate::remote::push_seal::{decode_key_b64, unseal_with_ledger, SealedEnvelope, SeqLedger};

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);

    let code = state
        .auth_manager
        .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "iPhone")
        .unwrap();

    let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    state
        .push
        .store
        .set_device_seal_key(&device.id, Some(key.to_string()))
        .unwrap();
    register(
        &state,
        &device.id,
        &"88".repeat(32),
        FinishedMode::EveryTurn,
    );
    // Token rotation replaces the stale token so only one active token exists per device.
    let active_token = "99".repeat(32);
    register(&state, &device.id, &active_token, FinishedMode::EveryTurn);
    let active_subs = state.push.store.apns_for_device(&device.id);
    assert_eq!(active_subs.len(), 1);
    assert_eq!(active_subs[0].token, active_token);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn({
        let router = crate::remote::server::create_remote_router(Arc::clone(&state));
        async move { axum::serve(listener, router).await.unwrap() }
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    for _ in 0..2 {
        let res = http
            .post(format!("http://{addr}/api/v1/push/test"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(body["sent"], 1);
        assert_eq!(body["delivered"], 1);
    }

    let received = mock.received();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].token, active_token);
    assert_eq!(received[1].token, active_token);
    let env1: SealedEnvelope =
        serde_json::from_value(received[0].payload["envelope"].clone()).unwrap();
    let env2: SealedEnvelope =
        serde_json::from_value(received[1].payload["envelope"].clone()).unwrap();
    assert_eq!(env1.seq, 1);
    assert_eq!(env2.seq, 2);
    assert!(env1.structural_key.starts_with("sk:"));

    let master_key = decode_key_b64(key).unwrap();
    let mut ledger = SeqLedger::new();
    assert!(unseal_with_ledger(&master_key, &env1, &mut ledger).is_ok());
    assert!(unseal_with_ledger(&master_key, &env2, &mut ledger).is_ok());

    server.abort();
}

#[tokio::test]
async fn batched_decision_flushes_do_not_collide_across_repeated_batches() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    subscribed_phone(&state, &mock);

    let t0 = Instant::now();
    assert_eq!(state.push_decision("mac:s1", "p1", t0).await, 1);
    assert_eq!(
        state
            .push_decision("mac:s2", "p1", t0 + Duration::from_secs(1))
            .await,
        0
    );
    assert_eq!(
        state
            .push_decision("mac:s3", "p1", t0 + Duration::from_secs(2))
            .await,
        0
    );
    assert_eq!(
        state.flush_decision_batch(t0 + DECISION_BATCH_WINDOW).await,
        1
    );
    let first_window = mock.flush_and_receive(&state).await;
    assert_eq!(first_window.len(), 2);
    assert_eq!(
        first_window[1].payload["aps"]["alert"]["body"],
        "2 sessions need a decision"
    );

    // Re-arm all three sessions and batch the exact same pair ("mac:s2,mac:s3") in a second window.
    for session_ref in ["mac:s1", "mac:s2", "mac:s3"] {
        state.decision_gate.resolved(session_ref);
    }
    let t1 = t0 + DECISION_BATCH_WINDOW * 2;
    assert_eq!(state.push_decision("mac:s1", "p2", t1).await, 1);
    assert_eq!(
        state
            .push_decision("mac:s2", "p2", t1 + Duration::from_secs(1))
            .await,
        0
    );
    assert_eq!(
        state
            .push_decision("mac:s3", "p2", t1 + Duration::from_secs(2))
            .await,
        0
    );
    assert_eq!(
        state.flush_decision_batch(t1 + DECISION_BATCH_WINDOW).await,
        1,
        "a later batch containing the same session refs must not collide on episode_id"
    );
    let second_window = mock.flush_and_receive(&state).await;
    assert_eq!(second_window.len(), 2);
    assert_eq!(
        second_window[1].payload["aps"]["alert"]["body"],
        "2 sessions need a decision"
    );
}

#[cfg(feature = "hub")]
#[tokio::test]
async fn repeated_goal_report_transitions_do_not_collide_and_respect_needs_input_and_desktop_privacy(
) {
    use ferryx_hub::supervisor::goal_report::ReportNotice;

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_machine_device(&state);
    register(&state, &device, &"a".repeat(64), FinishedMode::Off);

    let awaiting = ReportNotice {
        goal_id: "g-repeat".into(),
        state: ferryx_hub::supervisor::RunState::AwaitingOwner,
        title: "Need owner input".into(),
    };
    let degraded = ReportNotice {
        goal_id: "g-repeat".into(),
        state: ferryx_hub::supervisor::RunState::Degraded,
        title: "Goal degraded".into(),
    };
    let t0 = Instant::now();
    assert_eq!(state.push_goal_report(&awaiting, t0).await, 1);
    assert_eq!(
        state.push_goal_report(&awaiting, t0).await,
        1,
        "repeated AwaitingOwner transition must not collide on episode_id"
    );
    assert_eq!(state.push_goal_report(&degraded, t0).await, 1);
    assert_eq!(
        state.push_goal_report(&degraded, t0).await,
        1,
        "repeated Degraded transition must not collide on episode_id"
    );
    assert_eq!(mock.flush_and_receive(&state).await.len(), 4);

    // Authoritative desktop privacy_silence suppresses mobile pushes even when unfocused.
    state.update_desktop_presence(crate::daemon::protocol::DesktopPresenceUpdate {
        any_focused: false,
        active_recently: false,
        observed_session: None,
        windows: ferryx_notify::DesktopPresenceMap::new(),
        privacy_silence: true,
    });
    assert_eq!(state.push_goal_report(&awaiting, Instant::now()).await, 0);
    assert!(mock.flush_and_receive(&state).await.is_empty());

    // Clear desktop privacy_silence, then disable phone_needs_input: GoalReport must be gated off.
    state.update_desktop_presence(crate::daemon::protocol::DesktopPresenceUpdate {
        any_focused: false,
        active_recently: false,
        observed_session: None,
        windows: ferryx_notify::DesktopPresenceMap::new(),
        privacy_silence: false,
    });
    state
        .push
        .store
        .set_preferences(
            &device,
            &PushPreferences {
                phone_needs_input: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        state.push_goal_report(&awaiting, Instant::now()).await,
        0,
        "GoalReport must respect needs_input == false"
    );
    assert!(mock.flush_and_receive(&state).await.is_empty());
}

#[test]
fn revoke_and_retain_prune_seal_keys_and_seal_seqs_and_roll_back_on_persist_error() {
    let dir = tempfile::tempdir().unwrap();
    let sub_dir = dir.path().join("store-dir");
    let path = sub_dir.join(PUSH_SUBSCRIPTIONS_FILE);
    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    let key2 = "Hh0bGhkYFxUUExIREA8ODQwLCgoJCAcGBQQDAgEA_wA";

    let store = PushStore::load(Some(path.clone()));
    store
        .subscribe_apns("dev-1", &"11".repeat(32), ApnsEnvironment::Sandbox, true)
        .unwrap();
    store
        .subscribe_apns("dev-2", &"22".repeat(32), ApnsEnvironment::Sandbox, true)
        .unwrap();
    store
        .subscribe_apns("dev-3", &"33".repeat(32), ApnsEnvironment::Sandbox, true)
        .unwrap();
    for (dev, key) in [
        ("dev-1", key1),
        ("dev-2", key2),
        ("dev-3", key1),
        ("dev-orphan", key2),
    ] {
        store
            .set_device_seal_key(dev, Some(key.to_string()))
            .unwrap();
        assert_eq!(store.next_seal_seq(dev).unwrap(), 1);
        assert_eq!(store.next_seal_seq(dev).unwrap(), 2);
    }

    // Revoking dev-1 removes its APNs token, seal key, and seal seq on disk without touching others.
    store.revoke_apns_device("dev-1").unwrap();
    assert!(store.apns_for_device("dev-1").is_empty());
    assert!(store.device_seal_key("dev-1").is_none());
    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(persisted["seal_keys"].get("dev-1").is_none());
    assert!(persisted["seal_seqs"].get("dev-1").is_none());
    assert_eq!(persisted["seal_seqs"]["dev-2"], 2);
    assert_eq!(persisted["seal_seqs"]["dev-3"], 2);

    // Retaining only dev-3 prunes both dev-2 (with token) and dev-orphan (seal-only, no token).
    store
        .retain_apns_devices(|device_id| device_id == "dev-3")
        .unwrap();
    assert_eq!(store.list_apns().len(), 1);
    assert_eq!(store.list_apns()[0].device_id, "dev-3");
    assert!(store.device_seal_key("dev-2").is_none());
    assert!(store.device_seal_key("dev-orphan").is_none());
    assert_eq!(store.device_seal_key("dev-3").as_deref(), Some(key1));
    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(persisted["seal_keys"].get("dev-2").is_none());
    assert!(persisted["seal_keys"].get("dev-orphan").is_none());
    assert!(persisted["seal_seqs"].get("dev-2").is_none());
    assert!(persisted["seal_seqs"].get("dev-orphan").is_none());
    assert_eq!(persisted["seal_seqs"]["dev-3"], 2);

    // Persisting failure rolls back apns, seal_keys, and seal_seqs atomically.
    let backup_dir = dir.path().join("store-dir-bak");
    std::fs::rename(&sub_dir, &backup_dir).unwrap();
    std::fs::write(&sub_dir, b"not-a-directory").unwrap();

    assert!(store.revoke_apns_device("dev-3").is_err());
    assert_eq!(store.apns_for_device("dev-3").len(), 1);
    assert_eq!(store.device_seal_key("dev-3").as_deref(), Some(key1));

    assert!(store.retain_apns_devices(|_| false).is_err());
    assert_eq!(store.apns_for_device("dev-3").len(), 1);
    assert_eq!(store.device_seal_key("dev-3").as_deref(), Some(key1));

    std::fs::remove_file(&sub_dir).unwrap();
    std::fs::rename(&backup_dir, &sub_dir).unwrap();
    // Sequence was not cleared by either failed prune, so next seq continues at 3.
    assert_eq!(store.next_seal_seq("dev-3").unwrap(), 3);
}

#[test]
fn phone_loudness_explicit_null_resets_override_while_absent_keys_preserve() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let store = PushStore::load(Some(path.clone()));
    let token = "ab".repeat(32);
    store
        .subscribe_apns("d1", &token, ApnsEnvironment::Sandbox, true)
        .unwrap();

    let set_all: PushPreferences = serde_json::from_value(serde_json::json!({
        "phoneLoudness": {
            "decision": "active",
            "finished": "timeSensitive",
            "error": "passive"
        }
    }))
    .unwrap();
    assert_eq!(store.set_preferences("d1", &set_all).unwrap(), 1);
    let sub = &store.apns_for_device("d1")[0];
    assert_eq!(sub.loudness.decision, Some(AlertLoudness::Active));
    assert_eq!(sub.loudness.finished, Some(AlertLoudness::TimeSensitive));
    assert_eq!(sub.loudness.error, Some(AlertLoudness::Passive));

    // Explicit `null` clears `decision` back to default; absent `finished` is preserved;
    // explicit `"active"` updates `error`.
    let patch: PushPreferences = serde_json::from_value(serde_json::json!({
        "phoneLoudness": {
            "decision": null,
            "error": "active"
        }
    }))
    .unwrap();
    assert_eq!(store.set_preferences("d1", &patch).unwrap(), 1);

    let reloaded = PushStore::load(Some(path));
    let sub = &reloaded.apns_for_device("d1")[0];
    assert_eq!(sub.loudness.decision, None);
    assert_eq!(
        sub.loudness.resolve(PushKind::Decision),
        AlertLoudness::TimeSensitive
    );
    assert_eq!(sub.loudness.finished, Some(AlertLoudness::TimeSensitive));
    assert_eq!(sub.loudness.error, Some(AlertLoudness::Active));

    // Subscribe request payload also supports explicit `null` reset.
    let sub_req: PushApnsSubscribeRequest = serde_json::from_value(serde_json::json!({
        "token": token,
        "phoneLoudness": { "finished": null }
    }))
    .unwrap();
    assert_eq!(
        reloaded
            .set_preferences(
                "d1",
                &PushPreferences {
                    phone_loudness: sub_req.phone_loudness,
                    ..Default::default()
                },
            )
            .unwrap(),
        1
    );
    assert_eq!(reloaded.apns_for_device("d1")[0].loudness.finished, None);
}

#[tokio::test]
async fn acknowledge_session_does_not_block_when_apns_is_slow_and_preserves_fifo_seal_order() {
    use crate::remote::push_seal::{decode_key_b64, unseal_with_ledger, SealedEnvelope, SeqLedger};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let (tx, mut rx) = mpsc::unbounded_channel::<serde_json::Value>();
    let first_in_flight = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let call_count = Arc::new(AtomicUsize::new(0));

    let app = Router::new().route(
        "/3/device/{token}",
        post({
            let tx = tx.clone();
            let first_in_flight = Arc::clone(&first_in_flight);
            let release_first = Arc::clone(&release_first);
            let call_count = Arc::clone(&call_count);
            move |axum::Json(payload): axum::Json<serde_json::Value>| {
                let tx = tx.clone();
                let first_in_flight = Arc::clone(&first_in_flight);
                let release_first = Arc::clone(&release_first);
                let call_count = Arc::clone(&call_count);
                async move {
                    let idx = call_count.fetch_add(1, Ordering::SeqCst);
                    if idx == 0 {
                        first_in_flight.notify_one();
                        release_first.notified().await;
                    }
                    let _ = tx.send(payload);
                    StatusCode::OK
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let credentials =
        crate::remote::apns::ApnsCredentials::for_test(test_key_pem(), "HLC2K69Y8G", "5DUM8WPB4C");
    let sender = crate::remote::apns::ApnsSender::for_test(
        credentials,
        "com.ferryx.mobile".to_string(),
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap(),
        format!("http://{addr}"),
    );
    state.push.install_apns_for_test(Arc::new(sender));

    let device = paired_device(&state);
    let token = "aa".repeat(32);
    register(&state, &device, &token, FinishedMode::EveryTurn);
    let seal_key_b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    state
        .push
        .store
        .set_device_seal_key(&device, Some(seal_key_b64.to_string()))
        .unwrap();

    // Enqueue decision push (returns immediately without waiting for slow APNs HTTP).
    let enqueued = tokio::time::timeout(
        Duration::from_secs(2),
        state.push_decision("mac:s-slow", "p1", Instant::now()),
    )
    .await
    .expect("push_decision must not block on slow APNs HTTP");
    assert_eq!(enqueued, 1);

    // Wait until the device's per-device HTTP worker is actively blocked inside the first POST.
    tokio::time::timeout(Duration::from_secs(2), first_in_flight.notified())
        .await
        .expect("first APNs POST started");

    // AcknowledgeSession must return immediately without stalling behind the slow APNs POST.
    let cleared =
        tokio::time::timeout(Duration::from_secs(2), state.acknowledge_push("mac:s-slow"))
            .await
            .expect("AcknowledgeSession must not block while APNs HTTP is stalled");
    assert_eq!(cleared, 1);
    assert!(
        rx.try_recv().is_err(),
        "clear push must wait behind alert in the device's FIFO queue"
    );

    // Release the stalled first POST; both payloads must arrive in strict FIFO seal_seq order.
    release_first.notify_one();
    state.push_actor.flush_outbound_for_test().await;

    let first = rx.try_recv().expect("alert payload received");
    let second = rx.try_recv().expect("clear payload received");
    assert!(rx.try_recv().is_err());

    let env1: SealedEnvelope = serde_json::from_value(first["envelope"].clone()).unwrap();
    let env2: SealedEnvelope = serde_json::from_value(second["envelope"].clone()).unwrap();
    assert_eq!(env1.kind, "decision");
    assert_eq!(env1.seq, 1);
    assert_eq!(env2.kind, "clear");
    assert_eq!(env2.seq, 2);
    assert_eq!(env2.structural_key, env1.structural_key);
    assert!(env1.structural_key.starts_with("sk:"));

    let master_key = decode_key_b64(seal_key_b64).unwrap();
    let mut ledger = SeqLedger::new();
    assert!(unseal_with_ledger(&master_key, &env1, &mut ledger).is_ok());
    assert!(unseal_with_ledger(&master_key, &env2, &mut ledger).is_ok());

    server.abort();
}

#[tokio::test]
async fn unsubscribe_then_resubscribe_with_same_seal_key_preserves_monotonic_seal_seqs() {
    use crate::remote::push_seal::{decode_key_b64, unseal_with_ledger, SealedEnvelope, SeqLedger};

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);

    let code = state
        .auth_manager
        .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "iPhone")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn({
        let router = crate::remote::server::create_remote_router(Arc::clone(&state));
        async move { axum::serve(listener, router).await.unwrap() }
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    let key2 = "Hh0bGhkYFxUUExIREA8ODQwLCgoJCAcGBQQDAgEA_wA";
    let apns_tok1 = "a1".repeat(32);
    let apns_tok2 = "a2".repeat(32);

    // 1. Subscribe with key1 and receive push seq=1.
    let t0 = Instant::now();
    let res = http
        .post(format!("http://{addr}/api/v1/push/apns"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "token": apns_tok1,
            "sandbox": true,
            "phoneNeedsInput": true,
            "sealKeyB64": key1,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(state.push_decision("mac:off-on-1", "p1", t0).await, 1);
    let sent1 = mock.flush_and_receive(&state).await;
    assert_eq!(sent1.len(), 1);
    let env1: SealedEnvelope =
        serde_json::from_value(sent1[0].payload["envelope"].clone()).unwrap();
    assert_eq!(env1.seq, 1);
    let master1 = decode_key_b64(key1).unwrap();
    let mut ledger = SeqLedger::new();
    assert!(unseal_with_ledger(&master1, &env1, &mut ledger).is_ok());

    // 2. Toggle alerts OFF (POST /api/v1/push/apns/unsubscribe): token removed, seal_seqs kept.
    let unsub = http
        .post(format!("http://{addr}/api/v1/push/apns/unsubscribe"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(unsub.status(), StatusCode::NO_CONTENT);
    assert!(state.push.store.apns_for_device(&device.id).is_empty());

    // 3. Toggle alerts ON with the SAME seal key: seq MUST continue at 2 (never collide with SeqLedger).
    let resub = http
        .post(format!("http://{addr}/api/v1/push/apns"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "token": apns_tok2,
            "sandbox": true,
            "phoneNeedsInput": true,
            "sealKeyB64": key1,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resub.status(), StatusCode::OK);
    assert_eq!(
        state
            .push_decision(
                "mac:off-on-2",
                "p2",
                t0 + DECISION_BATCH_WINDOW + Duration::from_secs(1)
            )
            .await,
        1
    );
    let sent2 = mock.flush_and_receive(&state).await;
    assert_eq!(sent2.len(), 1);
    let env2: SealedEnvelope =
        serde_json::from_value(sent2[0].payload["envelope"].clone()).unwrap();
    assert_eq!(env2.seq, 2, "OFF->ON with same key must keep monotonic seq");
    assert!(
        unseal_with_ledger(&master1, &env2, &mut ledger).is_ok(),
        "mobile SeqLedger must accept post-resubscribe envelope"
    );

    // 4. Rotating to a DIFFERENT seal key resets seal_seqs back to 1.
    let rotate = http
        .post(format!("http://{addr}/api/v1/push/apns"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "token": apns_tok2,
            "sandbox": true,
            "phoneNeedsInput": true,
            "sealKeyB64": key2,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rotate.status(), StatusCode::OK);
    assert_eq!(state.push.store.next_seal_seq(&device.id).unwrap(), 1);

    server.abort();
}

#[test]
fn token_rotation_keeps_single_active_token_preserves_prefs_and_rolls_back_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let sub_dir = dir.path().join("store-dir");
    let path = sub_dir.join(PUSH_SUBSCRIPTIONS_FILE);
    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    let key2 = "Hh0bGhkYFxUUExIREA8ODQwLCgoJCAcGBQQDAgEA_wA";
    let tok1 = "11".repeat(32);
    let tok2 = "22".repeat(32);
    let tok3 = "33".repeat(32);

    let store = PushStore::load(Some(path.clone()));
    store
        .subscribe_apns_with_options(
            "d1",
            &tok1,
            ApnsEnvironment::Sandbox,
            true,
            Some(&PushPreferences {
                phone_needs_input: Some(true),
                phone_finished_mode: Some(FinishedMode::EveryTurn),
                phone_error_enabled: Some(false),
                phone_loudness: Some(
                    LoudnessOverrides {
                        finished: Some(AlertLoudness::Active),
                        ..Default::default()
                    }
                    .into(),
                ),
            }),
            Some(Some(key1.to_string())),
        )
        .unwrap();
    assert_eq!(store.next_seal_seq("d1").unwrap(), 1);

    // Rotating token replaces tok1 with tok2 and preserves existing prefs/loudness.
    store
        .subscribe_apns("d1", &tok2, ApnsEnvironment::Production, true)
        .unwrap();
    let subs = store.apns_for_device("d1");
    assert_eq!(subs.len(), 1, "only one active APNs token per device");
    assert_eq!(subs[0].token, tok2);
    assert_eq!(subs[0].environment, ApnsEnvironment::Production);
    assert_eq!(subs[0].finished_mode, FinishedMode::EveryTurn);
    assert!(!subs[0].error_enabled);
    assert_eq!(subs[0].loudness.finished, Some(AlertLoudness::Active));

    // Persist failure rolls back token, prefs, seal_keys, and seal_seqs atomically.
    let backup_dir = dir.path().join("store-dir-bak");
    std::fs::rename(&sub_dir, &backup_dir).unwrap();
    std::fs::write(&sub_dir, b"not-a-directory").unwrap();

    assert!(store
        .subscribe_apns_with_options(
            "d1",
            &tok3,
            ApnsEnvironment::Sandbox,
            false,
            Some(&PushPreferences {
                phone_finished_mode: Some(FinishedMode::Off),
                ..Default::default()
            }),
            Some(Some(key2.to_string())),
        )
        .is_err());

    let after_fail = store.apns_for_device("d1");
    assert_eq!(after_fail.len(), 1);
    assert_eq!(after_fail[0].token, tok2);
    assert_eq!(after_fail[0].finished_mode, FinishedMode::EveryTurn);
    assert_eq!(store.device_seal_key("d1").as_deref(), Some(key1));

    std::fs::remove_file(&sub_dir).unwrap();
    std::fs::rename(&backup_dir, &sub_dir).unwrap();
    assert_eq!(
        store.next_seal_seq("d1").unwrap(),
        2,
        "failed atomic subscribe must not reset seal_seqs"
    );
}

#[test]
fn desktop_privacy_silence_survives_set_window_focus_and_remove_window_recomputes_active_recently()
{
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());

    let mut windows = ferryx_notify::DesktopPresenceMap::new();
    windows.set_focus("win-stale", true, 100);
    windows.set_focus("win-active", true, 100_000);
    state.update_desktop_presence(crate::daemon::protocol::DesktopPresenceUpdate {
        any_focused: true,
        active_recently: true,
        observed_session: None,
        windows,
        privacy_silence: true,
    });

    // Removing the only recently active window must recompute active_recently to false while
    // keeping win-stale focused and privacy_silence intact.
    state.remove_desktop_window("win-active");
    let after_remove = state.desktop_presence_summary(Instant::now());
    assert!(after_remove.any_focused);
    assert!(
        !after_remove.active_recently,
        "remove_window must recompute active_recently when only an away window remains"
    );
    assert!(after_remove.privacy_silence);

    // Legacy set_window_focus / set_desktop_window_focused must NEVER wipe privacy_silence.
    state.set_desktop_window_focus("win-stale", false);
    let after_blur = state.desktop_presence_summary(Instant::now());
    assert!(!after_blur.any_focused);
    assert!(!after_blur.active_recently);
    assert!(
        after_blur.privacy_silence,
        "set_window_focus must preserve privacy_silence"
    );

    state.set_desktop_window_focused(true);
    let after_legacy_focus = state.desktop_presence_summary(Instant::now());
    assert!(after_legacy_focus.any_focused);
    assert!(after_legacy_focus.active_recently);
    assert!(
        after_legacy_focus.privacy_silence,
        "RemoteSetWindowFocused must preserve privacy_silence"
    );
}

#[tokio::test]
async fn mirror_device_blocked_from_goal_report_and_chat_reply_while_machine_receives() {
    use ferryx_hub_proto::supervisor::push_policy::ChatReplyPush;

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);

    let mirror = paired_device(&state);
    let machine = paired_machine_device(&state);
    let mirror_token = "a".repeat(64);
    let machine_token = "b".repeat(64);
    register(&state, &mirror, &mirror_token, FinishedMode::EveryTurn);
    register(&state, &machine, &machine_token, FinishedMode::EveryTurn);

    let reply = ChatReplyPush {
        thread_id: "thr-scope-test".into(),
        title: "Supervisor replied",
        body: "Open Ferryx to read the reply.",
        url: "/?panel=chat&thread=thr-scope-test".into(),
        turn: Duration::from_secs(5),
    };
    assert_eq!(
        state
            .push_actor
            .dispatch_chat_reply(&state, &reply, Instant::now())
            .await,
        1
    );
    let chat_sends = mock.flush_and_receive(&state).await;
    assert_eq!(chat_sends.len(), 1);
    assert_eq!(
        chat_sends[0].token, machine_token,
        "only Machine device may receive ChatReply push"
    );

    #[cfg(feature = "hub")]
    {
        use ferryx_hub::supervisor::goal_report::ReportNotice;
        let notice = ReportNotice {
            goal_id: "g-scope-test".into(),
            state: ferryx_hub::supervisor::RunState::Completed,
            title: "Goal done".into(),
        };
        assert_eq!(state.push_goal_report(&notice, Instant::now()).await, 1);
        let goal_sends = mock.flush_and_receive(&state).await;
        assert_eq!(goal_sends.len(), 1);
        assert_eq!(
            goal_sends[0].token, machine_token,
            "only Machine device may receive GoalReport push"
        );
    }
}

#[tokio::test]
async fn cross_host_ack_does_not_clear_other_host_and_grouped_batch_clears_only_when_empty() {
    use crate::remote::push_seal::SealedEnvelope;

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    let device = paired_device(&state);
    register(&state, &device, &"c".repeat(64), FinishedMode::EveryTurn);
    let seal_key_b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    state
        .push
        .store
        .set_device_seal_key(&device, Some(seal_key_b64.to_string()))
        .unwrap();

    // 1. Cross-host isolation: acknowledging hostB:sess-1 must NEVER clear hostA:sess-1.
    let t0 = Instant::now();
    assert_eq!(state.push_decision("hostA:sess-1", "p1", t0).await, 1);
    let sent_a = mock.flush_and_receive(&state).await;
    assert_eq!(sent_a.len(), 1);
    let env_a: SealedEnvelope =
        serde_json::from_value(sent_a[0].payload["envelope"].clone()).unwrap();

    assert_eq!(state.acknowledge_push("hostB:sess-1").await, 0);
    assert_eq!(state.acknowledge_push("sess-1").await, 0);
    assert!(
        mock.flush_and_receive(&state).await.is_empty(),
        "foreign host or bare local ack must never clear hostA:sess-1"
    );

    assert_eq!(state.acknowledge_push("hostA:sess-1").await, 1);
    let clear_a = mock.flush_and_receive(&state).await;
    assert_eq!(clear_a.len(), 1);
    let clear_a_env: SealedEnvelope =
        serde_json::from_value(clear_a[0].payload["envelope"].clone()).unwrap();
    assert_eq!(clear_a_env.kind, "clear");
    assert_eq!(clear_a_env.structural_key, env_a.structural_key);

    // 2. Grouped batch: acking mac:s1 from ["mac:s1", "mac:s2"] leaves mac:s2 intact;
    //    acking mac:s2 then emits kind: "clear".
    let t1 = t0 + DECISION_BATCH_WINDOW + Duration::from_secs(1);
    assert_eq!(state.push_decision("mac:s0", "p0", t1).await, 1);
    assert_eq!(
        state
            .push_decision("mac:s1", "p1", t1 + Duration::from_secs(1))
            .await,
        0
    );
    assert_eq!(
        state
            .push_decision("mac:s2", "p2", t1 + Duration::from_secs(2))
            .await,
        0
    );
    assert_eq!(
        state.flush_decision_batch(t1 + DECISION_BATCH_WINDOW).await,
        1
    );
    let batch_sends = mock.flush_and_receive(&state).await;
    assert_eq!(batch_sends.len(), 2);
    let grouped_env: SealedEnvelope =
        serde_json::from_value(batch_sends[1].payload["envelope"].clone()).unwrap();

    // Acking only mac:s1 must NOT clear the grouped notification while mac:s2 is still active.
    assert_eq!(state.acknowledge_push("mac:s1").await, 0);
    assert!(
        mock.flush_and_receive(&state).await.is_empty(),
        "partial ack of grouped batch must leave remaining session's alert intact"
    );

    // Acking mac:s2 empties the grouped batch and dispatches kind: "clear".
    assert_eq!(state.acknowledge_push("mac:s2").await, 1);
    let clear_group = mock.flush_and_receive(&state).await;
    assert_eq!(clear_group.len(), 1);
    let clear_group_env: SealedEnvelope =
        serde_json::from_value(clear_group[0].payload["envelope"].clone()).unwrap();
    assert_eq!(clear_group_env.kind, "clear");
    assert_eq!(clear_group_env.structural_key, grouped_env.structural_key);
}

#[tokio::test]
async fn long_turns_mode_fires_at_60s_and_suppresses_below_60s() {
    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let mut mock = MockApns::start(StatusCode::OK, None).await;
    mock.install(&state);
    register(
        &state,
        &paired_device(&state),
        &"d".repeat(64),
        FinishedMode::LongTurns,
    );

    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("done:short", "none", "reported", Some(59_999)))
            .await,
        0
    );
    assert!(mock.flush_and_receive(&state).await.is_empty());

    assert_eq!(
        state
            .handle_panel_frame(&edge_frame("done:long", "none", "reported", Some(60_000)))
            .await,
        1
    );
    let sent = mock.flush_and_receive(&state).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].payload["aps"]["alert"]["title"], "Turn finished");
}

#[tokio::test]
async fn push_test_route_uses_push_actor_fifo_queue_with_monotonic_seal_seqs() {
    use crate::remote::push_seal::{decode_key_b64, unseal_with_ledger, SealedEnvelope, SeqLedger};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let dir = tempfile::tempdir().unwrap();
    let state = gateway(dir.path());
    let (tx, mut rx) = mpsc::unbounded_channel::<serde_json::Value>();
    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));

    let apns_app = Router::new().route(
        "/3/device/{token}",
        post({
            let tx = tx.clone();
            let first_started = Arc::clone(&first_started);
            let release_first = Arc::clone(&release_first);
            let calls = Arc::clone(&calls);
            move |axum::Json(payload): axum::Json<serde_json::Value>| {
                let tx = tx.clone();
                let first_started = Arc::clone(&first_started);
                let release_first = Arc::clone(&release_first);
                let calls = Arc::clone(&calls);
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        first_started.notify_one();
                        release_first.notified().await;
                    }
                    let _ = tx.send(payload);
                    StatusCode::OK
                }
            }
        }),
    );
    let apns_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let apns_addr = apns_listener.local_addr().unwrap();
    let apns_server = tokio::spawn(async move {
        axum::serve(apns_listener, apns_app).await.unwrap();
    });

    let credentials =
        crate::remote::apns::ApnsCredentials::for_test(test_key_pem(), "HLC2K69Y8G", "5DUM8WPB4C");
    let sender = crate::remote::apns::ApnsSender::for_test(
        credentials,
        "com.ferryx.mobile".to_string(),
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap(),
        format!("http://{apns_addr}"),
    );
    state.push.install_apns_for_test(Arc::new(sender));

    let code = state
        .auth_manager
        .issue_mirror_test_grant(crate::remote::auth::DevicePermission::Control);
    let (bearer, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "iPhone")
        .unwrap();
    let seal_key_b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    state
        .push
        .store
        .subscribe_apns_with_options(
            &device.id,
            &"f".repeat(64),
            ApnsEnvironment::Sandbox,
            true,
            None,
            Some(Some(seal_key_b64.to_string())),
        )
        .unwrap();

    let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_server = tokio::spawn({
        let router = crate::remote::server::create_remote_router(Arc::clone(&state));
        async move { axum::serve(api_listener, router).await.unwrap() }
    });

    // 1. Start a slow decision push on PushActor's per-device FIFO queue.
    assert_eq!(
        state
            .push_decision("mac:fifo-test", "p1", Instant::now())
            .await,
        1
    );
    tokio::time::timeout(Duration::from_secs(2), first_started.notified())
        .await
        .expect("first APNs POST started");

    // 2. Call POST /api/v1/push/test while the first push is in-flight: it MUST wait behind
    //    the first push on the per-device FIFO queue rather than overtaking with a higher seq.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let test_req = tokio::spawn(async move {
        http.post(format!("http://{api_addr}/api/v1/push/test"))
            .bearer_auth(&bearer)
            .send()
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        rx.try_recv().is_err(),
        "test push must queue behind in-flight alert in PushActor FIFO queue"
    );

    release_first.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(5), test_req)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let first = rx.try_recv().expect("decision push arrived first");
    let second = rx.try_recv().expect("test push arrived second");
    let env1: SealedEnvelope = serde_json::from_value(first["envelope"].clone()).unwrap();
    let env2: SealedEnvelope = serde_json::from_value(second["envelope"].clone()).unwrap();
    assert_eq!(env1.kind, "decision");
    assert_eq!(env1.seq, 1);
    assert_eq!(env2.kind, "test");
    assert_eq!(env2.seq, 2);

    let master_key = decode_key_b64(seal_key_b64).unwrap();
    let mut ledger = SeqLedger::new();
    assert!(unseal_with_ledger(&master_key, &env1, &mut ledger).is_ok());
    assert!(unseal_with_ledger(&master_key, &env2, &mut ledger).is_ok());

    api_server.abort();
    apns_server.abort();
}
