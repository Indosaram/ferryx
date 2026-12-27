//! The controller management sub-protocol on the local browser endpoint.
//!
//! Wire types live in `ferryx_browser_host::browser::agent::wire`; desktop execution lives in
//! `ferryx_browser_desktop::browser::agent::wire`.

pub use ferryx_browser_host::browser::agent::wire::*;

#[cfg(feature = "desktop")]
pub use ferryx_browser_desktop::browser::agent::wire::error;

#[cfg(feature = "desktop")]
pub async fn execute<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    auth: Option<&crate::ipc::browser_cli::ControllerAuth>,
    request: AgentRequest,
) -> AgentResponse {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::browser::agent::wire::execute(app, auth, request).await
}
