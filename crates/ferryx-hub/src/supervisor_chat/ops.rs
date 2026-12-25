//! The supervisor chat contract: every operation any entry point (desktop IPC, a standby's
//! `supervisor/peer/chat`, the phone's device routes, the hub's own HTTP) can ask for, who asked,
//! the answers, the outbox entry and the event shapes. One dispatcher, [`run_op`], serves them all.
//!
//! Owning lanes (plan `goat-supervisor-lease-chat-ui`, rev 4): this file's *types* were frozen by
//! Task 1 and change only as a contract amendment through the integrator. The arm bodies belong
//! to lane 2 (threads, turns, events, harness list/upsert/delete, runtime stamps, the holder gate,
//! `install_machine_id`, `fail_interrupted_turns`), lane 3 (`discoverHarnesses`, through
//! [`crate::harness::discover_local_harnesses`]) and lane 4 (memory arms, through
//! [`crate::sync`]). `outboxList` and `outboxDiscard` are answered by the daemon's chat outbox
//! (`src-tauri/src/hub_runtime/chat_outbox.rs`, lane 5), never by the hub.
//!
//! Answers by op (camelCase JSON):
//!
//! | op | answer |
//! | --- | --- |
//! | `listThreads` | `{threads: SupervisorThread[]}` |
//! | `createThread`, `createChildThread` | `SupervisorThread` |
//! | `threadDetail` | `ThreadDetail` (`NOT_FOUND` when unknown) |
//! | `threadEvents` | `{events: SyncedSessionEvent[]}` |
//! | `sendTurn` | [`SendTurnResult`], or from a daemon that did not run it now a [`DeferredTurn`] |
//! | `listHarnesses` | `{harnesses: HarnessView[]}` |
//! | `discoverHarnesses` | [`crate::harness::HarnessDiscovery`] |
//! | `upsertHarness` | `{harness: HarnessView}` (refused `FORBIDDEN` for [`ChatCaller::Device`]) |
//! | `deleteHarness` | `{deleted, harnessId}` (refused `FORBIDDEN` for [`ChatCaller::Device`]) |
//! | `runtimeStamps` | `{stamps: RuntimeStamp[]}` |
//! | `queryMemories` | `{memories: SyncedMemory[]}`, from the daemon also `sync` (`hub.memorySync`) |
//! | `putMemory` | `{memory: SyncedMemory}` |
//! | `forgetMemory` | `{forgotten: true, memoryId}` (`NOT_FOUND` when unknown) |
//! | `outboxList` | [`OutboxList`] (daemon only) |
//! | `outboxDiscard` | `{discarded, requestId}` (daemon only) |
//! | `cancelTurn` | [`CancelTurnResult`] (handled by the daemon's live cancellation registry) |
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::{CreateThreadInput, SendTurnInput, ThreadListQuery};
use crate::error::HubError;
use crate::harness::{self, HarnessUpsert, PermissionMode};
use crate::storage::WriteTx;
use crate::supervisor::request::RequestFailure;
use crate::sync::{self, MemoryQuery, MemoryScope, MemoryStore, MemoryWriteInput};

/// A standby was asked to run something only the lease holder runs (409, names the holder).
pub const SUPERVISOR_STANDBY: &str = crate::holder::SUPERVISOR_STANDBY;
/// A `sendTurn` whose `requestId` is already running on the holder (409).
pub const TURN_IN_PROGRESS: &str = "TURN_IN_PROGRESS";
/// The daemon's chat outbox is at its entry or byte bound; nothing was queued (409).
pub const CHAT_OUTBOX_FULL: &str = "CHAT_OUTBOX_FULL";
/// A send with images while the holder is unreachable: images are never queued in the outbox,
/// so nothing was queued (409).
pub const CHAT_ATTACHMENTS_NOT_QUEUEABLE: &str = "CHAT_ATTACHMENTS_NOT_QUEUEABLE";

/// The machine id `RuntimeStamp.hostId` names when this hub runs unleased.
pub const UNLEASED_MACHINE_ID: &str = "local";

/// The desktop event every chat change reaches the desktop UI as.
pub const SUPERVISOR_CHAT_EVENT: &str = "supervisor_chat_event";
/// The `/api/v1/events` machine-socket frame type carrying a [`ChatEvent`] as its `payload`.
pub const SUPERVISOR_CHAT_FRAME: &str = "supervisorChat";

/// One supervisor chat operation. Tagged by `op`; every other field is camelCase.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ChatOp {
    ListThreads {
        #[serde(default)]
        query: ThreadListQuery,
    },
    CreateThread {
        input: CreateThreadInput,
    },
    CreateChildThread {
        parent_thread_id: String,
        input: CreateThreadInput,
    },
    ThreadDetail {
        thread_id: String,
    },
    ThreadEvents {
        thread_id: String,
        #[serde(default)]
        since_revision: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    SendTurn {
        thread_id: String,
        input: SendTurnInput,
    },
    ListHarnesses {},
    DiscoverHarnesses {},
    UpsertHarness {
        input: HarnessUpsert,
    },
    DeleteHarness {
        harness_id: String,
    },
    RuntimeStamps {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    QueryMemories {
        #[serde(default)]
        query: MemoryQuery,
    },
    PutMemory {
        input: PutMemoryInput,
    },
    ForgetMemory {
        memory_id: String,
    },
    /// This daemon's queued and failed sends (the daemon answers; the hub refuses it).
    OutboxList {},
    /// Drops one queued or failed send from this daemon's outbox.
    OutboxDiscard {
        request_id: String,
    },
    /// Cancels an in-flight turn on the holder.
    CancelTurn {
        thread_id: String,
        request_id: String,
    },
    /// Resumes a thread's live streaming frame buffer after `after_seq`.
    ResumeStream {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<u64>,
    },
    /// Lists registered external MCP servers.
    ListMcpServers {},
    /// Registers or updates an external MCP server.
    UpsertMcpServer {
        input: crate::mcp_client::UpsertMcpServerInput,
    },
    /// Removes an external MCP server by id.
    DeleteMcpServer {
        id: String,
    },
}

impl ChatOp {
    /// The wire name of this op (`sendTurn`, ...), for logs and refusals.
    pub fn name(&self) -> &'static str {
        match self {
            Self::ListThreads { .. } => "listThreads",
            Self::CreateThread { .. } => "createThread",
            Self::CreateChildThread { .. } => "createChildThread",
            Self::ThreadDetail { .. } => "threadDetail",
            Self::ThreadEvents { .. } => "threadEvents",
            Self::SendTurn { .. } => "sendTurn",
            Self::ListHarnesses {} => "listHarnesses",
            Self::DiscoverHarnesses {} => "discoverHarnesses",
            Self::UpsertHarness { .. } => "upsertHarness",
            Self::DeleteHarness { .. } => "deleteHarness",
            Self::RuntimeStamps { .. } => "runtimeStamps",
            Self::QueryMemories { .. } => "queryMemories",
            Self::PutMemory { .. } => "putMemory",
            Self::ForgetMemory { .. } => "forgetMemory",
            Self::OutboxList {} => "outboxList",
            Self::OutboxDiscard { .. } => "outboxDiscard",
            Self::CancelTurn { .. } => "cancelTurn",
            Self::ResumeStream { .. } => "resumeStream",
            Self::ListMcpServers {} => "listMcpServers",
            Self::UpsertMcpServer { .. } => "upsertMcpServer",
            Self::DeleteMcpServer { .. } => "deleteMcpServer",
        }
    }

    /// Whether the op changes state. A process inside a pane may read but never mutate.
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            Self::CreateThread { .. }
                | Self::CreateChildThread { .. }
                | Self::SendTurn { .. }
                | Self::UpsertHarness { .. }
                | Self::DeleteHarness { .. }
                | Self::PutMemory { .. }
                | Self::ForgetMemory { .. }
                | Self::OutboxDiscard { .. }
                | Self::CancelTurn { .. }
                | Self::UpsertMcpServer { .. }
                | Self::DeleteMcpServer { .. }
        )
    }

    /// Memory ops: answered by the local memory store on every role, never forwarded.
    pub fn is_memory(&self) -> bool {
        matches!(
            self,
            Self::QueryMemories { .. } | Self::PutMemory { .. } | Self::ForgetMemory { .. }
        )
    }

    /// Outbox ops: answered by this daemon's outbox on every role, never by a hub.
    pub fn is_outbox(&self) -> bool {
        matches!(self, Self::OutboxList {} | Self::OutboxDiscard { .. })
    }

    /// The caller's `requestId` of a `sendTurn` or `cancelTurn`, when it named one.
    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::SendTurn { input, .. } => input.request_id.as_deref(),
            Self::CancelTurn { request_id, .. } => Some(request_id.as_str()),
            _ => None,
        }
    }
}

/// Who asked: the owner at this machine (desktop IPC, the hub's loopback HTTP), a same-account
/// standby machine over `supervisor/peer/chat` (its lease machine id), or a paired device (its
/// device id; its sends are recorded with the origin [`device_origin`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "machineId", rename_all = "camelCase")]
pub enum ChatCaller {
    Owner,
    PeerMachine(String),
    Device(String),
    /// Internal-only caller for inbound webhook dispatches. `#[serde(skip)]` makes it impossible
    /// to deserialize from any external JSON wire boundary.
    #[serde(skip)]
    Webhook {
        hook_id: String,
    },
}

/// The `originMachineId` a paired device's send is recorded with, so it is never mistaken for a
/// send made at the holder's own desktop.
pub fn device_origin(device_id: &str) -> String {
    format!("device:{device_id}")
}

/// A memory written through chat: the store stamps `originHostId` with the writing machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutMemoryInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    pub scope: MemoryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_binding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub content: String,
    /// A person typed it (the remember form); an automated summary never overwrites one.
    #[serde(default = "default_edited_by_user")]
    pub edited_by_user: bool,
}

fn default_edited_by_user() -> bool {
    true
}

/// A turn's lifecycle: inserted `running`, then `completed`, `cancelled`, or `error`; never re-run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnStatus {
    Running,
    Completed,
    Error,
    Cancelled,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One tool call observed while a supervisor chat turn executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorToolCall {
    pub call_id: String,
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
}

pub use super::cancel::CancelTurnResult;
pub use super::SendTurnResult;

/// Activity state of an in-flight supervisor chat turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    Thinking,
    RunningTool,
    WaitingForInput,
    Idle,
}

/// A `sendTurn` answered without its result: queued in a standby's outbox (holder unreachable,
/// or no holder known), or still running on the holder after the device route's bounded wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DeferredTurn {
    Queued {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder_machine_id: Option<String>,
        reason: String,
    },
    Running {
        request_id: String,
    },
}

/// Whether an outbox entry still waits for delivery or was refused for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutboxState {
    Queued,
    Failed,
}

/// One send in a daemon's chat outbox (outside `hub.sqlite`, survives a takeover).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxEntry {
    pub request_id: String,
    pub thread_id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_override: Option<PermissionMode>,
    pub origin_machine_id: String,
    pub created_at: String,
    pub state: OutboxState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// The `outboxList` answer: the entries in delivery order and the machine holding them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxList {
    pub machine_id: String,
    pub entries: Vec<OutboxEntry>,
}

/// One chat change, sent as the desktop event [`SUPERVISOR_CHAT_EVENT`] and as the `payload`
/// of the machine-socket frame [`SUPERVISOR_CHAT_FRAME`]. `content` is left out on a socket whose
/// peer may not see prompt bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ChatEvent {
    TurnUser {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_thread_id: Option<String>,
        turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_machine_id: Option<String>,
        created_at: String,
    },
    TurnAssistant {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_thread_id: Option<String>,
        turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stamp_id: Option<String>,
        created_at: String,
    },
    TurnError {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        error: String,
        created_at: String,
    },
    OutboxChanged {
        machine_id: String,
        queued: u32,
        failed: u32,
    },
    MemoryChanged {
        applied: u32,
    },
    TurnDelta {
        thread_id: String,
        turn_id: String,
        request_id: String,
        delta: String,
        seq: u64,
    },
    ActivityChanged {
        thread_id: String,
        turn_id: String,
        state: ActivityState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    TurnCancelled {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assistant_turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_content: Option<String>,
        created_at: String,
    },
    ToolCallUpdated {
        thread_id: String,
        turn_id: String,
        request_id: String,
        call_id: String,
        name: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
        seq: u64,
    },
}

static MACHINE_ID: RwLock<Option<String>> = RwLock::new(None);

tokio::task_local! {
    static SCOPED_MACHINE_ID: String;
}

/// The stored error of a turn a dead generation left `running`.
pub const INTERRUPTED: &str = "interrupted";

/// Installs (or with `None` removes) the lease machine id this hub stamps turns with:
/// `RuntimeStamp.hostId`, session-event `originHostId` and new threads' `hostId`.
pub fn install_machine_id(machine_id: Option<String>) {
    *MACHINE_ID.write().unwrap_or_else(|e| e.into_inner()) = machine_id;
}

/// The machine id of this task (a [`scope_machine_id`] override), else the installed lease
/// machine id, else [`UNLEASED_MACHINE_ID`].
pub fn installed_machine_id() -> String {
    if let Ok(scoped) = SCOPED_MACHINE_ID.try_with(Clone::clone) {
        return scoped;
    }
    MACHINE_ID
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| UNLEASED_MACHINE_ID.to_owned())
}

/// Runs `future` with `machine_id` as the machine id of this task only.
pub async fn scope_machine_id<F: std::future::Future>(machine_id: String, future: F) -> F::Output {
    SCOPED_MACHINE_ID.scope(machine_id, future).await
}

/// SUPERVISOR_STANDBY unless this hub may act as the supervisor right now.
pub fn require_holder() -> Result<(), RequestFailure> {
    if let Some(refusal) = crate::holder::standby_refusal() {
        return Err(refusal);
    }
    if crate::holder::is_holder_now() {
        Ok(())
    } else {
        Err(crate::holder::standby_failure(None, None))
    }
}

/// Marks every turn a dead generation left `running` as `error` (`interrupted`), never re-run.
/// A turn a live task of this process still runs (a generation restarted in-process) is left
/// alone. Returns how many it marked. Called when a generation opens, before it accepts a turn.
pub async fn fail_interrupted_turns(pool: &SqlitePool) -> Result<u64, RequestFailure> {
    let sweep = async {
        let mut tx = pool.begin_write().await?;
        // Read under the write lock: every claim committed before it is in the set.
        let live = serde_json::to_string(&super::in_flight_request_ids())
            .unwrap_or_else(|_| "[]".to_owned());
        let marked = sqlx::query(
            "UPDATE supervisor_chat_turns SET status = 'error', error = ?, failure_note = 1
              WHERE status = 'running'
                AND (request_id IS NULL
                     OR request_id NOT IN (SELECT value FROM json_each(?)))",
        )
        .bind(INTERRUPTED)
        .bind(live)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok::<u64, sqlx::Error>(marked)
    };
    sweep
        .await
        .map_err(|error| hub_failure(HubError::from(error)))
}

/// A hub failure in the dispatcher's terms: its typed code, else a storage fault or a request
/// the hub could not serve.
pub fn hub_failure(error: HubError) -> RequestFailure {
    let code = error.code().unwrap_or(match error {
        HubError::Sql(_) | HubError::Migrate(_) | HubError::Io(_) => "STORAGE",
        _ => "INVALID_REQUEST",
    });
    RequestFailure::new(code, error.to_string())
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, RequestFailure> {
    serde_json::to_value(value).map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))
}

/// Runs one chat op on this hub. Every entry point reaches the hub through here.
pub async fn run_op(
    pool: &SqlitePool,
    memory: &MemoryStore,
    op: ChatOp,
    caller: ChatCaller,
) -> Result<Value, RequestFailure> {
    if matches!(caller, ChatCaller::Webhook { .. }) && !matches!(op, ChatOp::SendTurn { .. }) {
        return Err(RequestFailure::new(
            "FORBIDDEN",
            "webhook caller may only send turns",
        ));
    }
    if matches!(caller, ChatCaller::Device(_)) {
        if matches!(
            op,
            ChatOp::UpsertHarness { .. } | ChatOp::DeleteHarness { .. }
        ) {
            return Err(RequestFailure::new(
                "FORBIDDEN",
                "a paired device cannot register or remove a harness",
            ));
        }
        if matches!(
            op,
            ChatOp::UpsertMcpServer { .. } | ChatOp::DeleteMcpServer { .. }
        ) {
            return Err(RequestFailure::new(
                "FORBIDDEN",
                "a paired device cannot register or remove an MCP server",
            ));
        }
    }
    if !op.is_memory() && !op.is_outbox() && !matches!(op, ChatOp::DiscoverHarnesses {}) {
        if let Some(refusal) = crate::holder::standby_refusal() {
            return Err(refusal);
        }
        // `send_turn` gates itself, and re-checks right before it runs the harness.
        if op.mutates() && !matches!(op, ChatOp::SendTurn { .. }) {
            require_holder()?;
        }
    }
    match op {
        ChatOp::ListThreads { query } => {
            let threads = super::list_threads(pool, &query)
                .await
                .map_err(hub_failure)?;
            Ok(json!({ "threads": threads }))
        }
        ChatOp::CreateThread { input } => to_value(
            &super::create_thread(pool, input)
                .await
                .map_err(hub_failure)?,
        ),
        ChatOp::CreateChildThread {
            parent_thread_id,
            mut input,
        } => {
            input.parent_thread_id = Some(parent_thread_id);
            to_value(
                &super::create_thread(pool, input)
                    .await
                    .map_err(hub_failure)?,
            )
        }
        ChatOp::ThreadDetail { thread_id } => {
            match super::get_thread_detail(pool, &thread_id)
                .await
                .map_err(hub_failure)?
            {
                Some(detail) => to_value(&detail),
                None => Err(RequestFailure::new(
                    "NOT_FOUND",
                    format!("thread not found: {thread_id}"),
                )),
            }
        }
        ChatOp::ThreadEvents {
            thread_id,
            since_revision,
            limit,
        } => {
            let events = sync::list_session_events(
                pool,
                Some(&thread_id),
                since_revision,
                limit.unwrap_or(200),
            )
            .await
            .map_err(hub_failure)?;
            Ok(json!({ "events": events }))
        }
        ChatOp::SendTurn {
            thread_id,
            mut input,
        } => {
            let (origin, is_webhook) = match caller {
                ChatCaller::PeerMachine(machine_id) => (machine_id, false),
                ChatCaller::Device(device_id) => (device_origin(&device_id), false),
                ChatCaller::Owner => (installed_machine_id(), false),
                ChatCaller::Webhook { hook_id } => {
                    input.permission_override = Some(PermissionMode::Supervised);
                    (format!("webhook:{hook_id}"), true)
                }
            };
            to_value(
                &super::send_turn_for_caller(pool, memory, &thread_id, input, &origin, is_webhook)
                    .await?,
            )
        }
        ChatOp::ListHarnesses {} => {
            let harnesses = harness::list_harnesses(pool).await.map_err(hub_failure)?;
            // `to_view` looks each command up on PATH: filesystem work, off the async workers.
            let views = crate::running_bot::spawn_blocking(move || {
                harnesses.iter().map(|h| h.to_view()).collect::<Vec<_>>()
            })
            .await
            .map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))?;
            Ok(json!({ "harnesses": views }))
        }
        ChatOp::DiscoverHarnesses {} => {
            let machine_id = installed_machine_id();
            let candidates = crate::running_bot::spawn_blocking(harness::discover_local_harnesses)
                .await
                .map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))?;
            to_value(&harness::HarnessDiscovery {
                candidates,
                machine_id,
            })
        }
        ChatOp::UpsertHarness { input } => {
            let profile = harness::upsert_harness(pool, input)
                .await
                .map_err(hub_failure)?;
            // `to_view` looks the command up on PATH: filesystem work, off the async workers.
            let view = crate::running_bot::spawn_blocking(move || profile.to_view())
                .await
                .map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))?;
            Ok(json!({ "harness": view }))
        }
        ChatOp::DeleteHarness { harness_id } => {
            let deleted = harness::delete_harness(pool, &harness_id)
                .await
                .map_err(hub_failure)?;
            Ok(json!({ "deleted": deleted, "harnessId": harness_id }))
        }
        ChatOp::RuntimeStamps { thread_id, limit } => {
            let stamps =
                harness::list_runtime_stamps(pool, thread_id.as_deref(), limit.unwrap_or(50))
                    .await
                    .map_err(hub_failure)?;
            Ok(json!({ "stamps": stamps }))
        }
        op @ (ChatOp::QueryMemories { .. }
        | ChatOp::PutMemory { .. }
        | ChatOp::ForgetMemory { .. }) => run_memory_op(memory, op, &installed_machine_id())
            .await
            .map(|answer| answer.value),
        ChatOp::OutboxList {} | ChatOp::OutboxDiscard { .. } => Err(RequestFailure::new(
            "INVALID_REQUEST",
            "the chat outbox is a daemon's own; a hub does not serve it",
        )),
        ChatOp::CancelTurn {
            thread_id,
            request_id,
        } => to_value(&super::cancel::cancel_turn(&thread_id, &request_id)),
        ChatOp::ResumeStream {
            thread_id,
            after_seq,
        } => to_value(&super::cancel::resume_stream(&thread_id, after_seq)),
        ChatOp::ListMcpServers {} => {
            #[cfg(feature = "hub-mcp-client")]
            {
                let servers = crate::mcp_client::list_mcp_servers(pool)
                    .await
                    .map_err(hub_failure)?;
                Ok(json!({ "servers": servers }))
            }
            #[cfg(not(feature = "hub-mcp-client"))]
            {
                let _ = pool;
                Err(RequestFailure::new(
                    "CAPABILITY_UNAVAILABLE",
                    "external MCP client support is not enabled in this build",
                ))
            }
        }
        ChatOp::UpsertMcpServer { input } => {
            #[cfg(feature = "hub-mcp-client")]
            {
                let server = crate::mcp_client::upsert_mcp_server(pool, input)
                    .await
                    .map_err(hub_failure)?;
                Ok(json!({ "server": server }))
            }
            #[cfg(not(feature = "hub-mcp-client"))]
            {
                let _ = input;
                Err(RequestFailure::new(
                    "CAPABILITY_UNAVAILABLE",
                    "external MCP client support is not enabled in this build",
                ))
            }
        }
        ChatOp::DeleteMcpServer { id } => {
            #[cfg(feature = "hub-mcp-client")]
            {
                let deleted = crate::mcp_client::delete_mcp_server(pool, &id)
                    .await
                    .map_err(hub_failure)?;
                Ok(json!({ "deleted": deleted, "id": id }))
            }
            #[cfg(not(feature = "hub-mcp-client"))]
            {
                let _ = id;
                Err(RequestFailure::new(
                    "CAPABILITY_UNAVAILABLE",
                    "external MCP client support is not enabled in this build",
                ))
            }
        }
    }
}

/// A memory op's answer and whether it wrote to the store.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryAnswer {
    pub value: Value,
    pub wrote: bool,
}

/// Runs one memory op (`queryMemories`, `putMemory`, `forgetMemory`) on `memory`. Writes are
/// stamped with `writer_machine_id`: the hub passes its installed lease id, a daemon on any
/// lease role passes its own lease machine id. Any other op is `INVALID_REQUEST`.
pub async fn run_memory_op(
    memory: &MemoryStore,
    op: ChatOp,
    writer_machine_id: &str,
) -> Result<MemoryAnswer, RequestFailure> {
    let (value, wrote) = match op {
        ChatOp::QueryMemories { query } => {
            let memories = sync::query_memories(memory, &query)
                .await
                .map_err(hub_failure)?;
            (json!({ "memories": memories }), false)
        }
        ChatOp::PutMemory { input } => {
            let written = sync::put_memory(
                memory,
                MemoryWriteInput {
                    memory_id: input.memory_id,
                    scope: input.scope,
                    project_binding: input.project_binding,
                    thread_id: input.thread_id,
                    content: input.content,
                    origin_host_id: writer_machine_id.to_owned(),
                    edited_by_user: input.edited_by_user,
                },
            )
            .await
            .map_err(hub_failure)?;
            (json!({ "memory": written }), true)
        }
        ChatOp::ForgetMemory { memory_id } => {
            if !sync::forget_memory(memory, &memory_id, writer_machine_id)
                .await
                .map_err(hub_failure)?
            {
                return Err(RequestFailure::new(
                    "NOT_FOUND",
                    format!("memory not found: {memory_id}"),
                ));
            }
            (json!({ "forgotten": true, "memoryId": memory_id }), true)
        }
        other => {
            return Err(RequestFailure::new(
                "INVALID_REQUEST",
                format!("{} is not a memory op", other.name()),
            ))
        }
    };
    Ok(MemoryAnswer { value, wrote })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_op(content: &str) -> ChatOp {
        serde_json::from_value(json!({
            "op": "putMemory",
            "input": {"scope": "all_projects", "content": content}
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn memory_ops_stamp_the_writer_they_are_given_not_the_installed_id() {
        let memory = MemoryStore::in_memory().await.unwrap();
        // A standby's hub has no installed lease id: the task-local id reads `local`.
        let put = scope_machine_id(UNLEASED_MACHINE_ID.to_owned(), async {
            run_memory_op(&memory, put_op("standby write"), "mach-standby").await
        })
        .await
        .unwrap();
        assert!(put.wrote);
        assert_eq!(put.value["memory"]["originHostId"], "mach-standby");
        let id = put.value["memory"]["memoryId"].as_str().unwrap().to_owned();

        let query = run_memory_op(
            &memory,
            ChatOp::QueryMemories {
                query: Default::default(),
            },
            "mach-standby",
        )
        .await
        .unwrap();
        assert!(!query.wrote);
        assert_eq!(query.value["memories"][0]["memoryId"], id.as_str());

        let forgot = run_memory_op(
            &memory,
            ChatOp::ForgetMemory {
                memory_id: id.clone(),
            },
            "mach-standby",
        )
        .await
        .unwrap();
        assert_eq!(forgot.value, json!({"forgotten": true, "memoryId": id}));
        let tombstone = sync::get_memory(&memory, &id).await.unwrap().unwrap();
        assert_eq!(tombstone.origin_host_id, "mach-standby");

        let refused = run_memory_op(&memory, ChatOp::ListHarnesses {}, "mach-standby")
            .await
            .unwrap_err();
        assert_eq!(refused.code, "INVALID_REQUEST");
    }

    #[tokio::test]
    async fn the_hub_runs_memory_ops_through_the_shared_function_as_its_installed_id() {
        let pool = crate::storage::memory().await.unwrap();
        let memory = MemoryStore::in_memory().await.unwrap();
        let written = scope_machine_id("mach-holder".to_owned(), async {
            run_op(&pool, &memory, put_op("holder write"), ChatCaller::Owner).await
        })
        .await
        .unwrap();
        assert_eq!(written["memory"]["originHostId"], "mach-holder");
        let missing = run_op(
            &pool,
            &memory,
            ChatOp::ForgetMemory {
                memory_id: "mem-none".into(),
            },
            ChatCaller::Owner,
        )
        .await
        .unwrap_err();
        assert_eq!(missing.code, "NOT_FOUND");
    }

    #[test]
    fn ops_round_trip_with_camel_case_tags_and_fields() {
        let op: ChatOp = serde_json::from_value(json!({
            "op": "sendTurn",
            "threadId": "thr-1",
            "input": { "prompt": "hi", "requestId": "req-1" }
        }))
        .unwrap();
        assert_eq!(op.name(), "sendTurn");
        assert_eq!(op.request_id(), Some("req-1"));
        assert!(op.mutates());
        let wire = serde_json::to_value(&op).unwrap();
        assert_eq!(wire["op"], "sendTurn");
        assert_eq!(wire["threadId"], "thr-1");
        assert_eq!(wire["input"]["requestId"], "req-1");

        for (raw, name, mutates) in [
            (json!({"op": "listThreads"}), "listThreads", false),
            (json!({"op": "listHarnesses"}), "listHarnesses", false),
            (
                json!({"op": "discoverHarnesses"}),
                "discoverHarnesses",
                false,
            ),
            (json!({"op": "queryMemories"}), "queryMemories", false),
            (json!({"op": "outboxList"}), "outboxList", false),
            (
                json!({"op": "outboxDiscard", "requestId": "r"}),
                "outboxDiscard",
                true,
            ),
            (
                json!({"op": "cancelTurn", "threadId": "t", "requestId": "r"}),
                "cancelTurn",
                true,
            ),
            (
                json!({"op": "forgetMemory", "memoryId": "m"}),
                "forgetMemory",
                true,
            ),
            (
                json!({"op": "threadEvents", "threadId": "t"}),
                "threadEvents",
                false,
            ),
        ] {
            let op: ChatOp = serde_json::from_value(raw).unwrap();
            assert_eq!(op.name(), name);
            assert_eq!(op.mutates(), mutates, "{name}");
        }
    }

    #[test]
    fn callers_events_and_deferred_turns_have_their_wire_shapes() {
        assert_eq!(
            serde_json::to_value(ChatCaller::Owner).unwrap(),
            json!({"kind": "owner"})
        );
        assert_eq!(
            serde_json::to_value(ChatCaller::PeerMachine("mach-b".into())).unwrap(),
            json!({"kind": "peerMachine", "machineId": "mach-b"})
        );
        assert_eq!(
            serde_json::to_value(ChatCaller::Device("dev-1".into())).unwrap(),
            json!({"kind": "device", "machineId": "dev-1"})
        );
        assert_eq!(device_origin("dev-1"), "device:dev-1");
        let queued = DeferredTurn::Queued {
            request_id: "r1".into(),
            holder_machine_id: None,
            reason: "holder unreachable".into(),
        };
        assert_eq!(
            serde_json::to_value(&queued).unwrap(),
            json!({"status": "queued", "requestId": "r1", "reason": "holder unreachable"})
        );
        let event = ChatEvent::OutboxChanged {
            machine_id: "m".into(),
            queued: 1,
            failed: 0,
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({"kind": "outboxChanged", "machineId": "m", "queued": 1, "failed": 0})
        );
        let delta = ChatEvent::TurnDelta {
            thread_id: "thr-1".into(),
            turn_id: "turn-1".into(),
            request_id: "req-1".into(),
            delta: "hi".into(),
            seq: 2,
        };
        assert_eq!(
            serde_json::to_value(&delta).unwrap(),
            json!({
                "kind": "turnDelta",
                "threadId": "thr-1",
                "turnId": "turn-1",
                "requestId": "req-1",
                "delta": "hi",
                "seq": 2
            })
        );
        let activity = ChatEvent::ActivityChanged {
            thread_id: "thr-1".into(),
            turn_id: "turn-1".into(),
            state: ActivityState::RunningTool,
            label: Some("bash".into()),
        };
        assert_eq!(
            serde_json::to_value(&activity).unwrap(),
            json!({
                "kind": "activityChanged",
                "threadId": "thr-1",
                "turnId": "turn-1",
                "state": "running_tool",
                "label": "bash"
            })
        );
        let cancel_op: ChatOp =
            serde_json::from_value(json!({"op": "cancelTurn", "threadId": "t", "requestId": "r"}))
                .unwrap();
        assert_eq!(cancel_op.request_id(), Some("r"));
        let cancel_res = CancelTurnResult {
            cancelled: false,
            status: "not_running".into(),
        };
        assert_eq!(
            serde_json::to_value(&cancel_res).unwrap(),
            json!({"cancelled": false, "status": "not_running"})
        );
        assert_eq!(
            crate::supervisor::request::status_for_code(TURN_IN_PROGRESS),
            409
        );
        assert_eq!(
            crate::supervisor::request::status_for_code(CHAT_OUTBOX_FULL),
            409
        );
        assert_eq!(
            crate::supervisor::request::status_for_code(CHAT_ATTACHMENTS_NOT_QUEUEABLE),
            409
        );
    }

    #[tokio::test]
    async fn a_device_cannot_write_harnesses_and_the_hub_refuses_outbox_ops() {
        let pool = crate::storage::memory().await.unwrap();
        let memory = MemoryStore::in_memory().await.unwrap();
        let refused = run_op(
            &pool,
            &memory,
            ChatOp::DeleteHarness {
                harness_id: "h".into(),
            },
            ChatCaller::Device("dev-1".into()),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, "FORBIDDEN");
        let outbox = run_op(&pool, &memory, ChatOp::OutboxList {}, ChatCaller::Owner)
            .await
            .unwrap_err();
        assert_eq!(outbox.code, "INVALID_REQUEST");
        let missing = run_op(
            &pool,
            &memory,
            ChatOp::ThreadDetail {
                thread_id: "nope".into(),
            },
            ChatCaller::Owner,
        )
        .await
        .unwrap_err();
        assert_eq!(missing.code, "NOT_FOUND");
    }

    fn gate(holder: bool) -> crate::holder::HolderGate {
        std::sync::Arc::new(move || holder)
    }

    /// Runs `future` as the lease holder `machine_id`, whatever another test installed.
    async fn as_holder<F: std::future::Future>(machine_id: &str, future: F) -> F::Output {
        crate::holder::scope(
            gate(true),
            crate::holder::scope_standby(None, scope_machine_id(machine_id.to_owned(), future)),
        )
        .await
    }

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    /// A hub with one `cat` harness and one thread bound to it.
    async fn hub_with_thread() -> (SqlitePool, MemoryStore, String) {
        let pool = crate::storage::memory().await.unwrap();
        let memory = MemoryStore::in_memory().await.unwrap();
        let thread_id = as_holder("mach-holder", async {
            run_op(
                &pool,
                &memory,
                serde_json::from_value(json!({
                    "op": "upsertHarness",
                    "input": {
                        "id": "cat", "name": "Cat", "kind": "custom",
                        "command": "/bin/sh", "args": ["-c", "cat"]
                    }
                }))
                .unwrap(),
                ChatCaller::Owner,
            )
            .await
            .unwrap();
            let thread = run_op(
                &pool,
                &memory,
                serde_json::from_value(json!({
                    "op": "createThread",
                    "input": { "title": "Chat", "harnessId": "cat" }
                }))
                .unwrap(),
                ChatCaller::Owner,
            )
            .await
            .unwrap();
            thread["threadId"].as_str().unwrap().to_owned()
        })
        .await;
        (pool, memory, thread_id)
    }

    fn send(thread_id: &str, input: Value) -> ChatOp {
        serde_json::from_value(json!({"op": "sendTurn", "threadId": thread_id, "input": input}))
            .unwrap()
    }

    #[tokio::test]
    async fn a_standby_writes_nothing_and_spawns_nothing() {
        let (pool, memory, thread_id) = hub_with_thread().await;
        let refused = crate::holder::scope(gate(false), async {
            let mut codes = Vec::new();
            for op in [
                send(
                    &thread_id,
                    json!({"prompt": "hi", "requestId": "req-standby"}),
                ),
                serde_json::from_value(
                    json!({"op": "createThread", "input": {"harnessId": "cat"}}),
                )
                .unwrap(),
                serde_json::from_value(json!({
                    "op": "createChildThread", "parentThreadId": thread_id, "input": {}
                }))
                .unwrap(),
                serde_json::from_value(json!({
                    "op": "upsertHarness",
                    "input": {"id": "x", "name": "X", "kind": "custom", "command": "x"}
                }))
                .unwrap(),
                ChatOp::DeleteHarness {
                    harness_id: "cat".into(),
                },
            ] {
                let failure = run_op(&pool, &memory, op, ChatCaller::PeerMachine("m".into()))
                    .await
                    .unwrap_err();
                assert_eq!(failure.status, 409);
                codes.push(failure.code);
            }
            let listed = run_op(
                &pool,
                &memory,
                ChatOp::ListThreads {
                    query: ThreadListQuery::default(),
                },
                ChatCaller::Owner,
            )
            .await;
            assert!(listed.is_ok(), "a lost lease still reads its own history");
            codes
        })
        .await;
        assert!(
            refused.iter().all(|code| code == SUPERVISOR_STANDBY),
            "{refused:?}"
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_chat_turns").await,
            0
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_chat_threads").await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_harnesses").await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM synced_session_events").await,
            0
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_runtime_stamps").await,
            0,
            "no harness was started (execute_turn stamps before it spawns)"
        );

        let beside_standby = crate::holder::standby_failure(Some("mach-a"), None);
        let refused = crate::holder::scope_standby(Some(beside_standby), async {
            run_op(
                &pool,
                &memory,
                ChatOp::ListThreads {
                    query: ThreadListQuery::default(),
                },
                ChatCaller::Owner,
            )
            .await
            .unwrap_err()
        })
        .await;
        assert_eq!(refused.code, SUPERVISOR_STANDBY);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_same_request_id_twice_runs_the_harness_once() {
        let (pool, memory, thread_id) = hub_with_thread().await;
        let (first, second, conflict, generated) = as_holder("mach-holder", async {
            let input = json!({"prompt": "once", "requestId": "req-1", "timeoutSecs": 10});
            let first = run_op(
                &pool,
                &memory,
                send(&thread_id, input.clone()),
                ChatCaller::Owner,
            )
            .await
            .unwrap();
            let second = run_op(&pool, &memory, send(&thread_id, input), ChatCaller::Owner)
                .await
                .unwrap();
            let other = run_op(
                &pool,
                &memory,
                serde_json::from_value(
                    json!({"op": "createThread", "input": {"harnessId": "cat"}}),
                )
                .unwrap(),
                ChatCaller::Owner,
            )
            .await
            .unwrap();
            let conflict = run_op(
                &pool,
                &memory,
                send(
                    other["threadId"].as_str().unwrap(),
                    json!({"prompt": "once", "requestId": "req-1"}),
                ),
                ChatCaller::Owner,
            )
            .await
            .unwrap_err();
            let generated = run_op(
                &pool,
                &memory,
                send(&thread_id, json!({"prompt": "no id", "timeoutSecs": 10})),
                ChatCaller::Owner,
            )
            .await
            .unwrap();
            (first, second, conflict, generated)
        })
        .await;

        assert_eq!(first["status"], "completed");
        assert_eq!(first["replayed"], false);
        assert_eq!(first["requestId"], "req-1");
        assert_eq!(first["userTurn"]["status"], "completed");
        assert_eq!(second["status"], "completed");
        assert_eq!(second["replayed"], true);
        assert_eq!(second["userTurn"]["turnId"], first["userTurn"]["turnId"]);
        assert_eq!(
            second["assistantTurn"]["turnId"],
            first["assistantTurn"]["turnId"]
        );
        assert_eq!(
            second["assistantTurn"]["content"],
            first["assistantTurn"]["content"]
        );
        assert_eq!(second["stamp"]["stampId"], first["stamp"]["stampId"]);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_runtime_stamps WHERE turn_id IN (SELECT turn_id FROM supervisor_chat_turns WHERE request_id = 'req-1')").await,
            1,
            "the harness ran once for req-1"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM supervisor_chat_turns WHERE request_id = 'req-1'"
            )
            .await,
            2
        );
        assert_eq!(conflict.code, "REQUEST_CONFLICT");
        assert!(generated["requestId"].as_str().unwrap().starts_with("req-"));
        assert_ne!(generated["requestId"], "req-1");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_id_is_the_installed_machine_id_even_when_the_request_names_another() {
        assert_eq!(installed_machine_id(), UNLEASED_MACHINE_ID);
        let (pool, memory, thread_id) = hub_with_thread().await;
        let thread = super::super::get_thread(&pool, &thread_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            thread.host_id, "mach-holder",
            "a new thread is bound to the holder"
        );
        let sent = as_holder("mach-holder", async {
            run_op(
                &pool,
                &memory,
                send(
                    &thread_id,
                    json!({"prompt": "where?", "requestId": "req-host", "hostId": "mach-elsewhere", "timeoutSecs": 10}),
                ),
                ChatCaller::PeerMachine("mach-standby".into()),
            )
            .await
            .unwrap()
        })
        .await;
        assert_eq!(sent["stamp"]["hostId"], "mach-holder");
        let events = sync::list_session_events(&pool, Some(&thread_id), 0, 10)
            .await
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .all(|event| event.origin_host_id == "mach-holder"));
        let origins: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT role, origin_machine_id FROM supervisor_chat_turns
              WHERE request_id = 'req-host' ORDER BY role",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            origins,
            vec![
                ("assistant".to_owned(), Some("mach-holder".to_owned())),
                ("user".to_owned(), Some("mach-standby".to_owned())),
            ]
        );
    }

    #[tokio::test]
    async fn a_lease_lost_before_execution_errors_the_turn_without_running_it() {
        let (pool, memory, thread_id) = hub_with_thread().await;
        let checks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&checks);
        let lost_after_first_check: crate::holder::HolderGate = std::sync::Arc::new(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        });
        let input: SendTurnInput =
            serde_json::from_value(json!({"prompt": "late", "requestId": "req-lost"})).unwrap();
        let failure = crate::holder::scope(
            lost_after_first_check,
            crate::holder::scope_standby(
                None,
                super::super::send_turn(&pool, &memory, &thread_id, input.clone(), "m"),
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.code, SUPERVISOR_STANDBY);
        assert_eq!(checks.load(std::sync::atomic::Ordering::SeqCst), 2);
        let (status, error): (String, Option<String>) = sqlx::query_as(
            "SELECT status, error FROM supervisor_chat_turns WHERE request_id = 'req-lost'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "error");
        assert_eq!(
            error.as_deref(),
            Some(super::super::LEASE_LOST_BEFORE_EXECUTION)
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_runtime_stamps").await,
            0
        );

        let replayed = as_holder("mach-holder", async {
            super::super::send_turn(&pool, &memory, &thread_id, input, "m").await
        })
        .await
        .unwrap();
        assert!(replayed.replayed);
        assert_eq!(replayed.status, TurnStatus::Error);
        assert_eq!(
            replayed.error.as_deref(),
            Some(super::super::LEASE_LOST_BEFORE_EXECUTION)
        );
        assert!(replayed.assistant_turn.is_none());
    }

    #[tokio::test]
    async fn a_running_request_is_in_progress_and_an_interrupted_one_becomes_error() {
        let (pool, memory, thread_id) = hub_with_thread().await;
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, created_at, request_id)
             VALUES ('turn-dead', ?, 'user', 'left running', 'running', '2026-12-16T00:00:00Z', 'req-dead')",
        )
        .bind(&thread_id)
        .execute(&pool)
        .await
        .unwrap();
        let input = json!({"prompt": "left running", "requestId": "req-dead"});

        let busy = as_holder("mach-holder", async {
            run_op(
                &pool,
                &memory,
                send(&thread_id, input.clone()),
                ChatCaller::Owner,
            )
            .await
        })
        .await
        .unwrap_err();
        assert_eq!(busy.code, TURN_IN_PROGRESS);
        assert_eq!(busy.status, 409);

        assert_eq!(fail_interrupted_turns(&pool).await.unwrap(), 1);
        assert_eq!(fail_interrupted_turns(&pool).await.unwrap(), 0);
        let (status, error): (String, Option<String>) = sqlx::query_as(
            "SELECT status, error FROM supervisor_chat_turns WHERE turn_id = 'turn-dead'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (status.as_str(), error.as_deref()),
            ("error", Some(INTERRUPTED))
        );

        let answered = as_holder("mach-holder", async {
            run_op(&pool, &memory, send(&thread_id, input), ChatCaller::Owner).await
        })
        .await
        .unwrap();
        assert_eq!(answered["status"], "error");
        assert_eq!(answered["replayed"], true);
        assert_eq!(answered["error"], INTERRUPTED);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_runtime_stamps").await,
            0,
            "an interrupted turn is never re-run"
        );
    }

    #[tokio::test]
    async fn webhook_caller_is_send_only_and_device_cannot_write_mcp_servers() {
        let pool = crate::storage::memory().await.unwrap();
        let memory = MemoryStore::in_memory().await.unwrap();

        // Webhook caller cannot deserialize from JSON.
        assert!(serde_json::from_value::<ChatCaller>(json!({
            "kind": "webhook",
            "machineId": {"hook_id": "wh-1"}
        }))
        .is_err());

        // Webhook caller is refused on any op other than SendTurn.
        let refused = run_op(
            &pool,
            &memory,
            ChatOp::ListThreads {
                query: ThreadListQuery::default(),
            },
            ChatCaller::Webhook {
                hook_id: "wh-1".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, "FORBIDDEN");

        // Device caller is refused on UpsertMcpServer and DeleteMcpServer.
        let refused_del = run_op(
            &pool,
            &memory,
            ChatOp::DeleteMcpServer { id: "mcp-1".into() },
            ChatCaller::Device("dev-1".into()),
        )
        .await
        .unwrap_err();
        assert_eq!(refused_del.code, "FORBIDDEN");

        // CancelTurn and ResumeStream are wired through ops::run_op.
        let cancel_out = as_holder("mach-holder", async {
            run_op(
                &pool,
                &memory,
                ChatOp::CancelTurn {
                    thread_id: "thr-1".into(),
                    request_id: "req-unseen".into(),
                },
                ChatCaller::Owner,
            )
            .await
            .unwrap()
        })
        .await;
        assert_eq!(cancel_out["status"], "cancelling");

        let resumed = as_holder("mach-holder", async {
            run_op(
                &pool,
                &memory,
                ChatOp::ResumeStream {
                    thread_id: "thr-1".into(),
                    after_seq: None,
                },
                ChatCaller::Device("dev-1".into()),
            )
            .await
            .unwrap()
        })
        .await;
        assert_eq!(resumed["state"], "idle");
    }
}
