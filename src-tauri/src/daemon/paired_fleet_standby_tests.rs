//! A standby machine follows a paired machine's agent sessions live, with no hub of its own.
//!
//! Two daemons run in this process, each with its own paired fleet watcher started by the boot
//! step `run_server` runs. Daemon A serves its machine gateway through a loopback relay and runs
//! an agent session; daemon B is paired to A with a machine grant and never starts a hub. B
//! reaches the relay through a TCP link the test can cut, so A's event socket goes away from B
//! without A or the relay noticing anything but a closed connection.
//!
//! The daemons are not booted through `run_server_with_handover_and_readiness`: it takes its
//! runtime directory, public socket and `daemon.lock` flock from process-wide environment, so a
//! second daemon in the same process would block on the first one's lock, and pointing each at
//! its own directory would mean `set_var` in a multi-threaded test binary. Each daemon instead
//! runs the boot steps this test is about: `start_paired_fleet` and, for B, the paired-host
//! probe at the daemon's own cadence.
//!
//! Included as a private daemon test module; never compiled into production.
use super::*;
use crate::daemon::{
    agent_state::AgentState, protocol::AgentStateOrigin, protocol::DaemonRemoteEvent,
};
use crate::paired_host::{
    client::{MachineClient, Operation, OperationRequest, OperationResult},
    inventory::HostView,
    service::{PairRequest, PairedHostService, Secret},
};
use crate::remote::{
    auth::{DeviceAccessScope, DevicePermission},
    machine_protocol as m,
    state::{RemoteGatewayConfig, RemoteNetworkMode},
};
use ferryx_hub::supervisor::panel_contract::SessionRef;
use serde_json::Value;
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

/// How long B may take to show a state change A's agent made.
const LIVE: Duration = Duration::from_secs(2);
/// B's first attach: capability round trip, relay socket, the seeding `list`.
const ATTACH: Duration = Duration::from_secs(30);
/// B is back after a dropped socket: reconnect jitter (at most 5 s), or a probe pass at the
/// daemon's watched cadence (30 s) when the drop also cost the host its online flag.
const RECOVER: Duration = Duration::from_secs(60);
/// B marks the rows stale: at once when the failed attach takes the host offline, else when the
/// 15 s grace runs out.
const STALE: Duration = Duration::from_secs(40);

#[derive(Clone, Copy)]
struct LinkState {
    cuts: u64,
    up: bool,
}

/// A TCP forwarder from B to the relay. A cut closes every connection it carries; while it is
/// down it closes each new connection as soon as it is accepted.
struct Link {
    origin: String,
    control: watch::Sender<LinkState>,
    accepted: Arc<std::sync::atomic::AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Link {
    async fn start(target: std::net::SocketAddr) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (control, states) = watch::channel(LinkState { cuts: 0, up: true });
        let accepted = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = Arc::clone(&accepted);
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    return;
                };
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut state = states.clone();
                let at = *state.borrow_and_update();
                if !at.up {
                    continue;
                }
                connections.spawn(async move {
                    let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                        _ = state.wait_for(|now| now.cuts != at.cuts) => {}
                    }
                });
                while connections.try_join_next().is_some() {}
            }
        });
        Self {
            origin,
            control,
            accepted,
            task,
        }
    }

    fn accepted(&self) -> u64 {
        self.accepted.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Drops every carried connection; new ones still go through.
    fn cut(&self) {
        self.control.send_modify(|state| state.cuts += 1);
    }

    /// Drops every carried connection and refuses new ones until [`Self::restore`].
    fn take_down(&self) {
        self.control.send_modify(|state| {
            state.cuts += 1;
            state.up = false;
        });
    }

    fn restore(&self) {
        self.control.send_modify(|state| state.up = true);
    }
}

struct Machines {
    _root: tempfile::TempDir,
    relay: tokio::task::JoinHandle<()>,
    link: Link,
    a: Arc<DaemonServer>,
    b: Arc<DaemonServer>,
    b_probe: tokio::task::JoinHandle<()>,
    host: HostView,
    session: String,
}

impl Machines {
    /// A with one shell session and B paired to it; neither watcher is started yet.
    async fn new() -> Self {
        let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
            .await
            .unwrap();
        let relay_keys = root.path().join("relay-keys.json");
        let relay_state = ferryx_foundation::blocking::run_blocking(move || {
            crate::remote::relay_server::RelayState::new_with_key_store(vec![], relay_keys).map_err(
                |error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()),
            )
        })
        .await
        .unwrap();
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_address = relay_listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            axum::serve(
                relay_listener,
                crate::remote::relay_server::relay_router(relay_state)
                    .into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let link = Link::start(relay_address).await;

        let (a_dir, b_dir, workspace) = (
            root.path().join("a"),
            root.path().join("b"),
            root.path().join("workspace"),
        );
        let (a, b) = ferryx_foundation::blocking::run_blocking(move || {
            std::fs::create_dir_all(&workspace).map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
            })?;
            let a =
                DaemonServer::new_with_paths(Some(a_dir.join("config")), Some(a_dir.join("auth")));
            let mut b =
                DaemonServer::new_with_paths(Some(b_dir.join("config")), Some(b_dir.join("auth")));
            b.set_paired_hosts_for_test(PairedHostService::open_test_loopback(
                b_dir.join("paired"),
            ));
            Ok((Arc::new(a), Arc::new(b)))
        })
        .await
        .unwrap();

        // A's owner lets paired machines drive agent control; its gateway goes out through the relay.
        a.remote_state().agent_control_policy.set_enabled(true);
        a.configure_gateway(RemoteGatewayConfig {
            mode: RemoteNetworkMode::Relay,
            port: 0,
            relay_url: Some(format!("http://{relay_address}")),
            ..Default::default()
        })
        .await
        .unwrap();
        let coordinator = a
            .remote_state()
            .relay_pairing
            .read()
            .as_ref()
            .map(|pairing| pairing.coordinator.clone())
            .expect("A published its relay pairing coordinator");
        let issued = coordinator
            .generate_scoped_pairing(
                Duration::from_secs(60),
                DevicePermission::Control,
                DeviceAccessScope::Machine,
            )
            .await
            .unwrap();
        let host = b
            .paired_hosts
            .pair(PairRequest {
                relay_origin: link.origin.clone(),
                pin: Secret(issued.pin),
                display_label: "Machine A".into(),
            })
            .await
            .unwrap_or_else(|error| panic!("B pairs with A: {}", error.code));
        assert!(host.online, "pairing reached A");

        let workspaces = Arc::clone(
            &a.remote_state()
                .machine_services
                .as_ref()
                .unwrap()
                .workspaces,
        );
        let workspace = root.path().join("workspace").to_string_lossy().into_owned();
        let workspace_id = ferryx_foundation::blocking::run_blocking(move || {
            workspaces
                .register_machine(&workspace)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .unwrap();
        let created = MachineClient::new()
            .execute(
                &b.paired_hosts,
                OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id,
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                        },
                    },
                },
            )
            .await
            .unwrap_or_else(|error| panic!("A runs the session: {error:?}"));
        let OperationResult::CreateSession(created) = created.result else {
            panic!("expected a created session");
        };

        // B's desktop is connected, so B probes its paired hosts at the watched cadence.
        b.paired_inventory_watchers
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let b_probe = b.spawn_paired_host_probe(crate::paired_host::client::PROBE_CADENCE);
        Self {
            _root: root,
            relay,
            link,
            a,
            b,
            b_probe,
            host,
            session: created.target.session_id,
        }
    }

    /// A's agent reports `state` (its extension's word) and A's observer records the transition
    /// the event socket carries. The report is what A's own read of the session answers with.
    fn report(&self, state: &str, observed: ferryx_agent_control_proto::AgentControlState) {
        self.a
            .session_service()
            .publish_agent_state_for_test(AgentState {
                session_id: self.session.clone(),
                state: state.into(),
                agent: Some("claude".into()),
                provider_session: None,
                detail: None,
                origin: AgentStateOrigin::Agent,
                outcome: None,
                kind: None,
            });
        self.a.remote_state().agent_events.publish(
            crate::agent_control::events::ObservationDraft {
                session_id: self.session.clone(),
                state: observed,
                state_source: ferryx_agent_control_proto::AgentStateSource::Provider,
                tier: ferryx_agent_control_proto::AgentTier::Native,
                prompt_id: None,
                kind: None,
                screen_revision: None,
                workspace_id: None,
                outcome: None,
                lease_expires_at_ms: None,
                interrupted: false,
            },
        );
    }

    fn row(&self) -> Option<ferryx_hub::supervisor::panel_contract::FleetSession> {
        let reference = SessionRef::new(&self.host.host_id, &self.session);
        self.b
            .paired_fleet()
            .expect("B's watcher runs")
            .snapshot()
            .into_iter()
            .find(|row| row.session_ref == reference)
    }

    async fn close(self) {
        for fleet in [self.a.paired_fleet(), self.b.paired_fleet()]
            .into_iter()
            .flatten()
        {
            fleet.stop();
        }
        self.b_probe.abort();
        if let Some(gateway) = self.a.remote_server_handle.lock().take() {
            gateway.stop();
        }
        match self.a.terminal_service().close_session(&self.session).await {
            Ok(()) | Err(crate::terminal::PtyError::SessionNotFound(_)) => {}
            Err(error) => panic!("closing A's session failed: {error:?}"),
        }
        // A's agent-stamp writer writes into A's directory after a batching window.
        let state = Arc::clone(self.a.remote_state());
        ferryx_foundation::blocking::run_blocking(move || {
            state.finish_agent_stamp_writer();
            Ok(())
        })
        .await
        .unwrap();
        self.link.task.abort();
        self.relay.abort();
    }
}

/// The next desktop panel frame for `reference` whose session satisfies `wanted`, within `bound`
/// of `since`; answers the session and how long after `since` it arrived. Frames for the row that
/// do not match are passed over, but a removal fails: B's rows never blank.
async fn row_frame(
    desktop: &mut broadcast::Receiver<DaemonRemoteEvent>,
    reference: &SessionRef,
    since: Instant,
    bound: Duration,
    what: &str,
    wanted: impl Fn(&Value) -> bool,
) -> (Value, Duration) {
    let session = tokio::time::timeout_at(since + bound, async {
        loop {
            match desktop.recv().await {
                Ok(event)
                    if event.event == SUPERVISOR_PANEL_EVENT
                        && event.payload["sessionRef"] == reference.as_str() =>
                {
                    assert_ne!(
                        event.payload["type"], "panel.sessionRemoved",
                        "B blanked the row while waiting for {what}"
                    );
                    if wanted(&event.payload["session"]) {
                        return event.payload["session"].clone();
                    }
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("B's desktop stream closed"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("B's desktop got no {what} frame within {bound:?}"));
    (session, since.elapsed())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_standby_machine_sees_paired_agent_state_changes_live() {
    let machines = Machines::new().await;
    let reference = SessionRef::new(&machines.host.host_id, &machines.session);

    // B is a standby: no hub runs there, so its panel asks for setup.
    assert!(
        crate::hub_runtime::supervisor_panel(machines.b.remote_state())
            .await
            .setup_required,
        "B runs no hub"
    );

    // B's desktop is subscribed before either daemon boots its watcher.
    let mut desktop = machines.b.remote_event_tx.subscribe();
    machines.a.start_paired_fleet();
    machines.b.start_paired_fleet();
    let (a_fleet, b_fleet) = (
        machines.a.paired_fleet().unwrap(),
        machines.b.paired_fleet().unwrap(),
    );
    assert!(
        !Arc::ptr_eq(a_fleet, b_fleet),
        "each daemon owns its own watcher"
    );

    let (seeded, took) = row_frame(
        &mut desktop,
        &reference,
        Instant::now(),
        ATTACH,
        "seeded row",
        |_| true,
    )
    .await;
    assert_eq!(seeded["hostLabel"], "Machine A", "{seeded}");
    eprintln!(
        "T4 seeded state={} after_ms={}",
        seeded["state"],
        took.as_millis()
    );

    for (word, observed, shown) in [
        (
            "working",
            ferryx_agent_control_proto::AgentControlState::Working,
            "working",
        ),
        (
            "waiting",
            ferryx_agent_control_proto::AgentControlState::Blocked,
            "blocked",
        ),
        (
            "idle",
            ferryx_agent_control_proto::AgentControlState::Idle,
            "idle",
        ),
    ] {
        let since = Instant::now();
        machines.report(word, observed);
        let (session, took) = row_frame(&mut desktop, &reference, since, LIVE, shown, |session| {
            session["state"] == shown
        })
        .await;
        assert_eq!(session["stale"], false, "{session}");
        eprintln!("T4 transition={shown} latency_ms={}", took.as_millis());
    }

    // A forced drop of A's socket: B reconnects through the link and the row lives on.
    let before = machines.link.accepted();
    let since = Instant::now();
    machines.link.cut();
    machines.report(
        "working",
        ferryx_agent_control_proto::AgentControlState::Working,
    );
    let (session, took) = row_frame(
        &mut desktop,
        &reference,
        since,
        RECOVER,
        "working after a drop",
        |session| session["state"] == "working" && session["stale"] == false,
    )
    .await;
    assert!(
        machines.link.accepted() > before,
        "B reached A again over a new connection"
    );
    eprintln!(
        "T4 drop_recovered state={} after_ms={}",
        session["state"],
        took.as_millis()
    );

    // A is unreachable: B keeps the row, marked stale.
    let since = Instant::now();
    machines.link.take_down();
    let (session, took) = row_frame(&mut desktop, &reference, since, STALE, "stale", |session| {
        session["stale"] == true
    })
    .await;
    assert_eq!(
        session["state"], "working",
        "a stale row keeps its last state: {session}"
    );
    let row = machines
        .row()
        .expect("B still holds the row while A is unreachable");
    assert!(row.stale);
    eprintln!("T4 stale after_ms={}", took.as_millis());

    // A is reachable again: the row is fresh.
    let since = Instant::now();
    machines.link.restore();
    let (session, took) = row_frame(
        &mut desktop,
        &reference,
        since,
        RECOVER,
        "fresh",
        |session| session["stale"] == false,
    )
    .await;
    assert_eq!(session["state"], "working", "{session}");
    assert!(!machines.row().expect("B holds the row").stale);
    eprintln!("T4 fresh after_ms={}", took.as_millis());

    assert!(
        a_fleet.snapshot().is_empty(),
        "A has no paired hosts, so its own watcher holds no rows"
    );
    machines.close().await;
}
