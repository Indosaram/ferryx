pub use ferryx_browser::browser::download::*;

#[cfg(feature = "desktop")]
use tauri::{AppHandle, Emitter};
#[cfg(feature = "desktop")]
use tokio::sync::broadcast;

#[cfg(feature = "desktop")]
pub fn register_download_event_forwarder<R: tauri::Runtime>(app: &AppHandle<R>) {
    let app_handle = app.clone();
    let mut rx = subscribe_download_updates();
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
        loop {
            match rx.recv().await {
                Ok(record) => {
                    if let Err(err) = app_handle.emit(BROWSER_DOWNLOAD_UPDATED_EVENT, &record) {
                        tracing::warn!(
                            "failed to emit browser download update for {}: {err}",
                            record.id
                        );
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::debug!(
                        missed,
                        "download update broadcast receiver lagged; continuing"
                    );
                }
                Err(broadcast::error::RecvError::Closed) => {
                    tracing::debug!("download update broadcast channel closed; stopping forwarder");
                    break;
                }
            }
        }
    }));
}
