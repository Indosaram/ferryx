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

use crate::daemon::{DaemonClient, PairedBrowserMessages};
use crate::ipc::{IpcError, IpcErrorCode};
use crate::paired_host::client::ClientError;

/// Sent once after the last message: the host's socket is gone.
const CLOSED: u8 = 0x00;

struct Stream {
    window_label: String,
    outgoing: mpsc::Sender<String>,
    pump: tokio::task::AbortHandle,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

#[derive(Default)]
struct Registry {
    streams: HashMap<String, Stream>,
    /// The generation of each window's page. Labels stay after their window closes, so a window
    /// that reuses one never repeats a generation.
    pages: HashMap<String, u64>,
}

impl Registry {
    fn generation(&self, window_label: &str) -> u64 {
        self.pages.get(window_label).copied().unwrap_or(0)
    }
}

/// The page that opened a stream.
pub(crate) struct StreamPage {
    window_label: String,
    generation: u64,
}

#[derive(Default)]
pub struct PairedBrowserStreams {
    registry: Arc<Mutex<Registry>>,
}

impl PairedBrowserStreams {
    pub(crate) fn page(&self, window_label: &str) -> StreamPage {
        StreamPage {
            window_label: window_label.to_owned(),
            generation: self.registry.lock().generation(window_label),
        }
    }

    /// The window's page is gone: it was replaced, its process died, or the window closed. Nothing
    /// can detach its streams any more, and each holds a viewer slot on its host.
    pub(crate) fn end_page(&self, window_label: &str) {
        let mut registry = self.registry.lock();
        *registry.pages.entry(window_label.to_owned()).or_default() += 1;
        registry
            .streams
            .retain(|_, stream| stream.window_label != window_label);
    }

    /// Pumps `messages` into `channel`. Refused when the page went away while the tab was opening.
    pub(crate) fn open(
        &self,
        page: StreamPage,
        messages: PairedBrowserMessages,
        channel: Channel<Response>,
    ) -> Result<String, ClientError> {
        let stream_id = uuid::Uuid::new_v4().to_string();
        let mut incoming = messages.incoming;
        let registry = Arc::clone(&self.registry);
        let owned_id = stream_id.clone();
        // The lock is held until the entry exists, so a pump that ends at once still finds it.
        let mut guard = self.registry.lock();
        if guard.generation(&page.window_label) != page.generation {
            return Err(ClientError::local("PAGE_GONE"));
        }
        let pump = ferryx_foundation::task::spawn(async move {
            while let Some(message) = incoming.recv().await {
                if channel.send(Response::new(message)).is_err() {
                    break;
                }
            }
            let _ = channel.send(Response::new(vec![CLOSED]));
            registry.lock().streams.remove(&owned_id);
        })
        .abort_handle();
        guard.streams.insert(
            stream_id.clone(),
            Stream {
                window_label: page.window_label,
                outgoing: messages.outgoing,
                pump,
            },
        );
        Ok(stream_id)
    }
}

/// Opens tab `browser_id` of a paired host. `channel` receives each message as a kind byte
/// (`1` binary, `2` text, `0` closed) and its payload.
#[tauri::command]
pub async fn cmd_paired_browser_attach<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    streams: State<'_, PairedBrowserStreams>,
    host_id: String,
    generation: crate::scoped_contracts::Epoch,
    browser_id: String,
    channel: Channel<Response>,
) -> Result<String, ClientError> {
    let page = streams.page(webview.label());
    let messages = daemon
        .attach_paired_browser(host_id, generation, browser_id)
        .await?;
    streams.open(page, messages, channel)
}

#[tauri::command]
pub async fn cmd_paired_browser_send(
    streams: State<'_, PairedBrowserStreams>,
    stream_id: String,
    text: String,
) -> Result<(), IpcError> {
    let closed = || IpcError::new(IpcErrorCode::ChannelError, "The remote tab is disconnected");
    let outgoing = streams
        .registry
        .lock()
        .streams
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
    streams.registry.lock().streams.remove(&stream_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_page_that_ended_while_its_tab_was_opening_gets_no_stream() {
        let streams = PairedBrowserStreams::default();
        let open = |page| {
            let (outgoing, to_host) = mpsc::channel(1);
            let (from_host, incoming) = mpsc::channel(1);
            let messages = PairedBrowserMessages { outgoing, incoming };
            let opened = streams.open(page, messages, Channel::new(|_| Ok(())));
            (opened, to_host, from_host)
        };

        let page = streams.page("main");
        streams.end_page("main");
        let (refused, mut to_host, _from_host) = open(page);
        assert_eq!(refused.unwrap_err().code, "PAGE_GONE");
        assert!(to_host.recv().await.is_none(), "the host connection closes");

        let (opened, _to_host, _from_host) = open(streams.page("main"));
        assert!(opened.is_ok(), "the next page can open the tab");
    }
}
