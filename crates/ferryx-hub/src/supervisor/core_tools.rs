//! The supervisor's work tools for any core harness: one tool table, a per-turn credential, and
//! the call into the same [`WorkToolHandler`] every other conversation engine uses. A harness
//! with MCP gets the table as an MCP server ([`crate::mcp::dispatch_core`]); one without gets
//! the same calls as `core-tools` subcommands. Both send [`envelope`] to the running hub.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::fap_host::McpServer;
use super::request::RequestFailure;
use crate::meta::mhc_profile::ConversationScope;
use crate::meta::mhc_supervisor::{
    parse_work_call, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};

/// The environment variable a turn's credential travels in.
pub const CREDENTIAL_ENV: &str = "FERRYX_CORE_CREDENTIAL";
/// The member of a supervisor request envelope that carries a tool call.
pub const ENVELOPE_KEY: &str = "workTool";
/// The subcommand, offered by both Ferryx executables, that serves these tools.
pub const SUBCOMMAND: &str = "core-tools";
/// A credential whose turn was never revoked expires after this; longer than a core turn.
const CREDENTIAL_TTL: Duration = Duration::from_secs(31 * 60);

/// One supervisor tool: `action` is the work request's action, and only the arguments its
/// schema names are passed on (anything else a model adds, an actor included, is dropped).
pub struct CoreTool {
    pub name: &'static str,
    pub action: &'static str,
    pub description: &'static str,
    /// Whether a call changes hub or session state.
    pub mutates: bool,
    /// JSON Schema properties and the required ones.
    fields: fn() -> (Value, &'static [&'static str]),
}

impl CoreTool {
    pub fn declaration(&self) -> Value {
        let (properties, required) = (self.fields)();
        json!({"name": self.name, "description": self.description,
            "inputSchema": {"type": "object", "properties": properties,
                "required": required, "additionalProperties": false}})
    }

    fn accepted(&self, arguments: &Value) -> Value {
        let (properties, _) = (self.fields)();
        let kept: Map<String, Value> = arguments
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| properties.get(key.as_str()).is_some())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        Value::Object(kept)
    }
}

fn text() -> Value {
    json!({"type": "string"})
}
fn integer() -> Value {
    json!({"type": "integer"})
}
fn boolean() -> Value {
    json!({"type": "boolean"})
}
fn texts() -> Value {
    json!({"type": "array", "items": {"type": "string"}})
}

macro_rules! tool {
    ($name:literal, $action:literal, $mutates:literal, $required:expr,
     {$($field:literal: $kind:expr),*}, $description:expr) => {
        CoreTool {
            name: $name,
            action: $action,
            mutates: $mutates,
            description: $description,
            fields: || (json!({$($field: $kind),*}), &$required),
        }
    };
}

/// Every work-tool operation. A new operation is a row here plus its arm in the work-call parser.
pub static TOOLS: &[CoreTool] = &[
    tool!("supervisor_submit", "submit", true, ["title", "requirements"],
        {"title": text(), "requirements": texts(), "project": text(), "cwd": text(),
         "checks": json!({"type": "array"})},
        "Register a task with the hub. Each requirement must be checkable."),
    tool!("supervisor_submit_plan", "submit_plan", true, ["title", "requirements", "parts"],
        {"title": text(), "requirements": texts(), "project": text(), "cwd": text(),
         "checks": json!({"type": "array"}),
         "parts": json!({"type": "array", "items": {"type": "object",
             "properties": {"key": text(), "title": text(), "requirements": texts(),
                 "checks": {"type": "array"}, "after": texts(), "writeScope": texts(),
                 "harness": text()},
             "required": ["key", "title", "requirements"], "additionalProperties": false}})},
        crate::meta::mhc_profile::PLAN_INSTRUCTIONS),
    tool!("supervisor_status", "status", false, [], {"goalId": text()},
        "Read the hub's task records, all of them or one goal."),
    tool!("supervisor_correct", "correct", true, ["goalId", "text"],
        {"goalId": text(), "text": text()},
        "Send the owner's follow-up to a goal that is still open."),
    tool!("supervisor_list_sessions", "list_sessions", false, [], {},
        "List every agent session."),
    tool!("supervisor_read_session", "read_session", false, ["sessionRef"],
        {"sessionRef": text(), "lines": integer()},
        "Read one session's screen."),
    tool!("supervisor_send_to_session", "send_to_session", true, ["sessionRef", "text"],
        {"sessionRef": text(), "text": text()},
        "Type a message into a session."),
    tool!("supervisor_stop_session", "stop_session", true, ["sessionRef"],
        {"sessionRef": text()},
        "Stop a session."),
    tool!("supervisor_answer_prompt", "answer_prompt", true,
        ["sessionRef", "promptId", "optionIndex"],
        {"sessionRef": text(), "promptId": text(), "screenRevision": text(),
         "optionIndex": integer()},
        "Choose an option of a session's pending prompt."),
    tool!("supervisor_recommend_option", "recommend_option", true,
        ["questionId", "optionIndex", "reason"],
        {"questionId": text(), "optionIndex": integer(), "reason": text()},
        "Recommend one option (1-based) of a question this conversation asked the owner."),
    tool!("supervisor_apply_directive", "apply_directive", true, ["text"],
        {"text": text(), "effect": json!({"type": "object"})},
        "Apply a standing owner instruction, in the owner's words, as a setting change."),
    tool!("supervisor_remind", "remind", true, ["text"],
        {"text": text(), "at": text(), "inSeconds": integer()},
        "Remind the owner once, at a time or after a delay."),
    tool!("supervisor_watch", "watch", true, ["title", "kind"],
        {"title": text(),
         "kind": json!({"type": "string",
             "enum": ["pr", "url", "file", "command", "mail", "calendar"]}),
         "repo": text(), "number": integer(), "until": text(), "url": text(), "status": integer(),
         "bodyContains": text(), "path": text(), "argv": texts(), "exitCode": integer(),
         "cwd": text(), "from": text(), "withinMinutes": integer(), "titleContains": text(),
         "everySeconds": integer(), "expiresInHours": integer()},
        "Tell the owner when a condition becomes true."),
    tool!("supervisor_schedule", "schedule", true, ["title", "cron"],
        {"title": text(), "cron": text(), "timezone": text(), "post": text(),
         "goal": json!({"type": "object"})},
        "Run a recurring job: give either post (a message) or goal (a task)."),
    tool!("supervisor_jobs", "list_jobs", false, [], {"includeFinished": boolean()},
        "List reminders, watches and scheduled jobs."),
    tool!("supervisor_cancel_job", "cancel_job", true, ["jobId"], {"jobId": text()},
        "Cancel a reminder, watch or scheduled job."),
    tool!("supervisor_calendar_list", "calendar_list", false, [],
        {"from": text(), "days": integer(), "freeBusy": boolean()},
        "Read the owner's calendar."),
    tool!("supervisor_calendar_propose_event", "calendar_propose_event", true,
        ["title", "start", "end"],
        {"title": text(), "start": text(), "end": text(), "allDay": boolean(),
         "location": text(), "description": text(), "connectionId": text()},
        "Propose a calendar event for the owner to approve."),
    tool!("supervisor_calendar_decide", "calendar_decide", true, ["proposalId", "decision"],
        {"proposalId": text(),
         "decision": json!({"type": "string", "enum": ["approve", "decline"]})},
        "Record the owner's decision on a proposed event."),
];

/// Which tools a turn may call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grants {
    All,
    /// Tool names of [`TOOLS`].
    Only(Vec<&'static str>),
}

impl Grants {
    fn allows(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(names) => names.contains(&name),
        }
    }
}

/// What a turn's credential stands for.
#[derive(Debug, Clone)]
pub struct TurnGrant {
    /// The conversation turn's token; the work handlers act only while that turn is live.
    pub turn: u64,
    pub scope: ConversationScope,
    /// Who the turn answers, for the hub's log. The handlers derive the acting owner from the
    /// live turn.
    pub actor: String,
    pub grants: Grants,
}

/// What a core turn is handed: MCP servers for a harness that takes them, the environment of
/// its process, and the commands to name to a harness without MCP.
#[derive(Debug, Clone, Default)]
pub struct IssuedTools {
    pub mcp: Vec<McpServer>,
    pub env: Vec<(String, String)>,
    pub cli_instructions: String,
}

/// A tool call's answer and whether it changed state.
#[derive(Debug)]
pub struct Answer {
    pub value: Value,
    pub mutated: bool,
}

struct Held {
    grant: TurnGrant,
    expires: Instant,
}

#[derive(Default)]
struct State {
    handler: Option<Arc<dyn WorkToolHandler>>,
    /// By the credential's SHA-256; the credential itself is never kept.
    held: HashMap<[u8; 32], Held>,
}

/// The live credentials of one hub and the handler their calls go to.
#[derive(Default)]
pub struct Registry(Mutex<State>);

static HUB: LazyLock<Registry> = LazyLock::new(Registry::default);

/// The process hub's registry.
pub fn hub() -> &'static Registry {
    &HUB
}

/// Takes the hub generation's work handler; credentials of an earlier generation end.
pub fn install(handler: Arc<dyn WorkToolHandler>) {
    HUB.install(handler);
}

/// Mints the turn's credential. It lives until [`revoke`], a hub restart or its expiry.
pub fn issue(grant: TurnGrant) -> IssuedTools {
    let env = vec![(CREDENTIAL_ENV.to_owned(), HUB.mint(grant, Instant::now()))];
    match std::env::current_exe() {
        Ok(path) => {
            let executable = path.to_string_lossy().into_owned();
            IssuedTools {
                cli_instructions: instructions(&executable),
                mcp: vec![McpServer {
                    name: "ferryx-supervisor".to_owned(),
                    command: executable,
                    args: vec![SUBCOMMAND.to_owned(), "mcp".to_owned()],
                }],
                env,
            }
        }
        Err(error) => {
            tracing::warn!(%error, "the hub's executable is unknown; the core gets no MCP server");
            IssuedTools {
                mcp: Vec::new(),
                env,
                cli_instructions: instructions("ferryx-cli"),
            }
        }
    }
}

/// Ends every credential of `turn`.
pub fn revoke(turn: u64) {
    HUB.revoke(turn);
}

fn instructions(executable: &str) -> String {
    let names: Vec<&str> = TOOLS.iter().map(|tool| tool.name).collect();
    format!(
        "Orchestration tools are shell commands. `\"{executable}\" {SUBCOMMAND} list` prints each \
         tool and its JSON arguments; `\"{executable}\" {SUBCOMMAND} call <tool> '<json>'` calls \
         one (`-` in place of the JSON reads it from stdin). Tools: {}.",
        names.join(", ")
    )
}

/// The supervisor request envelope of one call; without `tool`, of the granted tool list.
pub fn envelope(credential: &str, tool: Option<&str>, arguments: &Value) -> Value {
    json!({ ENVELOPE_KEY: {"credential": credential, "tool": tool, "arguments": arguments} })
}

fn digest(credential: &str) -> [u8; 32] {
    Sha256::digest(credential.as_bytes()).into()
}

fn refused(error: WorkToolRejection) -> RequestFailure {
    RequestFailure::new(&error.code, error.message)
}

impl Registry {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn install(&self, handler: Arc<dyn WorkToolHandler>) {
        let mut state = self.state();
        state.handler = Some(handler);
        state.held.clear();
    }

    fn mint(&self, grant: TurnGrant, now: Instant) -> String {
        let credential = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let mut state = self.state();
        state.held.retain(|_, held| held.expires > now);
        state.held.insert(
            digest(&credential),
            Held {
                grant,
                expires: now + CREDENTIAL_TTL,
            },
        );
        credential
    }

    fn revoke(&self, turn: u64) {
        self.state().held.retain(|_, held| held.grant.turn != turn);
    }

    /// Serves the value under [`ENVELOPE_KEY`].
    pub async fn dispatch(&self, call: &Value) -> Result<Answer, RequestFailure> {
        self.dispatch_at(call, Instant::now()).await
    }

    async fn dispatch_at(&self, call: &Value, now: Instant) -> Result<Answer, RequestFailure> {
        let credential = call["credential"].as_str().unwrap_or_default();
        let (grant, handler) = {
            let state = self.state();
            let grant = state
                .held
                .get(&digest(credential))
                .filter(|held| held.expires > now)
                .map(|held| held.grant.clone())
                .ok_or_else(|| {
                    RequestFailure::new(
                        "UNAUTHORIZED",
                        "the turn credential is unknown, expired or its turn has ended",
                    )
                })?;
            (grant, state.handler.clone())
        };
        let Some(name) = call["tool"].as_str() else {
            let tools: Vec<Value> = TOOLS
                .iter()
                .filter(|tool| grant.grants.allows(tool.name))
                .map(CoreTool::declaration)
                .collect();
            return Ok(Answer {
                value: json!({ "tools": tools }),
                mutated: false,
            });
        };
        let tool = TOOLS
            .iter()
            .find(|tool| tool.name == name && grant.grants.allows(name))
            .ok_or_else(|| {
                RequestFailure::new("FORBIDDEN", "this turn was not granted that tool")
            })?;
        let handler = handler.ok_or_else(|| {
            RequestFailure::new(
                "SUPERVISOR_UNAVAILABLE",
                "the supervisor work service is not installed",
            )
        })?;
        let work = parse_work_call(
            &json!({"action": tool.action, "payload": tool.accepted(&call["arguments"])}),
        )
        .map_err(refused)?;
        tracing::info!(tool = tool.name, actor = %grant.actor, turn = grant.turn, "core tool call");
        let value = handler
            .handle(WorkToolRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                scope: grant.scope,
                turn: Some(grant.turn),
                engine_corrects: true,
                call: work,
            })
            .await
            .map_err(refused)?;
        Ok(Answer {
            value,
            mutated: tool.mutates,
        })
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::mcp::{dispatch_core, OwnerRoute};
    use crate::meta::mhc_supervisor::{WorkScopeKind, WorkToolCall, WorkToolRouter};

    #[derive(Default)]
    struct Recording(Mutex<Vec<WorkToolRequest>>);

    #[async_trait]
    impl WorkToolHandler for Recording {
        async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
            self.0.lock().expect("lock").push(request);
            Ok(json!({}))
        }
    }

    struct Route(Arc<Registry>);

    #[async_trait]
    impl OwnerRoute for Route {
        async fn forward(&self, envelope: Value) -> Result<Value, RequestFailure> {
            self.0
                .dispatch(&envelope[ENVELOPE_KEY])
                .await
                .map(|answer| answer.value)
        }
    }

    fn hub_with_app_tools() -> (Arc<Registry>, Arc<Recording>) {
        let recording = Arc::new(Recording::default());
        let mut router = WorkToolRouter::default();
        router.register(WorkScopeKind::App, recording.clone());
        let registry = Arc::new(Registry::default());
        registry.install(Arc::new(router));
        (registry, recording)
    }

    fn grant(scope: ConversationScope) -> TurnGrant {
        TurnGrant {
            turn: 7,
            scope,
            actor: "harness-nobody-knows".to_owned(),
            grants: Grants::All,
        }
    }

    fn app() -> ConversationScope {
        crate::supervisor::app_work::app_scope()
    }

    async fn call(registry: &Arc<Registry>, credential: &str, name: &str, args: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}});
        dispatch_core(&Route(registry.clone()), credential, &request).await
    }

    #[tokio::test]
    async fn an_unseen_harness_submits_work_and_stops_a_session() {
        let (registry, recording) = hub_with_app_tools();
        let credential = registry.mint(grant(app()), Instant::now());
        let submitted = call(
            &registry,
            &credential,
            "supervisor_submit",
            json!({"title": "t", "requirements": ["r"], "actor": "someone-else"}),
        )
        .await;
        assert!(submitted.get("error").is_none(), "{submitted}");
        let stopped = call(
            &registry,
            &credential,
            "supervisor_stop_session",
            json!({"sessionRef": "local:s"}),
        )
        .await;
        assert!(stopped.get("error").is_none(), "{stopped}");
        let seen = recording.0.lock().expect("lock");
        assert!(matches!(seen[0].call, WorkToolCall::Submit { .. }));
        assert!(matches!(seen[1].call, WorkToolCall::StopSession { .. }));
        assert_eq!((seen[0].turn, &seen[0].scope), (Some(7), &app()));
    }

    #[tokio::test]
    async fn an_ended_expired_or_foreign_credential_is_refused() {
        let (registry, recording) = hub_with_app_tools();
        let now = Instant::now();
        let status =
            |credential: &str| json!({"credential": credential, "tool": "supervisor_status"});
        let ended = registry.mint(grant(app()), now);
        registry.revoke(7);
        let expired = registry.mint(grant(app()), now);
        let late = registry
            .dispatch_at(&status(&expired), now + CREDENTIAL_TTL)
            .await;
        assert_eq!(late.expect_err("expired").code, "UNAUTHORIZED");
        let other_hub = Registry::default().mint(grant(app()), now);
        for credential in [ended.as_str(), other_hub.as_str(), ""] {
            let refused = registry.dispatch(&status(credential)).await;
            assert_eq!(refused.expect_err("refused").code, "UNAUTHORIZED");
        }
        let system = crate::supervisor::system_work::system_scope();
        let other_scope = registry.mint(grant(system), now);
        let refused = registry.dispatch(&status(&other_scope)).await;
        assert_eq!(refused.expect_err("scope").code, "SUPERVISOR_WORK_SCOPE");
        assert!(recording.0.lock().expect("lock").is_empty());
    }
}
