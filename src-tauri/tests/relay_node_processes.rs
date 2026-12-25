//! A control relay and a data node as real processes, with a daemon and a client over real sockets.
#![cfg(feature = "server")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_lib::account::billing::entitlement::{FREE_HOSTS, GRACE_SECS};
use ferryx_lib::account::store::{
    now_secs, token_hash, AccountStore, BillingStateRecord, MachineRecord, SessionRecord,
    UserRecord,
};
use ferryx_lib::remote::auth::{sign_control_challenge, MachineIdentity};
use ferryx_lib::remote::protocol::{
    ControlAuth, ControlAuthResponse, ControlChallenge, DAEMON_CAPABILITIES_HEADER,
    HOME_RELAY_CAPABILITY, ROUTE_EPOCH_HEADER,
};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest as _, Message};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const RELAY: &str = env!("CARGO_BIN_EXE_ferryx-relay");
const LOGIN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WAIT: Duration = Duration::from_secs(20);

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// A relay command that sees nothing of the caller's environment but `env`.
fn relay(home: &Path, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(RELAY);
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("RUST_LOG", "info")
        .envs(env.iter().copied())
        .kill_on_drop(true);
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

/// Starts a server and returns once it says that it listens.
async fn serve(mut command: Command) -> Child {
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    timeout(WAIT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            println!("  {line}");
            if line.contains("listening on") {
                return;
            }
        }
        panic!("the relay ended before it listened");
    })
    .await
    .expect("the relay must listen");
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            println!("  {line}");
        }
    });
    child
}

struct World {
    dir: tempfile::TempDir,
    /// The account store of control.
    data: PathBuf,
    control: String,
    node: String,
    _control: Child,
    node_process: Child,
    directory: Socket,
    route_epoch: u64,
}

fn identity() -> MachineIdentity {
    let key = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
    MachineIdentity {
        machine_id: "m1".into(),
        display_name: "m1".into(),
        public_key: STANDARD.encode(key.verifying_key().to_bytes()),
        private_key: STANDARD.encode(key.to_bytes()),
    }
}

fn change(data: &Path, change: impl FnOnce(&mut AccountStore)) {
    AccountStore::mutate_transaction(data, |store| {
        change(store);
        Ok::<_, String>(())
    })
    .unwrap();
}

fn enroll(data: &Path, machine_id: &str, public_key: &str) {
    let record = MachineRecord {
        machine_record_id: format!("rec-{machine_id}"),
        owner_user_id: "u1".into(),
        machine_id: machine_id.into(),
        display_name: machine_id.into(),
        public_key: public_key.into(),
        attach_public_key: format!("attach-{machine_id}"),
        relay_origin: "http://127.0.0.1".into(),
        platform: "linux".into(),
        enrollment_epoch: 1,
        enrolled_at: 1,
        last_seen_at: 1,
        device_key: None,
    };
    change(data, |store| {
        let id = record.machine_record_id.clone();
        store.machines.insert(id, record);
    });
}

impl World {
    async fn start() -> Self {
        ferryx_lib::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let (home, data) = (dir.path().join("control"), dir.path().join("account"));
        std::fs::create_dir_all(&home).unwrap();
        change(&data, |store| {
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
        enroll(&data, "m1", &identity().public_key);

        let (control_port, node_port) = (free_port().to_string(), free_port().to_string());
        let control = format!("http://127.0.0.1:{control_port}");
        let node = format!("http://127.0.0.1:{node_port}");
        let control_env = [
            ("FERRYX_RELAY_ROLE", "control"),
            ("FERRYX_RELAY_PORT", control_port.as_str()),
            ("FERRYX_DEPLOYMENT_MODE", "commercial"),
            ("FERRYX_ACCOUNT_DATA_DIR", data.to_str().unwrap()),
            ("FERRYX_ACCOUNT_ORIGIN", control.as_str()),
            ("FERRYX_RELAY_AUDIENCE", "127.0.0.1"),
        ];
        let control_process = serve(relay(&home, &control_env)).await;
        let admin = async |args: &[&str]| -> Value {
            let mut command = relay(&home, &control_env[1..5]);
            command.args(args).args(["--control-origin", &control]);
            let out = command.output().await.unwrap();
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {error}");
            serde_json::from_slice(&out.stdout).unwrap()
        };

        let added = admin(&["node", "add", "node-1", &node]).await;
        let token_file = dir.path().join("node-token");
        std::fs::write(&token_file, added["token"].as_str().unwrap()).unwrap();
        let directory = daemon(&control, None).await.expect("the directory channel");
        let assigned = admin(&["route", "assign", "m1", "node-1"]).await;
        let route_epoch = assigned["route"]["routeEpoch"].as_u64().unwrap();

        let node_home = dir.path().join("node");
        std::fs::create_dir_all(&node_home).unwrap();
        let key = STANDARD.encode(ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key());
        let node_env = [
            ("FERRYX_RELAY_ROLE", "node"),
            ("FERRYX_RELAY_PORT", node_port.as_str()),
            ("FERRYX_RELAY_CONTROL_ORIGIN", control.as_str()),
            ("FERRYX_RELAY_NODE_ID", "node-1"),
            ("FERRYX_RELAY_NODE_TOKEN_FILE", token_file.to_str().unwrap()),
            ("FERRYX_RELAY_AUDIENCE", "127.0.0.1"),
            ("FERRYX_RELAY_ACCOUNT_PUBLIC_KEY", key.as_str()),
        ];
        let node_process = serve(relay(&node_home, &node_env)).await;
        Self {
            dir,
            data,
            control,
            node,
            _control: control_process,
            node_process,
            directory,
            route_epoch,
        }
    }

    /// The owner has more hosts than the free plan and the grace period is over.
    fn stop_owner(&self) {
        for index in 0..FREE_HOSTS {
            enroll(
                &self.data,
                &format!("filler-{index}"),
                &format!("key-{index}"),
            );
        }
        change(&self.data, |store| {
            let state = BillingStateRecord {
                owner_key: "u1".into(),
                grace_started_at: Some(now_secs() - GRACE_SECS - 30),
                stopped_at: None,
                last_notice: None,
            };
            store.billing_states.insert("u1".into(), state);
        });
    }
}

async fn next(socket: &mut Socket, wait: Duration) -> Message {
    let message = timeout(wait, socket.next())
        .await
        .expect("a frame must come");
    message.expect("the socket must be open").unwrap()
}

async fn read<T: DeserializeOwned>(socket: &mut Socket) -> T {
    loop {
        match next(socket, WAIT).await {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

async fn dial(url: String) -> Socket {
    let url = url.replacen("http", "ws", 1);
    tokio_tungstenite::connect_async(url).await.unwrap().0
}

/// Signs m1 in at `origin`: at control without an epoch, at a node with the route's.
async fn daemon(origin: &str, route_epoch: Option<u64>) -> Result<Socket, String> {
    let url = format!("{}/tunnel/control", origin.replacen("http", "ws", 1));
    let mut request = url.into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert(
        DAEMON_CAPABILITIES_HEADER,
        HOME_RELAY_CAPABILITY.parse().unwrap(),
    );
    if let Some(epoch) = route_epoch {
        headers.insert(ROUTE_EPOCH_HEADER, epoch.into());
    }
    let mut socket = tokio_tungstenite::connect_async(request).await.unwrap().0;
    let challenge: ControlChallenge = read(&mut socket).await;
    let identity = identity();
    let (audience, nonce) = (challenge.audience.unwrap(), challenge.nonce);
    let signature = sign_control_challenge(&identity, &audience, &nonce, challenge.timestamp);
    let auth = ControlAuth {
        enrollment_token: None,
        machine_id: identity.machine_id,
        display_name: identity.display_name,
        public_key: identity.public_key,
        signature: signature.unwrap(),
        timestamp: challenge.timestamp,
        device_key: None,
    };
    let auth = serde_json::to_string(&auth).unwrap();
    socket.send(Message::Text(auth.into())).await.unwrap();
    let response: ControlAuthResponse = read(&mut socket).await;
    match response.success {
        true => Ok(socket),
        false => Err(response.error.unwrap()),
    }
}

async fn close_reason(socket: &mut Socket) -> String {
    // The daemon keeps its channel open with pings, as a real one does.
    timeout(Duration::from_secs(90), async {
        let mut pings = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                _ = pings.tick() => {
                    let _ = socket.send(Message::Ping(Vec::new().into())).await;
                }
                message = socket.next() => match message.expect("a close frame").unwrap() {
                    Message::Close(frame) => return frame.expect("a reason").reason.to_string(),
                    other => println!("  frame before the close: {other:?}"),
                }
            }
        }
    })
    .await
    .expect("the socket must close")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspension_on_control_closes_the_sockets_on_the_node() {
    let world = World::start().await;
    let mut control_channel = daemon(&world.node, Some(world.route_epoch))
        .await
        .expect("the node admits m1");
    println!("QA: m1 admitted on the node at epoch {}", world.route_epoch);

    let http = reqwest::Client::new();
    let attach = async || {
        let response = http
            .post(format!("{}/api/v1/attach/session", world.node))
            .bearer_auth(LOGIN)
            .json(&json!({ "machineId": "m1" }))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json::<Value>().await.unwrap())
    };
    let (status, session) = attach().await;
    assert_eq!(status, 200, "{session}");
    let id = session["sessionId"].as_str().unwrap();
    let mut client = dial(format!("{}/tunnel/opaque/{id}", world.node)).await;
    let mut data = dial(format!("{}/tunnel/data/{id}", world.node)).await;
    client
        .send(Message::Binary(b"through the node".to_vec().into()))
        .await
        .unwrap();
    let carried = next(&mut data, WAIT).await;
    assert_eq!(carried.into_data().as_ref(), b"through the node");
    println!("QA: a session carries data through the node");

    world.stop_owner();
    println!("QA: the owner is stopped in control's store");
    let (session_reason, daemon_reason) = tokio::join!(
        close_reason(&mut client),
        close_reason(&mut control_channel)
    );
    println!("QA: the node closed the session with {session_reason:?}");
    println!("QA: the node closed the daemon's channel with {daemon_reason:?}");
    assert_eq!(session_reason, "REMOTE_SUSPENDED");
    assert_eq!(daemon_reason, "REMOTE_SUSPENDED");
    let (status, refused) = attach().await;
    println!("QA: a new session gets {status} {}", refused["code"]);
    assert_eq!(
        (status, &refused["code"]),
        (402, &json!("REMOTE_SUSPENDED"))
    );
    let readmission = daemon(&world.node, Some(world.route_epoch)).await;
    let refused = readmission.expect_err("a stopped owner's daemon is refused");
    println!("QA: the daemon's next channel gets {refused:?}");
    assert_eq!(refused, "REMOTE_SUSPENDED");

    // No account store, no signing key, no key bindings.
    let written: Vec<_> = std::fs::read_dir(world.dir.path().join("node"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    println!("QA: files the node wrote: {written:?}");
    assert!(written.is_empty(), "{written:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_node_serves_no_account_surface_and_control_wants_a_token() {
    let world = World::start().await;
    let http = reqwest::Client::new();
    let check = async |method: &str, origin: &str, path: &str, expected: u16| {
        let response = http
            .request(method.parse().unwrap(), format!("{origin}{path}"))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let who = if origin == world.node {
            "node"
        } else {
            "control"
        };
        println!("QA: {who} {method} {path} -> {status}");
        assert_eq!(status, expected, "{who} {method} {path}");
    };
    for path in [
        "/",
        "/api/account/v1/me",
        "/api/account/v1/billing",
        "/api/account/v1/billing/checkout",
        "/api/account/v1/billing/webhook",
        "/api/v1/pair/exchange",
        "/install.sh",
        "/install.ps1",
        "/internal/node/v1/events",
        "/internal/admin/v1/nodes",
    ] {
        check("GET", &world.node, path, 404).await;
        check("POST", &world.node, path, 404).await;
    }
    for path in ["authorize", "admit", "touch", "heartbeat", "snapshot"] {
        let path = format!("/internal/node/v1/{path}");
        check("POST", &world.control, &path, 401).await;
    }
    check("GET", &world.control, "/internal/node/v1/events", 401).await;
    check("GET", &world.control, "/install.sh", 200).await;
    check("GET", &world.control, "/install.ps1", 200).await;
    check("GET", &world.control, "/api/account/v1/me", 401).await;
    check("GET", &world.node, "/healthz", 200).await;
}

/// The daemon's channel sees no session notice before the relay answers a ping.
async fn hears_nothing(channel: &mut Socket) {
    channel
        .send(Message::Ping(b"mark".to_vec().into()))
        .await
        .unwrap();
    loop {
        match next(channel, WAIT).await {
            Message::Pong(mark) if mark.as_ref() == b"mark" => return,
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

/// Asks the canonical relay for a session, as a client does that knows no other relay.
async fn attach_at_control(world: &World) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("{}/api/v1/attach/session", world.control))
        .bearer_auth(LOGIN)
        .json(&json!({ "machineId": "m1" }))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

/// QA of todo 7: a client that uses only the canonical origin, over the encrypted attach protocol,
/// drives a shell on a machine whose home is the node.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_client_of_the_canonical_origin_opens_a_terminal_on_the_node() {
    use ferryx_lib::paired_host::attach::attach_relay_session;
    use ferryx_lib::remote::attach_client::load_or_generate_client_attach_identity;
    use ferryx_lib::remote::attach_crypto::WebSocketByteStream;
    use ferryx_lib::remote::attach_identity::AttachIdentity;
    use ferryx_lib::remote::session_transport::{establish_session, SessionTransport};
    use std::io::{Read as _, Write as _};

    let mut world = World::start().await;
    let mut node_channel = daemon(&world.node, Some(world.route_epoch))
        .await
        .expect("the node admits m1");
    let (status, session) = attach_at_control(&world).await;
    assert_eq!(status, 200, "{session}");
    let id = session["sessionId"].as_str().unwrap().to_string();
    let notice: Value = read(&mut node_channel).await;
    assert_eq!(notice["session_id"], id.as_str());
    hears_nothing(&mut world.directory).await;
    println!("QA: control's session was issued by the node");

    let secret = x25519_dalek::StaticSecret::from([5; 32]);
    let machine = AttachIdentity {
        public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
        private_key: STANDARD.encode(secret.to_bytes()),
    };
    let client_dir = tempfile::tempdir().unwrap();
    let device = load_or_generate_client_attach_identity(client_dir.path()).unwrap();
    let device_key = STANDARD.decode(device.public_key).unwrap();

    let data = dial(format!("{}/tunnel/data/{id}", world.node)).await;
    let (machine_key, session_id) = (machine.public_key.clone(), id.clone());
    let shell = tokio::spawn(async move {
        let transport = establish_session(
            WebSocketByteStream::new(data),
            true,
            Some(&machine),
            "m1",
            &session_id,
            "1",
            move |key: &[u8; 32]| key.as_slice() == device_key.as_slice(),
        )
        .await
        .expect("the client's attach handshake");
        let SessionTransport::Attached { mut secure, .. } = transport else {
            panic!("expected an encrypted session");
        };
        let typed = secure.recv_frame().await.expect("what the client typed");
        let (screen, mut output) = tokio::sync::mpsc::unbounded_channel();
        let terminal = tokio::task::spawn_blocking(move || {
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let mut child = pair
                .slave
                .spawn_command(portable_pty::CommandBuilder::new("/bin/sh"))
                .unwrap();
            drop(pair.slave);
            let mut reader = pair.master.try_clone_reader().unwrap();
            let mut writer = pair.master.take_writer().unwrap();
            writer.write_all(&typed).unwrap();
            let mut buffer = [0; 4096];
            // A closed terminal ends the read with 0 bytes on macOS and with an error on Linux.
            while let Ok(count @ 1..) = reader.read(&mut buffer) {
                if screen.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
            child.wait().unwrap()
        });
        while let Some(shown) = output.recv().await {
            if secure.send_frame(&shown).await.is_err() {
                break;
            }
        }
        assert!(terminal.await.unwrap().success());
    });

    let mut client = attach_relay_session(
        &world.control,
        &id,
        "m1",
        &machine_key,
        "1",
        client_dir.path(),
    )
    .await
    .expect("the session opens at the canonical origin");
    // The marker is computed, so the terminal's echo of the input does not count.
    client
        .send_frame(b"printf 'home-%s\\n' $((6 * 7)); exit\n")
        .await
        .unwrap();
    let mut screen = String::new();
    while !screen.contains("home-42") {
        let shown = timeout(WAIT, client.recv_frame()).await;
        let shown = shown.expect("the shell must answer").unwrap();
        screen.push_str(&String::from_utf8_lossy(&shown));
    }
    println!("QA: the terminal on the node showed {screen:?}");
    timeout(WAIT, shell).await.expect("the shell ends").unwrap();
}

/// QA of todo 7: the node is killed under an open session and under a request it is working on.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_killed_midway_aborts_the_response_and_no_request_is_repeated() {
    let mut world = World::start().await;
    let mut node_channel = daemon(&world.node, Some(world.route_epoch))
        .await
        .expect("the node admits m1");
    let (status, session) = attach_at_control(&world).await;
    assert_eq!(status, 200, "{session}");
    let id = session["sessionId"].as_str().unwrap();
    let _: Value = read(&mut node_channel).await;
    let mut client = dial(format!("{}/tunnel/opaque/{id}", world.control)).await;
    let mut data = dial(format!("{}/tunnel/data/{id}", world.node)).await;
    data.send(Message::Binary(b"the first part".to_vec().into()))
        .await
        .unwrap();
    let first = next(&mut client, WAIT).await;
    assert_eq!(first.into_data().as_ref(), b"the first part");
    println!("QA: the client has the first part of a response");

    // A paired device's allocation, which makes the node ask the machine about the token.
    let url = format!("{}/api/v1/attach/session?e2e=1", world.control);
    let post = tokio::spawn(
        reqwest::Client::new()
            .post(url)
            .bearer_auth("a-device-token")
            .json(&json!({ "machineId": "m1" }))
            .send(),
    );
    let asked: Value = read(&mut node_channel).await;
    let asked = asked["session_id"].as_str().unwrap();
    let mut asked = dial(format!("{}/tunnel/data/{asked}", world.node)).await;
    let request = next(&mut asked, WAIT).await.into_data();
    assert!(request.starts_with(b"GET /api/v1/devices "));
    println!("QA: the node is working on a POST");

    world.node_process.kill().await.unwrap();
    println!("QA: the node was killed");
    let rest = timeout(WAIT, client.next())
        .await
        .expect("no hanging client");
    println!("QA: the client's response ended with {rest:?}");
    assert!(
        matches!(rest, None | Some(Err(_))),
        "an aborted response must not look complete"
    );
    let response = timeout(WAIT, post).await.expect("an answer to the POST");
    let response = response.unwrap().unwrap();
    let status = response.status().as_u16();
    let refused: Value = response.json().await.unwrap();
    println!("QA: the POST got {status} {}", refused["code"]);
    assert_eq!(
        (status, &refused["code"]),
        (502, &json!("HOST_UNAVAILABLE"))
    );
    hears_nothing(&mut world.directory).await;
    println!("QA: the machine did not get the POST a second time");

    // The next allocation cannot reach the node, so control serves the machine itself.
    let (status, session) = attach_at_control(&world).await;
    assert_eq!(status, 200, "{session}");
    let notice: Value = read(&mut world.directory).await;
    assert_eq!(notice["session_id"], session["sessionId"]);
    println!("QA: a new session is served over the directory channel");
}

#[tokio::test]
async fn a_node_without_its_settings_does_not_start() {
    let home = tempfile::tempdir().unwrap();
    let role = ("FERRYX_RELAY_ROLE", "node");
    let id = ("FERRYX_RELAY_NODE_ID", "node-1");
    let audience = ("FERRYX_RELAY_AUDIENCE", "relay");
    for (env, missing) in [
        (vec![role], "FERRYX_RELAY_NODE_ID"),
        (vec![role, id], "FERRYX_RELAY_AUDIENCE"),
        (vec![role, id, audience], "FERRYX_RELAY_AUDIENCE"),
    ] {
        let out = relay(home.path(), &env).output();
        let out = timeout(WAIT, out).await.expect("it must end").unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        println!("QA: exit {:?}: {}", out.status.code(), error.trim());
        assert_eq!(out.status.code(), Some(2));
        assert!(error.contains(missing), "{error}");
    }
}
