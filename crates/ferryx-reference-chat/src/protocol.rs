pub use ferryx_daemon_client::remote::protocol::{
    RemoteActiveDesktopSelection, RemoteGrantInfo, RemoteGridCursor, RemoteGridCursorVisualStyle,
    RemoteGridFrame, RemoteGridLine, RemoteGridRun, RemoteSessionAttention, RemoteTerminalTabInfo,
    RemoteWorktreeAttention,
};
use ferryx_worktree::WorktreeIdentity;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum MachineTerminalControl {
    AcknowledgeAgentOutcome {
        generation: ferryx_foundation::scoped_contracts::Epoch,
    },
    Resize {
        generation: ferryx_foundation::scoped_contracts::Epoch,
        cols: u16,
        rows: u16,
        /// The size a client remembered across a reconnect, not one its user just chose.
        #[serde(default)]
        reattach: bool,
    },
    Signal {
        generation: ferryx_foundation::scoped_contracts::Epoch,
        signal: String,
        #[serde(default, rename = "intentId")]
        intent_id: Option<String>,
    },
    Ping,
    Scroll {
        generation: ferryx_foundation::scoped_contracts::Epoch,
        rows: i16,
    },
    /// Takes the input right from its holder, answering an `inputHeld` refusal.
    InputTakeover {
        generation: ferryx_foundation::scoped_contracts::Epoch,
    },
    /// Asks for the deferred history an `attached` boundary offered (`deferredHistory`).
    HistoryBackfill {
        generation: ferryx_foundation::scoped_contracts::Epoch,
    },
    /// Sent only to a grid socket whose frames carry `search`.
    Search {
        generation: ferryx_foundation::scoped_contracts::Epoch,
        id: u64,
        query: String,
        #[serde(default, rename = "caseSensitive")]
        case_sensitive: bool,
    },
    /// Shows a searched row to this viewer only; without `row`, returns to the live bottom.
    SearchJump {
        generation: ferryx_foundation::scoped_contracts::Epoch,
        #[serde(default)]
        row: Option<u32>,
        #[serde(default)]
        text: String,
    },
}

pub use ferryx_remote_core::home_relay::{HomeRelay, HomeRelayState};
pub use ferryx_remote_core::relay_protocol::{
    AccountGrantOfferDelivered, AccountGrantOfferDelivery, ControlAuth, ControlAuthResponse,
    ControlChallenge, HomeRelayFrame, HomeRoute, SupervisorBotAck, SupervisorBotCreate,
    SupervisorBotDelete, SupervisorBotEntry, SupervisorBotHolder, SupervisorBotList,
    SupervisorBotOutcome, SupervisorBotRename, SupervisorBotRequest, SupervisorHolderLookup,
    SupervisorLeaseAck, SupervisorLeaseAcquire, SupervisorLeaseNoHolder, SupervisorLeaseOutcome,
    SupervisorLeaseQuery, SupervisorLeaseRelease, SupervisorLeaseReleased, SupervisorLeaseRenew,
    SupervisorLeaseRequest, SupervisorTokenClaim, SupervisorTokenConflict,
    SupervisorTokenFingerprint, WsBridgeOpen, WsBridgeReady, DAEMON_CAPABILITIES_HEADER,
    DAEMON_WS_BRIDGE_BATCHED_CAPABILITY, DAEMON_WS_BRIDGE_CAPABILITIES,
    DAEMON_WS_BRIDGE_CAPABILITY, HOME_RELAY_CAPABILITY, ROUTE_EPOCH_HEADER,
    SUPERVISOR_LEASE_CAPABILITY, SUPERVISOR_LEASE_V2_CAPABILITY, SUPERVISOR_LEASE_V3_CAPABILITY,
    WS_BRIDGE_VERSION,
};
pub use ferryx_remote_core::supervisor_lease::DEFAULT_SUPERVISOR_ID;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestFrame {
    pub stream_id: String,
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpResponseFrame {
    pub stream_id: String,
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SocketTicketRequest {
    pub machine_id: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SocketTicketResponse {
    pub ticket: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSelectWorkspaceRequest {
    pub workspace_id: String,
    #[serde(default)]
    pub create_terminal: bool,
    #[serde(default)]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(default)]
    pub worktree_slug: Option<String>,
    #[serde(default)]
    pub worktree_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default, alias = "activeTabId")]
    pub tab_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSelectionRequestPayload {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_terminal: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTerminalSession {
    pub session_id: String,
    pub title: Option<String>,
    pub workspace_id: Option<String>,
    pub worktree_label: Option<String>,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteProjectInfo {
    pub workspace_id: String,
    pub worktrees: Vec<RemoteWorktreeInfo>,
    /// Display label of the SSH host that owns this project; absent for local projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWorktreeInfo {
    pub worktree_slug: Option<String>,
    pub worktree_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWorkspaceState {
    pub projects: Vec<RemoteProjectInfo>,
    pub active_context: RemoteActiveDesktopSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_epoch: Option<ferryx_foundation::scoped_contracts::Epoch>,
    pub active_workspace_id: String,
    pub worktrees: Vec<RemoteWorktreeInfo>,
    pub sessions: Vec<RemoteTerminalSession>,
    /// Every waiting or unseen-done desktop session across all projects.
    #[serde(default)]
    pub session_attention: Vec<RemoteSessionAttention>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCreateWorktreeRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
    pub base_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDeleteWorktreeRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
    pub delete_branch: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClientControlMessage {
    AcknowledgeAgentOutcome,
    /// `generation` fences the write to one remote connection, as before. The sequenced-input
    /// identity is optional: a client that negotiated `inputAckV1` sends all of it, and an older
    /// client sends none and keeps the exact frame it always sent.
    #[serde(rename_all = "camelCase")]
    RemoteWrite {
        generation: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_instance_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pty_incarnation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_epoch: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_seq: Option<u64>,
        /// Lowercase hex SHA-256 of `data`, so a replayed sequence number with other bytes is
        /// refused instead of applied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload_sha256: Option<String>,
    },
    RemoteResize {
        generation: String,
        cols: u16,
        rows: u16,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Signal {
        signal: String,
    },
    /// Input fencing (todo 12): the client takes the input right from its current holder (the
    /// "another device is viewing" indicator's takeover action). Answered `inputOwnership`.
    InputTakeover,
    Ping,
    Scroll {
        rows: i16,
    },
    /// Sent only to a grid socket whose frames carry `search`; a read, like `scroll`.
    Search {
        id: u64,
        query: String,
        #[serde(default, rename = "caseSensitive")]
        case_sensitive: bool,
    },
    /// Shows a searched row to this viewer only; without `row`, returns to the live bottom.
    SearchJump {
        #[serde(default)]
        row: Option<u32>,
        #[serde(default)]
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerControlMessage {
    RemoteStatus {
        state: ferryx_terminal_runtime::remote::RemoteConnectionState,
        generation: String,
    },
    Pong,
    Error {
        message: String,
    },
    /// The host's input fence for one client after a sequenced write: every sequence up to
    /// `accepted_seq` was taken, and up to `committed_seq` reached the PTY writer.
    #[serde(rename_all = "camelCase")]
    InputAck {
        client_instance_id: String,
        pty_incarnation: String,
        input_epoch: u64,
        accepted_seq: u64,
        committed_seq: u64,
    },
    /// The input fence restarted (a new PTY incarnation, a handover, a dropped epoch): the client
    /// discards unacknowledged input and continues at `next_epoch`, sequence 1.
    #[serde(rename_all = "camelCase")]
    InputReset {
        pty_incarnation: String,
        next_epoch: u64,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEventMessage {
    pub event: String,
    pub payload: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_wire<T>(value: T, expected: serde_json::Value)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let encoded = serde_json::to_string(&value).expect("serialize wire model");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&encoded).unwrap(),
            expected
        );
        assert_eq!(serde_json::from_str::<T>(&encoded).unwrap(), value);
        assert_eq!(serde_json::from_value::<T>(expected).unwrap(), value);
    }

    #[test]
    fn workspace_state_carries_session_attention_and_reads_legacy_payloads() {
        use serde_json::json;
        let state = RemoteWorkspaceState {
            projects: Vec::new(),
            active_context: RemoteActiveDesktopSelection::default(),
            daemon_epoch: None,
            active_workspace_id: "ws-a".into(),
            worktrees: Vec::new(),
            sessions: Vec::new(),
            session_attention: vec![RemoteSessionAttention {
                backend_session_id: "pty-1".into(),
                workspace_id: "ws-b".into(),
                worktree_slug: Some("feat".into()),
                state: "waiting".into(),
                agent_type: Some("claude".into()),
            }],
        };
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(
            value["sessionAttention"],
            json!([{
                "backendSessionId": "pty-1",
                "workspaceId": "ws-b",
                "worktreeSlug": "feat",
                "state": "waiting",
                "agentType": "claude"
            }])
        );
        assert!(value["activeContext"].get("sessionAttention").is_none());
        let legacy: RemoteWorkspaceState = serde_json::from_value(json!({
            "projects": [], "activeContext": {}, "activeWorkspaceId": "ws-a",
            "worktrees": [], "sessions": []
        }))
        .unwrap();
        assert!(legacy.session_attention.is_empty());
        let selection: RemoteActiveDesktopSelection = serde_json::from_value(json!({
            "sessionAttention": [{ "backendSessionId": "pty-2", "workspaceId": "ws-c", "state": "done" }]
        }))
        .unwrap();
        assert_eq!(selection.session_attention[0].worktree_slug, None);
        assert_eq!(selection.session_attention[0].agent_type, None);
    }

    #[test]
    fn proxy_wire_roundtrips() {
        use serde_json::json;
        for body in [None, Some(vec![]), Some(vec![0, 127, 128, 255])] {
            let headers =
                HashMap::from([("content-type".into(), "application/octet-stream".into())]);
            let request_json = json!({"streamId": "stream", "method": "POST", "path": "/api?q=1", "headers": headers, "body": body});
            let response_json =
                json!({"streamId": "stream", "status": 201, "headers": headers, "body": body});
            assert_wire(
                HttpRequestFrame {
                    stream_id: "stream".into(),
                    method: "POST".into(),
                    path: "/api?q=1".into(),
                    headers: headers.clone(),
                    body: body.clone(),
                },
                request_json,
            );
            assert_wire(
                HttpResponseFrame {
                    stream_id: "stream".into(),
                    status: 201,
                    headers,
                    body,
                },
                response_json,
            );
        }
        assert_wire(
            SocketTicketRequest {
                machine_id: "machine".into(),
                target: "/ws".into(),
            },
            json!({"machineId": "machine", "target": "/ws"}),
        );
        assert_wire(
            SocketTicketResponse {
                ticket: "ticket".into(),
                expires_at: 100,
            },
            json!({"ticket": "ticket", "expiresAt": 100}),
        );
    }

    #[test]
    fn omitted_optional_fields_deserialize() {
        use serde_json::json;
        assert_eq!(
            serde_json::from_value::<ControlAuthResponse>(json!({"success": true}))
                .unwrap()
                .error,
            None
        );
        assert_eq!(
            serde_json::from_value::<HttpRequestFrame>(
                json!({"streamId": "s", "method": "GET", "path": "/", "headers": {}})
            )
            .unwrap()
            .body,
            None
        );
        assert_eq!(
            serde_json::from_value::<HttpResponseFrame>(
                json!({"streamId": "s", "status": 204, "headers": {}})
            )
            .unwrap()
            .body,
            None
        );
    }

    #[test]
    fn malformed_wire_values_are_rejected() {
        use serde_json::json;
        assert!(
            serde_json::from_value::<ControlChallenge>(json!({"nonce": "n", "timestamp": -1}))
                .is_err()
        );
        assert!(serde_json::from_value::<SocketTicketRequest>(
            json!({"machine_id": "m", "target": "/ws"})
        )
        .is_err());
        assert!(serde_json::from_value::<HttpResponseFrame>(
            json!({"streamId": "s", "status": 65536, "headers": {}})
        )
        .is_err());
        assert!(serde_json::from_value::<HttpRequestFrame>(
            json!({"streamId": "s", "method": "POST", "path": "/", "headers": {}, "body": [256]})
        )
        .is_err());
    }

    #[test]
    fn outcome_acknowledgement_requires_a_generation_on_machine_sockets() {
        let mirror = r#"{"type":"acknowledgeAgentOutcome"}"#;
        assert_eq!(
            serde_json::from_str::<ClientControlMessage>(mirror).unwrap(),
            ClientControlMessage::AcknowledgeAgentOutcome,
        );
        assert!(serde_json::from_str::<MachineTerminalControl>(mirror).is_err());
        let machine = serde_json::from_str::<MachineTerminalControl>(
            r#"{"type":"acknowledgeAgentOutcome","generation":"9"}"#,
        )
        .unwrap();
        assert!(
            matches!(machine, MachineTerminalControl::AcknowledgeAgentOutcome { generation } if generation.0 == 9)
        );
    }

    #[test]
    fn remote_write_input_identity_is_optional_and_input_frames_are_camel_case() {
        use serde_json::json;
        let legacy = json!({"type": "remoteWrite", "generation": "7", "data": "ls\r"});
        let decoded: ClientControlMessage = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(
            decoded,
            ClientControlMessage::RemoteWrite {
                generation: "7".into(),
                data: "ls\r".into(),
                client_instance_id: None,
                pty_incarnation: None,
                input_epoch: None,
                input_seq: None,
                payload_sha256: None,
            }
        );
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            legacy,
            "an older client's frame is unchanged"
        );

        let sequenced = json!({
            "type": "remoteWrite", "generation": "7", "data": "a",
            "clientInstanceId": "c-1", "ptyIncarnation": "inc-1", "inputEpoch": 2, "inputSeq": 9,
            "payloadSha256": "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"
        });
        let decoded: ClientControlMessage = serde_json::from_value(sequenced.clone()).unwrap();
        assert!(matches!(
            &decoded,
            ClientControlMessage::RemoteWrite {
                input_epoch: Some(2),
                input_seq: Some(9),
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&decoded).unwrap(), sequenced);

        let ack = ServerControlMessage::InputAck {
            client_instance_id: "c-1".into(),
            pty_incarnation: "inc-1".into(),
            input_epoch: 2,
            accepted_seq: 9,
            committed_seq: 8,
        };
        assert_eq!(
            serde_json::to_value(&ack).unwrap(),
            json!({"type": "inputAck", "clientInstanceId": "c-1", "ptyIncarnation": "inc-1",
                "inputEpoch": 2, "acceptedSeq": 9, "committedSeq": 8})
        );
        let reset: ServerControlMessage = serde_json::from_value(json!({
            "type": "inputReset", "ptyIncarnation": "inc-2", "nextEpoch": 3, "reason": "handover"
        }))
        .unwrap();
        assert!(matches!(
            reset,
            ServerControlMessage::InputReset { next_epoch: 3, .. }
        ));
        assert!(serde_json::from_value::<ServerControlMessage>(json!({
            "type": "inputAck", "clientInstanceId": "c-1", "inputEpoch": 2
        }))
        .is_err());
    }

    #[test]
    fn test_client_control_message_scroll_serde_roundtrip() {
        let msg = ClientControlMessage::Scroll { rows: 3 };
        let serialized = serde_json::to_string(&msg).expect("serialize");
        assert_eq!(serialized, r#"{"type":"scroll","rows":3}"#);

        let deserialized: ClientControlMessage =
            serde_json::from_str(r#"{"type":"scroll","rows":3}"#).expect("deserialize positive");
        assert_eq!(deserialized, ClientControlMessage::Scroll { rows: 3 });

        let deserialized_neg: ClientControlMessage =
            serde_json::from_str(r#"{"type":"scroll","rows":-5}"#).expect("deserialize negative");
        assert_eq!(deserialized_neg, ClientControlMessage::Scroll { rows: -5 });

        let malformed =
            serde_json::from_str::<ClientControlMessage>(r#"{"type":"scroll","rows":"abc"}"#);
        assert!(malformed.is_err());
    }
}
