//! Thin Tauri webview print bridge over [`ferryx_file_preview::print_completion`].

use crate::ipc::error::IpcError;

pub async fn print<R: tauri::Runtime>(webview: tauri::Webview<R>) -> Result<bool, IpcError> {
    ferryx_file_preview::print_completion::await_print_completion(move |completion| {
        webview.with_webview(move |platform| {
            #[cfg(target_os = "macos")]
            {
                // SAFETY: Tauri supplies its live WKWebView on the UI thread; the borrow
                // stays inside this call and the print operation retains its view.
                let result = unsafe {
                    ferryx_file_preview::print_completion::print_macos_wkwebview(platform.inner())
                };
                completion.finish(result);
            }
            #[cfg(target_os = "linux")]
            {
                use std::sync::Arc;
                use webkit2gtk::PrintOperationExt;
                let operation = webkit2gtk::PrintOperation::new(&platform.inner());
                let finished = Arc::clone(&completion);
                operation.connect_finished(move |_| {
                    finished.finish_ok(true);
                });
                let failed = Arc::clone(&completion);
                operation.connect_failed(move |_, error| {
                    failed.finish_err(error);
                });
                if operation.run_dialog(None::<&gtk::Window>)
                    == webkit2gtk::PrintOperationResponse::Cancel
                {
                    completion.finish_ok(true);
                }
            }
        })
    })
    .await
}
