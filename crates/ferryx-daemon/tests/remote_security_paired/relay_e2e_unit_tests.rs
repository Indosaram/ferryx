//! End-to-end unit tests that pair `ferryx_lib` daemon/client/gateway code with
//! in-process `ferryx_relay` and `ferryx_account` routers.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use ferryx_account::mailer::FileMailer;
use ferryx_account::service::AccountState;
use ferryx_account::store::{token_hash, MachineRecord, SessionRecord, UserRecord};
use ferryx_foundation::util::now_secs;
use ferryx_relay::relay_server::{
    relay_router, relay_router_with_account, AttachSessionResponse, RelayState,
};
use ferryx_remote_core::relay_protocol::{SessionKind, RELAY_E2E_HEADER};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as TMessage;

use crate::remote::protocol::{ControlAuth, ControlAuthResponse, ControlChallenge};

const LEASE_USER: &str = "user-1";
const OTHER_MACHINE_OWNER_ID: &str = "another-user";
const TOUCH_WAIT: Duration = Duration::from_secs(10);

type TestSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn identity(seed: u8, machine_id: &str) -> crate::remote::auth::MachineIdentity {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
    crate::remote::auth::MachineIdentity {
        machine_id: machine_id.into(),
        display_name: machine_id.into(),
        public_key: STANDARD.encode(key.verifying_key().to_bytes()),
        private_key: STANDARD.encode(key.to_bytes()),
    }
}

fn e2e_attach_identity() -> crate::remote::attach_identity::AttachIdentity {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    crate::remote::attach_identity::AttachIdentity {
        public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
        private_key: STANDARD.encode(secret.to_bytes()),
    }
}

fn test_state(tmp: &std::path::Path, tokens: Vec<String>) -> RelayState {
    RelayState::new_with_key_store(tokens, tmp.join("relay-keys.json")).unwrap()
}

async fn spawn_test_relay(tmp: &std::path::Path) -> (String, tokio::task::JoinHandle<()>) {
    let state = test_state(tmp, vec!["test-machine-token".to_string()]);
    spawn_test_relay_with_state(state).await
}

async fn spawn_test_relay_with_state(state: RelayState) -> (String, tokio::task::JoinHandle<()>) {
    let router = relay_router(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");

    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("relay server exited unexpectedly");
    });

    (format!("ws://{addr}"), handle)
}

async fn spawn_test_relay_with_account_state(
    state: RelayState,
    account_state: Option<Arc<AccountState>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let router = relay_router_with_account(state, None, account_state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");

    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("relay server exited unexpectedly");
    });

    (format!("ws://{addr}"), handle)
}

fn test_account_state(
    temp_dir: &std::path::Path,
    user_id: &str,
    session_token: &str,
    owned_machine_id: &str,
    other_machine_id: &str,
) -> Arc<AccountState> {
    let mail_dir = temp_dir.join("mail");
    let mailer = Arc::new(FileMailer::with_dir(mail_dir));
    let account = Arc::new(AccountState::new(
        temp_dir.join("account"),
        "https://relay.test",
        mailer,
    ));
    let now = now_secs();
    account
        .mutate(|store| {
            store.users.insert(
                user_id.into(),
                UserRecord {
                    user_id: user_id.into(),
                    email: "test@example.com".into(),
                    created_at: now,
                },
            );
            store.sessions.insert(
                token_hash(session_token),
                SessionRecord {
                    user_id: user_id.into(),
                    expires_at: now + 3600,
                },
            );
            store.users.insert(
                OTHER_MACHINE_OWNER_ID.into(),
                UserRecord {
                    user_id: OTHER_MACHINE_OWNER_ID.into(),
                    email: "other-owner@example.com".into(),
                    created_at: now,
                },
            );
            store.machines.insert(
                "rec-owned".into(),
                MachineRecord {
                    machine_record_id: "rec-owned".into(),
                    owner_user_id: user_id.into(),
                    machine_id: owned_machine_id.into(),
                    display_name: "Owned Machine".into(),
                    public_key: "pubkey-1".into(),
                    attach_public_key: "attachkey-1".into(),
                    relay_origin: "https://relay.test".into(),
                    platform: "linux".into(),
                    enrollment_epoch: 1,
                    enrolled_at: now,
                    last_seen_at: now,
                    device_key: None,
                },
            );
            store.machines.insert(
                "rec-other".into(),
                MachineRecord {
                    machine_record_id: "rec-other".into(),
                    owner_user_id: OTHER_MACHINE_OWNER_ID.into(),
                    machine_id: other_machine_id.into(),
                    display_name: "Other Machine".into(),
                    public_key: "pubkey-2".into(),
                    attach_public_key: "attachkey-2".into(),
                    relay_origin: "https://relay.test".into(),
                    platform: "linux".into(),
                    enrollment_epoch: 1,
                    enrolled_at: now,
                    last_seen_at: now,
                    device_key: None,
                },
            );
            Ok(())
        })
        .expect("setup test account store");
    account
}

async fn receive_json<T: serde::de::DeserializeOwned>(socket: &mut TestSocket) -> T {
    loop {
        let frame = timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if matches!(frame, TMessage::Ping(_) | TMessage::Pong(_)) {
            continue;
        }
        return serde_json::from_str(frame.to_text().unwrap()).unwrap();
    }
}

async fn connect_control_with_device_key(
    base: &str,
    ident: &crate::remote::auth::MachineIdentity,
    device_key: Option<&str>,
) -> TestSocket {
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/control"))
        .await
        .unwrap();
    let challenge: ControlChallenge = receive_json(&mut socket).await;
    let auth = ControlAuth {
        enrollment_token: None,
        machine_id: ident.machine_id.clone(),
        display_name: ident.display_name.clone(),
        public_key: ident.public_key.clone(),
        timestamp: challenge.timestamp,
        signature: crate::remote::auth::sign_control_challenge(
            ident,
            challenge.audience.as_deref().unwrap(),
            &challenge.nonce,
            challenge.timestamp,
        )
        .unwrap(),
        device_key: device_key.map(str::to_owned),
    };
    socket
        .send(TMessage::Text(serde_json::to_string(&auth).unwrap().into()))
        .await
        .unwrap();
    let response: ControlAuthResponse = receive_json(&mut socket).await;
    assert!(response.success, "{:?}", response.error);
    socket
}

fn set_owned_last_seen(account: &AccountState, last_seen_at: u64) {
    account
        .mutate(|store| {
            store
                .machines
                .get_mut("rec-owned")
                .expect("rec-owned fixture")
                .last_seen_at = last_seen_at;
            Ok(())
        })
        .expect("set last_seen_at");
}

fn pin_owned_record(
    account: &AccountState,
    ident: &crate::remote::auth::MachineIdentity,
    device_key: Option<String>,
) {
    account
        .mutate(|store| {
            let record = store
                .machines
                .get_mut("rec-owned")
                .expect("rec-owned fixture");
            record.public_key = ident.public_key.clone();
            record.device_key = device_key;
            Ok(())
        })
        .expect("pin enrolled public key");
    set_owned_last_seen(account, 5);
}

fn owned_device_key(account: &AccountState) -> Option<String> {
    let store = account.load().unwrap();
    store.machines["rec-owned"].device_key.clone()
}

/// Closes `control` and waits until the relay has unregistered its channel.
async fn close_control(state: &RelayState, mut control: TestSocket) {
    let mut unregistrations = state.test_subscribe_control_unregistrations();
    let before = *unregistrations.borrow_and_update();
    control.send(TMessage::Close(None)).await.unwrap();
    timeout(
        TOUCH_WAIT,
        unregistrations.wait_for(|count| *count > before),
    )
    .await
    .expect("the relay unregisters a closed control channel")
    .expect("relay state alive");
}

/// Allocates one `?e2e=1` attach session with `bearer` and returns the parsed answer.
async fn allocate_e2e(http: &str, bearer: &str, machine: &str) -> AttachSessionResponse {
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .post(format!("{http}/api/v1/attach/session?e2e=1"))
        .bearer_auth(bearer)
        .header("X-Ferryx-Client-Build", "web-test-e2e")
        .json(&serde_json::json!({ "machineId": machine }))
        .send()
        .await
        .expect("allocation request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[RELAY_E2E_HEADER], "1");
    let allocated: AttachSessionResponse = response.json().await.expect("allocation body");
    assert!(allocated.opaque, "an e2e allocation must be opaque");
    assert_eq!(allocated.machine_id, machine);
    allocated
}

/// The daemon half of an e2e session: the responder `relay_client::handle_session` runs,
/// reached through the relay's data route, carrying decrypted bytes to `gateway`.
fn spawn_e2e_daemon(
    base: String,
    session: String,
    machine_id: &'static str,
    machine: crate::remote::attach_identity::AttachIdentity,
    device_public: String,
    gateway: tokio::io::DuplexStream,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let secure = accept_e2e_session(base, session, machine_id, machine, device_public);
        let secure = secure.await;
        let _ = crate::remote::session_transport::proxy_secure_to_gateway(secure, gateway).await;
    })
}

/// The daemon's side of the attach handshake of `session`, over the relay's data route.
async fn accept_e2e_session(
    base: String,
    session: String,
    machine_id: &'static str,
    machine: crate::remote::attach_identity::AttachIdentity,
    device_public: String,
) -> crate::remote::attach_crypto::SecureStream<
    impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
> {
    use crate::remote::attach_crypto::WebSocketByteStream;
    use crate::remote::session_transport::{establish_session, SessionTransport};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let (ws, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{session}"))
        .await
        .expect("daemon data half");
    let expected = STANDARD.decode(&device_public).expect("device key");
    let transport = establish_session(
        WebSocketByteStream::new(ws),
        true,
        Some(&machine),
        machine_id,
        &session,
        "7",
        move |key: &[u8; 32]| key.as_slice() == expected.as_slice(),
    )
    .await
    .expect("attached session");
    let SessionTransport::Attached { secure, .. } = transport else {
        panic!("expected an attached transport");
    };
    secure
}

fn http_response_complete(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let Some(split) = text.find("\r\n\r\n") else {
        return false;
    };
    let length = text[..split]
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    raw.len() >= split + 4 + length
}

/// End to end: an account-enrolled daemon with NO operator token opens its control tunnel
/// against an account-enabled private relay, because the relay already pins its machine id
/// to the key it enrolled. This is the gap that made `ferryx account enroll` insufficient.
#[tokio::test]
async fn account_enrolled_daemon_opens_its_control_tunnel_without_an_operator_token() {
    use crate::remote::relay_client::RelayClient;
    let tmp = tempfile::tempdir().unwrap();
    let state =
        RelayState::new_with_key_store(vec!["operator-token".into()], tmp.path().join("keys.json"))
            .unwrap();
    let ident = identity(23, "owned-machine");
    let account = test_account_state(
        tmp.path(),
        "user-1",
        "session-token",
        "owned-machine",
        "other-machine",
    );
    // Pin the enrolled record to the key the daemon will actually present.
    account
        .mutate(|store| {
            store
                .machines
                .get_mut("rec-owned")
                .expect("rec-owned fixture")
                .public_key = ident.public_key.clone();
            Ok(())
        })
        .expect("pin enrolled public key");
    let (base, relay) = spawn_test_relay_with_account_state(state.clone(), Some(account)).await;

    // No `.with_enrollment_token(..)` on purpose: this is the account path.
    let client = RelayClient::with_identity(&base, ident, "127.0.0.1:1".to_string());
    let control = tokio::spawn(async move { client.run().await });

    let mut bound = false;
    for _ in 0..100 {
        if state.test_has_machine_public_key("owned-machine") {
            bound = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    control.abort();
    relay.abort();
    assert!(
        bound,
        "an account-enrolled daemon must open its control tunnel without an operator token"
    );
}

/// The same end-to-end path must NOT admit a daemon whose machine id is absent from the
/// account store, even though it presents a well-formed key and no token.
#[tokio::test]
async fn unenrolled_daemon_cannot_open_a_control_tunnel_on_a_private_relay() {
    use crate::remote::relay_client::RelayClient;
    let tmp = tempfile::tempdir().unwrap();
    let state =
        RelayState::new_with_key_store(vec!["operator-token".into()], tmp.path().join("keys.json"))
            .unwrap();
    let account = test_account_state(
        tmp.path(),
        "user-1",
        "session-token",
        "owned-machine",
        "other-machine",
    );
    let (base, relay) = spawn_test_relay_with_account_state(state.clone(), Some(account)).await;

    let client = RelayClient::with_identity(
        &base,
        identity(29, "stranger-machine"),
        "127.0.0.1:1".to_string(),
    );
    let control = tokio::spawn(async move { client.run().await });
    tokio::time::sleep(Duration::from_millis(600)).await;
    let bound = state.test_has_machine_public_key("stranger-machine");
    control.abort();
    relay.abort();
    assert!(
        !bound,
        "a machine absent from the account store must not open a control tunnel"
    );
}

#[tokio::test]
async fn the_relay_carries_an_account_attach_only_as_ciphertext() {
    use crate::remote::attach_crypto::WebSocketByteStream;
    use crate::remote::session_transport::{establish_session, SessionTransport};
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path(), vec![]);
    let (base, server) = spawn_test_relay_with_state(state.clone()).await;
    let (generation, _notices, _grants) = state.register_control_channel("opaque-load".into());
    let session = "opaque-e2e";
    assert!(state.issue_session("opaque-load", session, Some(generation), true));
    let recorded = state.tap_session_traffic(session);

    let machine = {
        let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        crate::remote::attach_identity::AttachIdentity {
            public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
            private_key: STANDARD.encode(secret.to_bytes()),
        }
    };
    let client_dir = tempfile::tempdir().unwrap();
    let device_public =
        crate::remote::attach_client::load_or_generate_client_attach_identity(client_dir.path())
            .expect("client identity")
            .public_key;

    // The daemon half: the same responder `relay_client::handle_session` runs, reached
    // through the relay's data route.
    let daemon = tokio::spawn({
        let base = base.clone();
        let machine = machine.clone();
        async move {
            let (ws, _) = tokio_tungstenite::connect_async(format!("{base}/tunnel/data/{session}"))
                .await
                .unwrap();
            let expected = STANDARD.decode(&device_public).expect("device key");
            let transport = establish_session(
                WebSocketByteStream::new(ws),
                true,
                Some(&machine),
                "opaque-load",
                session,
                "3",
                move |key: &[u8; 32]| key.as_slice() == expected.as_slice(),
            )
            .await
            .expect("attached session");
            let SessionTransport::Attached { mut secure, .. } = transport else {
                panic!("expected an attached transport");
            };
            let received = secure.recv_frame().await.expect("decrypted frame");
            secure
                .send_frame(b"FERRYX_E2EE_REPLY terminal output")
                .await
                .expect("daemon reply");
            received
        }
    });

    // The account client half: encrypts before anything leaves the process.
    let mut secure = crate::paired_host::attach::attach_relay_session(
        &base,
        session,
        "opaque-load",
        &machine.public_key,
        "3",
        client_dir.path(),
    )
    .await
    .expect("account attach handshake");
    let sentinel = b"FERRYX_E2EE_SENTINEL typing keystrokes".to_vec();
    secure.send_frame(&sentinel).await.expect("send");

    let decrypted = timeout(Duration::from_secs(10), daemon)
        .await
        .expect("daemon replied in time")
        .expect("daemon task");
    assert_eq!(decrypted, sentinel, "only the daemon could read this");

    let reply = timeout(Duration::from_secs(10), secure.recv_frame())
        .await
        .expect("client received reply in time")
        .expect("client reply");
    assert_eq!(reply, b"FERRYX_E2EE_REPLY terminal output");

    let spliced = String::from_utf8_lossy(&recorded.lock()).to_string();
    assert!(
        !spliced.contains("FERRYX_E2EE_SENTINEL"),
        "the spliced copy must never contain terminal plaintext"
    );
    assert!(
        !spliced.contains("keystrokes") && !spliced.contains("terminal output"),
        "no fragment of the payload may survive in the spliced copy"
    );
    assert!(
        !recorded.lock().is_empty(),
        "the relay must have forwarded spliced frames"
    );
    server.abort();
}

#[cfg(feature = "hub")]
#[tokio::test]
async fn a_chat_turn_of_the_largest_size_crosses_the_relay_multiplexed() {
    send_largest_chat_turn(true).await;
}

/// The tunnel of one request, which stands in for the shared stream when that is unavailable.
#[cfg(feature = "hub")]
#[tokio::test]
async fn a_chat_turn_of_the_largest_size_crosses_the_relay_in_a_legacy_tunnel() {
    send_largest_chat_turn(false).await;
}

/// Sends a supervisor chat turn of the largest size through a real relay inside the end-to-end
/// session, with the code a paired client sends it with, and has the holder's real route
/// answer it.
#[cfg(feature = "hub")]
async fn send_largest_chat_turn(multiplexed: bool) {
    use crate::remote::auth::{DeviceAccessScope, DevicePermission};
    const MACHINE: &str = "e2e-machine";
    const RELAY_TOKEN: &str = "e2e-device-token";

    let root = tempfile::tempdir().unwrap();
    let holder = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    let auth = &holder.remote_state().auth_manager;
    auth.register_account_machine_capability(
        "peer-grant",
        DevicePermission::Control,
        DeviceAccessScope::Machine,
        None,
        Some("standby".to_owned()),
    )
    .unwrap();
    let (bearer, _) = auth
        .exchange_pairing_code_with_installation("peer-grant", "standby", Some("standby"))
        .unwrap();
    crate::hub_runtime::chat_dispatch::use_test_stores(Some((
        ferryx_hub::storage::memory().await.unwrap(),
        ferryx_hub::sync::MemoryStore::in_memory().await.unwrap(),
    )));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let router = crate::remote::server::create_remote_router(holder.remote_state().clone());
    let gateway = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let state = test_state(root.path(), vec![]);
    let (base, server) = spawn_test_relay_with_state(state.clone()).await;
    let http = base.replace("ws://", "http://");
    let (_generation, mut notices, _grants) = state.register_control_channel(MACHINE.into());
    state.register_device_token(MACHINE, RELAY_TOKEN);
    let machine = e2e_attach_identity();
    let client_dir = tempfile::tempdir().unwrap();
    let device_public =
        crate::remote::attach_client::load_or_generate_client_attach_identity(client_dir.path())
            .unwrap()
            .public_key;
    let op = |binding: &str| {
        serde_json::json!({"op": "listThreads", "query": {"projectBinding": binding}}).to_string()
    };
    let limit = ferryx_hub::supervisor_chat::SEND_TURN_BODY_MAX;
    let body = op(&"x".repeat(limit - op("").len()));
    assert_eq!(body.len(), limit);
    let headers = [
        ("Authorization", format!("Bearer {bearer}")),
        ("Content-Type", "application/json".to_owned()),
    ];

    let allocated = allocate_e2e(&http, RELAY_TOKEN, MACHINE).await;
    notices.recv().await.expect("control notice");
    let accepted = accept_e2e_session(
        base.clone(),
        allocated.session_id.clone(),
        MACHINE,
        machine.clone(),
        device_public.clone(),
    );
    let daemon = tokio::spawn(async move {
        let connect = move || tokio::net::TcpStream::connect(gateway_addr);
        crate::remote::session_transport::serve_secure_gateway(accepted.await, connect).await
    });
    let secure = crate::paired_host::attach::attach_relay_session(
        &base,
        &allocated.session_id,
        MACHINE,
        &machine.public_key,
        "7",
        client_dir.path(),
    )
    .await
    .expect("client attach handshake");
    let (method, path) = ("POST", "/api/v1/supervisor/peer/chat");
    let sent = Some(body.as_bytes());
    let answered = timeout(Duration::from_secs(300), async {
        if multiplexed {
            let mux = crate::paired_host::relay_mux::handshake_stream(secure)
                .await
                .unwrap_or_else(|error| panic!("{error:?}"));
            let mut stream = mux.open_stream().unwrap();
            crate::paired_host::secure_http::mux_http_request(
                &mut stream,
                method,
                path,
                &headers,
                sent,
                64 * 1024,
            )
            .await
        } else {
            crate::paired_host::secure_http::SecureHttpSession::over(secure)
                .request(method, path, &headers, sent, 64 * 1024)
                .await
                .map(|(response, _)| response)
        }
    })
    .await
    .expect("the turn is answered in time")
    .unwrap_or_else(|(error, _)| panic!("multiplexed {multiplexed}: {}", error.code));
    daemon.abort();
    let answer = String::from_utf8_lossy(&answered.body);
    assert_eq!(answered.status, 200, "multiplexed {multiplexed}: {answer}");
    assert_eq!(answer, r#"{"threads":[]}"#, "multiplexed {multiplexed}");
    crate::hub_runtime::chat_dispatch::use_test_stores(None);
    gateway.abort();
    server.abort();
}

#[tokio::test]
async fn an_e2e_host_proxy_request_never_reaches_the_relay_in_plaintext() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const MACHINE: &str = "e2e-machine";
    const TOKEN: &str = "e2e-device-token";

    // No account state: a self-hosted relay must still allocate with a device token.
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path(), vec![]);
    let (base, server) = spawn_test_relay_with_state(state.clone()).await;
    let http = base.replace("ws://", "http://");
    let (_generation, mut notices, _grants) = state.register_control_channel(MACHINE.into());
    state.register_device_token(MACHINE, TOKEN);

    let machine = e2e_attach_identity();
    let client_dir = tempfile::tempdir().unwrap();
    let device_public =
        crate::remote::attach_client::load_or_generate_client_attach_identity(client_dir.path())
            .expect("client identity")
            .public_key;

    // HTTP over one encrypted session.
    let allocated = allocate_e2e(&http, TOKEN, MACHINE).await;
    let notice = timeout(Duration::from_secs(5), notices.recv())
        .await
        .expect("control notice in time")
        .expect("control notice");
    assert_eq!(notice.session_id, allocated.session_id);
    assert!(notice.opaque, "the daemon must be told to attach securely");
    let http_tap = state.tap_session_traffic(&allocated.session_id);

    let (mut gateway_peer, gateway_local) = tokio::io::duplex(64 * 1024);
    let daemon = spawn_e2e_daemon(
        base.clone(),
        allocated.session_id.clone(),
        MACHINE,
        machine.clone(),
        device_public.clone(),
        gateway_local,
    );
    let gateway = tokio::spawn(async move {
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = gateway_peer.read(&mut buffer).await.expect("gateway read");
            assert!(read > 0, "gateway closed before the request head");
            request.extend_from_slice(&buffer[..read]);
        }
        let text = String::from_utf8(request).expect("plaintext request at the gateway");
        let marker = text
            .split_once("workspaceId=")
            .and_then(|(_, rest)| rest.split(' ').next())
            .expect("marker in the request line")
            .to_string();
        let body = format!(r#"{{"workspaceId":"{marker}"}}"#);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        gateway_peer
            .write_all(response.as_bytes())
            .await
            .expect("gateway write");
        (text, gateway_peer)
    });

    let mut secure = crate::paired_host::attach::attach_relay_session(
        &base,
        &allocated.session_id,
        MACHINE,
        &machine.public_key,
        "7",
        client_dir.path(),
    )
    .await
    .expect("client attach handshake");
    secure
        .send_frame(
            format!(
                "GET /api/v1/sessions?workspaceId=MARKER_E2E_HTTP_7f3a HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: 0\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("send request");
    let mut response = Vec::new();
    while !http_response_complete(&response) {
        let frame = timeout(Duration::from_secs(10), secure.recv_frame())
            .await
            .expect("response frame in time")
            .expect("response frame");
        response.extend_from_slice(&frame);
    }
    let response = String::from_utf8(response).expect("utf-8 response");
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("MARKER_E2E_HTTP_7f3a"));
    let (seen, _gateway_peer) = timeout(Duration::from_secs(5), gateway)
        .await
        .expect("gateway in time")
        .expect("gateway task");
    assert!(seen.starts_with("GET /api/v1/sessions?workspaceId=MARKER_E2E_HTTP_7f3a HTTP/1.1\r\n"));

    // A WebSocket-style stream gets its own fresh encrypted session.
    let socket_allocated = allocate_e2e(&http, TOKEN, MACHINE).await;
    assert_ne!(socket_allocated.session_id, allocated.session_id);
    let socket_notice = timeout(Duration::from_secs(5), notices.recv())
        .await
        .expect("socket notice in time")
        .expect("socket notice");
    assert_eq!(socket_notice.session_id, socket_allocated.session_id);
    assert!(socket_notice.opaque);
    let socket_tap = state.tap_session_traffic(&socket_allocated.session_id);

    let (mut echo_peer, echo_local) = tokio::io::duplex(64 * 1024);
    let socket_daemon = spawn_e2e_daemon(
        base.clone(),
        socket_allocated.session_id.clone(),
        MACHINE,
        machine.clone(),
        device_public,
        echo_local,
    );
    let echo = tokio::spawn(async move {
        let mut buffer = [0u8; 4096];
        loop {
            let read = echo_peer.read(&mut buffer).await.unwrap_or(0);
            if read == 0 {
                return;
            }
            if echo_peer.write_all(&buffer[..read]).await.is_err() {
                return;
            }
        }
    });
    let mut socket = crate::paired_host::attach::attach_relay_session(
        &base,
        &socket_allocated.session_id,
        MACHINE,
        &machine.public_key,
        "7",
        client_dir.path(),
    )
    .await
    .expect("socket attach handshake");
    let payload = b"terminal input: echo MARKER_E2E\n".to_vec();
    socket.send_frame(&payload).await.expect("send payload");
    let mut echoed = Vec::new();
    while echoed.len() < payload.len() {
        let frame = timeout(Duration::from_secs(10), socket.recv_frame())
            .await
            .expect("echo frame in time")
            .expect("echo frame");
        echoed.extend_from_slice(&frame);
    }
    assert_eq!(echoed, payload);

    for (name, tap) in [("http", &http_tap), ("socket", &socket_tap)] {
        let spliced = tap.lock().clone();
        assert!(
            !spliced.is_empty(),
            "the relay must have spliced the {name} session"
        );
        let spliced = String::from_utf8_lossy(&spliced);
        assert!(
            !spliced.contains("MARKER_E2E"),
            "the {name} session must never cross the relay in plaintext"
        );
        assert!(
            !spliced.contains(TOKEN),
            "the bearer inside the {name} session must never cross the relay in plaintext"
        );
    }
    echo.abort();
    daemon.abort();
    socket_daemon.abort();
    server.abort();
}

#[test]
fn a_granted_device_reaches_a_real_gateway_through_the_relay() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(real_gateway_fixture())
    }));
    drop(runtime); // Joins all Axum upgrade/connection and reverse-channel tasks.
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn real_gateway_fixture() {
    use crate::remote::{relay_client::RelayClient, state::RemoteGatewayState};
    let relay_dir = tempfile::tempdir().unwrap();
    let (base, relay) = spawn_test_relay(relay_dir.path()).await;
    let terminal = Arc::new(crate::terminal::TerminalService::new(
        Arc::new(crate::terminal::PtyManager::new()),
        Arc::new(crate::terminal::TerminalOutputHub::default()),
    ));
    // Retain handles so the test can spawn a PTY on the SAME service and registry the
    // gateway serves, which is what makes the later attachment genuinely end-to-end.
    let terminal_handle = Arc::clone(&terminal);
    let registry = crate::worktree::WorkspaceRegistry::new();
    let registry_handle = registry.clone();
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        terminal, registry, None, None,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let router = crate::remote::server::create_remote_router(state.clone());
    let gateway = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = RelayClient::with_identity(
        &base,
        identity(19, "real-gateway"),
        gateway_addr.to_string(),
    )
    .with_enrollment_token("test-machine-token")
    .with_auth_manager((*state.auth_manager).clone());
    let control_client = client.clone();
    let control = tokio::spawn(async move { control_client.run().await });
    let workspace = tempfile::tempdir().unwrap();
    let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
        // Given a machine that serves its relay control channel.
        timeout(
            Duration::from_secs(10),
            client
                .subscribe_lease_capability()
                .wait_for(Option::is_some),
        )
        .await
        .expect("the control session was accepted in time")
        .unwrap();
        client
            .allocate_opaque_session()
            .await
            .expect("the relay serves this machine's control channel");
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let client_pubkey = ferryx_foundation::blocking::run_blocking(|| {
            crate::paired_host::secure_http::client_attach_public_key()
                .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.code))
        })
        .await
        .unwrap();
        let grant = "account-grant";
        state
            .auth_manager
            .register_scoped_pairing_capability_with_attach(
                grant,
                crate::remote::auth::DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Mirror,
                Some(client_pubkey.clone()),
            )
            .unwrap();
        let url = format!("http://{gateway_addr}/api/v1/pair/exchange");
        let response = http
            .post(&url)
            .header("content-type", "application/json")
            .body(
                serde_json::json!({
                    "code": grant,
                    "deviceName": "real browser",
                    "attachPublicKey": client_pubkey,
                })
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert!(body["machineId"].as_str().is_some_and(|id| !id.is_empty()));
        assert!(body["displayName"]
            .as_str()
            .is_some_and(|name| !name.is_empty()));
        let attach = crate::paired_host::inventory::HostAttach {
            machine_attach_public_key: body["machineAttachPublicKey"]
                .as_str()
                .expect("machineAttachPublicKey")
                .to_owned(),
            enrollment_epoch: body["enrollmentEpoch"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };
        let device = state
            .auth_manager
            .validate_token(body["token"].as_str().unwrap())
            .unwrap();
        assert_eq!(device.name, "real browser");
        let relay_http = base.replace("ws://", "http://");
        // Given a completed exchange, only its issued device token may allocate E2E attach sessions.
        for (token, expected) in [
            ("unissued-device-token", StatusCode::UNAUTHORIZED),
            (body["token"].as_str().unwrap(), StatusCode::OK),
        ] {
            let allocated = http
                .post(format!("{relay_http}/api/v1/attach/session?e2e=1"))
                .bearer_auth(token)
                .json(&serde_json::json!({"machineId": "real-gateway"}))
                .send()
                .await
                .unwrap();
            assert_eq!(allocated.status(), expected);
        }
        assert!(state
            .auth_manager
            .exchange_pairing_code(grant, "replay")
            .is_err());

        let device_token = body["token"].as_str().unwrap().to_owned();
        // Per-device grant (todo 9): the relay-attached device may attach the
        // e2e workspace's sessions, replacing the retired single-desktop lock.
        state
            .device_grants
            .grant(ferryx_remote_gateway::remote::device_grants::DeviceGrant {
                device_id: device.id.clone(),
                allowed_workspaces: vec!["e2e-workspace".to_string()],
                allowed_sessions: None,
                extra_sessions: Vec::new(),
                seeded: true,
                epoch: 0,
                ..Default::default()
            })
            .expect("grant relay device workspace");
        registry_handle
            .register("e2e-workspace", workspace.path())
            .expect("register workspace");
        let manager = registry_handle.manager("e2e-workspace").expect("manager");
        let mut command =
            portable_pty::CommandBuilder::new(if cfg!(windows) { "cmd.exe" } else { "/bin/sh" });
        command.cwd(workspace.path());
        #[cfg(windows)]
        command.args(["/D", "/Q"]);

        let (session_id, _pty_rx) = terminal_handle
            .spawn_in_worktree(command, 80, 24, &manager, workspace.path())
            .expect("real gateway PTY session");

        state.set_active_selection(crate::remote::RemoteActiveDesktopSelection {
            workspace_id: Some("e2e-workspace".to_string()),
            worktree_slug: None,
            worktree_label: None,
            session_id: Some(session_id.clone()),
            ..Default::default()
        });

        let target = crate::paired_host::secure_http::SecureTarget {
            http: &http,
            host_id: &format!("{relay_http}/host/real-gateway"),
            generation: 1,
            relay_origin: &relay_http,
            machine_id: "real-gateway",
            display_label: "real-gateway",
            ssh_host_id: None,
            attach: &attach,
            bearer: &device_token,
            published_origins: &[],
            session_kind: SessionKind::Http,
        };
        let mut terminal_socket = crate::paired_host::secure_http::open_secure_websocket(
            &target,
            &format!("/api/v1/terminal/{session_id}"),
            tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default(),
        )
        .await
        .expect("authenticated E2E terminal attachment over relay");

        #[cfg(not(windows))]
        terminal_socket
            .send(TMessage::Binary(
                b"printf 'ferryx_%s_marker\\n' executed\n".to_vec().into(),
            ))
            .await
            .unwrap();

        #[cfg(windows)]
        let mut answered_queries = 0usize;

        let echoed = timeout(Duration::from_secs(20), async {
            let mut seen = String::new();
            while let Some(Ok(message)) = terminal_socket.next().await {
                match message {
                    TMessage::Binary(bytes) => {
                        seen.push_str(&String::from_utf8_lossy(&bytes));

                        #[cfg(windows)]
                        {
                            let queries = seen.matches("\x1b[6n").count();
                            while answered_queries < queries {
                                terminal_socket
                                    .send(TMessage::Binary(
                                        b"set Q4_WORD=executed\recho ferryx_%Q4_WORD%_marker\r"
                                            .to_vec()
                                            .into(),
                                    ))
                                    .await
                                    .unwrap();
                                answered_queries += 1;
                            }
                        }
                    }
                    TMessage::Text(text) => {
                        seen.push_str(&text);
                    }
                    _ => {}
                }
                if seen.contains("ferryx_executed_marker") {
                    return true;
                }
            }
            false
        })
        .await
        .expect("terminal output arrived before the deadline");
        assert!(
            echoed,
            "real PTY output must traverse the E2E relay to the paired client"
        );

        terminal_socket.close(None).await.unwrap();
    }))
    .await;
    for id in terminal_handle.list_sessions() {
        terminal_handle
            .close_session(&id)
            .await
            .expect("close owned real PTY");
    }
    assert!(terminal_handle.list_sessions().is_empty());
    control.abort();
    gateway.abort();
    relay.abort();
    assert!(control.await.unwrap_err().is_cancelled());
    assert!(gateway.await.unwrap_err().is_cancelled());
    assert!(relay.await.unwrap_err().is_cancelled());
    workspace.close().unwrap();
    println!(
        "R4 PTY cleanup: owned sessions explicitly closed; listeners/reverse joined; private workspace removed"
    );
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn control_channel_with_omitted_device_key_leaves_record_keyless() {
    fn fixed_key(_: &str) -> Option<String> {
        Some("d".repeat(64))
    }

    let tmp = tempfile::tempdir().unwrap();
    let original = identity(40, "owned-machine");
    let account = test_account_state(
        tmp.path(),
        LEASE_USER,
        "session-token",
        "owned-machine",
        "other-machine",
    );
    pin_owned_record(&account, &original, None);
    assert_eq!(owned_device_key(&account), None);
    let state = RelayState::new_with_key_store(vec![], tmp.path().join("keys.json")).unwrap();
    let (base, relay) =
        spawn_test_relay_with_account_state(state.clone(), Some(account.clone())).await;
    let http = base.replacen("ws://", "http://", 1);

    let client = crate::remote::relay_client::RelayClient::new(&http, "");
    let record = crate::account::enroll_client::AccountEnrollmentRecord {
        account_id: LEASE_USER.into(),
        machine_record_id: "rec-owned".into(),
        account_origin: http.clone(),
        relay_origin: http,
        enrollment_epoch: "1".into(),
        enrolled_at: 1,
        device_key_omitted: true,
    };
    let computed = client
        .control_device_key_for_record(&record, fixed_key)
        .await;
    assert_eq!(
        computed, None,
        "persisted device_key_omitted must suppress ControlAuth.device_key"
    );

    let control = connect_control_with_device_key(&base, &original, computed.as_deref()).await;
    assert_eq!(
        owned_device_key(&account),
        None,
        "control connect without a device key must leave device_key NULL in the server DB"
    );
    close_control(&state, control).await;
    relay.abort();
}
