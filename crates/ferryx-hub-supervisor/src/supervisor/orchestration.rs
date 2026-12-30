//! Types shared by the parts of orchestration: splitting an owner command into child goals,
//! running them on any registered harness, and merging them into one report. A harness is only
//! ever named by its registered id; nothing here knows a product.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{HubError, Result};

/// One child goal of a plan, as the bot submits it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PlanPart {
    /// Unique in the plan; `after` names other parts by it.
    pub key: String,
    pub title: String,
    pub requirements: Vec<String>,
    #[serde(default)]
    pub checks: Vec<Value>,
    #[serde(default)]
    pub after: Vec<String>,
    /// Repository paths this part changes. Parts with overlapping scopes never run together.
    #[serde(default)]
    pub write_scope: Vec<String>,
    /// Registered harness id; the hub's default when absent.
    #[serde(default)]
    pub harness: Option<String>,
    /// One of the owner's accounts of `harness`; the harness's own sign-in when absent.
    #[serde(default)]
    pub account: Option<String>,
}

/// An MCP server an agent connects to (stdio). `command` must be absolute.
#[derive(Clone, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Secrets of the server's process, handed again to a continued conversation.
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRequest {
    pub run_id: String,
    pub harness_id: String,
    pub model: Option<String>,
    pub cwd: String,
    pub prompt: String,
    /// Continue this thread instead of creating one.
    pub thread: Option<String>,
    pub image_paths: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The permission mode of a new thread, one of [`HarnessInfo::permissions`]; the harness's
    /// own default when absent. A thread keeps the mode it was created with, so a continued
    /// thread names none.
    pub permission: Option<String>,
    /// Reasoning effort of this turn and the thread's later ones, one of
    /// [`HarnessInfo::efforts`]; unchanged when absent.
    pub effort: Option<String>,
    /// Whether the agent may ask the vault to use a secret ([`crate::vault_pass`]). Only for work
    /// the owner started.
    pub vault_access: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    Started {
        thread: String,
    },
    Text(String),
    /// A tool call started (`done` false) or ended; `id` pairs the two, `failed` says an ended
    /// call did not succeed.
    Tool {
        id: String,
        name: String,
        done: bool,
        failed: bool,
    },
    NeedsAnswer {
        request_id: String,
        prompt: Value,
    },
    Usage {
        tokens: u64,
    },
    Ended(RunEnd),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    Succeeded { response: String },
    Failed { code: String, message: String },
    Stopped,
}

/// What a harness reports it can do; a missing ability is shown to the owner, never guessed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInfo {
    pub id: String,
    pub label: String,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub steer: bool,
    pub resume: bool,
    pub images: bool,
    pub mcp: bool,
    pub models: Vec<String>,
    /// The permission modes a new thread can be given.
    pub permissions: Vec<String>,
    /// The reasoning effort levels a run can name.
    #[serde(default)]
    pub efforts: Vec<String>,
}

/// The one way the hub runs an agent, as the bot's core or as a worker.
#[async_trait]
pub trait AgentHost: Send + Sync {
    async fn harnesses(&self) -> Result<Vec<HarnessInfo>>;
    /// Starts one turn. The receiver ends after [`RunEvent::Ended`].
    async fn run(&self, request: RunRequest) -> Result<tokio::sync::mpsc::Receiver<RunEvent>>;
    async fn steer(&self, thread: &str, text: &str) -> Result<()>;
    async fn answer(&self, thread: &str, request_id: &str, answer: Value) -> Result<()>;
    async fn stop(&self, thread: &str) -> Result<()>;
    async fn close(&self, thread: &str) -> Result<()>;

    /// What a run on `harness` is handed so that it uses the owner's agent account `account`; the
    /// error says why it cannot and names the accounts there are.
    async fn account_env(&self, harness: &str, account: &str) -> Result<Vec<(String, String)>> {
        Err(HubError::config(format!(
            "this host has no account {account} for harness {harness}"
        )))
    }
}

/// The owner's named agent accounts, which the application around the hub stores. It reads files,
/// so callers keep it off the async workers.
pub trait AgentAccounts: Send + Sync {
    /// [`AgentHost::account_env`].
    fn env(
        &self,
        harness: &str,
        account: &str,
    ) -> std::result::Result<Vec<(String, String)>, String>;
}
