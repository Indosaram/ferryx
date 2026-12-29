//! Transport-agnostic Supervisor Chat Interface backed by G1 BYO harnesses + RuntimeStamp and
//! G2 multi-machine scoped memory + append-only synced session events.

pub mod cancel;
pub mod ops;

pub use cancel::CancelTurnResult;
pub use ops::CHAT_ATTACHMENTS_NOT_QUEUEABLE;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::sync::{broadcast, Notify};

use crate::chat::turns;
use crate::error::{HubError, Result};
use crate::harness::{
    self, HarnessTurnRequest, PermissionMode, RuntimeStamp, TurnImage, DEFAULT_TURN_TIMEOUT,
};
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::app_work::OwnerChannel;
use crate::supervisor::questions::{self, TurnEnded};
use crate::supervisor::request::RequestFailure;
use crate::supervisor::{owner_commands, ChannelProvider};
use crate::sync::{self, MemoryStore, SessionEventInput, SyncedMemory};
use ops::{hub_failure, TurnStatus};

/// The stored error of a turn whose holder lost the lease between accepting and running it.
pub const LEASE_LOST_BEFORE_EXECUTION: &str = "lease lost before execution";

pub use crate::chat_stream::{chat_bus, ChatStreamEvent};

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
    /// The harness the owner put the supervisor on for this chat; the hub's setting when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_override: Option<String>,
    pub permission_mode: PermissionMode,
    pub status: String,
    pub child_count: i64,
    pub created_at: String,
    pub updated_at: String,
    /// The owner's own thread, which History offers to continue in a pane
    /// ([`crate::supervisor::history_continue`]).
    #[serde(default)]
    pub continuable: bool,
}

/// Input to create a supervisor chat thread (or delegated child thread).
pub use ferryx_hub_proto::supervisor_chat::{
    CreateThreadInput, SendTurnInput, ThreadListQuery, TurnAttachment, MAX_TURN_IMAGES,
    MAX_TURN_IMAGE_BYTES, SEND_TURN_BODY_MAX,
};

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
    /// Tool calls observed while this turn executed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ops::SupervisorToolCall>,
    /// True when this turn failed or was cancelled and should be excluded from future prompt history.
    #[serde(default)]
    pub failure_note: bool,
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

/// The harness id as sent, trimmed; refused unless it is a short plain token.
fn checked_core_harness(
    harness: Option<&str>,
) -> std::result::Result<Option<String>, RequestFailure> {
    let Some(harness) = harness.map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(None);
    };
    let token = harness
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'));
    if !token || harness.len() > 64 {
        return Err(invalid(format!("invalid coreHarness '{harness}'")));
    }
    Ok(Some(harness.to_owned()))
}

/// What a turn runs on.
struct CorePick {
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

impl CorePick {
    /// The send's own choice, else the thread's. A model belongs to one harness, so the two are
    /// never mixed: a model named without a harness is the configured harness's.
    fn of(input: &SendTurnInput, thread: &SupervisorThread) -> Self {
        if input.core_harness.is_some() || input.model_override.is_some() {
            return Self {
                harness: input.core_harness.clone(),
                model: input.model_override.clone(),
                effort: input.effort_override.clone(),
            };
        }
        Self {
            harness: thread.core_harness.clone(),
            model: thread.model_override.clone(),
            effort: input
                .effort_override
                .clone()
                .or_else(|| thread.effort_override.clone()),
        }
    }

    /// Makes this the thread's choice, for later turns and the owner's other devices.
    async fn keep(&self, pool: &SqlitePool, thread_id: &str) -> Result<()> {
        let mut tx = pool.begin_write().await?;
        sqlx::query(
            "UPDATE supervisor_chat_threads
                SET core_harness = ?, model_override = ?, effort_override = ?
              WHERE thread_id = ?",
        )
        .bind(&self.harness)
        .bind(&self.model)
        .bind(&self.effort)
        .bind(thread_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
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
    Option<String>,
    Option<String>,
    bool,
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
        core_harness: row.13,
        effort_override: row.14,
        continuable: row.15,
    })
}

/// Grace period added on top of a turn's `timeout_secs` before a `running` turn is projected or
/// reaped as stale.
pub const STALE_TURN_GRACE_SECS: i64 = 60;
/// Default timeout budget when a legacy `running` row has `timeout_secs IS NULL`.
pub const STALE_TURN_DEFAULT_TIMEOUT_SECS: i64 = 600;
/// Error recorded when a stale `running` turn is reaped or projected as failed.
pub const STALE_TURN_ERROR: &str = "turn timed out without settling";

/// Pure read-time stale projection for a persisted turn row.
///
/// A `running` turn older than `timeout_secs.unwrap_or(600) + 60` seconds at `now` is projected as
/// `"error"` so dead turns never appear stuck running forever.
pub fn effective_turn_status(
    status: &str,
    created_at: &str,
    timeout_secs: Option<i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> &'static str {
    match status {
        "completed" => "completed",
        "cancelled" => "cancelled",
        "error" => "error",
        "running" => {
            let budget = timeout_secs
                .filter(|&secs| secs > 0)
                .unwrap_or(STALE_TURN_DEFAULT_TIMEOUT_SECS)
                .saturating_add(STALE_TURN_GRACE_SECS);
            if let Ok(started) = chrono::DateTime::parse_from_rfc3339(created_at) {
                let elapsed = now
                    .signed_duration_since(started.with_timezone(&chrono::Utc))
                    .num_seconds();
                if elapsed > budget {
                    return "error";
                }
            }
            "running"
        }
        _ => "error",
    }
}

/// Sweeps orphaned `running` turns whose age exceeds `COALESCE(timeout_secs, 600) + 60` seconds
/// and that are not actively in flight in this process.
pub async fn reap_stale_turns(pool: &SqlitePool) -> std::result::Result<u64, RequestFailure> {
    let now = now_rfc3339();
    let sweep = async {
        let mut tx = pool.begin_write().await?;
        let live =
            serde_json::to_string(&in_flight_request_ids()).unwrap_or_else(|_| "[]".to_owned());
        let reaped: Vec<(String, Option<String>)> = sqlx::query_as(
            "UPDATE supervisor_chat_turns
                SET status = 'error',
                    error = COALESCE(error, ?),
                    failure_note = 1
              WHERE status = 'running'
                AND (julianday(?) - julianday(created_at)) * 86400.0
                    > COALESCE(timeout_secs, ?) + ?
                AND (request_id IS NULL
                     OR request_id NOT IN (SELECT value FROM json_each(?)))
              RETURNING thread_id, request_id",
        )
        .bind(STALE_TURN_ERROR)
        .bind(&now)
        .bind(STALE_TURN_DEFAULT_TIMEOUT_SECS)
        .bind(STALE_TURN_GRACE_SECS)
        .bind(live)
        .fetch_all(&mut *tx)
        .await?;
        settle_cut_turns(&mut tx, &reaped).await?;
        tx.commit().await?;
        Ok::<u64, sqlx::Error>(reaped.len() as u64)
    };
    sweep
        .await
        .map_err(|error| hub_failure(HubError::from(error)))
}

/// Takes back what each of the cut-off `turns` (thread and request id) asked and opens the question
/// it answered without the answer becoming work: no chat turn runs again to finish it.
async fn settle_cut_turns(
    conn: &mut sqlx::SqliteConnection,
    turns: &[(String, Option<String>)],
) -> sqlx::Result<()> {
    for (thread_id, request_id) in turns {
        if let Some(request_id) = request_id {
            questions::settle_chat_turn(conn, thread_id, request_id, TurnEnded::Stopped).await?;
        }
    }
    Ok(())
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
    i64,
    Option<String>,
    Option<i64>,
);

fn row_to_turn_at(
    row: TurnRow,
    stamp: Option<RuntimeStamp>,
    project: Option<(chrono::DateTime<chrono::Utc>, bool)>,
) -> SupervisorTurn {
    let tool_calls: Vec<ops::SupervisorToolCall> = row
        .11
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let mut status = row.4;
    let mut error = row.8;
    let mut failure_note = row.10 != 0;
    if let Some((now, is_live)) = project {
        if !is_live && status == "running" {
            let projected = effective_turn_status(&status, &row.9, row.12, now);
            if projected != "running" {
                status = projected.to_owned();
                if error.is_none() {
                    error = Some(STALE_TURN_ERROR.to_owned());
                }
                failure_note = true;
            }
        }
    }
    SupervisorTurn {
        turn_id: row.0,
        thread_id: row.1,
        role: row.2,
        content: row.3,
        status,
        stamp_id: row.5,
        stamp,
        recalled_memory_ids: serde_json::from_str(&row.6).unwrap_or_default(),
        duration_ms: row.7.map(|v| v.max(0) as u64),
        error,
        created_at: row.9,
        request_id: None,
        tool_calls,
        failure_note,
    }
}

fn row_to_turn(row: TurnRow, stamp: Option<RuntimeStamp>) -> SupervisorTurn {
    row_to_turn_at(row, stamp, None)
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
                harness::core_harness(pool).await?.id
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
    let row: Option<ThreadRow> = sqlx::query_as(&format!(
        "SELECT t.thread_id, t.parent_thread_id, t.title, t.project_binding, t.workspace_path,
                t.host_id, t.harness_id, t.model_override, t.permission_mode, t.status,
                t.created_at, t.updated_at,
                (SELECT COUNT(*) FROM supervisor_chat_threads c WHERE c.parent_thread_id = t.thread_id),
                t.core_harness, t.effort_override, {owner}
           FROM supervisor_chat_threads t
          WHERE t.thread_id = ?",
        owner = crate::supervisor::history_continue::owner_thread_sql("t"),
    ))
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

    let rows: Vec<ThreadRow> = sqlx::query_as(&format!(
        "SELECT t.thread_id, t.parent_thread_id, t.title, t.project_binding, t.workspace_path,
                t.host_id, t.harness_id, t.model_override, t.permission_mode, t.status,
                t.created_at, t.updated_at,
                (SELECT COUNT(*) FROM supervisor_chat_threads c WHERE c.parent_thread_id = t.thread_id),
                t.core_harness, t.effort_override, {owner}
           FROM supervisor_chat_threads t
          WHERE (? IS NULL OR t.project_binding = ?)
            AND (? IS NULL OR t.parent_thread_id = ?)
            AND (? = 0 OR t.parent_thread_id IS NULL)
          ORDER BY t.updated_at DESC
          LIMIT ?",
        owner = crate::supervisor::history_continue::owner_thread_sql("t"),
    ))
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
                recalled_memory_ids_json, duration_ms, error, created_at,
                failure_note, tool_calls_json, timeout_secs
           FROM supervisor_chat_turns
          WHERE thread_id = ?
          ORDER BY created_at ASC, rowid ASC",
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await?;

    let sent: Vec<(String, String)> = sqlx::query_as(
        "SELECT turn_id, request_id FROM supervisor_chat_turns
          WHERE thread_id = ? AND request_id IS NOT NULL",
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await?;
    let mut sent: std::collections::HashMap<String, String> = sent.into_iter().collect();
    let live_ids: std::collections::HashSet<String> = in_flight_request_ids().into_iter().collect();
    let now = chrono::Utc::now();

    let turns: Vec<SupervisorTurn> = turn_rows
        .into_iter()
        .map(|row| {
            let stamp = row.5.as_deref().and_then(|sid| stamp_map.get(sid)).cloned();
            let request_id = sent.remove(&row.0);
            let is_live = request_id
                .as_deref()
                .is_some_and(|rid| live_ids.contains(rid));
            let mut turn = row_to_turn_at(row, stamp, Some((now, is_live)));
            turn.request_id = request_id;
            turn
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

/// Maximum number of sanitized prior turns injected into stateless/switched/post-cancel turns.
pub const MAX_PRIOR_HISTORY_TURNS: usize = 24;

/// One persisted prior turn loaded for conversation history reconstruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorTurnRow {
    pub role: String,
    pub content: String,
    pub status: String,
    pub failure_note: bool,
    pub harness_id: Option<String>,
}

/// One sanitized `(role, content)` message ready to inject as prior conversation history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizedTurn {
    pub role: String,
    pub content: String,
}

/// Pure prior-turn sanitizer:
/// 1. Drops rows marked `failure_note = true`, running rows, and empty failed/cancelled rows.
/// 2. Slices to the last `max_turns` rows.
/// 3. Drops leading non-`user` rows so history starts on a `user` boundary.
/// 4. Coalesces adjacent `user` turns with `"\n\n"`.
pub fn sanitize_turn_history(rows: &[PriorTurnRow], max_turns: usize) -> Vec<SanitizedTurn> {
    if max_turns == 0 {
        return Vec::new();
    }
    let filtered: Vec<SanitizedTurn> = rows
        .iter()
        .filter(|row| {
            if row.failure_note || row.status == "running" || row.status == "error" {
                return false;
            }
            let trimmed = row.content.trim();
            if trimmed.is_empty() {
                return false;
            }
            matches!(row.role.as_str(), "user" | "assistant")
        })
        .map(|row| SanitizedTurn {
            role: row.role.clone(),
            content: row.content.trim().to_owned(),
        })
        .collect();

    let start = filtered.len().saturating_sub(max_turns);
    let slice = &filtered[start..];
    let Some(first_user) = slice.iter().position(|turn| turn.role == "user") else {
        return Vec::new();
    };
    let mut out: Vec<SanitizedTurn> = Vec::with_capacity(slice.len() - first_user);
    for turn in &slice[first_user..] {
        if turn.role == "user" {
            if let Some(prev) = out.last_mut().filter(|prev| prev.role == "user") {
                prev.content.push_str("\n\n");
                prev.content.push_str(&turn.content);
                continue;
            }
        }
        out.push(turn.clone());
    }
    out
}

async fn load_prior_turns(
    pool: &SqlitePool,
    thread_id: &str,
    exclude_turn_id: &str,
) -> std::result::Result<Vec<PriorTurnRow>, RequestFailure> {
    type PriorRow = (String, String, String, i64, Option<String>);
    let rows: Vec<PriorRow> = sqlx::query_as(
        "SELECT t.role, t.content, t.status, t.failure_note,
                COALESCE(s.harness_id, t.harness_id)
           FROM supervisor_chat_turns t
           LEFT JOIN supervisor_runtime_stamps s ON s.stamp_id = t.stamp_id
          WHERE t.thread_id = ?
            AND t.turn_id != ?
          ORDER BY t.created_at ASC, t.rowid ASC",
    )
    .bind(thread_id)
    .bind(exclude_turn_id)
    .fetch_all(pool)
    .await
    .map_err(storage_failure)?;

    Ok(rows
        .into_iter()
        .map(
            |(role, content, status, failure_note, harness_id)| PriorTurnRow {
                role,
                content,
                status,
                failure_note: failure_note != 0,
                harness_id,
            },
        )
        .collect())
}

const HISTORY_OPEN: &str = "[PRIOR_CONVERSATION_HISTORY]\n";
const HISTORY_CLOSE: &str = "[/PRIOR_CONVERSATION_HISTORY]";

fn format_turn_context(
    memories: &[SyncedMemory],
    prior_history: &[SanitizedTurn],
    extra: Option<&str>,
) -> Option<String> {
    let mut sections = Vec::new();
    if !memories.is_empty() {
        let mut buf = String::from("[SUPERVISOR_MEMORY_CONTEXT]\n");
        for mem in memories {
            buf.push_str(&format!("- ({}) {}\n", mem.scope.as_str(), mem.content));
        }
        buf.push_str("[/SUPERVISOR_MEMORY_CONTEXT]");
        sections.push(buf);
    }
    if !prior_history.is_empty() {
        let mut buf = String::from(HISTORY_OPEN);
        for turn in prior_history {
            buf.push_str(&format!("{}: {}\n", turn.role, turn.content));
        }
        buf.push_str(HISTORY_CLOSE);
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

/// A turn's context ([`format_turn_context`]) cut to `max_bytes` for a harness that takes its
/// prompt as an argument: the oldest prior turns go first, then what does not fit at the end.
pub fn bounded_turn_context(context: &str, max_bytes: usize) -> String {
    let mut out = context.to_owned();
    let excess = out.len().saturating_sub(max_bytes);
    if excess == 0 {
        return out;
    }
    if let Some(open) = out.find(HISTORY_OPEN) {
        let start = open + HISTORY_OPEN.len();
        let end = out
            .rfind(HISTORY_CLOSE)
            .filter(|end| *end >= start)
            .unwrap_or(out.len());
        let mut cut = (start + excess).min(end);
        while !out.is_char_boundary(cut) {
            cut += 1;
        }
        // From the next whole turn on; the newest turn alone may be too long, and keeps its tail.
        let next_turn = (cut..end).find(|&at| {
            out.as_bytes()[at - 1] == b'\n'
                && (out[at..].starts_with("user: ") || out[at..].starts_with("assistant: "))
        });
        out.drain(start..next_turn.unwrap_or(cut));
    }
    let mut len = max_bytes.min(out.len());
    while !out.is_char_boundary(len) {
        len -= 1;
    }
    out.truncate(len);
    out
}

/// Sends a user prompt into a supervisor chat thread, on the lease holder only:
/// 1. Refuses with SUPERVISOR_STANDBY before any write when this hub is not the holder.
/// 2. Claims the turn's `requestId` (a server-generated one when the caller named none): a repeat
///    is answered from the stored turn (`replayed: true`), or TURN_IN_PROGRESS while it runs.
/// 3. Persists the user turn as `running`, appends a synced session event, recalls memories.
/// 4. Re-checks the lease, runs the harness, then stores the assistant turn and marks the user
///    turn `completed`, `cancelled`, or `error`. A turn is never run twice.
///
/// `RuntimeStamp.hostId` and every session event's `originHostId` are the installed machine id
/// ([`ops::installed_machine_id`]); `SendTurnInput.host_id` does not decide them.
/// `origin_machine_id` is the machine the send came from.
pub async fn send_turn(
    pool: &SqlitePool,
    memory: &MemoryStore,
    thread_id: &str,
    input: SendTurnInput,
    origin_machine_id: &str,
) -> std::result::Result<SendTurnResult, RequestFailure> {
    send_turn_for_caller(pool, memory, thread_id, input, origin_machine_id, false).await
}

/// Internal entry point used by [`ops::run_op`] so [`ops::ChatCaller::Webhook`] enforces
/// `PermissionMode::Supervised`, sets `tainted = true`, and is the sole caller permitted to use
/// the reserved `"webhook:"` `requestId` prefix.
pub(super) async fn send_turn_for_caller(
    pool: &SqlitePool,
    memory: &MemoryStore,
    thread_id: &str,
    mut input: SendTurnInput,
    origin_machine_id: &str,
    is_webhook: bool,
) -> std::result::Result<SendTurnResult, RequestFailure> {
    ops::require_holder()?;
    let request_id = input
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("req-{}", uuid::Uuid::new_v4()));
    if !is_webhook && request_id.starts_with("webhook:") {
        return Err(RequestFailure::new(
            "INVALID_REQUEST",
            "requestId prefix 'webhook:' is reserved for inbound webhooks",
        ));
    }
    if is_webhook {
        input.permission_override = Some(PermissionMode::Supervised);
    }
    let prompt = input.prompt.trim().to_owned();
    if prompt.is_empty() {
        return Err(RequestFailure::new(
            "INVALID_REQUEST",
            "prompt must not be empty",
        ));
    }
    input.effort_override = checked_effort(input.effort_override.as_deref())?;
    input.core_harness = checked_core_harness(input.core_harness.as_deref())?;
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

    let effective_harness_id = input
        .harness_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&thread.harness_id)
        .to_owned();
    let timeout = input
        .timeout_secs
        .map(|s| Duration::from_secs(s.clamp(1, 600)))
        .unwrap_or(DEFAULT_TURN_TIMEOUT);
    let timeout_secs = timeout.as_secs() as i64;

    let in_flight = InFlight::enter(&request_id);
    let user_turn = match claim_request(
        pool,
        &thread,
        &request_id,
        &prompt,
        origin_machine_id,
        &effective_harness_id,
        timeout_secs,
    )
    .await?
    {
        Claim::Inserted(turn) => *turn,
        Claim::Existing(row) => return replay(pool, thread_id, &request_id, *row).await,
    };
    let pick = CorePick::of(&input, &thread);
    if input.core_harness.is_some() {
        if let Err(error) = pick.keep(pool, thread_id).await {
            tracing::warn!(%error, "the chat's harness and model were not kept");
        }
    }
    // The owner's direct commands are answered here, with no harness. A webhook's text and a
    // delegated child thread's text are not the owner's words.
    if !is_webhook && thread.parent_thread_id.is_none() {
        let held = owner_commands::hold_questions(&prompt);
        if let Some(reply) = owner_commands::handle(pool, &prompt).await {
            let reply = keep_question(pool, &thread.thread_id, &request_id, &prompt, reply).await;
            return settle_command(pool, user_turn, &request_id, reply, held).await;
        }
    }
    // Held until the turn is settled: "stop everything" waits for it before it answers.
    let registration = turns::begin(&format!("chat:{thread_id}:{request_id}"), thread_id);
    // The claimed turn runs in its own task, so a caller that goes away (a dropped HTTP
    // connection, a cancelled IPC call) detaches from it instead of stranding it `running`.
    let pool = pool.clone();
    let memory = memory.clone();
    let origin_machine_id = origin_machine_id.to_owned();
    let settle_pool = pool.clone();
    let settle_turn_id = user_turn.turn_id.clone();
    let settle_thread_id = thread.thread_id.clone();
    let settle_parent_thread_id = thread.parent_thread_id.clone();
    let settle_request_id = request_id.clone();
    let turn = ops::scope_machine_id(ops::installed_machine_id(), async move {
        let _in_flight = in_flight;
        let user_turn_id = user_turn.turn_id.clone();
        let mut stop = registration.stop();
        let run = run_claimed_turn(
            &pool,
            &memory,
            &thread,
            &request_id,
            user_turn,
            ClaimedSend {
                input,
                pick,
                images,
                effective_harness_id,
                timeout,
                tainted: is_webhook,
            },
            &origin_machine_id,
        );
        tokio::pin!(run);
        let ended = tokio::select! {
            biased;
            outcome = &mut run => Some(outcome),
            Ok(_) = stop.wait_for(|stop| *stop) => None,
        };
        let outcome = match ended {
            Some(outcome) => outcome,
            None => {
                cancel::cancel_turn(&thread.thread_id, &request_id);
                run.await
            }
        };
        if let Err(failure) = &outcome {
            if let Err(error) = mark_turn_error(&pool, &user_turn_id, &failure.message).await {
                tracing::warn!(
                    turn_id = %user_turn_id,
                    %error,
                    "a failed supervisor chat turn could not be marked error"
                );
            }
            cancel::stream_replay_store().finish_after_persist(
                &thread.thread_id,
                Some(ops::ChatEvent::TurnError {
                    thread_id: thread.thread_id.clone(),
                    parent_thread_id: thread.parent_thread_id.clone(),
                    turn_id: Some(user_turn_id.clone()),
                    request_id: Some(request_id.clone()),
                    error: failure.message.clone(),
                    created_at: now_rfc3339(),
                }),
            );
        }
        // The replies to a stop and a "resume" may be newer than the question this turn gave back.
        Box::pin(crate::supervisor::obligations::show_reopened(&pool)).await;
        drop(registration);
        outcome
    });
    let run = crate::running_bot::spawn(crate::holder::carry_scope(turn));
    crate::running_bot::spawn(settle_turn_task(
        settle_pool,
        settle_turn_id,
        settle_thread_id,
        settle_parent_thread_id,
        settle_request_id,
        run,
    ))
    .await
    .unwrap_or_else(|join| {
        Err(RequestFailure::new(
            "INTERNAL",
            format!("the supervisor chat turn stopped before it settled: {join}"),
        ))
    })
}

/// `reply` to the owner command `prompt`, with the question a stop would hide
/// ([`owner_commands::with_question`]).
async fn keep_question(
    pool: &SqlitePool,
    thread_id: &str,
    request_id: &str,
    prompt: &str,
    reply: String,
) -> String {
    let Some(owner) = crate::chat::owner_turn::owner_principal(pool).await else {
        return reply;
    };
    let channel = OwnerChannel {
        channel_key: format!("chat:{thread_id}").into(),
        adapter: ChannelProvider::DESKTOP,
        owner_authored: true,
    };
    let actor = channel.actor(&owner, request_id, prompt);
    let conversation = questions::Conversation::channel(channel.adapter, thread_id);
    owner_commands::with_question(pool, &actor, &conversation, None, reply).await
}

/// Stores the hub's own answer to an owner command as the turn's reply. `held` keeps the questions
/// the command gave back for it until then.
async fn settle_command(
    pool: &SqlitePool,
    mut user_turn: SupervisorTurn,
    request_id: &str,
    reply: String,
    held: Option<turns::CommandReply>,
) -> std::result::Result<SendTurnResult, RequestFailure> {
    let assistant = SupervisorTurn {
        turn_id: format!("turn-{}", uuid::Uuid::new_v4()),
        role: "assistant".to_owned(),
        content: reply,
        status: TurnStatus::Completed.as_str().to_owned(),
        created_at: now_rfc3339(),
        ..user_turn.clone()
    };
    let mut tx = pool.begin_write().await.map_err(storage_failure)?;
    sqlx::query(
        "INSERT INTO supervisor_chat_turns
            (turn_id, thread_id, role, content, status, recalled_memory_ids_json, created_at,
             request_id)
         VALUES (?, ?, 'assistant', ?, 'completed', '[]', ?, ?)",
    )
    .bind(&assistant.turn_id)
    .bind(&assistant.thread_id)
    .bind(&assistant.content)
    .bind(&assistant.created_at)
    .bind(request_id)
    .execute(&mut *tx)
    .await
    .map_err(storage_failure)?;
    sqlx::query("UPDATE supervisor_chat_turns SET status = 'completed' WHERE turn_id = ?")
        .bind(&user_turn.turn_id)
        .execute(&mut *tx)
        .await
        .map_err(storage_failure)?;
    tx.commit().await.map_err(storage_failure)?;
    drop(held);
    // A stopped turn may have given a question back while this was on its way.
    Box::pin(crate::supervisor::obligations::show_reopened(pool)).await;
    user_turn.status = TurnStatus::Completed.as_str().to_owned();
    Ok(SendTurnResult {
        thread_id: assistant.thread_id.clone(),
        request_id: request_id.to_owned(),
        status: TurnStatus::Completed,
        replayed: false,
        user_turn,
        assistant_turn: Some(assistant),
        stamp: None,
        error: None,
        recalled_memories: Vec::new(),
        session_event_id: None,
    })
}

/// Awaits the task running the claimed turn `turn_id`, itself in a detached task so a caller that
/// goes away does not skip it. A panic unwinds past the turn's own error path and its `InFlight`
/// entry (dropped by the unwind), so the turn would stay `running` until the next generation's
/// sweep: it is settled as failed here.
async fn settle_turn_task(
    pool: SqlitePool,
    turn_id: String,
    thread_id: String,
    parent_thread_id: Option<String>,
    request_id: String,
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
            cancel::stream_replay_store().finish_after_persist(
                &thread_id,
                Some(ops::ChatEvent::TurnError {
                    thread_id: thread_id.clone(),
                    parent_thread_id,
                    turn_id: Some(turn_id),
                    request_id: Some(request_id),
                    error: message.clone(),
                    created_at: now_rfc3339(),
                }),
            );
            Err(RequestFailure::new("INTERNAL", message))
        }
    }
}

/// Per-bot barrier tracking in-flight supervisor chat turns so generation teardown can await
/// graceful cancellation and SQLite commit before aborting event forwarders or closing SQLite.
#[derive(Default)]
struct ChatTurnDrain {
    active: AtomicUsize,
    zero: Notify,
}

impl ChatTurnDrain {
    fn enter(&self) {
        self.active.fetch_add(1, Ordering::SeqCst);
    }

    fn leave(&self) {
        let prev = self.active.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            self.zero.notify_waiters();
        }
    }

    fn count(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    async fn wait_until_empty(&self, timeout: Duration) -> bool {
        if self.count() == 0 {
            return true;
        }
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.zero.notified();
                if self.count() == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }
}

static CHAT_TURN_DRAIN: crate::running_bot::BotSlot<Arc<ChatTurnDrain>> =
    crate::running_bot::BotSlot::new();

fn current_drain() -> Arc<ChatTurnDrain> {
    CHAT_TURN_DRAIN.with(|drain| Arc::clone(drain))
}

/// Waits up to `timeout` for every in-flight supervisor chat turn of the active bot to finish
/// settling and persisting. Returns `true` when all turns drained, `false` on timeout.
pub async fn drain_in_flight_turns(timeout: Duration) -> bool {
    current_drain().wait_until_empty(timeout).await
}

/// `requestId`s whose turn a task of this process claimed and has not settled yet. A generation
/// opening in the same process leaves these turns alone ([`ops::fail_interrupted_turns`]).
static IN_FLIGHT: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

/// Marks one `requestId` in flight until dropped. Entered before the claim's write transaction,
/// so a sweep that holds the write lock sees every claimed turn that is still being run.
struct InFlight {
    request_id: String,
    drain: Arc<ChatTurnDrain>,
}

impl InFlight {
    fn enter(request_id: &str) -> Self {
        let drain = current_drain();
        drain.enter();
        *in_flight_ids().entry(request_id.to_owned()).or_default() += 1;
        Self {
            request_id: request_id.to_owned(),
            drain,
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut ids = in_flight_ids();
        if let Some(count) = ids.get_mut(&self.request_id) {
            *count -= 1;
            if *count == 0 {
                ids.remove(&self.request_id);
            }
        }
        drop(ids);
        self.drain.leave();
    }
}

fn in_flight_ids() -> std::sync::MutexGuard<'static, BTreeMap<String, usize>> {
    IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner())
}

/// The `requestId`s a live task of this process is running now.
pub fn in_flight_request_ids() -> Vec<String> {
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
    harness_id: &str,
    timeout_secs: i64,
) -> std::result::Result<Claim, RequestFailure> {
    let mut tx = pool.begin_write().await.map_err(storage_failure)?;
    let existing: Option<TurnRow> = sqlx::query_as(
        "SELECT turn_id, thread_id, role, content, status, stamp_id,
                recalled_memory_ids_json, duration_ms, error, created_at,
                failure_note, tool_calls_json, timeout_secs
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
             duration_ms, error, created_at, request_id, origin_machine_id,
             harness_id, timeout_secs)
         VALUES (?, ?, 'user', ?, 'running', NULL, '[]', NULL, NULL, ?, ?, ?, ?, ?)",
    )
    .bind(&turn_id)
    .bind(&thread.thread_id)
    .bind(prompt)
    .bind(&created_at)
    .bind(request_id)
    .bind(origin_machine_id)
    .bind(harness_id)
    .bind(timeout_secs)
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
        tool_calls: Vec::new(),
        failure_note: false,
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
        "cancelled" => TurnStatus::Cancelled,
        _ => {
            return Err(RequestFailure::new(
                ops::TURN_IN_PROGRESS,
                format!("requestId {request_id} is still running"),
            ))
        }
    };
    let assistant_row: Option<TurnRow> = sqlx::query_as(
        "SELECT turn_id, thread_id, role, content, status, stamp_id,
                recalled_memory_ids_json, duration_ms, error, created_at,
                failure_note, tool_calls_json, timeout_secs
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

/// A claimed send: its input, decoded images, and hoisted execution parameters.
struct ClaimedSend {
    input: SendTurnInput,
    pick: CorePick,
    images: Vec<TurnImage>,
    effective_harness_id: String,
    timeout: Duration,
    tainted: bool,
}

/// Everything after the claim: session event, memory recall, history sanitization, the lease
/// re-check, streaming harness execution with cooperative cancellation, and persisted outcome.
async fn run_claimed_turn(
    pool: &SqlitePool,
    memory: &MemoryStore,
    thread: &SupervisorThread,
    request_id: &str,
    user_turn: SupervisorTurn,
    send: ClaimedSend,
    origin_machine_id: &str,
) -> std::result::Result<SendTurnResult, RequestFailure> {
    let ClaimedSend {
        input,
        pick,
        images,
        effective_harness_id,
        timeout,
        tainted,
    } = send;
    let thread_id = thread.thread_id.as_str();
    let running = cancel::RunningTurn::enter(thread_id, request_id);
    let assistant_turn_id = format!("turn-{}", uuid::Uuid::new_v4());
    cancel::stream_replay_store().begin_setting_up(thread_id, request_id, &assistant_turn_id);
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

    let effective_permission = input.permission_override.unwrap_or(thread.permission_mode);
    let timeout_secs = timeout.as_secs() as i64;

    let prior_rows = load_prior_turns(pool, thread_id, &user_turn.turn_id).await?;
    let prior_history = if prior_rows.is_empty() {
        Vec::new()
    } else {
        let profile = harness::get_harness(pool, &effective_harness_id)
            .await
            .map_err(hub_failure)?;
        // The supervisor's own session already holds the conversation.
        let retained_mhc = profile.as_ref().is_some_and(|p| p.kind.is_core());
        let harness_switched = prior_rows
            .iter()
            .rev()
            .find(|row| row.role == "assistant" && row.harness_id.is_some())
            .and_then(|row| row.harness_id.as_deref())
            .is_some_and(|prev_hid| prev_hid != effective_harness_id);
        let prev_cancelled = prior_rows
            .last()
            .is_some_and(|row| row.status == "cancelled");
        if !retained_mhc || harness_switched || prev_cancelled {
            sanitize_turn_history(&prior_rows, MAX_PRIOR_HISTORY_TURNS)
        } else {
            Vec::new()
        }
    };
    let system_context = format_turn_context(
        &recalled_memories,
        &prior_history,
        input.system_context.as_deref(),
    );

    if let Err(standby) = ops::require_holder() {
        finish_with_error(
            pool,
            thread,
            request_id,
            user_turn,
            LEASE_LOST_BEFORE_EXECUTION,
            Some(&assistant_turn_id),
        )
        .await?;
        return Err(standby);
    }

    let cancel_handle = running.handle();
    if !cancel_handle.is_cancelled() {
        cancel::emit_activity_changed(
            thread_id,
            &assistant_turn_id,
            ops::ActivityState::Thinking,
            None,
        );
    }

    let next_seq = Arc::new(AtomicU64::new(1));
    let on_event: Arc<dyn Fn(harness::HarnessStreamEvent) + Send + Sync> = {
        let tid = thread_id.to_owned();
        let aid = assistant_turn_id.clone();
        let rid = request_id.to_owned();
        let seq_counter = Arc::clone(&next_seq);
        Arc::new(move |ev| match ev {
            harness::HarnessStreamEvent::TextDelta(delta) => {
                if !delta.is_empty() {
                    let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                    cancel::emit_turn_delta(&tid, &aid, &rid, delta, seq);
                }
            }
            harness::HarnessStreamEvent::Activity { state, label } => {
                cancel::emit_activity_changed(&tid, &aid, state, label);
            }
            harness::HarnessStreamEvent::ToolStart {
                call_id,
                name,
                summary,
            } => {
                let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                cancel::emit_activity_changed(
                    &tid,
                    &aid,
                    ops::ActivityState::RunningTool,
                    Some(name.clone()),
                );
                cancel::emit_tool_call_updated(
                    &tid, &aid, &rid, call_id, name, "running", summary, None, seq,
                );
            }
            harness::HarnessStreamEvent::ToolEnd {
                call_id,
                name,
                ok,
                summary,
            } => {
                let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                let status = if ok { "completed" } else { "error" };
                cancel::emit_tool_call_updated(
                    &tid,
                    &aid,
                    &rid,
                    call_id,
                    name,
                    status,
                    summary,
                    Some(ok),
                    seq,
                );
            }
        })
    };

    let outcome = harness::execute_turn_with_control(
        pool,
        &effective_harness_id,
        HarnessTurnRequest {
            thread_id: thread_id.to_owned(),
            turn_id: assistant_turn_id.clone(),
            request_id: Some(request_id.to_owned()),
            prompt: prompt.clone(),
            system_context,
            core_harness: pick.harness,
            model_override: pick.model,
            effort_override: pick.effort,
            permission_override: Some(effective_permission),
            workspace_path: thread.workspace_path.clone(),
            host_id: machine_id.clone(),
            timeout,
            images,
            tainted,
        },
        cancel_handle,
        crate::supervisor::SupervisorRuntime::current().generation_cancel_rx(),
        on_event,
    )
    .await;

    match outcome {
        Ok(harness::TurnExecutionOutcome::Completed(output)) => {
            // From here the reply is stored: a later stop answers that the turn is finished.
            drop(running);
            let assistant_created_at = now_rfc3339();
            let tool_calls_json = if output.tool_calls.is_empty() {
                None
            } else {
                serde_json::to_string(&output.tool_calls).ok()
            };
            {
                let mut tx = pool.begin_write().await.map_err(storage_failure)?;
                sqlx::query(
                    "INSERT INTO supervisor_chat_turns
                        (turn_id, thread_id, role, content, status, stamp_id,
                         recalled_memory_ids_json, duration_ms, error, created_at,
                         request_id, origin_machine_id, harness_id, failure_note,
                         timeout_secs, tool_calls_json)
                     VALUES (?, ?, 'assistant', ?, 'completed', ?, ?, ?, NULL, ?, ?, ?, ?, 0, ?, ?)",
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
                .bind(&effective_harness_id)
                .bind(timeout_secs)
                .bind(&tool_calls_json)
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
                questions::settle_chat_turn(&mut tx, thread_id, request_id, TurnEnded::Completed)
                    .await
                    .map_err(storage_failure)?;
                sqlx::query(
                    "UPDATE supervisor_chat_threads SET updated_at = ? WHERE thread_id = ?",
                )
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

            // Persist-Before-Clear: emit Idle and clear replay stream phase ONLY after DB commit.
            cancel::emit_activity_changed(
                thread_id,
                &assistant_turn_id,
                ops::ActivityState::Idle,
                None,
            );
            cancel::stream_replay_store().finish_after_persist(
                thread_id,
                Some(ops::ChatEvent::TurnAssistant {
                    thread_id: thread_id.to_owned(),
                    parent_thread_id: thread.parent_thread_id.clone(),
                    turn_id: assistant_turn_id.clone(),
                    request_id: Some(request_id.to_owned()),
                    content: Some(output.reply.clone()),
                    stamp_id: Some(output.stamp.stamp_id.clone()),
                    created_at: assistant_created_at.clone(),
                }),
            );

            let _ = chat_bus().send(ChatStreamEvent {
                event_type: "turn_assistant".to_owned(),
                thread_id: thread_id.to_owned(),
                parent_thread_id: thread.parent_thread_id.clone(),
                turn_id: Some(assistant_turn_id.clone()),
                assistant_turn_id: Some(assistant_turn_id.clone()),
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
                tool_calls: output.tool_calls,
                failure_note: false,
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
        Ok(harness::TurnExecutionOutcome::Cancelled {
            partial_reply,
            tool_calls,
            duration_ms,
        }) => {
            running.handle().mark_cancelled();
            drop(running);
            let assistant_created_at = now_rfc3339();
            let mut non_empty_partial = (!partial_reply.trim().is_empty()).then_some(partial_reply);
            let has_assistant = non_empty_partial.is_some() || !tool_calls.is_empty();
            let tool_calls_json = if tool_calls.is_empty() {
                None
            } else {
                serde_json::to_string(&tool_calls).ok()
            };
            {
                let mut tx = pool.begin_write().await.map_err(storage_failure)?;
                sqlx::query(
                    "UPDATE supervisor_chat_turns
                        SET status = 'cancelled', error = ?, failure_note = 1
                      WHERE turn_id = ? AND status = 'running'",
                )
                .bind(TURN_STOPPED)
                .bind(&user_turn.turn_id)
                .execute(&mut *tx)
                .await
                .map_err(storage_failure)?;
                let partial = non_empty_partial.as_deref().unwrap_or("");
                let unnamed =
                    questions::settle_stopped_chat_turn(&mut tx, thread_id, request_id, partial)
                        .await
                        .map_err(storage_failure)?;
                if let (Some(partial), Some(question)) = (&mut non_empty_partial, unnamed) {
                    partial.push_str("\n\n");
                    partial.push_str(&question);
                }
                if has_assistant {
                    sqlx::query(
                        "INSERT INTO supervisor_chat_turns
                            (turn_id, thread_id, role, content, status, stamp_id,
                             recalled_memory_ids_json, duration_ms, error, created_at,
                             request_id, origin_machine_id, harness_id, failure_note,
                             timeout_secs, tool_calls_json)
                         VALUES (?, ?, 'assistant', ?, 'cancelled', NULL, ?, ?, NULL, ?, ?, ?, ?, 1, ?, ?)",
                    )
                    .bind(&assistant_turn_id)
                    .bind(thread_id)
                    .bind(non_empty_partial.as_deref().unwrap_or(""))
                    .bind(&recalled_ids_json)
                    .bind(duration_ms as i64)
                    .bind(&assistant_created_at)
                    .bind(request_id)
                    .bind(&machine_id)
                    .bind(&effective_harness_id)
                    .bind(timeout_secs)
                    .bind(&tool_calls_json)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_failure)?;
                }
                sqlx::query(
                    "UPDATE supervisor_chat_threads SET updated_at = ? WHERE thread_id = ?",
                )
                .bind(&assistant_created_at)
                .bind(thread_id)
                .execute(&mut *tx)
                .await
                .map_err(storage_failure)?;
                tx.commit().await.map_err(storage_failure)?;
            }

            // Mixed-version safety: older clients clear streamingText & unlock composer when
            // ActivityChanged(Idle) carries a distinct turn_id (`{assistant_turn_id}:cancelled`).
            cancel::emit_activity_changed(
                thread_id,
                format!("{assistant_turn_id}:cancelled"),
                ops::ActivityState::Idle,
                None,
            );
            cancel::stream_replay_store().finish_after_persist(
                thread_id,
                Some(ops::ChatEvent::TurnCancelled {
                    thread_id: thread_id.to_owned(),
                    parent_thread_id: thread.parent_thread_id.clone(),
                    turn_id: Some(user_turn.turn_id.clone()),
                    assistant_turn_id: Some(assistant_turn_id.clone()),
                    request_id: Some(request_id.to_owned()),
                    partial_content: non_empty_partial.clone(),
                    created_at: assistant_created_at.clone(),
                }),
            );
            let _ = chat_bus().send(ChatStreamEvent {
                event_type: "turn_cancelled".to_owned(),
                thread_id: thread_id.to_owned(),
                parent_thread_id: thread.parent_thread_id.clone(),
                turn_id: Some(user_turn.turn_id.clone()),
                assistant_turn_id: Some(assistant_turn_id.clone()),
                role: Some("assistant".to_owned()),
                content: non_empty_partial.clone(),
                stamp_id: None,
                created_at: assistant_created_at.clone(),
                request_id: Some(request_id.to_owned()),
                origin_machine_id: None,
                error: Some(TURN_STOPPED.to_owned()),
            });

            let user_turn = SupervisorTurn {
                status: TurnStatus::Cancelled.as_str().to_owned(),
                error: Some(TURN_STOPPED.to_owned()),
                failure_note: true,
                ..user_turn
            };
            let assistant_turn = has_assistant.then(|| SupervisorTurn {
                turn_id: assistant_turn_id,
                thread_id: thread_id.to_owned(),
                role: "assistant".to_owned(),
                content: non_empty_partial.unwrap_or_default(),
                status: TurnStatus::Cancelled.as_str().to_owned(),
                stamp_id: None,
                stamp: None,
                recalled_memory_ids: recalled_ids,
                duration_ms: Some(duration_ms),
                error: None,
                created_at: assistant_created_at,
                request_id: None,
                tool_calls,
                failure_note: true,
            });

            Ok(SendTurnResult {
                thread_id: thread_id.to_owned(),
                request_id: request_id.to_owned(),
                status: TurnStatus::Cancelled,
                replayed: false,
                user_turn,
                assistant_turn,
                stamp: None,
                error: Some(TURN_STOPPED.to_owned()),
                recalled_memories,
                session_event_id: None,
            })
        }
        Err(error) => {
            drop(running);
            let message = error.to_string();
            let user_turn = finish_with_error(
                pool,
                thread,
                request_id,
                user_turn,
                &message,
                Some(&assistant_turn_id),
            )
            .await?;
            Ok(SendTurnResult {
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
            })
        }
    }
}

/// Stores `error` on a running user turn, announces it, and returns the turn as stored.
async fn finish_with_error(
    pool: &SqlitePool,
    thread: &SupervisorThread,
    request_id: &str,
    user_turn: SupervisorTurn,
    error: &str,
    assistant_turn_id: Option<&str>,
) -> std::result::Result<SupervisorTurn, RequestFailure> {
    mark_turn_error(pool, &user_turn.turn_id, error)
        .await
        .map_err(storage_failure)?;
    let created_at = now_rfc3339();
    if let Some(aid) = assistant_turn_id {
        cancel::emit_activity_changed(&thread.thread_id, aid, ops::ActivityState::Idle, None);
    }
    cancel::stream_replay_store().finish_after_persist(
        &thread.thread_id,
        Some(ops::ChatEvent::TurnError {
            thread_id: thread.thread_id.clone(),
            parent_thread_id: thread.parent_thread_id.clone(),
            turn_id: Some(user_turn.turn_id.clone()),
            request_id: Some(request_id.to_owned()),
            error: error.to_owned(),
            created_at: created_at.clone(),
        }),
    );
    let _ = chat_bus().send(ChatStreamEvent {
        event_type: "turn_error".to_owned(),
        thread_id: thread.thread_id.clone(),
        parent_thread_id: thread.parent_thread_id.clone(),
        turn_id: Some(user_turn.turn_id.clone()),
        assistant_turn_id: assistant_turn_id.map(str::to_owned),
        role: Some("user".to_owned()),
        created_at,
        request_id: Some(request_id.to_owned()),
        error: Some(error.to_owned()),
        ..ChatStreamEvent::default()
    });
    Ok(SupervisorTurn {
        status: TurnStatus::Error.as_str().to_owned(),
        error: Some(error.to_owned()),
        failure_note: true,
        ..user_turn
    })
}

/// Marks a turn that is still `running` as `error` with `failure_note = 1`; a settled turn is
/// left as it is.
async fn mark_turn_error(pool: &SqlitePool, turn_id: &str, error: &str) -> sqlx::Result<()> {
    let mut tx = pool.begin_write().await?;
    let ended: Vec<(String, Option<String>)> = sqlx::query_as(
        "UPDATE supervisor_chat_turns SET status = 'error', error = ?, failure_note = 1
          WHERE turn_id = ? AND status = 'running'
          RETURNING thread_id, request_id",
    )
    .bind(error)
    .bind(turn_id)
    .fetch_all(&mut *tx)
    .await?;
    settle_cut_turns(&mut tx, &ended).await?;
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

    #[cfg(unix)]
    #[tokio::test]
    async fn a_send_over_the_image_limit_stores_no_turn() {
        let pool = test_pool().await;
        let memory = test_memory().await;
        harness::upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("sh-limit".to_owned()),
                name: "Shell".to_owned(),
                kind: HarnessKind::Custom,
                command: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), "cat".to_owned()],
                default_model: None,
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
                harness_id: Some("sh-limit".to_owned()),
                ..CreateThreadInput::default()
            },
        )
        .await
        .expect("create thread");
        let png = attachment("a.png", "image/png", b"PNG");
        let input = SendTurnInput {
            request_id: None,
            prompt: "what is this".to_owned(),
            harness_id: None,
            model_override: None,
            core_harness: None,
            effort_override: None,
            permission_override: None,
            system_context: None,
            host_id: None,
            timeout_secs: Some(10),
            recall_memories: false,
            attachments: vec![png; MAX_TURN_IMAGES + 1],
        };
        let thread_id = thread.thread_id.as_str();
        let refused = send_turn(&pool, &memory, thread_id, input, "mac-studio")
            .await
            .unwrap_err();
        assert_eq!(refused.code, "INVALID_REQUEST");
        let detail = get_thread_detail(&pool, thread_id).await.unwrap().unwrap();
        assert!(detail.turns.is_empty(), "a refused send stores no turn");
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
                core_harness: None,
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
                core_harness: None,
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
                core_harness: None,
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
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            let question = answered_question(&pool, &thread_id, &request_id).await;

            release.open();
            bus_event(&mut bus, "turn_assistant", &request_id).await;
            assert_eq!(user_status(&pool, &request_id).await, "completed");
            // The turn ended without the answer having become work.
            assert_eq!(question_status(&pool, &question).await, "open");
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
            let question = answered_question(&pool, &thread_id, &request_id).await;
            let next = follow_up_question(&pool, &question).await;

            assert!(cancel::cancel_turn(&thread_id, &request_id).cancelled);

            let stopped = tokio::time::timeout(BUS_WAIT, send)
                .await
                .expect("the stop ends the send")
                .unwrap()
                .unwrap();
            assert_eq!(stopped.status, TurnStatus::Cancelled);
            assert_eq!(stopped.error.as_deref(), Some(TURN_STOPPED));
            assert!(stopped.assistant_turn.is_none());
            assert_eq!(user_status(&pool, &request_id).await, "cancelled");
            assert_eq!(question_status(&pool, &question).await, "open");
            assert!(!question_exists(&pool, &next).await, "nobody read it");
            let again = cancel::cancel_turn(&thread_id, &request_id);
            assert!(!again.cancelled);
            assert_eq!(again.status, "cancelled");

            // Replaying the stopped requestId returns TurnStatus::Cancelled without re-running.
            let replayed = as_holder(send_turn(
                &pool,
                &memory,
                &thread_id,
                send_input(&request_id),
                "mach-holder",
            ))
            .await
            .unwrap();
            assert!(replayed.replayed);
            assert_eq!(replayed.status, TurnStatus::Cancelled);
        }

        /// "stop everything" ends the turn under way and answers once it is settled: the answer
        /// shows the question that turn had answered, open again, and the one it asked is gone.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_stop_of_everything_answers_after_the_turn_it_ended_is_settled() {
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
                    let input = send_input(&request_id);
                    let sent = send_turn(&pool, &memory, &thread_id, input, "mach-holder");
                    as_holder(sent).await
                }
            });
            bus_event(&mut bus, "turn_user", &request_id).await;
            let question = answered_question(&pool, &thread_id, &request_id).await;
            let next = follow_up_question(&pool, &question).await;

            let stop = SendTurnInput {
                prompt: "stop everything".to_owned(),
                ..send_input(&format!("req-{}", uuid::Uuid::new_v4()))
            };
            // A pass that shows hidden questions just before the answer leaves them to it.
            let told = as_holder(send_turn(&pool, &memory, &thread_id, stop, "mach-holder"));
            let told = owner_commands::PASS_BEFORE_REPLY.scope((), told);
            let told = told.await.unwrap();

            let shown: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM supervisor_chat_turns
                  WHERE role = 'assistant' AND instr(content, ?) > 0",
            )
            .bind(&question)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(shown, 1, "in the answer alone");
            assert_eq!(user_status(&pool, &request_id).await, "cancelled");
            assert_eq!(question_status(&pool, &question).await, "open");
            assert!(!question_exists(&pool, &next).await, "nobody read it");
            let told = told.assistant_turn.expect("the hub answers").content;
            assert!(told.contains(&question), "{told}");
            let ended = tokio::time::timeout(BUS_WAIT, send).await.unwrap();
            assert_eq!(ended.unwrap().unwrap().status, TurnStatus::Cancelled);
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
            let Claim::Inserted(turn) = claim_request(
                &pool,
                &thread,
                &request_id,
                "hello",
                "mach-holder",
                &thread.harness_id,
                DEFAULT_TURN_TIMEOUT.as_secs() as i64,
            )
            .await
            .unwrap() else {
                panic!("a fresh requestId inserts its turn");
            };
            let run = tokio::spawn(async move {
                let _in_flight = in_flight;
                explode()
            });

            let failure = settle_turn_task(
                pool.clone(),
                turn.turn_id,
                thread.thread_id.clone(),
                thread.parent_thread_id.clone(),
                request_id.clone(),
                run,
            )
            .await
            .expect_err("a panicked turn fails");
            assert_eq!(failure.code, "INTERNAL");
            assert_eq!(user_status(&pool, &request_id).await, "error");
            assert!(!in_flight_request_ids().contains(&request_id));
            assert_eq!(cancel::resume_stream(&thread.thread_id, None).state, "idle");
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

        #[tokio::test]
        async fn hold_latch_streams_cancels_persists_partial_and_resumes_stream() {
            let pool = test_pool().await;
            let memory = test_memory().await;
            let hid = format!("hold-stream-{}", uuid::Uuid::new_v4());
            as_holder(async {
                harness::upsert_harness(
                    &pool,
                    HarnessUpsert {
                        id: Some(hid.clone()),
                        name: "Hold Stream".to_owned(),
                        kind: HarnessKind::Custom,
                        command: "/bin/sh".to_owned(),
                        args: vec!["-c".to_owned(), "cat".to_owned()],
                        default_model: None,
                        byok_provider: None,
                        byok_env_var: None,
                        permission_mode: PermissionMode::Supervised,
                        enabled: true,
                    },
                )
                .await
                .unwrap();
            })
            .await;
            let thread_id = as_holder(create_thread(
                &pool,
                CreateThreadInput {
                    title: Some("Stream Thread".to_owned()),
                    harness_id: Some(hid.clone()),
                    ..CreateThreadInput::default()
                },
            ))
            .await
            .unwrap()
            .thread_id;

            let latch = harness::test_support::HoldLatch::install(
                &hid,
                vec!["hel".to_owned(), "lo ".to_owned(), "world".to_owned()],
            );
            latch.with_tool_call("tc-1", "read_file");

            let request_id = format!("req-hold-{}", uuid::Uuid::new_v4());
            let mut live_rx = cancel::live_bus().subscribe();
            let mut bus_rx = chat_bus().subscribe();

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

            latch.wait_entered().await;
            let mid_snapshot = cancel::resume_stream(&thread_id, None);
            assert_eq!(mid_snapshot.state, "streaming");
            assert!(mid_snapshot.frames.len() >= 4);

            assert!(cancel::cancel_turn(&thread_id, &request_id).cancelled);
            let stopped = tokio::time::timeout(BUS_WAIT, send)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(latch.was_cancelled());
            latch.remove();

            assert_eq!(stopped.status, TurnStatus::Cancelled);
            let assistant = stopped
                .assistant_turn
                .expect("partial content persists an assistant row");
            assert_eq!(assistant.status, "cancelled");
            assert_eq!(assistant.content, "hello world");
            assert!(assistant.failure_note);
            assert_eq!(assistant.tool_calls.len(), 1);
            assert_eq!(assistant.tool_calls[0].call_id, "tc-1");

            // Companion ActivityChanged(Idle) with `{assistant_turn_id}:cancelled` unlocks older clients.
            let expected_idle_id = format!("{}:cancelled", assistant.turn_id);
            let mut saw_idle_unlock = false;
            while let Ok(ev) = live_rx.try_recv() {
                if let ops::ChatEvent::ActivityChanged {
                    thread_id: tid,
                    turn_id,
                    state: ops::ActivityState::Idle,
                    ..
                } = ev
                {
                    if tid == thread_id && turn_id == expected_idle_id {
                        saw_idle_unlock = true;
                    }
                }
            }
            assert!(saw_idle_unlock, "expected companion ActivityChanged(Idle)");

            bus_event(&mut bus_rx, "turn_cancelled", &request_id).await;

            // StreamReplayStore settled to Idle after commit and retains frames for resume.
            let after_done = cancel::resume_stream(&thread_id, Some(1));
            assert_eq!(after_done.state, "idle");
            assert!(after_done
                .frames
                .iter()
                .any(|f| matches!(f.event, ops::ChatEvent::TurnCancelled { .. })));
        }

        /// A harness of its own, for a [`harness::test_support::HoldLatch`].
        async fn held_harness(pool: &SqlitePool) -> String {
            let harness_id = format!("hold-question-{}", uuid::Uuid::new_v4());
            as_holder(harness::upsert_harness(
                pool,
                HarnessUpsert {
                    id: Some(harness_id.clone()),
                    name: "Hold question".to_owned(),
                    kind: HarnessKind::Custom,
                    command: "/bin/sh".to_owned(),
                    args: Vec::new(),
                    default_model: None,
                    byok_provider: None,
                    byok_env_var: None,
                    permission_mode: PermissionMode::Supervised,
                    enabled: true,
                },
            ))
            .await
            .unwrap();
            harness_id
        }

        /// A chat turn stopped after its partial reply showed the host question leaves that
        /// question to the owner; one stopped before, here or by a stop said elsewhere, opens the
        /// project question again, and its words do not hide that question from the next number.
        #[tokio::test]
        async fn a_stopped_turn_keeps_the_question_its_partial_reply_shows() {
            for (shown, elsewhere) in [(true, false), (false, false), (false, true)] {
                let pool = test_pool().await;
                let memory = test_memory().await;
                let thread_id = thread_running(&pool, Vec::new()).await;
                let harness_id = held_harness(&pool).await;
                let words = match shown {
                    true => "Which host?\n1. host-a\n2. host-b",
                    false => "Let me look",
                };
                let deltas = vec![words.to_owned()];
                let latch = harness::test_support::HoldLatch::install(&harness_id, deltas);
                let request_id = format!("req-stop-{}", uuid::Uuid::new_v4());
                let input = SendTurnInput {
                    harness_id: Some(harness_id),
                    ..send_input(&request_id)
                };
                let send = tokio::spawn({
                    let (pool, thread_id) = (pool.clone(), thread_id.clone());
                    async move {
                        let sent = send_turn(&pool, &memory, &thread_id, input, "mach-holder");
                        as_holder(sent).await
                    }
                });
                latch.wait_entered().await;
                let project = answered_question(&pool, &thread_id, &request_id).await;
                let host = follow_up_question(&pool, &project).await;
                for (question, options) in [
                    (
                        &project,
                        r#"[{"id":"p","name":"ferryx"},{"id":"q","name":"other"}]"#,
                    ),
                    (
                        &host,
                        r#"[{"id":"a","name":"host-a"},{"id":"b","name":"host-b"}]"#,
                    ),
                ] {
                    sqlx::query(
                        "UPDATE supervisor_questions SET options_json = ? WHERE question_id = ?",
                    )
                    .bind(options)
                    .bind(question)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                sqlx::query(
                    "INSERT INTO supervisor_chat_turns
                        (turn_id, thread_id, role, content, created_at)
                     VALUES ('turn-asked', ?, 'assistant', ?, '2026-12-16T00:00:30Z')",
                )
                .bind(&thread_id)
                .bind(format!("Which project? {project}"))
                .execute(&pool)
                .await
                .unwrap();

                if elsewhere {
                    let stop = owner_commands::handle(&pool, "stop everything").await;
                    assert!(stop.is_some());
                    assert!(owner_commands::handle(&pool, "resume").await.is_some());
                } else {
                    assert!(cancel::cancel_turn(&thread_id, &request_id).cancelled);
                }
                let stopped = tokio::time::timeout(BUS_WAIT, send).await.unwrap();
                latch.remove();
                assert_eq!(stopped.unwrap().unwrap().status, TurnStatus::Cancelled);
                assert_eq!(question_exists(&pool, &host).await, shown);
                let expected = if shown { "answered" } else { "open" };
                assert_eq!(question_status(&pool, &project).await, expected);

                // The number the owner sends next answers the question he read last: the host's,
                // though the model wrote no id, else the project's.
                let channel = OwnerChannel {
                    channel_key: format!("chat:{thread_id}").into(),
                    adapter: ChannelProvider::DESKTOP,
                    owner_authored: true,
                };
                let actor = channel.actor("desktop:owner", "req-next", "2");
                let conversation = questions::Conversation::channel(channel.adapter, &thread_id);
                let next = questions::bind(&pool, &actor, &conversation, None, true)
                    .await
                    .unwrap();
                let picked = next.map(|bound| (bound.question_id, bound.exact));
                let asked = if shown { host } else { project };
                assert_eq!(picked, Some((asked, true)), "elsewhere: {elsewhere}");
            }
        }

        /// A stopped chat turn that settles only after the replies to the stop and to "resume"
        /// shows the question it gives back below them, once, and the next number answers it.
        #[tokio::test]
        async fn a_chat_turn_settled_after_a_resume_shows_its_question_again() {
            let pool = test_pool().await;
            let memory = test_memory().await;
            let thread_id = thread_running(&pool, Vec::new()).await;
            let harness_id = held_harness(&pool).await;
            let latch = harness::test_support::HoldLatch::install(&harness_id, Vec::new());
            let closing = latch.hold_close();
            let request_id = format!("req-late-{}", uuid::Uuid::new_v4());
            let input = SendTurnInput {
                harness_id: Some(harness_id),
                ..send_input(&request_id)
            };
            let send = tokio::spawn({
                let (pool, memory) = (pool.clone(), memory.clone());
                let thread_id = thread_id.clone();
                async move {
                    let sent = send_turn(&pool, &memory, &thread_id, input, "mach-holder");
                    as_holder(sent).await
                }
            });
            latch.wait_entered().await;
            let project = answered_question(&pool, &thread_id, &request_id).await;
            sqlx::query("UPDATE supervisor_questions SET options_json = ? WHERE question_id = ?")
                .bind(r#"[{"id":"p","name":"ferryx"},{"id":"q","name":"other"}]"#)
                .bind(&project)
                .execute(&pool)
                .await
                .unwrap();
            let shown = async || {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM supervisor_chat_turns
                      WHERE thread_id = ? AND role = 'assistant' AND instr(content, ?) > 0",
                )
                .bind(&thread_id)
                .bind(&project)
                .fetch_one(&pool)
                .await
                .unwrap()
            };

            for text in ["stop everything", "resume"] {
                let input = SendTurnInput {
                    prompt: text.to_owned(),
                    ..send_input(&format!("req-{}", uuid::Uuid::new_v4()))
                };
                let sent = send_turn(&pool, &memory, &thread_id, input, "mach-holder");
                let sent = owner_commands::SETTLE_WITHIN.scope(Duration::ZERO, sent);
                assert!(as_holder(sent).await.unwrap().assistant_turn.is_some());
            }
            assert_eq!(question_status(&pool, &project).await, "answered");
            assert_eq!(shown().await, 0);
            let mut bus = chat_bus().subscribe();
            closing.notify_one();
            let stopped = tokio::time::timeout(BUS_WAIT, send).await.unwrap();
            latch.remove();
            assert_eq!(stopped.unwrap().unwrap().status, TurnStatus::Cancelled);
            assert_eq!(question_status(&pool, &project).await, "open");
            assert_eq!(shown().await, 1);
            // A client that streams another reply tells the post from the end of that reply.
            let post: String = sqlx::query_scalar(
                "SELECT turn_id FROM supervisor_chat_turns
                  WHERE thread_id = ? AND role = 'assistant' AND instr(content, ?) > 0",
            )
            .bind(&thread_id)
            .bind(&project)
            .fetch_one(&pool)
            .await
            .unwrap();
            bus_event(&mut bus, "turn_assistant", &post).await;
            crate::supervisor::obligations::show_reopened(&pool).await;
            assert_eq!(shown().await, 1, "it is shown once");

            let channel = OwnerChannel {
                channel_key: format!("chat:{thread_id}").into(),
                adapter: ChannelProvider::DESKTOP,
                owner_authored: true,
            };
            let actor = channel.actor("desktop:owner", "req-next", "2");
            let conversation = questions::Conversation::channel(channel.adapter, &thread_id);
            let next = questions::bind(&pool, &actor, &conversation, None, true)
                .await
                .unwrap();
            assert_eq!(next.map(|bound| bound.question_id), Some(project));
        }
    }

    #[test]
    fn sanitize_turn_history_filters_slices_starts_on_user_and_coalesces() {
        let row = |role: &str, content: &str, status: &str, failure_note: bool| PriorTurnRow {
            role: role.to_owned(),
            content: content.to_owned(),
            status: status.to_owned(),
            failure_note,
            harness_id: None,
        };
        let rows = vec![
            row("assistant", "orphan leading assistant", "completed", false),
            row("user", "first", "completed", false),
            row("user", "interrupted legacy error", "error", false),
            row("assistant", "failed reply", "error", true),
            row("assistant", "   ", "cancelled", false),
            row("user", "second", "completed", false),
            row("assistant", "answer", "completed", false),
            row("user", "in progress", "running", false),
        ];
        let sanitized = sanitize_turn_history(&rows, 24);
        assert_eq!(
            sanitized,
            vec![
                SanitizedTurn {
                    role: "user".into(),
                    content: "first\n\nsecond".into(),
                },
                SanitizedTurn {
                    role: "assistant".into(),
                    content: "answer".into(),
                },
            ]
        );

        // Slicing to max_turns = 2 drops leading assistant after slice if needed.
        let many: Vec<PriorTurnRow> = (0..30)
            .map(|i| {
                if i % 2 == 0 {
                    row("user", &format!("u{i}"), "completed", false)
                } else {
                    row("assistant", &format!("a{i}"), "completed", false)
                }
            })
            .collect();
        let sliced = sanitize_turn_history(&many, 24);
        assert_eq!(sliced.len(), 24);
        assert_eq!(sliced[0].role, "user");
        assert_eq!(sliced[0].content, "u6");
    }

    #[test]
    fn a_bounded_turn_context_drops_the_oldest_turns_first() {
        let turn = |role: &str, content: &str| SanitizedTurn {
            role: role.to_owned(),
            content: content.to_owned(),
        };
        let old = "가".repeat(100);
        let history = [
            turn("user", &old),
            turn("assistant", "two"),
            turn("user", "three"),
        ];
        let full = format_turn_context(&[], &history, Some("extra")).unwrap();
        assert_eq!(bounded_turn_context(&full, full.len()), full);

        let kept = format_turn_context(&[], &history[1..], Some("extra")).unwrap();
        assert_eq!(bounded_turn_context(&full, full.len() - 1), kept);
        // One turn longer than the limit keeps its end, cut between characters.
        let single = format_turn_context(&[], &history[..1], None).unwrap();
        let cut = bounded_turn_context(&single, single.len() - 100);
        assert!(cut.starts_with(HISTORY_OPEN), "{cut}");
        assert!(cut.ends_with(&format!("가\n{HISTORY_CLOSE}")), "{cut}");
        assert!(cut.len() <= single.len() - 100);
        // Without any history the end is cut.
        assert_eq!(bounded_turn_context("한글", 4), "한");
    }

    #[test]
    fn effective_turn_status_projects_only_past_timeout_plus_grace() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        // 181s elapsed with 600s timeout (budget 660s): still running.
        assert_eq!(
            effective_turn_status("running", "2026-12-25T11:56:59Z", Some(600), now),
            "running"
        );
        // 660s exact elapsed with NULL timeout (budget 660s): still running.
        assert_eq!(
            effective_turn_status("running", "2026-12-25T11:49:00Z", None, now),
            "running"
        );
        // 661s elapsed with NULL timeout (budget 660s): projected error.
        assert_eq!(
            effective_turn_status("running", "2026-12-25T11:48:59Z", None, now),
            "error"
        );
        // Custom 120s timeout (budget 180s): 181s -> projected error.
        assert_eq!(
            effective_turn_status("running", "2026-12-25T11:56:59Z", Some(120), now),
            "error"
        );
        // Terminal states remain untouched.
        assert_eq!(
            effective_turn_status("cancelled", "2020-01-01T00:00:00Z", Some(10), now),
            "cancelled"
        );
        assert_eq!(
            effective_turn_status("completed", "2020-01-01T00:00:00Z", Some(10), now),
            "completed"
        );
    }

    /// A question that the turn `request_id` of `thread_id` marked answered before it was cut off.
    async fn answered_question(pool: &SqlitePool, thread_id: &str, request_id: &str) -> String {
        let owner = "desktop:owner";
        let identity = crate::supervisor::ensure_identity(pool, owner)
            .await
            .unwrap();
        let question_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO supervisor_questions(question_id, supervisor_id, owner_principal, adapter,
                    conversation_id, channel_id, missing, options_json, draft_json, status,
                    created_at, answered_at, answered_by)
             VALUES(?, ?, ?, 'desktop', ?, ?, 'project', '[]', '{}', 'answered',
                    '2026-12-16T00:00:00Z', '2026-12-16T00:01:00Z', ?)",
        )
        .bind(&question_id)
        .bind(&identity.supervisor_id)
        .bind(owner)
        .bind(format!("chat:{thread_id}:earlier-{request_id}"))
        .bind(thread_id)
        .bind(format!("desktop:chat:{thread_id}:{request_id}"))
        .execute(pool)
        .await
        .unwrap();
        question_id
    }

    /// The host question the turn that answered `question_id` asked next.
    async fn follow_up_question(pool: &SqlitePool, question_id: &str) -> String {
        let next = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO supervisor_questions(question_id, supervisor_id, owner_principal, adapter,
                    conversation_id, channel_id, missing, options_json, draft_json, status,
                    created_at)
             SELECT ?1, supervisor_id, owner_principal, adapter, conversation_id, channel_id,
                    'host', '[]', json_object('asked_by', answered_by, 'follows', question_id),
                    'open', answered_at
               FROM supervisor_questions WHERE question_id = ?2",
        )
        .bind(&next)
        .bind(question_id)
        .execute(pool)
        .await
        .unwrap();
        next
    }

    async fn question_exists(pool: &SqlitePool, question_id: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_questions WHERE question_id = ?)",
        )
        .bind(question_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn question_status(pool: &SqlitePool, question_id: &str) -> String {
        sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
            .bind(question_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A chat turn never runs again, so however it ends without its answer having become work,
    /// the question is open again. The question of a turn still in flight stays answered.
    #[tokio::test]
    async fn an_answer_left_without_work_is_open_again_when_its_turn_fails() {
        for ending in ["error", "interrupted", "stale"] {
            let pool = test_pool().await;
            let live = format!("req-live-{ending}");
            let _guard = InFlight::enter(&live);
            let mut questions = Vec::new();
            for request_id in ["req-cut", live.as_str()] {
                sqlx::query(
                    "INSERT INTO supervisor_chat_turns
                        (turn_id, thread_id, role, content, status, created_at, request_id)
                     VALUES (?, 'thr-q', 'user', '1', 'running', '2026-12-16T00:00:00Z', ?)",
                )
                .bind(format!("turn-{request_id}"))
                .bind(request_id)
                .execute(&pool)
                .await
                .unwrap();
                questions.push(answered_question(&pool, "thr-q", request_id).await);
            }
            let next = follow_up_question(&pool, &questions[0]).await;
            match ending {
                "error" => mark_turn_error(&pool, "turn-req-cut", "failed")
                    .await
                    .unwrap(),
                "interrupted" => {
                    assert_eq!(ops::fail_interrupted_turns(&pool).await.unwrap(), 1);
                }
                _ => assert_eq!(reap_stale_turns(&pool).await.unwrap(), 1),
            }
            assert_eq!(question_status(&pool, &questions[0]).await, "open");
            assert!(!question_exists(&pool, &next).await, "{ending}");
            assert_eq!(question_status(&pool, &questions[1]).await, "answered");
        }
    }

    #[tokio::test]
    async fn reap_stale_turns_sweeps_expired_and_spares_live_and_within_budget() {
        let pool = test_pool().await;
        let now = chrono::Utc::now();
        let old = (now - chrono::Duration::seconds(700)).to_rfc3339();
        let recent = (now - chrono::Duration::seconds(200)).to_rfc3339();

        // 1. Stale orphaned turn (700s old, timeout_secs NULL -> budget 660s) -> reaped.
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, created_at, request_id, timeout_secs)
             VALUES ('t-stale', 'thr-r', 'user', 'old', 'running', ?, 'req-stale', NULL)",
        )
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();

        // 2. Active in-flight turn even if old timestamp -> spared by in_flight_request_ids.
        let _guard = InFlight::enter("req-live-guard");
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, created_at, request_id, timeout_secs)
             VALUES ('t-live', 'thr-r', 'user', 'live', 'running', ?, 'req-live-guard', 60)",
        )
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();

        // 3. Turn at 200s with 600s timeout -> spared.
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, created_at, request_id, timeout_secs)
             VALUES ('t-fresh', 'thr-r', 'user', 'fresh', 'running', ?, 'req-fresh', 600)",
        )
        .bind(&recent)
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(reap_stale_turns(&pool).await.unwrap(), 1);
        let statuses: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT turn_id, status, failure_note FROM supervisor_chat_turns ORDER BY turn_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            statuses,
            vec![
                ("t-fresh".into(), "running".into(), 0),
                ("t-live".into(), "running".into(), 0),
                ("t-stale".into(), "error".into(), 1),
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_chat_keeps_the_harness_model_and_effort_it_was_put_on() {
        let pool = test_pool().await;
        let memory = test_memory().await;
        harness::upsert_harness(
            &pool,
            harness::HarnessUpsert {
                id: Some("sh".to_owned()),
                name: "Shell".to_owned(),
                kind: harness::HarnessKind::Custom,
                command: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), "cat >/dev/null; printf ok".to_owned()],
                default_model: Some("own".to_owned()),
                byok_provider: None,
                byok_env_var: None,
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();
        let created = CreateThreadInput {
            harness_id: Some("sh".to_owned()),
            ..CreateThreadInput::default()
        };
        let id = create_thread(&pool, created).await.unwrap().thread_id;
        let input =
            |json: serde_json::Value| serde_json::from_value::<SendTurnInput>(json).unwrap();
        let picked = serde_json::json!({
            "prompt": "a", "coreHarness": "codex", "modelOverride": "m1", "effortOverride": "high",
        });
        let ran_on = |result: SendTurnResult| result.stamp.unwrap().model;
        let first = send_turn(&pool, &memory, &id, input(picked), "mach").await;
        assert_eq!(ran_on(first.unwrap()).as_deref(), Some("m1"));
        let kept = get_thread(&pool, &id).await.unwrap().unwrap();
        assert_eq!(kept.core_harness.as_deref(), Some("codex"));
        assert_eq!(kept.model_override.as_deref(), Some("m1"));
        assert_eq!(kept.effort_override.as_deref(), Some("high"));

        // A send that names nothing runs on the kept choice; a new harness never takes its model.
        let bare = input(serde_json::json!({"prompt": "b"}));
        let second = send_turn(&pool, &memory, &id, bare, "mach").await;
        assert_eq!(ran_on(second.unwrap()).as_deref(), Some("m1"));
        let other = input(serde_json::json!({"prompt": "c", "coreHarness": "claude"}));
        let third = send_turn(&pool, &memory, &id, other, "mach").await;
        assert_eq!(ran_on(third.unwrap()).as_deref(), Some("own"));
        let kept = get_thread(&pool, &id).await.unwrap().unwrap();
        assert_eq!(kept.core_harness.as_deref(), Some("claude"));
        assert!(kept.model_override.is_none() && kept.effort_override.is_none());

        let bad = input(serde_json::json!({"prompt": "d", "coreHarness": "../x"}));
        let refused = send_turn(&pool, &memory, &id, bad, "mach").await;
        assert_eq!(refused.unwrap_err().code, "INVALID_REQUEST");
    }

    #[tokio::test]
    async fn non_webhook_caller_cannot_use_webhook_request_id_prefix() {
        let pool = test_pool().await;
        let memory = test_memory().await;
        let err = send_turn(
            &pool,
            &memory,
            "thr-any",
            SendTurnInput {
                request_id: Some("webhook:spoofed:1".into()),
                prompt: "hi".into(),
                harness_id: None,
                model_override: None,
                core_harness: None,
                effort_override: None,
                permission_override: None,
                system_context: None,
                host_id: None,
                timeout_secs: None,
                recall_memories: false,
                attachments: vec![],
            },
            "mach-holder",
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "INVALID_REQUEST");
        assert!(err.message.contains("webhook:"));
    }

    #[tokio::test]
    async fn chat_turn_drain_waits_for_in_flight_guards() {
        let drain = Arc::new(ChatTurnDrain::default());
        assert!(drain.wait_until_empty(Duration::from_millis(20)).await);

        drain.enter();
        assert!(!drain.wait_until_empty(Duration::from_millis(30)).await);

        let waiter = tokio::spawn({
            let drain = Arc::clone(&drain);
            async move { drain.wait_until_empty(Duration::from_secs(5)).await }
        });
        tokio::task::yield_now().await;
        drain.leave();
        assert!(waiter.await.unwrap());
    }
}
