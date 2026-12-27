//! Shared Supervisor Chat SSE stream event and process-wide broadcast bus.
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::storage::now_rfc3339;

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

/// Stores `text`, which shows a question that is open again (the engine's `show_reopened`), as a
/// post of its own in the chat `thread_id`. Returns the event that announces it once it is
/// committed: it carries a request id of its own, so a client does not take it for the end of
/// another reply that is streaming.
pub async fn store_reopened(
    conn: &mut sqlx::SqliteConnection,
    thread_id: &str,
    text: String,
) -> sqlx::Result<ChatStreamEvent> {
    let turn_id = format!("turn-{}", uuid::Uuid::new_v4());
    let created_at = now_rfc3339();
    sqlx::query(
        "INSERT INTO supervisor_chat_turns
            (turn_id, thread_id, role, content, status, recalled_memory_ids_json, created_at)
         VALUES (?, ?, 'assistant', ?, 'completed', '[]', ?)",
    )
    .bind(&turn_id)
    .bind(thread_id)
    .bind(&text)
    .bind(&created_at)
    .execute(&mut *conn)
    .await?;
    let parent: Option<Option<String>> = sqlx::query_scalar(
        "UPDATE supervisor_chat_threads SET updated_at = ? WHERE thread_id = ?
         RETURNING parent_thread_id",
    )
    .bind(&created_at)
    .bind(thread_id)
    .fetch_optional(conn)
    .await?;
    Ok(ChatStreamEvent {
        event_type: "turn_assistant".to_owned(),
        thread_id: thread_id.to_owned(),
        parent_thread_id: parent.flatten(),
        turn_id: Some(turn_id.clone()),
        assistant_turn_id: Some(turn_id.clone()),
        request_id: Some(turn_id),
        role: Some("assistant".to_owned()),
        content: Some(text),
        created_at,
        ..ChatStreamEvent::default()
    })
}
