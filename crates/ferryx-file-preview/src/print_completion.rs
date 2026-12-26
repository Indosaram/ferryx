//! Headless print-completion coordination and macOS AppKit print execution.

use ferryx_foundation::ipc_error::IpcError;
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::oneshot;

/// Single-settlement completion handle for native webview print operations.
///
/// Multiple platform callbacks (finish, fail, cancel) may fire for one dialog;
/// only the first call settles the awaited future.
pub struct PrintCompletion {
    sender: Mutex<Option<oneshot::Sender<Result<bool, IpcError>>>>,
}

impl PrintCompletion {
    pub fn channel() -> (Arc<Self>, oneshot::Receiver<Result<bool, IpcError>>) {
        let (sender, receiver) = oneshot::channel();
        (
            Arc::new(Self {
                sender: Mutex::new(Some(sender)),
            }),
            receiver,
        )
    }

    pub fn finish(&self, result: Result<bool, IpcError>) {
        if let Some(sender) = self.sender.lock().take() {
            let _ = sender.send(result);
        }
    }

    pub fn finish_ok(&self, completed: bool) {
        self.finish(Ok(completed));
    }

    pub fn finish_err(&self, error: impl std::fmt::Display) {
        self.finish(Err(IpcError::internal(error.to_string())));
    }
}

/// Awaits a print operation whose synchronous dispatch hook registers or settles
/// the [`PrintCompletion`] handle.
pub async fn await_print_completion<E, F>(dispatch: F) -> Result<bool, IpcError>
where
    E: std::fmt::Display,
    F: FnOnce(Arc<PrintCompletion>) -> Result<(), E>,
{
    let (completion, receive) = PrintCompletion::channel();
    dispatch(completion).map_err(|error| IpcError::internal(error.to_string()))?;
    receive
        .await
        .map_err(|error| IpcError::internal(error.to_string()))?
}

/// Runs the synchronous AppKit print operation on a live macOS `WKWebView`.
///
/// # Safety
/// `native_webview` must point to a live `WKWebView` and be called on the AppKit UI thread.
#[cfg(target_os = "macos")]
pub unsafe fn print_macos_wkwebview(
    native_webview: *mut std::ffi::c_void,
) -> Result<bool, IpcError> {
    if native_webview.is_null() {
        return Err(IpcError::internal("WKWebView pointer is null"));
    }
    // SAFETY: Caller supplies a live WKWebView on the UI thread; the borrow
    // stays inside this call and the print operation retains its view.
    let native: &objc2_web_kit::WKWebView = &*native_webview.cast();
    let info = objc2_app_kit::NSPrintInfo::sharedPrintInfo();
    // SAFETY: info is a retained NSPrintInfo and native remains live on its UI thread.
    let operation = native.printOperationWithPrintInfo(&info);
    operation.setCanSpawnSeparateThread(false);
    operation.runOperation();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_foundation::ipc_error::IpcErrorCode;

    #[tokio::test]
    async fn print_completion_settles_once_and_ignores_subsequent_signals() {
        let completed = await_print_completion(|completion| -> Result<(), &'static str> {
            completion.finish_ok(true);
            completion.finish_err("late error must be ignored");
            Ok(())
        })
        .await
        .expect("first ok wins");
        assert!(completed);
    }

    #[tokio::test]
    async fn print_completion_maps_dispatch_and_callback_errors() {
        let dispatch_err =
            await_print_completion(|_| -> Result<(), &'static str> { Err("webview unavailable") })
                .await
                .expect_err("dispatch error propagates");
        assert_eq!(dispatch_err.code, IpcErrorCode::InternalError);
        assert!(dispatch_err.message.contains("webview unavailable"));

        let callback_err = await_print_completion(|completion| -> Result<(), &'static str> {
            completion.finish_err("printer offline");
            Ok(())
        })
        .await
        .expect_err("callback error propagates");
        assert_eq!(callback_err.code, IpcErrorCode::InternalError);
        assert!(callback_err.message.contains("printer offline"));
    }
}
