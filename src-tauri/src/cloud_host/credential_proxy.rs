//! The host half of a run's HTTPS proxy: the only place a real credential meets a request.
//!
//! The box opens a stream for a bound host and speaks TLS to a certificate signed by this run's own
//! CA. This module ends that TLS, puts the credential where the binding says, calls the real
//! upstream, and streams the reply back with every form of the credential replaced.
//!
//! The box is not trusted: the target is the one [`CredentialProxy::binds`] checked, never the
//! request's `Host`, and redirects go back to the client instead of being followed with a
//! credential attached.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use futures_util::StreamExt;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};

use super::credential_rules::{Credential, Injection};

/// A request body up to this size is kept, so it can be sent again after a refreshed credential.
const REPLAY_LIMIT: usize = 1024 * 1024;

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// This run's CA. The key never leaves this process.
struct SessionCa {
    pem: String,
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    leaves: std::sync::Mutex<HashMap<String, Arc<rustls::ServerConfig>>>,
}

fn named(name: &str) -> rcgen::DistinguishedName {
    let mut distinguished = rcgen::DistinguishedName::new();
    distinguished.push(rcgen::DnType::CommonName, name);
    distinguished
}

impl SessionCa {
    fn new() -> Result<Self, rcgen::Error> {
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
        params.distinguished_name = named("Ferryx cloud run CA");
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let der = params.self_signed(&key)?.der().to_vec();
        let body: Vec<String> = BASE64
            .encode(der)
            .as_bytes()
            .chunks(64)
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect();
        Ok(Self {
            pem: format!(
                "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
                body.join("\n")
            ),
            issuer: rcgen::Issuer::new(params, key),
            leaves: std::sync::Mutex::new(HashMap::new()),
        })
    }

    fn server_config(&self, host: &str) -> Result<Arc<rustls::ServerConfig>, String> {
        let mut leaves = self
            .leaves
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(found) = leaves.get(host) {
            return Ok(found.clone());
        }
        let key = rcgen::KeyPair::generate().map_err(|error| error.to_string())?;
        let mut params = rcgen::CertificateParams::new(vec![host.to_string()])
            .map_err(|error| error.to_string())?;
        params.distinguished_name = named("Ferryx cloud run");
        params.use_authority_key_identifier_extension = true;
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = params
            .signed_by(&key, &self.issuer)
            .map_err(|error| error.to_string())?;
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone()], key.into())
            .map_err(|error| error.to_string())?;
        let config = Arc::new(config);
        leaves.insert(host.to_string(), config.clone());
        Ok(config)
    }
}

pub struct CredentialProxy {
    pub credentials: Vec<Arc<Credential>>,
    ca: SessionCa,
    client: reqwest::Client,
}

/// The client that calls upstreams. It follows no redirect and has no total timeout, because a
/// streamed model reply can run for many minutes.
pub fn upstream_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(30))
}

impl CredentialProxy {
    pub fn new(
        credentials: Vec<Arc<Credential>>,
        client: reqwest::Client,
    ) -> Result<Arc<Self>, String> {
        let ca =
            SessionCa::new().map_err(|error| format!("cannot create the run's CA: {error}"))?;
        Ok(Arc::new(Self {
            credentials,
            ca,
            client,
        }))
    }

    pub fn ca_pem(&self) -> &str {
        &self.ca.pem
    }

    /// Whether some credential is bound to exactly this target.
    pub fn binds(&self, host: &str, port: u16) -> bool {
        self.credentials
            .iter()
            .any(|credential| credential.rule_for(host, port).is_some())
    }

    /// How the upstream is called. Only the operator's bindings decide: the box is not trusted, and
    /// a request in clear text would show the credential to the network. When bindings of one
    /// target disagree, HTTPS wins.
    fn scheme(&self, host: &str, port: u16) -> &'static str {
        let cleartext = self
            .credentials
            .iter()
            .flat_map(|credential| &credential.spec.rules)
            .filter(|(at, _)| at.matches(host, port))
            .all(|(at, _)| !at.tls);
        if cleartext {
            "http"
        } else {
            "https"
        }
    }

    /// Serve one connection the box opened to `host:port`. The caller has checked [`Self::binds`].
    pub async fn serve<T>(self: &Arc<Self>, host: &str, port: u16, io: T) -> Result<(), String>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut io = BufReader::new(io);
        // 0x16 opens every TLS handshake and no HTTP request.
        let tls = match io.fill_buf().await {
            Ok([]) => return Ok(()),
            Ok(head) => head[0] == 0x16,
            Err(error) => return Err(error.to_string()),
        };
        // The box side may be plain HTTP inside the tunnel (base-URL mode) for an HTTPS upstream.
        let scheme = self.scheme(host, port);
        let target = Arc::new(Target {
            host: host.to_string(),
            port,
            base: format!("{scheme}://{host}:{port}"),
        });
        if tls {
            let acceptor = tokio_rustls::TlsAcceptor::from(self.ca.server_config(host)?);
            let stream = acceptor
                .accept(io)
                .await
                .map_err(|error| error.to_string())?;
            self.serve_http(target, stream).await
        } else {
            self.serve_http(target, io).await
        }
    }

    async fn serve_http<T>(self: &Arc<Self>, target: Arc<Target>, io: T) -> Result<(), String>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let service = hyper::service::service_fn(|request: Request<hyper::body::Incoming>| {
            let (proxy, target) = (self.clone(), target.clone());
            async move {
                let reply = proxy
                    .forward(&target, request)
                    .await
                    .unwrap_or_else(|(status, detail)| refusal(status, &detail));
                Ok::<_, Infallible>(reply)
            }
        });
        hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(io), service)
            .await
            .map_err(|error| error.to_string())
    }

    async fn forward(
        &self,
        target: &Target,
        request: Request<hyper::body::Incoming>,
    ) -> Result<Response<Body>, (StatusCode, String)> {
        let (parts, body) = request.into_parts();
        if parts.headers.contains_key(header::UPGRADE) || parts.method == Method::CONNECT {
            return Err((
                StatusCode::NOT_IMPLEMENTED,
                format!("{} is bound to a credential, and connection upgrades (WebSocket) are not supported there", target.host),
            ));
        }
        let length = parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<usize>().ok());
        let chunked = parts.headers.contains_key(header::TRANSFER_ENCODING);
        let mut stream = None;
        let mut replay = None;
        if chunked || length.is_some_and(|length| length > REPLAY_LIMIT) {
            stream = Some(reqwest::Body::wrap_stream(
                Body::new(body).into_data_stream(),
            ));
        } else if length.is_some() {
            let bytes = axum::body::to_bytes(Body::new(body), REPLAY_LIMIT)
                .await
                .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
            replay = Some(bytes);
        }
        let replayable = stream.is_none();

        let mut headers = parts.headers;
        strip_hop_by_hop(&mut headers);
        for name in [header::HOST, header::ACCEPT_ENCODING, header::EXPECT] {
            headers.remove(name);
        }
        // Redaction only sees plain bytes.
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        let path = parts
            .uri
            .path_and_query()
            .map_or("/", |path| path.as_str())
            .to_string();

        let mut rejected = HashMap::new();
        loop {
            let mut signed = (path.clone(), headers.clone());
            let used = self
                .inject(target, &mut signed, &rejected)
                .await
                .map_err(|detail| (StatusCode::BAD_GATEWAY, detail))?;
            let mut upstream = self
                .client
                .request(parts.method.clone(), format!("{}{}", target.base, signed.0))
                .headers(signed.1);
            if let Some(stream) = stream.take() {
                upstream = upstream.body(stream);
            } else if let Some(bytes) = &replay {
                upstream = upstream.body(bytes.clone());
            }
            let reply = upstream.send().await.map_err(|error| {
                // The URL can carry the credential as a query value.
                let error = error.without_url();
                let mut detail = format!("cannot reach {}: {error}", target.host);
                let mut source = std::error::Error::source(&error);
                while let Some(cause) = source {
                    detail.push_str(&format!(": {cause}"));
                    source = cause.source();
                }
                (StatusCode::BAD_GATEWAY, detail)
            })?;
            if reply.status() == StatusCode::UNAUTHORIZED && rejected.is_empty() {
                for injected in &used {
                    if self.credentials[injected.index].refreshable() {
                        rejected.insert(injected.index, injected.generation);
                    }
                }
                if !rejected.is_empty() && replayable {
                    continue;
                }
                // Too large to send again: the next request at least gets a new value.
                for (index, generation) in &rejected {
                    let _ = self.credentials[*index].value(Some(*generation)).await;
                }
            }
            return self.reply(target, &parts.method, reply, &used);
        }
    }

    /// Put each bound credential on the request: first wherever its placeholder is, then in every
    /// place the client left empty. A value the client set itself is left alone.
    async fn inject(
        &self,
        target: &Target,
        (path, headers): &mut (String, HeaderMap),
        rejected: &HashMap<usize, u64>,
    ) -> Result<Vec<Injected>, String> {
        let mut used: Vec<Injected> = Vec::new();
        for fill in [false, true] {
            for (index, credential) in self.credentials.iter().enumerate() {
                let Some((_, how)) = credential.rule_for(&target.host, target.port) else {
                    continue;
                };
                let done = used.iter().any(|injected| injected.index == index);
                let wanted = match current_value(how, path, headers) {
                    Some(value) => !fill && value.contains(&credential.placeholder),
                    None => fill,
                };
                if done || !wanted {
                    continue;
                }
                let (secret, generation) = credential.value(rejected.get(&index).copied()).await?;
                let basic = place(how, &credential.placeholder, &secret, path, headers)?;
                used.push(Injected {
                    index,
                    generation,
                    basic,
                });
            }
        }
        Ok(used)
    }

    fn reply(
        &self,
        target: &Target,
        method: &Method,
        reply: reqwest::Response,
        sent: &[Injected],
    ) -> Result<Response<Body>, (StatusCode, String)> {
        let encoded = reply
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"));
        if encoded {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("{} sent a compressed reply although identity was requested; it cannot be checked for credentials", target.host),
            ));
        }
        let mut redactor = Redactor::new(&self.credentials, sent);
        let mut response = Response::new(Body::empty());
        *response.status_mut() = reply.status();
        let mut headers = reply.headers().clone();
        strip_hop_by_hop(&mut headers);
        // It would point the client at an endpoint outside the tunnel.
        headers.remove(header::ALT_SVC);
        let bodiless = method == Method::HEAD || reply.status() == StatusCode::NOT_MODIFIED;
        if !bodiless {
            // A replaced value changes the length.
            headers.remove(header::CONTENT_LENGTH);
        }
        for value in headers.values_mut() {
            let clean = redactor.whole(value.as_bytes());
            if clean != value.as_bytes() {
                *value = HeaderValue::from_bytes(&clean)
                    .unwrap_or_else(|_| HeaderValue::from_static("[redacted]"));
            }
        }
        *response.headers_mut() = headers;
        if !bodiless {
            let chunks = Box::pin(reply.bytes_stream());
            let clean = futures_util::stream::unfold(Some((chunks, redactor)), |state| async {
                let (mut chunks, mut redactor) = state?;
                loop {
                    match chunks.next().await {
                        Some(Ok(chunk)) => {
                            let clean = redactor.push(&chunk);
                            if !clean.is_empty() {
                                return Some((Ok(Bytes::from(clean)), Some((chunks, redactor))));
                            }
                        }
                        Some(Err(error)) => {
                            return Some((Err(std::io::Error::other(error.without_url())), None))
                        }
                        None => return Some((Ok(Bytes::from(redactor.finish())), None)),
                    }
                }
            });
            *response.body_mut() = Body::from_stream(clean);
        }
        Ok(response)
    }
}

/// One credential put on a request.
struct Injected {
    index: usize,
    generation: u64,
    /// The Basic pair as sent. The client chooses the user in it, so no binding predicts it.
    basic: Option<String>,
}

struct Target {
    host: String,
    port: u16,
    base: String,
}

fn refusal(status: StatusCode, detail: &str) -> Response<Body> {
    let mut response = Response::new(Body::from(format!("ferryx proxy: {detail}\n")));
    *response.status_mut() = status;
    response
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(*name);
    }
}

fn decode_basic(value: &str) -> Option<String> {
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    String::from_utf8(BASE64.decode(encoded.trim()).ok()?).ok()
}

fn query_name(pair: &str) -> String {
    let raw = pair.split('=').next().unwrap_or_default();
    url::form_urlencoded::parse(raw.as_bytes())
        .next()
        .map(|(name, _)| name.into_owned())
        .unwrap_or_default()
}

/// What the client put where `how` injects, with Basic decoded.
fn current_value(how: &Injection, path: &str, headers: &HeaderMap) -> Option<String> {
    let header = |name: &str| {
        headers
            .get(name)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
    };
    match how {
        Injection::Header { name, .. } => header(name),
        Injection::Basic { .. } => {
            header("authorization").map(|value| decode_basic(&value).unwrap_or(value))
        }
        Injection::Query { name } => path
            .split_once('?')?
            .1
            .split('&')
            .find(|pair| query_name(pair) == *name)
            .map(str::to_string),
    }
}

/// Put `secret` where `how` says. Returns the encoded pair when that was a Basic one.
fn place(
    how: &Injection,
    placeholder: &str,
    secret: &str,
    path: &mut String,
    headers: &mut HeaderMap,
) -> Result<Option<String>, String> {
    let present = current_value(how, path, headers);
    let mut basic = None;
    let (name, value) = match how {
        Injection::Header { name, prefix } => {
            let value = match present {
                Some(value) => value.replace(placeholder, secret),
                None => format!("{prefix}{secret}"),
            };
            (name.as_str(), value)
        }
        Injection::Basic { user } => {
            let pair = match present {
                Some(pair) => pair.replace(placeholder, secret),
                None => format!("{user}:{secret}"),
            };
            let encoded = basic.insert(BASE64.encode(pair));
            ("authorization", format!("Basic {encoded}"))
        }
        Injection::Query { name } => {
            let encode = |text: &str| -> String {
                url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
            };
            if present.is_some() {
                *path = path.replace(placeholder, &encode(secret));
            } else {
                let separator = if path.contains('?') { '&' } else { '?' };
                path.push_str(&format!("{separator}{}={}", encode(name), encode(secret)));
            }
            return Ok(None);
        }
    };
    let mut value = HeaderValue::from_str(&value)
        .map_err(|_| format!("the credential does not fit in header {name}"))?;
    value.set_sensitive(true);
    let name: HeaderName = name
        .parse()
        .map_err(|_| format!("invalid header name {name}"))?;
    headers.insert(name, value);
    Ok(basic)
}

/// Replaces every known form of the run's credentials, and the pairs sent with the request being
/// answered, across chunk boundaries.
///
/// Only a tail that could still become a match is held back, so a server-sent event is passed on
/// as soon as it arrives.
struct Redactor {
    /// Longest first, so a value inside its own Basic pair does not win.
    patterns: Vec<(Vec<u8>, Vec<u8>)>,
    starts: [bool; 256],
    held: Vec<u8>,
}

impl Redactor {
    fn new(credentials: &[Arc<Credential>], sent: &[Injected]) -> Self {
        let mut patterns = Vec::new();
        for injected in sent {
            if let Some(pair) = &injected.basic {
                let placeholder = &credentials[injected.index].placeholder;
                patterns.push((pair.clone().into_bytes(), placeholder.clone().into_bytes()));
            }
        }
        for credential in credentials {
            for secret in credential.seen() {
                let mut forms = vec![
                    secret.to_string(),
                    BASE64.encode(secret.as_bytes()),
                    url::form_urlencoded::byte_serialize(secret.as_bytes()).collect(),
                    serde_json::Value::from(secret.as_str())
                        .to_string()
                        .trim_matches('"')
                        .to_string(),
                ];
                for (_, how) in &credential.spec.rules {
                    if let Injection::Basic { user } = how {
                        forms.push(BASE64.encode(format!("{user}:{}", secret.as_str())));
                    }
                }
                for form in forms {
                    patterns.push((
                        form.into_bytes(),
                        credential.placeholder.clone().into_bytes(),
                    ));
                }
            }
        }
        patterns.sort_by_key(|(form, _)| std::cmp::Reverse(form.len()));
        patterns.dedup();
        let mut starts = [false; 256];
        for (form, _) in &patterns {
            starts[usize::from(form[0])] = true;
        }
        Self {
            patterns,
            starts,
            held: Vec::new(),
        }
    }

    fn scan(&mut self, last: bool) -> Vec<u8> {
        let data = std::mem::take(&mut self.held);
        let mut out = Vec::with_capacity(data.len());
        let mut at = 0;
        while at < data.len() {
            let rest = &data[at..];
            if self.starts[usize::from(rest[0])] {
                if let Some((form, with)) = self
                    .patterns
                    .iter()
                    .find(|(form, _)| rest.starts_with(form))
                {
                    out.extend_from_slice(with);
                    at += form.len();
                    continue;
                }
                if !last && self.patterns.iter().any(|(form, _)| form.starts_with(rest)) {
                    self.held = rest.to_vec();
                    break;
                }
            }
            out.push(rest[0]);
            at += 1;
        }
        out
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(chunk);
        self.scan(false)
    }

    fn finish(&mut self) -> Vec<u8> {
        self.scan(true)
    }

    fn whole(&mut self, text: &[u8]) -> Vec<u8> {
        self.held = text.to_vec();
        self.scan(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_host::credential_rules::{parse_inject, parse_inject_command};
    use std::time::Duration;

    const SECRET: &str = "real+secret/value";

    fn credential(target: &str) -> Arc<Credential> {
        let argv = serde_json::to_string(&[
            "python3".to_string(),
            "-c".into(),
            format!("print('{SECRET}')"),
        ])
        .unwrap();
        let spec = parse_inject_command(&format!("{target}={argv}")).unwrap();
        Credential::new(spec, Duration::from_secs(60))
    }

    fn target(host: &str) -> Target {
        Target {
            host: host.into(),
            port: 443,
            base: format!("https://{host}:443"),
        }
    }

    #[tokio::test]
    async fn each_shape_swaps_its_placeholder_fills_an_empty_place_and_leaves_other_values() {
        let shapes = [
            ("T@h.example", "Bearer {}", "Bearer real+secret/value"),
            ("T@h.example:X-Key", "{}", "real+secret/value"),
        ];
        for (rule, sent, expected) in shapes {
            let credential = credential(rule);
            let Injection::Header { name, .. } = &credential.spec.rules[0].1 else {
                panic!("header rule");
            };
            let name: HeaderName = name.parse().unwrap();
            let proxy = CredentialProxy::new(vec![credential.clone()], Default::default()).unwrap();
            let sent = sent.replace("{}", &credential.placeholder);
            for (given, wanted) in [
                (Some(sent.as_str()), expected),
                (None, expected),
                (Some("mine"), "mine"),
            ] {
                let mut request = ("/".to_string(), HeaderMap::new());
                if let Some(given) = given {
                    request.1.insert(name.clone(), given.parse().unwrap());
                }
                proxy
                    .inject(&target("h.example"), &mut request, &HashMap::new())
                    .await
                    .unwrap();
                assert_eq!(request.1[&name].to_str().unwrap(), wanted);
            }
        }

        let basic = credential("T@h.example:basic:me");
        let proxy = CredentialProxy::new(vec![basic.clone()], Default::default()).unwrap();
        for user in [None, Some("other")] {
            let mut request = ("/".to_string(), HeaderMap::new());
            if let Some(user) = user {
                let pair = BASE64.encode(format!("{user}:{}", basic.placeholder));
                let value = format!("Basic {pair}").parse().unwrap();
                request.1.insert(header::AUTHORIZATION, value);
            }
            proxy
                .inject(&target("h.example"), &mut request, &HashMap::new())
                .await
                .unwrap();
            assert_eq!(
                decode_basic(request.1[header::AUTHORIZATION].to_str().unwrap()).unwrap(),
                format!("{}:{SECRET}", user.unwrap_or("me"))
            );
        }

        let query = credential("T@h.example:query:key");
        let proxy = CredentialProxy::new(vec![query.clone()], Default::default()).unwrap();
        for (path, wanted) in [
            (
                format!("/a?x=1&key={}", query.placeholder),
                "/a?x=1&key=real%2Bsecret%2Fvalue",
            ),
            ("/a?x=1".to_string(), "/a?x=1&key=real%2Bsecret%2Fvalue"),
            ("/a?key=mine".to_string(), "/a?key=mine"),
        ] {
            let mut request = (path, HeaderMap::new());
            proxy
                .inject(&target("h.example"), &mut request, &HashMap::new())
                .await
                .unwrap();
            assert_eq!(request.0, wanted);
        }
    }

    #[tokio::test]
    async fn an_echoed_basic_pair_is_replaced_whatever_user_the_client_chose() {
        let basic = credential("T@h.example:basic:me");
        let proxy = CredentialProxy::new(vec![basic.clone()], Default::default()).unwrap();
        // `git:` is not a multiple of three bytes, so its pair holds no other known form.
        let pair = BASE64.encode(format!("git:{}", basic.placeholder));
        let mut request = ("/".to_string(), HeaderMap::new());
        request.1.insert(
            header::AUTHORIZATION,
            format!("Basic {pair}").parse().unwrap(),
        );
        let sent = proxy
            .inject(&target("h.example"), &mut request, &HashMap::new())
            .await
            .unwrap();
        let echoed = request.1[header::AUTHORIZATION].as_bytes();
        assert_eq!(
            decode_basic(std::str::from_utf8(echoed).unwrap()).unwrap(),
            format!("git:{SECRET}")
        );
        let clean = Redactor::new(&proxy.credentials, &sent).whole(echoed);
        assert_eq!(
            String::from_utf8(clean).unwrap(),
            format!("Basic {}", basic.placeholder)
        );
    }

    #[test]
    fn only_the_named_host_and_port_are_bound() {
        let spec = parse_inject("T@api.example.com").unwrap();
        let credential = Credential::new(spec, Duration::from_secs(60));
        let proxy = CredentialProxy::new(vec![credential], Default::default()).unwrap();
        assert!(proxy.binds("api.example.com", 443));
        for (host, port) in [
            ("127.0.0.1", 443),
            ("localhost", 443),
            ("192.168.0.10", 443),
            ("100.64.0.1", 443),
            ("example.com", 443),
            ("api.example.com", 80),
            ("api.example.com.evil.net", 443),
        ] {
            assert!(!proxy.binds(host, port), "{host}:{port}");
        }
    }

    #[test]
    fn https_wins_when_bindings_of_one_target_disagree() {
        let proxy = |rules: &[&str]| {
            let credentials = rules
                .iter()
                .map(|rule| Credential::new(parse_inject(rule).unwrap(), Duration::from_secs(60)))
                .collect();
            CredentialProxy::new(credentials, Default::default()).unwrap()
        };
        let one = proxy(&["T@http://*.corp:8080,api.corp:8080"]);
        assert_eq!(one.scheme("api.corp", 8080), "https");
        assert_eq!(one.scheme("docs.corp", 8080), "http");
        let two = proxy(&["A@http://api.corp:8080", "B@api.corp:8080"]);
        assert_eq!(two.scheme("api.corp", 8080), "https");
    }

    #[tokio::test]
    async fn a_value_split_at_any_byte_is_replaced_and_other_bytes_are_not_held() {
        let credential = credential("T@h.example:basic:me");
        credential.value(None).await.unwrap();
        let credentials = [credential.clone()];
        let text = format!(
            "a {SECRET} b {} c real%2Bsecret%2Fvalue d",
            BASE64.encode(format!("me:{SECRET}"))
        );
        let wanted = format!("a {0} b {0} c {0} d", credential.placeholder);
        for cut in 0..=text.len() {
            let mut redactor = Redactor::new(&credentials, &[]);
            let mut out = redactor.push(&text.as_bytes()[..cut]);
            out.extend(redactor.push(&text.as_bytes()[cut..]));
            out.extend(redactor.finish());
            assert_eq!(String::from_utf8(out).unwrap(), wanted, "cut at {cut}");
        }
        let mut redactor = Redactor::new(&credentials, &[]);
        assert_eq!(redactor.push(b"data: hello\n\n"), b"data: hello\n\n");
    }
}
