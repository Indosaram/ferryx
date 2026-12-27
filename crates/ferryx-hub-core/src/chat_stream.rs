//! Shared Supervisor Chat SSE stream event and process-wide broadcast bus.
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

static CHAT_BUS: OnceLock<broadcast::Sender<ChatStreamEvent>> = OnceLock::new();

/// Returns the shared broadcast channel for real-time Supervisor Chat SSE updates.
pub fn chat_bus() -> &'static broadcast::Sender<ChatStreamEvent> {
    CHAT_BUS.get_or_init(|| {
        let (tx, _rx) = broadcast::channel(256);
        tx
    })
}

/// Real-time event broadcast to SSE subscribers of a supervisor chat thread.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatStreamEvent {
    pub event_type: String,
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_turn_id: Option<String>,
    pub role: Option<String>,
    pub content: Option<String>,
    pub stamp_id: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
