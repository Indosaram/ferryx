use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use parking_lot::Mutex;

use super::crypto::sha256_hex;
use crate::service::ApiError;

pub const HEADER_DEVICE_KEY: &str = "x-ferryx-device-key";
pub const HEADER_TIMESTAMP: &str = "x-ferryx-timestamp";
pub const HEADER_NONCE: &str = "x-ferryx-nonce";
pub const HEADER_SIGNATURE: &str = "x-ferryx-signature";

pub const MAX_TIMESTAMP_SKEW_SECS: u64 = 300;

pub fn canonical_signing_string(
    method: &str,
    path: &str,
    body: &[u8],
    timestamp: u64,
    nonce: &str,
) -> String {
    let body_hash = sha256_hex(body);
    format!(
        "{}\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        path,
        body_hash,
        timestamp,
        nonce
    )
}

pub fn device_id_from_public_key(public_key: &[u8; 32]) -> String {
    sha256_hex(public_key)
}

pub fn parse_public_key_b64(raw: &str) -> Result<[u8; 32], ApiError> {
    let bytes = URL_SAFE_NO_PAD.decode(raw.trim()).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_PUBLIC_KEY",
            "invalid base64url public key",
        )
    })?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_PUBLIC_KEY",
            "public key must be 32 bytes",
        )
    })?;
    VerifyingKey::from_bytes(&arr).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_PUBLIC_KEY",
            "invalid Ed25519 public key",
        )
    })?;
    Ok(arr)
}

pub struct VerifiedSignature {
    pub public_key: [u8; 32],
    pub device_id: String,
    pub timestamp: u64,
    pub nonce: String,
}

pub fn verify_signed_request(
    headers: &HeaderMap,
    method: &str,
    path: &str,
    body: &[u8],
    now: u64,
) -> Result<VerifiedSignature, ApiError> {
    let key_hdr = headers
        .get(HEADER_DEVICE_KEY)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "MISSING_AUTH",
                "missing device key header",
            )
        })?;
    let ts_hdr = headers
        .get(HEADER_TIMESTAMP)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "MISSING_AUTH",
                "missing timestamp header",
            )
        })?;
    let nonce = headers
        .get(HEADER_NONCE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "MISSING_AUTH",
                "missing nonce header",
            )
        })?;
    let sig_hdr = headers
        .get(HEADER_SIGNATURE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "MISSING_AUTH",
                "missing signature header",
            )
        })?;

    if nonce.len() < 16
        || nonce.len() > 128
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_NONCE",
            "nonce must be 16..=128 URL-safe ASCII characters",
        ));
    }

    let timestamp: u64 = ts_hdr.trim().parse().map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_TIMESTAMP",
            "invalid timestamp",
        )
    })?;

    if timestamp.abs_diff(now) > MAX_TIMESTAMP_SKEW_SECS {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "TIMESTAMP_SKEW",
            "request timestamp outside allowed window",
        ));
    }

    let public_key = parse_public_key_b64(key_hdr).map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_PUBLIC_KEY",
            "invalid device public key",
        )
    })?;
    let verifying_key = VerifyingKey::from_bytes(&public_key).map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_PUBLIC_KEY",
            "invalid Ed25519 public key",
        )
    })?;

    let sig_bytes = URL_SAFE_NO_PAD.decode(sig_hdr.trim()).map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_SIGNATURE",
            "invalid signature encoding",
        )
    })?;
    let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_SIGNATURE",
            "signature must be 64 bytes",
        )
    })?;
    let signature = Signature::from_bytes(&sig_arr);

    let message = canonical_signing_string(method, path, body, timestamp, nonce);
    verifying_key
        .verify(message.as_bytes(), &signature)
        .map_err(|_| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "INVALID_SIGNATURE",
                "signature verification failed",
            )
        })?;

    Ok(VerifiedSignature {
        device_id: device_id_from_public_key(&public_key),
        public_key,
        timestamp,
        nonce: nonce.to_string(),
    })
}

/// Distinct keys one bucket map holds before expired entries are swept and new keys refused.
const MAX_TRACKED_KEYS: usize = 10_000;

/// What a per-address limit counts: an IPv4 address, or the /64 an IPv6 client is assigned, whose
/// addresses would otherwise each get a budget of their own and fill the table.
pub fn client_network(ip: &str) -> String {
    match ip.parse::<IpAddr>().map(|ip| ip.to_canonical()) {
        Ok(IpAddr::V6(ip)) => {
            let [a, b, c, d, ..] = ip.segments();
            format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        Ok(IpAddr::V4(ip)) => ip.to_string(),
        // `requester_ip` answers `unknown` without a peer address.
        Err(_) => ip.to_string(),
    }
}

type Hits = Mutex<HashMap<String, Vec<Instant>>>;

pub struct RateLimiter {
    window: Duration,
    max_per_ip: usize,
    max_per_device: usize,
    ip_hits: Hits,
    device_hits: Hits,
}

impl RateLimiter {
    pub fn new(window: Duration, max_per_ip: usize, max_per_device: usize) -> Self {
        Self {
            window,
            max_per_ip,
            max_per_device,
            ip_hits: Mutex::new(HashMap::new()),
            device_hits: Mutex::new(HashMap::new()),
        }
    }

    /// `scope` separates the budgets of different kinds of callers behind one address.
    pub fn check_ip(&self, scope: &str, ip: &str) -> Result<(), ApiError> {
        let key = format!("{scope}:{}", client_network(ip));
        self.check(&self.ip_hits, &key, self.max_per_ip)
    }

    pub fn check_device(&self, device_id: &str) -> Result<(), ApiError> {
        self.check(&self.device_hits, device_id, self.max_per_device)
    }

    fn check(&self, hits: &Hits, key: &str, max: usize) -> Result<(), ApiError> {
        let limited = || {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "too many mail alert requests",
            )
        };
        let now = Instant::now();
        let live = |t: &Instant| now.duration_since(*t) < self.window;
        let mut map = hits.lock();
        if map.len() >= MAX_TRACKED_KEYS && !map.contains_key(key) {
            map.retain(|_, entry| entry.iter().any(live));
            if map.len() >= MAX_TRACKED_KEYS {
                return Err(limited());
            }
        }
        let entry = map.entry(key.to_string()).or_default();
        entry.retain(live);
        if entry.len() >= max {
            return Err(limited());
        }
        entry.push(now);
        Ok(())
    }
}
