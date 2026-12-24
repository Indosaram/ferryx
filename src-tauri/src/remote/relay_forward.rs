//! Serves clients that dial only the canonical relay for a machine whose home is a data node (D8).
//!
//! Control passes an attach allocation on to the home node and splices the opaque tunnel of the
//! session that the node issued. Both ends of that tunnel are encrypted end to end; control sees
//! what it sees of a session of its own. Everything else stays here: a pairing PIN is claimed over
//! the directory channel (D12). No relay takes plaintext requests to a machine.
//!
//! An allocation is sent to the node at most once. Control serves the machine itself, over the
//! directory channel, only when the node was not reached or refused before it did anything.
//!
//! The node limits and logs clients by address, so control names the address in
//! [`FORWARD_HEADER`], authenticated with the node token's hash, the one secret both sides have.
//! A node drops the header of anyone else.

use super::*;
use crate::account::relay_routes::HomeNode;
use crate::remote::tcp_keepalive::{connect_relay_websocket, RelayWebSocket};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::{Hmac, Mac as _};
use std::future::ready;
use std::sync::LazyLock;
use tokio_tungstenite::tungstenite::{
    self, client::IntoClientRequest as _, protocol::WebSocketConfig, Message as WireMessage,
};

/// `<unix seconds>;<client address>;<base64 HMAC-SHA256>`, from control to a node.
pub(super) const FORWARD_HEADER: &str = "x-ferryx-relay-forward";
/// How far the clocks of control and a node may differ, and how long a signed address is good.
const FORWARD_CLOCK_TOLERANCE_SECS: u64 = 120;
const ATTACH_PATH: &str = "/api/v1/attach/session";
const OPAQUE_PREFIX: &str = "/tunnel/opaque/";
const NODE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// The node may have to wait for a data channel and for the machine's word on a device token.
const NODE_ATTACH_DEADLINE: Duration = Duration::from_secs(60);
const NODE_TUNNEL_DEADLINE: Duration = Duration::from_secs(10);

/// Authenticates the client address that control names to one node.
#[derive(Clone)]
pub struct ForwardKey {
    node_id: String,
    token_hash: String,
}

impl ForwardKey {
    pub(crate) fn new(node_id: String, token_hash: String) -> Self {
        Self {
            node_id,
            token_hash,
        }
    }

    fn mac(&self, method: &Method, path: &str, peer: IpAddr, at: u64) -> Hmac<sha2::Sha256> {
        let mut mac = <Hmac<sha2::Sha256> as hmac::Mac>::new_from_slice(self.token_hash.as_bytes())
            .expect("HMAC accepts a key of any length");
        let node_id = &self.node_id;
        let claim = format!("ferryx-relay-forward-v1\n{node_id}\n{method}\n{path}\n{peer}\n{at}");
        mac.update(claim.as_bytes());
        mac
    }

    pub(super) fn sign(&self, method: &Method, path: &str, peer: IpAddr, at: u64) -> HeaderValue {
        let mac = self.mac(method, path, peer, at).finalize().into_bytes();
        HeaderValue::from_str(&format!("{at};{peer};{}", STANDARD.encode(mac)))
            .expect("numbers, an address and base64 are a header value")
    }

    /// The client address in `value`, if control signed it for this request.
    pub(super) fn verify(
        &self,
        value: &HeaderValue,
        method: &Method,
        path: &str,
        now: u64,
    ) -> Option<IpAddr> {
        let mut parts = value.to_str().ok()?.split(';');
        let at: u64 = parts.next()?.parse().ok()?;
        let peer: IpAddr = parts.next()?.parse().ok()?;
        let mac = STANDARD.decode(parts.next()?).ok()?;
        if parts.next().is_some() || now.abs_diff(at) > FORWARD_CLOCK_TOLERANCE_SECS {
            return None;
        }
        self.mac(method, path, peer, at).verify_slice(&mac).ok()?;
        Some(peer)
    }
}

/// On a node: gives a request that control forwarded the address of its client, and takes the
/// header off every request.
pub(super) async fn accept_forwarded_peer(
    State(key): State<Option<ForwardKey>>,
    mut request: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    if let Some(value) = request.headers_mut().remove(FORWARD_HEADER) {
        let path = request.uri().path();
        let peer =
            key.and_then(|key| key.verify(&value, request.method(), path, current_time_secs()));
        // A session id is a capability, so it is not logged.
        let route = if path.starts_with(OPAQUE_PREFIX) {
            OPAQUE_PREFIX
        } else {
            path
        };
        match peer {
            Some(peer) => {
                tracing::info!(%peer, route, "serving a request that control forwarded");
                let peer = ConnectInfo(SocketAddr::new(peer, 0));
                request.extensions_mut().insert(peer);
            }
            None => tracing::warn!(
                route,
                "ignored a forwarded address that control did not sign"
            ),
        }
    }
    next.run(request).await
}

/// The sessions that home nodes issued to clients of this relay.
pub(super) struct Forwards {
    http: LazyLock<reqwest::Client>,
    sessions: Mutex<HashMap<String, ForwardedSession>>,
}

struct ForwardedSession {
    machine_id: String,
    home: HomeNode,
    kind: SessionKind,
    created_at: Instant,
    /// The client's tunnel was opened; its [`ForwardedTunnel`] removes the session.
    active: bool,
    suspension: SuspensionSignal,
}

impl Forwards {
    pub(super) fn new() -> Self {
        Self {
            http: LazyLock::new(|| {
                reqwest::Client::builder()
                    .no_proxy()
                    .http1_only()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(NODE_CONNECT_TIMEOUT)
                    .timeout(NODE_ATTACH_DEADLINE)
                    .pool_idle_timeout(DATA_POOL_IDLE)
                    .build()
                    .expect("the client's settings are fixed and valid")
            }),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// The machines with a session that goes through this relay to a node.
    pub(super) fn machines(&self) -> Vec<String> {
        let sessions = self.sessions.lock();
        sessions
            .values()
            .map(|session| session.machine_id.clone())
            .collect()
    }

    pub(super) fn suspensions_of(
        &self,
        machines: &HashSet<String>,
    ) -> Vec<(String, SuspensionSignal)> {
        self.sessions
            .lock()
            .iter()
            .filter(|(_, session)| machines.contains(&session.machine_id))
            .map(|(session_id, session)| (session_id.clone(), Arc::clone(&session.suspension)))
            .collect()
    }

    /// Forgets sessions whose client never came; the node gave them up as well.
    pub(super) fn sweep(&self) {
        self.sessions
            .lock()
            .retain(|_, session| session.active || !session.is_expired());
    }
}

impl ForwardedSession {
    fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= SESSION_PAIRING_TIMEOUT
    }
}

/// Whether the node says that it does not serve the machine, which it does before anything
/// reaches the machine.
fn is_not_served(status: StatusCode, body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Refusal {
        code: String,
    }
    status == StatusCode::CONFLICT
        && serde_json::from_slice::<Refusal>(body).is_ok_and(|refusal| {
            matches!(
                refusal.code.as_str(),
                home_routes::HOME_RELAY_MOVED | "MACHINE_OFFLINE"
            )
        })
}

/// The node's answer. An allocation is a small document, so a longer one is not an answer.
async fn read_answer(
    mut answer: reqwest::Response,
) -> Result<(StatusCode, HeaderMap, Bytes), String> {
    let mut body = Vec::new();
    while let Some(chunk) = answer
        .chunk()
        .await
        .map_err(|error| error.without_url().to_string())?
    {
        if body.len() + chunk.len() > MAX_MESSAGE_SIZE {
            return Err("the node's answer is too long".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok((answer.status(), answer.headers().clone(), body.into()))
}

fn home_broke_off() -> Response {
    relay_error(
        StatusCode::BAD_GATEWAY,
        "HOST_UNAVAILABLE",
        "the machine's home relay did not finish the request",
    )
}

impl RelayState {
    /// Lets the machine's home node answer an attach allocation. `None` when this relay has to
    /// answer it: the machine has no home, or its node did not take the request.
    pub(super) async fn forward_attach(
        &self,
        peer: IpAddr,
        headers: &HeaderMap,
        e2e: bool,
        request: &AttachSessionRequest,
        body: Bytes,
    ) -> Option<Response> {
        let home = self.home_node(&request.machine_id).await?;
        let (machine_id, node_id) = (request.machine_id.as_str(), home.node_id.as_str());
        let query = if e2e { "?e2e=1" } else { "" };
        let signed = home
            .forward_key()
            .sign(&Method::POST, ATTACH_PATH, peer, current_time_secs());
        let mut call = self
            .inner
            .forwards
            .http
            .post(format!("{}{ATTACH_PATH}{query}", home.origin))
            .header(header::CONTENT_TYPE, "application/json")
            .header(FORWARD_HEADER, signed)
            .body(body);
        if let Some(authorization) = headers.get(header::AUTHORIZATION) {
            call = call.header(header::AUTHORIZATION, authorization.clone());
        }
        let answer = match call.send().await {
            Ok(answer) => read_answer(answer).await,
            // Nothing was sent.
            Err(error) if error.is_connect() => {
                let error = error.without_url();
                tracing::warn!(machine_id, node_id, %error, "home node not reached; serving here");
                return None;
            }
            Err(error) if error.is_timeout() => {
                tracing::warn!(machine_id, node_id, "home node did not answer in time");
                return Some(relay_timeout_response(
                    RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT,
                ));
            }
            Err(error) => Err(error.without_url().to_string()),
        };
        let (status, node_headers, mut body) = match answer {
            Ok(answer) => answer,
            // The node may have begun to work on it, so it is not sent again.
            Err(error) => {
                tracing::warn!(machine_id, node_id, %error, "home node broke off an allocation");
                return Some(home_broke_off());
            }
        };
        if is_not_served(status, &body) {
            tracing::info!(
                machine_id,
                node_id,
                "home node lost the machine; serving here"
            );
            return None;
        }
        if status.is_success() {
            let session: AttachSessionResponse = match serde_json::from_slice(&body) {
                Ok(session) => session,
                Err(error) => {
                    tracing::warn!(machine_id, node_id, %error, "home node issued no session");
                    return Some(home_broke_off());
                }
            };
            tracing::info!(
                machine_id,
                node_id,
                route_epoch = home.route_epoch,
                "forwarding a session to the machine's home node"
            );
            let published = home.clone().into();
            self.inner.forwards.sessions.lock().insert(
                session.session_id,
                ForwardedSession {
                    machine_id: request.machine_id.clone(),
                    kind: session.session_kind,
                    home,
                    created_at: Instant::now(),
                    active: false,
                    suspension: new_suspension_signal(),
                },
            );
            body = with_home_relay(body, published);
        }
        let mut response = Response::new(Body::from(body));
        *response.status_mut() = status;
        for name in [
            header::CONTENT_TYPE,
            header::RETRY_AFTER,
            header::HeaderName::from_static(RELAY_STAGE_HEADER),
        ] {
            if let Some(value) = node_headers.get(&name) {
                response.headers_mut().insert(name, value.clone());
            }
        }
        Some(response)
    }

    /// Takes the client's one tunnel of a session that a node issued. `None` for any other
    /// session, which is local.
    pub(super) fn take_forwarded(
        &self,
        session_id: &str,
    ) -> Option<Result<ForwardedTunnel, StatusCode>> {
        let mut sessions = self.inner.forwards.sessions.lock();
        let session = sessions.get_mut(session_id)?;
        if session.active {
            return Some(Err(StatusCode::CONFLICT));
        }
        if session.is_expired() {
            return Some(Err(StatusCode::GONE));
        }
        session.active = true;
        Some(Ok(ForwardedTunnel {
            state: self.clone(),
            session_id: session_id.to_string(),
            home: session.home.clone(),
            lifetime: session.kind.lifetime(),
            suspension: session.suspension.subscribe(),
        }))
    }
}

/// The client's tunnel of one forwarded session. The session ends with it.
pub(super) struct ForwardedTunnel {
    state: RelayState,
    session_id: String,
    home: HomeNode,
    lifetime: Duration,
    suspension: watch::Receiver<Option<String>>,
}

impl Drop for ForwardedTunnel {
    fn drop(&mut self) {
        let mut sessions = self.state.inner.forwards.sessions.lock();
        sessions.remove(&self.session_id);
    }
}

impl ForwardedTunnel {
    /// Opens the tunnel on the node first, so that the client gets the node's refusal as a status.
    pub(super) async fn open(
        self,
        ws: WebSocketUpgrade,
        peer: IpAddr,
    ) -> Result<Response, StatusCode> {
        let node = self.dial(peer).await?;
        Ok(ws
            .max_message_size(MAX_MESSAGE_SIZE)
            .max_frame_size(MAX_MESSAGE_SIZE)
            .read_buffer_size(SESSION_READ_BUFFER)
            .on_upgrade(move |client| async move {
                let deadline = tokio::time::Instant::now() + self.lifetime;
                let splice = splice(client, node, self.suspension.clone(), deadline);
                // The client's pump closes with a reason at `deadline`; this only backstops it.
                match timeout(self.lifetime + TRANSFER_TIMEOUT, splice).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(%error, "forwarded session failed"),
                    Err(error) => tracing::warn!(%error, "forwarded session lifetime exceeded"),
                }
                drop(self);
            }))
    }

    async fn dial(&self, peer: IpAddr) -> Result<RelayWebSocket, StatusCode> {
        let path = format!("{OPAQUE_PREFIX}{}", self.session_id);
        // `http` becomes `ws` and `https` becomes `wss`.
        let url = format!("{}{path}", self.home.origin.replacen("http", "ws", 1));
        let mut request = url.into_client_request().map_err(|error| {
            tracing::warn!(node_id = %self.home.node_id, %error, "home node has no usable origin");
            StatusCode::BAD_GATEWAY
        })?;
        let signed = self
            .home
            .forward_key()
            .sign(&Method::GET, &path, peer, current_time_secs());
        request.headers_mut().insert(FORWARD_HEADER, signed);
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_SIZE))
            .max_frame_size(Some(MAX_MESSAGE_SIZE))
            .read_buffer_size(SESSION_READ_BUFFER);
        let dial = connect_relay_websocket(request, Some(config));
        let error = match timeout(NODE_TUNNEL_DEADLINE, dial).await {
            Ok(Ok((node, _, _))) => return Ok(node),
            Ok(Err(tungstenite::Error::Http(refusal))) => return Err(refusal.status()),
            Ok(Err(error)) => error.to_string(),
            Err(_) => "no answer in time".into(),
        };
        tracing::warn!(node_id = %self.home.node_id, %error, "home node did not open a tunnel");
        Err(StatusCode::BAD_GATEWAY)
    }
}

/// Carries frames both ways, one at a time and only as fast as the receiver takes them, until
/// either side ends or the session is suspended.
async fn splice(
    client: WebSocket,
    node: RelayWebSocket,
    suspension: watch::Receiver<Option<String>>,
    deadline: tokio::time::Instant,
) -> anyhow::Result<()> {
    let (mut client_tx, mut client_rx) = client.split();
    let (node_tx, node_rx) = node.split();
    let mut node_tx = node_tx.with(|message| ready(Ok::<_, tungstenite::Error>(to_wire(message))));
    let mut node_rx = node_rx.filter_map(|frame| ready(frame.map(from_wire).transpose()));
    let mut no_suspension = None;
    let mut client_suspension = Some(suspension);
    let upward = pump_relay_direction(
        &mut client_rx,
        &mut node_tx,
        &mut no_suspension,
        None,
        #[cfg(test)]
        None,
    );
    let downward = pump_relay_direction(
        &mut node_rx,
        &mut client_tx,
        &mut client_suspension,
        Some(deadline),
        #[cfg(test)]
        None,
    );
    tokio::select! {
        result = upward => result,
        result = downward => result,
    }
}

fn to_wire(message: Message) -> WireMessage {
    match message {
        Message::Text(text) => WireMessage::Text(text.as_str().into()),
        Message::Binary(bytes) => WireMessage::Binary(bytes),
        Message::Ping(bytes) => WireMessage::Ping(bytes),
        Message::Pong(bytes) => WireMessage::Pong(bytes),
        Message::Close(frame) => {
            WireMessage::Close(frame.map(|frame| tungstenite::protocol::CloseFrame {
                code: frame.code.into(),
                reason: frame.reason.as_str().into(),
            }))
        }
    }
}

/// `None` for a raw frame, which a socket never yields.
fn from_wire(message: WireMessage) -> Option<Message> {
    Some(match message {
        WireMessage::Text(text) => Message::Text(text.as_str().into()),
        WireMessage::Binary(bytes) => Message::Binary(bytes),
        WireMessage::Ping(bytes) => Message::Ping(bytes),
        WireMessage::Pong(bytes) => Message::Pong(bytes),
        WireMessage::Close(frame) => {
            Message::Close(frame.map(|frame| axum::extract::ws::CloseFrame {
                code: frame.code.into(),
                reason: frame.reason.as_str().into(),
            }))
        }
        WireMessage::Frame(_) => return None,
    })
}
