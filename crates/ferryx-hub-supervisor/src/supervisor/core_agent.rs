//! The resident supervisor conversation on any configured harness, over [`AgentHost`](super::orchestration::AgentHost).
//!
//! Which harness is the core is a hub setting ([`CoreSettings`]). One thread is kept per
//! conversation scope while the harness can resume; otherwise every turn starts a thread that is
//! handed the hub's task records and the recent exchange, which the hub keeps. A core that cannot
//! run is reported with its reason; only the owner's configured fallback takes its place.
pub use super::owner_text::question_text;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::mpsc;

use super::core_tools::{self, Grants, IssuedTools};
use super::fap_host::{
    load_bins, save_bins, CoreHost, FapHost, FapHostConfig, ListedModel, McpServer, BUNDLED_BIN,
    MCP_UNSUPPORTED,
};
use super::orchestration::{AgentAccounts, AgentHost, RunEnd, RunEvent, RunRequest};
use super::panel_contract::WorkSource;
use super::project_record::{named_projects, project_picture};
use super::session_tools::FleetSource;
use super::work_list::SqliteWorkList;
use super::SupervisorRuntime;
use crate::archive::write_private_file;
use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::supervisor::instructions::{PLAN_INSTRUCTIONS, SUPERVISOR_INSTRUCTIONS};
use crate::supervisor::scope::ConversationScope;
use crate::usage::ModelCall;

/// The `hub_meta` key of [`CoreSettings`].
pub const CORE_SETTINGS_KEY: &str = "supervisor_core";
/// Prefix of the `hub_meta` key holding one scope's thread and recent exchange.
const SCOPE_KEY_PREFIX: &str = "supervisor_core_scope:";
const HISTORY_TURNS: usize = 6;
const HISTORY_CHARS: usize = 4_000;
const TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long a harness's model list is reused.
const CATALOG_KEPT: Duration = Duration::from_secs(5 * 60);
const CATALOGS_AT_ONCE: usize = 4;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
pub const CORE_STOPPED: &str = "CORE_STOPPED";
/// What a harness says when it has no default model and none was named.
const HARNESS_NEEDS_MODEL: &str = "model_required";
const RESTARTED: &str = "The hub restarted while you were handling this message. Do not repeat \
     anything you already did for it; finish it and answer.";
const ROLE: &str = "You are the owner's supervisor. You answer the owner, and you get work done by \
     registering it with the hub's orchestration tools; the hub's records are the truth about tasks.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreChoice {
    /// A registered harness id.
    pub harness: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreSettings {
    pub core: CoreChoice,
    /// Used only while `core` cannot run.
    #[serde(default)]
    pub fallback: Option<CoreChoice>,
}

/// The owner's core setting; `None` until one is chosen.
pub async fn load_settings(pool: &SqlitePool) -> Result<Option<CoreSettings>> {
    read_meta(pool, CORE_SETTINGS_KEY).await
}

pub async fn save_settings(pool: &SqlitePool, settings: &CoreSettings) -> Result<()> {
    write_meta(pool, CORE_SETTINGS_KEY, settings).await
}

pub(super) async fn read_meta<T: serde::de::DeserializeOwned>(
    pool: &SqlitePool,
    key: &str,
) -> Result<Option<T>> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    stored
        .map(|text| {
            serde_json::from_str(&text).map_err(|error| {
                HubError::message(format!("hub_meta {key} is unreadable: {error}"))
            })
        })
        .transpose()
}

pub async fn write_meta<T: Serialize>(pool: &SqlitePool, key: &str, value: &T) -> Result<()> {
    let text = serde_json::to_string(value)
        .map_err(|error| HubError::message(format!("hub_meta {key}: {error}")))?;
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(text)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScopeState {
    /// The harness `thread` belongs to; only kept for a harness that resumes.
    harness: String,
    thread: Option<String>,
    /// Whether `thread` was created with the tools' MCP server, else with the CLI form.
    #[serde(default)]
    mcp: bool,
    /// The work folder `thread` was created in.
    #[serde(default)]
    cwd: String,
    /// The permission mode `thread` was created with.
    #[serde(default)]
    permission: Option<String>,
    /// Owner message and reply, oldest first.
    history: Vec<(String, String)>,
    /// The turn that is running, so a restart finds it.
    #[serde(default)]
    running: Option<Running>,
    /// The last answered message id and its reply.
    #[serde(default)]
    answered: Option<(String, TurnReply)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Running {
    request_id: Option<String>,
    harness: String,
    thread: String,
    mcp: bool,
    resume: bool,
    cwd: String,
    #[serde(default)]
    permission: Option<String>,
}

/// Whether the configured core can take a turn, and why not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreStatus {
    pub harness: Option<String>,
    pub available: bool,
    pub reason: Option<String>,
    pub fallback: Option<String>,
}

/// The error code of a turn that ran past its deadline; never a cancellation.
pub const TURN_TIMED_OUT: &str = "CORE_TURN_TIMEOUT";
/// The error code of a turn refused because no model can be chosen for the core.
pub const MODEL_REQUIRED: &str = "CORE_MODEL_REQUIRED";

/// One owner turn as the conversation's caller describes it.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// The id of the owner's message. A turn repeated for the same id after a restart continues
    /// the interrupted one, or returns the reply it already produced.
    pub request_id: Option<String>,
    pub message: String,
    pub image_paths: Vec<String>,
    /// Runs this turn on another harness than the configured core, with the same tools and memory.
    pub harness: Option<String>,
    /// Used instead of the configured core model.
    pub model: Option<String>,
    /// The work folder; the hub data folder when absent.
    pub cwd: Option<String>,
    /// The permission mode of the thread, one the harness offers; its default when absent.
    pub permission: Option<String>,
    /// Reasoning effort, one the harness takes; unchanged when absent.
    pub effort: Option<String>,
    /// Whether the agent may ask the vault to use a secret; not for a turn someone else started.
    pub vault_access: bool,
    /// How long the turn may run.
    pub deadline: Duration,
    /// Receives the run's text, tool and question events as they happen.
    pub events: Option<mpsc::Sender<RunEvent>>,
}

impl TurnRequest {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            request_id: None,
            message: message.into(),
            image_paths: Vec::new(),
            harness: None,
            model: None,
            cwd: None,
            permission: None,
            effort: None,
            vault_access: true,
            deadline: TURN_TIMEOUT,
            events: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnReply {
    pub text: String,
    /// What the hub adds about the turn: that another core answered. Never the reply's own words.
    #[serde(default)]
    pub note: Option<String>,
    /// The harness's question when the turn ended on one; `text` is its readable form. The
    /// owner's next turn continues the same thread with the answer.
    pub question: Option<Value>,
}

impl TurnReply {
    /// What the owner reads: the text, then the note. A reply that says nothing stays silent.
    pub fn shown(&self) -> String {
        match &self.note {
            Some(note)
                if !self.text.trim().is_empty()
                    && !crate::chat::reply::is_explicit_silence(&self.text) =>
            {
                format!("{}\n\n{note}", self.text)
            }
            _ => self.text.clone(),
        }
    }
}

/// What callers need from a supervisor conversation, whatever harness it runs on.
#[async_trait]
pub trait SupervisorCore: Send + Sync {
    /// One owner turn in `scope`; `token` is the live turn the orchestration tools act in.
    async fn turn(
        &self,
        scope: &ConversationScope,
        token: u64,
        request: TurnRequest,
    ) -> Result<TurnReply>;
    /// One judgment in a fresh thread, with no history and no tools, within `deadline`.
    async fn decide(&self, prompt: &str, deadline: Duration) -> Result<String>;
    async fn stop(&self, scope: &ConversationScope) -> Result<()>;
    /// The models the configured core harness reports.
    async fn models(&self) -> Result<Vec<String>>;
    /// Whether the core can take a turn, and why not.
    async fn readiness(&self) -> Result<CoreStatus>;
}

/// A turn that did not produce a reply; `acted` when the agent had already used a tool, so
/// running it again elsewhere could repeat the effect.
struct Failure {
    code: &'static str,
    reason: String,
    acted: bool,
    /// The run met a used-up quota or an offer to spend.
    limited: bool,
}

impl Failure {
    fn before(reason: impl std::fmt::Display) -> Self {
        Self {
            code: CORE_STOPPED,
            reason: reason.to_string(),
            acted: false,
            limited: false,
        }
    }

    fn timed_out(acted: bool) -> Self {
        Self {
            code: TURN_TIMED_OUT,
            reason: "the turn ran past its deadline and was stopped".to_owned(),
            acted,
            limited: false,
        }
    }
}

struct Reply {
    text: String,
    thread: String,
    /// The harness's question, when the turn ended on one.
    question: Option<Value>,
}

/// What one attempt of a turn runs with.
struct Attempt<'a> {
    scope: &'a ConversationScope,
    token: u64,
    request: &'a TurnRequest,
    cwd: &'a str,
    deadline: tokio::time::Instant,
    /// What the hub puts in front of the owner's message ([`AgentCore::owner_context`]).
    context: &'a str,
}

/// One core call, recorded once in `supervisor_model_calls` however it ends: a call dropped
/// before it ended was cancelled.
pub struct CallLog {
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
    call: Option<ModelCall>,
    /// The harness the call runs on.
    harness: String,
    started: tokio::time::Instant,
    /// The run was told to stop.
    stopped: bool,
}

impl CallLog {
    pub fn ran_on(&mut self, choice: &CoreChoice) {
        self.harness.clone_from(&choice.harness);
        if let Some(call) = self.call.as_mut() {
            call.provider = Some(choice.harness.clone());
            call.model.clone_from(&choice.model);
        }
    }

    /// A harness reports a run's usage so far, so the largest report is its usage.
    pub fn used(&mut self, tokens: u64) {
        if let Some(call) = self.call.as_mut() {
            call.usage.total = call.usage.total.max(Some(tokens));
        }
    }

    fn outcome(&self, failed: Option<&Failure>) -> &'static str {
        match failed {
            None => "ok",
            Some(_) if self.stopped => "cancelled",
            Some(failed) if failed.code == TURN_TIMED_OUT => "timeout",
            Some(_) => "failed",
        }
    }

    fn taken(&mut self, outcome: &str) -> Option<ModelCall> {
        let mut call = self.call.take()?;
        call.outcome = outcome.to_owned();
        call.ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(call)
    }

    pub async fn end(mut self, outcome: &str) {
        if let Some(call) = self.taken(outcome) {
            write_call(&self.pool, &self.runtime, &call).await;
        }
    }
}

impl Drop for CallLog {
    fn drop(&mut self) {
        if let Some(call) = self.taken("cancelled") {
            let (pool, runtime) = (self.pool.clone(), self.runtime.clone());
            crate::running_bot::spawn(async move { write_call(&pool, &runtime, &call).await });
        }
    }
}

/// The goal the calling task's model call is made for.
fn current_goal() -> Option<String> {
    crate::usage::current_cause().and_then(|cause| cause.goal_id)
}

async fn write_call(pool: &SqlitePool, runtime: &SupervisorRuntime, call: &ModelCall) {
    if let Err(error) = crate::usage::record_call(pool, runtime.roles(), call).await {
        tracing::warn!(%error, "a core call was not recorded");
    }
}

/// Lets the conversation's tool credential act until the turn ends, however it ends.
struct LiveTurn(u64);

impl LiveTurn {
    fn begin(scope: &ConversationScope, token: u64) -> Self {
        core_tools::begin_turn(scope, token, Grants::All);
        Self(token)
    }
}

impl Drop for LiveTurn {
    fn drop(&mut self) {
        core_tools::end_turn(self.0);
    }
}

pub struct AgentCore {
    pub(super) pool: SqlitePool,
    host: Arc<dyn CoreHost>,
    runtime: Arc<SupervisorRuntime>,
    cwd: String,
    scope_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The thread of each scope's running turn.
    live: Mutex<HashMap<String, String>>,
    /// Where a Project picture reads its live sessions from.
    fleet: OnceLock<Arc<dyn FleetSource>>,
    /// Set once an owner turn has been handed the last restart's recovery summary.
    recovery_given: AtomicBool,
    /// What each harness listed and when: a listing starts a process.
    catalogs: tokio::sync::Mutex<HashMap<String, (tokio::time::Instant, Vec<ListedModel>)>>,
}

impl AgentCore {
    pub fn new(
        pool: SqlitePool,
        host: Arc<dyn CoreHost>,
        runtime: Arc<SupervisorRuntime>,
        cwd: String,
    ) -> Self {
        Self {
            pool,
            host,
            runtime,
            cwd,
            scope_locks: Mutex::default(),
            live: Mutex::default(),
            fleet: OnceLock::new(),
            recovery_given: AtomicBool::new(false),
            catalogs: tokio::sync::Mutex::default(),
        }
    }

    /// The models each of `harnesses` lists. A listing is kept for [`CATALOG_KEPT`]; an empty one
    /// is asked for again, since a harness that could not answer looks the same.
    pub async fn catalogs(&self, harnesses: &[String]) -> HashMap<String, Vec<ListedModel>> {
        let mut kept = self.catalogs.lock().await;
        kept.retain(|_, (read, _)| read.elapsed() < CATALOG_KEPT);
        let missing: Vec<String> = harnesses
            .iter()
            .filter(|harness| !kept.contains_key(*harness))
            .cloned()
            .collect();
        let read: Vec<(String, Vec<ListedModel>)> = futures_util::stream::iter(missing)
            .map(|harness| async move {
                let models = self.host.catalog(&harness).await;
                (harness, models)
            })
            .buffer_unordered(CATALOGS_AT_ONCE)
            .collect()
            .await;
        let now = tokio::time::Instant::now();
        kept.extend(
            read.into_iter()
                .filter(|(_, models)| !models.is_empty())
                .map(|(harness, models)| (harness, (now, models))),
        );
        harnesses
            .iter()
            .filter_map(|harness| Some((harness.clone(), kept.get(harness)?.1.clone())))
            .collect()
    }

    /// Installs the fleet an owner message's Project picture reads its live sessions from.
    /// Without one the picture lists no sessions.
    pub fn set_fleet(&self, fleet: Arc<dyn FleetSource>) {
        if self.fleet.set(fleet).is_err() {
            tracing::warn!("the core's fleet was already installed");
        }
    }

    /// The Project picture of every registered project `message` names; a failed read is
    /// logged and leaves its picture out.
    async fn project_pictures(&self, message: &str) -> Vec<String> {
        let projects = match named_projects(&self.pool, message).await {
            Ok(projects) if !projects.is_empty() => projects,
            Ok(_) => return Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "the projects an owner message names were not read");
                return Vec::new();
            }
        };
        let sessions = match self.fleet.get() {
            Some(fleet) => fleet.list().await.unwrap_or_else(|error| {
                tracing::warn!(%error, "the fleet was not read for a Project picture");
                Vec::new()
            }),
            None => Vec::new(),
        };
        let now = chrono::Utc::now();
        let mut pictures = Vec::with_capacity(projects.len());
        for project in projects {
            match project_picture(&self.pool, &sessions, &project, now).await {
                Ok(Some(picture)) => pictures.push(picture),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "a Project picture was not built"),
            }
        }
        pictures
    }

    /// The summary of the work found open at the last restart, for the one owner turn that
    /// takes it; a turn that fails gives it back.
    async fn take_recovery(&self) -> Option<String> {
        if self.recovery_given.swap(true, Ordering::SeqCst) {
            return None;
        }
        match crate::lanes::reconcile::load_lead_recovery_summary(&self.pool).await {
            Ok(Some(summary)) => Some(summary),
            Ok(None) => {
                self.recovery_given.store(false, Ordering::SeqCst);
                None
            }
            Err(error) => {
                tracing::warn!(%error, "the recovery summary was not loaded");
                self.recovery_given.store(false, Ordering::SeqCst);
                None
            }
        }
    }

    /// The host every agent of this generation runs on.
    pub fn host(&self) -> Arc<dyn CoreHost> {
        self.host.clone()
    }

    /// The folder a run with no work folder of its own starts in.
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn runtime(&self) -> Arc<SupervisorRuntime> {
        self.runtime.clone()
    }

    pub fn call_log(&self, role: &str, prompt: &str) -> CallLog {
        CallLog {
            pool: self.pool.clone(),
            runtime: self.runtime.clone(),
            call: Some(ModelCall::start(
                role,
                prompt,
                crate::usage::current_cause(),
            )),
            harness: String::new(),
            started: tokio::time::Instant::now(),
            stopped: false,
        }
    }

    pub async fn settings(&self) -> Result<CoreSettings> {
        load_settings(&self.pool)
            .await?
            .ok_or_else(|| stopped("no core harness is configured"))
    }

    fn live(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops every turn under way, returning each one that could not be told to stop.
    pub async fn stop_running_turns(&self) -> Vec<String> {
        let threads: Vec<String> = self.live().values().cloned().collect();
        let mut failed = Vec::new();
        for thread in threads {
            if let Err(error) = self.host.stop(&thread).await {
                failed.push(format!("turn {thread}: {error}"));
            }
        }
        failed
    }

    fn live_thread(&self, scope: &ConversationScope) -> Result<String> {
        self.live()
            .get(&scope.key())
            .cloned()
            .ok_or_else(|| HubError::message("no turn is running in this conversation"))
    }

    /// The task records and recent exchange a new thread starts from.
    async fn opening(
        &self,
        state: &ScopeState,
        tools: &IssuedTools,
        mcp: bool,
        message: &str,
    ) -> Result<String> {
        let mut out = format!("{ROLE}\n\n{SUPERVISOR_INSTRUCTIONS}\n{PLAN_INSTRUCTIONS}");
        if mcp {
            let names: Vec<&str> = tools
                .mcp
                .iter()
                .map(|server| server.name.as_str())
                .collect();
            out.push_str(&format!(
                "Orchestration tools: MCP server {}.\n",
                names.join(", ")
            ));
        } else {
            out.push_str(&tools.cli_instructions);
            out.push('\n');
        }
        let now = chrono::Utc::now().timestamp_millis();
        let work = SqliteWorkList::new(self.pool.clone())
            .list(now - DAY_MS)
            .await?;
        if !work.is_empty() {
            out.push_str("\n## Tasks on record\n");
            for item in work {
                out.push_str(&format!(
                    "- {} [{}] {}\n",
                    item.goal_id, item.run_state, item.title
                ));
            }
        }
        if !state.history.is_empty() {
            out.push_str("\n## Recent conversation\n");
            for (owner, reply) in &state.history {
                out.push_str(&format!("Owner: {owner}\nYou: {reply}\n"));
            }
        }
        out.push_str("\n## The owner's message\n");
        out.push_str(message);
        Ok(out)
    }

    fn request(
        &self,
        choice: &CoreChoice,
        cwd: &str,
        thread: Option<String>,
        prompt: String,
        image_paths: Vec<String>,
        env: Vec<(String, String)>,
    ) -> RunRequest {
        RunRequest {
            run_id: uuid::Uuid::new_v4().to_string(),
            harness_id: choice.harness.clone(),
            model: choice.model.clone(),
            cwd: cwd.to_owned(),
            prompt,
            thread,
            image_paths,
            env,
            permission: None,
            effort: None,
            vault_access: false,
        }
    }

    /// Why no turn can run on this machine, whatever the harness.
    fn runnable(&self) -> std::result::Result<(), Failure> {
        match self.host.unsupported() {
            Some(reason) => Err(Failure::before(reason)),
            None => Ok(()),
        }
    }

    /// The model a new thread of `choice` names: the chosen one, else the machine's configured
    /// default for that harness; `None` leaves it to the harness.
    pub(super) async fn chosen(&self, choice: &CoreChoice) -> CoreChoice {
        let model = match &choice.model {
            Some(model) => Some(model.clone()),
            None => self.host.default_model(&choice.harness).await,
        };
        CoreChoice {
            harness: choice.harness.clone(),
            model,
        }
    }

    /// Where the credential of a conversation's kept thread is stored, readable by the owner only.
    fn credential_path(&self, scope_key: &str) -> PathBuf {
        Path::new(&self.cwd)
            .join("secrets")
            .join("core-tools")
            .join(scope_key)
    }

    async fn stored_credential(&self, scope_key: &str) -> Option<String> {
        match tokio::fs::read_to_string(self.credential_path(scope_key)).await {
            Ok(credential) => Some(credential),
            Err(error) => {
                tracing::warn!(%error, "the core thread's tool credential was not read");
                None
            }
        }
    }

    async fn store_credential(&self, scope_key: &str, credential: String) -> Result<()> {
        let path = self.credential_path(scope_key);
        crate::running_bot::spawn_blocking(move || {
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder)?;
            }
            // Written beside and renamed, so an interrupted write never leaves half a secret.
            let staged = path.with_extension(uuid::Uuid::new_v4().to_string());
            write_private_file(&staged, credential.as_bytes())?;
            std::fs::rename(&staged, &path)
        })
        .await
        .map_err(|error| HubError::message(format!("the tool credential: {error}")))??;
        Ok(())
    }

    /// The guard every run passes before it starts, on any harness: `Err(why)` when a stop, a
    /// limit or a fence holds it, else the model its goal's lane is pinned to, if any.
    pub async fn guarded(
        &self,
        harness: &str,
    ) -> Result<std::result::Result<Option<String>, String>> {
        let goal = current_goal();
        let goal = goal.as_deref();
        if let Some(why) = crate::spend_guard::hold(&self.pool, harness, goal).await? {
            return Ok(Err(why));
        }
        // Only a goal has a lane, so only then are the harness's models asked for.
        let listed = match goal {
            Some(_) => self.host.models(harness).await,
            None => Vec::new(),
        };
        crate::spend_guard::model_for(&self.pool, goal, harness, &listed).await
    }

    /// Keeps why no core could do a check, or with `None` that one ran for it.
    async fn note_check(&self, missed: Option<&str>) {
        if let Err(error) = crate::spend_guard::note_check(&self.pool, missed).await {
            tracing::warn!(%error, "whether a check was done was not kept");
        }
    }

    /// Reads a failed run on `harness` for a spend signal. Returns whether it was one.
    pub async fn observe_failed(&self, harness: &str, message: &str) -> bool {
        let goal = current_goal();
        let observed =
            crate::spend_guard::observe_failure(&self.pool, harness, goal.as_deref(), message);
        observed.await.unwrap_or_else(|error| {
            tracing::warn!(%error, "a failed run was not read for a spend signal");
            false
        })
    }

    /// Notes that a run for the current goal succeeded, which ends the quota block of its lane;
    /// `met_limit` when another harness met a limit first.
    pub async fn observe_succeeded(&self, met_limit: bool) {
        let Some(goal) = current_goal() else {
            return;
        };
        let observed = crate::spend_guard::observe_success(&self.pool, &goal, met_limit);
        if let Err(error) = observed.await {
            tracing::warn!(%error, "the quota block of a lane was not lifted");
        }
    }

    /// The harness the core runs on and its program, for what calls an agent outside a turn.
    pub async fn program(&self) -> Option<(String, String)> {
        let settings = match self.settings().await {
            Ok(settings) => settings,
            Err(error) => {
                tracing::debug!(%error, "the core's program was not looked up");
                return None;
            }
        };
        for choice in std::iter::once(settings.core).chain(settings.fallback) {
            if let Some(program) = self.host.program(&choice.harness).await {
                return Some((choice.harness, program));
            }
        }
        None
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// `choice` as it may start: nothing stops, limits or fences it, and it names the model its
    /// goal's lane is pinned to. A call that may not start is not recorded as a model call.
    async fn admit(
        &self,
        choice: &CoreChoice,
        log: &mut CallLog,
    ) -> std::result::Result<CoreChoice, Failure> {
        let pinned = self
            .guarded(&choice.harness)
            .await
            .map_err(Failure::before)?;
        match pinned {
            Ok(model) => Ok(CoreChoice {
                harness: choice.harness.clone(),
                model: model.or_else(|| choice.model.clone()),
            }),
            Err(reason) => {
                log.call = None;
                Err(Failure::before(reason))
            }
        }
    }

    /// One turn on `choice`, continuing the scope's thread where it can.
    async fn attempt(
        &self,
        choice: &CoreChoice,
        turn: &Attempt<'_>,
        state: &mut ScopeState,
        log: &mut CallLog,
    ) -> std::result::Result<Reply, Failure> {
        log.ran_on(choice);
        self.runnable()?;
        let choice = &self.admit(choice, log).await?;
        log.ran_on(choice);
        let scope_key = turn.scope.key();
        let _live = LiveTurn::begin(turn.scope, turn.token);
        // A message cut off by a restart is finished, not started over.
        let restarted = turn.request.request_id.is_some()
            && state
                .running
                .as_ref()
                .is_some_and(|running| running.request_id == turn.request.request_id);
        // Every core gets the same owner memory, whatever it remembers itself.
        let remembered =
            super::owner_memory::conversation_message(&self.pool, &turn.request.message).await;
        let memory = remembered
            .strip_suffix(turn.request.message.as_str())
            .unwrap_or_default();
        let message = format!("{memory}{}{}", turn.context, turn.request.message);
        let message = if restarted {
            format!("{RESTARTED}\n\n{message}")
        } else {
            message
        };
        if state.harness == choice.harness
            && state.cwd == turn.cwd
            && state.permission == turn.request.permission
        {
            if let Some(thread) = state.thread.clone() {
                if let Some(credential) = self.stored_credential(&scope_key).await {
                    core_tools::bind(&credential, turn.scope, &choice.harness);
                    let tools = core_tools::tools(&credential);
                    let (servers, env): (&[McpServer], _) = if state.mcp {
                        (&tools.mcp, Vec::new())
                    } else {
                        (&[], tools.env.clone())
                    };
                    let mut request = self.request(
                        choice,
                        turn.cwd,
                        Some(thread.clone()),
                        message.clone(),
                        turn.request.image_paths.clone(),
                        env,
                    );
                    request.effort.clone_from(&turn.request.effort);
                    request.vault_access = turn.request.vault_access;
                    let run = request.run_id.clone();
                    match self.host.run_with_mcp(request, servers).await {
                        Ok(receiver) => {
                            let running = Running {
                                request_id: turn.request.request_id.clone(),
                                harness: choice.harness.clone(),
                                thread: thread.clone(),
                                mcp: state.mcp,
                                resume: true,
                                cwd: turn.cwd.to_owned(),
                                permission: turn.request.permission.clone(),
                            };
                            return self.follow(turn, state, running, &run, receiver, log).await;
                        }
                        Err(error) => {
                            // The harness lost the thread: a new one is opened from the records.
                            tracing::warn!(%error, thread, "the core thread was not continued");
                        }
                    }
                }
                state.thread = None;
            }
        }
        let info = self
            .host
            .listing()
            .await
            .map_err(Failure::before)?
            .into_iter()
            .find(|info| info.id == choice.harness)
            .ok_or_else(|| Failure::before("the harness is not registered"))?;
        if !info.available {
            return Err(Failure::before(
                info.unavailable_reason
                    .unwrap_or_else(|| "the harness is unavailable".to_owned()),
            ));
        }
        let credential = core_tools::new_credential();
        core_tools::bind(&credential, turn.scope, &choice.harness);
        let tools = core_tools::tools(&credential);
        let mut mcp = info.mcp && !tools.mcp.is_empty();
        let mut choice = self.chosen(choice).await;
        log.ran_on(&choice);
        let (run, receiver) = loop {
            let prompt = self
                .opening(state, &tools, mcp, &message)
                .await
                .map_err(Failure::before)?;
            let (servers, env): (&[McpServer], _) = if mcp {
                (&tools.mcp, Vec::new())
            } else {
                (&[], tools.env.clone())
            };
            let mut request = self.request(
                &choice,
                turn.cwd,
                None,
                prompt,
                turn.request.image_paths.clone(),
                env,
            );
            request.permission.clone_from(&turn.request.permission);
            request.effort.clone_from(&turn.request.effort);
            request.vault_access = turn.request.vault_access;
            let run = request.run_id.clone();
            match self.host.run_with_mcp(request, servers).await {
                Ok(receiver) => break (run, receiver),
                // This agent takes no MCP server after all: the same tools as commands.
                Err(error) if mcp && error.code() == Some(MCP_UNSUPPORTED) => mcp = false,
                Err(error)
                    if choice.model.is_none()
                        && error.to_string().contains(HARNESS_NEEDS_MODEL) =>
                {
                    let models = self.host.models(&choice.harness).await;
                    let Some(model) = models.into_iter().next() else {
                        // Setup asks the owner to choose one from this.
                        if let Err(error) = write_meta(
                            &self.pool,
                            super::setup::MODEL_REQUIRED_KEY,
                            &choice.harness,
                        )
                        .await
                        {
                            tracing::warn!(%error, "the missing core model was not recorded");
                        }
                        return Err(Failure {
                            code: MODEL_REQUIRED,
                            reason: format!(
                                "no model is set for the core harness {0}. In the Ferryx app, \
                                 open the supervisor's orchestration settings and choose a model \
                                 for the core {0}.",
                                info.label
                            ),
                            acted: false,
                            limited: false,
                        });
                    };
                    choice.model = Some(model);
                    log.ran_on(&choice);
                }
                Err(error) => return Err(Failure::before(error)),
            }
        };
        let old = state.thread.take();
        let running = Running {
            request_id: turn.request.request_id.clone(),
            harness: info.id.clone(),
            thread: String::new(),
            mcp,
            resume: info.resume,
            cwd: turn.cwd.to_owned(),
            permission: turn.request.permission.clone(),
        };
        // Stored before the run is followed, so a restarted turn can continue this thread.
        let kept = info.resume
            && match self.store_credential(&scope_key, credential).await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(%error, "the core thread cannot be continued");
                    false
                }
            };
        let reply = self.follow(turn, state, running, &run, receiver, log).await;
        if let Some(old) = old {
            self.close(&old).await;
        }
        let reply = reply?;
        state.harness = info.id;
        state.mcp = mcp;
        state.cwd = turn.cwd.to_owned();
        state.permission.clone_from(&turn.request.permission);
        if kept {
            state.thread = Some(reply.thread.clone());
        } else {
            self.close(&reply.thread).await;
        }
        Ok(reply)
    }

    /// Collects a conversation run, keeping the stored record of the running turn.
    async fn follow(
        &self,
        turn: &Attempt<'_>,
        state: &mut ScopeState,
        running: Running,
        run_id: &str,
        receiver: mpsc::Receiver<RunEvent>,
        log: &mut CallLog,
    ) -> std::result::Result<Reply, Failure> {
        let scope_key = turn.scope.key();
        state.running = Some(running);
        let events = turn.request.events.as_ref();
        self.collect(
            &scope_key,
            run_id,
            receiver,
            turn.deadline,
            events,
            Some(state),
            log,
        )
        .await
    }

    async fn close(&self, thread: &str) {
        if let Err(error) = self.host.close(thread).await {
            tracing::warn!(%error, thread, "a finished core thread was not closed");
        }
    }

    async fn save_state(&self, scope_key: &str, state: &ScopeState) -> Result<()> {
        write_meta(&self.pool, &format!("{SCOPE_KEY_PREFIX}{scope_key}"), state).await
    }

    async fn collect(
        &self,
        scope_key: &str,
        run_id: &str,
        mut receiver: mpsc::Receiver<RunEvent>,
        deadline: tokio::time::Instant,
        events: Option<&mpsc::Sender<RunEvent>>,
        mut state: Option<&mut ScopeState>,
        log: &mut CallLog,
    ) -> std::result::Result<Reply, Failure> {
        let mut thread = String::new();
        let mut acted = false;
        let mut question = None;
        let outcome = loop {
            let event = match tokio::time::timeout_at(deadline, receiver.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => break Err(Failure::before("the run ended without a result")),
                Err(_) => {
                    self.interrupt(&thread).await;
                    break Err(Failure::timed_out(acted));
                }
            };
            if let Some(events) = events {
                if events.send(event.clone()).await.is_err() {
                    tracing::debug!("the turn's watcher is gone; the turn goes on");
                }
            }
            match event {
                RunEvent::Started { thread: id } => {
                    self.live().insert(scope_key.to_owned(), id.clone());
                    // A chat turn registers itself, so `/omo-steer` reaches this thread.
                    if let Some(session) = crate::chat::turns::current_key() {
                        crate::chat::turns::started(&session, &id, true);
                    }
                    thread = id;
                    if let Some(state) = state.as_deref_mut() {
                        if let Some(running) = state.running.as_mut() {
                            running.thread.clone_from(&thread);
                        }
                        if let Err(error) = self.save_state(scope_key, state).await {
                            tracing::warn!(%error, "the running core turn was not recorded");
                        }
                    }
                }
                RunEvent::Tool { .. } => acted = true,
                RunEvent::NeedsAnswer { request_id, prompt } => {
                    // The turn is ended here; the thread keeps the question for the answer.
                    self.interrupt(&thread).await;
                    let offered = crate::spend_guard::observe_question(
                        &self.pool,
                        &log.harness,
                        &request_id,
                        &prompt,
                    );
                    match offered.await {
                        Ok(None) => {}
                        // A spend offer is never put to the owner.
                        Ok(Some(refusal)) => {
                            acted = true;
                            break Err(Failure {
                                limited: true,
                                ..Failure::before(refusal.message())
                            });
                        }
                        Err(error) => break Err(Failure::before(error)),
                    }
                    let text = question_text(&prompt);
                    question = Some(prompt);
                    break Ok(text);
                }
                RunEvent::Ended(RunEnd::Succeeded { response }) => break Ok(response),
                RunEvent::Ended(RunEnd::Failed { code, message }) => {
                    break Err(Failure {
                        limited: self.observe_failed(&log.harness, &message).await,
                        ..Failure::before(format!("{code}: {message}"))
                    });
                }
                RunEvent::Ended(RunEnd::Stopped) => {
                    acted = true;
                    log.stopped = true;
                    break Err(Failure::before("the turn was stopped"));
                }
                RunEvent::Usage { tokens } => {
                    log.used(tokens);
                    if let Err(error) =
                        super::usage_limits::record_usage(&self.pool, run_id, tokens).await
                    {
                        tracing::warn!(%error, "the core turn's usage was not recorded");
                    }
                }
                RunEvent::Text(_) => {}
            }
        };
        self.live().remove(scope_key);
        match outcome {
            Ok(text) => Ok(Reply {
                text,
                thread,
                question,
            }),
            Err(failed) => Err(Failure { acted, ..failed }),
        }
    }

    async fn interrupt(&self, thread: &str) {
        if let Err(error) = self.host.stop(thread).await {
            tracing::warn!(%error, thread, "a core turn was not stopped");
        }
    }

    /// Stops the turn a restart left running and keeps its thread to continue.
    async fn take_over(&self, state: &mut ScopeState) {
        let Some(running) = state.running.clone() else {
            return;
        };
        if running.thread.is_empty() {
            return;
        }
        self.interrupt(&running.thread).await;
        if running.resume {
            state.thread = Some(running.thread);
            state.harness = running.harness;
            state.mcp = running.mcp;
            state.cwd = running.cwd;
            state.permission = running.permission;
        }
    }
}

fn stopped(reason: impl std::fmt::Display) -> HubError {
    HubError::Agent {
        code: CORE_STOPPED,
        message: format!("the supervisor core cannot run: {reason}"),
    }
}

fn clipped(text: &str) -> String {
    text.chars().take(HISTORY_CHARS).collect()
}

impl AgentCore {
    async fn run_turn(
        &self,
        scope: &ConversationScope,
        token: u64,
        request: TurnRequest,
    ) -> Result<TurnReply> {
        let settings = self.settings().await?;
        let scope_key = scope.key();
        let lock = self
            .scope_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(scope_key.clone())
            .or_default()
            .clone();
        let _turn = lock.lock().await;
        let meta_key = format!("{SCOPE_KEY_PREFIX}{scope_key}");
        let mut state: ScopeState = read_meta(&self.pool, &meta_key).await?.unwrap_or_default();
        if let (Some(id), Some((answered, reply))) = (&request.request_id, &state.answered) {
            if id == answered {
                return Ok(reply.clone());
            }
        }
        // A thread still recorded as running was cut off: nothing else holds this scope's lock.
        self.take_over(&mut state).await;
        let cwd = request.cwd.clone().unwrap_or_else(|| self.cwd.clone());
        let deadline = tokio::time::Instant::now() + request.deadline;
        // Text the hub wrote itself carries neither.
        let mut context = String::new();
        let mut recovery = false;
        if super::assistant::is_owner_scope(scope) {
            if let Some(summary) = self.take_recovery().await {
                recovery = true;
                context = format!("{}\n\n", summary.trim_end());
            }
            for picture in self.project_pictures(&request.message).await {
                context.push_str(&picture);
                context.push_str("\n\n");
            }
        }
        let attempt = Attempt {
            scope,
            token,
            request: &request,
            cwd: &cwd,
            deadline,
            context: &context,
        };
        // The named model, then the harness's default, then the owner's fallback core.
        let harness = request
            .harness
            .clone()
            .unwrap_or_else(|| settings.core.harness.clone());
        // The configured model belongs to the configured harness only.
        let configured = settings
            .core
            .model
            .clone()
            .filter(|_| harness == settings.core.harness);
        let mut choices = vec![CoreChoice {
            harness: harness.clone(),
            model: request.model.clone().or(configured),
        }];
        if choices[0].model.is_some() {
            choices.push(CoreChoice {
                harness,
                model: None,
            });
        }
        choices.extend(settings.fallback.clone());
        let mut failures: Vec<(CoreChoice, Failure)> = Vec::new();
        let mut answer = None;
        for choice in choices {
            let mut log = self.call_log("conversation", &request.message);
            let attempted = self.attempt(&choice, &attempt, &mut state, &mut log).await;
            let outcome = log.outcome(attempted.as_ref().err());
            log.end(outcome).await;
            match attempted {
                Ok(reply) => {
                    answer = Some((choice, reply));
                    break;
                }
                Err(failed) => {
                    let last = failed.acted || failed.code == TURN_TIMED_OUT;
                    tracing::warn!(
                        core = choice.harness,
                        reason = failed.reason,
                        "a core turn failed"
                    );
                    failures.push((choice, failed));
                    if last {
                        break;
                    }
                }
            }
        }
        state.running = None;
        let described = |(choice, failed): &(CoreChoice, Failure)| match &choice.model {
            Some(model) => format!("{} ({model}): {}", choice.harness, failed.reason),
            None => format!("{}: {}", choice.harness, failed.reason),
        };
        let Some((choice, reply)) = answer else {
            if recovery {
                self.recovery_given.store(false, Ordering::SeqCst);
            }
            self.save_state(&scope_key, &state).await?;
            // A missing model or a deadline is what the owner can act on.
            let code = failures
                .iter()
                .map(|(_, failed)| failed.code)
                .find(|code| *code != CORE_STOPPED)
                .unwrap_or(CORE_STOPPED);
            let reasons: Vec<String> = failures.iter().map(described).collect();
            return Err(HubError::Agent {
                code,
                message: format!("the supervisor core cannot run: {}", reasons.join("; ")),
            });
        };
        let met_limit = failures.iter().any(|(_, failed)| failed.limited);
        self.observe_succeeded(met_limit).await;
        let note = failures.first().map(|first| {
            format!(
                "Core {} did not answer; {}{} answered.",
                described(first),
                choice.harness,
                choice
                    .model
                    .as_deref()
                    .map(|model| format!(" ({model})"))
                    .unwrap_or_default(),
            )
        });
        let reply = TurnReply {
            text: reply.text,
            note,
            question: reply.question,
        };
        state
            .history
            .push((clipped(&request.message), clipped(&reply.text)));
        let excess = state.history.len().saturating_sub(HISTORY_TURNS);
        state.history.drain(..excess);
        // The question a tool of the turn asked is taken back when the turn is cut off before its
        // reply is out, so a repeat has to ask it again instead of getting this reply.
        let asked = self.runtime.turns().asked(token);
        let saved = request.request_id.clone().filter(|_| !asked);
        state.answered = saved.map(|id| (id, reply.clone()));
        self.save_state(&scope_key, &state).await?;
        Ok(reply)
    }
}

#[async_trait]
impl SupervisorCore for AgentCore {
    async fn turn(
        &self,
        scope: &ConversationScope,
        token: u64,
        request: TurnRequest,
    ) -> Result<TurnReply> {
        let streamed = request.events.is_some();
        let reply = self.run_turn(scope, token, request).await;
        // A failed streamed turn never runs again, so nothing of it is finished.
        if reply.is_ok() || !streamed {
            core_tools::finish_turn(scope, token).await;
        }
        reply
    }

    async fn decide(&self, prompt: &str, deadline: Duration) -> Result<String> {
        let settings = self.settings().await?;
        let deadline = tokio::time::Instant::now() + deadline;
        let mut reasons = Vec::new();
        let mut refused = false;
        let mut code = CORE_STOPPED;
        for choice in std::iter::once(&settings.core).chain(settings.fallback.as_ref()) {
            let key = format!("decide:{}", uuid::Uuid::new_v4());
            let role = crate::usage::current_role().unwrap_or("decision");
            let mut log = self.call_log(role, prompt);
            log.ran_on(choice);
            let admitted = match self.runnable() {
                Ok(()) => self.admit(choice, &mut log).await,
                Err(failed) => Err(failed),
            };
            let outcome = match admitted {
                Ok(admitted) => {
                    let choice = self.chosen(&admitted).await;
                    log.ran_on(&choice);
                    let mut request = self.request(
                        &choice,
                        &self.cwd,
                        None,
                        prompt.to_owned(),
                        Vec::new(),
                        Vec::new(),
                    );
                    // A judge only writes text. A harness without this mode refuses the run.
                    request.permission = Some("read-only".to_owned());
                    let id = request.run_id.clone();
                    match self.host.run_with_mcp(request, &[]).await {
                        Ok(receiver) => {
                            self.collect(&key, &id, receiver, deadline, None, None, &mut log)
                                .await
                        }
                        Err(error) => {
                            let failed = Failure::before(error);
                            Err(Failure {
                                limited: self.observe_failed(&log.harness, &failed.reason).await,
                                ..failed
                            })
                        }
                    }
                }
                Err(failed) => {
                    refused = true;
                    Err(failed)
                }
            };
            // A question in place of a judgment is a failed call.
            let ended = match &outcome {
                Ok(reply) if reply.question.is_some() => "failed",
                outcome => log.outcome(outcome.as_ref().err()),
            };
            log.end(ended).await;
            match outcome {
                Ok(reply) => {
                    self.close(&reply.thread).await;
                    if reply.question.is_none() {
                        self.note_check(None).await;
                        self.observe_succeeded(refused).await;
                        return Ok(reply.text);
                    }
                    reasons.push(format!(
                        "{}: asked a question instead of judging",
                        choice.harness
                    ));
                }
                Err(failed) => {
                    // A limit its own run met leaves the check undone like one met before it.
                    refused |= failed.limited;
                    reasons.push(format!("{}: {}", choice.harness, failed.reason));
                    if failed.code == TURN_TIMED_OUT {
                        code = TURN_TIMED_OUT;
                        break;
                    }
                }
            }
        }
        let why = reasons.join("; ");
        // A judgment has no reply to carry the reason to the owner.
        self.note_check(refused.then_some(why.as_str())).await;
        Err(HubError::Agent {
            code,
            message: format!("the supervisor core cannot run: {why}"),
        })
    }

    async fn stop(&self, scope: &ConversationScope) -> Result<()> {
        let thread = self.live_thread(scope)?;
        self.host.stop(&thread).await?;
        // The caller may drop the stopped turn, which then never takes itself off.
        let key = scope.key();
        let mut live = self.live();
        if live.get(&key) == Some(&thread) {
            live.remove(&key);
        }
        Ok(())
    }

    async fn models(&self) -> Result<Vec<String>> {
        let settings = self.settings().await?;
        Ok(self.host.models(&settings.core.harness).await)
    }

    async fn readiness(&self) -> Result<CoreStatus> {
        let Some(settings) = load_settings(&self.pool).await? else {
            return Ok(CoreStatus {
                harness: None,
                available: false,
                reason: Some("no core harness is configured".to_owned()),
                fallback: None,
            });
        };
        let (available, reason) = match self.host.unsupported() {
            Some(reason) => (false, Some(reason)),
            None => {
                let info = self
                    .host
                    .listing()
                    .await?
                    .into_iter()
                    .find(|info| info.id == settings.core.harness);
                match info {
                    Some(info) => (info.available, info.unavailable_reason),
                    None => (false, Some("the harness is not registered".to_owned())),
                }
            }
        };
        Ok(CoreStatus {
            harness: Some(settings.core.harness),
            available,
            reason,
            fallback: settings.fallback.map(|choice| choice.harness),
        })
    }
}

static CORE: BotSlot<Arc<AgentCore>> = BotSlot::new();

/// Makes `core` this bot's supervisor conversation.
pub fn install(core: Arc<AgentCore>) {
    CORE.set(core);
}

pub fn installed() -> Option<Arc<AgentCore>> {
    CORE.get()
}

/// The core of this machine's scheduled agent jobs. It has no conversation, and it runs on a
/// standby too: each machine runs the jobs pinned to it, whoever holds the supervisor.
static JOB_CORE: BotSlot<Arc<AgentCore>> = BotSlot::new();

/// The core a scheduled job's turn runs on: the hub's own, else this machine's job core.
pub fn for_jobs() -> Option<Arc<AgentCore>> {
    installed().or_else(|| JOB_CORE.get())
}

/// Makes `core` the one this machine's scheduled jobs run on.
pub fn install_for_jobs(core: Arc<AgentCore>) {
    JOB_CORE.set(core);
}

/// Removes the job core, when the scheduler it served ends.
pub fn clear_for_jobs() {
    JOB_CORE.clear();
}

/// [`SupervisorCore::readiness`] of this bot's core for the screens that show it: a core that
/// has not started, or cannot be asked, is unavailable with that reason.
pub async fn status() -> CoreStatus {
    let reason = match installed() {
        Some(core) => match core.readiness().await {
            Ok(status) => return status,
            Err(error) => error.to_string(),
        },
        None => "the supervisor core has not started on this computer".to_owned(),
    };
    CoreStatus {
        reason: Some(reason),
        ..CoreStatus::default()
    }
}

/// What an installation without a core setting is given.
const DEFAULT_CORE: &str = include_str!("default_core.json");

#[derive(Deserialize)]
struct DefaultCore {
    settings: CoreSettings,
    bins: BTreeMap<String, String>,
}

fn shipped() -> Result<DefaultCore> {
    serde_json::from_str(DEFAULT_CORE)
        .map_err(|error| HubError::message(format!("the shipped core setting: {error}")))
}

/// The owner's own program per harness; the ones that come with the app are not his.
pub async fn owner_bins(pool: &SqlitePool) -> Result<BTreeMap<String, String>> {
    let mut bins = load_bins(pool).await?;
    bins.retain(|_, bin| bin != BUNDLED_BIN);
    Ok(bins)
}

/// Sets the owner's program for `harness`; `None` goes back to the one that comes with the app,
/// or to the one its driver finds.
pub async fn set_owner_bin(
    pool: &SqlitePool,
    harness: &str,
    program: Option<String>,
) -> Result<()> {
    let mut bins = load_bins(pool).await?;
    match program.or(shipped()?.bins.remove(harness)) {
        Some(program) => bins.insert(harness.to_owned(), program),
        None => bins.remove(harness),
    };
    save_bins(pool, &bins).await
}

/// Writes the shipped core setting where the owner has none; a binary he registered stays.
async fn write_default(pool: &SqlitePool) -> Result<()> {
    if load_settings(pool).await?.is_some() {
        return Ok(());
    }
    let default = shipped()?;
    let mut bins = load_bins(pool).await?;
    for (harness, bin) in default.bins {
        bins.entry(harness).or_insert(bin);
    }
    save_bins(pool, &bins).await?;
    // Last, so an interrupted write is done again at the next start.
    save_settings(pool, &default.settings).await
}

/// Starts one hub generation's harness host and core conversation in `data_dir`, and returns the
/// host for everything else that runs agents.
pub async fn start(
    pool: &SqlitePool,
    data_dir: &Path,
    runtime: Arc<SupervisorRuntime>,
    accounts: Option<Arc<dyn AgentAccounts>>,
) -> Result<Arc<dyn AgentHost>> {
    let (core, host) = build(pool, data_dir, runtime, accounts).await?;
    install(core);
    Ok(host)
}

/// Starts the job core ([`for_jobs`]) in `data_dir`.
pub async fn start_for_jobs(
    pool: &SqlitePool,
    data_dir: &Path,
    accounts: Option<Arc<dyn AgentAccounts>>,
) -> Result<()> {
    let (core, _) = build(pool, data_dir, SupervisorRuntime::new(), accounts).await?;
    install_for_jobs(core);
    Ok(())
}

async fn build(
    pool: &SqlitePool,
    data_dir: &Path,
    runtime: Arc<SupervisorRuntime>,
    accounts: Option<Arc<dyn AgentAccounts>>,
) -> Result<(Arc<AgentCore>, Arc<FapHost>)> {
    write_default(pool).await?;
    tokio::fs::create_dir_all(data_dir).await?;
    let config = FapHostConfig::bundled(pool, data_dir).await?;
    let host = Arc::new(FapHost::new(config).with_accounts(accounts));
    let cwd = data_dir.to_string_lossy().into_owned();
    let core = AgentCore::new(pool.clone(), host.clone(), runtime, cwd);
    Ok((Arc::new(core), host))
}

/// Removes the core of the generation whose runtime is `runtime_id` and stops its running turns.
/// A newer generation's core stays.
pub async fn stop(runtime_id: u64) {
    let Some(core) = installed().filter(|core| core.runtime.id() == runtime_id) else {
        return;
    };
    CORE.clear();
    let threads: Vec<String> = core.live().values().cloned().collect();
    for thread in threads {
        core.interrupt(&thread).await;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::orchestration::HarnessInfo;
    use super::*;
    use crate::supervisor::work_call::{WorkToolHandler, WorkToolRejection, WorkToolRequest};

    /// Accepts every tool call: which calls reach it is what the credential decides.
    struct Accept;

    #[async_trait]
    impl WorkToolHandler for Accept {
        async fn handle(
            &self,
            _: WorkToolRequest,
        ) -> std::result::Result<Value, WorkToolRejection> {
            Ok(json!({}))
        }
    }

    fn submit(credential: &str) -> Value {
        json!({"credential": credential, "tool": "supervisor_submit",
            "arguments": {"title": "t", "requirements": ["r"]}})
    }

    /// Harness `down` is unavailable; every other id resumes, submits a task with the credential
    /// it was handed, and answers with its prompt.
    #[derive(Default)]
    struct Echo {
        credentials: Mutex<Vec<String>>,
        requests: Mutex<Vec<RunRequest>>,
        stopped: Mutex<Vec<String>>,
        /// Runs start and never end; their senders are kept here.
        hang: bool,
        open: Mutex<Vec<mpsc::Sender<RunEvent>>>,
        /// A model whose runs fail.
        dead_model: Option<String>,
        /// Refuses a run that names no model.
        needs_model: bool,
        models: Vec<String>,
        configured: Option<String>,
        unsupported: Option<String>,
        asks: bool,
    }

    #[async_trait]
    impl AgentHost for Echo {
        async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
            let info = |id: &str, available: bool| HarnessInfo {
                id: id.to_owned(),
                available,
                unavailable_reason: (!available).then(|| "signed out".to_owned()),
                resume: true,
                mcp: true,
                ..HarnessInfo::default()
            };
            Ok(vec![
                info("down", false),
                info("up", true),
                info("other", true),
            ])
        }
        async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
            let (events, receiver) = mpsc::channel(4);
            let started = RunEvent::Started {
                thread: request.thread.unwrap_or(request.run_id),
            };
            let ended = if request.model.is_some() && request.model == self.dead_model {
                RunEvent::Ended(RunEnd::Failed {
                    code: "dead".into(),
                    message: "no answer".into(),
                })
            } else if self.asks {
                RunEvent::NeedsAnswer {
                    request_id: "q".into(),
                    prompt: json!({"question": "Which?", "options": ["a", "b"]}),
                }
            } else {
                RunEvent::Ended(RunEnd::Succeeded {
                    response: request.prompt,
                })
            };
            events.try_send(started).expect("room");
            if self.hang {
                self.open.lock().expect("lock").push(events);
            } else {
                events.try_send(ended).expect("room");
            }
            Ok(receiver)
        }
        async fn steer(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn answer(&self, _: &str, _: &str, _: Value) -> Result<()> {
            Ok(())
        }
        async fn stop(&self, thread: &str) -> Result<()> {
            self.stopped.lock().expect("lock").push(thread.to_owned());
            Ok(())
        }
        async fn close(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl CoreHost for Echo {
        async fn run_with_mcp(
            &self,
            request: RunRequest,
            servers: &[McpServer],
        ) -> Result<mpsc::Receiver<RunEvent>> {
            self.requests.lock().expect("lock").push(request.clone());
            if self.needs_model && request.model.is_none() {
                return Err(HubError::Agent {
                    code: "HARNESS_HOST_FAILED",
                    message: "thread_create: model_required".into(),
                });
            }
            if let Some(server) = servers.first() {
                let credential = server.env[0].1.clone();
                core_tools::hub()
                    .dispatch(&submit(&credential))
                    .await
                    .expect("a running turn submits work");
                self.credentials.lock().expect("lock").push(credential);
            }
            self.run(request).await
        }
        fn unsupported(&self) -> Option<String> {
            self.unsupported.clone()
        }
        async fn models(&self, _: &str) -> Vec<String> {
            self.models.clone()
        }
        async fn default_model(&self, _: &str) -> Option<String> {
            self.configured.clone()
        }
    }

    struct DataDir(PathBuf);

    impl Drop for DataDir {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                tracing::warn!(%error, "the test data folder was not removed");
            }
        }
    }

    async fn agent(settings: CoreSettings) -> (AgentCore, Arc<Echo>, DataDir) {
        agent_on(settings, Echo::default()).await
    }

    async fn agent_on(settings: CoreSettings, host: Echo) -> (AgentCore, Arc<Echo>, DataDir) {
        static HANDLER: std::sync::Once = std::sync::Once::new();
        HANDLER.call_once(|| core_tools::install(Arc::new(Accept)));
        let data = DataDir(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        std::fs::create_dir_all(&data.0).expect("data folder");
        // A file: aborting a turn can close its connection, which would drop a memory database.
        let pool = crate::storage::connect(&data.0.join("hub.db"))
            .await
            .expect("pool");
        save_settings(&pool, &settings).await.expect("settings");
        let host = Arc::new(host);
        let core = AgentCore::new(
            pool,
            host.clone(),
            SupervisorRuntime::new(),
            data.0.to_string_lossy().into_owned(),
        );
        (core, host, data)
    }

    /// (role, outcome) of every recorded core call, oldest first.
    async fn recorded(core: &AgentCore) -> Vec<(String, String)> {
        sqlx::query_as("SELECT role, outcome FROM supervisor_model_calls ORDER BY id")
            .fetch_all(&core.pool)
            .await
            .expect("calls")
    }

    fn choice(harness: &str) -> CoreChoice {
        CoreChoice {
            harness: harness.to_owned(),
            model: None,
        }
    }

    /// Its own conversation per test: the tool registry is the process's.
    fn scope() -> ConversationScope {
        ConversationScope {
            project_id: None,
            channel_key: uuid::Uuid::new_v4().to_string(),
        }
    }

    fn only(harness: &str) -> CoreSettings {
        CoreSettings {
            core: choice(harness),
            fallback: None,
        }
    }

    fn models_run(host: &Echo) -> Vec<Option<String>> {
        let requests = host.requests.lock().expect("lock");
        requests
            .iter()
            .map(|request| request.model.clone())
            .collect()
    }

    #[tokio::test]
    async fn a_turn_carries_images_model_folder_and_streams_events() {
        let (core, host, _data) = agent(only("up")).await;
        let (events, mut seen) = mpsc::channel(8);
        let request = TurnRequest {
            image_paths: vec!["a.png".into()],
            model: Some("m".into()),
            cwd: Some("work".into()),
            events: Some(events),
            ..TurnRequest::new("look")
        };
        core.turn(&scope(), 1, request).await.expect("turn");
        let sent = host.requests.lock().expect("lock")[0].clone();
        assert_eq!(sent.image_paths, ["a.png"]);
        assert_eq!(sent.model.as_deref(), Some("m"));
        assert_eq!(sent.cwd, "work");
        assert!(matches!(seen.try_recv(), Ok(RunEvent::Started { .. })));
    }

    #[tokio::test]
    async fn a_turn_on_a_picked_harness_keeps_the_tools_and_the_conversation() {
        let settings = CoreSettings {
            core: CoreChoice {
                harness: "up".into(),
                model: Some("up-model".into()),
            },
            fallback: None,
        };
        let (core, host, _data) = agent(settings).await;
        let scope = scope();
        core.turn(&scope, 1, TurnRequest::new("first"))
            .await
            .expect("turn");
        let picked = || TurnRequest {
            harness: Some("other".into()),
            ..TurnRequest::new("second")
        };
        core.turn(&scope, 2, picked()).await.expect("turn");
        core.turn(&scope, 3, picked()).await.expect("turn");
        let sent = host.requests.lock().expect("lock").clone();
        let ran: Vec<&str> = sent.iter().map(|run| run.harness_id.as_str()).collect();
        assert_eq!(ran, ["up", "other", "other"]);
        // The configured model is the configured harness's own.
        assert_eq!(sent[0].model.as_deref(), Some("up-model"));
        assert_eq!(sent[1].model, None);
        // A new thread is handed the exchange so far; the next turn continues it.
        assert!(sent[1].thread.is_none() && sent[1].prompt.contains("Owner: first"));
        assert!(sent[2].thread.is_some());
        assert_eq!(host.credentials.lock().expect("lock").len(), 3);
    }

    #[tokio::test]
    async fn a_picked_harness_that_cannot_run_says_why() {
        let (core, _, _data) = agent(only("up")).await;
        let request = TurnRequest {
            harness: Some("down".into()),
            ..TurnRequest::new("go")
        };
        let refused = core.turn(&scope(), 1, request).await.expect_err("down");
        assert!(refused.to_string().contains("signed out"), "{refused}");
    }

    #[tokio::test]
    async fn a_dropped_turn_is_recorded_as_cancelled_once() {
        let host = Echo {
            hang: true,
            ..Echo::default()
        };
        let (core, _, _data) = agent_on(only("up"), host).await;
        let core = Arc::new(core);
        let (events, mut seen) = mpsc::channel(4);
        let mut request = TurnRequest::new("go");
        request.events = Some(events);
        let turn = {
            let core = core.clone();
            tokio::spawn(async move { core.turn(&scope(), 1, request).await })
        };
        assert!(matches!(seen.recv().await, Some(RunEvent::Started { .. })));
        turn.abort();
        assert!(turn.await.expect_err("aborted").is_cancelled());
        // The record is written by the task the drop spawned.
        let rows = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let rows = recorded(&core).await;
                if !rows.is_empty() {
                    break rows;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the dropped call is recorded");
        assert_eq!(rows, [("conversation".into(), "cancelled".into())]);
    }

    #[tokio::test]
    async fn a_turn_over_the_usage_limit_does_not_start_and_says_so() {
        let (core, host, _data) = agent(only("up")).await;
        crate::supervisor::usage_limits::use_up_today(&core.pool).await;
        let refused = core
            .turn(&scope(), 1, TurnRequest::new("go"))
            .await
            .expect_err("over the limit");
        assert!(refused.to_string().contains("usage limit"), "{refused}");
        assert!(core.decide("judge", Duration::from_secs(5)).await.is_err());
        assert!(host.requests.lock().expect("lock").is_empty());
        assert!(recorded(&core).await.is_empty());
    }

    #[tokio::test]
    async fn a_turn_past_its_deadline_is_a_timeout() {
        let host = Echo {
            hang: true,
            ..Echo::default()
        };
        let (core, host, _data) = agent_on(only("up"), host).await;
        let request = TurnRequest {
            deadline: Duration::ZERO,
            ..TurnRequest::new("slow")
        };
        let error = core.turn(&scope(), 1, request).await.expect_err("timeout");
        assert_eq!(error.code(), Some(TURN_TIMED_OUT));
        assert_eq!(host.stopped.lock().expect("lock").len(), 1);
        assert_eq!(
            recorded(&core).await,
            [("conversation".into(), "timeout".into())]
        );
    }

    #[tokio::test]
    async fn a_dead_model_falls_back_to_the_harness_default() {
        let settings = CoreSettings {
            core: CoreChoice {
                harness: "up".into(),
                model: Some("gone".into()),
            },
            fallback: Some(choice("other")),
        };
        let host = Echo {
            dead_model: Some("gone".into()),
            ..Echo::default()
        };
        let (core, host, _data) = agent_on(settings, host).await;
        core.turn(&scope(), 1, TurnRequest::new("hi"))
            .await
            .expect("answered");
        assert_eq!(models_run(&host), [Some("gone".to_owned()), None]);
        assert_eq!(host.requests.lock().expect("lock")[1].harness_id, "up");
        assert_eq!(
            recorded(&core).await,
            [
                ("conversation".into(), "failed".into()),
                ("conversation".into(), "ok".into())
            ]
        );
    }

    #[tokio::test]
    async fn a_fresh_install_picks_a_model_or_says_what_to_select() {
        for (configured, expected) in [(Some("set"), "set"), (None, "first")] {
            let host = Echo {
                needs_model: true,
                configured: configured.map(str::to_owned),
                models: vec!["first".into()],
                ..Echo::default()
            };
            let (core, host, _data) = agent_on(only("up"), host).await;
            core.turn(&scope(), 1, TurnRequest::new("hi"))
                .await
                .expect("answered");
            let used = models_run(&host).pop().flatten();
            assert_eq!(used.as_deref(), Some(expected));
        }
        let host = Echo {
            needs_model: true,
            ..Echo::default()
        };
        let (core, _, _data) = agent_on(only("up"), host).await;
        let error = core
            .turn(&scope(), 1, TurnRequest::new("hi"))
            .await
            .expect_err("no model");
        assert_eq!(error.code(), Some(MODEL_REQUIRED));
    }

    #[tokio::test]
    async fn a_machine_that_runs_no_core_says_so_without_running() {
        let host = Echo {
            unsupported: Some("unsupported here".into()),
            ..Echo::default()
        };
        let (core, host, _data) = agent_on(only("up"), host).await;
        let status = core.readiness().await.expect("status");
        assert_eq!(status.reason.as_deref(), Some("unsupported here"));
        core.turn(&scope(), 1, TurnRequest::new("hi"))
            .await
            .expect_err("unsupported");
        assert!(host.requests.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn a_restart_continues_the_thread_and_never_answers_twice() {
        let (core, host, _data) = agent(only("up")).await;
        let scope = scope();
        let meta = format!("{SCOPE_KEY_PREFIX}{}", scope.key());
        core.turn(&scope, 1, TurnRequest::new("first"))
            .await
            .expect("turn");
        // What a hub killed during message `m` leaves behind.
        let mut state: ScopeState = read_meta(&core.pool, &meta)
            .await
            .expect("read")
            .expect("state");
        let thread = state.thread.clone().expect("kept");
        state.running = Some(Running {
            request_id: Some("m".into()),
            harness: "up".into(),
            thread: thread.clone(),
            mcp: true,
            resume: true,
            cwd: state.cwd.clone(),
            permission: None,
        });
        write_meta(&core.pool, &meta, &state).await.expect("write");
        let again = || TurnRequest {
            request_id: Some("m".into()),
            ..TurnRequest::new("do it")
        };
        let first = core.turn(&scope, 2, again()).await.expect("turn");
        assert_eq!(*host.stopped.lock().expect("lock"), [thread.clone()]);
        let continued = host.requests.lock().expect("lock")[1].thread.clone();
        assert_eq!(continued, Some(thread));
        let second = core.turn(&scope, 3, again()).await.expect("turn");
        assert_eq!(first, second);
        assert_eq!(host.requests.lock().expect("lock").len(), 2);
    }

    #[tokio::test]
    async fn a_question_ends_the_turn_with_its_options() {
        let host = Echo {
            asks: true,
            ..Echo::default()
        };
        let (core, _, _data) = agent_on(only("up"), host).await;
        let reply = core
            .turn(&scope(), 1, TurnRequest::new("hi"))
            .await
            .expect("turn");
        let prompt = reply.question.expect("question");
        assert_eq!(prompt["options"], json!(["a", "b"]));
    }

    #[tokio::test]
    async fn a_kept_thread_keeps_its_credential_until_the_core_is_swapped() {
        let (core, host, _data) = agent(CoreSettings {
            core: choice("up"),
            fallback: None,
        })
        .await;
        let scope = scope();
        core.turn(&scope, 1, TurnRequest::new("first"))
            .await
            .expect("turn");
        core.turn(&scope, 2, TurnRequest::new("second"))
            .await
            .expect("turn");
        let held = host.credentials.lock().expect("lock").clone();
        assert_eq!(held[0], held[1]);
        let between = core_tools::hub().dispatch(&submit(&held[0])).await;
        assert_eq!(between.expect_err("no turn").code, "UNAUTHORIZED");
        let swapped = CoreSettings {
            core: choice("other"),
            fallback: None,
        };
        save_settings(&core.pool, &swapped).await.expect("swap");
        core.turn(&scope, 3, TurnRequest::new("third"))
            .await
            .expect("turn");
        core_tools::begin_turn(&scope, 4, Grants::All);
        let old = core_tools::hub().dispatch(&submit(&held[0])).await;
        assert_eq!(old.expect_err("revoked").code, "UNAUTHORIZED");
        core_tools::end_turn(4);
    }

    /// A check that the fallback did was completed; the owner is told only of one that no core did,
    /// also after a later one is done: nothing repeats the first.
    #[tokio::test]
    async fn a_check_is_missed_only_when_no_core_answered() {
        let settings = CoreSettings {
            core: choice("other"),
            fallback: Some(choice("up")),
        };
        let (core, _, _data) = agent(settings).await;
        let check = async || {
            let learned = core.decide("learn", Duration::from_secs(5));
            crate::usage::with_role("owner_ingest", learned)
                .await
                .is_ok()
        };
        let missed = async || {
            let events = crate::spend_guard::waiting_notices(&core.pool).await;
            let checks = events.unwrap().into_iter();
            checks
                .filter(|(key, _)| key.starts_with("held-check:"))
                .count()
        };
        for (session, done) in [("harness:other", true), ("harness:up", false)] {
            crate::spend_guard::fence_overage(&core.pool, session, "overage", 1)
                .await
                .unwrap();
            assert_eq!(check().await, done);
            assert_eq!(missed().await, usize::from(!done), "{session}");
        }
        crate::supervisor::owner_commands::resume(&core.pool)
            .await
            .unwrap();
        assert!(check().await);
        assert_eq!(missed().await, 1);
    }

    /// The run that finds the quota used up is as lost as one that is refused after it. A check
    /// whose run fails for another reason is not one a limit held.
    #[tokio::test]
    async fn a_check_whose_own_run_meets_the_limit_is_missed() {
        for (fails, held) in [(true, 0), (false, 1)] {
            let pool = crate::storage::memory().await.unwrap();
            let (core, host, _data) = super::super::fake_core_host::core(&pool).await;
            if fails {
                host.fail_runs();
            }
            let learned = core.decide("OVER_QUOTA", Duration::from_secs(5));
            let answer = crate::usage::with_role("owner_ingest", learned).await;
            assert!(answer.is_err());
            let events = crate::spend_guard::waiting_notices(&pool).await.unwrap();
            let checks: Vec<_> = events
                .iter()
                .filter(|(key, _)| key.starts_with("held-check:"))
                .collect();
            assert_eq!(checks.len(), held, "{events:?}");
            assert!(checks.iter().all(|(_, line)| line.contains("429")));
        }
    }

    #[tokio::test]
    async fn a_stopped_core_is_refused_unless_the_owner_set_a_fallback() {
        let (alone, _, _data) = agent(CoreSettings {
            core: choice("down"),
            fallback: None,
        })
        .await;
        let refused = alone
            .turn(&scope(), 1, TurnRequest::new("hi"))
            .await
            .expect_err("stopped");
        assert_eq!(refused.code(), Some("CORE_STOPPED"));
        let (covered, _, _other) = agent(CoreSettings {
            core: choice("down"),
            fallback: Some(choice("up")),
        })
        .await;
        let answered = covered
            .turn(&scope(), 1, TurnRequest::new("hi"))
            .await
            .expect("fallback answers");
        assert!(answered.note.is_some());
        let silent = TurnReply {
            text: "[SILENT]".to_owned(),
            ..answered
        };
        assert_eq!(silent.shown(), silent.text);
    }
}
