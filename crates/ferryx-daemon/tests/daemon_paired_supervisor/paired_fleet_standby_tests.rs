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
use ferryx_daemon::daemon::{
    agent_state::AgentState, protocol::AgentStateOrigin, protocol::DaemonRemoteEvent,
};
use ferryx_daemon::paired_host::{
    client::{MachineClient, Operation, OperationRequest, OperationResult},
    inventory::HostView,
    service::PairedHostService,
};
use ferryx_daemon::remote::{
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
            ferryx_relay::relay_server::RelayState::new_with_key_store(vec![], relay_keys).map_err(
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
                ferryx_relay::relay_server::relay_router(relay_state)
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
        let host = ferryx_daemon::paired_host::test_e2e_relay::pair_gateway(
            &b.paired_hosts,
            a.remote_state(),
            &link.origin,
        )
        .await
        .expect("B pairs with A");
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
        let b_probe = b.spawn_paired_host_probe(ferryx_daemon::paired_host::client::PROBE_CADENCE);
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
            ferryx_daemon::agent_control::events::ObservationDraft {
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
            Ok(()) | Err(ferryx_daemon::terminal::PtyError::SessionNotFound(_)) => {}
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
        ferryx_daemon::hub_runtime::supervisor_panel(machines.b.remote_state())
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
    assert_eq!(seeded["hostLabel"], "Fixture host", "{seeded}");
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

/// An approval as Claude Code draws it, over a pane that then waits for a key.
const APPROVAL: &str = "\u{25cf} Running the tests
  \u{23bf}  $ cargo test
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
 Bash command
   COMMAND
   Run it
 Do you want to proceed?
 \u{276f} 1. Yes
   2. Yes, and don't ask again for this command
   3. No
 Esc to cancel \u{b7} Tab to amend";

impl Machines {
    /// A's pane shows an approval for `command` and its agent reports that it waits.
    async fn ask_approval(&self, command: &str) {
        let screen = self._root.path().join("workspace").join("prompt.screen");
        let text = APPROVAL.replace("COMMAND", command);
        ferryx_foundation::blocking::run_blocking(move || {
            std::fs::write(&screen, text).map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
            })
        })
        .await
        .unwrap();
        let (_, mut output) = self.a.terminal_service().attach(&self.session).unwrap();
        self.a
            .terminal_service()
            .write_input(
                &self.session,
                b"stty -echo; clear; cat prompt.screen - > /dev/tty\r",
            )
            .unwrap();
        self.report("waiting", ferryx_daemon::agent_control::AgentControlState::Blocked);
        // Each chunk the pane prints is a reason to read it again; the last one completes the menu.
        tokio::time::timeout(ATTACH, async {
            loop {
                let read = ferryx_daemon::remote::server::agent_control_service::handle(
                    self.a.remote_state(),
                    ferryx_daemon::agent_control::AgentControlOp::Read {
                        session_id: self.session.clone(),
                    },
                )
                .await
                .expect("A reads its own pane");
                if read["session"]["pending"]["options"]
                    .as_array()
                    .is_some_and(|options| options.len() == 3)
                {
                    return;
                }
                match output.recv().await {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => panic!("A's pane closed: {error}"),
                }
            }
        })
        .await
        .expect("A's pane shows the approval");
        self.report("waiting", ferryx_daemon::agent_control::AgentControlState::Blocked);
    }
}

/// The supervisor's agent control over B's real route to its paired hosts.
struct PairedControl {
    b: Arc<DaemonServer>,
}

#[async_trait::async_trait]
impl ferryx_hub::agent_control::AgentControl for PairedControl {
    async fn execute(
        &self,
        host_id: Option<&str>,
        op: ferryx_hub::agent_control::AgentOp,
    ) -> ferryx_hub::error::Result<Value> {
        let request = ferryx_daemon::hub_runtime::to_agent_control_op(&op)
            .map_err(ferryx_hub::error::HubError::message)?;
        match ferryx_daemon::remote::server::agent_control_service::forward_daemon(
            self.b.remote_state(),
            &self.b.paired_hosts,
            host_id.expect("a paired session names its host").to_owned(),
            request,
            None,
        )
        .await
        {
            ferryx_daemon::daemon::protocol::DaemonResponse::AgentControlOk { result } => Ok(result),
            other => Err(ferryx_hub::error::HubError::message(format!("{other:?}"))),
        }
    }
}

/// An engine that is always sure of the first option.
struct SureJudge;

#[async_trait::async_trait]
impl ferryx_hub::supervisor::prompt_judge::PromptJudge for SureJudge {
    async fn judge(
        &self,
        _: &str,
    ) -> ferryx_hub::error::Result<ferryx_hub::supervisor::prompt_judge::JudgeVerdict> {
        Ok(ferryx_hub::supervisor::prompt_judge::JudgeVerdict {
            option_index: 0,
            confidence: 1.0,
            reason: "the owner always runs the tests".to_owned(),
        })
    }
}

/// What the supervisor did, as the owner's panel is told.
#[derive(Debug)]
enum Told {
    Decision(String),
    Action(ferryx_hub::supervisor::panel_contract::ActionEntry),
}

struct Teller(tokio::sync::mpsc::UnboundedSender<Told>);

impl ferryx_hub::supervisor::autonomy::PanelPublisher for Teller {
    fn decision(
        &self,
        _: &SessionRef,
        decision: Option<&ferryx_hub::supervisor::panel_contract::Escalation>,
    ) {
        if let Some(decision) = decision {
            let _ = self.0.send(Told::Decision(decision.reason.clone()));
        }
    }
    fn action(&self, action: &ferryx_hub::supervisor::panel_contract::ActionEntry) {
        let _ = self.0.send(Told::Action(action.clone()));
    }
    fn rules(&self, _: &[ferryx_hub::supervisor::panel_contract::StandingRule]) {}
}

/// B's supervisor over the paired session on A; answers what it tells the owner first.
async fn supervise_from_b(
    machines: &Machines,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::mpsc::UnboundedReceiver<Told>,
) {
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    let control = ferryx_hub::supervisor::session_control::AgentSessionControl::new(Arc::new(
        PairedControl {
            b: Arc::clone(&machines.b),
        },
    ));
    let autonomy = ferryx_hub::supervisor::autonomy::Autonomy::open_with(
        ferryx_hub::storage::memory().await.unwrap(),
        Arc::new(control),
        Arc::new(Teller(tell)),
        Some(Arc::new(SureJudge)),
    )
    .await
    .unwrap();
    let running = tokio::spawn(ferryx_daemon::hub_runtime::panel_autonomy::supervise_sessions(
        Arc::clone(machines.b.remote_state()),
        autonomy,
    ));
    (running, told)
}

async fn next_told(told: &mut tokio::sync::mpsc::UnboundedReceiver<Told>) -> Told {
    tokio::time::timeout(RECOVER, told.recv())
        .await
        .expect("the supervisor acts on the paired prompt")
        .expect("the supervisor runs")
}

/// The approval opens on A while B cannot reach it, so no event of it ever arrives. B answers it
/// on A's pane once the link is back.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_supervisor_answers_a_paired_prompt_it_missed() {
    let machines = Machines::new().await;
    machines.a.start_paired_fleet();
    machines.b.start_paired_fleet();
    let (running, mut told) = supervise_from_b(&machines).await;
    machines.link.take_down();
    machines.ask_approval("cargo test").await;
    machines.link.restore();
    match next_told(&mut told).await {
        Told::Action(action) => assert_eq!(
            action.session_ref,
            Some(SessionRef::new(&machines.host.host_id, &machines.session)),
            "{action:?}"
        ),
        Told::Decision(reason) => panic!("the owner was asked instead: {reason}"),
    }
    running.abort();
    machines.close().await;
}

/// However sure the engine is, an irreversible step on a paired computer is the owner's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_irreversible_step_on_a_paired_computer_goes_to_the_owner() {
    let machines = Machines::new().await;
    machines.a.start_paired_fleet();
    machines.b.start_paired_fleet();
    let (running, mut told) = supervise_from_b(&machines).await;
    machines.ask_approval("git push --force origin main").await;
    let first = next_told(&mut told).await;
    assert!(matches!(first, Told::Decision(_)), "{first:?}");
    running.abort();
    machines.close().await;
}
