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
//! | `queryMemories` | `{memories: SyncedMemory[]}` |
//! | `putMemory` | `{memory: SyncedMemory}` |
//! | `forgetMemory` | `{forgotten: true, memoryId}` (`NOT_FOUND` when unknown) |
//! | `outboxList` | [`OutboxList`] (daemon only) |
//! | `outboxDiscard` | `{discarded, requestId}` (daemon only) |
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::{CreateThreadInput, SendTurnInput, ThreadListQuery};
use crate::error::HubError;
use crate::harness::{self, HarnessUpsert, PermissionMode};
use crate::supervisor::request::RequestFailure;
use crate::sync::{self, MemoryQuery, MemoryScope, MemoryStore, MemoryWriteInput};

/// A standby was asked to run something only the lease holder runs (409, names the holder).
pub const SUPERVISOR_STANDBY: &str = crate::holder::SUPERVISOR_STANDBY;
/// A `sendTurn` whose `requestId` is already running on the holder (409).
pub const TURN_IN_PROGRESS: &str = "TURN_IN_PROGRESS";
/// The daemon's chat outbox is at its entry or byte bound; nothing was queued (409).
pub const CHAT_OUTBOX_FULL: &str = "CHAT_OUTBOX_FULL";
/// A contract entry point whose owning lane has not landed yet (501).
pub const NOT_IMPLEMENTED: &str = "NOT_IMPLEMENTED";

/// The machine id `RuntimeStamp.hostId` names when this hub runs unleased.
pub const UNLEASED_MACHINE_ID: &str = "local";

/// The desktop event every chat change reaches the desktop UI as.
pub const SUPERVISOR_CHAT_EVENT: &str = "supervisor_chat_event";
/// The `/api/v1/events` machine-socket frame type carrying a [`ChatEvent`] as its `payload`.
pub const SUPERVISOR_CHAT_FRAME: &str = "supervisorChat";

/// The refusal of an entry point whose owning lane has not landed yet.
pub fn not_implemented(what: &str) -> RequestFailure {
    RequestFailure::new(NOT_IMPLEMENTED, format!("{what} is not implemented yet"))
}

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

    /// The caller's `requestId` of a `sendTurn`, when it named one.
    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::SendTurn { input, .. } => input.request_id.as_deref(),
            _ => None,
        }
    }
}

/// Who asked: the owner at this machine (desktop IPC, the hub's loopback HTTP), a same-account
/// standby machine over `supervisor/peer/chat` (its lease machine id), or a paired device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "machineId", rename_all = "camelCase")]
pub enum ChatCaller {
    Owner,
    PeerMachine(String),
    Device,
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

/// A turn's lifecycle: inserted `running`, then `completed` or `error`; never re-run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnStatus {
    Running,
    Completed,
    Error,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Error => "error",
        }
    }
}

pub use super::SendTurnResult;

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
}

static MACHINE_ID: RwLock<Option<String>> = RwLock::new(None);

/// Installs (or with `None` removes) the lease machine id this hub stamps turns with.
///
/// Lane 2: add the task-scoped override (like [`crate::holder::scope`]) its tests need, and make
/// `send_turn` stamp `RuntimeStamp.host_id` and session-event `origin_host_id` from it.
pub fn install_machine_id(machine_id: Option<String>) {
    *MACHINE_ID.write().unwrap_or_else(|e| e.into_inner()) = machine_id;
}

/// The installed lease machine id, or [`UNLEASED_MACHINE_ID`].
pub fn installed_machine_id() -> String {
    MACHINE_ID
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| UNLEASED_MACHINE_ID.to_owned())
}

/// Marks every turn a dead generation left `running` as `error` (`interrupted`), never re-run.
/// Returns how many it marked. Lane 2 implements it (after migration `0934`).
pub async fn fail_interrupted_turns(pool: &SqlitePool) -> Result<u64, RequestFailure> {
    let _ = pool;
    Err(not_implemented("fail_interrupted_turns"))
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
        ChatOp::SendTurn { thread_id, input } => to_value(
            &super::send_turn(pool, memory, &thread_id, input)
                .await
                .map_err(hub_failure)?,
        ),
        ChatOp::ListHarnesses {} => {
            let harnesses = harness::list_harnesses(pool).await.map_err(hub_failure)?;
            let views: Vec<_> = harnesses.iter().map(|h| h.to_view()).collect();
            Ok(json!({ "harnesses": views }))
        }
        ChatOp::DiscoverHarnesses {} => to_value(&harness::HarnessDiscovery {
            candidates: harness::discover_local_harnesses(),
            machine_id: installed_machine_id(),
        }),
        ChatOp::UpsertHarness { .. } | ChatOp::DeleteHarness { .. }
            if caller == ChatCaller::Device =>
        {
            Err(RequestFailure::new(
                "FORBIDDEN",
                "a paired device cannot register or remove a harness",
            ))
        }
        ChatOp::UpsertHarness { input } => {
            let profile = harness::upsert_harness(pool, input)
                .await
                .map_err(hub_failure)?;
            Ok(json!({ "harness": profile.to_view() }))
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
        ChatOp::QueryMemories { query } => {
            let memories = sync::query_memories(memory, &query)
                .await
                .map_err(hub_failure)?;
            Ok(json!({ "memories": memories }))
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
                    origin_host_id: installed_machine_id(),
                    edited_by_user: input.edited_by_user,
                },
            )
            .await
            .map_err(hub_failure)?;
            Ok(json!({ "memory": written }))
        }
        ChatOp::ForgetMemory { memory_id } => {
            if sync::forget_memory(memory, &memory_id, &installed_machine_id())
                .await
                .map_err(hub_failure)?
            {
                Ok(json!({ "forgotten": true, "memoryId": memory_id }))
            } else {
                Err(RequestFailure::new(
                    "NOT_FOUND",
                    format!("memory not found: {memory_id}"),
                ))
            }
        }
        ChatOp::OutboxList {} | ChatOp::OutboxDiscard { .. } => Err(RequestFailure::new(
            "INVALID_REQUEST",
            "the chat outbox is a daemon's own; a hub does not serve it",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            crate::supervisor::request::status_for_code(NOT_IMPLEMENTED),
            501
        );
        assert_eq!(
            crate::supervisor::request::status_for_code(TURN_IN_PROGRESS),
            409
        );
        assert_eq!(
            crate::supervisor::request::status_for_code(CHAT_OUTBOX_FULL),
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
            ChatCaller::Device,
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

    #[tokio::test]
    async fn interrupted_turn_recovery_is_not_implemented_until_lane_2() {
        let pool = crate::storage::memory().await.unwrap();
        let failure = fail_interrupted_turns(&pool).await.unwrap_err();
        assert_eq!(failure.code, NOT_IMPLEMENTED);
    }
}
