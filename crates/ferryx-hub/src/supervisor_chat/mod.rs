//! Transport-agnostic Supervisor Chat Interface backed by G1 BYO harnesses + RuntimeStamp and
//! G2 multi-machine scoped memory + append-only synced session events.

pub mod api;
pub mod ops;

use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::sync::broadcast;

use crate::error::{HubError, Result};
use crate::harness::{
    self, HarnessTurnRequest, PermissionMode, RuntimeStamp, DEFAULT_TURN_TIMEOUT,
};
use crate::storage::{now_rfc3339, WriteTx};
use crate::sync::{self, MemoryStore, SessionEventInput, SyncedMemory};
use ops::TurnStatus;

static CHAT_BUS: OnceLock<broadcast::Sender<ChatStreamEvent>> = OnceLock::new();

/// Returns the shared broadcast channel for real-time Supervisor Chat SSE updates.
pub fn chat_bus() -> &'static broadcast::Sender<ChatStreamEvent> {
    CHAT_BUS.get_or_init(|| {
        let (tx, _rx) = broadcast::channel(256);
        tx
    })
}

/// Real-time event broadcast to SSE subscribers of a supervisor chat thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatStreamEvent {
    pub event_type: String,
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub role: Option<String>,
    pub content: Option<String>,
    pub stamp_id: Option<String>,
    pub created_at: String,
}

/// One supervisor chat thread (top-level or delegated child thread).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorThread {
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub title: String,
    pub project_binding: Option<String>,
    pub workspace_path: Option<String>,
    pub host_id: String,
    pub harness_id: String,
    pub model_override: Option<String>,
    pub permission_mode: PermissionMode,
    pub status: String,
    pub child_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// Input to create a supervisor chat thread (or delegated child thread).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateThreadInput {
    pub thread_id: Option<String>,
    pub parent_thread_id: Option<String>,
    pub title: Option<String>,
    pub project_binding: Option<String>,
    pub workspace_path: Option<String>,
    pub host_id: Option<String>,
    pub harness_id: Option<String>,
    pub model_override: Option<String>,
    pub permission_mode: Option<PermissionMode>,
}

/// Query filter for listing supervisor chat threads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadListQuery {
    pub project_binding: Option<String>,
    pub parent_thread_id: Option<String>,
    #[serde(default)]
    pub top_level_only: bool,
    pub limit: Option<usize>,
}

/// One persisted turn in a supervisor chat thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorTurn {
    pub turn_id: String,
    pub thread_id: String,
    pub role: String,
    pub content: String,
    pub status: String,
    pub stamp_id: Option<String>,
    pub stamp: Option<RuntimeStamp>,
    pub recalled_memory_ids: Vec<String>,
    pub duration_ms: Option<u64>,
    pub error: Option<String>,
    pub created_at: String,
}

/// Compact summary of a delegated child thread folded under its parent thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldedChildSummary {
    pub thread_id: String,
    pub title: String,
    pub harness_id: String,
    pub status: String,
    pub turn_count: i64,
    pub latest_reply: Option<String>,
    pub updated_at: String,
}

/// Full view of a supervisor chat thread including turns and folded child threads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDetail {
    pub thread: SupervisorThread,
    pub turns: Vec<SupervisorTurn>,
    pub children: Vec<FoldedChildSummary>,
}

/// Input to send a user prompt turn to a supervisor chat thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendTurnInput {
    pub prompt: String,
    /// The caller's idempotency key: the holder runs one `requestId` at most once and answers a
    /// repeat with the stored result (`replayed: true`). An HTTP caller without one gets a
    /// server-generated id.
    #[serde(default)]
    pub request_id: Option<String>,
    pub harness_id: Option<String>,
    pub model_override: Option<String>,
    pub permission_override: Option<PermissionMode>,
    pub system_context: Option<String>,
    pub host_id: Option<String>,
    pub timeout_secs: Option<u64>,
    #[serde(default = "default_recall_memories")]
    pub recall_memories: bool,
}

fn default_recall_memories() -> bool {
    true
}

/// Response returned after executing one supervisor chat turn: `completed` with the reply and
/// its stamp, or `error` with the stored error. `replayed` is true when a repeated `requestId`
/// was answered from the stored turn without running the harness again.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendTurnResult {
    pub thread_id: String,
    pub request_id: String,
    pub status: TurnStatus,
    pub replayed: bool,
    pub user_turn: SupervisorTurn,
    pub assistant_turn: Option<SupervisorTurn>,
    pub stamp: Option<RuntimeStamp>,
    pub error: Option<String>,
    pub recalled_memories: Vec<SyncedMemory>,
    pub session_event_id: Option<String>,
}

type ThreadRow = (
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    i64,
);

fn row_to_thread(row: ThreadRow) -> Result<SupervisorThread> {
    Ok(SupervisorThread {
        thread_id: row.0,
        parent_thread_id: row.1,
        title: row.2,
        project_binding: row.3,
        workspace_path: row.4,
        host_id: row.5,
        harness_id: row.6,
        model_override: row.7,
        permission_mode: PermissionMode::parse(&row.8)?,
        status: row.9,
        created_at: row.10,
        updated_at: row.11,
        child_count: row.12,
    })
}

fn default_host_id() -> String {
    std::env::var("FERRYX_HOST_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "local-host".to_owned())
}

/// Creates a new supervisor chat thread (or delegated child thread when `parent_thread_id` is set).
pub async fn create_thread(
    pool: &SqlitePool,
    input: CreateThreadInput,
) -> Result<SupervisorThread> {
    let parent_thread_id = input
        .parent_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let parent = if let Some(pid) = parent_thread_id.as_deref() {
        Some(
            get_thread(pool, pid)
                .await?
                .ok_or_else(|| HubError::message(format!("parent thread not found: {pid}")))?,
        )
    } else {
        None
    };

    let harness_id = match input
        .harness_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => {
            harness::get_harness(pool, id)
                .await?
                .ok_or_else(|| HubError::message(format!("harness not found: {id}")))?;
            id.to_owned()
        }
        None => {
            if let Some(p) = parent.as_ref() {
                p.harness_id.clone()
            } else {
                let all = harness::list_harnesses(pool).await?;
                all.into_iter()
                    .find(|h| h.enabled)
                    .map(|h| h.id)
                    .ok_or_else(|| {
                        HubError::message(
                            "no enabled harness registered; register one via POST /api/supervisor/harnesses",
                        )
                    })?
            }
        }
    };

    let thread_id = input
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("thr-{}", uuid::Uuid::new_v4()));

    let title = input
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if parent.is_some() {
                "Delegated Child Thread".to_owned()
            } else {
                "Supervisor Thread".to_owned()
            }
        });

    let project_binding = input
        .project_binding
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| parent.as_ref().and_then(|p| p.project_binding.clone()));

    let workspace_path = input
        .workspace_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| parent.as_ref().and_then(|p| p.workspace_path.clone()));

    let host_id = input
        .host_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| parent.as_ref().map(|p| p.host_id.clone()))
        .unwrap_or_else(default_host_id);

    let permission_mode = input
        .permission_mode
        .or_else(|| parent.as_ref().map(|p| p.permission_mode))
        .unwrap_or_default();

    let model_override = input
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let now = now_rfc3339();
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO supervisor_chat_threads
            (thread_id, parent_thread_id, title, project_binding, workspace_path, host_id,
             harness_id, model_override, permission_mode, status, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?)",
    )
    .bind(&thread_id)
    .bind(&parent_thread_id)
    .bind(&title)
    .bind(&project_binding)
    .bind(&workspace_path)
    .bind(&host_id)
    .bind(&harness_id)
    .bind(&model_override)
    .bind(permission_mode.as_str())
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let _ = chat_bus().send(ChatStreamEvent {
        event_type: "thread_created".to_owned(),
        thread_id: thread_id.clone(),
        parent_thread_id: parent_thread_id.clone(),
        turn_id: None,
        role: None,
        content: Some(title.clone()),
        stamp_id: None,
        created_at: now.clone(),
    });

    get_thread(pool, &thread_id)
        .await?
        .ok_or_else(|| HubError::message("created thread could not be read back"))
}

/// Fetches one supervisor chat thread by ID.
pub async fn get_thread(pool: &SqlitePool, thread_id: &str) -> Result<Option<SupervisorThread>> {
    let row: Option<ThreadRow> = sqlx::query_as(
        "SELECT t.thread_id, t.parent_thread_id, t.title, t.project_binding, t.workspace_path,
                t.host_id, t.harness_id, t.model_override, t.permission_mode, t.status,
                t.created_at, t.updated_at,
                (SELECT COUNT(*) FROM supervisor_chat_threads c WHERE c.parent_thread_id = t.thread_id)
           FROM supervisor_chat_threads t
          WHERE t.thread_id = ?",
    )
    .bind(thread_id)
    .fetch_optional(pool)
    .await?;
    row.map(row_to_thread).transpose()
}

/// Lists supervisor chat threads ordered by most recently updated.
pub async fn list_threads(
    pool: &SqlitePool,
    query: &ThreadListQuery,
) -> Result<Vec<SupervisorThread>> {
    let limit = query.limit.unwrap_or(50).clamp(1, 200) as i64;
    let project_filter = query
        .project_binding
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let parent_filter = query
        .parent_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let rows: Vec<ThreadRow> = sqlx::query_as(
        "SELECT t.thread_id, t.parent_thread_id, t.title, t.project_binding, t.workspace_path,
                t.host_id, t.harness_id, t.model_override, t.permission_mode, t.status,
                t.created_at, t.updated_at,
                (SELECT COUNT(*) FROM supervisor_chat_threads c WHERE c.parent_thread_id = t.thread_id)
           FROM supervisor_chat_threads t
          WHERE (? IS NULL OR t.project_binding = ?)
            AND (? IS NULL OR t.parent_thread_id = ?)
            AND (? = 0 OR t.parent_thread_id IS NULL)
          ORDER BY t.updated_at DESC
          LIMIT ?",
    )
    .bind(project_filter)
    .bind(project_filter)
    .bind(parent_filter)
    .bind(parent_filter)
    .bind(if query.top_level_only { 1_i64 } else { 0_i64 })
    .bind(limit)
    .fetch_all(pool)
    .await?;

    rows.into_iter().map(row_to_thread).collect()
}

/// Returns a thread with all its turns (including hydrated RuntimeStamps) and folded child threads.
pub async fn get_thread_detail(
    pool: &SqlitePool,
    thread_id: &str,
) -> Result<Option<ThreadDetail>> {
    let Some(thread) = get_thread(pool, thread_id).await? else {
        return Ok(None);
    };

    let stamps = harness::list_runtime_stamps(pool, Some(thread_id), 200).await?;
    let stamp_map: std::collections::HashMap<String, RuntimeStamp> = stamps
        .into_iter()
        .map(|s| (s.stamp_id.clone(), s))
        .collect();

    type TurnRow = (
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        Option<i64>,
        Option<String>,
        String,
    );
    let turn_rows: Vec<TurnRow> = sqlx::query_as(
        "SELECT turn_id, thread_id, role, content, status, stamp_id,
                recalled_memory_ids_json, duration_ms, error, created_at
           FROM supervisor_chat_turns
          WHERE thread_id = ?
          ORDER BY created_at ASC",
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await?;

    let turns: Vec<SupervisorTurn> = turn_rows
        .into_iter()
        .map(|row| {
            let stamp = row
                .5
                .as_deref()
                .and_then(|sid| stamp_map.get(sid))
                .cloned();
            let recalled_memory_ids: Vec<String> =
                serde_json::from_str(&row.6).unwrap_or_default();
            SupervisorTurn {
                turn_id: row.0,
                thread_id: row.1,
                role: row.2,
                content: row.3,
                status: row.4,
                stamp_id: row.5,
                stamp,
                recalled_memory_ids,
                duration_ms: row.7.map(|v| v.max(0) as u64),
                error: row.8,
                created_at: row.9,
            }
        })
        .collect();

    type ChildRow = (String, String, String, String, String, i64, Option<String>);
    let child_rows: Vec<ChildRow> = sqlx::query_as(
        "SELECT c.thread_id, c.title, c.harness_id, c.status, c.updated_at,
                (SELECT COUNT(*) FROM supervisor_chat_turns t WHERE t.thread_id = c.thread_id),
                (SELECT t.content FROM supervisor_chat_turns t
                  WHERE t.thread_id = c.thread_id AND t.role = 'assistant'
                  ORDER BY t.created_at DESC LIMIT 1)
           FROM supervisor_chat_threads c
          WHERE c.parent_thread_id = ?
          ORDER BY c.updated_at DESC",
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await?;

    let children = child_rows
        .into_iter()
        .map(|row| FoldedChildSummary {
            thread_id: row.0,
            title: row.1,
            harness_id: row.2,
            status: row.3,
            updated_at: row.4,
            turn_count: row.5,
            latest_reply: row.6,
        })
        .collect();

    Ok(Some(ThreadDetail {
        thread,
        turns,
        children,
    }))
}

fn format_memory_context(memories: &[SyncedMemory], extra: Option<&str>) -> Option<String> {
    let mut sections = Vec::new();
    if !memories.is_empty() {
        let mut buf = String::from("[SUPERVISOR_MEMORY_CONTEXT]\n");
        for mem in memories {
            buf.push_str(&format!("- ({}) {}\n", mem.scope.as_str(), mem.content));
        }
        buf.push_str("[/SUPERVISOR_MEMORY_CONTEXT]");
        sections.push(buf);
    }
    if let Some(ctx) = extra.map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(ctx.to_owned());
    }
    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

/// Sends a user prompt into a supervisor chat thread:
/// 1. Persists the user turn and appends a synced session event.
/// 2. Recalls scoped memories (`all_projects` + thread `project_binding`) from G2.
/// 3. Executes the turn via G1 BYO harness (`harness::execute_turn`) and persists its `RuntimeStamp`.
/// 4. Persists the assistant turn, appends a synced session event with `runtime_stamp`, and
///    broadcasts SSE updates.
pub async fn send_turn(
    pool: &SqlitePool,
    memory: &MemoryStore,
    thread_id: &str,
    input: SendTurnInput,
) -> Result<SendTurnResult> {
    let request_id = input
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("req-{}", uuid::Uuid::new_v4()));
    let prompt = input.prompt.trim();
    if prompt.is_empty() {
        return Err(HubError::message("prompt must not be empty"));
    }
    let thread = get_thread(pool, thread_id)
        .await?
        .ok_or_else(|| HubError::message(format!("thread not found: {thread_id}")))?;

    let effective_harness_id = input
        .harness_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&thread.harness_id)
        .to_owned();
    let effective_host_id = input
        .host_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&thread.host_id)
        .to_owned();
    let effective_model = input
        .model_override
        .clone()
        .or_else(|| thread.model_override.clone());
    let effective_permission = input.permission_override.unwrap_or(thread.permission_mode);

    let user_turn_id = format!("turn-{}", uuid::Uuid::new_v4());
    let user_created_at = now_rfc3339();
    {
        let mut tx = pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, stamp_id,
                 recalled_memory_ids_json, duration_ms, error, created_at)
             VALUES (?, ?, 'user', ?, 'completed', NULL, '[]', NULL, NULL, ?)",
        )
        .bind(&user_turn_id)
        .bind(thread_id)
        .bind(prompt)
        .bind(&user_created_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE supervisor_chat_threads SET updated_at = ? WHERE thread_id = ?")
            .bind(&user_created_at)
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }

    sync::append_session_event(
        pool,
        SessionEventInput {
            event_id: None,
            thread_id: thread_id.to_owned(),
            parent_thread_id: thread.parent_thread_id.clone(),
            origin_host_id: effective_host_id.clone(),
            role: "user".to_owned(),
            content: prompt.to_owned(),
            runtime_stamp: None,
        },
    )
    .await?;

    let _ = chat_bus().send(ChatStreamEvent {
        event_type: "turn_user".to_owned(),
        thread_id: thread_id.to_owned(),
        parent_thread_id: thread.parent_thread_id.clone(),
        turn_id: Some(user_turn_id.clone()),
        role: Some("user".to_owned()),
        content: Some(prompt.to_owned()),
        stamp_id: None,
        created_at: user_created_at.clone(),
    });

    let recalled_memories = if input.recall_memories {
        sync::recall_for_turn(memory, thread.project_binding.as_deref(), 8).await?
    } else {
        Vec::new()
    };
    let recalled_ids: Vec<String> = recalled_memories
        .iter()
        .map(|m| m.memory_id.clone())
        .collect();
    let recalled_ids_json = serde_json::to_string(&recalled_ids).unwrap_or_else(|_| "[]".to_owned());

    let system_context = format_memory_context(&recalled_memories, input.system_context.as_deref());
    let assistant_turn_id = format!("turn-{}", uuid::Uuid::new_v4());
    let timeout = input
        .timeout_secs
        .map(|s| Duration::from_secs(s.clamp(1, 600)))
        .unwrap_or(DEFAULT_TURN_TIMEOUT);

    let output = harness::execute_turn(
        pool,
        &effective_harness_id,
        HarnessTurnRequest {
            thread_id: thread_id.to_owned(),
            turn_id: assistant_turn_id.clone(),
            prompt: prompt.to_owned(),
            system_context,
            model_override: effective_model,
            permission_override: Some(effective_permission),
            workspace_path: thread.workspace_path.clone(),
            host_id: effective_host_id.clone(),
            timeout,
        },
    )
    .await?;

    let assistant_created_at = now_rfc3339();
    {
        let mut tx = pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, stamp_id,
                 recalled_memory_ids_json, duration_ms, error, created_at)
             VALUES (?, ?, 'assistant', ?, 'completed', ?, ?, ?, NULL, ?)",
        )
        .bind(&assistant_turn_id)
        .bind(thread_id)
        .bind(&output.reply)
        .bind(&output.stamp.stamp_id)
        .bind(&recalled_ids_json)
        .bind(output.duration_ms as i64)
        .bind(&assistant_created_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE supervisor_chat_threads SET updated_at = ? WHERE thread_id = ?")
            .bind(&assistant_created_at)
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }

    let stamp_value = serde_json::to_value(&output.stamp).ok();
    let session_evt = sync::append_session_event(
        pool,
        SessionEventInput {
            event_id: None,
            thread_id: thread_id.to_owned(),
            parent_thread_id: thread.parent_thread_id.clone(),
            origin_host_id: effective_host_id,
            role: "assistant".to_owned(),
            content: output.reply.clone(),
            runtime_stamp: stamp_value,
        },
    )
    .await?;

    let _ = chat_bus().send(ChatStreamEvent {
        event_type: "turn_assistant".to_owned(),
        thread_id: thread_id.to_owned(),
        parent_thread_id: thread.parent_thread_id.clone(),
        turn_id: Some(assistant_turn_id.clone()),
        role: Some("assistant".to_owned()),
        content: Some(output.reply.clone()),
        stamp_id: Some(output.stamp.stamp_id.clone()),
        created_at: assistant_created_at.clone(),
    });

    let user_turn = SupervisorTurn {
        turn_id: user_turn_id,
        thread_id: thread_id.to_owned(),
        role: "user".to_owned(),
        content: prompt.to_owned(),
        status: "completed".to_owned(),
        stamp_id: None,
        stamp: None,
        recalled_memory_ids: Vec::new(),
        duration_ms: None,
        error: None,
        created_at: user_created_at,
    };
    let assistant_turn = SupervisorTurn {
        turn_id: assistant_turn_id,
        thread_id: thread_id.to_owned(),
        role: "assistant".to_owned(),
        content: output.reply,
        status: "completed".to_owned(),
        stamp_id: Some(output.stamp.stamp_id.clone()),
        stamp: Some(output.stamp.clone()),
        recalled_memory_ids: recalled_ids,
        duration_ms: Some(output.duration_ms),
        error: None,
        created_at: assistant_created_at,
    };

    Ok(SendTurnResult {
        thread_id: thread_id.to_owned(),
        request_id,
        status: TurnStatus::Completed,
        replayed: false,
        user_turn,
        assistant_turn: Some(assistant_turn),
        stamp: Some(output.stamp),
        error: None,
        recalled_memories,
        session_event_id: Some(session_evt.event_id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{HarnessKind, HarnessUpsert};
    use crate::storage;
    use crate::sync::{MemoryScope, MemoryWriteInput};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    async fn test_pool() -> SqlitePool {
        storage::memory().await.expect("open in-memory db")
    }

    async fn test_memory() -> MemoryStore {
        MemoryStore::in_memory().await.expect("open in-memory memory store")
    }

    #[tokio::test]
    async fn supervisor_chat_runs_byo_harness_injects_memory_and_folds_child_threads() {
        let pool = test_pool().await;
        let memory = test_memory().await;

        harness::upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("sh-supervisor".to_owned()),
                name: "Shell Supervisor".to_owned(),
                kind: HarnessKind::Custom,
                command: "/bin/sh".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    "printf '%s\\n' \"$FERRYX_SUPERVISOR_SYSTEM_CONTEXT\"; cat".to_owned(),
                ],
                default_model: Some("byo-shell-1".to_owned()),
                byok_provider: Some("custom".to_owned()),
                byok_env_var: Some("FERRYX_CHAT_TEST_KEY".to_owned()),
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .expect("register harness");

        let mem = sync::put_memory(
            &memory,
            MemoryWriteInput {
                memory_id: None,
                scope: MemoryScope::Project,
                project_binding: Some("repo:ferryx".to_owned()),
                thread_id: None,
                content: "Always keep ferryx-hub clippy print_stdout clean".to_owned(),
                origin_host_id: "mac-studio".to_owned(),
                edited_by_user: true,
            },
        )
        .await
        .expect("upsert project memory");

        let parent = create_thread(
            &pool,
            CreateThreadInput {
                thread_id: None,
                parent_thread_id: None,
                title: Some("Release Supervisor".to_owned()),
                project_binding: Some("repo:ferryx".to_owned()),
                workspace_path: None,
                host_id: Some("mac-studio".to_owned()),
                harness_id: Some("sh-supervisor".to_owned()),
                model_override: None,
                permission_mode: Some(PermissionMode::Supervised),
            },
        )
        .await
        .expect("create parent thread");

        let res = send_turn(
            &pool,
            &memory,
            &parent.thread_id,
            SendTurnInput {
                request_id: None,
                prompt: "Check release readiness".to_owned(),
                harness_id: None,
                model_override: None,
                permission_override: None,
                system_context: None,
                host_id: None,
                timeout_secs: Some(10),
                recall_memories: true,
            },
        )
        .await
        .expect("send parent turn");

        let reply = res.assistant_turn.as_ref().expect("assistant turn");
        assert!(reply.content.contains("[SUPERVISOR_MEMORY_CONTEXT]"));
        assert!(reply.content.contains("clippy print_stdout clean"));
        assert!(reply.content.contains("Check release readiness"));
        assert_eq!(res.status, TurnStatus::Completed);
        assert!(!res.replayed);
        assert_eq!(res.recalled_memories.len(), 1);
        assert_eq!(res.recalled_memories[0].memory_id, mem.memory_id);
        let stamp = res.stamp.as_ref().expect("runtime stamp");
        assert_eq!(stamp.harness_id, "sh-supervisor");
        assert_eq!(stamp.model.as_deref(), Some("byo-shell-1"));

        // Delegate a child thread and verify parent folding + session event parent_thread_id.
        let child = create_thread(
            &pool,
            CreateThreadInput {
                thread_id: None,
                parent_thread_id: Some(parent.thread_id.clone()),
                title: Some("Audit Child".to_owned()),
                project_binding: None,
                workspace_path: None,
                host_id: None,
                harness_id: None,
                model_override: None,
                permission_mode: None,
            },
        )
        .await
        .expect("create child thread");
        assert_eq!(child.parent_thread_id.as_deref(), Some(parent.thread_id.as_str()));
        assert_eq!(child.project_binding.as_deref(), Some("repo:ferryx"));

        send_turn(
            &pool,
            &memory,
            &child.thread_id,
            SendTurnInput {
                request_id: None,
                prompt: "Child audit task".to_owned(),
                harness_id: None,
                model_override: None,
                permission_override: None,
                system_context: None,
                host_id: None,
                timeout_secs: Some(10),
                recall_memories: false,
            },
        )
        .await
        .expect("send child turn");

        let detail = get_thread_detail(&pool, &parent.thread_id)
            .await
            .expect("detail")
            .expect("exists");
        assert_eq!(detail.turns.len(), 2);
        assert!(detail.turns[1].stamp.is_some());
        assert_eq!(detail.children.len(), 1);
        assert_eq!(detail.children[0].thread_id, child.thread_id);
        assert_eq!(detail.children[0].turn_count, 2);
        assert!(detail.children[0]
            .latest_reply
            .as_deref()
            .unwrap_or_default()
            .contains("Child audit task"));

        let events = sync::list_session_events(&pool, Some(&child.thread_id), 0, 10)
            .await
            .expect("list child session events");
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1].parent_thread_id.as_deref(),
            Some(parent.thread_id.as_str())
        );
        assert!(events[1].runtime_stamp.is_some());
    }

    #[tokio::test]
    async fn http_supervisor_chat_round_trip_and_no_standalone_page() {
        let pool = test_pool().await;
        let app = crate::http::router(
            pool,
            test_memory().await,
            std::path::PathBuf::from("/nonexistent"),
        );

        // 1. Register harness via HTTP
        let req = Request::builder()
            .method("POST")
            .uri("/api/supervisor/harnesses")
            .header("host", "127.0.0.1:4100")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "id": "http-sh",
                    "name": "HTTP Shell",
                    "kind": "custom",
                    "command": "/bin/sh",
                    "args": ["-c", "cat"],
                    "defaultModel": "sh-v1"
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // 2. Create supervisor chat thread via HTTP
        let req = Request::builder()
            .method("POST")
            .uri("/api/supervisor/chat/threads")
            .header("host", "127.0.0.1:4100")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "title": "HTTP Chat",
                    "harnessId": "http-sh",
                    "projectBinding": "repo:ferryx",
                    "hostId": "macbook"
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let tid = created["threadId"].as_str().unwrap().to_owned();

        // 3. Send turn via HTTP
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/supervisor/chat/threads/{tid}/turns"))
            .header("host", "127.0.0.1:4100")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "prompt": "hello supervisor" }).to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let turn_res: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(turn_res["assistantTurn"]["content"]
            .as_str()
            .unwrap()
            .contains("hello supervisor"));
        assert_eq!(turn_res["stamp"]["harnessId"].as_str(), Some("http-sh"));

        // 4. The standalone page is gone: the desktop and phone UIs are the only chat surfaces.
        let req = Request::builder()
            .method("GET")
            .uri("/supervisor")
            .header("host", "127.0.0.1:4100")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}
