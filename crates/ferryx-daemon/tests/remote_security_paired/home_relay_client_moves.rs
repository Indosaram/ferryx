//! The daemon follows assignments of a real control relay with real relay code at both ends.
//!
//! The data-node process is not built yet, so a node here is the relay's own tunnel code behind
//! what the node contract adds for a daemon: a control upgrade without a valid route epoch is
//! refused with `400` before the challenge, the audience is the node's host, and the machine's
//! key is known beforehand because no enrollment token reaches a node.

use super::WAIT;
use super::*;
use crate::paired_host::test_e2e_relay::relay_ready;
use crate::remote::attach_client::load_or_generate_client_attach_identity;
use crate::remote::auth::DevicePermission;
use crate::remote::state::RemoteGatewayState;
use axum::http::StatusCode;
use ferryx_account::relay_routes::{assign_machine_in, register_node_in};
use ferryx_account::{mailer::FileMailer, origin::DeploymentMode, service::AccountState};
use ferryx_relay::relay_server::{relay_router, relay_router_with_account, RelayState};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

const MACHINE: &str = "test-machine";
const HOST: &str = "127.0.0.1";

/// The control channels that reached one relay process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Controls {
    live: usize,
    /// The route epoch each one named, in the order they came.
    opened: Vec<Option<String>>,
}

/// A relay process and the socket in front of it, which counts control channels.
struct Process {
    origin: String,
    controls: watch::Receiver<Controls>,
    _tasks: JoinSet<()>,
}

impl Process {
    async fn start(node: bool, router: impl FnOnce(&str) -> axum::Router) -> Self {
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", front.local_addr().unwrap());
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let router = router(&origin);
        let (seen, controls) = watch::channel(Controls::default());
        let seen = Arc::new(seen);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let service = router.into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(relay, service).await.unwrap();
        });
        tasks.spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((tcp, _)) = front.accept().await {
                connections.spawn(pass(tcp, relay_addr, node, Arc::clone(&seen)));
            }
        });
        Self {
            origin,
            controls,
            _tasks: tasks,
        }
    }

    fn controls(&self) -> Controls {
        self.controls.borrow().clone()
    }
}

/// Passes one connection to the relay unchanged, after looking at its first request.
async fn pass(
    mut tcp: TcpStream,
    relay: SocketAddr,
    node: bool,
    seen: Arc<watch::Sender<Controls>>,
) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match tcp.read_u8().await {
            Ok(byte) => head.push(byte),
            Err(_) => return,
        }
    }
    let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let control = text.starts_with("get /tunnel/control ");
    if control {
        let epoch = text
            .lines()
            .find_map(|line| line.strip_prefix("x-ferryx-route-epoch: "))
            .map(str::to_owned);
        let valid = epoch
            .as_deref()
            .is_some_and(|epoch| epoch.parse::<u64>().is_ok());
        seen.send_modify(|controls| {
            controls.live += 1;
            controls.opened.push(epoch);
        });
        if node && !valid {
            let _ = tcp
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
            seen.send_modify(|controls| controls.live -= 1);
            return;
        }
    }
    let mut upstream = TcpStream::connect(relay).await.unwrap();
    upstream.write_all(&head).await.unwrap();
    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut upstream).await;
    if control {
        seen.send_modify(|controls| controls.live -= 1);
    }
}

/// A daemon with its real gateway, a control relay with a route store, and data nodes.
struct World {
    dir: tempfile::TempDir,
    canonical: Process,
    client: RelayClient,
    state: watch::Receiver<Option<(u64, HomeRelayState)>>,
    gateway: Arc<RemoteGatewayState>,
    terminal: Arc<crate::terminal::TerminalService>,
    registry: crate::worktree::WorkspaceRegistry,
    /// Where the daemon's own gateway listens.
    gateway_origin: String,
    http: reqwest::Client,
    _tasks: JoinSet<()>,
}

/// Relay state that knows the test machine's key and nothing else about it.
fn relay_state(dir: &Path) -> RelayState {
    std::fs::create_dir_all(dir).unwrap();
    let keys = dir.join("machine_keys.json");
    let known = json!({ MACHINE: test_identity().public_key });
    std::fs::write(&keys, known.to_string()).unwrap();
    RelayState::new_with_audience(Vec::new(), keys, HOST).unwrap()
}

impl World {
    async fn start() -> Self {
        crate::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let canonical = Process::start(false, |origin| {
            let mailer = Arc::new(FileMailer::with_dir(dir.path().join("mail")));
            let account = Arc::new(
                AccountState::new(dir.path().join("account"), origin, mailer)
                    .with_deployment_mode(DeploymentMode::SelfHost),
            );
            account.mutate(|_| Ok(())).unwrap();
            relay_router_with_account(
                relay_state(&dir.path().join("canonical")),
                Some(account.account_public_key()),
                Some(account),
            )
        })
        .await;

        let terminal = Arc::new(crate::terminal::TerminalService::new(
            Arc::new(crate::terminal::PtyManager::new()),
            Arc::new(crate::terminal::TerminalOutputHub::default()),
        ));
        let registry = crate::worktree::WorkspaceRegistry::new();
        let gateway = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::clone(&terminal),
            registry.clone(),
            Some(dir.path().join("daemon/config.json")),
            Some(dir.path().join("daemon/auth.json")),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let gateway_origin = format!("http://{address}");
        let router = crate::remote::server::create_remote_router(Arc::clone(&gateway));
        let client = RelayClient::with_identity(&canonical.origin, test_identity(), address)
            .with_auth_manager((*gateway.auth_manager).clone())
            .with_home_route_dir(&dir.path().join("daemon"));
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
        tasks.spawn({
            let client = client.clone();
            async move { client.run().await }
        });
        let world = Self {
            state: client.subscribe_home_state().unwrap(),
            dir,
            canonical,
            client,
            gateway,
            terminal,
            registry,
            gateway_origin,
            http: reqwest::Client::builder().timeout(WAIT).build().unwrap(),
            _tasks: tasks,
        };
        // Control answers an allocation after it handled the frames before it, the saved route
        // among them. An assignment made earlier would get a new epoch when that report arrives.
        relay_ready(&world.client).await.unwrap();
        world
    }

    async fn node(&self, node_id: &str) -> Process {
        let state = relay_state(&self.dir.path().join(node_id));
        let node = Process::start(true, |_| relay_router(state)).await;
        self.register(node_id, &node.origin);
        node
    }

    fn register(&self, node_id: &str, origin: &str) {
        register_node_in(&self.dir.path().join("account"), node_id, origin).unwrap();
    }

    /// What `ferryx-relay route assign` writes. Returns the route epoch.
    fn assign(&self, node_id: &str) -> u64 {
        let account = self.dir.path().join("account");
        assign_machine_in(&account, MACHINE, node_id, 1)
            .unwrap()
            .route_epoch
    }

    /// Waits until the daemon reports `state` to control under `route_epoch`.
    async fn reported(&mut self, route_epoch: u64, state: HomeRelayState) {
        let expected = Some((route_epoch, state));
        tokio::time::timeout(WAIT, self.state.wait_for(|reported| *reported == expected))
            .await
            .expect("the daemon did not report in time")
            .unwrap();
    }

    async fn post(&self, relay: &str, path: &str, token: Option<&str>, body: Value) -> Value {
        let mut request = self.http.post(format!("{relay}{path}")).json(&body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        serde_json::from_str(&text).unwrap()
    }

    /// Where the phone of these tests keeps its attach key.
    fn phone_dir(&self) -> PathBuf {
        self.dir.path().join("phone")
    }

    /// Trades a grant for a device token at the daemon's gateway and returns what the phone keeps:
    /// that token and the machine's attach key.
    async fn pair_phone(&self) -> Value {
        let auth = &self.gateway.auth_manager;
        let phone = load_or_generate_client_attach_identity(&self.phone_dir()).unwrap();
        let body = json!({
            "code": auth.issue_mirror_test_grant(DevicePermission::Control),
            "deviceName": "phone",
            "attachPublicKey": phone.public_key,
        });
        let answer = self
            .post(&self.gateway_origin, "/api/v1/pair/exchange", None, body)
            .await;
        let token = answer["token"].as_str().unwrap();
        assert_eq!(auth.validate_token(token).unwrap().name, "phone");
        // Per-device grant (todo 9): the phone may attach the workspace the
        // fixture focuses, replacing the retired single-desktop-selection lock.
        let device_id = answer["device"]["id"].as_str().unwrap().to_string();
        self.gateway
            .device_grants
            .grant(ferryx_remote_gateway::remote::device_grants::DeviceGrant {
                device_id,
                allowed_workspaces: vec!["ws".to_string()],
                allowed_sessions: None,
                extra_sessions: Vec::new(),
                seeded: true,
                epoch: 0,
            })
            .expect("grant phone workspace");
        answer
    }

    /// Asks `relay` for an end-to-end session. The relay checks the device token with the machine
    /// and announces the session on the machine's control channel there.
    async fn allocate(&self, relay: &Process, phone: &Value) -> String {
        let path = "/api/v1/attach/session?e2e=1";
        let body = json!({ "machineId": MACHINE });
        let answer = self
            .post(&relay.origin, path, phone["token"].as_str(), body)
            .await;
        answer["sessionId"].as_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn after_a_return_to_node_0_one_control_channel_serves_the_earlier_phone() {
    let mut world = World::start().await;
    let a = world.node("node-a").await;
    let mut controls = a.controls.clone();
    let epoch = world.assign("node-a");
    world.reported(epoch, HomeRelayState::Home).await;
    let on_a = Controls {
        live: 1,
        opened: vec![Some(epoch.to_string())],
    };
    assert_eq!(a.controls(), on_a);

    let phone = world.pair_phone().await;
    let returned = world.assign("node-0");
    world.reported(returned, HomeRelayState::Home).await;
    tokio::time::timeout(WAIT, controls.wait_for(|controls| controls.live == 0))
        .await
        .expect("the channel to node-a stays open")
        .unwrap();

    // The directory channel is the one that was opened first, and nothing replaced it.
    let one = Controls {
        live: 1,
        opened: vec![None],
    };
    assert_eq!(world.canonical.controls(), one);
    world.allocate(&world.canonical, &phone).await;
    assert_eq!(world.canonical.controls(), one);
    assert_eq!(a.controls().opened, on_a.opened);
}

/// Numbered output of a real shell in a real PTY, read through relays.
#[cfg(unix)]
mod numbered_output {
    use super::*;
    use crate::paired_host::attach::attach_relay_session;
    use crate::remote::session_transport::proxy_secure_to_gateway;

    const BATCH: u64 = 20;

    type ClientSocket = tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>;

    impl World {
        /// Starts a shell that answers every line of input with [`BATCH`] numbered lines, and
        /// selects it on the desktop so that a paired device may attach.
        fn start_shell(&self) -> String {
            let project = self.dir.path().join("project");
            std::fs::create_dir_all(&project).unwrap();
            self.registry.register("numbers", &project).unwrap();
            let manager = self.registry.manager("numbers").unwrap();
            let mut shell = portable_pty::CommandBuilder::new("/bin/sh");
            shell.cwd(&project);
            shell.args([
                "-c",
                &format!(
                    "stty -echo; echo ready; i=0; while read -r _; do n=0; \
                     while [ $n -lt {BATCH} ]; do n=$((n+1)); i=$((i+1)); echo line-$i; done; done"
                ),
            ]);
            let (session, _output) = self
                .terminal
                .spawn_in_worktree(shell, 80, 24, &manager, &project)
                .unwrap();
            self.gateway
                .set_active_selection(crate::remote::RemoteActiveDesktopSelection {
                    workspace_id: Some("ws".to_string()),
                    session_id: Some(session.clone()),
                    ..Default::default()
                });
            session
        }

        /// Opens a terminal socket through `relay` inside an end-to-end session. No direct path
        /// is offered, so every line crosses that relay.
        async fn attach(&self, relay: &Process, phone: &Value, session: &str) -> ClientSocket {
            let secure = attach_relay_session(
                &relay.origin,
                &self.allocate(relay, phone).await,
                MACHINE,
                phone["machineAttachPublicKey"].as_str().unwrap(),
                phone["enrollmentEpoch"].as_str().unwrap(),
                &self.phone_dir(),
            )
            .await
            .unwrap();
            let (local, tunnel) = tokio::io::duplex(64 * 1024);
            tokio::spawn(proxy_secure_to_gateway(secure, tunnel));
            let mut request = format!("ws://localhost/api/v1/terminal/{session}")
                .into_client_request()
                .unwrap();
            let token = phone["token"].as_str().unwrap();
            let bearer = format!("Bearer {token}").parse().unwrap();
            request.headers_mut().insert("authorization", bearer);
            let upgraded = tokio_tungstenite::client_async(request, local).await;
            upgraded.unwrap().0
        }

        async fn stop_shell(&self, session: &str) {
            self.terminal.close_session(session).await.unwrap();
        }
    }

    /// The complete lines of a terminal socket, one at a time.
    struct Lines {
        socket: ClientSocket,
        unread: Vec<u8>,
    }

    impl Lines {
        fn new(socket: ClientSocket) -> Self {
            Self {
                socket,
                unread: Vec::new(),
            }
        }

        async fn next(&mut self) -> String {
            loop {
                if let Some(end) = self.unread.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = self.unread.drain(..=end).collect();
                    return String::from_utf8_lossy(&line).trim_end().to_owned();
                }
                let frame = tokio::time::timeout(WAIT, self.socket.next()).await;
                match frame
                    .expect("no output")
                    .expect("the session ended")
                    .unwrap()
                {
                    // An escape sequence that ends with BEL heads every frame.
                    Message::Binary(frame) => {
                        let head = frame.iter().position(|byte| *byte == 0x07).unwrap();
                        self.unread.extend_from_slice(&frame[head + 1..]);
                    }
                    Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {}
                    other => panic!("the session ended: {other:?}"),
                }
            }
        }

        async fn next_number(&mut self) -> u64 {
            loop {
                let line = self.next().await;
                if let Some((_, number)) = line.rsplit_once("line-") {
                    return number.parse().unwrap();
                }
            }
        }
    }

    /// Asks for batch after batch until stopped, and checks that every number comes once and in
    /// order.
    struct Stream {
        lines: watch::Receiver<u64>,
        stop: oneshot::Sender<()>,
        task: tokio::task::JoinHandle<(u64, Vec<String>)>,
    }

    impl Stream {
        async fn start(socket: ClientSocket) -> Self {
            let mut output = Lines::new(socket);
            while !output.next().await.ends_with("ready") {}
            let (progress, lines) = watch::channel(0);
            let (stop, mut stopped) = oneshot::channel();
            let task = tokio::spawn(async move {
                let mut last = 0;
                let mut faults = Vec::new();
                while stopped.try_recv().is_err() {
                    let input = Message::Binary(b"\n".to_vec().into());
                    output.socket.send(input).await.unwrap();
                    let batch_end = last + BATCH;
                    while last < batch_end {
                        let number = output.next_number().await;
                        if number != last + 1 {
                            faults.push(format!("line {number} came after line {last}"));
                        }
                        last = number;
                    }
                    progress.send_replace(last);
                }
                output.socket.close(None).await.unwrap();
                (last, faults)
            });
            Self { lines, stop, task }
        }

        /// Waits for two more batches, so output flowed after this call, and returns the last line.
        async fn progress(&mut self) -> u64 {
            let from = *self.lines.borrow();
            let more = self.lines.wait_for(|last| *last >= from + 2 * BATCH);
            *tokio::time::timeout(WAIT, more).await.unwrap().unwrap()
        }

        async fn finish(self) -> u64 {
            self.stop.send(()).unwrap();
            let (last, faults) = tokio::time::timeout(WAIT, self.task)
                .await
                .unwrap()
                .unwrap();
            println!(
                "QA lines received: {last}, missing or duplicated: {}",
                faults.len()
            );
            assert_eq!(faults, [""; 0]);
            last
        }
    }

    #[tokio::test]
    async fn qa_numbered_output_survives_a_move_from_a_to_b() {
        let mut world = World::start().await;
        let a = world.node("node-a").await;
        let b = world.node("node-b").await;
        let shell = world.start_shell();
        let phone = world.pair_phone().await;
        let first = world.assign("node-a");
        world.reported(first, HomeRelayState::Home).await;
        let mut stream = Stream::start(world.attach(&a, &phone, &shell).await).await;
        println!(
            "QA streaming over node-a, epoch {first}, line {}",
            stream.progress().await
        );

        let second = world.assign("node-b");
        println!("QA assigned to node-b at line {}", stream.progress().await);
        world.reported(second, HomeRelayState::Home).await;
        println!(
            "QA node-b admitted the machine, epoch {second}, at line {}",
            *stream.lines.borrow()
        );
        println!(
            "QA the session on node-a goes on, line {}",
            stream.progress().await
        );

        // A new session goes to B while the old one is still open on A.
        let mut newer = Lines::new(world.attach(&b, &phone, &shell).await);
        let opened_at = stream.progress().await;
        while newer.next_number().await <= opened_at {}
        println!("QA a new session on node-b sees output after line {opened_at}");
        for (relay, epoch) in [
            (&world.canonical, None),
            (&a, Some(first.to_string())),
            (&b, Some(second.to_string())),
        ] {
            let controls = Controls {
                live: 1,
                opened: vec![epoch],
            };
            assert_eq!(relay.controls(), controls);
        }
        let last = stream.finish().await;
        assert!(last > opened_at);
        world.stop_shell(&shell).await;
    }

    #[tokio::test]
    async fn qa_an_unreachable_node_leaves_the_canonical_channel_usable() {
        let mut world = World::start().await;
        let shell = world.start_shell();
        let phone = world.pair_phone().await;
        let socket = world.attach(&world.canonical, &phone, &shell).await;
        let mut stream = Stream::start(socket).await;
        println!(
            "QA streaming over the canonical relay, line {}",
            stream.progress().await
        );

        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        world.register("node-x", &origin);
        let epoch = world.assign("node-x");
        let mut route = world.client.home_route().unwrap();
        let assigned = |route: &Option<HomeRoute>| {
            route
                .as_ref()
                .is_some_and(|route| route.route_epoch == epoch)
        };
        tokio::time::timeout(WAIT, route.wait_for(assigned))
            .await
            .unwrap()
            .unwrap();
        println!(
            "QA the daemon took the route to unreachable {origin}, epoch {epoch}, at line {}",
            stream.progress().await
        );
        // The canonical relay takes sessions of a phone and of the daemon itself before the
        // fallback and after it.
        let during = world.attach(&world.canonical, &phone, &shell).await;
        world.client.allocate_opaque_session().await.unwrap();
        world.reported(epoch, HomeRelayState::Fallback).await;
        println!(
            "QA the daemon reported fallback at line {}",
            *stream.lines.borrow()
        );
        let after = world.attach(&world.canonical, &phone, &shell).await;
        world.client.allocate_opaque_session().await.unwrap();
        let opened_at = stream.progress().await;
        for viewer in [during, after] {
            let mut viewer = Lines::new(viewer);
            while viewer.next_number().await <= opened_at {}
        }
        println!(
            "QA sessions opened before and after the fallback see output after line {opened_at}"
        );

        let one = Controls {
            live: 1,
            opened: vec![None],
        };
        assert_eq!(world.canonical.controls(), one);
        assert!(world.client.control_channel_accepted());
        let health = world.client.control_health();
        assert_eq!(health.relay_reconnect_count, 0);
        assert_eq!(health.relay_last_disconnect_at, None);
        println!(
            "QA relay health: {}",
            serde_json::to_string(&health).unwrap()
        );
        stream.finish().await;
        world.stop_shell(&shell).await;
    }
}
