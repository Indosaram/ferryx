//! Unified read / recall / view facade over the hub's distinct memory stores plus
//! scope-serialized persona updates with compensating filesystem rollback.
//!
//! Design invariants:
//! - Read-only aggregation over `MemoryStore` (`synced_memories` / `synced_memories_fts`),
//!   `supervisor_owner_memory`, `supervisor_project_memory_injection`, `supervisor_lessons`,
//!   and legacy session-scratch `memories`. Legacy `memories` rows are browsed read-only and
//!   are NEVER written through into `synced_memories`.
//! - `read_view` enforces strict allowlist membership against `list_views(scope)`, rejecting
//!   any unrecognized, cross-scope, or path-traversal `view_id`.
//! - Cross-store persona/memory writes serialize per scope via a `BotSlot`-scoped mutex map
//!   and restore the original file snapshot if the paired DB operation fails.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::sync::Mutex;

use super::{query_memories, MemoryQuery, MemoryScope, MemoryStore};
use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::supervisor::owner_memory;
use crate::supervisor::reference_docs::keywords;
use crate::supervisor_home::SupervisorId;

/// Logical scope for unified memory reads, recalls, views, and serialized persona updates.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum UnifiedScope {
    Owner,
    Bot(SupervisorId),
    Project(String),
    Thread(String),
}

impl UnifiedScope {
    /// Stable per-scope mutex key inside [`SCOPE_LOCKS`].
    pub fn lock_key(&self) -> String {
        match self {
            Self::Owner => "owner".to_owned(),
            Self::Bot(id) => format!("bot:{}", id.as_str()),
            Self::Project(project) => format!("project:{}", project.trim()),
            Self::Thread(thread) => format!("thread:{}", thread.trim()),
        }
    }
}

/// Allowlisted descriptor of a readable memory view inside a [`UnifiedScope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryViewDescriptor {
    pub id: String,
    pub scope: UnifiedScope,
    pub source: String,
    pub title: String,
}

/// Full content of an allowlisted memory view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryViewContent {
    pub descriptor: MemoryViewDescriptor,
    pub content: String,
}

/// One recalled item returned by [`MemoryFacade::recall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecallItem {
    pub id: String,
    pub scope: UnifiedScope,
    pub source: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

const VIEW_LIMIT_PER_SOURCE: i64 = 200;

static SCOPE_LOCKS: BotSlot<HashMap<String, Arc<Mutex<()>>>> = BotSlot::new();

/// Returns the per-scope async mutex stored in the active bot's [`BotSlot`].
pub fn scope_mutex(scope: &UnifiedScope) -> Arc<Mutex<()>> {
    scope_mutex_for_key(&scope.lock_key())
}

fn scope_mutex_for_key(key: &str) -> Arc<Mutex<()>> {
    SCOPE_LOCKS.with(|locks| {
        locks
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    })
}

/// Unified read / recall / view facade over the hub SQLite pool and standalone [`MemoryStore`].
#[derive(Debug, Clone)]
pub struct MemoryFacade {
    hub_pool: SqlitePool,
    memory_store: MemoryStore,
}

impl MemoryFacade {
    pub fn new(hub_pool: SqlitePool, memory_store: MemoryStore) -> Self {
        Self {
            hub_pool,
            memory_store,
        }
    }

    pub fn hub_pool(&self) -> &SqlitePool {
        &self.hub_pool
    }

    pub fn memory_store(&self) -> &MemoryStore {
        &self.memory_store
    }

    /// Returns the per-scope serialization mutex for cross-store writes in `scope`.
    pub fn scope_lock(&self, scope: &UnifiedScope) -> Arc<Mutex<()>> {
        scope_mutex(scope)
    }

    /// Lists every memory view visible in `scope`. This output is the authoritative allowlist
    /// checked by [`Self::read_view`].
    pub async fn list_views(&self, scope: &UnifiedScope) -> Result<Vec<MemoryViewDescriptor>> {
        let mut views = Vec::new();

        // 1. Synced memories (`MemoryStore`)
        if table_exists(self.memory_store.pool(), "synced_memories").await? {
            let query = match scope {
                UnifiedScope::Owner | UnifiedScope::Bot(_) => MemoryQuery {
                    scope: Some(MemoryScope::AllProjects.as_str().to_owned()),
                    limit: Some(VIEW_LIMIT_PER_SOURCE as usize),
                    ..Default::default()
                },
                UnifiedScope::Project(project) => MemoryQuery {
                    scope: Some(MemoryScope::Project.as_str().to_owned()),
                    project_binding: Some(project.clone()),
                    limit: Some(VIEW_LIMIT_PER_SOURCE as usize),
                    ..Default::default()
                },
                UnifiedScope::Thread(thread) => MemoryQuery {
                    scope: Some(MemoryScope::Thread.as_str().to_owned()),
                    thread_id: Some(thread.clone()),
                    limit: Some(VIEW_LIMIT_PER_SOURCE as usize),
                    ..Default::default()
                },
            };
            let synced = query_memories(&self.memory_store, &query).await?;
            for item in synced {
                views.push(MemoryViewDescriptor {
                    id: format!("synced:{}", item.memory_id),
                    scope: scope.clone(),
                    source: "synced_memories".to_owned(),
                    title: summarize_title(&item.content, &item.memory_id),
                });
            }
        }

        // 2. Owner memory (`supervisor_owner_memory`)
        match scope {
            UnifiedScope::Owner | UnifiedScope::Bot(_) => {
                let rows: Vec<(String, String, String)> = sqlx::query_as(
                    "SELECT memory_id, kind, text
                       FROM supervisor_owner_memory
                      WHERE project_id IS NULL
                      ORDER BY seen_at DESC, memory_id ASC
                      LIMIT ?",
                )
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?;
                for (id, kind, text) in rows {
                    views.push(MemoryViewDescriptor {
                        id: format!("owner_memory:{id}"),
                        scope: scope.clone(),
                        source: "supervisor_owner_memory".to_owned(),
                        title: format!("[{kind}] {}", summarize_title(&text, &id)),
                    });
                }
            }
            UnifiedScope::Project(project) => {
                let rows: Vec<(String, String, String)> = sqlx::query_as(
                    "SELECT memory_id, kind, text
                       FROM supervisor_owner_memory
                      WHERE project_id = ?
                      ORDER BY seen_at DESC, memory_id ASC
                      LIMIT ?",
                )
                .bind(project)
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?;
                for (id, kind, text) in rows {
                    views.push(MemoryViewDescriptor {
                        id: format!("owner_memory:{id}"),
                        scope: scope.clone(),
                        source: "supervisor_owner_memory".to_owned(),
                        title: format!("[{kind}] {}", summarize_title(&text, &id)),
                    });
                }
            }
            UnifiedScope::Thread(_) => {}
        }

        // 3. Project memory injection toggles (`supervisor_project_memory_injection`)
        match scope {
            UnifiedScope::Owner | UnifiedScope::Bot(_) => {
                let rows: Vec<(String, i64)> = sqlx::query_as(
                    "SELECT repo_identity, enabled
                       FROM supervisor_project_memory_injection
                      ORDER BY repo_identity ASC
                      LIMIT ?",
                )
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?;
                for (repo, enabled) in rows {
                    let state = if enabled != 0 { "enabled" } else { "disabled" };
                    views.push(MemoryViewDescriptor {
                        id: format!("project_injection:{repo}"),
                        scope: scope.clone(),
                        source: "supervisor_project_memory_injection".to_owned(),
                        title: format!("{repo} ({state})"),
                    });
                }
            }
            UnifiedScope::Project(project) => {
                let row: Option<(String, i64)> = sqlx::query_as(
                    "SELECT repo_identity, enabled
                       FROM supervisor_project_memory_injection
                      WHERE repo_identity = ?",
                )
                .bind(project)
                .fetch_optional(&self.hub_pool)
                .await?;
                if let Some((repo, enabled)) = row {
                    let state = if enabled != 0 { "enabled" } else { "disabled" };
                    views.push(MemoryViewDescriptor {
                        id: format!("project_injection:{repo}"),
                        scope: scope.clone(),
                        source: "supervisor_project_memory_injection".to_owned(),
                        title: format!("{repo} ({state})"),
                    });
                }
            }
            UnifiedScope::Thread(_) => {}
        }

        // 4. Supervisor lessons (`supervisor_lessons`)
        match scope {
            UnifiedScope::Bot(_) => {
                let rows: Vec<(String, String, String)> = sqlx::query_as(
                    "SELECT id, project, rule
                       FROM supervisor_lessons
                      WHERE state <> 'retired'
                      ORDER BY pinned DESC, updated_at DESC, id ASC
                      LIMIT ?",
                )
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?;
                for (id, project, rule) in rows {
                    views.push(MemoryViewDescriptor {
                        id: format!("lesson:{id}"),
                        scope: scope.clone(),
                        source: "supervisor_lessons".to_owned(),
                        title: format!("[{project}] {}", summarize_title(&rule, &id)),
                    });
                }
            }
            UnifiedScope::Project(project) => {
                let rows: Vec<(String, String)> = sqlx::query_as(
                    "SELECT id, rule
                       FROM supervisor_lessons
                      WHERE project = ? AND state <> 'retired'
                      ORDER BY pinned DESC, updated_at DESC, id ASC
                      LIMIT ?",
                )
                .bind(project)
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?;
                for (id, rule) in rows {
                    views.push(MemoryViewDescriptor {
                        id: format!("lesson:{id}"),
                        scope: scope.clone(),
                        source: "supervisor_lessons".to_owned(),
                        title: summarize_title(&rule, &id),
                    });
                }
            }
            UnifiedScope::Owner | UnifiedScope::Thread(_) => {}
        }

        // 5. Read-only browsing of legacy session-scratch `memories` (NEVER written through).
        match scope {
            UnifiedScope::Owner => {
                let rows: Vec<(String, String, String)> = sqlx::query_as(
                    "SELECT id, session_key, content
                       FROM memories
                      ORDER BY updated_at DESC, id ASC
                      LIMIT ?",
                )
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?;
                for (id, session_key, content) in rows {
                    views.push(MemoryViewDescriptor {
                        id: format!("legacy_memory:{id}"),
                        scope: scope.clone(),
                        source: "memories".to_owned(),
                        title: format!("[{session_key}] {}", summarize_title(&content, &id)),
                    });
                }
            }
            UnifiedScope::Thread(thread) => {
                let rows: Vec<(String, String)> = sqlx::query_as(
                    "SELECT id, content
                       FROM memories
                      WHERE session_key = ?
                      ORDER BY updated_at DESC, id ASC
                      LIMIT ?",
                )
                .bind(thread)
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?;
                for (id, content) in rows {
                    views.push(MemoryViewDescriptor {
                        id: format!("legacy_memory:{id}"),
                        scope: scope.clone(),
                        source: "memories".to_owned(),
                        title: summarize_title(&content, &id),
                    });
                }
            }
            UnifiedScope::Bot(_) | UnifiedScope::Project(_) => {}
        }

        Ok(views)
    }

    /// Reads one view strictly verified against [`Self::list_views`]. Rejects any `view_id` not
    /// present in the scope's listed allowlist, preventing path traversal and cross-scope reads.
    pub async fn read_view(
        &self,
        scope: &UnifiedScope,
        view_id: &str,
    ) -> Result<MemoryViewContent> {
        let allowed = self.list_views(scope).await?;
        let Some(descriptor) = allowed.into_iter().find(|entry| entry.id == view_id) else {
            return Err(HubError::message(format!(
                "MEMORY_VIEW_FORBIDDEN: view {view_id:?} is not in scope allowlist"
            )));
        };

        let content = match descriptor.source.as_str() {
            "synced_memories" => {
                let id = descriptor.id.strip_prefix("synced:").ok_or_else(|| {
                    HubError::message("MEMORY_VIEW_FORBIDDEN: malformed synced view id")
                })?;
                let row = super::get_memory(&self.memory_store, id)
                    .await?
                    .filter(|m| !m.deleted)
                    .ok_or_else(|| {
                        HubError::message(format!("memory view not found: {view_id}"))
                    })?;
                row.content
            }
            "supervisor_owner_memory" => {
                let id = descriptor.id.strip_prefix("owner_memory:").ok_or_else(|| {
                    HubError::message("MEMORY_VIEW_FORBIDDEN: malformed owner memory view id")
                })?;
                let row: Option<(String, String, String, String)> = sqlx::query_as(
                    "SELECT kind, text, source, source_ref
                       FROM supervisor_owner_memory
                      WHERE memory_id = ?",
                )
                .bind(id)
                .fetch_optional(&self.hub_pool)
                .await?;
                let (kind, text, source, source_ref) = row.ok_or_else(|| {
                    HubError::message(format!("memory view not found: {view_id}"))
                })?;
                format!("[{kind}] {text}\nsource: {source} ({source_ref})")
            }
            "supervisor_project_memory_injection" => {
                let repo = descriptor
                    .id
                    .strip_prefix("project_injection:")
                    .ok_or_else(|| {
                        HubError::message(
                            "MEMORY_VIEW_FORBIDDEN: malformed project injection view id",
                        )
                    })?;
                let row: Option<(i64, String)> = sqlx::query_as(
                    "SELECT enabled, updated_at
                       FROM supervisor_project_memory_injection
                      WHERE repo_identity = ?",
                )
                .bind(repo)
                .fetch_optional(&self.hub_pool)
                .await?;
                let (enabled, updated_at) = row.ok_or_else(|| {
                    HubError::message(format!("memory view not found: {view_id}"))
                })?;
                let state = if enabled != 0 { "enabled" } else { "disabled" };
                format!("repo: {repo}\ninjection: {state}\nupdatedAt: {updated_at}")
            }
            "supervisor_lessons" => {
                let id = descriptor.id.strip_prefix("lesson:").ok_or_else(|| {
                    HubError::message("MEMORY_VIEW_FORBIDDEN: malformed lesson view id")
                })?;
                let row: Option<(String, String, String, String, String)> = sqlx::query_as(
                    "SELECT domain, project, state, rule, rationale
                       FROM supervisor_lessons
                      WHERE id = ?",
                )
                .bind(id)
                .fetch_optional(&self.hub_pool)
                .await?;
                let (domain, project, state, rule, rationale) = row.ok_or_else(|| {
                    HubError::message(format!("memory view not found: {view_id}"))
                })?;
                format!("[{domain}/{state}] {project}: {rule}\n{rationale}")
            }
            "memories" => {
                let id = descriptor
                    .id
                    .strip_prefix("legacy_memory:")
                    .ok_or_else(|| {
                        HubError::message("MEMORY_VIEW_FORBIDDEN: malformed legacy memory view id")
                    })?;
                let row: Option<(String, String)> =
                    sqlx::query_as("SELECT session_key, content FROM memories WHERE id = ?")
                        .bind(id)
                        .fetch_optional(&self.hub_pool)
                        .await?;
                let (session_key, body) = row.ok_or_else(|| {
                    HubError::message(format!("memory view not found: {view_id}"))
                })?;
                format!("[session:{session_key}] {body}")
            }
            other => {
                return Err(HubError::message(format!(
                    "MEMORY_VIEW_FORBIDDEN: unknown source {other:?}"
                )));
            }
        };

        Ok(MemoryViewContent {
            descriptor,
            content,
        })
    }

    /// Unified read-only recall aggregating across `MemoryStore` (`synced_memories_fts`),
    /// `supervisor_owner_memory`, `supervisor_project_memory_injection`, `supervisor_lessons`,
    /// and read-only legacy `memories`.
    pub async fn recall(
        &self,
        scope: &UnifiedScope,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RecallItem>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let trimmed = query.trim();
        let query_tokens: HashSet<String> = keywords(trimmed).into_iter().collect();
        let query_lower = trimmed.to_lowercase();
        let mut results = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();

        let mut push_item = |item: RecallItem| {
            let key = (item.source.clone(), item.id.clone());
            if seen.insert(key) {
                results.push(item);
            }
        };

        // 1. Synced memories via FTS5 (`MemoryStore`)
        if table_exists(self.memory_store.pool(), "synced_memories").await? {
            let q_opt = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            let mut queries = Vec::new();
            match scope {
                UnifiedScope::Owner | UnifiedScope::Bot(_) => {
                    queries.push(MemoryQuery {
                        scope: Some(MemoryScope::AllProjects.as_str().to_owned()),
                        q: q_opt.clone(),
                        limit: Some(limit),
                        ..Default::default()
                    });
                }
                UnifiedScope::Project(project) => {
                    queries.push(MemoryQuery {
                        scope: Some(MemoryScope::Project.as_str().to_owned()),
                        project_binding: Some(project.clone()),
                        q: q_opt.clone(),
                        limit: Some(limit),
                        ..Default::default()
                    });
                    queries.push(MemoryQuery {
                        scope: Some(MemoryScope::AllProjects.as_str().to_owned()),
                        q: q_opt.clone(),
                        limit: Some(limit),
                        ..Default::default()
                    });
                }
                UnifiedScope::Thread(thread) => {
                    queries.push(MemoryQuery {
                        scope: Some(MemoryScope::Thread.as_str().to_owned()),
                        thread_id: Some(thread.clone()),
                        q: q_opt.clone(),
                        limit: Some(limit),
                        ..Default::default()
                    });
                }
            }
            for mq in queries {
                let hits = query_memories(&self.memory_store, &mq).await?;
                for hit in hits {
                    push_item(RecallItem {
                        id: format!("synced:{}", hit.memory_id),
                        scope: scope.clone(),
                        source: "synced_memories".to_owned(),
                        content: hit.content,
                        updated_at: Some(hit.updated_at),
                    });
                }
            }
        }

        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        // 2. Owner memory (`supervisor_owner_memory`)
        if !matches!(scope, UnifiedScope::Thread(_)) {
            let project_filter = match scope {
                UnifiedScope::Project(p) => Some(p.as_str()),
                _ => None,
            };
            if trimmed.is_empty() {
                let rows: Vec<(String, String, String, String)> = match project_filter {
                    Some(project) => {
                        sqlx::query_as(
                            "SELECT memory_id, kind, text, seen_at
                               FROM supervisor_owner_memory
                              WHERE project_id IS NULL OR project_id = ?
                              ORDER BY seen_at DESC
                              LIMIT ?",
                        )
                        .bind(project)
                        .bind(limit_i64)
                        .fetch_all(&self.hub_pool)
                        .await?
                    }
                    None => {
                        sqlx::query_as(
                            "SELECT memory_id, kind, text, seen_at
                               FROM supervisor_owner_memory
                              WHERE project_id IS NULL
                              ORDER BY seen_at DESC
                              LIMIT ?",
                        )
                        .bind(limit_i64)
                        .fetch_all(&self.hub_pool)
                        .await?
                    }
                };
                for (id, kind, text, seen_at) in rows {
                    push_item(RecallItem {
                        id: format!("owner_memory:{id}"),
                        scope: scope.clone(),
                        source: "supervisor_owner_memory".to_owned(),
                        content: format!("[{kind}] {text}"),
                        updated_at: Some(seen_at),
                    });
                }
            } else {
                let hits =
                    owner_memory::relevant(&self.hub_pool, &[trimmed], project_filter, limit, 1)
                        .await
                        .map_err(|error| HubError::message(error.to_string()))?;
                for hit in hits {
                    push_item(RecallItem {
                        id: format!("owner_memory:{}", hit.memory_id),
                        scope: scope.clone(),
                        source: "supervisor_owner_memory".to_owned(),
                        content: format!("[{}] {}", hit.kind.as_str(), hit.text),
                        updated_at: None,
                    });
                }
            }
        }

        // 3. Project memory injection (`supervisor_project_memory_injection`)
        match scope {
            UnifiedScope::Project(project) => {
                let row: Option<(String, i64, String)> = sqlx::query_as(
                    "SELECT repo_identity, enabled, updated_at
                       FROM supervisor_project_memory_injection
                      WHERE repo_identity = ?",
                )
                .bind(project)
                .fetch_optional(&self.hub_pool)
                .await?;
                if let Some((repo, enabled, updated_at)) = row {
                    let state = if enabled != 0 { "enabled" } else { "disabled" };
                    let text = format!("project memory injection for {repo}: {state}");
                    if trimmed.is_empty() || matches_query(&text, &query_lower, &query_tokens) {
                        push_item(RecallItem {
                            id: format!("project_injection:{repo}"),
                            scope: scope.clone(),
                            source: "supervisor_project_memory_injection".to_owned(),
                            content: text,
                            updated_at: Some(updated_at),
                        });
                    }
                }
            }
            UnifiedScope::Owner | UnifiedScope::Bot(_) => {
                let rows: Vec<(String, i64, String)> = sqlx::query_as(
                    "SELECT repo_identity, enabled, updated_at
                       FROM supervisor_project_memory_injection
                      ORDER BY updated_at DESC
                      LIMIT ?",
                )
                .bind(limit_i64)
                .fetch_all(&self.hub_pool)
                .await?;
                for (repo, enabled, updated_at) in rows {
                    let state = if enabled != 0 { "enabled" } else { "disabled" };
                    let text = format!("project memory injection for {repo}: {state}");
                    if trimmed.is_empty() || matches_query(&text, &query_lower, &query_tokens) {
                        push_item(RecallItem {
                            id: format!("project_injection:{repo}"),
                            scope: scope.clone(),
                            source: "supervisor_project_memory_injection".to_owned(),
                            content: text,
                            updated_at: Some(updated_at),
                        });
                    }
                }
            }
            UnifiedScope::Thread(_) => {}
        }

        // 4. Supervisor lessons (`supervisor_lessons`)
        let lesson_rows: Vec<(String, String, String, String, String)> = match scope {
            UnifiedScope::Project(project) => {
                sqlx::query_as(
                    "SELECT id, rule, rationale, keywords, updated_at
                       FROM supervisor_lessons
                      WHERE project = ? AND state <> 'retired'
                      ORDER BY pinned DESC, updated_at DESC
                      LIMIT ?",
                )
                .bind(project)
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?
            }
            UnifiedScope::Bot(_) => {
                sqlx::query_as(
                    "SELECT id, rule, rationale, keywords, updated_at
                       FROM supervisor_lessons
                      WHERE state <> 'retired'
                      ORDER BY pinned DESC, updated_at DESC
                      LIMIT ?",
                )
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?
            }
            UnifiedScope::Owner | UnifiedScope::Thread(_) => Vec::new(),
        };
        for (id, rule, rationale, row_keywords, updated_at) in lesson_rows {
            let haystack = format!("{rule} {rationale} {row_keywords}");
            if trimmed.is_empty() || matches_query(&haystack, &query_lower, &query_tokens) {
                push_item(RecallItem {
                    id: format!("lesson:{id}"),
                    scope: scope.clone(),
                    source: "supervisor_lessons".to_owned(),
                    content: format!("{rule} — {rationale}"),
                    updated_at: Some(updated_at),
                });
            }
        }

        // 5. Read-only legacy `memories`
        match scope {
            UnifiedScope::Thread(thread) => {
                if trimmed.is_empty() {
                    let rows: Vec<(String, String, String)> = sqlx::query_as(
                        "SELECT id, content, updated_at
                           FROM memories
                          WHERE session_key = ?
                          ORDER BY updated_at DESC
                          LIMIT ?",
                    )
                    .bind(thread)
                    .bind(limit_i64)
                    .fetch_all(&self.hub_pool)
                    .await?;
                    for (id, content, updated_at) in rows {
                        push_item(RecallItem {
                            id: format!("legacy_memory:{id}"),
                            scope: scope.clone(),
                            source: "memories".to_owned(),
                            content,
                            updated_at: Some(updated_at),
                        });
                    }
                } else {
                    let legacy = crate::memory::MemoryStore::new(self.hub_pool.clone());
                    let hits = legacy.search(thread, trimmed, limit).await?;
                    for hit in hits {
                        push_item(RecallItem {
                            id: format!("legacy_memory:{}", hit.id),
                            scope: scope.clone(),
                            source: "memories".to_owned(),
                            content: hit.content,
                            updated_at: Some(hit.updated_at),
                        });
                    }
                }
            }
            UnifiedScope::Owner => {
                let rows: Vec<(String, String, String)> = sqlx::query_as(
                    "SELECT id, content, updated_at
                       FROM memories
                      ORDER BY updated_at DESC
                      LIMIT ?",
                )
                .bind(VIEW_LIMIT_PER_SOURCE)
                .fetch_all(&self.hub_pool)
                .await?;
                for (id, content, updated_at) in rows {
                    if trimmed.is_empty() || matches_query(&content, &query_lower, &query_tokens) {
                        push_item(RecallItem {
                            id: format!("legacy_memory:{id}"),
                            scope: scope.clone(),
                            source: "memories".to_owned(),
                            content,
                            updated_at: Some(updated_at),
                        });
                    }
                }
            }
            UnifiedScope::Bot(_) | UnifiedScope::Project(_) => {}
        }

        results.truncate(limit);
        Ok(results)
    }

    /// Serializes on `scope`'s mutex, atomically writes `new_content` to `path`, runs `db_op`,
    /// and restores the pre-update file snapshot (or deletes a newly created file) if `db_op`
    /// returns an error.
    pub async fn update_persona_with_rollback<F, Fut, T>(
        &self,
        scope: &UnifiedScope,
        path: &Path,
        new_content: &str,
        db_op: F,
    ) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mutex = self.scope_lock(scope);
        update_persona_under_lock(mutex, path, new_content, db_op).await
    }
}

/// Atomically writes `new_content` to `path`, executes `db_op`, and restores the original file
/// snapshot (or removes a newly created file) if `db_op` fails. Serializes concurrent updates to
/// the same path via a `BotSlot`-scoped mutex.
pub async fn update_persona_with_rollback<F, Fut, T>(
    path: &Path,
    new_content: &str,
    db_op: F,
) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let key = format!("file:{}", path.display());
    let mutex = scope_mutex_for_key(&key);
    update_persona_under_lock(mutex, path, new_content, db_op).await
}

async fn update_persona_under_lock<F, Fut, T>(
    mutex: Arc<Mutex<()>>,
    path: &Path,
    new_content: &str,
    db_op: F,
) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let _guard = mutex.lock().await;
    let target = path.to_path_buf();
    let payload = new_content.as_bytes().to_vec();

    // Step 1: snapshot existing contents (if any) and atomically write new contents.
    let snapshot: Option<Vec<u8>> =
        crate::running_bot::spawn_blocking(move || -> std::io::Result<Option<Vec<u8>>> {
            let previous = match std::fs::read(&target) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            atomic_write_file(&target, &payload)?;
            Ok(previous)
        })
        .await
        .map_err(|error| HubError::message(format!("persona file write task failed: {error}")))?
        .map_err(HubError::Io)?;

    // Step 2: run the paired DB update; compensate on failure.
    match db_op().await {
        Ok(value) => Ok(value),
        Err(db_err) => {
            let restore_path = path.to_path_buf();
            let rollback = crate::running_bot::spawn_blocking(move || -> std::io::Result<()> {
                match snapshot {
                    Some(original) => atomic_write_file(&restore_path, &original),
                    None => match std::fs::remove_file(&restore_path) {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(error),
                    },
                }
            })
            .await;
            match rollback {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::error!(
                        path = %path.display(),
                        %error,
                        "compensating rollback of persona file failed after DB error"
                    );
                }
                Err(error) => {
                    tracing::error!(
                        path = %path.display(),
                        %error,
                        "compensating rollback task failed after DB error"
                    );
                }
            }
            Err(db_err)
        }
    }
}

fn atomic_write_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("persona");
    let staged = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    if let Err(error) = std::fs::write(&staged, bytes) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&staged, path) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    Ok(())
}

async fn table_exists(pool: &SqlitePool, name: &str) -> Result<bool> {
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    Ok(exists.is_some())
}

fn summarize_title(content: &str, fallback: &str) -> String {
    let first = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(fallback);
    if first.chars().count() > 80 {
        format!("{}...", first.chars().take(77).collect::<String>())
    } else {
        first.to_owned()
    }
}

fn matches_query(haystack: &str, query_lower: &str, query_tokens: &HashSet<String>) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    if haystack.to_lowercase().contains(query_lower) {
        return true;
    }
    if query_tokens.is_empty() {
        return false;
    }
    keywords(haystack)
        .into_iter()
        .any(|token| query_tokens.contains(&token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::now_rfc3339;
    use crate::supervisor::owner_memory::{MemoryKind, NewMemory};
    use crate::sync::{put_memory, MemoryWriteInput};

    #[tokio::test]
    async fn unified_recall_and_views_aggregate_all_stores_without_legacy_write_through() {
        let hub = crate::storage::memory().await.unwrap();
        let store = MemoryStore::in_memory().await.unwrap();
        let facade = MemoryFacade::new(hub.clone(), store.clone());

        // 1. Synced memories (`all_projects` + `project` + `thread`)
        put_memory(
            &store,
            MemoryWriteInput {
                memory_id: Some("sync-global-1".into()),
                scope: MemoryScope::AllProjects,
                project_binding: None,
                thread_id: None,
                content: "Always deploy ferryx builds on remote hosts".into(),
                origin_host_id: "host-a".into(),
                edited_by_user: true,
            },
        )
        .await
        .unwrap();
        put_memory(
            &store,
            MemoryWriteInput {
                memory_id: Some("sync-proj-1".into()),
                scope: MemoryScope::Project,
                project_binding: Some("repo/ferryx".into()),
                thread_id: None,
                content: "ferryx uses libghostty-vt for terminal rendering".into(),
                origin_host_id: "host-a".into(),
                edited_by_user: true,
            },
        )
        .await
        .unwrap();
        put_memory(
            &store,
            MemoryWriteInput {
                memory_id: Some("sync-thread-1".into()),
                scope: MemoryScope::Thread,
                project_binding: None,
                thread_id: Some("thr-1".into()),
                content: "thread thr-1 tracks deploy checklist".into(),
                origin_host_id: "host-a".into(),
                edited_by_user: false,
            },
        )
        .await
        .unwrap();

        // 2. Owner memory
        owner_memory::remember(
            &hub,
            NewMemory {
                kind: MemoryKind::Preference,
                text: "Prefer short deploy checklists for ferryx releases",
                source: owner_memory::SOURCE_OWNER,
                source_ref: "msg-1",
                project_id: None,
            },
        )
        .await
        .unwrap();
        owner_memory::remember(
            &hub,
            NewMemory {
                kind: MemoryKind::Fact,
                text: "ferryx remote builds use sccache",
                source: owner_memory::SOURCE_OWNER,
                source_ref: "msg-2",
                project_id: Some("repo/ferryx"),
            },
        )
        .await
        .unwrap();

        // 3. Project memory injection
        sqlx::query(
            "INSERT INTO supervisor_project_memory_injection(repo_identity, enabled, updated_at)
             VALUES (?, 1, ?)",
        )
        .bind("repo/ferryx")
        .bind(now_rfc3339())
        .execute(&hub)
        .await
        .unwrap();

        // 4. Supervisor lesson
        sqlx::query(
            "INSERT INTO supervisor_lessons
                (id, domain, project, rule, rationale, keywords, evidence_ref, state, created_at, updated_at)
             VALUES ('les-1', 'goal', 'repo/ferryx', 'Run ferryx tests remotely',
                     'Avoid local cargo builds on laptop', 'ferryx remote cargo', 'ev-1', 'effective', ?, ?)",
        )
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .execute(&hub)
        .await
        .unwrap();

        // 5. Legacy `memories` row
        let legacy = crate::memory::MemoryStore::new(hub.clone());
        let legacy_row = legacy
            .remember(
                "thr-1",
                "legacy note about deploy checklist",
                serde_json::json!({"tag": "scratch"}),
            )
            .await
            .unwrap();

        // Verify Owner scope views & recall
        let owner_views = facade.list_views(&UnifiedScope::Owner).await.unwrap();
        let owner_sources: HashSet<&str> = owner_views.iter().map(|v| v.source.as_str()).collect();
        assert!(owner_sources.contains("synced_memories"));
        assert!(owner_sources.contains("supervisor_owner_memory"));
        assert!(owner_sources.contains("supervisor_project_memory_injection"));
        assert!(owner_sources.contains("memories"));

        let legacy_view_id = format!("legacy_memory:{}", legacy_row.id);
        let legacy_content = facade
            .read_view(&UnifiedScope::Owner, &legacy_view_id)
            .await
            .unwrap();
        assert!(legacy_content.content.contains("deploy checklist"));

        // Verify Project scope views & recall aggregate synced, owner_memory, injection, and lessons
        let project_scope = UnifiedScope::Project("repo/ferryx".into());
        let project_views = facade.list_views(&project_scope).await.unwrap();
        let project_sources: HashSet<&str> =
            project_views.iter().map(|v| v.source.as_str()).collect();
        assert!(project_sources.contains("synced_memories"));
        assert!(project_sources.contains("supervisor_owner_memory"));
        assert!(project_sources.contains("supervisor_project_memory_injection"));
        assert!(project_sources.contains("supervisor_lessons"));

        let lesson_view = facade
            .read_view(&project_scope, "lesson:les-1")
            .await
            .unwrap();
        assert!(lesson_view.content.contains("Run ferryx tests remotely"));

        let project_recall = facade.recall(&project_scope, "ferryx", 20).await.unwrap();
        let recalled_sources: HashSet<&str> =
            project_recall.iter().map(|r| r.source.as_str()).collect();
        assert!(recalled_sources.contains("synced_memories"));
        assert!(recalled_sources.contains("supervisor_owner_memory"));
        assert!(recalled_sources.contains("supervisor_project_memory_injection"));
        assert!(recalled_sources.contains("supervisor_lessons"));

        // Verify Thread scope recall includes both thread synced memory and read-only legacy memory
        let thread_scope = UnifiedScope::Thread("thr-1".into());
        let thread_recall = facade
            .recall(&thread_scope, "deploy checklist", 20)
            .await
            .unwrap();
        let thread_sources: HashSet<&str> =
            thread_recall.iter().map(|r| r.source.as_str()).collect();
        assert!(thread_sources.contains("synced_memories"));
        assert!(thread_sources.contains("memories"));

        // Legacy `memories` MUST NOT be written through into `synced_memories`.
        let all_synced = query_memories(&store, &MemoryQuery::default())
            .await
            .unwrap();
        assert_eq!(all_synced.len(), 3);
        assert!(all_synced
            .iter()
            .all(|m| !m.content.contains("legacy note about deploy checklist")));
    }

    #[tokio::test]
    async fn read_view_rejects_path_traversal_and_cross_scope_ids() {
        let hub = crate::storage::memory().await.unwrap();
        let store = MemoryStore::in_memory().await.unwrap();
        let facade = MemoryFacade::new(hub.clone(), store.clone());

        put_memory(
            &store,
            MemoryWriteInput {
                memory_id: Some("proj-a-mem".into()),
                scope: MemoryScope::Project,
                project_binding: Some("repo/alpha".into()),
                thread_id: None,
                content: "alpha secret project note".into(),
                origin_host_id: "host-a".into(),
                edited_by_user: true,
            },
        )
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO supervisor_lessons
                (id, domain, project, rule, rationale, keywords, evidence_ref, state, created_at, updated_at)
             VALUES ('les-alpha', 'goal', 'repo/alpha', 'Alpha rule', 'Alpha rationale', 'alpha', 'ev-a', 'effective', ?, ?)",
        )
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .execute(&hub)
        .await
        .unwrap();

        let alpha = UnifiedScope::Project("repo/alpha".into());
        let beta = UnifiedScope::Project("repo/beta".into());

        // Allowed in its own scope.
        assert!(facade.read_view(&alpha, "synced:proj-a-mem").await.is_ok());
        assert!(facade.read_view(&alpha, "lesson:les-alpha").await.is_ok());

        // Cross-scope access MUST be rejected by allowlist.
        for forbidden in [
            "synced:proj-a-mem",
            "lesson:les-alpha",
            "../../etc/passwd",
            "synced:../proj-a-mem",
            "unknown:proj-a-mem",
            "",
        ] {
            let err = facade
                .read_view(&beta, forbidden)
                .await
                .expect_err("non-allowlisted view id must be rejected");
            assert!(
                err.to_string().contains("MEMORY_VIEW_FORBIDDEN"),
                "expected MEMORY_VIEW_FORBIDDEN for {forbidden:?}, got {err}"
            );
        }
    }

    #[tokio::test]
    async fn update_persona_with_rollback_restores_original_file_on_db_failure() {
        let dir = crate::test_dirs::ShortDir::new("persona-rb");
        let existing = dir.join("persona.md");
        std::fs::write(&existing, "original persona v1\n").unwrap();

        // Failing DB op must restore original file contents.
        let err = update_persona_with_rollback(&existing, "mutated persona v2\n", || async {
            Err::<(), HubError>(HubError::message("simulated sqlite failure"))
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("simulated sqlite failure"));
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "original persona v1\n"
        );

        // Failing DB op on a brand-new file must remove it on rollback.
        let brand_new = dir.join("fresh-persona.md");
        assert!(!brand_new.exists());
        let hub = crate::storage::memory().await.unwrap();
        let store = MemoryStore::in_memory().await.unwrap();
        let facade = MemoryFacade::new(hub, store);
        let err = facade
            .update_persona_with_rollback(
                &UnifiedScope::Bot(SupervisorId::default()),
                &brand_new,
                "new persona content\n",
                || async { Err::<(), HubError>(HubError::message("db write aborted")) },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("db write aborted"));
        assert!(
            !brand_new.exists(),
            "brand-new file must be deleted on rollback"
        );

        // Successful DB op commits the new file contents cleanly.
        let value = facade
            .update_persona_with_rollback(
                &UnifiedScope::Owner,
                &existing,
                "committed persona v3\n",
                || async { Ok::<_, HubError>(42_u32) },
            )
            .await
            .unwrap();
        assert_eq!(value, 42);
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "committed persona v3\n"
        );
    }
}
