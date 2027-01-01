//! Dual-mode transport for CarPlay, Android Auto, and Live Voice V2.
//!
//! - **Direct mode**: HTTPS/HTTP via `hyper` + `tokio-rustls` (`ring` + `webpki-roots`), and
//!   WebSocket via `tokio-tungstenite` (`wss://` / `ws://`) with `Authorization: Bearer {token}`.
//! - **Account mode (Noise IK E2EE)**:
//!   1. Selects target machine (`override` -> `holderMachineId` -> first online -> first).
//!   2. Loads/generates the device's X25519 `AttachIdentity`.
//!   3. Checks cached `deviceToken` for `(machineId, enrollmentEpoch)`. If absent:
//!      - `POST {accountOrigin}/api/account/v1/machines/{machineRecordId}/grants`
//!      - `POST {relayOrigin}/api/v1/attach/session` (following `homeRelayOrigin` redirect once)
//!      - `attach_bridge::check_pin` -> `open_authenticated_stream` -> `record_pin` -> `secure_byte_stream`
//!      - Inside encrypted pipe: `POST /api/v1/pair/exchange` -> cache `deviceToken`.
//!   4. Carries every HTTP request (`hyper::client::conn::http1`) and Live Voice WebSocket
//!      (`tokio_tungstenite::client_async`) inside the encrypted Noise IK pipe.
//!   5. Evicts cached `deviceToken` once on HTTP `401` and re-grants; fails closed on
//!      `MACHINE_KEY_CHANGED`.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ferryx_attach_core::{attach_opaque_session, AttachError, AttachIdentity};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::attach_bridge::{self, BridgeError, StreamParams, DIRECT_ATTACH_SESSION_ID};

use super::credentials::{CachedDeviceToken, CarAccountMachine, CarCredentials, CarStore};
use super::{CarError, CarErrorCode};

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// What the car is called on a machine when the phone's name was not stored.
const CAR_DEVICE_LABEL: &str = "Ferryx Car";
/// A machine cuts a device's name after 100 characters, and " (car)" has to stay.
const MAX_PHONE_NAME: usize = 94;

static RUSTLS_INIT: OnceLock<()> = OnceLock::new();
static TLS_CLIENT_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

/// Ensures `rustls` has the `ring` crypto provider installed before any TLS or `wss://` dial.
#[allow(deprecated)]
pub fn ensure_rustls_provider() {
    RUSTLS_INIT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[allow(deprecated)]
fn tls_client_config() -> Arc<ClientConfig> {
    TLS_CLIENT_CONFIG
        .get_or_init(|| {
            ensure_rustls_provider();
            let root_store = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let config = ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("valid default TLS versions")
            .with_root_certificates(root_store)
            .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// Percent-encodes one URL path segment per RFC 3986 unreserved characters.
pub fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Raw HTTP response returned by [`CarTransport::http_request`].
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Unified WebSocket stream over either direct TLS/TCP or a Noise IK encrypted pipe.
pub enum CarWebSocket {
    /// Boxed: the TLS connection state is far larger than the tunnel's pipe.
    Direct(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Tunnel(Box<WebSocketStream<DuplexStream>>),
}

/// Write half of a split [`CarWebSocket`].
pub enum CarWsSink {
    Direct(SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>),
    Tunnel(SplitSink<WebSocketStream<DuplexStream>, Message>),
}

/// Read half of a split [`CarWebSocket`].
pub enum CarWsStream {
    Direct(SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Tunnel(SplitStream<WebSocketStream<DuplexStream>>),
}

impl CarWebSocket {
    pub fn split(self) -> (CarWsSink, CarWsStream) {
        match self {
            Self::Direct(ws) => {
                let (sink, stream) = (*ws).split();
                (CarWsSink::Direct(sink), CarWsStream::Direct(stream))
            }
            Self::Tunnel(ws) => {
                let (sink, stream) = (*ws).split();
                (CarWsSink::Tunnel(sink), CarWsStream::Tunnel(stream))
            }
        }
    }
}

impl CarWsSink {
    pub async fn send(&mut self, msg: Message) -> Result<(), WsError> {
        match self {
            Self::Direct(sink) => sink.send(msg).await,
            Self::Tunnel(sink) => sink.send(msg).await,
        }
    }

    pub async fn close(&mut self) -> Result<(), WsError> {
        match self {
            Self::Direct(sink) => sink.close().await,
            Self::Tunnel(sink) => sink.close().await,
        }
    }
}

impl CarWsStream {
    pub async fn next(&mut self) -> Option<Result<Message, WsError>> {
        match self {
            Self::Direct(stream) => stream.next().await,
            Self::Tunnel(stream) => stream.next().await,
        }
    }
}

/// Selects the target account machine (`override` -> `holderMachineId` -> first online -> first).
pub fn select_account_machine<'a>(
    machines: &'a [CarAccountMachine],
    holder_machine_id: Option<&str>,
    override_machine_id: Option<&str>,
) -> Result<&'a CarAccountMachine, CarError> {
    if let Some(id) = override_machine_id.map(str::trim).filter(|s| !s.is_empty()) {
        return machines
            .iter()
            .find(|m| m.machine_id == id)
            .ok_or_else(|| CarError::standby(Some(id.to_owned()), None));
    }
    if let Some(holder) = holder_machine_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = machines.iter().find(|m| m.machine_id == holder) {
            return Ok(found);
        }
    }
    if let Some(online) = machines.iter().find(|m| m.online) {
        return Ok(online);
    }
    machines.first().ok_or_else(|| {
        CarError::new(
            CarErrorCode::NotSignedIn,
            "No machines available on this account.",
        )
    })
}

/// Rewrites a Direct relay URL's `.../host/<machineId>` segment to target `holder_machine_id`.
pub fn direct_holder_base_url(base_url: &str, holder_machine_id: &str) -> Option<String> {
    let mut parsed = Url::parse(base_url).ok()?;
    let encoded_holder = encode_path_segment(holder_machine_id);
    if encoded_holder.is_empty() {
        return None;
    }
    let mut segments: Vec<String> = parsed.path().split('/').map(str::to_owned).collect();
    let host_idx = segments.iter().rposition(|seg| seg == "host")?;
    if host_idx + 1 >= segments.len() || segments[host_idx + 1] == encoded_holder {
        return None;
    }
    segments[host_idx + 1] = encoded_holder;
    parsed.set_path(&segments.join("/"));
    Some(parsed.as_str().trim_end_matches('/').to_owned())
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    matches!(bare, "127.0.0.1" | "localhost" | "::1")
}

fn normalize_account_origin(raw: &str) -> Result<String, CarError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed)
        .map_err(|_| CarError::invalid_request("invalid account or relay origin"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| CarError::invalid_request("origin missing host"))?;
    match parsed.scheme() {
        "https" => Ok(trimmed.to_owned()),
        "http" if is_loopback_host(host) => Ok(trimmed.to_owned()),
        _ => Err(CarError::invalid_request(
            "account and relay origins must use https (http allowed only for loopback)",
        )),
    }
}

fn join_base_and_path(base_url: &str, path_and_query: &str) -> Result<Url, CarError> {
    let mut parsed =
        Url::parse(base_url).map_err(|_| CarError::invalid_request("invalid base URL"))?;
    let (rel_path, rel_query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    let base_path = parsed.path().trim_end_matches('/');
    let rel_clean = rel_path.trim_start_matches('/');
    let full_path = if base_path.is_empty() {
        format!("/{rel_clean}")
    } else {
        format!("{base_path}/{rel_clean}")
    };
    parsed.set_path(&full_path);
    parsed.set_query(rel_query);
    Ok(parsed)
}

async fn http1_exchange<IO>(
    io: IO,
    request: Request<Full<Bytes>>,
    timeout: Duration,
) -> Result<HttpResponse, CarError>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::time::timeout(timeout, async move {
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
            .await
            .map_err(|e| {
                CarError::new(
                    CarErrorCode::Unreachable,
                    format!("HTTP handshake failed: {e}"),
                )
            })?;
        let conn_task = tokio::spawn(async move {
            let _ = connection.await;
        });
        let response = sender.send_request(request).await.map_err(|e| {
            CarError::new(CarErrorCode::Unreachable, format!("HTTP send failed: {e}"))
        })?;
        let status = response.status().as_u16();
        let collected = Limited::new(response.into_body(), MAX_HTTP_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|e| CarError::bad_reply(status, format!("failed reading HTTP body: {e}")))?;
        conn_task.abort();
        Ok(HttpResponse {
            status,
            body: collected.to_bytes().to_vec(),
        })
    })
    .await
    .map_err(|_| CarError::new(CarErrorCode::Timeout, "The request timed out."))?
}

fn build_http1_request(
    method: Method,
    uri: &str,
    host_header: &str,
    bearer_token: Option<&str>,
    body: Option<Vec<u8>>,
) -> Result<Request<Full<Bytes>>, CarError> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host_header)
        .header(header::CONNECTION, "close")
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, "FerryxCarBridge/1.0");
    if let Some(token) = bearer_token {
        let auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| CarError::invalid_request("invalid bearer token header"))?;
        builder = builder.header(header::AUTHORIZATION, auth);
    }
    let payload = match body {
        Some(bytes) => {
            builder = builder
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, bytes.len().to_string());
            Bytes::from(bytes)
        }
        None => Bytes::new(),
    };
    builder
        .body(Full::new(payload))
        .map_err(|e| CarError::invalid_request(format!("failed to build HTTP request: {e}")))
}

async fn http_request_direct_url(
    method: Method,
    url: &Url,
    bearer_token: Option<&str>,
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<HttpResponse, CarError> {
    let scheme = url.scheme();
    if scheme != "https" && scheme != "http" {
        return Err(CarError::invalid_request("unsupported URL scheme"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| CarError::invalid_request("URL missing host"))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| CarError::invalid_request("URL missing port"))?;
    let connect_host = host.trim_start_matches('[').trim_end_matches(']');
    let is_default_port = (scheme == "http" && port == 80) || (scheme == "https" && port == 443);
    let host_header = if is_default_port {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    };
    let uri = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    let request = build_http1_request(method, &uri, &host_header, bearer_token, body)?;

    let tcp = tokio::time::timeout(timeout, TcpStream::connect((connect_host, port)))
        .await
        .map_err(|_| CarError::new(CarErrorCode::Timeout, "Connection timed out."))?
        .map_err(|e| {
            CarError::new(
                CarErrorCode::Unreachable,
                format!("TCP connect failed: {e}"),
            )
        })?;
    let _ = tcp.set_nodelay(true);

    if scheme == "https" {
        let server_name = ServerName::try_from(connect_host.to_owned())
            .map_err(|_| CarError::invalid_request("invalid TLS server name"))?;
        let connector = TlsConnector::from(tls_client_config());
        let tls = tokio::time::timeout(timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| CarError::new(CarErrorCode::Timeout, "TLS handshake timed out."))?
            .map_err(|e| {
                CarError::new(
                    CarErrorCode::Unreachable,
                    format!("TLS connect failed: {e}"),
                )
            })?;
        http1_exchange(tls, request, timeout).await
    } else {
        http1_exchange(tcp, request, timeout).await
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GrantRequestBody<'a> {
    machine_record_id: &'a str,
    enrollment_epoch: &'a str,
    device_label: &'a str,
    installation_id: &'a str,
    grant_scope: &'a str,
    attach_public_key: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrantResponseBody {
    pairing_token: String,
    machine_attach_public_key: String,
    #[serde(default)]
    relay_origin: Option<String>,
    #[serde(default, alias = "homeOrigin")]
    home_relay_origin: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AllocateSessionRequestBody<'a> {
    machine_id: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AllocateSessionResponseBody {
    session_id: String,
    #[serde(default, alias = "homeOrigin")]
    home_relay_origin: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PairExchangeRequestBody<'a> {
    code: &'a str,
    device_name: &'a str,
    installation_id: &'a str,
    attach_public_key: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairExchangeResponseBody {
    token: String,
}

#[derive(Deserialize)]
struct FlatErrorBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

fn parse_refusal_code_and_message(body: &[u8]) -> (Option<String>, Option<String>) {
    if let Ok(flat) = serde_json::from_slice::<FlatErrorBody>(body) {
        if flat.code.is_some() || flat.message.is_some() {
            return (flat.code, flat.message);
        }
    }
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        let err = value.get("error").unwrap_or(&value);
        let code = err.get("code").and_then(|v| v.as_str()).map(str::to_owned);
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        return (code, msg);
    }
    (None, None)
}

fn map_attach_error(error: AttachError) -> CarError {
    let bridge = match error {
        AttachError::KeyNotBound => BridgeError::Unauthenticated,
        AttachError::BadKeyEncoding => BridgeError::InvalidRequest,
        AttachError::StreamClosed => BridgeError::Unreachable,
        AttachError::HandshakeFailed(_) | AttachError::DecryptFailed(_) => {
            BridgeError::MachineKeyChanged
        }
        AttachError::FrameTooLarge(_) => BridgeError::HandshakeFailed,
    };
    CarError::from_bridge(bridge)
}

/// Dual-mode Car transport supporting both Direct HTTPS/WSS and Account Noise IK E2EE.
#[derive(Clone)]
pub struct CarTransport {
    store: CarStore,
    credentials: CarCredentials,
    /// Optional machine override (used for Account-mode `409 SUPERVISOR_STANDBY` retries).
    machine_override: Option<String>,
    /// Optional base URL override (used for Direct-mode `409 SUPERVISOR_STANDBY` retries).
    direct_base_override: Option<String>,
}

impl CarTransport {
    pub fn from_store(store: CarStore) -> Result<Self, CarError> {
        let credentials = super::credentials::require_credentials(&store)?;
        Ok(Self {
            store,
            credentials,
            machine_override: None,
            direct_base_override: None,
        })
    }

    pub async fn from_store_async(store: CarStore) -> Result<Self, CarError> {
        tokio::task::spawn_blocking(move || Self::from_store(store))
            .await
            .map_err(|e| CarError::store_failed(format!("credentials worker failed: {e}")))?
    }

    pub fn new(store: CarStore, credentials: CarCredentials) -> Result<Self, CarError> {
        let credentials = super::credentials::validate_credentials(&credentials)?;
        Ok(Self {
            store,
            credentials,
            machine_override: None,
            direct_base_override: None,
        })
    }

    pub fn mode_name(&self) -> &'static str {
        match &self.credentials {
            CarCredentials::Direct { .. } => "direct",
            CarCredentials::Account { .. } => "account",
        }
    }

    pub fn host_label(&self) -> Option<String> {
        match &self.credentials {
            CarCredentials::Direct {
                base_url, label, ..
            } => {
                if let Some(label) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    return Some(label.to_owned());
                }
                Url::parse(base_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
            }
            CarCredentials::Account {
                holder_machine_id,
                machines,
                ..
            } => select_account_machine(
                machines,
                holder_machine_id.as_deref(),
                self.machine_override.as_deref(),
            )
            .ok()
            .map(|m| m.display_name.clone()),
        }
    }

    pub fn bot_id(&self) -> Option<&str> {
        match &self.credentials {
            CarCredentials::Direct { .. } => None,
            CarCredentials::Account { bot_id, .. } => bot_id.as_deref(),
        }
    }

    /// Stable cache key representing the currently targeted host (for thread id memoization).
    pub fn host_cache_key(&self) -> String {
        match &self.credentials {
            CarCredentials::Direct { base_url, .. } => self
                .direct_base_override
                .as_deref()
                .unwrap_or(base_url)
                .to_owned(),
            CarCredentials::Account {
                account_origin,
                holder_machine_id,
                machines,
                ..
            } => select_account_machine(
                machines,
                holder_machine_id.as_deref(),
                self.machine_override.as_deref(),
            )
            .map(|m| format!("account:{account_origin}:{}", m.machine_id))
            .unwrap_or_else(|_| format!("account:{account_origin}:unknown")),
        }
    }

    /// Produces a transport retargeted at `holder_machine_id` after `409 SUPERVISOR_STANDBY`.
    pub fn retarget_holder(&self, holder_machine_id: &str) -> Option<Self> {
        match &self.credentials {
            CarCredentials::Direct { base_url, .. } => {
                let current = self.direct_base_override.as_deref().unwrap_or(base_url);
                let holder_base = direct_holder_base_url(current, holder_machine_id)?;
                Some(Self {
                    store: self.store.clone(),
                    credentials: self.credentials.clone(),
                    machine_override: None,
                    direct_base_override: Some(holder_base),
                })
            }
            CarCredentials::Account {
                holder_machine_id: current_holder,
                machines,
                ..
            } => {
                let current_id = select_account_machine(
                    machines,
                    current_holder.as_deref(),
                    self.machine_override.as_deref(),
                )
                .ok()
                .map(|m| m.machine_id.as_str());
                if current_id == Some(holder_machine_id) {
                    return None;
                }
                if !machines.iter().any(|m| m.machine_id == holder_machine_id) {
                    return None;
                }
                Some(Self {
                    store: self.store.clone(),
                    credentials: self.credentials.clone(),
                    machine_override: Some(holder_machine_id.to_owned()),
                    direct_base_override: None,
                })
            }
        }
    }

    /// Sends one HTTP request to the host gateway (Direct HTTPS/HTTP or Account Noise IK E2EE).
    pub async fn http_request(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<Vec<u8>>,
    ) -> Result<HttpResponse, CarError> {
        match &self.credentials {
            CarCredentials::Direct {
                base_url, token, ..
            } => {
                let effective_base = self.direct_base_override.as_deref().unwrap_or(base_url);
                let url = join_base_and_path(effective_base, path_and_query)?;
                http_request_direct_url(method, &url, Some(token), body, HTTP_TIMEOUT).await
            }
            CarCredentials::Account { .. } => {
                self.http_request_account(method, path_and_query, body)
                    .await
            }
        }
    }

    /// Connects a WebSocket to the host gateway (Direct `wss://` or Account Noise IK E2EE).
    pub async fn connect_websocket(&self, path_and_query: &str) -> Result<CarWebSocket, CarError> {
        match &self.credentials {
            CarCredentials::Direct {
                base_url, token, ..
            } => {
                ensure_rustls_provider();
                let effective_base = self.direct_base_override.as_deref().unwrap_or(base_url);
                let mut url = join_base_and_path(effective_base, path_and_query)?;
                let ws_scheme = match url.scheme() {
                    "https" => "wss",
                    "http" => "ws",
                    _ => return Err(CarError::invalid_request("unsupported direct URL scheme")),
                };
                url.set_scheme(ws_scheme)
                    .map_err(|_| CarError::invalid_request("failed to construct WebSocket URL"))?;
                let mut req = url
                    .as_str()
                    .into_client_request()
                    .map_err(|_| CarError::invalid_request("invalid WebSocket request"))?;
                let auth = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| CarError::invalid_request("invalid bearer token header"))?;
                req.headers_mut().insert(header::AUTHORIZATION, auth);
                let (socket, _) =
                    tokio::time::timeout(TUNNEL_TIMEOUT, tokio_tungstenite::connect_async(req))
                        .await
                        .map_err(|_| {
                            CarError::new(CarErrorCode::Timeout, "WebSocket connect timed out.")
                        })?
                        .map_err(map_ws_connect_error)?;
                Ok(CarWebSocket::Direct(Box::new(socket)))
            }
            CarCredentials::Account { .. } => self.connect_websocket_account(path_and_query).await,
        }
    }

    async fn http_request_account(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<Vec<u8>>,
    ) -> Result<HttpResponse, CarError> {
        let (device_token, relay_origin, machine, machine_attach_key, identity, from_cache) =
            self.ensure_account_device_token(false).await?;

        let response = self
            .send_over_account_tunnel(
                &machine,
                &relay_origin,
                &machine_attach_key,
                &identity,
                method.clone(),
                path_and_query,
                Some(&device_token),
                body.clone(),
            )
            .await?;

        if response.status == 401 && from_cache {
            let store_for_evict = self.store.clone();
            let evict_id = machine.machine_id.clone();
            let _ =
                tokio::task::spawn_blocking(move || store_for_evict.evict_device_token(&evict_id))
                    .await;
            let (fresh_token, fresh_relay, fresh_machine, fresh_key, fresh_id, _) =
                self.ensure_account_device_token(true).await?;
            return self
                .send_over_account_tunnel(
                    &fresh_machine,
                    &fresh_relay,
                    &fresh_key,
                    &fresh_id,
                    method,
                    path_and_query,
                    Some(&fresh_token),
                    body,
                )
                .await;
        }

        Ok(response)
    }

    async fn connect_websocket_account(
        &self,
        path_and_query: &str,
    ) -> Result<CarWebSocket, CarError> {
        let (device_token, relay_origin, machine, machine_attach_key, identity, from_cache) =
            self.ensure_account_device_token(false).await?;

        match self
            .open_ws_over_account_tunnel(
                &machine,
                &relay_origin,
                &machine_attach_key,
                &identity,
                path_and_query,
                &device_token,
            )
            .await
        {
            Ok(ws) => Ok(ws),
            Err(err) if err.code == CarErrorCode::NotPermitted && from_cache => {
                let store_for_evict = self.store.clone();
                let evict_id = machine.machine_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    store_for_evict.evict_device_token(&evict_id)
                })
                .await;
                let (fresh_token, fresh_relay, fresh_machine, fresh_key, fresh_id, _) =
                    self.ensure_account_device_token(true).await?;
                self.open_ws_over_account_tunnel(
                    &fresh_machine,
                    &fresh_relay,
                    &fresh_key,
                    &fresh_id,
                    path_and_query,
                    &fresh_token,
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    async fn open_ws_over_account_tunnel(
        &self,
        machine: &CarAccountMachine,
        relay_origin: &str,
        machine_attach_key: &str,
        identity: &AttachIdentity,
        path_and_query: &str,
        device_token: &str,
    ) -> Result<CarWebSocket, CarError> {
        let pipe = self
            .open_account_pipe(machine, relay_origin, machine_attach_key, identity)
            .await?;
        let rel = if path_and_query.starts_with('/') {
            path_and_query.to_owned()
        } else {
            format!("/{path_and_query}")
        };
        let ws_url = format!("ws://localhost{rel}");
        let mut req = ws_url
            .into_client_request()
            .map_err(|_| CarError::invalid_request("invalid tunnel WebSocket URL"))?;
        let auth = HeaderValue::from_str(&format!("Bearer {device_token}"))
            .map_err(|_| CarError::invalid_request("invalid device bearer token"))?;
        req.headers_mut().insert(header::AUTHORIZATION, auth);
        let (socket, _) =
            tokio::time::timeout(TUNNEL_TIMEOUT, tokio_tungstenite::client_async(req, pipe))
                .await
                .map_err(|_| {
                    CarError::new(CarErrorCode::Timeout, "Tunnel WebSocket upgrade timed out.")
                })?
                .map_err(map_ws_connect_error)?;
        Ok(CarWebSocket::Tunnel(Box::new(socket)))
    }

    async fn ensure_account_device_token(
        &self,
        force_refresh: bool,
    ) -> Result<
        (
            String,
            String,
            CarAccountMachine,
            String,
            AttachIdentity,
            bool,
        ),
        CarError,
    > {
        let CarCredentials::Account {
            account_origin,
            relay_origin: account_relay,
            account_session_token,
            installation_id,
            device_name,
            holder_machine_id,
            machines,
            ..
        } = &self.credentials
        else {
            return Err(CarError::invalid_request("not in account mode"));
        };

        let machine = select_account_machine(
            machines,
            holder_machine_id.as_deref(),
            self.machine_override.as_deref(),
        )?
        .clone();

        let store_for_id = self.store.clone();
        let (pin_dir, identity) = tokio::task::spawn_blocking(move || {
            let dir = store_for_id.attach_dir()?;
            let id = store_for_id.load_or_generate_identity()?;
            Ok::<_, CarError>((dir, id))
        })
        .await
        .map_err(|e| CarError::store_failed(format!("identity worker failed: {e}")))??;

        // Fail closed before any grant or dial if the machine's announced key conflicts with our pin.
        let pin_dir_check = pin_dir.clone();
        let machine_id_check = machine.machine_id.clone();
        let epoch_check = machine.enrollment_epoch.clone();
        let key_check = machine.attach_public_key.clone();
        tokio::task::spawn_blocking(move || {
            attach_bridge::check_pin(&pin_dir_check, &machine_id_check, &epoch_check, &key_check)
        })
        .await
        .map_err(|e| CarError::store_failed(format!("pin check worker failed: {e}")))?
        .map_err(CarError::from_bridge)?;

        if !force_refresh {
            let store_for_cache = self.store.clone();
            let cache = tokio::task::spawn_blocking(move || store_for_cache.load_device_tokens())
                .await
                .map_err(|e| CarError::store_failed(format!("cache load worker failed: {e}")))??;
            if let Some(cached) = cache.get(&machine.machine_id, &machine.enrollment_epoch) {
                if cached.machine_attach_public_key == machine.attach_public_key {
                    let effective_relay = machine
                        .home_relay_origin
                        .as_deref()
                        .or(machine.relay_origin.as_deref())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&cached.relay_origin)
                        .to_owned();
                    return Ok((
                        cached.device_token.clone(),
                        effective_relay,
                        machine,
                        cached.machine_attach_public_key.clone(),
                        identity,
                        true,
                    ));
                }
            }
        }

        // A grant with the installation and key of the phone's own pairing would take over its device
        // record on the machine and end its token.
        let installation_id = format!("{installation_id}.car");
        // The machine lists that record beside the phone's, and each is revoked on its own.
        let device_label = device_name.as_ref().map_or_else(
            || CAR_DEVICE_LABEL.to_owned(),
            |phone| {
                let phone: String = phone.chars().take(MAX_PHONE_NAME).collect();
                format!("{} (car)", phone.trim_end())
            },
        );

        // 1. Request a short-lived pairing grant from the account server.
        let norm_account_origin = normalize_account_origin(account_origin)?;
        let grant_path = format!(
            "/api/account/v1/machines/{}/grants",
            encode_path_segment(&machine.machine_record_id)
        );
        let grant_url = join_base_and_path(&norm_account_origin, &grant_path)?;
        let grant_body = serde_json::to_vec(&GrantRequestBody {
            machine_record_id: &machine.machine_record_id,
            enrollment_epoch: &machine.enrollment_epoch,
            device_label: &device_label,
            installation_id: &installation_id,
            grant_scope: "machine",
            attach_public_key: &identity.public_key,
        })
        .map_err(|_| CarError::invalid_request("failed to serialize grant request"))?;

        let grant_resp = http_request_direct_url(
            Method::POST,
            &grant_url,
            Some(account_session_token),
            Some(grant_body),
            HTTP_TIMEOUT,
        )
        .await?;

        if grant_resp.status == 401 || grant_resp.status == 403 {
            return Err(CarError::not_permitted(
                "Account session expired or unauthorized.",
            ));
        }
        if !(200..300).contains(&grant_resp.status) {
            let (code, msg) = parse_refusal_code_and_message(&grant_resp.body);
            if code.as_deref() == Some("MACHINE_OFFLINE") {
                return Err(CarError::new(
                    CarErrorCode::MachineOffline,
                    msg.unwrap_or_else(|| "Target computer is offline.".into()),
                ));
            }
            return Err(CarError::bad_reply(
                grant_resp.status,
                msg.unwrap_or_else(|| format!("Machine grant failed ({})", grant_resp.status)),
            ));
        }

        let grant: GrantResponseBody = serde_json::from_slice(&grant_resp.body)
            .map_err(|_| CarError::bad_reply(grant_resp.status, "Invalid grant JSON response"))?;

        // Re-check pin against the grant's returned machineAttachPublicKey before dialing.
        let pin_dir_grant = pin_dir.clone();
        let machine_id_grant = machine.machine_id.clone();
        let epoch_grant = machine.enrollment_epoch.clone();
        let grant_key_check = grant.machine_attach_public_key.clone();
        tokio::task::spawn_blocking(move || {
            attach_bridge::check_pin(
                &pin_dir_grant,
                &machine_id_grant,
                &epoch_grant,
                &grant_key_check,
            )
        })
        .await
        .map_err(|e| CarError::store_failed(format!("pin check worker failed: {e}")))?
        .map_err(CarError::from_bridge)?;

        let preferred_relay = grant
            .home_relay_origin
            .as_deref()
            .or(grant.relay_origin.as_deref())
            .or(machine.home_relay_origin.as_deref())
            .or(machine.relay_origin.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(account_relay);
        let effective_relay = normalize_account_origin(preferred_relay)?;

        // 2. Open an encrypted Noise IK tunnel and redeem the pairing token via /api/v1/pair/exchange.
        let exchange_body = serde_json::to_vec(&PairExchangeRequestBody {
            code: &grant.pairing_token,
            device_name: &device_label,
            installation_id: &installation_id,
            attach_public_key: &identity.public_key,
        })
        .map_err(|_| CarError::invalid_request("failed to serialize pair exchange request"))?;

        let (exchange_resp, resolved_relay) = self
            .send_over_account_tunnel_with_relay(
                &machine,
                &effective_relay,
                &grant.machine_attach_public_key,
                &identity,
                Method::POST,
                "/api/v1/pair/exchange",
                None,
                Some(exchange_body),
            )
            .await?;

        if exchange_resp.status == 401 || exchange_resp.status == 403 {
            return Err(CarError::not_permitted("Device pairing exchange refused."));
        }
        if !(200..300).contains(&exchange_resp.status) {
            let (_, msg) = parse_refusal_code_and_message(&exchange_resp.body);
            return Err(CarError::bad_reply(
                exchange_resp.status,
                msg.unwrap_or_else(|| format!("Pair exchange failed ({})", exchange_resp.status)),
            ));
        }

        let exchanged: PairExchangeResponseBody = serde_json::from_slice(&exchange_resp.body)
            .map_err(|_| {
                CarError::bad_reply(exchange_resp.status, "Invalid pair exchange JSON response")
            })?;
        if exchanged.token.trim().is_empty() {
            return Err(CarError::bad_reply(
                exchange_resp.status,
                "Pair exchange returned empty device token",
            ));
        }

        // 3. Persist the cached device token, unless the phone got another key meanwhile: the
        //    machine gave it to this one.
        let cached = CachedDeviceToken {
            machine_id: machine.machine_id.clone(),
            enrollment_epoch: machine.enrollment_epoch.clone(),
            device_token: exchanged.token.clone(),
            relay_origin: resolved_relay.clone(),
            machine_attach_public_key: grant.machine_attach_public_key.clone(),
        };
        let store_for_save = self.store.clone();
        let used_key = identity.public_key.clone();
        tokio::task::spawn_blocking(move || {
            if store_for_save.load_or_generate_identity()?.public_key != used_key {
                return Ok(());
            }
            store_for_save.upsert_device_token(cached)
        })
        .await
        .map_err(|e| CarError::store_failed(format!("cache save worker failed: {e}")))??;

        Ok((
            exchanged.token,
            resolved_relay,
            machine,
            grant.machine_attach_public_key,
            identity,
            false,
        ))
    }

    async fn allocate_attach_session(
        &self,
        relay_origin: &str,
        machine_id: &str,
    ) -> Result<(String, String), CarError> {
        let CarCredentials::Account {
            account_session_token,
            ..
        } = &self.credentials
        else {
            return Err(CarError::invalid_request("not in account mode"));
        };

        let first_relay = normalize_account_origin(relay_origin)?;
        let (session_id, home_redirect) = self
            .allocate_attach_session_once(&first_relay, account_session_token, machine_id)
            .await?;

        if let Some(home) = home_redirect {
            let norm_home = normalize_account_origin(&home)?;
            if norm_home != first_relay {
                let (home_session_id, _) = self
                    .allocate_attach_session_once(&norm_home, account_session_token, machine_id)
                    .await?;
                return Ok((home_session_id, norm_home));
            }
        }

        Ok((session_id, first_relay))
    }

    async fn allocate_attach_session_once(
        &self,
        relay_origin: &str,
        account_session_token: &str,
        machine_id: &str,
    ) -> Result<(String, Option<String>), CarError> {
        let url = join_base_and_path(relay_origin, "/api/v1/attach/session")?;
        let body = serde_json::to_vec(&AllocateSessionRequestBody { machine_id })
            .map_err(|_| CarError::invalid_request("failed to encode attach session request"))?;
        let resp = http_request_direct_url(
            Method::POST,
            &url,
            Some(account_session_token),
            Some(body),
            HTTP_TIMEOUT,
        )
        .await?;

        if resp.status == 401 || resp.status == 403 {
            return Err(CarError::not_permitted(
                "Unauthorized to allocate attach session.",
            ));
        }
        if !(200..300).contains(&resp.status) {
            let (code, msg) = parse_refusal_code_and_message(&resp.body);
            if code.as_deref() == Some("MACHINE_OFFLINE") {
                return Err(CarError::new(
                    CarErrorCode::MachineOffline,
                    msg.unwrap_or_else(|| "Target computer is offline.".into()),
                ));
            }
            return Err(CarError::bad_reply(
                resp.status,
                msg.unwrap_or_else(|| {
                    format!("Attach session allocation failed ({})", resp.status)
                }),
            ));
        }

        let allocated: AllocateSessionResponseBody = serde_json::from_slice(&resp.body)
            .map_err(|_| CarError::bad_reply(resp.status, "Invalid attach session JSON"))?;
        if allocated.session_id.trim().is_empty() {
            return Err(CarError::bad_reply(
                resp.status,
                "Attach session response missing sessionId",
            ));
        }
        let home = allocated
            .home_relay_origin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Ok((allocated.session_id, home))
    }

    async fn open_account_pipe(
        &self,
        machine: &CarAccountMachine,
        relay_origin: &str,
        machine_attach_key: &str,
        identity: &AttachIdentity,
    ) -> Result<DuplexStream, CarError> {
        let (pipe, _) = self
            .open_account_pipe_with_relay(machine, relay_origin, machine_attach_key, identity)
            .await?;
        Ok(pipe)
    }

    async fn open_account_pipe_with_relay(
        &self,
        machine: &CarAccountMachine,
        relay_origin: &str,
        machine_attach_key: &str,
        identity: &AttachIdentity,
    ) -> Result<(DuplexStream, String), CarError> {
        ensure_rustls_provider();

        let store_for_dir = self.store.clone();
        let pin_dir = tokio::task::spawn_blocking(move || store_for_dir.attach_dir())
            .await
            .map_err(|e| CarError::store_failed(format!("attach dir worker failed: {e}")))??;

        // Check pin BEFORE allocating or dialing.
        let pin_dir_check = pin_dir.clone();
        let machine_id_check = machine.machine_id.clone();
        let epoch_check = machine.enrollment_epoch.clone();
        let key_check = machine_attach_key.to_owned();
        tokio::task::spawn_blocking(move || {
            attach_bridge::check_pin(&pin_dir_check, &machine_id_check, &epoch_check, &key_check)
        })
        .await
        .map_err(|e| CarError::store_failed(format!("pin check worker failed: {e}")))?
        .map_err(CarError::from_bridge)?;

        let (session_id, resolved_relay) = self
            .allocate_attach_session(relay_origin, &machine.machine_id)
            .await?;

        let secure = open_relay_noise_stream(
            &resolved_relay,
            &session_id,
            &machine.machine_id,
            &machine.enrollment_epoch,
            machine_attach_key,
            identity,
        )
        .await?;

        // Record pin AFTER the handshake proves the machine's static key.
        let machine_id_rec = machine.machine_id.clone();
        let epoch_rec = machine.enrollment_epoch.clone();
        let key_rec = machine_attach_key.to_owned();
        tokio::task::spawn_blocking(move || {
            attach_bridge::record_pin(&pin_dir, &machine_id_rec, &epoch_rec, &key_rec)
        })
        .await
        .map_err(|e| CarError::store_failed(format!("pin record worker failed: {e}")))?
        .map_err(CarError::from_bridge)?;

        Ok((attach_bridge::secure_byte_stream(secure), resolved_relay))
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_over_account_tunnel(
        &self,
        machine: &CarAccountMachine,
        relay_origin: &str,
        machine_attach_key: &str,
        identity: &AttachIdentity,
        method: Method,
        path_and_query: &str,
        bearer_token: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<HttpResponse, CarError> {
        let (resp, _) = self
            .send_over_account_tunnel_with_relay(
                machine,
                relay_origin,
                machine_attach_key,
                identity,
                method,
                path_and_query,
                bearer_token,
                body,
            )
            .await?;
        Ok(resp)
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_over_account_tunnel_with_relay(
        &self,
        machine: &CarAccountMachine,
        relay_origin: &str,
        machine_attach_key: &str,
        identity: &AttachIdentity,
        method: Method,
        path_and_query: &str,
        bearer_token: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<(HttpResponse, String), CarError> {
        let (pipe, resolved_relay) = self
            .open_account_pipe_with_relay(machine, relay_origin, machine_attach_key, identity)
            .await?;
        let uri = if path_and_query.starts_with('/') {
            path_and_query.to_owned()
        } else {
            format!("/{path_and_query}")
        };
        let request = build_http1_request(method, &uri, "localhost", bearer_token, body)?;
        let response = http1_exchange(pipe, request, HTTP_TIMEOUT).await?;
        Ok((response, resolved_relay))
    }
}

/// Dials the relay's opaque WebSocket and completes the Noise IK handshake.
///
/// Production relays always use `https://` -> `attach_bridge::open_authenticated_stream`
/// (`wss://{host}/tunnel/opaque/{sessionId}`). Loopback `http://127.0.0.1:<port>` is accepted
/// for local E2E testing against `attach_bridge::test_machine` or a loopback mock relay.
async fn open_relay_noise_stream(
    relay_origin: &str,
    session_id: &str,
    machine_id: &str,
    enrollment_epoch: &str,
    machine_attach_key: &str,
    identity: &AttachIdentity,
) -> Result<attach_bridge::TunnelStream, CarError> {
    let parsed =
        Url::parse(relay_origin).map_err(|_| CarError::invalid_request("invalid relay origin"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| CarError::invalid_request("relay origin missing host"))?;

    if parsed.scheme() == "https" {
        let params = StreamParams {
            machine_id: machine_id.to_owned(),
            session_id: session_id.to_owned(),
            enrollment_epoch: enrollment_epoch.to_owned(),
            pinned_machine_attach_public_key: machine_attach_key.to_owned(),
            relay_origin: Some(relay_origin.to_owned()),
            direct_ws_url: None,
        };
        return attach_bridge::open_authenticated_stream(&params, identity, TUNNEL_TIMEOUT)
            .await
            .map_err(CarError::from_bridge);
    }

    if parsed.scheme() == "http" && is_loopback_host(host) {
        if session_id == DIRECT_ATTACH_SESSION_ID {
            let params = StreamParams {
                machine_id: machine_id.to_owned(),
                session_id: DIRECT_ATTACH_SESSION_ID.to_owned(),
                enrollment_epoch: enrollment_epoch.to_owned(),
                pinned_machine_attach_public_key: machine_attach_key.to_owned(),
                relay_origin: None,
                direct_ws_url: Some(relay_origin.to_owned()),
            };
            return attach_bridge::open_authenticated_stream(&params, identity, TUNNEL_TIMEOUT)
                .await
                .map_err(CarError::from_bridge);
        }
        let authority = match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        let ws_url = format!(
            "ws://{authority}/tunnel/opaque/{}",
            encode_path_segment(session_id)
        );
        return tokio::time::timeout(TUNNEL_TIMEOUT, async {
            let (socket, _) = tokio_tungstenite::connect_async(ws_url.as_str())
                .await
                .map_err(|_| {
                    CarError::new(CarErrorCode::Unreachable, "Loopback relay unreachable.")
                })?;
            attach_opaque_session(
                socket,
                identity,
                machine_attach_key,
                machine_id,
                session_id,
                enrollment_epoch,
            )
            .await
            .map_err(map_attach_error)
        })
        .await
        .map_err(|_| CarError::new(CarErrorCode::Timeout, "Noise handshake timed out."))?;
    }

    Err(CarError::invalid_request(
        "relay origin must use https (http allowed only for loopback)",
    ))
}

fn map_ws_connect_error(error: WsError) -> CarError {
    match error {
        WsError::Http(resp) => {
            let status = resp.status().as_u16();
            if status == 401 || status == 403 {
                CarError::not_permitted("WebSocket connection unauthorized.")
            } else if status == 404 || status == 501 {
                CarError::new(
                    CarErrorCode::LiveUnavailable,
                    "Live Voice is not available on this computer.",
                )
            } else {
                CarError::bad_reply(status, format!("WebSocket upgrade failed ({status})"))
            }
        }
        other => CarError::new(
            CarErrorCode::Unreachable,
            format!("WebSocket connect failed: {other}"),
        ),
    }
}
