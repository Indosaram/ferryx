//! The HTTP side of EWS: one POST, the real transport, and sign-in with NTLMv2 or Basic.

use std::io::Read as _;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use base64::prelude::BASE64_STANDARD;
use base64::Engine as _;
use ferryx_mail_core::error::AppError;
use sha2::Digest as _;
use sspi::{
    AuthIdentity, BufferType, ClientRequestFlags, CredentialUse, DataRepresentation, Ntlm,
    SecurityBuffer, Sspi, SspiImpl, Username,
};

use super::soap::MAX_RESPONSE;

#[derive(Debug, Clone, Default)]
pub(crate) struct EwsResponse {
    pub status: u16,
    /// Every `WWW-Authenticate` value.
    pub challenges: Vec<String>,
    pub location: Option<String>,
    /// The leaf certificate of the TLS connection, for channel binding.
    pub peer_certificate: Option<Vec<u8>>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) enum TransportError {
    /// The request never reached the server.
    NotSent(String),
    /// The server may have acted on the request.
    Uncertain(String),
}

/// Posts to one address. NTLM signs in a connection, so implementations keep reusing it.
pub(crate) trait EwsTransport: Send {
    fn post(&self, authorization: Option<&str>, body: &[u8])
        -> Result<EwsResponse, TransportError>;
}

/// A TLS configuration that asks the operating system's verifier on every platform, so a
/// corporate certificate authority installed there is trusted. Cached process-wide so each
/// EWS connection reuses the initialized crypto provider and platform verifier.
fn tls_config() -> Result<std::sync::Arc<rustls::ClientConfig>, AppError> {
    static TLS_CONFIG: std::sync::OnceLock<std::sync::Arc<rustls::ClientConfig>> =
        std::sync::OnceLock::new();
    if let Some(cached) = TLS_CONFIG.get() {
        return Ok(std::sync::Arc::clone(cached));
    }
    use rustls_platform_verifier::BuilderVerifierExt as _;
    let failed = |error: rustls::Error| AppError::Network(format!("TLS setup: {error}"));
    let config = std::sync::Arc::new(
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(failed)?
        .with_platform_verifier()
        .map_err(failed)?
        .with_no_client_auth(),
    );
    Ok(std::sync::Arc::clone(TLS_CONFIG.get_or_init(|| config)))
}

pub(crate) struct ReqwestEws {
    client: reqwest::blocking::Client,
    url: String,
    /// Every request of this transport must end by then.
    deadline: Option<Instant>,
}

impl ReqwestEws {
    /// Blocking; `url` must be HTTPS.
    pub(crate) fn new(url: &str) -> Result<Self, AppError> {
        Self::build(url, reqwest::blocking::Client::builder(), None)
    }

    /// For Autodiscover: everything ends by `deadline`, and `pinned`, when given, are the
    /// only addresses connected to, so a second DNS answer cannot move the request.
    pub(crate) fn until(
        url: &str,
        deadline: Instant,
        pinned: Option<(&str, &[SocketAddr])>,
    ) -> Result<Self, AppError> {
        let mut builder = reqwest::blocking::Client::builder();
        if let Some((host, addresses)) = pinned {
            // A proxy would resolve on its own.
            builder = builder.no_proxy().resolve_to_addrs(host, addresses);
        }
        Self::build(url, builder, Some(deadline))
    }

    fn build(
        url: &str,
        builder: reqwest::blocking::ClientBuilder,
        deadline: Option<Instant>,
    ) -> Result<Self, AppError> {
        let client = builder
            .use_preconfigured_tls((*tls_config()?).clone())
            .https_only(true)
            // NTLM authenticates a connection, which HTTP/2 does not allow.
            .http1_only()
            .pool_max_idle_per_host(1)
            // Credentials never follow a redirect.
            .redirect(reqwest::redirect::Policy::none())
            .tls_info(true)
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|error| AppError::Network(format!("http client: {error}")))?;
        Ok(Self {
            client,
            url: url.to_string(),
            deadline,
        })
    }
}

impl EwsTransport for ReqwestEws {
    fn post(
        &self,
        authorization: Option<&str>,
        body: &[u8],
    ) -> Result<EwsResponse, TransportError> {
        let mut request = self
            .client
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "text/xml; charset=utf-8")
            .body(body.to_vec());
        if let Some(deadline) = self.deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(TransportError::NotSent("timed out".into()));
            }
            request = request.timeout(left);
        }
        if let Some(authorization) = authorization {
            request = request.header(reqwest::header::AUTHORIZATION, authorization);
        }
        let response = request.send().map_err(|error| {
            if error.is_connect() || error.is_builder() {
                // The cause names the certificate problem, if that is what it was.
                TransportError::NotSent(ferryx_mail_core::tls::network_error(&error).to_string())
            } else {
                TransportError::Uncertain(error.to_string())
            }
        })?;
        let status = response.status().as_u16();
        let header = |name: reqwest::header::HeaderName| {
            response
                .headers()
                .get_all(name)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let challenges = header(reqwest::header::WWW_AUTHENTICATE);
        let location = header(reqwest::header::LOCATION).into_iter().next();
        let peer_certificate = response
            .extensions()
            .get::<reqwest::tls::TlsInfo>()
            .and_then(|info| info.peer_certificate())
            .map(<[u8]>::to_vec);
        let mut body = Vec::new();
        // One byte past the limit shows that it was exceeded.
        response
            .take(MAX_RESPONSE as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|error| TransportError::Uncertain(error.to_string()))?;
        Ok(EwsResponse {
            status,
            challenges,
            location,
            peer_certificate,
            body,
        })
    }
}

/// The DER element at the start of `data`: its tag, content, and what follows it.
fn der(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, data) = data.split_first()?;
    let (&first, mut data) = data.split_first()?;
    let mut length = usize::from(first);
    if first & 0x80 != 0 {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || count > data.len() {
            return None;
        }
        length = data[..count]
            .iter()
            .fold(0, |total, byte| (total << 8) | usize::from(*byte));
        data = &data[count..];
    }
    (length <= data.len()).then(|| (tag, &data[..length], &data[length..]))
}

/// The object identifier of a certificate's signature algorithm.
fn signature_algorithm(certificate: &[u8]) -> Option<&[u8]> {
    let (_, certificate, _) = der(certificate)?;
    let (_, _, after_body) = der(certificate)?;
    let (_, algorithm, _) = der(after_body)?;
    let (tag, identifier, _) = der(algorithm)?;
    (tag == 0x06).then_some(identifier)
}

/// The RFC 5929 `tls-server-end-point` token, which Extended Protection checks: the
/// certificate hashed with its signature's hash, or SHA-256 for MD5 and SHA-1.
pub(super) fn channel_binding(certificate: &[u8]) -> Vec<u8> {
    // sha384WithRSAEncryption, ecdsa-with-SHA384, and their SHA-512 counterparts.
    const SHA384: [&[u8]; 2] = [
        &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c],
        &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03],
    ];
    const SHA512: [&[u8]; 2] = [
        &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d],
        &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04],
    ];
    let algorithm = signature_algorithm(certificate);
    let mut token = b"tls-server-end-point:".to_vec();
    if algorithm.is_some_and(|id| SHA384.contains(&id)) {
        token.extend_from_slice(&sha2::Sha384::digest(certificate));
    } else if algorithm.is_some_and(|id| SHA512.contains(&id)) {
        token.extend_from_slice(&sha2::Sha512::digest(certificate));
    } else {
        token.extend_from_slice(&sha2::Sha256::digest(certificate));
    }
    token
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Ntlm,
    Basic,
}

/// NTLM when the server offers it, so the password itself is not sent; else Basic.
fn choose(challenges: &[String]) -> Result<Scheme, AppError> {
    let offered: Vec<String> = challenges
        .iter()
        .flat_map(|header| header.split(','))
        .filter_map(|part| part.split_whitespace().next())
        .map(str::to_ascii_lowercase)
        .collect();
    let has = |name: &str| offered.iter().any(|scheme| scheme == name);
    if has("ntlm") {
        Ok(Scheme::Ntlm)
    } else if has("basic") {
        Ok(Scheme::Basic)
    } else if has("negotiate") {
        Err(AppError::Auth(
            "This server only offers Kerberos (Negotiate) sign-in, which Ferryx does not support. Ask the administrator to allow NTLM or Basic.".into(),
        ))
    } else {
        Err(AppError::Auth(
            "This server offers no sign-in method Ferryx supports (NTLM or Basic)".into(),
        ))
    }
}

#[derive(Debug)]
pub(crate) enum PostError {
    /// The request was not processed.
    Refused(AppError),
    /// The server may have acted on it.
    Uncertain(String),
}

impl PostError {
    /// For requests that are safe to repeat.
    pub(crate) fn into_app_error(self) -> AppError {
        match self {
            PostError::Refused(error) => error,
            PostError::Uncertain(message) => AppError::Network(format!("Exchange: {message}")),
        }
    }
}

/// A leg that carries no request body: its failure means nothing was processed.
fn handshake(error: TransportError) -> PostError {
    match error {
        TransportError::NotSent(message) | TransportError::Uncertain(message) => {
            PostError::Refused(AppError::Network(format!("Exchange: {message}")))
        }
    }
}

/// The leg that carries the request.
fn request_leg(error: TransportError) -> PostError {
    match error {
        TransportError::NotSent(message) => {
            PostError::Refused(AppError::Network(format!("Exchange: {message}")))
        }
        TransportError::Uncertain(message) => PostError::Uncertain(message),
    }
}

fn rejected() -> PostError {
    PostError::Refused(AppError::Auth(
        "Exchange rejected the user name or password (401)".into(),
    ))
}

fn ntlm_error(error: impl std::fmt::Display) -> PostError {
    PostError::Refused(AppError::Auth(format!("NTLM sign-in failed: {error}")))
}

/// One signed-in conversation with an EWS or Autodiscover address.
pub(crate) struct Session<T> {
    pub(super) transport: T,
    username: String,
    password: String,
    scheme: Option<Scheme>,
    /// The current connection has completed NTLM.
    authenticated: bool,
    /// The password has worked once in this session.
    proven: bool,
}

impl<T: EwsTransport> Session<T> {
    pub(crate) fn new(transport: T, username: String, password: String) -> Self {
        Self {
            transport,
            username,
            password,
            scheme: None,
            authenticated: false,
            proven: false,
        }
    }

    /// Makes the next request sign in again, on the connection that will carry it.
    pub(super) fn reauthenticate(&mut self) {
        self.authenticated = false;
    }

    /// Posts `body`. A response other than 401 is returned for the caller to read; a
    /// request is only repeated after a 401, which means it was not processed.
    pub(crate) fn post(&mut self, body: &[u8]) -> Result<EwsResponse, PostError> {
        let scheme = match self.scheme {
            Some(scheme) => scheme,
            None => {
                let probe = self.transport.post(None, b"").map_err(handshake)?;
                match probe.status {
                    401 => {
                        let scheme = choose(&probe.challenges).map_err(PostError::Refused)?;
                        self.scheme = Some(scheme);
                        scheme
                    }
                    200..=299 => return Err(PostError::Refused(AppError::Validation(
                        "this address did not ask for a sign-in, so it is not an Exchange service"
                            .into(),
                    ))),
                    // A redirect or an error page: the caller decides, no credential sent.
                    _ => return Ok(probe),
                }
            }
        };
        let response = match scheme {
            Scheme::Basic => {
                let secret = BASE64_STANDARD.encode(format!("{}:{}", self.username, self.password));
                self.transport
                    .post(Some(&format!("Basic {secret}")), body)
                    .map_err(request_leg)?
            }
            Scheme::Ntlm => self.post_ntlm(body)?,
        };
        if response.status == 401 {
            return Err(rejected());
        }
        self.proven = true;
        Ok(response)
    }

    fn post_ntlm(&mut self, body: &[u8]) -> Result<EwsResponse, PostError> {
        if self.authenticated {
            let response = self.transport.post(None, body).map_err(request_leg)?;
            if response.status != 401 {
                return Ok(response);
            }
            // A new connection: the request was not processed, so sign in and resend.
            self.authenticated = false;
        }
        let mut response = self.sign_in_and_post(body)?;
        // The pool may have replaced the connection between the two legs. Only a
        // password that already worked is tried again, to spare the lockout counter.
        if response.status == 401 && self.proven {
            response = self.sign_in_and_post(body)?;
        }
        self.authenticated = response.status != 401;
        Ok(response)
    }

    fn sign_in_and_post(&self, body: &[u8]) -> Result<EwsResponse, PostError> {
        let identity = AuthIdentity {
            username: Username::parse(&self.username).map_err(ntlm_error)?,
            password: self.password.clone().into(),
        };
        let mut ntlm = Ntlm::new();
        let mut credentials = ntlm
            .acquire_credentials_handle()
            .with_credential_use(CredentialUse::Outbound)
            .with_auth_data(&identity)
            .execute(&mut ntlm)
            .map_err(ntlm_error)?;

        let mut negotiate = vec![SecurityBuffer::new(Vec::new(), BufferType::Token)];
        {
            let mut builder = ntlm
                .initialize_security_context()
                .with_credentials_handle(&mut credentials.credentials_handle)
                .with_context_requirements(ClientRequestFlags::ALLOCATE_MEMORY)
                .with_target_data_representation(DataRepresentation::Native)
                .with_output(&mut negotiate);
            ntlm.initialize_security_context_impl(&mut builder)
                .map_err(ntlm_error)?
                .resolve_to_result()
                .map_err(ntlm_error)?;
        }
        let authorization = format!("NTLM {}", BASE64_STANDARD.encode(&negotiate[0].buffer));
        let challenge = self
            .transport
            .post(Some(&authorization), b"")
            .map_err(handshake)?;
        let token = challenge
            .challenges
            .iter()
            .flat_map(|header| header.split(','))
            .find_map(|part| {
                let (scheme, token) = part.trim().split_once(' ')?;
                scheme.eq_ignore_ascii_case("ntlm").then(|| token.trim())
            })
            .filter(|_| challenge.status == 401);
        let Some(token) = token else {
            // A busy or failing server is not a refused password.
            return Err(if challenge.status == 401 {
                ntlm_error("the server sent no challenge")
            } else {
                PostError::Refused(super::status_error(challenge.status))
            });
        };
        let token = BASE64_STANDARD.decode(token).map_err(ntlm_error)?;
        if let Some(certificate) = &challenge.peer_certificate {
            ntlm.set_channel_bindings(&channel_binding(certificate));
        }

        let mut input = vec![SecurityBuffer::new(token, BufferType::Token)];
        let mut authenticate = vec![SecurityBuffer::new(Vec::new(), BufferType::Token)];
        {
            let mut builder = ntlm
                .initialize_security_context()
                .with_credentials_handle(&mut credentials.credentials_handle)
                .with_context_requirements(ClientRequestFlags::ALLOCATE_MEMORY)
                .with_target_data_representation(DataRepresentation::Native)
                .with_input(&mut input)
                .with_output(&mut authenticate);
            ntlm.initialize_security_context_impl(&mut builder)
                .map_err(ntlm_error)?
                .resolve_to_result()
                .map_err(ntlm_error)?;
        }
        let authorization = format!("NTLM {}", BASE64_STANDARD.encode(&authenticate[0].buffer));
        self.transport
            .post(Some(&authorization), body)
            .map_err(request_leg)
    }
}
