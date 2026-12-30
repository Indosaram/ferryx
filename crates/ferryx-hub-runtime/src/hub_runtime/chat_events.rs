//! The generation-scoped forwarder of `ferryx_hub::supervisor_chat::chat_bus()`: every turn the
//! hub stores goes out as one `ops::ChatEvent` ([`publish`]) on the desktop event
//! `ops::SUPERVISOR_CHAT_EVENT` and, as the frame `{type: ops::SUPERVISOR_CHAT_FRAME, payload}`, on
//! the owner channel of the `/api/v1/events` machine socket. That channel reaches only a socket
//! whose device `machine_peer_permitted` admits right now (a same-account standby, or a phone the
//! agent-control switch allows), so a prompt body never reaches any other device. A standby's
//! `holder_events` relays these frames to its own desktop as `supervisor_chat_event`.
use std::sync::Arc;

use ferryx_hub::supervisor_chat::ops::{self, ChatEvent};
use ferryx_hub::supervisor_chat::ChatStreamEvent;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::remote::state::RemoteGatewayState;

/// Starts the generation's chat event forwarder; it ends with the generation's tasks.
pub fn spawn(state: Arc<RemoteGatewayState>) -> tokio::task::JoinHandle<()> {
    // Subscribed before the task starts, so a turn stored right after the generation opened is
    // not missed.
    let mut events = ferryx_hub::supervisor_chat::chat_bus().subscribe();
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        loop {
            match events.recv().await {
                Ok(event) => {
                    if let Some(chat) = chat_event(&event) {
                        publish(&state, &chat);
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    tracing::debug!(skipped, "supervisor chat events lagged");
                }
                Err(RecvError::Closed) => break,
            }
        }
    }))
}

/// The chat change a hub stream event is, if any (a new thread is read by the next listing).
pub fn chat_event(event: &ChatStreamEvent) -> Option<ChatEvent> {
    let thread_id = event.thread_id.clone();
    let parent_thread_id = event.parent_thread_id.clone();
    let created_at = event.created_at.clone();
    match event.event_type.as_str() {
        "turn_user" => Some(ChatEvent::TurnUser {
            thread_id,
            parent_thread_id,
            turn_id: event.turn_id.clone()?,
            request_id: event.request_id.clone(),
            content: event.content.clone(),
            origin_machine_id: event.origin_machine_id.clone(),
            created_at,
        }),
        "turn_assistant" => Some(ChatEvent::TurnAssistant {
            thread_id,
            parent_thread_id,
            turn_id: event.turn_id.clone()?,
            request_id: event.request_id.clone(),
            content: event.content.clone(),
            stamp_id: event.stamp_id.clone(),
            created_at,
        }),
        "turn_error" => Some(ChatEvent::TurnError {
            thread_id,
            parent_thread_id,
            turn_id: event.turn_id.clone(),
            request_id: event.request_id.clone(),
            error: event
                .error
                .clone()
                .or_else(|| event.content.clone())
                .unwrap_or_default(),
            created_at,
        }),
        _ => None,
    }
}

/// The machine-socket frame carrying `event`.
pub fn frame(event: &ChatEvent) -> serde_json::Value {
    json!({ "type": ops::SUPERVISOR_CHAT_FRAME, "payload": event })
}

/// Sends one chat change to this daemon's desktop and its owner machine sockets.
pub fn publish(state: &RemoteGatewayState, event: &ChatEvent) {
    match serde_json::to_value(event) {
        Ok(payload) => state.emit_desktop_event(ops::SUPERVISOR_CHAT_EVENT, payload),
        Err(error) => {
            tracing::warn!(%error, "a supervisor chat event could not be encoded");
            return;
        }
    }
    let _ = super::panel::PANEL_EVENTS.send(frame(event));
}
