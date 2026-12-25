//! Multi-machine scoped memory (SQLite FTS5) and append-only session event sync.
//!
//! Memories live in a [`MemoryStore`]: every machine's own SQLite file with its own migration
//! set (`memory_migrations/`), outside `hub.sqlite` and the checkpoint. Session events stay on
//! the hub pool.
//!
//! Design invariants:
//! - Scopes: `all_projects`, `project` (keyed by shared `project_binding`), and `thread`.
//! - Secret exclusion: text matching [`looks_like_secret`] is rejected before persistence, and
//!   every row an exchange pushes or pulls is checked again, tombstones included.
//! - `revision` is a store's own change sequence: every local write or applied merge takes the
//!   next one, and the exchange cursors count it. It is never compared across machines.
//! - Convergence: a row's version is ranked by [`exchange::VersionKey`], and a merge keeps the
//!   greater version, so the stores reach the same rows whatever order rounds run in (the merge
//!   is a max, hence commutative, associative and idempotent). The rank is, in order:
//!   `edited_by_user` (a user edit outranks every automated version, so an automated row never
//!   replaces a user-edited one), then `updated_at`, then `origin_host_id`, the content hash and
//!   `deleted` as tie-breaks. A local write stamps `updated_at` just past the version it replaces
//!   when that one is stamped later than this machine's clock, so an edit always outranks what it
//!   edits even across clock skew.
//! - Forget writes a tombstone (`deleted = true`) that keeps the row's `edited_by_user`: forgetting
//!   a user-edited memory outranks it and propagates; forgetting an automated memory does not
//!   remove a user edit made concurrently elsewhere. (PR #66 compared per-machine revisions,
//!   which disagree between stores: an edit could lose to an older version that had been renumbered
//!   higher on another machine, and an automated tombstone could beat a user edit on one machine
//!   and not on another.)
//! - Echoes: the same version again is skipped without a revision bump, and a row records the
//!   peer it came from (`received_from`) so an exchange never sends it back there.
//! - Memory of the agent harnesses follows its own rule (compare-and-append, both versions of a
//!   conflict kept) in [`agent_memory`]; it shares the rounds, the page and the route.
//! - Session events are append-only and deduplicated by `event_id` while preserving
//!   `parent_thread_id` for delegated child-thread folding.

mod agent_memory;
#[cfg(test)]
mod agent_memory_tests;
pub mod api;
mod exchange;
#[cfg(test)]
mod exchange_tests;
pub mod facade;

pub use agent_memory::{
    append_export, export_cursor, pending_rows, record_outcomes, retry_refused, summary,
    AgentExport, AgentIdentitySummary, AgentMemoryAnswer, AgentMemoryKey, AgentMemoryOffer,
    AgentMemoryPage, AgentMemoryPush, AgentMemoryRow, Ancestor, AppendReport, ForeignMemory,
    RowOutcome, AGENT_ROW_MAX_BYTES,
};
pub use exchange::{
    apply_exchange, apply_exchange_with, complete_exchange, import_from_hub, list_sync_peers,
    prepare_exchange, prepare_exchange_for, record_exchange_failure, ExchangeOutcome,
    MemorySyncPeer, PreparedExchange, EXCHANGE_BODY_MAX, EXCHANGE_PAGE_BYTES, EXCHANGE_PAGE_ROWS,
};

/// Most bytes one memory's text (content, project binding and thread id together) may hold.
/// Even fully JSON-escaped (6 bytes a byte) such a row stays well under
/// [`EXCHANGE_PAGE_BYTES`], so every memory a machine can write fits one exchange page.
pub const MEMORY_CONTENT_MAX_BYTES: usize = 64 * 1024;
/// Wire code of a memory write over [`MEMORY_CONTENT_MAX_BYTES`].
pub const MEMORY_TOO_LARGE: &str = "MEMORY_TOO_LARGE";

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::memory_import::looks_like_secret;

/// Visibility scope of a synced memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    AllProjects,
    Project,
    Thread,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AllProjects => "all_projects",
            Self::Project => "project",
            Self::Thread => "thread",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all_projects" | "all-projects" | "global" => Ok(Self::AllProjects),
            "project" => Ok(Self::Project),
            "thread" => Ok(Self::Thread),
            other => Err(HubError::message(format!(
                "unsupported memory scope: {other}"
            ))),
        }
    }
}

/// One synced memory record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedMemory {
    pub memory_id: String,
    pub scope: MemoryScope,
    pub project_binding: Option<String>,
    pub thread_id: Option<String>,
    pub content: String,
    pub origin_host_id: String,
    pub edited_by_user: bool,
    pub deleted: bool,
    pub revision: i64,
    pub content_sha256: String,
    pub updated_at: String,
}

/// Input to create or update a local synced memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryWriteInput {
    pub memory_id: Option<String>,
    pub scope: MemoryScope,
    pub project_binding: Option<String>,
    pub thread_id: Option<String>,
    pub content: String,
    pub origin_host_id: String,
    #[serde(default)]
    pub edited_by_user: bool,
}

/// Query filter for listing or FTS5-searching synced memories.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryQuery {
    pub scope: Option<String>,
    pub project_binding: Option<String>,
    pub thread_id: Option<String>,
    pub q: Option<String>,
    pub since_revision: Option<i64>,
    #[serde(default)]
    pub include_deleted: bool,
    pub limit: Option<usize>,
}

/// Summary returned after merging remote memory deltas from a paired machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryMergeResult {
    pub applied: usize,
    pub skipped: usize,
    pub rejected_secrets: usize,
    pub max_revision: i64,
}

/// A machine's synced-memory store: its own SQLite file, outside `hub.sqlite` and the
/// checkpoint, opened by the daemon on every lease role (plan rev 4, IS-9). Every memory function
/// takes it; session events stay on the hub pool.
///
/// [`MemoryStore::from_hub_pool`] serves only hub surfaces that never touch memory (the hub
/// database's own `synced_memories` lacks `received_from`: reads work, writes fail); the daemon
/// never serves memory from it. A daemon whose store cannot open hands its generation
/// [`MemoryStore::unavailable`] instead.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    pool: SqlitePool,
}

impl MemoryStore {
    /// Opens (creating) the store at `path` and applies its own migrations, with the hub
    /// database's connection settings (WAL, busy timeout) and its open lock, so two openers never
    /// migrate at once. The caller owns the directory and its permissions.
    pub async fn open(path: &std::path::Path) -> Result<Self> {
        let lock_path = path.to_owned();
        let _open_lock =
            crate::running_bot::spawn_blocking(move || crate::storage::lock_open(&lock_path))
                .await
                .map_err(|error| HubError::message(format!("memory store open lock: {error}")))??;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(crate::storage::BUSY_TIMEOUT)
            .pragma(
                "wal_autocheckpoint",
                crate::storage::WAL_AUTOCHECKPOINT_PAGES.to_string(),
            )
            .pragma(
                "journal_size_limit",
                crate::storage::JOURNAL_SIZE_LIMIT_BYTES.to_string(),
            )
            .pragma("temp_store", "MEMORY");
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await?;
        migrate_store(&pool).await?;
        Ok(Self { pool })
    }

    /// A store that lives only as long as the value (tests).
    pub async fn in_memory() -> Result<Self> {
        let options: SqliteConnectOptions = "sqlite::memory:".parse()?;
        // One connection that never retires: each connection would be its own database.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options)
            .await?;
        migrate_store(&pool).await?;
        Ok(Self { pool })
    }

    /// The hub database's own memory tables, as PR #66 kept them, for hub surfaces that never
    /// read or write memory.
    pub fn from_hub_pool(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// A store that could not be opened: an empty, unmigrated database, so every memory read and
    /// write fails (`STORAGE`) and nothing is ever read from or written to `hub.sqlite`.
    pub fn unavailable() -> Self {
        let options = SqliteConnectOptions::new().in_memory(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(options);
        Self { pool }
    }

    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

fn deserialize_absent_or_supervisor_id<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    crate::supervisor_home::SupervisorId::parse(&raw).map_err(serde::de::Error::custom)?;
    Ok(Some(raw))
}

/// One exchange round a requester sends: rows it pushes and where its pull resumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryExchangeRequest {
    pub from_machine_id: String,
    pub pushed: Vec<SyncedMemory>,
    /// The responder's local revision the requester already pulled through.
    pub pull_since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Supervisor bot whose store this round addresses. Absent means `default` (older peers);
    /// explicit `null`, non-strings, malformed, and over-long ids are rejected.
    #[serde(
        default,
        deserialize_with = "deserialize_absent_or_supervisor_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub supervisor_id: Option<String>,
    /// Agent memory of the bot's group. Sent only to a peer that advertises
    /// `supervisorAgentMemorySyncV1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_memory: Option<AgentMemoryOffer>,
}

impl MemoryExchangeRequest {
    /// Parses [`Self::supervisor_id`]; absent means `default`, malformed is an error.
    pub fn parse_supervisor_id(
        &self,
    ) -> std::result::Result<
        crate::supervisor_home::SupervisorId,
        crate::supervisor_home::InvalidSupervisorId,
    > {
        match self.supervisor_id.as_deref() {
            None => Ok(crate::supervisor_home::SupervisorId::default()),
            Some(raw) => crate::supervisor_home::SupervisorId::parse(raw),
        }
    }
}

/// The responder's answer: what it merged from `pushed`, and one page of its own rows newer than
/// `pullSince` (`rowsThrough` is the revision the page covers; `more` asks for another round).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryExchangeResponse {
    pub applied: usize,
    pub skipped: usize,
    pub rejected_secrets: usize,
    pub rows: Vec<SyncedMemory>,
    pub rows_through: i64,
    pub more: bool,
    /// Supervisor bot whose store produced this answer. Absent from older peers means `default`;
    /// explicit `null`, non-strings, malformed, and over-long ids are rejected.
    #[serde(
        default,
        deserialize_with = "deserialize_absent_or_supervisor_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub supervisor_id: Option<String>,
    /// The answer to the request's `agentMemory`; absent when it had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_memory: Option<AgentMemoryAnswer>,
}

impl MemoryExchangeResponse {
    /// Parses [`Self::supervisor_id`]; absent means `default`, malformed is an error.
    pub fn parse_supervisor_id(
        &self,
    ) -> std::result::Result<
        crate::supervisor_home::SupervisorId,
        crate::supervisor_home::InvalidSupervisorId,
    > {
        match self.supervisor_id.as_deref() {
            None => Ok(crate::supervisor_home::SupervisorId::default()),
            Some(raw) => crate::supervisor_home::SupervisorId::parse(raw),
        }
    }

    /// Whether this answer came from `expected`. An absent id (older peer) matches only
    /// `default`, so a non-default requester never merges a default store's rows.
    pub fn matches_supervisor_id(&self, expected: &crate::supervisor_home::SupervisorId) -> bool {
        self.parse_supervisor_id()
            .is_ok_and(|actual| &actual == expected)
    }
}

async fn migrate_store(pool: &SqlitePool) -> Result<()> {
    // Embedded at build time; a set apart from the hub's, so the two never share a version table.
    sqlx::migrate!("./memory_migrations").run(pool).await?;
    Ok(())
}

/// One append-only synced session/thread event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedSessionEvent {
    pub event_id: String,
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub origin_host_id: String,
    pub seq: i64,
    pub role: String,
    pub content: String,
    pub runtime_stamp: Option<Value>,
    pub revision: i64,
    pub created_at: String,
}

/// Input to append a new local session event.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventInput {
    pub event_id: Option<String>,
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub origin_host_id: String,
    pub role: String,
    pub content: String,
    pub runtime_stamp: Option<Value>,
}

/// Summary returned after merging remote session events from a paired machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMergeResult {
    pub inserted: usize,
    pub duplicates: usize,
    pub max_revision: i64,
}

/// Sync cursor tracked per paired host and channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerCursor {
    pub peer_host_id: String,
    pub channel: String,
    pub last_revision: i64,
    pub last_synced_at: String,
}

fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn sanitize_fts_query(raw: &str) -> String {
    let terms: Vec<String> = raw
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-'))
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{}\"", w.replace('"', "")))
        .collect();
    terms.join(" AND ")
}

type MemoryRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    i64,
    i64,
    i64,
    String,
    String,
);

fn row_to_memory(row: MemoryRow) -> Result<SyncedMemory> {
    Ok(SyncedMemory {
        memory_id: row.0,
        scope: MemoryScope::parse(&row.1)?,
        project_binding: row.2,
        thread_id: row.3,
        content: row.4,
        origin_host_id: row.5,
        edited_by_user: row.6 != 0,
        deleted: row.7 != 0,
        revision: row.8,
        content_sha256: row.9,
        updated_at: row.10,
    })
}

async fn next_memory_revision(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>) -> Result<i64> {
    let max_rev: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(revision), 0) FROM synced_memories")
        .fetch_one(&mut **tx)
        .await?;
    Ok(max_rev + 1)
}

async fn next_session_revision(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>) -> Result<i64> {
    let max_rev: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(revision), 0) FROM synced_session_events")
            .fetch_one(&mut **tx)
            .await?;
    Ok(max_rev + 1)
}

async fn upsert_fts(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    memory_id: &str,
    content: &str,
    deleted: bool,
) -> Result<()> {
    sqlx::query("DELETE FROM synced_memories_fts WHERE memory_id = ?")
        .bind(memory_id)
        .execute(&mut **tx)
        .await?;
    if !deleted && !content.trim().is_empty() {
        sqlx::query("INSERT INTO synced_memories_fts (memory_id, content) VALUES (?, ?)")
            .bind(memory_id)
            .bind(content)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Writes or updates a local scoped memory. Rejects secrets and preserves user-edited memories
/// against automated overwrites.
pub async fn put_memory(store: &MemoryStore, input: MemoryWriteInput) -> Result<SyncedMemory> {
    put_memory_at(store, input, chrono::Utc::now()).await
}

async fn put_memory_at(
    store: &MemoryStore,
    input: MemoryWriteInput,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<SyncedMemory> {
    let pool = store.pool();
    let content = input.content.trim();
    if content.is_empty() {
        return Err(HubError::message("memory content must not be empty"));
    }
    if looks_like_secret(content) {
        return Err(HubError::message(
            "memory content looks like a secret/credential and was refused",
        ));
    }
    let project_binding = input
        .project_binding
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let thread_id = input
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let text_bytes = content.len()
        + project_binding.as_deref().map_or(0, str::len)
        + thread_id.as_deref().map_or(0, str::len);
    if text_bytes > MEMORY_CONTENT_MAX_BYTES {
        return Err(HubError::MemoryTooLarge(format!(
            "memory text is {text_bytes} bytes; at most {MEMORY_CONTENT_MAX_BYTES} are kept"
        )));
    }
    match input.scope {
        MemoryScope::Project if project_binding.is_none() => {
            return Err(HubError::message(
                "project scope requires a non-empty projectBinding",
            ));
        }
        MemoryScope::Thread if thread_id.is_none() => {
            return Err(HubError::message(
                "thread scope requires a non-empty threadId",
            ));
        }
        _ => {}
    }
    let origin_host_id = input.origin_host_id.trim();
    if origin_host_id.is_empty() {
        return Err(HubError::message("originHostId must not be empty"));
    }
    let memory_id = input
        .memory_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("mem-{}", uuid::Uuid::new_v4()));

    let mut tx = pool.begin_write().await?;
    let existing: Option<(i64, String)> = sqlx::query_as(
        "SELECT edited_by_user, updated_at FROM synced_memories WHERE memory_id = ?",
    )
    .bind(&memory_id)
    .fetch_optional(&mut *tx)
    .await?;
    if matches!(existing, Some((1, _))) && !input.edited_by_user {
        tx.rollback().await?;
        return Err(HubError::message(
            "cannot overwrite a user-edited memory with an automated summary",
        ));
    }

    let rev = next_memory_revision(&mut tx).await?;
    let stamp = exchange::local_write_stamp(now, existing.as_ref().map(|(_, at)| at.as_str()));
    let hash = sha256_hex(content);

    sqlx::query(
        "INSERT INTO synced_memories
            (memory_id, scope, project_binding, thread_id, content, origin_host_id,
             edited_by_user, deleted, revision, content_sha256, updated_at, received_from)
         VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, NULL)
         ON CONFLICT(memory_id) DO UPDATE SET
            scope = excluded.scope,
            project_binding = excluded.project_binding,
            thread_id = excluded.thread_id,
            content = excluded.content,
            origin_host_id = excluded.origin_host_id,
            edited_by_user = excluded.edited_by_user,
            deleted = 0,
            revision = excluded.revision,
            content_sha256 = excluded.content_sha256,
            updated_at = excluded.updated_at,
            received_from = NULL",
    )
    .bind(&memory_id)
    .bind(input.scope.as_str())
    .bind(&project_binding)
    .bind(&thread_id)
    .bind(content)
    .bind(origin_host_id)
    .bind(if input.edited_by_user { 1_i64 } else { 0_i64 })
    .bind(rev)
    .bind(&hash)
    .bind(&stamp)
    .execute(&mut *tx)
    .await?;

    upsert_fts(&mut tx, &memory_id, content, false).await?;
    tx.commit().await?;

    get_memory(store, &memory_id)
        .await?
        .ok_or_else(|| HubError::message("saved memory could not be read back"))
}

pub async fn get_memory(store: &MemoryStore, memory_id: &str) -> Result<Option<SyncedMemory>> {
    let pool = store.pool();
    let row: Option<MemoryRow> = sqlx::query_as(
        "SELECT memory_id, scope, project_binding, thread_id, content, origin_host_id,
                edited_by_user, deleted, revision, content_sha256, updated_at
           FROM synced_memories
          WHERE memory_id = ?",
    )
    .bind(memory_id)
    .fetch_optional(pool)
    .await?;
    row.map(row_to_memory).transpose()
}

/// Tombstones a memory so paired machines propagate the forget operation. The tombstone keeps the
/// row's `edited_by_user` (see the module docs).
pub async fn forget_memory(
    store: &MemoryStore,
    memory_id: &str,
    origin_host_id: &str,
) -> Result<bool> {
    forget_memory_at(store, memory_id, origin_host_id, chrono::Utc::now()).await
}

async fn forget_memory_at(
    store: &MemoryStore,
    memory_id: &str,
    origin_host_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let origin_host_id = origin_host_id.trim();
    if origin_host_id.is_empty() {
        return Err(HubError::message("originHostId must not be empty"));
    }
    let pool = store.pool();
    let mut tx = pool.begin_write().await?;
    let replaced: Option<String> =
        sqlx::query_scalar("SELECT updated_at FROM synced_memories WHERE memory_id = ?")
            .bind(memory_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(replaced) = replaced else {
        tx.rollback().await?;
        return Ok(false);
    };
    let rev = next_memory_revision(&mut tx).await?;
    let stamp = exchange::local_write_stamp(now, Some(&replaced));
    sqlx::query(
        "UPDATE synced_memories
            SET deleted = 1, origin_host_id = ?, revision = ?, updated_at = ?,
                received_from = NULL
          WHERE memory_id = ?",
    )
    .bind(origin_host_id)
    .bind(rev)
    .bind(&stamp)
    .bind(memory_id)
    .execute(&mut *tx)
    .await?;
    upsert_fts(&mut tx, memory_id, "", true).await?;
    tx.commit().await?;
    Ok(true)
}

/// Lists or FTS5-searches synced memories across scopes and optional revision cursor.
pub async fn query_memories(store: &MemoryStore, query: &MemoryQuery) -> Result<Vec<SyncedMemory>> {
    let pool = store.pool();
    let limit = query.limit.unwrap_or(50).clamp(1, 500) as i64;
    let scope_filter = match query
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(MemoryScope::parse(raw)?.as_str().to_owned()),
        None => None,
    };
    let project_filter = query
        .project_binding
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let thread_filter = query
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let since_rev = query.since_revision.unwrap_or(0);
    let fts_expr = query
        .q
        .as_deref()
        .map(sanitize_fts_query)
        .filter(|s| !s.is_empty());

    let rows: Vec<MemoryRow> = if let Some(expr) = fts_expr {
        sqlx::query_as(
            "SELECT m.memory_id, m.scope, m.project_binding, m.thread_id, m.content,
                    m.origin_host_id, m.edited_by_user, m.deleted, m.revision, m.content_sha256,
                    m.updated_at
               FROM synced_memories m
               JOIN synced_memories_fts f ON f.memory_id = m.memory_id
              WHERE synced_memories_fts MATCH ?
                AND m.revision > ?
                AND (? = 1 OR m.deleted = 0)
                AND (? IS NULL OR m.scope = ?)
                AND (? IS NULL OR m.project_binding = ?)
                AND (? IS NULL OR m.thread_id = ?)
              ORDER BY bm25(synced_memories_fts) ASC, m.revision DESC
              LIMIT ?",
        )
        .bind(expr)
        .bind(since_rev)
        .bind(if query.include_deleted { 1_i64 } else { 0_i64 })
        .bind(&scope_filter)
        .bind(&scope_filter)
        .bind(project_filter)
        .bind(project_filter)
        .bind(thread_filter)
        .bind(thread_filter)
        .bind(limit)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query_as(
            "SELECT memory_id, scope, project_binding, thread_id, content, origin_host_id,
                    edited_by_user, deleted, revision, content_sha256, updated_at
               FROM synced_memories
              WHERE revision > ?
                AND (? = 1 OR deleted = 0)
                AND (? IS NULL OR scope = ?)
                AND (? IS NULL OR project_binding = ?)
                AND (? IS NULL OR thread_id = ?)
              ORDER BY revision ASC
              LIMIT ?",
        )
        .bind(since_rev)
        .bind(if query.include_deleted { 1_i64 } else { 0_i64 })
        .bind(&scope_filter)
        .bind(&scope_filter)
        .bind(project_filter)
        .bind(project_filter)
        .bind(thread_filter)
        .bind(thread_filter)
        .bind(limit)
        .fetch_all(pool)
        .await?
    };

    rows.into_iter().map(row_to_memory).collect()
}

/// Fetches relevant active memories (`all_projects` + matching `project_binding`) for prompt
/// injection into a supervisor chat turn.
pub async fn recall_for_turn(
    store: &MemoryStore,
    project_binding: Option<&str>,
    limit: usize,
) -> Result<Vec<SyncedMemory>> {
    let pool = store.pool();
    let limit = limit.clamp(1, 32) as i64;
    let rows: Vec<MemoryRow> = match project_binding.map(str::trim).filter(|s| !s.is_empty()) {
        Some(binding) => {
            sqlx::query_as(
                "SELECT memory_id, scope, project_binding, thread_id, content, origin_host_id,
                        edited_by_user, deleted, revision, content_sha256, updated_at
                   FROM synced_memories
                  WHERE deleted = 0
                    AND (scope = 'all_projects' OR (scope = 'project' AND project_binding = ?))
                  ORDER BY edited_by_user DESC, revision DESC
                  LIMIT ?",
            )
            .bind(binding)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT memory_id, scope, project_binding, thread_id, content, origin_host_id,
                        edited_by_user, deleted, revision, content_sha256, updated_at
                   FROM synced_memories
                  WHERE deleted = 0 AND scope = 'all_projects'
                  ORDER BY edited_by_user DESC, revision DESC
                  LIMIT ?",
            )
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
    };
    rows.into_iter().map(row_to_memory).collect()
}

/// Idempotently merges a paired machine's memory versions, enforcing secret blocking and the
/// version rank of the module docs. `max_revision` is the highest local revision the merge
/// assigned (0 when it applied nothing).
pub async fn merge_memories(
    store: &MemoryStore,
    peer_host_id: &str,
    incoming: &[SyncedMemory],
) -> Result<MemoryMergeResult> {
    exchange::merge_from_peer(store, peer_host_id, incoming).await
}

/// Appends one local session event to the append-only multi-machine session log.
pub async fn append_session_event(
    pool: &SqlitePool,
    input: SessionEventInput,
) -> Result<SyncedSessionEvent> {
    let thread_id = input.thread_id.trim();
    if thread_id.is_empty() {
        return Err(HubError::message("threadId must not be empty"));
    }
    let origin_host_id = input.origin_host_id.trim();
    if origin_host_id.is_empty() {
        return Err(HubError::message("originHostId must not be empty"));
    }
    let role = input.role.trim();
    if role.is_empty() {
        return Err(HubError::message("role must not be empty"));
    }
    let event_id = input
        .event_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("evt-{}", uuid::Uuid::new_v4()));
    let parent_thread_id = input
        .parent_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let stamp_json = input
        .runtime_stamp
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| HubError::message(format!("serialize runtimeStamp: {e}")))?;

    let mut tx = pool.begin_write().await?;
    let seq: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM synced_session_events WHERE thread_id = ?",
    )
    .bind(thread_id)
    .fetch_one(&mut *tx)
    .await?;
    let rev = next_session_revision(&mut tx).await?;
    let now = now_rfc3339();

    sqlx::query(
        "INSERT INTO synced_session_events
            (event_id, thread_id, parent_thread_id, origin_host_id, seq, role, content,
             runtime_stamp_json, revision, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&event_id)
    .bind(thread_id)
    .bind(&parent_thread_id)
    .bind(origin_host_id)
    .bind(seq)
    .bind(role)
    .bind(&input.content)
    .bind(&stamp_json)
    .bind(rev)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(SyncedSessionEvent {
        event_id,
        thread_id: thread_id.to_owned(),
        parent_thread_id,
        origin_host_id: origin_host_id.to_owned(),
        seq,
        role: role.to_owned(),
        content: input.content,
        runtime_stamp: input.runtime_stamp,
        revision: rev,
        created_at: now,
    })
}

type SessionEventRow = (
    String,
    String,
    Option<String>,
    String,
    i64,
    String,
    String,
    Option<String>,
    i64,
    String,
);

/// Lists append-only session events, optionally filtered by `thread_id` and `since_revision`.
pub async fn list_session_events(
    pool: &SqlitePool,
    thread_id: Option<&str>,
    since_revision: i64,
    limit: usize,
) -> Result<Vec<SyncedSessionEvent>> {
    let limit = limit.clamp(1, 500) as i64;
    let tid = thread_id.map(str::trim).filter(|s| !s.is_empty());
    let rows: Vec<SessionEventRow> = sqlx::query_as(
        "SELECT event_id, thread_id, parent_thread_id, origin_host_id, seq, role, content,
                runtime_stamp_json, revision, created_at
           FROM synced_session_events
          WHERE revision > ?
            AND (? IS NULL OR thread_id = ? OR parent_thread_id = ?)
          ORDER BY revision ASC, seq ASC
          LIMIT ?",
    )
    .bind(since_revision)
    .bind(tid)
    .bind(tid)
    .bind(tid)
    .bind(limit)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| SyncedSessionEvent {
            event_id: r.0,
            thread_id: r.1,
            parent_thread_id: r.2,
            origin_host_id: r.3,
            seq: r.4,
            role: r.5,
            content: r.6,
            runtime_stamp: r.7.as_deref().and_then(|s| serde_json::from_str(s).ok()),
            revision: r.8,
            created_at: r.9,
        })
        .collect())
}

/// Idempotently merges remote append-only session events from a paired host.
pub async fn merge_session_events(
    pool: &SqlitePool,
    peer_host_id: &str,
    incoming: &[SyncedSessionEvent],
) -> Result<SessionMergeResult> {
    let peer = peer_host_id.trim();
    if peer.is_empty() {
        return Err(HubError::message("peerHostId must not be empty"));
    }
    let mut tx = pool.begin_write().await?;
    let mut inserted = 0_usize;
    let mut duplicates = 0_usize;
    let mut max_revision: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(revision), 0) FROM synced_session_events")
            .fetch_one(&mut *tx)
            .await?;

    for ev in incoming {
        let lamport_rev = max_revision.max(ev.revision) + 1;
        let stamp_json = ev
            .runtime_stamp
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| HubError::message(format!("serialize runtimeStamp: {e}")))?;
        let res = sqlx::query(
            "INSERT OR IGNORE INTO synced_session_events
                (event_id, thread_id, parent_thread_id, origin_host_id, seq, role, content,
                 runtime_stamp_json, revision, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&ev.event_id)
        .bind(&ev.thread_id)
        .bind(&ev.parent_thread_id)
        .bind(&ev.origin_host_id)
        .bind(ev.seq)
        .bind(&ev.role)
        .bind(&ev.content)
        .bind(&stamp_json)
        .bind(lamport_rev)
        .bind(&ev.created_at)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() > 0 {
            inserted += 1;
            max_revision = lamport_rev;
        } else {
            duplicates += 1;
        }
    }

    let now = now_rfc3339();
    let peer_max = incoming.iter().map(|e| e.revision).max().unwrap_or(0);
    sqlx::query(
        "INSERT INTO sync_peer_cursors (peer_host_id, channel, last_revision, last_synced_at)
         VALUES (?, 'sessions', ?, ?)
         ON CONFLICT(peer_host_id, channel) DO UPDATE SET
            last_revision = MAX(sync_peer_cursors.last_revision, excluded.last_revision),
            last_synced_at = excluded.last_synced_at",
    )
    .bind(peer)
    .bind(peer_max)
    .bind(&now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(SessionMergeResult {
        inserted,
        duplicates,
        max_revision,
    })
}

/// Lists sync cursors for all paired hosts.
pub async fn list_peer_cursors(pool: &SqlitePool) -> Result<Vec<PeerCursor>> {
    let rows: Vec<(String, String, i64, String)> = sqlx::query_as(
        "SELECT peer_host_id, channel, last_revision, last_synced_at
           FROM sync_peer_cursors
          ORDER BY peer_host_id ASC, channel ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| PeerCursor {
            peer_host_id: r.0,
            channel: r.1,
            last_revision: r.2,
            last_synced_at: r.3,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_fts5_search_secret_block_and_user_edit_precedence() {
        let pool = MemoryStore::in_memory().await.unwrap();

        // Secret must be blocked.
        let secret_err = put_memory(
            &pool,
            MemoryWriteInput {
                memory_id: None,
                scope: MemoryScope::AllProjects,
                project_binding: None,
                thread_id: None,
                content: "use token ghp_1234567890abcdefghijklmnopqrstuvwx".into(),
                origin_host_id: "mac-studio".into(),
                edited_by_user: true,
            },
        )
        .await;
        assert!(secret_err.is_err());

        // User-edited project memory.
        let mem = put_memory(
            &pool,
            MemoryWriteInput {
                memory_id: Some("mem-rust-toolchain".into()),
                scope: MemoryScope::Project,
                project_binding: Some("github.com/Indosaram/ferryx".into()),
                thread_id: None,
                content: "Always run cargo +1.95.0 for ferryx-hub tests".into(),
                origin_host_id: "mac-studio".into(),
                edited_by_user: true,
            },
        )
        .await
        .unwrap();

        // Automated summary cannot overwrite user-edited memory.
        let auto_overwrite = put_memory(
            &pool,
            MemoryWriteInput {
                memory_id: Some(mem.memory_id.clone()),
                scope: MemoryScope::Project,
                project_binding: Some("github.com/Indosaram/ferryx".into()),
                thread_id: None,
                content: "auto summary trying to overwrite".into(),
                origin_host_id: "linux-box".into(),
                edited_by_user: false,
            },
        )
        .await;
        assert!(auto_overwrite.is_err());

        // FTS5 search finds it by keyword.
        let found = query_memories(
            &pool,
            &MemoryQuery {
                q: Some("cargo ferryx-hub".into()),
                project_binding: Some("github.com/Indosaram/ferryx".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].memory_id, "mem-rust-toolchain");
    }

    #[tokio::test]
    async fn multi_machine_memory_and_session_sync_converge_idempotently() {
        let host_a = crate::storage::memory().await.unwrap();
        let host_b = crate::storage::memory().await.unwrap();
        let memory_a = MemoryStore::in_memory().await.unwrap();
        let memory_b = MemoryStore::in_memory().await.unwrap();

        // Host A creates a user-edited memory and a session event + child thread event.
        let m1 = put_memory(
            &memory_a,
            MemoryWriteInput {
                memory_id: Some("mem-pref".into()),
                scope: MemoryScope::AllProjects,
                project_binding: None,
                thread_id: None,
                content: "Prefer concise Korean handoffs with exact test counts".into(),
                origin_host_id: "host-a".into(),
                edited_by_user: true,
            },
        )
        .await
        .unwrap();

        let e1 = append_session_event(
            &host_a,
            SessionEventInput {
                event_id: Some("evt-1".into()),
                thread_id: "thread-main".into(),
                parent_thread_id: None,
                origin_host_id: "host-a".into(),
                role: "user".into(),
                content: "Run hub checks on linux-box".into(),
                runtime_stamp: None,
            },
        )
        .await
        .unwrap();

        let e2 = append_session_event(
            &host_a,
            SessionEventInput {
                event_id: Some("evt-2".into()),
                thread_id: "thread-child-1".into(),
                parent_thread_id: Some("thread-main".into()),
                origin_host_id: "host-a".into(),
                role: "assistant".into(),
                content: "Delegated worker finished".into(),
                runtime_stamp: None,
            },
        )
        .await
        .unwrap();

        // Host B merges Host A's deltas twice -> idempotent.
        let res1 = merge_memories(&memory_b, "host-a", std::slice::from_ref(&m1))
            .await
            .unwrap();
        assert_eq!(res1.applied, 1);
        let res2 = merge_memories(&memory_b, "host-a", std::slice::from_ref(&m1))
            .await
            .unwrap();
        assert_eq!(res2.applied, 0);
        assert_eq!(res2.skipped, 1);

        // Host A forgets the memory -> Host B merges tombstone and drops it from active search.
        assert!(forget_memory(&memory_a, "mem-pref", "host-a")
            .await
            .unwrap());
        let tombstones = query_memories(
            &memory_a,
            &MemoryQuery {
                since_revision: Some(m1.revision),
                include_deleted: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(tombstones.len(), 1);
        assert!(tombstones[0].deleted);

        let res3 = merge_memories(&memory_b, "host-a", &tombstones)
            .await
            .unwrap();
        assert_eq!(res3.applied, 1);
        let active_on_b = query_memories(&memory_b, &MemoryQuery::default())
            .await
            .unwrap();
        assert!(active_on_b.is_empty());

        // Session event merge deduplicates and preserves child-thread folding.
        let s1 = merge_session_events(&host_b, "host-a", &[e1.clone(), e2.clone()])
            .await
            .unwrap();
        assert_eq!(s1.inserted, 2);
        let s2 = merge_session_events(&host_b, "host-a", &[e1, e2])
            .await
            .unwrap();
        assert_eq!(s2.inserted, 0);
        assert_eq!(s2.duplicates, 2);

        let folded = list_session_events(&host_b, Some("thread-main"), 0, 50)
            .await
            .unwrap();
        assert_eq!(folded.len(), 2);
        assert_eq!(folded[1].parent_thread_id.as_deref(), Some("thread-main"));

        // The memory peer lives with the memory store, the session cursor with the hub.
        let cursors = list_peer_cursors(&host_b).await.unwrap();
        assert_eq!(cursors.len(), 1);
        let memory_peers = list_sync_peers(&memory_b).await.unwrap();
        assert_eq!(memory_peers.len(), 1);
        assert_eq!(memory_peers[0].peer_machine_id, "host-a");
    }
}
