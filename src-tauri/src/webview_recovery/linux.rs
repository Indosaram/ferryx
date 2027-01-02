//! WebKitGTK reports a dead web process with a signal of its own and leaves the page blank.

use tauri::Manager;

/// Ends what only this app window's page could show or stop when its web process dies.
pub(super) fn watch<R: tauri::Runtime>(webview: &tauri::Webview<R>) {
    let app = webview.app_handle().clone();
    let label = webview.label().to_owned();
    let watched = webview.with_webview(move |platform| {
        use webkit2gtk::WebViewExt;

        platform
            .inner()
            .connect_web_process_terminated(move |_, reason| {
                tracing::warn!(label = %label, ?reason, "app page's web process died");
                if let Some(webview) = app.get_webview(&label) {
                    let _ = super::handle_web_content_process_terminated(
                        &webview,
                        super::shared_crash_guard(),
                        std::time::Instant::now(),
                    );
                } else {
                    super::end_page(&app, &label);
                }
            });
    });
    if let Err(error) = watched {
        tracing::warn!(%error, "could not watch the app page's web process");
    }
}
