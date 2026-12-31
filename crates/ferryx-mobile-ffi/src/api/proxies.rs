//! The two loopback proxies: a dev server's preview, and media with range requests.

use std::sync::Arc;

use super::tunnel::attach_dir;
use super::EventQueue;
use crate::attach_bridge::StreamParams;
use crate::media_proxy::{self, MediaError, MediaStreamStartRequest, MediaStreamStarted};
use crate::preview_proxy::{
    self, PreviewError, PreviewEvents, PreviewStartRequest, PreviewSummary, StartedPreview,
};
use crate::runtime::{run, run_blocking};

impl PreviewEvents for EventQueue {
    fn ticket_needed(&self, site_id: String) {
        self.send(site_id);
    }
}

/// Serves a dev server of the machine on `127.0.0.1` until it is stopped. Load the returned URL
/// as it is: its fragment is the entry token of this preview.
#[uniffi::export]
pub async fn start_preview(
    request: PreviewStartRequest,
    events: Arc<dyn PreviewEvents>,
) -> Result<StartedPreview, PreviewError> {
    let events = Arc::new(EventQueue::new(move |site_id| {
        events.ticket_needed(site_id)
    }));
    run(async move { preview_proxy::start_preview(&attach_dir()?, request, events).await }).await
}

/// `false` when the preview was not running.
#[uniffi::export]
pub async fn stop_preview(site_id: String) -> bool {
    run(async move { preview_proxy::stop_preview(&site_id).await }).await
}

#[uniffi::export]
pub async fn stop_all_previews() {
    run(preview_proxy::stop_all_previews()).await
}

#[uniffi::export]
pub async fn list_previews() -> Vec<PreviewSummary> {
    run_blocking(preview_proxy::list_previews).await
}

/// Answers `PreviewEvents.ticket_needed` with a new single-use ticket.
#[uniffi::export]
pub async fn supply_preview_ticket(site_id: String, ticket: String) -> Result<(), PreviewError> {
    run_blocking(move || preview_proxy::supply_ticket(&site_id, ticket)).await
}

/// Serves one media stream of the machine on `127.0.0.1` until it is stopped or idle.
#[uniffi::export]
pub async fn start_media_stream(
    params: StreamParams,
    stream_token: String,
) -> Result<MediaStreamStarted, MediaError> {
    let request = MediaStreamStartRequest {
        params,
        stream_token,
    };
    run(async move { media_proxy::start_stream(&attach_dir()?, request).await }).await
}

#[uniffi::export]
pub async fn stop_media_stream(stream_id: String) {
    run_blocking(move || media_proxy::stop_stream(&stream_id)).await
}
