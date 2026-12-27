//! Owner memory requests over hub storage, the same whatever harness is the core.
//!
//! The hub stores what it knows about its owner ([`super::owner_memory`]) and, per request,
//! its provenance: the original owner message, its adapter and source message id, and the
//! receipt it produced (`supervisor_memory_sources`, 0023). A receipt id is the memory's id.
//!
//! - `teach` stores one owner-authored item, idempotent by the source id
//!   `<adapter>:<requestId>`; with `replaces` it replaces that receipt. A project-scoped item
//!   names the project by its repository identity, never a host path, so it applies in every
//!   worktree and on every host of the project.
//! - `forget` removes a memory and records the suppression, so replaying or re-importing old
//!   text never stores it again. Teaching it again lifts the suppression.
//! - Owner-authored channel text is appended to the durable owner-message log
//!   ([`queue_owner_text`], state [`super::owner_memory::QUEUED`]) without its task-only lines
//!   ([`split_task_only`]) and never with quoted, forwarded, worker or supervisor text: callers
//!   pass only what the authenticated owner wrote. No engine turn is made per message: the log
//!   is learned in batches by [`super::owner_memory::digest_if_due`], and a stated standing
//!   preference is stored in owner memory at once. [`ingest`] still sends one text directly
//!   (an explicit, single learning request).
//! - A task-only exception is task context for one goal: it is appended to that goal's
//!   instruction and never reaches learning.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::core_agent::SupervisorCore;
use super::memory_import::looks_like_secret;
use super::owner_memory::{self, MemoryKind, NewMemory, SOURCE_OWNER};
use super::request::{RequestContext, RequestFailure};
use super::{identity_of, ChannelProvider, SupervisorError, SupervisorIdentity};
use crate::supervisor::fault::SupervisorFault;

/// How long one learning turn on the core may take.
const LEARN_DEADLINE: Duration = Duration::from_secs(120);

/// The owner memory requests [`OwnerMemory::memory_request`] answers.
pub const OWNER_MEMORY_REQUESTS: [&str; 3] = ["memory_receipts", "memory_forget", "memory_correct"];

/// Why an owner memory request did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryRequestError {
    /// Refused with a typed code (`receipt_not_found`, `invalid_request`, ...). Not retried.
    Refused { code: String, message: String },
    /// The memory could not be reached.
    Fault(SupervisorFault),
}

impl std::fmt::Display for MemoryRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { code, message } => write!(formatter, "{code}: {message}"),
            Self::Fault(fault) => write!(formatter, "{}: {fault}", fault.code()),
        }
    }
}

/// What an owner ingest did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    Learned {
        reply: String,
    },
    /// The source message was already ingested; nothing was sent.
    Duplicate,
}

/// Owner memory as the hub's request service and digest use it.
#[async_trait]
pub trait OwnerMemory: Send + Sync {
    /// One of [`OWNER_MEMORY_REQUESTS`].
    async fn memory_request(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError>;
    /// Authenticated owner-authored text for learning, once per source message.
    async fn ingest_owner_text(
        &self,
        source_message_id: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault>;
}

/// Owner memory in hub storage; learning turns run on the configured core.
pub struct HubMemory {
    pool: SqlitePool,
}

impl HubMemory {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub fn shared(pool: SqlitePool) -> Arc<dyn OwnerMemory> {
        Arc::new(Self::new(pool))
    }

    /// Stores what the owner said to remember; returns the receipt id and whether it is new.
    async fn teach_text(
        &self,
        source_id: &str,
        text: &str,
    ) -> Result<(String, bool), MemoryRequestError> {
        let text = text.trim();
        if text.is_empty() || looks_like_secret(text) {
            return Err(refused(
                "invalid_request",
                "empty or credential-shaped text is never stored",
            ));
        }
        let text: String = text.chars().take(owner_memory::MAX_TEXT_CHARS).collect();
        owner_memory::allow_again(&self.pool, &text)
            .await
            .map_err(storage)?;
        let kind = if owner_memory::is_preference(&text) {
            MemoryKind::Preference
        } else {
            MemoryKind::Fact
        };
        let item = NewMemory {
            kind,
            text: &text,
            source: SOURCE_OWNER,
            source_ref: source_id,
            project_id: None,
        };
        let new = owner_memory::remember(&self.pool, item)
            .await
            .map_err(storage)?;
        Ok((owner_memory::memory_id(&text), new))
    }

    async fn forget_receipt(&self, receipt_id: &str) -> Result<bool, MemoryRequestError> {
        owner_memory::forget(&self.pool, receipt_id)
            .await
            .map_err(storage)?
            .ok_or_else(|| refused("receipt_not_found", "no memory has this id"))
    }
}

fn refused(code: &str, message: &str) -> MemoryRequestError {
    MemoryRequestError::Refused {
        code: code.to_owned(),
        message: message.to_owned(),
    }
}

fn storage(error: SupervisorError) -> MemoryRequestError {
    refused("memory_storage_failed", &error.to_string())
}

fn field<'a>(data: &'a Value, name: &str) -> Result<&'a str, MemoryRequestError> {
    data.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| refused("invalid_request", &format!("{name} is required")))
}

#[async_trait]
impl OwnerMemory for HubMemory {
    async fn memory_request(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError> {
        match name {
            "memory_receipts" if data["action"] == "teach" => {
                let (id, new) = self
                    .teach_text(field(&data, "sourceId")?, field(&data, "text")?)
                    .await?;
                Ok(json!({"receipt": {"receiptId": id, "state": "active"}, "changed": new}))
            }
            "memory_receipts" if data["action"] == "list" => {
                let limit = data["limit"].as_i64().unwrap_or(100);
                let receipts: Vec<Value> = owner_memory::newest(&self.pool, limit)
                    .await
                    .map_err(storage)?
                    .into_iter()
                    .map(|(id, kind, text)| {
                        json!({"receiptId": id, "state": "active", "kind": kind, "text": text})
                    })
                    .collect();
                Ok(json!({ "receipts": receipts }))
            }
            "memory_forget" => {
                let id = field(&data, "receiptId")?;
                let changed = self.forget_receipt(id).await?;
                Ok(json!({"receipt": {"receiptId": id, "state": "forgotten"}, "changed": changed}))
            }
            "memory_correct" => {
                let old = field(&data, "receiptId")?;
                let (id, _) = self
                    .teach_text(field(&data, "sourceId")?, field(&data, "replacement")?)
                    .await?;
                if id != old {
                    self.forget_receipt(old).await?;
                }
                Ok(json!({
                    "receipt": {"receiptId": id, "state": "active"},
                    "changed": id != old,
                    "corrected": old,
                }))
            }
            _ => Err(refused("invalid_request", "not an owner memory request")),
        }
    }

    async fn ingest_owner_text(
        &self,
        _source_message_id: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault> {
        let core = super::core_agent::installed().ok_or_else(|| {
            SupervisorFault::not_running("no supervisor core is running in this process")
        })?;
        let reply = crate::usage::with_role("owner_ingest", core.decide(text, LEARN_DEADLINE))
            .await
            .map_err(|error| SupervisorFault::provider(&error.to_string()))?;
        Ok(IngestOutcome::Learned { reply })
    }
}

/// Most memories one recall returns.
const RECALL_LIMIT: usize = 20;

/// An owner-memory operation a core's tools ask for in the owner's turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryCall {
    Remember {
        text: String,
        replaces: Option<String>,
    },
    Forget {
        memory_id: String,
    },
    /// What matches `query`, or the newest memories without one.
    Recall {
        query: Option<String>,
    },
}

/// Runs a tool's [`MemoryCall`] against hub storage.
pub async fn handle_call(pool: &SqlitePool, call: MemoryCall) -> Result<Value, MemoryRequestError> {
    let memory = HubMemory::new(pool.clone());
    match call {
        MemoryCall::Remember { text, replaces } => {
            let source = format!("tool:{}", owner_memory::memory_id(&text));
            let (name, data) = match replaces {
                None => (
                    "memory_receipts",
                    json!({"action": "teach", "sourceId": source, "text": text}),
                ),
                Some(receipt) => (
                    "memory_correct",
                    json!({"sourceId": source, "receiptId": receipt, "replacement": text}),
                ),
            };
            memory.memory_request(name, data).await
        }
        MemoryCall::Forget { memory_id } => {
            let changed = memory.forget_receipt(&memory_id).await?;
            Ok(json!({"memoryId": memory_id, "forgotten": true, "changed": changed}))
        }
        MemoryCall::Recall { query } => {
            let found: Vec<Value> = match query {
                Some(query) => {
                    owner_memory::relevant(pool, &[&query], None, RECALL_LIMIT, 1)
                        .await
                        .map_err(storage)?
                        .into_iter()
                        .map(|line| {
                            json!({"memoryId": line.memory_id, "kind": line.kind, "text": line.text})
                        })
                        .collect()
                }
                None => owner_memory::newest(pool, RECALL_LIMIT as i64)
                    .await
                    .map_err(storage)?
                    .into_iter()
                    .map(|(id, kind, text)| json!({"memoryId": id, "kind": kind, "text": text}))
                    .collect(),
            };
            Ok(json!({ "memories": found }))
        }
    }
}

/// No owner memory is reachable from this process (the MCP server and CLI serve none).
pub const MEMORY_UNAVAILABLE: &str = "MEMORY_UNAVAILABLE";
/// A forget or correction could not remove every restatement; the receipt stays open (409).
pub const MEMORY_CONTENT_RETAINED: &str = "MEMORY_CONTENT_RETAINED";
/// A memory request was refused with a code the hub does not map.
pub const MEMORY_REFUSED: &str = "MEMORY_REFUSED";

/// Line prefixes an owner uses to mark text as an exception for this one task. Such a line is
/// task context only: it is never sent to learning. Inbound parsing is language-tolerant: every
/// form is accepted whatever the owner's configured language.
pub const TASK_ONLY_PREFIXES: [&str; 6] = [
    "once:",
    "this time only:",
    "just this once:",
    "for this task only:",
    "이번만:",
    "이번 작업만:",
];

/// Longest list the engine serves in one read.
const LIST_LIMIT_MAX: u64 = 1000;

/// `teach` payload. `replaces` names a receipt this item corrects (`memory_correct`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TeachPayload {
    pub text: String,
    #[serde(default)]
    pub replaces: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// `forget` payload. `memoryId` is the mhc receipt id.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ForgetPayload {
    pub memory_id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Splits owner text into what may be learned and its task-only lines. A line whose start
/// (case-insensitive, after whitespace) is one of [`TASK_ONLY_PREFIXES`] is task-only; the
/// prefix is removed from the task-only text.
pub fn split_task_only(text: &str) -> (String, Vec<String>) {
    let mut learnable = Vec::new();
    let mut once = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let lower = trimmed.to_lowercase();
        match TASK_ONLY_PREFIXES
            .iter()
            .find(|prefix| lower.starts_with(*prefix))
        {
            Some(prefix) => {
                // The prefixes are ASCII or whole Hangul syllables; lowercasing keeps byte
                // lengths of both, so the prefix length indexes the original line.
                let rest = trimmed.get(prefix.len()..).unwrap_or("").trim();
                if !rest.is_empty() {
                    once.push(rest.to_owned());
                }
            }
            None => learnable.push(line),
        }
    }
    (learnable.join("\n").trim().to_owned(), once)
}

/// The worker instruction block of task-only exceptions, appended to one goal's instruction.
pub fn task_only_block(exceptions: &[String]) -> Option<String> {
    if exceptions.is_empty() {
        return None;
    }
    let mut block =
        String::from("One-time owner exception (this goal only; it is not a standing rule and is not remembered):");
    for exception in exceptions {
        block.push_str("\n- ");
        block.push_str(exception.trim());
    }
    Some(block)
}

fn memory(context: &RequestContext) -> Result<&Arc<dyn OwnerMemory>, RequestFailure> {
    context.memory.as_ref().ok_or_else(|| {
        RequestFailure::new(
            MEMORY_UNAVAILABLE,
            "no native supervisor memory engine runs in this process; nothing was changed",
        )
    })
}

async fn owner(pool: &SqlitePool, principal: &str) -> Result<SupervisorIdentity, RequestFailure> {
    identity_of(pool, principal).await?.ok_or_else(|| {
        RequestFailure::new(
            "UNAUTHORIZED",
            format!("{principal} is not the supervisor's owner"),
        )
    })
}

/// The project's repository identity, when the caller's supervisor owns it.
async fn project_identity(
    pool: &SqlitePool,
    identity: &SupervisorIdentity,
    project_id: &str,
) -> Result<String, RequestFailure> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT supervisor_id, repo_identity FROM supervisor_projects WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    match row {
        None => Err(RequestFailure::new(
            "NOT_FOUND",
            format!("project {project_id} not found"),
        )),
        Some((supervisor, _)) if supervisor != identity.supervisor_id => Err(RequestFailure::new(
            "FORBIDDEN",
            format!("project {project_id} belongs to another owner"),
        )),
        Some((_, repo_identity)) => Ok(repo_identity),
    }
}

fn engine_failure(error: MemoryRequestError) -> RequestFailure {
    match error {
        MemoryRequestError::Fault(fault) => RequestFailure::new(fault.code(), fault.to_string()),
        MemoryRequestError::Refused { code, message } => {
            let mapped = match code.as_str() {
                "invalid_request" => "INVALID_REQUEST",
                "receipt_not_found" => "NOT_FOUND",
                "source_conflict" => "REQUEST_CONFLICT",
                "receipt_closed" => MEMORY_REFUSED,
                "memory_content_retained" => MEMORY_CONTENT_RETAINED,
                "memory_write_denied"
                | "memory_unavailable"
                | "memory_write_failed"
                | "memory_storage_failed" => MEMORY_UNAVAILABLE,
                _ => MEMORY_REFUSED,
            };
            RequestFailure::new(mapped, format!("{code}: {message}"))
        }
    }
}

/// The fields of one `supervisor_memory_sources` row.
struct Provenance<'a> {
    source_id: &'a str,
    identity: &'a SupervisorIdentity,
    adapter: ChannelProvider,
    source_message_id: &'a str,
    action: &'a str,
    project_id: Option<&'a str>,
    body: &'a str,
    target: Option<&'a str>,
}

/// One provenance row, inserted once per source id. A replay with the same body is the same
/// request; a different body under the same source id is `REQUEST_CONFLICT` (409).
async fn provenance(pool: &SqlitePool, row: Provenance<'_>) -> Result<(), RequestFailure> {
    let Provenance {
        source_id,
        identity,
        adapter,
        source_message_id,
        action,
        project_id,
        body,
        target,
    } = row;
    let hash =
        crate::usage::sha256_hex(&format!("{action}\u{0}{}\u{0}{body}", target.unwrap_or("")));
    let now = crate::storage::now_rfc3339();
    sqlx::query(
        "INSERT INTO supervisor_memory_sources(source_id, supervisor_id, owner_principal,
            source_adapter, source_message_id, action, project_id, body, body_sha256,
            target_receipt_id, state, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)
         ON CONFLICT(source_id) DO NOTHING",
    )
    .bind(source_id)
    .bind(&identity.supervisor_id)
    .bind(&identity.owner_principal)
    .bind(adapter.as_str())
    .bind(source_message_id)
    .bind(action)
    .bind(project_id)
    .bind(body)
    .bind(&hash)
    .bind(target)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    let stored: String =
        sqlx::query_scalar("SELECT body_sha256 FROM supervisor_memory_sources WHERE source_id = ?")
            .bind(source_id)
            .fetch_one(pool)
            .await?;
    if stored != hash {
        return Err(RequestFailure::new(
            "REQUEST_CONFLICT",
            format!("source {source_id} was already used for another memory request"),
        ));
    }
    Ok(())
}

async fn settle(
    pool: &SqlitePool,
    source_id: &str,
    receipt_id: Option<&str>,
    state: &str,
    error: Option<&str>,
) -> Result<(), RequestFailure> {
    sqlx::query(
        "UPDATE supervisor_memory_sources
            SET receipt_id = COALESCE(?, receipt_id), state = ?, last_error = ?, updated_at = ?
          WHERE source_id = ?",
    )
    .bind(receipt_id)
    .bind(state)
    .bind(error)
    .bind(crate::storage::now_rfc3339())
    .bind(source_id)
    .execute(pool)
    .await?;
    Ok(())
}

fn receipt_state(receipt: &Value) -> (Option<String>, String) {
    (
        receipt
            .get("receiptId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        receipt
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned(),
    )
}

/// The text the engine learns for a teach: the owner's words, scoped to the project's
/// repository identity when the request names a project.
fn scoped_text(text: &str, repo_identity: Option<&str>) -> String {
    match repo_identity {
        Some(repo) => format!("In project {repo}: {}", text.trim()),
        None => text.trim().to_owned(),
    }
}

/// `teach`: one owner-authored item, receipt-backed. With `replaces` it corrects that receipt.
pub async fn teach(
    pool: &SqlitePool,
    context: &RequestContext,
    request_id: &str,
    project_id: Option<&str>,
    payload: &TeachPayload,
) -> Result<Value, RequestFailure> {
    let identity = owner(pool, &context.principal).await?;
    let memory = memory(context)?;
    let (learnable, once) = split_task_only(&payload.text);
    if !once.is_empty() {
        return Err(RequestFailure::new(
            "INVALID_REQUEST",
            "a task-only exception is task context, never a memory; send it with the work instead",
        ));
    }
    let repo = match project_id {
        Some(project) => Some(project_identity(pool, &identity, project).await?),
        None => None,
    };
    let text = scoped_text(&learnable, repo.as_deref());
    let source_id = format!("{}:{request_id}", context.adapter);
    let action = if payload.replaces.is_some() {
        "correct"
    } else {
        "teach"
    };
    provenance(
        pool,
        Provenance {
            source_id: &source_id,
            identity: &identity,
            adapter: context.adapter,
            source_message_id: request_id,
            action,
            project_id,
            body: &text,
            target: payload.replaces.as_deref(),
        },
    )
    .await?;
    let answer = match &payload.replaces {
        None => {
            memory
                .memory_request(
                    "memory_receipts",
                    json!({"action": "teach", "sourceId": source_id, "text": text}),
                )
                .await
        }
        Some(receipt) => {
            let mut data =
                json!({"sourceId": source_id, "receiptId": receipt, "replacement": text});
            if let Some(reason) = &payload.reason {
                data["reason"] = json!(reason);
            }
            memory.memory_request("memory_correct", data).await
        }
    };
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            let failure = engine_failure(error);
            settle(pool, &source_id, None, "failed", Some(&failure.code)).await?;
            return Err(failure);
        }
    };
    let receipt = answer.get("receipt").cloned().unwrap_or(Value::Null);
    let (receipt_id, state) = receipt_state(&receipt);
    settle(pool, &source_id, receipt_id.as_deref(), &state, None).await?;
    let changed = answer
        .get("changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!({
        "action": "teach",
        "memory": {
            "state": state,
            "receiptId": receipt_id,
            "sourceMessageId": source_id,
            "duplicate": !changed,
            "replaces": payload.replaces,
            "corrected": answer.get("corrected"),
            "projectIdentity": repo,
        },
        "receipt": receipt,
    }))
}

/// `forget`: closes one receipt and suppresses replay of its content.
pub async fn forget(
    pool: &SqlitePool,
    context: &RequestContext,
    request_id: &str,
    payload: &ForgetPayload,
) -> Result<Value, RequestFailure> {
    let identity = owner(pool, &context.principal).await?;
    let memory = memory(context)?;
    let source_id = format!("{}:{request_id}", context.adapter);
    provenance(
        pool,
        Provenance {
            source_id: &source_id,
            identity: &identity,
            adapter: context.adapter,
            source_message_id: request_id,
            action: "forget",
            project_id: None,
            body: "",
            target: Some(&payload.memory_id),
        },
    )
    .await?;
    let mut data = json!({"sourceId": source_id, "receiptId": payload.memory_id});
    if let Some(reason) = &payload.reason {
        data["reason"] = json!(reason);
    }
    let answer = match memory.memory_request("memory_forget", data).await {
        Ok(answer) => answer,
        Err(error) => {
            let failure = engine_failure(error);
            settle(pool, &source_id, None, "failed", Some(&failure.code)).await?;
            return Err(failure);
        }
    };
    let receipt = answer.get("receipt").cloned().unwrap_or(Value::Null);
    let (receipt_id, state) = receipt_state(&receipt);
    settle(pool, &source_id, receipt_id.as_deref(), &state, None).await?;
    Ok(json!({
        "action": "forget",
        "memory": {
            "state": state,
            "receiptId": receipt_id,
            "sourceMessageId": source_id,
            "duplicate": !answer.get("changed").and_then(Value::as_bool).unwrap_or(false),
            "possibleRestatements": answer.get("possibleRestatements"),
        },
        "receipt": receipt,
    }))
}

/// The memory's receipts, each with the hub's provenance of the request that
/// produced it (adapter, source message id, original text) and of the request that closed it.
pub async fn receipts(
    pool: &SqlitePool,
    context: &RequestContext,
    limit: Option<u64>,
) -> Result<Value, RequestFailure> {
    owner(pool, &context.principal).await?;
    let memory = memory(context)?;
    let limit = limit.unwrap_or(100).clamp(1, LIST_LIMIT_MAX);
    let answer = memory
        .memory_request("memory_receipts", json!({"action": "list", "limit": limit}))
        .await
        .map_err(engine_failure)?;
    type Row = (
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
    );
    let mut listed = Vec::new();
    for receipt in answer
        .get("receipts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let receipt_id = receipt
            .get("receiptId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let sources: Vec<Row> = sqlx::query_as(
            "SELECT source_id, source_adapter, source_message_id, action, project_id, body, state,
                    created_at
               FROM supervisor_memory_sources WHERE receipt_id = ? ORDER BY created_at",
        )
        .bind(&receipt_id)
        .fetch_all(pool)
        .await?;
        let provenance: Vec<Value> = sources
            .into_iter()
            .map(
                |(source, adapter, message, action, project, body, state, at)| {
                    json!({"sourceId": source, "sourceAdapter": adapter, "sourceMessageId": message,
                    "action": action, "projectId": project, "text": body, "state": state,
                    "createdAt": at})
                },
            )
            .collect();
        let mut entry = receipt;
        if let Some(fields) = entry.as_object_mut() {
            fields.insert("provenance".into(), json!(provenance));
        }
        listed.push(entry);
    }
    Ok(json!({
        "receipts": listed,
        "identity": answer.get("identity"),
        "ingests": recent_ingests(pool, 50).await?,
    }))
}

/// Sends authenticated owner-authored channel text to owner ingest through `memory`.
pub async fn ingest(
    pool: &SqlitePool,
    memory: &dyn OwnerMemory,
    principal: &str,
    adapter: ChannelProvider,
    source_message_id: &str,
    project_id: Option<&str>,
    owner_text: &str,
) -> Value {
    ingest_with(
        pool,
        principal,
        adapter,
        source_message_id,
        project_id,
        owner_text,
        |source, text| async move {
            match memory.ingest_owner_text(&source, &text).await {
                Ok(outcome) => Ok(outcome == IngestOutcome::Duplicate),
                Err(fault) => Err(format!("{}: {fault}", fault.code())),
            }
        },
    )
    .await
}

/// Sends authenticated owner-authored text to owner ingest with `send(source_id, text)`, once
/// per source message, recording its provenance. The caller passes only what the owner wrote
/// (no quoted, forwarded, worker or supervisor text). Task-only lines are removed first and
/// nothing is sent when nothing learnable is left. A source already ingested is not sent again,
/// so replaying an old message never re-teaches it. `send` answers whether the engine already
/// had it, or `"CODE: message"`. A failure is recorded on the provenance row and returned,
/// never silently dropped.
pub async fn ingest_with<F, Fut>(
    pool: &SqlitePool,
    principal: &str,
    adapter: ChannelProvider,
    source_message_id: &str,
    project_id: Option<&str>,
    owner_text: &str,
    send: F,
) -> Value
where
    F: FnOnce(String, String) -> Fut,
    Fut: std::future::Future<Output = Result<bool, String>>,
{
    let (learnable, once) = split_task_only(owner_text);
    if learnable.is_empty() {
        return json!({"state": "skipped", "taskOnlyLines": once.len()});
    }
    let identity = match owner(pool, principal).await {
        Ok(identity) => identity,
        Err(failure) => return json!({"state": "refused", "code": failure.code}),
    };
    // A project-bound message is learned for the project's repository identity, never for a
    // checkout path, so it applies in every worktree and on every host of the project.
    let repo = match project_id {
        Some(project) => project_identity(pool, &identity, project).await.ok(),
        None => None,
    };
    let learnable = scoped_text(&learnable, repo.as_deref());
    let source_id = format!("{adapter}:{source_message_id}");
    if let Err(failure) = provenance(
        pool,
        Provenance {
            source_id: &source_id,
            identity: &identity,
            adapter,
            source_message_id,
            action: "ingest",
            project_id,
            body: &learnable,
            target: None,
        },
    )
    .await
    {
        return json!({"state": "refused", "code": failure.code});
    }
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM supervisor_memory_sources WHERE source_id = ?")
            .bind(&source_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    if state.as_deref() == Some("ingested") {
        return json!({"state": "ingested", "sourceId": source_id, "duplicate": true, "taskOnlyLines": once.len()});
    }
    let outcome = send(source_id.clone(), learnable).await;
    let (state, code) = match &outcome {
        Ok(_) => ("ingested", None),
        Err(error) => (
            "failed",
            Some(
                error
                    .split(':')
                    .next()
                    .unwrap_or("MEMORY_REFUSED")
                    .trim()
                    .to_owned(),
            ),
        ),
    };
    if let Err(failure) = settle(pool, &source_id, None, state, code.as_deref()).await {
        tracing::warn!(code = %failure.code, "owner ingest provenance was not updated");
    }
    match outcome {
        Ok(duplicate) => {
            json!({"state": "ingested", "sourceId": source_id, "duplicate": duplicate, "taskOnlyLines": once.len()})
        }
        Err(error) => {
            tracing::warn!(%error, "owner message was not ingested");
            json!({"state": "failed", "sourceId": source_id, "code": code, "error": error})
        }
    }
}

/// Appends authenticated owner-authored text to the owner-message log for the next digest,
/// once per source message, with its provenance: no engine call. Task-only lines are removed
/// first and nothing is queued when nothing learnable is left. A source already queued or
/// ingested is a duplicate and changes nothing, so replaying an old message never re-teaches
/// it; a source whose earlier ingest failed is queued again. Text that states a standing
/// preference ([`super::owner_memory::is_preference`]) is also stored in owner memory now.
pub async fn queue_owner_text(
    pool: &SqlitePool,
    principal: &str,
    adapter: ChannelProvider,
    source_message_id: &str,
    project_id: Option<&str>,
    owner_text: &str,
) -> Value {
    let (learnable, once) = split_task_only(owner_text);
    if learnable.is_empty() {
        return json!({"state": "skipped", "taskOnlyLines": once.len()});
    }
    let identity = match owner(pool, principal).await {
        Ok(identity) => identity,
        Err(failure) => return json!({"state": "refused", "code": failure.code}),
    };
    let repo = match project_id {
        Some(project) => project_identity(pool, &identity, project).await.ok(),
        None => None,
    };
    let learnable = scoped_text(&learnable, repo.as_deref());
    let source_id = format!("{adapter}:{source_message_id}");
    if let Err(failure) = provenance(
        pool,
        Provenance {
            source_id: &source_id,
            identity: &identity,
            adapter,
            source_message_id,
            action: "ingest",
            project_id,
            body: &learnable,
            target: None,
        },
    )
    .await
    {
        return json!({"state": "refused", "code": failure.code});
    }
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM supervisor_memory_sources WHERE source_id = ?")
            .bind(&source_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    if matches!(
        state.as_deref(),
        Some("ingested") | Some(super::owner_memory::QUEUED)
    ) {
        return json!({"state": state, "sourceId": source_id, "duplicate": true, "taskOnlyLines": once.len()});
    }
    // The preference is stored before the log row is queued, so a queued row means its
    // preference (if any) is already owner memory.
    let mut preference = false;
    if super::owner_memory::is_preference(&learnable) {
        let item = super::owner_memory::NewMemory {
            kind: super::owner_memory::MemoryKind::Preference,
            text: &learnable,
            source: super::owner_memory::SOURCE_OWNER,
            source_ref: &source_id,
            project_id,
        };
        match super::owner_memory::remember(pool, item).await {
            Ok(_) => preference = true,
            Err(error) => tracing::warn!(%error, "an owner preference was not stored"),
        }
    }
    if let Err(failure) = settle(pool, &source_id, None, super::owner_memory::QUEUED, None).await {
        return json!({"state": "failed", "sourceId": source_id, "code": failure.code});
    }
    json!({"state": super::owner_memory::QUEUED, "sourceId": source_id, "duplicate": false,
        "preference": preference, "taskOnlyLines": once.len()})
}

/// The queued owner-message log, oldest first: `(source id, body)`.
pub async fn queued_owner_text(pool: &SqlitePool) -> Result<Vec<(String, String)>, RequestFailure> {
    Ok(sqlx::query_as(
        "SELECT source_id, body FROM supervisor_memory_sources
          WHERE action = 'ingest' AND state = ? ORDER BY created_at, rowid",
    )
    .bind(super::owner_memory::QUEUED)
    .fetch_all(pool)
    .await?)
}

/// Whether text that arrived through `adapter` may teach. Only adapters that authenticate the
/// owner outside every worker pane learn: the desktop app, a paired phone, and the owner bindings
/// of messengers that declare it. MCP and the CLI are reachable from inside a worker's terminal, so
/// text arriving through them is never learned implicitly (an explicit `teach` still works
/// there, behind the daemon's pane gate).
pub fn learns_from(adapter: ChannelProvider) -> bool {
    matches!(adapter, ChannelProvider::DESKTOP | ChannelProvider::PHONE)
        || crate::chat::adapter::adapter_for(adapter.as_str())
            .is_some_and(|messenger| messenger.owner_words_teach())
}

/// Queues owner learning of one accepted request's owner text (a message, a submitted
/// request, a correction) and returns its receipt for the caller's answer: `queued` with the
/// source id, or `notLearned` with why. The text is appended to the owner-message log
/// ([`queue_owner_text`]) in its own task, so the owner's request never waits on it; no engine
/// turn is made for it (the next digest learns it).
pub fn learn_in_background(
    pool: &SqlitePool,
    context: &RequestContext,
    request_id: &str,
    project_id: Option<&str>,
    owner_text: &str,
) -> Value {
    if !learns_from(context.adapter) {
        return json!({"state": "notLearned", "reason": "adapter_not_owner_authenticated"});
    }
    let (learnable, once) = split_task_only(owner_text);
    if learnable.is_empty() {
        return json!({"state": "notLearned", "reason": "task_only", "taskOnlyLines": once.len()});
    }
    let pool = pool.clone();
    let principal = context.principal.clone();
    let adapter = context.adapter;
    let source = request_id.to_owned();
    let project = project_id.map(str::to_owned);
    let text = owner_text.to_owned();
    crate::running_bot::spawn(async move {
        queue_owner_text(
            &pool,
            &principal,
            adapter,
            &source,
            project.as_deref(),
            &text,
        )
        .await;
    });
    json!({"state": "queued", "sourceId": format!("{adapter}:{request_id}"), "taskOnlyLines": once.len()})
}

/// The text the owner taught explicitly, newest first, limited to `limit` rows (`teach`,
/// `correct`). Ingested owner messages are not taught text: what they teach reaches decisions
/// through owner memory ([`super::owner_memory::context_block`]). This is the provenance read of
/// the memory schema; nothing outside `memory.rs` reads its columns.
pub async fn taught_text(pool: &SqlitePool, limit: i64) -> Result<Vec<String>, RequestFailure> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM supervisor_memory_sources
          WHERE action IN ('teach','correct')
          ORDER BY created_at DESC, rowid DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The latest owner-ingest provenance rows (newest first): what was sent for learning, from
/// which message, and whether it arrived.
pub async fn recent_ingests(pool: &SqlitePool, limit: i64) -> Result<Vec<Value>, RequestFailure> {
    type Row = (
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        String,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT source_id, source_adapter, source_message_id, project_id, body, state, last_error,
                created_at
           FROM supervisor_memory_sources WHERE action = 'ingest'
          ORDER BY created_at DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(source, adapter, message, project, body, state, error, at)| {
            json!({"sourceId": source, "sourceAdapter": adapter, "sourceMessageId": message,
                "projectId": project, "text": body, "state": state, "error": error, "createdAt": at})
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_forgotten_memory_stays_forgotten_until_it_is_taught_again() {
        let pool = crate::storage::memory().await.unwrap();
        let remember = || MemoryCall::Remember {
            text: "Kim reviews the mobile builds.".to_owned(),
            replaces: None,
        };
        let taught = handle_call(&pool, remember()).await.unwrap();
        let id = taught["receipt"]["receiptId"].as_str().unwrap().to_owned();
        let forget = MemoryCall::Forget {
            memory_id: id.clone(),
        };
        handle_call(&pool, forget.clone()).await.unwrap();

        // Old text arriving again (a mirror pass, a digest) is not stored.
        let replayed = owner_memory::remember(
            &pool,
            NewMemory {
                kind: MemoryKind::Fact,
                text: "Kim reviews the mobile builds.",
                source: owner_memory::SOURCE_DIGEST,
                source_ref: "digest:x",
                project_id: None,
            },
        )
        .await
        .unwrap();
        assert!(!replayed);
        assert!(owner_memory::newest(&pool, 10).await.unwrap().is_empty());
        assert_eq!(handle_call(&pool, forget).await.unwrap()["changed"], false);

        handle_call(&pool, remember()).await.unwrap();
        assert_eq!(owner_memory::newest(&pool, 10).await.unwrap()[0].0, id);
    }

    #[test]
    fn task_only_prefixes_are_recognized_in_every_owner_language() {
        let text = "Remember the staging host.\nOnce: skip the e2e suite\n이번만: 커밋 생략";
        let expected = (
            "Remember the staging host.".to_owned(),
            vec!["skip the e2e suite".to_owned(), "커밋 생략".to_owned()],
        );
        assert_eq!(split_task_only(text), expected);
        let english = crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            split_task_only(text)
        });
        assert_eq!(english, expected);
    }
}
