//! The supervisor's one-line judgments on the installed harness's own one-shot mode with every
//! tool off ([`super::one_shot`]), and what the app reads about the core: the core setting
//! ([`CoreSettings`]) and its readiness.
//!
//! A judgment ([`SupervisorCore::decide`]) is one fresh run with no tools and no history. A
//! harness with no documented tools-off mode is [`ONE_SHOT_UNAVAILABLE`] with its reason, never
//! run with its tools on. The supervisor's conversations, and whether a goal is finished, run in
//! its pane sessions ([`super::messages`]), never here. A core that cannot run is reported with
//! its reason; only the owner's configured fallback takes its place.
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::one_shot::{InstalledHarnesses, Judgment, OneShot, RunFailure};
use super::SupervisorRuntime;
use crate::archive::write_private_file;
use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::usage::{ModelCall, TokenUsage};

pub use super::one_shot::ONE_SHOT_UNAVAILABLE;

/// The `hub_meta` key of [`CoreSettings`].
pub const CORE_SETTINGS_KEY: &str = "supervisor_core";
/// The `hub_meta` key of the owner's program per harness id.
const HARNESS_BINS_KEY: &str = "supervisor_harness_bins";
pub const CORE_STOPPED: &str = "CORE_STOPPED";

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

/// `settings` with each harness named by its host harness id
/// ([`ferryx_hub_proto::harness::host_harness`]), the id the owner's programs are kept under.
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

/// The owner's program per harness id.
pub async fn owner_bins(pool: &SqlitePool) -> Result<BTreeMap<String, String>> {
    Ok(read_meta(pool, HARNESS_BINS_KEY).await?.unwrap_or_default())
}

/// The program `harness` runs as here: the owner's own for it, else the one installed on this
/// computer; `None` when there is neither. Nothing is downloaded.
pub async fn owner_program(pool: &SqlitePool, harness: &str) -> Result<Option<String>> {
    if let Some(program) = owner_bins(pool).await?.remove(harness) {
        return Ok(Some(program));
    }
    let harness = harness.to_owned();
    let installed =
        crate::running_bot::spawn_blocking(move || super::one_shot::installed_program(&harness))
            .await
            .map_err(|error| HubError::message(format!("the program lookup: {error}")))?;
    Ok(installed.map(|path| path.to_string_lossy().into_owned()))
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
    /// One judgment in a fresh run, with no history and no tools, within `deadline`.
    async fn decide(&self, prompt: &str, deadline: Duration) -> Result<String>;
    /// Whether the core can take a turn, and why not.
    async fn readiness(&self) -> Result<CoreStatus>;
}

/// A judgment that did not produce a verdict.
struct Failure {
    code: &'static str,
    reason: String,
    /// The run met a used-up quota or an offer to spend.
    limited: bool,
    /// Why, as a short safe text for the call log; `None` when the reason may carry secrets.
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

    fn unavailable(why: String) -> Self {
        Self {
            code: ONE_SHOT_UNAVAILABLE,
            note: Some(why.clone()),
            reason: why,
            limited: false,
        }
    }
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

    /// What the run reported it used.
    fn used(&mut self, usage: TokenUsage) {
        if let Some(call) = self.call.as_mut() {
            call.usage = usage;
        }
    }

    fn outcome(failed: Option<&Failure>) -> &'static str {
        match failed {
            None => "ok",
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
    runner: Arc<dyn OneShot>,
    runtime: Arc<SupervisorRuntime>,
    cwd: String,
}

impl AgentCore {
    pub fn new(
        pool: SqlitePool,
        runner: Arc<dyn OneShot>,
        runtime: Arc<SupervisorRuntime>,
        cwd: String,
    ) -> Self {
        Self {
            pool,
            runner,
            runtime,
            cwd,
        }
    }

    /// The folder a judgment starts in.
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
        }
    }

    /// The saved core choice, each harness named by its host harness id.
    pub async fn settings(&self) -> Result<CoreSettings> {
        load_settings(&self.pool)
            .await?
            .map(for_host)
            .ok_or_else(|| stopped("no core harness is configured"))
    }

    /// The guard every judgment passes before it starts: `Err(why)` when a stop, a limit or a
    /// fence holds it, else the model its goal's lane is pinned to, if any.
    async fn guarded(&self, harness: &str) -> Result<std::result::Result<Option<String>, String>> {
        let goal = current_goal();
        let goal = goal.as_deref();
        if let Some(why) = crate::spend_guard::hold(&self.pool, harness, goal).await? {
            return Ok(Err(why));
        }
        crate::spend_guard::model_for(&self.pool, goal, harness, &[]).await
    }

    /// Keeps why no core could do a check, or with `None` that one ran for it.
    async fn note_check(&self, missed: Option<&str>) {
        if let Err(error) = crate::spend_guard::note_check(&self.pool, missed).await {
            tracing::warn!(%error, "whether a check was done was not kept");
        }
    }

    /// Reads a failed run on `harness` for a spend signal. Returns whether it was one.
    async fn observe_failed(&self, harness: &str, message: &str) -> bool {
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
    async fn observe_succeeded(&self, met_limit: bool) {
        let Some(goal) = current_goal() else {
            return;
        };
        let observed = crate::spend_guard::observe_success(&self.pool, &goal, met_limit);
        if let Err(error) = observed.await {
            tracing::warn!(%error, "the quota block of a lane was not lifted");
        }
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

    /// One judgment on `choice` with every tool off. Its usage goes to the call log and to the
    /// day's usage; a harness with no tools-off mode is no model call.
    async fn judge_on(
        &self,
        choice: &CoreChoice,
        prompt: &str,
        deadline: tokio::time::Instant,
        log: &mut CallLog,
    ) -> std::result::Result<String, Failure> {
        let judged = self
            .runner
            .run(Judgment {
                harness: &choice.harness,
                model: choice.model.as_deref(),
                prompt,
                cwd: &self.cwd,
                deadline,
            })
            .await;
        let usage = match &judged {
            Ok(answer) => Some(answer.usage.clone()),
            Err(RunFailure::Failed { usage, .. }) => Some(usage.clone()),
            Err(_) => None,
        };
        if let Some(total) = usage.as_ref().and_then(|usage| usage.total) {
            let run_id = uuid::Uuid::new_v4().to_string();
            if let Err(error) = super::usage_limits::record_usage(&self.pool, &run_id, total).await
            {
                tracing::warn!(%error, "the judgment's usage was not recorded");
            }
        }
        if let Some(usage) = usage {
            log.used(usage);
        }
        match judged {
            Ok(answer) => Ok(answer.text),
            Err(RunFailure::Unavailable(why)) => {
                log.call = None;
                Err(Failure::unavailable(format!(
                    "{ONE_SHOT_UNAVAILABLE}: {why}"
                )))
            }
            Err(RunFailure::TimedOut) => Err(Failure::timed_out()),
            Err(RunFailure::Failed { note, message, .. }) => Err(Failure {
                limited: self.observe_failed(&choice.harness, &message).await,
                note: Some(format!("{note}: {message}")),
                ..Failure::before(message)
            }),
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
        // A harness with no tools-off mode fails every retry the same way until the owner
        // chooses another one.
        let mut lasting = false;
        let mut code = ONE_SHOT_UNAVAILABLE;
        for choice in std::iter::once(&settings.core).chain(settings.fallback.as_ref()) {
            let role = crate::usage::current_role().unwrap_or("decision");
            let mut log = self.call_log(role, prompt);
            log.ran_on(choice);
            let outcome = match self.admit(choice, &mut log).await {
                Ok(admitted) => {
                    log.ran_on(&admitted);
                    self.judge_on(&admitted, prompt, deadline, &mut log).await
                }
                Err(failed) => {
                    refused = true;
                    Err(failed)
                }
            };
            let failed = outcome.as_ref().err();
            log.failed_because(failed.and_then(|failed| failed.note.as_deref()));
            log.end(CallLog::outcome(failed)).await;
            match outcome {
                Ok(text) => {
                    self.note_check(None).await;
                    self.observe_succeeded(refused).await;
                    return Ok(text);
                }
                Err(failed) => {
                    // A limit its own run met leaves the check undone like one met before it.
                    refused |= failed.limited;
                    lasting |= failed.code == ONE_SHOT_UNAVAILABLE;
                    reasons.push(format!("{}: {}", choice.harness, failed.reason));
                    if failed.code != ONE_SHOT_UNAVAILABLE {
                        code = failed.code;
                    }
                    if failed.code == TURN_TIMED_OUT {
                        break;
                    }
                }
            }
        }
        let why = reasons.join("; ");
        // A judgment has no reply to carry the reason to the owner: a limit, or a harness that
        // runs no judgment with its tools off, is kept for the owner's waiting lines.
        self.note_check((refused || lasting).then_some(why.as_str()))
            .await;
        Err(HubError::Agent {
            code,
            message: format!("the supervisor core cannot run: {why}"),
        })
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
    let mut bins = owner_bins(pool).await?;
    match program {
        Some(program) => bins.insert(harness.to_owned(), program),
        None => bins.remove(harness),
    };
    write_meta(pool, HARNESS_BINS_KEY, &bins).await
}

/// Writes the shipped core setting where the owner has none.
async fn write_default(pool: &SqlitePool) -> Result<()> {
    if load_settings(pool).await?.is_some() {
        return Ok(());
    }
    save_settings(pool, &shipped()?.settings).await
}

/// Starts one hub generation's core in `data_dir`, where its judgments run.
pub async fn start(
    pool: &SqlitePool,
    data_dir: &Path,
    runtime: Arc<SupervisorRuntime>,
) -> Result<()> {
    write_default(pool).await?;
    tokio::fs::create_dir_all(data_dir).await?;
    let runner = Arc::new(InstalledHarnesses::new(pool.clone()));
    let cwd = data_dir.to_string_lossy().into_owned();
    install(Arc::new(AgentCore::new(pool.clone(), runner, runtime, cwd)));
    Ok(())
}

/// Removes the core of the generation whose runtime is `runtime_id`; a judgment under way ends
/// with its caller, whose run is killed then. A newer generation's core stays.
pub fn stop(runtime_id: u64) {
    if installed().is_some_and(|core| core.runtime.id() == runtime_id) {
        CORE.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake_one_shot::{self, DataDir, FakeOneShot};
    use super::*;

    async fn agent(settings: CoreSettings) -> (AgentCore, Arc<FakeOneShot>, DataDir) {
        let data = DataDir::new();
        let pool = crate::storage::connect(&data.path().join("hub.db"))
            .await
            .expect("pool");
        save_settings(&pool, &settings).await.expect("settings");
        let runner = Arc::new(FakeOneShot::default());
        let core = AgentCore::new(
            pool,
            runner.clone(),
            SupervisorRuntime::new(),
            data.path().to_string_lossy().into_owned(),
        );
        (core, runner, data)
    }

    /// (role, outcome, error) of every recorded core call, oldest first.
    async fn recorded(core: &AgentCore) -> Vec<(String, String, Option<String>)> {
        sqlx::query_as("SELECT role, outcome, error FROM supervisor_model_calls ORDER BY id")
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

    /// Every judgment is a fresh run of its own on the configured harness, recorded once with
    /// the usage the harness reported.
    #[tokio::test]
    async fn a_judgment_is_one_fresh_run_whose_usage_is_recorded() {
        let (core, runner, _data) = agent(only("claude")).await;
        for prompt in ["first", "second"] {
            let verdict = core.decide(prompt, Duration::from_secs(5)).await.unwrap();
            assert_eq!(verdict, prompt);
        }
        let asked = runner.asked();
        assert_eq!(asked.len(), 2);
        assert!(asked.iter().all(|judgment| judgment.harness == "claude"));
        let tokens: Vec<Option<i64>> =
            sqlx::query_scalar("SELECT total_tokens FROM supervisor_model_calls ORDER BY id")
                .fetch_all(&core.pool)
                .await
                .expect("usage");
        assert_eq!(tokens, [Some(5), Some(6)]);
        assert_eq!(
            recorded(&core).await,
            [
                ("decision".into(), "ok".into(), None),
                ("decision".into(), "ok".into(), None)
            ]
        );
    }

    /// A harness with no tools-off mode never runs a judgment: the typed refusal says why, it is
    /// kept for the owner's waiting lines, and it is no model call. The fallback answers instead.
    #[tokio::test]
    async fn a_harness_without_a_tools_off_mode_never_judges() {
        let (core, runner, _data) = agent(only("codex")).await;
        runner.refuse("codex");
        let error = crate::usage::with_role(
            "owner_ingest",
            core.decide("judge", Duration::from_secs(5)),
        )
        .await
        .expect_err("no tools-off mode, no judgment");
        assert_eq!(error.code(), Some(ONE_SHOT_UNAVAILABLE));
        assert!(recorded(&core).await.is_empty());
        let notices = crate::spend_guard::waiting_notices(&core.pool)
            .await
            .unwrap();
        assert!(
            notices.iter().any(|(key, _)| key.starts_with("held-check")),
            "{notices:?}"
        );

        let (core, runner, _data) = agent(CoreSettings {
            core: choice("codex"),
            fallback: Some(choice("claude")),
        })
        .await;
        runner.refuse("codex");
        assert_eq!(
            core.decide("judge", Duration::from_secs(5)).await.unwrap(),
            "judge"
        );
        assert_eq!(runner.asked().len(), 2);
    }

    /// The reason a run failed is kept on its call row, where the owner reads it.
    #[tokio::test]
    async fn a_failed_judgment_keeps_the_reason_the_owner_reads() {
        let (core, runner, _data) = agent(only("claude")).await;
        runner.fail_runs();
        let judged =
            crate::usage::with_role("convergence", core.decide("p", Duration::from_secs(5)));
        assert!(judged.await.is_err());
        let calls = recorded(&core).await;
        assert_eq!(calls.len(), 1);
        let (_, outcome, error) = &calls[0];
        assert_eq!(outcome, "failed");
        let error = error.as_deref().expect("the reason is kept");
        let health = super::super::role_health::role(&core.pool, "convergence")
            .await
            .expect("health");
        assert_eq!(health.last_error.as_deref(), Some(error));
    }

    #[tokio::test]
    async fn a_judgment_over_the_usage_limit_does_not_start() {
        let (core, runner, _data) = agent(only("claude")).await;
        crate::supervisor::usage_limits::use_up_today(&core.pool).await;
        assert!(core.decide("judge", Duration::from_secs(5)).await.is_err());
        assert!(runner.asked().is_empty());
        assert!(recorded(&core).await.is_empty());
    }

    #[tokio::test]
    async fn a_judgment_past_its_deadline_is_a_timeout() {
        let (core, _, _data) = agent(only("claude")).await;
        let error = core
            .decide(fake_one_shot::HANG, Duration::ZERO)
            .await
            .expect_err("timeout");
        assert_eq!(error.code(), Some(TURN_TIMED_OUT));
        let calls = recorded(&core).await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "timeout");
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
            let (core, runner, _data) = fake_one_shot::core(&pool).await;
            if fails {
                runner.fail_runs();
            }
            let learned = core.decide(fake_one_shot::OVER_QUOTA, Duration::from_secs(5));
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
