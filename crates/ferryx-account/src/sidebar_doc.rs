//! One sidebar document per account: the projects every signed-in desktop lists, their order,
//! the collapsed project groups and the "show worktrees" choice. Writes are compare-and-set on a
//! revision; `GET ?afterRevision=<n>` parks until the revision moves so desktops see a change from
//! another machine without polling. The document names projects only by machine id plus that
//! machine's own workspace id: it never carries a local path or a git remote URL.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;

use super::service::{authenticate_user, parse_json, run_account_blocking, AccountState, ApiError};
use super::store::{now_secs, store_sqlite};

/// Largest request body the handler accepts; larger bodies answer `413 SIDEBAR_TOO_LARGE`.
pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;

/// Route body limit. It sits above [`MAX_DOCUMENT_BYTES`] so the handler, not the router-wide
/// limit, is what answers an oversize document, with a typed error.
pub const MAX_BODY_BYTES: usize = 80 * 1024;

pub const MAX_PROJECTS: usize = 400;
/// Folder names have no length cap in `derive_workspace_id`, so ids get a generous bound.
pub const MAX_ID_BYTES: usize = 1024;
pub const MAX_LABEL_BYTES: usize = 200;
pub const DOCUMENT_SCHEMA_VERSION: u32 = 1;

/// How long a `GET ?afterRevision=` waits for a change before answering `unchanged`. Below the
/// 30 s idle limits of the proxies in front of the relay.
pub const LONG_POLL: Duration = Duration::from_secs(25);

/// How often a parked GET re-reads the replica on a read-only standby, where no write happens
/// in this process and so nothing notifies the watch.
pub const STANDBY_RECHECK: Duration = Duration::from_secs(5);

const TABLE: &str = "account_sidebar_docs";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SidebarProject {
    pub key: String,
    pub machine_id: String,
    pub workspace_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SidebarDocument {
    pub schema_version: u32,
    pub projects: Vec<SidebarProject>,
    pub collapsed_keys: Vec<String>,
    pub show_worktrees: Option<bool>,
    pub imported_machines: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PutSidebar {
    pub expected_revision: i64,
    pub machine_id: String,
    pub document: SidebarDocument,
}

/// The stored document, or revision 0 with no document before the first write.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SidebarState {
    pub revision: i64,
    pub document: Option<SidebarDocument>,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "INVALID_SIDEBAR", message)
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "SIDEBAR_UNAVAILABLE",
        "this account store has no sidebar table yet",
    )
}

/// The workspace registry rule (`WorkspaceRegistry::validate_workspace_id`) plus no `~` and a
/// length bound. Unicode letters stay valid because `derive_workspace_id` keeps them.
fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_BYTES
        && !value.starts_with('-')
        && !value
            .chars()
            .any(|ch| matches!(ch, '/' | '\\' | '~') || ch.is_control() || ch.is_whitespace())
}

fn valid_remote_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl PutSidebar {
    fn validate(&self) -> Result<(), ApiError> {
        if self.expected_revision < 0 {
            return Err(invalid("expectedRevision must be nonnegative"));
        }
        if !valid_id(&self.machine_id) {
            return Err(invalid("machineId is not a valid machine id"));
        }
        self.document.validate()
    }
}

impl SidebarDocument {
    fn validate(&self) -> Result<(), ApiError> {
        if self.schema_version != DOCUMENT_SCHEMA_VERSION {
            return Err(invalid(format!(
                "schemaVersion must be {DOCUMENT_SCHEMA_VERSION}"
            )));
        }
        if self.projects.len() > MAX_PROJECTS {
            return Err(invalid(format!("at most {MAX_PROJECTS} projects")));
        }
        let mut keys = HashSet::with_capacity(self.projects.len());
        for project in &self.projects {
            if !valid_id(&project.machine_id) || !valid_id(&project.workspace_id) {
                return Err(invalid(
                    "project machineId and workspaceId must be nonempty ids without '/', '\\', '~', whitespace, control characters or a leading '-'",
                ));
            }
            if project.key != format!("{}/{}", project.machine_id, project.workspace_id) {
                return Err(invalid("project key must be machineId/workspaceId"));
            }
            if project.label.len() > MAX_LABEL_BYTES {
                return Err(invalid(format!(
                    "project label is at most {MAX_LABEL_BYTES} bytes"
                )));
            }
            if project
                .remote_hash
                .as_deref()
                .is_some_and(|hash| !valid_remote_hash(hash))
            {
                return Err(invalid("remoteHash must be 64 lowercase hex characters"));
            }
            if !keys.insert(project.key.as_str()) {
                return Err(invalid("project keys must be unique"));
            }
        }
        if self
            .collapsed_keys
            .iter()
            .any(|key| !keys.contains(key.as_str()))
        {
            return Err(invalid("collapsedKeys must name listed projects"));
        }
        if !self.imported_machines.iter().all(|id| valid_id(id)) {
            return Err(invalid("importedMachines must be machine ids"));
        }
        Ok(())
    }
}

fn current(conn: &Connection, user_id: &str) -> Result<SidebarState, ApiError> {
    // A read-only standby restored before v6 deliberately does not migrate on open.
    if !store_sqlite::codec::table_exists(conn, TABLE)? {
        return Err(unavailable());
    }
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT revision, body FROM account_sidebar_docs WHERE user_id = ?1",
            [user_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| ApiError::internal(format!("Failed to read sidebar document: {error}")))?;
    let Some((revision, body)) = row else {
        return Ok(SidebarState {
            revision: 0,
            document: None,
        });
    };
    let document = serde_json::from_str(&body).map_err(|error| {
        ApiError::internal(format!("Stored sidebar document is corrupt: {error}"))
    })?;
    Ok(SidebarState {
        revision,
        document: Some(document),
    })
}

fn compare_and_set(
    conn: &Connection,
    user_id: &str,
    request: PutSidebar,
) -> Result<SidebarState, ApiError> {
    let previous = current(conn, user_id)?;
    if request.expected_revision != previous.revision {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SIDEBAR_CONFLICT",
            "another device wrote a newer sidebar document",
        )
        .with_details(serde_json::json!({ "current": previous })));
    }
    let revision = previous
        .revision
        .checked_add(1)
        .ok_or_else(|| ApiError::internal("sidebar revision exhausted"))?;
    let body = serde_json::to_string(&request.document)
        .map_err(|error| ApiError::internal(format!("Failed to encode sidebar: {error}")))?;
    conn.execute(
        "INSERT INTO account_sidebar_docs (user_id, revision, body, updated_at, updated_by_machine)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(user_id) DO UPDATE SET revision = excluded.revision, body = excluded.body,
         updated_at = excluded.updated_at, updated_by_machine = excluded.updated_by_machine",
        params![user_id, revision, body, now_secs(), request.machine_id],
    )
    .map_err(|error| ApiError::internal(format!("Failed to write sidebar document: {error}")))?;
    Ok(SidebarState {
        revision,
        document: Some(request.document),
    })
}

/// A parked GET's subscription. Dropping it, including when the client disconnects and axum
/// drops the handler future, removes the account's watch entry once no reader is left.
struct SidebarPark {
    state: Arc<AccountState>,
    user_id: String,
    receiver: Option<watch::Receiver<i64>>,
}

impl SidebarPark {
    fn new(state: &Arc<AccountState>, user_id: &str) -> Self {
        Self {
            state: Arc::clone(state),
            user_id: user_id.to_string(),
            receiver: Some(state.subscribe_sidebar(user_id)),
        }
    }

    /// Resolves on the next notified write, or when the sender is dropped (account deletion or
    /// eviction from the bounded registry); either way the caller re-reads the store.
    async fn changed(&mut self) {
        if let Some(receiver) = self.receiver.as_mut() {
            let _ = receiver.changed().await;
        }
    }
}

impl Drop for SidebarPark {
    fn drop(&mut self) {
        drop(self.receiver.take());
        self.state.release_sidebar_watch(&self.user_id);
    }
}

fn after_revision(query: Option<&str>) -> Result<Option<i64>, ApiError> {
    let Some(query) = query else {
        return Ok(None);
    };
    let mut after = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if key == "afterRevision" {
            let revision = value
                .parse::<i64>()
                .ok()
                .filter(|revision| *revision >= 0)
                .ok_or_else(|| invalid("afterRevision must be a nonnegative integer"))?;
            after = Some(revision);
        }
    }
    Ok(after)
}

fn answer(state: SidebarState) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "revision": state.revision, "document": state.document }))
}

fn unchanged(revision: i64) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "unchanged": true, "revision": revision }))
}

/// The relay sits behind Cloudflare, so every sidebar answer, errors included, is `no-store`
/// and nothing answers `304`.
fn no_store(result: Result<Json<serde_json::Value>, ApiError>) -> Response {
    let mut response = match result {
        Ok(body) => body.into_response(),
        Err(error) => error.into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn read_state(state: &Arc<AccountState>, user_id: &str) -> Result<SidebarState, ApiError> {
    let dir = state.data_dir.clone();
    let user_id = user_id.to_string();
    run_account_blocking(move || store_sqlite::lease_read(&dir, |conn| current(conn, &user_id)))
        .await
}

async fn long_poll(
    state: Arc<AccountState>,
    headers: HeaderMap,
    query: Option<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let after = after_revision(query.as_deref())?;
    let auth_state = Arc::clone(&state);
    let (user, read_only) = run_account_blocking(move || {
        let user = authenticate_user(&auth_state, &headers)?;
        Ok((user, auth_state.is_read_only()))
    })
    .await?;
    // Subscribe before the first read: a write that commits after that read notifies only after
    // its commit, so it still wakes this park.
    let mut park = (after.is_some() && !read_only).then(|| SidebarPark::new(&state, &user.user_id));
    let stored = read_state(&state, &user.user_id).await?;
    let Some(after) = after else {
        return Ok(answer(stored));
    };
    if stored.revision != after {
        return Ok(answer(stored));
    }
    let deadline = Instant::now() + LONG_POLL;
    if let Some(park) = park.as_mut() {
        return tokio::select! {
            () = tokio::time::sleep_until(deadline) => Ok(unchanged(after)),
            () = park.changed() => Ok(answer(read_state(&state, &user.user_id).await?)),
        };
    }
    // A standby replica advances only through replication, which notifies nothing here.
    loop {
        let tick = (Instant::now() + STANDBY_RECHECK).min(deadline);
        tokio::time::sleep_until(tick).await;
        let stored = read_state(&state, &user.user_id).await?;
        if stored.revision != after {
            return Ok(answer(stored));
        }
        if tick >= deadline {
            return Ok(unchanged(after));
        }
    }
}

async fn write(
    state: Arc<AccountState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let auth_state = Arc::clone(&state);
    let user = run_account_blocking(move || authenticate_user(&auth_state, &headers)).await?;
    if body.len() > MAX_DOCUMENT_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "SIDEBAR_TOO_LARGE",
            format!("the sidebar request body is limited to {MAX_DOCUMENT_BYTES} bytes"),
        )
        .with_details(serde_json::json!({ "limit": MAX_DOCUMENT_BYTES })));
    }
    let request: PutSidebar = parse_json(body).await?;
    request.validate()?;
    let saved = run_account_blocking(move || {
        let saved = store_sqlite::lease_transaction(&state.data_dir, |tx| {
            compare_and_set(tx, &user.user_id, request)
        })?;
        // Only a committed write may wake parked readers. Notifying here, on the blocking
        // thread, still wakes them when the client drops the PUT after the commit.
        state.notify_sidebar(&user.user_id, saved.revision);
        Ok(saved)
    })
    .await?;
    Ok(answer(saved))
}

pub async fn get(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    no_store(long_poll(state, headers, query).await)
}

pub async fn put(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    no_store(write(state, headers, body).await)
}

#[cfg(test)]
#[path = "sidebar_doc_tests.rs"]
mod tests;
