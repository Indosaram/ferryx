//! In-process Noise IK E2E mock relay for `paired_host` tests.
//!
//! Runs a loopback gateway (`gateway: Router`) behind a mock relay exposing:
//! - `POST /api/v1/attach/session` (allocates an opaque session id)
//! - `GET /tunnel/opaque/{session_id}` (completes the Noise IK attach handshake and forwards
//!   HTTP/1.1 + FXMUX1 + WebSocket traffic straight to `gateway`)
//!
//! Plaintext `/host/*` requests are never served.

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    extract::{Path, State, WebSocketUpgrade},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

use crate::remote::{
    attach_identity::{
        generate_attach_identity, load_or_generate_canonical_attach_identity, AttachIdentity,
    },
    attach_router::AxumWebSocketStream,
    auth::{AuthManager, DeviceAccessScope, DevicePermission},
    relay_client::RelayClient,
    state::RemoteGatewayState,
    relay_server::RELAY_E2E_HEADER,
    session_transport::{establish_session, serve_secure_gateway, SessionTransport},
};

use super::{
    inventory::{GrantScope, HostAttach, HostView, Pairing},
    service::PairedHostService,
};

pub(crate) type AllocationHook =
    Arc<dyn Fn(&Value) -> Option<(StatusCode, Option<Value>)> + Send + Sync>;

pub(crate) struct MockE2eRelay {
    pub origin: String,
    pub addr: SocketAddr,
    pub attach_public_key: String,
    default_machine_id: String,
    enrollment_epoch: &'static str,
    attach: Arc<AttachIdentity>,
    shutdown: watch::Sender<bool>,
    gateway_task: JoinHandle<()>,
    relay_task: JoinHandle<()>,
}

pub(crate) struct MockE2eDirect {
    pub origin: String,
    pub addr: SocketAddr,
    pub shutdown: watch::Sender<bool>,
    server_task: JoinHandle<()>,
}

#[derive(Clone)]
struct MockDirectState {
    machine_id: String,
    attach: Arc<AttachIdentity>,
    gateway_addr: SocketAddr,
    shutdown: watch::Sender<bool>,
}

#[derive(Clone)]
struct MockRelayState {
    default_machine_id: String,
    enrollment_epoch: &'static str,
    attach: Arc<AttachIdentity>,
    gateway_addr: SocketAddr,
    /// `session_id -> machine_id` bound into the Noise IK handshake prologue.
    sessions: Arc<Mutex<HashMap<String, String>>>,
    allocation_hook: Option<AllocationHook>,
    relay_delay: Option<Duration>,
}

impl MockE2eRelay {
    pub(crate) async fn spawn(machine_id: &str, gateway: Router) -> Self {
        Self::spawn_full(machine_id, "", gateway, None, None).await
    }

    pub(crate) async fn spawn_with_relay_delay(
        machine_id: &str,
        gateway: Router,
        delay: Duration,
    ) -> Self {
        Self::spawn_full(machine_id, "", gateway, None, Some(delay)).await
    }

    /// A relay whose machine is enrolled at `epoch`, which every attach handshake must name.
    pub(crate) async fn spawn_enrolled(
        machine_id: &str,
        epoch: &'static str,
        gateway: Router,
    ) -> Self {
        Self::spawn_full(machine_id, epoch, gateway, None, None).await
    }

    /// Stores this relay's machine in `service` with the credential the fixture gateways expect.
    pub(crate) async fn pair(&self, service: &PairedHostService) -> HostView {
        self.pair_with(service, "fixture-secret").await
    }

    /// [`Self::pair`] with a specific device token.
    pub(crate) async fn pair_with(&self, service: &PairedHostService, token: &str) -> HostView {
        service
            .test_pair_announced(
                Pairing {
                    relay_origin: self.origin.clone(),
                    machine_id: self.default_machine_id.clone(),
                    display_label: "fixture".into(),
                    grant_scope: GrantScope::Machine,
                    device_token: token.into(),
                },
                "fixture",
                HostAttach {
                    machine_attach_public_key: self.attach_public_key.clone(),
                    enrollment_epoch: self.enrollment_epoch.into(),
                },
            )
            .await
            .unwrap()
    }

    pub(crate) async fn spawn_with_allocation_hook(
        machine_id: &str,
        gateway: Router,
        hook: AllocationHook,
    ) -> Self {
        Self::spawn_full(machine_id, "", gateway, Some(hook), None).await
    }

    async fn spawn_full(
        default_machine_id: &str,
        enrollment_epoch: &'static str,
        gateway: Router,
        allocation_hook: Option<AllocationHook>,
        relay_delay: Option<Duration>,
    ) -> Self {
        let attach = Arc::new(generate_attach_identity());
        let attach_public_key = attach.public_key.clone();

        let (shutdown, mut gw_stop) = watch::channel(false);
        let mut relay_stop = shutdown.subscribe();

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gw_listener.local_addr().unwrap();
        let gateway_task = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gateway)
                .with_graceful_shutdown(async move {
                    let _ = gw_stop.changed().await;
                })
                .await;
        });

        let state = MockRelayState {
            default_machine_id: default_machine_id.to_owned(),
            enrollment_epoch,
            attach: Arc::clone(&attach),
            gateway_addr,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            allocation_hook,
            relay_delay,
        };

        let relay_router = Router::new()
            .route("/api/v1/attach/session", post(attach_session))
            .route("/tunnel/opaque/{session_id}", get(tunnel_opaque))
            .with_state(state);

        let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = relay_listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let relay_task = tokio::spawn(async move {
            let _ = axum::serve(relay_listener, relay_router)
                .with_graceful_shutdown(async move {
                    let _ = relay_stop.changed().await;
                })
                .await;
        });

        Self {
            origin,
            addr,
            attach_public_key,
            default_machine_id: default_machine_id.to_owned(),
            enrollment_epoch,
            attach,
            shutdown,
            gateway_task,
            relay_task,
        }
    }

    /// Spawns a direct-gateway loopback endpoint sharing this relay's Noise IK attach identity.
    /// Serves `GET /api/v1/attach` (Noise IK + FXMUX1 forwarding back to `gateway`) alongside
    /// every route on `gateway`. Sending `true` on `direct.shutdown` immediately tears down active
    /// `/api/v1/attach` tunnels and refuses new attaches.
    pub(crate) async fn spawn_direct(&self, gateway: Router) -> MockE2eDirect {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let (shutdown, mut stop) = watch::channel(false);
        let state = MockDirectState {
            machine_id: self.default_machine_id.clone(),
            attach: Arc::clone(&self.attach),
            gateway_addr: addr,
            shutdown: shutdown.clone(),
        };
        let attach_router = Router::new()
            .route("/api/v1/attach", get(direct_attach))
            .with_state(state);
        let router = gateway.merge(attach_router);
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stop.changed().await;
                })
                .await;
        });
        MockE2eDirect {
            origin,
            addr,
            shutdown,
            server_task,
        }
    }

    pub(crate) async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        self.relay_task.abort();
        self.gateway_task.abort();
        let _ = self.relay_task.await;
        let _ = self.gateway_task.await;
    }

    pub(crate) async fn shutdown_graceful(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.relay_task).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.gateway_task).await;
    }
}

impl MockE2eDirect {
    pub(crate) async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        self.server_task.abort();
        let _ = self.server_task.await;
    }
}

async fn direct_attach(State(state): State<MockDirectState>, ws: WebSocketUpgrade) -> Response {
    let mut stop = state.shutdown.subscribe();
    if *stop.borrow() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    ws.on_upgrade(move |socket| async move {
        let stream = AxumWebSocketStream::new(socket);
        let Ok(SessionTransport::Attached { secure, .. }) = establish_session(
            stream,
            true,
            Some(&state.attach),
            &state.machine_id,
            super::attach::DIRECT_ATTACH_SESSION_ID,
            "",
            |_| true,
        )
        .await
        else {
            return;
        };
        let gateway_addr = state.gateway_addr;
        tokio::select! {
            _ = stop.changed() => {}
            _ = serve_secure_gateway(secure, move || async move {
                let tcp = tokio::net::TcpStream::connect(gateway_addr).await?;
                let _ = tcp.set_nodelay(true);
                Ok(tcp)
            }) => {}
        }
    })
}

async fn attach_session(State(state): State<MockRelayState>, Json(body): Json<Value>) -> Response {
    if let Some(delay) = state.relay_delay {
        tokio::time::sleep(delay).await;
    }
    if let Some(hook) = &state.allocation_hook {
        if let Some((status, error_body)) = hook(&body) {
            let mut resp = match error_body {
                Some(val) => (status, Json(val)).into_response(),
                None => status.into_response(),
            };
            resp.headers_mut()
                .insert(RELAY_E2E_HEADER, HeaderValue::from_static("1"));
            return resp;
        }
    }
    let machine_id = body
        .get("machineId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.default_machine_id)
        .to_owned();
    let session_id = uuid::Uuid::new_v4().to_string();
    state
        .sessions
        .lock()
        .insert(session_id.clone(), machine_id.clone());
    let mut resp = Json(json!({
        "sessionId": session_id,
        "machineId": machine_id,
        "opaque": true
    }))
    .into_response();
    resp.headers_mut()
        .insert(RELAY_E2E_HEADER, HeaderValue::from_static("1"));
    resp
}

async fn tunnel_opaque(
    State(state): State<MockRelayState>,
    Path(session_id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(machine_id) = state.sessions.lock().remove(&session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.on_upgrade(move |socket| async move {
        let stream = AxumWebSocketStream::new(socket);
        let Ok(SessionTransport::Attached { secure, .. }) = establish_session(
            stream,
            true,
            Some(&state.attach),
            &machine_id,
            &session_id,
            state.enrollment_epoch,
            |_| true,
        )
        .await
        else {
            return;
        };
        let gateway_addr = state.gateway_addr;
        let _ = serve_secure_gateway(secure, move || async move {
            let tcp = tokio::net::TcpStream::connect(gateway_addr).await?;
            let _ = tcp.set_nodelay(true);
            Ok(tcp)
        })
        .await;
    })
}

/// Pairs `service` with a running host over its relay, the way an account grant does: the host
/// issues a single-use grant and trades it for a device bound to this client's attach key. The
/// host's control channel must answer one round trip first, so the machine is reachable.
pub(crate) async fn pair_running_host(
    service: &PairedHostService,
    relay: &RelayClient,
    auth: &AuthManager,
    relay_origin: &str,
    scope: DeviceAccessScope,
) -> anyhow::Result<HostView> {
    relay_ready(relay).await?;
    let grant = auth
        .issue_test_grant(DevicePermission::Control, scope)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (client_key, machine_key) = crate::ipc::run_blocking(|| {
        let client = super::secure_http::client_attach_public_key()
            .map_err(|error| crate::ipc::IpcError::internal(error.code))?;
        let machine = load_or_generate_canonical_attach_identity()
            .map_err(|error| crate::ipc::IpcError::internal(error.to_string()))?;
        Ok((client, machine.public_key))
    })
    .await
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (token, device) = auth
        .exchange_pairing_code_from(&grant, "Ferryx Desktop", None, Some(&client_key), None)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    service
        .test_pair_announced(
            Pairing {
                relay_origin: relay_origin.to_owned(),
                machine_id: relay.machine_id().to_owned(),
                display_label: "Fixture host".into(),
                grant_scope: match scope {
                    DeviceAccessScope::Machine => GrantScope::Machine,
                    DeviceAccessScope::Mirror => GrantScope::Mirror,
                },
                device_token: token,
            },
            &device.id,
            HostAttach {
                machine_attach_public_key: machine_key,
                enrollment_epoch: String::new(),
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.code))
}

/// [`pair_running_host`] for a daemon whose gateway runs in relay mode, at machine scope.
pub(crate) async fn pair_gateway(
    service: &PairedHostService,
    gateway: &RemoteGatewayState,
    relay_origin: &str,
) -> anyhow::Result<HostView> {
    pair_gateway_at(service, gateway, relay_origin, DeviceAccessScope::Machine).await
}

/// [`pair_gateway`] at an explicit scope.
pub(crate) async fn pair_gateway_at(
    service: &PairedHostService,
    gateway: &RemoteGatewayState,
    relay_origin: &str,
    scope: DeviceAccessScope,
) -> anyhow::Result<HostView> {
    let relay = gateway
        .relay_client
        .read()
        .clone()
        .ok_or_else(|| anyhow::anyhow!("relay client not published"))?;
    pair_running_host(service, &relay, &gateway.auth_manager, relay_origin, scope).await
}

/// Waits until the relay serves `relay`'s control channel, proved by one allocation it answers.
pub(crate) async fn relay_ready(relay: &RelayClient) -> anyhow::Result<()> {
    tokio::time::timeout(
        Duration::from_secs(30),
        relay
            .subscribe_lease_capability()
            .wait_for(Option::is_some),
    )
    .await??;
    relay.allocate_opaque_session().await?;
    Ok(())
}
