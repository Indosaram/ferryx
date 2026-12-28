//! Browser session and headless browser routes.

/// One browser command per request on a paired host. A peer must advertise it before a
/// `browser/command` request is written, so an older host never receives a route it cannot
/// serve.
pub const BROWSER_REMOTE_CAPABILITY: &str = "browserRemoteV1";

/// Full ticketed browser-agent automation stream (`/api/v1/browser/agent`) advertised strictly
/// to paired Machine + Control devices. Never offered to view-only or non-machine devices.
pub const BROWSER_AGENT_CAPABILITY: &str = "browserAgentV1";

/// One-shot, sealed, signed, memory-only single-site login handoff route
/// (`/api/v1/browser/login-handoff`) advertised strictly to paired Machine + Control devices.
pub const BROWSER_LOGIN_HANDOFF_CAPABILITY: &str = "browserLoginHandoffV1";

/// Dedicated browser handoff routes (`POST /api/v1/browser/{id}/request-help`,
/// `POST /api/v1/browser/{id}/done-handoff`, `GET /api/v1/browser/{id}/handoff-status`).
/// Older paired hosts without this capability fail closed with `CAPABILITY_UNSUPPORTED`.
pub const BROWSER_HANDOFF_CAPABILITY: &str = "browserHandoffV1";

/// HTTP route receiving one sealed, signed, single-use login handoff bundle directly from
/// another paired machine (never routed through the account service).
pub const LOGIN_HANDOFF_ROUTE: &str = "/api/v1/browser/login-handoff";

/// Ticketed WebSocket route carrying local-equivalent browser agent frames across paired hosts.
pub const BROWSER_AGENT_SOCKET_TARGET: &str = "/api/v1/browser/agent";

/// Typed refusal when an in-flight paired browser-agent request loses its answer (socket drop,
/// EOF, or transport failure after sending). Never retried, because the target may have applied
/// the operation.
pub const OPERATION_OUTCOME_UNKNOWN: &str = "OPERATION_OUTCOME_UNKNOWN";
