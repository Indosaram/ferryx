//! Per-message turn result types for `AgentControlOp::TurnResult`.
//!
//! A caller that delivered a message with `requestId` queries `TurnResult { requestId }`
//! (or observes `TurnResultEvent`) to obtain the correlated outcome from the provider
//! transcript and lifecycle signals: `Running`, `Finished { text }`, `Failed { code, message }`,
//! `Stopped`, or `Unknown`. Events carry only the status ([`TurnResultNotice`]); reply text is
//! read through the authorized operation or route.

use serde::{Deserialize, Serialize};

/// Capability string advertised when a host supports `AgentControlOp::TurnResult` and
/// correlated transcript-backed turn results.
pub const AGENT_CONTROL_TURN_RESULT_CAPABILITY: &str = "agentControlTurnResultV1";

/// Capability of `AgentControlOp::CloseRequest`. A peer without it is never asked, and its
/// messages stay unknown.
pub const AGENT_CONTROL_CLOSE_REQUEST_CAPABILITY: &str = "agentControlCloseRequestV1";

/// The answer to `CloseRequest`. Only `closed` means the message was not received.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseRequestAnswer {
    /// The daemon never accepted the id and refuses it from now on.
    #[serde(default)]
    pub closed: bool,
    /// What is known of a message that may have been received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<TurnResult>,
}

/// Error code emitted when the agent process exits during an active turn.
pub const TURN_RESULT_AGENT_EXITED_CODE: &str = "AGENT_EXITED";

/// Error code emitted when the provider transcript records a provider/API error.
pub const TURN_RESULT_PROVIDER_ERROR_CODE: &str = "PROVIDER_ERROR";

/// Error code emitted when the provider transcript records a quota/rate-limit error.
pub const TURN_RESULT_QUOTA_EXCEEDED_CODE: &str = "QUOTA_EXCEEDED";

/// Maximum characters retained in `TurnResult::Finished::text`.
pub const MAX_TURN_RESULT_TEXT_CHARS: usize = 64_000;

/// Maximum characters retained in `TurnResult::Failed::message`.
pub const MAX_TURN_RESULT_MESSAGE_CHARS: usize = 2_000;

/// Outcome of a single delivered message identified by `requestId`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TurnResult {
    /// The turn is still in progress.
    Running,
    /// The turn finished and the correlated final assistant text was read from the transcript.
    /// `truncated` says the reply was longer than [`MAX_TURN_RESULT_TEXT_CHARS`] and was cut.
    /// `usage` is the total tokens of exactly this turn (every model call, input, output and
    /// cache), as its transcript records them; absent when the transcript records none for a
    /// call, or the peer predates it. Absent is unknown, never zero.
    Finished {
        text: String,
        #[serde(default)]
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<u64>,
    },
    /// The turn failed (e.g. `AGENT_EXITED`, `PROVIDER_ERROR`, `QUOTA_EXCEEDED`).
    Failed { code: String, message: String },
    /// The turn was stopped (e.g. via `Stop` or user abort) before finishing.
    Stopped,
    /// Correlation could not be established with certainty (never guessed from screen/idle).
    Unknown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl TurnResult {
    /// Returns `true` if this result is terminal (no further state transitions expected).
    pub const fn is_terminal(&self) -> bool {
        !matches!(self, Self::Running)
    }

    /// `Unknown` without a stated reason.
    pub const fn unknown() -> Self {
        Self::Unknown { reason: None }
    }

    /// The wire `status` tag.
    pub const fn status(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Finished { .. } => "finished",
            Self::Failed { .. } => "failed",
            Self::Stopped => "stopped",
            Self::Unknown { .. } => "unknown",
        }
    }
}

/// What subscribers are told when a result settles. No reply or error text: these channels also
/// reach devices that may not read the pane. Consumers deduplicate by `request_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnResultNotice {
    pub request_id: String,
    pub session_id: String,
    pub status: String,
}

/// The reply of the `TurnResult` operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnResultEvent {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub result: TurnResult,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_result_serializes_with_camel_case_status_tag() {
        let finished = TurnResult::Finished {
            text: "hello".to_string(),
            truncated: false,
            usage: None,
        };
        let json = serde_json::to_value(&finished).unwrap();
        assert_eq!(json["status"], "finished");
        assert_eq!(json["text"], "hello");
        // Unknown usage is left out, so an older reader sees the same shape; a known one is sent.
        assert!(json.get("usage").is_none());
        let spent = TurnResult::Finished {
            text: "hello".to_string(),
            truncated: false,
            usage: Some(1_234),
        };
        assert_eq!(serde_json::to_value(&spent).unwrap()["usage"], 1_234);
        let older: TurnResult =
            serde_json::from_str(r#"{"status":"finished","text":"hi"}"#).unwrap();
        assert!(matches!(older, TurnResult::Finished { usage: None, .. }));

        let failed = TurnResult::Failed {
            code: TURN_RESULT_AGENT_EXITED_CODE.to_string(),
            message: "exited".to_string(),
        };
        let json = serde_json::to_value(&failed).unwrap();
        assert_eq!(json["status"], "failed");
        assert_eq!(json["code"], "AGENT_EXITED");
        assert_eq!(json["message"], "exited");

        assert_eq!(
            serde_json::to_value(&TurnResult::Running).unwrap()["status"],
            "running"
        );
        assert_eq!(
            serde_json::to_value(&TurnResult::Stopped).unwrap()["status"],
            "stopped"
        );
        assert_eq!(
            serde_json::to_value(TurnResult::unknown()).unwrap()["status"],
            TurnResult::unknown().status()
        );
    }

    #[test]
    fn turn_result_event_round_trips() {
        let ev = TurnResultEvent {
            request_id: "req-1".to_string(),
            session_id: Some("sess-1".to_string()),
            result: TurnResult::Finished {
                text: "done".to_string(),
                truncated: true,
                usage: Some(42),
            },
        };
        let raw = serde_json::to_string(&ev).unwrap();
        let decoded: TurnResultEvent = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, ev);
    }
}
