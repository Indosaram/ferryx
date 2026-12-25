//! The resident supervisor conversation on any configured harness, over [`AgentHost`](super::orchestration::AgentHost).
//!
//! Which harness is the core is a hub setting ([`CoreSettings`]). One thread is kept per
//! conversation scope while the harness can resume; otherwise every turn starts a thread that is
//! handed the hub's task records and the recent exchange, which the hub keeps. A core that cannot
//! run is reported with its reason; only the owner's configured fallback takes its place.
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::mpsc;

use super::core_tools::{self, Grants, IssuedTools, TurnGrant};
use super::fap_host::{load_bins, save_bins, CoreHost, FapHost, FapHostConfig, McpServer};
use super::orchestration::{AgentHost, RunEnd, RunEvent, RunRequest};
use super::panel_contract::WorkSource;
use super::work_list::SqliteWorkList;
use super::SupervisorRuntime;
use crate::error::{HubError, Result};
use crate::meta::mhc_profile::ConversationScope;
use crate::running_bot::BotSlot;

/// The `hub_meta` key of [`CoreSettings`].
pub const CORE_SETTINGS_KEY: &str = "supervisor_core";
/// Prefix of the `hub_meta` key holding one scope's thread and recent exchange.
const SCOPE_KEY_PREFIX: &str = "supervisor_core_scope:";
const HISTORY_TURNS: usize = 6;
const HISTORY_CHARS: usize = 4_000;
const TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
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
            serde_json::from_str(&text)
                .map_err(|error| HubError::message(format!("hub_meta {key} is unreadable: {error}")))
        })
        .transpose()
}

pub(super) async fn write_meta<T: Serialize>(pool: &SqlitePool, key: &str, value: &T) -> Result<()> {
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
    /// Owner message and reply, oldest first.
    history: Vec<(String, String)>,
}

/// Whether the configured core can take a turn, and why not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreStatus {
    pub harness: Option<String>,
    pub available: bool,
    pub reason: Option<String>,
    pub fallback: Option<String>,
}

/// What callers need from a supervisor conversation, whatever harness it runs on.
#[async_trait]
pub trait SupervisorCore: Send + Sync {
    /// One owner turn in `scope`; `token` is the live turn the orchestration tools act in. With
    /// `events`, progress and questions are forwarded to it and a question waits for
    /// [`Self::answer`]; without, the question is the reply, and the owner's next message
    /// continues the same thread with the answer.
    async fn turn(
        &self,
        scope: &ConversationScope,
        token: u64,
        message: &str,
        events: Option<mpsc::Sender<RunEvent>>,
    ) -> Result<String>;
    /// One judgment in a fresh thread, with no history and no tools.
    async fn decide(&self, prompt: &str) -> Result<String>;
    async fn stop(&self, scope: &ConversationScope) -> Result<()>;
    async fn answer(&self, scope: &ConversationScope, request_id: &str, answer: Value)
        -> Result<()>;
    async fn status(&self) -> Result<CoreStatus>;
}

/// A turn that did not produce a reply; `acted` when the agent had already used a tool, so
/// running it again elsewhere could repeat the effect.
struct Failure {
    reason: String,
    acted: bool,
}

impl Failure {
    fn before(reason: impl std::fmt::Display) -> Self {
        Self {
            reason: reason.to_string(),
            acted: false,
        }
    }
}

struct Reply {
    text: String,
    thread: String,
    /// The text is the agent's question to the owner, not its result.
    asked: bool,
}

/// A turn's tool credential, ended with the turn however it ends.
struct TurnTools {
    token: u64,
    issued: IssuedTools,
}

impl TurnTools {
    fn issue(scope: &ConversationScope, token: u64, actor: &str) -> Self {
        let issued = core_tools::issue(TurnGrant {
            turn: token,
            scope: scope.clone(),
            actor: actor.to_owned(),
            grants: Grants::All,
        });
        Self { token, issued }
    }
}

impl Drop for TurnTools {
    fn drop(&mut self) {
        core_tools::revoke(self.token);
    }
}

pub struct AgentCore {
    pool: SqlitePool,
    host: Arc<dyn CoreHost>,
    runtime: Arc<SupervisorRuntime>,
    cwd: String,
    scope_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The thread of each scope's running turn.
    live: Mutex<HashMap<String, String>>,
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
        }
    }

    pub fn runtime(&self) -> Arc<SupervisorRuntime> {
        self.runtime.clone()
    }

    async fn settings(&self) -> Result<CoreSettings> {
        load_settings(&self.pool)
            .await?
            .ok_or_else(|| stopped("no core harness is configured"))
    }

    fn live(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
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
        let mut out = format!("{ROLE}\n\n");
        if mcp {
            let names: Vec<&str> = tools.mcp.iter().map(|server| server.name.as_str()).collect();
            out.push_str(&format!("Orchestration tools: MCP server {}.\n", names.join(", ")));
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
        thread: Option<String>,
        prompt: String,
        env: Vec<(String, String)>,
    ) -> RunRequest {
        RunRequest {
            run_id: uuid::Uuid::new_v4().to_string(),
            harness_id: choice.harness.clone(),
            model: choice.model.clone(),
            cwd: self.cwd.clone(),
            prompt,
            thread,
            image_paths: Vec::new(),
            env,
        }
    }

    /// One turn on `choice`, continuing the scope's thread where it can.
    async fn attempt(
        &self,
        choice: &CoreChoice,
        scope: &ConversationScope,
        token: u64,
        state: &mut ScopeState,
        message: &str,
        events: Option<&mpsc::Sender<RunEvent>>,
    ) -> std::result::Result<Reply, Failure> {
        let scope_key = scope.key();
        let tools = TurnTools::issue(scope, token, &choice.harness);
        let env = &tools.issued.env;
        if state.harness == choice.harness {
            if let Some(thread) = state.thread.clone() {
                let request = self.request(
                    choice,
                    Some(thread.clone()),
                    message.to_owned(),
                    env.clone(),
                );
                let run = request.run_id.clone();
                match self.host.run_with_mcp(request, &tools.issued.mcp).await {
                    Ok(receiver) => return self.collect(&scope_key, &run, receiver, events).await,
                    Err(error) => {
                        // The harness lost the thread: a new one is opened from the records.
                        tracing::warn!(%error, thread, "the core thread was not continued");
                        state.thread = None;
                    }
                }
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
        let mcp = info.mcp && !tools.issued.mcp.is_empty();
        let prompt = self
            .opening(state, &tools.issued, mcp, message)
            .await
            .map_err(Failure::before)?;
        let servers: &[McpServer] = if mcp { &tools.issued.mcp } else { &[] };
        let request = self.request(choice, None, prompt, env.clone());
        let run = request.run_id.clone();
        let receiver = self
            .host
            .run_with_mcp(request, servers)
            .await
            .map_err(Failure::before)?;
        let reply = self.collect(&scope_key, &run, receiver, events).await?;
        if let Some(old) = state.thread.take() {
            self.close(&old).await;
        }
        state.harness = info.id;
        if info.resume {
            state.thread = Some(reply.thread.clone());
        } else {
            self.close(&reply.thread).await;
        }
        Ok(reply)
    }

    async fn close(&self, thread: &str) {
        if let Err(error) = self.host.close(thread).await {
            tracing::warn!(%error, thread, "a finished core thread was not closed");
        }
    }

    async fn collect(
        &self,
        scope_key: &str,
        run_id: &str,
        mut receiver: mpsc::Receiver<RunEvent>,
        events: Option<&mpsc::Sender<RunEvent>>,
    ) -> std::result::Result<Reply, Failure> {
        let deadline = tokio::time::Instant::now() + TURN_TIMEOUT;
        let mut thread = String::new();
        let mut acted = false;
        let mut asked = false;
        let outcome = loop {
            let event = match tokio::time::timeout_at(deadline, receiver.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => break Err("the run ended without a result".to_owned()),
                Err(_) => {
                    self.interrupt(&thread).await;
                    break Err("the turn took too long and was stopped".to_owned());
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
                    thread = id;
                }
                RunEvent::Tool { .. } => acted = true,
                RunEvent::NeedsAnswer { prompt, .. } if events.is_none() => {
                    // The turn is ended here; the thread keeps the question for the answer.
                    self.interrupt(&thread).await;
                    asked = true;
                    break Ok(question_text(&prompt));
                }
                RunEvent::Ended(RunEnd::Succeeded { response }) => break Ok(response),
                RunEvent::Ended(RunEnd::Failed { code, message }) => {
                    break Err(format!("{code}: {message}"))
                }
                RunEvent::Ended(RunEnd::Stopped) => {
                    acted = true;
                    break Err("the turn was stopped".to_owned());
                }
                RunEvent::Usage { tokens } => {
                    if let Err(error) =
                        super::usage_limits::record_usage(&self.pool, run_id, tokens).await
                    {
                        tracing::warn!(%error, "the core turn's usage was not recorded");
                    }
                }
                RunEvent::Text(_) | RunEvent::NeedsAnswer { .. } => {}
            }
        };
        self.live().remove(scope_key);
        match outcome {
            Ok(text) => Ok(Reply {
                text,
                thread,
                asked,
            }),
            Err(reason) => Err(Failure { reason, acted }),
        }
    }

    async fn interrupt(&self, thread: &str) {
        if let Err(error) = self.host.stop(thread).await {
            tracing::warn!(%error, thread, "a core turn was not stopped");
        }
    }
}

fn stopped(reason: impl std::fmt::Display) -> HubError {
    HubError::Agent {
        code: "CORE_STOPPED",
        message: format!("the supervisor core cannot run: {reason}"),
    }
}

/// A harness's question as the owner reads it in a chat.
fn question_text(prompt: &Value) -> String {
    let mut out = ["title", "message", "question"]
        .iter()
        .find_map(|key| prompt[*key].as_str())
        .unwrap_or("The agent has a question.")
        .to_owned();
    for option in prompt["options"].as_array().into_iter().flatten() {
        if let Some(label) = option
            .as_str()
            .or_else(|| option["label"].as_str())
            .or_else(|| option["name"].as_str())
        {
            out.push_str("\n- ");
            out.push_str(label);
        }
    }
    out
}

fn clipped(text: &str) -> String {
    text.chars().take(HISTORY_CHARS).collect()
}

#[async_trait]
impl SupervisorCore for AgentCore {
    async fn turn(
        &self,
        scope: &ConversationScope,
        token: u64,
        message: &str,
        events: Option<mpsc::Sender<RunEvent>>,
    ) -> Result<String> {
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
        let events = events.as_ref();
        let (reply, notice) = match self
            .attempt(&settings.core, scope, token, &mut state, message, events)
            .await
        {
            Ok(reply) => (reply, None),
            Err(failed) => {
                let primary = &settings.core.harness;
                let Some(fallback) = settings.fallback.as_ref().filter(|_| !failed.acted) else {
                    return Err(stopped(format!("{primary}: {}", failed.reason)));
                };
                tracing::warn!(core = primary, reason = failed.reason, "using the fallback core");
                let reply = self
                    .attempt(fallback, scope, token, &mut state, message, events)
                    .await
                    .map_err(|second| {
                        stopped(format!(
                            "{primary}: {}; fallback {}: {}",
                            failed.reason, fallback.harness, second.reason
                        ))
                    })?;
                let notice = format!(
                    "Core {primary} is stopped ({}); the fallback {} answered.",
                    failed.reason, fallback.harness
                );
                (reply, Some(notice))
            }
        };
        state.history.push((clipped(message), clipped(&reply.text)));
        let excess = state.history.len().saturating_sub(HISTORY_TURNS);
        state.history.drain(..excess);
        write_meta(&self.pool, &meta_key, &state).await?;
        Ok(match notice {
            Some(notice) => format!("{notice}\n\n{}", reply.text),
            None => reply.text,
        })
    }

    async fn decide(&self, prompt: &str) -> Result<String> {
        let settings = self.settings().await?;
        let mut reasons = Vec::new();
        for choice in std::iter::once(&settings.core).chain(settings.fallback.as_ref()) {
            let key = format!("decide:{}", uuid::Uuid::new_v4());
            let request = self.request(choice, None, prompt.to_owned(), Vec::new());
            let id = request.run_id.clone();
            let outcome = match self.host.run_with_mcp(request, &[]).await {
                Ok(receiver) => self.collect(&key, &id, receiver, None).await,
                Err(error) => Err(Failure::before(error)),
            };
            match outcome {
                Ok(reply) => {
                    self.close(&reply.thread).await;
                    if !reply.asked {
                        return Ok(reply.text);
                    }
                    reasons.push(format!(
                        "{}: asked a question instead of judging",
                        choice.harness
                    ));
                }
                Err(failed) => reasons.push(format!("{}: {}", choice.harness, failed.reason)),
            }
        }
        Err(stopped(reasons.join("; ")))
    }

    async fn stop(&self, scope: &ConversationScope) -> Result<()> {
        let thread = self.live_thread(scope)?;
        self.host.stop(&thread).await
    }

    async fn answer(
        &self,
        scope: &ConversationScope,
        request_id: &str,
        answer: Value,
    ) -> Result<()> {
        let thread = self.live_thread(scope)?;
        self.host.answer(&thread, request_id, answer).await
    }

    async fn status(&self) -> Result<CoreStatus> {
        let Some(settings) = load_settings(&self.pool).await? else {
            return Ok(CoreStatus {
                harness: None,
                available: false,
                reason: Some("no core harness is configured".to_owned()),
                fallback: None,
            });
        };
        let info = self
            .host
            .listing()
            .await?
            .into_iter()
            .find(|info| info.id == settings.core.harness);
        let (available, reason) = match info {
            Some(info) => (info.available, info.unavailable_reason),
            None => (false, Some("the harness is not registered".to_owned())),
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

/// What an installation without a core setting is given.
const DEFAULT_CORE: &str = include_str!("default_core.json");

#[derive(Deserialize)]
struct DefaultCore {
    settings: CoreSettings,
    bins: BTreeMap<String, String>,
}

/// Writes the shipped core setting where the owner has none; a binary he registered stays.
async fn write_default(pool: &SqlitePool) -> Result<()> {
    if load_settings(pool).await?.is_some() {
        return Ok(());
    }
    let default: DefaultCore = serde_json::from_str(DEFAULT_CORE)
        .map_err(|error| HubError::message(format!("the shipped core setting: {error}")))?;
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
) -> Result<Arc<dyn AgentHost>> {
    write_default(pool).await?;
    tokio::fs::create_dir_all(data_dir).await?;
    let host = Arc::new(FapHost::new(FapHostConfig::bundled(pool, data_dir).await?));
    let cwd = data_dir.to_string_lossy().into_owned();
    install(Arc::new(AgentCore::new(
        pool.clone(),
        host.clone(),
        runtime,
        cwd,
    )));
    Ok(host)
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
    use super::super::orchestration::HarnessInfo;
    use super::*;

    /// Harness `down` is unavailable; every other id answers with its prompt.
    #[derive(Default)]
    struct Echo {
        closed: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl AgentHost for Echo {
        async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
            let info = |id: &str, available: bool| HarnessInfo {
                id: id.to_owned(),
                available,
                unavailable_reason: (!available).then(|| "signed out".to_owned()),
                ..HarnessInfo::default()
            };
            Ok(vec![info("down", false), info("up", true)])
        }
        async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
            let (events, receiver) = mpsc::channel(4);
            let started = RunEvent::Started {
                thread: request.run_id.clone(),
            };
            let ended = RunEvent::Ended(RunEnd::Succeeded {
                response: request.prompt,
            });
            for event in [started, ended] {
                events.try_send(event).expect("room");
            }
            Ok(receiver)
        }
        async fn steer(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn answer(&self, _: &str, _: &str, _: Value) -> Result<()> {
            Ok(())
        }
        async fn stop(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn close(&self, thread: &str) -> Result<()> {
            self.closed.lock().expect("lock").push(thread.to_owned());
            Ok(())
        }
    }

    #[async_trait]
    impl CoreHost for Echo {
        async fn run_with_mcp(
            &self,
            request: RunRequest,
            _: &[McpServer],
        ) -> Result<mpsc::Receiver<RunEvent>> {
            self.run(request).await
        }
    }

    async fn agent(settings: CoreSettings) -> (AgentCore, Arc<Echo>) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        sqlx::migrate!("./migrations").run(&pool).await.expect("migrate");
        save_settings(&pool, &settings).await.expect("settings");
        let host = Arc::new(Echo::default());
        let core = AgentCore::new(
            pool,
            host.clone(),
            SupervisorRuntime::new(),
            ".".to_owned(),
        );
        (core, host)
    }

    fn choice(harness: &str) -> CoreChoice {
        CoreChoice {
            harness: harness.to_owned(),
            model: None,
        }
    }

    fn scope() -> ConversationScope {
        ConversationScope {
            project_id: None,
            channel_key: "app".to_owned(),
        }
    }

    #[tokio::test]
    async fn a_harness_that_cannot_resume_is_fed_the_recent_exchange() {
        let (core, host) = agent(CoreSettings {
            core: choice("up"),
            fallback: None,
        })
        .await;
        core.turn(&scope(), 1, "first-token", None).await.expect("turn");
        let second = core.turn(&scope(), 2, "second-token", None).await.expect("turn");
        assert!(second.contains("first-token") && second.contains("second-token"));
        assert_eq!(host.closed.lock().expect("lock").len(), 2);
    }

    #[tokio::test]
    async fn a_stopped_core_is_refused_unless_the_owner_set_a_fallback() {
        let (alone, _) = agent(CoreSettings {
            core: choice("down"),
            fallback: None,
        })
        .await;
        let refused = alone.turn(&scope(), 1, "hi", None).await.expect_err("stopped");
        assert_eq!(refused.code(), Some("CORE_STOPPED"));
        let (covered, _) = agent(CoreSettings {
            core: choice("down"),
            fallback: Some(choice("up")),
        })
        .await;
        covered.turn(&scope(), 1, "hi", None).await.expect("fallback answers");
    }
}
