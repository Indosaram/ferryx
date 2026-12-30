//! The supervisor's one-shot judgment on the configured harness, over
//! [`AgentHost`](super::orchestration::AgentHost), and what the app reads about it: the core
//! setting ([`CoreSettings`]), its readiness and its harnesses' model catalogues.
//!
//! A judgment ([`SupervisorCore::decide`]) is a fresh read-only thread with no tools and no
//! history, closed when it answers; a question in place of a verdict fails it. The supervisor's
//! conversations themselves run in its pane sessions ([`super::messages`]), never here. A core
//! that cannot run is reported with its reason; only the owner's configured fallback takes its
//! place.
pub use super::owner_text::question_text;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::mpsc;

use super::fap_host::{CoreHost, FapHost, FapHostConfig, ListedModel};
use super::harness_bins::{load_bins, save_bins};
use super::orchestration::{AgentAccounts, AgentHost, RunEnd, RunEvent, RunRequest};
use super::SupervisorRuntime;
use crate::archive::write_private_file;
use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::usage::ModelCall;

/// The `hub_meta` key of [`CoreSettings`].
pub const CORE_SETTINGS_KEY: &str = "supervisor_core";
/// How long a harness's model list is reused.
const CATALOG_KEPT: Duration = Duration::from_secs(5 * 60);
const CATALOGS_AT_ONCE: usize = 4;
pub const CORE_STOPPED: &str = "CORE_STOPPED";
/// The preset a judgment runs under where its harness offers it.
const JUDGE_PRESET: &str = "read-only";
/// The only toolset a judgment gets on a harness without [`JUDGE_PRESET`].
const JUDGE_TOOLS: &str = "read";

/// How a judgment on one harness is kept from changing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgeConfinement {
    /// The harness's own read-only preset.
    Preset,
    /// No preset: these harness arguments limit it to reading.
    Tools(Vec<String>),
}

/// How a judgment on `harness`, which offers the permission presets `offered`, is kept from
/// changing anything: its read-only preset, else its command line limited to reading. `Err`
/// says why it cannot be, and the owner is told so when he chooses it as the core.
pub fn judge_confinement(
    harness: &str,
    offered: &[String],
) -> std::result::Result<JudgeConfinement, String> {
    if offered.iter().any(|mode| mode == JUDGE_PRESET) {
        return Ok(JudgeConfinement::Preset);
    }
    ferryx_hub_proto::harness::tool_args(harness, &[JUDGE_TOOLS.to_owned()])
        .map(JudgeConfinement::Tools)
        .map_err(|_| {
            format!(
                "the harness {harness} offers no read-only mode and cannot be limited to reading, so it cannot judge work without being able to change it; choose another core harness"
            )
        })
}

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

/// `settings` with each harness named as the agent host knows it
/// ([`ferryx_hub_proto::harness::host_harness`]).
fn for_host(mut settings: CoreSettings) -> CoreSettings {
    use ferryx_hub_proto::harness::host_harness;
    settings.core.harness = host_harness(&settings.core.harness);
    if let Some(fallback) = settings.fallback.as_mut() {
        fallback.harness = host_harness(&fallback.harness);
    }
    settings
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

/// Whether the configured core can take a turn, and why not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreStatus {
    pub harness: Option<String>,
    pub available: bool,
    pub reason: Option<String>,
    pub fallback: Option<String>,
}

/// The error code of a judgment that ran past its deadline; never a cancellation.
pub const TURN_TIMED_OUT: &str = "CORE_TURN_TIMEOUT";
/// What callers need from the supervisor's judgment, whatever harness it runs on.
#[async_trait]
pub trait SupervisorCore: Send + Sync {
    /// One judgment in a fresh thread, with no history and no tools, within `deadline`.
    async fn decide(&self, prompt: &str, deadline: Duration) -> Result<String>;
    /// The models the configured core harness reports.
    async fn models(&self) -> Result<Vec<String>>;
    /// Whether the core can take a turn, and why not.
    async fn readiness(&self) -> Result<CoreStatus>;
}

/// A judgment that did not produce a verdict.
struct Failure {
    code: &'static str,
    reason: String,
    /// The run met a used-up quota or an offer to spend.
    limited: bool,
    /// Why, as a short safe text for the call log (no raw stderr or secrets); `None` when the
    /// reason may carry either.
    note: Option<String>,
}

impl Failure {
    fn before(reason: impl std::fmt::Display) -> Self {
        Self {
            code: CORE_STOPPED,
            reason: reason.to_string(),
            limited: false,
            note: None,
        }
    }

    fn timed_out() -> Self {
        let reason = "the judgment ran past its deadline and was stopped";
        Self {
            code: TURN_TIMED_OUT,
            reason: reason.to_owned(),
            limited: false,
            note: Some(reason.to_owned()),
        }
    }

    /// The harness host refused to start the run. A refusal of the host itself (it is not
    /// installed here, or cannot run on this platform) carries the host's own fixed sentence,
    /// which says what to do; any other refusal is named by its code only.
    fn not_started(error: &HubError) -> Self {
        let note = match error {
            HubError::Agent {
                code: code @ ("HARNESS_HOST_UNAVAILABLE" | "HARNESS_UNSUPPORTED_PLATFORM"),
                message,
            } => Some(format!("{code}: {}", crate::outbound_redact::redact(message))),
            HubError::Agent { code, .. } => Some(format!("the run did not start ({code})")),
            _ => None,
        };
        Self {
            note,
            ..Self::before(error)
        }
    }
}

struct Reply {
    text: String,
    thread: String,
    /// The harness's question, when the turn ended on one.
    question: Option<Value>,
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

    /// Why the call failed, as a short safe text.
    fn failed_because(&mut self, why: Option<&str>) {
        if let Some(call) = self.call.as_mut() {
            call.error = why.map(str::to_owned);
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

pub struct AgentCore {
    pub(super) pool: SqlitePool,
    host: Arc<dyn CoreHost>,
    runtime: Arc<SupervisorRuntime>,
    cwd: String,
    /// The thread of each judgment under way, so a stop reaches it.
    live: Mutex<HashMap<String, String>>,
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
            live: Mutex::default(),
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

    /// The saved core choice as this host knows its harnesses: a choice saved as a pane agent id
    /// is read as the harness id the host registered it under.
    pub async fn settings(&self) -> Result<CoreSettings> {
        load_settings(&self.pool)
            .await?
            .map(for_host)
            .ok_or_else(|| stopped("no core harness is configured"))
    }

    fn live(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops every judgment under way, returning each one that could not be told to stop.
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

    /// The run of one judgment: a new thread in the hub's folder, confined as `confined` says
    /// (its harness's read-only preset, or no preset and only the reading tools on its command
    /// line), with no environment of the hub's and no access to the vault. Returns the harness
    /// arguments with it.
    fn judgment(
        &self,
        choice: &CoreChoice,
        prompt: &str,
        confined: JudgeConfinement,
    ) -> (RunRequest, Vec<String>) {
        let (permission, args) = match confined {
            JudgeConfinement::Preset => (Some(JUDGE_PRESET.to_owned()), Vec::new()),
            JudgeConfinement::Tools(args) => (None, args),
        };
        let request = RunRequest {
            run_id: uuid::Uuid::new_v4().to_string(),
            harness_id: choice.harness.clone(),
            model: choice.model.clone(),
            cwd: self.cwd.clone(),
            prompt: prompt.to_owned(),
            thread: None,
            image_paths: Vec::new(),
            env: Vec::new(),
            permission,
            effort: None,
            vault_access: false,
        };
        (request, args)
    }

    /// How a judgment on `harness` is confined, from what the host lists for it.
    async fn confinement(&self, harness: &str) -> std::result::Result<JudgeConfinement, String> {
        let offered = self
            .host
            .listing()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|info| info.id == harness)
            .map(|info| info.permissions)
            .unwrap_or_default();
        judge_confinement(harness, &offered)
    }

    /// Why no turn can run on this machine, whatever the harness.
    fn runnable(&self) -> std::result::Result<(), Failure> {
        match self.host.unsupported() {
            Some(reason) => Err(Failure::not_started(&HubError::Agent {
                code: "HARNESS_UNSUPPORTED_PLATFORM",
                message: reason,
            })),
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
        deadline: tokio::time::Instant,
        log: &mut CallLog,
    ) -> std::result::Result<Reply, Failure> {
        let mut thread = String::new();
        let mut question = None;
        let outcome = loop {
            let event = match tokio::time::timeout_at(deadline, receiver.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => break Err(Failure::before("the run ended without a result")),
                Err(_) => {
                    self.interrupt(&thread).await;
                    break Err(Failure::timed_out());
                }
            };
            match event {
                RunEvent::Started { thread: id } => {
                    self.live().insert(scope_key.to_owned(), id.clone());
                    thread = id;
                }
                RunEvent::Tool { .. } => {}
                RunEvent::NeedsAnswer { request_id, prompt } => {
                    // A question ends the judgment: nobody answers it.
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
                        note: Some(format!("the run failed ({code})")),
                        ..Failure::before(format!("{code}: {message}"))
                    });
                }
                RunEvent::Ended(RunEnd::Stopped) => {
                    log.stopped = true;
                    break Err(Failure::before("the turn was stopped"));
                }
                RunEvent::Usage { tokens } => {
                    log.used(tokens);
                    if let Err(error) =
                        super::usage_limits::record_usage(&self.pool, run_id, tokens).await
                    {
                        tracing::warn!(%error, "the judgment's usage was not recorded");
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
            Err(failed) => Err(failed),
        }
    }

    async fn interrupt(&self, thread: &str) {
        if let Err(error) = self.host.stop(thread).await {
            tracing::warn!(%error, thread, "a judgment was not stopped");
        }
    }
}

/// Replaces `path` with an owner-only file holding `content`. It is written beside and renamed,
/// so an interrupted write never leaves half of it.
pub(super) fn replace_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let staged = path.with_extension(uuid::Uuid::new_v4().to_string());
    write_private_file(&staged, content)?;
    std::fs::rename(&staged, path)
}

fn stopped(reason: impl std::fmt::Display) -> HubError {
    HubError::Agent {
        code: CORE_STOPPED,
        message: format!("the supervisor core cannot run: {reason}"),
    }
}

#[async_trait]
impl SupervisorCore for AgentCore {
    async fn decide(&self, prompt: &str, deadline: Duration) -> Result<String> {
        let settings = self.settings().await?;
        let deadline = tokio::time::Instant::now() + deadline;
        let mut reasons = Vec::new();
        let mut refused = false;
        // A harness that refuses the judgment itself (it cannot be confined, or its host refuses
        // the run): every retry fails the same way until the owner changes something.
        let mut lasting = false;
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
                    // A judge only writes text: it runs under its harness's read-only preset, or
                    // where there is none with only the reading tools, and the host has no way to
                    // hand it a tool server. A permission it asks for ends it ([`Self::collect`]).
                    match self.confinement(&choice.harness).await {
                        Ok(confined) => {
                            let (request, args) = self.judgment(&choice, prompt, confined);
                            let id = request.run_id.clone();
                            match self.host.run_with_args(request, &args).await {
                                Ok(receiver) => {
                                    self.collect(&key, &id, receiver, deadline, &mut log).await
                                }
                                Err(error) => {
                                    // Only a refused mode fails every retry the same way; a run
                                    // that did not start for another reason may start next time.
                                    lasting |= error
                                        .to_string()
                                        .contains(super::fap_host::PERMISSION_UNSUPPORTED);
                                    let failed = Failure::not_started(&error);
                                    Err(Failure {
                                        limited: self
                                            .observe_failed(&log.harness, &failed.reason)
                                            .await,
                                        ..failed
                                    })
                                }
                            }
                        }
                        Err(why) => {
                            lasting = true;
                            Err(Failure::before(why))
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
                Ok(reply) if reply.question.is_some() => {
                    log.failed_because(Some("asked a question instead of judging"));
                    "failed"
                }
                outcome => {
                    let failed = outcome.as_ref().err();
                    log.failed_because(failed.and_then(|failed| failed.note.as_deref()));
                    log.outcome(failed)
                }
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
        // A judgment has no reply to carry the reason to the owner: a limit, or a harness that
        // refuses every judgment, is kept for the owner's waiting lines (a grading's is told once
        // a day with its task, and forgotten once a judgment runs again).
        self.note_check((refused || lasting).then_some(why.as_str()))
            .await;
        Err(HubError::Agent {
            code,
            message: format!("the supervisor core cannot run: {why}"),
        })
    }

    async fn models(&self) -> Result<Vec<String>> {
        let settings = self.settings().await?;
        Ok(self.host.models(&settings.core.harness).await)
    }

    async fn readiness(&self) -> Result<CoreStatus> {
        let host = super::pane_host::installed().map(|launcher| Arc::clone(launcher.host()));
        pane_status(&self.pool, host.as_deref()).await
    }
}

/// The one answer to "is the supervisor up" for every screen and the watchdog: the supervisor the
/// owner talks to is his own pane session. It is down only while that session cannot run (a start
/// that keeps failing, an agent refused for a pane), with the session's own reason; starting,
/// running, waiting for a message or stopped by the owner is up. Before the first session exists
/// it is up when the chosen agent is installed here and can run in a pane (`host`, the hub's pane
/// host; `None` when this hub runs none). `harness` stays the configured core harness, as older
/// apps compare it with the settings.
pub async fn pane_status(
    pool: &SqlitePool,
    host: Option<&dyn super::pane_host::PaneHost>,
) -> Result<CoreStatus> {
    let Some(settings) = load_settings(pool).await? else {
        return Ok(CoreStatus {
            harness: None,
            available: false,
            reason: Some("no core harness is configured".to_owned()),
            fallback: None,
        });
    };
    let session: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT state, last_error, updated_at FROM supervisor_pane_sessions WHERE session = ?",
    )
    .bind(super::pane_session::DEFAULT_SESSION)
    .fetch_optional(pool)
    .await?;
    let (available, reason) = match session {
        Some((state, last_error, updated_at)) => match state.as_str() {
            "failing" | "refused" => (false, last_error),
            "starting" if start_overdue(updated_at.as_deref(), chrono::Utc::now()) => (
                false,
                Some(format!(
                    "the supervisor's pane has not started within {} seconds",
                    START_BOUND.num_seconds()
                )),
            ),
            _ => (true, None),
        },
        None => {
            let agent = ferryx_hub_proto::harness::pane_agent(&settings.core.harness);
            match host {
                None => (false, Some("no pane host runs in this hub".to_owned())),
                Some(host) => {
                    let agents = host
                        .agents()
                        .await
                        .map_err(|error| HubError::message(error.to_string()))?;
                    match agents.into_iter().find(|info| info.id == agent) {
                        Some(info) => (info.available, info.unavailable_reason),
                        None => (
                            false,
                            Some(format!("{agent} is not installed on this computer")),
                        ),
                    }
                }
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

/// How long the owner's pane may stay `starting` before the core reads as not ready (MINOR 14):
/// a launch that hangs must not read ready for ever.
const START_BOUND: chrono::Duration = chrono::Duration::seconds(120);

/// Whether a session `starting` since `since` is past [`START_BOUND`] at `now`. A time that
/// cannot be read counts as overdue: nothing proves the start is still under way.
fn start_overdue(since: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> bool {
    since
        .and_then(|since| chrono::DateTime::parse_from_rfc3339(since).ok())
        .is_none_or(|since| now.signed_duration_since(since) > START_BOUND)
}

static CORE: BotSlot<Arc<AgentCore>> = BotSlot::new();

/// Makes `core` this bot's supervisor conversation.
pub fn install(core: Arc<AgentCore>) {
    CORE.set(core);
}

pub fn installed() -> Option<Arc<AgentCore>> {
    CORE.get()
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
}

fn shipped() -> Result<DefaultCore> {
    serde_json::from_str(DEFAULT_CORE)
        .map_err(|error| HubError::message(format!("the shipped core setting: {error}")))
}

/// Sets the owner's program for `harness`; `None` goes back to the one found on this computer.
pub async fn set_owner_bin(
    pool: &SqlitePool,
    harness: &str,
    program: Option<String>,
) -> Result<()> {
    let mut bins = load_bins(pool).await?;
    match program {
        Some(program) => bins.insert(harness.to_owned(), program),
        None => bins.remove(harness),
    };
    save_bins(pool, &bins).await
}

/// Writes the shipped core setting where the owner has none.
async fn write_default(pool: &SqlitePool) -> Result<()> {
    if load_settings(pool).await?.is_some() {
        return Ok(());
    }
    save_settings(pool, &shipped()?.settings).await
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
    use std::path::PathBuf;

    use serde_json::json;

    use super::super::orchestration::HarnessInfo;
    use super::*;

    /// Harness `down` is unavailable; every other one answers with its prompt, asks a question,
    /// or starts and never ends.
    #[derive(Default)]
    struct Echo {
        requests: Mutex<Vec<RunRequest>>,
        /// The harness arguments of each run, in step with `requests`.
        args: Mutex<Vec<Vec<String>>>,
        stopped: Mutex<Vec<String>>,
        /// Runs start and never end; their senders are kept here.
        hang: bool,
        open: Mutex<Vec<mpsc::Sender<RunEvent>>>,
        unsupported: Option<String>,
        asks: bool,
    }

    #[async_trait]
    impl AgentHost for Echo {
        async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
            let info = |id: &str, available: bool, presets: &[&str]| HarnessInfo {
                id: id.to_owned(),
                available,
                unavailable_reason: (!available).then(|| "signed out".to_owned()),
                resume: true,
                mcp: true,
                permissions: presets.iter().map(|preset| (*preset).to_owned()).collect(),
                ..HarnessInfo::default()
            };
            // As the real host lists them: omo-compatible offers no presets, and omp neither a
            // preset nor a toolset.
            Ok(vec![
                info("down", false, &["read-only"]),
                info("up", true, &["read-only", "auto"]),
                info("other", true, &["read-only"]),
                info("omo-compatible", true, &[]),
                info("omp", true, &[]),
            ])
        }
        async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
            self.start(request, &[]).await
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

    impl Echo {
        /// A run as the real host starts it: a permission mode its harness does not list is
        /// refused (`fap_host` `check_permission`).
        async fn start(
            &self,
            request: RunRequest,
            args: &[String],
        ) -> Result<mpsc::Receiver<RunEvent>> {
            if let Some(mode) = &request.permission {
                let offered = self
                    .harnesses()
                    .await?
                    .into_iter()
                    .find(|info| info.id == request.harness_id)
                    .is_some_and(|info| info.permissions.contains(mode));
                if !offered {
                    return Err(HubError::Agent {
                        code: super::super::fap_host::PERMISSION_UNSUPPORTED,
                        message: format!(
                            "harness {} does not offer the permission mode {mode}",
                            request.harness_id
                        ),
                    });
                }
            }
            self.requests.lock().expect("lock").push(request.clone());
            self.args.lock().expect("lock").push(args.to_vec());
            let (events, receiver) = mpsc::channel(4);
            let started = RunEvent::Started {
                thread: request.thread.unwrap_or(request.run_id),
            };
            let ended = if self.asks {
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
    }

    #[async_trait]
    impl CoreHost for Echo {
        async fn run_with_args(
            &self,
            request: RunRequest,
            extra_args: &[String],
        ) -> Result<mpsc::Receiver<RunEvent>> {
            self.start(request, extra_args).await
        }
        fn unsupported(&self) -> Option<String> {
            self.unsupported.clone()
        }
        async fn models(&self, _: &str) -> Vec<String> {
            Vec::new()
        }
        async fn default_model(&self, _: &str) -> Option<String> {
            None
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
        let data = DataDir(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        std::fs::create_dir_all(&data.0).expect("data folder");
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

    // sps-fix3 item 1: a judge whose runtime is missing failed in milliseconds and the owner only
    // read "last error `failed`" (on 267995a5a the call row kept no reason at all).
    #[tokio::test]
    async fn a_judgment_without_its_runtime_keeps_the_reason_the_owner_reads() {
        let data = DataDir(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        std::fs::create_dir_all(&data.0).expect("data folder");
        let pool = crate::storage::connect(&data.0.join("hub.db"))
            .await
            .expect("pool");
        // A harness the host could limit to reading, so the run itself is what fails.
        save_settings(&pool, &only("omo-compatible"))
            .await
            .expect("settings");
        let host = Arc::new(FapHost::new(FapHostConfig {
            assets: Err(super::super::fap_assets::FapAssetsError::NotInstalled {
                searched: Vec::new(),
            }),
            state_dir: data.0.join("fap-drivers"),
            pool: pool.clone(),
            search_path: std::ffi::OsString::new(),
            session_totals: std::collections::HashSet::new(),
        }));
        let core = AgentCore::new(
            pool.clone(),
            host,
            SupervisorRuntime::new(),
            data.0.to_string_lossy().into_owned(),
        );

        let judged = crate::usage::with_role("convergence", core.decide("p", Duration::from_secs(5)));
        assert!(judged.await.is_err());

        let (outcome, error): (String, Option<String>) =
            sqlx::query_as("SELECT outcome, error FROM supervisor_model_calls")
                .fetch_one(&pool)
                .await
                .expect("the call row");
        assert_eq!(outcome, "failed");
        let error = error.expect("the reason is kept");
        assert!(error.starts_with("HARNESS_HOST_UNAVAILABLE: "), "{error}");
        assert!(error.contains("reinstall Ferryx"), "{error}");
        let health = super::super::role_health::role(&pool, "convergence")
            .await
            .expect("health");
        assert_eq!(health.last_error.as_deref(), Some(error.as_str()));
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

    fn only(harness: &str) -> CoreSettings {
        CoreSettings {
            core: choice(harness),
            fallback: None,
        }
    }

    /// The one-shot path takes no tools and keeps no conversation: every judgment is a new
    /// read-only thread without environment or vault access, and the core's host has no way to
    /// hand a run tool servers at all.
    #[tokio::test]
    async fn a_judgment_is_a_new_read_only_thread_without_tools() {
        let (core, host, _data) = agent(only("up")).await;
        for prompt in ["first", "second"] {
            let verdict = core.decide(prompt, Duration::from_secs(5)).await.unwrap();
            assert_eq!(verdict, prompt);
        }
        let requests = host.requests.lock().expect("lock").clone();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.thread, None);
            assert_eq!(request.permission.as_deref(), Some("read-only"));
            assert!(request.env.is_empty());
            assert!(!request.vault_access);
        }
        assert!(host.args.lock().expect("lock").iter().all(Vec::is_empty));
        assert_eq!(
            recorded(&core).await,
            [
                ("decision".into(), "ok".into()),
                ("decision".into(), "ok".into())
            ]
        );
    }

    /// LiveB: omo-compatible, the default core, lists no permission presets. A judgment asked
    /// for "read-only" there and the host refused every one, so no goal was ever graded. It now
    /// runs without a preset and with only the reading tools on its command line.
    #[tokio::test]
    async fn a_judgment_on_a_harness_without_presets_runs_limited_to_reading() {
        let (core, host, _data) = agent(only("omo-compatible")).await;
        let verdict = core.decide("judge", Duration::from_secs(5)).await.unwrap();
        assert_eq!(verdict, "judge");
        let requests = host.requests.lock().expect("lock").clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].permission, None);
        assert_eq!(
            host.args.lock().expect("lock").as_slice(),
            [vec!["--tools".to_owned(), "read".to_owned()]]
        );
    }

    /// A harness with neither a read-only preset nor a toolset never runs a judgment: the
    /// reason says what to do, and it is kept for the owner's waiting lines.
    #[tokio::test]
    async fn a_harness_that_cannot_be_confined_never_judges() {
        let (core, host, _data) = agent(only("omp")).await;
        let error = core
            .decide("judge", Duration::from_secs(5))
            .await
            .expect_err("no confinement, no judgment");
        assert!(error.to_string().contains("choose another core"), "{error}");
        assert!(host.requests.lock().expect("lock").is_empty());
        assert!(judge_confinement("omp", &[]).is_err());
        assert_eq!(
            judge_confinement("claude", &["read-only".to_owned()]),
            Ok(JudgeConfinement::Preset)
        );
    }

    #[tokio::test]
    async fn a_question_in_place_of_a_verdict_fails_the_judgment() {
        let host = Echo {
            asks: true,
            ..Echo::default()
        };
        let (core, _, _data) = agent_on(only("up"), host).await;
        let error = core
            .decide("judge", Duration::from_secs(5))
            .await
            .expect_err("a question is no verdict");
        assert!(error.to_string().contains("asked a question"), "{error}");
        assert_eq!(
            recorded(&core).await,
            [("decision".into(), "failed".into())]
        );
    }

    #[tokio::test]
    async fn a_judgment_over_the_usage_limit_does_not_start() {
        let (core, host, _data) = agent(only("up")).await;
        crate::supervisor::usage_limits::use_up_today(&core.pool).await;
        assert!(core.decide("judge", Duration::from_secs(5)).await.is_err());
        assert!(host.requests.lock().expect("lock").is_empty());
        assert!(recorded(&core).await.is_empty());
    }

    #[tokio::test]
    async fn a_judgment_past_its_deadline_is_a_timeout() {
        let host = Echo {
            hang: true,
            ..Echo::default()
        };
        let (core, host, _data) = agent_on(only("up"), host).await;
        let error = core
            .decide("slow", Duration::ZERO)
            .await
            .expect_err("timeout");
        assert_eq!(error.code(), Some(TURN_TIMED_OUT));
        assert_eq!(host.stopped.lock().expect("lock").len(), 1);
        assert_eq!(
            recorded(&core).await,
            [("decision".into(), "timeout".into())]
        );
    }

    async fn owner_session_in(pool: &SqlitePool, state: &str, last_error: Option<&str>) {
        sqlx::query(
            "INSERT INTO supervisor_pane_sessions(session, kind, title, agent, wanted_agent, cwd,
                 state, last_error)
             VALUES('default', 'owner', 'Supervisor', 'maho', 'maho', '/tmp', ?, ?)
             ON CONFLICT(session) DO UPDATE SET state = excluded.state,
                 last_error = excluded.last_error",
        )
        .bind(state)
        .bind(last_error)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Every screen reads the core through `readiness`: the owner's pane session decides it, not
    /// the harness host's list (which never lists the configured core harness).
    #[tokio::test]
    async fn readiness_is_the_owners_pane_session() {
        let (core, _, _data) = agent(only("omo-compatible")).await;
        for state in ["starting", "live", "idle", "stopped"] {
            owner_session_in(&core.pool, state, None).await;
            let status = core.readiness().await.expect("status");
            assert!(status.available, "{state}: {status:?}");
            assert_eq!(status.reason, None);
            assert_eq!(status.harness.as_deref(), Some("omo-compatible"));
        }
        owner_session_in(
            &core.pool,
            "failing",
            Some("PANE_LAUNCH_FAILED: no program"),
        )
        .await;
        let status = core.readiness().await.expect("status");
        assert!(!status.available);
        assert_eq!(
            status.reason.as_deref(),
            Some("PANE_LAUNCH_FAILED: no program")
        );
    }

    /// Before the first session: up when the chosen agent is installed and can run in a pane here,
    /// down with the pane host's own reason, or because it is not installed.
    #[tokio::test]
    async fn before_the_first_session_the_chosen_agent_decides() {
        use crate::supervisor::orchestration::HarnessInfo;
        use crate::supervisor::pane_host::tests::FakeHost;
        let pool = crate::storage::memory().await.unwrap();
        save_settings(&pool, &only("omo-compatible")).await.unwrap();
        let agent = ferryx_hub_proto::harness::pane_agent("omo-compatible");
        let fake = FakeHost::default();
        let host: &dyn crate::supervisor::pane_host::PaneHost = &fake;

        let status = pane_status(&pool, Some(host)).await.unwrap();
        assert!(!status.available);
        assert_eq!(
            status.reason,
            Some(format!("{agent} is not installed on this computer"))
        );

        fake.state().agents = vec![HarnessInfo {
            id: agent.clone(),
            available: false,
            unavailable_reason: Some("no transcript reader".into()),
            ..HarnessInfo::default()
        }];
        let status = pane_status(&pool, Some(host)).await.unwrap();
        assert!(!status.available);
        assert_eq!(status.reason.as_deref(), Some("no transcript reader"));

        fake.state().agents[0].available = true;
        fake.state().agents[0].unavailable_reason = None;
        let status = pane_status(&pool, Some(host)).await.unwrap();
        assert!(status.available, "{status:?}");

        let status = pane_status(&pool, None).await.unwrap();
        assert!(!status.available, "no pane host in this hub");
    }

    /// MINOR 14: a launch that hangs in `starting` reads not ready with the reason once past the
    /// bound; a fresh start still reads ready.
    #[tokio::test]
    async fn a_pane_stuck_starting_reads_not_ready_after_the_bound() {
        let pool = crate::storage::memory().await.unwrap();
        save_settings(&pool, &only("omo-compatible")).await.unwrap();
        owner_session_in(&pool, "starting", None).await;
        let at = |age: i64| {
            (chrono::Utc::now() - chrono::Duration::seconds(age))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let set = |since: String| {
            let pool = pool.clone();
            async move {
                sqlx::query("UPDATE supervisor_pane_sessions SET updated_at = ? WHERE session = ?")
                    .bind(since)
                    .bind(crate::supervisor::pane_session::DEFAULT_SESSION)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        };
        set(at(5)).await;
        assert!(pane_status(&pool, None).await.unwrap().available);
        set(at(600)).await;
        let status = pane_status(&pool, None).await.unwrap();
        assert!(!status.available);
        assert!(
            status
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("not started")),
            "{status:?}"
        );
    }

    #[tokio::test]
    async fn a_machine_that_runs_no_core_says_so_without_running() {
        let host = Echo {
            unsupported: Some("unsupported here".into()),
            ..Echo::default()
        };
        let (core, host, _data) = agent_on(only("up"), host).await;
        core.decide("judge", Duration::from_secs(5))
            .await
            .expect_err("unsupported");
        assert!(host.requests.lock().expect("lock").is_empty());
    }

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
}
