//! Platform-native cache-bypassing ("hard") reload.
//!
//! Tauri's own `Webview::reload()` takes no cache flag, and wry's implementation calls the plain
//! `WKWebView.reload()`, so a hard reload has to reach the platform binding directly: macOS
//! `WKWebView.reloadFromOrigin` (end-to-end revalidation), Linux WebKitGTK
//! `WebViewExt::reload_bypass_cache` and Windows WebView2 CDP `Page.reload {ignoreCache: true}`.
//! Any other target answers a hard-reload request with a structured `Unsupported` rather than
//! silently degrading to the cached soft reload.

use crate::ipc::error::{IpcError, IpcErrorCode};
pub use ferryx_browser::browser::hard_reload::*;

#[cfg(feature = "desktop")]
/// Reloads `webview` bypassing the HTTP cache.
///
/// A caller that asked for fresh content must never silently receive cached bytes, so this never
/// falls back to the plain reload: an unavailable platform path is reported as an error.
/// `on_late_error` hears a failure the engine reports after this returns (Windows CDP).
pub fn hard_reload<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    on_late_error: Box<dyn FnOnce(String) + Send>,
) -> Result<(), IpcError> {
    match hard_reload_support() {
        HardReloadSupport::ReloadFromOrigin => reload_from_origin(webview),
        HardReloadSupport::BypassCache => reload_bypassing_cache(webview),
        HardReloadSupport::CdpIgnoreCache => reload_ignoring_cache(webview, on_late_error),
        HardReloadSupport::Unsupported => Err(unsupported_error()),
    }
}

fn unsupported_error() -> IpcError {
    IpcError::new(
        IpcErrorCode::Unsupported,
        "cache-bypassing reload is unavailable on this platform, so a hard reload cannot be performed (a plain reload would silently serve cached content)",
    )
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "windows")]
fn reload_ignoring_cache<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    on_late_error: Box<dyn FnOnce(String) + Send>,
) -> Result<(), IpcError> {
    // The CDP call runs on the WebView2 UI thread and completes asynchronously, so every
    // failure past the dispatch reaches the tab through `on_late_error`.
    webview
        .with_webview(move |platform_webview| {
            crate::browser::bridge::windows::hard_reload(&platform_webview, on_late_error);
        })
        .map_err(webview_unreachable)
}

#[cfg(feature = "desktop")]
#[cfg(not(target_os = "windows"))]
fn reload_ignoring_cache<R: tauri::Runtime>(
    _webview: &tauri::Webview<R>,
    _on_late_error: Box<dyn FnOnce(String) + Send>,
) -> Result<(), IpcError> {
    Err(unsupported_error())
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn reload_from_origin<R: tauri::Runtime>(webview: &tauri::Webview<R>) -> Result<(), IpcError> {
    webview
        .with_webview(|platform_webview| unsafe {
            // SAFETY: `with_webview` runs this closure on the app-owned WebView's UI thread, where
            // the platform handle is the WKWebView, exactly as the native history and key-dispatch
            // bridges in `ipc/browser.rs` assume.
            let native: &objc2_web_kit::WKWebView = &*platform_webview.inner().cast();
            // The returned navigation is a handle, not an error channel; like the soft reload path
            // there is nothing to report when the engine declines to start one.
            let _ = native.reloadFromOrigin();
        })
        .map_err(webview_unreachable)
}

#[cfg(feature = "desktop")]
#[cfg(not(target_os = "macos"))]
fn reload_from_origin<R: tauri::Runtime>(_webview: &tauri::Webview<R>) -> Result<(), IpcError> {
    Err(unsupported_error())
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "linux")]
fn reload_bypassing_cache<R: tauri::Runtime>(webview: &tauri::Webview<R>) -> Result<(), IpcError> {
    use webkit2gtk::WebViewExt;

    webview
        .with_webview(|platform_webview| {
            platform_webview.inner().reload_bypass_cache();
        })
        .map_err(webview_unreachable)
}

#[cfg(feature = "desktop")]
#[cfg(not(target_os = "linux"))]
fn reload_bypassing_cache<R: tauri::Runtime>(_webview: &tauri::Webview<R>) -> Result<(), IpcError> {
    Err(unsupported_error())
}

#[cfg(feature = "desktop")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn webview_unreachable(error: tauri::Error) -> IpcError {
    IpcError::new(
        IpcErrorCode::InternalError,
        format!("hard reload could not reach the native webview: {error}"),
    )
}

#[cfg(all(
    test,
    not(any(target_os = "macos", target_os = "linux", target_os = "windows"))
))]
mod tests {
    use super::*;

    #[test]
    fn unsupported_hard_reload_reports_a_structured_code() {
        assert_eq!(unsupported_error().code, IpcErrorCode::Unsupported);
    }
}
