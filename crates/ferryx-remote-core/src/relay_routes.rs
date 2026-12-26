use url::Url;

use crate::relay_url::is_loopback_host;

pub const CONTROL_NODE_ID: &str = "node-0";
pub const MAX_SAFE_JS_INTEGER: u64 = (1u64 << 53) - 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidNodeOrigin(pub String);

impl std::fmt::Display for InvalidNodeOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "INVALID_NODE_ORIGIN: {}", self.0)
    }
}

impl std::error::Error for InvalidNodeOrigin {}

pub fn is_valid_node_id(node_id: &str) -> bool {
    if node_id.is_empty() || node_id.len() > 63 {
        return false;
    }
    let bytes = node_id.as_bytes();
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    is_alnum(bytes[0])
        && is_alnum(bytes[bytes.len() - 1])
        && bytes.iter().all(|&b| is_alnum(b) || b == b'-')
}

/// Validates and canonicalizes a node's HTTP(S) origin.
///
/// Only `https://` is accepted for non-loopback hosts; `http://` is accepted solely on loopback
/// addresses (`127.0.0.1`, `::1`, `localhost`). Paths, query strings, fragments, and userinfo
/// are rejected. A fully qualified `host.` is the same origin as `host`.
pub fn validate_node_origin(raw: &str) -> Result<String, InvalidNodeOrigin> {
    if raw.is_empty() || raw != raw.trim() {
        return Err(InvalidNodeOrigin(
            "origin must be a non-empty URL without surrounding whitespace".into(),
        ));
    }
    let mut parsed = parse_origin(raw)?;
    if let Some(host) = parsed.host_str().filter(|host| host.ends_with('.')) {
        let host = host.trim_end_matches('.').to_string();
        parsed
            .set_host(Some(&host))
            .map_err(|err| InvalidNodeOrigin(format!("invalid origin URL {raw:?}: {err}")))?;
    }
    let scheme = parsed.scheme();
    if !matches!(scheme, "https" | "http") {
        return Err(InvalidNodeOrigin(format!(
            "unsupported origin scheme {scheme:?}; expected https (or http on loopback)"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(InvalidNodeOrigin(
            "origin URL must not contain userinfo".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| InvalidNodeOrigin("origin URL is missing a host".into()))?;
    if scheme == "http" && !is_loopback_host(host) {
        return Err(InvalidNodeOrigin(format!(
            "plain http origin is allowed only on loopback hosts, got {host:?}"
        )));
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(InvalidNodeOrigin(format!(
            "origin URL must not include a path, got {:?}",
            parsed.path()
        )));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(InvalidNodeOrigin(
            "origin URL must not include a query string or fragment".into(),
        ));
    }
    Ok(parsed.origin().ascii_serialization())
}

fn parse_origin(raw: &str) -> Result<Url, InvalidNodeOrigin> {
    Url::parse(raw).map_err(|err| InvalidNodeOrigin(format!("invalid origin URL {raw:?}: {err}")))
}

/// Where an origin leads: its host, or `None` for any loopback host, and its port.
fn endpoint(origin: &str) -> Result<(Option<String>, Option<u16>), InvalidNodeOrigin> {
    let url = parse_origin(origin)?;
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    let host = (!is_loopback_host(host)).then(|| host.to_string());
    Ok((host, url.port_or_known_default()))
}

/// Refuses a valid `origin` that does not fit this control relay: one of control's own origins, or
/// plain http, which control and node may only speak when both are on loopback.
pub fn check_origin_against_control(
    origin: &str,
    control_origins: &[String; 2],
) -> Result<(), InvalidNodeOrigin> {
    let node = endpoint(origin)?;
    let mut control_is_loopback = true;
    for control_origin in control_origins {
        let control = endpoint(control_origin)?;
        if control == node {
            return Err(InvalidNodeOrigin(format!(
                "origin {origin:?} is the control relay itself"
            )));
        }
        control_is_loopback &= control.0.is_none();
    }
    if origin.starts_with("http://") && !control_is_loopback {
        return Err(InvalidNodeOrigin(format!(
            "plain http origin {origin:?} needs a control relay on loopback too"
        )));
    }
    Ok(())
}
