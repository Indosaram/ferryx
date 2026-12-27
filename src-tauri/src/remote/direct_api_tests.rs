use super::*;
use crate::paired_host::direct::{
    DirectConnectionOffer, DirectRole, STUN_ATTR_XOR_MAPPED_ADDRESS, STUN_BINDING_RESPONSE,
    STUN_MAGIC_COOKIE, STUN_MAGIC_COOKIE_UPPER_16,
};
use crate::paired_host::direct_connect::{
    check_nat_pair, connect_once, post_offer, DirectAttempt, DirectConnectError,
    HostDirectCapabilities, TEST_STUN_SERVERS,
};
use crate::paired_host::direct_route::DirectGuard;
use crate::paired_host::direct_wire::{
    check_answer, check_answer_v2, offer_session_id, DirectOfferV2,
};
use crate::remote::auth::load_or_generate_machine_identity;
use crate::terminal::TerminalService;
use bytes::Bytes;
use ed25519_dalek::SigningKey;
use std::net::{Ipv4Addr, SocketAddrV4};

const CLIENT: &str = "client-machine";
const NOW: u64 = 1_800_000_000_000;
const LIMIT: Duration = Duration::from_secs(10);

fn fixed_now() -> u64 {
    NOW
}

fn skewed_now() -> u64 {
    NOW + 61_000
}

fn client_key() -> SigningKey {
    SigningKey::from_bytes(&[1; 32])
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: Arc<RemoteGatewayState>,
    host_id: String,
}

fn fixture(trust_client: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        crate::worktree::WorkspaceRegistry::new(),
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    ));
    let host_id = load_or_generate_machine_identity(dir.path())
        .unwrap()
        .machine_id;
    if trust_client {
        let public = STANDARD.encode(client_key().verifying_key().to_bytes());
        DirectTrustStore::at(dir.path())
            .provision(CLIENT, &public, false)
            .unwrap();
    }
    Fixture {
        _dir: dir,
        state,
        host_id,
    }
}

fn bearer(state: &RemoteGatewayState, scope: DeviceAccessScope) -> HeaderMap {
    let code = state
        .auth_manager
        .issue_test_grant(DevicePermission::Control, scope)
        .unwrap();
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&code, "direct fixture")
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    headers
}

fn offer_body(signer: &SigningKey, target: &str, version: u32) -> Vec<u8> {
    let offer = DirectConnectionOffer::new_at(
        offer_session_id(CLIENT, target),
        SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 40_000),
        vec![7; 32],
        [3; 32],
        DirectRole::Initiator,
        NOW,
        signer,
    );
    serde_json::to_vec(&DirectOfferEnvelope {
        version,
        source_machine_id: CLIENT.into(),
        target_machine_id: target.into(),
        offer,
    })
    .unwrap()
}

fn manager(now_ms: fn() -> u64) -> DirectHostManager {
    DirectHostManager::new(DirectHostConfig {
        now_ms,
        ..DirectHostConfig::default()
    })
}

async fn post(
    fx: &Fixture,
    headers: HeaderMap,
    body: Vec<u8>,
    now_ms: fn() -> u64,
) -> (u16, String, usize) {
    let manager = manager(now_ms);
    let response = tokio::time::timeout(
        LIMIT,
        handle_offer(Arc::clone(&fx.state), &headers, &body, &manager),
    )
    .await
    .expect("bounded negotiation");
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert_eq!(
        manager.active_tasks(),
        0,
        "a rejected offer must not spawn a host task"
    );
    (status, text, manager.udp_binds())
}

#[tokio::test]
async fn unauthenticated_offer_is_rejected_before_any_udp() {
    let fx = fixture(true);
    let body = offer_body(&client_key(), &fx.host_id, 1);
    let (status, _, binds) = post(&fx, HeaderMap::new(), body, fixed_now).await;
    assert_eq!((status, binds), (401, 0));
}

#[tokio::test]
async fn mirror_scope_token_cannot_negotiate_direct() {
    let fx = fixture(true);
    let headers = bearer(&fx.state, DeviceAccessScope::Mirror);
    let body = offer_body(&client_key(), &fx.host_id, 1);
    let (status, _, binds) = post(&fx, headers, body, fixed_now).await;
    assert_eq!((status, binds), (403, 0));
}

#[tokio::test]
async fn untrusted_client_stays_on_relay() {
    let fx = fixture(false);
    let headers = bearer(&fx.state, DeviceAccessScope::Machine);
    let body = offer_body(&client_key(), &fx.host_id, 1);
    let (status, text, binds) = post(&fx, headers, body, fixed_now).await;
    assert_eq!((status, binds), (403, 0));
    assert!(text.contains("DIRECT_UNTRUSTED"), "{text}");
}

#[tokio::test]
async fn substituted_client_identity_is_rejected() {
    let fx = fixture(true);
    let headers = bearer(&fx.state, DeviceAccessScope::Machine);
    let body = offer_body(&SigningKey::from_bytes(&[66; 32]), &fx.host_id, 1);
    let (status, text, binds) = post(&fx, headers, body, fixed_now).await;
    assert_eq!((status, binds), (403, 0));
    assert!(text.contains("DIRECT_BAD_SIGNATURE"), "{text}");
}

#[tokio::test]
async fn replayed_offer_outside_window_is_rejected() {
    let fx = fixture(true);
    let headers = bearer(&fx.state, DeviceAccessScope::Machine);
    let body = offer_body(&client_key(), &fx.host_id, 1);
    let (status, text, binds) = post(&fx, headers, body, skewed_now).await;
    assert_eq!((status, binds), (403, 0));
    assert!(text.contains("DIRECT_OFFER_EXPIRED"), "{text}");
}

#[tokio::test]
async fn offer_for_another_machine_is_rejected() {
    let fx = fixture(true);
    let headers = bearer(&fx.state, DeviceAccessScope::Machine);
    let body = offer_body(&client_key(), "other-host", 1);
    let (status, text, binds) = post(&fx, headers, body, fixed_now).await;
    assert_eq!((status, binds), (403, 0));
    assert!(text.contains("DIRECT_WRONG_TARGET"), "{text}");
}

#[tokio::test]
async fn unknown_protocol_version_gets_no_direct() {
    let fx = fixture(true);
    let headers = bearer(&fx.state, DeviceAccessScope::Machine);
    let body = offer_body(&client_key(), &fx.host_id, 3);
    let (status, text, binds) = post(&fx, headers, body, fixed_now).await;
    assert_eq!((status, binds), (404, 0));
    assert!(text.contains("DIRECT_UNSUPPORTED"), "{text}");
}

#[tokio::test]
async fn verified_offer_without_local_gateway_binds_no_udp() {
    let fx = fixture(true);
    let headers = bearer(&fx.state, DeviceAccessScope::Machine);
    let body = offer_body(&client_key(), &fx.host_id, 1);
    let (status, text, binds) = post(&fx, headers, body, fixed_now).await;
    assert_eq!((status, binds), (503, 0));
    assert!(text.contains("DIRECT_UNAVAILABLE"), "{text}");
}

#[test]
fn gateway_target_must_be_loopback_with_a_real_port() {
    let fx = fixture(false);
    for (bound, expected) in [
        (Some("127.0.0.1:8899"), Some("127.0.0.1:8899")),
        (Some("127.0.0.1:0"), None),
        (Some("0.0.0.0:8899"), None),
        (Some("100.64.0.1:8899"), None),
        (None, None),
    ] {
        *fx.state.bound_address.write() = bound.map(str::to_string);
        assert_eq!(
            local_gateway_addr(&fx.state),
            expected.map(|a| a.parse().unwrap()),
            "{bound:?}"
        );
    }
}

/// Exercises the real router: the route exists, rejects without a bearer, and the
/// body limit fires before the handler buffers an oversized offer.
#[tokio::test]
async fn router_mounts_offer_with_bearer_and_body_limit() {
    let fx = fixture(true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = crate::remote::server::create_remote_router(Arc::clone(&fx.state));
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{addr}/api/v1/direct/offer");
    let send = |body: Vec<u8>| client.post(&url).body(body).send();
    let small = tokio::time::timeout(LIMIT, send(offer_body(&client_key(), &fx.host_id, 1))).await;
    let large = tokio::time::timeout(LIMIT, send(vec![b' '; MAX_DIRECT_BODY_BYTES + 1])).await;
    server.abort();
    assert_eq!(small.expect("bounded").unwrap().status().as_u16(), 401);
    assert_eq!(large.expect("bounded").unwrap().status().as_u16(), 413);
}

/// A loopback STUN server that answers every binding request with `mapped`, after running
/// `on_request`.
async fn fake_stun(
    mapped: SocketAddrV4,
    on_request: impl Fn() + Send + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        let mut request = [0u8; 512];
        while let Ok((len, from)) = socket.recv_from(&mut request).await {
            if len < 20 {
                continue;
            }
            on_request();
            let _ = socket
                .send_to(&binding_response(&request, mapped), from)
                .await;
        }
    });
    (addr, task)
}

/// A STUN binding success for `request` carrying `mapped` as its XOR-MAPPED-ADDRESS.
fn binding_response(request: &[u8; 512], mapped: SocketAddrV4) -> [u8; 32] {
    let mut response = [0u8; 32];
    response[..20].copy_from_slice(&request[..20]);
    response[..2].copy_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
    response[2..4].copy_from_slice(&12u16.to_be_bytes());
    response[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    response[22..24].copy_from_slice(&8u16.to_be_bytes());
    response[25] = 1;
    response[26..28].copy_from_slice(&(mapped.port() ^ STUN_MAGIC_COOKIE_UPPER_16).to_be_bytes());
    response[28..32].copy_from_slice(&(u32::from(*mapped.ip()) ^ STUN_MAGIC_COOKIE).to_be_bytes());
    response
}

fn mapped(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), port)
}

fn stun_manager(stun_servers: Vec<String>) -> DirectHostManager {
    DirectHostManager::new(DirectHostConfig {
        now_ms: fixed_now,
        stun_servers,
        ..DirectHostConfig::default()
    })
}

fn offer_v2_body(signer: &SigningKey, source: &str, target: &str, nat_class: NatClass) -> Vec<u8> {
    serde_json::to_vec(&DirectOfferEnvelopeV2 {
        version: 2,
        source_machine_id: source.into(),
        target_machine_id: target.into(),
        offer: DirectOfferV2::new_at(
            offer_session_id(source, target),
            vec!["127.0.0.1:40000".parse().unwrap()],
            vec![7; 32],
            [3; 32],
            NOW,
            nat_class,
            signer,
        ),
    })
    .unwrap()
}

fn trust(fx: &Fixture, source: &str) {
    let public = STANDARD.encode(client_key().verifying_key().to_bytes());
    DirectTrustStore::at(fx._dir.path())
        .provision(source, &public, false)
        .unwrap();
}

fn host_key(fx: &Fixture) -> ed25519_dalek::VerifyingKey {
    let identity = load_or_generate_machine_identity(fx._dir.path()).unwrap();
    let bytes: [u8; 32] = STANDARD
        .decode(identity.public_key)
        .unwrap()
        .try_into()
        .unwrap();
    ed25519_dalek::VerifyingKey::from_bytes(&bytes).unwrap()
}

/// Posts `body` to a host whose gateway listens on loopback; returns the status and JSON body.
async fn answer(
    fx: &Fixture,
    manager: &DirectHostManager,
    body: &[u8],
) -> (u16, serde_json::Value) {
    *fx.state.bound_address.write() = Some("127.0.0.1:9".into());
    let headers = bearer(&fx.state, DeviceAccessScope::Machine);
    let response = tokio::time::timeout(
        LIMIT,
        handle_offer(Arc::clone(&fx.state), &headers, body, manager),
    )
    .await
    .expect("bounded negotiation");
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn host_answers_v1_offer_from_old_client() {
    let fx = fixture(true);
    let (stun, _server) = fake_stun(mapped(40_000), || {}).await;
    let manager = stun_manager(vec![stun]);
    let body = offer_body(&client_key(), &fx.host_id, 1);
    let (status, json) = answer(&fx, &manager, &body).await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json["version"], 1);
    // The answer decodes as a v1 envelope, whose deny_unknown_fields refuses any v2 field.
    let reply: DirectAnswerEnvelope = serde_json::from_value(json).unwrap();
    assert_eq!(reply.answer.public_endpoint, mapped(40_000));
    let pending: DirectOfferEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(check_answer(&pending.offer, &reply, &host_key(&fx)), Ok(()));
}

#[tokio::test]
async fn host_kill_switch_hides_v2_capability_and_refuses_v2() {
    let fx = fixture(true);
    let (stun, _server) = fake_stun(mapped(40_000), || {}).await;
    let manager = DirectHostManager::new(DirectHostConfig {
        now_ms: fixed_now,
        stun_servers: vec![stun],
        offer_v2: || false,
        ..DirectHostConfig::default()
    });
    let v2 = offer_v2_body(&client_key(), CLIENT, &fx.host_id, NatClass::Unknown);
    let (status, json) = answer(&fx, &manager, &v2).await;
    assert_eq!(status, 404, "{json}");
    assert_eq!(json["error"]["code"], "DIRECT_UNSUPPORTED");
    assert_eq!(manager.udp_binds(), 0, "a refused v2 offer touches no UDP");
    // v1 keeps working with the switch off.
    let (status, json) = answer(&fx, &manager, &offer_body(&client_key(), &fx.host_id, 1)).await;
    assert_eq!(
        (status, json["version"].clone()),
        (200, serde_json::json!(1))
    );

    // The capabilities document drops both v2 fields with the switch off, so a new client
    // sends v1; with it on, a client reads both.
    assert!(direct_capability_fields(false, NatClass::EndpointDependent).is_empty());
    let on = serde_json::Value::Object(direct_capability_fields(true, NatClass::EndpointDependent));
    assert_eq!(on["directOfferV2"], true);
    assert_eq!(on["directNatClass"], "endpoint_dependent");
    let parsed: HostDirectCapabilities = serde_json::from_value(on).unwrap();
    assert!(parsed.direct_offer_v2);
    let off: HostDirectCapabilities = serde_json::from_value(serde_json::Value::Object(
        direct_capability_fields(false, NatClass::EndpointDependent),
    ))
    .unwrap();
    assert_eq!(off, HostDirectCapabilities::default());
}

#[tokio::test]
async fn v2_symmetric_nat_skip_requires_both_ends() {
    const SOURCE: &str = "client-symmetric";
    let fx = fixture(false);
    trust(&fx, SOURCE);
    // Two STUN servers that see different ports: this host maps per destination.
    let (first, _a) = fake_stun(mapped(40_000), || {}).await;
    let (second, _b) = fake_stun(mapped(40_001), || {}).await;
    let manager = stun_manager(vec![first, second]);
    let metrics = &crate::paired_host::direct_metrics::GLOBAL_DIRECT_METRICS;
    let host_peer = |metrics: &crate::paired_host::direct_metrics::DirectPathMetrics| {
        metrics
            .snapshot()
            .peers
            .into_iter()
            .find(|peer| peer.side == DirectSide::Host && peer.peer_id == SOURCE)
            .unwrap_or_default()
    };

    // Both ends endpoint-dependent: the host refuses with the typed reason, and counts a skip,
    // not an attempt or a failure.
    let body = offer_v2_body(
        &client_key(),
        SOURCE,
        &fx.host_id,
        NatClass::EndpointDependent,
    );
    let (status, json) = answer(&fx, &manager, &body).await;
    assert_eq!(status, 409, "{json}");
    assert_eq!(json["error"]["code"], DIRECT_SYMMETRIC_NAT_CODE);
    assert_eq!(host_nat_class(), NatClass::EndpointDependent);
    let after_skip = host_peer(metrics);
    assert_eq!(after_skip.skips.get("symmetric_nat"), Some(&1));
    assert_eq!((after_skip.attempts, after_skip.failures.len()), (0, 0));

    // One symmetric end, or an unknown one, is still answered in v2.
    for own in [NatClass::EndpointIndependent, NatClass::Unknown] {
        let body = offer_v2_body(&client_key(), SOURCE, &fx.host_id, own);
        let (status, json) = answer(&fx, &manager, &body).await;
        assert_eq!(status, 200, "{own:?}: {json}");
        assert_eq!(json["answer"]["natClass"], "endpoint_dependent");
        let reply: DirectAnswerEnvelopeV2 = serde_json::from_value(json).unwrap();
        let pending: DirectOfferEnvelopeV2 = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            check_answer_v2(&pending.offer, &reply, &host_key(&fx)),
            Ok(())
        );
        assert!(reply
            .answer
            .candidates
            .contains(&std::net::SocketAddr::V4(mapped(40_000))));
    }
    assert_eq!(host_peer(metrics).attempts, 2);

    // The client applies the same rule to the class the host publishes, before any offer.
    let published: HostDirectCapabilities = serde_json::from_value(serde_json::Value::Object(
        direct_capability_fields(true, host_nat_class()),
    ))
    .unwrap();
    assert_eq!(
        check_nat_pair(NatClass::EndpointDependent, published.direct_nat_class),
        Err(DirectConnectError::SymmetricNat)
    );
    for own in [NatClass::EndpointIndependent, NatClass::Unknown] {
        assert_eq!(
            check_nat_pair(own, published.direct_nat_class),
            Ok(()),
            "{own:?}"
        );
    }
    assert_eq!(
        check_nat_pair(NatClass::EndpointDependent, NatClass::Unknown),
        Ok(()),
        "an old host publishes no class and is never skipped"
    );

    // A host refusal reaches the client as the typed reason, not as a transport fault.
    let router = axum::Router::new().route(
        "/host/abc/api/v1/direct/offer",
        axum::routing::post(|| async {
            machine_error(StatusCode::CONFLICT, DIRECT_SYMMETRIC_NAT_CODE)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let attempt = DirectAttempt {
        host_id: "host".into(),
        base_url: format!("http://{addr}/host/abc"),
        bearer: "token".into(),
        own_machine_id: SOURCE.into(),
        host_machine_id: fx.host_id.clone(),
        signing_key: client_key(),
        host_key: host_key(&fx),
        tunnel: None,
    };
    let envelope: DirectOfferEnvelopeV2 = serde_json::from_slice(&body).unwrap();
    let refused = tokio::time::timeout(
        LIMIT,
        post_offer::<_, DirectAnswerEnvelopeV2>(&reqwest::Client::new(), &attempt, &envelope),
    )
    .await
    .expect("bounded");
    server.abort();
    assert_eq!(refused.unwrap_err(), DirectConnectError::SymmetricNat);
}

#[tokio::test]
async fn v2_offer_refused_when_lease_revoked_during_gathering() {
    use crate::account::billing::lease::sign_lease;
    let fx = fixture(true);
    let account = SigningKey::from_bytes(&[41; 32]);
    fx.state.set_host_lease_required(true);
    let now_secs = NOW / 1000;
    let lease = sign_lease(&account, &fx.host_id, "owner-key", now_secs + 3600).unwrap();
    let public = STANDARD.encode(account.verifying_key().to_bytes());
    fx.state
        .host_lease
        .set_lease(&public, &fx.host_id, &lease, now_secs)
        .expect("lease");
    // The account suspends this host while the offer is gathering candidates.
    let state = Arc::clone(&fx.state);
    let (first, _a) = fake_stun(mapped(40_000), move || state.host_lease.revoke()).await;
    let (second, _b) = fake_stun(mapped(40_001), || {}).await;
    let manager = stun_manager(vec![first, second]);
    let body = offer_v2_body(&client_key(), CLIENT, &fx.host_id, NatClass::Unknown);
    let (status, json) = answer(&fx, &manager, &body).await;
    assert_eq!(status, 402, "{json}");
    assert_eq!(json["error"]["code"], "REMOTE_SUSPENDED");
    assert_eq!(
        manager.active_tasks(),
        0,
        "no punch task starts after the revoke"
    );
}

/// A loopback host as a paired client reaches it: the offer route served over HTTP with a real
/// [`DirectHostManager`], a reflecting STUN server, and the host's own remote router as the
/// gateway its direct bridges dial. The tasks are aborted on drop.
struct LiveHost {
    fx: Fixture,
    manager: Arc<DirectHostManager>,
    offer_base: String,
    bearer: String,
    stun: SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for LiveHost {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl LiveHost {
    async fn start() -> Self {
        let fx = fixture(true);
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        *fx.state.bound_address.write() = Some(gateway.local_addr().unwrap().to_string());
        let router = crate::remote::server::create_remote_router(Arc::clone(&fx.state));
        let gateway_task = tokio::spawn(async move {
            let _ = axum::serve(gateway, router).await;
        });

        // Answers each binding request with the address it came from, so both ends learn
        // their real loopback endpoints and the punch runs over loopback.
        let stun_socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stun = stun_socket.local_addr().unwrap();
        let stun_task = tokio::spawn(async move {
            let mut request = [0u8; 512];
            while let Ok((len, from)) = stun_socket.recv_from(&mut request).await {
                let SocketAddr::V4(from) = from else { continue };
                if len >= 20 {
                    let _ = stun_socket
                        .send_to(&binding_response(&request, from), from)
                        .await;
                }
            }
        });

        let manager = Arc::new(DirectHostManager::new(DirectHostConfig {
            stun_servers: vec![stun.to_string()],
            ..DirectHostConfig::default()
        }));
        let (state, offers) = (Arc::clone(&fx.state), Arc::clone(&manager));
        let offer_router = axum::Router::new().route(
            "/api/v1/direct/offer",
            axum::routing::post(move |headers: HeaderMap, body: Bytes| {
                let (state, offers) = (Arc::clone(&state), Arc::clone(&offers));
                async move { handle_offer(state, &headers, &body, &offers).await }
            }),
        );
        let offer_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let offer_base = format!("http://{}", offer_listener.local_addr().unwrap());
        let offer_task = tokio::spawn(async move {
            let _ = axum::serve(offer_listener, offer_router).await;
        });

        let headers = bearer(&fx.state, DeviceAccessScope::Machine);
        let bearer = headers[header::AUTHORIZATION]
            .to_str()
            .unwrap()
            .trim_start_matches("Bearer ")
            .to_owned();
        Self {
            fx,
            manager,
            offer_base,
            bearer,
            stun,
            tasks: vec![gateway_task, stun_task, offer_task],
        }
    }

    fn attempt(&self) -> DirectAttempt {
        DirectAttempt {
            host_id: "host".into(),
            base_url: self.offer_base.clone(),
            bearer: self.bearer.clone(),
            own_machine_id: CLIENT.into(),
            host_machine_id: self.fx.host_id.clone(),
            signing_key: client_key(),
            host_key: host_key(&self.fx),
            tunnel: None,
        }
    }

    /// Runs `ferryx-cli direct probe --route direct --samples 1` as its own process would, then
    /// drops its runtime as the process exit does. The runtime is current-thread, so nothing the
    /// probe left queued (such as a QUIC close) runs after the probe returns: a close the probe
    /// does not flush itself never reaches the host. Returns the printed line and the exit code.
    async fn cli_probe(&self) -> (serde_json::Value, i32) {
        let (attempt, bearer, stun) = (self.attempt(), self.bearer.clone(), vec![self.stun]);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let outcome = runtime.block_on(TEST_STUN_SERVERS.scope(stun, async move {
                let http = reqwest::Client::builder().no_proxy().build().unwrap();
                crate::cli::direct::probe_direct(&http, Some(attempt), &bearer, 1).await
            }));
            drop(runtime);
            let _ = done_tx.send(crate::cli::direct::probe_outcome(&outcome));
        });
        let (line, code) = tokio::time::timeout(LIMIT, done_rx)
            .await
            .expect("bounded probe")
            .expect("probe thread finished");
        (serde_json::from_str(&line).unwrap(), code)
    }

    /// One negotiation on the caller's runtime; the guard keeps the session live.
    async fn connect(&self) -> Result<DirectGuard, (DirectFailureReason, String)> {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let attempt = self.attempt();
        let negotiation = TEST_STUN_SERVERS.scope(vec![self.stun], connect_once(&http, &attempt));
        let (_origin, guard) = tokio::time::timeout(LIMIT, negotiation)
            .await
            .expect("bounded negotiation")?;
        Ok(guard)
    }

    /// Waits until every host session slot is free again; `Err` if one is still held after
    /// `within`.
    async fn all_slots_free(&self, within: Duration) -> Result<(), tokio::time::error::Elapsed> {
        let slots = DirectHostConfig::default().max_sessions as u32;
        tokio::time::timeout(within, self.manager.permits.acquire_many(slots))
            .await
            .map(drop)
    }
}

/// Well under the 20 s QUIC idle timeout: a slot freed only by the idle timeout misses it.
const SLOT_RELEASE: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_back_to_back_cli_probes_all_reach_direct_and_free_their_slots() {
    let host = LiveHost::start().await;
    for attempt in 1..=20 {
        let (line, code) = host.cli_probe().await;
        assert_eq!(code, crate::cli::direct::EXIT_OK, "probe {attempt}: {line}");
        assert_eq!(line["route"], "direct", "probe {attempt}: {line}");
        // The exited probe must hand its slot back when it closes, not at the QUIC idle timeout.
        host.all_slots_free(SLOT_RELEASE)
            .await
            .unwrap_or_else(|_| panic!("probe {attempt} still holds its host session slot"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ninth_concurrent_live_session_is_refused_with_reason_capacity() {
    let host = LiveHost::start().await;
    let slots = DirectHostConfig::default().max_sessions;
    let mut live = Vec::with_capacity(slots);
    for session in 1..=slots {
        let guard = host.connect().await.unwrap_or_else(|(reason, message)| {
            panic!("live session {session}: {} {message}", reason.as_str())
        });
        live.push(guard);
    }
    assert_eq!(host.manager.permits.available_permits(), 0);

    let (reason, message) = host
        .connect()
        .await
        .err()
        .expect("a 9th session is refused");
    assert_eq!(reason.as_str(), "capacity", "{message}");
    let (line, code) = host.cli_probe().await;
    assert_eq!(code, crate::cli::direct::EXIT_ROUTE_UNAVAILABLE, "{line}");
    assert_eq!(line["reason"], "capacity", "{line}");

    // Closing the live sessions frees the pool.
    drop(live);
    host.all_slots_free(SLOT_RELEASE)
        .await
        .expect("closed sessions free their host slots");
}

#[path = "direct_lease_tests.rs"]
mod direct_lease_tests;

#[path = "direct_autotrust_tests.rs"]
mod direct_autotrust_tests;
