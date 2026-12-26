//! Unified browser automation authority (plan contracts C1 and C2).
//!
//! Every browser operation, whatever its ingress (local CLI socket, the
//! `browser pipe` NDJSON and `browser mcp` stdio adapters, framed remote control,
//! desktop chrome), is classified into one canonical [`ToolId`] and decided
//! against a host-constructed [`Principal`]. `policy` holds the pure decision
//! functions; `authority` is the controller registry, origin grants and tab
//! leases that enforce the returned [`Obligation`]s; `service` admits each CLI
//! request on that path. `pipe`, `repl` and `mcp` are CLI-side clients of the same
//! socket: they translate their frames into CLI requests and hold no policy.

#[cfg(feature = "desktop")]
pub mod attach;
pub mod authority;
use ferryx_browser::browser::agent::catalog;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub mod cdp;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub mod cdp_automation;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub mod cef_backend;
pub mod client;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub mod daemon_host;
#[cfg(all(
    test,
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
mod fake_cdp;
pub use ferryx_browser::browser::agent::grants;
pub mod host;
pub use ferryx_browser::browser::agent::limits;
pub mod mcp;
pub mod mcp_registration;
#[cfg(feature = "desktop")]
pub use ferryx_browser::browser::agent::observe;
#[cfg(feature = "desktop")]
pub mod page;
pub mod pipe;
pub(crate) mod platform;
mod policy;
use ferryx_browser::browser::agent::protocol;
pub use ferryx_browser::browser::agent::redact;
pub mod repl;
pub mod service;
#[cfg(feature = "desktop")]
pub mod trusted_input;
pub mod wire;

pub use catalog::{GrantScope, Platform, PlatformSupport, Scope, ToolId, ToolSpec, Unsupported};
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use daemon_host::DaemonBrowserAgentHost;
#[cfg(feature = "desktop")]
pub use host::DesktopBrowserAgentHost;
pub use host::{
    engine_not_in_build_error, headless_unsupported_error, BrowserAgentHost, EventSink, HostFuture,
    NoEngineBrowserAgentHost, ResolvedTab,
};
pub use policy::{
    authorize, authorize_cli, authorize_remote, classify_cli, classify_remote, AssertedIdentity,
    Authorization, Caller, Classification, Obligation, PolicyContext, Target,
};
pub use protocol::{
    ApprovalId, ApprovalKind, ApprovalResolution, AuthorityError, ControllerDirectory,
    ControllerId, ControllerStanding, Principal, PrincipalKind, SessionEpoch, VaultAction,
    APP_CHROME_WEBVIEW_LABEL, APPROVAL_NEEDS_APP, BROWSER_CLI_REQUEST_INVALID,
    BROWSER_CONTROLLER_PAIRING_REQUIRED, BROWSER_CONTROLLER_REVOKED,
    BROWSER_CONTROLLER_SESSION_STALE, BROWSER_ENGINE_NOT_IN_BUILD, BROWSER_FORBIDDEN,
    BROWSER_UNKNOWN_CAPABILITY, MAX_PENDING_APPROVALS_PER_CONTROLLER, PAIRING_APPROVAL_TTL,
    PAIRING_COMMAND,
};
