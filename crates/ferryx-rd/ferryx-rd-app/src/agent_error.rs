//! Machine-readable failures for the agent surfaces (MCP, HTTP, CLI `--json`).

use std::fmt;

use serde::Serialize;

use crate::agent_input::{typed_chars_delivered, AgentAction, AgentInputError};

/// Stable `reason` values. Clients match on the snake_case wire strings, so a variant may be
/// added but never renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentErrorReason {
    ActionTooLarge,
    UnknownKey,
    UnmappableKey,
    EmptyHotkey,
    InvalidCoordinates,
    InvalidRequest,
    UnknownTool,
    UnknownMethod,
    HumanInControl,
    PermissionDenied,
    Unauthorized,
    SessionClosed,
    Timeout,
    PairingRequired,
    HostUnreachable,
    ClipboardDisabled,
    ClipboardUnsupported,
    DisplaySwitchUnsupported,
    DisconnectUnsupported,
    ScreenshotTooLarge,
    ScreenshotBusy,
    NoFrame,
    Unsupported,
    BackendError,
}

/// Where a failure is reported; decides how the suggested commands are spelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSurface {
    Mcp,
    Http,
    Cli,
}

impl AgentErrorReason {
    /// Reads the `RD_*:` code that backends put in front of their messages.
    fn from_backend_message(message: &str) -> Self {
        match message.split_once(':').map(|(code, _)| code) {
            Some("RD_SESSION_DISCONNECTED") => Self::SessionClosed,
            Some("RD_HUMAN_IN_CONTROL") => Self::HumanInControl,
            Some("RD_PERMISSION_DENIED") => Self::PermissionDenied,
            Some("RD_CLIPBOARD_DISABLED") => Self::ClipboardDisabled,
            Some("RD_CLIPBOARD_UNSUPPORTED") => Self::ClipboardUnsupported,
            Some("RD_DISPLAY_SWITCH_UNSUPPORTED") => Self::DisplaySwitchUnsupported,
            Some("RD_SCREENSHOT_TOO_LARGE") => Self::ScreenshotTooLarge,
            _ => Self::BackendError,
        }
    }

    fn next(self, surface: AgentSurface) -> &'static [&'static str] {
        match surface {
            AgentSurface::Mcp => self.next_mcp(),
            AgentSurface::Http => self.next_http(),
            AgentSurface::Cli => self.next_cli(),
        }
    }

    fn next_mcp(self) -> &'static [&'static str] {
        match self {
            Self::ActionTooLarge => &[
                r#"remote_type_text {"text":"<at most 2048 characters>"}"#,
                r#"remote_type_text {"text":"<full text>","paste_mode":true}"#,
                r#"remote_mouse_drag {"steps":20,...}"#,
            ],
            Self::UnknownKey | Self::UnmappableKey => &[
                r#"remote_key_press {"key":"Enter"}"#,
                r#"remote_type_text {"text":"<characters to type>"}"#,
            ],
            Self::EmptyHotkey => &[r#"remote_hotkey {"keys":["Ctrl","A"]}"#],
            Self::InvalidRequest | Self::UnknownTool | Self::UnknownMethod => &["tools/list"],
            Self::HumanInControl | Self::NoFrame => &["remote_wait_for_screen_change"],
            Self::InvalidCoordinates
            | Self::PermissionDenied
            | Self::ClipboardDisabled
            | Self::DisplaySwitchUnsupported
            | Self::Timeout => &["remote_get_screen_info"],
            Self::ClipboardUnsupported => &[r#"remote_type_text {"text":"<characters to type>"}"#],
            Self::SessionClosed | Self::PairingRequired | Self::HostUnreachable => {
                &["ferryx-cli rd status"]
            }
            Self::ScreenshotTooLarge => {
                &[r#"remote_take_screenshot {"format":"jpeg","max_edge":1280}"#]
            }
            Self::ScreenshotBusy => &["remote_take_screenshot"],
            Self::BackendError => &["remote_release_all", "remote_get_screen_info"],
            Self::Unauthorized | Self::DisconnectUnsupported | Self::Unsupported => &[],
        }
    }

    fn next_http(self) -> &'static [&'static str] {
        match self {
            Self::ActionTooLarge => &[
                r#"POST /api/v1/input/action {"action":"type_text","text":"<at most 2048 characters>"}"#,
                r#"POST /api/v1/input/action {"action":"type_text","text":"<full text>","paste_mode":true}"#,
                r#"POST /api/v1/input/action {"action":"drag","steps":20,...}"#,
            ],
            Self::UnknownKey | Self::UnmappableKey => &[
                r#"POST /api/v1/input/action {"action":"key_press","key":"Enter"}"#,
                r#"POST /api/v1/input/action {"action":"type_text","text":"<characters to type>"}"#,
            ],
            Self::EmptyHotkey => {
                &[r#"POST /api/v1/input/action {"action":"hotkey","keys":["Ctrl","A"]}"#]
            }
            Self::HumanInControl | Self::NoFrame => &["GET /api/v1/screen/wait_change"],
            Self::InvalidCoordinates
            | Self::PermissionDenied
            | Self::ClipboardDisabled
            | Self::DisplaySwitchUnsupported
            | Self::Timeout => &["GET /api/v1/screen/info"],
            Self::ClipboardUnsupported => &[
                r#"POST /api/v1/input/action {"action":"type_text","text":"<characters to type>"}"#,
            ],
            Self::SessionClosed | Self::PairingRequired | Self::HostUnreachable => {
                &["ferryx-cli rd status"]
            }
            Self::ScreenshotTooLarge => {
                &["GET /api/v1/screen/screenshot?format=jpeg&max_edge=1280"]
            }
            Self::ScreenshotBusy => &["GET /api/v1/screen/screenshot"],
            Self::BackendError => &["POST /api/v1/input/reset", "GET /api/v1/screen/info"],
            Self::InvalidRequest
            | Self::UnknownTool
            | Self::UnknownMethod
            | Self::Unauthorized
            | Self::DisconnectUnsupported
            | Self::Unsupported => &[],
        }
    }

    fn next_cli(self) -> &'static [&'static str] {
        match self {
            Self::PairingRequired => {
                &["ferryx-rd-client --host <host> --pin <8-digit PIN shown on the host>"]
            }
            Self::Timeout => &["ferryx-rd-client --host <host> --timeout-secs 120"],
            Self::HostUnreachable => {
                &["ferryx-rd-client --host <host> --tcp-port <port> --udp-port <port>"]
            }
            Self::InvalidRequest => &["ferryx-rd-client --help"],
            _ => &[],
        }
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
        Self::new(AgentErrorReason::from_backend_message(&message), message)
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
    fn reasons_are_stable_snake_case() {
        use AgentErrorReason::*;
        let table = [
            (ActionTooLarge, "action_too_large"),
            (UnknownKey, "unknown_key"),
            (UnmappableKey, "unmappable_key"),
            (EmptyHotkey, "empty_hotkey"),
            (InvalidCoordinates, "invalid_coordinates"),
            (InvalidRequest, "invalid_request"),
            (UnknownTool, "unknown_tool"),
            (UnknownMethod, "unknown_method"),
            (HumanInControl, "human_in_control"),
            (PermissionDenied, "permission_denied"),
            (Unauthorized, "unauthorized"),
            (SessionClosed, "session_closed"),
            (Timeout, "timeout"),
            (PairingRequired, "pairing_required"),
            (HostUnreachable, "host_unreachable"),
            (ClipboardDisabled, "clipboard_disabled"),
            (ClipboardUnsupported, "clipboard_unsupported"),
            (DisplaySwitchUnsupported, "display_switch_unsupported"),
            (DisconnectUnsupported, "disconnect_unsupported"),
            (ScreenshotTooLarge, "screenshot_too_large"),
            (ScreenshotBusy, "screenshot_busy"),
            (NoFrame, "no_frame"),
            (Unsupported, "unsupported"),
            (BackendError, "backend_error"),
        ];
        for (reason, wire) in table {
            assert_eq!(json!(reason), wire);
        }
    }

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
