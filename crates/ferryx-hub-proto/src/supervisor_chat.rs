//! Supervisor chat wire DTOs and constants.

use serde::{Deserialize, Serialize};

use crate::harness::{HarnessUpsert, PermissionMode};
use crate::holder::SUPERVISOR_STANDBY as HOLDER_SUPERVISOR_STANDBY;
use crate::mcp_client::UpsertMcpServerInput;
use crate::sync::{MemoryQuery, MemoryScope};

/// Most images one turn carries.
pub const MAX_TURN_IMAGES: usize = 8;
/// Largest one image may be, decoded.
pub const MAX_TURN_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Room a send-turn body needs: every image at its base64 size, plus the prompt and context.
pub const SEND_TURN_BODY_MAX: usize =
    MAX_TURN_IMAGES * MAX_TURN_IMAGE_BYTES.div_ceil(3) * 4 + 4 * 1024 * 1024;
/// Most files one message of a supervisor pane session names: as many as a turn's images.
pub const MAX_PANE_FILES: usize = MAX_TURN_IMAGES;
/// Largest one file of a pane session message may be, decoded.
pub const MAX_PANE_FILE_BYTES: u64 = MAX_TURN_IMAGE_BYTES as u64;
/// Most bytes the files of one pane session message take together.
pub const MAX_PANE_MESSAGE_BYTES: u64 = MAX_PANE_FILES as u64 * MAX_PANE_FILE_BYTES;
/// Room a `supervisorPane` body needs: one file at its base64 size, plus the envelope.
pub const SUPERVISOR_PANE_BODY_MAX: usize = MAX_TURN_IMAGE_BYTES.div_ceil(3) * 4 + 1024 * 1024;

pub const SUPERVISOR_STANDBY: &str = HOLDER_SUPERVISOR_STANDBY;
/// `sendTurn`, `cancelTurn`, `resumeStream`, `outboxList` and `outboxDiscard` from an app or computer older than the
/// supervisor's pane sessions: chat goes through `supervisorPane` now, and no chat turn runs.
pub const CHAT_TURN_RETIRED: &str = "CHAT_TURN_RETIRED";
pub const UNLEASED_MACHINE_ID: &str = "local";
pub const SUPERVISOR_CHAT_EVENT: &str = "supervisor_chat_event";
pub const SUPERVISOR_CHAT_FRAME: &str = "supervisorChat";

/// Input to create a supervisor chat thread.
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

fn default_recall_memories() -> bool {
    true
}

/// Input to send a user turn on a supervisor chat thread.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendTurnInput {
    pub prompt: String,
    #[serde(default)]
    pub request_id: Option<String>,
    pub harness_id: Option<String>,
    /// The harness the supervisor core runs this thread's turns on from now on, together with
    /// `model_override` and `effort_override`; the thread's last choice when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_harness: Option<String>,
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_override: Option<String>,
    pub permission_override: Option<PermissionMode>,
    pub system_context: Option<String>,
    pub host_id: Option<String>,
    pub timeout_secs: Option<u64>,
    #[serde(default = "default_recall_memories")]
    pub recall_memories: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<TurnAttachment>,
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

fn default_edited_by_user() -> bool {
    true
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
    #[serde(default = "default_edited_by_user")]
    pub edited_by_user: bool,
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
    /// An older app's queued sends; answered [`CHAT_TURN_RETIRED`], nothing is queued any more.
    OutboxList {},
    /// An older app dropping a queued send; answered [`CHAT_TURN_RETIRED`].
    OutboxDiscard {
        request_id: String,
    },
    /// An older app stopping a chat turn; answered [`CHAT_TURN_RETIRED`].
    CancelTurn {
        thread_id: String,
        request_id: String,
    },
    /// An older app resuming a chat turn's stream; answered [`CHAT_TURN_RETIRED`].
    ResumeStream {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<u64>,
    },
    /// Lists registered external MCP servers.
    ListMcpServers {},
    /// Registers or updates an external MCP server.
    UpsertMcpServer {
        input: UpsertMcpServerInput,
    },
    /// Removes an external MCP server by id.
    DeleteMcpServer {
        id: String,
    },
    /// The supervisor's pane sessions and where each stands.
    SupervisorSessions {},
    /// The newest messages of one pane session: origin and state of each.
    SupervisorMessages {
        session: String,
    },
    /// Opens another session of the owner's.
    SupervisorOpenSession {
        title: String,
    },
    /// The agent, model and effort a session runs from its next idle moment.
    SupervisorChoose {
        session: String,
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    /// One pane chat request (`{kind, requestId, params, ...}`) for a session, answered as
    /// `{status, body}`.
    SupervisorPane {
        session: String,
        request: serde_json::Value,
    },
    /// Opens an ordinary agent pane on the holder that continues an owner's History thread.
    ContinueThread {
        thread_id: String,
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
            Self::SupervisorSessions {} => "supervisorSessions",
            Self::SupervisorMessages { .. } => "supervisorMessages",
            Self::SupervisorOpenSession { .. } => "supervisorOpenSession",
            Self::SupervisorChoose { .. } => "supervisorChoose",
            Self::SupervisorPane { .. } => "supervisorPane",
            Self::ContinueThread { .. } => "continueThread",
        }
    }

    /// Whether the op changes state. A process inside a pane may read but never mutate.
    pub fn mutates(&self) -> bool {
        match self {
            // Reading a pane chat (its history, prompt, payloads) changes nothing; every other
            // pane chat request types, stops, answers or files into a session.
            Self::SupervisorPane { request, .. } => !matches!(
                request["kind"].as_str(),
                Some("history" | "prompt" | "payload" | "image" | "workspaceFiles")
            ),
            _ => matches!(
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
                    | Self::ContinueThread { .. }
                    | Self::SupervisorOpenSession { .. }
                    | Self::SupervisorChoose { .. }
            ),
        }
    }

    /// Memory ops: answered by the local memory store on every role, never forwarded.
    pub fn is_memory(&self) -> bool {
        matches!(
            self,
            Self::QueryMemories { .. } | Self::PutMemory { .. } | Self::ForgetMemory { .. }
        )
    }

    /// Pane-session ops: answered by the holder's message route, not by the thread store.
    pub fn is_supervisor_pane(&self) -> bool {
        matches!(
            self,
            Self::SupervisorSessions {}
                | Self::SupervisorMessages { .. }
                | Self::SupervisorOpenSession { .. }
                | Self::SupervisorChoose { .. }
                | Self::SupervisorPane { .. }
        )
    }

    /// The outbox ops of an older app, refused [`CHAT_TURN_RETIRED`] on every role.
    pub fn is_outbox(&self) -> bool {
        matches!(self, Self::OutboxList {} | Self::OutboxDiscard { .. })
    }

    /// An older app's chat turn, stream or outbox op: refused [`CHAT_TURN_RETIRED`] wherever a
    /// device or a machine sends it (a webhook's `sendTurn` goes to the hub's own HTTP instead).
    pub fn is_retired_chat_turn(&self) -> bool {
        self.is_outbox()
            || matches!(
                self,
                Self::SendTurn { .. } | Self::CancelTurn { .. } | Self::ResumeStream { .. }
            )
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

/// Who asked: the owner at this machine, a same-account standby machine, or a paired device.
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

/// The `originMachineId` a paired device's send is recorded with.
pub fn device_origin(device_id: &str) -> String {
    format!("device:{device_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process inside a pane may read the supervisor but never open, reconfigure or type into
    /// a session as the owner.
    #[test]
    fn session_ops_that_change_a_session_mutate() {
        let pane = |kind: &str| ChatOp::SupervisorPane {
            session: "s".into(),
            request: serde_json::json!({ "kind": kind }),
        };
        assert!(ChatOp::SupervisorOpenSession { title: "t".into() }.mutates());
        assert!(ChatOp::SupervisorChoose {
            session: "s".into(),
            agent: "claude".into(),
            model: None,
            effort: None,
        }
        .mutates());
        assert!(pane("send").mutates());
        assert!(!pane("history").mutates());
        assert!(!ChatOp::SupervisorSessions {}.mutates());
    }
}
