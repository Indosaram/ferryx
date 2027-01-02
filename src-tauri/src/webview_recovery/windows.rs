//! WebView2 reports a dead renderer or browser process with `ProcessFailed`. A dead renderer
//! usually also loads an error page; a dead browser process loads nothing.

use tauri::Manager;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
};
use webview2_com::ProcessFailedEventHandler;

/// Ends what only this app window's page could show or stop when its process dies.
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
                let app_for_main = app.clone();
                let label_for_main = label.clone();
                let scheduled = app.run_on_main_thread(move || {
                    if let Some(webview) = app_for_main.get_webview(&label_for_main) {
                        let _ = super::handle_web_content_process_terminated(
                            &webview,
                            super::shared_crash_guard(),
                            std::time::Instant::now(),
                        );
                    } else {
                        super::end_page(&app_for_main, &label_for_main);
                    }
                });
                if scheduled.is_err() {
                    super::end_page(&app, &label);
                }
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
