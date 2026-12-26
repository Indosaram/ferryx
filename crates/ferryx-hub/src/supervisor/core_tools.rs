//! The supervisor's work tools for any core harness: one tool table, a credential per
//! conversation thread that acts only while the conversation has a live turn, and the call into
//! the same [`WorkToolHandler`] every other conversation engine uses. A harness
//! with MCP gets the table as an MCP server ([`crate::mcp::dispatch_core`]); one without gets
//! the same calls as `core-tools` subcommands. Both send [`envelope`] to the running hub.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::fap_host::McpServer;
use super::request::RequestFailure;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::work_call::{
    parse_work_call, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};

/// The environment variable a thread's credential travels in.
pub const CREDENTIAL_ENV: &str = "FERRYX_CORE_CREDENTIAL";
/// The member of a supervisor request envelope that carries a tool call.
pub const ENVELOPE_KEY: &str = "workTool";
/// The subcommand, offered by both Ferryx executables, that serves these tools.
pub const SUBCOMMAND: &str = "core-tools";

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
                 "harness": text(), "account": text()},
             "required": ["key", "title", "requirements"], "additionalProperties": false}})},
        crate::supervisor::instructions::PLAN_INSTRUCTIONS),
    tool!("supervisor_status", "status", false, [], {"goalId": text()},
        "Read the hub's task records, all of them or one goal."),
    tool!("supervisor_correct", "correct", true, ["goalId", "text"],
        {"goalId": text(), "text": text()},
        "Send the owner's follow-up to a goal that is still open."),
    tool!("supervisor_cancel", "cancel", true, ["goalId"], {"goalId": text()},
        "Stop a goal that is still open, with its parts and their workers, when the owner asks."),
    tool!(
        "supervisor_list_sessions",
        "list_sessions",
        false,
        [],
        {},
        "List every agent session."
    ),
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
    tool!("supervisor_remember", "remember", true, ["text"],
        {"text": text(), "replaces": text()},
        "Remember one durable fact or preference of the owner; replaces names a memoryId it corrects."),
    tool!("supervisor_forget", "forget", true, ["memoryId"], {"memoryId": text()},
        "Forget one memory of the owner for good."),
    tool!("supervisor_recall", "recall", false, [], {"query": text()},
        "Read what is remembered about the owner: matches of the query, or the newest."),
    tool!("supervisor_remind", "remind", true, ["text"],
        {"text": text(), "at": text(), "inSeconds": integer()},
        "Remind the owner once, in this conversation, at `at` (RFC 3339, or a local wall time such \
         as 2026-12-10 09:00 in his time zone) or after `inSeconds`."),
    tool!("supervisor_watch", "watch", true, ["title", "kind"],
        {"title": text(),
         "kind": json!({"type": "string",
             "enum": ["pr", "url", "file", "command", "mail", "calendar"]}),
         "repo": text(), "number": integer(), "until": text(), "url": text(), "status": integer(),
         "bodyContains": text(), "path": text(), "argv": texts(), "exitCode": integer(),
         "cwd": text(), "from": text(), "withinMinutes": integer(), "titleContains": text(),
         "everySeconds": integer(), "expiresInHours": integer()},
        "Tell the owner once when a condition becomes true. Fields by kind: pr (repo owner/name, \
         number, until merged|closed|ci_passed|ci_failed|ci_finished), url (url, status and/or \
         bodyContains), file (absolute path; fires when it changes), command (argv without a \
         shell, exitCode, optional absolute cwd), mail (from), calendar (withinMinutes, optional \
         titleContains). everySeconds is 60 or more."),
    tool!("supervisor_schedule", "schedule", true, ["title", "cron"],
        {"title": text(), "cron": text(), "timezone": text(), "post": text(),
         "goal": json!({"type": "object"})},
        "Run a recurring job (cron of five to seven fields): give either post (a message) or goal \
         (title, requirements each with an inline | check:, optional project), registered for the \
         owner at each run."),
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
        "Propose a calendar event. Nothing is written: show the owner the event and its proposalId \
         and ask him to approve it by replying with that id."),
    tool!("supervisor_calendar_decide", "calendar_decide", true, ["proposalId", "decision"],
        {"proposalId": text(),
         "decision": json!({"type": "string", "enum": ["approve", "decline"]})},
        "Record the owner's decision on a proposed event, only after his own later message names \
         that proposalId; never approve for him."),
    tool!("supervisor_backlog_add", "backlog_add", true, ["title", "requirements"],
        {"title": text(), "requirements": texts(), "project": text(), "cwd": text(),
         "checks": json!({"type": "array"}), "priority": integer()},
        "Queue a task in the owner's backlog for automatic start when a slot is free. Priority \
         is 0 (highest) to 3 (default 2)."),
    tool!("supervisor_backlog_list", "backlog_list", false, [],
        {"includeClosed": boolean()},
        "List items in the owner's backlog."),
    tool!("supervisor_backlog_update", "backlog_update", true, ["itemId"],
        {"itemId": text(), "priority": integer(), "cancel": boolean(), "answer": boolean(),
         "reason": text()},
        "Update a backlog item: change priority (0..3), cancel it, or answer a question to \
         re-queue it."),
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

/// What a core thread is handed: the MCP server for a harness that takes one, or the environment
/// of its process and the commands to name to a harness without MCP.
#[derive(Clone, Default)]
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

/// The conversation a thread's credential belongs to.
#[derive(Clone)]
struct Binding {
    scope: ConversationScope,
    /// The core harness, for the hub's log. The handlers derive the acting owner from the live
    /// turn.
    actor: String,
}

#[derive(Clone)]
struct Live {
    turn: u64,
    grants: Grants,
}

#[derive(Default)]
struct State {
    handler: Option<Arc<dyn WorkToolHandler>>,
    /// By the credential's SHA-256; the credential itself is not kept here.
    bound: HashMap<[u8; 32], Binding>,
    /// The running turn of each conversation, by [`ConversationScope::key`].
    live: HashMap<String, Live>,
}

/// The bound credentials and live turns of one hub, and the handler their calls go to.
#[derive(Default)]
pub struct Registry(Mutex<State>);

static HUB: LazyLock<Registry> = LazyLock::new(Registry::default);

/// The process hub's registry.
pub fn hub() -> &'static Registry {
    &HUB
}

/// Takes the hub generation's work handler.
pub fn install(handler: Arc<dyn WorkToolHandler>) {
    HUB.install(handler);
}

/// A secret for a new core thread. The caller keeps it in private storage, because the harness
/// is handed the same value again whenever its runner is restarted.
pub fn new_credential() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Makes `credential` the only one of `scope`'s conversation; an earlier thread's ends.
pub fn bind(credential: &str, scope: &ConversationScope, actor: &str) {
    HUB.bind(credential, scope, actor);
}

/// Lets the conversation's credential act in the live turn `turn` until [`end_turn`].
pub fn begin_turn(scope: &ConversationScope, turn: u64, grants: Grants) {
    HUB.begin_turn(scope, turn, grants);
}

pub fn end_turn(turn: u64) {
    HUB.end_turn(turn);
}

/// How `credential` is handed to a harness.
pub fn tools(credential: &str) -> IssuedTools {
    let env = vec![(CREDENTIAL_ENV.to_owned(), credential.to_owned())];
    match std::env::current_exe() {
        Ok(path) => {
            let executable = path.to_string_lossy().into_owned();
            IssuedTools {
                cli_instructions: instructions(&executable),
                mcp: vec![McpServer {
                    name: "ferryx-supervisor".to_owned(),
                    command: executable,
                    args: vec![SUBCOMMAND.to_owned(), "mcp".to_owned()],
                    env: env.clone(),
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
        self.state().handler = Some(handler);
    }

    fn bind(&self, credential: &str, scope: &ConversationScope, actor: &str) {
        let mut state = self.state();
        state.bound.retain(|_, binding| binding.scope != *scope);
        state.bound.insert(
            digest(credential),
            Binding {
                scope: scope.clone(),
                actor: actor.to_owned(),
            },
        );
    }

    fn begin_turn(&self, scope: &ConversationScope, turn: u64, grants: Grants) {
        self.state().live.insert(scope.key(), Live { turn, grants });
    }

    fn end_turn(&self, turn: u64) {
        self.state().live.retain(|_, live| live.turn != turn);
    }

    /// Serves the value under [`ENVELOPE_KEY`].
    pub async fn dispatch(&self, call: &Value) -> Result<Answer, RequestFailure> {
        let credential = call["credential"].as_str().unwrap_or_default();
        let (binding, live, handler) = {
            let state = self.state();
            let held = state.bound.get(&digest(credential)).and_then(|binding| {
                let live = state.live.get(&binding.scope.key())?;
                Some((binding.clone(), live.clone()))
            });
            let (binding, live) = held.ok_or_else(|| {
                RequestFailure::new(
                    "UNAUTHORIZED",
                    "the credential is unknown or its conversation has no running turn",
                )
            })?;
            (binding, live, state.handler.clone())
        };
        let Some(name) = call["tool"].as_str() else {
            let tools: Vec<Value> = TOOLS
                .iter()
                .filter(|tool| live.grants.allows(tool.name))
                .map(CoreTool::declaration)
                .collect();
            return Ok(Answer {
                value: json!({ "tools": tools }),
                mutated: false,
            });
        };
        let tool = TOOLS
            .iter()
            .find(|tool| tool.name == name && live.grants.allows(name))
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
        tracing::info!(tool = tool.name, actor = %binding.actor, turn = live.turn, "core tool call");
        let value = handler
            .handle(WorkToolRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                scope: binding.scope,
                turn: Some(live.turn),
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
    use crate::supervisor::work_call::WorkToolCall;
    use crate::supervisor::work_router::{WorkScopeKind, WorkToolRouter};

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

    fn thread(registry: &Registry, scope: &ConversationScope, turn: u64) -> String {
        let credential = new_credential();
        registry.bind(&credential, scope, "harness-nobody-knows");
        registry.begin_turn(scope, turn, Grants::All);
        credential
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
        let credential = thread(&registry, &app(), 7);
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
    async fn a_credential_acts_only_during_its_conversations_turn() {
        let (registry, recording) = hub_with_app_tools();
        let status =
            |credential: &str| json!({"credential": credential, "tool": "supervisor_status"});
        let credential = thread(&registry, &app(), 7);
        registry.end_turn(7);
        let between = registry.dispatch(&status(&credential)).await;
        assert_eq!(between.expect_err("between turns").code, "UNAUTHORIZED");
        registry.begin_turn(&app(), 8, Grants::All);
        registry
            .dispatch(&status(&credential))
            .await
            .expect("next turn");
        let replaced = thread(&registry, &app(), 9);
        let other_hub = thread(&Registry::default(), &app(), 9);
        for stale in [credential.as_str(), other_hub.as_str(), ""] {
            let refused = registry.dispatch(&status(stale)).await;
            assert_eq!(refused.expect_err("refused").code, "UNAUTHORIZED");
        }
        registry
            .dispatch(&status(&replaced))
            .await
            .expect("new thread");
        recording.0.lock().expect("lock").clear();
        let system = crate::supervisor::system_work::system_scope();
        let other_scope = thread(&registry, &system, 10);
        let refused = registry.dispatch(&status(&other_scope)).await;
        assert_eq!(refused.expect_err("scope").code, "SUPERVISOR_WORK_SCOPE");
        assert!(recording.0.lock().expect("lock").is_empty());
    }
}
