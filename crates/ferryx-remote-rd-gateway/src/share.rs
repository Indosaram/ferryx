//! Share grants over the gateway: the routes that manage them and the access a viewer gets.
//!
//! The messages are the `ferryx-rd-proto` share-grant payloads, one per route, as the raw request
//! and response body. They have no control tag because all of them come before a remote desktop
//! session exists.
//!
//! An owner device manages grants. A viewer redeems its ticket and then names the grant in
//! [`SHARE_HEADER`] on the pair, stream and agent routes. It needs no Machine grant, but it must
//! arrive through the relay, on the end-to-end session of the account grant its token belongs to.

use std::net::SocketAddr;
use std::sync::{Arc, Weak};

use axum::{
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use ferryx_daemon_protocol::protocol::RdAgentOp;
use ferryx_rd_app::share_grant::{ShareConnection, ShareGrantError};
use ferryx_rd_host::{guests::SHARE_PAIRING_PREFIX, PairingRecord, PairingStore};
use ferryx_rd_proto::{
    GuestPermissions, PairingTrust, ShareGrantIssueRequest, ShareGrantListRequest,
    ShareGrantListResponse, ShareGrantRedeemRequest, ShareGrantRedeemResponse,
    ShareGrantRevokeRequest, ShareGrantRevokeResponse, ShareScope, WireCodec,
};
use ferryx_remote_core::auth::DeviceInfo;

use crate::{
    agent::RdAgentCaller, authenticate, authorize, new_pairing_record, rd_agent_error_response,
    store_error, RdError, RdGatewayAuth, RemoteDesktopHost,
};

pub const SHARE_ISSUE_ROUTE: &str = "/api/v1/remote-desktop/share/issue";
pub const SHARE_REDEEM_ROUTE: &str = "/api/v1/remote-desktop/share/redeem";
pub const SHARE_LIST_ROUTE: &str = "/api/v1/remote-desktop/share/list";
pub const SHARE_REVOKE_ROUTE: &str = "/api/v1/remote-desktop/share/revoke";
/// Names the redeemed grant a viewer's request uses.
pub const SHARE_HEADER: &str = ferryx_paired_host_runtime::client::RD_SHARE_HEADER;

pub(crate) type Peer = Option<axum::Extension<ConnectInfo<SocketAddr>>>;

impl From<ShareGrantError> for RdError {
    fn from(error: ShareGrantError) -> Self {
        let code = match error {
            ShareGrantError::InvalidTtl | ShareGrantError::InvalidLabel => "INVALID_REQUEST",
            ShareGrantError::TooManyGrants => "RD_SHARE_LIMIT",
            ShareGrantError::ViewOnly => "RD_PERMISSION_DENIED",
            ShareGrantError::Ended
            | ShareGrantError::InvalidTicket
            | ShareGrantError::TicketUsed
            | ShareGrantError::TicketExpired
            | ShareGrantError::OtherViewer => "RD_SHARE_REFUSED",
        };
        Self::new(code, error.to_string())
    }
}

pub(crate) fn pairing_id(grant_id: &str) -> String {
    format!("{SHARE_PAIRING_PREFIX}{grant_id}")
}

/// The grant a pairing belongs to, or `None` for a device's own pairing.
pub(crate) fn grant_of_pairing(pairing_id: &str) -> Option<&str> {
    pairing_id.strip_prefix(SHARE_PAIRING_PREFIX)
}

/// The driver identity a share's agent requests run under, whatever the client calls itself.
pub(crate) fn caller(grant_id: &str, label: &str) -> RdAgentCaller {
    RdAgentCaller {
        controller_id: format!("share:{grant_id}"),
        controller_label: label.to_owned(),
        source_machine_id: None,
    }
}

/// Returns the share's own pairing, minting it on first use. The host enforces the scope from the
/// permissions stored with it, and its key stops working when the grant expires. The host also
/// refuses that key from anywhere but the gateway and offers it no direct path.
pub(crate) fn pairing_for_share(
    store: &PairingStore,
    share: &ShareConnection,
    viewer_name: &str,
) -> Result<PairingRecord, RdError> {
    let id = pairing_id(share.grant_id());
    if let Some(record) = store.load(&id).map_err(store_error)? {
        return Ok(record);
    }
    let control = share.scope() == ShareScope::Control;
    // Before the key: a pairing without an authorization counts as the owner's.
    store
        .set_authorization(
            &id,
            PairingTrust::GuestExpiring {
                expires_at_unix_ms: share.expires_at_unix().saturating_mul(1000),
            },
            Some(GuestPermissions {
                keyboard: control,
                mouse: control,
                gamepad: control,
                clipboard: false,
                audio: true,
            }),
        )
        .map_err(store_error)?;
    let record = new_pairing_record(id, viewer_name);
    store.save(record.clone()).map_err(store_error)?;
    Ok(record)
}

/// What a share may ask of the agent route. Everything that reaches past the screen and its input
/// stays with the owner.
pub(crate) fn authorize_op(share: &ShareConnection, op: &RdAgentOp) -> Result<(), RdError> {
    match op {
        RdAgentOp::Status
        | RdAgentOp::HandoffStatus
        | RdAgentOp::ScreenInfo
        | RdAgentOp::Screenshot { .. }
        | RdAgentOp::WaitScreenChange { .. } => share.authorize_view()?,
        RdAgentOp::DriverClaim { .. }
        | RdAgentOp::DriverHeartbeat { .. }
        | RdAgentOp::DriverRelease { .. }
        | RdAgentOp::Action { .. }
        | RdAgentOp::Batch { .. }
        | RdAgentOp::ReleaseAll { .. } => share.authorize_control()?,
        RdAgentOp::SwitchDisplay { .. }
        | RdAgentOp::ClipboardRead
        | RdAgentOp::ClipboardWrite { .. }
        | RdAgentOp::RequestHelp { .. }
        | RdAgentOp::DoneHandoff { .. }
        | RdAgentOp::Disconnect => {
            return Err(RdError::new(
                "RD_PERMISSION_DENIED",
                "a share covers the screen and its input only",
            ))
        }
    }
    Ok(())
}

fn relay_required() -> RdError {
    RdError::new(
        "RD_SHARE_RELAY_REQUIRED",
        "a remote desktop share works only through the relay",
    )
}

/// The device behind a viewer's request, refused unless the relay session of its own account
/// grant opened the connection.
async fn authorize_relayed(
    auth: &Arc<dyn RdGatewayAuth>,
    headers: &HeaderMap,
    peer: &Peer,
) -> Result<DeviceInfo, Box<Response>> {
    let device = authenticate(auth, headers).await?;
    let session_key = peer
        .as_ref()
        .and_then(|axum::Extension(ConnectInfo(peer))| auth.relayed_device_key(peer))
        .map(|key| base64::engine::general_purpose::STANDARD.encode(key));
    if session_key.is_none() || session_key.as_deref() != device.attach_public_key.as_deref() {
        return Err(Box::new(rd_agent_error_response(relay_required())));
    }
    Ok(device)
}

/// Authorizes a pair, stream or agent request: as a viewer when it names a share, and otherwise
/// as a Machine device with Control.
pub(crate) async fn authorize_access(
    auth: &Arc<dyn RdGatewayAuth>,
    headers: &HeaderMap,
    peer: &Peer,
) -> Result<(DeviceInfo, Option<ShareConnection>), Box<Response>> {
    let Some(grant_id) = headers.get(SHARE_HEADER) else {
        return Ok((authorize(auth, headers).await?, None));
    };
    let device = authorize_relayed(auth, headers, peer).await?;
    let share = grant_id
        .to_str()
        .map_err(|_| ShareGrantError::Ended)
        .and_then(|grant_id| {
            auth.remote_desktop()
                .share_grants()
                .connect(grant_id, &device.id)
        })
        .map_err(|error| Box::new(rd_agent_error_response(error.into())))?;
    Ok((device, Some(share)))
}

/// Waits for the share to end; a request without one never does.
pub(crate) async fn ended(share: Option<&ShareConnection>) {
    match share {
        Some(share) => share.ended().await,
        None => std::future::pending().await,
    }
}

fn decode<T: WireCodec>(body: &[u8]) -> Result<T, RdError> {
    T::decode(body).map_err(|error| RdError::new("INVALID_REQUEST", error.to_string()))
}

fn encode<T: WireCodec>(message: &T) -> Result<Vec<u8>, RdError> {
    message
        .encode()
        .map_err(|error| RdError::new("INTERNAL_ERROR", error.to_string()))
}

fn respond(result: Result<Vec<u8>, RdError>) -> Response {
    match result {
        Ok(body) => (
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::CONTENT_TYPE, "application/octet-stream"),
            ],
            body,
        )
            .into_response(),
        Err(error) => rd_agent_error_response(error),
    }
}

/// Runs the owner's share route `action` on `host`: its wire request in, its wire answer out.
/// The daemon calls it for shares of its own desktop. Redeeming needs a relayed device, so it is
/// refused here.
pub fn owner_share_request(
    host: &RemoteDesktopHost,
    action: &str,
    body: &[u8],
) -> Result<Vec<u8>, RdError> {
    let grants = host.share_grants();
    match action {
        "issue" => {
            let request: ShareGrantIssueRequest = decode(body)?;
            encode(&grants.issue(&request.label, request.scope, request.ttl_secs)?)
        }
        "list" => {
            decode::<ShareGrantListRequest>(body)?;
            encode(&ShareGrantListResponse {
                grants: grants.list(),
            })
        }
        "revoke" => {
            let request: ShareGrantRevokeRequest = decode(body)?;
            encode(&ShareGrantRevokeResponse {
                revoked: grants.revoke(&request.grant_id),
            })
        }
        _ => Err(relay_required()),
    }
}

async fn owner_response(
    auth: &Arc<dyn RdGatewayAuth>,
    headers: &HeaderMap,
    action: &str,
    body: &[u8],
) -> Response {
    if let Err(response) = authorize(auth, headers).await {
        return *response;
    }
    respond(owner_share_request(auth.remote_desktop(), action, body))
}

pub(crate) async fn issue_handler(
    State(auth): State<Arc<dyn RdGatewayAuth>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    owner_response(&auth, &headers, "issue", &body).await
}

pub(crate) async fn list_handler(
    State(auth): State<Arc<dyn RdGatewayAuth>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    owner_response(&auth, &headers, "list", &body).await
}

pub(crate) async fn revoke_handler(
    State(auth): State<Arc<dyn RdGatewayAuth>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    owner_response(&auth, &headers, "revoke", &body).await
}

/// Takes back what a share reached once it ends: its driver lease, its pairing and its sessions.
async fn clean_up_when_ended(host: Weak<RemoteDesktopHost>, share: ShareConnection) {
    share.ended().await;
    let Some(host) = host.upgrade() else {
        return;
    };
    let caller = caller(share.grant_id(), "share");
    let driving = host
        .agent_service()
        .active_lease_summary()
        .is_some_and(|lease| lease.controller_id == caller.controller_id);
    if driving {
        if let Err(error) = host.execute_agent_op(caller, RdAgentOp::Disconnect).await {
            tracing::warn!(error = %error.message, "releasing an ended share's driver lease failed");
        }
    }
    let cleanup = ferryx_foundation::task::spawn_blocking(move || host.end_share(share.grant_id()));
    if let Err(error) = cleanup.await {
        tracing::warn!(%error, "remote desktop share cleanup failed");
    }
}

pub(crate) async fn redeem_handler(
    State(auth): State<Arc<dyn RdGatewayAuth>>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let device = match authorize_relayed(&auth, &headers, &peer).await {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let host = auth.remote_desktop();
    respond(
        decode::<ShareGrantRedeemRequest>(&body).and_then(|request| {
            let share =
                host.share_grants()
                    .redeem(&request.grant_id, &request.ticket, &device.id)?;
            let response = ShareGrantRedeemResponse {
                scope: share.scope(),
                expires_at_unix: share.expires_at_unix(),
            };
            let answer = encode(&response)?;
            tokio::spawn(clean_up_when_ended(Arc::downgrade(host), share));
            Ok(answer)
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{router_with_auth, STREAM_ROUTE};
    use axum::http::StatusCode;
    use ferryx_paired_host::direct::datagram::DirectDatagramPeer;
    use ferryx_rd_app::{ClientSession, SessionConfig, SessionEvent};
    use ferryx_rd_host::session::{
        stop_server, DisplayInfo, HostConfig, HostServer, SyntheticHostSpec,
        QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES,
    };
    use ferryx_rd_proto::{
        Capabilities, ControlMessage, InputEvent, StreamCodecPreference, TakeControlRequest,
    };
    use ferryx_remote_core::auth::{DeviceAccessScope, DevicePermission};
    use futures_util::StreamExt;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio::sync::watch;
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    const BOUND: Duration = Duration::from_secs(20);
    const OWNER: &str = "owner";
    const VIEWER: &str = "viewer";
    const VIEWER_KEY: [u8; 32] = [7; 32];
    const LAN: u16 = 1;
    const RELAY: u16 = 2;
    const OTHER_RELAY: u16 = 3;

    /// Two devices, each with its id as its token: the owner's machine and a phone of the account
    /// that has no Machine grant.
    struct Auth {
        host: Arc<RemoteDesktopHost>,
        relayed: parking_lot::Mutex<HashMap<u16, [u8; 32]>>,
        revoked: watch::Sender<bool>,
        _dir: tempfile::TempDir,
    }

    #[async_trait::async_trait]
    impl RdGatewayAuth for Auth {
        fn extract_token(&self, headers: &HeaderMap) -> Option<String> {
            Some(headers.get("authorization")?.to_str().ok()?.to_owned())
        }

        async fn validate_token(&self, token: &str) -> Result<DeviceInfo, ()> {
            let (access_scope, key) = match token {
                OWNER => (DeviceAccessScope::Machine, None),
                VIEWER => (DeviceAccessScope::Mirror, Some(VIEWER_KEY)),
                _ => return Err(()),
            };
            Ok(DeviceInfo {
                id: token.to_owned(),
                name: token.to_owned(),
                permission: DevicePermission::Control,
                access_scope,
                created_at: 0,
                last_seen_at: 0,
                revoked: false,
                installation_id: None,
                attach_public_key: key
                    .map(|key| base64::engine::general_purpose::STANDARD.encode(key)),
                account_machine_id: None,
                ssh_login_grant: false,
            })
        }

        fn device_revocation(&self, _device_id: &str) -> Result<watch::Receiver<bool>, ()> {
            Ok(self.revoked.subscribe())
        }

        fn remote_desktop(&self) -> &Arc<RemoteDesktopHost> {
            &self.host
        }

        fn lookup_direct_datagram_peer(&self, _peer: &SocketAddr) -> Option<DirectDatagramPeer> {
            None
        }

        fn relayed_device_key(&self, peer: &SocketAddr) -> Option<[u8; 32]> {
            self.relayed.lock().get(&peer.port()).copied()
        }
    }

    fn auth() -> Arc<Auth> {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = Arc::new(RemoteDesktopHost::new(Some(dir.path().to_path_buf())));
        host.set_test_worker_control_probe(Arc::new(|| None));
        Arc::new(Auth {
            host,
            relayed: parking_lot::Mutex::new(HashMap::from([
                (RELAY, VIEWER_KEY),
                (OTHER_RELAY, [8; 32]),
            ])),
            revoked: watch::channel(false).0,
            _dir: dir,
        })
    }

    fn state(auth: &Arc<Auth>) -> State<Arc<dyn RdGatewayAuth>> {
        State(Arc::clone(auth) as Arc<dyn RdGatewayAuth>)
    }

    fn from(port: u16) -> Peer {
        Some(axum::Extension(ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            port,
        )))))
    }

    fn headers(token: &str, grant_id: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", token.parse().unwrap());
        if let Some(grant_id) = grant_id {
            headers.insert(SHARE_HEADER, grant_id.parse().unwrap());
        }
        headers
    }

    fn body<T: WireCodec>(message: &T) -> Bytes {
        message.encode().unwrap().into()
    }

    async fn read<T: WireCodec>(response: Response) -> T {
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        T::decode(&body).unwrap()
    }

    async fn code(response: Response) -> String {
        assert!(!response.status().is_success());
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let code = body["error"]["code"].as_str().or(body["code"].as_str());
        code.expect("error code").to_owned()
    }

    /// The code of a refusal a paired client can read, which takes the error envelope only.
    async fn typed_code(response: Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let envelope: ferryx_remote_core::machine_error::ErrorEnvelope =
            serde_json::from_slice(&body).unwrap();
        envelope.error.code
    }

    fn issue(auth: &Auth, scope: ShareScope) -> ShareGrantRedeemRequest {
        let issued = auth.host.share_grants().issue("", scope, 60).unwrap();
        ShareGrantRedeemRequest {
            grant_id: issued.grant_id,
            ticket: issued.ticket,
        }
    }

    fn redeem(auth: &Auth, scope: ShareScope) -> ShareConnection {
        let request = issue(auth, scope);
        auth.host
            .share_grants()
            .redeem(&request.grant_id, &request.ticket, VIEWER)
            .unwrap()
    }

    #[tokio::test]
    async fn an_owner_shares_and_an_account_device_redeems_once_through_the_relay() {
        let auth = auth();
        let request = ShareGrantIssueRequest {
            label: "Alice".into(),
            scope: ShareScope::Control,
            ttl_secs: 60,
        };
        let refused = issue_handler(state(&auth), headers(VIEWER, None), body(&request)).await;
        assert_eq!(code(refused).await, "MACHINE_ACCESS_REQUIRED");
        let issued: ferryx_rd_proto::ShareGrantIssueResponse =
            read(issue_handler(state(&auth), headers(OWNER, None), body(&request)).await).await;

        let ticket = body(&ShareGrantRedeemRequest {
            grant_id: issued.grant_id.clone(),
            ticket: issued.ticket,
        });
        // Neither a LAN caller nor another device's relay session may use the token.
        for port in [LAN, OTHER_RELAY] {
            let refused = redeem_handler(
                state(&auth),
                from(port),
                headers(VIEWER, None),
                ticket.clone(),
            )
            .await;
            assert_eq!(typed_code(refused).await, "RD_SHARE_RELAY_REQUIRED");
        }
        let redeemed: ShareGrantRedeemResponse = read(
            redeem_handler(
                state(&auth),
                from(RELAY),
                headers(VIEWER, None),
                ticket.clone(),
            )
            .await,
        )
        .await;
        assert_eq!(redeemed.scope, ShareScope::Control);
        assert_eq!(redeemed.expires_at_unix, issued.expires_at_unix);
        let reused = redeem_handler(state(&auth), from(RELAY), headers(VIEWER, None), ticket).await;
        assert_eq!(typed_code(reused).await, "RD_SHARE_REFUSED");

        let listed: ShareGrantListResponse = read(
            list_handler(
                state(&auth),
                headers(OWNER, None),
                body(&ShareGrantListRequest {}),
            )
            .await,
        )
        .await;
        assert_eq!(listed.grants.len(), 1);
        assert_eq!(listed.grants[0].label, "Alice");
        assert!(listed.grants[0].active);

        let revoke = body(&ShareGrantRevokeRequest {
            grant_id: issued.grant_id,
        });
        for revoked in [true, false] {
            let response: ShareGrantRevokeResponse =
                read(revoke_handler(state(&auth), headers(OWNER, None), revoke.clone()).await)
                    .await;
            assert_eq!(response.revoked, revoked);
        }
    }

    #[tokio::test]
    async fn a_share_grants_only_its_own_viewer_access_over_the_relay() {
        let auth = auth();
        let share = redeem(&auth, ShareScope::Watch);
        let dynamic = Arc::clone(&auth) as Arc<dyn RdGatewayAuth>;
        let grant = Some(share.grant_id());

        let (_, granted) = authorize_access(&dynamic, &headers(VIEWER, grant), &from(RELAY))
            .await
            .unwrap();
        assert_eq!(granted.unwrap().scope(), ShareScope::Watch);

        for (headers, port, expected) in [
            (headers(VIEWER, None), RELAY, "MACHINE_ACCESS_REQUIRED"),
            (headers(VIEWER, grant), LAN, "RD_SHARE_RELAY_REQUIRED"),
            (headers(VIEWER, Some("other")), RELAY, "RD_SHARE_REFUSED"),
        ] {
            let refused = authorize_access(&dynamic, &headers, &from(port))
                .await
                .unwrap_err();
            assert_eq!(code(*refused).await, expected);
        }
    }

    #[tokio::test]
    async fn only_a_control_share_takes_control_and_ending_it_gives_the_desktop_back() {
        let auth = auth();
        let claim = |share: &ShareConnection| {
            crate::agent_handler(
                state(&auth),
                from(RELAY),
                headers(VIEWER, Some(share.grant_id())),
                Ok(axum::Json(crate::agent::RdAgentHttpRequest {
                    controller_id: "anything".into(),
                    controller_label: "anything".into(),
                    source_machine_id: None,
                    op: RdAgentOp::DriverClaim { ttl_secs: None },
                })),
            )
        };
        let watch = redeem(&auth, ShareScope::Watch);
        assert_eq!(code(claim(&watch).await).await, "RD_PERMISSION_DENIED");
        assert!(auth.host.agent_service().active_lease_summary().is_none());
        for (op, allowed) in [
            (RdAgentOp::ScreenInfo, true),
            (RdAgentOp::ReleaseAll { lease_token: None }, false),
            (
                RdAgentOp::Batch {
                    actions: Vec::new(),
                    lease_token: None,
                },
                false,
            ),
            (RdAgentOp::ClipboardRead, false),
        ] {
            assert_eq!(authorize_op(&watch, &op).is_ok(), allowed, "{op:?}");
        }

        let control = redeem(&auth, ShareScope::Control);
        assert!(authorize_op(&control, &RdAgentOp::ReleaseAll { lease_token: None }).is_ok());
        assert!(authorize_op(&control, &RdAgentOp::ClipboardRead).is_err());
        assert_eq!(claim(&control).await.status(), StatusCode::OK);
        let lease = auth.host.agent_service().active_lease_summary().unwrap();
        assert_eq!(lease.controller_id, format!("share:{}", control.grant_id()));
        let store = auth.host.store().unwrap();
        let pairing = pairing_for_share(&store, &control, VIEWER).unwrap();

        auth.host.share_grants().revoke(control.grant_id());
        assert_eq!(code(claim(&control).await).await, "RD_SHARE_REFUSED");
        clean_up_when_ended(Arc::downgrade(&auth.host), control).await;
        assert!(auth.host.agent_service().active_lease_summary().is_none());
        assert!(store.load(&pairing.id).unwrap().is_none());
    }

    #[test]
    fn a_restarted_host_forgets_old_shares_and_keeps_device_pairings() {
        let auth = auth();
        let store = auth.host.store().unwrap();
        let live = pairing_for_share(&store, &redeem(&auth, ShareScope::Watch), VIEWER).unwrap();
        // Issued by another process, so this one does not know its grant.
        let old = redeem(&self::auth(), ShareScope::Watch);
        let stale = pairing_for_share(&store, &old, VIEWER).unwrap();
        let device = crate::pairing_for_device(&store, VIEWER, VIEWER).unwrap();

        auth.host.forget_stale_shares(&store).unwrap();
        assert!(store.load(&live.id).unwrap().is_some());
        assert!(store.load(&stale.id).unwrap().is_none());
        assert!(store.load(&device.id).unwrap().is_some());
    }

    async fn a_share_streams_until_it_is_revoked(scope: ShareScope) {
        tokio::time::timeout(BOUND, async {
            let auth = auth();
            let host_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let host_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            auth.host.set_test_endpoints(
                host_tcp.local_addr().unwrap(),
                host_udp.local_addr().unwrap(),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = router_with_auth(Arc::clone(&auth) as Arc<dyn RdGatewayAuth>);
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
            });
            let share = redeem(&auth, scope);
            let open = || async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                let port = tcp.local_addr().unwrap().port();
                auth.relayed.lock().insert(port, VIEWER_KEY);
                let mut request = format!("ws://{addr}{STREAM_ROUTE}")
                    .into_client_request()
                    .unwrap();
                request
                    .headers_mut()
                    .extend(headers(VIEWER, Some(share.grant_id())));
                tokio_tungstenite::client_async(request, tcp).await
            };
            let (mut viewer, _) = open().await.expect("upgrade");
            let (mut bridged, _) = host_tcp.accept().await.expect("bridge dials the host");
            bridged.write_all(b"screen").await.unwrap();
            let frame = viewer.next().await.unwrap().unwrap().into_data();
            assert!(frame.ends_with(b"screen"), "{frame:?}");

            auth.host.share_grants().revoke(share.grant_id());
            while let Some(Ok(_)) = viewer.next().await {}
            match open().await {
                Err(tungstenite::Error::Http(response)) => {
                    assert_eq!(response.status(), 403);
                    let body: serde_json::Value =
                        serde_json::from_slice(response.body().as_deref().unwrap()).unwrap();
                    assert_eq!(body["error"]["code"], "RD_SHARE_REFUSED");
                }
                other => panic!("an ended share opened a stream: {:?}", other.is_ok()),
            }
            server.abort();
        })
        .await
        .expect("the revoked stream stayed open");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_watch_share_streams_until_it_is_revoked() {
        a_share_streams_until_it_is_revoked(ShareScope::Watch).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_control_share_streams_until_it_is_revoked() {
        a_share_streams_until_it_is_revoked(ShareScope::Control).await;
    }

    /// A real host and client over the pairing a share mints.
    fn host_receives_input(scope: ShareScope) -> bool {
        let auth = auth();
        let store = auth.host.store().unwrap();
        let record = pairing_for_share(&store, &redeem(&auth, scope), VIEWER).unwrap();
        let (host, observer) = HostServer::bind_synthetic_for_test(
            HostConfig {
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
                allow_clipboard: Arc::new(AtomicBool::new(true)),
                allow_microphone: Arc::new(AtomicBool::new(false)),
                max_udp_payload_bytes: QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES,
            },
            SyntheticHostSpec {
                keyframe_bytes: vec![0x42; 600],
                codec: StreamCodecPreference::Hevc,
                audio_pcm_48khz_f32_le: Vec::new(),
                width: 16,
                height: 16,
                frame_interval: Duration::from_secs(1) / 60,
                refuses_input: false,
            },
        )
        .unwrap();
        let tcp = host.tcp_addr().unwrap();
        let udp = host.udp_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let served = std::thread::spawn({
            let stop = Arc::clone(&stop);
            move || host.serve_with_stop(stop)
        });

        let mut config = SessionConfig::direct("127.0.0.1", VIEWER);
        config.tcp_port = tcp.port();
        config.udp_port = udp.port();
        // The host tells this client nothing about its limits, so the client does not check its
        // own input and only the host can refuse it. Without the motion lane every key gets a
        // plain acknowledgement.
        let withheld = Capabilities::GUEST_PERMISSIONS
            | Capabilities::STREAM_OPTIONS
            | Capabilities::UDP_INPUT
            | Capabilities::INPUT_ECHO
            | Capabilities::DIRECT_PATH;
        config.capabilities =
            Capabilities::from_bits_retain(config.capabilities.bits() & !withheld.bits());
        let session = ClientSession::new(config).unwrap();
        session
            .connect_with_pairing(ferryx_rd_app::PairingRecord::new(
                record.id,
                "synthetic",
                record.key.to_vec(),
                0,
            ))
            .unwrap();
        let key = InputEvent::unicode_char(65, 0.0, 0.0);
        let next_ack = || loop {
            if let SessionEvent::InputAck { success, .. } = session.receive_tcp_event()? {
                return Ok::<bool, ferryx_rd_app::SessionError>(success);
            }
        };
        session.send_input(key).unwrap();
        let accepted = next_ack().unwrap();
        if scope == ShareScope::Watch {
            // The host refuses to hand over control, or ends the session for asking. Either way
            // the next input does not get through.
            session
                .send_control(ControlMessage::TakeControlRequest(TakeControlRequest {}))
                .unwrap();
            let _ = session.send_input(key);
            assert!(!next_ack().unwrap_or(false));
        } else {
            assert!(observer.wait_for_input(|event| event.key_code == 65, BOUND));
        }
        let _ = session.disconnect();
        stop_server(&stop, tcp);
        served.join().unwrap().unwrap();
        assert_eq!(accepted, !observer.observed_inputs().is_empty());
        accepted
    }

    #[test]
    fn the_host_takes_input_from_a_control_share_only() {
        assert!(host_receives_input(ShareScope::Control));
        assert!(!host_receives_input(ShareScope::Watch));
    }
}
