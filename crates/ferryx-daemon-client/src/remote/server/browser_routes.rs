//! Browser session and headless browser routes.

/// One browser command per request on a paired host. A peer must advertise it before a
/// `browser/command` request is written, so an older host never receives a route it cannot
/// serve.
pub const BROWSER_REMOTE_CAPABILITY: &str = "browserRemoteV1";

/// Dedicated browser handoff routes (`POST /api/v1/browser/{id}/request-help`,
/// `POST /api/v1/browser/{id}/done-handoff`, `GET /api/v1/browser/{id}/handoff-status`).
/// Older paired hosts without this capability fail closed with `CAPABILITY_UNSUPPORTED`.
pub const BROWSER_HANDOFF_CAPABILITY: &str = "browserHandoffV1";
