//! Transport-agnostic Supervisor Chat Interface backed by G1 BYO harnesses + RuntimeStamp and
//! G2 multi-machine scoped memory + append-only synced session events.

pub mod cancel;
pub mod ops;

pub use cancel::CancelTurnResult;
pub use ops::CHAT_ATTACHMENTS_NOT_QUEUEABLE;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::harness::{self, PermissionMode, RuntimeStamp};
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::questions::{self, TurnEnded};
use crate::supervisor::request::RequestFailure;
use ops::hub_failure;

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

/// Grace period added on top of a turn's `timeout_secs` before a `running` turn is projected as
/// stale.
pub const STALE_TURN_GRACE_SECS: i64 = 60;
/// Default timeout budget when a legacy `running` row has `timeout_secs IS NULL`.
pub const STALE_TURN_DEFAULT_TIMEOUT_SECS: i64 = 600;
/// Error shown for a stale `running` turn projected as failed.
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
    project: Option<chrono::DateTime<chrono::Utc>>,
) -> SupervisorTurn {
    let tool_calls: Vec<ops::SupervisorToolCall> = row
        .11
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let mut status = row.4;
    let mut error = row.8;
    let mut failure_note = row.10 != 0;
    if let Some(now) = project {
        if status == "running" {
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
    // No chat turn runs here any more: a turn still `running` was left by an earlier build and is
    // shown as failed once its time is up.
    let now = chrono::Utc::now();

    let turns: Vec<SupervisorTurn> = turn_rows
        .into_iter()
        .map(|row| {
            let stamp = row.5.as_deref().and_then(|sid| stamp_map.get(sid)).cloned();
            let request_id = sent.remove(&row.0);
            let mut turn = row_to_turn_at(row, stamp, Some(now));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage;

    async fn test_pool() -> SqlitePool {
        storage::memory().await.expect("open in-memory db")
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

    /// A chat turn never runs again, so when a generation opens and finds one an earlier build
    /// left running, the question it answered without that answer becoming work is open again.
    #[tokio::test]
    async fn an_answer_left_without_work_is_open_again_when_its_turn_is_interrupted() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, created_at, request_id)
             VALUES ('turn-req-cut', 'thr-q', 'user', '1', 'running', '2026-12-16T00:00:00Z',
                     'req-cut')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let question = answered_question(&pool, "thr-q", "req-cut").await;
        let next = follow_up_question(&pool, &question).await;
        assert_eq!(ops::fail_interrupted_turns(&pool).await.unwrap(), 1);
        assert_eq!(question_status(&pool, &question).await, "open");
        assert!(!question_exists(&pool, &next).await);
    }
}
