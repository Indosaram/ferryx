//! Identity of a `terminal_remote_status` frame, so relays and emit sites forward a remote
//! session's status only when it actually changed. The remote cursor advances with every output
//! read and is not part of the identity.

use std::collections::HashMap;

use serde::Serialize;

/// The fields of a remote status that make it news: state, generation, failure, replay gap and
/// the descriptor without its `remoteCursor`.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteStatusKey {
    state: String,
    generation: u64,
    failure: Option<serde_json::Value>,
    replay_gap: Option<serde_json::Value>,
    descriptor: Option<serde_json::Value>,
}

impl RemoteStatusKey {
    /// Builds the key from a status's parts. A part that serializes to `null` (an absent
    /// `Option`) counts as absent.
    pub fn from_parts(
        state: &impl Serialize,
        generation: u64,
        failure: &impl Serialize,
        replay_gap: &impl Serialize,
        descriptor: &impl Serialize,
    ) -> Self {
        let state = match to_value(state) {
            Some(serde_json::Value::String(state)) => state,
            Some(other) => other.to_string(),
            None => String::new(),
        };
        let mut descriptor = to_value(descriptor);
        if let Some(serde_json::Value::Object(fields)) = descriptor.as_mut() {
            fields.remove("remoteCursor");
        }
        Self {
            state,
            generation,
            failure: to_value(failure),
            replay_gap: to_value(replay_gap),
            descriptor,
        }
    }
}

/// Status values are plain data (strings, numbers, maps with string keys), which always
/// serialize; `null` stands for an absent part.
fn to_value(value: &impl Serialize) -> Option<serde_json::Value> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::Null) | Err(_) => None,
        Ok(value) => Some(value),
    }
}

/// The last emitted status key per session. A fresh instance emits every session's first status.
#[derive(Debug, Default)]
pub struct RemoteStatusDedup(HashMap<String, RemoteStatusKey>);

impl RemoteStatusDedup {
    /// True when `key` differs from the last key emitted for `session_id` (or none was), in which
    /// case `key` becomes the last emitted one.
    pub fn should_emit(&mut self, session_id: &str, key: RemoteStatusKey) -> bool {
        if self.0.get(session_id) == Some(&key) {
            return false;
        }
        self.0.insert(session_id.to_owned(), key);
        true
    }
}
