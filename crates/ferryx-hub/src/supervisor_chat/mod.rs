//! Transport-agnostic Supervisor Chat Interface backed by G1 BYO harnesses + RuntimeStamp and
//! G2 multi-machine scoped memory + append-only synced session events.

pub mod api;
pub mod cancel;
pub mod ops;

pub use cancel::CancelTurnResult;
pub use ops::CHAT_ATTACHMENTS_NOT_QUEUEABLE;

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::sync::broadcast;

use crate::error::{HubError, Result};
use crate::harness::{
    self, HarnessTurnRequest, PermissionMode, RuntimeStamp, TurnImage, DEFAULT_TURN_TIMEOUT,
};
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::request::RequestFailure;
use crate::sync::{self, MemoryStore, SessionEventInput, SyncedMemory};
use ops::{hub_failure, TurnStatus};

/// The stored error of a turn whose holder lost the lease between accepting and running it.
pub const LEASE_LOST_BEFORE_EXECUTION: &str = "lease lost before execution";

static CHAT_BUS: OnceLock<broadcast::Sender<ChatStreamEvent>> = OnceLock::new();

/// Returns the shared broadcast channel for real-time Supervisor Chat SSE updates.
pub fn chat_bus() -> &'static broadcast::Sender<ChatStreamEvent> {
    CHAT_BUS.get_or_init(|| {
        let (tx, _rx) = broadcast::channel(256);
        tx
    })
}

/// Real-time event broadcast to SSE subscribers of a supervisor chat thread. `event_type` is
/// `thread_created`, `turn_user`, `turn_assistant` or `turn_error`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
    /// Ignored: a thread is bound to its parent's host, else to this hub's installed machine id.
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
    /// The id of the send that made this turn, told by thread detail: a client with a send whose
    /// answer was lost finds it here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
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
    /// Reasoning effort for this reply, spelled as the model's `HarnessModel.efforts` lists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_override: Option<String>,
    pub permission_override: Option<PermissionMode>,
    pub system_context: Option<String>,
    pub host_id: Option<String>,
    pub timeout_secs: Option<u64>,
    #[serde(default = "default_recall_memories")]
    pub recall_memories: bool,
    /// Images for this reply: at most [`MAX_TURN_IMAGES`], each `image/*` and at most
    /// [`MAX_TURN_IMAGE_BYTES`] decoded. The thread keeps only the prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<TurnAttachment>,
}

/// Metadata reference to a staged chat attachment (contract frozen in Wave 0; disk staging in Wave 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    pub attachment_id: String,
    pub media_type: String,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// One image sent with a turn.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnAttachment {
    /// The file name the sender picked it as; shown only, never used as a path.
    pub name: String,
    pub mime: String,
    /// The image bytes, standard base64 without a `data:` prefix.
    pub data: String,
}

impl std::fmt::Debug for TurnAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnAttachment")
            .field("name", &self.name)
            .field("mime", &self.mime)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// Most images one turn carries.
pub const MAX_TURN_IMAGES: usize = 8;
/// Largest one image may be, decoded.
pub const MAX_TURN_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Room a send-turn body needs: every image at its base64 size, plus the prompt and context.
pub const SEND_TURN_BODY_MAX: usize =
    MAX_TURN_IMAGES * MAX_TURN_IMAGE_BYTES.div_ceil(3) * 4 + 4 * 1024 * 1024;

fn invalid(message: String) -> RequestFailure {
    RequestFailure::new("INVALID_REQUEST", message)
}

/// The effort as sent, trimmed; refused unless it is a short lowercase token.
fn checked_effort(effort: Option<&str>) -> std::result::Result<Option<String>, RequestFailure> {
    let Some(effort) = effort.map(str::trim).filter(|e| !e.is_empty()) else {
        return Ok(None);
    };
    let token = effort
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !token || effort.len() > 32 {
        return Err(invalid(format!("invalid effortOverride '{effort}'")));
    }
    Ok(Some(effort.to_owned()))
}

/// Decodes a turn's attachments, refusing more than [`MAX_TURN_IMAGES`], a type other than
/// `image/*`, data that is not base64, or an image over [`MAX_TURN_IMAGE_BYTES`].
fn decode_attachments(
    attachments: &[TurnAttachment],
) -> std::result::Result<Vec<TurnImage>, RequestFailure> {
    use base64::Engine as _;

    if attachments.len() > MAX_TURN_IMAGES {
        return Err(invalid(format!(
            "a turn carries at most {MAX_TURN_IMAGES} images, not {}",
            attachments.len()
        )));
    }
    let mut images = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let name = &attachment.name;
        let mime = attachment.mime.trim().to_ascii_lowercase();
        if !mime.starts_with("image/") {
            return Err(invalid(format!("image '{name}' is {mime}, not an image")));
        }
        let too_large = format!("image '{name}' is over {} MB", MAX_TURN_IMAGE_BYTES >> 20);
        // Refuse an oversized image before decoding it.
        if attachment.data.len() > MAX_TURN_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err(invalid(too_large));
        }
        let engine = base64::engine::general_purpose::STANDARD;
        let bytes = engine
            .decode(attachment.data.trim())
            .map_err(|error| invalid(format!("image '{name}' is not base64: {error}")))?;
        if bytes.len() > MAX_TURN_IMAGE_BYTES {
            return Err(invalid(too_large));
        }
        if bytes.is_empty() {
            return Err(invalid(format!("image '{name}' is empty")));
        }
        images.push(TurnImage { mime, bytes });
    }
    Ok(images)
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

fn row_to_turn(row: TurnRow, stamp: Option<RuntimeStamp>) -> SupervisorTurn {
    SupervisorTurn {
        turn_id: row.0,
        thread_id: row.1,
        role: row.2,
        content: row.3,
        status: row.4,
        stamp_id: row.5,
        stamp,
        recalled_memory_ids: serde_json::from_str(&row.6).unwrap_or_default(),
        duration_ms: row.7.map(|v| v.max(0) as u64),
        error: row.8,
        created_at: row.9,
        request_id: None,
    }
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

    // A client never decides which machine a thread is bound to.
    let host_id = parent
        .as_ref()
        .map(|p| p.host_id.clone())
        .unwrap_or_else(ops::installed_machine_id);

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
        ..ChatStreamEvent::default()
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
pub async fn get_thread_detail(pool: &SqlitePool, thread_id: &str) -> Result<Option<ThreadDetail>> {
    let Some(thread) = get_thread(pool, thread_id).await? else {
        return Ok(None);
    };

    let stamps = harness::list_runtime_stamps(pool, Some(thread_id), 200).await?;
    let stamp_map: std::collections::HashMap<String, RuntimeStamp> = stamps
        .into_iter()
        .map(|s| (s.stamp_id.clone(), s))
        .collect();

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
            let stamp = row.5.as_deref().and_then(|sid| stamp_map.get(sid)).cloned();
            row_to_turn(row, stamp)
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

    let sent: Vec<(String, String)> = sqlx::query_as(
        "SELECT turn_id, request_id FROM supervisor_chat_turns
          WHERE thread_id = ? AND request_id IS NOT NULL",
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await?;
    let mut sent: std::collections::HashMap<String, String> = sent.into_iter().collect();
    let turns = turns
        .into_iter()
        .map(|turn| SupervisorTurn {
            request_id: sent.remove(&turn.turn_id),
            ..turn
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

/// Sends a user prompt into a supervisor chat thread, on the lease holder only:
/// 1. Refuses with SUPERVISOR_STANDBY before any write when this hub is not the holder.
/// 2. Claims the turn's `requestId` (a server-generated one when the caller named none): a repeat
///    is answered from the stored turn (`replayed: true`), or TURN_IN_PROGRESS while it runs.
/// 3. Persists the user turn as `running`, appends a synced session event, recalls memories.
/// 4. Re-checks the lease, runs the harness, then stores the assistant turn and marks the user
///    turn `completed` (or `error` with the harness failure). A turn is never run twice.
///
/// `RuntimeStamp.hostId` and every session event's `originHostId` are the installed machine id
/// ([`ops::installed_machine_id`]); `SendTurnInput.host_id` does not decide them.
/// `origin_machine_id` is the machine the send came from.
pub async fn send_turn(
    pool: &SqlitePool,
    memory: &MemoryStore,
    thread_id: &str,
    mut input: SendTurnInput,
    origin_machine_id: &str,
) -> std::result::Result<SendTurnResult, RequestFailure> {
    ops::require_holder()?;
    let request_id = input
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("req-{}", uuid::Uuid::new_v4()));
    let prompt = input.prompt.trim().to_owned();
    if prompt.is_empty() {
        return Err(RequestFailure::new(
            "INVALID_REQUEST",
            "prompt must not be empty",
        ));
    }
    input.effort_override = checked_effort(input.effort_override.as_deref())?;
    let attachments = std::mem::take(&mut input.attachments);
    // Decoding up to 80 MB of base64 is CPU work: off the async workers.
    let decode = crate::running_bot::spawn_blocking(move || decode_attachments(&attachments));
    let images = match decode.await {
        Ok(images) => images?,
        Err(join) => return Err(RequestFailure::new("INTERNAL", join.to_string())),
    };
    let thread = get_thread(pool, thread_id)
        .await
        .map_err(hub_failure)?
        .ok_or_else(|| {
            RequestFailure::new("NOT_FOUND", format!("thread not found: {thread_id}"))
        })?;

    let in_flight = InFlight::enter(&request_id);
    let user_turn =
        match claim_request(pool, &thread, &request_id, &prompt, origin_machine_id).await? {
            Claim::Inserted(turn) => *turn,
            Claim::Existing(row) => return replay(pool, thread_id, &request_id, *row).await,
        };
    // The claimed turn runs in its own task, so a caller that goes away (a dropped HTTP
    // connection, a cancelled IPC call) detaches from it instead of stranding it `running`.
    let pool = pool.clone();
    let memory = memory.clone();
    let origin_machine_id = origin_machine_id.to_owned();
    let settle_pool = pool.clone();
    let settle_turn_id = user_turn.turn_id.clone();
    let turn = ops::scope_machine_id(ops::installed_machine_id(), async move {
        let _in_flight = in_flight;
        let user_turn_id = user_turn.turn_id.clone();
        let outcome = run_claimed_turn(
            &pool,
            &memory,
            &thread,
            &request_id,
            user_turn,
            ClaimedSend { input, images },
            &origin_machine_id,
        )
        .await;
        if let Err(failure) = &outcome {
            if let Err(error) = mark_turn_error(&pool, &user_turn_id, &failure.message).await {
                tracing::warn!(
                    turn_id = %user_turn_id,
                    %error,
                    "a failed supervisor chat turn could not be marked error"
                );
            }
        }
        outcome
    });
    let run = crate::running_bot::spawn(crate::holder::carry_scope(turn));
    crate::running_bot::spawn(settle_turn_task(settle_pool, settle_turn_id, run))
        .await
        .unwrap_or_else(|join| {
            Err(RequestFailure::new(
                "INTERNAL",
                format!("the supervisor chat turn stopped before it settled: {join}"),
            ))
        })
}

/// Awaits the task running the claimed turn `turn_id`, itself in a detached task so a caller that
/// goes away does not skip it. A panic unwinds past the turn's own error path and its `InFlight`
/// entry (dropped by the unwind), so the turn would stay `running` until the next generation's
/// sweep: it is settled as failed here.
async fn settle_turn_task(
    pool: SqlitePool,
    turn_id: String,
    run: tokio::task::JoinHandle<std::result::Result<SendTurnResult, RequestFailure>>,
) -> std::result::Result<SendTurnResult, RequestFailure> {
    match run.await {
        Ok(outcome) => outcome,
        Err(join) => {
            let message = format!("the supervisor chat turn stopped before it settled: {join}");
            if let Err(error) = mark_turn_error(&pool, &turn_id, &message).await {
                tracing::warn!(
                    turn_id = %turn_id,
                    %error,
                    "a supervisor chat turn that stopped could not be marked error"
                );
            }
            Err(RequestFailure::new("INTERNAL", message))
        }
    }
}

/// `requestId`s whose turn a task of this process claimed and has not settled yet. A generation
/// opening in the same process leaves these turns alone ([`ops::fail_interrupted_turns`]).
static IN_FLIGHT: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

/// Marks one `requestId` in flight until dropped. Entered before the claim's write transaction,
/// so a sweep that holds the write lock sees every claimed turn that is still being run.
struct InFlight(String);

impl InFlight {
    fn enter(request_id: &str) -> Self {
        *in_flight_ids().entry(request_id.to_owned()).or_default() += 1;
        Self(request_id.to_owned())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut ids = in_flight_ids();
        if let Some(count) = ids.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                ids.remove(&self.0);
            }
        }
    }
}

fn in_flight_ids() -> std::sync::MutexGuard<'static, BTreeMap<String, usize>> {
    IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner())
}

/// The `requestId`s a live task of this process is running now.
pub(crate) fn in_flight_request_ids() -> Vec<String> {
    in_flight_ids().keys().cloned().collect()
}

enum Claim {
    Inserted(Box<SupervisorTurn>),
    Existing(Box<TurnRow>),
}

/// Inserts the user turn as `running` under `request_id`, or returns the turn that already
/// holds it. One write transaction, so two sends of one `requestId` never both insert.
async fn claim_request(
    pool: &SqlitePool,
    thread: &SupervisorThread,
    request_id: &str,
    prompt: &str,
    origin_machine_id: &str,
) -> std::result::Result<Claim, RequestFailure> {
    let mut tx = pool.begin_write().await.map_err(storage_failure)?;
    let existing: Option<TurnRow> = sqlx::query_as(
        "SELECT turn_id, thread_id, role, content, status, stamp_id,
                recalled_memory_ids_json, duration_ms, error, created_at
           FROM supervisor_chat_turns
          WHERE request_id = ? AND role = 'user'",
    )
    .bind(request_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage_failure)?;
    if let Some(row) = existing {
        return Ok(Claim::Existing(Box::new(row)));
    }

    let turn_id = format!("turn-{}", uuid::Uuid::new_v4());
    let created_at = now_rfc3339();
    sqlx::query(
        "INSERT INTO supervisor_chat_turns
            (turn_id, thread_id, role, content, status, stamp_id, recalled_memory_ids_json,
             duration_ms, error, created_at, request_id, origin_machine_id)
         VALUES (?, ?, 'user', ?, 'running', NULL, '[]', NULL, NULL, ?, ?, ?)",
    )
    .bind(&turn_id)
    .bind(&thread.thread_id)
    .bind(prompt)
    .bind(&created_at)
    .bind(request_id)
    .bind(origin_machine_id)
    .execute(&mut *tx)
    .await
    .map_err(storage_failure)?;
    sqlx::query("UPDATE supervisor_chat_threads SET updated_at = ? WHERE thread_id = ?")
        .bind(&created_at)
        .bind(&thread.thread_id)
        .execute(&mut *tx)
        .await
        .map_err(storage_failure)?;
    tx.commit().await.map_err(storage_failure)?;

    Ok(Claim::Inserted(Box::new(SupervisorTurn {
        turn_id,
        thread_id: thread.thread_id.clone(),
        role: "user".to_owned(),
        content: prompt.to_owned(),
        status: TurnStatus::Running.as_str().to_owned(),
        stamp_id: None,
        stamp: None,
        recalled_memory_ids: Vec::new(),
        duration_ms: None,
        error: None,
        created_at,
        request_id: None,
    })))
}

/// Answers a repeated `requestId` from the stored turns without running anything.
async fn replay(
    pool: &SqlitePool,
    thread_id: &str,
    request_id: &str,
    user_row: TurnRow,
) -> std::result::Result<SendTurnResult, RequestFailure> {
    if user_row.1 != thread_id {
        return Err(RequestFailure::new(
            "REQUEST_CONFLICT",
            format!(
                "requestId {request_id} was sent to thread {}, not {thread_id}",
                user_row.1
            ),
        ));
    }
    let user_turn = row_to_turn(user_row, None);
    let status = match user_turn.status.as_str() {
        "completed" => TurnStatus::Completed,
        "error" => TurnStatus::Error,
        _ => {
            return Err(RequestFailure::new(
                ops::TURN_IN_PROGRESS,
                format!("requestId {request_id} is still running"),
            ))
        }
    };
    let assistant_row: Option<TurnRow> = sqlx::query_as(
        "SELECT turn_id, thread_id, role, content, status, stamp_id,
                recalled_memory_ids_json, duration_ms, error, created_at
           FROM supervisor_chat_turns
          WHERE request_id = ? AND role = 'assistant'
          ORDER BY created_at DESC, rowid DESC
          LIMIT 1",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await
    .map_err(storage_failure)?;
    let assistant_turn = match assistant_row {
        Some(row) => {
            let stamp = match row.5.as_deref() {
                Some(stamp_id) => harness::get_runtime_stamp(pool, stamp_id)
                    .await
                    .map_err(hub_failure)?,
                None => None,
            };
            Some(row_to_turn(row, stamp))
        }
        None => None,
    };
    Ok(SendTurnResult {
        thread_id: thread_id.to_owned(),
        request_id: request_id.to_owned(),
        status,
        replayed: true,
        error: user_turn.error.clone(),
        stamp: assistant_turn.as_ref().and_then(|turn| turn.stamp.clone()),
        user_turn,
        assistant_turn,
        recalled_memories: Vec::new(),
        session_event_id: None,
    })
}

/// The stored error of a turn its owner stopped (`cancelTurn`).
pub const TURN_STOPPED: &str = "Stopped before it finished.";

/// A claimed send: its input and the images decoded from its attachments.
struct ClaimedSend {
    input: SendTurnInput,
    images: Vec<TurnImage>,
}

/// Everything after the claim: session event, memory recall, the lease re-check, the harness and
/// the stored outcome.
async fn run_claimed_turn(
    pool: &SqlitePool,
    memory: &MemoryStore,
    thread: &SupervisorThread,
    request_id: &str,
    user_turn: SupervisorTurn,
    send: ClaimedSend,
    origin_machine_id: &str,
) -> std::result::Result<SendTurnResult, RequestFailure> {
    let ClaimedSend { input, images } = send;
    let thread_id = thread.thread_id.as_str();
    let running = cancel::RunningTurn::enter(thread_id, request_id);
    let machine_id = ops::installed_machine_id();
    let prompt = user_turn.content.clone();

    sync::append_session_event(
        pool,
        SessionEventInput {
            event_id: None,
            thread_id: thread_id.to_owned(),
            parent_thread_id: thread.parent_thread_id.clone(),
            origin_host_id: machine_id.clone(),
            role: "user".to_owned(),
            content: prompt.clone(),
            runtime_stamp: None,
        },
    )
    .await
    .map_err(hub_failure)?;

    let _ = chat_bus().send(ChatStreamEvent {
        event_type: "turn_user".to_owned(),
        thread_id: thread_id.to_owned(),
        parent_thread_id: thread.parent_thread_id.clone(),
        turn_id: Some(user_turn.turn_id.clone()),
        role: Some("user".to_owned()),
        content: Some(prompt.clone()),
        created_at: user_turn.created_at.clone(),
        request_id: Some(request_id.to_owned()),
        origin_machine_id: Some(origin_machine_id.to_owned()),
        ..ChatStreamEvent::default()
    });

    let recalled_memories = if input.recall_memories {
        sync::recall_for_turn(memory, thread.project_binding.as_deref(), 8)
            .await
            .map_err(hub_failure)?
    } else {
        Vec::new()
    };
    let recalled_ids: Vec<String> = recalled_memories
        .iter()
        .map(|m| m.memory_id.clone())
        .collect();
    let recalled_ids_json =
        serde_json::to_string(&recalled_ids).unwrap_or_else(|_| "[]".to_owned());

    let effective_harness_id = input
        .harness_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&thread.harness_id)
        .to_owned();
    let effective_model = input
        .model_override
        .clone()
        .or_else(|| thread.model_override.clone());
    let effective_permission = input.permission_override.unwrap_or(thread.permission_mode);
    let system_context = format_memory_context(&recalled_memories, input.system_context.as_deref());
    let assistant_turn_id = format!("turn-{}", uuid::Uuid::new_v4());
    let timeout = input
        .timeout_secs
        .map(|s| Duration::from_secs(s.clamp(1, 600)))
        .unwrap_or(DEFAULT_TURN_TIMEOUT);

    if let Err(standby) = ops::require_holder() {
        finish_with_error(
            pool,
            thread,
            request_id,
            user_turn,
            LEASE_LOST_BEFORE_EXECUTION,
        )
        .await?;
        return Err(standby);
    }

    let turn = harness::execute_turn(
        pool,
        &effective_harness_id,
        HarnessTurnRequest {
            thread_id: thread_id.to_owned(),
            turn_id: assistant_turn_id.clone(),
            prompt: prompt.clone(),
            system_context,
            model_override: effective_model,
            effort_override: input.effort_override.clone(),
            permission_override: Some(effective_permission),
            workspace_path: thread.workspace_path.clone(),
            host_id: machine_id.clone(),
            timeout,
            images,
        },
    );
    // A stop drops the harness turn, which ends its whole process tree.
    let outcome = tokio::select! {
        biased;
        () = running.stopped() => Err(HubError::message(TURN_STOPPED)),
        outcome = turn => outcome,
    };
    // From here the reply is stored: a later stop answers that the turn is finished.
    drop(running);
    let output = match outcome {
        Ok(output) => output,
        Err(error) => {
            let message = error.to_string();
            let user_turn =
                finish_with_error(pool, thread, request_id, user_turn, &message).await?;
            return Ok(SendTurnResult {
                thread_id: thread_id.to_owned(),
                request_id: request_id.to_owned(),
                status: TurnStatus::Error,
                replayed: false,
                user_turn,
                assistant_turn: None,
                stamp: None,
                error: Some(message),
                recalled_memories,
                session_event_id: None,
            });
        }
    };

    let assistant_created_at = now_rfc3339();
    {
        let mut tx = pool.begin_write().await.map_err(storage_failure)?;
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, stamp_id, recalled_memory_ids_json,
                 duration_ms, error, created_at, request_id, origin_machine_id)
             VALUES (?, ?, 'assistant', ?, 'completed', ?, ?, ?, NULL, ?, ?, ?)",
        )
        .bind(&assistant_turn_id)
        .bind(thread_id)
        .bind(&output.reply)
        .bind(&output.stamp.stamp_id)
        .bind(&recalled_ids_json)
        .bind(output.duration_ms as i64)
        .bind(&assistant_created_at)
        .bind(request_id)
        .bind(&machine_id)
        .execute(&mut *tx)
        .await
        .map_err(storage_failure)?;
        sqlx::query(
            "UPDATE supervisor_chat_turns SET status = 'completed'
              WHERE turn_id = ? AND status = 'running'",
        )
        .bind(&user_turn.turn_id)
        .execute(&mut *tx)
        .await
        .map_err(storage_failure)?;
        sqlx::query("UPDATE supervisor_chat_threads SET updated_at = ? WHERE thread_id = ?")
            .bind(&assistant_created_at)
            .bind(thread_id)
            .execute(&mut *tx)
            .await
            .map_err(storage_failure)?;
        tx.commit().await.map_err(storage_failure)?;
    }

    let stamp_value = serde_json::to_value(&output.stamp).ok();
    let session_evt = sync::append_session_event(
        pool,
        SessionEventInput {
            event_id: None,
            thread_id: thread_id.to_owned(),
            parent_thread_id: thread.parent_thread_id.clone(),
            origin_host_id: machine_id,
            role: "assistant".to_owned(),
            content: output.reply.clone(),
            runtime_stamp: stamp_value,
        },
    )
    .await
    .map_err(hub_failure)?;

    let _ = chat_bus().send(ChatStreamEvent {
        event_type: "turn_assistant".to_owned(),
        thread_id: thread_id.to_owned(),
        parent_thread_id: thread.parent_thread_id.clone(),
        turn_id: Some(assistant_turn_id.clone()),
        role: Some("assistant".to_owned()),
        content: Some(output.reply.clone()),
        stamp_id: Some(output.stamp.stamp_id.clone()),
        created_at: assistant_created_at.clone(),
        request_id: Some(request_id.to_owned()),
        ..ChatStreamEvent::default()
    });

    let user_turn = SupervisorTurn {
        status: TurnStatus::Completed.as_str().to_owned(),
        ..user_turn
    };
    let assistant_turn = SupervisorTurn {
        turn_id: assistant_turn_id,
        thread_id: thread_id.to_owned(),
        role: "assistant".to_owned(),
        content: output.reply,
        status: TurnStatus::Completed.as_str().to_owned(),
        stamp_id: Some(output.stamp.stamp_id.clone()),
        stamp: Some(output.stamp.clone()),
        recalled_memory_ids: recalled_ids,
        duration_ms: Some(output.duration_ms),
        error: None,
        created_at: assistant_created_at,
        request_id: None,
    };

    Ok(SendTurnResult {
        thread_id: thread_id.to_owned(),
        request_id: request_id.to_owned(),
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

/// Stores `error` on a running user turn, announces it, and returns the turn as stored.
async fn finish_with_error(
    pool: &SqlitePool,
    thread: &SupervisorThread,
    request_id: &str,
    user_turn: SupervisorTurn,
    error: &str,
) -> std::result::Result<SupervisorTurn, RequestFailure> {
    mark_turn_error(pool, &user_turn.turn_id, error)
        .await
        .map_err(storage_failure)?;
    let _ = chat_bus().send(ChatStreamEvent {
        event_type: "turn_error".to_owned(),
        thread_id: thread.thread_id.clone(),
        parent_thread_id: thread.parent_thread_id.clone(),
        turn_id: Some(user_turn.turn_id.clone()),
        role: Some("user".to_owned()),
        created_at: now_rfc3339(),
        request_id: Some(request_id.to_owned()),
        error: Some(error.to_owned()),
        ..ChatStreamEvent::default()
    });
    Ok(SupervisorTurn {
        status: TurnStatus::Error.as_str().to_owned(),
        error: Some(error.to_owned()),
        ..user_turn
    })
}

/// Marks a turn that is still `running` as `error`; a settled turn is left as it is.
async fn mark_turn_error(pool: &SqlitePool, turn_id: &str, error: &str) -> sqlx::Result<()> {
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "UPDATE supervisor_chat_turns SET status = 'error', error = ?
          WHERE turn_id = ? AND status = 'running'",
    )
    .bind(error)
    .bind(turn_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

fn storage_failure(error: sqlx::Error) -> RequestFailure {
    hub_failure(HubError::from(error))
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
        MemoryStore::in_memory()
            .await
            .expect("open in-memory memory store")
    }

    fn attachment(name: &str, mime: &str, bytes: &[u8]) -> TurnAttachment {
        use base64::Engine as _;
        TurnAttachment {
            name: name.to_owned(),
            mime: mime.to_owned(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    #[test]
    fn turn_attachments_and_effort_are_checked_at_the_hub_boundary() {
        let png = attachment("a.png", "image/PNG", b"PNG");
        let images = decode_attachments(std::slice::from_ref(&png)).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime, "image/png");
        assert_eq!(images[0].bytes, b"PNG");

        let nine = vec![png.clone(); MAX_TURN_IMAGES + 1];
        let refusal = decode_attachments(&nine).unwrap_err();
        assert_eq!(refusal.code, "INVALID_REQUEST");
        assert!(refusal.message.contains("at most 8 images"));

        let pdf = attachment("a.pdf", "application/pdf", b"%PDF");
        let refusal = decode_attachments(&[pdf]).unwrap_err();
        assert!(refusal.message.contains("not an image"));

        let mut garbled = png;
        garbled.data = "not base64!".to_owned();
        let refusal = decode_attachments(&[garbled]).unwrap_err();
        assert!(refusal.message.contains("not base64"));

        let big = vec![0_u8; MAX_TURN_IMAGE_BYTES + 1];
        let refusal = decode_attachments(&[attachment("big.png", "image/png", &big)]);
        assert!(refusal.unwrap_err().message.contains("is over 10 MB"));
        let at_limit = vec![0_u8; MAX_TURN_IMAGE_BYTES];
        let fits = decode_attachments(&[attachment("max.png", "image/png", &at_limit)]);
        assert!(fits.is_ok());
        let all_images = MAX_TURN_IMAGES * MAX_TURN_IMAGE_BYTES * 4 / 3;
        assert!(SEND_TURN_BODY_MAX > all_images);

        let xhigh = checked_effort(Some(" xhigh ")).unwrap();
        assert_eq!(xhigh.as_deref(), Some("xhigh"));
        assert_eq!(checked_effort(Some("  ")).unwrap(), None);
        assert!(checked_effort(Some("high; rm -rf")).is_err());
        assert!(checked_effort(Some("HIGH")).is_err());
    }

    #[test]
    fn a_send_input_reads_effort_and_attachments_in_camel_case() {
        let input: SendTurnInput = serde_json::from_value(serde_json::json!({
            "prompt": "look",
            "effortOverride": "high",
            "attachments": [{ "name": "a.png", "mime": "image/png", "data": "UE5H" }]
        }))
        .unwrap();
        assert_eq!(input.effort_override.as_deref(), Some("high"));
        assert_eq!(input.attachments.len(), 1);
        assert_eq!(input.attachments[0].data, "UE5H");
        let bare = serde_json::json!({ "prompt": "x" });
        let bare: SendTurnInput = serde_json::from_value(bare).unwrap();
        assert!(bare.effort_override.is_none() && bare.attachments.is_empty());
        let json = serde_json::to_value(&bare).unwrap();
        assert!(json.get("attachments").is_none());
        assert!(json.get("effortOverride").is_none());
    }

    /// A send's effort and images reach a Codex-kind harness as `-c model_reasoning_effort` and
    /// `--image=<file>`; a send over the image limit is refused before any turn is stored.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_send_carries_effort_and_images_to_the_harness_and_limits_are_enforced() {
        let pool = test_pool().await;
        let memory = test_memory().await;
        // Prints its arguments, then the bytes of each `--image` file.
        let script = "printf '%s ' \"$@\"; while [ $# -gt 0 ]; do \
                      case \"$1\" in --image=*) cat \"${1#--image=}\";; esac; shift; done";
        harness::upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("codex-args".to_owned()),
                name: "Codex args".to_owned(),
                kind: HarnessKind::Codex,
                command: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()],
                default_model: Some("gpt-6-luna".to_owned()),
                byok_provider: None,
                byok_env_var: None,
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .expect("register harness");
        let thread = create_thread(
            &pool,
            CreateThreadInput {
                harness_id: Some("codex-args".to_owned()),
                ..CreateThreadInput::default()
            },
        )
        .await
        .expect("create thread");
        let send = |attachments: Vec<TurnAttachment>| SendTurnInput {
            request_id: None,
            prompt: "what is this".to_owned(),
            harness_id: None,
            model_override: None,
            effort_override: Some("high".to_owned()),
            permission_override: None,
            system_context: None,
            host_id: None,
            timeout_secs: Some(10),
            recall_memories: false,
            attachments,
        };

        let png = attachment("a.png", "image/png", b"PNG");
        let too_many = vec![png; MAX_TURN_IMAGES + 1];
        let thread_id = thread.thread_id.as_str();
        let refused = send_turn(&pool, &memory, thread_id, send(too_many), "mac-studio")
            .await
            .unwrap_err();
        assert_eq!(refused.code, "INVALID_REQUEST");
        let detail = get_thread_detail(&pool, thread_id).await.unwrap().unwrap();
        assert!(detail.turns.is_empty(), "a refused send stores no turn");

        let one = vec![attachment("shot.png", "image/png", b"PIXELS")];
        let res = send_turn(&pool, &memory, thread_id, send(one), "mac-studio")
            .await
            .expect("send with an image");
        assert_eq!(res.status, TurnStatus::Completed, "{:?}", res.error);
        let reply = res.assistant_turn.expect("assistant turn").content;
        let flags = "-m gpt-6-luna -c model_reasoning_effort=high -s read-only --image=";
        assert!(reply.starts_with(flags), "{reply}");
        assert!(reply.contains("image-1.png"), "{reply}");
        assert!(reply.ends_with("PIXELS"), "{reply}");
        // The thread keeps the prompt, not the image.
        assert_eq!(res.user_turn.content, "what is this");
        let detail = get_thread_detail(&pool, thread_id).await.unwrap().unwrap();
        assert_eq!(detail.turns.len(), 2);
        assert!(detail
            .turns
            .iter()
            .all(|turn| turn.request_id.as_deref() == Some(res.request_id.as_str())));
    }

    #[cfg(unix)]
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
                effort_override: None,
                permission_override: None,
                system_context: None,
                host_id: None,
                timeout_secs: Some(10),
                recall_memories: true,
                attachments: vec![],
            },
            "mac-studio",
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
        assert_eq!(
            child.parent_thread_id.as_deref(),
            Some(parent.thread_id.as_str())
        );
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
                effort_override: None,
                permission_override: None,
                system_context: None,
                host_id: None,
                timeout_secs: Some(10),
                recall_memories: false,
                attachments: vec![],
            },
            "mac-studio",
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

    #[cfg(unix)]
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

    /// Turns that run in their own task (`send_turn` detaches from its caller).
    #[cfg(unix)]
    mod detached_turns {
        use super::*;

        const BUS_WAIT: Duration = Duration::from_secs(30);

        /// Runs `future` as the lease holder `mach-holder`, whatever another test installed.
        async fn as_holder<F: std::future::Future>(future: F) -> F::Output {
            crate::holder::scope(
                std::sync::Arc::new(|| true),
                crate::holder::scope_standby(
                    None,
                    ops::scope_machine_id("mach-holder".to_owned(), future),
                ),
            )
            .await
        }

        /// A thread whose harness is `/bin/sh` with `args`, the prompt on stdin.
        async fn thread_running(pool: &SqlitePool, args: Vec<String>) -> String {
            as_holder(async {
                harness::upsert_harness(
                    pool,
                    HarnessUpsert {
                        id: Some("sh".to_owned()),
                        name: "Shell".to_owned(),
                        kind: HarnessKind::Custom,
                        command: "/bin/sh".to_owned(),
                        args,
                        default_model: None,
                        byok_provider: None,
                        byok_env_var: None,
                        permission_mode: PermissionMode::Supervised,
                        enabled: true,
                    },
                )
                .await
                .unwrap();
                create_thread(
                    pool,
                    CreateThreadInput {
                        thread_id: None,
                        parent_thread_id: None,
                        title: Some("Chat".to_owned()),
                        project_binding: None,
                        workspace_path: None,
                        host_id: None,
                        harness_id: Some("sh".to_owned()),
                        model_override: None,
                        permission_mode: None,
                    },
                )
                .await
                .unwrap()
                .thread_id
            })
            .await
        }

        /// `cat` once `release` exists: the turn runs until the test lets it finish.
        fn gated_cat(release: &std::path::Path) -> Vec<String> {
            vec![
                "-c".to_owned(),
                "while [ ! -e \"$0\" ]; do sleep 0.05; done; cat".to_owned(),
                release.to_string_lossy().into_owned(),
            ]
        }

        fn send_input(request_id: &str) -> SendTurnInput {
            SendTurnInput {
                request_id: Some(request_id.to_owned()),
                prompt: "hello".to_owned(),
                harness_id: None,
                model_override: None,
                effort_override: None,
                permission_override: None,
                system_context: None,
                host_id: None,
                timeout_secs: Some(60),
                recall_memories: false,
                attachments: vec![],
            }
        }

        async fn bus_event(
            bus: &mut broadcast::Receiver<ChatStreamEvent>,
            event_type: &str,
            request_id: &str,
        ) {
            tokio::time::timeout(BUS_WAIT, async {
                loop {
                    match bus.recv().await {
                        Ok(event)
                            if event.event_type == event_type
                                && event.request_id.as_deref() == Some(request_id) =>
                        {
                            return;
                        }
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => panic!("chat bus closed"),
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no {event_type} for {request_id}"));
        }

        async fn user_status(pool: &SqlitePool, request_id: &str) -> String {
            sqlx::query_scalar(
                "SELECT status FROM supervisor_chat_turns WHERE request_id = ? AND role = 'user'",
            )
            .bind(request_id)
            .fetch_one(pool)
            .await
            .unwrap()
        }

        struct Release(std::path::PathBuf);

        impl Release {
            fn new() -> Self {
                let name = format!("ferryx-chat-release-{}", uuid::Uuid::new_v4());
                Self(std::env::temp_dir().join(name))
            }

            fn open(&self) {
                std::fs::write(&self.0, b"").unwrap();
            }
        }

        impl Drop for Release {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_dropped_caller_detaches_and_its_turn_still_settles() {
            let pool = test_pool().await;
            let memory = test_memory().await;
            let release = Release::new();
            let thread_id = thread_running(&pool, gated_cat(&release.0)).await;
            let request_id = format!("req-{}", uuid::Uuid::new_v4());
            let mut bus = chat_bus().subscribe();
            let caller = tokio::spawn({
                let (pool, memory, request_id) = (pool.clone(), memory.clone(), request_id.clone());
                async move {
                    as_holder(send_turn(
                        &pool,
                        &memory,
                        &thread_id,
                        send_input(&request_id),
                        "mach-holder",
                    ))
                    .await
                }
            });
            bus_event(&mut bus, "turn_user", &request_id).await;
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());

            release.open();
            bus_event(&mut bus, "turn_assistant", &request_id).await;
            assert_eq!(user_status(&pool, &request_id).await, "completed");
        }

        /// `cancelTurn` ends the running harness turn instead of answering `not_running` while
        /// the reply goes on: the gate is never opened, so only the stop can settle the send.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_stopped_turn_settles_as_stopped_and_its_harness_ends() {
            let pool = test_pool().await;
            let memory = test_memory().await;
            let release = Release::new();
            let thread_id = thread_running(&pool, gated_cat(&release.0)).await;
            let request_id = format!("req-{}", uuid::Uuid::new_v4());
            let mut bus = chat_bus().subscribe();
            let send = tokio::spawn({
                let (pool, memory) = (pool.clone(), memory.clone());
                let (thread_id, request_id) = (thread_id.clone(), request_id.clone());
                async move {
                    as_holder(send_turn(
                        &pool,
                        &memory,
                        &thread_id,
                        send_input(&request_id),
                        "mach-holder",
                    ))
                    .await
                }
            });
            bus_event(&mut bus, "turn_user", &request_id).await;

            assert!(cancel::cancel_turn(&thread_id, &request_id).cancelled);

            let stopped = tokio::time::timeout(BUS_WAIT, send)
                .await
                .expect("the stop ends the send")
                .unwrap()
                .unwrap();
            assert_eq!(stopped.status, TurnStatus::Error);
            assert_eq!(stopped.error.as_deref(), Some(TURN_STOPPED));
            assert!(stopped.assistant_turn.is_none());
            assert_eq!(user_status(&pool, &request_id).await, "error");
            let again = cancel::cancel_turn(&thread_id, &request_id);
            assert!(!again.cancelled);
            assert_eq!(again.status, "cancelled");
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_panicking_turn_settles_as_failed_and_leaves_the_live_set() {
            fn explode() -> std::result::Result<SendTurnResult, RequestFailure> {
                panic!("the harness turn exploded")
            }
            let pool = test_pool().await;
            let thread_id = thread_running(&pool, vec!["-c".to_owned(), "cat".to_owned()]).await;
            let thread = get_thread(&pool, &thread_id).await.unwrap().unwrap();
            let request_id = format!("req-{}", uuid::Uuid::new_v4());
            let in_flight = InFlight::enter(&request_id);
            let Claim::Inserted(turn) =
                claim_request(&pool, &thread, &request_id, "hello", "mach-holder")
                    .await
                    .unwrap()
            else {
                panic!("a fresh requestId inserts its turn");
            };
            let run = tokio::spawn(async move {
                let _in_flight = in_flight;
                explode()
            });

            let failure = settle_turn_task(pool.clone(), turn.turn_id, run)
                .await
                .expect_err("a panicked turn fails");
            assert_eq!(failure.code, "INTERNAL");
            assert_eq!(user_status(&pool, &request_id).await, "error");
            assert!(!in_flight_request_ids().contains(&request_id));
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_generation_opening_beside_a_live_turn_sweeps_only_dead_ones() {
            let pool = test_pool().await;
            let memory = test_memory().await;
            let release = Release::new();
            let thread_id = thread_running(&pool, gated_cat(&release.0)).await;
            let request_id = format!("req-{}", uuid::Uuid::new_v4());
            let mut bus = chat_bus().subscribe();
            let caller = tokio::spawn({
                let (pool, memory, request_id, thread_id) = (
                    pool.clone(),
                    memory.clone(),
                    request_id.clone(),
                    thread_id.clone(),
                );
                async move {
                    as_holder(send_turn(
                        &pool,
                        &memory,
                        &thread_id,
                        send_input(&request_id),
                        "mach-holder",
                    ))
                    .await
                }
            });
            bus_event(&mut bus, "turn_user", &request_id).await;
            let dead = format!("req-dead-{}", uuid::Uuid::new_v4());
            sqlx::query(
                "INSERT INTO supervisor_chat_turns
                    (turn_id, thread_id, role, content, status, created_at, request_id)
                 VALUES (?, ?, 'user', 'left running', 'running', '2026-12-16T00:00:00Z', ?)",
            )
            .bind(format!("turn-{dead}"))
            .bind(&thread_id)
            .bind(&dead)
            .execute(&pool)
            .await
            .unwrap();

            assert_eq!(ops::fail_interrupted_turns(&pool).await.unwrap(), 1);
            assert_eq!(user_status(&pool, &dead).await, "error");
            assert_eq!(user_status(&pool, &request_id).await, "running");

            release.open();
            let result = tokio::time::timeout(BUS_WAIT, caller)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.status, TurnStatus::Completed);
            assert_eq!(user_status(&pool, &request_id).await, "completed");
            assert!(!in_flight_request_ids().contains(&request_id));
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_thread_is_bound_to_the_holder_whatever_host_the_request_names() {
            let pool = test_pool().await;
            let parent_id = thread_running(&pool, vec!["-c".into(), "cat".into()]).await;
            let (thread, child) = as_holder(async {
                let input = |parent: Option<&str>| CreateThreadInput {
                    thread_id: None,
                    parent_thread_id: parent.map(str::to_owned),
                    title: None,
                    project_binding: None,
                    workspace_path: None,
                    host_id: Some("mach-elsewhere".to_owned()),
                    harness_id: None,
                    model_override: None,
                    permission_mode: None,
                };
                (
                    create_thread(&pool, input(None)).await.unwrap(),
                    create_thread(&pool, input(Some(&parent_id))).await.unwrap(),
                )
            })
            .await;
            assert_eq!(thread.host_id, "mach-holder");
            assert_eq!(
                child.host_id, "mach-holder",
                "a child keeps its parent's host"
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_replay_finds_its_stamp_however_many_stamps_followed() {
            let pool = test_pool().await;
            let memory = test_memory().await;
            let thread_id = thread_running(&pool, vec!["-c".into(), "cat".into()]).await;
            let stamp = |stamp_id: String, created_at: &str| RuntimeStamp {
                stamp_id,
                thread_id: thread_id.clone(),
                turn_id: "turn-a".to_owned(),
                harness_id: "sh".to_owned(),
                harness_kind: HarnessKind::Custom,
                cli_binary: "/bin/sh".to_owned(),
                cli_version: None,
                model: None,
                host_id: "mach-holder".to_owned(),
                byok: harness::ByokStatus {
                    provider: None,
                    env_var: None,
                    configured: false,
                },
                permission_mode: PermissionMode::Supervised,
                workspace_path: None,
                created_at: created_at.to_owned(),
            };
            let old = stamp("stamp-old".to_owned(), "2026-01-01T00:00:00Z");
            harness::record_runtime_stamp(&pool, &old).await.unwrap();
            for index in 0..200 {
                harness::record_runtime_stamp(
                    &pool,
                    &stamp(format!("stamp-{index}"), "2026-12-16T00:00:00Z"),
                )
                .await
                .unwrap();
            }
            for (turn_id, role, stamp_id) in [
                ("turn-u", "user", None),
                ("turn-a", "assistant", Some("stamp-old")),
            ] {
                sqlx::query(
                    "INSERT INTO supervisor_chat_turns
                        (turn_id, thread_id, role, content, status, stamp_id, created_at, request_id)
                     VALUES (?, ?, ?, 'hello', 'completed', ?, '2026-01-01T00:00:00Z', 'req-old')",
                )
                .bind(turn_id)
                .bind(&thread_id)
                .bind(role)
                .bind(stamp_id)
                .execute(&pool)
                .await
                .unwrap();
            }

            let replayed = as_holder(send_turn(
                &pool,
                &memory,
                &thread_id,
                send_input("req-old"),
                "mach-holder",
            ))
            .await
            .unwrap();
            assert!(replayed.replayed);
            assert_eq!(replayed.stamp, Some(old.clone()));
            assert_eq!(replayed.assistant_turn.unwrap().stamp, Some(old));
        }
    }
}
