use axum::http::{HeaderValue, Method};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::{Hmac, Mac as _};
use std::net::IpAddr;

/// `<unix seconds>;<client address>;<base64 HMAC-SHA256>`, from control to a node.
pub const FORWARD_HEADER: &str = "x-ferryx-relay-forward";
/// How far the clocks of control and a node may differ, and how long a signed address is good.
pub const FORWARD_CLOCK_TOLERANCE_SECS: u64 = 120;

/// Authenticates the client address that control names to one node.
#[derive(Clone)]
pub struct ForwardKey {
    node_id: String,
    token_hash: String,
}

impl ForwardKey {
    pub fn new(node_id: String, token_hash: String) -> Self {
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

    pub fn sign(&self, method: &Method, path: &str, peer: IpAddr, at: u64) -> HeaderValue {
        let mac = self.mac(method, path, peer, at).finalize().into_bytes();
        HeaderValue::from_str(&format!("{at};{peer};{}", STANDARD.encode(mac)))
            .expect("numbers, an address and base64 are a header value")
    }

    /// The client address in `value`, if control signed it for this request.
    pub fn verify(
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
