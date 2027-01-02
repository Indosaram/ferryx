//! Machine-readable failures for the agent surfaces (MCP, HTTP, CLI `--json`).

use std::fmt;

pub use ferryx_rd_proto::{AgentErrorReason, AgentSurface};
use serde::Serialize;

use crate::agent_input::{typed_chars_delivered, AgentAction, AgentInputError};

/// Reads the `RD_*:` code that backends put in front of their messages.
fn reason_of_backend_message(message: &str) -> AgentErrorReason {
    match message.split_once(':').map(|(code, _)| code) {
        Some("RD_SESSION_DISCONNECTED") => AgentErrorReason::SessionClosed,
        Some("RD_HUMAN_IN_CONTROL") => AgentErrorReason::HumanInControl,
        Some("RD_PERMISSION_DENIED") => AgentErrorReason::PermissionDenied,
        Some("RD_CLIPBOARD_DISABLED") => AgentErrorReason::ClipboardDisabled,
        Some("RD_CLIPBOARD_UNSUPPORTED") => AgentErrorReason::ClipboardUnsupported,
        Some("RD_DISPLAY_SWITCH_UNSUPPORTED") => AgentErrorReason::DisplaySwitchUnsupported,
        Some("RD_SCREENSHOT_TOO_LARGE") => AgentErrorReason::ScreenshotTooLarge,
        _ => AgentErrorReason::BackendError,
    }
}

impl From<&AgentInputError> for AgentErrorReason {
    fn from(error: &AgentInputError) -> Self {
        match error {
            AgentInputError::UnknownKey(_) => Self::UnknownKey,
            AgentInputError::UnmappableKey(_) => Self::UnmappableKey,
            AgentInputError::EmptyHotkey => Self::EmptyHotkey,
            AgentInputError::InvalidCoordinates { .. } => Self::InvalidCoordinates,
            AgentInputError::ActionTooLarge { .. } => Self::ActionTooLarge,
        }
    }
}

/// The structured part of an error response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentErrorBody {
    pub reason: AgentErrorReason,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<String>,
    /// Input events the backend accepted before the failure, so only the rest is resent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied: Option<usize>,
}

/// A failed agent request: the human message plus what a client needs to recover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentFailure {
    pub reason: AgentErrorReason,
    pub message: String,
    pub applied: Option<usize>,
    /// For a partly typed text, the index of the first character (Unicode scalar value) that
    /// was not typed.
    pub resume_from_char: Option<usize>,
}

impl AgentFailure {
    pub fn new(reason: AgentErrorReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            applied: None,
            resume_from_char: None,
        }
    }

    pub fn session_closed() -> Self {
        Self::new(
            AgentErrorReason::SessionClosed,
            "RD_SESSION_DISCONNECTED: remote desktop session ended",
        )
    }

    /// Records how many events of `actions` the backend accepted before the failure.
    pub fn with_applied(mut self, applied: usize, actions: &[AgentAction]) -> Self {
        self.applied = Some(applied);
        if let [AgentAction::TypeText {
            text,
            paste_mode: false,
            ..
        }] = actions
        {
            if applied > 0 {
                self.resume_from_char = Some(typed_chars_delivered(text, applied));
            }
        }
        self
    }

    pub fn body(&self, surface: AgentSurface) -> AgentErrorBody {
        let mut next: Vec<String> = self
            .reason
            .next(surface)
            .iter()
            .map(|step| (*step).to_owned())
            .collect();
        if let Some(index) = self.resume_from_char {
            let rest = format!(r#""text":"<the same text from character {index} (0-based) on>""#);
            match surface {
                AgentSurface::Mcp => next.push(format!("remote_type_text {{{rest}}}")),
                AgentSurface::Http => next.push(format!(
                    r#"POST /api/v1/input/action {{"action":"type_text",{rest}}}"#
                )),
                AgentSurface::Cli => {}
            }
        }
        AgentErrorBody {
            reason: self.reason,
            next,
            applied: self.applied,
        }
    }
}

impl fmt::Display for AgentFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AgentFailure {}

impl From<AgentInputError> for AgentFailure {
    fn from(error: AgentInputError) -> Self {
        Self::new(AgentErrorReason::from(&error), error.to_string())
    }
}

/// A backend message; its `RD_*:` code, when it has one, picks the reason.
impl From<String> for AgentFailure {
    fn from(message: String) -> Self {
        Self::new(reason_of_backend_message(&message), message)
    }
}

impl From<AgentFailure> for String {
    fn from(failure: AgentFailure) -> Self {
        failure.message
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn input_errors_and_backend_codes_map_to_reasons() {
        use AgentErrorReason::*;
        for (error, reason) in [
            (AgentInputError::UnknownKey("Nope".into()), UnknownKey),
            (AgentInputError::UnmappableKey("F24".into()), UnmappableKey),
            (AgentInputError::EmptyHotkey, EmptyHotkey),
            (
                AgentInputError::InvalidCoordinates {
                    x: f32::NAN,
                    y: 0.0,
                },
                InvalidCoordinates,
            ),
            (
                AgentInputError::ActionTooLarge { max_events: 4096 },
                ActionTooLarge,
            ),
        ] {
            let body = AgentFailure::from(error).body(AgentSurface::Mcp);
            assert_eq!(body.reason, reason);
            assert!(!body.next.is_empty(), "{reason:?}");
            assert_eq!(body.applied, None);
        }
        for (message, reason) in [
            ("RD_SESSION_DISCONNECTED: ended", SessionClosed),
            ("RD_HUMAN_IN_CONTROL: a person took over", HumanInControl),
            ("RD_PERMISSION_DENIED: denied", PermissionDenied),
            ("RD_CLIPBOARD_DISABLED: off", ClipboardDisabled),
            ("RD_SCREENSHOT_TOO_LARGE: 7 MB", ScreenshotTooLarge),
            ("I/O failed: broken pipe", BackendError),
            ("plain failure", BackendError),
        ] {
            assert_eq!(AgentFailure::from(message.to_string()).reason, reason);
        }
    }

    #[test]
    fn empty_next_and_absent_applied_are_omitted() {
        let failure = AgentFailure::new(AgentErrorReason::Unauthorized, "unauthorized");
        assert_eq!(
            json!(failure.body(AgentSurface::Http)),
            json!({"reason": "unauthorized"})
        );
    }
}
