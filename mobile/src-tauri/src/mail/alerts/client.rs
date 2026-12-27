//! Signed requests to the relay's mail alert registry (`docs/account-service.md`).

use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::AlertsError;

pub(super) const BASE_PATH: &str = "/api/account/v1/mail-alerts";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Which relay this build talks to and how it receives pushes.
#[derive(Debug, Clone)]
pub struct Relay {
    pub url: String,
    /// `apns` or `fcm`.
    pub push_platform: &'static str,
}

impl Relay {
    /// `FERRYX_MAIL_ALERT_URL` at build time points a test build at a test relay.
    pub fn from_build() -> Self {
        Self {
            url: option_env!("FERRYX_MAIL_ALERT_URL")
                .unwrap_or("https://relay.ferryx.dev")
                .trim_end_matches('/')
                .to_string(),
            push_platform: if cfg!(target_os = "ios") {
                "apns"
            } else {
                "fcm"
            },
        }
    }
}

pub(super) struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    pub fn code(&self) -> &str {
        self.body["code"].as_str().unwrap_or("")
    }

    pub fn error(&self) -> AlertsError {
        AlertsError::Relay {
            status: self.status,
            code: self.code().to_string(),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A random value of 128 bits, as 32 hex characters.
pub(super) fn random_id() -> String {
    hex(&rand::random::<[u8; 16]>())
}

pub(super) fn public_key(key: &SigningKey) -> String {
    URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes())
}

/// What the signature covers.
pub(super) fn signing_string(
    method: &str,
    path: &str,
    body: &str,
    timestamp: u64,
    nonce: &str,
) -> String {
    format!(
        "{method}\n{path}\n{}\n{timestamp}\n{nonce}",
        hex(&Sha256::digest(body.as_bytes()))
    )
}

pub(super) fn signed_headers(
    key: &SigningKey,
    method: &str,
    path: &str,
    body: &str,
    timestamp: u64,
    nonce: &str,
) -> [(&'static str, String); 4] {
    let message = signing_string(method, path, body, timestamp, nonce);
    [
        ("x-ferryx-device-key", public_key(key)),
        ("x-ferryx-timestamp", timestamp.to_string()),
        ("x-ferryx-nonce", nonce.to_string()),
        (
            "x-ferryx-signature",
            URL_SAFE_NO_PAD.encode(key.sign(message.as_bytes()).to_bytes()),
        ),
    ]
}

/// Sends one request, signed when `key` is given. Blocking; never call it on an async worker.
pub(super) fn send(
    relay: &Relay,
    key: Option<&SigningKey>,
    method: &str,
    path: &str,
    body: String,
    timestamp: u64,
    deadline: Option<Instant>,
) -> Result<Reply, AlertsError> {
    let timeout = deadline.map_or(REQUEST_TIMEOUT, |deadline| {
        deadline
            .saturating_duration_since(Instant::now())
            .min(REQUEST_TIMEOUT)
    });
    if timeout.is_zero() {
        return Err(AlertsError::Offline("no time left".to_string()));
    }
    let offline = |error: reqwest::Error| AlertsError::Offline(error.without_url().to_string());
    let path = format!("{BASE_PATH}{path}");
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(offline)?;
    let verb = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|error| AlertsError::Offline(error.to_string()))?;
    let attempt = |timestamp: u64| -> Result<(Reply, Option<u64>), AlertsError> {
        let mut request = client
            .request(verb.clone(), format!("{}{path}", relay.url))
            .timeout(timeout);
        if let Some(key) = key {
            for (name, value) in
                signed_headers(key, method, &path, &body, timestamp, &random_id())
            {
                request = request.header(name, value);
            }
        }
        let response = request.body(body.clone()).send().map_err(offline)?;
        let status = response.status().as_u16();
        let relay_time = response
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| chrono::DateTime::parse_from_rfc2822(value).ok())
            .and_then(|date| u64::try_from(date.timestamp()).ok());
        let bytes = response.bytes().map_err(offline)?;
        let reply = Reply {
            status,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        };
        Ok((reply, relay_time))
    };
    let (reply, relay_time) = attempt(timestamp)?;
    // The relay refuses a clock that is minutes off; sign once more with the relay's time.
    match relay_time {
        Some(relay_time) if reply.status == 401 && reply.code() == "TIMESTAMP_SKEW" => {
            attempt(relay_time).map(|(reply, _)| reply)
        }
        _ => Ok(reply),
    }
}
