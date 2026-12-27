//! Pure gateway header, socket target, frame limit, and TCP forward target validators.

use crate::relay_protocol::DAG_SOCKET_TARGET;

/// Response header carrying the replacement bearer token after a transparent rotation.
pub const ROTATED_TOKEN_HEADER: &str = "x-ferryx-rotated-token";

/// Per-frame ceiling for DAG WebSocket snapshots.
pub const MAX_DAG_FRAME_BYTES: usize = 512 * 1024;

pub const MAIL_EVENTS_SOCKET_TARGET: &str = "/api/v1/mail/events";
pub const BROWSER_AGENT_SOCKET_TARGET: &str = "/api/v1/browser/agent";
/// Event emitted over `/api/v1/events` when a remote approval is offered.
pub const REMOTE_APPROVAL_OFFERED_EVENT: &str = "remoteApprovalOffered";
/// Event emitted over `/api/v1/events` when a remote approval is decided, expired, or cancelled.
pub const REMOTE_APPROVAL_RESOLVED_EVENT: &str = "remoteApprovalResolved";
pub const SOCKET_FORWARD_TARGET: &str = "/api/v1/cloud/socket";
pub const EXEC_SOCKET_TARGET: &str = "/api/v1/exec/stream";
pub const TCP_FORWARD_TARGET: &str = "/api/v1/tunnel/tcp";
pub const PREVIEW_FORWARD_TARGET: &str = "/api/v1/tunnel/tcp/preview";
pub const SSH_TARGET: &str = "/api/v1/tunnel/ssh";

/// A ticket may only name a socket route on this gateway.
pub fn valid_socket_target(target: &str) -> bool {
    target == "/api/v1/events"
        || target.strip_prefix("/api/v1/terminal/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target == BROWSER_AGENT_SOCKET_TARGET
        || target.strip_prefix("/api/v1/browser/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target == DAG_SOCKET_TARGET
        || target == MAIL_EVENTS_SOCKET_TARGET
        || target == SOCKET_FORWARD_TARGET
        || target == EXEC_SOCKET_TARGET
        || target == TCP_FORWARD_TARGET
        || target == PREVIEW_FORWARD_TARGET
        || target == SSH_TARGET
}

pub fn validate_forward_target(
    host: Option<&str>,
    port: u16,
) -> Result<(String, u16), &'static str> {
    if port == 0 {
        return Err("Target port must be between 1 and 65535");
    }
    let trimmed = host
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1");
    if trimmed.len() > 255
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err("Invalid target host");
    }
    Ok((trimmed.to_owned(), port))
}
