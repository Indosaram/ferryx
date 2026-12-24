//! Loopback-only browser login for the local remote web client.
//!
//! A trusted local caller (the desktop app, or a client holding a Bearer device or machine
//! token) mints a one-time ticket. The ticket travels to the browser only in a URL fragment
//! (`/__ferryx/web#ticket=...`), which browsers never send to a server or put in a `Referer`.
//! The bootstrap page scrubs the fragment from history and trades the ticket for a signed,
//! `HttpOnly; SameSite=Strict` session cookie with a `POST`, so no secret ever appears in a
//! query string, a server log line or the browser history.
//!
//! Every endpoint here, and every request authenticated by the cookie, must come from a
//! loopback peer, name the loopback listener literally in `Host` (which defeats DNS
//! rebinding), and carry no proxy or relay ingress header. State-changing cookie requests
//! additionally need a loopback `Origin` and the double-submit `X-Ferryx-Csrf` header.
//!
//! The signing key lives in `<data>/web-login-hmac.json`, is read once at startup and kept in
//! memory, so verifying a cookie never touches the disk. Rotating it revokes every browser
//! session at once without restarting the daemon and without touching paired Bearer tokens.
//!
//! The routes are assembled by [`web_login_router`]; mounting them on the gateway listener and
//! plugging [`extract_cookie_or_bearer`] into the token middleware happen in `server.rs`.

use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use parking_lot::{Mutex, RwLock};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

type HmacSha256 = Hmac<Sha256>;

/// File name of the persisted signing key inside the remote data directory.
pub const WEB_LOGIN_HMAC_FILE: &str = "web-login-hmac.json";

/// How long a minted login ticket stays redeemable.
pub const WEB_LOGIN_TICKET_TTL_SECS: u64 = 60;

/// Upper bound on unredeemed tickets, so a caller that mints without exchanging cannot grow
/// the store without limit.
pub const MAX_PENDING_WEB_LOGIN_TICKETS: usize = 256;

/// Idle lifetime of a browser session; every validated use slides it forward.
pub const WEB_SESSION_IDLE_TTL_SECS: u64 = 60 * 60;

/// Hard lifetime of a browser session, however actively it is used.
pub const WEB_SESSION_ABSOLUTE_TTL_SECS: u64 = 12 * 60 * 60;

/// Device id recorded for tickets the local desktop app mints for itself.
pub const LOCAL_DESKTOP_DEVICE_ID: &str = "local-desktop";

/// Device id recorded for tickets minted with the daemon's machine token.
pub const MACHINE_DEVICE_ID: &str = "machine";

/// Header carrying the double-submit CSRF token on cookie-authenticated writes.
pub const CSRF_HEADER: &str = "x-ferryx-csrf";

pub const WEB_LOGIN_TICKET_PATH: &str = "/api/v1/web-login/ticket";
pub const WEB_LOGIN_SESSION_PATH: &str = "/api/v1/web-login/session";
pub const WEB_LOGIN_ROTATE_PATH: &str = "/api/v1/web-login/rotate";
pub const WEB_LOGIN_LOGOUT_PATH: &str = "/api/v1/web-login/logout";
pub const WEB_BOOTSTRAP_PATH: &str = "/__ferryx/web";
pub const WEB_EXCHANGE_PATH: &str = "/__ferryx/web/exchange";

/// Headers that mark a request as forwarded by the relay tunnel or a proxy. The relay reaches
/// the gateway through a loopback socket, so the peer address alone cannot tell it apart from
/// a local browser; any of these headers disqualifies the request from loopback-only paths.
pub const RELAY_INGRESS_HEADERS: [&str; 7] = [
    "x-ferryx-relay-tunnel",
    "x-ferryx-pairing-peer",
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
];

const TICKET_BYTES: usize = 32;
const CSRF_NONCE_BYTES: usize = 32;
const HMAC_KEY_BYTES: usize = 32;
/// A base64url ticket of `TICKET_BYTES` is 43 characters; anything far longer is not ours.
const MAX_TICKET_INPUT_LEN: usize = 128;
const COOKIE_VERSION: &str = "v1";

/// The only script the bootstrap page runs. Its exact bytes are pinned by the page's CSP
/// hash, so any edit here changes the hash with it (see [`bootstrap_page_csp`]).
const BOOTSTRAP_SCRIPT: &str = r#"(() => {
  const ticket = new URLSearchParams(location.hash.slice(1)).get("ticket");
  history.replaceState(null, "", "/__ferryx/web");
  const fail = (message) => {
    document.getElementById("status").textContent = message;
  };
  if (!ticket) {
    fail("This sign-in link is missing its ticket. Open the browser from Ferryx again.");
    return;
  }
  fetch("/__ferryx/web/exchange", {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ ticket }),
  })
    .then((response) => {
      if (!response.ok) {
        throw new Error(String(response.status));
      }
      return response.json();
    })
    .then((session) => {
      sessionStorage.setItem("ferryx.webLogin.csrfToken", session.csrfToken);
      location.replace("/");
    })
    .catch(() => {
      fail("This sign-in link has expired or was already used. Open the browser from Ferryx again.");
    });
})();"#;

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes
}

/// Byte comparison whose running time depends only on the lengths.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

/// Source of wall-clock milliseconds, injectable so expiry is tested without sleeping.
pub trait WebLoginClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// The system wall clock.
pub struct SystemWebLoginClock;

impl WebLoginClock for SystemWebLoginClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}

/// The active cookie-signing key. There is deliberately one key: rotation must revoke every
/// outstanding cookie, so no previous key is kept for verification.
pub struct HmacKeyRing {
    key_id: u64,
    rotated_at_ms: u64,
    key: [u8; HMAC_KEY_BYTES],
}

impl std::fmt::Debug for HmacKeyRing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HmacKeyRing")
            .field("key_id", &self.key_id)
            .field("rotated_at_ms", &self.rotated_at_ms)
            .field("key", &"<redacted>")
            .finish()
    }
}

impl HmacKeyRing {
    fn generate(key_id: u64, rotated_at_ms: u64) -> Self {
        Self {
            key_id,
            rotated_at_ms,
            key: random_bytes::<HMAC_KEY_BYTES>(),
        }
    }

    pub fn key_id(&self) -> u64 {
        self.key_id
    }

    pub fn rotated_at_ms(&self) -> u64 {
        self.rotated_at_ms
    }

    fn mac(&self) -> HmacSha256 {
        HmacSha256::new_from_slice(&self.key).expect("HMAC-SHA256 accepts keys of any length")
    }

    fn to_persisted(&self) -> PersistedHmacKey {
        PersistedHmacKey {
            key_id: self.key_id,
            rotated_at_ms: self.rotated_at_ms,
            key: STANDARD.encode(self.key),
        }
    }

    fn from_persisted(persisted: PersistedHmacKey) -> std::io::Result<Self> {
        let invalid = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "web login signing key file holds an invalid key",
            )
        };
        let bytes = STANDARD
            .decode(persisted.key.as_bytes())
            .map_err(|_| invalid())?;
        let key: [u8; HMAC_KEY_BYTES] = bytes.try_into().map_err(|_| invalid())?;
        Ok(Self {
            key_id: persisted.key_id,
            rotated_at_ms: persisted.rotated_at_ms,
            key,
        })
    }
}

/// On-disk form of [`HmacKeyRing`]. No `Debug`: it holds the raw key.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedHmacKey {
    key_id: u64,
    rotated_at_ms: u64,
    key: String,
}

/// Path of the signing key file inside the remote data directory.
pub fn web_login_hmac_path(data_dir: &Path) -> PathBuf {
    data_dir.join(WEB_LOGIN_HMAC_FILE)
}

/// A freshly minted ticket. The ticket is a bearer secret for 60 seconds, so `Debug` hides it.
pub struct MintedTicket {
    pub ticket: String,
    pub expires_at_ms: u64,
}

impl std::fmt::Debug for MintedTicket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MintedTicket")
            .field("ticket", &"<redacted>")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketMintError {
    /// [`MAX_PENDING_WEB_LOGIN_TICKETS`] unexpired tickets are already outstanding.
    TooManyPending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketConsumeError {
    /// Never minted, already redeemed, or malformed.
    Unknown,
    Expired,
    /// Minted for a different loopback listener.
    WrongPort,
}

struct PendingTicket {
    device_id: String,
    expires_at_ms: u64,
    bound_port: u16,
}

/// Outstanding login tickets, keyed by the SHA-256 of the ticket so the store never holds a
/// redeemable secret.
#[derive(Default)]
pub struct WebLoginTicketStore {
    pending: Mutex<HashMap<[u8; 32], PendingTicket>>,
}

impl WebLoginTicketStore {
    fn ticket_hash(ticket: &str) -> [u8; 32] {
        Sha256::digest(ticket.as_bytes()).into()
    }

    pub fn mint(
        &self,
        device_id: &str,
        bound_port: u16,
        now_ms: u64,
    ) -> Result<MintedTicket, TicketMintError> {
        let ticket = URL_SAFE_NO_PAD.encode(random_bytes::<TICKET_BYTES>());
        let expires_at_ms = now_ms.saturating_add(WEB_LOGIN_TICKET_TTL_SECS * 1000);
        let mut pending = self.pending.lock();
        pending.retain(|_, entry| entry.expires_at_ms > now_ms);
        if pending.len() >= MAX_PENDING_WEB_LOGIN_TICKETS {
            return Err(TicketMintError::TooManyPending);
        }
        pending.insert(
            Self::ticket_hash(&ticket),
            PendingTicket {
                device_id: device_id.to_string(),
                expires_at_ms,
                bound_port,
            },
        );
        Ok(MintedTicket {
            ticket,
            expires_at_ms,
        })
    }

    /// Redeems `ticket` for the device it was minted for. The ticket is removed on the first
    /// attempt whatever the outcome, so an expired or misdirected ticket cannot be retried.
    pub fn consume(
        &self,
        ticket: &str,
        bound_port: u16,
        now_ms: u64,
    ) -> Result<String, TicketConsumeError> {
        if ticket.is_empty() || ticket.len() > MAX_TICKET_INPUT_LEN {
            return Err(TicketConsumeError::Unknown);
        }
        let entry = self
            .pending
            .lock()
            .remove(&Self::ticket_hash(ticket))
            .ok_or(TicketConsumeError::Unknown)?;
        if entry.expires_at_ms <= now_ms {
            return Err(TicketConsumeError::Expired);
        }
        if entry.bound_port != bound_port {
            return Err(TicketConsumeError::WrongPort);
        }
        Ok(entry.device_id)
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending.lock().len()
    }
}

/// The signed contents of a browser session cookie.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebSessionClaims {
    pub device_id: String,
    pub bound_port: u16,
    pub issued_at_ms: u64,
    /// Idle expiry, slid forward on every validated use and never past the absolute expiry.
    pub expires_at_ms: u64,
    pub absolute_expires_at_ms: u64,
    pub csrf_nonce: String,
}

impl std::fmt::Debug for WebSessionClaims {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebSessionClaims")
            .field("device_id", &self.device_id)
            .field("bound_port", &self.bound_port)
            .field("issued_at_ms", &self.issued_at_ms)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("absolute_expires_at_ms", &self.absolute_expires_at_ms)
            .field("csrf_nonce", &"<redacted>")
            .finish()
    }
}

impl WebSessionClaims {
    fn issue(device_id: String, bound_port: u16, now_ms: u64) -> Self {
        let absolute_expires_at_ms = now_ms.saturating_add(WEB_SESSION_ABSOLUTE_TTL_SECS * 1000);
        Self {
            device_id,
            bound_port,
            issued_at_ms: now_ms,
            expires_at_ms: now_ms
                .saturating_add(WEB_SESSION_IDLE_TTL_SECS * 1000)
                .min(absolute_expires_at_ms),
            absolute_expires_at_ms,
            csrf_nonce: URL_SAFE_NO_PAD.encode(random_bytes::<CSRF_NONCE_BYTES>()),
        }
    }

    /// The same session with its idle expiry slid forward from `now_ms`.
    pub fn renewed(&self, now_ms: u64) -> Self {
        Self {
            expires_at_ms: now_ms
                .saturating_add(WEB_SESSION_IDLE_TTL_SECS * 1000)
                .min(self.absolute_expires_at_ms),
            ..self.clone()
        }
    }
}

/// Name of the session cookie for the listener on `bound_port`.
///
/// RFC 6265 cookies are not isolated by port: every listener on `127.0.0.1` shares one cookie
/// jar, so a page served from another local port can see and overwrite these cookies. The port
/// suffix only keeps two Ferryx listeners from clobbering each other's cookie; it is not a
/// security boundary. The signature binds the port, sessions idle out after an hour, and
/// rotating the key revokes every cookie at once to bound what a leaked cookie is worth.
pub fn session_cookie_name(bound_port: u16) -> String {
    format!("ferryx_web_session_{bound_port}")
}

/// Name of the readable double-submit CSRF cookie paired with [`session_cookie_name`].
pub fn csrf_cookie_name(bound_port: u16) -> String {
    format!("ferryx_csrf_{bound_port}")
}

/// Signs `claims` as `v1.<key_id>.<payload_b64>.<sig_b64>`.
pub fn sign_session_cookie(ring: &HmacKeyRing, claims: &WebSessionClaims) -> String {
    let payload = URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(claims).expect("session claims always serialize to JSON"));
    let signed = format!("{COOKIE_VERSION}.{}.{payload}", ring.key_id);
    let mut mac = ring.mac();
    mac.update(signed.as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{signed}.{signature}")
}

/// Verifies a session cookie value. Returns `None` for a malformed, forged, rotated-out,
/// expired or other-port cookie; the caller must not say which.
pub fn verify_session_cookie(
    ring: &HmacKeyRing,
    value: &str,
    bound_port: u16,
    now_ms: u64,
) -> Option<WebSessionClaims> {
    let (signed, signature) = value.rsplit_once('.')?;
    let mut fields = signed.split('.');
    let (Some(version), Some(key_id), Some(payload), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return None;
    };
    if version != COOKIE_VERSION || key_id != ring.key_id.to_string() {
        return None;
    }
    let signature = URL_SAFE_NO_PAD.decode(signature.as_bytes()).ok()?;
    let mut mac = ring.mac();
    mac.update(signed.as_bytes());
    mac.verify_slice(&signature).ok()?;
    let payload = URL_SAFE_NO_PAD.decode(payload.as_bytes()).ok()?;
    let claims: WebSessionClaims = serde_json::from_slice(&payload).ok()?;
    let live = claims.bound_port == bound_port
        && claims.expires_at_ms > now_ms
        && claims.absolute_expires_at_ms > now_ms
        && claims.expires_at_ms <= claims.absolute_expires_at_ms;
    live.then_some(claims)
}

fn session_set_cookie(bound_port: u16, value: &str) -> String {
    format!(
        "{}={value}; HttpOnly; SameSite=Strict; Path=/; Max-Age={WEB_SESSION_IDLE_TTL_SECS}",
        session_cookie_name(bound_port)
    )
}

fn csrf_set_cookie(bound_port: u16, nonce: &str) -> String {
    format!(
        "{}={nonce}; SameSite=Strict; Path=/; Max-Age={WEB_SESSION_IDLE_TTL_SECS}",
        csrf_cookie_name(bound_port)
    )
}

fn cleared_cookies(bound_port: u16) -> [String; 2] {
    [
        format!(
            "{}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
            session_cookie_name(bound_port)
        ),
        format!(
            "{}=; SameSite=Strict; Path=/; Max-Age=0",
            csrf_cookie_name(bound_port)
        ),
    ]
}

/// The value of cookie `name` from the request's `Cookie` headers.
fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.trim().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackGuardError {
    NonLoopbackPeer,
    RelayIngress,
    HostMismatch,
    OriginMismatch,
}

/// The single value of `name`, or `None` when it is absent, repeated or not text.
fn single_header<'a>(headers: &'a HeaderMap, name: header::HeaderName) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()
}

/// Requires a request that a local browser sent straight to the loopback listener on
/// `bound_port`: a loopback peer, no relay or proxy header, a literal loopback `Host` for that
/// port and, with `require_origin`, the matching literal `http://` loopback `Origin`.
///
/// `Host` is compared literally rather than resolved, so a rebinding name such as
/// `127.0.0.1.nip.io` or a relay host never passes even though it points at this listener.
pub fn assert_strict_loopback_peer_and_host(
    peer_addr: SocketAddr,
    headers: &HeaderMap,
    bound_port: u16,
    require_origin: bool,
) -> Result<(), LoopbackGuardError> {
    if !peer_addr.ip().to_canonical().is_loopback() {
        return Err(LoopbackGuardError::NonLoopbackPeer);
    }
    if RELAY_INGRESS_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
    {
        return Err(LoopbackGuardError::RelayIngress);
    }
    let v4 = format!("127.0.0.1:{bound_port}");
    let v6 = format!("[::1]:{bound_port}");
    let host = single_header(headers, header::HOST).ok_or(LoopbackGuardError::HostMismatch)?;
    if host != v4 && host != v6 {
        return Err(LoopbackGuardError::HostMismatch);
    }
    if require_origin {
        let origin =
            single_header(headers, header::ORIGIN).ok_or(LoopbackGuardError::OriginMismatch)?;
        if origin != format!("http://{v4}") && origin != format!("http://{v6}") {
            return Err(LoopbackGuardError::OriginMismatch);
        }
    }
    Ok(())
}

/// How a gateway request was authenticated.
pub enum WebRequestAuth {
    /// An `Authorization: Bearer` token, still to be validated by the device store exactly as
    /// before cookie login existed.
    Bearer(String),
    /// A valid loopback browser session.
    Cookie(WebSessionClaims),
}

impl std::fmt::Debug for WebRequestAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => formatter.write_str("Bearer(<redacted>)"),
            Self::Cookie(claims) => formatter.debug_tuple("Cookie").field(claims).finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebAuthRejection {
    /// No usable credential; maps to `401`.
    Unauthorized,
    /// A valid cookie on a request that failed the Origin or CSRF check; maps to `403`.
    Forbidden,
}

impl WebAuthRejection {
    pub fn status(self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
        }
    }
}

fn is_state_changing(method: &Method) -> bool {
    *method == Method::POST
        || *method == Method::PUT
        || *method == Method::PATCH
        || *method == Method::DELETE
}

/// Authenticates a gateway request by Bearer token or, failing that, by the loopback session
/// cookie for `bound_port`.
///
/// A Bearer header always wins and passes through unchanged. The cookie is honoured only on a
/// strict loopback request (any relay header, non-loopback peer or foreign `Host` yields
/// `401`). Cookie-authenticated writes need a loopback `Origin` and an `X-Ferryx-Csrf` header
/// equal to the session's signed nonce; cookie-authenticated WebSocket upgrades need a loopback
/// `Host` and `Origin`. Neither the cookie nor the CSRF value ever appears in the result's
/// `Debug` output or in an error.
pub fn extract_cookie_or_bearer(
    peer_addr: SocketAddr,
    method: &Method,
    is_ws_upgrade: bool,
    headers: &HeaderMap,
    bound_port: u16,
    ring: &HmacKeyRing,
    now_ms: u64,
) -> Result<WebRequestAuth, WebAuthRejection> {
    if let Some(token) = super::server::extract_token(headers) {
        return Ok(WebRequestAuth::Bearer(token));
    }
    let cookie = read_cookie(headers, &session_cookie_name(bound_port))
        .ok_or(WebAuthRejection::Unauthorized)?;
    assert_strict_loopback_peer_and_host(peer_addr, headers, bound_port, false)
        .map_err(|_| WebAuthRejection::Unauthorized)?;
    let claims = verify_session_cookie(ring, &cookie, bound_port, now_ms)
        .ok_or(WebAuthRejection::Unauthorized)?;
    if is_ws_upgrade {
        assert_strict_loopback_peer_and_host(peer_addr, headers, bound_port, true)
            .map_err(|_| WebAuthRejection::Forbidden)?;
    } else if is_state_changing(method) {
        assert_strict_loopback_peer_and_host(peer_addr, headers, bound_port, true)
            .map_err(|_| WebAuthRejection::Forbidden)?;
        let presented = single_header(headers, header::HeaderName::from_static(CSRF_HEADER))
            .ok_or(WebAuthRejection::Forbidden)?;
        if !constant_time_eq(presented.as_bytes(), claims.csrf_nonce.as_bytes()) {
            return Err(WebAuthRejection::Forbidden);
        }
    }
    Ok(WebRequestAuth::Cookie(claims))
}

/// Signing key plus ticket store for one gateway process.
pub struct WebLoginService {
    ring: Arc<RwLock<HmacKeyRing>>,
    tickets: WebLoginTicketStore,
    key_path: Option<PathBuf>,
    clock: Arc<dyn WebLoginClock>,
    rotation: Mutex<()>,
}

impl WebLoginService {
    /// Loads the signing key from `key_path`, creating and persisting a fresh one when the file
    /// does not exist. A file that exists but cannot be parsed is an error rather than silently
    /// replaced.
    ///
    /// Blocking disk I/O: call it from `ferryx_foundation::blocking::run_blocking` or `spawn_blocking`.
    pub fn load_or_create(
        key_path: PathBuf,
        clock: Arc<dyn WebLoginClock>,
    ) -> std::io::Result<Self> {
        let ring = match std::fs::read(&key_path) {
            Ok(bytes) => {
                let persisted: PersistedHmacKey = serde_json::from_slice(&bytes)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                HmacKeyRing::from_persisted(persisted)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let ring = HmacKeyRing::generate(1, clock.now_ms());
                super::auth::write_private_json(&key_path, &ring.to_persisted())?;
                ring
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            ring: Arc::new(RwLock::new(ring)),
            tickets: WebLoginTicketStore::default(),
            key_path: Some(key_path),
            clock,
            rotation: Mutex::new(()),
        })
    }

    /// A service whose key is never persisted, for tests.
    #[cfg(test)]
    fn ephemeral(clock: Arc<dyn WebLoginClock>) -> Self {
        Self {
            ring: Arc::new(RwLock::new(HmacKeyRing::generate(1, clock.now_ms()))),
            tickets: WebLoginTicketStore::default(),
            key_path: None,
            clock,
            rotation: Mutex::new(()),
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    pub fn active_key_id(&self) -> u64 {
        self.ring.read().key_id
    }

    /// Replaces the signing key with a new random one, revoking every browser session
    /// immediately, and persists it. Returns the new key id.
    ///
    /// The in-memory key is swapped before the write, so revocation holds even if persisting
    /// fails (the error is still returned; after a restart the old key would be reloaded).
    /// Blocking disk I/O: call it from `ferryx_foundation::blocking::run_blocking` or `spawn_blocking`.
    pub fn rotate_key(&self) -> std::io::Result<u64> {
        let _rotation = self.rotation.lock();
        let next_id = self.ring.read().key_id.saturating_add(1);
        let next = HmacKeyRing::generate(next_id, self.clock.now_ms());
        let persisted = next.to_persisted();
        *self.ring.write() = next;
        if let Some(path) = &self.key_path {
            super::auth::write_private_json(path, &persisted)?;
        }
        Ok(next_id)
    }

    /// Mints a one-time login ticket for `device_id` on the listener at `bound_port`.
    pub fn mint_ticket(
        &self,
        device_id: &str,
        bound_port: u16,
    ) -> Result<MintedTicket, TicketMintError> {
        self.tickets
            .mint(device_id, bound_port, self.clock.now_ms())
    }

    /// [`extract_cookie_or_bearer`] against the active key and the current time. Never touches
    /// the disk.
    pub fn authenticate_request(
        &self,
        peer_addr: SocketAddr,
        method: &Method,
        is_ws_upgrade: bool,
        headers: &HeaderMap,
        bound_port: u16,
    ) -> Result<WebRequestAuth, WebAuthRejection> {
        let now_ms = self.clock.now_ms();
        let ring = self.ring.read();
        extract_cookie_or_bearer(
            peer_addr,
            method,
            is_ws_upgrade,
            headers,
            bound_port,
            &ring,
            now_ms,
        )
    }
}

/// The URL that opens the bootstrap page with `ticket` in its fragment.
pub fn web_login_launch_url(bound_port: u16, ticket: &str) -> String {
    format!("http://127.0.0.1:{bound_port}{WEB_BOOTSTRAP_PATH}#ticket={ticket}")
}

/// Resolves a Bearer token to the device it authenticates.
pub trait WebLoginBearerAuthority: Send + Sync {
    fn device_for_bearer(&self, token: &str) -> Option<String>;
}

impl WebLoginBearerAuthority for super::auth::AuthManager {
    fn device_for_bearer(&self, token: &str) -> Option<String> {
        if let Ok(device) = self.validate_token(token) {
            return Some(device.id);
        }
        self.validate_machine_token(token)
            .ok()
            .map(|()| MACHINE_DEVICE_ID.to_string())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExchangeRequest {
    ticket: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TicketResponse {
    ticket: String,
    expires_at_ms: u64,
    launch_url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionResponse<'a> {
    authenticated: bool,
    mode: &'static str,
    device_id: &'a str,
    csrf_token: &'a str,
    expires_at_ms: u64,
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn reject(status: StatusCode, message: &'static str) -> Response {
    no_store((status, message).into_response())
}

fn guard_rejection(error: LoopbackGuardError) -> Response {
    let message = match error {
        LoopbackGuardError::NonLoopbackPeer => "Browser login is only available from this computer",
        LoopbackGuardError::RelayIngress => "Browser login is not available through the relay",
        LoopbackGuardError::HostMismatch => "Host must be the loopback listener",
        LoopbackGuardError::OriginMismatch => "Origin must be the loopback listener",
    };
    reject(StatusCode::FORBIDDEN, message)
}

fn json_no_store<T: Serialize>(status: StatusCode, body: &T) -> Response {
    no_store((status, axum::Json(body)).into_response())
}

fn append_set_cookies<'a>(
    mut response: Response,
    cookies: impl IntoIterator<Item = &'a str>,
) -> Response {
    for cookie in cookies {
        let Ok(value) = HeaderValue::from_str(cookie) else {
            return reject(StatusCode::INTERNAL_SERVER_ERROR, "Could not encode cookie");
        };
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

fn session_response(ring: &HmacKeyRing, claims: &WebSessionClaims) -> Response {
    let cookie = sign_session_cookie(ring, claims);
    let response = json_no_store(
        StatusCode::OK,
        &SessionResponse {
            authenticated: true,
            mode: "cookie",
            device_id: &claims.device_id,
            csrf_token: &claims.csrf_nonce,
            expires_at_ms: claims.expires_at_ms,
        },
    );
    append_set_cookies(
        response,
        [
            session_set_cookie(claims.bound_port, &cookie).as_str(),
            csrf_set_cookie(claims.bound_port, &claims.csrf_nonce).as_str(),
        ],
    )
}

/// The content security policy of the bootstrap page, pinning its one inline script by hash.
pub fn bootstrap_page_csp() -> String {
    let hash = STANDARD.encode(Sha256::digest(BOOTSTRAP_SCRIPT.as_bytes()));
    format!(
        "default-src 'none'; script-src 'sha256-{hash}'; connect-src 'self'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )
}

fn bootstrap_page_html() -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"referrer\" content=\"no-referrer\"><title>Ferryx</title></head>\
         <body><p id=\"status\">Signing in to Ferryx...</p><script>{BOOTSTRAP_SCRIPT}</script>\
         </body></html>"
    )
}

fn query_names_ticket(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes()).any(|(name, _)| name == "ticket")
    })
}

/// Shared state of the web login routes for one loopback listener.
#[derive(Clone)]
pub struct WebLoginRouteState {
    pub service: Arc<WebLoginService>,
    pub authority: Arc<dyn WebLoginBearerAuthority>,
    pub bound_port: u16,
}

impl WebLoginRouteState {
    fn bearer_device(&self, headers: &HeaderMap) -> Result<String, Response> {
        let token = super::server::extract_token(headers)
            .ok_or_else(|| reject(StatusCode::UNAUTHORIZED, "Missing auth token"))?;
        self.authority
            .device_for_bearer(&token)
            .ok_or_else(|| reject(StatusCode::UNAUTHORIZED, "Invalid or revoked token"))
    }

    /// `POST /api/v1/web-login/ticket`.
    pub fn mint_ticket_response(&self, peer_addr: SocketAddr, headers: &HeaderMap) -> Response {
        if let Err(error) =
            assert_strict_loopback_peer_and_host(peer_addr, headers, self.bound_port, false)
        {
            return guard_rejection(error);
        }
        let device_id = match self.bearer_device(headers) {
            Ok(device_id) => device_id,
            Err(response) => return response,
        };
        match self.service.mint_ticket(&device_id, self.bound_port) {
            Ok(minted) => {
                let launch_url = web_login_launch_url(self.bound_port, &minted.ticket);
                json_no_store(
                    StatusCode::OK,
                    &TicketResponse {
                        ticket: minted.ticket,
                        expires_at_ms: minted.expires_at_ms,
                        launch_url,
                    },
                )
            }
            Err(TicketMintError::TooManyPending) => reject(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many pending browser login tickets",
            ),
        }
    }

    /// `GET /__ferryx/web`.
    pub fn bootstrap_page_response(
        &self,
        peer_addr: SocketAddr,
        headers: &HeaderMap,
        query: Option<&str>,
    ) -> Response {
        if let Err(error) =
            assert_strict_loopback_peer_and_host(peer_addr, headers, self.bound_port, false)
        {
            return guard_rejection(error);
        }
        if query_names_ticket(query) {
            return reject(
                StatusCode::BAD_REQUEST,
                "Login tickets are accepted only in the URL fragment",
            );
        }
        let mut response = no_store(bootstrap_page_html().into_response());
        let response_headers = response.headers_mut();
        response_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        response_headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        response_headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        response_headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
        match HeaderValue::from_str(&bootstrap_page_csp()) {
            Ok(csp) => {
                response_headers.insert(header::CONTENT_SECURITY_POLICY, csp);
                response
            }
            Err(_) => reject(StatusCode::INTERNAL_SERVER_ERROR, "Could not encode CSP"),
        }
    }

    /// `POST /__ferryx/web/exchange`.
    pub fn exchange_response(
        &self,
        peer_addr: SocketAddr,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Response {
        if let Err(error) =
            assert_strict_loopback_peer_and_host(peer_addr, headers, self.bound_port, true)
        {
            return guard_rejection(error);
        }
        let Ok(request) = serde_json::from_slice::<ExchangeRequest>(body) else {
            return reject(
                StatusCode::BAD_REQUEST,
                "Expected a JSON body with a ticket",
            );
        };
        let now_ms = self.service.now_ms();
        let device_id = match self
            .service
            .tickets
            .consume(&request.ticket, self.bound_port, now_ms)
        {
            Ok(device_id) => device_id,
            Err(_) => {
                return reject(
                    StatusCode::UNAUTHORIZED,
                    "Login ticket is invalid, expired or already used",
                )
            }
        };
        let claims = WebSessionClaims::issue(device_id, self.bound_port, now_ms);
        let ring = self.service.ring.read();
        session_response(&ring, &claims)
    }

    /// `GET /api/v1/web-login/session`. A valid cookie is re-issued with its idle expiry slid
    /// forward.
    pub fn session_status_response(&self, peer_addr: SocketAddr, headers: &HeaderMap) -> Response {
        if let Err(error) =
            assert_strict_loopback_peer_and_host(peer_addr, headers, self.bound_port, false)
        {
            return guard_rejection(error);
        }
        let now_ms = self.service.now_ms();
        let ring = self.service.ring.read();
        let claims = read_cookie(headers, &session_cookie_name(self.bound_port))
            .and_then(|cookie| verify_session_cookie(&ring, &cookie, self.bound_port, now_ms));
        match claims {
            Some(claims) => session_response(&ring, &claims.renewed(now_ms)),
            None => reject(StatusCode::UNAUTHORIZED, "No browser session"),
        }
    }

    /// `POST /api/v1/web-login/logout`.
    pub fn logout_response(&self, peer_addr: SocketAddr, headers: &HeaderMap) -> Response {
        if let Err(error) =
            assert_strict_loopback_peer_and_host(peer_addr, headers, self.bound_port, true)
        {
            return guard_rejection(error);
        }
        let [session, csrf] = cleared_cookies(self.bound_port);
        append_set_cookies(
            no_store(StatusCode::NO_CONTENT.into_response()),
            [session.as_str(), csrf.as_str()],
        )
    }

    /// Authorizes `POST /api/v1/web-login/rotate`: a strict loopback request with a valid
    /// Bearer token.
    pub fn authorize_rotation(
        &self,
        peer_addr: SocketAddr,
        headers: &HeaderMap,
    ) -> Result<(), Response> {
        assert_strict_loopback_peer_and_host(peer_addr, headers, self.bound_port, false)
            .map_err(guard_rejection)?;
        self.bearer_device(headers).map(|_| ())
    }
}

async fn mint_ticket_route(
    State(state): State<WebLoginRouteState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    state.mint_ticket_response(peer_addr, &headers)
}

async fn bootstrap_route(
    State(state): State<WebLoginRouteState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    state.bootstrap_page_response(peer_addr, &headers, uri.query())
}

async fn exchange_route(
    State(state): State<WebLoginRouteState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.exchange_response(peer_addr, &headers, &body)
}

async fn session_route(
    State(state): State<WebLoginRouteState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    state.session_status_response(peer_addr, &headers)
}

async fn logout_route(
    State(state): State<WebLoginRouteState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    state.logout_response(peer_addr, &headers)
}

async fn rotate_route(
    State(state): State<WebLoginRouteState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = state.authorize_rotation(peer_addr, &headers) {
        return response;
    }
    let service = state.service.clone();
    match tokio::task::spawn_blocking(move || service.rotate_key()).await {
        Ok(Ok(key_id)) => json_no_store(
            StatusCode::OK,
            &serde_json::json!({ "rotated": true, "keyId": key_id }),
        ),
        Ok(Err(error)) => {
            tracing::warn!(%error, "web login key rotated in memory but not persisted");
            reject(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Signing key rotated but could not be saved",
            )
        }
        Err(_) => reject(StatusCode::INTERNAL_SERVER_ERROR, "Key rotation failed"),
    }
}

/// The web login routes for the loopback listener described by `state`. The server must be
/// served with `into_make_service_with_connect_info::<SocketAddr>()` so the peer is known.
pub fn web_login_router(state: WebLoginRouteState) -> Router {
    Router::new()
        .route(WEB_LOGIN_TICKET_PATH, post(mint_ticket_route))
        .route(WEB_BOOTSTRAP_PATH, get(bootstrap_route))
        .route(WEB_EXCHANGE_PATH, post(exchange_route))
        .route(WEB_LOGIN_SESSION_PATH, get(session_route))
        .route(WEB_LOGIN_ROTATE_PATH, post(rotate_route))
        .route(WEB_LOGIN_LOGOUT_PATH, post(logout_route))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PORT: u16 = 47_123;
    const START_MS: u64 = 1_800_000_000_000;
    const DEVICE_TOKEN: &str = "test-device-bearer";
    const DEVICE_ID: &str = "device-1";

    struct ManualClock(AtomicU64);

    impl ManualClock {
        fn advance_secs(&self, secs: u64) {
            self.0.fetch_add(secs * 1000, Ordering::SeqCst);
        }
    }

    impl WebLoginClock for ManualClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    struct FakeAuthority;

    impl WebLoginBearerAuthority for FakeAuthority {
        fn device_for_bearer(&self, token: &str) -> Option<String> {
            (token == DEVICE_TOKEN).then(|| DEVICE_ID.to_string())
        }
    }

    fn fixture() -> (WebLoginRouteState, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock(AtomicU64::new(START_MS)));
        let service = WebLoginService::ephemeral(clock.clone());
        let state = WebLoginRouteState {
            service: Arc::new(service),
            authority: Arc::new(FakeAuthority),
            bound_port: PORT,
        };
        (state, clock)
    }

    fn loopback() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 50_000))
    }

    fn lan_peer() -> SocketAddr {
        "192.168.1.50:50000".parse().unwrap()
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    const HOST: &str = "127.0.0.1:47123";
    const ORIGIN: &str = "http://127.0.0.1:47123";
    const BEARER: &str = "Bearer test-device-bearer";

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn header_text(response: &Response, name: header::HeaderName) -> String {
        response
            .headers()
            .get(name)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    fn set_cookies(response: &Response) -> Vec<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect()
    }

    /// `name=value` of the `Set-Cookie` header naming `name`.
    fn cookie_pair(cookies: &[String], name: &str) -> String {
        cookies
            .iter()
            .find(|cookie| cookie.starts_with(&format!("{name}=")))
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    fn mint(state: &WebLoginRouteState) -> String {
        state
            .service
            .mint_ticket(DEVICE_ID, PORT)
            .expect("ticket store has room")
            .ticket
    }

    fn exchange(state: &WebLoginRouteState, ticket: &str) -> Response {
        let body = serde_json::to_vec(&serde_json::json!({ "ticket": ticket })).unwrap();
        state.exchange_response(
            loopback(),
            &headers(&[("host", HOST), ("origin", ORIGIN)]),
            &body,
        )
    }

    /// Exchanges a fresh ticket and returns the session and CSRF `name=value` pairs.
    fn login(state: &WebLoginRouteState) -> (String, String) {
        let response = exchange(state, &mint(state));
        assert_eq!(response.status(), StatusCode::OK);
        let cookies = set_cookies(&response);
        (
            cookie_pair(&cookies, &session_cookie_name(PORT)),
            cookie_pair(&cookies, &csrf_cookie_name(PORT)),
        )
    }

    fn pair_value(pair: &str) -> &str {
        pair.split_once('=').unwrap().1
    }

    #[tokio::test]
    async fn full_lifecycle_mint_bootstrap_exchange_session_csrf_logout_rotate() {
        let (state, _clock) = fixture();

        // Mint: loopback + Bearer, fragment-only launch URL, never cached.
        let minted = state.mint_ticket_response(
            loopback(),
            &headers(&[("host", HOST), ("authorization", BEARER)]),
        );
        assert_eq!(minted.status(), StatusCode::OK);
        assert_eq!(header_text(&minted, header::CACHE_CONTROL), "no-store");
        let minted = body_json(minted).await;
        let ticket = minted["ticket"].as_str().unwrap().to_string();
        assert_eq!(ticket.len(), 43, "256-bit base64url ticket");
        assert_eq!(
            minted["expiresAtMs"].as_u64().unwrap(),
            START_MS + WEB_LOGIN_TICKET_TTL_SECS * 1000
        );
        let launch_url = minted["launchUrl"].as_str().unwrap();
        assert_eq!(
            launch_url,
            format!("http://127.0.0.1:{PORT}/__ferryx/web#ticket={ticket}")
        );
        assert!(!launch_url.contains('?'));

        // Bootstrap page: no-store, no-referrer, CSP pinned to the exact inline script.
        let page = state.bootstrap_page_response(loopback(), &headers(&[("host", HOST)]), None);
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(header_text(&page, header::CACHE_CONTROL), "no-store");
        assert_eq!(header_text(&page, header::REFERRER_POLICY), "no-referrer");
        let csp = header_text(&page, header::CONTENT_SECURITY_POLICY);
        let html = body_text(page).await;
        let script = html
            .split_once("<script>")
            .unwrap()
            .1
            .split_once("</script>")
            .unwrap()
            .0;
        let expected_hash = STANDARD.encode(Sha256::digest(script.as_bytes()));
        assert!(csp.contains(&format!("script-src 'sha256-{expected_hash}'")));
        assert_eq!(
            html.matches("<script").count(),
            1,
            "exactly one inline script"
        );
        let scrub = script
            .find("history.replaceState(null, \"\", \"/__ferryx/web\")")
            .unwrap();
        let fetch = script.find("fetch(\"/__ferryx/web/exchange\"").unwrap();
        assert!(scrub < fetch, "fragment is scrubbed before any request");
        assert!(script.contains("credentials: \"same-origin\""));
        assert!(script.contains("location.replace(\"/\")"));
        assert!(script.contains("sessionStorage.setItem(\"ferryx.webLogin.csrfToken\""));

        // Exchange: two cookies, host-only, HttpOnly session, readable CSRF.
        let exchanged = exchange(&state, &ticket);
        assert_eq!(exchanged.status(), StatusCode::OK);
        assert_eq!(header_text(&exchanged, header::CACHE_CONTROL), "no-store");
        let cookies = set_cookies(&exchanged);
        assert_eq!(cookies.len(), 2);
        let session_header = cookies
            .iter()
            .find(|cookie| cookie.starts_with(&session_cookie_name(PORT)))
            .unwrap();
        assert!(session_header.ends_with("; HttpOnly; SameSite=Strict; Path=/; Max-Age=3600"));
        let csrf_header = cookies
            .iter()
            .find(|cookie| cookie.starts_with(&csrf_cookie_name(PORT)))
            .unwrap();
        assert!(csrf_header.ends_with("; SameSite=Strict; Path=/; Max-Age=3600"));
        assert!(!csrf_header.contains("HttpOnly"));
        assert!(cookies
            .iter()
            .all(|cookie| !cookie.to_ascii_lowercase().contains("domain")));
        let session_pair = cookie_pair(&cookies, &session_cookie_name(PORT));
        let csrf_pair = cookie_pair(&cookies, &csrf_cookie_name(PORT));
        assert!(pair_value(&session_pair).starts_with("v1.1."));
        let exchanged = body_json(exchanged).await;
        assert_eq!(
            exchanged["csrfToken"].as_str().unwrap(),
            pair_value(&csrf_pair)
        );

        // Session status from an empty browser storage: the cookie alone authenticates.
        let session = state.session_status_response(
            loopback(),
            &headers(&[("host", HOST), ("cookie", session_pair.as_str())]),
        );
        assert_eq!(session.status(), StatusCode::OK);
        assert_eq!(header_text(&session, header::CACHE_CONTROL), "no-store");
        let session = body_json(session).await;
        assert_eq!(session["authenticated"], true);
        assert_eq!(session["mode"], "cookie");
        assert_eq!(session["deviceId"], DEVICE_ID);
        assert_eq!(
            session["csrfToken"].as_str().unwrap(),
            pair_value(&csrf_pair)
        );
        assert_eq!(
            session["expiresAtMs"].as_u64().unwrap(),
            START_MS + WEB_SESSION_IDLE_TTL_SECS * 1000
        );

        // CSRF-protected write with the cookie.
        let write = state.service.authenticate_request(
            loopback(),
            &Method::POST,
            false,
            &headers(&[
                ("host", HOST),
                ("origin", ORIGIN),
                ("cookie", format!("{session_pair}; {csrf_pair}").as_str()),
                (CSRF_HEADER, pair_value(&csrf_pair)),
            ]),
            PORT,
        );
        match write {
            Ok(WebRequestAuth::Cookie(claims)) => assert_eq!(claims.device_id, DEVICE_ID),
            other => panic!("expected a cookie session, got {other:?}"),
        }

        // Logout clears both cookies.
        let logout =
            state.logout_response(loopback(), &headers(&[("host", HOST), ("origin", ORIGIN)]));
        assert_eq!(logout.status(), StatusCode::NO_CONTENT);
        let cleared = set_cookies(&logout);
        assert_eq!(cleared.len(), 2);
        assert!(cleared.iter().all(|cookie| cookie.ends_with("Max-Age=0")));

        // Rotation revokes the still-valid cookie immediately.
        state
            .authorize_rotation(
                loopback(),
                &headers(&[("host", HOST), ("authorization", BEARER)]),
            )
            .unwrap();
        assert_eq!(state.service.rotate_key().unwrap(), 2);
        let after_rotation = state.session_status_response(
            loopback(),
            &headers(&[("host", HOST), ("cookie", session_pair.as_str())]),
        );
        assert_eq!(after_rotation.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn mint_requires_loopback_and_valid_bearer() {
        let (state, _clock) = fixture();
        let missing = state.mint_ticket_response(loopback(), &headers(&[("host", HOST)]));
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        let wrong = state.mint_ticket_response(
            loopback(),
            &headers(&[("host", HOST), ("authorization", "Bearer nope")]),
        );
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        let lan = state.mint_ticket_response(
            lan_peer(),
            &headers(&[("host", HOST), ("authorization", BEARER)]),
        );
        assert_eq!(lan.status(), StatusCode::FORBIDDEN);
        let relayed = state.mint_ticket_response(
            loopback(),
            &headers(&[
                ("host", HOST),
                ("authorization", BEARER),
                ("x-ferryx-relay-tunnel", "1"),
            ]),
        );
        assert_eq!(relayed.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn ticket_replay_is_rejected() {
        let (state, _clock) = fixture();
        let ticket = mint(&state);
        assert_eq!(exchange(&state, &ticket).status(), StatusCode::OK);
        assert_eq!(exchange(&state, &ticket).status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn expired_ticket_is_rejected_and_consumed() {
        let (state, clock) = fixture();
        let ticket = mint(&state);
        clock.advance_secs(61);
        assert_eq!(exchange(&state, &ticket).status(), StatusCode::UNAUTHORIZED);
        assert_eq!(state.service.tickets.pending_len(), 0);
    }

    #[test]
    fn ticket_for_another_listener_is_rejected() {
        let (state, _clock) = fixture();
        let ticket = state
            .service
            .mint_ticket(DEVICE_ID, PORT + 1)
            .unwrap()
            .ticket;
        assert_eq!(exchange(&state, &ticket).status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn pending_ticket_cap_returns_429_until_expired_tickets_are_pruned() {
        let (state, clock) = fixture();
        for _ in 0..MAX_PENDING_WEB_LOGIN_TICKETS {
            mint(&state);
        }
        let overflow = state.mint_ticket_response(
            loopback(),
            &headers(&[("host", HOST), ("authorization", BEARER)]),
        );
        assert_eq!(overflow.status(), StatusCode::TOO_MANY_REQUESTS);
        clock.advance_secs(WEB_LOGIN_TICKET_TTL_SECS);
        assert!(state.service.mint_ticket(DEVICE_ID, PORT).is_ok());
        assert_eq!(state.service.tickets.pending_len(), 1);
    }

    #[test]
    fn bootstrap_rejects_query_ticket() {
        let (state, _clock) = fixture();
        let host_only = headers(&[("host", HOST)]);
        for query in ["ticket=abc", "x=1&ticket=", "ticket"] {
            let response = state.bootstrap_page_response(loopback(), &host_only, Some(query));
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        }
        let unrelated = state.bootstrap_page_response(loopback(), &host_only, Some("x=1"));
        assert_eq!(unrelated.status(), StatusCode::OK);
    }

    #[test]
    fn foreign_hosts_are_forbidden() {
        let (state, _clock) = fixture();
        let (session_pair, _) = login(&state);
        for bad_host in [
            "evil.example:1234".to_string(),
            "relay.ferryx.dev".to_string(),
            format!("rebind.evil.test:{PORT}"),
            format!("127.0.0.1.nip.io:{PORT}"),
            format!("localhost:{PORT}"),
            format!("127.0.0.1:{}", PORT + 1),
            "127.0.0.1".to_string(),
        ] {
            let response = state.session_status_response(
                loopback(),
                &headers(&[
                    ("host", bad_host.as_str()),
                    ("cookie", session_pair.as_str()),
                ]),
            );
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{bad_host}");
        }
        let ipv6 = state.session_status_response(
            "[::1]:50000".parse().unwrap(),
            &headers(&[
                ("host", format!("[::1]:{PORT}").as_str()),
                ("cookie", session_pair.as_str()),
            ]),
        );
        assert_eq!(ipv6.status(), StatusCode::OK);
        let duplicated = state.session_status_response(
            loopback(),
            &headers(&[
                ("host", HOST),
                ("host", "evil.example"),
                ("cookie", session_pair.as_str()),
            ]),
        );
        assert_eq!(duplicated.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn cross_origin_exchange_is_forbidden() {
        let (state, _clock) = fixture();
        let ticket = mint(&state);
        let body = serde_json::to_vec(&serde_json::json!({ "ticket": ticket })).unwrap();
        for bad_origin in [
            "https://evil.example",
            "null",
            "https://127.0.0.1:47123",
            "http://localhost:47123",
        ] {
            let response = state.exchange_response(
                loopback(),
                &headers(&[("host", HOST), ("origin", bad_origin)]),
                &body,
            );
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{bad_origin}");
        }
        let missing = state.exchange_response(loopback(), &headers(&[("host", HOST)]), &body);
        assert_eq!(missing.status(), StatusCode::FORBIDDEN);
        // A rejected request never reached the store, so the ticket still works.
        assert_eq!(exchange(&state, &ticket).status(), StatusCode::OK);
    }

    #[test]
    fn non_loopback_peer_and_relay_headers_are_refused() {
        let (state, _clock) = fixture();
        let (session_pair, _) = login(&state);
        let lan = state.session_status_response(
            lan_peer(),
            &headers(&[("host", HOST), ("cookie", session_pair.as_str())]),
        );
        assert_eq!(lan.status(), StatusCode::FORBIDDEN);
        for relay_header in RELAY_INGRESS_HEADERS {
            let response = state.session_status_response(
                loopback(),
                &headers(&[
                    ("host", HOST),
                    ("cookie", session_pair.as_str()),
                    (relay_header, "1"),
                ]),
            );
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{relay_header}");
        }

        // The middleware hook refuses the cookie outright on the same requests.
        let ring = state.service.ring.read();
        let now_ms = state.service.now_ms();
        let relayed = extract_cookie_or_bearer(
            loopback(),
            &Method::GET,
            false,
            &headers(&[
                ("host", HOST),
                ("cookie", session_pair.as_str()),
                ("x-ferryx-relay-tunnel", "1"),
            ]),
            PORT,
            &ring,
            now_ms,
        );
        assert_eq!(relayed.unwrap_err(), WebAuthRejection::Unauthorized);
        let remote = extract_cookie_or_bearer(
            lan_peer(),
            &Method::GET,
            false,
            &headers(&[("host", HOST), ("cookie", session_pair.as_str())]),
            PORT,
            &ring,
            now_ms,
        );
        assert_eq!(remote.unwrap_err(), WebAuthRejection::Unauthorized);
    }

    #[test]
    fn cookie_writes_need_matching_csrf_and_origin() {
        let (state, _clock) = fixture();
        let (session_pair, csrf_pair) = login(&state);
        let csrf = pair_value(&csrf_pair).to_string();
        let write = |extra: &[(&'static str, &str)]| {
            let mut map = headers(&[("host", HOST), ("cookie", session_pair.as_str())]);
            for (name, value) in extra {
                map.append(*name, HeaderValue::from_str(value).unwrap());
            }
            state
                .service
                .authenticate_request(loopback(), &Method::POST, false, &map, PORT)
                .map(|_| ())
        };
        assert_eq!(
            write(&[("origin", ORIGIN)]),
            Err(WebAuthRejection::Forbidden),
            "missing CSRF header"
        );
        assert_eq!(
            write(&[("origin", ORIGIN), (CSRF_HEADER, "wrong")]),
            Err(WebAuthRejection::Forbidden),
            "wrong CSRF header"
        );
        assert_eq!(
            write(&[
                ("origin", "https://evil.example"),
                (CSRF_HEADER, csrf.as_str())
            ]),
            Err(WebAuthRejection::Forbidden),
            "cross-origin write"
        );
        assert_eq!(
            write(&[(CSRF_HEADER, csrf.as_str())]),
            Err(WebAuthRejection::Forbidden),
            "write without Origin"
        );
        assert_eq!(
            write(&[("origin", ORIGIN), (CSRF_HEADER, csrf.as_str())]),
            Ok(())
        );
        for method in [Method::PUT, Method::PATCH, Method::DELETE] {
            let map = headers(&[
                ("host", HOST),
                ("origin", ORIGIN),
                ("cookie", session_pair.as_str()),
            ]);
            assert_eq!(
                state
                    .service
                    .authenticate_request(loopback(), &method, false, &map, PORT)
                    .unwrap_err(),
                WebAuthRejection::Forbidden,
                "{method}"
            );
        }
        // Reads need no CSRF token.
        let read = headers(&[("host", HOST), ("cookie", session_pair.as_str())]);
        assert!(state
            .service
            .authenticate_request(loopback(), &Method::GET, false, &read, PORT)
            .is_ok());
    }

    #[test]
    fn cookie_websocket_upgrades_need_loopback_origin() {
        let (state, _clock) = fixture();
        let (session_pair, _) = login(&state);
        let upgrade = |origin_value: Option<&str>| {
            let mut map = headers(&[("host", HOST), ("cookie", session_pair.as_str())]);
            if let Some(origin_value) = origin_value {
                map.append("origin", HeaderValue::from_str(origin_value).unwrap());
            }
            state
                .service
                .authenticate_request(loopback(), &Method::GET, true, &map, PORT)
                .map(|_| ())
        };
        assert_eq!(
            upgrade(Some("https://evil.example")),
            Err(WebAuthRejection::Forbidden)
        );
        assert_eq!(upgrade(None), Err(WebAuthRejection::Forbidden));
        assert_eq!(upgrade(Some(ORIGIN)), Ok(()));
    }

    #[test]
    fn bearer_passes_through_and_missing_credentials_are_unauthorized() {
        let (state, _clock) = fixture();
        let bearer_only = state.service.authenticate_request(
            lan_peer(),
            &Method::POST,
            false,
            &headers(&[("authorization", BEARER)]),
            PORT,
        );
        match bearer_only {
            Ok(WebRequestAuth::Bearer(token)) => assert_eq!(token, DEVICE_TOKEN),
            other => panic!("expected Bearer passthrough, got {other:?}"),
        }
        let none = state.service.authenticate_request(
            loopback(),
            &Method::GET,
            false,
            &headers(&[("host", HOST)]),
            PORT,
        );
        assert_eq!(none.unwrap_err(), WebAuthRejection::Unauthorized);
    }

    #[test]
    fn cookie_is_bound_to_its_listener_port() {
        let (state, _clock) = fixture();
        let (session_pair, _) = login(&state);
        let value = pair_value(&session_pair).to_string();
        let ring = state.service.ring.read();
        let now_ms = state.service.now_ms();
        assert!(verify_session_cookie(&ring, &value, PORT, now_ms).is_some());
        assert!(verify_session_cookie(&ring, &value, PORT + 1, now_ms).is_none());
        // Presented under the other listener's cookie name, it is still refused.
        let other_port = PORT + 1;
        let moved = extract_cookie_or_bearer(
            loopback(),
            &Method::GET,
            false,
            &headers(&[
                ("host", format!("127.0.0.1:{other_port}").as_str()),
                (
                    "cookie",
                    format!("{}={value}", session_cookie_name(other_port)).as_str(),
                ),
            ]),
            other_port,
            &ring,
            now_ms,
        );
        assert_eq!(moved.unwrap_err(), WebAuthRejection::Unauthorized);
    }

    #[test]
    fn tampered_or_rotated_cookies_are_rejected() {
        let (state, _clock) = fixture();
        let (session_pair, _) = login(&state);
        let value = pair_value(&session_pair).to_string();
        let now_ms = state.service.now_ms();
        {
            let ring = state.service.ring.read();
            let (signed, _) = value.rsplit_once('.').unwrap();
            let forged = format!("{signed}.{}", URL_SAFE_NO_PAD.encode([0u8; 32]));
            assert!(verify_session_cookie(&ring, &forged, PORT, now_ms).is_none());
            let other_claims = URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&WebSessionClaims::issue("intruder".into(), PORT, now_ms))
                    .unwrap(),
            );
            let mut fields: Vec<&str> = value.split('.').collect();
            fields[2] = &other_claims;
            assert!(verify_session_cookie(&ring, &fields.join("."), PORT, now_ms).is_none());
        }
        state.service.rotate_key().unwrap();
        let ring = state.service.ring.read();
        assert!(verify_session_cookie(&ring, &value, PORT, now_ms).is_none());
        let rotated = extract_cookie_or_bearer(
            loopback(),
            &Method::GET,
            false,
            &headers(&[("host", HOST), ("cookie", session_pair.as_str())]),
            PORT,
            &ring,
            now_ms,
        );
        assert_eq!(rotated.unwrap_err(), WebAuthRejection::Unauthorized);
    }

    #[test]
    fn sessions_idle_out_slide_on_use_and_stop_at_the_absolute_cap() {
        let (state, clock) = fixture();
        let (session_pair, _) = login(&state);
        let status = |pair: &str| {
            state.session_status_response(loopback(), &headers(&[("host", HOST), ("cookie", pair)]))
        };

        // Idle for just over an hour: expired.
        clock.advance_secs(WEB_SESSION_IDLE_TTL_SECS + 1);
        assert_eq!(
            status(session_pair.as_str()).status(),
            StatusCode::UNAUTHORIZED
        );

        // Used every 50 minutes, the cookie keeps sliding until the 12-hour cap.
        let (mut current, _) = login(&state);
        let issued_at = state.service.now_ms();
        loop {
            clock.advance_secs(50 * 60);
            let response = status(current.as_str());
            if state.service.now_ms() >= issued_at + WEB_SESSION_ABSOLUTE_TTL_SECS * 1000 {
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
                break;
            }
            assert_eq!(response.status(), StatusCode::OK);
            current = cookie_pair(&set_cookies(&response), &session_cookie_name(PORT));
        }
    }

    #[test]
    fn debug_output_never_contains_secrets() {
        let (state, _clock) = fixture();
        let minted = state.service.mint_ticket(DEVICE_ID, PORT).unwrap();
        assert!(!format!("{minted:?}").contains(&minted.ticket));
        let ring = state.service.ring.read();
        let key = STANDARD.encode(ring.key);
        assert!(!format!("{:?}", *ring).contains(&key));
        let claims = WebSessionClaims::issue(DEVICE_ID.into(), PORT, 0);
        assert!(!format!("{claims:?}").contains(&claims.csrf_nonce));
        let auth = WebRequestAuth::Bearer(DEVICE_TOKEN.into());
        assert!(!format!("{auth:?}").contains(DEVICE_TOKEN));
    }

    #[test]
    fn signing_key_persists_and_rotation_is_monotonic() {
        let dir = tempfile::tempdir().unwrap();
        let path = web_login_hmac_path(dir.path());
        let clock: Arc<dyn WebLoginClock> = Arc::new(ManualClock(AtomicU64::new(START_MS)));

        let first = WebLoginService::load_or_create(path.clone(), clock.clone()).unwrap();
        assert_eq!(first.active_key_id(), 1);
        let first_key = first.ring.read().key;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = WebLoginService::load_or_create(path.clone(), clock.clone()).unwrap();
        assert_eq!(reloaded.active_key_id(), 1);
        assert_eq!(reloaded.ring.read().key, first_key);

        assert_eq!(reloaded.rotate_key().unwrap(), 2);
        let after = WebLoginService::load_or_create(path.clone(), clock.clone()).unwrap();
        assert_eq!(after.active_key_id(), 2);
        assert_ne!(after.ring.read().key, first_key);
        assert_eq!(after.ring.read().rotated_at_ms(), START_MS);

        std::fs::write(
            &path,
            b"{\"keyId\":3,\"rotatedAtMs\":0,\"key\":\"c2hvcnQ=\"}",
        )
        .unwrap();
        assert!(WebLoginService::load_or_create(path, clock).is_err());
    }
}
