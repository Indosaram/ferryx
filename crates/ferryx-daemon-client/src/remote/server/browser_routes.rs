//! Browser session and headless browser routes.

/// One browser command per request on a paired host. A peer must advertise it before a
/// `browser/command` request is written, so an older host never receives a route it cannot
/// serve.
pub const BROWSER_REMOTE_CAPABILITY: &str = "browserRemoteV1";

/// Full ticketed browser-agent automation stream (`/api/v1/browser/agent`) advertised strictly
/// to paired Machine + Control devices. Never offered to view-only or non-machine devices.
pub const BROWSER_AGENT_CAPABILITY: &str = "browserAgentV1";

/// Ticketed WebSocket route carrying local-equivalent browser agent frames across paired hosts.
pub const BROWSER_AGENT_SOCKET_TARGET: &str = "/api/v1/browser/agent";

/// Typed refusal when an in-flight paired browser-agent request loses its answer (socket drop,
/// EOF, or transport failure after sending). Never retried, because the target may have applied
/// the operation.
pub const OPERATION_OUTCOME_UNKNOWN: &str = "OPERATION_OUTCOME_UNKNOWN";
