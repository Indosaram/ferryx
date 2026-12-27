//! Headless browser automation authority, policy, CDP backend, CLI pipe/REPL and wire types.

pub mod authority;
pub use ferryx_browser::browser::agent::catalog;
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
    any(test, feature = "test-support"),
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub mod fake_cdp;
pub use ferryx_browser::browser::agent::grants;
pub mod host;
pub use ferryx_browser::browser::agent::limits;
#[cfg(feature = "desktop")]
pub use ferryx_browser::browser::agent::observe;
pub mod pipe;
pub mod policy;
pub use ferryx_browser::browser::agent::protocol;
pub use ferryx_browser::browser::agent::redact;
pub mod repl;
pub mod runtime;
pub mod wire;

pub use crate::remote::browser_agent_ws_proto::{
    ForwardedController, MachineTabEntry, MachineTabOwner, MachineTabState,
};
pub use catalog::{GrantScope, Platform, PlatformSupport, Scope, ToolId, ToolSpec, Unsupported};
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use daemon_host::DaemonBrowserAgentHost;
pub use ferryx_daemon_client::remote::server::browser_routes::OPERATION_OUTCOME_UNKNOWN;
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
    APPROVAL_NEEDS_APP, APP_CHROME_WEBVIEW_LABEL, BROWSER_CLI_REQUEST_INVALID,
    BROWSER_CONTROLLER_PAIRING_REQUIRED, BROWSER_CONTROLLER_REVOKED,
    BROWSER_CONTROLLER_SESSION_STALE, BROWSER_ENGINE_NOT_IN_BUILD, BROWSER_FORBIDDEN,
    BROWSER_UNKNOWN_CAPABILITY, MAX_PENDING_APPROVALS_PER_CONTROLLER, PAIRING_APPROVAL_TTL,
    PAIRING_COMMAND,
};
