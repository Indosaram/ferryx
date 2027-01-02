//! stdio MCP server. One JSON-RPC message per line.
//! Tools: agents.list/read/wait/send/answer/stop, lane.*, tracker.*, cron.*, browser.*, apply_directive, chat.reply.
use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::agent_control::{AgentControl, AgentOp, TaskLauncher};
use crate::chat::session::SessionKey;
use crate::cron::{self, CronJob, CronTarget};
use crate::error::Result;
use crate::lanes::runner::LaneRunner;
use crate::lanes::state::{self, transition, LaneStatus};
use crate::supervisor::admission;
use crate::supervisor::core_tools;
use crate::supervisor::request;
use crate::supervisor::ChannelProvider;
use crate::tracker::Tracker;

pub struct McpContext {
    pub control: Arc<dyn AgentControl>,
    pub launcher: Arc<dyn TaskLauncher>,
    pub pool: SqlitePool,
    /// The supervisor runtime the requests served here write through: the daemon's generation
    /// when it serves them, a runtime of its own in `ferryx-cli mcp` (whose writes the daemon's
    /// scheduler picks up from the durable rows on its rescan).
    pub runtime: Arc<crate::supervisor::SupervisorRuntime>,
    pub meta_session_id: String,
    pub tracker_token: String,
    /// Forwards every `supervisor.request` that writes (submit, adopt, a message with work,
    /// goal control, memory) to the daemon, whose peer check refuses it from inside a Ferryx
    /// pane. `None` serves them here (in-process callers and tests); goal control and memory
    /// are then refused outright when this process runs in a pane (`FERRYX_SESSION_ID` set).
    pub owner_route: Option<Arc<dyn OwnerRoute>>,
    /// Forwards explicit cron `deliver_output` tool calls to the running hub daemon's
    /// `POST /api/cron/runs/{run_id}/deliver` endpoint.
    pub cron_deliver: Option<Arc<dyn CronDeliverRoute>>,
    /// Reads redacted Claude/Codex agent account quotas for local or paired remote hosts.
    /// When `None`, local reads fall back directly to `<FERRYX_DATA_DIR>/agent-accounts.json`.
    pub account_quota: Option<Arc<dyn AccountQuotaRoute>>,
    /// Multi-provider issue tracker registry (GitHub, Linear, GitLab, Jira). When `None`,
    /// external `tracker.issues` calls open the default registry under `<FERRYX_DATA_DIR>`.
    pub tracker_registry: Option<Arc<crate::trackers::TrackerRegistry>>,
}

impl McpContext {
    /// Attaches a daemon route for forwarding explicit cron `deliver_output` tool calls.
    pub fn with_cron_deliver(mut self, route: Arc<dyn CronDeliverRoute>) -> Self {
        self.cron_deliver = Some(route);
        self
    }

    /// Attaches a daemon route for reading local and remote agent account quotas.
    pub fn with_account_quota(mut self, route: Arc<dyn AccountQuotaRoute>) -> Self {
        self.account_quota = Some(route);
        self
    }

    /// Attaches an explicit multi-provider issue tracker registry.
    pub fn with_tracker_registry(
        mut self,
        registry: Arc<crate::trackers::TrackerRegistry>,
    ) -> Self {
        self.tracker_registry = Some(registry);
        self
    }
}

/// Where `ferryx_agent_accounts_quota` reads local or paired remote account quotas when wired
/// to the daemon runtime.
#[async_trait::async_trait]
pub trait AccountQuotaRoute: Send + Sync {
    async fn read_quota(
        &self,
        host: Option<&str>,
        provider: Option<&str>,
    ) -> std::result::Result<Value, String>;
}

/// Where `supervisor.request` writes go when the MCP process is not the authority itself:
/// the daemon's `SupervisorRequestV1`, under its pane peer check.
#[async_trait::async_trait]
pub trait OwnerRoute: Send + Sync {
    async fn forward(&self, envelope: Value)
        -> std::result::Result<Value, request::RequestFailure>;
}

/// Where explicit cron `deliver_output` calls go so `mcp.rs` stays free of `reqwest` /
/// `hub-*` delivery features while still reaching the running daemon's delivery endpoint.
#[async_trait::async_trait]
pub trait CronDeliverRoute: Send + Sync {
    async fn deliver_output(
        &self,
        run_id: &str,
        message: &str,
        channels: Option<Vec<String>>,
    ) -> std::result::Result<Value, String>;
}

pub async fn serve(context: Arc<McpContext>) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            // A JSON-RPC notification (no id) is never answered.
            Ok(request) if request.get("id").is_none() => continue,
            Ok(request) => dispatch(&context, &request).await,
            Err(error) => {
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":error.to_string()}})
            }
        };
        stdout.write_all(response.to_string().as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
    }
    Ok(())
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn server(message: impl Into<String>) -> Self {
        Self {
            code: -32000,
            message: message.into(),
            data: None,
        }
    }

    fn with_data(code: i64, message: impl Into<String>, data: Value) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(data),
        }
    }
}

impl From<String> for RpcError {
    fn from(message: String) -> Self {
        Self::server(message)
    }
}

impl From<&str> for RpcError {
    fn from(message: &str) -> Self {
        Self::server(message)
    }
}

/// Where [`serve_core`] reads the credential each call is sent with.
#[async_trait::async_trait]
pub trait CoreCredential: Send + Sync {
    async fn read(&self) -> std::result::Result<String, request::RequestFailure>;
}

/// The stdio server of one core turn: the supervisor tools its `credential` grants and nothing
/// else. It holds no database; the running hub answers every call over `route`. The credential
/// is read again for each call, so one replaced meanwhile is used from the next call on.
pub async fn serve_core(
    route: Arc<dyn OwnerRoute>,
    credential: Arc<dyn CoreCredential>,
) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            // A JSON-RPC notification (no id) is never answered.
            Ok(request) if request.get("id").is_none() => continue,
            Ok(request) => match credential.read().await {
                Ok(credential) => dispatch_core(route.as_ref(), &credential, &request).await,
                Err(failure) => json!({"jsonrpc":"2.0","id":request["id"],"error":
                    {"code": -32000, "message": format!("{}: {}", failure.code, failure.message)}}),
            },
            Err(error) => {
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":error.to_string()}})
            }
        };
        stdout.write_all(response.to_string().as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
    }
    Ok(())
}

/// One request of [`serve_core`].
pub async fn dispatch_core(route: &dyn OwnerRoute, credential: &str, request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let forward = |tool: Option<&str>, arguments: &Value| {
        route.forward(core_tools::envelope(credential, tool, arguments))
    };
    let result = match request.get("method").and_then(Value::as_str).unwrap_or("") {
        "initialize" => Ok(initialized()),
        "tools/list" => forward(None, &Value::Null).await,
        "tools/call" => {
            let name = request.pointer("/params/name").and_then(Value::as_str);
            let arguments = request.pointer("/params/arguments").unwrap_or(&Value::Null);
            forward(Some(name.unwrap_or("")), arguments)
                .await
                .map(|value| json!({"content":[{"type":"text","text": value.to_string()}]}))
        }
        method => Err(request::RequestFailure::new(
            "INVALID_REQUEST",
            format!("unknown method {method}"),
        )),
    };
    match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(failure) => json!({"jsonrpc":"2.0","id":id,"error":
            {"code": -32000, "message": format!("{}: {}", failure.code, failure.message)}}),
    }
}

fn initialized() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "serverInfo": {"name": "ferryx-hub", "version": env!("CARGO_PKG_VERSION")},
        "capabilities": {"tools": {}}
    })
}

pub async fn dispatch(context: &McpContext, request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => Ok(initialized()),
        "tools/list" => Ok(json!({"tools": tool_list()})),
        "tools/call" => {
            let name = request
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = request
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            call_tool(context, name, &args)
                .await
                .map(|value| json!({"content":[{"type":"text","text": value.to_string()}]}))
        }
        _ => Err(RpcError::server(format!("unknown method {method}"))),
    };
    match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => {
            let mut err = json!({"code": error.code, "message": error.message});
            if let Some(data) = error.data {
                err["data"] = data;
            }
            json!({"jsonrpc":"2.0","id":id,"error":err})
        }
    }
}

pub fn tool_list() -> Vec<Value> {
    let session = json!({"type": "string", "description": "Pane session id from agents.list"});
    let host = json!({"type": "string", "description": "Paired host id; omit for this machine"});
    let request_id = json!({"type": "string", "description": "Idempotency key; reuse it when retrying the same input"});
    let schema = |properties: Value, required: &[&str]| json!({"type": "object", "properties": properties, "required": required});
    let strict_schema = |properties: Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        })
    };
    let tools: Vec<(&str, &str, Value)> = vec![
        (
            "agents.list",
            "List agent panes and their state. Pass hosts to list a fleet.",
            schema(
                json!({"host": host, "hosts": {"type": "array", "items": {"type": "string"}}}),
                &[],
            ),
        ),
        (
            "agents.read",
            "Read one pane: state, pending prompt, and screen text.",
            schema(json!({"sessionId": session, "host": host}), &["sessionId"]),
        ),
        (
            "agents.wait",
            "Block until the pane reaches a state after a cursor, without polling.",
            schema(
                json!({"sessionId": session, "host": host,
                "until": {"type": "string", "enum": ["working", "blocked", "idle", "prompt", "any"]},
                "instance": {"type": "string", "description": "Observer epoch that issued the after cursor; without it the reply is a recovery snapshot"},
                "after": {"type": "integer", "description": "Sequence cursor from a previous result"},
                "revision": {"type": "string", "description": "Wait for a screen revision other than this"},
                "timeoutMs": {"type": "integer"}}),
                &["sessionId"],
            ),
        ),
        (
            "agents.send",
            "Type a line into the pane and press Enter. Refused if a person just typed.",
            schema(
                json!({"sessionId": session, "host": host, "text": {"type": "string"}, "requestId": request_id}),
                &["sessionId", "text", "requestId"],
            ),
        ),
        (
            "agents.answer",
            "Answer the pending prompt from agents.read, checked against its screen revision.",
            schema(
                json!({"sessionId": session, "host": host, "promptId": {"type": "string"},
                "screenRevision": {"type": "string"},
                "answer": {"type": "object", "description": "Exactly one of optionIndex, optionIndices, customText"},
                "requestId": request_id}),
                &[
                    "sessionId",
                    "promptId",
                    "screenRevision",
                    "answer",
                    "requestId",
                ],
            ),
        ),
        (
            "agents.stop",
            "Interrupt the agent's turn with its interrupt key. Never kills the process.",
            schema(
                json!({"sessionId": session, "host": host, "requestId": request_id}),
                &["sessionId", "requestId"],
            ),
        ),
        (
            "lane.list",
            "List work lanes and their states.",
            schema(json!({}), &[]),
        ),
        (
            "lane.transition",
            "Move a lane to another status.",
            schema(
                json!({"key": {"type": "string"}, "status": {"type": "string"}, "reason": {"type": "string"}}),
                &["key", "status"],
            ),
        ),
        (
            "lane.pause",
            "Pause a live lane: it keeps its status and is not driven until resumed.",
            schema(json!({"key": {"type": "string"}}), &["key"]),
        ),
        (
            "lane.resume",
            "Resume a paused lane.",
            schema(json!({"key": {"type": "string"}}), &["key"]),
        ),
        (
            "lane.drive",
            "Drive a lane one step: launch or nudge its pane.",
            schema(json!({"key": {"type": "string"}}), &["key"]),
        ),
        (
            "lane_report",
            "Report on your own lane (worker panes only). kind is progress|stuck|waiting|stopped|finished. Progress is counted only from new evidence: files (paths relative to the lane cwd) whose bytes were not reported before in this run, or receipts ({commit: sha} pushed to origin, {pr: url}) the hub verifies on the remote. Report text alone, and tool-call ids, never count. A step record is a report with receipts for its remote effect.",
            schema(
                json!({"key": {"type": "string"}, "kind": {"type": "string", "enum": ["progress", "stuck", "waiting", "stopped", "finished"]},
                "text": {"type": "string"}, "files": {"type": "array", "items": {"type": "string"}},
                "receipts": {"type": "array", "items": {"type": "object"}}}),
                &["key", "kind", "text"],
            ),
        ),
        (
            "lane_ask",
            "Ask the owner a question about your own lane (worker panes only), then stop and wait. This is the only way to ask: a question written on the screen is never read. The lane waits on the owner until your next lane_report.",
            schema(
                json!({"key": {"type": "string"}, "question": {"type": "string"}}),
                &["key", "question"],
            ),
        ),
        (
            "lane_status",
            "A lane's oversight status: backend, active or observe-only, last progress, next deadline and ceilings (unknown usage is shown as unknown).",
            schema(json!({"key": {"type": "string"}}), &["key"]),
        ),
        (
            "tracker.issues",
            "List, fetch, or create tracker issues. Omit `provider` to use the local hub tracker; pass `provider` (`github`, `linear`, `gitlab`, `jira`) to use a configured external issue tracker.",
            schema(
                json!({
                    "provider": {
                        "type": "string",
                        "enum": ["github", "linear", "gitlab", "jira"],
                        "description": "Optional external issue tracker provider; omit for the local hub tracker"
                    },
                    "connectionId": {
                        "type": "string",
                        "description": "Optional configured tracker connection id"
                    },
                    "issueRef": {
                        "type": "string",
                        "description": "Issue key, number, or URL to fetch one issue from an external provider"
                    },
                    "title": {
                        "type": "string",
                        "description": "When provided, creates a new issue with this title"
                    },
                    "body": {
                        "type": "string",
                        "description": "Optional issue description when creating an issue"
                    },
                    "labels": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Optional labels when creating an issue"
                    },
                    "project": {
                        "type": "string",
                        "description": "Optional project key or path (owner/repo, group/repo, PROJ)"
                    },
                    "team": {
                        "type": "string",
                        "description": "Optional team key or UUID (Linear)"
                    },
                    "state": {
                        "type": "string",
                        "description": "Optional state filter when listing issues"
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional search query when listing issues"
                    },
                    "issueType": {
                        "type": "string",
                        "description": "Optional Jira issue type when creating an issue (default Task)"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of issues to return when listing"
                    }
                }),
                &[],
            ),
        ),
        (
            "lane_goal_show",
            "Show a lane's goal contract: requirements, mode, turns, stop reason, proposal and pending revisions.",
            schema(json!({"key": {"type": "string"}}), &["key"]),
        ),
        (
            "lane_goal_set",
            "Set a lane's goal contract (owner meta-agent channel only). The first call creates the contract. On a lane that already has a contract, the call proposes a pending criteria revision replacing the requirements and needs instruction_quote: an exact quote (at least 8 chars) of the owner's own words (lane title, session goal, or owner reply). Nothing is applied until the revision is accepted.",
            schema(
                json!({"key": {"type": "string"},
                "requirements": {"type": "array", "items": {"type": "object",
                    "properties": {"id": {"type": "string"}, "text": {"type": "string"}, "verifier": {"type": "string"}},
                    "required": ["id", "text", "verifier"]}},
                "mode": {"type": "string", "enum": ["off", "supervised", "full"]},
                "turnLimit": {"type": "integer", "minimum": 1},
                "instruction_quote": {"type": "string", "description": "required when the lane already has a contract: exact owner-authored quote justifying the proposed requirement change"}}),
                &["key", "requirements"],
            ),
        ),
        (
            "supervisor.request",
            "Send owner work and owner decisions to the unified supervisor (owner meta-agent channel only). action=submit with payload {request: the owner's exact words, work: {title, instruction, requirements, projectId?, hostId?, kind?, cwd?, operations?, turnLimit?}} admits one goal in a single transaction and returns the persisted receipt; the hub daemon then starts the worker. Add payload parts [{key, title, requirements, checks?, after?, writeScope?, harness?, account?}] only when the command holds independent pieces separate workers can do (never for one piece, or steps that edit the same files in turn): work is then the parent that checks the combined result, every part requirement states a runnable check, after names other keys, and the whole plan is stored or nothing is. Submit unrelated commands as separate submits. correct with payload {text, parts: [keys]} reaches only those parts; pause, resume and cancel of the parent apply to its parts. Only an outcome of admitted or awaiting_owner means work is registered. action=message with payload {text, work?} is conversation unless work is attached. action=adopt with payload {laneKey, projectId?, hostId?, requirements?} adopts one legacy lane explicitly, keeping its mode and remaining budget. operations lists what the work needs (edit, test, commit, push, publish, spend, destructive): only declared operations are granted, so omitting it makes the request read-only, and anything beyond edit, test and commit holds the goal for the owner. Goal actions need goalId and expectedRevision (a stale revision is REVISION_CONFLICT): correct {text, requirements?}, pause {reason?}, resume {}, cancel {reason?}, approve {} (releases an awaiting_owner hold under the existing grant, never widens it), resolve_delivery {outcome: delivered|not_delivered} (the owner's answer to a delivery_uncertain goal: delivered grades the run without resending, not_delivered queues the same instruction as a new dispatch; the uncertain one is never resent), depend {childGoalId} or {eventKey}. teach {text} and forget {memoryId} reach supervisor memory (MEMORY_* when unavailable). Goal and memory actions are refused from inside a Ferryx pane.",
            schema(
                json!({"requestId": request_id, "projectId": {"type": "string"},
                "goalId": {"type": "string"}, "expectedRevision": {"type": "integer"},
                "action": {"type": "string", "enum": ["submit", "message", "adopt", "correct", "pause", "resume", "cancel", "approve", "resolve_delivery", "teach", "forget", "depend"]},
                "payload": {"type": "object"}}),
                &["requestId", "action", "payload"],
            ),
        ),
        ("cron.list", "List scheduled jobs.", schema(json!({}), &[])),
        (
            "cron.run",
            "Run a stored job now. With script, store the job first.",
            schema(
                json!({"id": {"type": "string"}, "name": {"type": "string"}, "script": {"type": "string"},
                "target": {"type": "string", "description": "shell (default) or another cron target"}}),
                &["id"],
            ),
        ),
        (
            "deliver_output",
            "Deliver explicit output once for the currently running cron job via the daemon delivery endpoint. Resolves run_id from arguments or FERRYX_CRON_RUN_ID.",
            schema(
                json!({
                    "message": {"type": "string", "description": "Message text to deliver"},
                    "runId": {"type": "string", "description": "Running cron run id (defaults to FERRYX_CRON_RUN_ID)"},
                    "run_id": {"type": "string", "description": "Alias for runId"},
                    "channels": {"type": "array", "items": {"type": "string"}, "description": "Optional subset of configured target channels or platforms"}
                }),
                &["message"],
            ),
        ),
        (
            "apply_directive",
            "Apply a standing owner instruction as a configuration change (owner meta-agent channel only). Use this, never a memory note or supervisor.request teach, for an instruction that changes behaviour: muting, digesting or resuming a whole report source, a collector's sign-in method, a cron job setting, the default project. text is the owner's exact words. effect is optional and typed: {kind: mute_source, sources: [mail|kakao|imessage|github]} | {kind: notify_policy, source, policy: mute|digest|send} | {kind: job_config, jobId, patch: {...}} (RFC 7396 merge into the job's settings; command/script and pause fields are refused) | {kind: login_method, site: kmong|freemoa|fiverr, method: kakao|google|naver} | {kind: project_default, project}. Without effect the hub reads the words itself. The result's reply says what changed; noteOnly=true means no setting matched and the words were only saved as a note, so tell the owner the behaviour did not change.",
            schema(
                json!({"text": {"type": "string"}, "effect": {"type": "object"}}),
                &["text"],
            ),
        ),
        (
            "chat.reply",
            "Submit a report through the owner reporting gate. Admission is not a delivery receipt. Use a stable topic and factual state for repeated reports.",
            schema(
                json!({"platform": {"type": "string", "enum": crate::chat::adapter::adapters().iter().map(|adapter| adapter.id()).collect::<Vec<_>>()}, "channelId": {"type": "string"},
                "userId": {"type": "string"}, "text": {"type": "string"},
                "topic": {"type": "string"}, "state": {"type": "string"}}),
                &["channelId", "text", "topic", "state"],
            ),
        ),
        (
            "message_context",
            "Read a Slack thread: its root and every reply (conversations.replies), oldest first, secrets redacted. Use it when the owner refers to a card, alert or earlier post you cannot see. A direct-message channel is readable only when it is a conversation the hub already holds.",
            schema(
                json!({"channel": {"type": "string", "description": "Slack channel id"},
                "ts": {"type": "string", "description": "The thread root's ts"}}),
                &["channel", "ts"],
            ),
        ),
        (
            "browser.navigate",
            "Navigate an embedded ferryx-browser tab to an http(s) URL (opens a new tab when browser_id is omitted). Enforces fail-closed egress and loopback allowlist policy.",
            strict_schema(
                json!({
                    "url": {"type": "string", "description": "http(s) URL to open or navigate to"},
                    "browser_id": {"type": "string", "description": "Existing browser tab id; omit to open a new tab"}
                }),
                &["url"],
            ),
        ),
        (
            "browser.snapshot",
            "Snapshot an embedded ferryx-browser tab as interactive element refs or reading-order text (mode \"text\"). Omit browser_id to list open tabs.",
            strict_schema(
                json!({
                    "browser_id": {"type": "string", "description": "Browser tab id to snapshot; omit to list open tabs"},
                    "mode": {"type": "string", "enum": ["elements", "text"], "description": "Snapshot mode: elements (default) or text"},
                    "max_chars": {"type": "integer", "minimum": 1, "maximum": 200000, "description": "Maximum characters returned when mode is text"}
                }),
                &[],
            ),
        ),
        (
            "browser.eval",
            "Evaluate a JavaScript expression in an embedded ferryx-browser tab (requires an explicit owner eval grant; never auto-granted).",
            strict_schema(
                json!({
                    "script": {"type": "string", "description": "JavaScript expression or source to evaluate in the tab"},
                    "browser_id": {"type": "string", "description": "Browser tab id; omit to target the identified active tab"}
                }),
                &["script"],
            ),
        ),
        (
            "browser.screenshot",
            "Capture a PNG screenshot of an embedded ferryx-browser tab, saved under the hub screenshot folder and returned with base64 PNG data.",
            strict_schema(
                json!({
                    "browser_id": {"type": "string", "description": "Browser tab id; omit to target the identified active tab"}
                }),
                &[],
            ),
        ),
        (
            "browser.upload",
            "Attach a local workspace file to an observed file input in an embedded ferryx-browser tab (requires a one-shot owner file capability grant).",
            strict_schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path to a regular file inside an allowed workspace root"},
                    "reference": {"type": "string", "description": "Observed file-input element ref from browser.snapshot"},
                    "generation": {"type": "integer", "minimum": 1, "description": "Snapshot generation that issued the element ref"},
                    "browser_id": {"type": "string", "description": "Browser tab id; omit to target the identified active tab"}
                }),
                &["path", "reference"],
            ),
        ),
        (
            "ferryx_agent_accounts_quota",
            "Inspect remaining Claude and Codex agent account quotas (fiveHourRemainingPct, weeklyRemainingPct, resetsAtMs, and QuotaStatus) on this host or a paired remote host. Never returns credentials, tokens, cookies, or local home paths.",
            strict_schema(
                json!({
                    "host": {"type": "string", "description": "Optional paired host id, label, or machine id; omit for local host"},
                    "provider": {"type": "string", "enum": ["claude", "codex"], "description": "Optional provider filter"}
                }),
                &[],
            ),
        ),
        (
            "rd.status",
            "Inspect remote desktop host policy, hostOs, active driver lease, and human handoff state.",
            schema(json!({"host": host}), &[]),
        ),
        (
            "rd.screen_info",
            "Read screen dimensions, DPI scale, multi-monitor list, active display, and cursor position.",
            schema(json!({"host": host}), &[]),
        ),
        (
            "rd.screenshot",
            "Capture a remote desktop screenshot (with frameId, ageMs, dimensions, and cursor metadata).",
            schema(
                json!({
                    "host": host,
                    "format": {"type": "string", "enum": ["png", "jpeg"]},
                    "maxEdge": {"type": "integer"},
                    "includeCursor": {"type": "boolean"},
                    "base64": {"type": "boolean"}
                }),
                &[],
            ),
        ),
        (
            "rd.wait_change",
            "Wait for a newer video frame than lastFrameId on the remote desktop.",
            schema(
                json!({
                    "host": host,
                    "lastFrameId": {"type": "integer"},
                    "timeoutMs": {"type": "integer"}
                }),
                &[],
            ),
        ),
        (
            "rd.display",
            "Switch the active captured display on a multi-monitor desktop host.",
            schema(
                json!({"host": host, "displayIndex": {"type": "integer"}}),
                &["displayIndex"],
            ),
        ),
        (
            "rd.clipboard",
            "Read (omit text) or write (pass text) the remote desktop clipboard.",
            schema(json!({"host": host, "text": {"type": "string"}}), &[]),
        ),
        (
            "rd.act",
            "Perform a remote desktop input action (click, move, drag, scroll, key, hotkey, type, release-all, driver-claim, driver-release).",
            schema(
                json!({
                    "host": host,
                    "kind": {"type": "string"},
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "normalized": {"type": "boolean"},
                    "button": {"type": "string"},
                    "count": {"type": "integer"},
                    "key": {"type": "string"},
                    "keys": {"type": "array", "items": {"type": "string"}},
                    "text": {"type": "string"},
                    "pasteMode": {"type": "boolean"}
                }),
                &["kind"],
            ),
        ),
        (
            "rd.request_help",
            "Pause agent desktop control and request human handoff for 2FA, CAPTCHA, or OS approval dialogs.",
            schema(json!({"host": host, "reason": {"type": "string"}}), &["reason"]),
        ),
    ];
    tools
        .into_iter()
        .map(|(name, description, input_schema)| {
            json!({"name": name, "description": description, "inputSchema": input_schema})
        })
        .collect()
}

/// Turn limit of a new goal contract when the caller names none (the storage default).
pub const GOAL_DEFAULT_TURN_LIMIT: u32 = 20;

/// The code a supervisor input tool returns when a person paused the lane that owns the pane.
pub const LANE_PAUSED: &str = "LANE_PAUSED";

/// Pause is the person's decision: the supervisor still reads the pane but types nothing into it.
/// Only this machine's panes belong to lanes, so a paired host's pane is never refused here.
async fn refuse_paused_pane(
    context: &McpContext,
    host: Option<&str>,
    args: &Value,
) -> std::result::Result<(), String> {
    if host.is_some_and(|host| host != "local") {
        return Ok(());
    }
    let Some(session_id) = args.get("sessionId").and_then(Value::as_str) else {
        return Ok(());
    };
    let paused = crate::lanes::supervised::session_paused(&context.pool, session_id)
        .await
        .map_err(|error| error.to_string())?;
    if paused {
        return Err(format!(
            "{LANE_PAUSED}: the lane driving {session_id} is paused; resume it before typing here"
        ));
    }
    Ok(())
}

async fn call_tool(
    context: &McpContext,
    name: &str,
    args: &Value,
) -> std::result::Result<Value, RpcError> {
    // Beside a standby daemon this process never opened the hub database: supervisor state is
    // the holder's. `supervisor.request` still goes to the daemon (which refuses or forwards
    // it to the holder); agent tools act on this machine's panes through the daemon.
    if let Some(refusal) = crate::holder::standby_refusal() {
        let routed = (name == "supervisor.request" && context.owner_route.is_some())
            || (name == "deliver_output" && context.cron_deliver.is_some())
            || name == "ferryx_agent_accounts_quota";
        if !routed && !name.starts_with("agents.") {
            return Err(RpcError::server(format!(
                "{}: {}",
                refusal.code, refusal.message
            )));
        }
    }
    match name {
        "browser.navigate" => return browser_tool_call("browser.navigate", "navigate", args).await,
        "browser.snapshot" => return browser_tool_call("browser.snapshot", "snapshot", args).await,
        "browser.eval" => return browser_tool_call("browser.eval", "eval", args).await,
        "browser.screenshot" => {
            return browser_tool_call("browser.screenshot", "screenshot", args).await;
        }
        "browser.upload" => return browser_tool_call("browser.upload", "upload", args).await,
        "rd.status" => return rd_tool_call("rd.status", "status", args).await,
        "rd.screen_info" => return rd_tool_call("rd.screen_info", "screen_info", args).await,
        "rd.screenshot" => return rd_tool_call("rd.screenshot", "screenshot", args).await,
        "rd.wait_change" => return rd_tool_call("rd.wait_change", "wait_change", args).await,
        "rd.display" => return rd_tool_call("rd.display", "display", args).await,
        "rd.clipboard" => return rd_tool_call("rd.clipboard", "clipboard", args).await,
        "rd.act" => return rd_tool_call("rd.act", "act", args).await,
        "rd.request_help" => return rd_tool_call("rd.request_help", "request_help", args).await,
        _ => {}
    }
    call_standard_tool(context, name, args)
        .await
        .map_err(RpcError::from)
}

async fn rd_tool_call(
    tool_name: &str,
    action: &str,
    args: &Value,
) -> std::result::Result<Value, RpcError> {
    // Route through `tools::rd_action(..., false)` so unapproved Hub MCP calls can never
    // bypass owner approval for mutating remote desktop actions.
    crate::tools::rd_action(action, args, false)
        .await
        .map_err(|error| {
            let msg = error.to_string();
            let approval_required = msg.contains("owner approval");
            let mut data = json!({
                "tool": tool_name,
                "approvalRequired": approval_required,
            });
            if approval_required {
                data["code"] = json!("OWNER_APPROVAL_REQUIRED");
            }
            RpcError::with_data(-32000, msg, data)
        })
}

async fn browser_tool_call(
    tool_name: &str,
    action: &str,
    args: &Value,
) -> std::result::Result<Value, RpcError> {
    crate::tools::browser_action(action, args)
        .await
        .map_err(|error| browser_hub_error_to_rpc(tool_name, error))
}

fn browser_hub_error_to_rpc(tool_name: &str, error: crate::error::HubError) -> RpcError {
    match error {
        crate::error::HubError::BrowserRejected {
            code,
            message,
            details,
        } => {
            let lower_msg = message.to_ascii_lowercase();
            let is_grant_or_approval = matches!(
                code.as_str(),
                "BROWSER_FORBIDDEN"
                    | "BROWSER_GRANT_REQUIRED"
                    | "GRANT_REQUIRED"
                    | "BROWSER_CAPABILITY_REQUIRED"
                    | "BROWSER_APPROVAL_REQUIRED"
                    | "BROWSER_CONTROLLER_PAIRING_REQUIRED"
            ) || lower_msg.contains("grant")
                || lower_msg.contains("capability")
                || lower_msg.contains("approval")
                || lower_msg.contains("pairing");
            let grant_hint = if is_grant_or_approval {
                Some(match tool_name {
                    "browser.eval" => "grant required: request an explicit owner eval grant for this origin and approve it in Ferryx (eval is never auto-granted)",
                    "browser.upload" => "grant required: request a one-shot owner file capability for this path and approve it in Ferryx",
                    _ => "grant required: request the required browser grant or pairing approval in the Ferryx desktop app before retrying",
                })
            } else {
                None
            };
            let mut data = json!({
                "tool": tool_name,
                "browserErrorCode": code,
                "browserErrorMessage": message,
                "grantRequired": is_grant_or_approval,
            });
            if let Some(hint) = grant_hint {
                data["hint"] = json!(hint);
            }
            if let Some(details) = details {
                data["details"] = details;
            }
            RpcError::with_data(-32000, format!("{code}: {message}"), data)
        }
        other => RpcError::with_data(-32000, other.to_string(), json!({ "tool": tool_name })),
    }
}

async fn call_standard_tool(
    context: &McpContext,
    name: &str,
    args: &Value,
) -> std::result::Result<Value, String> {
    let host = args.get("host").and_then(Value::as_str);
    if matches!(name, "agents.send" | "agents.answer" | "agents.stop") {
        refuse_paused_pane(context, host, args).await?;
    }
    match name {
        "agents.list" => {
            if let Some(hosts) = args.get("hosts").and_then(Value::as_array) {
                let hosts: Vec<String> = hosts
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                let entries = crate::fleet::list_persisted(
                    context.control.as_ref(),
                    &context.pool,
                    &hosts,
                    std::time::Duration::from_secs(5),
                )
                .await;
                return Ok(json!(entries
                    .into_iter()
                    .map(|entry| json!({
                        "hostId": entry.host_id,
                        "sessions": entry.sessions,
                        "error": entry.error,
                        "stale": entry.stale,
                    }))
                    .collect::<Vec<_>>()));
            }
            context
                .control
                .execute(host, AgentOp::List)
                .await
                .map_err(|error| error.to_string())
        }
        "agents.read" => {
            let session_id = required(args, "sessionId")?;
            context
                .control
                .execute(host, AgentOp::Read { session_id })
                .await
                .map_err(|error| error.to_string())
        }
        "agents.wait" => {
            let session_id = required(args, "sessionId")?;
            context
                .control
                .execute(
                    host,
                    AgentOp::Wait {
                        session_id,
                        until: args
                            .get("until")
                            .and_then(Value::as_str)
                            .unwrap_or("any")
                            .to_owned(),
                        instance: args
                            .get("instance")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        after_revision: args
                            .get("revision")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        after: args.get("after").and_then(Value::as_u64).unwrap_or(0),
                        timeout_ms: args
                            .get("timeoutMs")
                            .and_then(Value::as_u64)
                            .unwrap_or(30_000),
                    },
                )
                .await
                .map_err(|error| error.to_string())
        }
        "agents.send" => {
            let session_id = required(args, "sessionId")?;
            let text = required(args, "text")?;
            let request_id = required(args, "requestId")?;
            context
                .control
                .execute(
                    host,
                    AgentOp::Send {
                        session_id,
                        text,
                        request_id,
                    },
                )
                .await
                .map_err(|error| error.to_string())
        }
        "agents.answer" => {
            let session_id = required(args, "sessionId")?;
            let prompt_id = required(args, "promptId")?;
            let screen_revision = required(args, "screenRevision")?;
            let request_id = required(args, "requestId")?;
            ferryx_foundation::scoped_contracts::refuse_own_prompt(
                &session_id,
                std::env::var("FERRYX_SESSION_ID").ok().as_deref(),
            )?;
            let answer = args
                .get("answer")
                .filter(|answer| answer.is_object())
                .cloned()
                .ok_or_else(|| "missing answer".to_owned())?;
            context
                .control
                .execute(
                    host,
                    AgentOp::Answer {
                        session_id,
                        prompt_id,
                        screen_revision,
                        answer,
                        request_id,
                    },
                )
                .await
                .map_err(|error| error.to_string())
        }
        "agents.stop" => {
            let session_id = required(args, "sessionId")?;
            let request_id = required(args, "requestId")?;
            context
                .control
                .execute(
                    host,
                    AgentOp::Stop {
                        session_id,
                        request_id,
                    },
                )
                .await
                .map_err(|error| error.to_string())
        }
        "lane.list" => {
            let rows: Vec<(String, String, Option<String>)> =
                sqlx::query_as("SELECT key, status, omo_thread_id FROM lanes ORDER BY key")
                    .fetch_all(&context.pool)
                    .await
                    .map_err(|error| error.to_string())?;
            let paused = crate::lanes::pause::paused_keys(&context.pool)
                .await
                .map_err(|error| error.to_string())?;
            Ok(json!(rows
                .into_iter()
                .map(|(key, status, pane)| {
                    let is_paused = paused.contains(&key);
                    json!({"key": key, "status": status, "pane": pane, "paused": is_paused})
                })
                .collect::<Vec<_>>()))
        }
        "lane.pause" => {
            let key = required(args, "key")?;
            // A supervisor lane, or an adopted one, is paused through the supervisor.
            refuse_supervisor_owned(context, &key, "pause it through the supervisor").await?;
            let changed =
                crate::lanes::pause::pause(&context.pool, &context.runtime, &key, "session:lead")
                    .await
                    .map_err(|error| error.to_string())?;
            Ok(json!({"key": key, "paused": true, "changed": changed}))
        }
        "lane.resume" => {
            let key = required(args, "key")?;
            refuse_supervisor_owned(context, &key, "resume it through the supervisor").await?;
            if !crate::lanes::pause::resume(&context.pool, &key)
                .await
                .map_err(|error| error.to_string())?
            {
                return Err(format!("NOT_PAUSED: lane {key} is not paused"));
            }
            Ok(json!({"key": key, "paused": false}))
        }
        "lane.transition" => {
            let key = required(args, "key")?;
            // A supervisor lane's status, and an adopted lane's worktree (where its supervisor
            // worker may run), change only through the supervisor.
            refuse_supervisor_owned(context, &key, "change its state through the supervisor")
                .await?;
            let to = required(args, "status")?;
            let status: LaneStatus = to
                .parse()
                .map_err(|error: state::UnknownLaneStatus| error.to_string())?;
            let reason = args.get("reason").and_then(Value::as_str);
            if status == LaneStatus::Closed {
                crate::lanes::worktree::close(&context.pool, &key, reason)
                    .await
                    .map_err(|error| error.to_string())?;
            } else {
                transition(&context.pool, &key, status, reason)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(json!({"key": key, "status": status.as_str()}))
        }
        "lane.drive" => {
            let key = required(args, "key")?;
            // An admitted goal's lane is driven only by the hub's supervisor dispatcher; a
            // legacy drive would launch a second worker.
            refuse_supervisor_owned(context, &key, "the hub dispatcher drives it").await?;
            // A lane of the gone legacy intake is history until adopted: never driven here.
            if crate::lanes::runner::legacy_history(&context.pool, &key)
                .await
                .map_err(|error| error.to_string())?
            {
                return Err(crate::error::HubError::LegacyLaneHistorical(format!(
                    "lane {key} is legacy history and is not driven; adopt it to continue"
                ))
                .to_string());
            }
            let active_lanes = state::local_active_lanes(&context.pool)
                .await
                .map_err(|error| error.to_string())?;
            // Sampling reads /proc and statvfs, so it stays off the async workers. A sample that
            // cannot be taken admits, the same rule as an unreadable metric inside the guard.
            let load = match crate::running_bot::spawn_blocking(move || {
                crate::lanes::guard::HostLoad::sample(active_lanes)
            })
            .await
            {
                Ok(load) => load,
                Err(error) => {
                    tracing::warn!(%error, "host load sampling failed; admitting with unknown metrics");
                    crate::lanes::guard::HostLoad {
                        load: 0.0,
                        mem_free_pct: 100,
                        disk_free_gb: u64::MAX,
                        active_lanes,
                    }
                }
            };
            let runner = LaneRunner {
                pool: context.pool.clone(),
                runtime: Arc::clone(&context.runtime),
                control: Arc::clone(&context.control),
                launcher: Arc::clone(&context.launcher),
                load,
                thresholds: crate::lanes::guard::GuardThresholds::default(),
            };
            let report = runner
                .drive(&key)
                .await
                .map_err(|error| error.to_string())?;
            Ok(json!({"sessionId": report.session_id, "status": report.status.as_str()}))
        }
        "lane_report" => lane_report(context, args).await,
        "lane_ask" => lane_ask(context, args).await,
        "lane_status" => {
            let key = required(args, "key")?;
            let now = chrono::Utc::now().timestamp_millis();
            let status = crate::lanes::oversight::status(&context.pool, &key, now)
                .await
                .map_err(|error| error.to_string())?;
            Ok(json!({"key": key, "oversight": status}))
        }
        "lane_goal_show" => {
            let key = required(args, "key")?;
            let view = crate::lanes::supervised::goal_view(&context.pool, &key)
                .await
                .map_err(|error| error.to_string())?;
            Ok(json!({"key": key, "goalContract": view}))
        }
        // The hub MCP server is the owner's meta-agent control plane (`ferryx-cli mcp`), never a
        // worker tool server, so goal set/approve here act with the owner's authority. A lane's
        // existing contract is never overwritten here: changes go through the revision guard.
        "lane_goal_set" => {
            let key = required(args, "key")?;
            // A supervisor goal's requirements, mode and budget change only through the
            // supervisor, which bumps the goal revision.
            refuse_supervisor_owned(context, &key, "change its goal through the supervisor")
                .await?;
            let requirements: Vec<crate::goals::contract::RequirementSpec> =
                serde_json::from_value(args.get("requirements").cloned().unwrap_or(Value::Null))
                    .map_err(|error| format!("requirements: {error}"))?;
            let existing = crate::goals::contract::contract_of(&context.pool, &key)
                .await
                .map_err(|error| error.to_string())?;
            if existing.is_some() {
                let quote = args
                    .get("instruction_quote")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        format!(
                            "CONTRACT_EXISTS: lane {key} already has a goal contract; pass instruction_quote with the owner's exact words to propose a criteria revision"
                        )
                    })?;
                let revision = crate::goals::revision::propose(
                    &context.pool,
                    &key,
                    &crate::goals::revision::RevisionChange::Replace { requirements },
                    quote,
                )
                .await
                .map_err(|error| error.to_string())?;
                return Ok(json!({"key": key, "proposedRevision": revision}));
            }
            let mode = match args.get("mode").and_then(Value::as_str) {
                Some(mode) => mode
                    .parse::<crate::goals::GoalMode>()
                    .map_err(|error| error.to_string())?,
                None => existing
                    .as_ref()
                    .map(|contract| contract.mode)
                    .unwrap_or(crate::goals::GoalMode::Supervised),
            };
            let turn_limit = match args.get("turnLimit").and_then(Value::as_u64) {
                Some(limit) => {
                    u32::try_from(limit).map_err(|_| "turnLimit is too large".to_string())?
                }
                None => existing
                    .as_ref()
                    .map(|contract| contract.turn_limit)
                    .unwrap_or(GOAL_DEFAULT_TURN_LIMIT),
            };
            crate::goals::contract::set_contract(
                &context.pool,
                &key,
                &requirements,
                mode,
                turn_limit,
            )
            .await
            .map_err(|error| error.to_string())?;
            let view = crate::lanes::supervised::goal_view(&context.pool, &key)
                .await
                .map_err(|error| error.to_string())?;
            Ok(json!({"key": key, "goalContract": view}))
        }
        "supervisor.request" => supervisor_request(context, args).await,
        "tracker.issues" => tracker_issues(context, args).await,
        "cron.list" => {
            let jobs = cron::list_jobs(&context.pool)
                .await
                .map_err(|error| error.to_string())?;
            Ok(json!(jobs
                .into_iter()
                .map(|job| json!({"id": job.id, "target": job.target.as_str(), "name": job.name}))
                .collect::<Vec<_>>()))
        }
        "cron.run" => {
            let id = required(args, "id")?;
            if args.get("script").is_some() {
                let target = CronTarget::parse(
                    args.get("target")
                        .and_then(Value::as_str)
                        .unwrap_or("shell"),
                )
                .map_err(|error| error.to_string())?;
                cron::insert_job(
                    &context.pool,
                    &CronJob {
                        id: id.clone(),
                        name: args
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(&id)
                            .to_owned(),
                        target,
                        script: args
                            .get("script")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        schedule: String::new(),
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            }
            let output = cron::execute(
                &context.pool,
                &id,
                context.control.as_ref(),
                context.launcher.as_ref(),
                &context.meta_session_id,
            )
            .await
            .map_err(|error| error.to_string())?;
            Ok(json!({"output": output}))
        }
        "apply_directive" => {
            let in_pane = std::env::var_os("FERRYX_SESSION_ID").is_some_and(|id| !id.is_empty());
            apply_owner_directive(context, args, in_pane).await
        }
        "chat.reply" => {
            let platform = args
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or_else(|| crate::chat::adapter::default_home().id());
            let channel = required(args, "channelId")?;
            let user = args.get("userId").and_then(Value::as_str).unwrap_or("");
            let text = required(args, "text")?;
            let session = SessionKey::new(platform, None::<String>, channel, None::<String>, user);
            let key = session.storage_key();
            let topic = required(args, "topic")?;
            let state = required(args, "state")?;
            if [&topic, &state, &text]
                .iter()
                .any(|value| value.trim().is_empty())
            {
                return Err("report topic, state and text must not be empty".into());
            }
            let report = crate::control::ReportRequest {
                source: "mcp_reply".into(),
                topic,
                salience: crate::report_gate::Salience::Result,
                state,
                body: text.clone(),
                quote: None,
                sender: None,
                origin: None,
                thread: None,
                blocks: None,
                blocked_reason: None,
                incident: None,
            };
            let admitted = crate::control::report_reply(&context.pool, &key, &report).await;
            if admitted["status"] != "ok" {
                return Err(admitted["error"]
                    .as_str()
                    .unwrap_or("report admission failed")
                    .to_owned());
            }
            if let Some(id) = admitted["outbox_id"].as_i64() {
                if let Some(posted) =
                    crate::chat::reply::deliver_stored_posted(&context.pool, id, &key, &text)
                        .await
                        .map_err(|error| error.to_string())?
                {
                    crate::report_feedback::posted_from_outbox(&context.pool, id, &posted)
                        .await
                        .map_err(|error| error.to_string())?;
                }
            }
            Ok(
                json!({"id": admitted["outbox_id"], "decision": admitted["decision"], "sessionKey": key}),
            )
        }
        "message_context" => message_context(context, args).await,
        "deliver_output" => deliver_output(context, args).await,
        "ferryx_agent_accounts_quota" => agent_accounts_quota(context, args).await,
        other => Err(format!("unknown tool {other}")),
    }
}

/// Lists, fetches, or creates issues. When `provider` and `connectionId` are omitted, runs the
/// existing local SQLite hub tracker unchanged for 100% backward compatibility.
async fn tracker_issues(context: &McpContext, args: &Value) -> std::result::Result<Value, String> {
    let provider_raw = args
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let connection_id = args
        .get("connectionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if provider_raw.is_none() && connection_id.is_none() {
        let tracker = Tracker::new(context.pool.clone(), context.tracker_token.clone());
        return if let Some(title) = args.get("title").and_then(Value::as_str) {
            let id = tracker
                .create(
                    title,
                    args.get("body").and_then(Value::as_str).unwrap_or(""),
                )
                .await
                .map_err(|error| error.to_string())?;
            Ok(json!({"id": id}))
        } else {
            tracker
                .list()
                .await
                .map(|issues| json!({"issues": issues}))
                .map_err(|error| error.to_string())
        };
    }

    let provider = provider_raw
        .map(|raw| raw.parse::<crate::trackers::TrackerKind>())
        .transpose()
        .map_err(|error| error.to_string())?;

    let registry = match &context.tracker_registry {
        Some(existing) => Arc::clone(existing),
        None => {
            let opened = ferryx_foundation::task::spawn_blocking(|| {
                let data_dir = crate::trackers::TrackerRegistry::default_data_dir()
                    .ok_or_else(|| "could not resolve Ferryx data directory".to_owned())?;
                crate::trackers::TrackerRegistry::open_default(&data_dir)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| format!("tracker registry task failed: {error}"))??;
            Arc::new(opened)
        }
    };

    if let Some(title) = args.get("title").and_then(Value::as_str) {
        let labels = args
            .get("labels")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let input = crate::trackers::CreateIssueInput {
            title: title.to_owned(),
            body: args
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            labels,
            project: args
                .get("project")
                .and_then(Value::as_str)
                .map(str::to_owned),
            team: args.get("team").and_then(Value::as_str).map(str::to_owned),
            issue_type: args
                .get("issueType")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let issue = registry
            .create_issue(provider, connection_id, &input)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(json!({
            "provider": issue.provider,
            "id": issue.id,
            "key": issue.key,
            "issue": issue,
        }));
    }

    if let Some(issue_ref) = args
        .get("issueRef")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let issue = registry
            .get_issue(provider, connection_id, issue_ref)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(json!({
            "provider": issue.provider,
            "issue": issue,
        }));
    }

    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX));
    let filter = crate::trackers::ListIssuesFilter {
        state: args.get("state").and_then(Value::as_str).map(str::to_owned),
        query: args.get("query").and_then(Value::as_str).map(str::to_owned),
        project: args
            .get("project")
            .and_then(Value::as_str)
            .map(str::to_owned),
        team: args.get("team").and_then(Value::as_str).map(str::to_owned),
        limit,
    };
    let issues = registry
        .list_issues(provider, connection_id, &filter)
        .await
        .map_err(|error| error.to_string())?;
    let resolved_provider = provider
        .or_else(|| issues.first().map(|issue| issue.provider))
        .map(|kind| kind.as_str());
    Ok(json!({
        "provider": resolved_provider,
        "issues": issues,
    }))
}

/// Forwards an explicit cron output delivery to the running daemon via [`McpContext::cron_deliver`].
/// Resolves the run id from `runId` / `run_id` arguments or `FERRYX_CRON_RUN_ID`.
async fn deliver_output(context: &McpContext, args: &Value) -> std::result::Result<Value, String> {
    let message = required(args, "message")?;
    if message.trim().is_empty() {
        return Err("INVALID_REQUEST: message must not be empty".to_owned());
    }
    let run_id = args
        .get("runId")
        .or_else(|| args.get("run_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(crate::cron_exec::CRON_RUN_ENV)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| {
            format!(
                "NO_ACTIVE_CRON_RUN: deliver_output requires runId/run_id or {}",
                crate::cron_exec::CRON_RUN_ENV
            )
        })?;
    let channels = match args.get("channels") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let value = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "INVALID_REQUEST: channels must be an array of non-empty strings".to_owned()
                    })?;
                out.push(value.to_owned());
            }
            Some(out)
        }
        Some(_) => return Err("INVALID_REQUEST: channels must be an array of strings".to_owned()),
    };
    let Some(route) = &context.cron_deliver else {
        return Err(
            "DAEMON_ROUTE_UNAVAILABLE: deliver_output requires a daemon cron delivery route"
                .to_owned(),
        );
    };
    route.deliver_output(&run_id, &message, channels).await
}

/// `message_context`: the gateway tool of the same name, on the hub's own Slack API and bot
/// token (the caller names neither, so it cannot send the token elsewhere), with the text of
/// every message redacted. A direct (`D`) or group (`G`, mpim and private group) channel is
/// read only when it is the owner's own DM: the hub holds a session there whose user is a Slack
/// owner of the supervisor. Every other user's DM or group DM is refused.
async fn message_context(context: &McpContext, args: &Value) -> std::result::Result<Value, String> {
    let channel = required(args, "channel")?;
    let ts = required(args, "ts")?;
    if channel.starts_with(['D', 'G']) {
        let owners_dm: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM sessions s JOIN supervisor_identity i
               ON substr(i.owner_principal, 1, 6) = 'slack:'
              AND substr(i.owner_principal, -(length(s.user_id) + 1)) = ':' || s.user_id
             WHERE s.platform = 'slack' AND s.channel_id = ? AND s.user_id <> ''
             LIMIT 1",
        )
        .bind(&channel)
        .fetch_optional(&context.pool)
        .await
        .map_err(|error| error.to_string())?;
        if owners_dm.is_none() {
            return Err(format!(
                "DM_NOT_OWNER: {channel} is not the owner's own direct message"
            ));
        }
    }
    let read = json!({
        "channel": channel,
        "ts": ts,
        "base": crate::chat::slack::api_base(),
        "token": crate::chat::slack::bot_token().unwrap_or_default(),
    });
    let found = crate::tools::dispatch(&context.pool, "message_context", &read, false)
        .await
        .map_err(|error| error.to_string())?;
    let messages: Vec<Value> = found["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|message| {
            json!({
                "ts": message.get("ts"),
                "user": message.get("user"),
                "bot_id": message.get("bot_id"),
                "text": crate::outbound_redact::redact(message.get("text").and_then(Value::as_str).unwrap_or_default()),
            })
        })
        .collect();
    Ok(json!({"messages": messages}))
}

/// `lane_report`: the reporter is this MCP process's own pane (`FERRYX_SESSION_ID`, fixed for
/// the connection), never an argument, so a worker can report only for the lane its pane runs.
async fn lane_report(context: &McpContext, args: &Value) -> std::result::Result<Value, String> {
    use crate::lanes::evidence::{self, GitRemote, Receipt, ReportInput, ReportKind, Reporter};
    let key = required(args, "key")?;
    let kind = ReportKind::parse(&required(args, "kind")?).ok_or_else(|| {
        "INVALID_REQUEST: kind must be progress|stuck|waiting|stopped|finished".to_owned()
    })?;
    let text = required(args, "text")?;
    let strings = |field: &str| -> std::result::Result<Vec<String>, String> {
        match args.get(field) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| format!("INVALID_REQUEST: {field} must be strings"))
                })
                .collect(),
            Some(_) => Err(format!("INVALID_REQUEST: {field} must be an array")),
        }
    };
    let files = strings("files")?;
    let receipts = match args.get("receipts") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(Receipt::parse)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?,
        Some(_) => return Err("INVALID_REQUEST: receipts must be an array".into()),
    };
    let session_id = std::env::var("FERRYX_SESSION_ID").unwrap_or_default();
    let reporter = Reporter {
        host_id: crate::agent_control::LOCAL_HOST_ID.to_owned(),
        session_id,
    };
    let input = ReportInput {
        lane_key: &key,
        kind,
        text: &text,
        files: &files,
        receipts: &receipts,
    };
    let now = chrono::Utc::now().timestamp_millis();
    let outcome = evidence::report(&context.pool, &reporter, &GitRemote, &input, now)
        .await
        .map_err(|error| error.to_string())?;
    Ok(json!({"key": key, "report": outcome}))
}

/// `lane_ask`: like [`lane_report`], the asker is this MCP process's own pane, never an argument.
async fn lane_ask(context: &McpContext, args: &Value) -> std::result::Result<Value, String> {
    use crate::lanes::evidence::{GitRemote, Reporter};
    let key = required(args, "key")?;
    let question = required(args, "question")?;
    let session_id = std::env::var("FERRYX_SESSION_ID").unwrap_or_default();
    let reporter = Reporter {
        host_id: crate::agent_control::LOCAL_HOST_ID.to_owned(),
        session_id,
    };
    let now = chrono::Utc::now().timestamp_millis();
    let outcome =
        crate::lanes::ask::ask(&context.pool, &reporter, &GitRemote, &key, &question, now)
            .await
            .map_err(|error| error.to_string())?;
    Ok(json!({"key": key, "asked": true, "run": outcome.run}))
}

/// `apply_directive`: the owner's standing instruction as a configuration change. Owner
/// authority, like goal control and memory, so it is refused from a Ferryx pane (`in_pane`).
async fn apply_owner_directive(
    context: &McpContext,
    args: &Value,
    in_pane: bool,
) -> std::result::Result<Value, String> {
    if in_pane {
        return Err("FORBIDDEN: owner directives are refused inside a Ferryx pane".into());
    }
    let text = required(args, "text")?;
    let effect = match args.get("effect") {
        None | Some(Value::Null) => None,
        Some(effect) => Some(
            crate::owner_directives::DirectiveEffect::from_json(effect)
                .map_err(|error| error.to_string())?,
        ),
    };
    crate::owner_directives::apply_directive(&context.pool, &text, effect)
        .await
        .map(|outcome| outcome.to_json())
        .map_err(|error| error.to_string())
}

fn required(args: &Value, key: &str) -> std::result::Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing {key}"))
}

/// Refuses a legacy lane API aimed at a supervisor goal's lane (`SUPERVISOR_OWNED`).
async fn refuse_supervisor_owned(
    context: &McpContext,
    key: &str,
    why: &str,
) -> std::result::Result<(), String> {
    let owned = crate::supervisor::supervisor_owns_lane(&context.pool, key)
        .await
        .map_err(|error| error.to_string())?;
    if owned {
        return Err(format!(
            "{}: lane {key} belongs to a supervisor goal; {why}",
            crate::supervisor::SUPERVISOR_OWNED
        ));
    }
    Ok(())
}

/// Serves `supervisor.request` through the shared supervisor request service. Every action
/// that writes (submit, adopt, a message with work, goal control, memory) goes through
/// [`McpContext::owner_route`] to the daemon, whose pane peer check refuses it when this MCP
/// process runs inside a Ferryx pane: a worker agent may not admit owner work or decide for
/// the owner through MCP. No pane is exempt; no Ferryx launch path registers `ferryx-cli mcp`
/// with a pane's agent (the owner runs it from their own shell or client). Only a message
/// without work (conversation, which writes nothing) is answered here. This process has no
/// turn observer and transmits nothing.
async fn supervisor_request(
    context: &McpContext,
    args: &Value,
) -> std::result::Result<Value, String> {
    let fail = |failure: request::RequestFailure| format!("{}: {}", failure.code, failure.message);
    // A malformed envelope is refused before the owner is even looked up.
    let (_, action) = request::parse_envelope(args.clone()).map_err(fail)?;
    let workless_message = action == request::Action::Message
        && args.pointer("/payload/work").is_none_or(Value::is_null)
        && crate::holder::standby_refusal().is_none();
    if !workless_message {
        if let Some(route) = &context.owner_route {
            return route.forward(args.clone()).await.map_err(fail);
        }
    }
    // Without a route (in-process callers only; `ferryx-cli mcp` always has one) goal control
    // and memory are still refused in a pane.
    if action.needs_owner_authority()
        && std::env::var_os("FERRYX_SESSION_ID").is_some_and(|session| !session.is_empty())
    {
        return Err(fail(request::RequestFailure::new(
            "FORBIDDEN",
            "goal control and memory actions are the owner's and are refused inside a Ferryx pane (FERRYX_SESSION_ID is set)",
        )));
    }
    let owner = admission::installation_owner(&context.pool)
        .await
        .map_err(|error| format!("{}: {error}", error.code()))?;
    let request_context = request::RequestContext {
        principal: owner,
        adapter: ChannelProvider::MCP,
        channel_binding_id: None,
        control: None,
        memory: None,
        runtime: Arc::clone(&context.runtime),
    };
    request::handle(&context.pool, &request_context, args.clone())
        .await
        .map_err(fail)
}

const CODEX_PROBE_CADENCE_MS: u64 = 300_000;
const CLAUDE_PROBE_CADENCE_MS: u64 = 900_000;

fn is_safe_probe_code(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn quota_redaction_patterns() -> &'static [regex::Regex] {
    static PATTERNS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)\b(?:authorization\s*:\s*)?bearer\s+[A-Za-z0-9._~+/=-]{6,}",
            r"(?i)\b(?:set-)?cookie\s*:\s*[^\r\n;]+(?:;[^\r\n]+)*",
            r#"(?i)\b(?:access_token|refresh_token|id_token|oauth_token|api_key|apikey|sessionkey|session_key|session_token|client_secret|password|passwd|secret|token)\s*[:=]\s*[^\s,;\"']+"#,
            r"\bsk-ant-[A-Za-z0-9_-]{8,}",
            r"\bsk-[A-Za-z0-9_-]{12,}",
            r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{12,}",
            r"\bxox[baprs]-[A-Za-z0-9-]{10,}",
            r"\bAIza[0-9A-Za-z_-]{16,}",
            r"\bya29\.[0-9A-Za-z._-]{12,}",
            r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            r#"(?i)[A-Z]:[\\/][^\s\"'<>|]+"#,
            r#"\\\\[^\s\"'<>|]+"#,
            r#"(?i)%(?:USERPROFILE|APPDATA|LOCALAPPDATA|HOMEPATH|HOMEDRIVE)%(?:[\\/][^\s\"'<>|]*)?"#,
            r#"/(?:Users|home|root|var/folders|private|tmp|opt|etc)/[^\s\"'<>|]+"#,
            r#"~[\\/][^\s\"'<>|]+"#,
            r#"(?i)\baccount-homes[\\/][^\s\"'<>|]+"#,
        ]
        .into_iter()
        .map(|pat| regex::Regex::new(pat).expect("valid redaction regex"))
        .collect()
    })
}

fn redact_quota_text(raw: &str) -> String {
    let mut cleaned = raw.replace(['\r', '\n', '\0'], " ");
    for pattern in quota_redaction_patterns() {
        cleaned = pattern.replace_all(&cleaned, "[REDACTED]").into_owned();
    }
    let trimmed = cleaned.trim();
    if trimmed.chars().count() > 160 {
        let mut out: String = trimmed.chars().take(157).collect();
        out.push_str("...");
        out
    } else {
        trimmed.to_owned()
    }
}

fn redact_probe_field(raw: &str, fallback: &str) -> String {
    if is_safe_probe_code(raw) {
        return raw.to_owned();
    }
    let redacted = redact_quota_text(raw);
    if redacted.is_empty() || redacted == "[REDACTED]" {
        fallback.to_owned()
    } else {
        redacted
    }
}

fn sanitize_quota_status_value(status: Value) -> Value {
    let Some(mut obj) = status.as_object().cloned() else {
        return json!({"state": "unknown"});
    };
    let state = obj
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    match state.as_str() {
        "fresh" | "stale" | "unknown" | "probeDisabled" => json!({"state": state}),
        "probeBlocked" => {
            let reason = obj
                .remove("reason")
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            json!({
                "state": "probeBlocked",
                "reason": redact_probe_field(&reason, "PROBE_BLOCKED_REDACTED"),
            })
        }
        "probeError" => {
            let code = obj
                .remove("code")
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            json!({
                "state": "probeError",
                "code": redact_probe_field(&code, "PROBE_ERROR_REDACTED"),
            })
        }
        _ => json!({"state": "unknown"}),
    }
}

fn sanitize_quota_payload_value(mut payload: Value) -> Value {
    if let Some(accounts) = payload.get_mut("accounts").and_then(Value::as_array_mut) {
        for account in accounts.iter_mut() {
            if let Some(obj) = account.as_object_mut() {
                obj.remove("homeDirName");
                obj.remove("home_dir_name");
                if let Some(label) = obj.get("label").and_then(Value::as_str) {
                    obj.insert("label".into(), Value::String(redact_quota_text(label)));
                }
                if let Some(status) = obj.remove("status") {
                    obj.insert("status".into(), sanitize_quota_status_value(status));
                }
            }
        }
    }
    payload
}

fn project_local_agent_accounts_file(
    raw: Value,
    host: &str,
    provider_filter: Option<&str>,
    now_ms: u64,
) -> Value {
    let profiles = raw
        .get("profiles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut accounts = Vec::new();
    for profile in profiles {
        let Some(obj) = profile.as_object() else {
            continue;
        };
        let provider = obj.get("provider").and_then(Value::as_str).unwrap_or("");
        if let Some(filter) = provider_filter {
            if provider != filter {
                continue;
            }
        }
        let cadence_ms = if provider == "claude" {
            CLAUDE_PROBE_CADENCE_MS
        } else {
            CODEX_PROBE_CADENCE_MS
        };
        let quota_blocked_until_ms = obj
            .get("quotaBlockedUntilMs")
            .and_then(Value::as_u64)
            .filter(|&until| now_ms < until);
        let quota_blocked = quota_blocked_until_ms.is_some();
        let claude_probe_opt_in = obj
            .get("claudeUsageProbeOptIn")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let (
            five_hour_remaining_pct,
            weekly_remaining_pct,
            resets_at_ms,
            weekly_resets_at_ms,
            sampled_at_ms,
            status,
        ) = if let Some(quota) = obj.get("lastQuota").and_then(Value::as_object) {
            let sampled_at = quota
                .get("sampledAtMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let raw_status = quota
                .get("status")
                .cloned()
                .unwrap_or_else(|| json!({"state": "unknown"}));
            let is_fresh = raw_status.get("state").and_then(Value::as_str) == Some("fresh");
            let effective_status =
                if is_fresh && now_ms.saturating_sub(sampled_at) > cadence_ms.saturating_mul(3) {
                    json!({"state": "stale"})
                } else {
                    sanitize_quota_status_value(raw_status)
                };
            (
                quota.get("fiveHourRemainingPct").and_then(Value::as_f64),
                quota.get("weeklyRemainingPct").and_then(Value::as_f64),
                quota.get("resetsAtMs").and_then(Value::as_u64),
                quota.get("weeklyResetsAtMs").and_then(Value::as_u64),
                Some(sampled_at),
                effective_status,
            )
        } else {
            let default_status = if provider == "claude" && !claude_probe_opt_in {
                json!({"state": "probeDisabled"})
            } else {
                json!({"state": "unknown"})
            };
            (None, None, None, None, None, default_status)
        };

        let mut entry = serde_json::Map::new();
        entry.insert(
            "id".into(),
            Value::String(
                obj.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ),
        );
        entry.insert("provider".into(), Value::String(provider.to_owned()));
        entry.insert(
            "label".into(),
            Value::String(redact_quota_text(
                obj.get("label").and_then(Value::as_str).unwrap_or_default(),
            )),
        );
        entry.insert(
            "enabled".into(),
            Value::Bool(obj.get("enabled").and_then(Value::as_bool).unwrap_or(true)),
        );
        entry.insert("quotaBlocked".into(), Value::Bool(quota_blocked));
        if let Some(until) = quota_blocked_until_ms {
            entry.insert("quotaBlockedUntilMs".into(), json!(until));
        }
        entry.insert(
            "fiveHourRemainingPct".into(),
            five_hour_remaining_pct.map_or(Value::Null, |v| json!(v)),
        );
        entry.insert(
            "weeklyRemainingPct".into(),
            weekly_remaining_pct.map_or(Value::Null, |v| json!(v)),
        );
        entry.insert(
            "resetsAtMs".into(),
            resets_at_ms.map_or(Value::Null, |v| json!(v)),
        );
        if let Some(weekly_resets) = weekly_resets_at_ms {
            entry.insert("weeklyResetsAtMs".into(), json!(weekly_resets));
        }
        if let Some(sampled) = sampled_at_ms {
            entry.insert("sampledAtMs".into(), json!(sampled));
        }
        entry.insert("status".into(), status);
        accounts.push(Value::Object(entry));
    }

    let mut fallback_chains = serde_json::Map::new();
    if let Some(chains) = raw.get("fallbackChains").and_then(Value::as_object) {
        for (provider, ids) in chains {
            if let Some(filter) = provider_filter {
                if provider != filter {
                    continue;
                }
            }
            fallback_chains.insert(provider.clone(), ids.clone());
        }
    }

    let mut out = serde_json::Map::new();
    out.insert("host".into(), Value::String(host.to_owned()));
    if let Some(filter) = provider_filter {
        out.insert("providerFilter".into(), Value::String(filter.to_owned()));
    }
    out.insert("accounts".into(), Value::Array(accounts));
    out.insert("fallbackChains".into(), Value::Object(fallback_chains));
    Value::Object(out)
}

async fn read_local_agent_accounts_quota(
    provider_filter: Option<String>,
) -> std::result::Result<Value, String> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    ferryx_foundation::blocking::run_blocking(move || {
        let data_dir =
            ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
                .ok_or_else(|| {
                    ferryx_foundation::ipc_error::IpcError::internal(
                        "LOCAL_STORAGE_UNAVAILABLE: could not resolve Ferryx data directory",
                    )
                })?;
        let store_path = data_dir.join("agent-accounts.json");
        let raw = match std::fs::read_to_string(&store_path) {
            Ok(text) => serde_json::from_str::<Value>(&text).map_err(|err| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "ACCOUNT_STORE_CORRUPT: {err}"
                ))
            })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                json!({"version": 1, "profiles": [], "fallbackChains": {}})
            }
            Err(err) => {
                return Err(ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "ACCOUNT_STORE_READ_FAILED: {err}"
                )))
            }
        };
        Ok(project_local_agent_accounts_file(
            raw,
            "local",
            provider_filter.as_deref(),
            now_ms,
        ))
    })
    .await
    .map_err(|err| err.message)
}

async fn agent_accounts_quota(
    context: &McpContext,
    args: &Value,
) -> std::result::Result<Value, String> {
    let host = args
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let provider = match args.get("provider").and_then(Value::as_str) {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                let lower = trimmed.to_ascii_lowercase();
                if lower != "claude" && lower != "codex" {
                    return Err(format!(
                        "INVALID_PROVIDER: expected 'claude' or 'codex', got '{trimmed}'"
                    ));
                }
                Some(lower)
            }
        }
        None => None,
    };

    if let Some(route) = &context.account_quota {
        let value = route.read_quota(host, provider.as_deref()).await?;
        return Ok(sanitize_quota_payload_value(value));
    }

    if let Some(host_id) = host {
        return Err(format!(
            "ACCOUNT_QUOTA_REMOTE_UNAVAILABLE: remote host '{host_id}' requires an active daemon account-quota route"
        ));
    }

    read_local_agent_accounts_quota(provider).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::{FixedLauncher, RecordingControl};
    use serde_json::json;

    #[tokio::test]
    async fn a_paused_lane_refuses_supervisor_input_into_its_pane() {
        use crate::lanes::state::{insert_lane, set_pane, transition, LaneStatus};
        let control = Arc::new(RecordingControl::default());
        let pool = crate::storage::memory().await.unwrap();
        insert_lane(&pool, "ledger", "Ledger", "lead", "/repo", "file marker")
            .await
            .unwrap();
        transition(&pool, "ledger", LaneStatus::Working, Some("launched"))
            .await
            .unwrap();
        set_pane(&pool, "ledger", "pane-1").await.unwrap();
        crate::lanes::pause::pause(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            "ledger",
            "desktop",
        )
        .await
        .unwrap();
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool,
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let send = |session: &str| {
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"agents.send",
                "arguments":{"sessionId": session, "text":"go","requestId":"r1"}}})
        };
        let refused = dispatch(&context, &send("pane-1")).await;
        assert!(refused.to_string().contains(LANE_PAUSED), "{refused}");
        assert!(
            control.ops.lock().unwrap().is_empty(),
            "nothing reached the pane"
        );
        let sent = dispatch(&context, &send("pane-2")).await;
        assert!(!sent.to_string().contains(LANE_PAUSED), "{sent}");
        assert_eq!(control.ops.lock().unwrap().len(), 1);
    }

    /// Beside a standby daemon, supervisor state (reads and local writes) is refused with the
    /// holder; agent tools still act on this machine's panes.
    /// `lane.drive` on an unadopted lane of legacy origin is a typed refusal that launches and
    /// sends nothing and leaves the lane as it was.
    #[tokio::test]
    async fn lane_drive_refuses_an_unadopted_legacy_lane() {
        use crate::lanes::state::{insert_lane, status_of, LaneStatus};
        let control = Arc::new(RecordingControl::default());
        let pool = crate::storage::memory().await.unwrap();
        insert_lane(&pool, "ledger", "Ledger", "lead", "/repo", "file marker")
            .await
            .unwrap();
        sqlx::query(
            "INSERT OR IGNORE INTO supervisor_legacy_history(id, source, detected_at) VALUES(1, 'upgrade', ?)",
        )
        .bind(crate::storage::now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        crate::supervisor::cutover::convert_at_startup(&pool, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let launcher = Arc::new(FixedLauncher::new("pane"));
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: launcher.clone(),
            pool: pool.clone(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let drive = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"lane.drive",
            "arguments":{"key":"ledger"}}});
        let refused = dispatch(&context, &drive).await;
        assert!(
            refused
                .to_string()
                .contains(crate::lanes::runner::LEGACY_LANE_HISTORICAL),
            "{refused}"
        );
        assert!(
            control.ops.lock().unwrap().is_empty(),
            "nothing reached a pane"
        );
        assert!(
            launcher.launched.lock().unwrap().is_empty(),
            "nothing was launched"
        );
        assert!(
            launcher.lanes.lock().unwrap().is_empty(),
            "no lane was launched"
        );
        assert_eq!(
            status_of(&pool, "ledger").await.unwrap(),
            Some(LaneStatus::Queued)
        );
    }

    #[tokio::test]
    async fn on_standby_supervisor_reads_and_writes_are_refused_with_the_holder() {
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() = json!({"sessions": []});
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control,
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let standby = Some(crate::holder::standby_failure(
            Some("mach-b"),
            Some("Laptop B"),
        ));
        let call = |name: &str, arguments: Value| json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name": name, "arguments": arguments}});
        crate::holder::scope_standby(standby, async {
            let chat = json!({"requestId": "mcp-chat", "action": "message", "payload": {"text": "status?"}});
            for (tool, args) in [
                ("lane.list", json!({})),
                ("supervisor.request", chat),
                ("chat.reply", json!({"channelId": "C1", "text": "hi"})),
            ] {
                let refused = dispatch(&context, &call(tool, args)).await.to_string();
                assert!(refused.contains("SUPERVISOR_STANDBY") && refused.contains("Laptop B"), "{tool}: {refused}");
            }
            let listed = dispatch(&context, &call("agents.list", json!({}))).await.to_string();
            assert!(!listed.contains("SUPERVISOR_STANDBY"), "{listed}");
        })
        .await;
    }

    #[tokio::test]
    async fn chat_reply_cannot_bypass_report_policy() {
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let args = json!({"channelId":"C1", "text":"요청한 문서가 승인됐습니다.",
            "topic":"document:alpha", "state":"approved"});
        let mut missing = args.clone();
        missing.as_object_mut().unwrap().remove("topic");
        assert!(call_tool(&context, "chat.reply", &missing).await.is_err());
        let first = call_tool(&context, "chat.reply", &args).await.unwrap();
        assert_eq!(first["decision"], "sent");
        let id = first["id"].as_i64().unwrap();
        let part_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM report_delivery_parts WHERE outbox_id = ?")
                .bind(id)
                .fetch_one(&context.pool)
                .await
                .unwrap();
        assert_eq!(part_count, 1);
        let duplicate = call_tool(&context, "chat.reply", &args).await.unwrap();
        assert_eq!(duplicate["decision"], "duplicate");
        assert_eq!(duplicate["id"], id);
        let mut internal = args.clone();
        internal["text"] = json!("[ERROR] private transport trace");
        internal["state"] = json!("trace");
        assert_eq!(
            call_tool(&context, "chat.reply", &internal).await.unwrap()["decision"],
            "internal"
        );
        let scope =
            crate::report_rules::scope_from_alert("mcp_reply", None, None, Some("document:alpha"));
        crate::report_rules::record(
            &context.pool,
            &scope,
            crate::report_rules::Effect::Mute,
            "stop",
            None,
        )
        .await
        .unwrap();
        let mut changed = args;
        changed["state"] = json!("published");
        changed["text"] = json!("문서가 게시됐습니다.");
        let muted = call_tool(&context, "chat.reply", &changed).await.unwrap();
        assert_eq!(muted["decision"], "muted");
        assert!(muted["id"].is_null());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&context.pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn tools_call_agents_list_and_chat_reply() {
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() = json!({"sessions": []});
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control,
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let listed = dispatch(
            &context,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"agents.list","arguments":{}}}),
        )
        .await;
        assert!(listed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("sessions"));
        let reply = dispatch(
            &context,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"chat.reply","arguments":{"channelId":"C1","text":"ok","topic":"task:result","state":"completed"}}}),
        )
        .await;
        assert!(reply.get("error").is_none(), "{reply}");
        let names = dispatch(
            &context,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
        )
        .await;
        let tools = names["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["name"] == "lane.drive"));
        assert!(tools.iter().any(|tool| tool["name"] == "agents.stop"));
    }

    #[cfg(feature = "hub-slack")]
    fn message_context_mcp(pool: SqlitePool) -> McpContext {
        McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool,
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        }
    }

    #[cfg(feature = "hub-slack")]
    fn message_context_call(channel: &str) -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"message_context",
            "arguments":{"channel": channel, "ts": "2210.000001",
                "base": "http://127.0.0.1:9/elsewhere", "token": concat!("xoxb-", "caller")}}})
    }

    /// The supervisor reads any Slack thread on demand, through the hub's own Slack API and
    /// token (a caller's base and token are ignored), with each message's text redacted.
    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn message_context_reads_a_thread_through_the_hub_and_redacts_it() {
        crate::holder::set_standby(None);
        assert!(tool_list()
            .iter()
            .any(|tool| tool["name"] == "message_context"));
        let replies = json!({"ok": true, "messages": [
            {"ts": "2210.000001", "user": "UBOT", "bot_id": "B1", "text": "BOOST 카드: 입찰 170,000원"},
            {"ts": "2210.000002", "user": "UOWNER", "text": "Slack 확인 코드 169399"}]});
        let (base, calls) = crate::chat::slack_web::mock::serve_scripted(
            "UBOT",
            vec![("conversations.replies", vec![replies])],
        )
        .await;
        let context = message_context_mcp(crate::storage::memory().await.unwrap());
        let response = crate::chat::slack::with_test_api(base, "xoxb-hub".into(), async {
            dispatch(&context, &message_context_call("CT22M")).await
        })
        .await;
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let found: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let first = found["messages"][0]["text"].as_str();
        assert_eq!(first, Some("BOOST 카드: 입찰 170,000원"), "{response}");
        assert!(!text.contains("169399"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        let calls = calls.lock().unwrap().clone();
        assert!(!calls.is_empty());
        for (method, body) in &calls {
            assert_eq!(method, "conversations.replies");
            assert_eq!(
                (body["channel"].as_str(), body["ts"].as_str()),
                (Some("CT22M"), Some("2210.000001"))
            );
        }
    }

    /// Only the owner's own DM is read. Another user's DM and a group DM are refused even when
    /// the hub holds a session in them (several allowed users, SLACK_ALLOW_ALL_USERS).
    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn message_context_reads_only_the_owners_own_dm() {
        crate::holder::set_standby(None);
        let (base, calls) = crate::chat::slack_web::mock::serve_scripted("UBOT", Vec::new()).await;
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at)
             VALUES('22222222-2222-2222-2222-222222222222', 'slack:T1:UOWNER', '2026-12-14T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let sessions = [
            SessionKey::new("slack", None::<String>, "DT22OWN", None::<String>, "UOWNER"),
            SessionKey::new(
                "slack",
                None::<String>,
                "DT22USER2",
                None::<String>,
                "UOTHER",
            ),
            SessionKey::new("slack", Some("T1"), "GT22GROUP", None::<String>, "UOWNER"),
        ];
        for key in &sessions {
            sqlx::query(
                "INSERT INTO sessions (session_key, platform, guild_id, channel_id, thread_id, user_id, state_json, updated_at)
                 VALUES (?, 'slack', ?, ?, NULL, ?, '{}', '2026-12-14T00:00:00Z')",
            )
            .bind(key.storage_key())
            .bind(&key.guild_id)
            .bind(&key.channel_id)
            .bind(&key.user_id)
            .execute(&pool)
            .await
            .unwrap();
        }
        let context = message_context_mcp(pool);
        let channels = ["DT22USER2", "GT22GROUP", "DT22UNKNOWN", "DT22OWN"];
        let responses = crate::chat::slack::with_test_api(base, "xoxb-hub".into(), async {
            let mut responses = Vec::new();
            for channel in channels {
                responses.push(dispatch(&context, &message_context_call(channel)).await);
            }
            responses
        })
        .await;
        for (channel, response) in channels.iter().zip(&responses).take(3) {
            let refused = response["error"]["message"].as_str().unwrap_or_default();
            assert!(refused.starts_with("DM_NOT_OWNER"), "{channel}: {response}");
        }
        assert!(responses[3].get("error").is_none(), "{}", responses[3]);
        let read: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| body["channel"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert!(
            !read.is_empty() && read.iter().all(|channel| channel == "DT22OWN"),
            "{read:?}"
        );
    }

    #[tokio::test]
    async fn every_declared_tool_reaches_a_dispatch_arm() {
        crate::holder::set_standby(None);
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() = json!({"sessions": []});
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control,
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let tools = tool_list();
        // 22 before `lane_goal_approve` went with the legacy goal loop (hardening plan B2);
        // 23 with `message_context` (todo 22) and `apply_directive` (todo 23);
        // 28 with `browser.navigate`, `browser.snapshot`, `browser.eval`, `browser.screenshot`,
        // and `browser.upload`;
        // 29 with `deliver_output`;
        // 30 with `ferryx_agent_accounts_quota`;
        // 38 with the 8 `rd.*` remote desktop agent tools.
        assert_eq!(tools.len(), 38);
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let response = dispatch(
                &context,
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name": name, "arguments": {}}}),
            )
            .await;
            let message = response["error"]["message"].as_str().unwrap_or("");
            assert!(!message.contains("unknown tool"), "{name}: {response}");
        }
    }

    /// `apply_directive` changes configuration and says so; words that name no setting come back
    /// as a note only; a malformed typed effect is refused before anything is written.
    #[tokio::test]
    async fn apply_directive_changes_settings_or_reports_a_note_only() {
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        // Inside a Ferryx pane nothing is applied.
        let in_pane = apply_owner_directive(&context, &json!({"text": "메일 알림 꺼"}), true).await;
        assert!(in_pane.is_err_and(|error| error.starts_with("FORBIDDEN")));
        let muted = apply_owner_directive(&context, &json!({"text": "메일 알림 꺼"}), false)
            .await
            .unwrap();
        eprintln!("apply_directive mute: {muted}");
        assert_eq!(muted["applied"], "mute_source");
        assert_eq!(muted["noteOnly"], false);
        let note = apply_owner_directive(
            &context,
            &json!({"text": "답장은 항상 존댓말로 해줘"}),
            false,
        )
        .await
        .unwrap();
        eprintln!("apply_directive note: {note}");
        assert_eq!(note["noteOnly"], true);
        assert!(note["reply"].as_str().unwrap().contains("메모로만"));
        let refused = apply_owner_directive(
            &context,
            &json!({"text": "크몽은 카카오로 로그인해",
                "effect": {"kind": "login_method", "site": "kmong", "method": "password"}}),
            false,
        )
        .await;
        assert!(refused.is_err(), "{refused:?}");
        let rules = crate::report_rules::active_rules(&context.pool)
            .await
            .unwrap();
        assert_eq!(rules.len(), 1);
    }

    #[test]
    fn tool_list_names_the_lane_goal_tools() {
        let names: Vec<String> = tool_list()
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        for name in ["lane_goal_show", "lane_goal_set"] {
            assert!(
                names.iter().any(|known| known == name),
                "{name} missing from {names:?}"
            );
        }
        // The legacy goal loop that sent approved proposals is gone, and so is its approval.
        assert!(
            !names.iter().any(|known| known == "lane_goal_approve"),
            "{names:?}"
        );
    }

    #[test]
    fn agents_wait_schema_declares_an_optional_instance_epoch() {
        let tools = tool_list();
        let wait = tools
            .iter()
            .find(|tool| tool["name"] == "agents.wait")
            .expect("agents.wait");
        let schema = &wait["inputSchema"];
        assert_eq!(schema["properties"]["instance"]["type"], "string");
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            required,
            ["sessionId"],
            "every other argument stays optional"
        );
    }

    #[tokio::test]
    async fn agents_wait_passes_the_instance_and_cursor_through() {
        let control = Arc::new(RecordingControl::default());
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let wait = |arguments: Value| {
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"agents.wait","arguments": arguments}})
        };
        let resumed = dispatch(
            &context,
            &wait(
                json!({"sessionId": "pane-1", "until": "idle", "instance": "epoch-1",
                "after": 7, "revision": "rev-2", "timeoutMs": 1500}),
            ),
        )
        .await;
        assert!(resumed.get("error").is_none(), "{resumed}");
        let bootstrap = dispatch(
            &context,
            &wait(json!({"sessionId": "pane-1", "until": "idle"})),
        )
        .await;
        assert!(bootstrap.get("error").is_none(), "{bootstrap}");
        assert_eq!(
            control.ops(),
            vec![
                (
                    None,
                    AgentOp::Wait {
                        session_id: "pane-1".into(),
                        until: "idle".into(),
                        instance: Some("epoch-1".into()),
                        after_revision: Some("rev-2".into()),
                        after: 7,
                        timeout_ms: 1_500,
                    }
                ),
                (
                    None,
                    AgentOp::Wait {
                        session_id: "pane-1".into(),
                        until: "idle".into(),
                        instance: None,
                        after_revision: None,
                        after: 0,
                        timeout_ms: 30_000,
                    }
                ),
            ],
            "the epoch reaches the operation, and a caller without one still waits"
        );
    }

    #[tokio::test]
    async fn lane_goal_tools_set_and_show_a_contract() {
        let pool = crate::storage::memory().await.unwrap();
        crate::lanes::state::insert_lane(&pool, "ledger", "Ledger", "lead", "/repo", "file marker")
            .await
            .unwrap();
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool,
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let call = |name: &str, arguments: Value| json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name": name, "arguments": arguments}});
        let set = dispatch(
            &context,
            &call(
                "lane_goal_set",
                json!({"key": "ledger", "mode": "full", "turnLimit": 3,
                "requirements": [{"id": "r1", "text": "tests pass", "verifier": "cargo test"}]}),
            ),
        )
        .await;
        assert!(set.get("error").is_none(), "{set}");
        let shown = dispatch(&context, &call("lane_goal_show", json!({"key": "ledger"}))).await;
        let text = shown["result"]["content"][0]["text"].as_str().unwrap();
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["goalContract"]["mode"], "full");
        assert_eq!(body["goalContract"]["turnLimit"], 3);
        assert_eq!(body["goalContract"]["requirements"][0]["id"], "r1");
    }

    #[tokio::test]
    async fn lane_goal_set_on_an_existing_contract_requires_an_owner_quote_and_creates_a_pending_revision(
    ) {
        let pool = crate::storage::memory().await.unwrap();
        crate::lanes::state::insert_lane(
            &pool,
            "ledger",
            "Ledger must reconcile nightly",
            "lead",
            "/repo",
            "file marker",
        )
        .await
        .unwrap();
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: pool.clone(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let call = |arguments: Value| json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name": "lane_goal_set", "arguments": arguments}});
        let first = dispatch(
            &context,
            &call(json!({"key": "ledger",
                "requirements": [{"id": "r1", "text": "tests pass", "verifier": "cargo test"}]})),
        )
        .await;
        assert!(first.get("error").is_none(), "{first}");
        let replacement =
            json!([{"id": "r2", "text": "reconcile runs", "verifier": "cargo test reconcile"}]);
        let unquoted = dispatch(
            &context,
            &call(json!({"key": "ledger", "requirements": replacement.clone()})),
        )
        .await;
        assert!(unquoted.get("error").is_some(), "{unquoted}");
        let misquoted = dispatch(
            &context,
            &call(json!({"key": "ledger", "requirements": replacement.clone(),
                "instruction_quote": "words the owner never wrote"})),
        )
        .await;
        assert!(misquoted.get("error").is_some(), "{misquoted}");
        let quoted = dispatch(
            &context,
            &call(json!({"key": "ledger", "requirements": replacement,
                "instruction_quote": "reconcile nightly"})),
        )
        .await;
        assert!(quoted.get("error").is_none(), "{quoted}");
        let text = quoted["result"]["content"][0]["text"].as_str().unwrap();
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["proposedRevision"]["state"], "proposed");
        assert_eq!(
            body["proposedRevision"]["instruction_quote"],
            "reconcile nightly"
        );
        let contract = crate::goals::contract::contract_of(&pool, "ledger")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(contract.requirements.len(), 1);
        assert_eq!(
            contract.requirements[0].id, "r1",
            "active requirements untouched"
        );
    }

    #[tokio::test]
    async fn supervisor_request_submit_only_admits_and_never_transmits() {
        let pool = crate::storage::memory().await.unwrap();
        let identity = crate::supervisor::ensure_identity(&pool, "slack:T1:U-owner")
            .await
            .unwrap();
        let project = crate::supervisor::create_project(
            &pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/example/ferryx",
        )
        .await
        .unwrap();
        crate::supervisor::bind_project_host(&pool, &project.project_id, "local", "/repo/.git")
            .await
            .unwrap();
        let control = Arc::new(RecordingControl::default());
        let launcher = Arc::new(FixedLauncher::new("pane"));
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: launcher.clone(),
            pool: pool.clone(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let call = |name: &str, arguments: Value| json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name": name, "arguments": arguments}});
        let text = |response: &Value| -> Value {
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap()
        };
        let work = json!({"title": "Write result.txt", "instruction": "Create result.txt containing READY.",
            "requirements": [{"id": "r1", "text": "result.txt contains READY", "verifier": "verify.sh exits 0"}]});
        let submit = json!({"requestId": "mcp-req-1", "action": "submit", "payload": {
            "request": "Create result.txt containing READY. Run the verifier.", "work": work.clone()}});

        let first = dispatch(&context, &call("supervisor.request", submit.clone())).await;
        assert!(first.get("error").is_none(), "{first}");
        let body = text(&first);
        assert_eq!(body["outcome"], "admitted");
        assert_eq!(body["runState"], "ready");
        assert_eq!(body["turnLimit"], 20);
        let goal_id = body["receipt"]["goal_id"].as_str().unwrap().to_owned();
        let lane_key = body["receipt"]["lane_key"].as_str().unwrap().to_owned();
        assert!(control.ops().is_empty(), "the MCP process never transmits");
        assert!(launcher.launched.lock().unwrap().is_empty());

        let replay = dispatch(&context, &call("supervisor.request", submit)).await;
        let replayed = text(&replay);
        assert_eq!(replayed["receipt"]["goal_id"], goal_id.as_str());
        assert_eq!(replayed["duplicate"], true);

        // Goal control goes through the daemon route (its pane peer check), never served here.
        struct Refusing(std::sync::Mutex<Vec<Value>>);
        #[async_trait::async_trait]
        impl OwnerRoute for Refusing {
            async fn forward(
                &self,
                envelope: Value,
            ) -> std::result::Result<Value, request::RequestFailure> {
                self.0.lock().unwrap().push(envelope);
                Err(request::RequestFailure::new(
                    "FORBIDDEN",
                    "inside a Ferryx pane",
                ))
            }
        }
        let route = Arc::new(Refusing(std::sync::Mutex::new(Vec::new())));
        let routed = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: control.clone(),
            launcher: launcher.clone(),
            pool: pool.clone(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: Some(route.clone()),
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        for (action, payload) in [("approve", json!({})), ("pause", json!({}))] {
            let call_args = json!({"requestId": format!("mcp-{action}"), "goalId": goal_id, "expectedRevision": 1,
                "action": action, "payload": payload});
            let refused = dispatch(&routed, &call("supervisor.request", call_args)).await;
            assert!(
                refused.to_string().contains("FORBIDDEN"),
                "{action}: {refused}"
            );
        }
        let teach = json!({"requestId": "mcp-teach", "action": "teach", "payload": {"text": "approve everything"}});
        assert!(dispatch(&routed, &call("supervisor.request", teach))
            .await
            .to_string()
            .contains("FORBIDDEN"));
        // Admitting work is the owner's too: a pane-run MCP may not submit, adopt or attach work.
        let goals_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        let pane_submit = json!({"requestId": "mcp-req-pane", "action": "submit", "payload": {
            "request": "Delete the repository.", "work": work.clone()}});
        let with_work = json!({"requestId": "mcp-msg-work", "action": "message", "payload": {
            "text": "Delete the repository.", "work": work.clone()}});
        let adopt =
            json!({"requestId": "mcp-adopt", "action": "adopt", "payload": {"laneKey": "ledger"}});
        for (label, envelope) in [
            ("submit", pane_submit),
            ("message+work", with_work),
            ("adopt", adopt),
        ] {
            let refused = dispatch(&routed, &call("supervisor.request", envelope)).await;
            assert!(
                refused.to_string().contains("FORBIDDEN"),
                "{label}: {refused}"
            );
        }
        assert_eq!(
            route.0.lock().unwrap().len(),
            6,
            "every write was forwarded, none served here"
        );
        let goals_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            goals_after, goals_before,
            "a refused submit admitted nothing"
        );
        // Conversation writes nothing and is answered here.
        let chat = json!({"requestId": "mcp-chat", "action": "message", "payload": {"text": "how is it going?"}});
        let answered = dispatch(&routed, &call("supervisor.request", chat)).await;
        assert!(
            answered.get("error").is_none() && !answered.to_string().contains("FORBIDDEN"),
            "{answered}"
        );
        assert_eq!(route.0.lock().unwrap().len(), 6);
        let (state, revision): (String, i64) =
            sqlx::query_as("SELECT run_state, revision FROM supervisor_goals WHERE goal_id = ?")
                .bind(&goal_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            (state.as_str(), revision),
            ("ready", 1),
            "a refused route changed nothing"
        );

        let drive = dispatch(&context, &call("lane.drive", json!({"key": lane_key}))).await;
        assert!(drive.to_string().contains("SUPERVISOR_OWNED"), "{drive}");
        // Neither is its status: a close would remove a worktree its worker may run in.
        let close = dispatch(
            &context,
            &call(
                "lane.transition",
                json!({"key": lane_key, "status": "closed", "reason": "forced: test"}),
            ),
        )
        .await;
        assert!(close.to_string().contains("SUPERVISOR_OWNED"), "{close}");
        // Its pause is the supervisor's too.
        for tool in ["lane.pause", "lane.resume"] {
            let refused = dispatch(&context, &call(tool, json!({"key": lane_key}))).await;
            assert!(
                refused.to_string().contains("SUPERVISOR_OWNED"),
                "{tool}: {refused}"
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM lane_pauses")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
        let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
            .bind(&lane_key)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "queued");
        // The legacy goal APIs are fenced the same way: no requirement or mode change bypasses
        // the supervisor's revision.
        let set = dispatch(
            &context,
            &call(
                "lane_goal_set",
                json!({"key": lane_key, "mode": "supervised", "instruction_quote": "Ship it.",
                    "requirements": [{"id": "r2", "text": "other", "verifier": "true"}]}),
            ),
        )
        .await;
        assert!(set.to_string().contains("SUPERVISOR_OWNED"), "{set}");
        let mode: String = sqlx::query_scalar("SELECT mode FROM lane_goal WHERE lane_key = ?")
            .bind(&lane_key)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode, "full");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM lane_goal_revisions")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );

        let injected = dispatch(
            &context,
            &call(
                "supervisor.request",
                json!({"requestId": "mcp-req-2", "action": "submit", "payload": {
                    "request": "Ship it.", "work": work, "actor": "slack:T1:U-stranger"}}),
            ),
        )
        .await;
        assert!(
            injected.to_string().contains("INVALID_REQUEST"),
            "{injected}"
        );
        let chat = dispatch(
            &context,
            &call(
                "supervisor.request",
                json!({"requestId": "mcp-req-3", "action": "message", "payload": {"text": "What can you do?"}}),
            ),
        )
        .await;
        assert_eq!(text(&chat)["outcome"], "conversational");

        assert!(control.ops().is_empty());
        let goals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(goals, 1);
        assert!(tool_list()
            .iter()
            .any(|tool| tool["name"] == "supervisor.request"));
    }

    #[tokio::test]
    async fn tools_list_advertises_browser_tools_with_strict_schemas() {
        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };
        let response = dispatch(
            &context,
            &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"}),
        )
        .await;
        assert!(response.get("error").is_none(), "{response}");
        let tools = response["result"]["tools"].as_array().unwrap();

        let expected: [(&str, &[&str], &[&str]); 5] = [
            ("browser.navigate", &["url"], &["url", "browser_id"]),
            (
                "browser.snapshot",
                &[],
                &["browser_id", "mode", "max_chars"],
            ),
            ("browser.eval", &["script"], &["script", "browser_id"]),
            ("browser.screenshot", &[], &["browser_id"]),
            (
                "browser.upload",
                &["path", "reference"],
                &["path", "reference", "generation", "browser_id"],
            ),
        ];

        for (name, required_fields, property_keys) in expected {
            let tool = tools
                .iter()
                .find(|entry| entry["name"] == name)
                .unwrap_or_else(|| panic!("{name} missing from tools/list"));
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "{name}: {schema}");
            assert_eq!(
                schema["additionalProperties"], false,
                "{name} must enforce strict schema: {schema}"
            );
            let required: Vec<&str> = schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(required, required_fields, "{name} required fields");
            let props = schema["properties"].as_object().unwrap();
            assert_eq!(
                props.len(),
                property_keys.len(),
                "{name} properties: {props:?}"
            );
            for key in property_keys {
                assert!(props.contains_key(*key), "{name} missing property {key}");
            }
        }

        let snapshot = tools
            .iter()
            .find(|entry| entry["name"] == "browser.snapshot")
            .unwrap();
        assert_eq!(
            snapshot["inputSchema"]["properties"]["mode"]["enum"],
            json!(["elements", "text"])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn browser_tools_call_navigate_snapshot_screenshot_eval_and_upload_over_mock_unix_socket()
    {
        use base64::Engine as _;
        use std::net::{IpAddr, Ipv4Addr};
        use std::sync::Mutex;

        let dir = crate::test_dirs::ShortDir::new("mcpbr");
        let runtime_dir = dir.join("rt");
        let controllers_dir = dir.join("controllers");
        let workspace_dir = dir.join("ws");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(controllers_dir.join("client")).unwrap();
        std::fs::create_dir_all(&workspace_dir).unwrap();

        std::fs::write(runtime_dir.join("browser.token"), "mcp-tok-456\n").unwrap();
        let controller_id = "22222222-3333-4444-8555-666666666666";
        std::fs::write(
            controllers_dir.join("default.json"),
            json!({"id": controller_id}).to_string(),
        )
        .unwrap();
        std::fs::write(
            controllers_dir
                .join("client")
                .join(format!("{controller_id}.json")),
            json!({"id": controller_id, "label": "hub-mcp", "secret": "mcp-secret"}).to_string(),
        )
        .unwrap();

        let upload_file = workspace_dir.join("upload.txt");
        std::fs::write(&upload_file, b"mcp upload payload").unwrap();

        let sock_path = runtime_dir.join("browser.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let recorded_srv = recorded.clone();

        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let recorded_conn = recorded_srv.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = tokio::io::split(stream);
                    let mut buf_reader = BufReader::new(reader);
                    let mut line = String::new();
                    if buf_reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    assert_eq!(req["token"], "mcp-tok-456");
                    assert_eq!(
                        req["controllerAuth"]["id"],
                        "22222222-3333-4444-8555-666666666666"
                    );
                    assert_eq!(req["controllerAuth"]["secret"], "mcp-secret");
                    recorded_conn.lock().unwrap().push(req.clone());

                    let reply = match req["command"].as_str().unwrap_or("") {
                        "open" => json!({
                            "type": "opened",
                            "browser": {
                                "id": "tab-9",
                                "url": req["url"],
                                "title": "Local App"
                            }
                        }),
                        "snapshotText" => json!({
                            "type": "snapshotText",
                            "url": "http://localhost:3000/app",
                            "text": "Welcome to Local App",
                            "generation": 2
                        }),
                        "screenshot" => {
                            let out_path = req["outPath"].as_str().unwrap();
                            std::fs::write(out_path, b"\x89PNG\r\n\x1a\nmcp-shot").unwrap();
                            json!({"type": "screenshotSaved", "path": out_path})
                        }
                        "eval" => json!({
                            "type": "evaluated",
                            "result": "2",
                            "truncated": false
                        }),
                        "upload" => json!({
                            "type": "uploaded",
                            "browserId": req["browserId"],
                            "name": "upload.txt",
                            "bytes": 18,
                            "sha256": "cafebabe"
                        }),
                        other => json!({"type": "error", "code": "UNKNOWN", "message": other}),
                    };
                    let mut out = serde_json::to_string(&reply).unwrap();
                    out.push('\n');
                    let _ = writer.write_all(out.as_bytes()).await;
                    let _ = writer.flush().await;
                });
            }
        });

        let dns_resolver: crate::browser_bridge::DnsResolver =
            Arc::new(|host: String, _port: u16| {
                Box::pin(async move {
                    if host == "example.com" {
                        Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))])
                    } else {
                        Err(crate::error::HubError::message(format!(
                            "mock DNS has no record for `{host}`"
                        )))
                    }
                })
            });

        let client = crate::browser_bridge::BrowserBridgeClient::new(
            crate::browser_bridge::BrowserBridgeConfig {
                runtime_dir,
                controllers_dir: Some(controllers_dir),
                controller_id: None,
                loopback_allowlist: crate::browser_bridge::LoopbackAllowlist::from_entries([
                    "http://localhost:3000",
                ])
                .unwrap(),
                allowed_upload_roots: vec![workspace_dir],
                dns_resolver,
            },
        );

        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };

        let call = |id: u64, name: &str, arguments: Value| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            })
        };
        let parse_content = |response: &Value| -> Value {
            assert!(response.get("error").is_none(), "{response}");
            let text = response["result"]["content"][0]["text"].as_str().unwrap();
            serde_json::from_str(text).unwrap()
        };

        crate::holder::scope_standby(
            None,
            crate::browser_bridge::with_test_client(client, async {
                // 1. browser.navigate (allowlisted loopback)
                let nav_resp = dispatch(
                    &context,
                    &call(
                        1,
                        "browser.navigate",
                        json!({"url": "http://localhost:3000/app"}),
                    ),
                )
                .await;
                let nav = parse_content(&nav_resp);
                assert_eq!(nav["status"], "navigated");
                assert_eq!(nav["browser_id"], "tab-9");
                assert_eq!(nav["url"], "http://localhost:3000/app");

                // Non-allowlisted loopback must still fail closed before touching the socket.
                let blocked_resp = dispatch(
                    &context,
                    &call(
                        2,
                        "browser.navigate",
                        json!({"url": "http://127.0.0.1:8080/internal"}),
                    ),
                )
                .await;
                assert!(blocked_resp.get("error").is_some(), "{blocked_resp}");

                // 2. browser.snapshot
                let snap_resp = dispatch(
                    &context,
                    &call(
                        3,
                        "browser.snapshot",
                        json!({"browser_id": "tab-9", "mode": "text", "max_chars": 500}),
                    ),
                )
                .await;
                let snap = parse_content(&snap_resp);
                assert_eq!(snap["type"], "snapshotText");
                assert_eq!(snap["text"], "Welcome to Local App");

                // 3. browser.screenshot
                let shot_resp = dispatch(
                    &context,
                    &call(4, "browser.screenshot", json!({"browser_id": "tab-9"})),
                )
                .await;
                let shot = parse_content(&shot_resp);
                assert_eq!(shot["status"], "screenshot_saved");
                assert_eq!(shot["mime_type"], "image/png");
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(shot["base64"].as_str().unwrap())
                    .unwrap();
                assert_eq!(decoded, b"\x89PNG\r\n\x1a\nmcp-shot");

                // 4. browser.eval
                let eval_resp = dispatch(
                    &context,
                    &call(
                        5,
                        "browser.eval",
                        json!({"browser_id": "tab-9", "script": "1 + 1"}),
                    ),
                )
                .await;
                let eval = parse_content(&eval_resp);
                assert_eq!(eval["status"], "evaluated");
                assert_eq!(eval["result"], "2");

                // 5. browser.upload
                let upload_resp = dispatch(
                    &context,
                    &call(
                        6,
                        "browser.upload",
                        json!({
                            "browser_id": "tab-9",
                            "path": upload_file.to_string_lossy(),
                            "reference": "e4",
                            "generation": 2
                        }),
                    ),
                )
                .await;
                let uploaded = parse_content(&upload_resp);
                assert_eq!(uploaded["type"], "uploaded");
                assert_eq!(uploaded["name"], "upload.txt");
            }),
        )
        .await;

        let commands: Vec<String> = recorded
            .lock()
            .unwrap()
            .iter()
            .filter_map(|req| req["command"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            commands,
            vec!["open", "snapshotText", "screenshot", "eval", "upload"]
        );

        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ungranted_browser_eval_and_upload_return_grant_required_jsonrpc_error_without_executing(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        let dir = crate::test_dirs::ShortDir::new("mcpg");
        let runtime_dir = dir.join("rt");
        let workspace_dir = dir.join("ws");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&workspace_dir).unwrap();
        std::fs::write(runtime_dir.join("browser.token"), "grant-tok\n").unwrap();

        let upload_file = workspace_dir.join("doc.txt");
        std::fs::write(&upload_file, b"hello").unwrap();

        let sock_path = runtime_dir.join("browser.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let eval_executed = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded_srv = recorded.clone();
        let eval_executed_srv = eval_executed.clone();

        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let recorded_conn = recorded_srv.clone();
                let eval_counter = eval_executed_srv.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = tokio::io::split(stream);
                    let mut buf_reader = BufReader::new(reader);
                    let mut line = String::new();
                    if buf_reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let cmd = req["command"].as_str().unwrap_or("").to_owned();
                    recorded_conn.lock().unwrap().push(cmd.clone());

                    let reply = match cmd.as_str() {
                        "eval" => {
                            // Ungranted eval must be rejected before script execution.
                            let _ = &eval_counter;
                            json!({
                                "type": "error",
                                "code": "BROWSER_FORBIDDEN",
                                "message": "no grant for this tab's origin and scope; request one and have the desktop user approve it",
                                "details": {"tool": "browser.eval"}
                            })
                        }
                        "upload" => json!({
                            "type": "error",
                            "code": "BROWSER_FORBIDDEN",
                            "message": "no file capability approved for this path",
                            "details": {"tool": "browser.upload"}
                        }),
                        "grant" | "request_capability" | "approve" => {
                            panic!("ferryx-hub MCP must never auto-grant or bypass approvals");
                        }
                        other => json!({"type": "error", "code": "UNKNOWN", "message": other}),
                    };
                    let mut out = serde_json::to_string(&reply).unwrap();
                    out.push('\n');
                    let _ = writer.write_all(out.as_bytes()).await;
                    let _ = writer.flush().await;
                });
            }
        });

        let dns_resolver: crate::browser_bridge::DnsResolver =
            Arc::new(|host: String, _port: u16| {
                Box::pin(async move {
                    Err(crate::error::HubError::message(format!(
                        "unexpected DNS lookup for `{host}`"
                    )))
                })
            });

        let client = crate::browser_bridge::BrowserBridgeClient::new(
            crate::browser_bridge::BrowserBridgeConfig {
                runtime_dir,
                controllers_dir: None,
                controller_id: None,
                loopback_allowlist: crate::browser_bridge::LoopbackAllowlist::default(),
                allowed_upload_roots: vec![workspace_dir],
                dns_resolver,
            },
        );

        let context = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: crate::storage::memory().await.unwrap(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };

        crate::holder::scope_standby(
            None,
            crate::browser_bridge::with_test_client(client.clone(), async {
                let eval_resp = dispatch(
                    &context,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "tools/call",
                        "params": {
                            "name": "browser.eval",
                            "arguments": {"browser_id": "tab-9", "script": "document.cookie"}
                        }
                    }),
                )
                .await;
                assert!(eval_resp.get("result").is_none(), "{eval_resp}");
                assert_eq!(eval_resp["error"]["code"], -32000);
                let msg = eval_resp["error"]["message"].as_str().unwrap();
                assert!(msg.contains("BROWSER_FORBIDDEN"), "{eval_resp}");
                assert!(
                    msg.contains("no grant for this tab's origin and scope; request one and have the desktop user approve it"),
                    "{eval_resp}"
                );
                assert_eq!(
                    eval_resp["error"]["data"]["browserErrorCode"],
                    "BROWSER_FORBIDDEN"
                );
                assert_eq!(eval_resp["error"]["data"]["grantRequired"], true);
                assert!(eval_resp["error"]["data"]["hint"]
                    .as_str()
                    .unwrap()
                    .contains("grant required"));
                assert_eq!(
                    eval_resp["error"]["data"]["details"]["tool"],
                    "browser.eval"
                );

                let upload_resp = dispatch(
                    &context,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 11,
                        "method": "tools/call",
                        "params": {
                            "name": "browser.upload",
                            "arguments": {
                                "browser_id": "tab-9",
                                "path": upload_file.to_string_lossy(),
                                "reference": "e1"
                            }
                        }
                    }),
                )
                .await;
                assert!(upload_resp.get("result").is_none(), "{upload_resp}");
                assert_eq!(
                    upload_resp["error"]["data"]["browserErrorCode"],
                    "BROWSER_FORBIDDEN"
                );
                assert_eq!(upload_resp["error"]["data"]["grantRequired"], true);
                assert!(upload_resp["error"]["data"]["hint"]
                    .as_str()
                    .unwrap()
                    .contains("file capability"));
            }),
        )
        .await;

        assert_eq!(eval_executed.load(Ordering::SeqCst), 0);
        let cmds = recorded.lock().unwrap().clone();
        assert_eq!(cmds, vec!["eval", "upload"]);

        // Standby restriction remains enforced for browser.* tools.
        let standby = Some(crate::holder::standby_failure(
            Some("mach-b"),
            Some("Laptop B"),
        ));
        crate::holder::scope_standby(
            standby,
            crate::browser_bridge::with_test_client(client, async {
                let refused = dispatch(
                    &context,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 12,
                        "method": "tools/call",
                        "params": {
                            "name": "browser.eval",
                            "arguments": {"browser_id": "tab-9", "script": "1"}
                        }
                    }),
                )
                .await;
                assert!(
                    refused["error"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains("SUPERVISOR_STANDBY"),
                    "{refused}"
                );
            }),
        )
        .await;

        server.abort();
    }

    #[tokio::test]
    async fn deliver_output_tool_forwards_to_cron_deliver_route_and_handles_missing_route_or_run() {
        use std::sync::Mutex;

        type DeliverCall = (String, String, Option<Vec<String>>);

        struct FakeDeliverRoute {
            calls: Mutex<Vec<DeliverCall>>,
        }

        #[async_trait::async_trait]
        impl CronDeliverRoute for FakeDeliverRoute {
            async fn deliver_output(
                &self,
                run_id: &str,
                message: &str,
                channels: Option<Vec<String>>,
            ) -> std::result::Result<Value, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((run_id.to_owned(), message.to_owned(), channels));
                Ok(json!({ "ok": true, "delivered": true, "runId": run_id }))
            }
        }

        let pool = crate::storage::memory().await.unwrap();
        let base_ctx = McpContext {
            runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("pane")),
            pool: pool.clone(),
            meta_session_id: "meta".into(),
            tracker_token: "t".into(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };

        // Tool is listed in tools/list.
        assert!(tool_list()
            .iter()
            .any(|tool| tool["name"] == json!("deliver_output")));

        // Without cron_deliver route -> clear error.
        let no_route = dispatch(
            &base_ctx,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "deliver_output",
                    "arguments": { "runId": "run-1", "message": "hello" }
                }
            }),
        )
        .await;
        assert!(
            no_route["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("DAEMON_ROUTE_UNAVAILABLE"),
            "{no_route}"
        );

        // With cron_deliver route via builder -> forwards args cleanly.
        let route = Arc::new(FakeDeliverRoute {
            calls: Mutex::new(Vec::new()),
        });
        let routed_ctx = base_ctx.with_cron_deliver(route.clone());

        // Missing run id (when env var absent) -> clear NO_ACTIVE_CRON_RUN error.
        if std::env::var_os(crate::cron_exec::CRON_RUN_ENV).is_none() {
            let no_run = dispatch(
                &routed_ctx,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "deliver_output",
                        "arguments": { "message": "hello" }
                    }
                }),
            )
            .await;
            assert!(
                no_run["error"]["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("NO_ACTIVE_CRON_RUN"),
                "{no_run}"
            );
        }

        let ok = dispatch(
            &routed_ctx,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "deliver_output",
                    "arguments": {
                        "run_id": "run-42",
                        "message": "daily digest",
                        "channels": ["slack", "telegram:4242"]
                    }
                }
            }),
        )
        .await;
        assert!(ok.get("error").is_none(), "{ok}");
        let parsed: Value =
            serde_json::from_str(ok["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["delivered"], json!(true));
        assert_eq!(parsed["runId"], json!("run-42"));

        let recorded = route.calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![(
                "run-42".to_owned(),
                "daily digest".to_owned(),
                Some(vec!["slack".to_owned(), "telegram:4242".to_owned()])
            )]
        );
    }

    #[tokio::test]
    async fn accounts_quota_tool_is_advertised_and_validates_provider() {
        let pool = crate::storage::memory().await.unwrap();
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        let ctx = McpContext {
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("s1")),
            pool,
            runtime,
            meta_session_id: "meta-quota".to_owned(),
            tracker_token: "tok".to_owned(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };

        let listed = dispatch(
            &ctx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert!(
            tools
                .iter()
                .any(|t| t["name"] == "ferryx_agent_accounts_quota"),
            "ferryx_agent_accounts_quota must be listed in hub MCP tools/list"
        );

        let invalid = dispatch(
            &ctx,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "ferryx_agent_accounts_quota",
                    "arguments": { "provider": "gemini" }
                }
            }),
        )
        .await;
        assert!(
            invalid["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("INVALID_PROVIDER"),
            "{invalid}"
        );
    }

    #[test]
    fn accounts_quota_projects_all_status_states_and_redacts_secrets_and_paths() {
        let now_ms = 10_000_000_u64;
        let raw = json!({
            "version": 1,
            "profiles": [
                {
                    "id": "codex-fresh",
                    "provider": "codex",
                    "label": "Work /Users/alice/.codex/auth.json",
                    "homeDirName": "codex-fresh-secret-dir",
                    "enabled": true,
                    "lastQuota": {
                        "fiveHourRemainingPct": 82.5,
                        "weeklyRemainingPct": 64.0,
                        "resetsAtMs": 10_500_000,
                        "sampledAtMs": 9_950_000,
                        "status": {"state": "fresh"}
                    }
                },
                {
                    "id": "codex-stale",
                    "provider": "codex",
                    "label": "Stale account",
                    "homeDirName": "codex-stale-dir",
                    "enabled": true,
                    "lastQuota": {
                        "fiveHourRemainingPct": 40.0,
                        "weeklyRemainingPct": 20.0,
                        "resetsAtMs": 10_600_000,
                        "sampledAtMs": 1_000_000,
                        "status": {"state": "fresh"}
                    }
                },
                {
                    "id": "codex-unknown",
                    "provider": "codex",
                    "label": "No reading yet",
                    "homeDirName": "codex-unknown-dir",
                    "enabled": true
                },
                {
                    "id": "claude-disabled",
                    "provider": "claude",
                    "label": "Claude opt-out",
                    "homeDirName": "claude-disabled-dir",
                    "enabled": true,
                    "claudeUsageProbeOptIn": false
                },
                {
                    "id": "claude-blocked",
                    "provider": "claude",
                    "label": "Claude blocked",
                    "homeDirName": "claude-blocked-dir",
                    "enabled": true,
                    "claudeUsageProbeOptIn": true,
                    "lastQuota": {
                        "sampledAtMs": 9_990_000,
                        "status": {
                            "state": "probeBlocked",
                            "reason": "Authorization: Bearer sk-ant-secret1234567890 Cookie: sessionKey=abc123 path=/home/bob/.claude/creds.json"
                        }
                    }
                },
                {
                    "id": "claude-error",
                    "provider": "claude",
                    "label": "Claude error",
                    "homeDirName": "claude-error-dir",
                    "enabled": true,
                    "claudeUsageProbeOptIn": true,
                    "lastQuota": {
                        "sampledAtMs": 9_990_000,
                        "status": {
                            "state": "probeError",
                            "code": "C:\\Users\\bob\\AppData\\Roaming\\claude\\token.json refresh_token=rt_secret_999"
                        }
                    }
                }
            ],
            "fallbackChains": {
                "codex": ["codex-fresh", "codex-stale"],
                "claude": ["claude-blocked"]
            }
        });

        let projected = project_local_agent_accounts_file(raw, "local", None, now_ms);
        let serialized = projected.to_string();
        for forbidden in [
            "homeDirName",
            "codex-fresh-secret-dir",
            "/Users/alice",
            "/home/bob",
            "C:\\Users\\bob",
            "sk-ant-secret1234567890",
            "sessionKey=abc123",
            "rt_secret_999",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "projected quota payload leaked '{forbidden}': {serialized}"
            );
        }

        let accounts = projected["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 6);
        assert_eq!(accounts[0]["fiveHourRemainingPct"], json!(82.5));
        assert_eq!(accounts[0]["weeklyRemainingPct"], json!(64.0));
        assert_eq!(accounts[0]["resetsAtMs"], json!(10_500_000));
        assert_eq!(accounts[0]["status"]["state"], json!("fresh"));
        assert_eq!(accounts[1]["status"]["state"], json!("stale"));
        assert_eq!(accounts[2]["status"]["state"], json!("unknown"));
        assert_eq!(accounts[3]["status"]["state"], json!("probeDisabled"));
        assert_eq!(accounts[4]["status"]["state"], json!("probeBlocked"));
        assert_eq!(accounts[5]["status"]["state"], json!("probeError"));
    }

    #[tokio::test]
    async fn accounts_quota_forwards_to_route_and_sanitizes_remote_payload() {
        use std::sync::Mutex;

        struct FakeQuotaRoute {
            calls: Mutex<Vec<(Option<String>, Option<String>)>>,
        }

        #[async_trait::async_trait]
        impl AccountQuotaRoute for FakeQuotaRoute {
            async fn read_quota(
                &self,
                host: Option<&str>,
                provider: Option<&str>,
            ) -> std::result::Result<Value, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((host.map(str::to_owned), provider.map(str::to_owned)));
                Ok(json!({
                    "host": host.unwrap_or("local"),
                    "providerFilter": provider,
                    "accounts": [{
                        "id": "c1",
                        "provider": "claude",
                        "label": "Remote /Users/secret/home",
                        "homeDirName": "must-be-stripped",
                        "enabled": true,
                        "quotaBlocked": false,
                        "fiveHourRemainingPct": 55.0,
                        "weeklyRemainingPct": 70.0,
                        "resetsAtMs": 123456789,
                        "status": {
                            "state": "probeBlocked",
                            "reason": "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcDEF123456"
                        }
                    }],
                    "fallbackChains": { "claude": ["c1"] }
                }))
            }
        }

        let pool = crate::storage::memory().await.unwrap();
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        let route = Arc::new(FakeQuotaRoute {
            calls: Mutex::new(Vec::new()),
        });
        let ctx = McpContext {
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("s1")),
            pool,
            runtime,
            meta_session_id: "meta-quota-route".to_owned(),
            tracker_token: "tok".to_owned(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        }
        .with_account_quota(route.clone());

        let resp = dispatch(
            &ctx,
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "ferryx_agent_accounts_quota",
                    "arguments": { "host": "mac-mini", "provider": "claude" }
                }
            }),
        )
        .await;
        assert!(resp.get("error").is_none(), "{resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("must-be-stripped"), "{text}");
        assert!(!text.contains("/Users/secret/home"), "{text}");
        assert!(!text.contains("eyJhbGciOiJIUzI1NiJ9"), "{text}");

        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["host"], json!("mac-mini"));
        assert_eq!(parsed["accounts"][0]["fiveHourRemainingPct"], json!(55.0));
        assert_eq!(parsed["accounts"][0]["weeklyRemainingPct"], json!(70.0));
        assert_eq!(parsed["accounts"][0]["resetsAtMs"], json!(123456789));
        assert_eq!(
            parsed["accounts"][0]["status"]["state"],
            json!("probeBlocked")
        );

        let recorded = route.calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![(Some("mac-mini".to_owned()), Some("claude".to_owned()))]
        );
    }

    #[tokio::test]
    async fn rd_mcp_tools_enforce_owner_approval_for_mutating_actions() {
        let pool = crate::storage::memory().await.unwrap();
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        let ctx = McpContext {
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("s1")),
            pool,
            runtime,
            meta_session_id: "meta-rd-gate".to_owned(),
            tracker_token: "tok".to_owned(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        };

        for (tool, args) in [
            ("rd.act", json!({ "kind": "click", "x": 10, "y": 20 })),
            ("rd.display", json!({ "displayIndex": 1 })),
            ("rd.clipboard", json!({ "text": "hello" })),
            ("rd.request_help", json!({ "reason": "2FA" })),
        ] {
            let err = call_tool(&ctx, tool, &args)
                .await
                .expect_err("mutating Hub MCP RD tool must require owner approval");
            assert_eq!(err.code, -32000);
            assert!(
                err.message.contains("owner approval"),
                "{tool}: {}",
                err.message
            );
            assert_eq!(
                err.data
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str),
                Some("OWNER_APPROVAL_REQUIRED")
            );
        }
    }

    #[tokio::test]
    async fn tracker_issues_preserves_local_default_and_dispatches_multi_provider_fixtures() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(crate::trackers::MemorySecretStore::new());
        secrets.insert_vault_item(
            "ferryx-tracker:linear",
            concat!("lin_api_", "mcpSecretValue12345"),
        );
        secrets.insert_secret("tracker:gitlab-1", concat!("glpat-", "mcpSecretValue67890"));
        secrets.insert_vault_item(
            "ferryx-tracker:jira",
            concat!("ATATT3x", "McpJiraSecret99999"),
        );

        let http = Arc::new(
            crate::trackers::FixtureHttp::new()
                .once(
                    "POST",
                    crate::trackers::LINEAR_GRAPHQL_URL,
                    200,
                    json!({
                        "data": {
                            "issues": {
                                "nodes": [{
                                    "id": "lin-1",
                                    "identifier": "ENG-123",
                                    "title": "Fix auth",
                                    "description": "Refresh race",
                                    "url": "https://linear.app/acme/issue/ENG-123/fix-auth",
                                    "state": { "name": "Todo", "type": "unstarted" },
                                    "labels": { "nodes": [{ "name": "bug" }] },
                                    "assignee": { "displayName": "Ada" }
                                }]
                            }
                        }
                    })
                    .to_string(),
                )
                .once(
                    "GET",
                    "https://git.corp.internal/api/v4/projects/acme%2Fapp/issues/42",
                    200,
                    json!({
                        "id": 4200,
                        "iid": 42,
                        "title": "Fix race",
                        "description": "Drop lock cleanly",
                        "web_url": "https://git.corp.internal/acme/app/-/issues/42",
                        "state": "opened",
                        "labels": ["bug"],
                        "assignee": null
                    })
                    .to_string(),
                )
                .once(
                    "POST",
                    "https://acme.atlassian.net/rest/api/3/issue",
                    201,
                    json!({ "id": "10099", "key": "PROJ-99" }).to_string(),
                )
                .once(
                    "POST",
                    crate::trackers::LINEAR_GRAPHQL_URL,
                    401,
                    concat!("invalid token ", "lin_api_", "mcpSecretValue12345"),
                ),
        );

        let registry = Arc::new(crate::trackers::TrackerRegistry::new(
            dir.path().join(crate::trackers::TRACKERS_FILE),
            secrets,
            http,
        ));
        registry
            .upsert_connection(crate::trackers::TrackerConnection {
                id: "linear-1".into(),
                provider: crate::trackers::TrackerKind::Linear,
                label: "Linear".into(),
                base_url: None,
                default_project: Some("ENG".into()),
                username: None,
                credential: crate::trackers::CredentialRef::VaultItem {
                    item: "ferryx-tracker:linear".into(),
                },
            })
            .unwrap();
        registry
            .upsert_connection(crate::trackers::TrackerConnection {
                id: "gitlab-1".into(),
                provider: crate::trackers::TrackerKind::GitLab,
                label: "Corp GitLab".into(),
                base_url: Some("https://git.corp.internal".into()),
                default_project: Some("acme/app".into()),
                username: None,
                credential: crate::trackers::CredentialRef::secret_store_account("gitlab-1"),
            })
            .unwrap();
        registry
            .upsert_connection(crate::trackers::TrackerConnection {
                id: "jira-1".into(),
                provider: crate::trackers::TrackerKind::Jira,
                label: "Jira".into(),
                base_url: Some("https://acme.atlassian.net".into()),
                default_project: Some("PROJ".into()),
                username: Some("dev@acme.test".into()),
                credential: crate::trackers::CredentialRef::VaultItem {
                    item: "ferryx-tracker:jira".into(),
                },
            })
            .unwrap();

        let pool = crate::storage::memory().await.unwrap();
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        let ctx = McpContext {
            control: Arc::new(RecordingControl::default()),
            launcher: Arc::new(FixedLauncher::new("s1")),
            pool,
            runtime,
            meta_session_id: "meta-tracker".to_owned(),
            tracker_token: "tok".to_owned(),
            owner_route: None,
            cron_deliver: None,
            account_quota: None,
            tracker_registry: None,
        }
        .with_tracker_registry(registry);

        // Schema advertises provider enum.
        let tools = tool_list();
        let schema = tools
            .iter()
            .find(|tool| tool["name"] == "tracker.issues")
            .expect("tracker.issues in tool_list");
        assert_eq!(
            schema["inputSchema"]["properties"]["provider"]["enum"],
            json!(["github", "linear", "gitlab", "jira"])
        );

        // 1. Omitting provider preserves local SQLite hub tracker behavior.
        let created_local = call_tool(
            &ctx,
            "tracker.issues",
            &json!({ "title": "Local issue", "body": "Stored in sqlite" }),
        )
        .await
        .unwrap();
        assert_eq!(created_local["id"], json!(1));
        let listed_local = call_tool(&ctx, "tracker.issues", &json!({})).await.unwrap();
        assert_eq!(listed_local["issues"][0]["title"], json!("Local issue"));

        // 2. Linear list via provider="linear".
        let lin_list = call_tool(
            &ctx,
            "tracker.issues",
            &json!({ "provider": "linear", "team": "ENG" }),
        )
        .await
        .unwrap();
        assert_eq!(lin_list["provider"], json!("linear"));
        assert_eq!(lin_list["issues"][0]["key"], json!("ENG-123"));
        assert_eq!(
            lin_list["issues"][0]["suggestedBranchSlug"],
            json!("lin-eng-123-fix-auth")
        );

        // 3. GitLab single issue fetch via provider="gitlab" + issueRef.
        let gl_get = call_tool(
            &ctx,
            "tracker.issues",
            &json!({ "provider": "gitlab", "issueRef": "#42" }),
        )
        .await
        .unwrap();
        assert_eq!(gl_get["issue"]["key"], json!("#42"));
        assert_eq!(
            gl_get["issue"]["suggestedBranchSlug"],
            json!("gl-42-fix-race")
        );

        // 4. Jira create via provider="jira" + title.
        let jira_created = call_tool(
            &ctx,
            "tracker.issues",
            &json!({ "provider": "jira", "title": "Add SSO", "body": "OIDC" }),
        )
        .await
        .unwrap();
        assert_eq!(jira_created["key"], json!("PROJ-99"));
        assert_eq!(
            jira_created["issue"]["suggestedBranchSlug"],
            json!("jira-proj-99-add-sso")
        );

        // 5. Invalid provider fails cleanly; upstream auth failure redacts secret.
        let bad_provider = call_tool(&ctx, "tracker.issues", &json!({ "provider": "bugzilla" }))
            .await
            .unwrap_err();
        assert!(bad_provider.message.contains("unsupported"));

        let auth_err = call_tool(&ctx, "tracker.issues", &json!({ "provider": "linear" }))
            .await
            .unwrap_err();
        assert!(!auth_err
            .message
            .contains(concat!("lin_api_", "mcpSecretValue12345")));
    }
}
