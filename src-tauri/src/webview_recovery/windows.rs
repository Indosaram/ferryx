//! WebView2 reports a dead renderer or browser process with `ProcessFailed`. A dead renderer
//! usually also loads an error page; a dead browser process loads nothing.

use tauri::Manager;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
};
use webview2_com::ProcessFailedEventHandler;

/// Ends the remote desktop sessions of this app window's page when its process dies.
pub(super) fn watch<R: tauri::Runtime>(webview: &tauri::Webview<R>) {
    let app = webview.app_handle().clone();
    let label = webview.label().to_owned();
    let watched = webview.with_webview(move |platform| {
        let failed = ProcessFailedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            unsafe { args.ProcessFailedKind(&mut kind) }?;
            if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
            {
                tracing::warn!(label = %label, kind = kind.0, "app page's process died");
                super::end_remote_desktop_page(&app, &label);
            }
            Ok(())
        }));
        let mut token = 0i64;
        let added = unsafe { platform.controller().CoreWebView2() }
            .and_then(|core| unsafe { core.add_ProcessFailed(&failed, &mut token) });
        if let Err(error) = added {
            tracing::warn!(%error, "could not watch the app page's process");
        }
    });
    if let Err(error) = watched {
        tracing::warn!(%error, "could not watch the app page's process");
    }
}
