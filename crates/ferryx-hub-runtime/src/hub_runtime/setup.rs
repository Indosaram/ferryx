//! Automatic supervisor setup: the one owner action that turns the bundled mhc engine on,
//! records the owner's setup choices, restarts the hub generation in-process so the engine is
//! installed (never the daemon, so PTY sessions stay up), creates the owner identity and maps
//! the requested projects. Every step is idempotent; the answer is the shared SetupStatus.
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};

use ferryx_hub::meta::mhc_profile::{MhcProfileConfig, ENABLE_KEY};
use ferryx_hub::meta::mhc_supervisor::{HealthState, SupervisorHealth};
use ferryx_hub::supervisor::setup::{self, EngineView};
use ferryx_hub::supervisor::SupervisorError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    start_generation, supervisor_launch, supervisor_view, Generation, HubStartError, HUB_TASKS,
};
use crate::remote::state::RemoteGatewayState;
pub use ferryx_daemon_client::hub_runtime::setup::SetupProject;

/// What one setup run does besides the steps it always takes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupRunRequest {
    #[serde(default)]
    pub import_memory: bool,
    #[serde(default)]
    pub projects: Vec<SetupProject>,
}

/// Why setup did not run. Each maps to one stable wire code.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("this daemon handed the hub over to its successor")]
    HandedOver,
    #[error("hub env file: {0}")]
    EnvFile(String),
    #[error("the Slack owner {0} is configured but its Slack team could not be resolved yet; run setup again once Slack answers")]
    SlackTeamUnresolved(String),
    /// Another machine holds the supervisor lease: setup runs on the holder only.
    #[error("{}", .0.message)]
    Standby(ferryx_hub::supervisor::request::RequestFailure),
    #[error("{0}")]
    Supervisor(#[from] SupervisorError),
    /// The supervisor runtime (mhc) was missing and could not be installed.
    #[error("the supervisor runtime (mhc) was not installed: {0}")]
    MhcInstall(String),
    /// Deterministic test/resume hook (`FERRYX_SETUP_STOP_AFTER`) halted setup after a step.
    #[error("setup stopped after step '{0}' as requested by FERRYX_SETUP_STOP_AFTER")]
    StoppedAfterStep(&'static str),
}

/// The wire code of [`SetupError::SlackTeamUnresolved`]: retryable, nothing was provisioned.
pub const SLACK_TEAM_UNRESOLVED: &str = "SLACK_TEAM_UNRESOLVED";

impl SetupError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::HandedOver => "INVALID_STATE",
            Self::EnvFile(_) => "STORAGE",
            Self::SlackTeamUnresolved(_) => SLACK_TEAM_UNRESOLVED,
            Self::Standby(_) => ferryx_hub::holder::SUPERVISOR_STANDBY,
            Self::Supervisor(error) => error.code(),
            Self::MhcInstall(_) => setup::MHC_INSTALL_FAILED,
            Self::StoppedAfterStep(_) => "SETUP_STOPPED_AFTER_STEP",
        }
    }
}

impl From<HubStartError> for SetupError {
    fn from(error: HubStartError) -> Self {
        match error {
            HubStartError::Unavailable => Self::Unavailable,
            HubStartError::HandedOver => Self::HandedOver,
            HubStartError::Storage(message) => Self::EnvFile(message),
            HubStartError::Standby {
                holder_machine_id,
                holder_label,
            } => Self::Standby(ferryx_hub::holder::standby_failure(
                holder_machine_id.as_deref(),
                holder_label.as_deref(),
            )),
        }
    }
}

/// The Slack owner, when this hub knows both halves of slack:<team>:<user>.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlackOwner {
    pub team: Option<String>,
    pub user: Option<String>,
}

/// The hub pool, and whether it is this daemon's live hub (whose generation setup may restart).
/// A standby is refused (SUPERVISOR_STANDBY naming the holder): its local hub is not the
/// supervisor, so setup, adoption and memory seeding happen on the holder only. A
/// parked hub is opened first.
pub async fn hub_pool(
    state: &RemoteGatewayState,
) -> Result<(ferryx_hub::goals::SqlitePool, bool), SetupError> {
    if let Some(refusal) = super::standby_refusal() {
        return Err(SetupError::Standby(refusal));
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some((pool, _)) = super::supervisor_ext(state).test_hub.read().clone() {
        return Ok((pool, false));
    }
    let _ = state;
    super::ensure_open().await;
    let (hub, _) = supervisor_view().ok_or(SetupError::Unavailable)?;
    Ok((hub.pool.clone(), true))
}

/// Runs blocking work (the env file reads and writes) on the blocking pool, never on an
/// async runtime thread.
async fn off_runtime<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, SetupError> {
    ferryx_hub::running_bot::spawn_blocking(ferryx_foundation::task::boxed_job(work))
        .await
        .map_err(|error| SetupError::EnvFile(format!("blocking task failed: {error}")))
}

/// Where setup reads and writes the engine flag: this user's hub env file and this process's
/// environment, or (tests) a given file and a given process value.
#[derive(Debug, Clone)]
pub enum HubEnv {
    Live,
    #[cfg(any(test, feature = "test-support"))]
    At {
        file: PathBuf,
        process: Option<String>,
    },
}

impl HubEnv {
    /// The env file entries as they are on disk now. Blocking.
    fn read(&self) -> BTreeMap<String, String> {
        match self {
            Self::Live => ferryx_hub::hub_env::read_file_env(),
            #[cfg(any(test, feature = "test-support"))]
            Self::At { file, .. } => read_env_at(file),
        }
    }

    /// This process's ENABLE_KEY, which may turn the engine off but never on.
    fn process(&self) -> Option<String> {
        match self {
            Self::Live => ferryx_hub::hub_env::process_setting(ENABLE_KEY),
            #[cfg(any(test, feature = "test-support"))]
            Self::At { process, .. } => process.clone(),
        }
    }

    /// Whether setup installs the supervisor runtime into this user's home (never for a test
    /// env file, which must not download anything).
    fn installs_runtime(&self) -> bool {
        matches!(self, Self::Live)
    }

    /// Directory holding this bot's resumable `<bot_home>/setup-state.json`, if known.
    fn setup_state_home(&self) -> Option<PathBuf> {
        match self {
            Self::Live => {
                let bot = super::hosted_bot_or_default();
                ferryx_hub::hub_env::home_dir()
                    .map(|home| ferryx_hub::supervisor_home::supervisor_home_in(&home, &bot))
            }
            #[cfg(any(test, feature = "test-support"))]
            Self::At { file, .. } => file.parent().map(Path::to_path_buf),
        }
    }

    /// Merges ENABLE_KEY=1 into the env file. Blocking.
    fn enable(&self) -> Result<(), SetupError> {
        let entries = BTreeMap::from([(ENABLE_KEY.to_owned(), "1".to_owned())]);
        let written = match self {
            Self::Live => ferryx_hub::hub_env::set_file_entries(&entries),
            #[cfg(any(test, feature = "test-support"))]
            Self::At { file, .. } => ferryx_hub::hub_env::write_merged(file, &entries),
        };
        written
            .map(drop)
            .map_err(|error| SetupError::EnvFile(error.to_string()))
    }
}

#[cfg(any(test, feature = "test-support"))]
fn read_env_at(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .map(|text| ferryx_hub::hub_env::parse_env_file(&text))
        .unwrap_or_default()
}

/// The engine as setup sees it: the env file read now (off the runtime threads), this
/// process's override, and this process's engine.
pub async fn engine_view(env: &HubEnv) -> Result<EngineView, SetupError> {
    let reader = env.clone();
    let shared = off_runtime(move || reader.read()).await?;
    let installed = ferryx_hub::meta::mhc_supervisor::installed();
    Ok(EngineView {
        enabled: EngineView::enabled_for(&shared, env.process().as_deref()),
        installed: installed.is_some(),
        health: installed.map(|engine| engine.health()),
    })
}

/// This OS account's name, the local:<account> owner when Slack does not name one.
pub fn local_account() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

/// Slack's own auth.test team, when a bot token is configured.
#[cfg(feature = "hub-slack")]
async fn slack_auth_team() -> Option<String> {
    ferryx_hub::chat::slack::bot_token()?;
    ferryx_hub::chat::slack_backfill::identity()
        .await
        .ok()
        .map(|bot| bot.team_id)
        .filter(|team| !team.is_empty())
}

#[cfg(not(feature = "hub-slack"))]
async fn slack_auth_team() -> Option<String> {
    None
}

/// The Slack owner of a configured owner_slack_id: the Slack team this hub has seen (stored
/// Slack sessions), else Slack's own auth.test. No configured user is no Slack owner.
async fn slack_owner_of(pool: &ferryx_hub::goals::SqlitePool, user: Option<String>) -> SlackOwner {
    let Some(user) = user else {
        return SlackOwner::default();
    };
    let team = match setup::known_slack_team(pool).await.ok().flatten() {
        Some(team) => Some(team),
        None => slack_auth_team().await,
    };
    SlackOwner {
        team,
        user: Some(user),
    }
}

/// The Slack owner of this daemon's hub launch ([`slack_owner_of`]).
async fn slack_owner(pool: &ferryx_hub::goals::SqlitePool) -> SlackOwner {
    let user = supervisor_launch().and_then(|launch| launch.config.owner_slack_id.clone());
    slack_owner_of(pool, user).await
}

/// Moves this installation's `local:<account>` owner identity to the Slack owner when the hub
/// knows both halves of `slack:<team>:<user>`
/// ([`ferryx_hub::supervisor::rekey_local_owner`]). Returns the moved identity.
async fn rekey_owner(
    pool: &ferryx_hub::goals::SqlitePool,
    slack: &SlackOwner,
) -> Result<Option<ferryx_hub::supervisor::SupervisorIdentity>, SupervisorError> {
    let (team, user) = (slack.team.as_deref(), slack.user.as_deref());
    let rekeyed = ferryx_hub::supervisor::rekey_local_owner(pool, team, user).await?;
    if let Some(identity) = &rekeyed {
        tracing::info!(
            supervisor_id = %identity.supervisor_id,
            owner = %identity.owner_principal,
            "the local supervisor owner moved to the Slack owner"
        );
    }
    Ok(rekeyed)
}

/// Runs at the start of every hub generation: an installation set up before the hub knew its
/// Slack owner has a `local:<account>` identity that no Slack message matches, and it moves to
/// the configured Slack owner here, without an owner action ([`rekey_owner`]). Slack is only
/// asked for its team (auth.test) when such an identity exists.
pub async fn rekey_owner_on_start(
    pool: ferryx_hub::goals::SqlitePool,
    owner_slack_id: Option<String>,
) {
    if owner_slack_id.is_none() {
        return;
    }
    let local_owner = match ferryx_hub::supervisor::identities(&pool).await {
        Ok(owners) => match owners.as_slice() {
            [only] => only.owner_principal.starts_with(setup::LOCAL_OWNER_PREFIX),
            _ => false,
        },
        Err(error) => {
            tracing::warn!(%error, "the supervisor owner was not read; the next hub start retries the Slack owner move");
            return;
        }
    };
    if !local_owner {
        return;
    }
    let slack = slack_owner_of(&pool, owner_slack_id).await;
    if let Err(error) = rekey_owner(&pool, &slack).await {
        tracing::warn!(%error, "the local supervisor owner did not move to the Slack owner; the next hub start retries it");
    }
}

/// Restarts this daemon's hub generation when one runs (see [`restart_if_running`]). Returns
/// whether it restarted. Never restarts the daemon or touches a PTY.
async fn restart_generation() -> Result<bool, SetupError> {
    let (Some((_, running)), Some(launch)) = (supervisor_view(), supervisor_launch()) else {
        return Err(SetupError::Unavailable);
    };
    if HUB_TASKS.is_retired() {
        return Err(SetupError::HandedOver);
    }
    restart_if_running(&running, || start_generation(&running, &launch)).await
}

/// Ends the running generation and starts a fresh one with start, as control stop then start
/// do, but without leaving the persisted stopped flag set. A hub the owner stopped stays
/// stopped (false): setup reports `restart_required` instead of starting it.
async fn restart_if_running<F, Fut>(
    running: &tokio::sync::Mutex<Option<Generation>>,
    start: F,
) -> Result<bool, SetupError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<bool, HubStartError>>,
{
    let Some(previous) = running.lock().await.take() else {
        return Ok(false);
    };
    previous.end().await;
    start().await?;
    Ok(true)
}

/// The installation's owner identity: the existing one (moved from `local:<account>` to the
/// Slack owner when both halves of the Slack owner are known now, see [`rekey_owner`]), else a
/// new one for the Slack owner (when both team and user are known) or the local account. A
/// configured Slack owner whose team is not known yet is refused, never provisioned as the local
/// account: that identity would never match the owner's Slack messages.
async fn ensure_owner(
    pool: &ferryx_hub::goals::SqlitePool,
    slack: &SlackOwner,
    account: &str,
) -> Result<ferryx_hub::supervisor::SupervisorIdentity, SetupError> {
    if let Some(rekeyed) = rekey_owner(pool, slack).await? {
        return Ok(rekeyed);
    }
    if let Some(existing) = ferryx_hub::supervisor::identities(pool)
        .await?
        .into_iter()
        .next()
    {
        return Ok(existing);
    }
    if let (Some(user), None) = (&slack.user, &slack.team) {
        return Err(SetupError::SlackTeamUnresolved(user.clone()));
    }
    let principal =
        setup::default_owner_principal(slack.team.as_deref(), slack.user.as_deref(), account);
    Ok(ferryx_hub::supervisor::provision_identity(pool, &principal).await?)
}

/// Maps each requested checkout on this host the way ferryx-cli supervisor setup resolves a
/// local one. A path that is not a git checkout is refused on its own; the rest still map.
async fn map_projects(
    pool: &ferryx_hub::goals::SqlitePool,
    supervisor_id: &str,
    projects: Vec<SetupProject>,
) -> Vec<Value> {
    let host = ferryx_hub::agent_control::LOCAL_HOST_ID;
    let mut results = Vec::with_capacity(projects.len());
    for project in projects {
        let path = project.path.clone();
        let resolved = ferryx_hub::running_bot::spawn_blocking(ferryx_foundation::task::boxed_job(
            move || crate::cli::supervisor_goal::local_project_mapping(&path),
        ))
        .await
        .unwrap_or_else(|error| Err(("INTERNAL", error.to_string())));
        let (repo_identity, git_common_dir) = match resolved {
            Ok(mapping) => mapping,
            Err((code, message)) => {
                results.push(
                    json!({ "path": project.path, "ok": false, "code": code, "message": message }),
                );
                continue;
            }
        };
        let name = match project.name.trim() {
            "" => Path::new(&git_common_dir)
                .parent()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| repo_identity.clone()),
            name => name.to_owned(),
        };
        let mapped = async {
            let created =
                ferryx_hub::supervisor::create_project(pool, supervisor_id, &name, &repo_identity)
                    .await?;
            ferryx_hub::supervisor::bind_project_host(
                pool,
                &created.project_id,
                host,
                &git_common_dir,
            )
            .await?;
            Ok::<_, SupervisorError>(created)
        }
        .await;
        results.push(match mapped {
            Ok(created) => json!({
                "path": project.path,
                "ok": true,
                "projectId": created.project_id,
                "name": created.name,
                "repoIdentity": created.repo_identity,
                "gitCommonDir": git_common_dir,
            }),
            Err(error) => json!({ "path": project.path, "ok": false, "code": error.code(), "message": error.to_string() }),
        });
    }
    results
}

fn setup_step_specs(installs_runtime: bool) -> Vec<setup::SetupStepSpec> {
    let mut specs = vec![
        setup::SetupStepSpec::new("provision_owner").with_consumers(["map_projects"]),
        setup::SetupStepSpec::new("enable_engine"),
        setup::SetupStepSpec::new("setup_flags"),
        setup::SetupStepSpec::new("map_projects"),
    ];
    if installs_runtime {
        specs.push(setup::SetupStepSpec::new("ensure_runtime"));
    }
    specs.push(setup::SetupStepSpec::new("restart_generation"));
    specs
}

fn load_setup_state_opt(state_home: Option<&Path>) -> setup::SetupState {
    let Some(dir) = state_home else {
        return setup::SetupState::default();
    };
    match setup::SetupState::load_in(dir) {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(%error, path = %dir.display(), "setup-state.json could not be read; starting fresh");
            setup::SetupState::default()
        }
    }
}

fn save_setup_state_opt(state_home: Option<&Path>, state: &setup::SetupState) {
    let Some(dir) = state_home else {
        return;
    };
    if let Err(error) = state.save_atomic_in(dir) {
        tracing::warn!(%error, path = %dir.display(), "setup-state.json was not saved");
    }
}

/// The setup run over an explicit pool and hub env. restart is false for a hub that is not
/// this daemon's live one (tests, the desktop-independent CLI), whose generation cannot be
/// restarted from here; a live hub the owner stopped is not restarted either. engine is the
/// health of the engine installed in the running generation, if any.
///
/// The owner is resolved first, so a refusal (a Slack owner whose team is not known yet)
/// changes nothing. The owner and projects are written before the generation restarts, so
/// the new generation's first Ready already finds them. There is no cutover step: a legacy
/// installation is converted when its hub generation starts. An engine that is already Ready
/// sees no new Ready transition, so the answer's `seedDue` tells the caller to seed owner
/// memory with that engine.
pub async fn run_setup_on(
    pool: &ferryx_hub::goals::SqlitePool,
    env: &HubEnv,
    request: SetupRunRequest,
    slack: &SlackOwner,
    account: &str,
    restart: bool,
    engine: Option<SupervisorHealth>,
) -> Result<Value, SetupError> {
    let state_home = env.setup_state_home();
    let specs = setup_step_specs(env.installs_runtime());
    let mut resume_state = {
        let dir = state_home.clone();
        off_runtime(move || load_setup_state_opt(dir.as_deref())).await?
    };
    let pending = setup::steps_to_run(&specs, &resume_state);
    // When every step already finished in a prior run, a new invocation is a fresh idempotent
    // reconfiguration (e.g. adding new projects or toggling memory import), not a partial resume.
    let resuming_partial = !resume_state.completed_steps.is_empty() && !pending.is_empty();
    if !resuming_partial && !resume_state.completed_steps.is_empty() {
        resume_state.completed_steps.clear();
    }
    // Only for steps that do not depend on the request: a resumed run may carry other projects or
    // another memory choice than the one that stopped, so `setup_flags` and `map_projects`, both
    // safe to repeat, run every time.
    let should_run = |step: &str| !resuming_partial || pending.iter().any(|s| s == step);

    let identity = ensure_owner(pool, slack, account).await?;
    if should_run("provision_owner") {
        resume_state.record_intent("provision_owner", &identity.supervisor_id);
        resume_state.record_created("provision_owner", &identity.supervisor_id);
        resume_state.mark_completed("provision_owner");
        let (dir, snapshot) = (state_home.clone(), resume_state.clone());
        off_runtime(move || save_setup_state_opt(dir.as_deref(), &snapshot)).await?;
        if setup::stop_after_hook_matches("provision_owner") {
            return Err(SetupError::StoppedAfterStep("provision_owner"));
        }
    }
    // The env file is the active bot's: a request that lost its bot must not enable another's.
    if !super::admitted_is_hosted() {
        return Err(SetupError::Unavailable);
    }
    if should_run("enable_engine") {
        let writer = env.clone();
        off_runtime(move || {
            if MhcProfileConfig::enabled_in(&writer.read()) {
                Ok(())
            } else {
                writer.enable()
            }
        })
        .await??;
        resume_state.mark_completed("enable_engine");
        let (dir, snapshot) = (state_home.clone(), resume_state.clone());
        off_runtime(move || save_setup_state_opt(dir.as_deref(), &snapshot)).await?;
        if setup::stop_after_hook_matches("enable_engine") {
            return Err(SetupError::StoppedAfterStep("enable_engine"));
        }
    }
    setup::set_setup_flags(pool, Some(request.import_memory)).await?;
    super::mark_committed();
    resume_state.mark_completed("setup_flags");
    let (dir, snapshot) = (state_home.clone(), resume_state.clone());
    off_runtime(move || save_setup_state_opt(dir.as_deref(), &snapshot)).await?;
    if setup::stop_after_hook_matches("setup_flags") {
        return Err(SetupError::StoppedAfterStep("setup_flags"));
    }
    let projects = map_projects(pool, &identity.supervisor_id, request.projects).await;
    resume_state.mark_completed("map_projects");
    let (dir, snapshot) = (state_home.clone(), resume_state.clone());
    off_runtime(move || save_setup_state_opt(dir.as_deref(), &snapshot)).await?;
    if setup::stop_after_hook_matches("map_projects") {
        return Err(SetupError::StoppedAfterStep("map_projects"));
    }
    if env.installs_runtime() && should_run("ensure_runtime") {
        ensure_runtime(pool).await?;
        record_mhc_models(pool).await;
        resume_state.mark_completed("ensure_runtime");
        let (dir, snapshot) = (state_home.clone(), resume_state.clone());
        off_runtime(move || save_setup_state_opt(dir.as_deref(), &snapshot)).await?;
        if setup::stop_after_hook_matches("ensure_runtime") {
            return Err(SetupError::StoppedAfterStep("ensure_runtime"));
        }
    }
    // An engine this process turns off never installs: a restart would change nothing.
    let may_restart = restart && engine.is_none() && engine_view(env).await?.enabled;
    let mut restarted = false;
    let mut seed_due = false;
    if should_run("restart_generation") {
        match &engine {
            None if may_restart => restarted = restart_generation().await?,
            Some(health) if health.state == HealthState::Ready => seed_due = request.import_memory,
            _ => {}
        }
        resume_state.mark_completed("restart_generation");
        let (dir, snapshot) = (state_home.clone(), resume_state.clone());
        off_runtime(move || save_setup_state_opt(dir.as_deref(), &snapshot)).await?;
        if setup::stop_after_hook_matches("restart_generation") {
            return Err(SetupError::StoppedAfterStep("restart_generation"));
        }
    }
    let status = setup::setup_status(pool, engine_view(env).await?).await?;
    let mut answer = serde_json::to_value(status).unwrap_or(Value::Null);
    if let Some(fields) = answer.as_object_mut() {
        fields.insert("projectResults".into(), Value::Array(projects));
        fields.insert("restarted".into(), Value::Bool(restarted));
        fields.insert("seedDue".into(), Value::Bool(seed_due));
    }
    tracing::info!(restarted, "supervisor setup ran");
    Ok(answer)
}

/// Asks mhc which default model and fallback chain every hub turn runs on and records the
/// answer, so the setup status shows it (`mhcModels`) or names why mhc could not say
/// (`MHC_MODEL_UNRESOLVED`). The hub chooses no model of its own.
async fn record_mhc_models(pool: &ferryx_hub::goals::SqlitePool) {
    let outcome = ferryx_hub::model_policy::probe().await;
    match &outcome {
        Ok(models) => tracing::info!(
            default_model = %models.default_model,
            fallback = models.model_fallback,
            chain = ?models.fallback_chain,
            "mhc models resolved"
        ),
        Err(error) => tracing::warn!(%error, "mhc resolved no default model"),
    }
    if let Err(error) = ferryx_hub::model_policy::record(pool, &outcome).await {
        tracing::warn!(%error, "the mhc model probe was not recorded");
    }
}

/// Installs the pinned supervisor runtime when neither `FERRYX_HUB_MHC_BIN`, a bundled mhc nor an
/// installed one exists, and records the outcome so `hub setup --status` and `hub status` name a
/// failure as `MHC_INSTALL_FAILED`. A user's own mhc on PATH is left alone and not used by
/// setup's check: the hub prefers the pinned one it installs.
async fn ensure_runtime(pool: &ferryx_hub::goals::SqlitePool) -> Result<(), SetupError> {
    match crate::mhc_install::ensure().await {
        Ok(ensured) => {
            tracing::info!(?ensured, "supervisor runtime is in place");
            setup::record_mhc_install(pool, None).await?;
            Ok(())
        }
        Err(error) => {
            let reason = error.to_string();
            tracing::warn!(%reason, "supervisor runtime install failed");
            setup::record_mhc_install(pool, Some(&reason)).await?;
            Err(SetupError::MhcInstall(reason))
        }
    }
}

/// The upgrade path at hub start: an installation whose hub resolves no mhc at all, not even on
/// PATH, installs the pinned runtime once per process in the background. The engine and per-turn
/// children resolve mhc at each launch, so it takes effect without a restart. A PATH mhc is
/// looked up the way the hub launches it (`PATHEXT` on Windows, so `mhc.exe` counts). An attempt
/// cancelled with its generation (hub stop, handover) does not count as the one try: the
/// install removes its staging dir and the next generation tries again. Either way it then
/// records mhc's models ([`record_mhc_models`]).
pub async fn ensure_runtime_on_start(pool: ferryx_hub::goals::SqlitePool) {
    static TRIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    /// Clears [`TRIED`] unless the attempt ran to the end.
    struct Attempt(bool);
    impl Drop for Attempt {
        fn drop(&mut self) {
            if !self.0 {
                TRIED.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
    let resolves =
        ferryx_hub::running_bot::spawn_blocking(ferryx_foundation::task::boxed_job(|| {
            ferryx_hub::child_env::resolve_executable(&ferryx_hub::meta::supervisor::mhc_bin())
                .is_some()
        }))
        .await
        .unwrap_or(true);
    if resolves || TRIED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        record_mhc_models(&pool).await;
        return;
    }
    let mut attempt = Attempt(false);
    // The error is recorded for `hub status`; the hub keeps running without an engine.
    let _ = ensure_runtime(&pool).await;
    attempt.0 = true;
    record_mhc_models(&pool).await;
}

/// The generation's automatic setup task: on an engine transition to Ready it seeds owner memory
/// once when the owner opted in and no import finished yet. It waits on the engine's health
/// channel, never polls, and ends with the generation that spawned it.
pub async fn auto_setup(
    engine: ferryx_hub::meta::mhc_supervisor::MhcSupervisor,
    pool: ferryx_hub::goals::SqlitePool,
    state: std::sync::Arc<RemoteGatewayState>,
    home: PathBuf,
) {
    let health = engine.subscribe_health();
    let seeded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seed = || {
        let (pool, state, home) = (pool.clone(), std::sync::Arc::clone(&state), home.clone());
        let seeded = std::sync::Arc::clone(&seeded);
        async move {
            use std::sync::atomic::Ordering;
            if !seeded.load(Ordering::SeqCst) {
                // Seeded only once an import ran or had already finished; a skip (no owner
                // or memory import off at that moment) leaves it to the next Ready or setup run.
                seeded.store(seed_if_wanted(&pool, &state, home).await, Ordering::SeqCst);
            }
        }
    };
    on_each_ready(health, seed).await;
}

/// The loop of [`auto_setup`] over one engine health channel: runs on_ready on every
/// transition to Ready. Returns when the channel closes.
async fn on_each_ready<R, Fut>(
    mut health: tokio::sync::watch::Receiver<SupervisorHealth>,
    mut on_ready: R,
) where
    R: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut was_ready = false;
    loop {
        let ready = health.borrow_and_update().state == HealthState::Ready;
        if ready && !was_ready {
            on_ready().await;
        }
        was_ready = ready;
        if health.changed().await.is_err() {
            return;
        }
    }
}

/// Seeds owner memory when the owner opted in and no import finished yet with the current
/// session reader. Returns whether seeding is settled: an import ran, or one had already
/// finished with that reader.
async fn seed_if_wanted(
    pool: &ferryx_hub::goals::SqlitePool,
    state: &RemoteGatewayState,
    home: PathBuf,
) -> bool {
    let status = match setup::setup_status(pool, EngineView::default()).await {
        Ok(status) => status,
        Err(error) => {
            tracing::warn!(
                code = error.code(),
                "setup status was not read for memory seeding"
            );
            return false;
        }
    };
    match super::seed::seeded_with_current_reader(pool).await {
        Ok(true) => return true,
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                code = error.code(),
                "memory import state was not read for seeding"
            );
            return false;
        }
    }
    let (Some(owner), true) = (status.owner, status.memory_import.enabled) else {
        return false;
    };
    match super::seed::seed_owner_memory(pool, &owner.owner_principal, home).await {
        Ok(_) => {
            crate::remote::server::agent_control_service::publish_supervisor_changed(
                state,
                json!({ "setup": "memory" }),
            );
            true
        }
        Err(error) => {
            tracing::warn!(code = error.code(), "owner memory seeding failed");
            false
        }
    }
}

/// Adopts every adoptable legacy lane as the installation owner, each through the shared
/// supervisor request service exactly as one owner adopt request from caller does. One
/// refusal never fails the batch: it is listed with its code.
pub async fn supervisor_adopt_all(
    state: &RemoteGatewayState,
    caller: super::SupervisorCaller,
) -> Result<Value, SetupError> {
    let (pool, _) = hub_pool(state).await?;
    let lanes = setup::adoptable_lane_keys(&pool).await?;
    let mut adopted = Vec::new();
    let mut refused = Vec::new();
    for lane in lanes {
        let envelope = json!({
            "requestId": format!("adopt-all:{lane}"),
            "action": "adopt",
            "payload": { "laneKey": lane },
        });
        match super::supervisor_request(state, caller.clone(), envelope).await {
            Ok(_) => adopted.push(Value::String(lane)),
            Err(failure) => refused
                .push(json!({ "lane": lane, "code": failure.code, "message": failure.message })),
        }
    }
    tracing::info!(
        adopted = adopted.len(),
        refused = refused.len(),
        "legacy lanes adopted"
    );
    Ok(json!({ "adopted": adopted, "refused": refused }))
}

/// Serves one daemon `supervisorSetup` request from the desktop (or the owner's CLI).
pub async fn supervisor_setup(
    state: &std::sync::Arc<RemoteGatewayState>,
    request: crate::daemon::protocol::SupervisorSetupAction,
) -> Result<Value, SetupError> {
    supervisor_setup_local(state, super::SupervisorCaller::Desktop, request).await
}

/// [`supervisor_setup`] on this daemon's own hub only (never forwards), adopting as `caller`.
pub async fn supervisor_setup_local(
    state: &std::sync::Arc<RemoteGatewayState>,
    caller: super::SupervisorCaller,
    request: crate::daemon::protocol::SupervisorSetupAction,
) -> Result<Value, SetupError> {
    use crate::daemon::protocol::SupervisorSetupAction;
    match request {
        SupervisorSetupAction::Status => supervisor_setup_status(state).await,
        SupervisorSetupAction::Run {
            import_memory,
            projects,
        } => {
            supervisor_setup_run(
                state,
                SetupRunRequest {
                    import_memory,
                    projects,
                },
            )
            .await
        }
        SupervisorSetupAction::AdoptAll => supervisor_adopt_all(state, caller).await,
        SupervisorSetupAction::ProjectMemory => project_memory_switches(state).await,
        SupervisorSetupAction::SetProjectMemory {
            repo_identity,
            enabled,
        } => {
            let (pool, _) = hub_pool(state).await?;
            let known = ferryx_hub::supervisor::project_memory::project_switches(&pool)
                .await
                .map_err(SupervisorError::from)?
                .iter()
                .any(|switch| switch.repo_identity == repo_identity);
            if !known {
                return Err(SetupError::Supervisor(SupervisorError::NotFound {
                    kind: "project",
                    id: repo_identity,
                }));
            }
            ferryx_hub::supervisor::project_memory::set_injection(&pool, &repo_identity, enabled)
                .await
                .map_err(SupervisorError::from)?;
            super::mark_committed();
            tracing::info!(enabled, "project memory injection changed");
            // The same pool: a switch after the commit must not turn it into a failure.
            switches_of(&pool).await
        }
    }
}

/// `{projects: [{projectId, name, repoIdentity, enabled, items}]}`: every supervised project
/// with its "give my project decisions to agents" switch (off until the owner turns it on).
async fn project_memory_switches(state: &RemoteGatewayState) -> Result<Value, SetupError> {
    let (pool, _) = hub_pool(state).await?;
    switches_of(&pool).await
}

async fn switches_of(pool: &ferryx_hub::goals::SqlitePool) -> Result<Value, SetupError> {
    let switches = ferryx_hub::supervisor::project_memory::project_switches(pool)
        .await
        .map_err(SupervisorError::from)?;
    Ok(json!({ "projects": switches }))
}

/// The repository identity of the checkout that contains `cwd`, the way setup maps a project
/// (`local_project_mapping` of its top level). Runs git; call it off the async runtime.
fn repo_identity_of_dir(cwd: &str) -> Option<String> {
    let output = crate::util::no_window_command("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let top = String::from_utf8(output.stdout).ok()?;
    let top = top.trim_end_matches(['\r', '\n']);
    crate::cli::supervisor_goal::local_project_mapping(top)
        .ok()
        .map(|(identity, _)| identity)
}

/// The owner-notes block and the project picture for a new agent session in `cwd`, or None: no
/// hub open here (standby or none), not a git checkout of a supervised project, nothing to give,
/// or any failure. `session_id` is the asking pane's id on this computer, whose own row the
/// picture leaves out; an older hook sends none.
pub async fn agent_memory_block(
    state: &std::sync::Arc<RemoteGatewayState>,
    cwd: String,
    session_id: Option<String>,
) -> Option<String> {
    let asking = session_id.map(|id| {
        ferryx_hub::supervisor::panel_contract::SessionRef::new(
            &crate::remote::reference_chat::files::reference_host_id(),
            &id,
        )
    });
    // A parked hub is read on a short-lived connection: a session start never opens it.
    if super::hub_parked() {
        let pool = super::existing_pool(&super::parked_database()).await?;
        let block = memory_block_on(&pool, cwd, asking.as_ref(), None, PICTURE_BUDGET).await;
        ferryx_hub::storage::close_fully(&pool).await;
        return block;
    }
    let (pool, _) = hub_pool(state).await.ok()?;
    memory_block_on(
        &pool,
        cwd,
        asking.as_ref(),
        Some(Box::pin(super::panel_autonomy::raw_fleet_sessions(state))),
        PICTURE_BUDGET,
    )
    .await
}

/// How long a session start waits for the project picture, both measured from the start of
/// the request.
#[derive(Clone, Copy)]
struct PictureBudget {
    /// One deadline for the whole picture: the record gate, the git identity, the fleet and the
    /// record read all end by it; past it there is no picture.
    whole: std::time::Duration,
    /// The fleet read's earlier cut-off (never later than `whole`), so a slow fleet leaves the
    /// record read time to serve the record lines alone.
    fleet: std::time::Duration,
}

const PICTURE_BUDGET: PictureBudget = PictureBudget {
    whole: std::time::Duration::from_millis(200),
    fleet: std::time::Duration::from_millis(150),
};

/// The fleet read a project picture lists the project's sessions from.
type PictureFleet<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Vec<ferryx_hub::supervisor::panel_contract::FleetSession>>
            + Send
            + 'a,
    >,
>;

/// [`agent_memory_block`] read from `pool`. `asking` is the session the block is for, left out
/// of the picture's session lines. `fleet` is the running hub's fleet read, `None` for
/// a parked hub, whose picture then carries the record only. The picture's reads share one
/// deadline, `budget.whole` from the call; the owner notes keep waiting as they always have.
async fn memory_block_on(
    pool: &ferryx_hub::goals::SqlitePool,
    cwd: String,
    asking: Option<&ferryx_hub::supervisor::panel_contract::SessionRef>,
    fleet: Option<PictureFleet<'_>>,
    budget: PictureBudget,
) -> Option<String> {
    use ferryx_hub::supervisor::project_memory;
    let start = tokio::time::Instant::now();
    let deadline = start + budget.whole;
    let fleet_deadline = start + budget.fleet.min(budget.whole);
    let notes_on = project_memory::any_injection_enabled(pool)
        .await
        .unwrap_or(false);
    // Nothing is switched on and no project has a record entry (the default): no git call per
    // session start. Only the picture needs this read, so it counts against its deadline.
    if !notes_on {
        match tokio::time::timeout_at(deadline, project_memory::any_open_record(pool)).await {
            Ok(Ok(true)) => {}
            Ok(_) => return None,
            Err(_) => {
                tracing::warn!("project picture record gate read timed out");
                return None;
            }
        }
    }
    let identity = async {
        let read =
            ferryx_foundation::blocking::run_blocking(move || Ok(repo_identity_of_dir(&cwd)));
        if notes_on {
            // The owner notes need the identity too and have always waited for it; the picture
            // checks its deadline once the identity is in.
            return read.await.ok().flatten();
        }
        match tokio::time::timeout_at(deadline, read).await {
            Ok(identity) => identity.ok().flatten(),
            Err(_) => {
                tracing::warn!("project picture git identity read timed out");
                None
            }
        }
    };
    let fleet = async {
        let fleet = fleet?;
        match tokio::time::timeout_at(fleet_deadline, fleet).await {
            Ok(sessions) => Some(sessions),
            Err(_) => {
                tracing::warn!("project picture fleet read timed out; record lines only");
                None
            }
        }
    };
    let (identity, fleet) = tokio::join!(identity, fleet);
    let identity = identity?;
    let notes = async {
        if !notes_on {
            return None;
        }
        match project_memory::agent_memory_block(pool, &identity).await {
            Ok(block) => block,
            Err(error) => {
                tracing::warn!(%error, "project memory block was not read");
                None
            }
        }
    };
    let picture = async {
        // A record read that starts past the deadline is not started at all, however fast it
        // might be.
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!("project picture deadline passed before the record read");
            return None;
        }
        let read =
            project_memory::session_project_picture(pool, &identity, fleet.as_deref(), asking);
        match tokio::time::timeout_at(deadline, read).await {
            Ok(Ok(picture)) => picture,
            Ok(Err(error)) => {
                tracing::warn!(code = error.code(), "project picture was not read");
                None
            }
            Err(_) => {
                tracing::warn!("project picture record read timed out");
                None
            }
        }
    };
    let (notes, picture) = tokio::join!(notes, picture);
    match (notes, picture) {
        (Some(notes), Some(picture)) => Some(format!("{notes}\n\n{picture}")),
        (notes, picture) => notes.or(picture),
    }
}

/// The snapshot's `setup` field: the SetupStatus, or null when it cannot be read.
pub async fn snapshot_setup(pool: &ferryx_hub::goals::SqlitePool) -> Value {
    let engine = match engine_view(&HubEnv::Live).await {
        Ok(engine) => engine,
        Err(error) => {
            tracing::warn!(
                code = error.code(),
                "supervisor setup engine view was not read"
            );
            return Value::Null;
        }
    };
    match setup::setup_status(pool, engine).await {
        Ok(status) => serde_json::to_value(status).unwrap_or(Value::Null),
        Err(error) => {
            tracing::warn!(code = error.code(), "supervisor setup status was not read");
            Value::Null
        }
    }
}

/// The shared SetupStatus of this installation. Reads only.
pub async fn supervisor_setup_status(state: &RemoteGatewayState) -> Result<Value, SetupError> {
    let (pool, _) = hub_pool(state).await?;
    let status = setup::setup_status(&pool, engine_view(&HubEnv::Live).await?).await?;
    super::admitted_is_hosted();
    Ok(serde_json::to_value(status).unwrap_or(Value::Null))
}

/// Runs setup for the owner and returns the fresh SetupStatus (plus projectResults and
/// restarted). The Supervisor views are told to refetch.
pub async fn supervisor_setup_run(
    state: &std::sync::Arc<RemoteGatewayState>,
    request: SetupRunRequest,
) -> Result<Value, SetupError> {
    let (pool, live) = hub_pool(state).await?;
    let slack = if live {
        slack_owner(&pool).await
    } else {
        SlackOwner::default()
    };
    let installed = if live {
        ferryx_hub::meta::mhc_supervisor::installed()
    } else {
        None
    };
    let health = installed.as_ref().map(|engine| engine.health());
    let answer = run_setup_on(
        &pool,
        &HubEnv::Live,
        request,
        &slack,
        &local_account(),
        live,
        health,
    )
    .await?;
    if let (Some(_), true) = (installed, answer["seedDue"] == true) {
        // The engine was already Ready, so its generation's task saw no new Ready: seed here,
        // off the request path (once; a finished import makes this a no-op). It joins the
        // running generation's tasks, so a lease stand-down or `hub stop` ends it; with no
        // generation running there is no engine to seed and nothing is spawned.
        if let Some((_, running)) = supervisor_view() {
            if let Some(generation) = running.lock().await.as_mut() {
                let state = std::sync::Arc::clone(state);
                let pool = pool.clone();
                let task = ferryx_foundation::task::spawn(async move {
                    seed_if_wanted(&pool, &state, super::home_dir()).await;
                });
                HUB_TASKS.track(&task);
                generation.tasks.push(task);
            }
        }
    }
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "setup": "run" }),
    );
    Ok(answer)
}

pub const HUB_SETUP_USAGE: &str =
    "ferryx hub setup [--import-memory] [--project <path>]... [--json] | ferryx hub setup --status [--json]";

#[derive(Debug, Clone, PartialEq, Eq)]
struct HubSetupArgs {
    status: bool,
    json: bool,
    request: SetupRunRequest,
}

fn parse_hub_setup(args: &[String]) -> Result<HubSetupArgs, String> {
    let mut parsed = HubSetupArgs {
        status: false,
        json: false,
        request: SetupRunRequest::default(),
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--status" => parsed.status = true,
            "--json" => parsed.json = true,
            "--import-memory" => parsed.request.import_memory = true,
            "--project" => match rest
                .next()
                .filter(|path| !path.starts_with("--") && !path.trim().is_empty())
            {
                Some(path) => parsed.request.projects.push(SetupProject {
                    name: String::new(),
                    path: path.clone(),
                }),
                None => return Err(format!("--project needs a path\nusage: {HUB_SETUP_USAGE}")),
            },
            other => {
                return Err(format!(
                    "unknown argument {other}\nusage: {HUB_SETUP_USAGE}"
                ))
            }
        }
    }
    if parsed.status && (parsed.request.import_memory || !parsed.request.projects.is_empty()) {
        return Err(format!(
            "--status takes no setup choices\nusage: {HUB_SETUP_USAGE}"
        ));
    }
    Ok(parsed)
}

/// Through the running daemon when it serves setup; None when no daemon (or an older one)
/// answers, so the caller sets up the hub database directly.
async fn setup_via_daemon(
    action: crate::daemon::protocol::SupervisorSetupAction,
) -> Option<Result<Value, (String, String)>> {
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
    let mutates = !matches!(
        action,
        crate::daemon::protocol::SupervisorSetupAction::Status
    );
    let request = DaemonRequest::SupervisorSetup {
        request: action,
        supervisor_id: crate::cli::supervisor_bots::named_bot().map(|bot| bot.to_string()),
    };
    match crate::cli::supervisor_goal::exchange_once(
        super::SUPERVISOR_SETUP_CAPABILITY,
        request,
        mutates,
    )
    .await
    {
        Ok(DaemonResponse::SupervisorSetupOk { value }) => Some(Ok(value)),
        Ok(DaemonResponse::Error { message, code, .. }) => {
            Some(Err((code.unwrap_or_else(|| "INTERNAL".into()), message)))
        }
        Ok(other) => Some(Err((
            "INTERNAL".into(),
            format!("unexpected daemon response: {other:?}"),
        ))),
        Err((value, _)) => match value["code"].as_str() {
            Some("NOT_FOUND" | "UNSUPPORTED") => None,
            code => Some(Err((
                code.unwrap_or("INTERNAL").to_owned(),
                value["message"].as_str().unwrap_or_default().to_owned(),
            ))),
        },
    }
}

/// Setup over the hub database this user's hub opens, without a daemon: the env file and the
/// owner, projects and choices are written; the engine starts with the next hub generation.
async fn setup_locally(args: &HubSetupArgs) -> Result<Value, (String, String)> {
    let fail = |error: SetupError| (error.code().to_owned(), error.to_string());
    let hosted = super::read_hosted_bot().await;
    let Some(bot) = hosted.bot().cloned() else {
        let refusal = super::not_hosted_failure(
            &ferryx_hub::supervisor_home::SupervisorId::default(),
            &hosted,
        );
        return Err((refusal.code, refusal.message));
    };
    let config = super::load_hub_config_for(&bot)
        .map_err(|error| ("INVALID_REQUEST".to_owned(), format!("hub config: {error}")))?;
    let path = config
        .database_path
        .clone()
        .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&bot));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            (
                "STORAGE".to_owned(),
                format!("cannot create {}: {error}", parent.display()),
            )
        })?;
    }
    let pool = ferryx_hub::storage::connect(&path)
        .await
        .map_err(|error| ("STORAGE".to_owned(), error.to_string()))?;
    let answer = if args.status {
        match engine_view(&HubEnv::Live).await {
            Ok(engine) => setup::setup_status(&pool, engine)
                .await
                .map(|status| serde_json::to_value(status).unwrap_or(Value::Null))
                .map_err(|error| fail(error.into())),
            Err(error) => Err(fail(error)),
        }
    } else {
        let slack = slack_owner_of(&pool, config.owner_slack_id.clone()).await;
        run_setup_on(
            &pool,
            &HubEnv::Live,
            args.request.clone(),
            &slack,
            &local_account(),
            false,
            None,
        )
        .await
        .map_err(fail)
    };
    pool.close().await;
    answer
}

fn print_human(value: &Value) {
    let text = |key: &str| value[key].as_str().unwrap_or("-").to_owned();
    println!("next action      {}", text("nextAction"));
    println!(
        "engine           enabled={} installed={} state={}",
        value["engineEnabled"],
        value["engineInstalled"],
        text("engineState")
    );
    if value["supervisorHealthy"] == false {
        println!("engine calls     failing: the supervisor answers nothing until they recover");
    }
    if let Some(fault) = value["engineFault"].as_object() {
        println!(
            "engine fault     {} {}",
            fault["code"].as_str().unwrap_or(""),
            fault["message"].as_str().unwrap_or("")
        );
    }
    if let Some(fault) = value["mhcInstall"].as_object() {
        println!(
            "mhc install      {} {}",
            fault["code"].as_str().unwrap_or(""),
            fault["message"].as_str().unwrap_or("")
        );
    }
    match value["mhcModels"]["models"].as_object() {
        Some(models) => {
            let chain: Vec<&str> = models["fallbackChain"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            println!(
                "mhc model        {} (from mhc's configuration)",
                models["defaultModel"].as_str().unwrap_or("-")
            );
            println!(
                "mhc fallback     {} {}",
                if models["modelFallback"] == true {
                    "on"
                } else {
                    "off"
                },
                if chain.is_empty() {
                    "(mhc's built-in chain)".to_owned()
                } else {
                    chain.join(" -> ")
                }
            );
        }
        None => println!(
            "mhc model        {}",
            value["mhcModels"]["error"]
                .as_str()
                .unwrap_or("not probed yet")
        ),
    }
    for key in value["retiredModelKeys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        println!("retired env key  {key}: ignored, models come from mhc; delete it from the hub env file");
    }
    println!(
        "owner            {}",
        value["owner"]["ownerPrincipal"]
            .as_str()
            .unwrap_or("(none)")
    );
    println!("projects         {}", value["projects"]);
    println!(
        "intake           unified={} legacy={}",
        value["intake"]["unifiedOpen"],
        value["intake"]["legacy"].as_str().unwrap_or("-")
    );
    println!(
        "memory import    enabled={} sessions={} turns={}",
        value["memoryImport"]["enabled"],
        value["memoryImport"]["sessions"],
        value["memoryImport"]["turns"]
    );
    println!("adoptable lanes  {}", value["adoptable"]);
    for result in value["projectResults"].as_array().into_iter().flatten() {
        match result["ok"].as_bool() {
            Some(true) => println!(
                "mapped           {} -> {}",
                result["path"].as_str().unwrap_or(""),
                result["repoIdentity"].as_str().unwrap_or("")
            ),
            _ => println!(
                "refused          {} {}: {}",
                result["path"].as_str().unwrap_or(""),
                result["code"].as_str().unwrap_or(""),
                result["message"].as_str().unwrap_or("")
            ),
        }
    }
}

/// Renders a structured [`ferryx_hub::readiness::PreflightReport`] into human-readable
/// `✔ / ⚠ / ✖ / Why / Fix / Then run / Log` diagnostics.
pub fn format_preflight_report(
    report: &ferryx_hub::readiness::PreflightReport,
    log_path: Option<&Path>,
) -> String {
    use ferryx_hub::readiness::PreflightStatus;
    let mut out = String::new();
    for check in &report.checks {
        let icon = match check.status {
            PreflightStatus::Ok => "✔",
            PreflightStatus::Warn => "⚠",
            PreflightStatus::Fail => "✖",
        };
        out.push_str(&format!("{icon} [{}] {}\n", check.id, check.summary));
        if let Some(why) = &check.why {
            out.push_str(&format!("  Why: {why}\n"));
        }
        if let Some(fix) = &check.fix {
            out.push_str(&format!("  Fix: {fix}\n"));
        }
        if let Some(then_run) = &check.then_run {
            out.push_str(&format!("  Then run: {then_run}\n"));
        }
    }
    if let Some(path) = log_path {
        out.push_str(&format!("Log: {}\n", path.display()));
    }
    out
}

/// Writes a secret-redacted diagnostic log file at `<bot_home>/logs/<filename>` with `0600`
/// permissions on Unix.
pub fn write_redacted_diagnostic_log(
    bot_home: &Path,
    filename: &str,
    content: &str,
) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let logs_dir = bot_home.join("logs");
    std::fs::create_dir_all(&logs_dir)?;
    let path = logs_dir.join(filename);
    let redacted = ferryx_hub::outbound_redact::redact(content);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let mut file = options.open(&path)?;
        file.write_all(redacted.as_bytes())?;
        file.sync_all()?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let mut file = options.open(&path)?;
        file.write_all(redacted.as_bytes())?;
        file.sync_all()?;
    }
    Ok(path)
}

pub const HUB_DOCTOR_USAGE: &str = "ferryx hub doctor [--json]";

/// `ferryx hub doctor [--json]`: runs single-pass structured hub preflight checks and prints
/// human-formatted `✖ / Why / Fix / Then run / Log` output (or JSON with `--json`).
pub fn hub_doctor_cli(args: &[String]) -> i32 {
    let mut json_mode = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json_mode = true,
            other => {
                eprintln!("unknown argument {other}\nusage: {HUB_DOCTOR_USAGE}");
                return 2;
            }
        }
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let hosted = super::read_hosted_bot().await;
        let Some(bot) = hosted.bot().cloned() else {
            let refusal = super::not_hosted_failure(
                &ferryx_hub::supervisor_home::SupervisorId::default(),
                &hosted,
            );
            if json_mode {
                println!(
                    "{}",
                    json!({ "ok": false, "code": refusal.code, "message": refusal.message })
                );
            } else {
                eprintln!("✖ {}", refusal.message);
                eprintln!("  Fix: run `ferryx-cli supervisor bots host <id>`");
                eprintln!("  Then run: ferryx hub doctor");
            }
            return 1;
        };
        let config = super::load_hub_config_for(&bot).unwrap_or_default();
        let db_path = config
            .database_path
            .clone()
            .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&bot));
        let pool = if db_path.exists() {
            match ferryx_hub::storage::connect_existing(&db_path).await {
                Ok(pool) => pool,
                Err(error) => {
                    if json_mode {
                        println!(
                            "{}",
                            json!({ "ok": false, "code": "STORAGE", "message": error.to_string() })
                        );
                    } else {
                        eprintln!("✖ Could not open hub database at {}", db_path.display());
                        eprintln!("  Why: {error}");
                        eprintln!("  Fix: verify file permissions and ensure no incompatible process locks the SQLite file");
                        eprintln!("  Then run: ferryx hub doctor");
                    }
                    return 1;
                }
            }
        } else {
            match ferryx_hub::storage::memory().await {
                Ok(pool) => pool,
                Err(error) => {
                    eprintln!("doctor: {error}");
                    return 1;
                }
            }
        };
        let report = ferryx_hub::readiness::preflight(&pool).await;
        ferryx_hub::storage::close_fully(&pool).await;
        let bot_home = ferryx_hub::hub_env::home_dir()
            .map(|home| ferryx_hub::supervisor_home::supervisor_home_in(&home, &bot));
        let rendered_body = format_preflight_report(&report, None);
        let log_path = bot_home
            .as_deref()
            .and_then(|dir| write_redacted_diagnostic_log(dir, "doctor.log", &rendered_body).ok());
        if json_mode {
            let mut out = serde_json::to_value(&report).unwrap_or_else(|_| json!({ "ok": report.ok }));
            if let Some(path) = &log_path {
                out["log"] = json!(path.display().to_string());
            }
            println!("{out}");
        } else {
            print!("{}", format_preflight_report(&report, log_path.as_deref()));
        }
        i32::from(!report.ok)
    })
}

/// `ferryx hub setup ...`: automatic supervisor setup from the command line, with or without a
/// running daemon. Refused inside a Ferryx pane: setup is the owner's act.
pub fn hub_setup_cli(args: &[String]) -> i32 {
    if std::env::var_os("FERRYX_SESSION_ID").is_some_and(|session| !session.is_empty()) {
        eprintln!("hub setup is the owner's act and is refused inside a Ferryx pane (FERRYX_SESSION_ID is set)");
        return crate::agent_control::EXIT_REFUSED;
    }
    let parsed = match parse_hub_setup(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    let action = if parsed.status {
        crate::daemon::protocol::SupervisorSetupAction::Status
    } else {
        crate::daemon::protocol::SupervisorSetupAction::Run {
            import_memory: parsed.request.import_memory,
            projects: parsed.request.projects.clone(),
        }
    };
    let answer = runtime.block_on(async {
        match setup_via_daemon(action).await {
            Some(answer) => answer,
            None => setup_locally(&parsed).await,
        }
    });
    match answer {
        Ok(value) if parsed.json => {
            println!("{value}");
            0
        }
        Ok(value) => {
            print_human(&value);
            0
        }
        Err((code, message)) => {
            if parsed.json {
                println!(
                    "{}",
                    json!({ "ok": false, "code": code, "message": message })
                );
            } else {
                eprintln!("{code}: {message}");
            }
            crate::agent_control::exit_code_for(&code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn env_at(file: &Path) -> HubEnv {
        HubEnv::At {
            file: file.to_path_buf(),
            process: None,
        }
    }

    #[test]
    fn the_setup_cli_parses_status_run_and_refuses_the_rest() {
        assert_eq!(
            parse_hub_setup(&words(&["--status", "--json"])),
            Ok(HubSetupArgs {
                status: true,
                json: true,
                request: SetupRunRequest::default()
            })
        );
        let run = parse_hub_setup(&words(&[
            "--import-memory",
            "--project",
            "/a",
            "--project",
            "/b",
        ]))
        .unwrap();
        assert!(!run.status && !run.json && run.request.import_memory);
        assert_eq!(
            run.request
                .projects
                .iter()
                .map(|p| p.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/a", "/b"]
        );
        assert!(parse_hub_setup(&words(&["--project"])).is_err());
        assert!(parse_hub_setup(&words(&["--status", "--import-memory"])).is_err());
        assert!(parse_hub_setup(&words(&["--bogus"])).is_err());
    }

    fn git_repo(root: &Path) -> PathBuf {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap();
        assert!(status.success());
        repo
    }

    #[tokio::test]
    async fn setup_run_enables_the_engine_creates_the_owner_maps_projects_and_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let env_file = temp.path().join("hub").join("env");
        let repo = git_repo(temp.path());
        let not_git = temp.path().join("plain");
        std::fs::create_dir_all(&not_git).unwrap();
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let request = SetupRunRequest {
            import_memory: true,
            projects: vec![
                SetupProject {
                    name: "qa".into(),
                    path: repo.to_string_lossy().into_owned(),
                },
                SetupProject {
                    name: String::new(),
                    path: not_git.to_string_lossy().into_owned(),
                },
            ],
        };
        let slack = SlackOwner::default();

        let first = run_setup_on(
            &pool,
            &env_at(&env_file),
            request.clone(),
            &slack,
            "tester",
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            read_env_at(&env_file).get(ENABLE_KEY).map(String::as_str),
            Some("1")
        );
        assert_eq!(first["engineEnabled"], true);
        assert_eq!(first["autoCutover"], true);
        assert_eq!(first["memoryImport"]["enabled"], true);
        assert_eq!(first["owner"]["ownerPrincipal"], "local:tester");
        assert_eq!(first["projects"], 1);
        // No engine is installed in a unit test, so the generation still has to restart.
        assert_eq!(first["nextAction"], "restart_required");
        let results = first["projectResults"].as_array().unwrap();
        assert_eq!(results[0]["ok"], true, "{results:?}");
        assert_eq!(results[1]["ok"], false, "{results:?}");
        assert_eq!(results[1]["code"], "NOT_A_GIT_DIR");

        let env_before = std::fs::read_to_string(&env_file).unwrap();
        let second = run_setup_on(
            &pool,
            &env_at(&env_file),
            request,
            &slack,
            "someone-else",
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&env_file).unwrap(), env_before);
        assert_eq!(second["owner"], first["owner"]);
        assert_eq!(second["projects"], 1);
        assert_eq!(
            second["projectResults"][0]["projectId"],
            first["projectResults"][0]["projectId"]
        );
    }

    #[tokio::test]
    async fn the_slack_owner_is_the_principal_when_team_and_user_are_known() {
        let temp = tempfile::tempdir().unwrap();
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let slack = SlackOwner {
            team: Some("T1".into()),
            user: Some("U9".into()),
        };
        let answer = run_setup_on(
            &pool,
            &env_at(&temp.path().join("env")),
            SetupRunRequest::default(),
            &slack,
            "tester",
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(answer["owner"]["ownerPrincipal"], "slack:T1:U9");
        assert_eq!(answer["memoryImport"]["enabled"], false);
        assert_eq!(answer["nextAction"], "restart_required");
    }

    /// An installation set up while the hub did not know its Slack owner has a local owner. A
    /// setup run that knows the Slack owner now moves that identity to him, keeping its
    /// supervisor, so his Slack messages reach it; a second run changes nothing.
    #[tokio::test]
    async fn setup_moves_a_local_owner_to_the_slack_owner_once_it_is_known() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_at(&temp.path().join("env"));
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let local = ferryx_hub::supervisor::provision_identity(&pool, "local:tester")
            .await
            .unwrap();
        let slack = SlackOwner {
            team: Some("T1".into()),
            user: Some("U9".into()),
        };
        for _ in 0..2 {
            let request = SetupRunRequest::default();
            let answer = run_setup_on(&pool, &env, request, &slack, "tester", false, None)
                .await
                .unwrap();
            assert_eq!(answer["owner"]["ownerPrincipal"], "slack:T1:U9");
            assert_eq!(
                answer["owner"]["supervisorId"],
                local.supervisor_id.as_str()
            );
        }
        let owners = ferryx_hub::supervisor::identities(&pool).await.unwrap();
        assert_eq!(owners.len(), 1);
    }

    /// The hub start hook moves only a local owner, and only when a Slack owner is configured:
    /// otherwise it returns before asking Slack for its team.
    #[tokio::test]
    async fn a_hub_start_leaves_the_owner_alone_without_a_slack_owner_or_a_local_identity() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let local = ferryx_hub::supervisor::provision_identity(&pool, "local:tester")
            .await
            .unwrap();
        rekey_owner_on_start(pool.clone(), None).await;
        assert_eq!(
            ferryx_hub::supervisor::identities(&pool).await.unwrap(),
            vec![local]
        );

        let pool = ferryx_hub::storage::memory().await.unwrap();
        let slack = ferryx_hub::supervisor::provision_identity(&pool, "slack:T1:U9")
            .await
            .unwrap();
        rekey_owner_on_start(pool.clone(), Some("U8".into())).await;
        assert_eq!(
            ferryx_hub::supervisor::identities(&pool).await.unwrap(),
            vec![slack]
        );
    }

    #[tokio::test]
    async fn a_slack_owner_without_a_known_team_is_refused_and_nothing_is_provisioned() {
        let temp = tempfile::tempdir().unwrap();
        let env_file = temp.path().join("env");
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let slack = SlackOwner {
            team: None,
            user: Some("U9".into()),
        };
        let error = run_setup_on(
            &pool,
            &env_at(&env_file),
            SetupRunRequest::default(),
            &slack,
            "tester",
            false,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), SLACK_TEAM_UNRESOLVED);
        assert!(
            ferryx_hub::supervisor::identities(&pool)
                .await
                .unwrap()
                .is_empty(),
            "no local: fallback"
        );
        assert!(!env_file.exists(), "a refused run writes nothing");
    }

    #[tokio::test]
    async fn a_process_disable_shows_the_engine_off_even_when_the_file_turns_it_on() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("env");
        std::fs::write(&file, format!("{ENABLE_KEY}=1\n")).unwrap();
        assert!(engine_view(&env_at(&file)).await.unwrap().enabled);
        let off = HubEnv::At {
            file: file.clone(),
            process: Some("0".into()),
        };
        assert!(!engine_view(&off).await.unwrap().enabled);
        // A process value never turns the engine on.
        let empty = temp.path().join("empty");
        let on = HubEnv::At {
            file: empty,
            process: Some("1".into()),
        };
        assert!(!engine_view(&on).await.unwrap().enabled);
        // Setup with the process override off answers enable_engine, never restart_required.
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let answer = run_setup_on(
            &pool,
            &off,
            SetupRunRequest::default(),
            &SlackOwner::default(),
            "tester",
            true,
            None,
        )
        .await
        .unwrap();
        assert_eq!(answer["engineEnabled"], false);
        assert_eq!(answer["restarted"], false);
        assert_eq!(answer["nextAction"], "enable_engine");
    }

    #[tokio::test]
    async fn env_file_work_runs_off_the_async_runtime_thread() {
        let caller = std::thread::current().id();
        let worker = off_runtime(|| std::thread::current().id()).await.unwrap();
        assert_ne!(caller, worker);
    }

    #[tokio::test]
    async fn a_stopped_hub_stays_stopped_and_a_running_one_restarts() {
        let counter = std::sync::atomic::AtomicUsize::new(0);
        let starts = &counter;
        let start = move || async move {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        };
        let stopped = tokio::sync::Mutex::new(None);
        assert!(!restart_if_running(&stopped, start).await.unwrap());
        assert_eq!(
            starts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a stopped hub is not started"
        );
        assert!(stopped.lock().await.is_none());

        let task = tokio::spawn(std::future::pending::<()>());
        let running = tokio::sync::Mutex::new(Some(Generation {
            tasks: vec![task],
            mhc_supervisor: None,
            supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
            installed: Default::default(),
        }));
        assert!(restart_if_running(&running, start).await.unwrap());
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn ready_health() -> ferryx_hub::meta::mhc_supervisor::SupervisorHealth {
        ferryx_hub::meta::mhc_supervisor::SupervisorHealth {
            state: ferryx_hub::meta::mhc_supervisor::HealthState::Ready,
            generation: 1,
            pid: None,
            capabilities: ferryx_hub::meta::mhc_profile::REQUIRED_CAPABILITIES
                .iter()
                .map(|c| (*c).to_owned())
                .collect(),
            server_version: None,
            fault: None,
            detail: None,
            queued_decisions: 0,
        }
    }

    /// On an upgraded installation with an engine already Ready, setup restarts nothing and asks
    /// the caller to seed; there is no cutover for it to run, and the status it answers reads
    /// the unified intake open.
    #[tokio::test]
    async fn setup_on_an_already_ready_engine_seeds_without_a_restart_or_a_cutover() {
        let temp = tempfile::tempdir().unwrap();
        let env_file = temp.path().join("env");
        let pool = ferryx_hub::storage::memory().await.unwrap();
        // An upgraded installation: legacy history exists.
        ferryx_hub::lanes::state::insert_lane(
            &pool,
            "nightly",
            "Nightly",
            "lead",
            "/repo",
            "file marker",
        )
        .await
        .unwrap();
        ferryx_hub::supervisor::cutover::note_import(&pool)
            .await
            .unwrap();

        let answer = run_setup_on(
            &pool,
            &env_at(&env_file),
            SetupRunRequest {
                import_memory: true,
                projects: Vec::new(),
            },
            &SlackOwner::default(),
            "tester",
            false,
            Some(ready_health()),
        )
        .await
        .unwrap();
        assert_eq!(answer["restarted"], false);
        assert!(answer.get("cutOver").is_none(), "{answer}");
        assert_eq!(answer["seedDue"], true);
        assert_eq!(answer["intake"]["unifiedOpen"], true, "{answer}");
        assert_ne!(answer["nextAction"], "cutover", "{answer}");

        let again = run_setup_on(
            &pool,
            &env_at(&env_file),
            SetupRunRequest::default(),
            &SlackOwner::default(),
            "tester",
            false,
            Some(ready_health()),
        )
        .await
        .unwrap();
        assert_eq!(again["seedDue"], false);
    }

    fn health_in(state: ferryx_hub::meta::mhc_supervisor::HealthState) -> SupervisorHealth {
        SupervisorHealth {
            state,
            ..ready_health()
        }
    }

    /// Criterion 1, the upgrade flow: setup ran while no engine was installed (restart
    /// required); the restarted generation's engine starts and becomes Ready, and the
    /// generation's setup loop runs its Ready task on that transition, once.
    #[tokio::test]
    async fn the_generation_runs_its_ready_task_once_when_its_engine_turns_ready() {
        use ferryx_hub::meta::mhc_supervisor::HealthState;
        let temp = tempfile::tempdir().unwrap();
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::lanes::state::insert_lane(
            &pool,
            "nightly",
            "Nightly",
            "lead",
            "/repo",
            "file marker",
        )
        .await
        .unwrap();
        ferryx_hub::supervisor::cutover::note_import(&pool)
            .await
            .unwrap();
        let answer = run_setup_on(
            &pool,
            &env_at(&temp.path().join("env")),
            SetupRunRequest::default(),
            &SlackOwner::default(),
            "tester",
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(answer["nextAction"], "restart_required");

        let (sender, receiver) = tokio::sync::watch::channel(health_in(HealthState::Stopped));
        let (ready_tx, mut ready_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let task = tokio::spawn(async move {
            on_each_ready(receiver, || {
                let ready_tx = ready_tx.clone();
                async move {
                    let _ = ready_tx.send(());
                }
            })
            .await;
        });
        sender.send(health_in(HealthState::Ready)).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), ready_rx.recv())
            .await
            .expect("the Ready transition is handled")
            .expect("loop alive");
        // A second Ready reading is not a transition.
        sender.send(health_in(HealthState::Ready)).unwrap();

        // Ending the generation closes the channel and the loop ends.
        drop(sender);
        tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("loop ends with its channel")
            .unwrap();
        assert!(ready_rx.try_recv().is_err(), "the Ready task ran once");
    }

    /// An engine stand-in that answers a teach as the pinned mhc 2026.11.x does: `persisted`.
    struct PersistingMemory;

    #[async_trait::async_trait]
    impl ferryx_hub::meta::mhc_supervisor::OwnerMemory for PersistingMemory {
        async fn memory_request(
            &self,
            _name: &str,
            data: Value,
        ) -> Result<Value, ferryx_hub::meta::mhc_supervisor::MemoryRequestError> {
            let receipt = format!("rcpt-{}", data["sourceId"].as_str().unwrap_or_default());
            Ok(
                json!({"changed": true, "receipt": {"receiptId": receipt, "state": "persisted", "applied": []}}),
            )
        }

        async fn ingest_owner_text(
            &self,
            _source_message_id: &str,
            _text: &str,
        ) -> Result<
            ferryx_hub::meta::mhc_supervisor::IngestOutcome,
            ferryx_hub::meta::mhc_fault::SupervisorFault,
        > {
            Ok(ferryx_hub::meta::mhc_supervisor::IngestOutcome::Duplicate)
        }
    }

    fn git_repo_with_origin(root: &Path, name: &str, origin: &str) -> PathBuf {
        let repo = root.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        for args in [vec!["init", "-q"], vec!["remote", "add", "origin", origin]] {
            let status = std::process::Command::new("git")
                .args(&args)
                .current_dir(&repo)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .status()
                .unwrap();
            assert!(status.success());
        }
        repo
    }

    /// The daemon's `agentMemoryBlock` answer for a session in repo X: nothing while X's switch
    /// is off, the owner's taught X decision once it is on, never in repo Y, a subdirectory of X
    /// counts as X, and a directory outside any checkout gets nothing.
    #[tokio::test]
    async fn agent_hook_memory_block_serves_only_the_switched_on_project() {
        use ferryx_hub::supervisor::request::{handle, RequestContext};
        let temp = tempfile::tempdir().unwrap();
        let repo_x = git_repo_with_origin(temp.path(), "x", "https://github.com/Example/X.git");
        let repo_y = git_repo_with_origin(temp.path(), "y", "https://github.com/example/y.git");
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let (_, project_x, _) = ferryx_hub::supervisor::provision_owner(
            &pool,
            "desktop:owner",
            "x",
            "https://github.com/example/x",
            "local",
            "/x/.git",
        )
        .await
        .unwrap();
        ferryx_hub::supervisor::provision_owner(
            &pool,
            "desktop:owner",
            "y",
            "https://github.com/example/y",
            "local",
            "/y/.git",
        )
        .await
        .unwrap();
        let context = RequestContext {
            principal: "desktop:owner".into(),
            adapter: ferryx_hub::supervisor::ChannelProvider::Desktop,
            channel_binding_id: None,
            control: None,
            memory: Some(std::sync::Arc::new(PersistingMemory)
                as std::sync::Arc<dyn ferryx_hub::meta::mhc_supervisor::OwnerMemory>),
            runtime: ferryx_hub::supervisor::SupervisorRuntime::new(),
        };
        handle(
            &pool,
            &context,
            json!({"requestId": "t1", "projectId": project_x.project_id, "action": "teach",
                "payload": {"text": "use bun not npm"}}),
        )
        .await
        .unwrap();

        let state = std::sync::Arc::new(RemoteGatewayState::new(
            std::sync::Arc::new(crate::terminal::TerminalService::default()),
            crate::WorkspaceRegistry::new(),
        ));
        let switch = |repo: &'static str, enabled: bool| {
            let state = std::sync::Arc::clone(&state);
            async move {
                supervisor_setup(
                    &state,
                    crate::daemon::protocol::SupervisorSetupAction::SetProjectMemory {
                        repo_identity: repo.into(),
                        enabled,
                    },
                )
                .await
            }
        };
        *crate::hub_runtime::supervisor_ext(&state).test_hub.write() =
            Some((pool.clone(), "desktop:owner".into()));
        let dir = |path: &Path| path.to_string_lossy().into_owned();
        assert_eq!(
            agent_memory_block(&state, dir(&repo_x), None).await,
            None,
            "switch is off by default"
        );

        let switches = switch("https://github.com/example/x", true).await.unwrap();
        let listed = switches["projects"].as_array().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed
            .iter()
            .any(|p| p["repoIdentity"] == "https://github.com/example/x"
                && p["enabled"] == true
                && p["items"] == 1));

        let block = agent_memory_block(&state, dir(&repo_x), None)
            .await
            .expect("switch on in X");
        assert!(
            block.contains("- In project https://github.com/example/x: use bun not npm"),
            "{block}"
        );
        let nested = repo_x.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            agent_memory_block(&state, dir(&nested), None).await,
            Some(block)
        );
        assert_eq!(
            agent_memory_block(&state, dir(&repo_y), None).await,
            None,
            "absent in repo Y"
        );
        let outside = temp.path().join("plain");
        std::fs::create_dir_all(&outside).unwrap();
        assert_eq!(agent_memory_block(&state, dir(&outside), None).await, None);

        switch("https://github.com/example/x", false).await.unwrap();
        assert_eq!(
            agent_memory_block(&state, dir(&repo_x), None).await,
            None,
            "switch off again"
        );
        // An unknown repository is refused, never switched on.
        let refused = switch("https://github.com/example/z", true)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), "NOT_FOUND");
    }

    const PICTURE_REPO: &str = "https://github.com/example/p";
    /// Where project P is checked out on the paired host `machine:mac-b`.
    const MAC_B_P: &str = "/mac-b/p";
    /// Where another project, Q, is checked out on `machine:mac-b`.
    const MAC_B_Q: &str = "/mac-b/q";

    /// A picture budget no test run reaches: the reads finish however loaded the host is.
    const RELAXED_PICTURE_BOUND: PictureBudget = PictureBudget {
        whole: std::time::Duration::from_secs(60),
        fleet: std::time::Duration::from_secs(60),
    };

    /// A supervised project P checked out at `repo` on this computer and at [`MAC_B_P`] on the
    /// paired host `machine:mac-b`, with one open blocker per text in `entries`, and a second
    /// project Q checked out at [`MAC_B_Q`] on that host only. Returns the pool.
    async fn picture_fixture(repo: &Path, entries: &[String]) -> ferryx_hub::goals::SqlitePool {
        use ferryx_hub::supervisor::project_record::{self, NewEntry, Origin};
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let git_dir = repo.join(".git").to_string_lossy().into_owned();
        let (_, project, _) = ferryx_hub::supervisor::provision_owner(
            &pool,
            "desktop:owner",
            "p",
            PICTURE_REPO,
            "local",
            &git_dir,
        )
        .await
        .unwrap();
        ferryx_hub::supervisor::bind_project_host(
            &pool,
            &project.project_id,
            "machine:mac-b",
            &format!("{MAC_B_P}/.git"),
        )
        .await
        .unwrap();
        ferryx_hub::supervisor::provision_owner(
            &pool,
            "desktop:owner",
            "q",
            "https://github.com/example/q",
            "machine:mac-b",
            &format!("{MAC_B_Q}/.git"),
        )
        .await
        .unwrap();
        for text in entries {
            project_record::add(
                &pool,
                &NewEntry {
                    project_id: &project.project_id,
                    kind: "blocker",
                    text,
                    source: "observed",
                    evidence: &[],
                    follow_up_at: None,
                },
                Origin::Hub,
                serde_json::from_value(json!("2026-12-15T09:00:00Z")).unwrap(),
            )
            .await
            .unwrap();
        }
        pool
    }

    /// A session on the paired host `machine:mac-b` working in `cwd` there.
    fn picture_session(
        id: &str,
        cwd: &str,
        stale: bool,
    ) -> ferryx_hub::supervisor::panel_contract::FleetSession {
        let entry = ferryx_hub::fleet::InventoryEntry {
            host_id: "machine:mac-b".into(),
            sessions: vec![json!({"sessionId": id, "title": id, "cwd": cwd,
                "agent": "claude", "state": "working", "branch": "feat/x"})],
            error: None,
            stale,
        };
        let labels =
            std::collections::HashMap::from([("machine:mac-b".to_owned(), "mac-b".to_owned())]);
        ferryx_hub::fleet::merge_sessions(&labels, &[entry], 1).remove(0)
    }

    /// A session started in a supervised project with an open record entry and no switch row
    /// gets the picture (record lines, and with the hub running the project's other live
    /// sessions, matched by their own host's checkout); a parked hub's picture carries the record
    /// only.
    #[tokio::test]
    async fn a_session_in_a_known_project_gets_the_project_picture() {
        use ferryx_hub::supervisor::{project_memory, project_record};
        let temp = tempfile::tempdir().unwrap();
        let repo = git_repo_with_origin(temp.path(), "p", "https://github.com/Example/P.git");
        let pool = picture_fixture(&repo, &["CI is red on main".to_owned()]).await;
        let dir = repo.to_string_lossy().into_owned();

        let parked = memory_block_on(&pool, dir.clone(), None, None, RELAXED_PICTURE_BOUND)
            .await
            .expect("a record entry and no switch row serve the picture");
        let title = parked.lines().next().unwrap_or_default();
        assert!(
            title.starts_with(project_record::PICTURE_HEADER)
                && title.ends_with(project_memory::SESSION_PICTURE_SOURCE),
            "{parked}"
        );
        assert!(parked.contains("] CI is red on main"), "{parked}");
        assert!(
            !parked.contains("<owner-notes>"),
            "the owner-notes switch is off: {parked}"
        );
        assert!(
            !parked.contains(project_memory::SESSION_PICTURE_SESSIONS),
            "parked: record only: {parked}"
        );

        // The running hub's fleet: this computer's list (no paired-host watcher here, so no
        // paired row) plus the paired host's rows.
        let state = std::sync::Arc::new(RemoteGatewayState::new(
            std::sync::Arc::new(crate::terminal::TerminalService::default()),
            crate::WorkspaceRegistry::new(),
        ));
        let mut fleet = super::super::panel_autonomy::raw_fleet_sessions(&state).await;
        assert!(
            fleet
                .iter()
                .all(|session| session.host_id != "machine:mac-b"),
            "no watcher, no paired row: {fleet:?}"
        );
        fleet.extend([
            picture_session("live-one", &format!("{MAC_B_P}/src"), false),
            picture_session("stale-one", MAC_B_P, true),
            picture_session("q-one", MAC_B_Q, false),
            picture_session("elsewhere", "/mac-b/elsewhere", false),
        ]);
        let running = memory_block_on(
            &pool,
            dir,
            None,
            Some(Box::pin(std::future::ready(fleet))),
            RELAXED_PICTURE_BOUND,
        )
        .await
        .expect("the running hub serves the picture");
        assert!(running.contains("] CI is red on main"), "{running}");
        assert!(
            running.contains(project_memory::SESSION_PICTURE_SESSIONS),
            "{running}"
        );
        let session_lines: Vec<&str> = running
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect();
        assert_eq!(
            session_lines,
            ["- mac-b | live-one | claude | working | branch feat/x"],
            "{running}"
        );
        eprintln!("QA-PICTURE-BEGIN\n{running}\nQA-PICTURE-END");
    }

    /// A fleet read that does not finish by its cut-off drops only the session lines: the
    /// session still gets the record. One that holds the picture up to its whole deadline leaves
    /// no picture at all, because the record read gets no time of its own past that deadline.
    /// The fleet read never finishes, so neither outcome depends on how long it takes.
    #[tokio::test]
    async fn a_slow_fleet_read_still_serves_the_record_lines() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git_repo_with_origin(temp.path(), "p", "https://github.com/example/p.git");
        let pool = picture_fixture(&repo, &["CI is red on main".to_owned()]).await;
        let dir = repo.to_string_lossy().into_owned();
        let pending = || -> PictureFleet<'static> {
            Box::pin(std::future::pending::<
                Vec<ferryx_hub::supervisor::panel_contract::FleetSession>,
            >())
        };
        let picture = memory_block_on(
            &pool,
            dir.clone(),
            None,
            Some(pending()),
            PictureBudget {
                fleet: std::time::Duration::ZERO,
                ..RELAXED_PICTURE_BOUND
            },
        )
        .await
        .expect("the record is served without the fleet");
        assert!(picture.contains("] CI is red on main"), "{picture}");
        assert!(
            !picture.contains(ferryx_hub::supervisor::project_memory::SESSION_PICTURE_SESSIONS),
            "{picture}"
        );

        // The fleet runs to the whole deadline. Two seconds is far more than the gate, git and
        // record reads above take, so a record read with a budget of its own would serve the
        // record; the shared deadline leaves nothing.
        let whole = std::time::Duration::from_secs(2);
        let started = tokio::time::Instant::now();
        let picture = memory_block_on(
            &pool,
            dir,
            None,
            Some(pending()),
            PictureBudget {
                whole,
                fleet: RELAXED_PICTURE_BOUND.fleet,
            },
        )
        .await;
        assert_eq!(picture, None, "the record read is past the deadline");
        assert!(
            started.elapsed() >= whole,
            "the fleet was cut at the deadline"
        );
    }

    /// A session on this computer working in `cwd`.
    fn local_session(id: &str, cwd: &str) -> ferryx_hub::supervisor::panel_contract::FleetSession {
        let host = crate::remote::reference_chat::files::reference_host_id();
        let entry = ferryx_hub::fleet::InventoryEntry {
            host_id: host.clone(),
            sessions: vec![json!({"sessionId": id, "title": id, "cwd": cwd,
                "agent": "claude", "state": "working", "branch": "feat/x"})],
            error: None,
            stale: false,
        };
        let labels = std::collections::HashMap::from([(host, "here".to_owned())]);
        ferryx_hub::fleet::merge_sessions(&labels, &[entry], 1).remove(0)
    }

    /// The session asking for its picture is left out of the session lines, and only its own
    /// row on this computer: a paired host's session with the same backend id stays. A request
    /// with no session id (an older hook) leaves nothing out.
    #[tokio::test]
    async fn the_asking_session_is_left_out_of_its_picture() {
        use ferryx_hub::supervisor::project_memory;
        let temp = tempfile::tempdir().unwrap();
        let repo = git_repo_with_origin(temp.path(), "p", "https://github.com/example/p.git");
        let pool = picture_fixture(&repo, &["CI is red on main".to_owned()]).await;
        let dir = repo.to_string_lossy().into_owned();
        let fleet = || {
            vec![
                local_session("pane-1", &dir),
                local_session("pane-2", &dir),
                picture_session("pane-1", &format!("{MAC_B_P}/src"), false),
            ]
        };
        let session_lines = |picture: &str| -> Vec<String> {
            picture
                .lines()
                .filter(|line| line.starts_with("- "))
                .map(str::to_owned)
                .collect()
        };
        let asking = ferryx_hub::supervisor::panel_contract::SessionRef::new(
            &crate::remote::reference_chat::files::reference_host_id(),
            "pane-1",
        );

        let picture = memory_block_on(
            &pool,
            dir.clone(),
            Some(&asking),
            Some(Box::pin(std::future::ready(fleet()))),
            RELAXED_PICTURE_BOUND,
        )
        .await
        .expect("the running hub serves the picture");
        assert_eq!(
            session_lines(&picture),
            [
                "- here | pane-2 | claude | working | branch feat/x",
                "- mac-b | pane-1 | claude | working | branch feat/x",
            ],
            "{picture}"
        );
        assert!(
            picture.contains(&format!(
                "{}{}",
                project_memory::SESSION_PICTURE_SESSIONS,
                project_memory::SESSION_PICTURE_OTHERS
            )),
            "{picture}"
        );

        let picture = memory_block_on(
            &pool,
            dir.clone(),
            None,
            Some(Box::pin(std::future::ready(fleet()))),
            RELAXED_PICTURE_BOUND,
        )
        .await
        .expect("the running hub serves the picture");
        assert_eq!(
            session_lines(&picture),
            [
                "- here | pane-1 | claude | working | branch feat/x",
                "- here | pane-2 | claude | working | branch feat/x",
                "- mac-b | pane-1 | claude | working | branch feat/x",
            ],
            "{picture}"
        );
        assert!(
            picture.contains(&format!(
                "{}{}",
                project_memory::SESSION_PICTURE_SESSIONS,
                project_memory::SESSION_PICTURE_MAYBE_YOURS
            )),
            "{picture}"
        );
    }

    /// A git checkout of a repository no project supervises gets no picture, even while another
    /// project has open record entries (so the early return does not apply).
    #[tokio::test]
    async fn a_checkout_of_an_unsupervised_repo_gets_no_picture() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git_repo_with_origin(temp.path(), "p", "https://github.com/example/p.git");
        let pool = picture_fixture(&repo, &["CI is red on main".to_owned()]).await;
        let foreign =
            git_repo_with_origin(temp.path(), "f", "https://github.com/example/foreign.git");
        let foreign = foreign.to_string_lossy().into_owned();
        let dir = repo.to_string_lossy().into_owned();
        assert!(
            memory_block_on(&pool, dir, None, None, RELAXED_PICTURE_BOUND)
                .await
                .is_some(),
            "the supervised checkout gets one"
        );
        assert_eq!(
            memory_block_on(&pool, foreign.clone(), None, None, RELAXED_PICTURE_BOUND).await,
            None
        );
        assert_eq!(
            memory_block_on(
                &pool,
                foreign,
                None,
                Some(Box::pin(std::future::ready(Vec::<
                    ferryx_hub::supervisor::panel_contract::FleetSession,
                >::new()))),
                RELAXED_PICTURE_BOUND,
            )
            .await,
            None
        );
    }

    /// An explicit off switch hides the picture even with record entries; a project with no open
    /// entry and no switch row gets nothing; the picture never passes 3,000 chars or 12 entries.
    #[tokio::test]
    async fn an_explicit_off_switch_hides_the_picture() {
        use ferryx_hub::supervisor::project_memory;
        let temp = tempfile::tempdir().unwrap();
        let repo = git_repo_with_origin(temp.path(), "p", "https://github.com/example/p.git");
        let dir = repo.to_string_lossy().into_owned();

        let empty = picture_fixture(&repo, &[]).await;
        assert_eq!(
            memory_block_on(&empty, dir.clone(), None, None, RELAXED_PICTURE_BOUND).await,
            None,
            "nothing to give"
        );

        let entries: Vec<String> = (0..15)
            .map(|n| format!("finding {n} {}", "x".repeat(400)))
            .collect();
        let pool = picture_fixture(&repo, &entries).await;
        let picture = memory_block_on(&pool, dir.clone(), None, None, RELAXED_PICTURE_BOUND)
            .await
            .unwrap();
        assert!(
            picture.chars().count() <= project_memory::SESSION_PICTURE_MAX_CHARS,
            "{}",
            picture.len()
        );
        let short: Vec<String> = (0..15).map(|n| format!("short {n}")).collect();
        let many = picture_fixture(&repo, &short).await;
        let picture = memory_block_on(&many, dir.clone(), None, None, RELAXED_PICTURE_BOUND)
            .await
            .unwrap();
        assert_eq!(
            picture.lines().filter(|line| line.starts_with('R')).count(),
            project_memory::SESSION_PICTURE_MAX_ENTRIES,
            "{picture}"
        );

        project_memory::set_injection(&pool, PICTURE_REPO, false)
            .await
            .unwrap();
        assert_eq!(
            memory_block_on(&pool, dir.clone(), None, None, RELAXED_PICTURE_BOUND).await,
            None,
            "switched off"
        );
        project_memory::set_injection(&pool, PICTURE_REPO, true)
            .await
            .unwrap();
        assert!(
            memory_block_on(&pool, dir, None, None, RELAXED_PICTURE_BOUND)
                .await
                .is_some(),
            "switched on again"
        );
    }

    #[test]
    fn format_preflight_report_renders_why_fix_then_run_and_0600_redacted_log() {
        use ferryx_hub::readiness::{PreflightCheck, PreflightReport, PreflightStatus};
        let report = PreflightReport {
            ok: false,
            checks: vec![
                PreflightCheck {
                    id: "sqlite_integrity".into(),
                    status: PreflightStatus::Ok,
                    summary: "SQLite ok".into(),
                    why: None,
                    fix: None,
                    then_run: None,
                },
                PreflightCheck {
                    id: "channel_tokens".into(),
                    status: PreflightStatus::Fail,
                    summary: "Token missing".into(),
                    why: Some("SLACK_BOT_TOKEN is unset".into()),
                    fix: Some("Run ferryx hub setup".into()),
                    then_run: Some("ferryx hub doctor".into()),
                },
            ],
        };
        let dir = tempfile::tempdir().unwrap();
        let fake_token = format!("{}-1234567890-1234567890-abcdefghijklmnopqrstuvwx", "xoxb");
        let raw = format!(
            "{}\nleaked {fake_token}",
            format_preflight_report(&report, None)
        );
        let log_path = write_redacted_diagnostic_log(dir.path(), "doctor.log", &raw).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let logged = std::fs::read_to_string(&log_path).unwrap();
        assert!(!logged.contains(&fake_token), "{logged}");

        let rendered = format_preflight_report(&report, Some(&log_path));
        assert!(
            rendered.contains("✔ [sqlite_integrity] SQLite ok"),
            "{rendered}"
        );
        assert!(
            rendered.contains("✖ [channel_tokens] Token missing"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Why: SLACK_BOT_TOKEN is unset"),
            "{rendered}"
        );
        assert!(rendered.contains("Fix: Run ferryx hub setup"), "{rendered}");
        assert!(
            rendered.contains("Then run: ferryx hub doctor"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("Log: {}", log_path.display())),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn setup_persists_resumable_state_without_secrets_and_honors_stop_after_hook() {
        let temp = tempfile::tempdir().unwrap();
        let bot_home = temp.path().join("bot");
        let env_file = bot_home.join("env");
        let pool = ferryx_hub::storage::memory().await.unwrap();

        let fallback = BTreeMap::from([(
            ferryx_hub::supervisor::setup::STOP_AFTER_ENV_KEY.to_owned(),
            "provision_owner".to_owned(),
        )]);
        let stopped = ferryx_hub::hub_env::with_fallback(
            fallback,
            run_setup_on(
                &pool,
                &env_at(&env_file),
                SetupRunRequest::default(),
                &SlackOwner::default(),
                "tester",
                false,
                None,
            ),
        )
        .await
        .expect_err("stop-after hook halts setup");
        assert_eq!(stopped.code(), "SETUP_STOPPED_AFTER_STEP");

        let persisted = setup::SetupState::load_in(&bot_home).unwrap();
        assert!(persisted.is_completed("provision_owner"));
        assert!(!persisted.is_completed("enable_engine"));

        let resumed = run_setup_on(
            &pool,
            &env_at(&env_file),
            SetupRunRequest::default(),
            &SlackOwner::default(),
            "tester",
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(resumed["engineEnabled"], true);
        let finished = setup::SetupState::load_in(&bot_home).unwrap();
        assert!(finished.is_completed("enable_engine"));
        assert!(finished.is_completed("restart_generation"));
    }

    /// A run that stopped after its projects were mapped is resumed with another project and
    /// another memory choice: both take effect.
    #[tokio::test]
    async fn a_resumed_setup_applies_the_projects_and_memory_choice_of_its_own_request() {
        let temp = tempfile::tempdir().unwrap();
        let bot_home = temp.path().join("bot");
        let env_file = bot_home.join("env");
        let repo = git_repo(temp.path());
        let pool = ferryx_hub::storage::memory().await.unwrap();

        let fallback = BTreeMap::from([(
            ferryx_hub::supervisor::setup::STOP_AFTER_ENV_KEY.to_owned(),
            "map_projects".to_owned(),
        )]);
        ferryx_hub::hub_env::with_fallback(
            fallback,
            run_setup_on(
                &pool,
                &env_at(&env_file),
                SetupRunRequest::default(),
                &SlackOwner::default(),
                "tester",
                false,
                None,
            ),
        )
        .await
        .expect_err("stop-after hook halts setup");
        let stopped = setup::SetupState::load_in(&bot_home).unwrap();
        assert!(stopped.is_completed("map_projects"));
        assert!(!stopped.is_completed("restart_generation"));

        let import_memory = !SetupRunRequest::default().import_memory;
        let resumed = run_setup_on(
            &pool,
            &env_at(&env_file),
            SetupRunRequest {
                import_memory,
                projects: vec![SetupProject {
                    name: "qa".into(),
                    path: repo.to_string_lossy().into_owned(),
                }],
            },
            &SlackOwner::default(),
            "tester",
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(resumed["projectResults"][0]["ok"], true, "{resumed}");
        assert_eq!(resumed["projects"], 1);
        assert_eq!(resumed["memoryImport"]["enabled"], import_memory);
    }
}
