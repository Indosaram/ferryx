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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::bridge::RemoteCursor;
    use crate::terminal::remote::{
        RemoteConnectionState, RemoteFailure, RemoteFailureKind, RemoteReplayGap,
        RemoteSessionDetails,
    };

    fn details() -> RemoteSessionDetails {
        RemoteSessionDetails {
            descriptor: serde_json::from_value(serde_json::json!({
                "backendSessionId": "ssh-1",
                "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"target-1"},
                "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
                "clientRequestId": "ssh-1-request",
                "remoteCursor": "0",
                "cols": 80,
                "rows": 24
            }))
            .unwrap(),
            state: RemoteConnectionState::Connected,
            generation: 1,
            attempts: 0,
            failure: None,
            replay_gap: None,
            pid: None,
        }
    }

    fn key(details: &RemoteSessionDetails) -> RemoteStatusKey {
        RemoteStatusKey::from_parts(
            &details.state,
            details.generation,
            &details.failure,
            &details.replay_gap,
            &details.descriptor,
        )
    }

    /// The daemon's typed per-stream comparison (`server.rs`, `RemoteStatusSource::Remote`):
    /// the cursor is copied over before comparing, so it never counts.
    fn typed_unchanged(last: &RemoteSessionDetails, next: &RemoteSessionDetails) -> bool {
        let mut last = last.clone();
        last.descriptor.remote_cursor = next.descriptor.remote_cursor;
        last.state == next.state
            && last.generation == next.generation
            && last.failure == next.failure
            && last.replay_gap == next.replay_gap
            && last.descriptor == next.descriptor
    }

    #[test]
    fn remote_status_key_agrees_with_the_typed_server_comparison() {
        let base = details();
        let cases: [(&str, fn(&mut RemoteSessionDetails), bool); 9] = [
            ("identical", |_: &mut RemoteSessionDetails| {}, true),
            (
                "cursor only",
                |d: &mut RemoteSessionDetails| d.descriptor.remote_cursor = RemoteCursor(4096),
                true,
            ),
            (
                "attempts only",
                |d: &mut RemoteSessionDetails| d.attempts = 7,
                true,
            ),
            (
                "state",
                |d: &mut RemoteSessionDetails| d.state = RemoteConnectionState::Reconnecting,
                false,
            ),
            (
                "generation",
                |d: &mut RemoteSessionDetails| d.generation = 2,
                false,
            ),
            (
                "failure",
                |d: &mut RemoteSessionDetails| {
                    d.failure = Some(RemoteFailure {
                        kind: RemoteFailureKind::Transport,
                        message: "reset".into(),
                    })
                },
                false,
            ),
            (
                "replay gap",
                |d: &mut RemoteSessionDetails| {
                    d.replay_gap = Some(RemoteReplayGap {
                        requested_after_cursor: RemoteCursor(1),
                        available_from_cursor: RemoteCursor(9),
                    })
                },
                false,
            ),
            (
                "descriptor size",
                |d: &mut RemoteSessionDetails| d.descriptor.cols = 120,
                false,
            ),
            (
                "descriptor request",
                |d: &mut RemoteSessionDetails| d.descriptor.client_request_id = "other".into(),
                false,
            ),
        ];
        for (name, change, expected_unchanged) in cases {
            let mut next = base.clone();
            change(&mut next);
            assert_eq!(
                typed_unchanged(&base, &next),
                expected_unchanged,
                "typed: {name}"
            );
            assert_eq!(key(&base) == key(&next), expected_unchanged, "key: {name}");
            let mut dedup = RemoteStatusDedup::default();
            assert!(dedup.should_emit("ssh-1", key(&base)), "first: {name}");
            assert_eq!(
                dedup.should_emit("ssh-1", key(&next)),
                !expected_unchanged,
                "dedup: {name}"
            );
        }
    }

    #[test]
    fn remote_status_key_ignores_only_the_descriptor_cursor_of_wire_descriptors() {
        let wire = |cursor: &str, host: &str| {
            RemoteStatusKey::from_parts(
                &"connected",
                3,
                &serde_json::Value::Null,
                &serde_json::Value::Null,
                &serde_json::json!({"backendSessionId":"s","hostId":host,"remoteCursor":cursor}),
            )
        };
        assert_eq!(wire("1", "a"), wire("2000", "a"));
        assert_ne!(wire("1", "a"), wire("1", "b"));
        let absent = RemoteStatusKey::from_parts(
            &"connected",
            3,
            &None::<RemoteFailure>,
            &None::<RemoteReplayGap>,
            &None::<serde_json::Value>,
        );
        let null = RemoteStatusKey::from_parts(
            &"connected",
            3,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert_eq!(absent, null);
        assert_ne!(absent, wire("1", "a"));
    }

    #[test]
    fn remote_status_key_dedup_emits_again_on_a_fresh_instance() {
        let status = key(&details());
        let mut dedup = RemoteStatusDedup::default();
        assert!(dedup.should_emit("ssh-1", status.clone()));
        assert!(!dedup.should_emit("ssh-1", status.clone()));
        assert!(
            dedup.should_emit("ssh-2", status.clone()),
            "sessions are independent"
        );
        assert!(!dedup.should_emit("ssh-2", status.clone()));
        assert!(RemoteStatusDedup::default().should_emit("ssh-1", status));
    }
}
