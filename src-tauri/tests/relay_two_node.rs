//! Control and two data nodes as real processes, with this build's daemon code, desktop client and
//! web client.
//!
//! `m0` stays on control's own relay, `node-0`. `m1` has its home on `node-1` and `m2` on `node-2`.

#[allow(unused_imports)]
use crate::support::relay_base_client as base_client;
#[allow(unused_imports)]
use crate::support::relay_clients as clients;
#[allow(unused_imports)]
use crate::support::relay_suite as suite;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use ferryx_account::billing::entitlement::{FREE_HOSTS, GRACE_SECS};
use ferryx_account::store::{
    now_secs, token_hash, AccountStore, BillingStateRecord, MachineRecord, SessionRecord,
    UserRecord,
};
use ferryx_lib::account::enroll_client::{AccountEnrollmentRecord, ACCOUNT_ENROLLMENT_FILE};
use ferryx_lib::remote::attach_identity::{
    generate_attach_identity, load_or_generate_canonical_attach_identity,
};
use ferryx_lib::remote::auth::{
    load_or_generate_machine_identity, sign_control_challenge, MachineIdentity,
};
use ferryx_lib::remote::protocol::{
    ControlAuth, ControlAuthResponse, ControlChallenge, HomeRelayState, HomeRoute,
    ROUTE_EPOCH_HEADER,
};
use ferryx_lib::remote::relay_client::{HomeRouteRefusal, RelayClient};
use ferryx_lib::remote::server::create_remote_router;
use ferryx_lib::remote::state::RemoteGatewayState;
use ferryx_lib::terminal::service::TerminalService;
use ferryx_lib::worktree::WorkspaceRegistry;
use futures_util::{SinkExt as _, StreamExt as _};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest as _, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use clients::{Desktop, Gateway, Live, MachineKey, Numbers, Phone, DATA};
use suite::{answer, evidence, free_port, http, relay_bin, until, Control, Process, DIAL, WAIT};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The account session of the owner of every machine here.
const LOGIN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// Looks like an account session, but no relay has ever seen it.
const STRANGER: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
/// A machine whose home is lost must be usable through `node-0` within this time.
const RECOVERY: Duration = Duration::from_secs(120);
/// A suspension or a revocation must have closed access within this time.
const CLOSING: Duration = Duration::from_secs(60);

/// Outage tests override the node's `FRESH` (8 s) and `STREAM_SILENCE_LIMIT` (6 s) timers so
/// crossing both thresholds takes 10 s instead of 65 s while exercising the same state machine.
const OUTAGE_NODE_ENV: [(&str, &str); 2] = [
    ("FERRYX_RELAY_NODE_FRESH_SECS", "8"),
    ("FERRYX_RELAY_NODE_STREAM_SILENCE_SECS", "6"),
];
const FAST_KILL_CONTROL_ENV: [(&str, &str); 2] = [
    ("FERRYX_RELAY_NODE_SILENCE_SECS", "9"),
    ("FERRYX_RELAY_NODE_RECOVERY_CHECK_SECS", "1"),
];
const FAST_KILL_NODE_ENV: [(&str, &str); 1] = [("FERRYX_RELAY_NODE_HEARTBEAT_SECS", "3")];
/// Silent node-loss must outlast `ResumeConfig::client()` (25 s) so Desktop resets its session,
/// while avoiding the remaining 20 s of idle/connect timeout margin after the 28 s mark.
const SILENT_LOSS_CONTROL_ENV: [(&str, &str); 2] = [
    ("FERRYX_RELAY_NODE_SILENCE_SECS", "30"),
    ("FERRYX_RELAY_NODE_RECOVERY_CHECK_SECS", "1"),
];
const SILENT_LOSS_DAEMON_TIMEOUTS: (Duration, Duration, Duration) = (
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(28),
);
const FAST_DAEMON_CONTROL_TIMEOUTS: (Duration, Duration, Duration) = (
    Duration::from_secs(2),
    Duration::from_secs(2),
    Duration::from_secs(6),
);
const STALE: Duration = Duration::from_secs(10);

/// The first 16 bytes of a request tell what it is for. No HTTP request is shorter.
type Head = [u8; 16];
const CONTROL_CHANNEL: &Head = b"GET /tunnel/cont";
const DATA_CHANNEL: &Head = b"GET /tunnel/data";
/// Only a request that control passes on to a node has this header.
const FORWARDED: &[u8] = b"\r\nx-ferryx-relay-forward: ";

/// Which connections of a [`Wire`] lose their traffic.
#[derive(Clone, Copy, PartialEq)]
enum Loss {
    Nothing,
    /// New connections are closed at once. The open ones lose nothing.
    Dials,
    Daemons,
    Everything,
}

/// A TCP path to a local port that can lose traffic without closing a socket: from then on nothing
/// passes in either direction, and new connections are accepted and lead nowhere.
struct Wire {
    origin: String,
    loss: watch::Sender<Loss>,
    heads: Arc<Mutex<Vec<Head>>>,
    forwarded: Arc<AtomicUsize>,
    _connections: JoinSet<()>,
}

impl Wire {
    async fn to(port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (loss, lost) = watch::channel(Loss::Nothing);
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        let forwarded = Arc::new(AtomicUsize::new(0));
        let passed = Arc::clone(&forwarded);
        let mut connections = JoinSet::new();
        connections.spawn(async move {
            let mut carried = JoinSet::new();
            while let Ok((near, _)) = listener.accept().await {
                if *lost.borrow() == Loss::Dials {
                    continue;
                }
                let (seen, passed) = (Arc::clone(&seen), Arc::clone(&passed));
                carried.spawn(carry(near, port, lost.clone(), seen, passed));
            }
        });
        Self {
            origin,
            loss,
            heads,
            forwarded,
            _connections: connections,
        }
    }

    fn lose(&self, loss: Loss) {
        self.loss.send_replace(loss);
    }

    /// How many connections whose first request begins with `head` came this way.
    fn count(&self, head: &Head) -> usize {
        let heads = self.heads.lock().unwrap();
        heads.iter().filter(|seen| *seen == head).count()
    }

    /// How many requests control passed on this way, on whichever connection.
    fn forwarded(&self) -> usize {
        self.forwarded.load(Ordering::SeqCst)
    }
}

async fn carry(
    mut near: TcpStream,
    port: u16,
    mut loss: watch::Receiver<Loss>,
    heads: Arc<Mutex<Vec<Head>>>,
    forwarded: Arc<AtomicUsize>,
) {
    let mut head = [0; 16];
    if near.read_exact(&mut head).await.is_err() {
        return;
    }
    heads.lock().unwrap().push(head);
    let Ok(mut far) = TcpStream::connect(("127.0.0.1", port)).await else {
        return;
    };
    let is_daemon = [CONTROL_CHANNEL, DATA_CHANNEL].contains(&&head);
    let is_lost = |loss: &Loss| match loss {
        Loss::Nothing | Loss::Dials => false,
        Loss::Daemons => is_daemon,
        Loss::Everything => true,
    };
    let carried = async {
        far.write_all(&head).await?;
        let (mut asks, mut answers) = near.split();
        let (mut answered, mut asked) = far.split();
        let there = async {
            let mut buffer = vec![0; 16 * 1024];
            // The end of what was passed on, because a header can come in two reads.
            let mut recent = Vec::new();
            loop {
                let read = asks.read(&mut buffer).await?;
                if read == 0 {
                    return asked.shutdown().await;
                }
                recent.extend_from_slice(&buffer[..read]);
                let found = recent.windows(FORWARDED.len()).filter(|w| *w == FORWARDED);
                forwarded.fetch_add(found.count(), Ordering::SeqCst);
                recent.drain(..recent.len().saturating_sub(FORWARDED.len() - 1));
                asked.write_all(&buffer[..read]).await?;
            }
        };
        let back = async {
            tokio::io::copy(&mut answered, &mut answers).await?;
            answers.shutdown().await
        };
        tokio::try_join!(there, back)
    };
    tokio::select! {
        biased;
        _ = loss.wait_for(is_lost) => {}
        _ = carried => return,
    }
    // Both sockets stay open for as long as the wire exists, and nobody reads them.
    std::future::pending().await
}

/// A data node. Clients and daemons reach it through `front`, and it reaches control through
/// `uplink`.
struct Node {
    id: &'static str,
    front: Wire,
    uplink: Wire,
    process: Option<Process>,
}

impl Node {
    async fn start_with_env(
        control: &Control,
        id: &'static str,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let port = free_port();
        let (front, uplink) = (Wire::to(port).await, Wire::to(control.port).await);
        let process = control.node_with_env(id, &front.origin, port, &uplink.origin, extra_env);
        let process = Some(process.await);
        Self {
            id,
            front,
            uplink,
            process,
        }
    }
}

/// This build's daemon side in this process: a gateway and the relay client in front of it.
struct Machine {
    record_id: String,
    identity: MachineIdentity,
    gateway: Gateway,
    client: RelayClient,
    /// A device that is paired with the machine.
    phone: Phone,
    _tasks: JoinSet<()>,
}

impl Machine {
    /// Enrolls a machine, connects it to control and pairs a phone with it.
    async fn start_with_timeouts(
        name: &str,
        dir: &Path,
        control: &Control,
        control_timeouts: Option<(Duration, Duration, Duration)>,
    ) -> Self {
        let home = dir.join(name);
        std::fs::create_dir_all(&home).unwrap();
        let identity = load_or_generate_machine_identity(&home).unwrap();
        // Every machine in this process has the attach key and the epoch of this process.
        let attach_public_key = load_or_generate_canonical_attach_identity()
            .unwrap()
            .public_key;
        let record_id = format!("rec-{name}");
        enroll(
            dir,
            MachineRecord {
                machine_record_id: record_id.clone(),
                owner_user_id: "u1".into(),
                machine_id: identity.machine_id.clone(),
                display_name: name.into(),
                public_key: identity.public_key.clone(),
                attach_public_key: attach_public_key.clone(),
                relay_origin: control.origin.clone(),
                platform: "linux".into(),
                enrollment_epoch: 1,
                enrolled_at: 1,
                last_seen_at: 1,
                device_key: None,
            },
        );

        let state = RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            Some(home.join("remote-access.json")),
            Some(home.join("auth.json")),
        );
        let auth = Arc::clone(&state.auth_manager);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let gateway = Gateway {
            origin: format!("http://{address}"),
            auth,
        };
        let router = create_remote_router(Arc::new(state));
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let service = router.into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(listener, service).await.unwrap();
        });
        let mut client = RelayClient::with_identity(&control.origin, identity.clone(), address)
            .with_auth_manager((*gateway.auth).clone())
            .with_home_route_dir(&home);
        if let Some((connect, ping, idle)) = control_timeouts {
            client = client.with_control_timeouts(connect, ping, idle);
        }
        let running = client.clone();
        tasks.spawn(async move { running.run().await });
        let mut admission = client.subscribe_lease_capability();
        timeout(WAIT, admission.wait_for(Option::is_some))
            .await
            .unwrap_or_else(|_| {
                let reason = client.last_control_close_reason();
                panic!("control did not admit {name}: {reason:?}")
            })
            .unwrap();

        let key = MachineKey {
            machine_id: identity.machine_id.clone(),
            attach_public_key,
            enrollment_epoch: "1".into(),
        };
        let phone = pair(&gateway, &key).await;
        Self {
            record_id,
            identity,
            gateway,
            client,
            phone,
            _tasks: tasks,
        }
    }

    fn id(&self) -> &str {
        &self.identity.machine_id
    }

    fn route(&self) -> HomeRoute {
        let route = self.client.home_route().unwrap().borrow().clone();
        route.expect("the machine has a home route")
    }
}

/// Pairs a phone with the machine behind `gateway`.
async fn pair(gateway: &Gateway, machine: &MachineKey) -> Phone {
    let paired = Phone::pair(gateway, "phone", generate_attach_identity(), machine).await;
    paired.expect("the phone must pair")
}

/// What one relay answers to a request for an encrypted session, as every current client sends it.
async fn allocate(relay: &str, bearer: &str, machine_id: &str) -> Result<Value, String> {
    let request = http()
        .post(format!("{relay}/api/v1/attach/session?e2e=1"))
        .bearer_auth(bearer)
        .json(&json!({ "machineId": machine_id }));
    answer(request).await
}

/// Allocates an encrypted session at one relay and returns its id.
async fn attach(relay: &str, bearer: &str, machine_id: &str) -> Result<String, String> {
    let session = allocate(relay, bearer, machine_id).await?;
    let id = session["sessionId"].as_str().ok_or("no session id")?;
    Ok(id.into())
}

/// Opens a session at `relay` and nowhere else, and reads numbers through it. The `bearer` pays
/// for the session: the token of the phone or an account session.
async fn open(phone: &Phone, relay: &str, bearer: &str, numbers: &Numbers) -> Result<Live, String> {
    let dial = async {
        let id = attach(relay, bearer, &phone.machine.machine_id).await?;
        let url = format!("{relay}/tunnel/opaque/{id}").replacen("http", "ws", 1);
        let (socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .map_err(|error| format!("the tunnel did not open: {error}"))?;
        let mut live = phone.count(socket, &id, numbers.port).await?;
        live.advance(1).await?;
        Ok(live)
    };
    let opened = timeout(DIAL, dial).await;
    opened.unwrap_or_else(|_| Err(format!("no session within {DIAL:?}")))
}

struct World {
    control: Control,
    node1: Node,
    node2: Node,
    m0: Machine,
    m1: Machine,
    m2: Machine,
    numbers: Numbers,
    dir: tempfile::TempDir,
}

impl World {
    async fn start() -> Self {
        Self::start_configured(&[], &[], None).await
    }

    async fn start_with_node_env(extra_env: &[(&str, &str)]) -> Self {
        Self::start_configured(&[], extra_env, None).await
    }

    async fn start_configured(
        control_env: &[(&str, &str)],
        node_env: &[(&str, &str)],
        control_timeouts: Option<(Duration, Duration, Duration)>,
    ) -> Self {
        LazyLock::force(&PROCESS);
        let dir = tempfile::tempdir().unwrap();
        change(dir.path(), |store| {
            let user = UserRecord {
                user_id: "u1".into(),
                email: "u1@example.com".into(),
                created_at: now_secs(),
            };
            store.users.insert("u1".into(), user);
            let session = SessionRecord {
                user_id: "u1".into(),
                expires_at: now_secs() + 3600,
            };
            store.sessions.insert(token_hash(LOGIN), session);
        });
        let control = Control::start_with_env(&relay_bin(), dir.path(), control_env).await;
        let node1 = Node::start_with_env(&control, "node-1", node_env).await;
        let node2 = Node::start_with_env(&control, "node-2", node_env).await;
        let m0 = Machine::start_with_timeouts("m0", dir.path(), &control, control_timeouts).await;
        let m1 = Machine::start_with_timeouts("m1", dir.path(), &control, control_timeouts).await;
        let m2 = Machine::start_with_timeouts("m2", dir.path(), &control, control_timeouts).await;
        let world = Self {
            control,
            node1,
            node2,
            m0,
            m1,
            m2,
            numbers: Numbers::serve().await,
            dir,
        };
        world.assign(&world.m1, "node-1").await.unwrap();
        world.assign(&world.m2, "node-2").await.unwrap();
        tokio::join!(
            world.homed(&world.m1, &world.node1),
            world.homed(&world.m2, &world.node2),
        );
        world
    }

    async fn assign(&self, machine: &Machine, node_id: &str) -> Result<Value, String> {
        let command = ["route", "assign", machine.id(), node_id];
        self.control.admin(&command).await
    }

    /// Waits until clients are told that `node` is the machine's home.
    async fn homed(&self, machine: &Machine, node: &Node) {
        let home = Some(node.front.origin.as_str());
        self.control.homed(LOGIN, machine.id(), home).await;
    }

    /// Waits until the machine has taken `node-0` as its home and clients are told of no other.
    async fn returned(&self, machine: &Machine) {
        until("the return to node-0", RECOVERY, async || {
            let health = machine.client.control_health();
            let is_home = health.relay_home_state == Some(HomeRelayState::Home);
            match health.relay_home_node.as_deref() {
                Some("node-0") if is_home => Ok(()),
                _ => Err(format!("{health:?}")),
            }
        })
        .await;
        self.control.homed(LOGIN, machine.id(), None).await;
    }

    /// Opens a session for the machine's phone, which shows its device token.
    async fn dial(&self, machine: &Machine, relay: &str) -> Result<Live, String> {
        let phone = &machine.phone;
        open(phone, relay, &phone.token, &self.numbers).await
    }

    /// Pairs this build's desktop client with `m1`.
    async fn desktop(&self) -> Desktop {
        let (dir, m1) = (self.dir.path().join("desktop"), &self.m1);
        let relay = &self.control.origin;
        let desktop = Desktop::pair(&dir, relay, LOGIN, &m1.gateway, &m1.phone.machine).await;
        desktop.expect("the desktop must pair")
    }

    /// Starts this build's web client with `m1` and returns once its terminal is open at the home.
    /// It writes RECOVERED when it has a working terminal again after that one ended.
    /// `env` selects another variant of the check.
    async fn web_client(&self, env: &[(&str, &str)]) -> Process {
        let machine = &self.m1.phone.machine;
        let mut bun = Command::new("bun");
        bun.args(["run", "src/remote/relayHomeLoss.check.ts"])
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui"))
            .env("CHECK_RELAY_ORIGIN", &self.control.origin)
            .env("CHECK_HOME_ORIGIN", &self.node1.front.origin)
            .env("CHECK_MACHINE_ID", &machine.machine_id)
            .env("CHECK_MACHINE_KEY", &machine.attach_public_key)
            .env("CHECK_ENROLLMENT_EPOCH", &machine.enrollment_epoch)
            .env("CHECK_NUMBERS_PORT", self.numbers.port.to_string())
            .env("CHECK_LOGIN", LOGIN)
            .env("CHECK_GATEWAY_ORIGIN", &self.m1.gateway.origin)
            .env("CHECK_GRANT", self.m1.gateway.grant(None))
            .envs(env.iter().copied())
            .kill_on_drop(true);
        Process::start("web", bun, "OPEN").await
    }
}

/// What every world in this process shares: the enrollment of its machines, and a log of what the
/// daemons do.
static PROCESS: LazyLock<()> = LazyLock::new(|| {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let record = AccountEnrollmentRecord {
        account_id: "u1".into(),
        machine_record_id: String::new(),
        account_origin: String::new(),
        relay_origin: String::new(),
        enrollment_epoch: "1".into(),
        enrolled_at: 1,
        device_key_omitted: true,
    };
    let path = DATA.join("remote").join(ACCOUNT_ENROLLMENT_FILE);
    std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
});

/// Changes the account store of the control relay in `dir`.
fn change(dir: &Path, change: impl FnOnce(&mut AccountStore)) {
    AccountStore::mutate_transaction(&dir.join("account"), |store| {
        change(store);
        Ok::<_, String>(())
    })
    .unwrap();
}

fn enroll(dir: &Path, record: MachineRecord) {
    change(dir, |store| {
        let id = record.machine_record_id.clone();
        store.machines.insert(id, record);
    });
}

async fn receive<T: DeserializeOwned>(socket: &mut Socket) -> Result<T, String> {
    loop {
        let message = timeout(WAIT, socket.next()).await;
        match message.map_err(|_| "no frame came")? {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text).map_err(|error| error.to_string())
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => return Err(format!("expected a text frame, got {other:?}")),
        }
    }
}

/// Signs `identity` in on the control channel of the node at `origin`, under `route_epoch`.
async fn sign_in(origin: &str, identity: &MachineIdentity, route_epoch: u64) -> Result<(), String> {
    let url = format!("{origin}/tunnel/control").replacen("http", "ws", 1);
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert(ROUTE_EPOCH_HEADER, route_epoch.into());
    let dialed = tokio_tungstenite::connect_async(request).await;
    let (mut socket, _) = dialed.map_err(|error| error.to_string())?;
    let challenge: ControlChallenge = receive(&mut socket).await?;
    let audience = challenge.audience.ok_or("the node announced no audience")?;
    let timestamp = challenge.timestamp;
    let auth = ControlAuth {
        enrollment_token: None,
        machine_id: identity.machine_id.clone(),
        display_name: identity.display_name.clone(),
        public_key: identity.public_key.clone(),
        signature: sign_control_challenge(identity, &audience, &challenge.nonce, timestamp)?,
        timestamp,
        device_key: None,
    };
    let auth = serde_json::to_string(&auth).unwrap();
    let sent = socket.send(Message::Text(auth.into())).await;
    sent.map_err(|error| error.to_string())?;
    let response: ControlAuthResponse = receive(&mut socket).await?;
    match response.success {
        true => Ok(()),
        false => Err(response.error.unwrap_or_default()),
    }
}

/// Waits until the relay answers new sessions with `refusal`.
async fn refused(relay: &str, bearer: &str, machine: &Machine, refusal: &str) {
    until(
        &format!("{refusal} from {relay}"),
        CLOSING,
        async || match attach(relay, bearer, machine.id()).await {
            Err(answer) if answer == refusal => Ok(()),
            Err(answer) => Err(answer),
            Ok(_) => Err("a session".into()),
        },
    )
    .await;
}

/// Waits until an open session has ended and returns the seconds since `started`.
async fn ended(session: &mut Live, limit: Duration, started: Instant) -> f64 {
    let ended = timeout(limit, session.end()).await;
    let reason = ended.unwrap_or_else(|_| panic!("the session is still open after {limit:?}"));
    println!("QA: an open session ended: {reason}");
    started.elapsed().as_secs_f64()
}

/// The sockets a test binds to port 0 while a relay starts must not take that relay's port.
#[test]
fn a_port_kept_for_a_relay_is_outside_the_ports_an_os_gives_out() {
    let ports: Vec<u16> = (0..64).map(|_| free_port()).collect();
    assert!(ports.iter().all(|port| *port < 32_768), "{ports:?}");
    let distinct: std::collections::HashSet<&u16> = ports.iter().collect();
    assert_eq!(distinct.len(), ports.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn every_client_reaches_a_homed_machine() {
    let world = World::start().await;
    let (m1, front) = (&world.m1, &world.node1.front);
    let relay = world.control.origin.as_str();

    let session = allocate(relay, &m1.phone.token, m1.id()).await.unwrap();
    assert_eq!(session["homeOrigin"], json!(front.origin));
    assert_eq!(session["routeEpoch"], json!(m1.route().route_epoch));

    let mut home = world.dial(m1, &front.origin).await.unwrap();
    home.advance(50).await.unwrap();

    let desktop = world.desktop().await;
    let mut desktop = desktop.open(world.numbers.port).await.unwrap();
    desktop.advance(50).await.unwrap();

    // An old client dials only the canonical relay, which passes its session on to the home.
    let old = pair(&m1.gateway, &m1.phone.machine).await;
    let before = front.forwarded();
    let session = base_client::open(relay, &old, world.numbers.port).await;
    session.unwrap().advance(50).await.unwrap();
    assert!(front.forwarded() > before, "control forwards to the home");
    for refuser in [relay, front.origin.as_str()] {
        for (request, answer) in base_client::plaintext(refuser, &old).await {
            assert_eq!(answer, "426 E2E_REQUIRED", "{request} at {refuser}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_keeps_open_sessions_and_retires_the_old_epoch() {
    let world = World::start().await;
    let (m1, node1, node2) = (&world.m1, &world.node1, &world.node2);
    let relay = world.control.origin.as_str();
    let mut at_home = world.dial(m1, &node1.front.origin).await.unwrap();
    let mut forwarded = world.dial(m1, relay).await.unwrap();
    let old_route = m1.route();

    world.assign(m1, node2.id).await.unwrap();
    world.homed(m1, node2).await;
    let route = m1.route();
    assert!(route.route_epoch > old_route.route_epoch);

    // Both began before the move and miss no number.
    at_home.advance(100).await.unwrap();
    forwarded.advance(100).await.unwrap();
    let mut moved = world.dial(m1, &node2.front.origin).await.unwrap();
    moved.advance(50).await.unwrap();
    refused(&node1.front.origin, LOGIN, m1, "409 HOME_RELAY_MOVED").await;

    // An epoch is taken once: neither the old route nor a second offer of the present one counts.
    for presented in [old_route.route_epoch, route.route_epoch] {
        let offer = HomeRoute {
            route_epoch: presented,
            ..old_route.clone()
        };
        let stale = HomeRouteRefusal::StaleEpoch {
            current: route.route_epoch,
            presented,
        };
        assert_eq!(m1.client.offer_home_route(offer), Err(stale));
    }
    let origin = &node2.front.origin;
    let stale = sign_in(origin, &m1.identity, old_route.route_epoch).await;
    let refusal = stale.expect_err("the node must refuse the old epoch");
    assert!(refusal.contains("ROUTE_STALE_EPOCH"), "{refusal}");
    moved.advance(50).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_moves_machines_to_its_target_and_ends_no_session() {
    let world = World::start().await;
    let (m1, m2) = (&world.m1, &world.m2);
    let relay = world.control.origin.as_str();
    let mut on_1 = world.dial(m1, &world.node1.front.origin).await.unwrap();
    let mut on_2 = world.dial(m2, &world.node2.front.origin).await.unwrap();

    let drain = ["node", "drain", "node-1", "node-2"];
    let ordered = world.control.admin(&drain).await.unwrap();
    assert_eq!(ordered["node"]["drain"]["targetNodeId"], "node-2");
    world.homed(m1, &world.node2).await;
    let refusal = world.assign(m1, "node-1").await;
    let refusal = refusal.expect_err("a draining node must take no machine");
    assert!(refusal.contains("NODE_DRAINING"), "{refusal}");

    // Without a target the machines go to node-0.
    let drain = ["node", "drain", "node-2"];
    let ordered = world.control.admin(&drain).await.unwrap();
    assert_eq!(ordered["node"]["drain"]["targetNodeId"], "node-0");
    world.returned(m1).await;
    world.returned(m2).await;
    for machine in [m1, m2] {
        let mut session = world.dial(machine, relay).await.unwrap();
        session.advance(50).await.unwrap();
    }
    on_1.advance(100).await.unwrap();
    on_2.advance(100).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_node_costs_only_its_own_machines() {
    let (killed, silent) = tokio::join!(lose_the_home(false), lose_the_home(true));
    evidence(
        "node-kill.json",
        &json!({ "SIGKILL": killed, "trafficDropped": silent }),
    );
}

/// Loses `m1`'s home, by SIGKILL or `silently`: with all of its traffic dropped and no socket
/// closed. Returns how long each client of `m1` was without a session.
async fn lose_the_home(silently: bool) -> Value {
    let mut world = if silently {
        World::start_configured(
            &SILENT_LOSS_CONTROL_ENV,
            &[],
            Some(SILENT_LOSS_DAEMON_TIMEOUTS),
        )
        .await
    } else {
        World::start_configured(&FAST_KILL_CONTROL_ENV, &FAST_KILL_NODE_ENV, None).await
    };
    let relay = world.control.origin.clone();
    let desktop = world.desktop().await;
    let mut on_desktop = desktop.open(world.numbers.port).await.unwrap();
    on_desktop.advance(50).await.unwrap();
    let mut web = world.web_client(&[]).await;
    let mut neighbour = world.dial(&world.m2, &world.node2.front.origin).await;
    let neighbour = neighbour.as_mut().unwrap();
    let connections = |world: &World| {
        let health = world.m2.client.control_health();
        let home_channels = world.node2.front.count(CONTROL_CHANNEL);
        (home_channels, health.relay_reconnect_count)
    };
    let before = connections(&world);

    let lost = Instant::now();
    if silently {
        world.node1.front.lose(Loss::Everything);
        world.node1.uplink.lose(Loss::Everything);
    } else {
        world.node1.process.take().unwrap().kill().await;
    }
    let world = &world;
    let on_phone = async {
        let session = async || world.dial(&world.m1, &relay).await;
        let (mut session, _) = until("a session at node-0", RECOVERY, session).await;
        session.advance(50).await.unwrap();
        lost.elapsed()
    };
    let on_desktop = async {
        if silently {
            // The machine notices a silent node too late to keep the session: it is reset, and a
            // new one opens.
            ended(&mut on_desktop, RECOVERY, lost).await;
            until("a desktop session", RECOVERY, async || {
                let mut session = desktop.open(world.numbers.port).await?;
                session.advance(50).await
            })
            .await;
        } else {
            // A killed node drops its sockets at once, and the open session resumes through another
            // node. Its reader ends at any gap or repeat, so these numbers prove nothing was lost.
            let resumed = async || on_desktop.advance(500).await;
            until("the open desktop session to go on", RECOVERY, resumed).await;
        }
        lost.elapsed()
    };
    let on_web = async {
        web.said("RECOVERED", RECOVERY).await;
        lost.elapsed()
    };
    let (phone, desktop, web) = tokio::join!(on_phone, on_desktop, on_web);
    for (client, outage) in [("phone", phone), ("desktop", desktop), ("web", web)] {
        assert!(outage <= RECOVERY, "{client} had no session for {outage:?}");
    }
    neighbour.advance(50).await.unwrap();
    assert_eq!(connections(world), before, "m2 must keep its connections");
    json!({
        "limitSecs": RECOVERY.as_secs(),
        "phoneSecs": phone.as_secs_f64(),
        "desktopSecs": desktop.as_secs_f64(),
        "webSecs": web.as_secs_f64(),
        "disconnectsOnTheOtherNode": 0,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_loses_its_home_falls_back_while_the_node_is_healthy() {
    let world = World::start_configured(&[], &[], Some(FAST_DAEMON_CONTROL_TIMEOUTS)).await;
    let (m1, node1) = (&world.m1, &world.node1);
    let relay = world.control.origin.as_str();
    node1.front.lose(Loss::Daemons);
    let session = async || world.dial(m1, relay).await;
    let (mut session, outage) = until("a session at node-0", RECOVERY, session).await;
    session.advance(50).await.unwrap();
    println!("QA: m1 was usable through node-0 after {outage:?}");
    world.control.homed(LOGIN, m1.id(), None).await;

    let health = http().get(format!("{}/healthz", node1.front.origin));
    answer(health).await.expect("the node must serve clients");
    let nodes = world.control.admin(&["node", "list"]).await.unwrap();
    let node = &nodes["nodes"][1];
    assert_eq!(node["nodeId"], "node-1");
    assert_eq!(node["state"], "active");
    // The machine keeps its home, to which it returns when the path is back.
    let shown = world.control.admin(&["route", "show", m1.id()]).await;
    assert_eq!(shown.unwrap()["route"]["nodeId"], "node-1");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_control_outage_past_every_fresh_answer_keeps_sessions_and_cached_access() {
    let mut world = World::start_with_node_env(&OUTAGE_NODE_ENV).await;
    let home = world.node1.front.origin.clone();
    let signed_in = async |world: &World| {
        let phone = &world.m1.phone;
        open(phone, &home, LOGIN, &world.numbers).await
    };
    let mut session = signed_in(&world).await.unwrap();
    let desktop = world.desktop().await;
    let mut on_desktop = desktop.open(world.numbers.port).await.unwrap();
    let mut web = world.web_client(&[("CHECK_WITHOUT_CONTROL", "1")]).await;

    // The first dial of the web client without control fails at its home too, a later one works.
    world.node1.front.lose(Loss::Dials);
    world.control.stop().await;
    let stopped = Instant::now();
    web.said("dial 1: ", WAIT).await;
    world.node1.front.lose(Loss::Nothing);
    web.said("RECOVERED", RECOVERY).await;
    while stopped.elapsed() < STALE {
        session.advance(250).await.unwrap();
    }
    let mut cached = signed_in(&world).await.expect("the node knows this caller");
    cached.advance(50).await.unwrap();
    // The desktop gets a session because it goes to the home, not to the canonical relay.
    let desktop = desktop.open(world.numbers.port).await;
    desktop.unwrap().advance(50).await.unwrap();
    let stranger = attach(&home, STRANGER, world.m1.id()).await;
    assert_eq!(stranger, Err("503 ACCOUNT_UNAVAILABLE".into()));

    world.control.restart(&[]).await;
    for machine in [&world.m0, &world.m1] {
        let session = async || world.dial(machine, &world.control.origin).await;
        until("a session at the canonical relay", RECOVERY, session).await;
    }
    world.homed(&world.m1, &world.node1).await;
    for session in [&mut session, &mut cached, &mut on_desktop] {
        session.advance(50).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_control_that_drops_packets_does_not_slow_down_cached_access() {
    let mut world = World::start_with_node_env(&OUTAGE_NODE_ENV).await;
    let home = world.node1.front.origin.clone();
    let phone = &world.m1.phone;
    let mut session = open(phone, &home, LOGIN, &world.numbers).await.unwrap();
    // The phone's own token rests on another answer of control.
    let mut paired = world.dial(&world.m1, &home).await.unwrap();
    paired.advance(50).await.unwrap();

    world.node1.uplink.lose(Loss::Everything);
    world.control.stop().await;
    let lost = Instant::now();
    // The node gives up a silent event stream after 45 s, and no answer is fresh after 60 s.
    while lost.elapsed() < STALE {
        session.advance(250).await.unwrap();
    }
    let mut slowest = Duration::ZERO;
    while lost.elapsed() < STALE + Duration::from_secs(10) {
        for bearer in [LOGIN, phone.token.as_str()] {
            let asked = Instant::now();
            let allocated = attach(&home, bearer, world.m1.id()).await;
            allocated.expect("the node knows this caller");
            slowest = slowest.max(asked.elapsed());
        }
        session.advance(250).await.unwrap();
    }
    println!("QA: the slowest allocation took {slowest:?}");
    assert!(slowest < Duration::from_secs(3), "a desktop waits 3 s");

    let asked = Instant::now();
    let readmitted = sign_in(&home, &world.m1.identity, world.m1.route().route_epoch).await;
    readmitted.expect("the node knows this machine");
    assert!(asked.elapsed() < Duration::from_secs(5));
    session.advance(50).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspension_closes_access_on_every_relay() {
    let world = World::start().await;
    let relays = [
        ("node-0", &world.m0, world.control.origin.as_str()),
        ("node-1", &world.m1, world.node1.front.origin.as_str()),
    ];
    let mut sessions = Vec::new();
    for (_, machine, relay) in relays {
        let session = open(&machine.phone, relay, LOGIN, &world.numbers).await;
        sessions.push(session.unwrap());
    }

    // The owner has more hosts than the free plan and the grace period is over.
    for index in 0..FREE_HOSTS {
        enroll(
            world.dir.path(),
            MachineRecord {
                machine_record_id: format!("rec-filler-{index}"),
                owner_user_id: "u1".into(),
                machine_id: format!("filler-{index}"),
                display_name: "filler".into(),
                public_key: format!("key-{index}"),
                attach_public_key: format!("attach-{index}"),
                relay_origin: world.control.origin.clone(),
                platform: "linux".into(),
                enrollment_epoch: 1,
                enrolled_at: 1,
                last_seen_at: 1,
                device_key: None,
            },
        );
    }
    change(world.dir.path(), |store| {
        let state = BillingStateRecord {
            owner_key: "u1".into(),
            grace_started_at: Some(now_secs() - GRACE_SECS - 30),
            stopped_at: None,
            last_notice: None,
        };
        store.billing_states.insert("u1".into(), state);
    });
    let suspended = Instant::now();
    let mut report = json!({ "limitSecs": CLOSING.as_secs() });
    let (on_0, on_1) = sessions.split_at_mut(1);
    let closed = tokio::join!(
        ended(&mut on_0[0], CLOSING, suspended),
        ended(&mut on_1[0], CLOSING, suspended)
    );
    for ((name, machine, relay), seconds) in relays.into_iter().zip([closed.0, closed.1]) {
        refused(relay, LOGIN, machine, "402 REMOTE_SUSPENDED").await;
        report[name] = json!({ "sessionClosedSecs": seconds });
    }
    evidence("suspension.json", &report);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_closes_access_on_every_relay() {
    async fn check_relay(
        world: &World,
        relay: &str,
        name: &'static str,
        machine: &Machine,
        origin: &str,
    ) -> (&'static str, Value) {
        // A second phone, which the first one's revocation leaves alone.
        let second = pair(&machine.gateway, &machine.phone.machine).await;
        let mut other = open(&second, origin, LOGIN, &world.numbers).await.unwrap();

        let mut session = world.dial(machine, origin).await.unwrap();
        let revoked = Instant::now();
        let device_id = &machine.phone.device_id;
        assert!(machine.gateway.auth.revoke_device(device_id).unwrap());
        let device_closed = ended(&mut session, CLOSING, revoked).await;
        refused(origin, &machine.phone.token, machine, "401 UNAUTHORIZED").await;
        let device_refused = revoked.elapsed();
        other.advance(50).await.unwrap();

        let record_id = &machine.record_id;
        let revoke = format!("{relay}/api/account/v1/machines/{record_id}/revoke");
        let revoked = Instant::now();
        answer(http().post(revoke).bearer_auth(LOGIN))
            .await
            .unwrap();
        let access = async {
            refused(origin, LOGIN, machine, "404 MACHINE_NOT_FOUND").await;
            revoked.elapsed()
        };
        let closed = ended(&mut other, CLOSING, revoked);
        let (machine_refused, machine_closed) = tokio::join!(access, closed);
        for closed in [device_refused, machine_refused] {
            assert!(closed <= CLOSING, "{name} took {closed:?}");
        }
        (
            name,
            json!({
                "deviceSessionClosedSecs": device_closed,
                "deviceRefusedSecs": device_refused.as_secs_f64(),
                "machineSessionClosedSecs": machine_closed,
                "machineRefusedSecs": machine_refused.as_secs_f64(),
            }),
        )
    }

    let world = World::start().await;
    let relay = world.control.origin.as_str();
    let (r0, r1) = tokio::join!(
        check_relay(&world, relay, "node-0", &world.m0, relay),
        check_relay(
            &world,
            relay,
            "node-1",
            &world.m1,
            world.node1.front.origin.as_str(),
        ),
    );
    let mut report = json!({ "limitSecs": CLOSING.as_secs() });
    for (name, entry) in [r0, r1] {
        report[name] = entry;
    }
    evidence("revocation.json", &report);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_out_closes_its_sessions_on_every_relay() {
    let mut world = World::start().await;
    // Not a matter of billing.
    let mode = ("FERRYX_DEPLOYMENT_MODE", "selfhost");
    world.control.restart(&[mode]).await;
    let relays = [
        ("node-0", &world.m0, world.control.origin.as_str()),
        ("node-1", &world.m1, world.node1.front.origin.as_str()),
    ];
    let (mut signed_in, mut paired) = (Vec::new(), Vec::new());
    for (_, machine, relay) in relays {
        let sign_in = async || open(&machine.phone, relay, LOGIN, &world.numbers).await;
        let (session, _) = until("a session of the login", RECOVERY, sign_in).await;
        signed_in.push(session);
        paired.push(world.dial(machine, relay).await.unwrap());
    }

    let sign_out = format!("{}/api/account/v1/logout", world.control.origin);
    let signed_out = Instant::now();
    let answered = answer(http().post(sign_out).bearer_auth(LOGIN)).await;
    answered.unwrap();
    let mut report = json!({ "limitSecs": CLOSING.as_secs() });
    let (on_0, on_1) = signed_in.split_at_mut(1);
    let closed = tokio::join!(
        ended(&mut on_0[0], CLOSING, signed_out),
        ended(&mut on_1[0], CLOSING, signed_out)
    );
    for ((name, machine, relay), seconds) in relays.into_iter().zip([closed.0, closed.1]) {
        refused(relay, LOGIN, machine, "401 UNAUTHORIZED").await;
        report[name] = json!({ "sessionClosedSecs": seconds });
    }
    // The same phones go on with their own tokens.
    for session in &mut paired {
        session.advance(50).await.unwrap();
    }
    evidence("sign-out.json", &report);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_signs_nothing_for_a_relay_with_another_audience() {
    let world = World::start().await;
    let m1 = &world.m1;
    // It has the address of a registered node, but it is another relay.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (reports, mut visits) = mpsc::unbounded_channel();
    let mut impostor = JoinSet::new();
    impostor.spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let challenge = ControlChallenge {
                nonce: "nonce".into(),
                timestamp: now_secs(),
                audience: Some("relay.example".into()),
                capabilities: Vec::new(),
            };
            let challenge = serde_json::to_string(&challenge).unwrap();
            let sent = socket.send(Message::Text(challenge.into())).await;
            let answer = timeout(WAIT, socket.next()).await;
            let signed = matches!(answer, Ok(Some(Ok(Message::Text(_)))));
            reports.send((sent.is_ok(), signed)).unwrap();
        }
    });
    let register = ["node", "add", "node-3", origin.as_str()];
    world.control.admin(&register).await.unwrap();
    world.assign(m1, "node-3").await.unwrap();
    for _ in 0..2 {
        let visit = timeout(RECOVERY, visits.recv()).await;
        let (challenged, signed) = visit.expect("the daemon must dial its home").unwrap();
        assert!(challenged);
        assert!(!signed, "the daemon answered a relay with another audience");
    }
    let session = async || world.dial(m1, &world.control.origin).await;
    let (mut session, _) = until("a session at node-0", RECOVERY, session).await;
    session.advance(50).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_kill_switch_returns_every_machine_until_it_is_off_again() {
    let mut world = World::start().await;
    let home = world.node1.front.origin.clone();
    let mut session = world.dial(&world.m1, &home).await.unwrap();

    let switch = ("FERRYX_RELAY_HOME_ROUTING", "0");
    world.control.restart(&[switch]).await;
    world.returned(&world.m1).await;
    world.returned(&world.m2).await;
    let at_control = world.dial(&world.m1, &world.control.origin).await;
    at_control.unwrap().advance(50).await.unwrap();

    world.control.restart(&[]).await;
    // Refused until the machine is back on its directory channel.
    let assigned = async || world.assign(&world.m1, "node-1").await;
    until("the assignment", RECOVERY, assigned).await;
    world.homed(&world.m1, &world.node1).await;
    let mut again = world.dial(&world.m1, &home).await.unwrap();
    again.advance(50).await.unwrap();
    session.advance(50).await.unwrap();
}
