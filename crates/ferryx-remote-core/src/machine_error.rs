//! The structured machine rejection every host answer and client error carries, with the wire
//! validators its fields use. `ferryx`'s `remote::machine_protocol` re-exports it.

use serde::{Deserialize, Serialize};

pub fn required<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    if s.trim().is_empty() {
        return Err(serde::de::Error::custom("identity is required"));
    }
    Ok(s)
}

/// The host wire contract for request ids: a bare hyphenated UUID (36 chars,
/// hyphens at 8/13/18/23, hex elsewhere). Callers may carry richer local ids
/// (for example `shell-replacement-<uuid>` or `restart-<session>-<uuid>`), so
/// every submit boundary must normalize through `host_request_id` before a
/// machine request is serialized.
pub fn is_hyphenated_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub fn request_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = required(d)?;
    if !is_hyphenated_uuid(&s) {
        return Err(serde::de::Error::custom("hyphenated UUID required"));
    }
    Ok(s)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineError {
    #[serde(deserialize_with = "required")]
    pub code: String,
    #[serde(deserialize_with = "required")]
    pub message: String,
    pub retryable: bool,
    #[serde(deserialize_with = "request_id")]
    pub request_id: String,
    pub details: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub error: MachineError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}
