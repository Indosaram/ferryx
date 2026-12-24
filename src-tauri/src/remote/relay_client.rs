//! Desktop daemon reverse tunnel client.
//!
//! Counterpart to [`crate::remote::relay_server`]: this is the piece that
//! runs *on the desktop daemon*. It holds a long-lived outbound WebSocket
//! connection to a `ferryx-relay` instance's `/tunnel/control` endpoint,
//! authenticated with the daemon's Machine Token. Whenever the relay
//! notifies it of an incoming session (a remote client wants to attach),
//! it opens a second WebSocket to `/tunnel/data/:session_id` and proxies
//! frames between that socket and the local loopback gateway that Ferryx
//! serves at the address supplied by the gateway runtime.
//!
//! The control connection is expected to stay up for the lifetime of the
//! daemon process; if it drops (relay restart, network blip, ...) the
//! client reconnects automatically with exponential backoff.
//!
//! That relay can assign the machine to another relay node, its home. The client then holds a
//! second control channel, to the node, which announces sessions only (see [`home_channel`]).
//! The first one stays the directory channel for everything else.

mod home_channel;
mod home_route_file;

use crate::account::relay_routes::{
    check_origin_against_control, is_valid_node_id, validate_node_origin, CONTROL_NODE_ID,
    MAX_SAFE_JS_INTEGER,
};
use crate::remote::auth::{
    canonical_auth_path, sign_control_challenge, AuthManager, DevicePermission, MachineIdentity,
};
use crate::remote::protocol::{
    AccountGrantOfferDelivered, AccountGrantOfferDelivery, ControlAuth, ControlAuthResponse,
    ControlChallenge, HomeRelay, HomeRelayFrame, HomeRelayState, HomeRoute, PairingPinClaimed,
    PairingState, RegisterPairingPin, RegisterPairingPinAck, SupervisorBotAck,
    SupervisorBotRequest, SupervisorLeaseAck, SupervisorLeaseRequest, WsBridgeOpen, WsBridgeReady,
    DAEMON_CAPABILITIES_HEADER, DAEMON_WS_BRIDGE_CAPABILITIES, HOME_RELAY_CAPABILITY,
    ROUTE_EPOCH_HEADER, SUPERVISOR_LEASE_CAPABILITY, SUPERVISOR_LEASE_V2_CAPABILITY,
    WS_BRIDGE_VERSION,
};
use futures_util::{SinkExt, StreamExt};
use parking_lot::RwLock;
use rand::Rng;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch, Mutex};

type ControlSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;
const REGISTER_ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on one whole control connect: TCP, TLS, WebSocket upgrade and the signed
/// challenge exchange. A blackholed primary must give way to `fallback_urls` quickly.
const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Matches the relay's `TRANSFER_TIMEOUT`: a control write that cannot complete in this
/// long means the relay stopped reading, and the session is treated as failed.
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the control channel pings the relay.
const CONTROL_PING_INTERVAL: Duration = Duration::from_secs(15);
/// Three missed ping intervals with no inbound frame at all (pong, notice, ACK) means the
/// socket is half-open; the session fails so status flips and the client reconnects.
const CONTROL_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// Upper bound on a local opaque-session allocation, queueing included.
const ALLOCATE_SESSION_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on opening a data channel: the relay WebSocket connect, and separately the
/// attach handshake a peer must finish before the local gateway is touched. The handshake
/// bound covers the relay's 30s wait for the peer's half plus the handshake itself.
const DATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const DATA_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(45);
/// Periodic ping and silence ceiling for non-mux relay data channels (`proxy_ws_to_tcp` and
/// `bridge_gateway_websocket`). Catches half-open sockets when the local IP did not change
/// (e.g. upstream NAT drop) without interfering with active or briefly idle sessions.
const DATA_PING_INTERVAL: Duration = Duration::from_secs(30);
const DATA_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Set to `0` to stop advertising [`DAEMON_WS_BRIDGE_CAPABILITIES`]; read at every control
/// connect, so the change applies from the next reconnect.
const WS_BRIDGE_KILL_SWITCH_ENV: &str = "FERRYX_RELAY_WS_BRIDGE";

/// Whether the daemon advertises the ws-bridge capability, given [`WS_BRIDGE_KILL_SWITCH_ENV`].
fn ws_bridge_enabled(kill_switch: Option<std::ffi::OsString>) -> bool {
    kill_switch.as_deref() != Some(std::ffi::OsStr::new("0"))
}

/// Sends one control frame, bounded by [`CONTROL_WRITE_TIMEOUT`]. Expiry is an error so a
/// relay that stops reading cannot stall every notice, ACK and attach reply behind it.
async fn send_control<S>(write: &mut S, message: Message) -> anyhow::Result<()>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    match tokio::time::timeout(CONTROL_WRITE_TIMEOUT, write.send(message)).await {
        Ok(result) => result.map_err(anyhow::Error::from),
        Err(_) => Err(anyhow::anyhow!(
            "relay control write timed out after {}s",
            CONTROL_WRITE_TIMEOUT.as_secs()
        )),
    }
}

fn control_ping_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval(CONTROL_PING_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// Pings the relay, or fails a channel that was silent for [`CONTROL_IDLE_TIMEOUT`].
async fn ping_control<S>(write: &mut S, last_inbound: tokio::time::Instant) -> anyhow::Result<()>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    if last_inbound.elapsed() >= CONTROL_IDLE_TIMEOUT {
        return Err(anyhow::anyhow!(
            "relay control channel silent for {}s; treating it as dead",
            last_inbound.elapsed().as_secs()
        ));
    }
    send_control(write, Message::Ping(Vec::new().into()))
        .await
        .map_err(|err| err.context("relay control ping failed"))
}

async fn send_home_frame<S>(write: &mut S, frame: HomeRelayFrame) -> anyhow::Result<()>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let frame = serde_json::to_string(&frame)?;
    send_control(write, Message::Text(frame.into()))
        .await
        .map_err(|error| error.context("relay home route report failed"))
}

/// The next home state to report; never resolves on a channel without `homeRelayV1`.
async fn next_home_state(
    reports: &mut Option<watch::Receiver<Option<(u64, HomeRelayState)>>>,
) -> Option<(u64, HomeRelayState)> {
    match reports {
        Some(reports) => {
            reports.changed().await.ok()?;
            *reports.borrow_and_update()
        }
        None => std::future::pending().await,
    }
}

pub struct RegisterPairingPinRequest {
    pub registration: RegisterPairingPin,
    pub ack: oneshot::Sender<Result<RegisterPairingPinAck, String>>,
}

#[derive(Debug, Clone)]
pub struct PairingSessionInfo {
    pub pin: String,
    pub pairing_token: String,
    pub machine_id: String,
    pub expires_at: u64,
}

pub struct AttachSessionRequest {
    pub opaque: bool,
    pub ack: oneshot::Sender<Result<String, String>>,
}

/// Why a supervisor lease request got no ack from the relay.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LeaseCallError {
    /// No authenticated control session is up.
    #[error("relay control channel is not connected")]
    NotConnected,
    /// The relay of the current control session did not advertise
    /// [`SUPERVISOR_LEASE_CAPABILITY`] in its challenge.
    #[error("relay does not serve the supervisor lease")]
    Unsupported,
    /// The control session ended before the relay answered.
    #[error("relay control channel dropped the lease request")]
    Dropped,
    /// The relay did not answer within the caller's bound.
    #[error("relay did not answer the lease request in time")]
    Timeout,
}

/// One supervisor lease request queued for the control session, answered exactly once.
pub struct SupervisorLeaseCall {
    pub request: SupervisorLeaseRequest,
    pub ack: oneshot::Sender<Result<SupervisorLeaseAck, LeaseCallError>>,
}

/// One supervisor bot registry request (`supervisorLeaseV2`) queued for the control session,
/// answered exactly once.
pub struct SupervisorBotCall {
    pub request: SupervisorBotRequest,
    pub ack: oneshot::Sender<Result<SupervisorBotAck, LeaseCallError>>,
}

/// Queue and capability state shared by every clone of one [`RelayClient`].
#[derive(Clone)]
struct LeaseCalls {
    tx: mpsc::Sender<SupervisorLeaseCall>,
    rx: Arc<Mutex<mpsc::Receiver<SupervisorLeaseCall>>>,
    /// `None` while no control session is authenticated, otherwise whether the relay of the
    /// live session advertised [`SUPERVISOR_LEASE_CAPABILITY`].
    capability: Arc<watch::Sender<Option<bool>>>,
    /// Whether the relay of the live session advertised [`SUPERVISOR_LEASE_V2_CAPABILITY`].
    /// Written before [`Self::capability`] is published for the session, so a reader that saw
    /// the session open reads this session's value.
    bots: Arc<std::sync::atomic::AtomicBool>,
    bot_tx: mpsc::Sender<SupervisorBotCall>,
    bot_rx: Arc<Mutex<mpsc::Receiver<SupervisorBotCall>>>,
}

impl LeaseCalls {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel(1);
        let (bot_tx, bot_rx) = mpsc::channel(1);
        let (capability, _) = watch::channel(None);
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            capability: Arc::new(capability),
            bots: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bot_tx,
            bot_rx: Arc::new(Mutex::new(bot_rx)),
        }
    }
}

/// Why a home relay from the canonical relay is not used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HomeRouteRefusal {
    #[error("HOME_RELAY_UNSUPPORTED: this client does not follow a home relay")]
    Unsupported,
    #[error("HOME_RELAY_NODE_INVALID: {0:?}")]
    Node(String),
    #[error("HOME_RELAY_ORIGIN_INVALID: {0}")]
    Origin(String),
    #[error("HOME_RELAY_EPOCH_INVALID: {0}")]
    Epoch(u64),
    #[error("HOME_RELAY_EPOCH_STALE: {presented} is not above {current}")]
    StaleEpoch { current: u64, presented: u64 },
}

/// Checks a published home before anything dials it, and returns it with a normalized origin.
/// The origin is https, or http when both it and the canonical relay are loopback, and it is
/// never the canonical relay itself.
pub fn check_home_relay(
    canonical_relay: &str,
    home: &HomeRelay,
) -> Result<HomeRelay, HomeRouteRefusal> {
    if !(1..=MAX_SAFE_JS_INTEGER).contains(&home.route_epoch) {
        return Err(HomeRouteRefusal::Epoch(home.route_epoch));
    }
    let canonical = live_relay_url(canonical_relay).into_owned();
    let home_origin = validate_node_origin(&home.home_origin)
        .and_then(|origin| {
            check_origin_against_control(&origin, &[canonical.clone(), canonical])?;
            Ok(origin)
        })
        .map_err(|error| HomeRouteRefusal::Origin(error.to_string()))?;
    Ok(HomeRelay {
        home_origin,
        route_epoch: home.route_epoch,
    })
}

/// Checks a route that the relay at `relay_url` assigned, and returns it with the origin to dial.
/// `node-0` is always `relay_url` itself, whatever origin the route names.
fn checked_home_route(
    relay_url: &str,
    mut route: HomeRoute,
) -> Result<HomeRoute, HomeRouteRefusal> {
    if !is_valid_node_id(&route.node_id) {
        return Err(HomeRouteRefusal::Node(route.node_id));
    }
    if route.node_id == CONTROL_NODE_ID {
        if !(1..=MAX_SAFE_JS_INTEGER).contains(&route.route_epoch) {
            return Err(HomeRouteRefusal::Epoch(route.route_epoch));
        }
        route.origin = relay_url.to_owned();
    } else {
        let checked = HomeRelay {
            home_origin: route.origin,
            route_epoch: route.route_epoch,
        };
        route.origin = check_home_relay(relay_url, &checked)?.home_origin;
    }
    Ok(route)
}

/// The machine's home route, shared by every clone of one [`RelayClient`].
#[derive(Clone)]
struct HomeLink {
    route: Arc<watch::Sender<Option<HomeRoute>>>,
    /// The last reported state and the epoch it belongs to.
    state: Arc<watch::Sender<Option<(u64, HomeRelayState)>>>,
    /// Where accepted routes are kept across restarts, if anywhere.
    file: Option<PathBuf>,
}

/// Publishes the live session's lease capability and resets it to `None` on every exit.
struct LeaseCapabilityPublication {
    capability: Arc<watch::Sender<Option<bool>>>,
}

impl LeaseCapabilityPublication {
    fn publish(capability: &Arc<watch::Sender<Option<bool>>>, supported: bool) -> Self {
        capability.send_replace(Some(supported));
        Self {
            capability: Arc::clone(capability),
        }
    }
}

impl Drop for LeaseCapabilityPublication {
    fn drop(&mut self) {
        self.capability.send_replace(None);
    }
}

/// Parses a relay frame as a supervisor lease ack only when it is tagged as one, so a lease
/// ack is never mistaken for another control frame and vice versa.
fn parse_supervisor_lease_ack(text: &str) -> Option<SupervisorLeaseAck> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("SupervisorLeaseAck") {
        return None;
    }
    serde_json::from_value(value).ok()
}

/// [`parse_supervisor_lease_ack`] for the bot registry's `SupervisorBotAck`.
fn parse_supervisor_bot_ack(text: &str) -> Option<SupervisorBotAck> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("SupervisorBotAck") {
        return None;
    }
    serde_json::from_value(value).ok()
}

#[derive(Clone)]
pub struct PairingCoordinator {
    state: Arc<RwLock<PairingState>>,
    generation_id: Arc<RwLock<u64>>,
    active_pin: Arc<RwLock<Option<String>>>,
    active_token: Arc<RwLock<Option<String>>>,
    register_tx: mpsc::Sender<RegisterPairingPinRequest>,
    machine_id: String,
    auth: AuthManager,
    /// The owning relay client's connection state; `None` for a standalone coordinator.
    relay_link: Option<RelayLink>,
}

/// What a coordinator needs to know about its relay client's control channel.
#[derive(Clone)]
struct RelayLink {
    accepted: Arc<std::sync::atomic::AtomicBool>,
    last_close_reason: Arc<parking_lot::Mutex<Option<String>>>,
}

impl RelayLink {
    /// `Some` once a control attempt has ended and no session is accepted now. Before the
    /// first attempt finishes, a registration still waits for it: callers that start the
    /// client and pair at once use the registration ACK as their readiness barrier.
    fn offline_reason(&self) -> Option<String> {
        if self.accepted.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        self.last_close_reason.lock().clone()
    }
}

impl PairingCoordinator {
    pub fn new(
        machine_id: impl Into<String>,
        register_tx: mpsc::Sender<RegisterPairingPinRequest>,
    ) -> Self {
        Self {
            generation_id: Arc::new(RwLock::new(0)),
            state: Arc::new(RwLock::new(PairingState::Created)),
            active_pin: Arc::new(RwLock::new(None)),
            active_token: Arc::new(RwLock::new(None)),
            register_tx,
            machine_id: machine_id.into(),
            auth: AuthManager::with_persistence(canonical_auth_path()),
            relay_link: None,
        }
    }

    /// Builds a coordinator over an explicit [`AuthManager`].
    ///
    /// [`Self::new`] resolves the on-disk auth store, which a test must not touch;
    /// this lets a caller supply an isolated one and then inspect what the pairing
    /// capability actually issues.
    pub fn new_with_auth(
        machine_id: impl Into<String>,
        register_tx: mpsc::Sender<RegisterPairingPinRequest>,
        auth: AuthManager,
    ) -> Self {
        Self {
            generation_id: Arc::new(RwLock::new(0)),
            state: Arc::new(RwLock::new(PairingState::Created)),
            active_pin: Arc::new(RwLock::new(None)),
            active_token: Arc::new(RwLock::new(None)),
            register_tx,
            machine_id: machine_id.into(),
            auth,
            relay_link: None,
        }
    }

    pub fn state(&self) -> PairingState {
        *self.state.read()
    }

    /// Changes state and, for a terminal target, retires the active capabilities.
    ///
    /// For synchronous callers: the auth-store write runs inline, though never under a
    /// coordinator lock. Async paths in this module use [`Self::transition_and_retire`],
    /// which moves that write onto the blocking pool.
    pub fn transition(&self, target: PairingState) -> Result<(), String> {
        for token in self.transition_locked(target)? {
            self.auth.cancel_pairing_capability(&token);
        }
        Ok(())
    }

    async fn transition_and_retire(&self, target: PairingState) -> Result<(), String> {
        let retired = self.transition_locked(target)?;
        self.retire_capabilities(retired).await;
        Ok(())
    }

    /// Applies the state change under the state lock and hands back the capabilities a
    /// terminal target retires. No I/O happens here: the caller cancels them after every
    /// guard is released.
    fn transition_locked(&self, target: PairingState) -> Result<Vec<String>, String> {
        let mut state = self.state.write();
        if !state.can_transition_to(&target) {
            return Err(format!(
                "Invalid pairing transition: {state:?} -> {target:?}"
            ));
        }
        *state = target;
        let mut retired = Vec::new();
        if matches!(
            target,
            PairingState::Consumed | PairingState::Expired | PairingState::Cancelled
        ) {
            retired.extend(self.active_pin.write().take());
            retired.extend(self.active_token.write().take());
        }
        Ok(retired)
    }

    /// Cancels retired capabilities in the auth store, which takes a file lock and writes
    /// to disk, so it runs on the blocking pool.
    async fn retire_capabilities(&self, tokens: Vec<String>) {
        if tokens.is_empty() {
            return;
        }
        let auth = self.auth.clone();
        let cancelled = crate::ipc::run_blocking(move || {
            for token in &tokens {
                auth.cancel_pairing_capability(token);
            }
            Ok(())
        })
        .await;
        if let Err(error) = cancelled {
            tracing::warn!("Retiring pairing capabilities failed: {error}");
        }
    }

    /// `timeout` is the PIN lifetime; registration itself has a five-second deadline.
    pub async fn generate_pairing(&self, timeout: Duration) -> Result<PairingSessionInfo, String> {
        self.generate_pairing_with_permission(timeout, DevicePermission::Control)
            .await
    }

    /// Registers a pairing whose redeemed device receives exactly `permission`.
    pub async fn generate_pairing_with_permission(
        &self,
        timeout: Duration,
        permission: DevicePermission,
    ) -> Result<PairingSessionInfo, String> {
        self.generate_scoped_pairing(
            timeout,
            permission,
            crate::remote::auth::DeviceAccessScope::Mirror,
        )
        .await
    }

    pub async fn generate_scoped_pairing(
        &self,
        timeout: Duration,
        permission: DevicePermission,
        scope: crate::remote::auth::DeviceAccessScope,
    ) -> Result<PairingSessionInfo, String> {
        if scope == crate::remote::auth::DeviceAccessScope::Machine
            && permission != DevicePermission::Control
        {
            return Err("Machine access requires Control permission".into());
        }
        if let Some(reason) = self.relay_link.as_ref().and_then(RelayLink::offline_reason) {
            return Err(format!("Relay not connected ({reason})"));
        }
        // Gateway (phone mirror) pairing codes are typed into the paired browser
        // within seconds of being shown, so they stay at sixty seconds.
        // Machine-scope pairing codes are redeemed from another machine's settings
        // UI after an operator shells in and runs the CLI, which routinely takes
        // longer than a minute; they get the full relay lease (ten minutes) and
        // remain single-use and revoked on redemption.
        let max_lifetime = if scope == crate::remote::auth::DeviceAccessScope::Machine {
            Duration::from_secs(600)
        } else {
            Duration::from_secs(60)
        };
        let timeout = timeout.min(max_lifetime);
        let expires_at = SystemTime::now()
            .checked_add(timeout)
            .ok_or("Invalid pairing lifetime")?
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs();
        let (generation, pin, pairing_token, retired) = {
            let mut generation = self.generation_id.write();
            // An owner request replaces the previous offer, including after a
            // redemption that does not send a control-channel state transition.
            // Retire both local capabilities before publishing the next generation.
            let retired = match self.state() {
                PairingState::Ready | PairingState::Claimed | PairingState::Cancelled => {
                    self.transition_locked(PairingState::Expired)?
                }
                // A second request while one is registering is a user double-click, not
                // an internal state error.
                PairingState::Registering => {
                    return Err("A pairing request is already in progress".into());
                }
                PairingState::Created | PairingState::Consumed | PairingState::Expired => {
                    Vec::new()
                }
            };
            self.transition_locked(PairingState::Registering)?;
            *generation = generation
                .checked_add(1)
                .ok_or("Pairing generation exhausted")?;
            let pin = format!("{:06}", rand::rngs::OsRng.gen_range(0..1_000_000u32));
            let pairing_token = format!("{:032x}", rand::rngs::OsRng.gen::<u128>());
            *self.active_pin.write() = Some(pin.clone());
            *self.active_token.write() = Some(pairing_token.clone());
            (*generation, pin, pairing_token, retired)
        };
        // The auth store takes a file lock and writes to disk: do it on the blocking pool,
        // with no coordinator lock held, retiring the previous offer before the new one.
        let auth = self.auth.clone();
        let (new_pin, new_token) = (pin.clone(), pairing_token.clone());
        let registered = crate::ipc::run_blocking(move || {
            for token in &retired {
                auth.cancel_pairing_capability(token);
            }
            Ok(auth
                .register_scoped_pairing_capability(&new_token, permission, scope)
                .and_then(|()| auth.register_scoped_pairing_capability(&new_pin, permission, scope))
                .map_err(|error| error.to_string()))
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|registered| registered);
        if let Err(error) = registered {
            // Do not leave the coordinator wedged in Registering with half-issued codes.
            if let Err(cancel) = self.transition_and_retire(PairingState::Cancelled).await {
                tracing::debug!("Pairing cancel after a failed registration ignored: {cancel}");
            }
            return Err(error);
        }
        // The codes were written without holding the coordinator locks. If this offer was
        // cancelled meanwhile, its retirement may have run first: retire them again so a
        // cancelled offer never stays redeemable.
        let superseded =
            *self.generation_id.read() != generation || self.state() != PairingState::Registering;
        if superseded {
            self.retire_capabilities(vec![pin, pairing_token]).await;
            return Err("Pairing registration superseded".into());
        }
        let registration = RegisterPairingPin {
            generation: Some(generation),
            pin: pin.clone(),
            pairing_token: pairing_token.clone(),
            machine_id: self.machine_id.clone(),
            expires_at,
        };
        let (ack, rx) = oneshot::channel();
        let result = tokio::time::timeout(REGISTER_ACK_TIMEOUT.min(timeout), async {
            self.register_tx
                .send(RegisterPairingPinRequest { registration, ack })
                .await
                .map_err(|_| "Relay registration channel closed".to_string())?;
            let ack = rx
                .await
                .map_err(|_| "Relay disconnected before registration ACK".to_string())??;
            if ack.generation != Some(generation)
                || ack.pin != pin
                || ack.machine_id != self.machine_id
                || ack.status != "ready"
            {
                return Err(format!(
                    "Relay rejected pairing registration: {}",
                    ack.status
                ));
            }
            Ok(())
        })
        .await;
        let retired = {
            let current_generation = self.generation_id.read();
            if *current_generation != generation {
                return Err("Pairing registration superseded".into());
            }
            self.transition_locked(match result {
                Ok(Ok(())) => PairingState::Ready,
                Ok(Err(_)) => PairingState::Cancelled,
                Err(_) => PairingState::Expired,
            })?
        };
        self.retire_capabilities(retired).await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err("Timed out waiting for relay registration ACK".into()),
        }
        let coordinator = self.clone();
        tokio::spawn(async move {
            let deadline = UNIX_EPOCH + Duration::from_secs(expires_at);
            tokio::time::sleep(
                deadline
                    .duration_since(SystemTime::now())
                    .unwrap_or_default(),
            )
            .await;
            coordinator.expire_generation(generation).await;
        });
        Ok(PairingSessionInfo {
            pin,
            pairing_token,
            machine_id: self.machine_id.clone(),
            expires_at,
        })
    }

    async fn expire_generation(&self, generation: u64) {
        let retired = {
            let current = self.generation_id.read();
            if *current != generation {
                return;
            }
            match self.transition_locked(PairingState::Expired) {
                Ok(retired) => retired,
                Err(error) => {
                    tracing::debug!("Pairing expiry ignored: {error}");
                    return;
                }
            }
        };
        self.retire_capabilities(retired).await;
    }
}
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::Message;

/// The local gateway that Ferryx's remote server listens on. Data channel
/// traffic is proxied to/from this address.
const LOCAL_GATEWAY_ADDR: &str = "127.0.0.1:43821";

/// Initial delay before the first reconnect attempt after a dropped or
/// failed control connection.
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// Ceiling on the reconnect backoff delay.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// A control session must stay up this long before it counts as healthy and resets the
/// backoff. A relay that accepts and then drops at once must not cause a reconnect storm.
const HEALTHY_SESSION_UPTIME: Duration = Duration::from_secs(30);

/// The relay's close reason when an owner's remote access is suspended.
const REMOTE_SUSPENDED: &str = "REMOTE_SUSPENDED";

/// The relay's close reason when another live machine already holds this machine token.
const MACHINE_TOKEN_IN_USE: &str = "MACHINE_TOKEN_IN_USE";

/// A rejection that retrying soon cannot fix: the account is suspended, another machine holds
/// this machine token, or the relay refused this machine's credentials. The client keeps
/// retrying, but at [`MAX_BACKOFF`].
fn is_terminal_rejection(reason: &str) -> bool {
    reason.contains(REMOTE_SUSPENDED)
        || reason.contains(MACHINE_TOKEN_IN_USE)
        || reason.contains("Relay authentication rejected")
}

/// Text recorded for status when a control session fails.
fn describe_control_failure(err: &anyhow::Error) -> String {
    if let Some(tokio_tungstenite::tungstenite::Error::Http(response)) =
        err.downcast_ref::<tokio_tungstenite::tungstenite::Error>()
    {
        let status = response.status();
        if status == tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED
            || status == tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN
        {
            return format!("Relay authentication rejected: machine token refused (HTTP {status})");
        }
    }
    format!("{err:#}")
}

/// A random delay in `[backoff / 2, backoff]`, so daemons dropped by one relay restart do not
/// reconnect in lockstep and trip the relay's admission limit together.
fn jittered(backoff: Duration, rng: &mut impl Rng) -> Duration {
    let half = backoff / 2;
    half + Duration::from_nanos(rng.gen_range(0..=(backoff - half).as_nanos() as u64))
}

/// Notification pushed down the control channel when a client asks to open
/// a new session against this daemon. Mirrors
/// [`crate::remote::relay_server::IncomingSessionNotice`] - kept as a
/// separate type here (rather than a shared import) so this module only
/// depends on the wire shape, not the server's internal types.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SessionRequest {
    session_id: String,
    #[serde(default)]
    opaque: bool,
    #[serde(default)]
    ws_bridge: bool,
}

/// Control-link history for this client lifetime. Times are Unix milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RelayControlHealth {
    /// Reconnection attempts, excluding the initial connection attempt.
    pub relay_reconnect_count: u64,
    pub relay_last_disconnect_at: Option<u64>,
    pub relay_last_error: Option<String>,
    pub relay_connected_since: Option<u64>,
    /// The machine's home relay node and the epoch of that route; absent without a route.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_home_node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_route_epoch: Option<u64>,
    /// Whether the home serves this machine under that epoch; absent until that is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_home_state: Option<HomeRelayState>,
}

fn control_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Reverse tunnel client run by the desktop daemon.
/// Construct with [`RelayClient::new`] and drive with [`RelayClient::run`].
/// Reconnects until the task is dropped or aborted.
#[derive(Clone)]
pub struct RelayClient {
    /// Base HTTP(S) URL of the relay, e.g. `https://relay.example.com`.
    /// Scheme is upgraded to `ws`/`wss` when building tunnel URLs.
    relay_url: String,
    /// Further relay origins tried in order when the current one refuses or drops the control
    /// channel (a warm standby reached directly, bypassing DNS failover). Empty by default.
    fallback_urls: Arc<Vec<String>>,
    /// Index into `[relay_url, fallback_urls..]` of the directory channel's endpoint. The data half
    /// of a session goes to the relay that announced it, which a home node may be instead.
    active_endpoint: Arc<std::sync::atomic::AtomicUsize>,
    /// This daemon's Machine Token, presented as a bearer credential on
    /// the control channel.
    machine_token: String,
    /// Local loopback gateway address that data channels are proxied to.
    gateway_addr: String,
    identity: Option<MachineIdentity>,
    pairing: PairingCoordinator,
    register_rx: Arc<Mutex<mpsc::Receiver<RegisterPairingPinRequest>>>,
    attach_tx: mpsc::Sender<AttachSessionRequest>,
    attach_rx: Arc<Mutex<mpsc::Receiver<AttachSessionRequest>>>,
    /// True only while a control session has passed authentication and has not dropped.
    /// Shared across clones so status reads the client the gateway published, not a copy.
    control_accepted: Arc<std::sync::atomic::AtomicBool>,
    control_health: Arc<parking_lot::Mutex<RelayControlHealth>>,
    /// Supervisor lease request queue and the live session's lease capability.
    lease: LeaseCalls,
    /// Set by [`Self::with_home_relay`]; without it the client never offers `homeRelayV1`.
    home: Option<HomeLink>,
    /// Why the last control session ended or was refused (the relay's close reason, or the
    /// authentication rejection text). Cleared once a session is accepted again.
    last_close_reason: Arc<parking_lot::Mutex<Option<String>>>,
}

/// Holds `control_accepted` for one live control session and clears it on every exit.
pub(crate) struct ControlChannelAdmission {
    accepted: Arc<std::sync::atomic::AtomicBool>,
    health: Arc<parking_lot::Mutex<RelayControlHealth>>,
}

impl ControlChannelAdmission {
    fn admit(
        accepted: &Arc<std::sync::atomic::AtomicBool>,
        health: &Arc<parking_lot::Mutex<RelayControlHealth>>,
    ) -> Self {
        health.lock().relay_connected_since = Some(control_timestamp_ms());
        accepted.store(true, std::sync::atomic::Ordering::Release);
        Self {
            accepted: Arc::clone(accepted),
            health: Arc::clone(health),
        }
    }
}

impl Drop for ControlChannelAdmission {
    fn drop(&mut self) {
        let mut health = self.health.lock();
        health.relay_connected_since = None;
        health.relay_last_disconnect_at = Some(control_timestamp_ms());
        self.accepted
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Both status bits follow the accepted control session. A saved relay URL or a published
/// pairing coordinator is not a connection.
pub(crate) fn relay_connection_flags(client: Option<&RelayClient>) -> (Option<bool>, Option<bool>) {
    let accepted = client.is_some_and(RelayClient::control_channel_accepted);
    (Some(accepted), Some(accepted))
}

impl RelayClient {
    /// Creates a client targeting `relay_url` (e.g.
    /// `https://relay.example.com` or `wss://relay.example.com`) using
    /// `machine_token` for authentication. Data channels are proxied to
    /// the local gateway on [`LOCAL_GATEWAY_ADDR`].
    pub fn new(relay_url: impl Into<String>, machine_token: impl Into<String>) -> Self {
        Self::with_gateway(relay_url, machine_token, LOCAL_GATEWAY_ADDR)
    }

    /// Creates a client proxying to the gateway's actual bound address,
    /// including when the gateway requests an OS-assigned port.
    pub fn with_gateway(
        relay_url: impl Into<String>,
        machine_token: impl Into<String>,
        gateway_addr: impl Into<String>,
    ) -> Self {
        let machine_token = machine_token.into();
        let (tx, rx) = mpsc::channel(1);
        let (attach_tx, attach_rx) = mpsc::channel(1);
        Self {
            relay_url: relay_url.into(),
            fallback_urls: Arc::new(Vec::new()),
            active_endpoint: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            pairing: PairingCoordinator::new(machine_token.clone(), tx),
            machine_token,
            gateway_addr: gateway_addr.into(),
            identity: None,
            control_health: Arc::new(parking_lot::Mutex::new(RelayControlHealth::default())),
            register_rx: Arc::new(Mutex::new(rx)),
            attach_tx,
            attach_rx: Arc::new(Mutex::new(attach_rx)),
            control_accepted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lease: LeaseCalls::new(),
            home: None,
            last_close_reason: Arc::new(parking_lot::Mutex::new(None)),
        }
        .link_pairing()
    }

    pub fn with_machine_id(mut self, machine_id: impl Into<String>) -> Self {
        self.pairing.machine_id = machine_id.into();
        self
    }

    /// The machine id this client announces to the relay and binds into every attach
    /// handshake: its signing identity's, or the one set with [`Self::with_machine_id`] when it
    /// authenticates with a machine token instead.
    fn machine_id(&self) -> &str {
        self.identity
            .as_ref()
            .map(|identity| identity.machine_id.as_str())
            .unwrap_or(&self.pairing.machine_id)
    }

    pub fn with_identity(
        relay_url: impl Into<String>,
        identity: MachineIdentity,
        gateway_addr: impl Into<String>,
    ) -> Self {
        let mut client = Self::with_gateway(relay_url, "", gateway_addr);
        client.pairing.machine_id = identity.machine_id.clone();
        client.identity = Some(identity);
        client
    }

    #[cfg(test)]
    pub(crate) fn with_identity_and_auth(
        relay_url: impl Into<String>,
        identity: MachineIdentity,
        gateway_addr: impl Into<String>,
        auth: AuthManager,
    ) -> Self {
        let (tx, rx) = mpsc::channel(1);
        let (attach_tx, attach_rx) = mpsc::channel(1);
        Self {
            relay_url: relay_url.into(),
            fallback_urls: Arc::new(Vec::new()),
            active_endpoint: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            pairing: PairingCoordinator::new_with_auth(identity.machine_id.clone(), tx, auth),
            machine_token: String::new(),
            gateway_addr: gateway_addr.into(),
            identity: Some(identity),
            control_health: Arc::new(parking_lot::Mutex::new(RelayControlHealth::default())),
            register_rx: Arc::new(Mutex::new(rx)),
            attach_tx,
            attach_rx: Arc::new(Mutex::new(attach_rx)),
            control_accepted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lease: LeaseCalls::new(),
            home: None,
            last_close_reason: Arc::new(parking_lot::Mutex::new(None)),
        }
        .link_pairing()
    }

    /// Lets the pairing coordinator see this client's control channel, so pairing while
    /// the relay is offline fails at once with the reason instead of a vague timeout.
    fn link_pairing(mut self) -> Self {
        self.pairing.relay_link = Some(RelayLink {
            accepted: Arc::clone(&self.control_accepted),
            last_close_reason: Arc::clone(&self.last_close_reason),
        });
        self
    }

    /// Supplies the private relay's enrollment credential for key-based authentication.
    pub fn with_enrollment_token(mut self, token: impl Into<String>) -> Self {
        self.machine_token = token.into();
        self
    }

    /// Lets this client follow a home relay, starting from the route it `saved` earlier. It then
    /// offers `homeRelayV1`, so control may assign its machine to a data node.
    pub fn with_home_relay(mut self, saved: Option<HomeRoute>) -> Self {
        self.home = Some(HomeLink {
            route: Arc::new(watch::channel(saved).0),
            state: Arc::new(watch::channel(None).0),
            file: None,
        });
        self
    }

    /// The accepted home route; `None` without [`Self::with_home_relay`].
    pub fn home_route(&self) -> Option<watch::Receiver<Option<HomeRoute>>> {
        self.home.as_ref().map(|home| home.route.subscribe())
    }

    /// [`Self::with_home_relay`] with the accepted route kept in `dir`, so that a restart reaches
    /// the home while the canonical relay is down. [`Self::run`] reads the file.
    pub fn with_home_route_dir(self, dir: &std::path::Path) -> Self {
        let mut client = self.with_home_relay(None);
        if let Some(home) = &mut client.home {
            home.file = Some(dir.join(home_route_file::FILE_NAME));
        }
        client
    }

    /// Takes a route from the canonical relay if it is valid and newer than the current one.
    pub fn offer_home_route(&self, route: HomeRoute) -> Result<(), HomeRouteRefusal> {
        let home = self.home.as_ref().ok_or(HomeRouteRefusal::Unsupported)?;
        let route = checked_home_route(&self.relay_url, route)?;
        let mut refusal = None;
        home.route.send_if_modified(|current| {
            let current_epoch = current.as_ref().map_or(0, |current| current.route_epoch);
            if route.route_epoch <= current_epoch {
                refusal = Some(HomeRouteRefusal::StaleEpoch {
                    current: current_epoch,
                    presented: route.route_epoch,
                });
                return false;
            }
            *current = Some(route);
            true
        });
        refusal.map_or(Ok(()), Err)
    }

    /// Tells control whether the home serves this machine under `route_epoch`, now and after
    /// every reconnect.
    pub fn report_home_relay_state(&self, route_epoch: u64, state: HomeRelayState) {
        if let Some(home) = &self.home {
            let report = Some((route_epoch, state));
            home.state.send_if_modified(|last| {
                let changed = *last != report;
                *last = report;
                changed
            });
        }
    }

    /// Adds relay origins to fail over to when the primary refuses or drops the control
    /// channel. Blank entries and duplicates of the primary are ignored.
    pub fn with_fallback_urls<I, S>(mut self, urls: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let primary = self.relay_url.trim_end_matches('/').to_string();
        let mut fallbacks: Vec<String> = Vec::new();
        for url in urls {
            let url: String = url.into();
            let url = url.trim().trim_end_matches('/').to_string();
            if !url.is_empty() && url != primary && !fallbacks.contains(&url) {
                fallbacks.push(url);
            }
        }
        self.fallback_urls = Arc::new(fallbacks);
        self.active_endpoint
            .store(0, std::sync::atomic::Ordering::Release);
        self
    }

    /// The relay origin the control and data channels currently target.
    pub fn active_relay_url(&self) -> &str {
        let index = self
            .active_endpoint
            .load(std::sync::atomic::Ordering::Acquire);
        match index {
            0 => self.relay_url.as_str(),
            n => self
                .fallback_urls
                .get(n - 1)
                .map(String::as_str)
                .unwrap_or(self.relay_url.as_str()),
        }
    }

    /// Moves to the next configured endpoint after a failed or dropped control session.
    /// A single-endpoint client stays where it is.
    fn advance_endpoint(&self) {
        let count = self.fallback_urls.len() + 1;
        if count == 1 {
            return;
        }
        let next = (self
            .active_endpoint
            .load(std::sync::atomic::Ordering::Acquire)
            + 1)
            % count;
        self.active_endpoint
            .store(next, std::sync::atomic::Ordering::Release);
        tracing::warn!(
            "relay failover: switching control channel to {}",
            self.active_relay_url()
        );
    }

    /// Shares the daemon's authority, including in-memory gateway configurations.
    pub fn with_auth_manager(mut self, auth: AuthManager) -> Self {
        self.pairing.auth = auth;
        self
    }

    pub fn pairing_coordinator(&self) -> PairingCoordinator {
        self.pairing.clone()
    }

    /// The relay has accepted this daemon's control session and the socket is still up.
    /// Pairing configuration alone is not acceptance: a rejected handshake stays false.
    pub fn control_channel_accepted(&self) -> bool {
        self.control_accepted
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Why the relay last closed or refused the control channel, e.g. `REMOTE_SUSPENDED` or
    /// `Relay authentication rejected: ...`. `None` while a session is accepted or before
    /// the first attempt ends, so status can tell "suspended" or "bad credentials" apart
    /// from a plain network drop.
    pub fn last_control_close_reason(&self) -> Option<String> {
        self.last_close_reason.lock().clone()
    }

    pub fn control_health(&self) -> RelayControlHealth {
        let mut health = self.control_health.lock().clone();
        if let Some(home) = &self.home {
            if let Some(route) = home.route.borrow().clone() {
                health.relay_home_state = home
                    .state
                    .borrow()
                    .filter(|(route_epoch, _)| *route_epoch == route.route_epoch)
                    .map(|(_, state)| state);
                health.relay_home_node = Some(route.node_id);
                health.relay_route_epoch = Some(route.route_epoch);
            }
        }
        health
    }

    fn record_close_reason(&self, reason: Option<String>) {
        if let Some(reason) = &reason {
            self.control_health.lock().relay_last_error = Some(reason.clone());
        }
        *self.last_close_reason.lock() = reason;
    }

    #[cfg(test)]
    pub(crate) fn test_admit_control_channel(&self) -> ControlChannelAdmission {
        ControlChannelAdmission::admit(&self.control_accepted, &self.control_health)
    }

    /// Follows the lease capability of the live control session: `None` while disconnected,
    /// `Some(true)` once the relay advertised [`SUPERVISOR_LEASE_CAPABILITY`] in its challenge.
    /// This is the directory channel alone: a home relay node decides no lease.
    pub fn subscribe_lease_capability(&self) -> watch::Receiver<Option<bool>> {
        self.lease.capability.subscribe()
    }

    /// The lease capability of the live control session, see
    /// [`Self::subscribe_lease_capability`].
    pub fn lease_capability(&self) -> Option<bool> {
        *self.lease.capability.borrow()
    }

    /// Whether the live control session's relay leases each supervisor bot separately
    /// ([`SUPERVISOR_LEASE_V2_CAPABILITY`]); false while disconnected.
    pub fn lease_bots_capability(&self) -> bool {
        self.lease_capability() == Some(true)
            && self.lease.bots.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Sends one supervisor bot registry request (`supervisorLeaseV2`) over the control
    /// channel and waits at most `timeout` for the relay's ack. A relay without
    /// [`SUPERVISOR_LEASE_V2_CAPABILITY`] is [`LeaseCallError::Unsupported`]: nothing is sent.
    pub async fn supervisor_bot_request(
        &self,
        request: SupervisorBotRequest,
        timeout: Duration,
    ) -> Result<SupervisorBotAck, LeaseCallError> {
        match self.lease_capability() {
            None => return Err(LeaseCallError::NotConnected),
            Some(_) if !self.lease_bots_capability() => return Err(LeaseCallError::Unsupported),
            Some(_) => {}
        }
        let (ack, wait) = oneshot::channel();
        let call = SupervisorBotCall { request, ack };
        let exchange = async {
            match self.lease.bot_tx.send(call).await {
                Ok(()) => wait.await.unwrap_or(Err(LeaseCallError::Dropped)),
                Err(_) => Err(LeaseCallError::NotConnected),
            }
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(result) => result,
            Err(_) => Err(LeaseCallError::Timeout),
        }
    }

    /// Sends one supervisor lease request over the control channel and waits at most
    /// `timeout` for the relay's ack. Requests are answered one at a time in queue order.
    pub async fn supervisor_lease_request(
        &self,
        request: SupervisorLeaseRequest,
        timeout: Duration,
    ) -> Result<SupervisorLeaseAck, LeaseCallError> {
        match self.lease_capability() {
            None => return Err(LeaseCallError::NotConnected),
            Some(false) => return Err(LeaseCallError::Unsupported),
            Some(true) => {}
        }
        let (ack, wait) = oneshot::channel();
        let call = SupervisorLeaseCall { request, ack };
        let exchange = async {
            match self.lease.tx.send(call).await {
                Ok(()) => wait.await.unwrap_or(Err(LeaseCallError::Dropped)),
                Err(_) => Err(LeaseCallError::NotConnected),
            }
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(result) => result,
            Err(_) => Err(LeaseCallError::Timeout),
        }
    }

    pub async fn connect_control(&self) -> anyhow::Result<ControlSocket> {
        self.connect_control_with_capabilities()
            .await
            .map(|(socket, _, _)| socket)
    }

    /// Authenticates the control channel and returns the socket, bound local IP, and capabilities
    /// the relay advertised in its challenge (none for a token-authenticated client). A relay that
    /// never finishes the upgrade or the handshake fails it after [`CONTROL_CONNECT_TIMEOUT`].
    async fn connect_control_with_capabilities(
        &self,
    ) -> anyhow::Result<(ControlSocket, Option<std::net::IpAddr>, Vec<String>)> {
        within_connect_timeout(self.connect_control_unbounded()).await
    }

    /// Computes the per-install device key when this client is connecting to the relay for an
    /// enrolled account, so the relay can backfill a pre-upgrade keyless record on admission.
    async fn control_device_key(&self) -> Option<String> {
        let record =
            crate::ipc::run_blocking(
                || Ok(crate::account::enroll_client::load_enrollment_record()),
            )
            .await
            .ok()
            .flatten()?;
        self.control_device_key_for_record(&record, crate::remote::device_key::device_key)
            .await
    }

    pub(crate) async fn control_device_key_for_record(
        &self,
        record: &crate::account::enroll_client::AccountEnrollmentRecord,
        device_key_reader: fn(&str) -> Option<String>,
    ) -> Option<String> {
        if record.device_key_omitted {
            return None;
        }
        let account_origin = record.account_origin.trim();
        if account_origin.is_empty() {
            return None;
        }
        let primary_ws = to_ws_base(&self.relay_url).ok()?;
        let enrolled_ws = to_ws_base(&record.relay_origin).ok()?;
        if !primary_ws.eq_ignore_ascii_case(&enrolled_ws) {
            return None;
        }
        crate::account::enroll_client::DeviceKeyPolicy::Compute
            .compute_with(account_origin, device_key_reader)
            .await
    }

    async fn connect_control_unbounded(
        &self,
    ) -> anyhow::Result<(ControlSocket, Option<std::net::IpAddr>, Vec<String>)> {
        let device_key = if self.identity.is_some() {
            self.control_device_key().await
        } else {
            None
        };
        let request = self.control_upgrade_request(ws_bridge_enabled(std::env::var_os(
            WS_BRIDGE_KILL_SWITCH_ENV,
        )))?;
        // Nagle off + TCP keepalive: control frames stay low-latency and half-open sockets die promptly.
        let (mut socket, _, local_ip) =
            crate::remote::tcp_keepalive::connect_relay_websocket(request, None).await?;
        let mut capabilities = Vec::new();
        if let Some(identity) = &self.identity {
            let enrollment_token =
                (!self.machine_token.is_empty()).then(|| self.machine_token.clone());
            capabilities =
                answer_challenge(&mut socket, identity, None, enrollment_token, device_key).await?;
        }
        Ok((socket, local_ip, capabilities))
    }

    /// The control upgrade request. A relay that predates [`DAEMON_CAPABILITIES_HEADER`]
    /// ignores it, so the header is sent to every relay unless the kill switch is set.
    fn control_upgrade_request(
        &self,
        ws_bridge: bool,
    ) -> anyhow::Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
        // Only a key-authenticated client learns from the challenge what the relay offers.
        let home_relay = self.home.is_some() && self.identity.is_some();
        self.upgrade_request(self.control_url()?, ws_bridge, home_relay)
    }

    fn upgrade_request(
        &self,
        control_url: String,
        ws_bridge: bool,
        home_relay: bool,
    ) -> anyhow::Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
        let mut request = control_url.into_client_request()?;
        if self.identity.is_none() {
            request.headers_mut().insert(
                AUTHORIZATION,
                format!("Bearer {}", self.machine_token).parse()?,
            );
        }
        let machine_id = self.machine_id();
        if !machine_id.is_empty() {
            if let Ok(val) = machine_id.parse() {
                request.headers_mut().insert("x-ferryx-machine-id", val);
            }
        }
        let mut capabilities = Vec::new();
        if ws_bridge {
            capabilities.push(DAEMON_WS_BRIDGE_CAPABILITIES);
        }
        if home_relay {
            capabilities.push(HOME_RELAY_CAPABILITY);
        }
        if !capabilities.is_empty() {
            request
                .headers_mut()
                .insert(DAEMON_CAPABILITIES_HEADER, capabilities.join(", ").parse()?);
        }
        Ok(request)
    }

    /// A URL that fails relay validation is never dialed: falling back to the raw string
    /// would reach a plaintext relay the security policy just refused.
    fn control_url(&self) -> Result<String, RelayUrlSecurityError> {
        control_url_at(self.active_relay_url())
    }

    fn data_url(&self, session_id: &str) -> Result<String, RelayUrlSecurityError> {
        data_url_at(self.active_relay_url(), session_id)
    }

    /// Runs the reverse tunnel client forever: connects the control
    /// channel, handles incoming session notifications until the
    /// connection drops, then reconnects with exponential backoff and
    /// repeats. Intended to be spawned onto a dedicated task.
    ///
    /// A client that follows a home relay keeps that node's channel beside it.
    pub async fn run(&self) {
        match (&self.home, &self.identity) {
            (Some(home), Some(identity)) => {
                self.restore_home_route(home).await;
                tokio::join!(
                    self.run_directory_channel(),
                    home_channel::follow(self, home, identity)
                );
            }
            _ => self.run_directory_channel().await,
        }
    }

    async fn run_directory_channel(&self) {
        let mut backoff = INITIAL_BACKOFF;
        let mut first_attempt = true;
        // Data channels outlive the control session that announced them: each has its own relay
        // socket and liveness, so a same-network control reconnect must not cut a running terminal
        // or exec. If the control link comes back on a DIFFERENT non-loopback local IP (Wi-Fi/VPN
        // switch), `active_local_ip` notifies older data sessions bound to the old IP to close.
        let mut sessions = tokio::task::JoinSet::new();
        let (active_local_ip, _) = watch::channel::<ActiveLocalIp>((0, None));
        loop {
            if !first_attempt {
                let mut health = self.control_health.lock();
                health.relay_reconnect_count = health.relay_reconnect_count.saturating_add(1);
            }
            first_attempt = false;
            let started = tokio::time::Instant::now();
            let result = self
                .run_control_session_with_ip(&mut sessions, Some(&active_local_ip))
                .await;
            backoff = self.backoff_after_session(started.elapsed(), backoff);
            match result {
                // Still reconnect - the daemon is expected to stay tunneled for as long
                // as it runs.
                Ok(()) => tracing::info!(
                    "relay control channel closed; reconnecting in {:.1}s",
                    backoff.as_secs_f64()
                ),
                Err(err) => tracing::warn!(
                    "relay control channel error: {err}; retrying in {:.1}s",
                    backoff.as_secs_f64()
                ),
            }

            // Computed in its own statement: the thread-local rng is !Send and must not be
            // held across the await.
            let delay = jittered(backoff, &mut rand::thread_rng());
            tokio::time::sleep(delay).await;
            backoff = std::cmp::min(backoff * 2, MAX_BACKOFF);
        }
    }

    /// [`Self::next_backoff`], except that a terminal rejection (suspension, refused
    /// credentials) always waits the longest: hammering the relay cannot fix it.
    fn backoff_after_session(&self, uptime: Duration, backoff: Duration) -> Duration {
        let next = self.next_backoff(uptime, backoff);
        let terminal = self
            .last_control_close_reason()
            .is_some_and(|reason| is_terminal_rejection(&reason));
        if terminal {
            tracing::warn!(
                "relay refused this machine; backing off for {}s",
                MAX_BACKOFF.as_secs()
            );
            MAX_BACKOFF
        } else {
            next
        }
    }

    /// Picks the delay before the next connect from how long the last session stayed up.
    /// Only a session that lasted [`HEALTHY_SESSION_UPTIME`] resets the backoff and returns
    /// to the primary (a failover is temporary); a session that dropped at once, cleanly or
    /// not, keeps backing off and moves to the next endpoint.
    fn next_backoff(&self, uptime: Duration, backoff: Duration) -> Duration {
        if uptime >= HEALTHY_SESSION_UPTIME {
            self.active_endpoint
                .store(0, std::sync::atomic::Ordering::Release);
            INITIAL_BACKOFF
        } else {
            self.advance_endpoint();
            backoff
        }
    }

    /// Connects the control channel and services it until it closes or
    /// errors. Each incoming [`SessionRequest`] spawns an independent task
    /// that opens a data channel and proxies it against the local gateway,
    /// so a slow or stuck session cannot block subsequent notifications.
    /// Asks the relay for a session the caller can attach to with the account handshake, and
    /// returns its id. The relay mints the id; the daemon only carries the request and the
    /// answer, so the client learns the id from the machine it is attaching to.
    pub async fn allocate_opaque_session(&self) -> anyhow::Result<String> {
        if !self.control_channel_accepted() {
            anyhow::bail!("relay not connected");
        }
        let (ack, wait) = oneshot::channel::<Result<String, String>>();
        // One deadline covers queueing behind another allocation and the relay's answer:
        // the request channel holds one entry and its receiver is never dropped, so an
        // unbounded send could wait forever behind a stuck request.
        let allocation = async {
            self.attach_tx
                .send(AttachSessionRequest { opaque: true, ack })
                .await
                .map_err(|_| anyhow::anyhow!("relay control channel is not running"))?;
            match wait.await {
                Ok(Ok(session_id)) => Ok(session_id),
                Ok(Err(error)) => Err(anyhow::anyhow!(error)),
                Err(_) => Err(anyhow::anyhow!("relay control channel dropped the request")),
            }
        };
        tokio::time::timeout(ALLOCATE_SESSION_TIMEOUT, allocation)
            .await
            .map_err(|_| anyhow::anyhow!("relay did not allocate a session in time"))?
    }

    #[cfg_attr(not(test), allow(dead_code))]
    async fn run_control_session(
        &self,
        sessions: &mut tokio::task::JoinSet<()>,
    ) -> anyhow::Result<()> {
        self.run_control_session_with_ip(sessions, None).await
    }

    async fn run_control_session_with_ip(
        &self,
        sessions: &mut tokio::task::JoinSet<()>,
        active_local_ip: Option<&watch::Sender<ActiveLocalIp>>,
    ) -> anyhow::Result<()> {
        let result = match self.connect_control_with_capabilities().await {
            Ok((socket, local_ip, capabilities)) => {
                self.serve_control_session_with_ip(
                    socket,
                    local_ip,
                    &capabilities,
                    sessions,
                    active_local_ip,
                )
                .await
            }
            Err(err) => Err(err),
        };
        if let Err(err) = &result {
            self.record_close_reason(Some(describe_control_failure(err)));
        }
        result
    }

    fn receive_home_frame(&self, offered: bool, frame: Result<HomeRelayFrame, serde_json::Error>) {
        let refused = match frame {
            Ok(HomeRelayFrame::Announce(route)) if offered => {
                match self.offer_home_route(route.clone()) {
                    Ok(()) => {
                        tracing::info!(
                            node_id = %route.node_id,
                            route_epoch = route.route_epoch,
                            "home relay route accepted"
                        );
                        return;
                    }
                    Err(refusal) => refusal.to_string(),
                }
            }
            Ok(_) => "unexpected frame on this channel".to_string(),
            Err(error) => error.to_string(),
        };
        tracing::warn!("ignored a home relay announcement: {refused}");
    }

    /// Services an authenticated control socket until it closes or errors.
    /// `capabilities` are the ones the relay advertised in its challenge; the data channels it
    /// announces are spawned onto `sessions`, which the caller keeps across reconnects.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn serve_control_session(
        &self,
        socket: ControlSocket,
        capabilities: &[String],
        sessions: &mut tokio::task::JoinSet<()>,
    ) -> anyhow::Result<()> {
        self.serve_control_session_with_ip(socket, None, capabilities, sessions, None)
            .await
    }

    async fn serve_control_session_with_ip(
        &self,
        socket: ControlSocket,
        control_local_ip: Option<std::net::IpAddr>,
        capabilities: &[String],
        sessions: &mut tokio::task::JoinSet<()>,
        active_local_ip: Option<&watch::Sender<ActiveLocalIp>>,
    ) -> anyhow::Result<()> {
        // Set only after authentication succeeds. Drop clears every exit, including a later reject.
        let reconnected = self
            .control_health
            .lock()
            .relay_last_disconnect_at
            .is_some();
        let _admitted =
            ControlChannelAdmission::admit(&self.control_accepted, &self.control_health);
        if let Some(active) = active_local_ip {
            publish_local_ip(active, control_local_ip);
        }
        // The control link came back after a drop: the network most likely changed (sleep, Wi-Fi
        // switch, VPN). Direct hole punches that kept failing may work now, so their backoff is
        // reset instead of holding every host on the relay for up to the full retry cap.
        if reconnected {
            crate::paired_host::direct_route::GLOBAL_DIRECT_ROUTES.clear_backoff_all();
            // Paired hosts on the new network may answer differently; refresh their reachability.
            crate::paired_host::client::request_probe();
        }
        // The bots flag first: whoever sees this session's capability reads its flag.
        self.lease.bots.store(
            capabilities
                .iter()
                .any(|capability| capability == SUPERVISOR_LEASE_V2_CAPABILITY),
            std::sync::atomic::Ordering::Release,
        );
        let _lease_capability = LeaseCapabilityPublication::publish(
            &self.lease.capability,
            capabilities
                .iter()
                .any(|capability| capability == SUPERVISOR_LEASE_CAPABILITY),
        );
        self.record_close_reason(None);
        let mut registrations = self.register_rx.lock().await;
        let mut attachments = self.attach_rx.lock().await;
        let mut lease_calls = self.lease.rx.lock().await;
        let mut bot_calls = self.lease.bot_rx.lock().await;
        // At most one bot registry request is in flight; dropping it on exit answers `Dropped`.
        let mut pending_bot: Option<SupervisorBotCall> = None;
        let mut pending: Option<RegisterPairingPinRequest> = None;
        let mut pending_attach: Option<AttachSessionRequest> = None;
        // At most one lease request is in flight; dropping it on exit answers `Dropped`.
        let mut pending_lease: Option<SupervisorLeaseCall> = None;
        tracing::info!("relay control channel connected");
        let (mut write, mut read) = socket.split();
        let mut ping_interval = control_ping_interval();
        let mut last_inbound = tokio::time::Instant::now();
        let home = self.home.as_ref().filter(|_| {
            capabilities
                .iter()
                .any(|item| item == HOME_RELAY_CAPABILITY)
        });
        let mut home_state = home.map(|home| home.state.subscribe());
        if let Some(home) = home {
            let route = home.route.borrow().clone();
            send_home_frame(&mut write, HomeRelayFrame::SavedRoute { route }).await?;
        }
        if let Some(reported) = home_state.as_mut() {
            reported.mark_changed();
        }

        loop {
            let message = tokio::select! {
                Some(reported) = next_home_state(&mut home_state) => {
                    let (route_epoch, state) = reported;
                    send_home_frame(&mut write, HomeRelayFrame::State { route_epoch, state }).await?;
                    continue;
                }
                _ = ping_interval.tick() => {
                    ping_control(&mut write, last_inbound).await?;
                    continue;
                }
                request = attachments.recv(), if pending_attach.is_none() => {
                    if let Some(request) = request {
                        if request.ack.is_closed() { continue; }
                        let payload = serde_json::json!({"type": "AllocateSession", "opaque": request.opaque});
                        if let Err(err) = send_control(&mut write, Message::Text(payload.to_string().into())).await {
                            return Err(err.context("relay attach allocation failed"));
                        }
                        pending_attach = Some(request);
                    }
                    continue;
                }
                call = lease_calls.recv(), if pending_lease.is_none() => {
                    if let Some(call) = call {
                        if call.ack.is_closed() { continue; }
                        let request = serde_json::to_string(&call.request)?;
                        if let Err(err) = send_control(&mut write, Message::Text(request.into())).await {
                            return Err(err.context("relay supervisor lease request failed"));
                        }
                        pending_lease = Some(call);
                    }
                    continue;
                }
                _ = async { pending_lease.as_mut().unwrap().ack.closed().await }, if pending_lease.is_some() => {
                    // The caller gave up; a late ack for it is ignored by request id.
                    pending_lease = None;
                    continue;
                }
                call = bot_calls.recv(), if pending_bot.is_none() => {
                    if let Some(call) = call {
                        if call.ack.is_closed() { continue; }
                        let request = serde_json::to_string(&call.request)?;
                        if let Err(err) = send_control(&mut write, Message::Text(request.into())).await {
                            return Err(err.context("relay supervisor bot request failed"));
                        }
                        pending_bot = Some(call);
                    }
                    continue;
                }
                _ = async { pending_bot.as_mut().unwrap().ack.closed().await }, if pending_bot.is_some() => {
                    pending_bot = None;
                    continue;
                }
                registration = registrations.recv(), if pending.is_none() => {
                    if let Some(registration) = registration {
                        if registration.ack.is_closed() { continue; }
                        send_control(&mut write, Message::Text(serde_json::to_string(&registration.registration)?.into())).await?;
                        pending = Some(registration);
                    }
                    continue;
                }
                _ = async { pending.as_mut().unwrap().ack.closed().await }, if pending.is_some() => {
                    pending = None;
                    continue;
                }
                // A caller that gave up must not keep the slot: the next opaque notice
                // would be handed to its dead receiver instead of opening a data channel.
                _ = async { pending_attach.as_mut().unwrap().ack.closed().await }, if pending_attach.is_some() => {
                    pending_attach = None;
                    continue;
                }
                message = read.next() => {
                    last_inbound = tokio::time::Instant::now();
                    message
                }
                Some(ended) = sessions.join_next(), if !sessions.is_empty() => {
                    log_failed_session(ended);
                    continue;
                }
            };
            match message {
                Some(Ok(Message::Text(text))) => {
                    if let Some(frame) = HomeRelayFrame::parse(&text) {
                        self.receive_home_frame(home.is_some(), frame);
                        continue;
                    }
                    if let Some(ack) = parse_supervisor_lease_ack(&text) {
                        if pending_lease
                            .as_ref()
                            .is_some_and(|call| call.request.request_id() == ack.request_id)
                            && pending_lease.take().unwrap().ack.send(Ok(ack)).is_err()
                        {
                            tracing::debug!("Supervisor lease ACK arrived after caller gave up");
                        }
                        continue;
                    }
                    if let Some(ack) = parse_supervisor_bot_ack(&text) {
                        if pending_bot
                            .as_ref()
                            .is_some_and(|call| call.request.request_id() == ack.request_id)
                            && pending_bot.take().unwrap().ack.send(Ok(ack)).is_err()
                        {
                            tracing::debug!("Supervisor bot ACK arrived after caller gave up");
                        }
                        continue;
                    }
                    if let Ok(ack) = serde_json::from_str::<RegisterPairingPinAck>(&text) {
                        if pending.as_ref().is_some_and(|request| {
                            request.registration.generation == ack.generation
                                && request.registration.pin == ack.pin
                                && request.registration.machine_id == ack.machine_id
                        }) && pending.take().unwrap().ack.send(Ok(ack)).is_err()
                        {
                            tracing::debug!("Registration ACK arrived after caller disconnected");
                        }
                        continue;
                    }
                    if let Ok(claim) = serde_json::from_str::<PairingPinClaimed>(&text) {
                        let matches = claim.machine_id == self.pairing.machine_id
                            && self.pairing.active_pin.read().as_ref() == Some(&claim.pin);
                        if matches {
                            if let Err(error) = self.pairing.transition(PairingState::Claimed) {
                                tracing::warn!("Invalid relay pairing claim: {error}");
                            }
                        }
                        continue;
                    }
                    if let Ok(delivery) = serde_json::from_str::<AccountGrantOfferDelivery>(&text) {
                        if delivery.machine_id == self.pairing.machine_id {
                            let now = crate::account::store::now_secs();
                            let auth = self.pairing.auth.clone();
                            let envelope = delivery.envelope;
                            let signature = delivery.account_signature;
                            let applied = crate::ipc::run_blocking(move || {
                                Ok(crate::account::offer_sink::apply_envelope_for_this_machine(
                                    &auth,
                                    &envelope,
                                    signature.as_deref(),
                                    now,
                                ))
                            })
                            .await;
                            let ack = match applied {
                                Ok(Ok(ack)) => AccountGrantOfferDelivered {
                                    grant_id: Some(ack.grant_id),
                                    status: ack.status,
                                },
                                Ok(Err(error)) => {
                                    tracing::warn!(
                                        "Refused an account grant offer for this machine: {error}"
                                    );
                                    AccountGrantOfferDelivered {
                                        grant_id: None,
                                        status: error.code().to_string(),
                                    }
                                }
                                // The offer task itself failed (a panic): refuse this one offer
                                // and keep the control session.
                                Err(error) => {
                                    tracing::warn!(
                                        "Could not apply an account grant offer: {error}"
                                    );
                                    AccountGrantOfferDelivered {
                                        grant_id: None,
                                        status: "ACCOUNT_OFFER_INTERNAL".to_string(),
                                    }
                                }
                            };
                            let encoded = serde_json::to_string(&ack)?;
                            send_control(&mut write, Message::Text(encoded.into())).await?;
                        }
                        continue;
                    }
                    match serde_json::from_str::<SessionRequest>(&text) {
                        Ok(request) => {
                            // The notice carries no request id, so an opaque notice for a
                            // browser attach can arrive while a local allocation is pending
                            // and be reported to that caller. The notice still means "open
                            // the data half", so it is always honoured: whichever peer owns
                            // the id finds the daemon's half waiting, and no session is
                            // swallowed. Exact correlation needs a request id echoed by the
                            // relay (AllocateSession -> IncomingSessionNotice).
                            if request.opaque {
                                if let Some(attach) = pending_attach.take() {
                                    if attach.ack.send(Ok(request.session_id.clone())).is_err() {
                                        tracing::debug!(
                                            "opaque session allocated after its caller gave up"
                                        );
                                    }
                                }
                            }
                            let url = self.data_url(&request.session_id);
                            let ip_watch = active_local_ip.map(watch::Sender::subscribe);
                            self.open_session(sessions, url, request, ip_watch);
                        }
                        Err(err) => {
                            tracing::warn!(
                                "relay control channel sent unrecognized payload: {err}"
                            );
                        }
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    send_control(&mut write, Message::Pong(payload)).await?;
                }
                Some(Ok(Message::Close(frame))) => {
                    let reason = close_reason(frame);
                    tracing::info!("relay closed the control channel: {reason}");
                    self.record_close_reason(Some(reason));
                    break;
                }
                None => {
                    self.record_close_reason(Some("relay control connection ended".into()));
                    break;
                }
                Some(Ok(_)) => {
                    // Binary/Pong/Frame - control channel has no other
                    // traffic; ignore.
                }
                Some(Err(err)) => return Err(err.into()),
            }
        }

        Ok(())
    }

    /// Serves an announced session in its own task. `url` is its data half at the relay that
    /// announced it: no other relay knows the session, wherever later ones go. `active_local_ip`
    /// is the address of the control channels to that same relay.
    fn open_session(
        &self,
        sessions: &mut tokio::task::JoinSet<()>,
        url: Result<String, RelayUrlSecurityError>,
        request: SessionRequest,
        active_local_ip: Option<watch::Receiver<ActiveLocalIp>>,
    ) {
        let client = self.clone();
        let ip_watch = active_local_ip.map(|mut active| {
            let spawn_epoch = active.borrow_and_update().0;
            (spawn_epoch, active)
        });
        sessions.spawn(async move {
            let SessionRequest {
                session_id,
                opaque,
                ws_bridge,
            } = request;
            let served = match url {
                Ok(url) => {
                    client
                        .handle_session_with_ip_watch(
                            &url,
                            &session_id,
                            opaque,
                            ws_bridge,
                            ip_watch,
                        )
                        .await
                }
                Err(err) => Err(err.into()),
            };
            match served {
                Ok(()) => tracing::debug!("relay data channel for session {session_id} ended"),
                Err(err) => {
                    tracing::warn!("relay data channel for session {session_id} failed: {err}")
                }
            }
        });
    }

    /// Opens a data channel for `session_id` at `url` and proxies
    /// frames bidirectionally between it and the local loopback gateway
    /// until either side disconnects. A plaintext `ws_bridge` session bridges WebSocket
    /// messages to a gateway WebSocket instead of bytes to a gateway TCP connection.
    async fn handle_session_with_ip_watch(
        &self,
        url: &str,
        session_id: &str,
        opaque: bool,
        ws_bridge: bool,
        active_local_ip: Option<(u64, watch::Receiver<ActiveLocalIp>)>,
    ) -> anyhow::Result<()> {
        // Nagle off + TCP keepalive on the WAN leg too: terminal echoes must not wait on delayed
        // ACKs and half-open sockets bound to an old local IP must not linger for hours.
        let (ws, _response, session_local_ip) = tokio::time::timeout(
            DATA_CONNECT_TIMEOUT,
            crate::remote::tcp_keepalive::connect_relay_websocket(url, None),
        )
        .await
        .map_err(|_| anyhow::anyhow!("relay data channel connect timed out"))??;

        let run = async {
            if ws_bridge && !opaque {
                return bridge_gateway_websocket(ws, &self.gateway_addr).await;
            }
            if !opaque {
                return proxy_ws_to_tcp(ws, self.connect_gateway().await?).await;
            }

            let (attach, enrollment_record) = crate::ipc::run_blocking(|| {
                Ok((
                    crate::remote::attach_identity::load_or_generate_canonical_attach_identity(),
                    crate::account::enroll_client::load_enrollment_record(),
                ))
            })
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            let attach = attach.map_err(|error| anyhow::anyhow!(error))?;
            let enrollment_epoch = enrollment_record
                .map(|record| record.enrollment_epoch)
                .unwrap_or_default();
            self.serve_opaque_session(ws, session_id, attach, enrollment_epoch)
                .await
        };

        let stale = wait_until_local_ip_stale(session_local_ip, active_local_ip);
        tokio::select! {
            result = run => result,
            new_ip = stale => {
                tracing::info!(
                    session_id,
                    old_ip = ?session_local_ip,
                    %new_ip,
                    "closing stale relay data channel after local IP change"
                );
                Ok(())
            }
        }
    }

    /// Runs the attach handshake on an opaque data channel and, once the peer is
    /// authorized, proxies it to the local gateway.
    async fn serve_opaque_session(
        &self,
        ws: ControlSocket,
        session_id: &str,
        attach: crate::remote::attach_identity::AttachIdentity,
        enrollment_epoch: String,
    ) -> anyhow::Result<()> {
        // The browser binds the account machine id into the prologue; a token-authenticated
        // client has no identity here and must still bind the id it announced.
        let machine_id = self.machine_id().to_owned();
        let auth = self.pairing.auth.clone();

        let stream = crate::remote::attach_crypto::WebSocketByteStream::new(ws);
        // A peer that never completes the handshake must not pin this task, and the local
        // gateway is only reached once the peer is authorized.
        let transport = tokio::time::timeout(
            DATA_HANDSHAKE_TIMEOUT,
            crate::remote::session_transport::establish_session(
                stream,
                true,
                Some(&attach),
                &machine_id,
                session_id,
                &enrollment_epoch,
                move |key: &[u8; 32]| auth.authorizes_attach_key_bytes(key),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("attach handshake timed out"))?
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;

        // `establish_session` is asked for an opaque session, so it only ever answers attached.
        let crate::remote::session_transport::SessionTransport::Attached { secure, device_key } =
            transport
        else {
            anyhow::bail!("opaque session {session_id} did not negotiate encryption");
        };
        let gateway_addr = self.gateway_addr.clone();
        // Each gateway connection is registered with the attached device's key for as long as it
        // is open, so the gateway can tell it from a plain loopback caller.
        let registry = crate::remote::session_transport::AttachPeerRegistry::process();
        crate::remote::session_transport::serve_secure_gateway(secure, move || {
            let gateway_addr = gateway_addr.clone();
            let registry = Arc::clone(&registry);
            async move {
                crate::remote::session_transport::connect_registered_gateway(
                    gateway_addr,
                    device_key,
                    &registry,
                )
                .await
            }
        })
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Opens the loopback gateway connection a data channel is proxied to. Nagle is off here as
    /// on the relay socket: terminal echoes and other small frames must not wait on delayed ACKs.
    async fn connect_gateway(&self) -> anyhow::Result<TcpStream> {
        let gateway = TcpStream::connect(&self.gateway_addr).await?;
        gateway.set_nodelay(true)?;
        Ok(gateway)
    }
}

fn control_url_at(relay_url: &str) -> Result<String, RelayUrlSecurityError> {
    Ok(format!("{}/tunnel/control", to_ws_base(relay_url)?))
}

fn data_url_at(relay_url: &str, session_id: &str) -> Result<String, RelayUrlSecurityError> {
    Ok(format!(
        "{}/tunnel/data/{session_id}",
        to_ws_base(relay_url)?
    ))
}

fn close_reason(frame: Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> String {
    frame
        .map(|frame| frame.reason.to_string())
        .filter(|reason| !reason.is_empty())
        .unwrap_or_else(|| "relay closed the control channel".into())
}

fn log_failed_session(ended: Result<(), tokio::task::JoinError>) {
    if let Err(err) = ended {
        tracing::warn!("relay data channel task failed: {err}");
    }
}

async fn within_connect_timeout<T>(
    connect: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout(CONTROL_CONNECT_TIMEOUT, connect).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(
            "relay control connect timed out after {}s",
            CONTROL_CONNECT_TIMEOUT.as_secs()
        )),
    }
}

/// Signs the relay's control challenge and returns the capabilities it advertised once it
/// admitted this machine. A relay whose audience is not the `expected` one gets no signature.
async fn answer_challenge(
    socket: &mut ControlSocket,
    identity: &MachineIdentity,
    expected: Option<&str>,
    enrollment_token: Option<String>,
    device_key: Option<String>,
) -> anyhow::Result<Vec<String>> {
    tokio::time::timeout(REGISTER_ACK_TIMEOUT, async {
        let challenge: ControlChallenge = read_control_json(socket).await?;
        if let Some(expected) = expected {
            anyhow::ensure!(
                challenge.audience.as_deref() == Some(expected),
                "HOME_RELAY_AUDIENCE_MISMATCH: expected {expected:?}, the node announced {:?}",
                challenge.audience
            );
        }
        let auth = ControlAuth {
            enrollment_token,
            machine_id: identity.machine_id.clone(),
            display_name: identity.display_name.clone(),
            public_key: identity.public_key.clone(),
            // Sign the audience this relay announced, so the signature is
            // only usable against that relay. A relay that omits the field
            // predates it and still expects the legacy constant.
            signature: sign_control_challenge(
                identity,
                challenge
                    .audience
                    .as_deref()
                    .unwrap_or(crate::remote::relay_server::LEGACY_CONTROL_AUDIENCE),
                &challenge.nonce,
                challenge.timestamp,
            )
            .map_err(anyhow::Error::msg)?,
            timestamp: challenge.timestamp,
            device_key,
        };
        socket
            .send(Message::Text(serde_json::to_string(&auth)?.into()))
            .await?;
        let response: ControlAuthResponse = read_control_json(socket).await?;
        anyhow::ensure!(
            response.success,
            "Relay authentication rejected: {}",
            response.error.unwrap_or_default()
        );
        Ok::<_, anyhow::Error>(challenge.capabilities)
    })
    .await?
}

async fn read_control_json<T: serde::de::DeserializeOwned>(
    socket: &mut ControlSocket,
) -> anyhow::Result<T> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => return Ok(serde_json::from_str(&text)?),
            Some(Ok(Message::Ping(payload))) => socket.send(Message::Pong(payload)).await?,
            Some(Ok(Message::Pong(_))) => continue,
            Some(Err(error)) => return Err(error.into()),
            _ => anyhow::bail!("Expected relay control text frame"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, thiserror::Error)]
pub enum RelayUrlSecurityError {
    #[error("Invalid relay URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("Insecure relay scheme: non-loopback relay '{url}' must use https:// or wss://")]
    InsecureSchemeTlsRequired { url: String },

    #[error("Insecure non-loopback relay '{url}' requires explicit development opt-in and is restricted to RFC1918 private network addresses")]
    InsecureDevelopmentRelayRequiresOptIn { url: String },

    #[error("Insecure relay '{url}' is on a public/non-private network: plaintext http/ws relay connections are forbidden over public networks")]
    InsecurePublicRelayForbidden { url: String },
}

impl RelayUrlSecurityError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidUrl { .. } => "INVALID_RELAY_URL",
            Self::InsecureSchemeTlsRequired { .. } => "INSECURE_RELAY_SCHEME",
            Self::InsecureDevelopmentRelayRequiresOptIn { .. } => "INSECURE_RELAY_OPT_IN_REQUIRED",
            Self::InsecurePublicRelayForbidden { .. } => "INSECURE_PUBLIC_RELAY_FORBIDDEN",
        }
    }

    pub fn to_error_envelope(&self) -> serde_json::Value {
        serde_json::json!({
            "code": self.code(),
            "message": self.to_string(),
            "details": match self {
                Self::InvalidUrl { url, reason } => serde_json::json!({ "url": url, "reason": reason }),
                Self::InsecureSchemeTlsRequired { url } => serde_json::json!({ "url": url, "tlsRequired": true }),
                Self::InsecureDevelopmentRelayRequiresOptIn { url } => serde_json::json!({ "url": url, "rfc1918Required": true, "optInRequired": true }),
                Self::InsecurePublicRelayForbidden { url } => serde_json::json!({ "url": url, "publicNetwork": true }),
            }
        })
    }
}

pub static ALLOW_INSECURE_RELAY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_allow_insecure_relay(allow: bool) {
    ALLOW_INSECURE_RELAY.store(allow, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_insecure_relay_allowed() -> bool {
    ALLOW_INSECURE_RELAY.load(std::sync::atomic::Ordering::Relaxed)
        || crate::remote::security_settings::insecure_relay_env_enabled()
}

pub fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let clean_host = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    false
}

pub fn is_rfc1918_private_host(host: &str) -> bool {
    let clean_host = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(std::net::IpAddr::V4(ipv4)) = clean_host.parse::<std::net::IpAddr>() {
        ipv4.is_private()
    } else {
        false
    }
}

pub fn validate_relay_url(
    url_str: &str,
    allow_insecure_dev: bool,
) -> Result<String, RelayUrlSecurityError> {
    let parsed = reqwest::Url::parse(url_str).map_err(|e| RelayUrlSecurityError::InvalidUrl {
        url: url_str.to_string(),
        reason: e.to_string(),
    })?;

    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https" | "ws" | "wss") {
        return Err(RelayUrlSecurityError::InvalidUrl {
            url: url_str.to_string(),
            reason: format!("unsupported scheme '{scheme}', expected http(s) or ws(s)"),
        });
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| RelayUrlSecurityError::InvalidUrl {
            url: url_str.to_string(),
            reason: "missing host in relay URL".to_string(),
        })?;

    let is_loopback = is_loopback_host(host);
    let is_rfc1918 = is_rfc1918_private_host(host);

    let rest = url_str.split_once("://").map(|(_, r)| r).unwrap_or(url_str);
    let trimmed_rest = rest.trim_end_matches('/');

    match scheme {
        "https" | "wss" => Ok(format!("wss://{trimmed_rest}")),
        "http" | "ws" => {
            if is_loopback {
                Ok(format!("ws://{trimmed_rest}"))
            } else if is_rfc1918 {
                if allow_insecure_dev {
                    tracing::warn!(
                        "Insecure development relay allowed on RFC1918 private address '{host}'. Plaintext traffic is exposed on local network."
                    );
                    Ok(format!("ws://{trimmed_rest}"))
                } else {
                    Err(
                        RelayUrlSecurityError::InsecureDevelopmentRelayRequiresOptIn {
                            url: url_str.to_string(),
                        },
                    )
                }
            } else {
                Err(RelayUrlSecurityError::InsecurePublicRelayForbidden {
                    url: url_str.to_string(),
                })
            }
        }
        _ => unreachable!(),
    }
}

/// Rewrites an `http(s)://` (or already-`ws(s)://`) URL to its `ws(s)://`
/// equivalent, trimming any trailing slash so path segments can be
/// appended directly.
pub fn to_ws_base(url: &str) -> Result<String, RelayUrlSecurityError> {
    validate_relay_url(&live_relay_url(url), is_insecure_relay_allowed())
}

/// Comma-separated relay origins a daemon fails over to when its configured relay is down.
pub const RELAY_FALLBACK_URLS_ENV: &str = "FERRYX_RELAY_FALLBACK_URLS";

/// Parses [`RELAY_FALLBACK_URLS_ENV`], dropping entries that fail relay URL validation (and
/// the retired relay.checka.cc origin), so a typo can never downgrade the transport.
pub fn fallback_relay_urls_from(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .filter(|url| {
            let retired = url.trim_end_matches('/') == RETIRED_RELAY_ORIGIN;
            let valid = validate_relay_url(url, is_insecure_relay_allowed()).is_ok();
            if retired || !valid {
                tracing::warn!("ignoring relay fallback URL {url}");
            }
            !retired && valid
        })
        .map(str::to_string)
        .collect()
}

pub fn fallback_relay_urls_from_env() -> Vec<String> {
    fallback_relay_urls_from(std::env::var(RELAY_FALLBACK_URLS_ENV).ok().as_deref())
}

/// The retired public relay hostname. Pairings and daemon configs saved before the move to
/// relay.ferryx.dev still carry it (host ids embed it), and it no longer resolves to a relay.
pub const RETIRED_RELAY_ORIGIN: &str = "https://relay.checka.cc";

/// Rewrites a URL on the retired relay origin to the same path on the current default relay,
/// leaving every other URL untouched. Stored ids keep the old origin; only connections move.
pub fn live_relay_url(url: &str) -> std::borrow::Cow<'_, str> {
    match url.strip_prefix(RETIRED_RELAY_ORIGIN) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            std::borrow::Cow::Owned(format!("{}{rest}", crate::remote::state::DEFAULT_RELAY_URL))
        }
        _ => std::borrow::Cow::Borrowed(url),
    }
}

/// Control-socket non-loopback local IP paired with a monotonic switch counter. The counter
/// increments only when the control socket moves from one concrete non-loopback IP to another,
/// letting data channels detect `A -> B -> A` flaps without false-evicting dual-stack or IPv6
/// privacy-rotated sockets that were dialed on a healthy unchanged network.
type ActiveLocalIp = (u64, Option<std::net::IpAddr>);

/// Records the address the control channel to one relay was admitted from.
fn publish_local_ip(active: &watch::Sender<ActiveLocalIp>, ip: Option<std::net::IpAddr>) {
    let Some(ip) = ip.filter(|ip| !ip.is_loopback()) else {
        return;
    };
    active.send_if_modified(|current| match current.1 {
        Some(old) if old != ip => {
            current.0 = current.0.wrapping_add(1);
            current.1 = Some(ip);
            true
        }
        None => {
            current.1 = Some(ip);
            true
        }
        Some(_) => false,
    });
}

/// Resolves with the new local IP once the control channel reconnects on a different non-loopback
/// address after this session started dialing, proving this data channel's socket is bound to a
/// stale network interface.
async fn wait_until_local_ip_stale(
    session_ip: Option<std::net::IpAddr>,
    active_ip: Option<(u64, watch::Receiver<ActiveLocalIp>)>,
) -> std::net::IpAddr {
    let (Some(session_ip), Some((spawn_epoch, mut active_ip))) =
        (session_ip.filter(|ip| !ip.is_loopback()), active_ip)
    else {
        return std::future::pending().await;
    };
    let mut settled_epoch = spawn_epoch;
    if active_ip.has_changed().unwrap_or(false) {
        let (epoch, current_ip) = *active_ip.borrow_and_update();
        if epoch.wrapping_sub(spawn_epoch) >= 2
            || (epoch != spawn_epoch
                && crate::remote::tcp_keepalive::local_ip_changed(Some(session_ip), current_ip))
        {
            return current_ip.unwrap_or(session_ip);
        }
        settled_epoch = epoch;
    }
    loop {
        if active_ip.changed().await.is_err() {
            return std::future::pending().await;
        }
        let (epoch, current_ip) = *active_ip.borrow_and_update();
        if epoch.wrapping_sub(settled_epoch) >= 2
            || (epoch != settled_epoch
                && crate::remote::tcp_keepalive::local_ip_changed(Some(session_ip), current_ip))
        {
            return current_ip.unwrap_or(session_ip);
        }
        settled_epoch = epoch;
    }
}

/// Proxies frames bidirectionally between a relay data-channel WebSocket
/// and a local TCP connection (the loopback gateway) until either side
/// closes or errors. Once one direction ends, the other gets
/// [`PROXY_DRAIN_TIMEOUT`] to flush what is in flight and is then dropped, so a
/// dead side cannot keep the other connection (and this task) alive.
async fn proxy_ws_to_tcp(
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    tcp: TcpStream,
) -> anyhow::Result<()> {
    proxy_ws_to_tcp_with_liveness(ws, tcp, DATA_PING_INTERVAL, DATA_IDLE_TIMEOUT).await
}

async fn proxy_ws_to_tcp_with_liveness(
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    tcp: TcpStream,
    ping_interval: Duration,
    idle_timeout: Duration,
) -> anyhow::Result<()> {
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut tcp_rx, mut tcp_tx) = tcp.into_split();
    let last_inbound = Arc::new(parking_lot::Mutex::new(tokio::time::Instant::now()));
    let last_inbound_rx = Arc::clone(&last_inbound);
    let (pong_tx, mut pong_rx) = mpsc::channel::<tokio_tungstenite::tungstenite::Bytes>(4);

    let ws_to_tcp = std::pin::pin!(async {
        loop {
            match ws_rx.next().await {
                Some(Ok(Message::Binary(data))) => {
                    *last_inbound_rx.lock() = tokio::time::Instant::now();
                    if tcp_tx.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    *last_inbound_rx.lock() = tokio::time::Instant::now();
                    if tcp_tx.write_all(text.as_bytes()).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    *last_inbound_rx.lock() = tokio::time::Instant::now();
                    let _ = pong_tx.try_send(payload);
                }
                Some(Ok(Message::Pong(_))) => {
                    *last_inbound_rx.lock() = tokio::time::Instant::now();
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => continue,
                Some(Err(_)) => break,
            }
        }
        let _ = tcp_tx.shutdown().await;
    });

    let tcp_to_ws = std::pin::pin!(async {
        // 64 KiB matches the relay data channel's per-message cap (relay_server MAX_MESSAGE_SIZE).
        let mut buf = vec![0u8; 64 * 1024];
        let mut ping = tokio::time::interval(ping_interval);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await;
        let mut send_close = false;
        let mut idle_timed_out = false;
        loop {
            tokio::select! {
                read = tcp_rx.read(&mut buf) => match read {
                    Ok(0) => {
                        send_close = true;
                        break;
                    }
                    Err(_) => break,
                    Ok(n) => {
                        if !matches!(
                            tokio::time::timeout(
                                CONTROL_WRITE_TIMEOUT,
                                ws_tx.send(Message::Binary(buf[..n].to_vec().into())),
                            )
                            .await,
                            Ok(Ok(()))
                        ) {
                            idle_timed_out = true;
                            break;
                        }
                    }
                },
                Some(payload) = pong_rx.recv() => {
                    if !matches!(
                        tokio::time::timeout(
                            CONTROL_WRITE_TIMEOUT,
                            ws_tx.send(Message::Pong(payload)),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        idle_timed_out = true;
                        break;
                    }
                }
                _ = ping.tick() => {
                    if last_inbound.lock().elapsed() >= idle_timeout {
                        idle_timed_out = true;
                        break;
                    }
                    if !matches!(
                        tokio::time::timeout(
                            CONTROL_WRITE_TIMEOUT,
                            ws_tx.send(Message::Ping(Vec::new().into())),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        idle_timed_out = true;
                        break;
                    }
                }
            }
        }
        if send_close {
            let _ =
                tokio::time::timeout(PROXY_DRAIN_TIMEOUT, ws_tx.send(Message::Close(None))).await;
        }
        idle_timed_out
    });

    match futures_util::future::select(ws_to_tcp, tcp_to_ws).await {
        futures_util::future::Either::Left(((), remaining)) => {
            let _ = tokio::time::timeout(PROXY_DRAIN_TIMEOUT, remaining).await;
        }
        futures_util::future::Either::Right((idle_timed_out, remaining)) => {
            if !idle_timed_out {
                let _ = tokio::time::timeout(PROXY_DRAIN_TIMEOUT, remaining).await;
            }
        }
    }
    Ok(())
}

/// How long the surviving direction of a data-channel proxy may keep flushing after the
/// other direction ended.
const PROXY_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

type GatewaySocket = tokio_tungstenite::WebSocketStream<TcpStream>;

/// Whether a [`WsBridgeOpen`] target names one of the four browser bridge route families the
/// relay forwards (events, browser screencast, DAG stream, terminal), with the query only the
/// DAG and terminal routes carry.
fn ws_bridge_target_allowed(target: &str) -> bool {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    if !crate::remote::relay_server::valid_socket_target(path)
        || path
            .rsplit('/')
            .next()
            .is_some_and(|id| id == "." || id == "..")
    {
        return false;
    }
    match query {
        None => true,
        Some(query) => {
            (path.starts_with("/api/v1/terminal/")
                || path == crate::remote::dag_api::DAG_SOCKET_TARGET)
                && !query.is_empty()
                && query.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
        }
    }
}

/// Reads the relay's [`WsBridgeOpen`] and opens the gateway WebSocket it names. `Err` is the
/// status the relay is answered with.
async fn open_bridge_gateway(
    relay: &mut ControlSocket,
    gateway_addr: &str,
) -> Result<GatewaySocket, u16> {
    let open: WsBridgeOpen = loop {
        match relay.next().await {
            Some(Ok(Message::Text(text))) => {
                break serde_json::from_str(&text).map_err(|_| 400u16)?
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return Err(400),
        }
    };
    if open.v != WS_BRIDGE_VERSION {
        return Err(400);
    }
    if !ws_bridge_target_allowed(&open.target) {
        tracing::warn!(
            bridge_target = %open.target,
            "ws bridge refused a target outside the bridge routes"
        );
        return Err(403);
    }
    let mut request = format!("ws://{gateway_addr}{}", open.target)
        .into_client_request()
        .map_err(|_| 400u16)?;
    let mut authorization =
        tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&open.authorization)
            .map_err(|_| 400u16)?;
    authorization.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, authorization);
    let gateway = TcpStream::connect(gateway_addr).await.map_err(|_| 502u16)?;
    gateway.set_nodelay(true).map_err(|_| 502u16)?;
    match tokio_tungstenite::client_async(request, gateway).await {
        Ok((socket, _)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            Err(response.status().as_u16())
        }
        Err(_) => Err(502),
    }
}

/// Serves a plaintext `ws_bridge` data half: answers the relay's [`WsBridgeOpen`] with
/// [`WsBridgeReady`] within [`DATA_HANDSHAKE_TIMEOUT`], then forwards messages 1:1 between the
/// relay and the gateway WebSocket. The gateway keeps enforcing its own message limits.
async fn bridge_gateway_websocket(relay: ControlSocket, gateway_addr: &str) -> anyhow::Result<()> {
    bridge_gateway_websocket_with_liveness(
        relay,
        gateway_addr,
        DATA_PING_INTERVAL,
        DATA_IDLE_TIMEOUT,
    )
    .await
}

async fn bridge_gateway_websocket_with_liveness(
    mut relay: ControlSocket,
    gateway_addr: &str,
    ping_interval: Duration,
    idle_timeout: Duration,
) -> anyhow::Result<()> {
    let opened = tokio::time::timeout(
        DATA_HANDSHAKE_TIMEOUT,
        open_bridge_gateway(&mut relay, gateway_addr),
    )
    .await
    .unwrap_or(Err(504));
    let ready = WsBridgeReady {
        v: WS_BRIDGE_VERSION,
        ready: opened.is_ok(),
        status: opened.as_ref().err().copied(),
    };
    let answer = serde_json::to_string(&ready)?;
    let gateway = match opened {
        Ok(gateway) => gateway,
        Err(status) => {
            let _ = tokio::time::timeout(PROXY_DRAIN_TIMEOUT, async {
                relay.send(Message::Text(answer.into())).await?;
                relay.close(None).await
            })
            .await;
            anyhow::bail!("ws bridge refused with status {status}");
        }
    };
    relay.send(Message::Text(answer.into())).await?;

    let (relay_tx, relay_rx) = relay.split();
    let (gateway_tx, gateway_rx) = gateway.split();
    let last_relay_inbound = Arc::new(parking_lot::Mutex::new(tokio::time::Instant::now()));
    let upstream = std::pin::pin!(forward_ws_messages_tracking(
        relay_rx,
        gateway_tx,
        Some(Arc::clone(&last_relay_inbound)),
    ));
    let downstream = std::pin::pin!(forward_ws_messages_with_ping(
        gateway_rx,
        relay_tx,
        last_relay_inbound,
        ping_interval,
        idle_timeout,
    ));
    // The side that did not end yet carries the peer's close acknowledgement; it gets one drain
    // window, so a dead peer cannot pin this task.
    match futures_util::future::select(upstream, downstream).await {
        futures_util::future::Either::Left(((), remaining)) => {
            let _ = tokio::time::timeout(PROXY_DRAIN_TIMEOUT, remaining).await;
        }
        futures_util::future::Either::Right((idle_timed_out, remaining)) => {
            if !idle_timed_out {
                let _ = tokio::time::timeout(PROXY_DRAIN_TIMEOUT, remaining).await;
            }
        }
    }
    Ok(())
}

/// Forwards WebSocket messages unchanged (Text, Binary, Ping, Pong, Close with its code and
/// reason) until a Close passes through or the source ends; an ended source closes the sink.
///
/// Messages are queued with `feed` and flushed only when the next one is not already waiting,
/// as the relay's `pump_relay_direction` does, so a burst of small frames (terminal output is
/// mostly 1 KiB messages) costs one write rather than one per message. A burst is capped so a
/// source that never pauses is still flushed; nothing waits on a timer, so latency is unchanged.
async fn forward_ws_messages_tracking<R, W>(
    mut source: R,
    mut sink: W,
    last_inbound: Option<Arc<parking_lot::Mutex<tokio::time::Instant>>>,
) where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    W: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    use futures_util::FutureExt as _;
    const MAX_UNFLUSHED_MESSAGES: usize = 32;
    let mut unflushed = 0usize;
    loop {
        let ready = if unflushed < MAX_UNFLUSHED_MESSAGES {
            source.next().now_or_never()
        } else {
            None
        };
        let next = match ready {
            Some(next) => next,
            None => {
                if unflushed > 0 {
                    if sink.flush().await.is_err() {
                        return;
                    }
                    unflushed = 0;
                }
                source.next().await
            }
        };
        if let (Some(tracker), Some(Ok(_))) = (&last_inbound, &next) {
            *tracker.lock() = tokio::time::Instant::now();
        }
        // `send` flushes, so a Close or the final Close(None) also delivers what was queued.
        match next {
            Some(Ok(Message::Frame(_))) => continue,
            Some(Ok(Message::Close(frame))) => {
                let _ = sink.send(Message::Close(frame)).await;
                return;
            }
            Some(Ok(message)) => {
                if sink.feed(message).await.is_err() {
                    return;
                }
                unflushed += 1;
            }
            Some(Err(_)) | None => {
                let _ = sink.send(Message::Close(None)).await;
                return;
            }
        }
    }
}

/// Like [`forward_ws_messages_tracking`], plus periodic `Message::Ping` frames toward the relay
/// and a silence timeout so half-open `ws_bridge` sockets are reaped instead of accumulating.
/// Returns `true` when closed due to silence/ping failure (skipping close drain).
async fn forward_ws_messages_with_ping<R, W>(
    mut source: R,
    mut sink: W,
    last_relay_inbound: Arc<parking_lot::Mutex<tokio::time::Instant>>,
    ping_interval: Duration,
    idle_timeout: Duration,
) -> bool
where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    W: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    use futures_util::FutureExt as _;
    const MAX_UNFLUSHED_MESSAGES: usize = 32;
    let mut unflushed = 0usize;
    let mut ping = tokio::time::interval(ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await;
    loop {
        let ready = if unflushed < MAX_UNFLUSHED_MESSAGES {
            source.next().now_or_never()
        } else {
            None
        };
        let next = match ready {
            Some(next) => next,
            None => {
                if unflushed > 0 {
                    if !matches!(
                        tokio::time::timeout(CONTROL_WRITE_TIMEOUT, sink.flush()).await,
                        Ok(Ok(()))
                    ) {
                        return true;
                    }
                    unflushed = 0;
                }
                loop {
                    tokio::select! {
                        item = source.next() => break item,
                        _ = ping.tick() => {
                            if last_relay_inbound.lock().elapsed() >= idle_timeout {
                                return true;
                            }
                            if !matches!(
                                tokio::time::timeout(
                                    CONTROL_WRITE_TIMEOUT,
                                    sink.send(Message::Ping(Vec::new().into())),
                                )
                                .await,
                                Ok(Ok(()))
                            ) {
                                return true;
                            }
                        }
                    }
                }
            }
        };
        match next {
            Some(Ok(Message::Frame(_))) => continue,
            Some(Ok(Message::Close(frame))) => {
                let _ = tokio::time::timeout(PROXY_DRAIN_TIMEOUT, sink.send(Message::Close(frame)))
                    .await;
                return false;
            }
            Some(Ok(message)) => {
                if !matches!(
                    tokio::time::timeout(CONTROL_WRITE_TIMEOUT, sink.feed(message)).await,
                    Ok(Ok(()))
                ) {
                    return true;
                }
                unflushed += 1;
            }
            Some(Err(_)) | None => {
                let _ = tokio::time::timeout(PROXY_DRAIN_TIMEOUT, sink.send(Message::Close(None)))
                    .await;
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod home_relay_client;
    mod home_relay_client_moves;
    mod home_relay_contract;

    #[test]
    fn control_health_survives_reconnection_and_is_shared_across_clones() {
        let client = RelayClient::with_gateway("https://relay.example", "", LOCAL_GATEWAY_ADDR);
        let clone = client.clone();
        assert_eq!(client.control_health(), RelayControlHealth::default());
        let admitted = client.test_admit_control_channel();
        assert!(clone.control_health().relay_connected_since.is_some());
        assert_eq!(clone.control_health().relay_last_disconnect_at, None);
        client.record_close_reason(Some("connection reset".into()));
        drop(admitted);
        let disconnected = clone.control_health();
        assert_eq!(disconnected.relay_connected_since, None);
        assert!(disconnected.relay_last_disconnect_at.is_some());
        assert_eq!(
            disconnected.relay_last_error.as_deref(),
            Some("connection reset")
        );
        let _readmitted = clone.test_admit_control_channel();
        clone.record_close_reason(None);
        let health = client.control_health();
        assert!(health.relay_connected_since.is_some());
        assert_eq!(
            health.relay_last_disconnect_at,
            disconnected.relay_last_disconnect_at
        );
        assert_eq!(health.relay_last_error, disconnected.relay_last_error);
        assert_eq!(
            client.last_control_close_reason(),
            None,
            "pairing sees only the live refusal"
        );
        let legacy: RelayControlHealth = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(legacy, RelayControlHealth::default());
        let json = serde_json::to_value(health).unwrap();
        assert!(json["relayConnectedSince"].is_u64());
        assert!(json["relayLastDisconnectAt"].is_u64());
        assert_eq!(json["relayLastError"], "connection reset");
        assert_eq!(json["relayReconnectCount"], 0);
    }

    fn test_identity() -> MachineIdentity {
        use base64::Engine;
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        MachineIdentity {
            machine_id: "test-machine".into(),
            display_name: "test".into(),
            public_key: base64::engine::general_purpose::STANDARD
                .encode(key.verifying_key().to_bytes()),
            private_key: base64::engine::general_purpose::STANDARD.encode(key.to_bytes()),
        }
    }

    #[test]
    fn a_token_authenticated_client_binds_its_announced_machine_id() {
        // The daemon with FERRYX_MACHINE_TOKEN: no signing identity, machine id set separately.
        // An empty id here gives the attach responder a prologue the browser never used.
        let token = RelayClient::with_gateway(
            "https://relay.example",
            "operator-token",
            LOCAL_GATEWAY_ADDR,
        )
        .with_machine_id("enrolled-machine");
        assert_eq!(token.machine_id(), "enrolled-machine");
        let signed = RelayClient::with_identity(
            "https://relay.example",
            test_identity(),
            LOCAL_GATEWAY_ADDR,
        );
        assert_eq!(signed.machine_id(), "test-machine");
    }

    async fn auth_fixture(success: bool) -> (RelayClient, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::with_identity(
            format!("http://{}", listener.local_addr().unwrap()),
            test_identity(),
            LOCAL_GATEWAY_ADDR,
        );
        let task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                tcp,
                crate::remote::InspectHandshake(
                    |request: &tokio_tungstenite::tungstenite::handshake::server::Request| {
                        assert_eq!(request.uri().path(), "/tunnel/control");
                        assert!(request.headers().get(AUTHORIZATION).is_none());
                    },
                ),
            )
            .await
            .unwrap();
            let challenge = ControlChallenge {
                nonce: "unique-challenge".into(),
                timestamp: 1234,
                audience: None,
                capabilities: Vec::new(),
            };
            socket
                .send(Message::Text(
                    serde_json::to_string(&challenge).unwrap().into(),
                ))
                .await
                .unwrap();
            let frame = socket.next().await.unwrap().unwrap();
            let auth: ControlAuth = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(auth.machine_id, "test-machine");
            assert!(crate::remote::auth::verify_control_challenge(
                &auth.public_key,
                &auth.machine_id,
                "relay",
                &challenge.nonce,
                auth.timestamp,
                &auth.signature
            ));
            let response = ControlAuthResponse {
                success,
                error: (!success).then(|| "denied".into()),
            };
            socket
                .send(Message::Text(
                    serde_json::to_string(&response).unwrap().into(),
                ))
                .await
                .unwrap();
        });
        (client, task)
    }

    #[tokio::test]
    async fn an_opaque_allocation_returns_the_relays_session_id() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "machine",
        );
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let request: serde_json::Value = loop {
                match socket.next().await.unwrap().unwrap() {
                    Message::Text(text) => break serde_json::from_str(&text).unwrap(),
                    _ => continue,
                }
            };
            assert_eq!(request["type"], "AllocateSession");
            assert_eq!(request["opaque"], true);
            socket
                .send(Message::Text(
                    serde_json::json!({"session_id": "opaque-1", "opaque": true})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            while let Some(message) = socket.next().await {
                if message.is_err() {
                    break;
                }
            }
        });
        let control = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .run_control_session(&mut tokio::task::JoinSet::new())
                    .await
            }
        });
        // Allocation is refused outright while the relay is not connected; hold the flag
        // so the request queues for the control loop instead of racing its admission.
        let _connected = client.test_admit_control_channel();
        let id = tokio::time::timeout(Duration::from_secs(5), client.allocate_opaque_session())
            .await
            .expect("bounded allocation")
            .expect("session id");
        assert_eq!(id, "opaque-1");
        control.abort();
        server.abort();
    }

    /// A `supervisorLeaseV2` relay answers a `SupervisorHolderLookup` with a `SupervisorBotAck`
    /// matched by request id; a v1-only relay is `Unsupported` and nothing is sent.
    #[tokio::test]
    async fn supervisor_bot_requests_round_trip_only_on_a_v2_relay() {
        use crate::remote::protocol::{
            SupervisorBotEntry, SupervisorBotHolder, SupervisorBotOutcome, SupervisorHolderLookup,
        };
        for v2 in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = RelayClient::with_identity(
                format!("http://{}", listener.local_addr().unwrap()),
                test_identity(),
                LOCAL_GATEWAY_ADDR,
            );
            let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let mut capabilities = vec![SUPERVISOR_LEASE_CAPABILITY.to_string()];
                if v2 {
                    capabilities.push(SUPERVISOR_LEASE_V2_CAPABILITY.to_string());
                }
                let challenge = ControlChallenge {
                    nonce: "bot-challenge".into(),
                    timestamp: 1234,
                    audience: None,
                    capabilities,
                };
                socket
                    .send(Message::Text(
                        serde_json::to_string(&challenge).unwrap().into(),
                    ))
                    .await
                    .unwrap();
                let _auth = socket.next().await.unwrap().unwrap();
                let accepted = ControlAuthResponse {
                    success: true,
                    error: None,
                };
                socket
                    .send(Message::Text(
                        serde_json::to_string(&accepted).unwrap().into(),
                    ))
                    .await
                    .unwrap();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let Ok(request) = serde_json::from_str::<SupervisorBotRequest>(&text) else {
                        continue;
                    };
                    let _ = seen_tx.send(text.to_string());
                    let ack = |request_id: &str| SupervisorBotAck {
                        request_id: request_id.into(),
                        outcome: SupervisorBotOutcome::Ok,
                        bots: None,
                        bot: Some(SupervisorBotEntry {
                            supervisor_id: "work".into(),
                            name: "Work".into(),
                            created_at: Some(1),
                            holder: Some(SupervisorBotHolder {
                                machine_id: "mach-b".into(),
                                label: Some("Laptop B".into()),
                                fence: 4,
                                expires_in_secs: 60,
                            }),
                            hosted_by: Vec::new(),
                        }),
                        reason_code: None,
                        conflict: None,
                        claim_revision: None,
                    };
                    for request_id in ["stale-id", request.request_id()] {
                        socket
                            .send(Message::Text(
                                serde_json::to_string(&ack(request_id)).unwrap().into(),
                            ))
                            .await
                            .unwrap();
                    }
                }
            });
            let mut capability = client.subscribe_lease_capability();
            let control = tokio::spawn({
                let client = client.clone();
                async move {
                    client
                        .run_control_session(&mut tokio::task::JoinSet::new())
                        .await
                }
            });
            tokio::time::timeout(
                Duration::from_secs(5),
                capability.wait_for(|c| *c == Some(true)),
            )
            .await
            .expect("capability published")
            .expect("capability channel open");
            assert_eq!(client.lease_bots_capability(), v2);
            let lookup = SupervisorBotRequest::SupervisorHolderLookup(SupervisorHolderLookup {
                request_id: "h1".into(),
                supervisor_id: "work".into(),
            });
            let result = client
                .supervisor_bot_request(lookup, Duration::from_secs(5))
                .await;
            if v2 {
                let ack = result.expect("bot ack");
                assert_eq!(ack.request_id, "h1");
                let holder = ack.bot.and_then(|bot| bot.holder).expect("holder");
                assert_eq!(holder.machine_id, "mach-b");
                let sent = seen_rx.recv().await.expect("lookup sent");
                assert!(sent.contains("SupervisorHolderLookup"), "{sent}");
            } else {
                assert_eq!(result, Err(LeaseCallError::Unsupported));
                assert!(seen_rx.try_recv().is_err(), "nothing sent to a v1 relay");
            }
            control.abort();
            let _ = control.await;
            server.abort();
        }
    }

    #[tokio::test]
    async fn supervisor_lease_requests_round_trip_on_a_capable_relay() {
        use crate::remote::protocol::{SupervisorLeaseOutcome, SupervisorLeaseQuery};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::with_identity(
            format!("http://{}", listener.local_addr().unwrap()),
            test_identity(),
            LOCAL_GATEWAY_ADDR,
        );
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let challenge = ControlChallenge {
                nonce: "lease-challenge".into(),
                timestamp: 1234,
                audience: None,
                capabilities: vec![SUPERVISOR_LEASE_CAPABILITY.into()],
            };
            socket
                .send(Message::Text(
                    serde_json::to_string(&challenge).unwrap().into(),
                ))
                .await
                .unwrap();
            let _auth = socket.next().await.unwrap().unwrap();
            let accepted = ControlAuthResponse {
                success: true,
                error: None,
            };
            socket
                .send(Message::Text(
                    serde_json::to_string(&accepted).unwrap().into(),
                ))
                .await
                .unwrap();
            let request: SupervisorLeaseRequest = loop {
                match socket.next().await.unwrap().unwrap() {
                    Message::Text(text) => break serde_json::from_str(&text).unwrap(),
                    _ => continue,
                }
            };
            let ack = |request_id: &str| SupervisorLeaseAck {
                request_id: request_id.into(),
                outcome: SupervisorLeaseOutcome::Refused,
                fence: Some(3),
                holder_machine_id: Some("mach-b".into()),
                holder_label: Some("Laptop B".into()),
                expires_in_secs: Some(90),
                previous_expires_in_secs: None,
                checkpoint_id: None,
                account_machine_count: Some(2),
                reason_code: Some("LEASE_HELD".into()),
                lease_capable_machines: None,
                account_lease_machines: None,
                released: None,
                no_holder: None,
            };
            // A stale ack for another request id is ignored; the matching one answers.
            for request_id in ["stale-id", request.request_id()] {
                socket
                    .send(Message::Text(
                        serde_json::to_string(&ack(request_id)).unwrap().into(),
                    ))
                    .await
                    .unwrap();
            }
            while let Some(message) = socket.next().await {
                if message.is_err() {
                    break;
                }
            }
        });
        assert_eq!(
            client
                .supervisor_lease_request(
                    SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
                        request_id: "early".into(),
                        supervisor_id: None,
                        no_holder_reported: false,
                    }),
                    Duration::from_secs(5),
                )
                .await,
            Err(LeaseCallError::NotConnected),
            "no control session yet"
        );
        let mut capability = client.subscribe_lease_capability();
        let control = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .run_control_session(&mut tokio::task::JoinSet::new())
                    .await
            }
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            capability.wait_for(|c| *c == Some(true)),
        )
        .await
        .expect("capability published")
        .expect("capability channel open");
        let ack = client
            .supervisor_lease_request(
                SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
                    request_id: "q1".into(),
                    supervisor_id: None,
                    no_holder_reported: false,
                }),
                Duration::from_secs(5),
            )
            .await
            .expect("lease ack");
        assert_eq!(ack.request_id, "q1");
        assert_eq!(ack.holder_label.as_deref(), Some("Laptop B"));
        control.abort();
        let _ = control.await;
        assert_eq!(
            client.lease_capability(),
            None,
            "capability cleared when the session ends"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_token_session_reports_the_lease_unsupported() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "machine",
        );
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(message) = socket.next().await {
                if message.is_err() {
                    break;
                }
            }
        });
        let mut capability = client.subscribe_lease_capability();
        let control = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .run_control_session(&mut tokio::task::JoinSet::new())
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), capability.wait_for(|c| c.is_some()))
            .await
            .expect("capability published")
            .expect("capability channel open");
        let result = client
            .supervisor_lease_request(
                SupervisorLeaseRequest::SupervisorLeaseQuery(
                    crate::remote::protocol::SupervisorLeaseQuery {
                        request_id: "q".into(),
                        supervisor_id: None,
                        no_holder_reported: false,
                    },
                ),
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(result, Err(LeaseCallError::Unsupported));
        control.abort();
        server.abort();
    }

    #[tokio::test]
    async fn allocation_fails_fast_while_the_relay_is_not_connected() {
        let client = RelayClient::new("https://relay.example.com", "tok");
        let error = client.allocate_opaque_session().await.unwrap_err();
        assert_eq!(error.to_string(), "relay not connected");
    }

    #[tokio::test(start_paused = true)]
    async fn allocation_is_bounded_while_queued_behind_a_stuck_request() {
        // No control loop drains the queue: the first request fills its single slot.
        let client = RelayClient::new("https://relay.example.com", "tok");
        let _connected = client.test_admit_control_channel();
        let (stuck, _never_answered) = oneshot::channel();
        client
            .attach_tx
            .send(AttachSessionRequest {
                opaque: true,
                ack: stuck,
            })
            .await
            .unwrap();
        let error = tokio::time::timeout(
            ALLOCATE_SESSION_TIMEOUT * 3,
            client.allocate_opaque_session(),
        )
        .await
        .expect("a queued allocation must give up on its own")
        .unwrap_err();
        assert!(error.to_string().contains("in time"), "{error}");
    }

    #[tokio::test]
    async fn an_opaque_notice_after_the_caller_gave_up_still_opens_a_data_channel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "machine",
        );
        let (requested_tx, requested_rx) = oneshot::channel::<()>();
        let (gave_up_tx, gave_up_rx) = oneshot::channel::<()>();
        let (data_tx, data_rx) = oneshot::channel::<String>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut control = tokio_tungstenite::accept_async(tcp).await.unwrap();
            loop {
                if let Message::Text(text) = control.next().await.unwrap().unwrap() {
                    let request: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(request["type"], "AllocateSession");
                    break;
                }
            }
            requested_tx.send(()).unwrap();
            gave_up_rx.await.unwrap();
            // An opaque notice the abandoned caller can no longer receive (or a browser
            // attach): the daemon must still open its data half.
            control
                .send(Message::Text(
                    serde_json::json!({"session_id": "browser-1", "opaque": true})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let (tcp, _) = listener.accept().await.unwrap();
            // Read the upgrade request line and never answer it: the daemon's data half has
            // been dialed, and it stops before loading any on-disk attach identity.
            let mut request_line = String::new();
            tokio::io::AsyncBufReadExt::read_line(
                &mut tokio::io::BufReader::new(tcp),
                &mut request_line,
            )
            .await
            .unwrap();
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            data_tx.send(path).unwrap();
            while let Some(message) = control.next().await {
                if message.is_err() {
                    break;
                }
            }
        });
        let control = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .run_control_session(&mut tokio::task::JoinSet::new())
                    .await
            }
        });
        let _connected = client.test_admit_control_channel();
        let caller = tokio::spawn({
            let client = client.clone();
            async move { client.allocate_opaque_session().await }
        });
        tokio::time::timeout(Duration::from_secs(5), requested_rx)
            .await
            .unwrap()
            .unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        gave_up_tx.send(()).unwrap();
        let path = tokio::time::timeout(Duration::from_secs(5), data_rx)
            .await
            .expect("the notice must open a data channel, not vanish into the dead request")
            .unwrap();
        assert_eq!(path, "/tunnel/data/browser-1");
        control.abort();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_relay_cannot_hold_the_control_connect_open() {
        // The listener's backlog completes TCP, but nothing ever answers the upgrade.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::new(format!("http://{}", listener.local_addr().unwrap()), "tok");
        let error = tokio::time::timeout(Duration::from_secs(60), client.connect_control())
            .await
            .expect("connect_control must give up on its own")
            .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        drop(listener);
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_write_the_relay_never_reads_fails_instead_of_hanging() {
        // A sink that accepts the frame but never finishes flushing it, like a relay whose
        // TCP window stays open while it stops reading.
        let mut stalled =
            std::pin::pin!(futures_util::sink::unfold((), |(), _message: Message| {
                futures_util::future::pending::<Result<(), tokio_tungstenite::tungstenite::Error>>()
            }));
        let error = tokio::time::timeout(
            CONTROL_WRITE_TIMEOUT * 2,
            send_control(&mut stalled, Message::Ping(Vec::new().into())),
        )
        .await
        .expect("the write must give up on its own")
        .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
    }

    #[tokio::test]
    async fn a_silent_relay_fails_the_control_session_and_clears_connected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::new(format!("http://{}", listener.local_addr().unwrap()), "tok");
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            // Hold the socket without ever reading it: pings are never answered, like a
            // half-open connection after a NAT drop.
            let socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = release_rx.await;
            drop(socket);
        });
        let socket = client.connect_control().await.unwrap();
        // Only the idle deadline is under test; the paused clock auto-advances while the
        // runtime waits on a relay that never answers.
        tokio::time::pause();
        let error = tokio::time::timeout(
            CONTROL_IDLE_TIMEOUT * 4,
            client.serve_control_session(socket, &[], &mut tokio::task::JoinSet::new()),
        )
        .await
        .expect("a silent control channel must fail on its own")
        .unwrap_err();
        assert!(error.to_string().contains("silent"), "{error}");
        assert!(!client.control_channel_accepted());
        release_tx.send(()).ok();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_relay_client_ed25519_auth_success() {
        let (client, server) = auth_fixture(true).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(5), client.connect_control())
                .await
                .unwrap()
                .is_ok()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_relay_client_ed25519_auth_rejection() {
        let (client, server) = auth_fixture(false).await;
        let error = tokio::time::timeout(Duration::from_secs(5), client.connect_control())
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("denied"));
        assert!(
            !client.control_channel_accepted(),
            "a rejected handshake must not count as connected"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejected_control_session_never_reports_connected() {
        let (client, server) = auth_fixture(false).await;
        let mut sessions = tokio::task::JoinSet::new();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            client.run_control_session(&mut sessions),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("denied") || error.to_string().contains("rejected"));
        assert_eq!(
            relay_connection_flags(Some(&client)),
            (Some(false), Some(false))
        );
        assert_eq!(relay_connection_flags(None), (Some(false), Some(false)));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn control_channel_is_accepted_only_while_the_session_is_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = release_rx.await;
            let _ = socket.close(None).await;
        });
        let client = RelayClient::new(format!("http://{addr}"), "machine");
        assert_eq!(
            relay_connection_flags(Some(&client)),
            (Some(false), Some(false))
        );
        let running = client.clone();
        let task = tokio::spawn(async move {
            running
                .run_control_session(&mut tokio::task::JoinSet::new())
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if client.control_channel_accepted() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("control channel was never accepted");
        assert_eq!(
            relay_connection_flags(Some(&client)),
            (Some(true), Some(true))
        );
        release_tx.send(()).ok();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !client.control_channel_accepted() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("accepted flag stayed set after the session dropped");
        let _ = task.await;
        server.abort();
    }

    #[tokio::test]
    async fn a_suspension_close_is_recorded_and_backs_off_to_the_maximum() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::new(format!("http://{}", listener.local_addr().unwrap()), "tok");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            socket
                .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code:
                        tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                    reason: REMOTE_SUSPENDED.into(),
                }))
                .await
                .unwrap();
            while socket.next().await.is_some() {}
        });
        let mut sessions = tokio::task::JoinSet::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            client.run_control_session(&mut sessions),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            client.last_control_close_reason().as_deref(),
            Some(REMOTE_SUSPENDED)
        );
        assert_eq!(
            client.backoff_after_session(Duration::from_secs(1), INITIAL_BACKOFF),
            MAX_BACKOFF
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_shared_token_refusal_backs_off_to_the_maximum() {
        let client = RelayClient::new("http://127.0.0.1:9", "tok");
        client.record_close_reason(Some(MACHINE_TOKEN_IN_USE.into()));
        assert_eq!(
            client.backoff_after_session(Duration::from_secs(1), INITIAL_BACKOFF),
            MAX_BACKOFF
        );
    }

    #[tokio::test]
    async fn an_authentication_rejection_is_recorded_and_backs_off_to_the_maximum() {
        let (client, server) = auth_fixture(false).await;
        let mut sessions = tokio::task::JoinSet::new();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            client.run_control_session(&mut sessions),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("denied"), "{error}");
        let reason = client.last_control_close_reason().unwrap();
        assert!(reason.contains("Relay authentication rejected"), "{reason}");
        assert!(reason.contains("denied"), "{reason}");
        assert_eq!(
            client.backoff_after_session(Duration::from_secs(1), INITIAL_BACKOFF),
            MAX_BACKOFF
        );
        server.await.unwrap();
    }

    #[test]
    fn a_plain_network_drop_keeps_the_normal_backoff() {
        let client = RelayClient::new("https://relay.example.com", "tok");
        client.record_close_reason(Some("relay control connection ended".into()));
        assert_eq!(
            client.backoff_after_session(Duration::from_secs(1), INITIAL_BACKOFF),
            INITIAL_BACKOFF
        );
    }

    #[tokio::test]
    async fn pairing_while_the_relay_is_offline_fails_at_once_with_the_reason() {
        let client = RelayClient::new("https://relay.example.com", "tok");
        let mut coordinator = client.pairing_coordinator();
        coordinator.auth = AuthManager::with_persistence(None);
        client.record_close_reason(Some("relay control connection ended".into()));
        // No deadline wrapper is needed: an offline relay must not reach the 5s ACK wait.
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let error = coordinator
            .generate_pairing(Duration::from_secs(60))
            .await
            .unwrap_err();
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(
            error,
            "Relay not connected (relay control connection ended)"
        );
        // Nothing was issued or changed for a request that never reached the relay.
        assert_eq!(coordinator.state(), PairingState::Created);

        // Once a session is accepted again, pairing proceeds to the relay.
        let _connected = client.test_admit_control_channel();
        assert!(coordinator
            .relay_link
            .as_ref()
            .unwrap()
            .offline_reason()
            .is_none());
    }

    #[test]
    fn admitting_the_control_channel_is_what_status_reads() {
        let client = RelayClient::new("https://relay.example", "token");
        assert!(!client.control_channel_accepted());
        let admission = client.test_admit_control_channel();
        assert_eq!(
            relay_connection_flags(Some(&client)),
            (Some(true), Some(true))
        );
        drop(admission);
        assert_eq!(
            relay_connection_flags(Some(&client)),
            (Some(false), Some(false))
        );
    }

    #[tokio::test]
    async fn test_pairing_coordinator_lifecycle_and_ack() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "machine",
        );
        let coordinator = client.pairing_coordinator();
        let (registered_tx, registered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            // The control loop's first ping tick fires at once and may beat the registration;
            // keepalives are not part of the pairing exchange.
            let frame = loop {
                let frame = socket.next().await.unwrap().unwrap();
                if frame.is_text() {
                    break frame;
                }
            };
            let registration: RegisterPairingPin =
                serde_json::from_str(frame.to_text().unwrap()).unwrap();
            registered_tx.send(registration.clone()).unwrap();
            release_rx.await.unwrap();
            let ack = RegisterPairingPinAck {
                generation: registration.generation,
                pin: registration.pin,
                machine_id: registration.machine_id,
                status: "ready".into(),
            };
            socket
                .send(Message::Text(serde_json::to_string(&ack).unwrap().into()))
                .await
                .unwrap();
            while let Some(message) = socket.next().await {
                if message.is_err() {
                    break;
                }
            }
        });
        let control = tokio::spawn(async move {
            client
                .run_control_session(&mut tokio::task::JoinSet::new())
                .await
        });
        let generator = coordinator.clone();
        let generation =
            tokio::spawn(async move { generator.generate_pairing(Duration::from_secs(60)).await });
        let registration = tokio::time::timeout(Duration::from_secs(5), registered_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(coordinator.state(), PairingState::Registering);
        assert!(!generation.is_finished());
        assert_eq!(registration.pin.len(), 6);
        assert!(registration.pin.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(registration.pairing_token.len(), 32);
        assert!(u128::from_str_radix(&registration.pairing_token, 16).is_ok());
        assert!(coordinator.transition(PairingState::Consumed).is_err());
        assert_eq!(
            coordinator
                .generate_pairing(Duration::from_secs(60))
                .await
                .unwrap_err(),
            "A pairing request is already in progress"
        );
        assert_eq!(coordinator.state(), PairingState::Registering);
        release_tx.send(()).unwrap();
        let session = tokio::time::timeout(Duration::from_secs(5), generation)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(session.pin, registration.pin);
        assert_eq!(session.pairing_token, registration.pairing_token);
        assert_eq!(coordinator.state(), PairingState::Ready);
        coordinator.transition(PairingState::Claimed).unwrap();
        coordinator.transition(PairingState::Consumed).unwrap();
        assert!(coordinator.transition(PairingState::Expired).is_err());
        assert!(coordinator.active_pin.read().is_none());
        assert!(coordinator.active_token.read().is_none());
        control.abort();
        server.abort();
    }

    #[tokio::test]
    async fn test_pairing_coordinator_regenerates_and_ignores_old_expiry() {
        let (tx, mut rx) = mpsc::channel::<RegisterPairingPinRequest>(1);
        let mut coordinator = PairingCoordinator::new("machine", tx);
        coordinator.auth = AuthManager::with_persistence(None);
        let responder = tokio::spawn(async move {
            for generation in 1..=4 {
                let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(request.registration.generation, Some(generation));
                request
                    .ack
                    .send(Ok(RegisterPairingPinAck {
                        generation: Some(generation),
                        pin: request.registration.pin,
                        machine_id: request.registration.machine_id,
                        status: "ready".into(),
                    }))
                    .unwrap();
            }
        });
        let mut previous: Option<PairingSessionInfo> = None;
        for generation in 1..=4 {
            // Given an earlier offer, when the owner issues its replacement,
            // then neither local credential from that offer remains redeemable.
            let session = coordinator
                .generate_pairing(Duration::from_secs(60))
                .await
                .unwrap();
            if let Some(old) = previous {
                assert!(coordinator
                    .auth
                    .exchange_pairing_code(&old.pin, "stale")
                    .is_err());
                assert!(coordinator
                    .auth
                    .exchange_pairing_code(&old.pairing_token, "stale")
                    .is_err());
            }
            previous = Some(session);
            assert_eq!(*coordinator.generation_id.read(), generation);
            coordinator.expire_generation(generation - 1).await;
            assert_eq!(coordinator.state(), PairingState::Ready);
            if generation % 2 == 0 {
                coordinator.transition(PairingState::Claimed).unwrap();
                coordinator.transition(PairingState::Consumed).unwrap();
            } else if generation == 3 {
                coordinator.expire_generation(generation).await;
                assert_eq!(coordinator.state(), PairingState::Expired);
            }
        }
        responder.await.unwrap();
    }

    /// The auth store's transaction takes a cross-process file lock. While another process
    /// holds it, pairing must wait on the blocking pool, not freeze the async runtime.
    #[tokio::test]
    async fn pairing_waits_for_the_auth_file_lock_off_the_async_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("remote-auth.json");
        let (tx, mut rx) = mpsc::channel::<RegisterPairingPinRequest>(1);
        let coordinator = PairingCoordinator::new_with_auth(
            "machine",
            tx,
            AuthManager::with_persistence(Some(store.clone())),
        );

        // Another process holds the auth transaction lock until told to release it. The
        // receive deadline only bounds a broken run, where the runtime thread is blocked
        // and the release signal can never be sent.
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(store.with_extension("tx.lock"))
            .unwrap();
        lock.lock().unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let released_on_request = release_rx.recv_timeout(Duration::from_secs(10)).is_ok();
            drop(lock);
            released_on_request
        });

        let generator = coordinator.clone();
        let generation =
            tokio::spawn(async move { generator.generate_pairing(Duration::from_secs(60)).await });
        // On this single-threaded runtime the loop only runs again if the pairing task
        // parked instead of blocking the thread on the file lock.
        while coordinator.state() != PairingState::Registering {
            tokio::task::yield_now().await;
        }
        release_tx.send(()).ok();
        let released_on_request = tokio::task::spawn_blocking(move || holder.join().unwrap())
            .await
            .unwrap();
        assert!(
            released_on_request,
            "the pairing task blocked the async runtime on the auth file lock"
        );

        let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        request
            .ack
            .send(Ok(RegisterPairingPinAck {
                generation: request.registration.generation,
                pin: request.registration.pin,
                machine_id: request.registration.machine_id,
                status: "ready".into(),
            }))
            .unwrap();
        let session = generation.await.unwrap().unwrap();
        assert!(coordinator
            .auth
            .exchange_pairing_code(&session.pin, "phone")
            .is_ok());
    }

    #[tokio::test]
    async fn test_pairing_coordinator_rejects_wrong_ack_generation() {
        let (tx, mut rx) = mpsc::channel::<RegisterPairingPinRequest>(1);
        let mut coordinator = PairingCoordinator::new("machine", tx);
        coordinator.auth = AuthManager::with_persistence(None);
        let responder = tokio::spawn(async move {
            let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            request
                .ack
                .send(Ok(RegisterPairingPinAck {
                    generation: Some(0),
                    pin: request.registration.pin,
                    machine_id: request.registration.machine_id,
                    status: "ready".into(),
                }))
                .unwrap();
        });
        assert!(coordinator
            .generate_pairing(Duration::from_secs(60))
            .await
            .is_err());
        assert_eq!(coordinator.state(), PairingState::Cancelled);
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn test_pairing_coordinator_timeout_or_rejection() {
        let (tx, mut rx) = mpsc::channel::<RegisterPairingPinRequest>(1);
        let coordinator = PairingCoordinator::new("machine", tx);
        let reject = tokio::spawn(async move {
            let request = rx.recv().await.unwrap();
            request
                .ack
                .send(Ok(RegisterPairingPinAck {
                    generation: request.registration.generation,
                    pin: request.registration.pin,
                    machine_id: "machine".into(),
                    status: "rejected".into(),
                }))
                .unwrap();
        });
        assert!(coordinator
            .generate_pairing(Duration::from_secs(60))
            .await
            .is_err());
        assert_eq!(coordinator.state(), PairingState::Cancelled);
        reject.await.unwrap();
    }

    #[tokio::test]
    async fn test_pairing_coordinator_pin_can_be_redeemed_directly() {
        let (tx, mut rx) = mpsc::channel::<RegisterPairingPinRequest>(1);
        let mut coordinator = PairingCoordinator::new("machine", tx);
        coordinator.auth = AuthManager::with_persistence(None);
        let responder = tokio::spawn(async move {
            let request = rx.recv().await.unwrap();
            request
                .ack
                .send(Ok(RegisterPairingPinAck {
                    generation: request.registration.generation,
                    pin: request.registration.pin,
                    machine_id: "machine".into(),
                    status: "ready".into(),
                }))
                .unwrap();
        });
        let session = coordinator
            .generate_pairing(Duration::from_secs(60))
            .await
            .unwrap();
        // The PIN itself is registered with the local auth authority for direct LAN redemption
        let exchanged = coordinator.auth.exchange_pairing_code_with_installation(
            &session.pin,
            "DirectPhone",
            None,
        );
        assert!(exchanged.is_ok(), "Direct pairing with PIN must succeed");
        coordinator.transition(PairingState::Claimed).unwrap();
        coordinator.transition(PairingState::Consumed).unwrap();
        // The paired token is also cleaned up
        assert!(coordinator.active_pin.read().is_none());
        assert!(coordinator.active_token.read().is_none());
        responder.await.unwrap();

        let (tx, mut rx) = mpsc::channel::<RegisterPairingPinRequest>(1);
        let coordinator = PairingCoordinator::new("machine", tx);
        // Time is the behavior under test: retain the ACK sender without responding.
        let generator = coordinator.clone();
        let generation =
            tokio::spawn(
                async move { generator.generate_pairing(Duration::from_millis(20)).await },
            );
        let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(5), generation)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert_eq!(coordinator.state(), PairingState::Expired);
        drop(request);
    }

    #[test]
    fn to_ws_base_rewrites_https_and_trims_trailing_slash() {
        assert_eq!(
            to_ws_base("https://relay.example.com/").unwrap(),
            "wss://relay.example.com"
        );
        assert_eq!(
            to_ws_base("http://localhost:8787").unwrap(),
            "ws://localhost:8787"
        );
        assert_eq!(
            to_ws_base("wss://relay.example.com").unwrap(),
            "wss://relay.example.com"
        );
    }

    #[test]
    fn retired_relay_origin_connects_through_the_current_relay() {
        assert_eq!(
            live_relay_url("https://relay.checka.cc/host/m-1"),
            "https://relay.ferryx.dev/host/m-1"
        );
        assert_eq!(
            live_relay_url("https://relay.checka.cc"),
            "https://relay.ferryx.dev"
        );
        assert_eq!(
            to_ws_base("https://relay.checka.cc").unwrap(),
            "wss://relay.ferryx.dev"
        );
        // A different host that merely shares the prefix is left alone.
        assert_eq!(
            live_relay_url("https://relay.checka.cc.example/host/m-1"),
            "https://relay.checka.cc.example/host/m-1"
        );
        assert_eq!(
            live_relay_url("https://relay.example.com"),
            "https://relay.example.com"
        );
    }

    #[test]
    fn control_and_data_urls_are_built_from_relay_url() {
        let client = RelayClient::new("https://relay.example.com", "tok");
        assert_eq!(
            client.control_url().unwrap(),
            "wss://relay.example.com/tunnel/control"
        );
        assert_eq!(
            client.data_url("abc123").unwrap(),
            "wss://relay.example.com/tunnel/data/abc123"
        );
    }

    #[tokio::test]
    async fn a_relay_url_that_fails_validation_is_never_dialed() {
        // A public plaintext relay is refused by policy; the raw URL must not be used instead.
        let client = RelayClient::new("http://public.example.com", "tok");
        assert!(matches!(
            client.control_url(),
            Err(RelayUrlSecurityError::InsecurePublicRelayForbidden { .. })
        ));
        assert!(matches!(
            client.data_url("s1"),
            Err(RelayUrlSecurityError::InsecurePublicRelayForbidden { .. })
        ));
        let error = client.connect_control().await.unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<RelayUrlSecurityError>()
                .map(RelayUrlSecurityError::code),
            Some("INSECURE_PUBLIC_RELAY_FORBIDDEN")
        );
    }

    #[test]
    fn failover_rotates_control_and_data_urls_together_and_returns_home() {
        let client = RelayClient::new("https://relay.example.com", "tok").with_fallback_urls([
            "https://relay.example.com/",
            " https://standby.example.com/ ",
            "",
            "https://standby.example.com",
        ]);
        assert_eq!(
            *client.fallback_urls,
            vec!["https://standby.example.com".to_string()]
        );
        assert_eq!(
            client.control_url().unwrap(),
            "wss://relay.example.com/tunnel/control"
        );

        client.advance_endpoint();
        assert_eq!(client.active_relay_url(), "https://standby.example.com");
        assert_eq!(
            client.control_url().unwrap(),
            "wss://standby.example.com/tunnel/control"
        );
        // A clone (the per-session task) follows the same endpoint as the control channel.
        assert_eq!(
            client.clone().data_url("s1").unwrap(),
            "wss://standby.example.com/tunnel/data/s1"
        );

        client.advance_endpoint();
        assert_eq!(client.active_relay_url(), "https://relay.example.com");
    }

    #[test]
    fn reconnect_delays_are_jittered_within_half_to_full_backoff() {
        use rand::SeedableRng;
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let backoff = Duration::from_secs(8);
        let delays: Vec<Duration> = (0..256).map(|_| jittered(backoff, &mut rng)).collect();
        assert!(delays.iter().all(|d| *d >= backoff / 2 && *d <= backoff));
        // Spread across the window, not pinned to the full backoff.
        assert!(delays.iter().any(|d| *d < backoff * 3 / 4));
        assert!(delays.iter().any(|d| *d > backoff * 3 / 4));
    }

    #[test]
    fn only_a_session_that_stayed_up_resets_the_backoff() {
        let client = RelayClient::new("https://relay.example.com", "tok")
            .with_fallback_urls(["https://standby.example.com"]);
        let grown = Duration::from_secs(8);

        // Accepted and dropped at once: keep backing off and try the standby.
        assert_eq!(client.next_backoff(Duration::from_secs(1), grown), grown);
        assert_eq!(client.active_relay_url(), "https://standby.example.com");

        // A session that stayed up was healthy: start over at the primary.
        assert_eq!(
            client.next_backoff(HEALTHY_SESSION_UPTIME, grown),
            INITIAL_BACKOFF
        );
        assert_eq!(client.active_relay_url(), "https://relay.example.com");
    }

    #[test]
    fn single_endpoint_client_never_rotates() {
        let client = RelayClient::new("https://relay.example.com", "tok");
        client.advance_endpoint();
        assert_eq!(client.active_relay_url(), "https://relay.example.com");
    }

    #[test]
    fn fallback_env_rejects_insecure_and_retired_origins() {
        let urls = fallback_relay_urls_from(Some(
            "https://standby.example.com, http://public.example.com,https://relay.checka.cc,,",
        ));
        assert_eq!(urls, vec!["https://standby.example.com".to_string()]);
        assert!(fallback_relay_urls_from(None).is_empty());
    }

    #[test]
    fn with_gateway_preserves_address_and_credentials() {
        let client =
            RelayClient::with_gateway("http://localhost:8787/", "machine", "127.0.0.1:54321");
        assert_eq!(client.gateway_addr, "127.0.0.1:54321");
        assert_eq!(client.machine_token, "machine");
        assert_eq!(
            client.control_url().unwrap(),
            "ws://localhost:8787/tunnel/control"
        );
        assert_eq!(
            client.data_url("session").unwrap(),
            "ws://localhost:8787/tunnel/data/session"
        );
        assert_eq!(
            RelayClient::new("http://localhost", "tok").gateway_addr,
            LOCAL_GATEWAY_ADDR
        );
    }

    #[tokio::test]
    async fn a_peer_that_never_handshakes_times_out_before_the_gateway_is_dialed() {
        // A gateway address nothing listens on: dialing it before authorization would fail
        // with a connect error instead of the handshake deadline.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = closed.local_addr().unwrap().to_string();
        drop(closed);
        let client = RelayClient::with_gateway("http://127.0.0.1:1", "tok", gateway_addr);

        // A data channel whose peer accepts the WebSocket and then never speaks.
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let (tcp, _) = relay.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = release_rx.await;
            drop(socket);
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{relay_addr}/tunnel/data/s"))
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let attach =
            crate::remote::attach_identity::load_or_generate_attach_identity(dir.path()).unwrap();

        tokio::time::pause();
        let error = tokio::time::timeout(
            DATA_HANDSHAKE_TIMEOUT * 4,
            client.serve_opaque_session(ws, "s", attach, String::new()),
        )
        .await
        .expect("a silent peer must not pin the data task")
        .unwrap_err();
        assert!(error.to_string().contains("handshake timed out"), "{error}");
        release_tx.send(()).ok();
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn the_gateway_connection_disables_nagle() {
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RelayClient::with_gateway(
            "http://127.0.0.1:1",
            "tok",
            gateway.local_addr().unwrap().to_string(),
        );
        let stream = client.connect_gateway().await.unwrap();
        assert!(stream.nodelay().unwrap());
    }

    #[tokio::test]
    async fn a_closed_relay_side_ends_the_proxy_even_if_the_gateway_stays_silent() {
        // A streaming gateway response: the gateway keeps its connection open and quiet.
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway.local_addr().unwrap();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let held = tokio::spawn(async move {
            let (socket, _) = gateway.accept().await.unwrap();
            let _ = release_rx.await;
            drop(socket);
        });
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (tcp, _) = relay.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            // The relay side goes away first.
            socket.close(None).await.unwrap();
            while socket.next().await.is_some() {}
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{relay_addr}/tunnel/data/s"))
            .await
            .unwrap();
        let tcp = TcpStream::connect(gateway_addr).await.unwrap();

        // Real time: the proxy ends on the relay's Close frame plus at most one drain
        // window, and a paused clock could jump past the bound while that frame is in flight.
        tokio::time::timeout(PROXY_DRAIN_TIMEOUT * 4, proxy_ws_to_tcp(ws, tcp))
            .await
            .expect("the proxy must end once the relay side closed")
            .unwrap();
        release_tx.send(()).ok();
        held.await.unwrap();
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn proxies_frames_between_data_channel_and_local_gateway() {
        use tokio::net::TcpListener;

        // Fake local gateway: echoes back whatever it receives, prefixed.
        let gateway_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = gateway_listener.accept().await.unwrap();
            let mut buf = [0u8; 5];
            sock.read_exact(&mut buf).await.unwrap();
            let mut reply = b"echo:".to_vec();
            reply.extend_from_slice(&buf);
            sock.write_all(&reply).await.unwrap();
        });

        // A relay fixture sends the exact session notification after upgrade,
        // then exposes the data socket through a signal, not a timing delay.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = listener.local_addr().unwrap();
        let (data_tx, data_rx) = tokio::sync::oneshot::channel();
        let relay_task = tokio::spawn(async move {
            let (control, _) = listener.accept().await.unwrap();
            let mut control = tokio_tungstenite::accept_async(control).await.unwrap();
            control
                .send(Message::Text(r#"{"session_id":"sess-1"}"#.into()))
                .await
                .unwrap();
            let (data, _) = listener.accept().await.unwrap();
            let data = tokio_tungstenite::accept_async(data).await.unwrap();
            data_tx.send(data).unwrap();
            while let Some(message) = control.next().await {
                if message.is_err() {
                    break;
                }
            }
        });

        let relay_url = format!("http://{relay_addr}");
        let client = RelayClient::with_gateway(&relay_url, "tok", gateway_addr.to_string());

        // Drive the daemon's control channel (and any sessions it spawns)
        // in the background.
        let client_task = tokio::spawn(async move {
            let _ = client
                .run_control_session(&mut tokio::task::JoinSet::new())
                .await;
        });

        let mut client_ws = tokio::time::timeout(Duration::from_secs(5), data_rx)
            .await
            .expect("data connection timed out")
            .unwrap();

        client_ws
            .send(Message::Binary(b"hello".to_vec().into()))
            .await
            .unwrap();

        let reply = tokio::time::timeout(Duration::from_secs(5), client_ws.next())
            .await
            .expect("timed out waiting for proxied reply")
            .expect("stream ended without a reply")
            .expect("websocket error");

        match reply {
            Message::Binary(data) => assert_eq!(data.as_ref(), b"echo:hello"),
            other => panic!("expected binary reply, got {other:?}"),
        }

        client_task.abort();
        assert!(client_task.await.unwrap_err().is_cancelled());
        relay_task.abort();
    }

    /// A data channel belongs to the client's run, not to the control session that announced
    /// it: a control reconnect must not cut a running terminal or exec.
    #[tokio::test]
    async fn a_data_channel_outlives_the_control_session_that_announced_it() {
        use tokio::net::TcpListener;

        let gateway_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = gateway_listener.accept().await.unwrap();
            let mut buf = [0u8; 5];
            sock.read_exact(&mut buf).await.unwrap();
            let mut reply = b"echo:".to_vec();
            reply.extend_from_slice(&buf);
            sock.write_all(&reply).await.unwrap();
        });

        // The relay announces one session, accepts its data half, then drops the control
        // channel.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = listener.local_addr().unwrap();
        let (data_tx, data_rx) = tokio::sync::oneshot::channel();
        let relay_task = tokio::spawn(async move {
            let (control, _) = listener.accept().await.unwrap();
            let mut control = tokio_tungstenite::accept_async(control).await.unwrap();
            control
                .send(Message::Text(r#"{"session_id":"sess-1"}"#.into()))
                .await
                .unwrap();
            let (data, _) = listener.accept().await.unwrap();
            let data = tokio_tungstenite::accept_async(data).await.unwrap();
            drop(control);
            data_tx.send(data).unwrap();
        });

        let relay_url = format!("http://{relay_addr}");
        let client = RelayClient::with_gateway(&relay_url, "tok", gateway_addr.to_string());
        let control_task = tokio::spawn(async move {
            let mut sessions = tokio::task::JoinSet::new();
            let _ = client.run_control_session(&mut sessions).await;
            sessions
        });

        let mut client_ws = tokio::time::timeout(Duration::from_secs(5), data_rx)
            .await
            .expect("data connection timed out")
            .unwrap();
        let sessions = tokio::time::timeout(Duration::from_secs(5), control_task)
            .await
            .expect("the control session ends with its socket")
            .unwrap();
        assert_eq!(sessions.len(), 1, "the data channel is still running");

        client_ws
            .send(Message::Binary(b"hello".to_vec().into()))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), client_ws.next())
            .await
            .expect("timed out waiting for proxied reply")
            .expect("stream ended without a reply")
            .expect("websocket error");
        match reply {
            Message::Binary(data) => assert_eq!(data.as_ref(), b"echo:hello"),
            other => panic!("expected binary reply, got {other:?}"),
        }
        drop(sessions);
        relay_task.await.unwrap();
    }

    type RelaySide = tokio_tungstenite::WebSocketStream<TcpStream>;
    type HandshakeRequest = tokio_tungstenite::tungstenite::handshake::server::Request;

    /// The relay's end of an upgraded data half and the daemon's end of it.
    async fn bridge_data_pair() -> (RelaySide, ControlSocket) {
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let (tcp, _) = relay.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let (daemon, _) =
            tokio_tungstenite::connect_async(format!("ws://{relay_addr}/tunnel/data/s"))
                .await
                .unwrap();
        (accept.await.unwrap(), daemon)
    }

    fn bridge_open(target: &str) -> Message {
        let open = WsBridgeOpen {
            v: WS_BRIDGE_VERSION,
            target: target.into(),
            authorization: "Bearer device-token".into(),
        };
        Message::Text(serde_json::to_string(&open).unwrap().into())
    }

    async fn next_relay_frame(relay: &mut RelaySide) -> Message {
        tokio::time::timeout(Duration::from_secs(10), relay.next())
            .await
            .expect("timed out waiting for the daemon")
            .expect("data half ended")
            .expect("websocket error")
    }

    async fn next_ready(relay: &mut RelaySide) -> (String, WsBridgeReady) {
        let frame = next_relay_frame(relay).await;
        let text = frame.to_text().unwrap().to_owned();
        let ready = serde_json::from_str(&text).unwrap();
        (text, ready)
    }

    fn spawn_bridge(
        daemon: ControlSocket,
        gateway_addr: String,
    ) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        tokio::spawn(async move { bridge_gateway_websocket(daemon, &gateway_addr).await })
    }

    async fn bridge_result(
        bridge: tokio::task::JoinHandle<anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        tokio::time::timeout(PROXY_DRAIN_TIMEOUT * 4, bridge)
            .await
            .expect("the bridge must end")
            .unwrap()
    }

    #[tokio::test]
    async fn control_upgrade_sends_daemon_capabilities_header() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = oneshot::channel();
        let relay = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let inspect = crate::remote::InspectHandshake(move |request: &HandshakeRequest| {
                let header = |name: &str| {
                    request
                        .headers()
                        .get(name)
                        .map(|value| value.to_str().unwrap().to_owned())
                };
                let _ = seen_tx.send((
                    header(DAEMON_CAPABILITIES_HEADER),
                    header("x-ferryx-machine-id"),
                ));
            });
            tokio_tungstenite::accept_hdr_async(tcp, inspect)
                .await
                .unwrap()
        });
        let client = RelayClient::with_gateway(format!("http://{addr}"), "tok", LOCAL_GATEWAY_ADDR)
            .with_machine_id("machine-1");
        let _control = client.connect_control().await.unwrap();
        let (capabilities, machine_id) = tokio::time::timeout(Duration::from_secs(5), seen_rx)
            .await
            .expect("the relay saw no upgrade")
            .unwrap();
        // The test process must not set FERRYX_RELAY_WS_BRIDGE=0.
        assert_eq!(capabilities.as_deref(), Some(DAEMON_WS_BRIDGE_CAPABILITIES));
        assert_eq!(machine_id.as_deref(), Some("machine-1"));
        drop(relay.await.unwrap());
    }

    #[test]
    fn ws_bridge_kill_switch_omits_header() {
        assert!(!ws_bridge_enabled(Some("0".into())));
        assert!(ws_bridge_enabled(None));
        assert!(ws_bridge_enabled(Some("1".into())));
        let client = RelayClient::with_gateway("https://relay.example", "tok", LOCAL_GATEWAY_ADDR)
            .with_machine_id("machine-1");
        let off = client
            .control_upgrade_request(ws_bridge_enabled(Some("0".into())))
            .unwrap();
        assert!(off.headers().get(DAEMON_CAPABILITIES_HEADER).is_none());
        assert_eq!(off.headers()["x-ferryx-machine-id"], "machine-1");
        let on = client
            .control_upgrade_request(ws_bridge_enabled(None))
            .unwrap();
        assert_eq!(
            on.headers()[DAEMON_CAPABILITIES_HEADER],
            DAEMON_WS_BRIDGE_CAPABILITIES
        );
    }

    /// Runs one control session against a relay fixture that sends `notice`, then proves the
    /// data half is a byte proxy to a raw TCP gateway. Returns the capabilities header the
    /// relay saw on the control upgrade.
    async fn tcp_proxy_round_trip(notice: &'static str) -> Option<String> {
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway.local_addr().unwrap();
        let gateway_task = tokio::spawn(async move {
            let (mut socket, _) = gateway.accept().await.unwrap();
            let mut buf = [0u8; 5];
            socket.read_exact(&mut buf).await.unwrap();
            let mut reply = b"echo:".to_vec();
            reply.extend_from_slice(&buf);
            socket.write_all(&reply).await.unwrap();
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = listener.local_addr().unwrap();
        let (header_tx, header_rx) = oneshot::channel();
        let (data_tx, data_rx) = oneshot::channel();
        let relay_task = tokio::spawn(async move {
            let (control, _) = listener.accept().await.unwrap();
            let inspect = crate::remote::InspectHandshake(move |request: &HandshakeRequest| {
                let _ = header_tx.send(
                    request
                        .headers()
                        .get(DAEMON_CAPABILITIES_HEADER)
                        .map(|value| value.to_str().unwrap().to_owned()),
                );
            });
            let mut control = tokio_tungstenite::accept_hdr_async(control, inspect)
                .await
                .unwrap();
            control.send(Message::Text(notice.into())).await.unwrap();
            let (data, _) = listener.accept().await.unwrap();
            data_tx
                .send(tokio_tungstenite::accept_async(data).await.unwrap())
                .unwrap();
            while let Some(Ok(_)) = control.next().await {}
        });
        let client = RelayClient::with_gateway(
            format!("http://{relay_addr}"),
            "tok",
            gateway_addr.to_string(),
        );
        let client_task = tokio::spawn(async move {
            let _ = client
                .run_control_session(&mut tokio::task::JoinSet::new())
                .await;
        });
        let mut data = tokio::time::timeout(Duration::from_secs(5), data_rx)
            .await
            .expect("no data half opened")
            .unwrap();
        data.send(Message::Binary(b"hello".to_vec().into()))
            .await
            .unwrap();
        match next_relay_frame(&mut data).await {
            Message::Binary(reply) => assert_eq!(reply.as_ref(), b"echo:hello"),
            other => panic!("expected the gateway's raw bytes, got {other:?}"),
        }
        gateway_task.await.unwrap();
        client_task.abort();
        relay_task.abort();
        header_rx.await.unwrap()
    }

    #[tokio::test]
    async fn notice_without_ws_bridge_uses_tcp_proxy() {
        tcp_proxy_round_trip(r#"{"session_id":"sess-1","opaque":false}"#).await;
    }

    #[tokio::test]
    async fn control_upgrade_header_ignored_by_legacy_relay_contract() {
        use crate::remote::relay_server::IncomingSessionNotice;
        // A notice from a relay that predates the field means "no ws bridge".
        let legacy: SessionRequest =
            serde_json::from_str(r#"{"session_id":"s1","opaque":false}"#).unwrap();
        assert!(!legacy.ws_bridge);
        let notice: IncomingSessionNotice = serde_json::from_str(r#"{"session_id":"s1"}"#).unwrap();
        assert!(!notice.opaque && !notice.ws_bridge);
        // A notice without the bridge keeps the exact legacy wire shape.
        assert_eq!(
            serde_json::to_value(&notice).unwrap(),
            serde_json::json!({"session_id": "s1", "opaque": false})
        );
        // A daemon that predates the field still parses a bridged notice.
        #[derive(serde::Deserialize)]
        struct LegacySessionRequest {
            session_id: String,
            #[serde(default)]
            opaque: bool,
        }
        let bridged = serde_json::to_string(&IncomingSessionNotice {
            session_id: "s2".into(),
            opaque: false,
            ws_bridge: true,
        })
        .unwrap();
        let old: LegacySessionRequest = serde_json::from_str(&bridged).unwrap();
        assert_eq!((old.session_id.as_str(), old.opaque), ("s2", false));
        let new: SessionRequest = serde_json::from_str(&bridged).unwrap();
        assert!(new.ws_bridge);
        // The old control flow: a relay that reads neither the header nor the field still gets
        // its byte-proxied session, and the daemon did send the header.
        let header = tcp_proxy_round_trip(r#"{"session_id":"sess-1"}"#).await;
        assert_eq!(header.as_deref(), Some(DAEMON_WS_BRIDGE_CAPABILITIES));
    }

    #[tokio::test]
    async fn ws_bridge_session_forwards_text_binary_and_close_code() {
        use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway.local_addr().unwrap().to_string();
        let (seen_tx, seen_rx) = oneshot::channel();
        let gateway_task = tokio::spawn(async move {
            let (tcp, _) = gateway.accept().await.unwrap();
            let inspect = crate::remote::InspectHandshake(move |request: &HandshakeRequest| {
                let authorization = request.headers()[AUTHORIZATION].to_str().unwrap();
                let _ = seen_tx.send((request.uri().to_string(), authorization.to_owned()));
            });
            let mut socket = tokio_tungstenite::accept_hdr_async(tcp, inspect)
                .await
                .unwrap();
            let first = socket.next().await.unwrap().unwrap();
            assert_eq!(first, Message::Text("from-relay".into()));
            let second = socket.next().await.unwrap().unwrap();
            assert_eq!(second, Message::Binary(vec![1, 2, 3].into()));
            socket
                .send(Message::Text("from-gateway".into()))
                .await
                .unwrap();
            socket
                .send(Message::Binary(vec![9, 8].into()))
                .await
                .unwrap();
            socket
                .close(Some(CloseFrame {
                    code: CloseCode::from(4001),
                    reason: "bye".into(),
                }))
                .await
                .unwrap();
            while let Some(Ok(_)) = socket.next().await {}
        });
        let (mut relay, daemon) = bridge_data_pair().await;
        let bridge = spawn_bridge(daemon, gateway_addr);
        relay
            .send(bridge_open("/api/v1/terminal/t1?cols=80&rows=24"))
            .await
            .unwrap();
        let (text, ready) = next_ready(&mut relay).await;
        assert_eq!(text, r#"{"v":1,"ready":true}"#);
        assert!(ready.ready);
        let (uri, authorization) = seen_rx.await.unwrap();
        assert_eq!(uri, "/api/v1/terminal/t1?cols=80&rows=24");
        assert_eq!(authorization, "Bearer device-token");
        relay
            .send(Message::Text("from-relay".into()))
            .await
            .unwrap();
        relay
            .send(Message::Binary(vec![1, 2, 3].into()))
            .await
            .unwrap();
        assert_eq!(
            next_relay_frame(&mut relay).await,
            Message::Text("from-gateway".into())
        );
        assert_eq!(
            next_relay_frame(&mut relay).await,
            Message::Binary(vec![9, 8].into())
        );
        match next_relay_frame(&mut relay).await {
            Message::Close(Some(frame)) => {
                assert_eq!(frame.code, CloseCode::from(4001));
                assert_eq!(frame.reason.as_str(), "bye");
            }
            other => panic!("expected the gateway's close frame, got {other:?}"),
        }
        while let Some(Ok(_)) = relay.next().await {}
        bridge_result(bridge).await.unwrap();
        gateway_task.await.unwrap();
    }

    #[tokio::test]
    async fn ws_bridge_forwards_4mib_binary_from_gateway() {
        let payload: Vec<u8> = (0..4 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway.local_addr().unwrap().to_string();
        let gateway_task = tokio::spawn(async move {
            let (tcp, _) = gateway.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            socket.send(Message::Binary(payload.into())).await.unwrap();
            socket.close(None).await.unwrap();
            while let Some(Ok(_)) = socket.next().await {}
        });
        let (mut relay, daemon) = bridge_data_pair().await;
        let bridge = spawn_bridge(daemon, gateway_addr);
        relay
            .send(bridge_open("/api/v1/browser/b-1"))
            .await
            .unwrap();
        assert!(next_ready(&mut relay).await.1.ready);
        match next_relay_frame(&mut relay).await {
            Message::Binary(bytes) => {
                assert_eq!(bytes.len(), expected.len());
                assert!(
                    bytes.as_ref() == expected.as_slice(),
                    "payload changed in transit"
                );
            }
            other => panic!("expected one 4 MiB binary message, got {other:?}"),
        }
        while let Some(Ok(_)) = relay.next().await {}
        bridge_result(bridge).await.unwrap();
        gateway_task.await.unwrap();
    }

    #[tokio::test]
    async fn ws_bridge_flushes_a_burst_in_order_without_waiting_for_more() {
        // More messages than one write batch, then the gateway goes quiet with the socket open:
        // the tail of the burst must still reach the relay, in order, before anything else.
        const BURST: u32 = 100;
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway.local_addr().unwrap().to_string();
        let (probe_tx, probe_rx) = oneshot::channel();
        let gateway_task = tokio::spawn(async move {
            let (tcp, _) = gateway.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            for seq in 0..BURST {
                socket
                    .feed(Message::Binary(seq.to_be_bytes().to_vec().into()))
                    .await
                    .unwrap();
            }
            socket.flush().await.unwrap();
            let probe = socket.next().await.unwrap().unwrap();
            let _ = probe_tx.send(probe.clone());
            socket.send(probe).await.unwrap();
            socket.close(None).await.unwrap();
            while let Some(Ok(_)) = socket.next().await {}
        });
        let (mut relay, daemon) = bridge_data_pair().await;
        let bridge = spawn_bridge(daemon, gateway_addr);
        relay
            .send(bridge_open("/api/v1/terminal/t1"))
            .await
            .unwrap();
        assert!(next_ready(&mut relay).await.1.ready);
        for seq in 0..BURST {
            assert_eq!(
                next_relay_frame(&mut relay).await,
                Message::Binary(seq.to_be_bytes().to_vec().into()),
                "message {seq} of the burst"
            );
        }
        relay.send(Message::Text("p 1".into())).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), probe_rx)
                .await
                .expect("the probe never reached the gateway")
                .unwrap(),
            Message::Text("p 1".into())
        );
        assert_eq!(
            next_relay_frame(&mut relay).await,
            Message::Text("p 1".into())
        );
        assert!(matches!(
            next_relay_frame(&mut relay).await,
            Message::Close(_)
        ));
        while let Some(Ok(_)) = relay.next().await {}
        bridge_result(bridge).await.unwrap();
        gateway_task.await.unwrap();
    }

    #[tokio::test]
    async fn ws_bridge_rejects_target_outside_bridge_routes() {
        for allowed in [
            "/api/v1/events",
            "/api/v1/terminal/t-1",
            "/api/v1/terminal/t-1?render=ghostty&cols=80",
            "/api/v1/browser/b.1",
            "/api/v1/workspace/dag?workspaceId=ws-1",
        ] {
            assert!(ws_bridge_target_allowed(allowed), "{allowed}");
        }
        for refused in [
            "/api/v1/devices",
            "/api/v1/capabilities",
            "/api/v1/events?x=1",
            "/api/v1/browser/b?x=1",
            "/api/v1/terminal/",
            "/api/v1/terminal/..",
            "/api/v1/terminal/a/b",
            "/api/v1/terminal/t?",
            "/api/v1/terminal/t?a b",
            "/api/v1/terminal/t?a#b",
            "//evil/api/v1/events",
            "ws://evil/api/v1/events",
            "",
        ] {
            assert!(!ws_bridge_target_allowed(refused), "{refused}");
        }

        // A gateway that must never be dialed: its accept queue is inspected afterwards.
        let gateway = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        gateway.set_nonblocking(true).unwrap();
        let gateway_addr = gateway.local_addr().unwrap().to_string();
        let (mut relay, daemon) = bridge_data_pair().await;
        let bridge = spawn_bridge(daemon, gateway_addr);
        relay.send(bridge_open("/api/v1/devices")).await.unwrap();
        let (text, ready) = next_ready(&mut relay).await;
        assert_eq!(text, r#"{"v":1,"ready":false,"status":403}"#);
        assert_eq!(
            ready,
            WsBridgeReady {
                v: WS_BRIDGE_VERSION,
                ready: false,
                status: Some(403)
            }
        );
        assert!(matches!(
            next_relay_frame(&mut relay).await,
            Message::Close(_)
        ));
        let error = bridge_result(bridge).await.unwrap_err();
        assert!(error.to_string().contains("403"), "{error}");
        let accepted = gateway.accept();
        assert!(
            matches!(&accepted, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "the gateway was dialed: {accepted:?}"
        );
        println!("ws bridge refused /api/v1/devices with 403; no gateway connection was made");
    }

    #[tokio::test]
    async fn ws_bridge_gateway_401_answers_ready_false_401() {
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway.local_addr().unwrap().to_string();
        // The gateway refuses the upgrade the way axum does for a bad device token.
        let gateway_task = tokio::spawn(async move {
            let (mut tcp, _) = gateway.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0u8; 1];
                tcp.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            assert!(
                head.starts_with("GET /api/v1/events HTTP/1.1\r\n"),
                "{head}"
            );
            tcp.write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let (mut relay, daemon) = bridge_data_pair().await;
        let bridge = spawn_bridge(daemon, gateway_addr);
        relay.send(bridge_open("/api/v1/events")).await.unwrap();
        let (text, ready) = next_ready(&mut relay).await;
        assert_eq!(text, r#"{"v":1,"ready":false,"status":401}"#);
        assert!(!ready.ready);
        assert!(matches!(
            next_relay_frame(&mut relay).await,
            Message::Close(_)
        ));
        let error = bridge_result(bridge).await.unwrap_err();
        assert!(error.to_string().contains("401"), "{error}");
        gateway_task.await.unwrap();
    }

    #[tokio::test]
    async fn control_device_key_respects_persisted_device_key_omitted() {
        fn fixed_key(_: &str) -> Option<String> {
            Some("c".repeat(64))
        }

        let client = RelayClient::new("https://relay.example.com", "");
        let normal = crate::account::enroll_client::AccountEnrollmentRecord {
            account_id: "acct-1".into(),
            machine_record_id: "rec-1".into(),
            account_origin: "https://account.example.com".into(),
            relay_origin: "https://relay.example.com".into(),
            enrollment_epoch: "1".into(),
            enrolled_at: 1,
            device_key_omitted: false,
        };
        assert_eq!(
            client
                .control_device_key_for_record(&normal, fixed_key)
                .await
                .as_deref(),
            Some("c".repeat(64).as_str()),
            "a normal enrollment computes its device key for control-channel backfill"
        );

        let omitted = crate::account::enroll_client::AccountEnrollmentRecord {
            device_key_omitted: true,
            ..normal
        };
        assert_eq!(
            client
                .control_device_key_for_record(&omitted, fixed_key)
                .await,
            None,
            "a persisted device_key_omitted opt-out must suppress control-channel backfill"
        );
    }

    #[tokio::test]
    async fn wait_until_local_ip_stale_handles_dual_stack_ipv6_rotation_and_ip_flaps() {
        let old_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 20));
        let new_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(172, 20, 10, 5));
        let v6_a = std::net::IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));
        let v6_b = std::net::IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2));

        // 1. Dual-stack / IPv6 privacy rotation with no control-channel IP switch:
        //    control holds `v6_a` while the new data socket binds `v6_b` or IPv4 `old_ip`.
        //    Must NOT evict the healthy newly dialed data channel.
        let (tx_dual, _) = watch::channel::<ActiveLocalIp>((0, Some(v6_a)));
        let rx_dual = tx_dual.subscribe();
        let dual_epoch = rx_dual.borrow().0;
        let mut dual_stale = Box::pin(wait_until_local_ip_stale(
            Some(v6_b),
            Some((dual_epoch, rx_dual)),
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut dual_stale)
                .await
                .is_err(),
            "IPv6 privacy rotation on a healthy unchanged control channel must not evict"
        );

        // 2. Same-IP reconnect stays pending; genuine IP switch wakes immediately.
        let (tx, _) = watch::channel::<ActiveLocalIp>((0, Some(old_ip)));
        let rx = tx.subscribe();
        let epoch = rx.borrow().0;
        let mut stale = Box::pin(wait_until_local_ip_stale(Some(old_ip), Some((epoch, rx))));
        tx.send((0, Some(old_ip))).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut stale)
                .await
                .is_err(),
            "same local IP must not cut live data channels"
        );
        tx.send((1, Some(new_ip))).unwrap();
        let observed = tokio::time::timeout(Duration::from_millis(200), &mut stale)
            .await
            .expect("local IP change must trigger stale data channel cancellation");
        assert_eq!(observed, new_ip);

        // 3. A -> B -> A IP flap while a session is mid-dial (before wait_until_local_ip_stale
        //    is polled) must still evict because the switch epoch jumped by >= 2.
        let (tx_flap, _) = watch::channel::<ActiveLocalIp>((0, Some(old_ip)));
        let rx_flap = tx_flap.subscribe();
        let spawn_epoch = rx_flap.borrow().0;
        tx_flap.send((1, Some(new_ip))).unwrap();
        tx_flap.send((2, Some(old_ip))).unwrap();
        let flapped = tokio::time::timeout(
            Duration::from_millis(200),
            wait_until_local_ip_stale(Some(old_ip), Some((spawn_epoch, rx_flap))),
        )
        .await
        .expect("A -> B -> A flap must evict stale pre-flap socket");
        assert_eq!(flapped, old_ip);
    }

    #[tokio::test]
    async fn proxy_ws_to_tcp_exits_when_silent_peer_misses_liveness_timeout() {
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway.local_addr().unwrap();

        let _gw = tokio::spawn(async move {
            let (_tcp, _) = gateway.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let _silent_peer = tokio::spawn(async move {
            let (tcp, _) = relay.accept().await.unwrap();
            // Accept WS upgrade, then stop reading/answering (simulates half-open peer).
            let _ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            std::future::pending::<()>().await;
        });

        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{relay_addr}/tunnel/data/s"))
            .await
            .unwrap();
        let tcp = TcpStream::connect(gateway_addr).await.unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            proxy_ws_to_tcp_with_liveness(
                ws,
                tcp,
                Duration::from_millis(40),
                Duration::from_millis(120),
            ),
        )
        .await
        .expect("silent non-mux proxy must terminate after idle timeout")
        .unwrap();
    }
}
