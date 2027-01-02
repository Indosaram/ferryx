//! Machine-readable reasons of failed agent requests and the recovery steps each one suggests.

use serde::{Deserialize, Serialize};

/// Stable `reason` values. Clients match on the snake_case wire strings, so a variant may be
/// added but never renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// The suggested recovery steps.
    pub fn next(self, surface: AgentSurface) -> &'static [&'static str] {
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

/// A `next` step of [`AgentSurface::Mcp`] for the `ferryx-rd` MCP server, which has the
/// standalone server's `remote_*` tools as `rd_*`.
pub fn ferryx_rd_step(step: &str) -> String {
    match step.strip_prefix("remote_") {
        Some(tool) => format!("rd_{tool}"),
        None => step.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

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
            assert_eq!(from_value::<AgentErrorReason>(json!(wire)).unwrap(), reason);
        }
        assert!(from_value::<AgentErrorReason>(json!("Timeout")).is_err());
    }
}
