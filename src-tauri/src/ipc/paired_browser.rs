//! The browser tab of a paired host, streamed to a desktop pane.
//!
//! The daemon owns the paired credential and the socket; the renderer only names a host and a
//! tab. Messages keep the gateway's own protocol (`ui/src/remote/browserProtocol.ts`).

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use tauri::ipc::{Channel, Response};
use tauri::State;
use tokio::sync::mpsc;

use crate::daemon::DaemonClient;
use crate::ipc::{IpcError, IpcErrorCode};
use crate::paired_host::client::ClientError;

/// Sent once after the last message: the host's socket is gone.
const CLOSED: u8 = 0x00;

struct Stream {
    outgoing: mpsc::Sender<String>,
    pump: tokio::task::AbortHandle,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

#[derive(Default)]
pub struct PairedBrowserStreams {
    streams: Arc<Mutex<HashMap<String, Stream>>>,
}

/// Opens tab `browser_id` of a paired host. `channel` receives each message as a kind byte
/// (`1` binary, `2` text, `0` closed) and its payload.
#[tauri::command]
pub async fn cmd_paired_browser_attach(
    daemon: State<'_, Arc<DaemonClient>>,
    streams: State<'_, PairedBrowserStreams>,
    host_id: String,
    generation: crate::scoped_contracts::Epoch,
    browser_id: String,
    channel: Channel<Response>,
) -> Result<String, ClientError> {
    let messages = daemon
        .attach_paired_browser(host_id, generation, browser_id)
        .await?;
    let stream_id = uuid::Uuid::new_v4().to_string();
    let mut incoming = messages.incoming;
    let registry = Arc::clone(&streams.streams);
    let owned_id = stream_id.clone();
    // The lock is held until the entry exists, so a pump that ends at once still finds it.
    let mut map = streams.streams.lock();
    let pump = ferryx_foundation::task::spawn(async move {
        while let Some(message) = incoming.recv().await {
            if channel.send(Response::new(message)).is_err() {
                break;
            }
        }
        let _ = channel.send(Response::new(vec![CLOSED]));
        registry.lock().remove(&owned_id);
    })
    .abort_handle();
    map.insert(
        stream_id.clone(),
        Stream {
            outgoing: messages.outgoing,
            pump,
        },
    );
    Ok(stream_id)
}

#[tauri::command]
pub async fn cmd_paired_browser_send(
    streams: State<'_, PairedBrowserStreams>,
    stream_id: String,
    text: String,
) -> Result<(), IpcError> {
    let closed = || IpcError::new(IpcErrorCode::ChannelError, "The remote tab is disconnected");
    let outgoing = streams
        .streams
        .lock()
        .get(&stream_id)
        .map(|stream| stream.outgoing.clone())
        .ok_or_else(closed)?;
    outgoing.send(text).await.map_err(|_| closed())
}

/// Ends one viewer. The tab keeps running on its host.
#[tauri::command]
pub async fn cmd_paired_browser_detach(
    streams: State<'_, PairedBrowserStreams>,
    stream_id: String,
) -> Result<(), IpcError> {
    streams.streams.lock().remove(&stream_id);
    Ok(())
}
