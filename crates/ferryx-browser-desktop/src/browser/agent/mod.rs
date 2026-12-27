//! Desktop browser automation authority, page access, trusted input, and platform capture.

pub mod attach;
pub use ferryx_browser::browser::agent::catalog;
pub use ferryx_browser::browser::agent::grants;
pub use ferryx_browser::browser::agent::limits;
pub use ferryx_browser::browser::agent::observe;
pub use ferryx_browser_host::browser::agent::authority;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub use ferryx_browser_host::browser::agent::cdp;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub use ferryx_browser_host::browser::agent::cdp_automation;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub use ferryx_browser_host::browser::agent::cef_backend;
pub use ferryx_browser_host::browser::agent::client;
#[cfg(all(
    any(test, feature = "test-support"),
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser_host::browser::agent::fake_cdp;
pub mod host;
pub use ferryx_browser_host::browser::agent::host::{
    engine_not_in_build_error, headless_unsupported_error, BrowserAgentHost, EventSink, HostFuture,
    NoEngineBrowserAgentHost, ResolvedTab,
};
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub use ferryx_browser_host::browser::agent::DaemonBrowserAgentHost;
pub use host::DesktopBrowserAgentHost;
pub mod page;
pub use ferryx_browser_host::browser::agent::pipe;
pub mod platform;
pub use ferryx_browser::browser::agent::protocol;
pub use ferryx_browser::browser::agent::redact;
pub use ferryx_browser_host::browser::agent::policy;
pub use ferryx_browser_host::browser::agent::repl;
pub use ferryx_browser_host::browser::agent::runtime;
pub mod service;
pub mod trusted_input;
pub mod wire;

pub use catalog::{GrantScope, Platform, PlatformSupport, Scope, ToolId, ToolSpec, Unsupported};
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
