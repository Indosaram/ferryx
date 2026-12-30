use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use imap::extensions::idle::SetReadTimeout;
use imap::Session;
use imap_proto::types::{BodyStructure, ContentDisposition, ContentEncoding, SectionPath};
use rustls_connector::RustlsConnector;

use crate::error::AppError;
use crate::folder_normalize::{normalize_folder, FolderMetadata};
use crate::models::account::Encryption;

use log::{info, warn};

pub struct ImapTlsStream(rustls_connector::TlsStream<TcpStream>);

impl Read for ImapTlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for ImapTlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl SetReadTimeout for ImapTlsStream {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> imap::Result<()> {
        self.0
            .sock
            .set_read_timeout(timeout)
            .map_err(imap::Error::Io)
    }
}

fn decode_rfc2047_header(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    let unescaped = unescape_imap_quoted_bytes(bytes);
    let bytes: &[u8] = &unescaped;

    let data_with_newline = if bytes.last() == Some(&b'\n') {
        bytes.to_vec()
    } else {
        let mut extended = bytes.to_vec();
        extended.push(b'\n');
        extended
    };

    let mut stream = mail_parser::parsers::MessageStream::new(&data_with_newline);
    let header_value = stream.parse_unstructured();

    header_value
        .into_text()
        .map(|cow| cow.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).to_string())
}

/// Unescape IMAP RFC 3501 §4.3.2 quoted-string escapes.
///
/// imap-proto's `quoted` parser uses nom's `escaped` combinator which
/// recognizes `\"` and `\\` but does NOT decode them — the literal backslash
/// remains in the returned byte slice. Without this step, an IMAP envelope
/// subject like `"Ordered: \"Ikari\""` reaches the UI as
/// `Ordered: \"Ikari\"` (visible backslashes).
fn unescape_imap_quoted_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'"' || next == b'\\' {
                out.push(next);
                i += 2;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[derive(Debug, Clone)]
pub struct ImapAttachmentMeta {
    pub part_id: String,
    pub filename: Option<String>,
    pub mime_type: String,
    pub size: i64,
    pub content_id: Option<String>,
}

/// Per-UID (uid, seen, flagged) flags plus the folder's UIDVALIDITY epoch.
pub type UidFlagsSnapshot = (Vec<(u32, bool, bool)>, u32);

/// Maximum number of UIDs sent in a single bulk IMAP UID-set command.
const BULK_UID_CHUNK: usize = 500;

fn format_uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Lightweight folder state returned by IMAP `STATUS (UIDVALIDITY UIDNEXT MESSAGES HIGHESTMODSEQ)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderStatus {
    pub uid_validity: u32,
    pub uid_next: u32,
    pub messages: u32,
    pub highest_modseq: Option<u64>,
}

/// Minimum RFC822.SIZE (bytes) above which `fetch_body_with_mdn_by_uid` fetches only
/// `text/plain` and `text/html` MIME parts instead of the full raw `BODY.PEEK[]`.
const BODY_PARTS_ONLY_SIZE_THRESHOLD: u32 = 64 * 1024;

pub struct ImapClient {
    session: Option<Session<ImapTlsStream>>,
    /// Track the currently selected folder to avoid redundant SELECT calls
    selected_folder: Option<String>,
    /// Cached `(folder, uid_validity)` updated on SELECT/EXAMINE and cleared on close/error.
    selected_folder_uid_validity: Option<(String, u32)>,
    /// Per-session cached `(has_uidplus, has_move)` from `CAPABILITY`, cleared on logout/drop.
    cached_capabilities: Option<(bool, bool)>,
    /// Set when the underlying stream hits an I/O or EOF drop (`imap::Error::Io` / `ConnectionLost`).
    connection_broken: bool,
    /// When true, Drop will NOT auto-logout (session was moved to pool).
    pooled: bool,
}

pub struct BodyFetchWithMdn {
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub mdn_requested: Option<String>,
}

#[derive(Clone)]
pub struct ImapEnvelope {
    pub uid: u32,
    /// The backend's opaque id; IMAP messages are named by `uid` alone.
    pub remote_id: Option<String>,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub subject: String,
    pub from_address: String,
    pub from_name: Option<String>,
    pub to_addresses: Vec<String>,
    pub cc_addresses: Vec<String>,
    pub date: String,
    pub flags: Vec<String>,
    pub size: u32,
    pub has_attachments: bool,
    pub attachments: Vec<ImapAttachmentMeta>,
    /// IMAP INTERNALDATE in Unix ms: when the server took the message in. `None` where the
    /// protocol has none.
    pub internal_date: Option<i64>,
}

struct XOAuth2Authenticator {
    user: String,
    access_token: String,
}

impl imap::Authenticator for XOAuth2Authenticator {
    type Response = String;
    fn process(&self, _data: &[u8]) -> Self::Response {
        format!(
            "user={}\x01auth=Bearer {}\x01\x01",
            self.user, self.access_token
        )
    }
}

thread_local! {
    static SOCKET_DEADLINE: std::cell::Cell<Option<Instant>> =
        const { std::cell::Cell::new(None) };
}

struct SocketDeadlineGuard(Option<Instant>);

impl Drop for SocketDeadlineGuard {
    fn drop(&mut self) {
        SOCKET_DEADLINE.set(self.0);
    }
}

/// Bounds the connect, read and write timeouts of every IMAP socket opened on the current
/// thread during `f` by the time left until `deadline`. Once it has passed, no socket is
/// opened. `None` keeps the default timeout.
pub fn with_socket_deadline<T>(deadline: Option<Instant>, f: impl FnOnce() -> T) -> T {
    let _guard = SocketDeadlineGuard(SOCKET_DEADLINE.replace(deadline));
    f()
}

/// The deadline [`with_socket_deadline`] set on this thread, for the other mail protocols.
pub fn socket_deadline() -> Option<Instant> {
    SOCKET_DEADLINE.get()
}

fn effective_socket_timeout() -> Result<Duration, AppError> {
    let default = Duration::from_secs(15);
    let Some(deadline) = SOCKET_DEADLINE.get() else {
        return Ok(default);
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(AppError::Network("IMAP deadline reached".to_string()));
    }
    Ok(remaining.min(default).max(Duration::from_millis(1)))
}

fn connect_with_timeout(host: &str, port: u16) -> Result<std::net::TcpStream, AppError> {
    use std::net::ToSocketAddrs;
    let addrs: Vec<_> = format!("{}:{}", host, port)
        .to_socket_addrs()
        .map_err(|e| {
            AppError::Network(format!(
                "DNS resolution failed for {}:{}: {}",
                host, port, e
            ))
        })?
        .collect();
    connect_addresses(host, port, &addrs)
}

/// Connects to one of `addrs`; `host` and `port` only name the server in errors.
fn connect_addresses(
    host: &str,
    port: u16,
    addrs: &[std::net::SocketAddr],
) -> Result<TcpStream, AppError> {
    let mut last_err = None;
    for addr in addrs {
        // Recomputed per address so several unreachable ones cannot overrun a deadline.
        let timeout = effective_socket_timeout()?;
        match std::net::TcpStream::connect_timeout(addr, timeout) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(timeout));
                let _ = stream.set_write_timeout(Some(timeout));
                return Ok(stream);
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    Err(AppError::Network(format!(
        "Failed to connect to {}:{}: {}",
        host,
        port,
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no addresses found".to_string())
    )))
}

fn connect_starttls(
    tcp: TcpStream,
    host: &str,
    pin: Option<&str>,
) -> Result<ImapTlsStream, AppError> {
    let tcp = request_starttls(tcp)?;
    let connector = crate::tls::imap_connector_for(host, pin)?;
    // A server name has no brackets; only a pinned loopback host can be written with them.
    let tls = connector
        .connect(host.trim_start_matches('[').trim_end_matches(']'), tcp)
        .map_err(|e| crate::tls::network_error(&e))?;
    Ok(ImapTlsStream(tls))
}

/// Opens the socket for a password or probe connection. A pinned server is reached only
/// through the addresses that were checked to be on this device, never by resolving again.
fn open_socket(host: &str, port: u16, pinned: bool) -> Result<TcpStream, AppError> {
    if pinned {
        connect_addresses(host, port, &crate::tls::loopback_addresses(host, port)?)
    } else {
        connect_with_timeout(host, port)
    }
}

/// Connect and complete the plaintext `STARTTLS` exchange, ready for the handshake.
fn request_starttls(mut tcp: TcpStream) -> Result<TcpStream, AppError> {
    let mut buf = [0u8; 4096];
    let _n = tcp
        .read(&mut buf)
        .map_err(|e| AppError::Network(e.to_string()))?;

    tcp.write_all(b"a001 STARTTLS\r\n")
        .map_err(|e| AppError::Network(e.to_string()))?;
    tcp.flush().map_err(|e| AppError::Network(e.to_string()))?;

    let n = tcp
        .read(&mut buf)
        .map_err(|e| AppError::Network(e.to_string()))?;
    let response = String::from_utf8_lossy(&buf[..n]);

    if !response.contains("a001 OK") {
        return Err(AppError::Network(format!(
            "STARTTLS rejected: {}",
            response
        )));
    }

    Ok(tcp)
}

/// The fingerprint of the certificate a loopback IMAP server presents, read without
/// sending any credential, so the user can confirm it before it is pinned.
pub fn peer_certificate_sha256(
    host: &str,
    port: u16,
    encryption: &Encryption,
) -> Result<String, AppError> {
    let config = crate::tls::loopback_client_config(host, None)?;
    let mut tcp = match encryption {
        Encryption::Tls => open_socket(host, port, true)?,
        Encryption::StartTls => request_starttls(open_socket(host, port, true)?)?,
        Encryption::None => {
            return Err(AppError::Validation(
                "Plaintext IMAP connections are not supported. Use TLS or STARTTLS.".to_string(),
            ));
        }
    };
    let server_name = rustls::pki_types::ServerName::try_from(
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_string(),
    )
    .map_err(|e| AppError::Validation(e.to_string()))?;
    let mut connection = rustls::ClientConnection::new(std::sync::Arc::new(config), server_name)
        .map_err(|e| crate::tls::network_error(&e))?;
    while connection.is_handshaking() {
        connection
            .complete_io(&mut tcp)
            .map_err(|e| crate::tls::network_error(&e))?;
    }
    connection
        .peer_certificates()
        .and_then(|chain| chain.first())
        .map(|certificate| crate::tls::certificate_fingerprint(certificate.as_ref()))
        .ok_or_else(|| AppError::Network("The server sent no certificate".to_string()))
}

static TEST_ROOT_CERTS: RwLock<Option<rustls::RootCertStore>> = RwLock::new(None);

/// Inert test fixture injection allowing loopback IMAP test peers with self-signed test root certificates.
/// Default is `None`, which preserves production `RustlsConnector::new_with_native_certs()`.
pub fn set_test_root_certs_for_fixture(roots: Option<rustls::RootCertStore>) {
    if let Ok(mut lock) = TEST_ROOT_CERTS.write() {
        *lock = roots;
    }
}

/// Structured server-side IMAP `UID SEARCH` criteria (RFC 3501 §6.4.4).
#[derive(Debug, Clone, Default)]
pub struct ImapSearchCriteria {
    pub text: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    pub since: Option<String>,
    pub before: Option<String>,
    pub is_unread: Option<bool>,
    pub is_starred: Option<bool>,
}

fn escape_imap_quoted(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '\0'))
        .collect();
    let escaped = cleaned.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn format_imap_date(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let date = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .ok()
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.date_naive())
        })?;
    Some(date.format("%d-%b-%Y").to_string())
}

/// Build an RFC 3501 SEARCH query string from structured criteria.
/// Returns `None` when no criteria were provided.
pub fn build_imap_search_query(criteria: &ImapSearchCriteria) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(from) = criteria
        .from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("FROM {}", escape_imap_quoted(from)));
    }
    if let Some(to) = criteria
        .to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("TO {}", escape_imap_quoted(to)));
    }
    if let Some(subject) = criteria
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("SUBJECT {}", escape_imap_quoted(subject)));
    }
    if let Some(since) = criteria.since.as_deref().and_then(format_imap_date) {
        parts.push(format!("SINCE {since}"));
    }
    if let Some(before) = criteria.before.as_deref().and_then(format_imap_date) {
        parts.push(format!("BEFORE {before}"));
    }
    match criteria.is_unread {
        Some(true) => parts.push("UNSEEN".to_string()),
        Some(false) => parts.push("SEEN".to_string()),
        None => {}
    }
    if criteria.is_starred == Some(true) {
        parts.push("FLAGGED".to_string());
    }
    if let Some(text) = criteria
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("TEXT {}", escape_imap_quoted(text)));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn parse_fetch_envelope(msg: &imap::types::Fetch) -> Option<ImapEnvelope> {
    let envelope = msg.envelope()?;
    let attachments = msg
        .bodystructure()
        .map(|body| collect_attachments(body, &[]))
        .unwrap_or_default();
    Some(ImapEnvelope {
        internal_date: msg.internal_date().map(|date| date.timestamp_millis()),
        uid: msg.uid.unwrap_or(0),
        remote_id: None,
        message_id: envelope
            .message_id
            .as_ref()
            .map(|m| String::from_utf8_lossy(m).to_string())
            .unwrap_or_default(),
        in_reply_to: envelope
            .in_reply_to
            .as_ref()
            .map(|m| String::from_utf8_lossy(m).to_string()),
        subject: envelope
            .subject
            .as_ref()
            .map(|s| decode_rfc2047_header(s))
            .unwrap_or_default(),
        from_address: extract_first_address(&envelope.from),
        from_name: extract_first_name(&envelope.from),
        to_addresses: extract_addresses(&envelope.to),
        cc_addresses: extract_addresses(&envelope.cc),
        date: envelope
            .date
            .as_ref()
            .map(|d| String::from_utf8_lossy(d).to_string())
            .unwrap_or_default(),
        flags: msg.flags().iter().map(|f| format!("{:?}", f)).collect(),
        size: msg.size.unwrap_or(0),
        has_attachments: !attachments.is_empty(),
        attachments,
    })
}

impl ImapClient {
    /// Returns true once the underlying TCP/TLS stream has hit an I/O or EOF drop
    /// and cannot safely carry further IMAP commands.
    pub fn is_connection_broken(&self) -> bool {
        self.connection_broken
    }

    fn map_imap_err(&mut self, error: imap::Error) -> AppError {
        if matches!(error, imap::Error::Io(_) | imap::Error::ConnectionLost) {
            self.connection_broken = true;
            self.selected_folder = None;
            self.selected_folder_uid_validity = None;
            self.cached_capabilities = None;
        }
        AppError::Network(error.to_string())
    }

    fn map_imap_err_with_prefix(&mut self, prefix: &str, error: imap::Error) -> AppError {
        if matches!(error, imap::Error::Io(_) | imap::Error::ConnectionLost) {
            self.connection_broken = true;
            self.selected_folder = None;
            self.selected_folder_uid_validity = None;
            self.cached_capabilities = None;
        }
        AppError::Network(format!("{prefix}: {error}"))
    }

    fn cached_capabilities(&mut self) -> Result<(bool, bool), AppError> {
        if let Some(caps) = self.cached_capabilities {
            return Ok(caps);
        }
        let res = self.session().capabilities();
        let capabilities = res.map_err(|e| self.map_imap_err(e))?;
        let caps = (
            capabilities.has_str("UIDPLUS"),
            capabilities.has_str("MOVE"),
        );
        self.cached_capabilities = Some(caps);
        Ok(caps)
    }

    /// Select a folder only if it's not already selected.
    /// This avoids redundant IMAP SELECT calls when fetching multiple bodies
    /// from the same folder on the same connection.
    fn select_folder_if_needed(&mut self, folder: &str) -> Result<(), AppError> {
        if self.selected_folder.as_deref() != Some(folder) {
            let res = self.session().select(folder);
            let mailbox = res.map_err(|e| self.map_imap_err(e))?;
            let uid_validity = mailbox.uid_validity.unwrap_or(0);
            self.selected_folder = Some(folder.to_string());
            self.selected_folder_uid_validity = Some((folder.to_string(), uid_validity));
        }
        Ok(())
    }

    fn session(&mut self) -> &mut Session<ImapTlsStream> {
        self.session.as_mut().expect("IMAP session already closed")
    }

    pub fn connect(
        host: &str,
        port: u16,
        encryption: &Encryption,
        username: &str,
        password: &str,
    ) -> Result<Self, AppError> {
        Self::connect_pinned(host, port, encryption, username, password, None)
    }

    /// [`Self::connect`] for an account with a pinned certificate. A pin is refused for any
    /// server that is not on this device.
    pub fn connect_pinned(
        host: &str,
        port: u16,
        encryption: &Encryption,
        username: &str,
        password: &str,
        pin: Option<&str>,
    ) -> Result<Self, AppError> {
        // Refused before any socket is opened, whatever the encryption.
        if pin.is_some() {
            crate::tls::loopback_addresses(host, port)?;
        }
        let client = match encryption {
            Encryption::Tls => {
                let tcp = open_socket(host, port, pin.is_some())?;
                if pin.is_some() {
                    let connector = crate::tls::imap_connector_for(host, pin)?;
                    let name = host.trim_start_matches('[').trim_end_matches(']');
                    return Self::login_tls(tcp, name, username, password, connector);
                }
                if let Ok(guard) = TEST_ROOT_CERTS.read() {
                    if let Some(ref roots) = *guard {
                        let config = rustls::ClientConfig::builder()
                            .with_root_certificates(roots.clone())
                            .with_no_client_auth();
                        return Self::login_tls(tcp, host, username, password, config);
                    }
                }
                let connector = crate::tls::imap_connector()?;
                return Self::login_tls(tcp, host, username, password, connector);
            }
            Encryption::StartTls => {
                let tcp = open_socket(host, port, pin.is_some())?;
                let tls_stream = connect_starttls(tcp, host, pin)?;
                imap::Client::new(tls_stream)
            }
            Encryption::None => {
                return Err(AppError::Validation(
                    "Plaintext IMAP connections are not supported. Use TLS or STARTTLS."
                        .to_string(),
                ));
            }
        };

        let session = client
            .login(username, password)
            .map_err(|e| AppError::Auth(e.0.to_string()))?;

        Ok(Self {
            session: Some(session),
            selected_folder: None,
            selected_folder_uid_validity: None,
            cached_capabilities: None,
            connection_broken: false,
            pooled: false,
        })
    }

    /// Establish a password session using the supplied TLS trust configuration.
    /// Hostname and certificate verification remain the connector's responsibility.
    pub fn login_tls(
        tcp: TcpStream,
        server_name: &str,
        username: &str,
        password: &str,
        connector: impl Into<RustlsConnector>,
    ) -> Result<Self, AppError> {
        let tls = connector
            .into()
            .connect(server_name, tcp)
            .map_err(|e| crate::tls::network_error(&e))?;
        let session = imap::Client::new(ImapTlsStream(tls))
            .login(username, password)
            .map_err(|e| AppError::Auth(e.0.to_string()))?;
        Ok(Self {
            session: Some(session),
            selected_folder: None,
            selected_folder_uid_validity: None,
            cached_capabilities: None,
            connection_broken: false,
            pooled: false,
        })
    }

    pub fn connect_oauth2(
        host: &str,
        port: u16,
        encryption: &Encryption,
        username: &str,
        access_token: &str,
    ) -> Result<Self, AppError> {
        log::debug!(
            "[IMAP] connect_oauth2: host={}, port={}, encryption={:?}, user={}",
            host,
            port,
            encryption,
            username
        );

        let client = match encryption {
            Encryption::Tls => {
                let connector = crate::tls::imap_connector()?;
                let tcp = connect_with_timeout(host, port)?;
                let tls_stream = connector
                    .connect(host, tcp)
                    .map_err(|e| crate::tls::network_error(&e))?;
                imap::Client::new(ImapTlsStream(tls_stream))
            }
            Encryption::StartTls => {
                let tls_stream = connect_starttls(connect_with_timeout(host, port)?, host, None)?;
                imap::Client::new(tls_stream)
            }
            Encryption::None => {
                return Err(AppError::Validation(
                    "Plaintext IMAP connections are not supported. Use TLS or STARTTLS."
                        .to_string(),
                ));
            }
        };

        let auth = XOAuth2Authenticator {
            user: username.to_string(),
            access_token: access_token.to_string(),
        };

        let session = client.authenticate("XOAUTH2", &auth).map_err(|e| {
            warn!("[IMAP] XOAUTH2 auth failed: {}", e.0);
            AppError::Auth(e.0.to_string())
        })?;

        info!("[IMAP] XOAUTH2 auth succeeded for {}", username);
        Ok(Self {
            session: Some(session),
            selected_folder: None,
            selected_folder_uid_validity: None,
            cached_capabilities: None,
            connection_broken: false,
            pooled: false,
        })
    }

    pub fn list_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
        let folders = self
            .session()
            .list(Some(""), Some("*"))
            .map_err(|e| AppError::Network(e.to_string()))?;

        let mut result = Vec::new();
        for f in folders.iter() {
            let raw_path = f.name().to_string();
            let display_name = decode_imap_utf7(f.name().as_bytes());
            let delimiter = f.delimiter().map(|s| s.to_string());

            let attr_strings: Vec<String> =
                f.attributes().iter().map(name_attribute_string).collect();
            let attr_refs: Vec<&str> = attr_strings.iter().map(|s| s.as_str()).collect();

            let metadata =
                normalize_folder(&raw_path, display_name, &attr_refs, delimiter.as_deref());
            result.push(metadata);
        }

        Ok(result)
    }

    #[allow(dead_code)]
    pub fn fetch_envelopes(
        &mut self,
        folder: &str,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ImapEnvelope>, AppError> {
        let mailbox = self
            .session()
            .select(folder)
            .map_err(|e| AppError::Network(e.to_string()))?;
        let uid_validity = mailbox.uid_validity.unwrap_or(0);
        self.selected_folder = Some(folder.to_string());
        self.selected_folder_uid_validity = Some((folder.to_string(), uid_validity));
        let total = mailbox.exists;

        if total == 0 {
            return Ok(vec![]);
        }

        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(limit).max(1);

        if end == 0 || start > end {
            return Ok(vec![]);
        }

        let range = format!("{}:{}", start, end);
        let messages = self
            .session()
            .fetch(
                &range,
                "(UID FLAGS INTERNALDATE ENVELOPE RFC822.SIZE BODYSTRUCTURE)",
            )
            .map_err(|e| AppError::Network(e.to_string()))?;

        let mut envelopes = Vec::new();
        for msg in messages.iter() {
            if let Some(env) = parse_fetch_envelope(msg) {
                envelopes.push(env);
            }
        }

        envelopes.reverse();
        Ok(envelopes)
    }

    /// Read-only server-side `UID SEARCH` via `EXAMINE` (never mutates `\Seen` or mailbox state).
    /// Returns matching UIDs sorted descending (newest first), capped at `limit`, along with UIDVALIDITY.
    pub fn uid_search_folder(
        &mut self,
        folder: &str,
        criteria: &ImapSearchCriteria,
        limit: usize,
    ) -> Result<(Vec<u32>, u32), AppError> {
        let Some(query) = build_imap_search_query(criteria) else {
            return Ok((Vec::new(), 0));
        };
        let mailbox = self
            .session()
            .examine(folder)
            .map_err(|e| AppError::Network(format!("Failed to examine folder {folder}: {e}")))?;
        // EXAMINE opens read-only; force subsequent write paths to re-SELECT.
        self.selected_folder = None;
        let uid_validity = mailbox.uid_validity.unwrap_or(0);
        self.selected_folder_uid_validity = Some((folder.to_string(), uid_validity));
        if mailbox.exists == 0 {
            return Ok((Vec::new(), uid_validity));
        }

        let has_non_ascii = !query.is_ascii();
        let uids = if has_non_ascii {
            let utf8_query = format!("CHARSET UTF-8 {query}");
            match self.session().uid_search(&utf8_query) {
                Ok(found) => found,
                Err(_) => {
                    // Fallback for servers that reject CHARSET UTF-8: retry ASCII-only query if possible.
                    let ascii_query: String = query.chars().filter(char::is_ascii).collect();
                    let ascii_trimmed = ascii_query.trim();
                    if ascii_trimmed.is_empty() {
                        return Ok((Vec::new(), uid_validity));
                    }
                    self.session()
                        .uid_search(ascii_trimmed)
                        .map_err(|e| AppError::Network(format!("UID SEARCH failed: {e}")))?
                }
            }
        } else {
            self.session()
                .uid_search(&query)
                .map_err(|e| AppError::Network(format!("UID SEARCH failed: {e}")))?
        };

        let mut sorted: Vec<u32> = uids.into_iter().filter(|&u| u > 0).collect();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        if limit > 0 && sorted.len() > limit {
            sorted.truncate(limit);
        }
        Ok((sorted, uid_validity))
    }

    /// Fetch envelopes for an explicit list of UIDs in read-only mode (`EXAMINE`),
    /// chunked into batches of 100 to respect IMAP command length limits.
    pub fn fetch_envelopes_by_uids(
        &mut self,
        folder: &str,
        uids: &[u32],
    ) -> Result<Vec<ImapEnvelope>, AppError> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let mailbox = self
            .session()
            .examine(folder)
            .map_err(|e| AppError::Network(format!("Failed to examine folder {folder}: {e}")))?;
        self.selected_folder = None;
        self.selected_folder_uid_validity =
            Some((folder.to_string(), mailbox.uid_validity.unwrap_or(0)));

        let mut envelopes = Vec::with_capacity(uids.len());
        for chunk in uids.chunks(100) {
            let uid_set = chunk
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let fetches = self
                .session()
                .uid_fetch(
                    &uid_set,
                    "(UID FLAGS INTERNALDATE ENVELOPE RFC822.SIZE BODYSTRUCTURE)",
                )
                .map_err(|e| AppError::Network(format!("UID FETCH by uids failed: {e}")))?;
            for msg in fetches.iter() {
                if let Some(env) = parse_fetch_envelope(msg) {
                    envelopes.push(env);
                }
            }
        }
        envelopes.sort_by(|a, b| b.uid.cmp(&a.uid));
        Ok(envelopes)
    }

    /// Fetch envelopes for messages with UIDs greater than `since_uid`.
    /// If `since_uid` is 0, performs a full sync (fetches last 500 messages).
    /// Returns envelopes and the UIDVALIDITY of the selected mailbox.
    pub fn fetch_envelopes_since_uid(
        &mut self,
        folder: &str,
        since_uid: u32,
    ) -> Result<(Vec<ImapEnvelope>, u32), AppError> {
        let mailbox = self
            .session()
            .select(folder)
            .map_err(|e| AppError::Network(format!("Failed to select folder: {}", e)))?;
        let uid_validity = mailbox.uid_validity.unwrap_or(0);
        self.selected_folder = Some(folder.to_string());
        self.selected_folder_uid_validity = Some((folder.to_string(), uid_validity));

        if mailbox.exists == 0 {
            return Ok((vec![], uid_validity));
        }

        if since_uid == 0 {
            let envelopes = self.fetch_envelopes_from_selected(mailbox.exists, 0, 500)?;
            return Ok((envelopes, uid_validity));
        }

        let uid_range = format!("{}:*", since_uid + 1);
        let fetches = self
            .session()
            .uid_fetch(
                uid_range,
                "(UID FLAGS INTERNALDATE ENVELOPE RFC822.SIZE BODYSTRUCTURE)",
            )
            .map_err(|e| AppError::Network(format!("UID FETCH failed: {}", e)))?;

        let mut envelopes = Vec::new();
        for msg in fetches.iter() {
            let uid = msg.uid.unwrap_or(0);
            // IMAP may include the since_uid itself in the range response
            if uid <= since_uid {
                continue;
            }
            if let Some(env) = parse_fetch_envelope(msg) {
                envelopes.push(env);
            }
        }

        Ok((envelopes, uid_validity))
    }

    /// The newest page (at most 500 messages) of `folder`, with the mailbox's
    /// UIDVALIDITY and its EXISTS count from the same SELECT. A page only
    /// covers the whole mailbox when `exists` says so; its length alone cannot
    /// tell (B7).
    pub fn fetch_recent_envelopes(
        &mut self,
        folder: &str,
    ) -> Result<(Vec<ImapEnvelope>, u32, u32), AppError> {
        let mailbox = self
            .session()
            .select(folder)
            .map_err(|e| AppError::Network(format!("Failed to select folder: {}", e)))?;
        let uid_validity = mailbox.uid_validity.unwrap_or(0);
        self.selected_folder = Some(folder.to_string());
        self.selected_folder_uid_validity = Some((folder.to_string(), uid_validity));
        let exists = mailbox.exists;
        if exists == 0 {
            return Ok((vec![], uid_validity, 0));
        }
        let envelopes = self.fetch_envelopes_from_selected(exists, 0, 500)?;
        Ok((envelopes, uid_validity, exists))
    }

    pub fn fetch_envelopes_before_uid(
        &mut self,
        folder: &str,
        before_uid: u32,
    ) -> Result<(Vec<ImapEnvelope>, u32), AppError> {
        let mailbox = self
            .session()
            .select(folder)
            .map_err(|error| AppError::Network(format!("Failed to select folder: {error}")))?;
        let epoch = mailbox.uid_validity.unwrap_or(0);
        self.selected_folder = Some(folder.to_string());
        self.selected_folder_uid_validity = Some((folder.to_string(), epoch));
        if mailbox.exists == 0 || before_uid <= 1 {
            return Ok((Vec::new(), epoch));
        }
        // Bound the initial UID search window to avoid downloading tens of thousands of
        // sequence numbers on large mailboxes, expanding exponentially only when empty.
        const BEFORE_UID_WINDOW: u32 = 2000;
        let mut window_end = before_uid - 1;
        let mut window_size = BEFORE_UID_WINDOW;
        let mut last_sequence = None;
        while window_end >= 1 {
            let window_start = window_end
                .saturating_sub(window_size.saturating_sub(1))
                .max(1);
            let matches = self
                .session()
                .search(format!("UID {window_start}:{window_end}"))
                .map_err(|error| AppError::Network(error.to_string()))?;
            if let Some(max_seq) = matches.into_iter().max() {
                last_sequence = Some(max_seq);
                break;
            }
            if window_start == 1 {
                break;
            }
            window_end = window_start - 1;
            window_size = window_size.saturating_mul(4);
        }
        let Some(last_sequence) = last_sequence else {
            return Ok((Vec::new(), epoch));
        };
        let mut envelopes = self.fetch_envelopes_from_selected(last_sequence, 0, 500)?;
        envelopes.retain(|envelope| envelope.uid < before_uid);
        Ok((envelopes, epoch))
    }

    pub fn fetch_uid_flags(
        &mut self,
        folder: &str,
        uids: &[u32],
    ) -> Result<UidFlagsSnapshot, AppError> {
        let epoch = self.get_uid_validity(folder)?;
        if uids.is_empty() {
            return Ok((Vec::new(), epoch));
        }
        let range = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let messages = self
            .session()
            .uid_fetch(range, "(UID FLAGS)")
            .map_err(|error| AppError::Network(error.to_string()))?;
        let mut flags = Vec::new();
        for message in messages.iter() {
            let uid = message
                .uid
                .ok_or_else(|| AppError::Network("Missing UID in flag response".into()))?;
            flags.push((
                uid,
                message
                    .flags()
                    .iter()
                    .any(|flag| matches!(flag, imap::types::Flag::Seen)),
                message
                    .flags()
                    .iter()
                    .any(|flag| matches!(flag, imap::types::Flag::Flagged)),
            ));
        }
        Ok((flags, epoch))
    }

    fn fetch_envelopes_from_selected(
        &mut self,
        total: u32,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ImapEnvelope>, AppError> {
        if total == 0 || limit == 0 {
            return Ok(vec![]);
        }

        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(limit.saturating_sub(1)).max(1);

        if end == 0 || start > end {
            return Ok(vec![]);
        }

        let range = format!("{}:{}", start, end);
        let messages = self
            .session()
            .fetch(
                &range,
                "(UID FLAGS INTERNALDATE ENVELOPE RFC822.SIZE BODYSTRUCTURE)",
            )
            .map_err(|e| AppError::Network(e.to_string()))?;

        let mut envelopes = Vec::new();
        for msg in messages.iter() {
            if let Some(env) = parse_fetch_envelope(msg) {
                envelopes.push(env);
            }
        }

        if envelopes.len() != (end - start + 1) as usize {
            return Err(AppError::Network("Incomplete mailbox envelope page".into()));
        }
        envelopes.reverse();
        Ok(envelopes)
    }

    #[allow(dead_code)]
    pub fn get_uid_validity(&mut self, folder: &str) -> Result<u32, AppError> {
        if let Some((ref selected, uid_validity)) = self.selected_folder_uid_validity {
            if selected == folder && uid_validity != 0 {
                return Ok(uid_validity);
            }
        }
        let res = self.session().select(folder);
        let mailbox =
            res.map_err(|e| self.map_imap_err_with_prefix("Failed to select folder", e))?;
        let uid_validity = mailbox.uid_validity.unwrap_or(0);
        self.selected_folder = Some(folder.to_string());
        self.selected_folder_uid_validity = Some((folder.to_string(), uid_validity));
        Ok(uid_validity)
    }

    /// Queries lightweight folder status (`UIDVALIDITY`, `UIDNEXT`, `MESSAGES`, `HIGHESTMODSEQ`)
    /// via IMAP `STATUS`. Returns `Ok(None)` when the server does not support `STATUS` /
    /// `HIGHESTMODSEQ` or omits the untagged `* STATUS` response.
    pub fn folder_status(&mut self, folder: &str) -> Result<Option<FolderStatus>, AppError> {
        let cmd = format!(
            "STATUS {} (UIDVALIDITY UIDNEXT MESSAGES HIGHESTMODSEQ)",
            quote_imap_mailbox(folder)
        );
        match self.session().run_command_and_read_response(&cmd) {
            Ok(raw) => Ok(parse_status_response(&raw)),
            Err(imap::Error::No(_)) | Err(imap::Error::Bad(_)) => Ok(None),
            Err(err) => Err(self.map_imap_err(err)),
        }
    }

    /// Select and verify the mailbox epoch before any UID mutation.
    pub fn validate_uid_validity(&mut self, folder: &str, expected: u32) -> Result<(), AppError> {
        if expected == 0 || self.get_uid_validity(folder)? != expected {
            return Err(AppError::Validation(
                "Mailbox UIDVALIDITY changed; resync required".into(),
            ));
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn fetch_email_body(&mut self, folder: &str, uid: u32) -> Result<Vec<u8>, AppError> {
        self.select_folder_if_needed(folder)?;

        let messages = self
            .session()
            .uid_fetch(uid.to_string(), "BODY.PEEK[]")
            .map_err(|e| AppError::Network(e.to_string()))?;

        let message = messages
            .iter()
            .next()
            .ok_or_else(|| AppError::NotFound("Email not found on server".to_string()))?;

        let body = message
            .body()
            .ok_or_else(|| AppError::NotFound("Email body not found".to_string()))?;

        Ok(body.to_vec())
    }

    pub fn fetch_attachment(
        &mut self,
        folder: &str,
        uid: u32,
        part_id: &str,
    ) -> Result<Vec<u8>, AppError> {
        self.select_folder_if_needed(folder)?;

        let fetch_query = format!("(BODYSTRUCTURE BODY.PEEK[{}])", part_id);
        let messages = self
            .session()
            .uid_fetch(uid.to_string(), &fetch_query)
            .map_err(|e| AppError::Network(e.to_string()))?;

        let message = messages
            .iter()
            .next()
            .ok_or_else(|| AppError::NotFound("Message not found".to_string()))?;

        let section_path = part_id_to_section_path(part_id)?;
        let body = message
            .section(&section_path)
            .ok_or_else(|| AppError::NotFound("Attachment data not found".to_string()))?;

        let structure = message
            .bodystructure()
            .ok_or_else(|| AppError::NotFound("Attachment structure not found".to_string()))?;

        let part = find_part_by_path(structure, part_path_from_string(part_id))
            .ok_or_else(|| AppError::NotFound("Attachment structure not found".to_string()))?;

        decode_attachment_bytes(body, part_transfer_encoding_name(part))
    }

    pub fn copy_email(
        &mut self,
        folder: &str,
        uid: u32,
        target_folder: &str,
    ) -> Result<(), AppError> {
        self.select_folder_if_needed(folder)?;
        let res = self.session().uid_copy(uid.to_string(), target_folder);
        res.map_err(|e| self.map_imap_err(e))?;
        Ok(())
    }

    pub fn set_flags(&mut self, folder: &str, uid: u32, flags: &str) -> Result<(), AppError> {
        self.select_folder_if_needed(folder)?;
        let res = self
            .session()
            .uid_store(uid.to_string(), format!("+FLAGS ({})", flags));
        res.map_err(|e| self.map_imap_err(e))?;
        Ok(())
    }

    /// Resolve a message's UID in `folder` from its RFC 5322 Message-ID. A
    /// folder move parks a negative placeholder UID on the local row until the
    /// next sync learns the real UID, and this is how an intent queued in that
    /// window still addresses the server copy.
    pub fn find_uid_by_message_id(
        &mut self,
        folder: &str,
        message_id: &str,
    ) -> Result<Option<u32>, AppError> {
        self.select_folder_if_needed(folder)?;
        let sanitized = message_id.replace(['"', '\\'], "");
        if sanitized.is_empty() {
            return Ok(None);
        }
        let res = self
            .session()
            .uid_search(format!("HEADER Message-ID \"{}\"", sanitized));
        let uids = res.map_err(|e| self.map_imap_err(e))?;
        Ok(uids.into_iter().max())
    }

    /// Apply a flag change to a whole UID set (RFC 3501 sequence-set, e.g.
    /// "1,2,3") with one UID STORE command so batch flag mutations cost one
    /// roundtrip per chunk instead of one per message.
    pub fn set_flags_bulk(
        &mut self,
        folder: &str,
        uid_set: &str,
        flags: &str,
    ) -> Result<(), AppError> {
        self.select_folder_if_needed(folder)?;
        let res = self
            .session()
            .uid_store(uid_set, format!("+FLAGS ({})", flags));
        res.map_err(|e| self.map_imap_err(e))?;
        Ok(())
    }

    pub fn remove_flags(&mut self, folder: &str, uid: u32, flags: &str) -> Result<(), AppError> {
        self.select_folder_if_needed(folder)?;
        let res = self
            .session()
            .uid_store(uid.to_string(), format!("-FLAGS ({})", flags));
        res.map_err(|e| self.map_imap_err(e))?;
        Ok(())
    }

    /// Remove a flag from a slice of UIDs using chunked `UID STORE <uid_set> -FLAGS.SILENT (<flag>)`.
    pub fn remove_flags_bulk(
        &mut self,
        folder: &str,
        uids: &[u32],
        flags: &str,
    ) -> Result<(), AppError> {
        if uids.is_empty() {
            return Ok(());
        }
        self.select_folder_if_needed(folder)?;
        let query = format!("-FLAGS.SILENT ({})", flags);
        for chunk in uids.chunks(BULK_UID_CHUNK) {
            let uid_set = format_uid_set(chunk);
            let res = self.session().uid_store(&uid_set, &query);
            res.map_err(|e| self.map_imap_err(e))?;
        }
        Ok(())
    }

    pub fn delete_email(&mut self, folder: &str, uid: u32) -> Result<(), AppError> {
        self.select_folder_if_needed(folder)?;
        let (has_uidplus, _) = self.cached_capabilities()?;
        if !has_uidplus {
            return Err(AppError::Validation(
                "Server does not support UID-scoped expunge".into(),
            ));
        }
        self.set_flags(folder, uid, "\\Deleted")?;
        let res = self.session().uid_expunge(uid.to_string());
        res.map_err(|e| self.map_imap_err(e))?;
        Ok(())
    }

    /// Permanently delete a slice of UIDs using chunked `UID STORE <uid_set> +FLAGS.SILENT (\Deleted)`
    /// followed by `UID EXPUNGE <uid_set>`. Fails closed when the server does not advertise `UIDPLUS`
    /// so unrelated `\Deleted` messages are never expunged.
    pub fn delete_emails_bulk(&mut self, folder: &str, uids: &[u32]) -> Result<(), AppError> {
        if uids.is_empty() {
            return Ok(());
        }
        self.select_folder_if_needed(folder)?;
        let (has_uidplus, _) = self.cached_capabilities()?;
        if !has_uidplus {
            return Err(AppError::Validation(
                "Server does not support UID-scoped expunge".into(),
            ));
        }
        for chunk in uids.chunks(BULK_UID_CHUNK) {
            let uid_set = format_uid_set(chunk);
            let store_res = self
                .session()
                .uid_store(&uid_set, "+FLAGS.SILENT (\\Deleted)");
            store_res.map_err(|e| self.map_imap_err(e))?;
            let expunge_res = self.session().uid_expunge(&uid_set);
            expunge_res.map_err(|e| self.map_imap_err(e))?;
        }
        Ok(())
    }

    pub fn expunge(&mut self) -> Result<(), AppError> {
        Err(AppError::Validation(
            "Expunge requires an explicit message UID".to_string(),
        ))
    }

    pub fn move_email(
        &mut self,
        folder: &str,
        uid: u32,
        target_folder: &str,
    ) -> Result<(), AppError> {
        self.select_folder_if_needed(folder)?;
        let (_, has_move) = self.cached_capabilities()?;
        if !has_move {
            return Err(AppError::Validation(
                "Server does not support safe message moves".to_string(),
            ));
        }
        let res = self.session().uid_mv(uid.to_string(), target_folder);
        res.map_err(|e| self.map_imap_err(e))?;
        Ok(())
    }

    /// Atomically move a slice of UIDs into `target_folder` using chunked `UID MOVE`.
    /// Fails closed when the server does not advertise `MOVE`.
    pub fn move_emails_bulk(
        &mut self,
        folder: &str,
        uids: &[u32],
        target_folder: &str,
    ) -> Result<(), AppError> {
        if uids.is_empty() {
            return Ok(());
        }
        self.select_folder_if_needed(folder)?;
        let (_, has_move) = self.cached_capabilities()?;
        if !has_move {
            return Err(AppError::Validation(
                "Server does not support safe message moves".to_string(),
            ));
        }
        for chunk in uids.chunks(BULK_UID_CHUNK) {
            let uid_set = format_uid_set(chunk);
            let res = self.session().uid_mv(&uid_set, target_folder);
            res.map_err(|e| self.map_imap_err(e))?;
        }
        Ok(())
    }

    fn parse_body_with_mdn(body_bytes: &[u8]) -> Result<BodyFetchWithMdn, AppError> {
        let parsed = mail_parser::MessageParser::default()
            .parse(body_bytes)
            .ok_or_else(|| AppError::Internal("Failed to parse email body".to_string()))?;

        let body_text = parsed.body_text(0).map(|s| s.to_string());
        let body_html = parsed.body_html(0).map(|s| s.to_string());

        let mdn_requested = parsed
            .header_raw("Disposition-Notification-To")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Ok(BodyFetchWithMdn {
            body_text,
            body_html,
            mdn_requested,
        })
    }

    pub fn fetch_body_with_mdn_by_uid(
        &mut self,
        folder: &str,
        uid: u32,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        self.fetch_body_with_mdn_by_uid_hinted(folder, uid, None, false)
    }

    /// Like [`Self::fetch_body_with_mdn_by_uid`], with optional size and attachment hints from
    /// the local envelope cache. Small attachment-free messages go straight to `BODY.PEEK[]` in
    /// one RTT; large messages (`>= 64 KiB`) probe `(BODYSTRUCTURE RFC822.SIZE)` and fetch only
    /// `text/plain` / `text/html` parts + `Disposition-Notification-To` header so multi-MB
    /// attachments are never downloaded during body display or backfill.
    pub fn fetch_body_with_mdn_by_uid_hinted(
        &mut self,
        folder: &str,
        uid: u32,
        size_hint: Option<u64>,
        has_attachments_hint: bool,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        self.select_folder_if_needed(folder)?;

        if size_hint.is_some_and(|s| s < u64::from(BODY_PARTS_ONLY_SIZE_THRESHOLD))
            && !has_attachments_hint
        {
            return self.fetch_full_body_with_mdn_by_uid_selected(uid);
        }

        let probe_res = self
            .session()
            .uid_fetch(uid.to_string(), "(BODYSTRUCTURE RFC822.SIZE)");
        let probe = probe_res.map_err(|e| self.map_imap_err(e))?;
        let Some(meta) = probe.iter().next() else {
            return Ok(None);
        };

        let rfc822_size = meta.size.unwrap_or(0);
        if rfc822_size >= BODY_PARTS_ONLY_SIZE_THRESHOLD {
            if let Some(structure) = meta.bodystructure() {
                let plan = plan_body_parts(structure);
                if !plan.requires_full_rfc822
                    && (plan.text_plain.is_some() || plan.text_html.is_some())
                {
                    if let Some(body) = self.fetch_planned_body_parts(uid, &plan)? {
                        return Ok(Some(body));
                    }
                }
            }
        }

        self.fetch_full_body_with_mdn_by_uid_selected(uid)
    }

    fn fetch_planned_body_parts(
        &mut self,
        uid: u32,
        plan: &BodyFetchPlan,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        let mut items = Vec::with_capacity(3);
        if let Some(ref plain) = plan.text_plain {
            items.push(format!("BODY.PEEK[{}]", plain.part_id));
        }
        if let Some(ref html) = plan.text_html {
            items.push(format!("BODY.PEEK[{}]", html.part_id));
        }
        items.push("BODY.PEEK[HEADER.FIELDS (Disposition-Notification-To)]".to_string());

        let query = format!("({})", items.join(" "));
        let res = self.session().uid_fetch(uid.to_string(), &query);
        let messages = res.map_err(|e| self.map_imap_err(e))?;
        let Some(message) = messages.iter().next() else {
            return Ok(None);
        };

        let mut body_text = None;
        if let Some(ref plain) = plan.text_plain {
            let section_path = SectionPath::Part(plain.section_path.clone(), None);
            if let Some(raw) = message.section(&section_path) {
                body_text = Some(decode_body_part_text(
                    raw,
                    plain.transfer_encoding,
                    plain.charset.as_deref(),
                )?);
            }
        }

        let mut body_html = None;
        if let Some(ref html) = plan.text_html {
            let section_path = SectionPath::Part(html.section_path.clone(), None);
            if let Some(raw) = message.section(&section_path) {
                body_html = Some(decode_body_part_text(
                    raw,
                    html.transfer_encoding,
                    html.charset.as_deref(),
                )?);
            }
        }

        if body_text.is_none() && body_html.is_none() {
            return Ok(None);
        }

        let mdn_requested = message.header().and_then(parse_mdn_header);

        Ok(Some(BodyFetchWithMdn {
            body_text,
            body_html,
            mdn_requested,
        }))
    }

    fn fetch_full_body_with_mdn_by_uid_selected(
        &mut self,
        uid: u32,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        let res = self.session().uid_fetch(uid.to_string(), "BODY.PEEK[]");
        let messages = res.map_err(|e| self.map_imap_err(e))?;

        let message = match messages.iter().next() {
            Some(m) => m,
            None => return Ok(None),
        };

        let body_bytes = match message.body() {
            Some(b) => b,
            None => return Ok(None),
        };

        Self::parse_body_with_mdn(body_bytes).map(Some)
    }

    /// Fetches multiple message bodies in chunked `UID FETCH u1,...,u25 BODY.PEEK[]`
    /// commands (capped at 4 MiB per chunk response). On any chunk error, missing UID
    /// attribute, or oversized response, automatically falls back to 1-by-1 fetches
    /// for that chunk.
    pub fn fetch_bodies_by_uids(
        &mut self,
        folder: &str,
        uids: &[u32],
    ) -> Result<std::collections::HashMap<u32, Option<BodyFetchWithMdn>>, AppError> {
        const BACKFILL_UID_FETCH_CHUNK: usize = 25;
        const BACKFILL_UID_FETCH_MAX_BYTES: usize = 4 * 1024 * 1024;

        let mut results = std::collections::HashMap::with_capacity(uids.len());
        if uids.is_empty() {
            return Ok(results);
        }

        self.select_folder_if_needed(folder)?;

        for chunk in uids.chunks(BACKFILL_UID_FETCH_CHUNK) {
            let uid_set = chunk
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let fetched = self.session().uid_fetch(&uid_set, "BODY.PEEK[]");
            let mut use_fallback = false;
            let mut chunk_results = std::collections::HashMap::with_capacity(chunk.len());

            match fetched {
                Ok(messages) => {
                    let mut total_bytes = 0usize;
                    let requested: std::collections::HashSet<u32> = chunk.iter().copied().collect();
                    for message in messages.iter() {
                        let Some(uid) = message.uid else {
                            use_fallback = true;
                            break;
                        };
                        if !requested.contains(&uid) {
                            continue;
                        }
                        let Some(body_bytes) = message.body() else {
                            chunk_results.insert(uid, None);
                            continue;
                        };
                        total_bytes = total_bytes.saturating_add(body_bytes.len());
                        if total_bytes > BACKFILL_UID_FETCH_MAX_BYTES {
                            use_fallback = true;
                            break;
                        }
                        match Self::parse_body_with_mdn(body_bytes) {
                            Ok(parsed) => {
                                chunk_results.insert(uid, Some(parsed));
                            }
                            Err(_) => {
                                use_fallback = true;
                                break;
                            }
                        }
                    }
                    if !use_fallback {
                        for &uid in chunk {
                            results.insert(uid, chunk_results.remove(&uid).flatten());
                        }
                    }
                }
                Err(_) => {
                    use_fallback = true;
                }
            }

            if use_fallback {
                for &uid in chunk {
                    let body = self.fetch_body_with_mdn_by_uid(folder, uid)?;
                    results.insert(uid, body);
                }
            }
        }

        Ok(results)
    }

    /// APPEND one complete RFC 5322 message to `folder` with `flags`.
    pub fn append(
        &mut self,
        folder: &str,
        content: &[u8],
        flags: &[imap::types::Flag<'_>],
    ) -> Result<(), AppError> {
        self.session()
            .append_with_flags(folder, content, flags)
            .map_err(|e| AppError::Network(format!("APPEND failed: {e}")))
    }

    pub fn create_folder(&mut self, folder_name: &str) -> Result<(), AppError> {
        self.session()
            .create(folder_name)
            .map_err(|e| AppError::Network(format!("Failed to create folder: {}", e)))?;
        Ok(())
    }

    pub fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), AppError> {
        self.session()
            .rename(from, to)
            .map_err(|e| AppError::Network(format!("Failed to rename folder: {}", e)))?;
        Ok(())
    }

    pub fn delete_folder(&mut self, folder_name: &str) -> Result<(), AppError> {
        self.session()
            .delete(folder_name)
            .map_err(|e| AppError::Network(format!("Failed to delete folder: {}", e)))?;
        Ok(())
    }

    pub fn logout(&mut self) -> Result<(), AppError> {
        self.selected_folder = None;
        self.selected_folder_uid_validity = None;
        self.cached_capabilities = None;
        if let Some(mut session) = self.session.take() {
            if self.connection_broken {
                return Ok(());
            }
            session
                .logout()
                .map_err(|e| AppError::Network(e.to_string()))?;
        }
        Ok(())
    }

    pub fn noop(&mut self) -> Result<(), AppError> {
        let res = self.session().noop();
        res.map_err(|e| self.map_imap_err(e))?;
        Ok(())
    }

    pub fn mark_pooled(&mut self) {
        self.pooled = true;
    }

    pub fn clear_selected_folder(&mut self) {
        self.selected_folder = None;
        self.selected_folder_uid_validity = None;
    }

    /// Take ownership of the underlying IMAP session.
    /// Used by the IDLE worker which needs direct session access for `wait_while`.
    pub fn take_session(mut self) -> Option<Session<ImapTlsStream>> {
        self.pooled = true; // prevent Drop from logging out
        self.selected_folder = None;
        self.selected_folder_uid_validity = None;
        self.cached_capabilities = None;
        self.session.take()
    }

    pub fn idle_wait(
        &mut self,
        folder: &str,
        timeout: std::time::Duration,
    ) -> Result<bool, AppError> {
        self.select_folder_if_needed(folder)?;

        let idle_handle = self
            .session()
            .idle()
            .map_err(|e| AppError::Network(e.to_string()))?;

        let result = idle_handle
            .wait_with_timeout(timeout)
            .map_err(|e| AppError::Network(e.to_string()))?;

        Ok(matches!(
            result,
            imap::extensions::idle::WaitOutcome::MailboxChanged
        ))
    }
}

impl Drop for ImapClient {
    fn drop(&mut self) {
        if self.pooled || self.connection_broken {
            self.session = None;
            return;
        }
        if let Some(mut session) = self.session.take() {
            let _ = session.logout();
        }
    }
}

/// RFC 3501 §5.1.3 — IMAP Modified UTF-7 decoder.
/// `&` starts a modified-base64 section (using `,` instead of `/`), terminated by `-`.
/// The base64 payload encodes big-endian UTF-16. `&-` is a literal `&`.
fn decode_imap_utf7(bytes: &[u8]) -> String {
    let input = String::from_utf8_lossy(bytes);
    let mut result = String::new();
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '&' {
            result.push(ch);
            continue;
        }
        match chars.peek() {
            Some(&'-') => {
                chars.next();
                result.push('&');
            }
            _ => {
                let mut payload = String::new();
                let mut terminated = false;
                for c in chars.by_ref() {
                    if c == '-' {
                        terminated = true;
                        break;
                    }
                    payload.push(c);
                }
                if !terminated {
                    // Malformed: unterminated &, emit raw chars
                    result.push('&');
                    result.push_str(&payload);
                    continue;
                }
                let standard_b64: String = payload
                    .chars()
                    .map(|c| if c == ',' { '/' } else { c })
                    .collect();
                if let Some(utf16_bytes) = decode_base64_bytes(&standard_b64) {
                    let mut utf16 = Vec::new();
                    let mut i = 0;
                    while i + 1 < utf16_bytes.len() {
                        utf16.push(u16::from_be_bytes([utf16_bytes[i], utf16_bytes[i + 1]]));
                        i += 2;
                    }
                    if let Ok(decoded) = String::from_utf16(&utf16) {
                        result.push_str(&decoded);
                    } else {
                        // Invalid UTF-16, emit raw
                        result.push('&');
                        result.push_str(&payload);
                        result.push('-');
                    }
                }
            }
        }
    }
    result
}

fn decode_base64_bytes(input: &str) -> Option<Vec<u8>> {
    fn b64_val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut out = Vec::new();

    for &byte in input.as_bytes() {
        if let Some(val) = b64_val(byte) {
            buf = (buf << 6) | val as u32;
            bits += 6;
            while bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
                buf &= (1 << bits) - 1;
            }
        }
    }
    Some(out)
}

fn extract_first_address(addrs: &Option<Vec<imap_proto::Address<'_>>>) -> String {
    addrs
        .as_ref()
        .and_then(|list: &Vec<imap_proto::Address<'_>>| list.first())
        .map(|a| {
            let mailbox = a
                .mailbox
                .map(|m| String::from_utf8_lossy(m).to_string())
                .unwrap_or_default();
            let host = a
                .host
                .map(|h| String::from_utf8_lossy(h).to_string())
                .unwrap_or_default();
            if host.is_empty() {
                mailbox
            } else {
                format!("{}@{}", mailbox, host)
            }
        })
        .unwrap_or_default()
}

fn extract_first_name(addrs: &Option<Vec<imap_proto::Address<'_>>>) -> Option<String> {
    addrs
        .as_ref()
        .and_then(|list: &Vec<imap_proto::Address<'_>>| list.first())
        .and_then(|a| {
            a.name
                .map(decode_rfc2047_header)
                .filter(|n: &String| !n.is_empty())
        })
}

fn extract_addresses(addrs: &Option<Vec<imap_proto::Address<'_>>>) -> Vec<String> {
    addrs
        .as_ref()
        .map(|list: &Vec<imap_proto::Address<'_>>| {
            list.iter()
                .map(|a| {
                    let mailbox = a
                        .mailbox
                        .map(|m| String::from_utf8_lossy(m).to_string())
                        .unwrap_or_default();
                    let host = a
                        .host
                        .map(|h| String::from_utf8_lossy(h).to_string())
                        .unwrap_or_default();
                    if host.is_empty() {
                        mailbox
                    } else {
                        format!("{}@{}", mailbox, host)
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn collect_attachments(body: &BodyStructure<'_>, prefix: &[u32]) -> Vec<ImapAttachmentMeta> {
    match body {
        BodyStructure::Basic { common, other, .. } | BodyStructure::Text { common, other, .. } => {
            if is_attachment(common.disposition.as_ref()) {
                vec![ImapAttachmentMeta {
                    part_id: part_path_string(prefix),
                    filename: attachment_filename(
                        common.disposition.as_ref(),
                        common.ty.params.as_ref(),
                    ),
                    mime_type: format!("{}/{}", common.ty.ty, common.ty.subtype),
                    size: other.octets as i64,
                    content_id: other.id.map(|s| s.to_string()),
                }]
            } else {
                vec![]
            }
        }
        BodyStructure::Message {
            common,
            other,
            body,
            ..
        } => {
            let mut attachments = Vec::new();
            if is_attachment(common.disposition.as_ref()) {
                attachments.push(ImapAttachmentMeta {
                    part_id: part_path_string(prefix),
                    filename: attachment_filename(
                        common.disposition.as_ref(),
                        common.ty.params.as_ref(),
                    ),
                    mime_type: format!("{}/{}", common.ty.ty, common.ty.subtype),
                    size: other.octets as i64,
                    content_id: other.id.map(|s| s.to_string()),
                });
            }
            let mut nested_prefix = prefix.to_vec();
            nested_prefix.push(1);
            attachments.extend(collect_attachments(body, &nested_prefix));
            attachments
        }
        BodyStructure::Multipart { common, bodies, .. } => {
            let mut attachments = Vec::new();
            if is_attachment(common.disposition.as_ref()) {
                attachments.push(ImapAttachmentMeta {
                    part_id: part_path_string(prefix),
                    filename: attachment_filename(
                        common.disposition.as_ref(),
                        common.ty.params.as_ref(),
                    ),
                    mime_type: format!("{}/{}", common.ty.ty, common.ty.subtype),
                    size: 0,
                    content_id: None,
                });
            }
            for (idx, part) in bodies.iter().enumerate() {
                let mut next_prefix = prefix.to_vec();
                next_prefix.push((idx + 1) as u32);
                attachments.extend(collect_attachments(part, &next_prefix));
            }
            attachments
        }
    }
}

fn is_attachment(disposition: Option<&ContentDisposition<'_>>) -> bool {
    disposition
        .map(|disp| disp.ty.eq_ignore_ascii_case("attachment"))
        .unwrap_or(false)
}

fn attachment_filename(
    disposition: Option<&ContentDisposition<'_>>,
    params: Option<&Vec<(&str, &str)>>,
) -> Option<String> {
    disposition
        .and_then(|d| d.params.as_ref())
        .and_then(|pairs| {
            pairs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("filename"))
                .map(|(_, v)| (*v).to_string())
        })
        .or_else(|| {
            params.and_then(|pairs| {
                pairs
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("name"))
                    .map(|(_, v)| (*v).to_string())
            })
        })
}

fn part_path_string(prefix: &[u32]) -> String {
    prefix
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

fn part_path_from_string(part_id: &str) -> Vec<u32> {
    part_id
        .split('.')
        .filter_map(|part| part.parse::<u32>().ok())
        .collect()
}

fn part_id_to_section_path(part_id: &str) -> Result<SectionPath, AppError> {
    let parts = part_path_from_string(part_id);
    if parts.is_empty() {
        return Err(AppError::Validation(
            "Invalid attachment part id".to_string(),
        ));
    }
    Ok(SectionPath::Part(parts, None))
}

fn find_part_by_path<'a>(
    body: &'a BodyStructure<'a>,
    path: Vec<u32>,
) -> Option<&'a BodyStructure<'a>> {
    if path.is_empty() {
        return Some(body);
    }

    match body {
        BodyStructure::Basic { .. } | BodyStructure::Text { .. } => None,
        BodyStructure::Message { body: nested, .. } => {
            if path == vec![1] {
                Some(nested)
            } else {
                None
            }
        }
        BodyStructure::Multipart { bodies, .. } => {
            let idx = path[0].checked_sub(1)? as usize;
            let next = bodies.get(idx)?;
            if path.len() == 1 {
                Some(next)
            } else {
                find_part_by_path(next, path[1..].to_vec())
            }
        }
    }
}

fn part_transfer_encoding_name(body: &BodyStructure<'_>) -> &'static str {
    match body {
        BodyStructure::Basic { other, .. }
        | BodyStructure::Text { other, .. }
        | BodyStructure::Message { other, .. } => match other.transfer_encoding {
            ContentEncoding::Base64 => "base64",
            ContentEncoding::QuotedPrintable => "quoted-printable",
            _ => "other",
        },
        BodyStructure::Multipart { .. } => "other",
    }
}

fn decode_attachment_bytes(bytes: &[u8], encoding: &'static str) -> Result<Vec<u8>, AppError> {
    match encoding {
        "base64" => mail_parser::decoders::base64::base64_decode(bytes)
            .ok_or_else(|| AppError::Internal("Failed to decode base64 attachment".to_string())),
        "quoted-printable" => {
            mail_parser::decoders::quoted_printable::quoted_printable_decode(bytes).ok_or_else(
                || AppError::Internal("Failed to decode quoted-printable attachment".to_string()),
            )
        }
        _ => Ok(bytes.to_vec()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BodyPartPlan {
    part_id: String,
    section_path: Vec<u32>,
    transfer_encoding: &'static str,
    charset: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BodyFetchPlan {
    text_plain: Option<BodyPartPlan>,
    text_html: Option<BodyPartPlan>,
    has_non_body_parts: bool,
    requires_full_rfc822: bool,
}

fn plan_body_parts(structure: &BodyStructure<'_>) -> BodyFetchPlan {
    let mut plan = BodyFetchPlan::default();
    collect_body_parts(structure, &[], &mut plan);
    plan
}

fn collect_body_parts(body: &BodyStructure<'_>, prefix: &[u32], plan: &mut BodyFetchPlan) {
    if plan.requires_full_rfc822 {
        return;
    }
    match body {
        BodyStructure::Multipart { common, bodies, .. } => {
            if common.ty.subtype.eq_ignore_ascii_case("signed")
                || common.ty.subtype.eq_ignore_ascii_case("encrypted")
            {
                plan.requires_full_rfc822 = true;
                return;
            }
            for (idx, part) in bodies.iter().enumerate() {
                let mut next_prefix = prefix.to_vec();
                next_prefix.push((idx + 1) as u32);
                collect_body_parts(part, &next_prefix, plan);
                if plan.requires_full_rfc822 {
                    return;
                }
            }
        }
        BodyStructure::Message { .. } => {
            // Embedded message/rfc822 is a forwarded attachment; do not extract its body
            // as the outer message's body.
            plan.has_non_body_parts = true;
        }
        BodyStructure::Basic { common, .. } | BodyStructure::Text { common, .. } => {
            if common.ty.ty.eq_ignore_ascii_case("application")
                && (common.ty.subtype.eq_ignore_ascii_case("pkcs7-mime")
                    || common.ty.subtype.eq_ignore_ascii_case("pkcs7-signature")
                    || common.ty.subtype.eq_ignore_ascii_case("pgp-encrypted")
                    || common.ty.subtype.eq_ignore_ascii_case("pgp-signature"))
            {
                plan.requires_full_rfc822 = true;
                return;
            }
            if is_attachment(common.disposition.as_ref()) {
                plan.has_non_body_parts = true;
                return;
            }
            let section_path = if prefix.is_empty() {
                vec![1]
            } else {
                prefix.to_vec()
            };
            let part_plan = || BodyPartPlan {
                part_id: part_path_string(&section_path),
                section_path: section_path.clone(),
                transfer_encoding: part_transfer_encoding_name(body),
                charset: extract_charset(common.ty.params.as_ref()),
            };
            if common.ty.ty.eq_ignore_ascii_case("text")
                && common.ty.subtype.eq_ignore_ascii_case("plain")
            {
                if plan.text_plain.is_none() {
                    plan.text_plain = Some(part_plan());
                }
            } else if common.ty.ty.eq_ignore_ascii_case("text")
                && common.ty.subtype.eq_ignore_ascii_case("html")
            {
                if plan.text_html.is_none() {
                    plan.text_html = Some(part_plan());
                }
            } else {
                plan.has_non_body_parts = true;
            }
        }
    }
}

fn extract_charset(params: Option<&Vec<(&str, &str)>>) -> Option<String> {
    params.and_then(|pairs| {
        pairs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("charset"))
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

fn decode_body_part_text(
    raw: &[u8],
    encoding: &'static str,
    charset: Option<&str>,
) -> Result<String, AppError> {
    let decoded = decode_attachment_bytes(raw, encoding)?;
    if let Some(cs) = charset.filter(|c| {
        !c.is_empty()
            && !c.eq_ignore_ascii_case("utf-8")
            && !c.eq_ignore_ascii_case("utf8")
            && !c.eq_ignore_ascii_case("us-ascii")
            && !c.eq_ignore_ascii_case("ascii")
    }) {
        if let Some(decoder) = mail_parser::decoders::charsets::map::charset_decoder(cs.as_bytes())
        {
            return Ok(decoder(&decoded));
        }
    }
    Ok(String::from_utf8_lossy(&decoded).into_owned())
}

fn parse_mdn_header(header_bytes: &[u8]) -> Option<String> {
    if header_bytes.is_empty() {
        return None;
    }
    let mut raw = header_bytes.to_vec();
    if !raw.ends_with(b"\r\n\r\n") && !raw.ends_with(b"\n\n") {
        raw.extend_from_slice(b"\r\n\r\n");
    }
    mail_parser::MessageParser::default()
        .parse(&raw)?
        .header_raw("Disposition-Notification-To")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn quote_imap_mailbox(folder: &str) -> String {
    let escaped = folder.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn parse_status_response(raw: &[u8]) -> Option<FolderStatus> {
    let text = String::from_utf8_lossy(raw);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.len() < 9 || !trimmed[..9].eq_ignore_ascii_case("* STATUS ") {
            continue;
        }
        let open = trimmed.rfind('(')?;
        let close = trimmed.rfind(')')?;
        if close <= open {
            continue;
        }
        let inner = &trimmed[open + 1..close];
        let mut tokens = inner.split_ascii_whitespace();
        let mut uid_validity = None;
        let mut uid_next = None;
        let mut messages = None;
        let mut highest_modseq = None;
        while let (Some(key), Some(val)) = (tokens.next(), tokens.next()) {
            if key.eq_ignore_ascii_case("UIDVALIDITY") {
                uid_validity = val.parse::<u32>().ok();
            } else if key.eq_ignore_ascii_case("UIDNEXT") {
                uid_next = val.parse::<u32>().ok();
            } else if key.eq_ignore_ascii_case("MESSAGES") {
                messages = val.parse::<u32>().ok();
            } else if key.eq_ignore_ascii_case("HIGHESTMODSEQ") {
                highest_modseq = val.parse::<u64>().ok().filter(|&v| v > 0);
            }
        }
        let uid_validity = uid_validity.filter(|&v| v > 0)?;
        let uid_next = uid_next?;
        let messages = messages?;
        return Some(FolderStatus {
            uid_validity,
            uid_next,
            messages,
            highest_modseq,
        });
    }
    None
}

/// IMAP wire form of a LIST attribute (e.g. `\Drafts`). Special-use attributes
/// arrive as `Custom`; `Debug` would render them as `Custom("\\Drafts")`, which
/// `classify_folder` cannot match.
fn name_attribute_string(attr: &imap::types::NameAttribute<'_>) -> String {
    use imap::types::NameAttribute;
    match attr {
        NameAttribute::NoInferiors => "\\Noinferiors".to_string(),
        NameAttribute::NoSelect => "\\Noselect".to_string(),
        NameAttribute::Marked => "\\Marked".to_string(),
        NameAttribute::Unmarked => "\\Unmarked".to_string(),
        NameAttribute::Custom(s) => s.to_string(),
    }
}

#[cfg(test)]
#[path = "imap_review_tests.rs"]
mod review_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_attribute_string_keeps_special_use_classifiable() {
        use crate::folder_normalize::classify_folder;
        use crate::models::folder::FolderType;
        use imap::types::NameAttribute;

        let drafts = NameAttribute::from("\\Drafts");
        assert_eq!(name_attribute_string(&drafts), "\\Drafts");
        assert_eq!(
            name_attribute_string(&NameAttribute::NoSelect),
            "\\Noselect"
        );

        let attrs = [name_attribute_string(&drafts)];
        let refs: Vec<&str> = attrs.iter().map(String::as_str).collect();
        let metadata = normalize_folder(
            "[Gmail]/Drafts",
            "[Gmail]/Drafts".to_string(),
            &refs,
            Some("/"),
        );
        assert!(matches!(classify_folder(&metadata), FolderType::Drafts));

        let noselect = [name_attribute_string(&NameAttribute::NoSelect)];
        let refs: Vec<&str> = noselect.iter().map(String::as_str).collect();
        assert!(
            !normalize_folder("[Gmail]", "[Gmail]".to_string(), &refs, Some("/")).is_selectable
        );
    }

    #[test]
    fn test_decode_rfc2047_ascii_passthrough() {
        let input = b"Hello World";
        assert_eq!(decode_rfc2047_header(input), "Hello World");
    }

    #[test]
    fn test_decode_rfc2047_utf8_base64() {
        let input = b"=?UTF-8?B?SGVsbG8gV29ybGQ=?=";
        assert_eq!(decode_rfc2047_header(input), "Hello World");
    }

    #[test]
    fn test_decode_rfc2047_utf8_base64_japanese() {
        let input = b"=?UTF-8?B?5pys6Kqe44Gu5ZCN?=";
        assert_eq!(decode_rfc2047_header(input), "本語の名");
    }

    #[test]
    fn test_decode_rfc2047_iso8859_1_quoted_printable() {
        let input = b"=?ISO-8859-1?Q?Hello_World?=";
        assert_eq!(decode_rfc2047_header(input), "Hello World");
    }

    #[test]
    fn test_decode_rfc2047_iso8859_1_quoted_printable_special() {
        let input = b"=?ISO-8859-1?Q?Caf=e9?=";
        assert_eq!(decode_rfc2047_header(input), "Café");
    }

    #[test]
    fn test_decode_rfc2047_mixed_encoded_plain() {
        let input = b"Hello =?UTF-8?B?V29ybGQ=?= Test";
        assert_eq!(decode_rfc2047_header(input), "Hello World Test");
    }

    #[test]
    fn test_decode_rfc2047_empty_input() {
        let input = b"";
        assert_eq!(decode_rfc2047_header(input), "");
    }

    #[test]
    fn test_decode_rfc2047_invalid_fallback() {
        let input = b"\xff\xfe invalid utf8";
        let result = decode_rfc2047_header(input);
        assert!(!result.is_empty());
    }

    #[test]
    fn test_decode_rfc2047_unescapes_imap_quoted_backslash_quote() {
        let input = br#"Ordered: \"Ikari Disinfection Drain Cleaner\""#;
        assert_eq!(
            decode_rfc2047_header(input),
            r#"Ordered: "Ikari Disinfection Drain Cleaner""#,
        );
    }

    #[test]
    fn test_decode_rfc2047_unescapes_imap_quoted_double_backslash() {
        let input = br"Path: C:\\Users\\foo";
        assert_eq!(decode_rfc2047_header(input), r"Path: C:\Users\foo");
    }

    #[test]
    fn test_decode_rfc2047_preserves_lone_backslash_before_non_special() {
        let input = br"Latex: \alpha + \beta";
        assert_eq!(decode_rfc2047_header(input), r"Latex: \alpha + \beta");
    }

    #[test]
    fn test_decode_rfc2047_unescape_then_rfc2047_decode() {
        let input = br#"=?UTF-8?Q?Re:?= \"Quoted\""#;
        assert_eq!(decode_rfc2047_header(input), r#"Re: "Quoted""#);
    }

    fn loopback_tls_client(
        mut handler: impl FnMut(&str, &str) -> Option<String> + Send + 'static,
    ) -> (
        ImapClient,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::sync::{Arc, Mutex};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = rustls::pki_types::CertificateDer::from(
            include_bytes!("imap_review_fixtures/localhost.der").to_vec(),
        );
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("imap_review_fixtures/localhost-key.der").to_vec(),
        );
        let server_config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key.into())
                .expect("valid TLS server config"),
        );
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).expect("add localhost cert");
        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&commands);

        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().expect("accept client");
            let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = socket.set_write_timeout(Some(Duration::from_secs(5)));
            let conn = rustls::ServerConnection::new(server_config).unwrap();
            let mut wire = BufReader::new(rustls::StreamOwned::new(conn, socket));
            let _ = wire.get_mut().write_all(b"* OK IMAP4rev1 server ready\r\n");
            let _ = wire.get_mut().flush();

            for _ in 0..128 {
                let mut line = String::new();
                if wire.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end();
                if trimmed.is_empty() {
                    continue;
                }
                let (tag, command) = trimmed.split_once(' ').unwrap_or((trimmed, ""));
                recorded.lock().unwrap().push(command.to_string());
                match handler(tag, command) {
                    Some(reply) => {
                        if wire.get_mut().write_all(reply.as_bytes()).is_err() {
                            break;
                        }
                        let _ = wire.get_mut().flush();
                        if command.eq_ignore_ascii_case("LOGOUT") {
                            break;
                        }
                    }
                    None => {
                        let _ = wire.get_ref().sock.shutdown(Shutdown::Both);
                        break;
                    }
                }
            }
        });

        let tcp = TcpStream::connect(addr).expect("connect loopback");
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let client = ImapClient::login_tls(tcp, "localhost", "user", "pass", client_config)
            .expect("TLS login");
        (client, commands, server)
    }

    #[test]
    fn capability_cached_and_bulk_commands_use_single_uid_set() {
        let (mut client, commands, server) = loopback_tls_client(|tag, command| {
            let upper = command.to_uppercase();
            if upper.starts_with("SELECT ") {
                Some(format!(
                    "* 10 EXISTS\r\n* OK [UIDVALIDITY 1234] epoch\r\n{tag} OK [READ-WRITE] complete\r\n"
                ))
            } else if upper == "CAPABILITY" {
                Some(format!(
                    "* CAPABILITY IMAP4rev1 MOVE UIDPLUS\r\n{tag} OK complete\r\n"
                ))
            } else if upper == "LOGOUT" {
                Some(format!("* BYE done\r\n{tag} OK complete\r\n"))
            } else {
                Some(format!("{tag} OK complete\r\n"))
            }
        });

        client
            .remove_flags_bulk("INBOX", &[1, 2, 3], "\\Seen")
            .unwrap();
        client
            .remove_flags_bulk("INBOX", &[4, 5], "\\Flagged")
            .unwrap();
        client
            .move_emails_bulk("INBOX", &[1, 2], "Archive")
            .unwrap();
        client.delete_emails_bulk("INBOX", &[3, 4]).unwrap();
        client.move_email("INBOX", 6, "Archive").unwrap();
        client.delete_email("INBOX", 7).unwrap();
        assert!(!client.is_connection_broken());
        client.logout().unwrap();
        server.join().unwrap();

        let cmds = commands.lock().unwrap();
        let cap_count = cmds
            .iter()
            .filter(|c| c.eq_ignore_ascii_case("CAPABILITY"))
            .count();
        assert_eq!(
            cap_count, 1,
            "CAPABILITY must be queried at most once per session: {cmds:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| c == "UID STORE 1,2,3 -FLAGS.SILENT (\\Seen)"),
            "{cmds:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| c == "UID STORE 4,5 -FLAGS.SILENT (\\Flagged)"),
            "{cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.starts_with("UID MOVE 1,2 ")),
            "{cmds:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| c == "UID STORE 3,4 +FLAGS.SILENT (\\Deleted)"),
            "{cmds:?}"
        );
        assert!(cmds.iter().any(|c| c == "UID EXPUNGE 3,4"), "{cmds:?}");
    }

    #[test]
    fn connection_broken_distinguishes_eof_from_no_refusal() {
        let (mut client, _commands, server) = loopback_tls_client(|tag, command| {
            let upper = command.to_uppercase();
            if upper.starts_with("SELECT ") {
                Some(format!(
                    "* 10 EXISTS\r\n* OK [UIDVALIDITY 1234] epoch\r\n{tag} OK [READ-WRITE] complete\r\n"
                ))
            } else if upper.starts_with("UID STORE 1 ") {
                Some(format!("{tag} NO store refused\r\n"))
            } else if upper.starts_with("UID STORE 2 ") {
                // Drop TCP connection without replying to simulate a transport drop.
                None
            } else {
                Some(format!("{tag} OK complete\r\n"))
            }
        });

        let refusal = client.set_flags("INBOX", 1, "\\Seen");
        assert!(refusal.is_err());
        assert!(
            !client.is_connection_broken(),
            "IMAP NO refusal must not mark connection broken"
        );

        let drop_err = client.set_flags("INBOX", 2, "\\Seen");
        assert!(drop_err.is_err());
        assert!(
            client.is_connection_broken(),
            "TCP EOF/drop must mark connection broken"
        );

        // Logout on a broken connection must settle immediately without blocking.
        client.logout().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn test_build_imap_search_query_formats_and_escapes_criteria() {
        assert_eq!(
            build_imap_search_query(&ImapSearchCriteria::default()),
            None
        );

        let criteria = ImapSearchCriteria {
            text: Some("quarterly \"report\"".to_string()),
            from: Some("alice@example.com".to_string()),
            to: Some("team@example.com".to_string()),
            subject: Some("Q4\\Summary\r\n".to_string()),
            since: Some("2026-01-15".to_string()),
            before: Some("2026-12-31T23:59:59Z".to_string()),
            is_unread: Some(true),
            is_starred: Some(true),
        };
        let q = build_imap_search_query(&criteria).unwrap();
        assert_eq!(
            q,
            "FROM \"alice@example.com\" TO \"team@example.com\" SUBJECT \"Q4\\\\Summary\" SINCE 15-Jan-2026 BEFORE 31-Dec-2026 UNSEEN FLAGGED TEXT \"quarterly \\\"report\\\"\""
        );
    }

    #[test]
    fn decode_body_part_text_handles_base64_qp_and_iso8859_1() {
        // Base64 UTF-8
        let b64 = decode_body_part_text(b"SGVsbG8g8J+MjQ==", "base64", Some("utf-8")).unwrap();
        assert_eq!(b64, "Hello \u{1f30d}");

        // Quoted-printable UTF-8
        let qp = decode_body_part_text(b"Caf=C3=A9 =\r\nmenu", "quoted-printable", Some("utf-8"))
            .unwrap();
        assert_eq!(qp, "Caf\u{00e9} menu");

        // ISO-8859-1 (Latin-1) 0xE9 == 'é'
        let latin1 = decode_body_part_text(b"Caf\xe9", "8bit", Some("iso-8859-1")).unwrap();
        assert_eq!(latin1, "Caf\u{00e9}");
    }

    #[test]
    fn parse_status_response_parses_modseq_and_ignores_missing() {
        let with_modseq = b"* STATUS \"INBOX\" (MESSAGES 42 UIDNEXT 100 UIDVALIDITY 1234 HIGHESTMODSEQ 987654321)\r\nA1 OK STATUS completed\r\n";
        assert_eq!(
            parse_status_response(with_modseq),
            Some(FolderStatus {
                uid_validity: 1234,
                uid_next: 100,
                messages: 42,
                highest_modseq: Some(987_654_321),
            })
        );

        let without_modseq =
            b"* STATUS \"INBOX\" (MESSAGES 5 UIDNEXT 10 UIDVALIDITY 99)\r\nA1 OK\r\n";
        assert_eq!(
            parse_status_response(without_modseq),
            Some(FolderStatus {
                uid_validity: 99,
                uid_next: 10,
                messages: 5,
                highest_modseq: None,
            })
        );

        assert_eq!(parse_status_response(b"A1 OK complete\r\n"), None);
    }

    #[test]
    fn cached_selected_folder_uid_validity_skips_redundant_selects() {
        let (mut client, commands, server) = loopback_tls_client(|tag, command| {
            let upper = command.to_uppercase();
            if upper.starts_with("SELECT \"INBOX\"") {
                Some(format!(
                    "* 10 EXISTS\r\n* OK [UIDVALIDITY 1111] epoch\r\n{tag} OK [READ-WRITE] complete\r\n"
                ))
            } else if upper.starts_with("SELECT \"ARCHIVE\"") {
                Some(format!(
                    "* 5 EXISTS\r\n* OK [UIDVALIDITY 2222] epoch\r\n{tag} OK [READ-WRITE] complete\r\n"
                ))
            } else if upper == "LOGOUT" {
                Some(format!("* BYE done\r\n{tag} OK complete\r\n"))
            } else {
                Some(format!("{tag} OK complete\r\n"))
            }
        });

        for _ in 0..5 {
            assert_eq!(client.get_uid_validity("INBOX").unwrap(), 1111);
        }
        assert_eq!(client.get_uid_validity("Archive").unwrap(), 2222);
        assert_eq!(client.get_uid_validity("Archive").unwrap(), 2222);
        client.logout().unwrap();
        server.join().unwrap();

        let cmds = commands.lock().unwrap();
        let inbox_selects = cmds
            .iter()
            .filter(|c| c.eq_ignore_ascii_case("SELECT \"INBOX\""))
            .count();
        let archive_selects = cmds
            .iter()
            .filter(|c| c.eq_ignore_ascii_case("SELECT \"Archive\""))
            .count();
        assert_eq!(
            inbox_selects, 1,
            "5 calls on INBOX must issue 1 SELECT: {cmds:?}"
        );
        assert_eq!(
            archive_selects, 1,
            "2 calls on Archive must issue 1 SELECT: {cmds:?}"
        );
    }

    #[test]
    fn fetch_envelopes_before_uid_uses_bounded_window_and_expands_when_sparse() {
        let (mut client, commands, server) = loopback_tls_client(|tag, command| {
            let upper = command.to_uppercase();
            if upper.starts_with("SELECT ") {
                Some(format!(
                    "* 100000 EXISTS\r\n* OK [UIDVALIDITY 777] epoch\r\n{tag} OK [READ-WRITE] complete\r\n"
                ))
            } else if upper == "SEARCH UID 98000:99999" {
                // First bounded window is empty (sparse mailbox).
                Some(format!("* SEARCH\r\n{tag} OK complete\r\n"))
            } else if upper == "SEARCH UID 90000:97999" {
                // Expanded window finds a message at sequence 1.
                Some(format!("* SEARCH 1\r\n{tag} OK complete\r\n"))
            } else if upper.starts_with("FETCH 1:1 ") {
                Some(format!(
                    "* 1 FETCH (UID 91234 FLAGS (\\Seen) ENVELOPE (\"Fri, 04 Sep 2026 23:30:00 -0700\" \"Sparse Mail\" ((NIL NIL \"sender\" \"example.invalid\")) NIL NIL NIL NIL NIL NIL \"<91234@example.invalid>\") RFC822.SIZE 128)\r\n{tag} OK complete\r\n"
                ))
            } else if upper == "LOGOUT" {
                Some(format!("* BYE done\r\n{tag} OK complete\r\n"))
            } else {
                Some(format!("{tag} OK complete\r\n"))
            }
        });

        let (envs, epoch) = client.fetch_envelopes_before_uid("INBOX", 100_000).unwrap();
        client.logout().unwrap();
        server.join().unwrap();

        assert_eq!(epoch, 777);
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].uid, 91234);

        let cmds = commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c == "SEARCH UID 98000:99999"),
            "must search bounded 2000-UID window first: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c == "SEARCH UID 90000:97999"),
            "must expand window when sparse: {cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| c == "SEARCH UID 1:99999"),
            "must never download all 99,999 sequence numbers when bounded window succeeds: {cmds:?}"
        );
    }

    #[test]
    fn fetch_body_parts_only_skips_2mb_pdf_attachment_on_wire() {
        let plain_b64 = "SGVsbG8gZnJvbSBwbGFpbiBwYXJ0"; // "Hello from plain part"
        let html_qp = "<p>Caf=C3=A9 <b>HTML</b></p>";
        let mdn_hdr = "Disposition-Notification-To: boss@example.invalid\r\n\r\n";
        let bytes_sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bytes_sent_srv = std::sync::Arc::clone(&bytes_sent);

        let (mut client, commands, server) = loopback_tls_client(move |tag, command| {
            let upper = command.to_uppercase();
            let reply = if upper.starts_with("SELECT ") {
                format!(
                    "* 10 EXISTS\r\n* OK [UIDVALIDITY 1234] epoch\r\n{tag} OK [READ-WRITE] complete\r\n"
                )
            } else if upper == "UID FETCH 42 (BODYSTRUCTURE RFC822.SIZE)" {
                // multipart/mixed: part 1 = multipart/alternative (1.1 text/plain base64, 1.2 text/html qp),
                // part 2 = application/pdf 2 MiB attachment.
                format!(
                    "* 1 FETCH (UID 42 RFC822.SIZE 2150000 BODYSTRUCTURE (((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"BASE64\" 28 1)(\"TEXT\" \"HTML\" (\"CHARSET\" \"UTF-8\") NIL NIL \"QUOTED-PRINTABLE\" 28 1) \"ALTERNATIVE\")(\"APPLICATION\" \"PDF\" (\"NAME\" \"report.pdf\") NIL NIL \"BASE64\" 2140000 NIL (\"ATTACHMENT\" (\"FILENAME\" \"report.pdf\"))) \"MIXED\"))\r\n{tag} OK complete\r\n"
                )
            } else if upper.starts_with("UID FETCH 42 (BODY.PEEK[1.1]") {
                format!(
                    "* 1 FETCH (UID 42 BODY[1.1] {{{}}}\r\n{} BODY[1.2] {{{}}}\r\n{} BODY[HEADER.FIELDS (DISPOSITION-NOTIFICATION-TO)] {{{}}}\r\n{})\r\n{tag} OK complete\r\n",
                    plain_b64.len(),
                    plain_b64,
                    html_qp.len(),
                    html_qp,
                    mdn_hdr.len(),
                    mdn_hdr
                )
            } else if upper == "LOGOUT" {
                format!("* BYE done\r\n{tag} OK complete\r\n")
            } else {
                format!("{tag} OK complete\r\n")
            };
            bytes_sent_srv.fetch_add(reply.len(), std::sync::atomic::Ordering::Relaxed);
            Some(reply)
        });

        let body = client
            .fetch_body_with_mdn_by_uid_hinted("INBOX", 42, Some(2_150_000), true)
            .unwrap()
            .unwrap();
        client.logout().unwrap();
        server.join().unwrap();

        assert_eq!(body.body_text.as_deref(), Some("Hello from plain part"));
        assert_eq!(
            body.body_html.as_deref(),
            Some("<p>Caf\u{00e9} <b>HTML</b></p>")
        );
        assert_eq!(body.mdn_requested.as_deref(), Some("boss@example.invalid"));

        let cmds = commands.lock().unwrap();
        assert!(
            !cmds.iter().any(|c| c.contains("BODY.PEEK[]")),
            "must NOT download full 2 MiB RFC822 message: {cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| c.contains("BODY.PEEK[2]")),
            "must NOT download 2 MiB PDF attachment part 2: {cmds:?}"
        );
        let wire_bytes = bytes_sent.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            wire_bytes < 2048,
            "wire transfer must stay tiny (<2 KiB instead of 2 MiB), got {wire_bytes} bytes"
        );
    }

    #[test]
    fn fetch_body_parts_only_falls_back_to_full_rfc822_for_multipart_signed() {
        let raw_msg =
            "From: alice@example.invalid\r\nContent-Type: text/plain\r\n\r\nSigned body\r\n";
        let (mut client, commands, server) = loopback_tls_client(move |tag, command| {
            let upper = command.to_uppercase();
            if upper.starts_with("SELECT ") {
                Some(format!(
                    "* 1 EXISTS\r\n* OK [UIDVALIDITY 1234] epoch\r\n{tag} OK [READ-WRITE] complete\r\n"
                ))
            } else if upper == "UID FETCH 42 (BODYSTRUCTURE RFC822.SIZE)" {
                Some(format!(
                    "* 1 FETCH (UID 42 RFC822.SIZE 200000 BODYSTRUCTURE ((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 11 1)(\"APPLICATION\" \"PKCS7-SIGNATURE\" NIL NIL NIL \"BASE64\" 1024) \"SIGNED\"))\r\n{tag} OK complete\r\n"
                ))
            } else if upper == "UID FETCH 42 BODY.PEEK[]" {
                Some(format!(
                    "* 1 FETCH (UID 42 BODY[] {{{}}}\r\n{raw_msg})\r\n{tag} OK complete\r\n",
                    raw_msg.len()
                ))
            } else if upper == "LOGOUT" {
                Some(format!("* BYE done\r\n{tag} OK complete\r\n"))
            } else {
                Some(format!("{tag} OK complete\r\n"))
            }
        });

        let body = client
            .fetch_body_with_mdn_by_uid_hinted("INBOX", 42, Some(200_000), true)
            .unwrap()
            .unwrap();
        client.logout().unwrap();
        server.join().unwrap();

        assert_eq!(body.body_text.as_deref(), Some("Signed body\r\n"));
        let cmds = commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c == "UID FETCH 42 BODY.PEEK[]"),
            "multipart/signed must fall back to full BODY.PEEK[]: {cmds:?}"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_mime_parse_full_rfc822_vs_body_parts_only() {
        use base64::Engine as _;
        use std::time::Instant;

        const COUNT: usize = 100;
        let pdf_raw = vec![0x25u8; 2 * 1024 * 1024]; // 2 MiB PDF payload
        let pdf_b64 = base64::engine::general_purpose::STANDARD.encode(&pdf_raw);
        let plain_body = "Hello team,\r\nPlease find the Q4 report attached.\r\n";
        let html_body = "<html><body><p>Hello team,</p><p>Please find the Q4 report attached.</p></body></html>";
        let plain_b64 = base64::engine::general_purpose::STANDARD.encode(plain_body);
        let html_b64 = base64::engine::general_purpose::STANDARD.encode(html_body);

        let full_rfc822 = format!(
            "From: alice@example.com\r\nTo: bob@example.com\r\nSubject: Q4 Report\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n\
--mix\r\nContent-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n\
--alt\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{plain_b64}\r\n\
--alt\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{html_b64}\r\n\
--alt--\r\n\
--mix\r\nContent-Type: application/pdf; name=\"q4.pdf\"\r\nContent-Disposition: attachment; filename=\"q4.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{pdf_b64}\r\n\
--mix--\r\n"
        );
        let full_bytes = full_rfc822.as_bytes();

        let t0 = Instant::now();
        let mut baseline_parsed_len = 0usize;
        for _ in 0..COUNT {
            let parsed = mail_parser::MessageParser::default()
                .parse(full_bytes)
                .unwrap();
            baseline_parsed_len += parsed.body_text(0).map(|s| s.len()).unwrap_or(0);
            baseline_parsed_len += parsed.body_html(0).map(|s| s.len()).unwrap_or(0);
        }
        let baseline_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let mut optimized_parsed_len = 0usize;
        for _ in 0..COUNT {
            let plain =
                decode_body_part_text(plain_b64.as_bytes(), "base64", Some("utf-8")).unwrap();
            let html = decode_body_part_text(html_b64.as_bytes(), "base64", Some("utf-8")).unwrap();
            optimized_parsed_len += plain.len() + html.len();
        }
        let optimized_ms = t1.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(baseline_parsed_len, optimized_parsed_len);
        let baseline_wire = full_bytes.len() * COUNT;
        let optimized_wire = (plain_b64.len() + html_b64.len()) * COUNT;
        let speedup = baseline_ms / optimized_ms.max(0.001);
        let wire_reduction = baseline_wire as f64 / optimized_wire.max(1) as f64;
        eprintln!(
            "10WH_BENCH imap_100x_2mb_body_parse baseline_ms={baseline_ms:.2} optimized_ms={optimized_ms:.2} speedup={speedup:.1}x baseline_bytes={baseline_wire} optimized_bytes={optimized_wire} wire_reduction={wire_reduction:.1}x"
        );
    }
}
