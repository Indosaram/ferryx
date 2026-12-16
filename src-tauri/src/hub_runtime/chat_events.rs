//! The generation-scoped forwarder of `ferryx_hub::supervisor_chat::chat_bus()`: every turn the
//! hub stores goes out as one `ops::ChatEvent` ([`publish`]) on the desktop event
//! `ops::SUPERVISOR_CHAT_EVENT` and, as the frame `{type: ops::SUPERVISOR_CHAT_FRAME, payload}`,
//! on the owner channel of the `/api/v1/events` machine socket. That channel reaches only a
//! socket whose device `machine_peer_permitted` admits right now (a same-account standby, or a
//! phone the agent-control switch allows), so a prompt body never reaches any other device. A
//! standby's `holder_events` relays these frames to its own desktop as `supervisor_chat_event`.
//!
//! Opening a generation also wakes the chat outbox driver: this machine runs the hub now, so its
//! queued sends drain here.
use std::sync::Arc;

use ferryx_hub::supervisor_chat::ops::{self, ChatEvent};
use ferryx_hub::supervisor_chat::ChatStreamEvent;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::remote::state::RemoteGatewayState;

/// Starts the generation's chat event forwarder; it ends with the generation's tasks.
pub(crate) fn spawn(state: Arc<RemoteGatewayState>) -> tokio::task::JoinHandle<()> {
    // Subscribed before the task starts, so a turn stored right after the generation opened is
    // not missed.
    let mut events = ferryx_hub::supervisor_chat::chat_bus().subscribe();
    super::chat_outbox::wake();
    tokio::spawn(async move {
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
                Err(RecvError::Closed) => return,
            }
        }
    })
}

/// The chat change a hub stream event is, if any (a new thread is read by the next listing).
pub(crate) fn chat_event(event: &ChatStreamEvent) -> Option<ChatEvent> {
    let thread_id = event.thread_id.clone();
    let parent_thread_id = event.parent_thread_id.clone();
    let created_at = event.created_at.clone();
    match event.event_type.as_str() {
        "turn_user" => Some(ChatEvent::TurnUser {
            thread_id,
            parent_thread_id,
            turn_id: event.turn_id.clone()?,
            request_id: None,
            content: event.content.clone(),
            origin_machine_id: None,
            created_at,
        }),
        "turn_assistant" => Some(ChatEvent::TurnAssistant {
            thread_id,
            parent_thread_id,
            turn_id: event.turn_id.clone()?,
            request_id: None,
            content: event.content.clone(),
            stamp_id: event.stamp_id.clone(),
            created_at,
        }),
        "turn_error" => Some(ChatEvent::TurnError {
            thread_id,
            parent_thread_id,
            turn_id: event.turn_id.clone(),
            request_id: None,
            error: event.content.clone().unwrap_or_default(),
            created_at,
        }),
        _ => None,
    }
}

/// The machine-socket frame carrying `event`.
pub(crate) fn frame(event: &ChatEvent) -> serde_json::Value {
    json!({ "type": ops::SUPERVISOR_CHAT_FRAME, "payload": event })
}

/// Sends one chat change to this daemon's desktop and its owner machine sockets.
pub(crate) fn publish(state: &RemoteGatewayState, event: &ChatEvent) {
    match serde_json::to_value(event) {
        Ok(payload) => state.emit_desktop_event(ops::SUPERVISOR_CHAT_EVENT, payload),
        Err(error) => {
            tracing::warn!(%error, "a supervisor chat event could not be encoded");
            return;
        }
    }
    let _ = super::panel::PANEL_EVENTS.send(frame(event));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(event_type: &str, content: Option<&str>) -> ChatStreamEvent {
        ChatStreamEvent {
            event_type: event_type.to_owned(),
            thread_id: "thr-1".to_owned(),
            parent_thread_id: Some("thr-0".to_owned()),
            turn_id: Some("turn-1".to_owned()),
            role: None,
            content: content.map(str::to_owned),
            stamp_id: Some("stamp-1".to_owned()),
            created_at: "2026-12-16T00:00:00Z".to_owned(),
            ..ChatStreamEvent::default()
        }
    }

    #[test]
    fn hub_turns_become_chat_events_and_a_new_thread_is_not_one() {
        let user = chat_event(&stream("turn_user", Some("hello"))).expect("user turn");
        assert_eq!(
            serde_json::to_value(&user).unwrap(),
            json!({"kind": "turnUser", "threadId": "thr-1", "parentThreadId": "thr-0",
                   "turnId": "turn-1", "content": "hello", "createdAt": "2026-12-16T00:00:00Z"})
        );
        let reply = chat_event(&stream("turn_assistant", Some("hi"))).expect("reply");
        assert!(matches!(
            reply,
            ChatEvent::TurnAssistant { ref stamp_id, .. } if stamp_id.as_deref() == Some("stamp-1")
        ));
        let failed = chat_event(&stream("turn_error", Some("harness exited 1"))).expect("error");
        assert!(matches!(
            failed,
            ChatEvent::TurnError { ref error, .. } if error == "harness exited 1"
        ));
        assert_eq!(chat_event(&stream("thread_created", Some("title"))), None);
    }

    #[tokio::test]
    async fn a_chat_event_reaches_the_owner_channel_as_a_supervisor_chat_frame() {
        let mut owner_channel = crate::hub_runtime::subscribe_panel_events();
        let root = tempfile::tempdir().expect("tempdir");
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let state = daemon.remote_state();
        let marker = format!("thr-{}", uuid::Uuid::new_v4().simple());
        let event = ChatEvent::TurnError {
            thread_id: marker.clone(),
            parent_thread_id: None,
            turn_id: None,
            request_id: Some("req-1".into()),
            error: "boom".into(),
            created_at: "2026-12-16T00:00:00Z".into(),
        };
        publish(state, &event);
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let frame = owner_channel.recv().await.expect("owner channel open");
                if frame["payload"]["threadId"] == marker.as_str() {
                    return frame;
                }
            }
        })
        .await
        .expect("the frame arrives");
        assert_eq!(frame["type"], ops::SUPERVISOR_CHAT_FRAME);
        assert_eq!(frame["payload"]["kind"], "turnError");
        let relayed = crate::hub_runtime::holder_events::relayed(
            &crate::hub_runtime::holder_refs::HolderNames::default(),
            &frame.to_string(),
        );
        assert_eq!(
            relayed.map(|(event, payload)| (event, payload["threadId"].clone())),
            Some((ops::SUPERVISOR_CHAT_EVENT, json!(marker))),
            "a standby relays the frame to its desktop as a chat event"
        );
    }
}
