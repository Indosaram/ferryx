//! One viewer at a time owns input: real client sessions and an agent session against a synthetic
//! host that records every input event it accepts.
#![cfg(feature = "testing")]

mod support;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use ferryx_rd_app::agent_input::InputStateTracker;
use ferryx_rd_app::agent_session::ManagedRdAgentSession;
use ferryx_rd_app::mcp_server::handle_mcp_message;
use ferryx_rd_app::{ClientSession, SessionConfig, SessionError, SessionEvent, SessionRuntime};
use ferryx_rd_host::guests::{scope_permissions, GuestRegistry, GuestSession, HostEvent};
use ferryx_rd_host::session::{
    stop_server, DisplayInfo, HostConfig, HostServer, PairingRecord, PairingStore,
    SyntheticHostObserver, SyntheticHostSpec, DEFAULT_MAX_UDP_PAYLOAD_BYTES,
};
use ferryx_rd_proto::{
    Capabilities, ControlMessage, ControlOwnerChanged, InputEvent, InputEventType, ShareScope,
    StreamCodecPreference, TakeControlResponse,
};
use support::{without, BOUND};

const KEY: [u8; 32] = [9; 32];
const PAIRINGS: [&str; 4] = ["a", "b", "watcher", "agent"];

struct Host {
    registry: Arc<GuestRegistry>,
    events: mpsc::Receiver<HostEvent>,
    observer: Arc<SyntheticHostObserver>,
    tcp: SocketAddr,
    udp_port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    dir: tempfile::TempDir,
}

impl Host {
    fn start() -> Self {
        support::without_stun();
        let dir = tempfile::tempdir().unwrap();
        let store = PairingStore::new(dir.path().join("host-pairings.json"));
        for id in PAIRINGS {
            store
                .save(PairingRecord {
                    id: id.into(),
                    name: id.into(),
                    key: KEY,
                    added_at_unix_ms: 0,
                })
                .unwrap();
        }
        let config = HostConfig {
            tcp_addr: "127.0.0.1:0".parse().unwrap(),
            udp_addr: "127.0.0.1:0".parse().unwrap(),
            bootstrap_pin: None,
            pairing_window: BOUND,
            pairing_store: store,
            host_name: "synthetic".into(),
            display: DisplayInfo {
                desktop_x: 0,
                desktop_y: 0,
                logical_width: 16,
                logical_height: 16,
                pixel_width: 16,
                pixel_height: 16,
                scale_factor_milli: 1000,
            },
            frames_per_second: 60,
            bitrate: 1_500_000,
            capture_audio: false,
            consent_sender: None,
            output_name: None,
            allow_input: Arc::new(AtomicBool::new(true)),
            allow_clipboard: Arc::new(AtomicBool::new(false)),
            allow_microphone: Arc::new(AtomicBool::new(false)),
            max_udp_payload_bytes: DEFAULT_MAX_UDP_PAYLOAD_BYTES,
        };
        let keyframe = include_str!("../../ferryx-rd-decode/tests/fixtures/black_16x16.hevc.hex")
            .split_whitespace()
            .map(|byte| u8::from_str_radix(byte, 16).unwrap())
            .collect();
        let (host, observer) = HostServer::bind_synthetic_for_test(
            config,
            SyntheticHostSpec {
                keyframe_bytes: keyframe,
                codec: StreamCodecPreference::Hevc,
                audio_pcm_48khz_f32_le: Vec::new(),
                width: 16,
                height: 16,
                frame_interval: Duration::from_secs(1) / 60,
                refuses_input: false,
            },
        )
        .unwrap();
        let registry = host.guest_registry();
        let events = registry.subscribe();
        let tcp = host.tcp_addr().unwrap();
        let udp_port = host.udp_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                let _ = host.serve_with_stop(stop);
            }
        });
        Self {
            registry,
            events,
            observer,
            tcp,
            udp_port,
            stop,
            thread: Some(thread),
            dir,
        }
    }

    fn pairing(id: &str) -> ferryx_rd_app::PairingRecord {
        ferryx_rd_app::PairingRecord::new(id, "synthetic", KEY.to_vec(), 0)
    }

    fn viewer(&self, id: &str) -> Viewer {
        self.viewer_with(id, SessionConfig::implemented_capabilities())
    }

    fn viewer_with(&self, id: &str, capabilities: Capabilities) -> Viewer {
        let session = self.session_with(id, capabilities);
        let runtime = session.spawn_tcp_runtime().unwrap();
        Viewer { session, runtime }
    }

    fn session_with(&self, id: &str, capabilities: Capabilities) -> ClientSession {
        let mut config = SessionConfig::direct("127.0.0.1", id);
        config.tcp_port = self.tcp.port();
        config.udp_port = self.udp_port;
        config.pairing_store_path = Some(self.dir.path().join(format!("{id}.json")));
        // Input over TCP only, so a control answer proves the input before it was handled.
        config.capabilities = without(
            capabilities,
            Capabilities::UDP_INPUT | Capabilities::DIRECT_PATH,
        );
        let session = ClientSession::new(config).unwrap();
        session.connect_with_pairing(Self::pairing(id)).unwrap();
        session
    }

    /// The owner named by the next ownership change the local user is told about.
    fn next_owner(&self) -> Option<GuestSession> {
        let deadline = Instant::now() + BOUND;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left).expect("an ownership change") {
                HostEvent::ControlOwnerChanged(owner) => return owner,
                _ => continue,
            }
        }
    }

    fn accepted(&self, event: &InputEvent) -> bool {
        self.observer.observed_inputs().contains(event)
    }

    fn expect_accepted(&self, event: InputEvent) {
        assert!(
            self.observer.wait_for_input(|seen| *seen == event, BOUND),
            "the host never accepted {event:?}"
        );
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        stop_server(&self.stop, self.tcp);
        self.registry.kick_all();
        let _ = self.thread.take().unwrap().join();
    }
}

struct Viewer {
    session: ClientSession,
    runtime: SessionRuntime,
}

impl Viewer {
    fn wait<T>(&self, what: &str, mut pick: impl FnMut(ControlMessage) -> Option<T>) -> T {
        let deadline = Instant::now() + BOUND;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.runtime.events().recv_timeout(left) {
                Ok(Ok(SessionEvent::StreamConfig(message))) => {
                    if let Some(found) = pick(message) {
                        return found;
                    }
                }
                Ok(Ok(_)) => {}
                other => panic!("no {what}: {other:?}"),
            }
        }
    }

    fn wait_owner(&self) -> ControlOwnerChanged {
        self.wait("ownership change", |message| match message {
            ControlMessage::ControlOwnerChanged(change) => Some(change),
            _ => None,
        })
    }

    fn take(&self) -> TakeControlResponse {
        self.session.take_control().unwrap();
        self.wait("take control response", |message| match message {
            ControlMessage::TakeControlResponse(response) => Some(response),
            _ => None,
        })
    }

    fn release(&self) -> bool {
        self.session.release_control().unwrap();
        self.wait("release control response", |message| match message {
            ControlMessage::ReleaseControlResponse(response) => Some(response.released),
            _ => None,
        })
    }

    fn close(mut self) {
        self.session.disconnect().unwrap();
        self.runtime.stop().unwrap();
    }
}

fn key(key_code: u16) -> InputEvent {
    InputEvent {
        event_type: InputEventType::KeyDown,
        key_code,
        ..InputEvent::unicode_char(0, 0.0, 0.0)
    }
}

#[test]
fn the_first_viewer_owns_input_and_it_only_ever_moves_to_one_other() {
    let host = Host::start();
    let owned_by = |owner: &GuestSession, is_you| ControlOwnerChanged {
        owner_id: owner.id.clone(),
        is_you,
    };
    // A owns input from the start, without having asked.
    let a = host.viewer("a");
    let first = host.next_owner().unwrap();
    assert_eq!(first.name, "a");
    assert_eq!(a.wait_owner(), owned_by(&first, true));

    // B joins view-only.
    let b = host.viewer("b");
    assert_eq!(b.wait_owner(), owned_by(&first, false));
    assert!(matches!(
        b.session.send_input(key(1)),
        Err(SessionError::OtherViewerInControl)
    ));
    a.session.send_input(key(2)).unwrap();
    host.expect_accepted(key(2));
    // A viewer that does not own control cannot give it away.
    assert!(!b.release());

    assert!(b.take().granted);
    let second = host.next_owner().unwrap();
    assert_eq!(second.name, "b");
    assert_eq!(b.wait_owner(), owned_by(&second, true));
    assert_eq!(a.wait_owner(), owned_by(&second, false));
    assert!(matches!(
        a.session.send_input(key(3)),
        Err(SessionError::OtherViewerInControl)
    ));
    b.session.send_input(key(4)).unwrap();
    host.expect_accepted(key(4));

    // Releasing hands input to A and makes B view-only.
    assert!(b.release());
    assert_eq!(host.next_owner().unwrap().name, "a");
    assert_eq!(a.wait_owner(), owned_by(&first, true));
    assert_eq!(b.wait_owner(), owned_by(&first, false));
    assert!(matches!(
        b.session.send_input(key(5)),
        Err(SessionError::OtherViewerInControl)
    ));
    a.session.send_input(key(6)).unwrap();
    host.expect_accepted(key(6));

    // So does an owner that disconnects. Alone, B stays the owner.
    a.close();
    assert_eq!(host.next_owner().unwrap().name, "b");
    assert_eq!(b.wait_owner(), owned_by(&second, true));
    assert!(!b.release());
    b.session.send_input(key(7)).unwrap();
    host.expect_accepted(key(7));
    for refused in [1, 3, 5] {
        assert!(!host.accepted(&key(refused)));
    }
    b.close();
}

#[test]
fn the_host_rejects_a_second_viewers_input_whatever_its_client_does() {
    let host = Host::start();
    let owner = host.viewer("a");
    assert!(owner.wait_owner().is_you);
    // A client that never hears about ownership or permissions does not hold its input back.
    let second = host.session_with(
        "b",
        without(
            SessionConfig::implemented_capabilities(),
            Capabilities::CONTROL_OWNERSHIP
                | Capabilities::GUEST_PERMISSIONS
                | Capabilities::STREAM_OPTIONS,
        ),
    );
    second.send_input(key(1)).unwrap();
    let accepted = loop {
        if let SessionEvent::InputAck { success, .. } = second.receive_tcp_event().unwrap() {
            break success;
        }
    };
    assert!(!accepted);
    assert!(!host.accepted(&key(1)));
    second.disconnect().unwrap();
    owner.close();
}

#[test]
fn the_host_rejects_a_watchers_input_and_take_control_whatever_its_client_does() {
    let host = Host::start();
    host.registry
        .set_guest_permissions("watcher", scope_permissions(ShareScope::Watch))
        .unwrap();
    // A client that never hears about permissions does not hold its own input back.
    let watcher = host.viewer_with(
        "watcher",
        without(
            SessionConfig::implemented_capabilities(),
            Capabilities::GUEST_PERMISSIONS | Capabilities::STREAM_OPTIONS,
        ),
    );
    watcher.session.send_input(key(1)).unwrap();
    assert!(!watcher.take().granted);
    assert!(!host.accepted(&key(1)));
    // Being first does not make a watcher the owner.
    assert!(host.registry.control_owner().is_none());

    let owner = host.viewer("a");
    assert!(owner.wait_owner().is_you);
    assert!(!watcher.take().granted);
    assert_eq!(host.registry.control_owner().unwrap().name, "a");
    // A watcher cannot inherit input either.
    assert!(!owner.release());
    owner.close();
    watcher.close();
}

#[test]
fn a_viewer_without_control_ownership_is_view_only_while_another_owns_it() {
    let host = Host::start();
    let old = host.viewer_with(
        "b",
        without(
            SessionConfig::implemented_capabilities(),
            Capabilities::CONTROL_OWNERSHIP,
        ),
    );
    let keyboard = |viewer: &Viewer| {
        viewer.wait("permissions", |message| match message {
            ControlMessage::GuestPermissions(permissions) => Some(permissions.keyboard),
            _ => None,
        })
    };
    assert!(keyboard(&old));
    let owner = host.viewer("a");
    assert!(owner.take().granted);
    assert!(!keyboard(&old));
    assert!(matches!(
        old.session.send_input(key(1)),
        Err(SessionError::PermissionDenied)
    ));
    assert!(owner.release());
    assert!(keyboard(&old));
    old.session.send_input(key(2)).unwrap();
    host.expect_accepted(key(2));
    assert!(!host.accepted(&key(1)));
    owner.close();
    old.close();
}

#[test]
fn a_human_who_takes_control_preempts_the_agent_until_it_is_released() {
    let host = Host::start();
    let agent = ManagedRdAgentSession::connect_with_pairing(
        "127.0.0.1",
        host.tcp.port(),
        host.udp_port,
        "agent",
        Host::pairing("agent"),
    )
    .unwrap();
    let backend = agent.backend();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let wait_allow_input = |allowed: bool| {
        let changed = backend.frame_changed_notify().unwrap();
        let seen = async {
            loop {
                let notified = changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if backend.get_extended_screen_info().allow_input == allowed {
                    return;
                }
                notified.await;
            }
        };
        runtime
            .block_on(async { tokio::time::timeout(BOUND, seen).await })
            .unwrap_or_else(|_| panic!("the agent never saw allow_input = {allowed}"));
    };
    let mut tracker = InputStateTracker::default();
    let mut position = (0.0, 0.0);
    let mut type_text = |text: &str| -> serde_json::Value {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "remote_type_text", "arguments": {"text": text}},
        });
        let response = handle_mcp_message(
            &request.to_string(),
            agent.backend(),
            &mut tracker,
            &mut position,
        )
        .unwrap();
        serde_json::from_str(&response).unwrap()
    };
    wait_allow_input(true);
    assert_eq!(type_text("a")["result"]["isError"], false);

    // A human who joins only watches the agent until it takes control.
    let human = host.viewer("a");
    assert!(!human.wait_owner().is_you);
    assert_eq!(type_text("still the agent")["result"]["isError"], false);
    assert!(human.take().granted);
    wait_allow_input(false);
    let refused = type_text("b");
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let structured = &refused["result"]["data"];
    assert_eq!(structured["reason"], "human_in_control", "{refused}");
    assert!(
        structured["next"]
            .as_array()
            .is_some_and(|next| !next.is_empty()),
        "{refused}"
    );

    assert!(human.release());
    wait_allow_input(true);
    assert_eq!(type_text("c")["result"]["isError"], false);
    human.close();
    agent.shutdown();
}

#[test]
fn the_local_user_sees_the_owner_and_ends_every_session() {
    let host = Host::start();
    let viewer = host.viewer("a");
    assert!(viewer.wait_owner().is_you);
    assert_eq!(host.registry.control_owner().unwrap().name, "a");
    assert_eq!(host.registry.revoke_all_control(), 1);
    assert!(host.registry.control_owner().is_none());
    viewer.wait("session end", |message| {
        matches!(message, ControlMessage::SessionEnded(_)).then_some(())
    });
    assert!(!host.stop.load(Ordering::SeqCst));
}
