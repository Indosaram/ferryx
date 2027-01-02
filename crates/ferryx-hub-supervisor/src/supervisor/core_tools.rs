//! The supervisor's work tools for any core harness: one tool table, a credential per
//! conversation thread that acts only while the conversation has a live turn, and the call into
//! the same [`WorkToolHandler`] every other conversation engine uses. A harness
//! with MCP gets the table as an MCP server ([`crate::mcp::dispatch_core`]); one without gets
//! the same calls as `core-tools` subcommands. Both send [`envelope`] to the running hub. A
//! long-lived pane session's credential is kept by [`super::pane_tools`], which decides the
//! grants of its turns at each call.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::orchestration::McpServer;
use super::pane_tools::PaneTools;
use super::request::RequestFailure;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::work_call::{
    parse_work_call, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};

/// The `core-tools` option naming the private file a pane session's credential is read from, at
/// each call.
pub const CREDENTIAL_FILE_FLAG: &str = "--credential-file";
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
    tool!("supervisor_goal_verdict", "goal_verdict", true, ["goalId", "attempt", "verdict", "reason"],
        {"goalId": text(), "attempt": text(),
         "verdict": json!({"type": "string", "enum": ["complete", "rework"]}),
         "reason": text(),
         "operations": json!({"type": "array", "items": {"type": "string",
             "enum": ["edit", "test", "commit", "push", "publish", "spend", "destructive"]}})},
        "Give the verdict Ferryx asked for on a goal's run, once: complete closes the goal (only \
         when every check Ferryx ran passed); rework sends it back with reason as the worker's \
         instruction and operations as what that needs."),
    tool!("action_item_resolve", "action_item_resolve", true, ["item"],
        {"item": text(), "goal": text(), "dismissed": text(), "told_owner": boolean()},
        "Close a self-handled action item with exactly one of goal (the goal id created for it), \
         dismissed (the reason) or told_owner (true, after telling the owner)."),
];

/// Which tools a turn may call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grants {
    All,
    /// Tool names of [`TOOLS`].
    Only(Vec<&'static str>),
    /// Those of the person whose message the turn answers, decided again at each call
    /// ([`PaneTools::authorize`]).
    Requester,
}

impl Grants {
    fn allows(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(names) => names.contains(&name),
            Self::Requester => false,
        }
    }
}

/// What a core thread is handed: the MCP server for a harness that takes one, or the commands
/// to name to a harness without MCP.
#[derive(Clone, Default)]
pub struct IssuedTools {
    pub mcp: Vec<McpServer>,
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
    /// The pane session tools of the running hub generation.
    panes: Option<Arc<PaneTools>>,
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

/// A secret for a pane session's tools. The caller keeps it in a private file the session's agent
/// reads at each call.
pub fn new_credential() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// How a pane session's credential, kept in the private file `file`, is handed to its agent:
/// the MCP entry and the CLI form name the file, so the value reaches no argument list,
/// environment or transcript, and each call reads it again, so a rotation needs no restart.
pub fn file_tools(file: &Path) -> IssuedTools {
    let selector = vec![
        CREDENTIAL_FILE_FLAG.to_owned(),
        file.to_string_lossy().into_owned(),
    ];
    issued(selector)
}

/// `selector` names the credential to the `core-tools` subcommand.
fn issued(selector: Vec<String>) -> IssuedTools {
    let quoted: String = selector.iter().map(|arg| format!(" \"{arg}\"")).collect();
    match std::env::current_exe() {
        Ok(path) => {
            let executable = path.to_string_lossy().into_owned();
            let mut args = vec![SUBCOMMAND.to_owned()];
            args.extend(selector);
            args.push("mcp".to_owned());
            IssuedTools {
                cli_instructions: instructions(&executable, &quoted),
                mcp: vec![McpServer {
                    name: "ferryx-supervisor".to_owned(),
                    command: executable,
                    args,
                    env: hub_location(),
                }],
            }
        }
        Err(error) => {
            tracing::warn!(%error, "the hub's executable is unknown; the core gets no MCP server");
            IssuedTools {
                mcp: Vec::new(),
                cli_instructions: instructions("ferryx-cli", &quoted),
            }
        }
    }
}

/// Where the hub's tool server finds this hub and its daemon, written into its own launch entry:
/// a pane for someone else inherits none of the hub's environment (its owner variables are
/// stripped and its home is private), so the default the server would compute could name
/// another daemon. The runtime directory is always the one this hub resolved (on Unix the daemon
/// socket lives there, on Windows its pipe name and lock); the other overrides only when set.
fn hub_location() -> Vec<(String, String)> {
    let runtime = ferryx_foundation::runtime_paths::get_runtime_dir();
    std::iter::once((
        "FERRYX_RUNTIME_DIR".to_owned(),
        runtime.to_string_lossy().into_owned(),
    ))
    .chain(HUB_LOCATION_OVERRIDES.iter().filter_map(|name| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(|value| ((*name).to_owned(), value.to_string_lossy().into_owned()))
    }))
    .collect()
}

/// The overrides that move the daemon's or hub's data away from their defaults
/// (`ferryx_foundation::runtime_paths`, `ferryx_hub::hub_env`).
const HUB_LOCATION_OVERRIDES: &[&str] = &[
    "FERRYX_LEGACY_RUNTIME_DIR",
    "FERRYX_DATA_DIR",
    "FERRYX_SESSION_DIR",
    "FERRYX_HUB_ENV_FILE",
    "FERRYX_HUB_ISOLATED_HOME",
];

fn instructions(executable: &str, selector: &str) -> String {
    let names: Vec<&str> = TOOLS.iter().map(|tool| tool.name).collect();
    format!(
        "Orchestration tools are shell commands. `\"{executable}\" {SUBCOMMAND}{selector} list` \
         prints each tool and its JSON arguments; `\"{executable}\" {SUBCOMMAND}{selector} call \
         <tool> '<json>'` calls one (`-` in place of the JSON reads it from stdin). Tools: {}.",
        names.join(", ")
    )
}

/// The supervisor request envelope of one call; without `tool`, of the granted tool list.
pub fn envelope(credential: &str, tool: Option<&str>, arguments: &Value) -> Value {
    json!({ ENVELOPE_KEY: {"credential": credential, "tool": tool, "arguments": arguments} })
}

pub(crate) fn digest(credential: &str) -> [u8; 32] {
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

    pub fn bind(&self, credential: &str, scope: &ConversationScope, actor: &str) {
        self.bind_digest(digest(credential), scope, actor);
    }

    /// [`Self::bind`] for a credential known only by its SHA-256, as the hub database keeps a
    /// pane session's.
    pub(crate) fn bind_digest(&self, digest: [u8; 32], scope: &ConversationScope, actor: &str) {
        let mut state = self.state();
        state.bound.retain(|_, binding| binding.scope != *scope);
        state.bound.insert(
            digest,
            Binding {
                scope: scope.clone(),
                actor: actor.to_owned(),
            },
        );
    }

    /// Ends every credential whose scope is `ended`.
    pub(crate) fn unbind(&self, ended: impl Fn(&ConversationScope) -> bool) {
        self.state()
            .bound
            .retain(|_, binding| !ended(&binding.scope));
    }

    /// Whether some credential of `scope` is bound.
    pub(crate) fn is_bound(&self, scope: &ConversationScope) -> bool {
        self.state()
            .bound
            .values()
            .any(|binding| binding.scope == *scope)
    }

    /// Makes `panes` (or none) the pane session tools calls are checked with.
    pub(crate) fn install_panes(&self, panes: Option<Arc<PaneTools>>) {
        self.state().panes = panes;
    }

    /// The pane session tools of the running hub generation.
    pub fn panes(&self) -> Option<Arc<PaneTools>> {
        self.state().panes.clone()
    }

    /// [`WorkToolHandler::finish_turn`] on this registry's handler.
    pub async fn finish_turn(&self, scope: &ConversationScope, turn: u64) {
        let handler = self.state().handler.clone();
        if let Some(handler) = handler {
            handler.finish_turn(scope, turn).await;
        }
    }

    pub fn begin_turn(&self, scope: &ConversationScope, turn: u64, grants: Grants) {
        self.state().live.insert(scope.key(), Live { turn, grants });
    }

    pub fn end_turn(&self, turn: u64) {
        self.state().live.retain(|_, live| live.turn != turn);
    }

    /// Serves the value under [`ENVELOPE_KEY`].
    pub async fn dispatch(&self, call: &Value) -> Result<Answer, RequestFailure> {
        let credential = call["credential"].as_str().unwrap_or_default();
        let (binding, live, handler, panes) = {
            let state = self.state();
            let binding = state.bound.get(&digest(credential)).cloned();
            let live = binding
                .as_ref()
                .and_then(|binding| state.live.get(&binding.scope.key()).cloned());
            let (binding, live) = match (binding, live) {
                (Some(binding), Some(live)) => (binding, live),
                // An agent lists its tools once, when it starts and no turn runs yet: a valid
                // credential is told every tool, and each call is still checked against the
                // turn that makes it.
                (Some(_), None) if call["tool"].is_null() => {
                    let tools: Vec<Value> = TOOLS.iter().map(CoreTool::declaration).collect();
                    return Ok(Answer {
                        value: json!({ "tools": tools }),
                        mutated: false,
                    });
                }
                _ => {
                    return Err(RequestFailure::new(
                        "UNAUTHORIZED",
                        "the credential is unknown or its conversation has no running turn",
                    ))
                }
            };
            (binding, live, state.handler.clone(), state.panes.clone())
        };
        let grants = match live.grants {
            Grants::Requester => {
                let panes = panes.ok_or_else(|| {
                    RequestFailure::new(
                        "SUPERVISOR_UNAVAILABLE",
                        "the pane session tools are not installed",
                    )
                })?;
                panes
                    .authorize(&binding.scope, live.turn)
                    .await
                    .map_err(refused)?
            }
            grants => grants,
        };
        let Some(name) = call["tool"].as_str() else {
            let tools: Vec<Value> = TOOLS
                .iter()
                .filter(|tool| grants.allows(tool.name))
                .map(CoreTool::declaration)
                .collect();
            return Ok(Answer {
                value: json!({ "tools": tools }),
                mutated: false,
            });
        };
        let tool = TOOLS
            .iter()
            .find(|tool| tool.name == name && grants.allows(name))
            .ok_or_else(|| {
                RequestFailure::new(
                    "FORBIDDEN",
                    "this turn was not granted that tool; the owner does that in the Ferryx app or his direct message",
                )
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
    use super::*;

    /// The tool server of a pane for someone else inherits nothing from the hub: its launch entry
    /// names the daemon's runtime directory itself (sps-iv4 smoke check 1).
    #[test]
    fn the_tool_server_entry_names_the_hubs_daemon_runtime_dir() {
        let tools = file_tools(Path::new("/tmp/credential"));
        let Some(server) = tools.mcp.first() else {
            return; // no executable path in this test process: no MCP server is offered
        };
        let runtime = ferryx_foundation::runtime_paths::get_runtime_dir();
        assert!(
            server
                .env
                .iter()
                .any(|(name, value)| name == "FERRYX_RUNTIME_DIR"
                    && *value == runtime.to_string_lossy()),
            "{:?}",
            server.env.iter().map(|(name, _)| name).collect::<Vec<_>>()
        );
    }
}
