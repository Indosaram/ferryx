//! The generation-scoped forwarder of `ferryx_hub::supervisor_chat::chat_bus()` and
//! `ferryx_hub::supervisor_chat::cancel::live_bus()`: every turn the hub stores and every
//! monotonic live delta/activity update goes out as one `ops::ChatEvent` ([`publish`]) on the
//! desktop event `ops::SUPERVISOR_CHAT_EVENT` and, as the frame
//! `{type: ops::SUPERVISOR_CHAT_FRAME, payload}`, on the owner channel of the `/api/v1/events`
//! machine socket. That channel reaches only a socket whose device `machine_peer_permitted`
//! admits right now (a same-account standby, or a phone the agent-control switch allows), so a
//! prompt body never reaches any other device. A standby's `holder_events` relays these frames to
//! its own desktop as `supervisor_chat_event`.
//!
//! Opening a generation also wakes the chat outbox driver: this machine runs the hub now, so its
//! queued sends drain here.
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Maximum number of active `(thread_id, turn_id)` streams tracked in memory.
const MAX_TRACKED_TURNS: usize = 2048;

use ferryx_hub::supervisor_chat::ops::{self, ActivityState, ChatEvent};
use ferryx_hub::supervisor_chat::ChatStreamEvent;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::remote::state::RemoteGatewayState;

/// Filters live [`ChatEvent::TurnDelta`] and [`ChatEvent::ActivityChanged`] updates so each
/// `(thread_id, turn_id)` stream forwards strictly monotonic delta `seq` values and suppresses
/// redundant consecutive activity states.
#[derive(Debug, Default)]
pub struct LiveStreamTracker {
    pub last_seq: HashMap<(String, String), u64>,
    pub last_activity: HashMap<(String, String), (ActivityState, Option<String>)>,
    pub seq_order: VecDeque<(String, String)>,
    pub activity_order: VecDeque<(String, String)>,
}

impl LiveStreamTracker {
    /// Returns true if `event` should be forwarded downstream.
    pub fn accept(&mut self, event: &ChatEvent) -> bool {
        match event {
            ChatEvent::TurnDelta {
                thread_id,
                turn_id,
                seq,
                ..
            }
            | ChatEvent::ToolCallUpdated {
                thread_id,
                turn_id,
                seq,
                ..
            } => {
                let key = (thread_id.clone(), turn_id.clone());
                if let Some(&prev) = self.last_seq.get(&key) {
                    if *seq <= prev {
                        return false;
                    }
                } else {
                    while self.last_seq.len() >= MAX_TRACKED_TURNS {
                        let Some(oldest) = self.seq_order.pop_front() else {
                            break;
                        };
                        self.last_seq.remove(&oldest);
                    }
                    self.seq_order.push_back(key.clone());
                }
                self.last_seq.insert(key, *seq);
                true
            }
            ChatEvent::ActivityChanged {
                thread_id,
                turn_id,
                state,
                label,
            } => {
                let key = (thread_id.clone(), turn_id.clone());
                let next = (*state, label.clone());
                if self.last_activity.get(&key) == Some(&next) {
                    return false;
                }
                if *state == ActivityState::Idle {
                    self.last_activity.remove(&key);
                    self.activity_order.retain(|item| item != &key);
                } else {
                    if !self.last_activity.contains_key(&key) {
                        while self.last_activity.len() >= MAX_TRACKED_TURNS {
                            let Some(oldest) = self.activity_order.pop_front() else {
                                break;
                            };
                            self.last_activity.remove(&oldest);
                        }
                        self.activity_order.push_back(key.clone());
                    }
                    self.last_activity.insert(key, next);
                }
                true
            }
            ChatEvent::TurnAssistant {
                thread_id, turn_id, ..
            } => {
                self.clear_turn(thread_id, turn_id);
                true
            }
            ChatEvent::TurnError { thread_id, .. } => {
                self.clear_thread(thread_id);
                true
            }
            ChatEvent::TurnCancelled {
                thread_id,
                assistant_turn_id: Some(turn_id),
                ..
            } => {
                self.clear_turn(thread_id, turn_id);
                true
            }
            ChatEvent::TurnCancelled {
                thread_id,
                assistant_turn_id: None,
                ..
            } => {
                self.clear_thread(thread_id);
                true
            }
            _ => true,
        }
    }

    pub fn clear_turn(&mut self, thread_id: &str, turn_id: &str) {
        let key = (thread_id.to_owned(), turn_id.to_owned());
        self.last_seq.remove(&key);
        self.last_activity.remove(&key);
        self.seq_order.retain(|item| item != &key);
        self.activity_order.retain(|item| item != &key);
    }

    pub fn clear_thread(&mut self, thread_id: &str) {
        self.last_seq.retain(|(tid, _), _| tid != thread_id);
        self.last_activity.retain(|(tid, _), _| tid != thread_id);
        self.seq_order.retain(|(tid, _)| tid != thread_id);
        self.activity_order.retain(|(tid, _)| tid != thread_id);
    }
}

/// Starts the generation's chat event forwarder; it ends with the generation's tasks.
pub fn spawn(state: Arc<RemoteGatewayState>) -> tokio::task::JoinHandle<()> {
    // Subscribed before the task starts, so a turn stored right after the generation opened is
    // not missed.
    let mut events = ferryx_hub::supervisor_chat::chat_bus().subscribe();
    let mut live = ferryx_hub::supervisor_chat::cancel::live_bus().subscribe();
    let mut tracker = LiveStreamTracker::default();
    super::chat_outbox::wake();
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let mut bus_open = true;
        let mut live_open = true;
        while bus_open || live_open {
            tokio::select! {
                // Everything a turn streamed was sent before its terminal event, so the live bus is
                // read first: a frame that trails the end would bring the finished reply back.
                biased;
                res = live.recv(), if live_open => match res {
                    Ok(event) => {
                        if tracker.accept(&event) {
                            publish(&state, &event);
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "supervisor live chat events lagged");
                    }
                    Err(RecvError::Closed) => live_open = false,
                },
                res = events.recv(), if bus_open => match res {
                    Ok(event) => {
                        if let Some(chat) = chat_event(&event) {
                            tracker.accept(&chat);
                            publish(&state, &chat);
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "supervisor chat events lagged");
                    }
                    Err(RecvError::Closed) => bus_open = false,
                },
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
        "turn_cancelled" => Some(ChatEvent::TurnCancelled {
            thread_id,
            parent_thread_id,
            turn_id: event.turn_id.clone(),
            assistant_turn_id: event.assistant_turn_id.clone(),
            request_id: event.request_id.clone(),
            partial_content: event.content.clone(),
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

