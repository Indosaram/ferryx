use super::*;
use crate::{
    paired_host::{
        client::{host_secure_request, MachineClient, Operation, OperationRequest},
        direct_route::{DirectGuard, RouteState, GLOBAL_DIRECT_ROUTES},
        inventory::{GrantScope, HostAttach, HostView, Pairing},
        relay_mux,
        service::{PairRequest, PairedHostService, Secret},
    },
    remote::{
        attach_identity::AttachIdentity,
        machine_protocol as m,
        session_transport::{establish_session, serve_secure_gateway, SessionTransport},
    },
};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as UrlPath, Request, State,
    },
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{watch, Notify},
};

const LIMIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "device-token";

/// The daemon behind every test relay. Its gateway counts the mutations that reached it.
#[derive(Clone)]
struct Machine {
    identity: AttachIdentity,
    gateway: std::net::SocketAddr,
    mutations: Arc<AtomicUsize>,
    /// Told when a mutation arrived.
    mutated: Arc<Notify>,
    /// While set, a mutation arrives and is never answered.
    silent: Arc<AtomicBool>,
}

impl Machine {
    async fn start() -> Self {
        let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let machine = Self {
            identity: AttachIdentity {
                public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
                private_key: STANDARD.encode(secret.to_bytes()),
            },
            gateway: listener.local_addr().unwrap(),
            mutations: Arc::default(),
            mutated: Arc::default(),
            silent: Arc::default(),
        };
        let gateway = machine.router();
        tokio::spawn(async move { axum::serve(listener, gateway).await.unwrap() });
        machine
    }

    fn router(&self) -> Router {
        let machine = self.clone();
        Router::new()
            .route(
                "/api/v1/capabilities",
                get(|| async { Json(capabilities()) }),
            )
            .route(
                "/api/v1/workspace/projects",
                get(|| async {
                    Json(json!({
                        "revision": "1",
                        "completeness": "complete",
                        "projects": [{
                            "workspaceId": "project-1",
                            "repoRoot": "/fixture",
                            "gitRoot": "/fixture",
                            "gitCommonDir": "/fixture/.git",
                            "gitRemote": null,
                            "gitBranch": null,
                            "gitHead": null,
                            "availability": "ready",
                            "revision": "1"
                        }],
                        "unavailableWorkspaceIds": []
                    }))
                }),
            )
            .route(
                "/api/v1/mutate",
                post(move || async move {
                    machine.mutations.fetch_add(1, Ordering::SeqCst);
                    machine.mutated.notify_one();
                    if machine.silent.load(Ordering::SeqCst) {
                        std::future::pending::<()>().await;
                    }
                    Json(json!({"ok": true}))
                }),
            )
    }

    fn mutations(&self) -> usize {
        self.mutations.load(Ordering::SeqCst)
    }
}

fn capabilities() -> Value {
    json!({
        "apiVersion": 1,
        "machineId": "a",
        "daemonEpoch": "1",
        "platform": "linux",
        "accessScope": "machine",
        "permission": "control",
        "capabilities": ["machineWorkspaceV1", m::PANEL_SESSION_EVENTS_CAPABILITY],
        "limits": {"directoryEntries": 1000, "terminalSessions": 64}
    })
}

#[derive(Clone)]
enum Answer {
    /// Serves the machine, publishing this home (only the canonical relay publishes one).
    Serve(Option<HomeRelay>),
    /// Serves the machine once the flag is set.
    ServeAfter(watch::Receiver<bool>),
    Refuse(StatusCode, Value),
}

/// A relay that answers as the home relay contract says. Without a published home the same
/// answers are those of a home node.
struct Relay {
    origin: String,
    seen: Arc<Mutex<Vec<String>>>,
    answer: Arc<Mutex<Answer>>,
    cut: watch::Sender<bool>,
}

#[derive(Clone)]
struct RelayState {
    machine: Machine,
    seen: Arc<Mutex<Vec<String>>>,
    answer: Arc<Mutex<Answer>>,
    cut: watch::Receiver<bool>,
}

impl RelayState {
    fn with_home(&self, mut body: Value) -> Json<Value> {
        if let Answer::Serve(Some(home)) = &*self.answer.lock().unwrap() {
            body["homeOrigin"] = json!(home.home_origin);
            body["routeEpoch"] = json!(home.route_epoch);
        }
        Json(body)
    }
}

async fn gate(State(relay): State<RelayState>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    if !path.starts_with("/tunnel/") {
        let seen = format!("{} {path}", request.method());
        relay.seen.lock().unwrap().push(seen);
    }
    let answer = relay.answer.lock().unwrap().clone();
    match answer {
        Answer::Refuse(status, body) => (status, Json(body)).into_response(),
        Answer::ServeAfter(mut allowed) => {
            allowed.wait_for(|allowed| *allowed).await.unwrap();
            next.run(request).await
        }
        Answer::Serve(_) => next.run(request).await,
    }
}

async fn tunnel(
    State(relay): State<RelayState>,
    UrlPath(session): UrlPath<String>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade.on_upgrade(move |socket| carry(socket, session, relay))
}

/// Carries one opaque session to the machine, which ends the encryption, until the relay is cut.
async fn carry(socket: WebSocket, session: String, mut relay: RelayState) {
    let (near, far) = tokio::io::duplex(256 * 1024);
    let machine = relay.machine.clone();
    let serve = async move {
        let attached = establish_session(
            far,
            true,
            Some(&machine.identity),
            "a",
            &session,
            "1",
            |_| true,
        )
        .await;
        if let Ok(SessionTransport::Attached { secure, .. }) = attached {
            let gateway = machine.gateway;
            let _ = serve_secure_gateway(secure, move || TcpStream::connect(gateway)).await;
        }
    };
    let (mut read, mut write) = tokio::io::split(near);
    let (mut to_client, mut from_client) = socket.split();
    let up = async {
        while let Some(Ok(message)) = from_client.next().await {
            if let Message::Binary(bytes) = message {
                if write.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        }
    };
    let down = async {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(length @ 1..) = read.read(&mut buffer).await {
            let bytes = buffer[..length].to_vec();
            if to_client.send(Message::Binary(bytes.into())).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        _ = serve => {}
        _ = up => {}
        _ = down => {}
        _ = relay.cut.wait_for(|cut| *cut) => {}
    }
}

impl Relay {
    async fn start(machine: &Machine) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (cut, cut_seen) = watch::channel(false);
        let state = RelayState {
            machine: machine.clone(),
            seen: Arc::default(),
            answer: Arc::new(Mutex::new(Answer::Serve(None))),
            cut: cut_seen,
        };
        let router = Router::new()
            .route(
                "/api/v1/attach/session",
                post(|State(relay): State<RelayState>| async move {
                    relay.with_home(json!({
                        "sessionId": uuid::Uuid::new_v4().to_string(),
                        "machineId": "a",
                        "opaque": true
                    }))
                }),
            )
            .route(
                "/api/v1/pair/exchange",
                post(|State(relay): State<RelayState>| async move {
                    relay.with_home(json!({
                        "token": TOKEN,
                        "machineId": "a",
                        "machineAttachPublicKey": relay.machine.identity.public_key,
                        "enrollmentEpoch": "1",
                        "device": {
                            "id": "d",
                            "name": "d",
                            "permission": "control",
                            "accessScope": "machine",
                            "createdAt": 1,
                            "lastSeenAt": 1
                        }
                    }))
                }),
            )
            .route("/tunnel/opaque/{session}", get(tunnel))
            .layer(axum::middleware::from_fn_with_state(state.clone(), gate))
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            origin,
            seen: state.seen,
            answer: state.answer,
            cut,
        }
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    /// The requests this relay has received since the last call.
    fn take_seen(&self) -> Vec<String> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }

    fn home(&self, route_epoch: u64) -> HomeRelay {
        HomeRelay {
            home_origin: self.origin.clone(),
            route_epoch,
        }
    }
}

const ATTACH: &str = "POST /api/v1/attach/session";

/// A home whose node is stopped. The port stays bound without listening, so a dial is refused and
/// nothing else can answer on it while the socket lives.
fn stopped_node(route_epoch: u64) -> (TcpSocket, HomeRelay) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let home_origin = format!("http://{}", socket.local_addr().unwrap());
    let home = HomeRelay {
        home_origin,
        route_epoch,
    };
    (socket, home)
}

fn moved(home_origin: &str, route_epoch: Option<u64>) -> Answer {
    let mut details = json!({"homeOrigin": home_origin, "expectedNodeId": "node-2"});
    if let Some(epoch) = route_epoch {
        details["routeEpoch"] = epoch.into();
    }
    Answer::Refuse(
        StatusCode::CONFLICT,
        json!({"code": "HOME_RELAY_MOVED", "message": "moved", "details": details}),
    )
}

fn offline() -> Answer {
    Answer::Refuse(
        StatusCode::CONFLICT,
        json!({"code": "MACHINE_OFFLINE", "message": "machine is offline"}),
    )
}

struct Desktop {
    directory: tempfile::TempDir,
    service: PairedHostService,
    host: HostView,
}

impl Desktop {
    async fn paired(canonical: &Relay, machine: &Machine) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open_test_loopback(directory.path().join("remote"));
        let pairing = Pairing {
            relay_origin: canonical.origin.clone(),
            machine_id: "a".into(),
            display_label: "home-route-fixture".into(),
            grant_scope: GrantScope::Machine,
            device_token: TOKEN.into(),
        };
        let attach = HostAttach {
            machine_attach_public_key: machine.identity.public_key.clone(),
            enrollment_epoch: "1".into(),
        };
        let host = service.test_pair_attached(pairing, attach).await.unwrap();
        Self {
            directory,
            service,
            host,
        }
    }

    async fn learn(&self, home: Option<HomeRelay>) {
        self.service
            .learn_homes(vec![(self.host.host_id.clone(), home)])
            .await;
    }

    async fn request(&self, method: &str) -> Result<(), crate::paired_host::client::ClientError> {
        let path = match method {
            "GET" => "/api/v1/workspace/projects",
            _ => "/api/v1/mutate",
        };
        let request = host_secure_request(
            &self.service,
            &self.host.host_id,
            method,
            path,
            None,
            65_536,
        );
        let response = tokio::time::timeout(LIMIT, request).await.unwrap()?;
        assert_eq!(response.status, 200);
        Ok(())
    }

    /// The ids the desktop gives the projects of the machine, which it derives from the host id.
    async fn projects(&self) -> Vec<String> {
        let request = OperationRequest {
            host_id: self.host.host_id.clone(),
            generation: self.host.generation,
            operation: Operation::Projects,
        };
        let client = MachineClient::new();
        let answer = tokio::time::timeout(LIMIT, client.execute(&self.service, request))
            .await
            .unwrap()
            .unwrap();
        let answer = serde_json::to_value(answer.result).unwrap();
        let mut ids = Vec::new();
        collect_ids(&answer, &mut ids);
        ids
    }

    fn file(&self, name: &str) -> Option<Value> {
        let bytes = std::fs::read(self.directory.path().join("remote").join(name)).ok()?;
        Some(serde_json::from_slice(&bytes).unwrap())
    }

    fn saved_route(&self) -> Option<HomeRelay> {
        let routes = self.file(FILE_NAME)?["routes"].take();
        serde_json::from_value(routes[&self.host.host_id].clone()).ok()
    }
}

fn collect_ids(value: &Value, ids: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            ids.extend(
                fields
                    .get("workspaceId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            );
            fields.values().for_each(|field| collect_ids(field, ids));
        }
        Value::Array(items) => items.iter().for_each(|item| collect_ids(item, ids)),
        _ => {}
    }
}

#[tokio::test]
async fn a_moved_machine_keeps_its_host_generation_and_project_ids() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let (node_b, node_c) = (Relay::start(&machine).await, Relay::start(&machine).await);
    let desktop = Desktop::paired(&canonical, &machine).await;
    let host_id = &desktop.host.host_id;
    let hosts = desktop.service.list().await.unwrap();
    let inventory = desktop.file("paired-hosts.v1.json");

    // The canonical relay serves the first attach and names node B beside its session. The project
    // list is the second request of the call, after the capabilities, and already goes to B.
    canonical.answer(Answer::Serve(Some(node_b.home(4))));
    let projects = desktop.projects().await;
    assert_eq!(projects.len(), 1);
    assert_eq!(canonical.take_seen(), [ATTACH]);
    assert_eq!(node_b.take_seen(), [ATTACH]);

    // Later requests stay on the tunnel to B.
    assert_eq!(desktop.projects().await, projects);
    assert!(node_b.take_seen().is_empty());
    assert!(canonical.take_seen().is_empty());
    assert_eq!(desktop.saved_route(), Some(node_b.home(4)));

    // The machine moves to C. B says so, the canonical relay serves the reconnect, C the rest.
    node_b.answer(moved(&node_c.origin, Some(5)));
    canonical.answer(Answer::Serve(Some(node_c.home(5))));
    relay_mux::evict_host(host_id);
    assert_eq!(desktop.projects().await, projects);
    assert_eq!(node_b.take_seen(), [ATTACH]);
    assert_eq!(canonical.take_seen(), [ATTACH]);
    assert_eq!(desktop.projects().await, projects);
    assert_eq!(node_c.take_seen(), [ATTACH]);
    assert!(canonical.take_seen().is_empty());
    assert_eq!(desktop.saved_route(), Some(node_c.home(5)));

    let after = desktop.service.list().await.unwrap();
    let identity = |hosts: &[HostView]| {
        let rows = hosts.iter().map(|host| {
            json!({
                "hostId": host.host_id,
                "machineId": host.machine_id,
                "relayOrigin": host.relay_origin,
                "generation": host.generation,
            })
        });
        rows.collect::<Vec<_>>()
    };
    assert_eq!(identity(&hosts), identity(&after));
    assert_eq!(after.len(), 1);
    assert_eq!(desktop.file("paired-hosts.v1.json"), inventory);
    println!(
        "EVIDENCE identity {}",
        json!({
            "canonical": canonical.origin,
            "nodeB": node_b.origin,
            "nodeC": node_c.origin,
            "before": {"hosts": identity(&hosts), "projectIds": projects},
            "after": {"hosts": identity(&after), "projectIds": desktop.projects().await},
            "savedRoute": desktop.saved_route(),
            "inventoryFileUnchanged": true,
        })
    );
}

#[tokio::test]
async fn a_stopped_home_is_replaced_by_the_canonical_relay_and_a_post_is_sent_once() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let desktop = Desktop::paired(&canonical, &machine).await;
    let (_stopped, stale) = stopped_node(4);
    desktop.learn(Some(stale.clone())).await;
    // Control has not noticed yet and still publishes the stopped node.
    canonical.answer(Answer::Serve(Some(stale.clone())));

    desktop.request("POST").await.unwrap();
    assert_eq!(machine.mutations(), 1);
    desktop.request("GET").await.unwrap();
    assert_eq!(canonical.take_seen(), [ATTACH], "one tunnel serves both");

    // Once control omits the home, the saved route goes too.
    canonical.answer(Answer::Serve(None));
    relay_mux::evict_host(&desktop.host.host_id);
    desktop.request("GET").await.unwrap();
    assert_eq!(desktop.saved_route(), None);
    assert_eq!(machine.mutations(), 1);
    println!(
        "EVIDENCE stale route={} reached through {}; POST count at the machine: {}",
        stale.home_origin,
        canonical.origin,
        machine.mutations()
    );
}

#[tokio::test]
async fn a_post_that_reached_the_machine_is_not_repeated_when_its_home_dies() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let home = Relay::start(&machine).await;
    let desktop = Desktop::paired(&canonical, &machine).await;
    desktop.learn(Some(home.home(4))).await;

    machine.silent.store(true, Ordering::SeqCst);
    let die = async {
        machine.mutated.notified().await;
        home.answer(offline());
        home.cut.send_replace(true);
    };
    let (sent, ()) = tokio::join!(desktop.request("POST"), die);
    let error = sent.expect_err("the outcome of the request is unknown");
    assert_eq!(error.code, "HOST_UNAVAILABLE");
    assert!(error.ambiguous, "the caller must reconcile, not resend");
    assert_eq!(machine.mutations(), 1);
    assert!(canonical.take_seen().is_empty());

    machine.silent.store(false, Ordering::SeqCst);
    desktop.request("GET").await.unwrap();
    assert_eq!(home.take_seen(), [ATTACH, ATTACH]);
    assert_eq!(canonical.take_seen(), [ATTACH]);
    assert_eq!(machine.mutations(), 1);
    println!(
        "EVIDENCE stale home {} died during a POST: code={} ambiguous={}; POST count at the machine: {}; next GET through {}",
        home.origin, error.code, error.ambiguous, machine.mutations(), canonical.origin
    );
}

#[tokio::test]
async fn a_machine_that_moved_back_is_dialed_on_the_canonical_relay() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let home = Relay::start(&machine).await;
    let desktop = Desktop::paired(&canonical, &machine).await;
    desktop.learn(Some(home.home(4))).await;
    // A machine without a stored route has no epoch, and its home is the canonical relay.
    home.answer(moved(&canonical.origin, None));
    canonical.answer(Answer::Refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"code": "RELAY_BUSY", "message": "busy"}),
    ));
    desktop.request("GET").await.unwrap_err();
    assert_eq!(desktop.saved_route(), None);
}

#[tokio::test]
async fn pairing_takes_the_published_home() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let home = Relay::start(&machine).await;
    canonical.answer(Answer::Serve(Some(home.home(9))));
    let directory = tempfile::tempdir().unwrap();
    let service = PairedHostService::open_test_loopback(directory.path().to_owned());
    let host = service
        .pair(PairRequest {
            relay_origin: canonical.origin.clone(),
            pin: Secret("fixture".into()),
            display_label: "fixture".into(),
        })
        .await
        .unwrap();
    assert_eq!(host.relay_origin, canonical.origin);
    let dial = dial_origin(Some(&host.host_id), &host.relay_origin);
    assert_eq!(dial.home, Some(home.home(9)));
    assert_eq!(dial.origin, home.origin);

    service
        .forget(host.host_id.clone(), host.generation)
        .await
        .unwrap();
    let disk = std::fs::read_to_string(directory.path().join(FILE_NAME)).unwrap();
    assert!(!disk.contains(&host.host_id));
    let dial = dial_origin(Some(&host.host_id), &host.relay_origin);
    assert_eq!(dial, DialOrigin::canonical(&canonical.origin));
}

/// Forgets what this process knows about a host, as a restart does.
fn restart(directory: &Path, host_id: &str) {
    ROUTES.lock().remove(host_id);
    open(directory, host_id);
}

#[tokio::test]
async fn a_route_follows_its_epoch_and_survives_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let host = "https://route-epochs.example/host/a";
    let home = |node: &str, route_epoch| HomeRelay {
        home_origin: format!("https://{node}.route-epochs.example"),
        route_epoch,
    };
    open(directory.path(), host);
    learn(host, None).await;
    let file = directory.path().join(FILE_NAME);
    assert!(!file.exists(), "without a published home nothing is stored");

    learn(host, Some(home("node-1", 7))).await;
    learn(host, Some(home("node-2", 6))).await;
    assert_eq!(dialed_home(host), Some(home("node-1", 7)));
    restart(directory.path(), host);
    assert_eq!(dialed_home(host), Some(home("node-1", 7)));

    pause(host, &home("node-1", 7));
    assert_eq!(dialed_home(host), None);
    learn(host, Some(home("node-1", 7))).await;
    assert_eq!(dialed_home(host), None, "old news does not end the pause");
    learn(host, Some(home("node-2", 8))).await;
    assert_eq!(dialed_home(host), Some(home("node-2", 8)));

    // The canonical relay itself, plain http and an epoch of zero are no home.
    for (origin, epoch) in [
        ("https://route-epochs.example", 9),
        ("http://node-3.route-epochs.example", 9),
        ("https://node-3.route-epochs.example", 0),
    ] {
        learn(host, Some(home("node-2", 8))).await;
        let refused = HomeRelay {
            home_origin: origin.into(),
            route_epoch: epoch,
        };
        learn(host, Some(refused)).await;
        assert_eq!(dialed_home(host), None, "{origin} {epoch}");
    }
    restart(directory.path(), host);
    assert_eq!(dialed_home(host), None);

    learn(host, Some(home("node-2", 8))).await;
    std::fs::write(&file, b"{\"routes\":").unwrap();
    restart(directory.path(), host);
    assert_eq!(dialed_home(host), None, "an invalid file means no route");
    learn(host, Some(home("node-2", 8))).await;
    restart(directory.path(), host);
    assert_eq!(dialed_home(host), Some(home("node-2", 8)));
}

#[test]
fn only_a_relay_session_ends_with_its_route() {
    let host = "https://route-current.example/host/a";
    let home = HomeRelay {
        home_origin: "https://node-1.route-current.example".into(),
        route_epoch: 3,
    };
    let via = |path| DialedVia {
        path,
        home: Some(home.clone()),
        direct_epoch: None,
    };
    assert!(!via(AttachPath::Relay).is_current(host));
    assert!(via(AttachPath::Direct).is_current(host));
    assert!(via(AttachPath::SshForward).is_current(host));
    assert!(DialedVia::from(AttachPath::Relay).is_current(host));
}

#[tokio::test]
async fn a_failing_home_is_paused_longer_each_time_until_it_serves_or_changes() {
    let directory = tempfile::tempdir().unwrap();
    let host = "https://route-pauses.example/host/a";
    let home = |route_epoch| HomeRelay {
        home_origin: format!("https://node-{route_epoch}.route-pauses.example"),
        route_epoch,
    };
    let attempt = |route_epoch| DialAttempt::start(host, Some(home(route_epoch)), None);
    let paused_until = || ROUTES.lock()[host].paused_until;
    let canonical = DialedVia::from(AttachPath::Relay);
    open(directory.path(), host);
    learn(host, Some(home(1))).await;
    assert!(!canonical.is_current(host), "a published home is taken");

    for seconds in [30, 60, 120, 240, 300, 300] {
        let pause = Duration::from_secs(seconds);
        let concurrent = attempt(1);
        let before = Instant::now();
        drop(attempt(1));
        let until = paused_until().unwrap();
        assert!(before + pause <= until && until <= Instant::now() + pause);
        drop(concurrent);
        assert_eq!(paused_until(), Some(until), "both failed at one time");
        end_pause(host);
        assert_eq!(dialed_home(host), Some(home(1)));
        assert!(canonical.is_current(host), "it outlives the pause");
    }

    attempt(1).served();
    assert!(!canonical.is_current(host), "the home works again");
    drop(attempt(1));
    assert!(paused_until().unwrap() <= Instant::now() + HOME_PAUSE);

    learn(host, Some(home(2))).await;
    assert_eq!(dialed_home(host), Some(home(2)));
    assert!(!canonical.is_current(host));
}

#[tokio::test]
async fn a_home_that_only_this_client_cannot_reach_does_not_cost_the_canonical_connection() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let desktop = Desktop::paired(&canonical, &machine).await;
    let host_id = desktop.host.host_id.as_str();
    let (_stopped, home) = stopped_node(4);
    desktop.learn(Some(home.clone())).await;
    canonical.answer(Answer::Serve(Some(home.clone())));
    desktop.request("GET").await.unwrap();
    assert_eq!(canonical.take_seen(), [ATTACH]);

    // The pause is over, but the connection is still good.
    end_pause(host_id);
    desktop.request("GET").await.unwrap();
    assert!(canonical.take_seen().is_empty());
    assert_eq!(dialed_home(host_id), Some(home), "the home was not tried");

    // A new connection tries the home first.
    relay_mux::evict_host(host_id);
    desktop.request("GET").await.unwrap();
    assert_eq!(canonical.take_seen(), [ATTACH]);
    assert_eq!(dialed_home(host_id), None);

    // The machine moves to a node that this client can reach.
    let node = Relay::start(&machine).await;
    desktop.learn(Some(node.home(5))).await;
    desktop.request("GET").await.unwrap();
    assert_eq!(node.take_seen(), [ATTACH]);
    assert!(canonical.take_seen().is_empty());
}

#[tokio::test]
async fn a_home_that_recovers_serves_again_while_the_canonical_relay_is_down() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let home = Relay::start(&machine).await;
    let desktop = Desktop::paired(&canonical, &machine).await;
    desktop.learn(Some(home.home(4))).await;
    let down = Answer::Refuse(StatusCode::BAD_GATEWAY, json!({}));
    canonical.answer(down.clone());
    home.answer(down);
    desktop.request("GET").await.unwrap_err();

    home.answer(Answer::Serve(None));
    desktop.request("GET").await.unwrap();
    assert_eq!(dialed_home(&desktop.host.host_id), Some(home.home(4)));
}

#[tokio::test]
async fn a_failed_direct_dial_retires_the_direct_route_and_not_the_home() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let home = Relay::start(&machine).await;
    let desktop = Desktop::paired(&canonical, &machine).await;
    let host_id = desktop.host.host_id.as_str();
    desktop.learn(Some(home.home(4))).await;

    let (_stopped, direct) = stopped_node(1);
    let origin = direct.home_origin;
    GLOBAL_DIRECT_ROUTES.reset(host_id);
    let epoch = GLOBAL_DIRECT_ROUTES
        .begin_attempt(host_id, Instant::now())
        .unwrap();
    assert!(GLOBAL_DIRECT_ROUTES.publish(host_id, epoch, origin, DirectGuard::default()));

    // The home serves only after the direct dial has failed, so it cannot win the race before. The
    // route becomes `Disconnected` only when the failure names the epoch that published it.
    let mut changes = GLOBAL_DIRECT_ROUTES.subscribe();
    let (serve, allowed) = watch::channel(false);
    home.answer(Answer::ServeAfter(allowed));
    let direct_fails = async {
        while GLOBAL_DIRECT_ROUTES.state(host_id) != RouteState::Disconnected {
            let _ = changes.recv().await;
        }
        assert_eq!(dialed_home(host_id), Some(home.home(4)));
        serve.send_replace(true);
    };
    let both = async { tokio::join!(desktop.request("GET"), direct_fails) };
    let (served, ()) = tokio::time::timeout(LIMIT, both).await.unwrap();
    served.unwrap();

    assert_eq!(home.take_seen(), [ATTACH]);
    assert!(canonical.take_seen().is_empty());
    assert_eq!(dialed_home(host_id), Some(home.home(4)));
    assert_eq!(ROUTES.lock()[host_id].failures, 0);
    assert_eq!(GLOBAL_DIRECT_ROUTES.direct_for(host_id), None);
    GLOBAL_DIRECT_ROUTES.reset(host_id);
}

/// A home that takes connections in the listener's backlog and answers none.
async fn silent_node(route_epoch: u64) -> (TcpListener, HomeRelay) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let home_origin = format!("http://{}", listener.local_addr().unwrap());
    let home = HomeRelay {
        home_origin,
        route_epoch,
    };
    (listener, home)
}

#[tokio::test]
async fn a_home_that_does_not_serve_the_machine_is_left_for_the_canonical_relay() {
    for (status, code) in [
        (200, "UNUSABLE_ANSWER"),
        (401, "NODE_UNAUTHORIZED"),
        (401, "UNAUTHORIZED"),
        (403, "FORBIDDEN"),
        (404, "MACHINE_NOT_FOUND"),
        (429, "RATE_LIMITED"),
        (500, "INTERNAL_ERROR"),
        (502, "BAD_GATEWAY"),
        (503, "ACCOUNT_UNAVAILABLE"),
        (504, "GATEWAY_TIMEOUT"),
    ] {
        let machine = Machine::start().await;
        let canonical = Relay::start(&machine).await;
        let home = Relay::start(&machine).await;
        let desktop = Desktop::paired(&canonical, &machine).await;
        desktop.learn(Some(home.home(4))).await;
        canonical.answer(Answer::Serve(Some(home.home(4))));
        home.answer(Answer::Refuse(
            StatusCode::from_u16(status).unwrap(),
            json!({"code": code, "message": "fixture"}),
        ));
        desktop
            .request("POST")
            .await
            .unwrap_or_else(|error| panic!("{status} {code}: {}", error.code));
        desktop.request("GET").await.unwrap();
        assert_eq!(home.take_seen(), [ATTACH], "{status} {code}");
        assert_eq!(canonical.take_seen(), [ATTACH], "{status} {code}");
        assert_eq!(machine.mutations(), 1, "{status} {code}");
    }
}

#[tokio::test]
async fn a_verdict_about_the_machine_or_its_account_is_final() {
    for (status, code, expected) in [
        (402, "REMOTE_SUSPENDED", "REMOTE_SUSPENDED"),
        (426, "E2E_REQUIRED", "REPAIR_REQUIRED"),
    ] {
        let machine = Machine::start().await;
        let canonical = Relay::start(&machine).await;
        let home = Relay::start(&machine).await;
        let desktop = Desktop::paired(&canonical, &machine).await;
        desktop.learn(Some(home.home(4))).await;
        home.answer(Answer::Refuse(
            StatusCode::from_u16(status).unwrap(),
            json!({"code": code, "message": "fixture"}),
        ));
        let error = desktop.request("GET").await.unwrap_err();
        assert_eq!(error.code, expected);
        assert!(canonical.take_seen().is_empty(), "{code}");
        assert_eq!(dialed_home(&desktop.host.host_id), Some(home.home(4)));
    }
}

#[tokio::test]
async fn a_silent_home_leaves_a_request_time_for_the_canonical_relay() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let desktop = Desktop::paired(&canonical, &machine).await;
    let (_silent, home) = silent_node(4).await;
    desktop.learn(Some(home.clone())).await;
    canonical.answer(Answer::Serve(Some(home)));
    desktop.request("POST").await.unwrap();
    assert_eq!(machine.mutations(), 1);
    assert_eq!(canonical.take_seen(), [ATTACH]);
    assert_eq!(dialed_home(&desktop.host.host_id), None);
}

#[tokio::test]
async fn a_node_cannot_pin_a_route() {
    let machine = Machine::start().await;
    let canonical = Relay::start(&machine).await;
    let home = Relay::start(&machine).await;
    let desktop = Desktop::paired(&canonical, &machine).await;
    desktop.learn(Some(home.home(4))).await;
    let (_stopped, pinned) = stopped_node((1 << 53) - 1);
    home.answer(moved(&pinned.home_origin, Some(pinned.route_epoch)));
    canonical.answer(Answer::Refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"code": "RELAY_BUSY", "message": "busy"}),
    ));
    desktop.request("GET").await.unwrap_err();
    assert_eq!(desktop.saved_route(), Some(pinned));

    // The origin of the route is remembered across a restart.
    restart(
        &desktop.directory.path().join("remote"),
        &desktop.host.host_id,
    );
    desktop.learn(Some(home.home(5))).await;
    assert_eq!(desktop.saved_route(), Some(home.home(5)));
}

#[tokio::test]
async fn a_newer_route_of_another_process_is_kept_until_the_canonical_relay_clears_it() {
    let directory = tempfile::tempdir().unwrap();
    let host = "https://route-writers.example/host/a";
    let other_host = "https://route-writers.example/host/b";
    let home = |route_epoch| HomeRelay {
        home_origin: format!("https://node-{route_epoch}.route-writers.example"),
        route_epoch,
    };
    let file = directory.path().join(FILE_NAME);
    let on_disk = |host: &str| {
        let mut disk = load(&file).unwrap();
        disk.routes.remove(host).map(|route| route.home)
    };
    for host in [host, other_host] {
        open(directory.path(), host);
        learn(host, Some(home(5))).await;
    }
    let mut disk = load(&file).unwrap();
    let newer = Route {
        home: home(8),
        from_node: false,
    };
    disk.routes.insert(host.to_owned(), newer);
    std::fs::write(&file, serde_json::to_vec(&disk).unwrap()).unwrap();

    learn(host, Some(home(6))).await;
    assert_eq!(on_disk(host), Some(home(8)));
    assert_eq!(dialed_home(host), Some(home(8)));
    assert_eq!(on_disk(other_host), Some(home(5)));

    learn(host, None).await;
    assert_eq!(on_disk(host), None);
    assert_eq!(dialed_home(host), None);
    assert_eq!(on_disk(other_host), Some(home(5)));
}

#[tokio::test]
async fn a_routes_file_that_cannot_be_read_is_not_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let host = "https://route-unreadable.example/host/a";
    let file = directory.path().join(FILE_NAME);
    std::fs::create_dir(&file).unwrap();
    open(directory.path(), host);
    let home = HomeRelay {
        home_origin: "https://node-1.route-unreadable.example".into(),
        route_epoch: 1,
    };
    learn(host, Some(home.clone())).await;
    assert_eq!(
        dialed_home(host),
        Some(home),
        "it still serves this process"
    );
    assert!(load(&file).is_err());
    assert!(save(&file, host).is_err());
    assert!(file.is_dir());
}
