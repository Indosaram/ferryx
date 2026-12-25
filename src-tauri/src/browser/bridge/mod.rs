//! Trusted guest -> host bridge (design: .omo/ulw-research/20261013-browser-audit/BRIDGE-DESIGN.md).
//!
//! Class (a) actions (downloads, link routing, popup open, element-pick acceptance and
//! popup self-close) no longer travel as nonce-bearing page-world navigations. They reach
//! the host only through a per-engine channel bound to an isolated JS world that page
//! script cannot enter, and every request is re-validated here by [`admit`] against the
//! table in design section 3.5.
//!
//! # Platform seam
//!
//! Each OS module (`macos.rs`, `linux.rs`, `windows.rs`, `fallback.rs`) implements exactly these
//! three functions with these signatures, so a platform step never edits this file:
//!
//! ```ignore
//! pub(crate) fn install<R: tauri::Runtime>(
//!     webview: &tauri::Webview<R>,
//!     ctx: &BridgeInstallCtx,
//! ) -> TrustedBridgeKind;
//!
//! pub(crate) async fn eval_in_world<R: tauri::Runtime>(
//!     webview: tauri::Webview<R>,
//!     script: String,
//! ) -> Result<String, BrowserError>;
//!
//! pub(crate) fn add_page_document_start_script<R: tauri::Runtime>(
//!     webview: &tauri::Webview<R>,
//!     script: String,
//!     done: DocumentStartDone,
//! ) -> Result<(), BrowserError>;
//! ```
//!
//! `install` runs on the main thread right after `add_child`, while the guest is still at
//! about:blank. It injects [`TRUSTED_BROKER_SCRIPT`] into the isolated world (main frame,
//! document start), wires the world-scoped message channel to `ctx.sink` with
//! [`Attestation::IsolatedWorld`], and returns the kind it actually achieved. It must never
//! return [`TrustedBridgeKind::Isolated`] unless page script provably cannot reach the
//! channel. The macOS step also calls
//! `ctx.manager.register_guest_view(&ctx.browser_id, wk_webview_ptr as usize)` so the native
//! key monitor in `lib.rs` can attribute guest-focused chords. The Windows step records
//! native user-initiated navigations with `ctx.manager.record_native_user_initiated`,
//! normalized by [`normalize_user_initiated_uri`].
//!
//! `eval_in_world` evaluates `script` in the same isolated world (main frame) and resolves to
//! the string result, like `crate::ipc::browser::eval_webview` does for the page world.
//! Without a world it fails with `BrowserError::PlatformUnsupported`.
//!
//! `add_page_document_start_script` adds `script` to the page world of every later main-frame
//! document of the guest, at document start (after the guest bridge, which wry added when the
//! webview was built). Scripts run in the order they were added and none is removed, so a later
//! one overrides what an earlier one set. The platform function takes a third argument,
//! `done: DocumentStartDone`, and calls it from inside its webview callback with the engine's
//! own answer; the seam here awaits it. The fallback target has no such API and fails with
//! `BrowserError::PlatformUnsupported`.

pub use ferryx_browser::browser::bridge::*;

// macOS, Linux and Windows each have a real platform module; only the catch-all target
// uses the fallback, and the bridge tests exercise it on every target.
#[cfg(all(
    feature = "desktop",
    any(
        test,
        not(any(target_os = "macos", target_os = "linux", target_os = "windows"))
    )
))]
pub mod fallback;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub mod linux;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod macos;
#[cfg(all(feature = "desktop", target_os = "windows"))]
pub mod windows;

#[cfg(all(
    feature = "desktop",
    not(any(target_os = "macos", target_os = "linux", target_os = "windows"))
))]
use fallback as platform;
#[cfg(all(feature = "desktop", target_os = "linux"))]
use linux as platform;
#[cfg(all(feature = "desktop", target_os = "macos"))]
use macos as platform;
#[cfg(all(feature = "desktop", target_os = "windows"))]
use windows as platform;

#[cfg(feature = "desktop")]
use crate::browser::security::BrowserError;
#[cfg(feature = "desktop")]
use std::time::Duration;

#[cfg(feature = "desktop")]
/// Drops per-webview platform bridge state for a closed session. Windows already does
/// this from BrowserManager::remove_session; macOS keeps its retained world in a
/// main-thread map, so the removal is dispatched there.
pub(crate) fn forget_webview<R: tauri::Runtime>(app: &tauri::AppHandle<R>, label: &str) {
    crate::browser::webview_ready::mark_ready(label);
    #[cfg(target_os = "macos")]
    {
        let label = label.to_string();
        if let Err(error) = app.run_on_main_thread(move || macos::forget_webview(&label)) {
            tracing::debug!(%error, "could not drop the retained bridge world");
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, label);
}

#[cfg(feature = "desktop")]
/// Installs the trusted bridge for one freshly created guest (main thread, after
/// `add_child`, before the guest leaves about:blank).
pub(crate) fn install<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    ctx: &BridgeInstallCtx,
) -> TrustedBridgeKind {
    platform::install(webview, ctx)
}

#[cfg(feature = "desktop")]
/// Evaluates `script` in the guest's isolated world (main frame).
pub(crate) async fn eval_in_world<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    script: String,
) -> Result<String, BrowserError> {
    crate::browser::webview_ready::wait(webview.label(), EVAL_READY_TIMEOUT).await;
    platform::eval_in_world(webview, script).await
}

/// How long an evaluation in a just-created webview waits for its first commit
/// ([`crate::browser::webview_ready`]).
pub(crate) const EVAL_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(feature = "desktop")]
/// Runs `script` in the page world at the start of every later main-frame document. Resolves
/// to what the engine itself answered: the platform reports from inside its webview callback
/// (on Windows, from the CDP completion), so `Ok` means the script was really added.
pub(crate) async fn add_page_document_start_script<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    script: String,
) -> Result<(), BrowserError> {
    let (sender, receiver) = tokio::sync::oneshot::channel::<Result<(), BrowserError>>();
    platform::add_page_document_start_script(
        webview,
        script,
        Box::new(move |result| {
            let _ = sender.send(result);
        }),
    )?;
    document_start_result(receiver).await
}

/// How long [`add_page_document_start_script`] waits for the engine's answer.
#[cfg(feature = "desktop")]
const DOCUMENT_START_TIMEOUT: Duration = Duration::from_secs(5);

/// The answer of a platform document-start callback. A callback that never ran (its closure was
/// dropped) or never answered is a failure, never a success.
#[cfg(feature = "desktop")]
async fn document_start_result(
    receiver: tokio::sync::oneshot::Receiver<Result<(), BrowserError>>,
) -> Result<(), BrowserError> {
    match tokio::time::timeout(DOCUMENT_START_TIMEOUT, receiver).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(BrowserError::AutomationFailed(
            "the webview never ran the document-start script callback".into(),
        )),
        Err(_) => Err(BrowserError::AutomationFailed(
            "the webview did not answer the document-start script in time".into(),
        )),
    }
}

/// The completion a platform `add_page_document_start_script` calls exactly once.
#[cfg(feature = "desktop")]
pub(crate) type DocumentStartDone = Box<dyn FnOnce(Result<(), BrowserError>) + Send>;

#[cfg(all(test, feature = "desktop"))]
mod tests;
