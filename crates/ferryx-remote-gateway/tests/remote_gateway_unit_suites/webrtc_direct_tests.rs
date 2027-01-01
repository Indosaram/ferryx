use super::*;
use crate::account::billing::lease::sign_lease;
use crate::paired_host::direct::{STUN_ATTR_XOR_MAPPED_ADDRESS, STUN_MAGIC_COOKIE_UPPER_16};
use crate::remote::attach_crypto::{AttachInitiator, SecureStream};
use crate::remote::auth::{load_or_generate_machine_identity, DeviceAccessScope, DevicePermission};
use crate::remote::direct_api::{lease_cancel_callback, DirectHostConfig, DirectHostManager};
use crate::remote::direct_lease::spawn_lease_cancellation_watch;
use crate::terminal::TerminalService;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ed25519_dalek::SigningKey;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use str0m::change::{SdpAnswer, SdpPendingOffer};

const LIMIT: Duration = Duration::from_secs(20);

fn loopback_config() -> WebRtcHostConfig {
    WebRtcHostConfig {
        stun_servers: Vec::new(),
        bind_ips: Some(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
        ..WebRtcHostConfig::default()
    }
}

/// A gateway state with its own identities and WebRTC manager. `gateway` is where its sessions
/// connect: the real router, or a plain listener the test watches.
struct Host {
    _dir: tempfile::TempDir,
    state: Arc<RemoteGatewayState>,
    gateway: SocketAddr,
    machine_id: String,
    attach: AttachIdentity,
    server: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

async fn host_parts(config: WebRtcHostConfig) -> (Host, TcpListener) {
    let dir = tempfile::tempdir().unwrap();
    let mut state = RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        crate::worktree::WorkspaceRegistry::new(),
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    );
    state.webrtc_direct = Arc::new(WebRtcDirectManager::new(config));
    let machine_id = load_or_generate_machine_identity(dir.path())
        .unwrap()
        .machine_id;
    let attach =
        crate::remote::attach_identity::load_or_generate_attach_identity(dir.path()).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let gateway = listener.local_addr().unwrap();
    *state.bound_address.write() = Some(gateway.to_string());
    let host = Host {
        _dir: dir,
        state: Arc::new(state),
        gateway,
        machine_id,
        attach,
        server: None,
    };
    (host, listener)
}

/// Sessions reach the real gateway router, served with peer addresses as in production.
async fn host(config: WebRtcHostConfig) -> Host {
    let (mut host, listener) = host_parts(config).await;
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let router = crate::remote::server::create_remote_router(Arc::clone(&host.state));
    host.server = Some(tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    }));
    host
}

/// Sessions reach `listener` instead, which nobody accepts on, so every gateway connection a
/// session opened stays in its queue.
async fn host_watching(config: WebRtcHostConfig) -> (Host, TcpListener) {
    host_parts(config).await
}

struct Device {
    private: [u8; 32],
    public: [u8; 32],
    token: String,
}

fn keypair() -> ([u8; 32], [u8; 32]) {
    let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    (
        secret.to_bytes(),
        *x25519_dalek::PublicKey::from(&secret).as_bytes(),
    )
}

/// A paired device whose attach key the host authorizes.
fn device(state: &RemoteGatewayState, name: &str) -> Device {
    let (private, public) = keypair();
    let code = format!("cap-{name}");
    state
        .auth_manager
        .register_scoped_pairing_capability_with_attach(
            &code,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            Some(STANDARD.encode(public)),
        )
        .unwrap();
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&code, name)
        .unwrap();
    Device {
        private,
        public,
        token,
    }
}

/// An attach key no device holds; the offer itself still carries `paired`'s bearer.
fn stranger(paired: &Device) -> Device {
    let (private, public) = keypair();
    Device {
        private,
        public,
        token: paired.token.clone(),
    }
}

fn bearer(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    headers
}

fn offer_body(sdp: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "sdp": sdp, "sessionNonce": "n0nce-1" })).unwrap()
}

async fn post_offer(
    host: &Host,
    peer: Option<SocketAddr>,
    token: &str,
    body: &[u8],
    enabled: bool,
) -> (u16, serde_json::Value) {
    let response = tokio::time::timeout(
        LIMIT,
        handle_offer(Arc::clone(&host.state), peer, &bearer(token), body, enabled),
    )
    .await
    .expect("bounded offer");
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// The offer as the gateway sees it on a connection an attach session of `key` opened.
async fn offer_as(host: &Host, token: &str, key: [u8; 32], sdp: &str) -> (u16, serde_json::Value) {
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 40_000));
    let _attached = host.state.attach_peers.register(peer, host.gateway, key);
    post_offer(host, Some(peer), token, &offer_body(sdp), true).await
}

/// The offer on a plain loopback connection with a valid bearer.
async fn post_plain(host: &Host, token: &str, body: &[u8]) -> (u16, serde_json::Value) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let send = client
        .post(format!(
            "http://{}/api/v1/direct/webrtc/offer",
            host.gateway
        ))
        .bearer_auth(token)
        .body(body.to_vec())
        .send();
    let response = tokio::time::timeout(LIMIT, send)
        .await
        .expect("bounded")
        .expect("response");
    let status = response.status().as_u16();
    let bytes = response.bytes().await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

async fn read_to_end<S: AsyncRead + AsyncWrite + Unpin>(secure: &mut SecureStream<S>) -> Vec<u8> {
    let mut received = Vec::new();
    let read = async {
        while let Ok(frame) = secure.recv_frame().await {
            received.extend_from_slice(&frame);
        }
    };
    tokio::time::timeout(LIMIT, read)
        .await
        .expect("the stream ends in time");
    received
}

fn parse_http(response: &[u8]) -> (u16, serde_json::Value) {
    let text = String::from_utf8_lossy(response);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_ref(), ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, serde_json::from_str(body).unwrap_or_default())
}

/// One HTTP request through an authenticated attach session that the host proxies to its gateway
/// exactly as `serve_opaque_session` does; returns the raw response.
async fn attached_request(host: &Host, device: &Device, request: Vec<u8>) -> Vec<u8> {
    const RELAY_SESSION: &str = "relay-session-1";
    let (client, server) = tokio::io::duplex(256 * 1024);
    let attach = host.attach.clone();
    let machine_id = host.machine_id.clone();
    let auth = Arc::clone(&host.state.auth_manager);
    let registry = Arc::clone(&host.state.attach_peers);
    let gateway = host.gateway;
    let relay = tokio::spawn(async move {
        let transport = establish_session(
            server,
            true,
            Some(&attach),
            &machine_id,
            RELAY_SESSION,
            "",
            move |key: &[u8; 32]| auth.authorizes_attach_key_bytes(key),
        )
        .await;
        let Ok(SessionTransport::Attached { secure, device_key }) = transport else {
            return;
        };
        let _ = serve_secure_gateway(secure, move || {
            let registry = Arc::clone(&registry);
            async move { connect_registered_gateway(gateway, device_key, &registry).await }
        })
        .await;
    });
    let initiator = AttachInitiator::new(
        &device.private,
        &host.attach.public_key,
        &host.machine_id,
        RELAY_SESSION,
        "",
    )
    .unwrap();
    let (mut secure, _) = initiator.connect(client).await.expect("attach session");
    secure.send_frame(&request).await.expect("request");
    let response = read_to_end(&mut secure).await;
    relay.abort();
    response
}

/// Signals the way a web client does: the offer rides its attach session into the gateway.
async fn signal_through_attach(
    host: &Host,
    device: &Device,
    sdp: &str,
) -> (u16, serde_json::Value) {
    let body = offer_body(sdp);
    let mut request = format!(
        "POST /api/v1/direct/webrtc/offer HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        host.gateway,
        device.token,
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    parse_http(&attached_request(host, device, request).await)
}

/// An in-process str0m client: one loopback host candidate and one DataChannel.
struct ClientOffer {
    rtc: DirectRtc,
    socket: IceSocket,
    pending: SdpPendingOffer,
    sdp: String,
}

async fn client_offer() -> ClientOffer {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let local = socket.local_addr().unwrap();
    let mut rtc = DirectRtc::build(Rtc::builder(), Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
    let mut changes = rtc.sdp_api();
    let _channel = changes.add_channel("ferryx".into());
    let (offer, pending) = changes.apply().expect("an offer with a data channel");
    ClientOffer {
        rtc,
        socket: IceSocket {
            socket: Arc::new(socket),
            local,
        },
        pending,
        sdp: offer.to_sdp_string(),
    }
}

/// Applies the host's answer and waits for the DataChannel; the set keeps the client running.
async fn open_channel(offer: ClientOffer, answer: &str) -> (DataChannelByteStream, JoinSet<()>) {
    let ClientOffer {
        mut rtc,
        socket,
        pending,
        ..
    } = offer;
    let answer = SdpAnswer::from_sdp_string(answer).expect("answer parses");
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .expect("answer accepted");
    let mut driver = JoinSet::new();
    let opened = start_driver(&mut driver, rtc, vec![socket], HashSet::new());
    let stream = tokio::time::timeout(LIMIT, opened)
        .await
        .expect("the channel opens in time")
        .expect("the channel opened");
    (stream, driver)
}

/// The Noise IK attach over the DataChannel, bound to the issued session id.
async fn attach_over(
    stream: DataChannelByteStream,
    host: &Host,
    device: &Device,
    session_id: &str,
) -> Result<SecureStream<DataChannelByteStream>, AttachError> {
    let initiator = AttachInitiator::new(
        &device.private,
        &host.attach.public_key,
        &host.machine_id,
        session_id,
        "",
    )?;
    tokio::time::timeout(LIMIT, initiator.connect(stream))
        .await
        .expect("the handshake ends in time")
        .map(|(secure, _)| secure)
}

async fn sessions_end(host: &Host) {
    let mut live = host.state.webrtc_direct.subscribe_live();
    tokio::time::timeout(LIMIT, live.wait_for(|live| *live == 0))
        .await
        .expect("sessions end in time")
        .expect("manager alive");
}

/// Nothing reached the gateway: a connection is queued once its connect returns, and the session
/// that could have opened one has already ended.
fn assert_no_gateway_connection(listener: &TcpListener) {
    match listener.accept() {
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock),
        Ok((_, peer)) => panic!("the refused session opened a gateway connection from {peer}"),
    }
}

fn answer_parts(reply: &serde_json::Value) -> (String, String) {
    (
        reply["sessionId"].as_str().expect("session id").to_owned(),
        reply["sdp"].as_str().expect("answer sdp").to_owned(),
    )
}

/// Installs a lease valid for `ttl_secs` and makes it required, as on an account-enrolled host.
fn install_lease(host: &Host, ttl_secs: u64) {
    let account = SigningKey::from_bytes(&[41; 32]);
    let now = unix_now_secs();
    let lease = sign_lease(&account, &host.machine_id, "owner-key", now + ttl_secs).unwrap();
    let public = STANDARD.encode(account.verifying_key().to_bytes());
    host.state.set_host_lease_required(true);
    host.state
        .host_lease
        .set_lease(&public, &host.machine_id, &lease, now)
        .expect("lease");
}

/// The production lease watch with the production callback, for both direct managers.
fn lease_watch(host: &Host, quic: Arc<DirectHostManager>) -> tokio::task::JoinHandle<()> {
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(unix_now_secs);
    spawn_lease_cancellation_watch(
        Arc::clone(&host.state.host_lease),
        now,
        lease_cancel_callback(quic, Arc::clone(&host.state.webrtc_direct)),
    )
}

#[tokio::test]
async fn webrtc_loopback_noise_attach_reaches_gateway() {
    let host = host(loopback_config()).await;
    let device = device(&host.state, "phone");
    let client = client_offer().await;
    let (status, reply) = signal_through_attach(&host, &device, &client.sdp).await;
    assert_eq!(status, 200, "{reply}");
    let (session_id, answer) = answer_parts(&reply);
    assert!(
        session_id.starts_with(WEBRTC_SESSION_PREFIX),
        "{session_id}"
    );

    let (stream, _client) = open_channel(client, &answer).await;
    let mut secure = attach_over(stream, &host, &device, &session_id)
        .await
        .expect("Noise attach over the DataChannel");
    let request = format!(
        "GET /api/v1/health HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        host.gateway
    );
    secure
        .send_frame(request.as_bytes())
        .await
        .expect("request");
    let (status, body) = parse_http(&read_to_end(&mut secure).await);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "ok");
    sessions_end(&host).await;
}

#[tokio::test]
async fn webrtc_offer_requires_noise_session() {
    let host = host(loopback_config()).await;
    let device = device(&host.state, "phone");
    let client = client_offer().await;

    let (plain, refused) = post_plain(&host, &device.token, &offer_body(&client.sdp)).await;
    assert_eq!(plain, 403, "{refused}");
    assert_eq!(refused["error"]["code"], "DIRECT_ATTACH_REQUIRED");

    let (status, reply) = signal_through_attach(&host, &device, &client.sdp).await;
    assert_eq!(status, 200, "{reply}");
    let (session_id, _) = answer_parts(&reply);
    assert_eq!(
        host.state.webrtc_direct.session_key(&session_id),
        Some(device.public),
        "the session records the attach key that offered it"
    );
}

#[tokio::test]
async fn webrtc_offer_from_plain_loopback_is_403() {
    let host = host(loopback_config()).await;
    let device = device(&host.state, "phone");
    let body = offer_body(&client_offer().await.sdp);

    let (status, refused) = post_plain(&host, &device.token, &body).await;
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"], "DIRECT_ATTACH_REQUIRED");
    // A request that names no peer at all (no connect info) is refused the same way.
    let (status, _) = post_offer(&host, None, &device.token, &body, true).await;
    assert_eq!(status, 403);
    assert_eq!(
        host.state.webrtc_direct.udp_binds(),
        0,
        "a refused offer binds no UDP"
    );
}

#[tokio::test]
async fn webrtc_unauthorized_attach_key_is_refused() {
    let (host, gateway) = host_watching(loopback_config()).await;
    let paired = device(&host.state, "phone");
    let stranger = stranger(&paired);
    let client = client_offer().await;
    let (status, reply) = offer_as(&host, &paired.token, stranger.public, &client.sdp).await;
    assert_eq!(status, 200, "{reply}");
    let (session_id, answer) = answer_parts(&reply);

    let (stream, _client) = open_channel(client, &answer).await;
    let attached = attach_over(stream, &host, &stranger, &session_id).await;
    assert!(attached.is_err(), "a key no device holds never attaches");
    sessions_end(&host).await;
    assert_no_gateway_connection(&gateway);
}

#[tokio::test]
async fn webrtc_datachannel_key_must_match_offer_session() {
    let (host, gateway) = host_watching(loopback_config()).await;
    let offering = device(&host.state, "phone");
    let other = device(&host.state, "tablet");
    let client = client_offer().await;
    let (status, reply) = offer_as(&host, &offering.token, offering.public, &client.sdp).await;
    assert_eq!(status, 200, "{reply}");
    let (session_id, answer) = answer_parts(&reply);
    assert_eq!(
        host.state.webrtc_direct.session_key(&session_id),
        Some(offering.public)
    );

    // `other` is paired and authorized, but it is not the attach session that asked for this one.
    let (stream, _client) = open_channel(client, &answer).await;
    let attached = attach_over(stream, &host, &other, &session_id).await;
    assert!(
        attached.is_err(),
        "another device's key is refused on this session"
    );
    sessions_end(&host).await;
    assert_no_gateway_connection(&gateway);
}

#[tokio::test]
async fn webrtc_handshake_timeout_tears_down_session() {
    let config = WebRtcHostConfig {
        handshake_timeout: Duration::from_millis(300),
        ..loopback_config()
    };
    let (host, gateway) = host_watching(config).await;
    let device = device(&host.state, "phone");
    let client = client_offer().await;
    let (status, reply) = offer_as(&host, &device.token, device.public, &client.sdp).await;
    assert_eq!(status, 200, "{reply}");
    let (session_id, _) = answer_parts(&reply);

    // The client never connects, so no Noise handshake completes.
    drop(client);
    sessions_end(&host).await;
    assert_eq!(host.state.webrtc_direct.session_key(&session_id), None);
    assert_no_gateway_connection(&gateway);
}

#[tokio::test]
async fn webrtc_session_limit_refuses_extra_offer() {
    let config = WebRtcHostConfig {
        max_sessions: 1,
        ..loopback_config()
    };
    let (host, _gateway) = host_watching(config).await;
    let device = device(&host.state, "phone");
    let (first, reply) = offer_as(
        &host,
        &device.token,
        device.public,
        &client_offer().await.sdp,
    )
    .await;
    assert_eq!(first, 200, "{reply}");
    let binds = host.state.webrtc_direct.udp_binds();

    let (second, refused) = offer_as(
        &host,
        &device.token,
        device.public,
        &client_offer().await.sdp,
    )
    .await;
    assert_eq!(second, 429, "{refused}");
    assert_eq!(refused["error"]["code"], "CAPACITY_EXCEEDED");
    assert_eq!(
        host.state.webrtc_direct.udp_binds(),
        binds,
        "the refused offer binds no UDP"
    );
}

#[tokio::test]
async fn webrtc_lifetime_cap_closes_session() {
    let (host, _gateway) = host_watching(loopback_config()).await;
    let device = device(&host.state, "phone");
    let client = client_offer().await;
    let (status, reply) = offer_as(&host, &device.token, device.public, &client.sdp).await;
    assert_eq!(status, 200, "{reply}");
    let (session_id, answer) = answer_parts(&reply);
    let (stream, _client) = open_channel(client, &answer).await;
    let mut secure = attach_over(stream, &host, &device, &session_id)
        .await
        .expect("attached well inside the one-hour cap");

    // The cap runs on tokio's clock from the answer; jump that clock past it once attached, then
    // let real time run again for the teardown over loopback UDP.
    tokio::time::pause();
    tokio::time::advance(DIRECT_SESSION_LIFETIME).await;
    tokio::time::resume();

    sessions_end(&host).await;
    assert_eq!(host.state.webrtc_direct.session_key(&session_id), None);
    let closed = tokio::time::timeout(LIMIT, secure.recv_frame()).await;
    assert!(
        closed.expect("the client sees the close in time").is_err(),
        "the capped session is closed for the client too"
    );
}

/// A gateway that takes no connection at all: its queue has one place, and `_queued` holds it.
/// Linux then drops every further SYN, so a connect neither succeeds nor fails and no kernel buffer
/// takes a byte. Windows refuses such a connect, and macOS counts the queue differently.
#[cfg(target_os = "linux")]
struct FullGateway {
    listener: TcpListener,
    _queued: std::net::TcpStream,
}

#[cfg(target_os = "linux")]
impl FullGateway {
    async fn bind() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let listener = socket.listen(0).unwrap().into_std().unwrap();
        let queued = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        // Readable means the connection is in the queue, not only established on its own side.
        let ready = tokio::io::unix::AsyncFd::new(listener).unwrap();
        let _ = tokio::time::timeout(LIMIT, ready.readable())
            .await
            .expect("the queue fills")
            .unwrap();
        Self {
            listener: ready.into_inner(),
            _queued: queued,
        }
    }
}

/// A peer that closes behind a session stuck on its gateway does not keep the session's place.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn webrtc_stuck_session_ends_after_its_peer_closed() {
    let (mut host, _) = host_watching(loopback_config()).await;
    let gateway = FullGateway::bind().await;
    host.gateway = gateway.listener.local_addr().unwrap();
    *host.state.bound_address.write() = Some(host.gateway.to_string());
    let device = device(&host.state, "phone");
    let client = client_offer().await;
    let (status, reply) = offer_as(&host, &device.token, device.public, &client.sdp).await;
    assert_eq!(status, 200, "{reply}");
    let (session_id, answer) = answer_parts(&reply);
    let (stream, mut client) = open_channel(client, &answer).await;
    let mut secure = attach_over(stream, &host, &device, &session_id)
        .await
        .expect("attached");

    // The session reads the first frame, then waits for a gateway connection to write it to, so
    // it never gets to the second frame or to the end of the stream.
    secure.send_frame(b"first").await.expect("sent");
    secure.send_frame(b"second").await.expect("sent");
    drop(secure);
    tokio::time::timeout(LIMIT, client.join_next())
        .await
        .expect("the client closes");
    let mut live = host.state.webrtc_direct.subscribe_live();
    assert_eq!(*live.borrow(), 1, "the session waits for its gateway");

    // The paused clock moves only while nothing can run. A session that ended by itself would do
    // so before the budget, and one the budget missed would last until the one-hour cap.
    tokio::time::pause();
    let closed_at = tokio::time::Instant::now();
    live.wait_for(|live| *live == 0)
        .await
        .expect("manager alive");
    let waited = closed_at.elapsed();
    assert!(
        (CLOSED_READ_BUDGET..DIRECT_SESSION_LIFETIME / 2).contains(&waited),
        "the read budget ends the session, not something after {waited:?}"
    );
    gateway.listener.accept().expect("the queued connection");
    assert_no_gateway_connection(&gateway.listener);
}

/// `webrtc_suspension_closes_direct_sessions`: a lease revoke (a `402 REMOTE_SUSPENDED` from the
/// account service) closes an attached session and refuses the next offer.
#[tokio::test]
async fn webrtc_suspension_closes_direct_sessions() {
    let (host, _gateway) = host_watching(loopback_config()).await;
    install_lease(&host, 3600);
    let device = device(&host.state, "phone");
    let client = client_offer().await;
    let (status, reply) = offer_as(&host, &device.token, device.public, &client.sdp).await;
    assert_eq!(status, 200, "{reply}");
    let (session_id, answer) = answer_parts(&reply);
    let (stream, _client) = open_channel(client, &answer).await;
    let mut secure = attach_over(stream, &host, &device, &session_id)
        .await
        .expect("attached");

    let watch = lease_watch(
        &host,
        Arc::new(DirectHostManager::new(DirectHostConfig::default())),
    );
    host.state.host_lease.revoke();
    sessions_end(&host).await;
    let closed = tokio::time::timeout(LIMIT, secure.recv_frame()).await;
    assert!(closed.expect("the client sees the close in time").is_err());

    let (status, refused) = offer_as(
        &host,
        &device.token,
        device.public,
        &client_offer().await.sdp,
    )
    .await;
    assert_eq!(status, 402, "{refused}");
    assert_eq!(refused["error"]["code"], "REMOTE_SUSPENDED");
    watch.abort();
}

/// A lease that runs out offline closes a session that has not attached yet.
#[tokio::test]
async fn webrtc_lease_revocation_closes_sessions() {
    let (host, _gateway) = host_watching(loopback_config()).await;
    install_lease(&host, 4);
    let device = device(&host.state, "phone");
    let (status, reply) = offer_as(
        &host,
        &device.token,
        device.public,
        &client_offer().await.sdp,
    )
    .await;
    assert_eq!(status, 200, "{reply}");

    let watch = lease_watch(
        &host,
        Arc::new(DirectHostManager::new(DirectHostConfig::default())),
    );
    sessions_end(&host).await;
    assert!(host
        .state
        .host_lease
        .get_valid_lease(unix_now_secs())
        .is_none());
    watch.abort();
}

#[tokio::test]
async fn lease_revoke_closes_quic_and_webrtc_together() {
    let (host, _gateway) = host_watching(loopback_config()).await;
    install_lease(&host, 3600);
    let quic = Arc::new(DirectHostManager::new(DirectHostConfig::default()));
    // A live account-gated QUIC bridge waits on its manager's broadcast, as the bridge task does.
    let mut bridge_cancellation = quic.subscribe_cancellation();
    let (bridge_stopped_tx, bridge_stopped) = oneshot::channel();
    let bridge = tokio::spawn(async move {
        let _ = bridge_cancellation.recv().await;
        let _ = bridge_stopped_tx.send(());
    });
    let device = device(&host.state, "phone");
    let (status, reply) = offer_as(
        &host,
        &device.token,
        device.public,
        &client_offer().await.sdp,
    )
    .await;
    assert_eq!(status, 200, "{reply}");

    let watch = lease_watch(&host, Arc::clone(&quic));
    host.state.host_lease.revoke();
    tokio::time::timeout(LIMIT, bridge_stopped)
        .await
        .expect("the QUIC bridge stops in time")
        .expect("bridge signalled");
    sessions_end(&host).await;
    watch.abort();
    bridge.await.unwrap();
}

#[tokio::test]
async fn webrtc_offer_refused_without_valid_lease() {
    let (host, _gateway) = host_watching(loopback_config()).await;
    host.state.set_host_lease_required(true);
    let device = device(&host.state, "phone");
    let (status, refused) = offer_as(
        &host,
        &device.token,
        device.public,
        &client_offer().await.sdp,
    )
    .await;
    assert_eq!(status, 402, "{refused}");
    assert_eq!(refused["error"]["code"], "REMOTE_SUSPENDED");
    assert_eq!(host.state.webrtc_direct.udp_binds(), 0);
}

/// The account suspends the host while the offer is gathering candidates (R3 I-F3): the offer is
/// refused and leaves no session behind.
#[tokio::test]
async fn webrtc_offer_refused_when_lease_revoked_during_gathering() {
    let gateway_state = Arc::new(std::sync::OnceLock::<Arc<RemoteGatewayState>>::new());
    let revoke_on_request = Arc::clone(&gateway_state);
    let (stun, _request_source, stun_task) = recording_stun(
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 40_000),
        move || {
            if let Some(state) = revoke_on_request.get() {
                state.host_lease.revoke();
            }
        },
    )
    .await;
    let config = WebRtcHostConfig {
        stun_servers: vec![stun.to_string()],
        ..loopback_config()
    };
    let (host, _gateway) = host_watching(config).await;
    install_lease(&host, 3600);
    assert!(gateway_state.set(Arc::clone(&host.state)).is_ok());
    let device = device(&host.state, "phone");

    let (status, refused) = offer_as(
        &host,
        &device.token,
        device.public,
        &client_offer().await.sdp,
    )
    .await;
    assert_eq!(status, 402, "{refused}");
    assert_eq!(refused["error"]["code"], "REMOTE_SUSPENDED");
    assert!(refused.get("sessionId").is_none());
    assert!(
        host.state.webrtc_direct.udp_binds() > 0,
        "the revoke landed during gathering"
    );
    assert_eq!(*host.state.webrtc_direct.subscribe_live().borrow(), 0);
    stun_task.abort();
}

#[tokio::test]
async fn webrtc_offer_refused_when_disabled() {
    let (host, _gateway) = host_watching(loopback_config()).await;
    let device = device(&host.state, "phone");
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 40_000));
    let _attached = host
        .state
        .attach_peers
        .register(peer, host.gateway, device.public);
    let body = offer_body(&client_offer().await.sdp);
    let (status, refused) = post_offer(&host, Some(peer), &device.token, &body, false).await;
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["error"]["code"], "DIRECT_UNSUPPORTED");
    assert_eq!(host.state.webrtc_direct.udp_binds(), 0);
}

/// A loopback STUN server that maps every request to `mapped`, runs `on_request` before answering
/// and reports the first sender.
async fn recording_stun(
    mapped: SocketAddrV4,
    on_request: impl Fn() + Send + 'static,
) -> (
    SocketAddr,
    oneshot::Receiver<SocketAddr>,
    tokio::task::JoinHandle<()>,
) {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = socket.local_addr().unwrap();
    let (seen_tx, seen) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut seen_tx = Some(seen_tx);
        let mut request = [0u8; 512];
        while let Ok((len, from)) = socket.recv_from(&mut request).await {
            if len < 20 {
                continue;
            }
            if let Some(seen_tx) = seen_tx.take() {
                let _ = seen_tx.send(from);
            }
            on_request();
            let _ = socket
                .send_to(&binding_response(&request[..20], mapped), from)
                .await;
        }
    });
    (addr, seen, task)
}

fn binding_response(request_header: &[u8], mapped: SocketAddrV4) -> [u8; 32] {
    let mut response = [0u8; 32];
    response[..20].copy_from_slice(request_header);
    response[..2].copy_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
    response[2..4].copy_from_slice(&12u16.to_be_bytes());
    response[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    response[22..24].copy_from_slice(&8u16.to_be_bytes());
    response[25] = 1;
    response[26..28].copy_from_slice(&(mapped.port() ^ STUN_MAGIC_COOKIE_UPPER_16).to_be_bytes());
    response[28..32].copy_from_slice(&(u32::from(*mapped.ip()) ^ STUN_MAGIC_COOKIE).to_be_bytes());
    response
}

#[tokio::test]
async fn webrtc_srflx_uses_ice_socket() {
    let mapped = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 40_000);
    let (stun, request_source, stun_task) = recording_stun(mapped, || {}).await;
    let config = WebRtcHostConfig {
        stun_servers: vec![stun.to_string()],
        ..loopback_config()
    };
    let (host, _gateway) = host_watching(config).await;
    let device = device(&host.state, "phone");
    let (status, reply) = offer_as(
        &host,
        &device.token,
        device.public,
        &client_offer().await.sdp,
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    let (_, answer) = answer_parts(&reply);

    let source = tokio::time::timeout(LIMIT, request_source)
        .await
        .expect("STUN asked in time")
        .expect("STUN asked");
    assert!(
        answer.contains(&format!("{} {} typ host", source.ip(), source.port())),
        "discovery ran on the published ICE socket {source}: {answer}"
    );
    assert!(answer.contains("198.51.100.9 40000 typ srflx"), "{answer}");

    // A late discovery answer on that socket is told apart from ICE traffic and never reaches
    // the peer.
    let servers = HashSet::from([stun]);
    let late = binding_response(&[0u8; 20], mapped);
    let mut late_from_server = late;
    late_from_server[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    assert!(is_discovery_response(&late_from_server, stun, &servers));
    assert!(!is_discovery_response(&late_from_server, source, &servers));
    stun_task.abort();
}

#[test]
fn capabilities_omit_webrtc_when_disabled() {
    let servers = vec!["stun.example.net:3478".to_owned()];
    assert!(webrtc_capability_fields(false, &servers).is_empty());
    let fields = webrtc_capability_fields(true, &servers);
    assert_eq!(fields[DIRECT_WEBRTC_CAPABILITY], true);
    assert_eq!(
        fields[STUN_SERVERS_CAPABILITY],
        serde_json::json!(["stun:stun.example.net:3478"])
    );
}

#[test]
fn ice_credentials_are_fresh_and_ice_safe() {
    let first = random_ice_creds();
    let second = random_ice_creds();
    assert_ne!(first.ufrag, second.ufrag);
    assert_ne!(first.pass, second.pass);
    assert!(first.ufrag.len() >= 4 && first.pass.len() >= 22);
    let ice_char = |c: char| c.is_ascii_alphanumeric() || c == '+' || c == '/';
    assert!(first.ufrag.chars().all(ice_char) && first.pass.chars().all(ice_char));
}
