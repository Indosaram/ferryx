//! Unified browser automation authority (plan contracts C1 and C2).
//!
//! Pure policy/catalog/redact live in `ferryx_browser::browser::agent`; headless authority,
//! CDP backend, pipe/REPL/runtime live in `ferryx_browser_host::browser::agent`; desktop Tauri
//! attach/page/service/trusted_input/platform live in `ferryx_browser_desktop::browser::agent`.
//! `mcp` and `mcp_registration` stay here so headless `--no-default-features` `ferryx-cli` builds
//! continue to expose `ferryx browser mcp` without linking Tauri.

#[cfg(feature = "desktop")]
pub mod attach;
use ferryx_browser::browser::agent::catalog;
pub use ferryx_browser::browser::agent::grants;
pub use ferryx_browser::browser::agent::limits;
pub use ferryx_browser_host::browser::agent::authority;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser_host::browser::agent::cdp;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser_host::browser::agent::cdp_automation;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser_host::browser::agent::cef_backend;
pub use ferryx_browser_host::browser::agent::client;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use ferryx_browser_host::browser::agent::daemon_host;
#[cfg(all(
    test,
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub(crate) use ferryx_browser_host::browser::agent::fake_cdp;
pub use ferryx_browser_host::browser::agent::host;
pub mod mcp;
pub mod mcp_registration;
#[cfg(feature = "desktop")]
pub use ferryx_browser::browser::agent::observe;
#[cfg(feature = "desktop")]
pub mod page {
    pub use ferryx_browser_desktop::browser::agent::page::{
        act_element, agent_world_isolated, browser_read_content, browser_text_snapshot, capture,
        cleanup_upload_staging, complete_frames, dispatch_trusted, drag, eval_agent, is_engine_tab,
        native_input, network_body, network_list, read_page, trusted_act, upload_file,
        viewport_reset, viewport_set, DragEnd, ViewportOverride, MAX_UPLOAD_BYTES,
    };
    #[cfg(test)]
    pub use ferryx_browser_desktop::browser::agent::page::{
        register_staged_for_test, staged_count_for_test,
    };

    pub async fn eval<R: tauri::Runtime>(
        app: &tauri::AppHandle<R>,
        manager: &crate::browser::BrowserManager,
        browser_id: &str,
        script: String,
    ) -> Result<String, crate::browser::BrowserError> {
        crate::browser::desktop_hooks::ensure_installed();
        ferryx_browser_desktop::browser::agent::page::eval(app, manager, browser_id, script).await
    }
}
#[cfg(all(
    test,
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
mod page_ipc_tests;
use ferryx_browser::browser::agent::protocol;
pub use ferryx_browser::browser::agent::redact;
#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::agent::platform;
pub use ferryx_browser_host::browser::agent::pipe;
pub use ferryx_browser_host::browser::agent::policy;
pub use ferryx_browser_host::browser::agent::repl;
pub use ferryx_browser_host::browser::agent::runtime;
#[cfg(feature = "desktop")]
pub mod service;
#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::agent::trusted_input;
pub mod wire;

pub use catalog::{GrantScope, Platform, PlatformSupport, Scope, ToolId, ToolSpec, Unsupported};
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use daemon_host::DaemonBrowserAgentHost;
#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::agent::DesktopBrowserAgentHost;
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
