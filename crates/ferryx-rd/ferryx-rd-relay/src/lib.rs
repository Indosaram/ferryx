use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Path, State,
    },
    http::HeaderMap,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use dashmap::DashMap;
use ferryx_rd_proto::{
    decode_relay_frame_ref, relay_host_id_ok, relay_register_token_matches, relay_token_matches,
    RelayControl, RELAY_CHANNEL_UDP, RELAY_FRAME_HEADER_LEN, RELAY_MAX_PAYLOAD_LEN,
    RELAY_MAX_SESSIONS_PER_HOST,
};
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use thiserror::Error;
use tokio::{
    sync::{mpsc, oneshot, Notify},
    task::JoinHandle,
};
use uuid::Uuid;

const DEFAULT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_IDLE: Duration = Duration::from_secs(60);
const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(30);
const DEFAULT_SESSION_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_CONNECTS_PER_MINUTE: u32 = 100;
/// Window of the per-address attempt limit.
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// Bound on queued control and TCP-channel messages per socket. A peer that falls
/// this far behind is closed instead of being buffered without limit.
const CONTROL_QUEUE_DEPTH: usize = 256;
/// Slots of a control lane that client data never takes, so relay-originated control
/// (incoming, session-closed, heartbeat, pong) still fits while clients upload at full speed.
const CONTROL_RESERVE: usize = 32;
/// How long an ordered frame from a client may wait for room in its host's lane. Past it only
/// that client's session ends; the host and its other sessions keep going.
const CLIENT_FRAME_WAIT: Duration = Duration::from_secs(10);
/// Bound on queued UDP-channel frames per socket; a full queue drops the newest
/// datagram, exactly like a congested UDP path would.
const MEDIA_QUEUE_DEPTH: usize = 256;
/// Messages fed to a socket before one flush, so a backlog cannot delay the flush unboundedly.
const WRITE_BATCH: usize = 64;
/// How long a closing socket's writer may keep draining queued messages.
const WRITER_CLOSE_GRACE: Duration = Duration::from_secs(2);
/// Upper bound on the coarse periodic idle-timeout sweep, replacing per-packet timer churn.
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// Set by the Fly proxy to the real client address; behind it the TCP peer is the proxy.
const FLY_CLIENT_IP: &str = "fly-client-ip";

fn idle_check_period(idle: Duration) -> Duration {
    IDLE_CHECK_INTERVAL.min((idle / 2).max(Duration::from_millis(10)))
}

#[derive(Debug, Error)]
pub enum RelayError {
    #[error("RELAY_AUTH_SECRET is missing or empty")]
    MissingSecret,
}

#[derive(Clone)]
pub struct RelayConfig {
    pub auth_secret: Vec<u8>,
    pub max_sessions_per_host: usize,
    pub max_payload_len: usize,
    pub idle_timeout: Duration,
    pub heartbeat: Duration,
    pub max_session_duration: Duration,
    pub connects_per_minute: u32,
    pub accept_timeout: Duration,
    /// How long a new socket may take to send its register/connect message.
    pub auth_timeout: Duration,
    /// Rate-limit by the `Fly-Client-IP` header. Only safe behind the Fly proxy,
    /// which sets it; anywhere else a client could pick its own address.
    pub trust_fly_client_ip: bool,
}

impl RelayConfig {
    pub fn from_secret(secret: Vec<u8>) -> Self {
        Self {
            auth_secret: secret,
            max_sessions_per_host: RELAY_MAX_SESSIONS_PER_HOST,
            max_payload_len: RELAY_MAX_PAYLOAD_LEN,
            idle_timeout: DEFAULT_IDLE,
            heartbeat: DEFAULT_HEARTBEAT,
            max_session_duration: DEFAULT_SESSION_LIMIT,
            connects_per_minute: DEFAULT_CONNECTS_PER_MINUTE,
            accept_timeout: DEFAULT_ACCEPT_TIMEOUT,
            auth_timeout: DEFAULT_AUTH_TIMEOUT,
            trust_fly_client_ip: false,
        }
    }
}

pub fn config_from_secret(secret: Option<&str>) -> Result<RelayConfig, RelayError> {
    match secret {
        Some(value) if !value.is_empty() => Ok(RelayConfig::from_secret(value.as_bytes().to_vec())),
        _ => Err(RelayError::MissingSecret),
    }
}

pub fn config_from_env() -> Result<RelayConfig, RelayError> {
    let mut config = config_from_secret(std::env::var("RELAY_AUTH_SECRET").ok().as_deref())?;
    // Fly sets FLY_APP_NAME on its machines, whose only ingress is its proxy.
    config.trust_fly_client_ip = std::env::var_os("FLY_APP_NAME").is_some();
    Ok(config)
}

#[derive(Clone)]
struct AppState {
    inner: Arc<StateInner>,
}

struct HostEntry {
    lane: Lane,
    sessions: HashSet<Uuid>,
}

struct StateInner {
    config: RelayConfig,
    hosts: DashMap<String, HostEntry>,
    sessions: DashMap<Uuid, Session>,
    rates: DashMap<IpAddr, Vec<Instant>>,
    rates_pruned: Mutex<Instant>,
}

/// Outbound queues of one websocket. Text/control messages and TCP-channel frames
/// share an ordered lane that never drops: when it fills, the socket is closed.
/// UDP-channel frames go through their own lane and are dropped when it is full.
/// Either way a slow peer can neither grow relay memory without limit nor stall
/// the reader that feeds it.
#[derive(Clone)]
struct Lane {
    control: mpsc::Sender<Message>,
    media: mpsc::Sender<Message>,
    /// Asks the socket's read loop to end: its control lane overflowed, or (for a
    /// host) a newer registration replaced it.
    closer: Arc<Notify>,
    /// Woken by the writer after it takes a batch off the lanes, so a client frame
    /// waiting for room can retry.
    drained: Arc<Notify>,
}

struct LaneReceivers {
    control: mpsc::Receiver<Message>,
    media: mpsc::Receiver<Message>,
    drained: Arc<Notify>,
}

/// Outcome of queueing a client frame toward its host.
#[derive(Debug, PartialEq, Eq)]
enum Queued {
    Sent,
    /// The host socket is gone.
    Gone,
    /// The host lane stayed full for the whole wait.
    Stalled,
}

impl Lane {
    fn new() -> (Self, LaneReceivers) {
        let (control, control_rx) = mpsc::channel(CONTROL_QUEUE_DEPTH);
        let (media, media_rx) = mpsc::channel(MEDIA_QUEUE_DEPTH);
        let drained = Arc::new(Notify::new());
        (
            Self {
                control,
                media,
                closer: Arc::new(Notify::new()),
                drained: Arc::clone(&drained),
            },
            LaneReceivers {
                control: control_rx,
                media: media_rx,
                drained,
            },
        )
    }

    /// Queues an ordered message; returns false when the socket is gone or its
    /// lane is full, in which case the socket is told to close.
    fn send_control(&self, message: Message) -> bool {
        match self.control.try_send(message) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.close();
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Queues a relay frame; returns false only when the socket is gone or closing.
    fn send_frame(&self, channel: u8, message: Message) -> bool {
        if channel != RELAY_CHANNEL_UDP {
            return self.send_control(message);
        }
        match self.media.try_send(message) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Queues a frame a client sent toward its host. Closing the host socket on a full lane
    /// would end every session on it, so an ordered frame instead waits for the writer to
    /// drain, leaving `CONTROL_RESERVE` slots for relay-originated control, which cannot wait.
    /// It gives up after `wait`, and the caller then ends only its own session. UDP frames
    /// are still dropped when their lane is full.
    async fn send_client_frame(&self, channel: u8, message: Message, wait: Duration) -> Queued {
        if channel == RELAY_CHANNEL_UDP {
            return if self.send_frame(channel, message) {
                Queued::Sent
            } else {
                Queued::Gone
            };
        }
        let room = async move {
            let mut message = message;
            loop {
                // Registered before the capacity check, so a drain in between still wakes us.
                let drained = self.drained.notified();
                tokio::pin!(drained);
                drained.as_mut().enable();
                if self.control.is_closed() {
                    return Queued::Gone;
                }
                if self.control.capacity() > CONTROL_RESERVE {
                    match self.control.try_send(message) {
                        Ok(()) => return Queued::Sent,
                        Err(mpsc::error::TrySendError::Closed(_)) => return Queued::Gone,
                        // Another sender took the room between the check and the send.
                        Err(mpsc::error::TrySendError::Full(back)) => message = back,
                    }
                }
                drained.await;
            }
        };
        tokio::time::timeout(wait, room)
            .await
            .unwrap_or(Queued::Stalled)
    }

    /// Stores a wake-up even when the read loop is not waiting at this instant.
    fn close(&self) {
        self.closer.notify_one();
    }

    fn same_channel(&self, other: &Lane) -> bool {
        self.control.same_channel(&other.control)
    }
}

/// Drains a socket's lanes, control first, feeding each available message and
/// flushing once per batch. Ends when the control lane closes or the sink fails.
fn spawn_writer(mut sink: SplitSink<WebSocket, Message>, mut rx: LaneReceivers) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let first = tokio::select! {
                biased;
                message = rx.control.recv() => match message {
                    Some(message) => message,
                    None => break,
                },
                Some(message) = rx.media.recv() => message,
            };
            if sink.feed(first).await.is_err() {
                break;
            }
            for _ in 1..WRITE_BATCH {
                let next = match rx.control.try_recv() {
                    Ok(message) => message,
                    Err(_) => match rx.media.try_recv() {
                        Ok(message) => message,
                        Err(_) => break,
                    },
                };
                if sink.feed(next).await.is_err() {
                    return;
                }
            }
            rx.drained.notify_waiters();
            if sink.flush().await.is_err() {
                break;
            }
        }
    })
}

/// Lets a writer deliver what is already queued (e.g. a final error), then stops it.
async fn finish_writer(mut writer: JoinHandle<()>) {
    if !writer.is_finished() {
        let _ = tokio::time::timeout(WRITER_CLOSE_GRACE, &mut writer).await;
    }
    writer.abort();
}

/// Outcome the host reports for a pending session: accepted, or refused with a reason.
type AcceptResult = Result<(), String>;

struct Session {
    host_id: String,
    client_tx: Lane,
    accept_tx: Mutex<Option<oneshot::Sender<AcceptResult>>>,
    created: Instant,
}

impl AppState {
    fn new(config: RelayConfig) -> Self {
        Self {
            inner: Arc::new(StateInner {
                config,
                hosts: DashMap::new(),
                sessions: DashMap::new(),
                rates: DashMap::new(),
                rates_pruned: Mutex::new(Instant::now()),
            }),
        }
    }

    /// Per-address limit shared by host registrations and client connects.
    fn allow_attempt(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        self.prune_rates(now);
        let mut hits = self.inner.rates.entry(ip).or_default();
        hits.retain(|stamp| now.saturating_duration_since(*stamp) < RATE_WINDOW);
        if hits.len() as u32 >= self.inner.config.connects_per_minute {
            return false;
        }
        hits.push(now);
        true
    }

    /// Forgets addresses with no attempt inside the window, at most once per
    /// window, so the map only holds recently active addresses.
    fn prune_rates(&self, now: Instant) {
        {
            let mut pruned = self
                .inner
                .rates_pruned
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if now.saturating_duration_since(*pruned) < RATE_WINDOW {
                return;
            }
            *pruned = now;
        }
        self.inner.rates.retain(|_, hits| {
            hits.retain(|stamp| now.saturating_duration_since(*stamp) < RATE_WINDOW);
            !hits.is_empty()
        });
    }

    /// Removes only the session IDs owned by `host_id` in O(k_host) instead of scanning all shards.
    fn drop_session_ids(&self, session_ids: HashSet<Uuid>) {
        for id in session_ids {
            self.inner.sessions.remove(&id);
        }
    }

    /// Removes `session_id` from the host's secondary index if `host_tx` is still live.
    fn untrack_host_session(&self, host_id: &str, host_tx: &Lane, session_id: Uuid) {
        if let Some(mut host) = self.inner.hosts.get_mut(host_id) {
            if host.lane.same_channel(host_tx) {
                host.sessions.remove(&session_id);
            }
        }
    }

    /// Installs `lane` as the host's registration and closes the socket it replaces.
    fn replace_host(&self, host_id: &str, lane: Lane) {
        let replaced = self.inner.hosts.insert(
            host_id.to_owned(),
            HostEntry {
                lane,
                sessions: HashSet::new(),
            },
        );
        if let Some(replaced) = replaced {
            self.drop_session_ids(replaced.sessions);
            replaced.lane.close();
        }
    }

    /// Unregisters the host only while `lane` is still its registration, so a
    /// replaced socket that exits late cannot drop the registration replacing it.
    fn release_host(&self, host_id: &str, lane: &Lane) {
        let removed = self
            .inner
            .hosts
            .remove_if(host_id, |_, live| live.lane.same_channel(lane));
        if let Some((_, entry)) = removed {
            self.drop_session_ids(entry.sessions);
        }
    }

    /// Counts and inserts while holding the host entry, so concurrent connects
    /// cannot exceed the per-host limit. Returns the host's lane, or the error to
    /// send the client.
    fn open_session(
        &self,
        host_id: &str,
        session_id: Uuid,
        session: Session,
    ) -> Result<Lane, Message> {
        let Some(mut host) = self.inner.hosts.get_mut(host_id) else {
            return Err(error_message("not_found", "host is not registered"));
        };
        if host.sessions.len() >= self.inner.config.max_sessions_per_host {
            return Err(error_message("session_limit", "too many sessions"));
        }
        host.sessions.insert(session_id);
        self.inner.sessions.insert(session_id, session);
        Ok(host.lane.clone())
    }

    /// Forgets a session the host was told about and, if it was still live, tells
    /// the host to drop its side too. Whoever removes the entry tells the host.
    fn end_session(&self, session_id: Uuid, host_id: &str, host_tx: &Lane, reason: &str) {
        if self.inner.sessions.remove(&session_id).is_none() {
            return;
        }
        self.untrack_host_session(host_id, host_tx, session_id);
        if let Ok(message) = text_message(&RelayControl::SessionClosed {
            session_id: session_id.to_string(),
            reason: reason.to_owned(),
        }) {
            let _ = host_tx.send_control(message);
        }
    }
}

pub fn router(config: RelayConfig) -> Router {
    let state = AppState::new(config);
    Router::new()
        .route("/health", get(health))
        .route("/register", get(register))
        .route("/connect/{host_id}", get(connect_route))
        .with_state(state)
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok" }))
}

fn client_ip(state: &AppState, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    if state.inner.config.trust_fly_client_ip {
        let forwarded = headers
            .get(FLY_CLIENT_IP)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<IpAddr>().ok());
        if let Some(ip) = forwarded {
            return ip;
        }
    }
    peer.ip()
}

async fn register(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let ip = client_ip(&state, &headers, peer);
    ws.max_message_size(state.inner.config.max_payload_len + RELAY_FRAME_HEADER_LEN + 64)
        .on_upgrade(move |socket| host_socket(socket, state, ip))
}

async fn connect_route(
    ws: WebSocketUpgrade,
    Path(host_id): Path<String>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let ip = client_ip(&state, &headers, peer);
    let limit = state.inner.config.max_payload_len + RELAY_FRAME_HEADER_LEN + 64;
    ws.max_message_size(limit)
        .on_upgrade(move |socket| client_socket(socket, state, host_id, ip))
}

fn text_message(control: &RelayControl) -> Result<Message, serde_json::Error> {
    Ok(Message::Text(serde_json::to_string(control)?.into()))
}

fn error_message(code: &str, message: &str) -> Message {
    let control = RelayControl::Error {
        code: code.to_owned(),
        message: message.to_owned(),
    };
    text_message(&control).unwrap_or(Message::Close(None))
}

/// The first, unauthenticated message of a socket, bounded so a silent peer
/// cannot hold a connection open before it has proven anything.
async fn first_text(socket: &mut WebSocket, auth_timeout: Duration) -> Option<String> {
    match tokio::time::timeout(auth_timeout, socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) => Some(text.to_string()),
        _ => None,
    }
}

/// The registration token, or the connect token that hosts built before role-separated
/// tokens still present on `/register`.
// COMPAT: remove the `relay_token_matches` arm one release after role-separated
// registration tokens shipped; until then a connect token can still register its host.
fn register_token_accepted(secret: &[u8], host_id: &str, token: &str) -> bool {
    relay_register_token_matches(secret, host_id, token)
        || relay_token_matches(secret, host_id, token)
}

async fn host_socket(mut socket: WebSocket, state: AppState, ip: IpAddr) {
    if !state.allow_attempt(ip) {
        let _ = socket
            .send(error_message("rate_limited", "too many attempts"))
            .await;
        return;
    }
    let Some(first) = first_text(&mut socket, state.inner.config.auth_timeout).await else {
        let _ = socket
            .send(error_message("unauthorized", "expected register"))
            .await;
        return;
    };
    let Ok(RelayControl::Register { host_id, token }) = serde_json::from_str(&first) else {
        let _ = socket
            .send(error_message("unauthorized", "expected register"))
            .await;
        return;
    };
    if !relay_host_id_ok(&host_id)
        || !register_token_accepted(&state.inner.config.auth_secret, &host_id, &token)
    {
        let _ = socket
            .send(error_message("unauthorized", "invalid token"))
            .await;
        return;
    }
    let registered = match text_message(&RelayControl::Registered {
        host_id: host_id.clone(),
    }) {
        Ok(message) => message,
        Err(_) => return,
    };
    if socket.send(registered).await.is_err() {
        return;
    }

    let (tx, rx) = Lane::new();
    state.replace_host(&host_id, tx.clone());
    tracing::info!(%host_id, "relay: host registered");
    let (sink, mut stream) = socket.split();
    let writer = spawn_writer(sink, rx);

    let idle = state.inner.config.idle_timeout;
    let mut last = tokio::time::Instant::now();
    let mut ping = tokio::time::interval(state.inner.config.heartbeat);
    ping.tick().await;
    let mut idle_check = tokio::time::interval(idle_check_period(idle));
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    idle_check.tick().await;
    loop {
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last = tokio::time::Instant::now();
                        handle_host_text(&state, &host_id, text.as_str(), &tx);
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        last = tokio::time::Instant::now();
                        if !forward_from_host(&state, &host_id, bytes, &tx) {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last = tokio::time::Instant::now();
                        let _ = tx.send_control(Message::Pong(payload));
                    }
                    Some(Ok(Message::Pong(_))) => last = tokio::time::Instant::now(),
                    _ => break,
                }
            }
            _ = ping.tick() => {
                if let Ok(message) = text_message(&RelayControl::Ping) {
                    let _ = tx.send_control(message);
                }
            }
            _ = tx.closer.notified() => {
                tracing::info!(%host_id, "relay: host socket replaced or too slow");
                break;
            }
            _ = idle_check.tick() => {
                if last.elapsed() >= idle {
                    break;
                }
            }
        }
    }
    state.release_host(&host_id, &tx);
    drop(tx);
    finish_writer(writer).await;
}

fn handle_host_text(state: &AppState, host_id: &str, text: &str, tx: &Lane) {
    let Ok(control) = serde_json::from_str::<RelayControl>(text) else {
        return;
    };
    match control {
        RelayControl::Pong | RelayControl::Ping => {}
        RelayControl::Accept { session_id } => {
            let Ok(session_uuid) = Uuid::parse_str(&session_id) else {
                return;
            };
            let sender = {
                let Some(session) = state.inner.sessions.get(&session_uuid) else {
                    return;
                };
                if session.host_id != host_id {
                    return;
                }
                session
                    .accept_tx
                    .lock()
                    .ok()
                    .and_then(|mut guard| guard.take())
            };
            if let Some(sender) = sender {
                let _ = sender.send(Ok(()));
            }
        }
        RelayControl::SessionClosed { session_id, reason } => {
            let Ok(session_uuid) = Uuid::parse_str(&session_id) else {
                return;
            };
            // Removing the entry ends an established client's writer; a pending
            // connect learns the host's reason instead of waiting out the timeout.
            let Some((_, session)) = state
                .inner
                .sessions
                .remove_if(&session_uuid, |_, session| session.host_id == host_id)
            else {
                return;
            };
            state.untrack_host_session(host_id, tx, session_uuid);
            tracing::info!(%host_id, %session_id, %reason, "relay: host closed session");
            if let Ok(Some(sender)) = session.accept_tx.into_inner() {
                let _ = sender.send(Err(reason));
            }
        }
        _ => {
            let _ = tx.send_control(error_message("bad_frame", "unexpected host control"));
        }
    }
}

fn forward_from_host(state: &AppState, host_id: &str, bytes: Bytes, host_tx: &Lane) -> bool {
    let (session_bytes, channel, payload_len) = match decode_relay_frame_ref(&bytes) {
        Ok(frame) => (frame.session_id, frame.channel, frame.payload.len()),
        Err(_) => {
            let _ = host_tx.send_control(error_message("bad_frame", "invalid frame"));
            return false;
        }
    };
    if payload_len > state.inner.config.max_payload_len {
        let _ = host_tx.send_control(error_message("bad_frame", "payload too large"));
        return false;
    }
    let id = Uuid::from_bytes(session_bytes);
    let client_tx = {
        let Some(session) = state.inner.sessions.get(&id) else {
            return true;
        };
        if session.host_id != host_id {
            return true;
        }
        if Instant::now().saturating_duration_since(session.created)
            > state.inner.config.max_session_duration
        {
            drop(session);
            state.end_session(id, host_id, host_tx, "session expired");
            return true;
        }
        session.client_tx.clone()
    };
    tracing::debug!(host_id, %id, len = bytes.len(), "relay: host uplink bytes");
    let _ = client_tx.send_frame(channel, Message::Binary(bytes));
    true
}

async fn client_socket(mut socket: WebSocket, state: AppState, host_id: String, ip: IpAddr) {
    if !state.allow_attempt(ip) {
        let _ = socket
            .send(error_message("rate_limited", "too many attempts"))
            .await;
        return;
    }
    // Authenticate before anything about the host is revealed: an unknown host and
    // a wrong token get the same answer.
    let Some(first) = first_text(&mut socket, state.inner.config.auth_timeout).await else {
        let _ = socket
            .send(error_message("unauthorized", "expected connect"))
            .await;
        return;
    };
    let Ok(RelayControl::Connect {
        host_id: claimed,
        token,
    }) = serde_json::from_str(&first)
    else {
        let _ = socket
            .send(error_message("unauthorized", "expected connect"))
            .await;
        return;
    };
    if claimed != host_id
        || !relay_host_id_ok(&host_id)
        || !relay_token_matches(&state.inner.config.auth_secret, &host_id, &token)
    {
        let _ = socket
            .send(error_message("unauthorized", "invalid token"))
            .await;
        return;
    }
    let session_uuid = Uuid::new_v4();
    let session_id = session_uuid.to_string();
    let Ok(incoming) = text_message(&RelayControl::Incoming {
        session_id: session_id.clone(),
    }) else {
        return;
    };
    let (accept_tx, accept_rx) = oneshot::channel();
    let (client_tx, client_rx) = Lane::new();
    // The session entry owns the only strong senders: when the session is removed
    // (host gone or this loop exits) the writer drains what is queued and ends.
    let control = client_tx.control.downgrade();
    let closer = Arc::clone(&client_tx.closer);
    let session = Session {
        host_id: host_id.clone(),
        client_tx,
        accept_tx: Mutex::new(Some(accept_tx)),
        created: Instant::now(),
    };
    let host_tx = match state.open_session(&host_id, session_uuid, session) {
        Ok(host_tx) => host_tx,
        Err(error) => {
            let _ = socket.send(error).await;
            return;
        }
    };
    if !host_tx.send_control(incoming) {
        state.inner.sessions.remove(&session_uuid);
        state.untrack_host_session(&host_id, &host_tx, session_uuid);
        let _ = socket
            .send(error_message("not_found", "host is not registered"))
            .await;
        return;
    }
    tracing::info!(%host_id, %session_id, "relay: incoming sent to host");
    match tokio::time::timeout(state.inner.config.accept_timeout, accept_rx).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(reason))) => {
            // The host refused and the entry is already gone.
            let _ = socket.send(error_message("host_rejected", &reason)).await;
            return;
        }
        Ok(Err(_)) | Err(_) => {
            state.end_session(session_uuid, &host_id, &host_tx, "host did not accept");
            let _ = socket
                .send(error_message("not_found", "host did not accept"))
                .await;
            return;
        }
    }
    let connected = match text_message(&RelayControl::Connected) {
        Ok(message) => message,
        Err(_) => {
            state.end_session(session_uuid, &host_id, &host_tx, "relay failed");
            return;
        }
    };
    tracing::info!(%host_id, %session_id, "relay: session connected");
    if socket.send(connected).await.is_err() {
        state.end_session(session_uuid, &host_id, &host_tx, "client disconnected");
        return;
    }

    let (sink, mut stream) = socket.split();
    let mut writer = spawn_writer(sink, client_rx);
    let session_bytes = *session_uuid.as_bytes();
    let max_payload = state.inner.config.max_payload_len;
    let idle = state.inner.config.idle_timeout;
    let mut last = tokio::time::Instant::now();
    let mut idle_check = tokio::time::interval(idle_check_period(idle));
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    idle_check.tick().await;
    loop {
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        last = tokio::time::Instant::now();
                        tracing::debug!(%session_id, len = bytes.len(), "relay: client bytes");
                        let forwarded = forward_from_client(
                            &state,
                            &host_id,
                            session_uuid,
                            &session_bytes,
                            bytes,
                            max_payload,
                            &host_tx,
                        )
                        .await;
                        if let Err(error) = forwarded {
                            let (code, message) = match error {
                                ClientFrameError::Invalid => ("bad_frame", "invalid frame"),
                                ClientFrameError::HostBusy => {
                                    ("host_busy", "host is not reading this session")
                                }
                            };
                            tracing::warn!(%session_id, code, "relay: closing client ws");
                            if let Some(control) = control.upgrade() {
                                let _ = control.try_send(error_message(code, message));
                            }
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Some(control) = control.upgrade() {
                            let _ = control.try_send(Message::Pong(payload));
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) => {}
                    _ => break,
                }
            }
            _ = &mut writer => {
                tracing::warn!(%session_id, "relay: client writer ended");
                break;
            }
            _ = closer.notified() => {
                tracing::warn!(%session_id, "relay: client too slow, closing");
                break;
            }
            _ = idle_check.tick() => {
                if last.elapsed() >= idle {
                    tracing::warn!(%session_id, "relay: client ws idle timeout");
                    break;
                }
            }
        }
    }
    tracing::info!(%session_id, "relay: client ws loop exited");
    state.end_session(session_uuid, &host_id, &host_tx, "client disconnected");
    finish_writer(writer).await;
}

/// Why a client frame was not forwarded.
enum ClientFrameError {
    /// Malformed, for another session, or the host is gone.
    Invalid,
    /// The host lane stayed full for `CLIENT_FRAME_WAIT`.
    HostBusy,
}

async fn forward_from_client(
    state: &AppState,
    host_id: &str,
    session_uuid: Uuid,
    session_bytes: &[u8; 16],
    bytes: Bytes,
    max_payload: usize,
    host_tx: &Lane,
) -> Result<(), ClientFrameError> {
    let (frame_session_id, channel, payload_len) = match decode_relay_frame_ref(&bytes) {
        Ok(frame) => (frame.session_id, frame.channel, frame.payload.len()),
        Err(_) => return Err(ClientFrameError::Invalid),
    };
    if payload_len > max_payload {
        return Err(ClientFrameError::Invalid);
    }
    let bytes = if frame_session_id == [0_u8; 16] {
        // Rewrite the 16-byte session header in-place when uniquely owned.
        match bytes.try_into_mut() {
            Ok(mut buf) => {
                buf[..16].copy_from_slice(session_bytes);
                buf.freeze()
            }
            Err(shared) => {
                let mut owned = shared.to_vec();
                owned[..16].copy_from_slice(session_bytes);
                Bytes::from(owned)
            }
        }
    } else if frame_session_id != *session_bytes {
        return Err(ClientFrameError::Invalid);
    } else {
        bytes
    };
    if !state.inner.sessions.contains_key(&session_uuid) {
        return Err(ClientFrameError::Invalid);
    }
    let Some(live_host) = state.inner.hosts.get(host_id) else {
        return Err(ClientFrameError::Invalid);
    };
    if !live_host.lane.same_channel(host_tx) {
        return Err(ClientFrameError::Invalid);
    }
    drop(live_host);
    let message = Message::Binary(bytes);
    match host_tx
        .send_client_frame(channel, message, CLIENT_FRAME_WAIT)
        .await
    {
        Queued::Sent => Ok(()),
        Queued::Gone => Err(ClientFrameError::Invalid),
        Queued::Stalled => Err(ClientFrameError::HostBusy),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
    use ferryx_rd_proto::{
        decode_relay_frame, encode_relay_frame, relay_register_token, relay_token, RelayControl,
        RELAY_CHANNEL_TCP, RELAY_CHANNEL_UDP, RELAY_MAX_PAYLOAD_LEN,
    };
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{
        connect_async, tungstenite::Message as WsMessage, MaybeTlsStream, WebSocketStream,
    };
    use uuid::Uuid;

    use super::*;

    fn test_config() -> RelayConfig {
        RelayConfig::from_secret(b"test-secret".to_vec())
    }

    async fn spawn_server(config: RelayConfig) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app: IntoMakeServiceWithConnectInfo<Router, SocketAddr> =
            router(config).into_make_service_with_connect_info();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    async fn connect(
        addr: SocketAddr,
        path: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let (stream, _) = connect_async(format!("ws://{addr}{path}"))
            .await
            .expect("connect");
        stream
    }

    async fn next_text<S>(stream: &mut S) -> String
    where
        S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
            + SinkExt<WsMessage>
            + Unpin,
    {
        loop {
            match stream.next().await.expect("frame").expect("ws") {
                WsMessage::Text(text) => return text.to_string(),
                WsMessage::Ping(payload) => {
                    if stream.send(WsMessage::Pong(payload)).await.is_err() {
                        panic!("pong");
                    }
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    fn frame(session: Uuid, channel: u8, payload: &[u8]) -> Vec<u8> {
        encode_relay_frame(session.as_bytes(), channel, payload).expect("frame")
    }

    #[tokio::test]
    async fn bridge_forwards_tcp_and_udp_both_directions() {
        let addr = spawn_server(test_config()).await;
        let token = relay_token(b"test-secret", "host-1");
        let mut host = connect(addr, "/register").await;
        host.send(WsMessage::Text(
            serde_json::to_string(&RelayControl::Register {
                host_id: "host-1".into(),
                token: relay_register_token(b"test-secret", "host-1"),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
        let registered: RelayControl = serde_json::from_str(&next_text(&mut host).await).unwrap();
        assert!(matches!(registered, RelayControl::Registered { .. }));

        let mut client = connect(addr, "/connect/host-1").await;
        client
            .send(WsMessage::Text(
                serde_json::to_string(&RelayControl::Connect {
                    host_id: "host-1".into(),
                    token,
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        let incoming: RelayControl = serde_json::from_str(&next_text(&mut host).await).unwrap();
        let RelayControl::Incoming { session_id } = incoming else {
            panic!("expected incoming");
        };
        let session = Uuid::parse_str(&session_id).unwrap();
        host.send(WsMessage::Text(
            serde_json::to_string(&RelayControl::Accept {
                session_id: session_id.clone(),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
        let connected: RelayControl = serde_json::from_str(&next_text(&mut client).await).unwrap();
        assert!(matches!(connected, RelayControl::Connected));

        let tcp = b"tcp-from-client";
        let udp = b"udp-from-client";
        client
            .send(WsMessage::Binary(
                frame(session, RELAY_CHANNEL_TCP, tcp).into(),
            ))
            .await
            .unwrap();
        client
            .send(WsMessage::Binary(
                frame(session, RELAY_CHANNEL_UDP, udp).into(),
            ))
            .await
            .unwrap();
        let got_tcp = next_binary(&mut host).await;
        let got_udp = next_binary(&mut host).await;
        assert_eq!(decode_relay_frame(&got_tcp).unwrap().payload, tcp);
        assert_eq!(decode_relay_frame(&got_udp).unwrap().payload, udp);

        let back_tcp = b"tcp-from-host";
        let back_udp = b"udp-from-host";
        host.send(WsMessage::Binary(
            frame(session, RELAY_CHANNEL_TCP, back_tcp).into(),
        ))
        .await
        .unwrap();
        host.send(WsMessage::Binary(
            frame(session, RELAY_CHANNEL_UDP, back_udp).into(),
        ))
        .await
        .unwrap();
        let got_back_tcp = next_binary(&mut client).await;
        let got_back_udp = next_binary(&mut client).await;
        assert_eq!(decode_relay_frame(&got_back_tcp).unwrap().payload, back_tcp);
        assert_eq!(decode_relay_frame(&got_back_udp).unwrap().payload, back_udp);
    }

    async fn next_binary<S>(stream: &mut S) -> Vec<u8>
    where
        S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
            + SinkExt<WsMessage>
            + Unpin,
    {
        loop {
            match stream.next().await.expect("frame").expect("ws") {
                WsMessage::Binary(bytes) => return bytes.to_vec(),
                WsMessage::Ping(payload) => {
                    if stream.send(WsMessage::Pong(payload)).await.is_err() {
                        panic!("pong");
                    }
                }
                WsMessage::Text(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn register_rejects_wrong_hmac() {
        let addr = spawn_server(test_config()).await;
        let mut host = connect(addr, "/register").await;
        host.send(WsMessage::Text(
            serde_json::to_string(&RelayControl::Register {
                host_id: "host-1".into(),
                token: "00".repeat(32),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
        let error: RelayControl = serde_json::from_str(&next_text(&mut host).await).unwrap();
        match error {
            RelayControl::Error { code, .. } => assert_eq!(code, "unauthorized"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn fifth_session_is_rejected() {
        let addr = spawn_server(test_config()).await;
        let token = relay_token(b"test-secret", "host-1");
        let mut host = connect(addr, "/register").await;
        host.send(WsMessage::Text(
            serde_json::to_string(&RelayControl::Register {
                host_id: "host-1".into(),
                token: relay_register_token(b"test-secret", "host-1"),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
        let _ = next_text(&mut host).await;
        let mut clients = Vec::new();
        for _ in 0..4 {
            let mut client = connect(addr, "/connect/host-1").await;
            client
                .send(WsMessage::Text(
                    serde_json::to_string(&RelayControl::Connect {
                        host_id: "host-1".into(),
                        token: token.clone(),
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            let incoming: RelayControl = serde_json::from_str(&next_text(&mut host).await).unwrap();
            let RelayControl::Incoming { session_id } = incoming else {
                panic!("expected incoming");
            };
            host.send(WsMessage::Text(
                serde_json::to_string(&RelayControl::Accept { session_id })
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();
            let connected: RelayControl =
                serde_json::from_str(&next_text(&mut client).await).unwrap();
            assert!(matches!(connected, RelayControl::Connected));
            clients.push(client);
        }
        let mut extra = connect(addr, "/connect/host-1").await;
        extra
            .send(WsMessage::Text(
                serde_json::to_string(&RelayControl::Connect {
                    host_id: "host-1".into(),
                    token,
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        let error: RelayControl = serde_json::from_str(&next_text(&mut extra).await).unwrap();
        match error {
            RelayControl::Error { code, .. } => assert_eq!(code, "session_limit"),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(clients.len(), 4);
    }

    #[tokio::test]
    async fn payload_over_2mib_is_rejected() {
        let addr = spawn_server(test_config()).await;
        let token = relay_token(b"test-secret", "host-1");
        let mut host = connect(addr, "/register").await;
        host.send(WsMessage::Text(
            serde_json::to_string(&RelayControl::Register {
                host_id: "host-1".into(),
                token: relay_register_token(b"test-secret", "host-1"),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
        let _ = next_text(&mut host).await;
        let mut client = connect(addr, "/connect/host-1").await;
        client
            .send(WsMessage::Text(
                serde_json::to_string(&RelayControl::Connect {
                    host_id: "host-1".into(),
                    token,
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        let incoming: RelayControl = serde_json::from_str(&next_text(&mut host).await).unwrap();
        let RelayControl::Incoming { session_id } = incoming else {
            panic!("expected incoming");
        };
        let session = Uuid::parse_str(&session_id).unwrap();
        host.send(WsMessage::Text(
            serde_json::to_string(&RelayControl::Accept { session_id })
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
        let _ = next_text(&mut client).await;
        let payload = vec![7u8; RELAY_MAX_PAYLOAD_LEN + 1];
        let mut raw = session.as_bytes().to_vec();
        raw.push(RELAY_CHANNEL_TCP);
        raw.extend_from_slice(&payload);
        client.send(WsMessage::Binary(raw.into())).await.unwrap();
        let error: RelayControl = serde_json::from_str(&next_text(&mut client).await).unwrap();
        match error {
            RelayControl::Error { code, .. } => assert_eq!(code, "bad_frame"),
            other => panic!("unexpected {other:?}"),
        }
    }

    type TestSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

    fn control_text(control: &RelayControl) -> WsMessage {
        WsMessage::Text(serde_json::to_string(control).unwrap().into())
    }

    async fn register_host(addr: SocketAddr, host_id: &str) -> TestSocket {
        let mut host = connect(addr, "/register").await;
        host.send(control_text(&RelayControl::Register {
            host_id: host_id.into(),
            token: relay_register_token(b"test-secret", host_id),
        }))
        .await
        .unwrap();
        let registered: RelayControl = serde_json::from_str(&next_text(&mut host).await).unwrap();
        assert!(matches!(registered, RelayControl::Registered { .. }));
        host
    }

    async fn send_connect(addr: SocketAddr, host_id: &str, token: String) -> TestSocket {
        let mut client = connect(addr, &format!("/connect/{host_id}")).await;
        client
            .send(control_text(&RelayControl::Connect {
                host_id: host_id.into(),
                token,
            }))
            .await
            .unwrap();
        client
    }

    async fn error_code(socket: &mut TestSocket) -> String {
        match serde_json::from_str::<RelayControl>(&next_text(socket).await).unwrap() {
            RelayControl::Error { code, .. } => code,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn replaced_host_socket_exit_keeps_newer_registration() {
        let addr = spawn_server(test_config()).await;
        let mut stale = register_host(addr, "host-1").await;
        let mut fresh = register_host(addr, "host-1").await;
        // The relay closes the replaced socket only after its read loop has exited,
        // so by then the exit must already have left the newer registration alone.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match stale.next().await {
                    None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => return,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await
        .expect("relay must close the replaced host socket");

        let _client = send_connect(addr, "host-1", relay_token(b"test-secret", "host-1")).await;
        let incoming: RelayControl = serde_json::from_str(&next_text(&mut fresh).await).unwrap();
        assert!(matches!(incoming, RelayControl::Incoming { .. }));
    }

    #[tokio::test]
    async fn register_token_cannot_connect() {
        let addr = spawn_server(test_config()).await;
        let _host = register_host(addr, "host-1").await;
        let register_token = relay_register_token(b"test-secret", "host-1");
        let mut client = send_connect(addr, "host-1", register_token).await;
        assert_eq!(error_code(&mut client).await, "unauthorized");
    }

    /// Hosts built before role-separated tokens register with the connect token; the relay
    /// still accepts it for one release (`register_token_accepted`).
    #[tokio::test]
    async fn legacy_connect_token_still_registers() {
        let addr = spawn_server(test_config()).await;
        let mut host = connect(addr, "/register").await;
        host.send(control_text(&RelayControl::Register {
            host_id: "host-1".into(),
            token: relay_token(b"test-secret", "host-1"),
        }))
        .await
        .unwrap();
        let registered: RelayControl = serde_json::from_str(&next_text(&mut host).await).unwrap();
        assert!(matches!(registered, RelayControl::Registered { .. }));

        let _client = send_connect(addr, "host-1", relay_token(b"test-secret", "host-1")).await;
        let incoming: RelayControl = serde_json::from_str(&next_text(&mut host).await).unwrap();
        assert!(matches!(incoming, RelayControl::Incoming { .. }));
    }

    #[tokio::test]
    async fn unauthenticated_probe_cannot_tell_unknown_host_from_registered_one() {
        let addr = spawn_server(test_config()).await;
        let _host = register_host(addr, "host-1").await;
        for host_id in ["host-1", "host-2"] {
            let mut probe = send_connect(addr, host_id, "00".repeat(32)).await;
            assert_eq!(error_code(&mut probe).await, "unauthorized");
        }
        // Only an authenticated client learns that the host is not registered.
        let token = relay_token(b"test-secret", "host-2");
        let mut client = send_connect(addr, "host-2", token).await;
        assert_eq!(error_code(&mut client).await, "not_found");
    }

    #[tokio::test]
    async fn silent_socket_is_refused_after_auth_timeout() {
        let mut config = test_config();
        config.auth_timeout = Duration::from_millis(50);
        let addr = spawn_server(config).await;
        let mut host = connect(addr, "/register").await;
        let code = tokio::time::timeout(Duration::from_secs(5), error_code(&mut host))
            .await
            .expect("auth timeout must end a silent socket");
        assert_eq!(code, "unauthorized");
    }

    #[tokio::test]
    async fn host_rejection_reaches_the_client_and_frees_the_session() {
        let addr = spawn_server(test_config()).await;
        let mut host = register_host(addr, "host-1").await;
        let mut client = send_connect(addr, "host-1", relay_token(b"test-secret", "host-1")).await;
        let RelayControl::Incoming { session_id } =
            serde_json::from_str(&next_text(&mut host).await).unwrap()
        else {
            panic!("expected incoming");
        };
        host.send(control_text(&RelayControl::SessionClosed {
            session_id,
            reason: "local host unreachable".into(),
        }))
        .await
        .unwrap();
        assert_eq!(error_code(&mut client).await, "host_rejected");
    }

    #[test]
    fn rate_map_forgets_addresses_idle_for_a_window() {
        let state = AppState::new(test_config());
        assert!(state.allow_attempt(IpAddr::from([192, 0, 2, 1])));
        assert_eq!(state.inner.rates.len(), 1);
        state.prune_rates(Instant::now() + 2 * RATE_WINDOW);
        assert!(state.inner.rates.is_empty());
    }

    #[tokio::test]
    async fn full_control_lane_refuses_and_closes_the_socket() {
        let (lane, _rx) = Lane::new();
        for _ in 0..CONTROL_QUEUE_DEPTH {
            assert!(lane.send_control(Message::Text("control".into())));
        }
        assert!(!lane.send_frame(
            RELAY_CHANNEL_TCP,
            Message::Binary(Bytes::from_static(b"tcp"))
        ));
        tokio::time::timeout(Duration::from_secs(1), lane.closer.notified())
            .await
            .expect("overflow must ask the socket to close");
    }

    /// A fast client fills its host's lane only up to the reserve and then waits, so the host
    /// socket (and every other session on it) is never closed for that client's sake.
    #[tokio::test]
    async fn client_frames_wait_for_room_and_never_close_the_host_lane() {
        use futures_util::FutureExt;

        let (lane, mut rx) = Lane::new();
        let tcp = || Message::Binary(Bytes::from_static(b"tcp"));
        for _ in 0..CONTROL_QUEUE_DEPTH - CONTROL_RESERVE {
            let queued = lane
                .send_client_frame(RELAY_CHANNEL_TCP, tcp(), CLIENT_FRAME_WAIT)
                .await;
            assert_eq!(queued, Queued::Sent);
        }
        // Nothing drains: the frame gives up after its wait instead of closing the lane.
        let stalled = lane
            .send_client_frame(RELAY_CHANNEL_TCP, tcp(), Duration::from_millis(20))
            .await;
        assert_eq!(stalled, Queued::Stalled);
        assert!(lane.closer.notified().now_or_never().is_none());
        // Relay-originated control still fits in the reserve.
        assert!(lane.send_control(Message::Text("control".into())));

        let waiting = tokio::spawn({
            let lane = lane.clone();
            let message = tcp();
            async move {
                lane.send_client_frame(RELAY_CHANNEL_TCP, message, CLIENT_FRAME_WAIT)
                    .await
            }
        });
        // The writer takes two messages, which leaves more than the reserve free.
        rx.control.try_recv().unwrap();
        rx.control.try_recv().unwrap();
        rx.drained.notify_waiters();
        assert_eq!(waiting.await.unwrap(), Queued::Sent);
        assert!(lane.closer.notified().now_or_never().is_none());
    }

    #[test]
    fn empty_relay_auth_secret_fails_config() {
        assert!(config_from_secret(None).is_err());
        assert!(config_from_secret(Some("")).is_err());
        assert!(config_from_env().is_err() || std::env::var("RELAY_AUTH_SECRET").is_ok());
        assert!(config_from_secret(Some("present")).is_ok());
    }

    #[test]
    fn full_media_queue_drops_udp_but_never_tcp_or_control() {
        let (lane, mut rx) = Lane::new();
        let media = || Message::Binary(Bytes::from_static(b"media"));
        for _ in 0..MEDIA_QUEUE_DEPTH {
            assert!(lane.send_frame(RELAY_CHANNEL_UDP, media()));
        }
        let dropped = Message::Binary(Bytes::from_static(b"dropped"));
        assert!(lane.send_frame(RELAY_CHANNEL_UDP, dropped));
        let tcp = Message::Binary(Bytes::from_static(b"tcp"));
        assert!(lane.send_frame(RELAY_CHANNEL_TCP, tcp));
        assert!(lane.send_control(Message::Text("control".into())));

        match rx.control.try_recv() {
            Ok(Message::Binary(bytes)) => assert_eq!(bytes.as_ref(), b"tcp"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(rx.control.try_recv(), Ok(Message::Text(_))));
        let mut delivered = 0;
        while let Ok(message) = rx.media.try_recv() {
            assert_eq!(message, media());
            delivered += 1;
        }
        assert_eq!(delivered, MEDIA_QUEUE_DEPTH);

        drop(rx);
        assert!(!lane.send_frame(RELAY_CHANNEL_UDP, media()));
        assert!(!lane.send_control(Message::Text("control".into())));
    }

    #[test]
    fn host_session_index_stays_consistent_across_10k_sessions_and_host_churn() {
        let mut config = test_config();
        config.max_sessions_per_host = 4;
        let state = AppState::new(config);

        let mut host_lanes = Vec::with_capacity(2_500);
        let mut session_ids = Vec::with_capacity(10_000);
        for host_idx in 0..2_500 {
            let host_id = format!("host-{host_idx}");
            let (lane, _rx) = Lane::new();
            state.replace_host(&host_id, lane.clone());
            host_lanes.push((host_id.clone(), lane));
            for _ in 0..4 {
                let id = Uuid::new_v4();
                let (client_tx, _client_rx) = Lane::new();
                let (accept_tx, _accept_rx) = oneshot::channel();
                let session = Session {
                    host_id: host_id.clone(),
                    client_tx,
                    accept_tx: Mutex::new(Some(accept_tx)),
                    created: Instant::now(),
                };
                assert!(state.open_session(&host_id, id, session).is_ok());
                session_ids.push((host_id.clone(), id));
            }
            // Fifth session must be rejected in O(1).
            let (client_tx, _client_rx) = Lane::new();
            let (accept_tx, _accept_rx) = oneshot::channel();
            let overflow = Session {
                host_id: host_id.clone(),
                client_tx,
                accept_tx: Mutex::new(Some(accept_tx)),
                created: Instant::now(),
            };
            assert!(state
                .open_session(&host_id, Uuid::new_v4(), overflow)
                .is_err());
        }
        assert_eq!(state.inner.sessions.len(), 10_000);

        // End one session on host-0 and confirm capacity opens back up.
        let (first_host, first_lane) = &host_lanes[0];
        let first_session = session_ids[0].1;
        state.end_session(first_session, first_host, first_lane, "done");
        assert_eq!(state.inner.sessions.len(), 9_999);
        assert_eq!(state.inner.hosts.get(first_host).unwrap().sessions.len(), 3);

        // Replacing host-1 drops only host-1's 4 sessions.
        let (second_host, _second_lane) = &host_lanes[1];
        let (replacement_lane, _rx) = Lane::new();
        state.replace_host(second_host, replacement_lane.clone());
        assert_eq!(state.inner.sessions.len(), 9_995);
        assert!(state
            .inner
            .hosts
            .get(second_host)
            .unwrap()
            .sessions
            .is_empty());

        // Stale release must NOT remove the replacement registration.
        state.release_host(second_host, &_second_lane);
        assert!(state.inner.hosts.contains_key(second_host));

        // Live release drops the remaining hosts cleanly.
        state.release_host(second_host, &replacement_lane);
        assert!(!state.inner.hosts.contains_key(second_host));
        assert_eq!(state.inner.sessions.len(), 9_995);
    }

    #[tokio::test]
    async fn client_nil_header_is_rewritten_in_place_and_wrong_session_is_rejected() {
        let state = AppState::new(test_config());
        let host_id = "host-rewrite";
        let (host_tx, mut host_rx) = Lane::new();
        state.replace_host(host_id, host_tx.clone());
        let session_uuid = Uuid::new_v4();
        let (client_tx, _client_rx) = Lane::new();
        let (accept_tx, _accept_rx) = oneshot::channel();
        state
            .open_session(
                host_id,
                session_uuid,
                Session {
                    host_id: host_id.to_owned(),
                    client_tx,
                    accept_tx: Mutex::new(Some(accept_tx)),
                    created: Instant::now(),
                },
            )
            .unwrap();

        let payload = b"client-nil-payload";
        let nil_frame =
            Bytes::from(encode_relay_frame(&[0_u8; 16], RELAY_CHANNEL_TCP, payload).unwrap());
        let forwarded = forward_from_client(
            &state,
            host_id,
            session_uuid,
            session_uuid.as_bytes(),
            nil_frame,
            RELAY_MAX_PAYLOAD_LEN,
            &host_tx,
        )
        .await;
        assert!(forwarded.is_ok());
        match host_rx.control.try_recv().unwrap() {
            Message::Binary(bytes) => {
                let decoded = decode_relay_frame(&bytes).unwrap();
                assert_eq!(decoded.session_id, *session_uuid.as_bytes());
                assert_eq!(decoded.payload, payload);
            }
            other => panic!("expected binary frame, got {other:?}"),
        }

        let wrong_uuid = Uuid::new_v4();
        let wrong_frame = Bytes::from(
            encode_relay_frame(wrong_uuid.as_bytes(), RELAY_CHANNEL_TCP, payload).unwrap(),
        );
        let rejected = forward_from_client(
            &state,
            host_id,
            session_uuid,
            session_uuid.as_bytes(),
            wrong_frame,
            RELAY_MAX_PAYLOAD_LEN,
            &host_tx,
        )
        .await;
        assert!(matches!(rejected, Err(ClientFrameError::Invalid)));
    }

    #[tokio::test]
    async fn client_idle_timeout_closes_socket_with_coarse_interval() {
        let mut config = test_config();
        config.idle_timeout = Duration::from_millis(80);
        let addr = spawn_server(config).await;
        let mut host = register_host(addr, "host-idle").await;
        let mut client =
            send_connect(addr, "host-idle", relay_token(b"test-secret", "host-idle")).await;
        let RelayControl::Incoming { session_id } =
            serde_json::from_str(&next_text(&mut host).await).unwrap()
        else {
            panic!("expected incoming");
        };
        host.send(control_text(&RelayControl::Accept { session_id }))
            .await
            .unwrap();
        assert!(matches!(
            serde_json::from_str::<RelayControl>(&next_text(&mut client).await).unwrap(),
            RelayControl::Connected
        ));

        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match client.next().await {
                    None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => return,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "idle client must close promptly");
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_relay_routing_and_session_index() {
        let mut config = test_config();
        config.max_sessions_per_host = 4;
        let state = AppState::new(config);
        for host_idx in 0..2_500 {
            let host_id = format!("h-{host_idx}");
            let (lane, _rx) = Lane::new();
            state.replace_host(&host_id, lane);
            for _ in 0..4 {
                let (client_tx, _client_rx) = Lane::new();
                let (accept_tx, _accept_rx) = oneshot::channel();
                let _ = state.open_session(
                    &host_id,
                    Uuid::new_v4(),
                    Session {
                        host_id: host_id.clone(),
                        client_tx,
                        accept_tx: Mutex::new(Some(accept_tx)),
                        created: Instant::now(),
                    },
                );
            }
        }
        let started = Instant::now();
        for i in 0..1_000 {
            let host_id = format!("h-{i}");
            let (lane, _rx) = Lane::new();
            state.replace_host(&host_id, lane);
        }
        let index_elapsed = started.elapsed();

        let host_id = "h-0";
        let (host_tx, mut host_rx) = Lane::new();
        state.replace_host(host_id, host_tx.clone());
        let session_uuid = Uuid::new_v4();
        let (client_tx, mut client_rx) = Lane::new();
        let (accept_tx, _accept_rx) = oneshot::channel();
        state
            .open_session(
                host_id,
                session_uuid,
                Session {
                    host_id: host_id.to_owned(),
                    client_tx,
                    accept_tx: Mutex::new(Some(accept_tx)),
                    created: Instant::now(),
                },
            )
            .unwrap();
        let payload = vec![0x42_u8; 1200];
        let raw = Bytes::from(
            encode_relay_frame(session_uuid.as_bytes(), RELAY_CHANNEL_UDP, &payload).unwrap(),
        );
        let started = Instant::now();
        let mut forwarded = 0_usize;
        for _ in 0..50_000 {
            if forward_from_host(&state, host_id, raw.clone(), &host_tx) {
                forwarded += 1;
            }
            let _ = client_rx.media.try_recv();
            let _ = host_rx.media.try_recv();
        }
        let route_elapsed = started.elapsed();
        println!(
            "10WH_BENCH ferryx-rd-relay index_10k_replace_1000={:.3}ms h2c_50k_1200B={:.3}ms forwarded={forwarded}",
            index_elapsed.as_secs_f64() * 1000.0,
            route_elapsed.as_secs_f64() * 1000.0,
        );
    }
}
