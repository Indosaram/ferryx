//! The events socket's `agentPromptChanged` push on a daemon with machine services: the mirror
//! surface never names a machine-only session, and a machine-scope socket gets the push too.
use crate::{
    agent_control::{events::ObservationDraft, AgentControlState, AgentStateSource, AgentTier},
    daemon::server::DaemonServer,
    remote::{
        auth::{DeviceAccessScope, DevicePermission},
        machine_protocol::RemoteTerminalTarget,
        server::create_remote_router,
    },
    scoped_contracts::Epoch,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;

fn draft(session: &str, prompt: &str) -> ObservationDraft {
    ObservationDraft {
        session_id: session.into(),
        state: AgentControlState::Blocked,
        state_source: AgentStateSource::Screen,
        tier: AgentTier::Screen,
        prompt_id: Some(prompt.into()),
        kind: Some("question".into()),
        screen_revision: Some(format!("rev-{prompt}")),
        workspace_id: None,
        outcome: None,
        lease_expires_at_ms: None,
        interrupted: false,
    }
}

struct Fixture {
    root: tempfile::TempDir,
    owner: DaemonServer,
    tasks: tokio::task::JoinSet<()>,
    address: std::net::SocketAddr,
}

async fn fixture(scope: DeviceAccessScope) -> (Fixture, String) {
    let (root, owner, token) = ferryx_foundation::blocking::run_blocking(move || {
        let root = tempfile::tempdir().unwrap();
        let owner = DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let auth = &owner.remote_state().auth_manager;
        let pin = auth
            .issue_test_grant(DevicePermission::Control, scope)
            .unwrap();
        let (token, device) = auth.exchange_pairing_code(&pin, "prompt-push").unwrap();
        // A mirror events socket tells an ungranted device nothing.
        owner
            .remote_state()
            .approve_device_grant(&device.id, Vec::new(), Vec::new())
            .unwrap();
        Ok((root, owner, token))
    })
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    let router = create_remote_router(owner.remote_state().clone());
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (
        Fixture {
            root,
            owner,
            tasks,
            address,
        },
        token,
    )
}

impl Fixture {
    async fn events_socket(
        &self,
        token: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let ticket: Value = serde_json::from_str(
            &client
                .post(format!("http://{}/api/v1/socket-ticket", self.address))
                .bearer_auth(token)
                .header("content-type", "application/json")
                .body(json!({"target":"/api/v1/events"}).to_string())
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        )
        .unwrap();
        let (socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{}/api/v1/events?ticket={}",
            self.address,
            ticket["ticket"].as_str().unwrap()
        ))
        .await
        .unwrap();
        socket
    }

    async fn stop(mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        let Fixture { root, owner, .. } = self;
        drop(owner);
        ferryx_foundation::blocking::run_blocking(move || {
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }
}

/// The next `agentPromptChanged` frame on the socket, skipping other event types.
async fn next_prompt_frame<S>(socket: &mut S) -> Value
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            if event["type"] == "agentPromptChanged" {
                return event;
            }
        }
    })
    .await
    .expect("an agentPromptChanged frame")
}

#[tokio::test]
async fn a_machine_only_session_prompt_is_never_pushed_to_a_mirror_socket() {
    let (fixture, token) = fixture(DeviceAccessScope::Mirror).await;
    let state = fixture.owner.remote_state().clone();
    let services = state.machine_services.as_ref().unwrap().clone();
    // A session a machine client created: the journal owns it, so the mirror hides it.
    let target = RemoteTerminalTarget {
        machine_id: "machine".into(),
        daemon_epoch: Epoch(1),
        session_id: "machine-only".into(),
    };
    let resource = serde_json::to_string(&target).unwrap();
    let journal_services = services.clone();
    ferryx_foundation::blocking::run_blocking(move || {
        journal_services
            .workspaces
            .journal
            .begin("device", "request", "createSession", "digest", &resource)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .unwrap();
    assert_eq!(
        services.sessions.machine_only_async("machine-only").await,
        Ok(true)
    );
    let mut socket = fixture.events_socket(&token).await;

    state.agent_events.publish(draft("machine-only", "hidden"));
    state.agent_events.publish(draft("desktop", "shown"));
    // Frames are sent in bus order, so the first push being the desktop session's proves the
    // machine-only one was dropped rather than still in flight.
    let pushed = next_prompt_frame(&mut socket).await;
    assert_eq!(pushed["sessionId"], "desktop");
    assert_eq!(pushed["promptId"], "shown");

    drop(socket);
    fixture.stop().await;
}

#[tokio::test]
async fn a_machine_scope_events_socket_receives_the_prompt_changed_frame() {
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    let events = state
        .machine_services
        .as_ref()
        .unwrap()
        .workspaces
        .machine_events
        .clone();
    let mut socket = fixture.events_socket(&token).await;
    // Publish only after the socket's first inventory boundary, when it is in its event loop.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if event["type"] == "inventoryInvalidated" {
                break;
            }
        }
    })
    .await
    .expect("the machine socket opens with an inventory boundary");

    state.agent_events.publish(draft("machine-session", "p1"));
    let pushed = next_prompt_frame(&mut socket).await;
    assert_eq!(pushed["sessionId"], "machine-session");
    assert_eq!(pushed["promptId"], "p1");
    assert_eq!(pushed["screenRevision"], "rev-p1");

    socket.close(None).await.unwrap();
    let mut count = events.subscription_count();
    tokio::time::timeout(Duration::from_secs(10), count.wait_for(|n| *n == 0))
        .await
        .unwrap()
        .unwrap();
    fixture.stop().await;
}

/// The next frame of `kind` on the socket, skipping other event types.
async fn next_frame_of<S>(socket: &mut S, kind: &str) -> Value
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            if event["type"] == kind {
                return event;
            }
        }
    })
    .await
    .expect("a frame of the wanted type")
}

#[tokio::test]
async fn a_non_owner_machine_socket_gets_the_panel_transition_without_a_prompt_body() {
    // Agent control is off by default, so this Control device is not an owner subscriber.
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    assert!(!state.agent_control_policy.enabled());
    let mut socket = fixture.events_socket(&token).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if event["type"] == "inventoryInvalidated" {
                break;
            }
        }
    })
    .await
    .expect("the machine socket opens with an inventory boundary");

    state.agent_events.publish(draft("machine-session", "p1"));
    let frame = next_frame_of(&mut socket, "panel.session").await;
    assert_eq!(frame["state"], "blocked");
    assert_eq!(frame["promptId"], "p1");
    assert!(frame["sessionRef"]
        .as_str()
        .unwrap()
        .ends_with(":machine-session"));
    assert!(frame.get("session").is_none(), "{frame}");
    assert!(
        frame.get("question").is_none() && frame.get("body").is_none(),
        "{frame}"
    );

    drop(socket);
    fixture.stop().await;
}

/// Neither an agent's exit nor its return moves an idle pane's reading, so each reaches the socket
/// as a frame of its own.
#[tokio::test]
async fn an_agent_leaving_or_coming_back_alone_reaches_a_machine_socket() {
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    let mut socket = fixture.events_socket(&token).await;
    wait_for_boundary(&mut socket).await;

    state.agent_events.publish(draft("machine-session", "p1"));
    let shown = next_frame_of(&mut socket, "panel.session").await;
    assert_eq!(shown["agentReleased"], false);
    let hub = state
        .machine_services
        .as_ref()
        .unwrap()
        .sessions
        .agent_state_hub();
    use crate::daemon::protocol::AgentStateOrigin;
    use crate::remote::state::PaneAgent;
    for (origin, agent) in [
        (AgentStateOrigin::ProcessReleased, PaneAgent::Left),
        (AgentStateOrigin::ProcessObserved, PaneAgent::Listed),
    ] {
        hub.publish_canonical(crate::daemon::agent_state::AgentState {
            session_id: "machine-session".into(),
            state: "idle".into(),
            agent: Some("claude".into()),
            provider_session: None,
            detail: None,
            origin,
            outcome: None,
            kind: None,
        });
        state.note_pane_agent("machine-session", Some(agent));
        let frame = next_frame_of(&mut socket, "panel.session").await;
        assert_eq!(frame["sessionRef"], shown["sessionRef"]);
        assert_eq!(frame["agentReleased"], agent == PaneAgent::Left);
        assert_eq!(frame["agentPresent"], agent == PaneAgent::Listed);
    }

    drop(socket);
    fixture.stop().await;
}

/// A session closed on the host (a local `close` runs the daemon's removal sink, which removes it
/// from the agent bus) reaches a peer's machine socket as `panel.sessionRemoved` at once, not at
/// the next resync. A close publishes no `sessionExited` once the pane's metadata is released.
#[tokio::test]
async fn a_session_removed_on_the_host_reaches_a_non_owner_machine_socket_at_once() {
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    let mut socket = fixture.events_socket(&token).await;
    wait_for_boundary(&mut socket).await;

    state.agent_events.publish(draft("machine-session", "p1"));
    let transition = next_frame_of(&mut socket, "panel.session").await;
    assert!(state.agent_events.remove_session("machine-session"));
    let removed = next_frame_of(&mut socket, "panel.sessionRemoved").await;
    assert_eq!(removed["sessionRef"], transition["sessionRef"]);
    assert_eq!(
        removed.as_object().map(|frame| frame.len()),
        Some(2),
        "ids only: {removed}"
    );

    drop(socket);
    fixture.stop().await;
}

/// A removal never overtakes a reading published before it: after `panel.sessionRemoved`, no
/// `panel.session` of that session comes, even though readings go through the panel worker and
/// removals do not. A reading published after the removal is the barrier.
#[tokio::test]
async fn a_removal_is_never_followed_by_an_older_panel_session_of_that_session() {
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    let mut socket = fixture.events_socket(&token).await;
    wait_for_boundary(&mut socket).await;

    for round in 0..20 {
        let gone = format!("gone-{round}");
        let barrier = format!("barrier-{round}");
        state.agent_events.publish(draft(&gone, "p1"));
        assert!(state.agent_events.remove_session(&gone));
        state.agent_events.publish(draft(&barrier, "p1"));
        let (mut removed, mut reached) = (false, false);
        while !(removed && reached) {
            let frame =
                next_frame_of_any(&mut socket, &["panel.session", "panel.sessionRemoved"]).await;
            let reference = frame["sessionRef"].as_str().unwrap_or_default().to_owned();
            if reference.ends_with(&format!(":{gone}")) {
                if frame["type"] == "panel.sessionRemoved" {
                    removed = true;
                } else {
                    assert!(
                        !removed,
                        "round {round}: a panel.session after its removal: {frame}"
                    );
                }
            } else if reference.ends_with(&format!(":{barrier}")) {
                reached = true;
            }
        }
    }

    drop(socket);
    fixture.stop().await;
}

/// The host answers a peer's text heartbeat itself on the machine socket.
#[tokio::test]
async fn the_host_answers_a_text_heartbeat_on_the_machine_socket() {
    use futures_util::SinkExt;
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let mut socket = fixture.events_socket(&token).await;
    wait_for_boundary(&mut socket).await;
    let ping = crate::remote::machine_protocol::MACHINE_EVENTS_HEARTBEAT_PING;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(ping.into()))
        .await
        .unwrap();
    let pong = next_frame_of(&mut socket, "heartbeat.pong").await;
    assert_eq!(
        pong.to_string(),
        crate::remote::machine_protocol::MACHINE_EVENTS_HEARTBEAT_PONG
    );

    drop(socket);
    fixture.stop().await;
}

/// The next frame whose type is one of `kinds`, skipping others.
async fn next_frame_of_any<S>(socket: &mut S, kinds: &[&str]) -> Value
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            if kinds.iter().any(|kind| event["type"] == *kind) {
                return event;
            }
        }
    })
    .await
    .expect("a frame of the wanted types")
}

/// Waits for the machine socket's first inventory boundary, when it is in its event loop.
async fn wait_for_boundary<S>(socket: &mut S)
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if event["type"] == "inventoryInvalidated" {
                break;
            }
        }
    })
    .await
    .expect("the machine socket opens with an inventory boundary");
}

/// The panel channel is process-wide, so the tests that publish on it run one at a time.
static PANEL_CHANNEL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn escalation() -> ferryx_hub_proto::supervisor::panel_contract::Escalation {
    use ferryx_hub_proto::supervisor::panel_contract::{Escalation, PendingPrompt, SessionRef};
    Escalation {
        session_ref: SessionRef::new("mac", "s1"),
        prompt: PendingPrompt {
            custom_option_index: None,
            origin: ferryx_hub_proto::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p1".into(),
            kind: "approval".into(),
            question: "Run the migration?".into(),
            command: Some("sqlx migrate run".into()),
            options: vec!["Allow".into(), "Deny".into()],
            screen_revision: Some("r1".into()),
        },
        recommended_index: Some(1),
        reason: "Not a local database".into(),
        created_at_ms: 1,
    }
}

#[tokio::test]
async fn an_owner_socket_gets_decision_action_and_rules_frames_within_two_seconds() {
    use ferryx_hub_proto::supervisor::panel_contract::{ActionEntry, ActionKind, SessionRef};
    let _channel = PANEL_CHANNEL.lock().await;
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    state.agent_control_policy.set_enabled(true);
    let mut socket = fixture.events_socket(&token).await;
    wait_for_boundary(&mut socket).await;

    let decision = escalation();
    crate::hub_runtime::publish_panel_decision(&decision.session_ref, Some(&decision));
    let frame = tokio::time::timeout(
        Duration::from_secs(2),
        next_frame_of(&mut socket, "panel.decision"),
    )
    .await
    .expect("the decision frame arrives within two seconds");
    assert_eq!(frame["sessionRef"], "mac:s1");
    assert_eq!(
        frame["decision"]["prompt"]["question"],
        "Run the migration?"
    );
    assert_eq!(frame["decision"]["recommendedIndex"], 1);

    crate::hub_runtime::publish_panel_decision(&SessionRef::new("mac", "s1"), None);
    let resolved = next_frame_of(&mut socket, "panel.decision").await;
    assert!(resolved["decision"].is_null(), "{resolved}");

    let action = ActionEntry {
        id: 3,
        incident_key: "proxy-502".into(),
        session_ref: None,
        kind: ActionKind::Retried,
        summary: "Retried".into(),
        basis: "default rule".into(),
        evidence: Vec::new(),
        undo: None,
        live: true,
        created_at_ms: 1,
        updated_at_ms: 2,
    };
    crate::hub_runtime::publish_panel_action(&action);
    let frame = next_frame_of(&mut socket, "panel.action").await;
    assert_eq!(frame["action"]["incidentKey"], "proxy-502");

    crate::hub_runtime::publish_panel_rules(
        &ferryx_hub_proto::supervisor::panel_contract::default_rules(),
    );
    let frame = next_frame_of(&mut socket, "panel.rules").await;
    assert_eq!(frame["rules"].as_array().unwrap().len(), 4);

    drop(socket);
    fixture.stop().await;
}

#[tokio::test]
async fn a_non_owner_socket_never_gets_a_decision_frame_with_its_question() {
    let _channel = PANEL_CHANNEL.lock().await;
    let (fixture, owner_token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    let other_token = {
        let auth = &state.auth_manager;
        let pin = auth
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        auth.exchange_pairing_code(&pin, "other-device").unwrap().0
    };
    let other_id = state.auth_manager.validate_token(&other_token).unwrap().id;
    // Agent control admits the first device only; the second is a machine device it excludes.
    state.agent_control_policy.set_enabled(true);
    state.agent_control_policy.restrict_to([state
        .auth_manager
        .validate_token(&owner_token)
        .unwrap()
        .id]);
    assert!(!state.agent_control_policy.permits(&other_id));
    let mut owner = fixture.events_socket(&owner_token).await;
    let mut other = fixture.events_socket(&other_token).await;
    wait_for_boundary(&mut owner).await;
    wait_for_boundary(&mut other).await;

    let decision = escalation();
    crate::hub_runtime::publish_panel_decision(&decision.session_ref, Some(&decision));
    // The owner socket proves the frame was on the channel before anything below is published.
    next_frame_of(&mut owner, "panel.decision").await;
    state.agent_events.publish(draft("machine-session", "p1"));
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = other.next().await.unwrap().unwrap();
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            assert!(!text.contains("Run the migration?"), "{text}");
            let kind = event["type"].as_str().unwrap_or_default().to_owned();
            seen.push(kind.clone());
            if kind == "panel.session" {
                break;
            }
        }
    })
    .await
    .expect("the non-owner socket still gets the slim panel.session frame");
    assert!(
        !seen.iter().any(|kind| kind == "panel.decision"),
        "{seen:?}"
    );

    drop((owner, other));
    fixture.stop().await;
}

#[tokio::test]
async fn disabling_agent_control_stops_owner_frames_on_an_open_socket_at_once() {
    let _channel = PANEL_CHANNEL.lock().await;
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    state.agent_control_policy.set_enabled(true);
    let mut socket = fixture.events_socket(&token).await;
    wait_for_boundary(&mut socket).await;

    let decision = escalation();
    crate::hub_runtime::publish_panel_decision(&decision.session_ref, Some(&decision));
    next_frame_of(&mut socket, "panel.decision").await;

    // The socket was opened as an owner; the policy is asked again for every frame.
    state.agent_control_policy.set_enabled(false);
    crate::hub_runtime::publish_panel_decision(&decision.session_ref, Some(&decision));
    state.agent_events.publish(draft("machine-session", "p1"));
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            assert!(!text.contains("Run the migration?"), "{text}");
            let kind = event["type"].as_str().unwrap_or_default().to_owned();
            seen.push(kind.clone());
            if kind == "panel.session" {
                assert!(event.get("session").is_none(), "{event}");
                break;
            }
        }
    })
    .await
    .expect("the demoted socket still gets the slim panel.session frame");
    assert!(
        !seen.iter().any(|kind| kind == "panel.decision"),
        "{seen:?}"
    );

    drop(socket);
    fixture.stop().await;
}

#[tokio::test]
async fn an_owner_transition_whose_session_cannot_be_read_is_a_resync_not_a_session_less_frame() {
    let _channel = PANEL_CHANNEL.lock().await;
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    state.agent_control_policy.set_enabled(true);
    let mut socket = fixture.events_socket(&token).await;
    wait_for_boundary(&mut socket).await;

    // No pane backs this session, so the owner's fleet read fails.
    state.agent_events.publish(draft("ghost-session", "p1"));
    let frame = tokio::time::timeout(
        Duration::from_secs(2),
        next_frame_of(&mut socket, "panel.resync"),
    )
    .await
    .expect("the resync arrives within two seconds");
    assert_eq!(frame["reason"], "sessionUnavailable");
    assert!(frame["sessionRef"]
        .as_str()
        .unwrap()
        .ends_with(":ghost-session"));

    drop(socket);
    fixture.stop().await;
}

/// A device from an account grant the account vouched was requested by `machine_id`, an
/// enrolled machine of this account: a standby desktop paired to the holder.
fn account_peer_token(
    state: &crate::remote::state::RemoteGatewayState,
    machine_id: &str,
) -> String {
    let auth = &state.auth_manager;
    let pairing = format!("peer-grant-{machine_id}");
    auth.register_account_machine_capability(
        &pairing,
        DevicePermission::Control,
        DeviceAccessScope::Machine,
        None,
        Some(machine_id.to_owned()),
    )
    .unwrap();
    auth.exchange_pairing_code_with_installation(&pairing, "standby", Some(machine_id))
        .unwrap()
        .0
}

/// Frame types `socket` receives up to and including the first `stop` frame; fails the test if
/// any of them carries `secret`.
async fn kinds_until<S>(socket: &mut S, stop: &str, secret: &str) -> Vec<String>
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            assert!(!text.contains(secret), "{text}");
            let kind = event["type"].as_str().unwrap_or_default().to_owned();
            seen.push(kind.clone());
            if kind == stop {
                assert!(event.get("session").is_none(), "{event}");
                break;
            }
        }
    })
    .await
    .expect("the socket gets the slim frame");
    seen
}

#[tokio::test]
async fn an_account_machine_peer_socket_gets_owner_panel_frames_with_agent_control_off() {
    let _channel = PANEL_CHANNEL.lock().await;
    // The fixture's device is a machine Control grant without the account mark: a phone.
    let (fixture, phone_token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    let peer_token = account_peer_token(&state, "mach-standby");
    assert!(!state.agent_control_policy.enabled());
    let mut peer = fixture.events_socket(&peer_token).await;
    let mut phone = fixture.events_socket(&phone_token).await;
    wait_for_boundary(&mut peer).await;
    wait_for_boundary(&mut phone).await;

    let decision = escalation();
    crate::hub_runtime::publish_panel_decision(&decision.session_ref, Some(&decision));
    let frame = next_frame_of(&mut peer, "panel.decision").await;
    assert_eq!(
        frame["decision"]["prompt"]["question"],
        "Run the migration?"
    );
    // An owner's transition reads the session to attach its body; with no pane behind it that
    // read fails, so the owner path answers with a resync where a non-owner gets the slim frame.
    state.agent_events.publish(draft("ghost-session", "p1"));
    let frame = next_frame_of(&mut peer, "panel.resync").await;
    assert_eq!(frame["reason"], "sessionUnavailable");
    assert!(frame["sessionRef"]
        .as_str()
        .unwrap()
        .ends_with(":ghost-session"));

    let seen = kinds_until(&mut phone, "panel.session", "Run the migration?").await;
    assert!(
        !seen.iter().any(|kind| kind == "panel.decision"),
        "{seen:?}"
    );

    drop((peer, phone));
    fixture.stop().await;
}

#[tokio::test]
async fn an_excluded_account_machine_peer_socket_gets_no_owner_panel_frames() {
    let _channel = PANEL_CHANNEL.lock().await;
    let (fixture, _) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    let excluded_token = account_peer_token(&state, "mach-excluded");
    let excluded_id = state
        .auth_manager
        .validate_token(&excluded_token)
        .unwrap()
        .id;
    state.agent_control_policy.exclude([excluded_id.clone()]);
    let mut excluded = fixture.events_socket(&excluded_token).await;
    wait_for_boundary(&mut excluded).await;
    let mut handled = super::panel_frame_probe::watch(&excluded_id);

    let decision = escalation();
    crate::hub_runtime::publish_panel_decision(&decision.session_ref, Some(&decision));
    // The socket has decided the decision frame (and written it, had it been an owner) before
    // the transition below is published, so any leaked frame precedes the slim panel.session.
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = handled.recv().await {
            if frame["type"] == "panel.decision" {
                break;
            }
        }
    })
    .await
    .expect("the excluded socket handles the decision frame");
    state.agent_events.publish(draft("ghost-session", "p1"));
    let seen = kinds_until(&mut excluded, "panel.session", "Run the migration?").await;
    assert!(
        !seen
            .iter()
            .any(|kind| kind == "panel.decision" || kind == "panel.resync"),
        "{seen:?}"
    );

    drop(excluded);
    fixture.stop().await;
}

fn history_event(
    session: &str,
    seq: &str,
) -> crate::remote::reference_chat::types::ReferenceHistoryEvent {
    use crate::remote::reference_chat::types::{ReferenceHistoryEvent, ReferenceTargetRef};
    use crate::scoped_contracts::{Epoch, TargetRef};
    ReferenceHistoryEvent::ReferenceHistoryChanged {
        target: ReferenceTargetRef::without_provider_session(TargetRef {
            host_id: "host".into(),
            owner_id: "owner".into(),
            epoch: Epoch(1),
            backend_session_id: session.into(),
        }),
        change_seq: seq.into(),
    }
}

async fn next_history_frame<S>(socket: &mut S) -> Value
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            if event["type"] == "referenceHistoryChanged" {
                return event;
            }
        }
    })
    .await
    .expect("a referenceHistoryChanged frame")
}

#[tokio::test]
async fn a_machine_only_history_frame_is_never_pushed_to_a_mirror_socket() {
    let (fixture, token) = fixture(DeviceAccessScope::Mirror).await;
    let state = fixture.owner.remote_state().clone();
    let services = state.machine_services.as_ref().unwrap().clone();
    let target = RemoteTerminalTarget {
        machine_id: "machine".into(),
        daemon_epoch: Epoch(1),
        session_id: "machine-only".into(),
    };
    let resource = serde_json::to_string(&target).unwrap();
    let journal_services = services.clone();
    ferryx_foundation::blocking::run_blocking(move || {
        journal_services
            .workspaces
            .journal
            .begin("device", "request", "createSession", "digest", &resource)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .unwrap();
    assert_eq!(
        services.sessions.machine_only_async("machine-only").await,
        Ok(true)
    );
    let mut socket = fixture.events_socket(&token).await;

    state
        .agent_events
        .publish_reference_history(&history_event("machine-only", "1"));
    state
        .agent_events
        .publish_reference_history(&history_event("desktop", "2"));
    let pushed = next_history_frame(&mut socket).await;
    assert_eq!(pushed["target"]["backendSessionId"], "desktop");
    assert_eq!(pushed["changeSeq"], "2");
    assert!(pushed.get("path").is_none());
    assert!(pushed["target"].get("path").is_none());

    drop(socket);
    fixture.stop().await;
}

#[tokio::test]
async fn a_machine_scope_events_socket_receives_the_history_frame() {
    let (fixture, token) = fixture(DeviceAccessScope::Machine).await;
    let state = fixture.owner.remote_state().clone();
    let mut socket = fixture.events_socket(&token).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if event["type"] == "inventoryInvalidated" {
                break;
            }
        }
    })
    .await
    .expect("the machine socket opens with an inventory boundary");

    state
        .agent_events
        .publish_reference_history(&history_event("machine-session", "4"));
    let pushed = next_history_frame(&mut socket).await;
    assert_eq!(pushed["type"], "referenceHistoryChanged");
    assert_eq!(pushed["target"]["backendSessionId"], "machine-session");
    assert_eq!(pushed["changeSeq"], "4");
    assert!(
        pushed.get("payload").is_none(),
        "the contract frame is not wrapped"
    );
    assert!(pushed.get("path").is_none());

    socket.close(None).await.unwrap();
    fixture.stop().await;
}
