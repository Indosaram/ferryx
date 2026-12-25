//! Supervisor setup status: what this installation still needs before the unified supervisor
//! runs on its own, in the order the owner (or the app's setup driver) has to do it.
//!
//! [`setup_status`] reads only; it is the shared `SetupStatus` contract of the desktop app,
//! the daemon, the phone and the CLI. Its `nextAction` is the first unmet step: turn the
//! engine on, restart the hub generation so it is installed, wait for it, fix it, create the
//! owner, map a project, seed owner memory (when opted in), adopt old lanes. There is no cutover
//! step: every hub generation converts a legacy installation at startup
//! ([`super::cutover::convert_at_startup`]).
//!
//! The engine state also reads the calls the engine actually made
//! ([`recorded_call_fault`]): an engine that reports itself ready while its turns keep failing
//! is `degraded`, and `supervisorHealthy` says so.
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{Duration, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::{identities, SupervisorError, ADOPT_MESSAGE_PREFIX, LANE_KEY_PREFIX};
use crate::meta::mhc_profile::REQUIRED_CAPABILITIES;
use crate::meta::mhc_supervisor::{HealthState, SupervisorHealth};

/// `hub_meta` key: `1` when the owner opted in to seeding owner memory from earlier sessions.
pub const MEMORY_IMPORT_KEY: &str = "supervisor_memory_import";

/// `hub_meta` key: why the last on-demand install of the supervisor runtime failed; absent once
/// one succeeded or an mhc is otherwise present.
pub const MHC_INSTALL_KEY: &str = "supervisor_mhc_install_failed";
/// `engineFault.code` of a failed on-demand install of the supervisor runtime.
pub const MHC_INSTALL_FAILED: &str = "MHC_INSTALL_FAILED";

/// Longest owner principal ([`super::provision_identity`] refuses longer ones).
const MAX_PRINCIPAL_CHARS: usize = 256;

/// Prefix of the owner principal setup creates when it does not know the Slack owner
/// (`local:<OS account>`); [`super::rekey_local_owner`] moves such an identity to the Slack
/// owner once the hub knows him.
pub const LOCAL_OWNER_PREFIX: &str = "local:";

/// How far back the recorded engine calls are read, and how many of the newest count.
const CALL_WINDOW_MINUTES: i64 = 30;
const CALL_WINDOW_CALLS: i64 = 20;
/// This many newest calls ending in [`EXITED`] make the engine degraded on their own.
const EXITED_STREAK: usize = 3;

/// `supervisor_model_calls.outcome` of a turn the engine answered.
const CALL_OK: &str = "ok";
/// The owner cancelled the turn (or its caller went away): not an engine failure.
const CALL_CANCELLED: &str = "MHC_CANCELLED";
const EXITED: &str = "MHC_ENGINE_EXITED";

/// The `engineState` of an engine whose recorded calls are failing.
const DEGRADED: &str = "degraded";

/// What the caller knows about the engine of this process.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineView {
    /// The engine is on for this process: the hub env file turns it on
    /// (`FERRYX_HUB_MHC_SUPERVISOR`) and this process's environment does not turn it off
    /// ([`Self::enabled_for`]).
    pub enabled: bool,
    /// An engine is installed in the running hub generation.
    pub installed: bool,
    /// Its health, when installed.
    pub health: Option<SupervisorHealth>,
}

impl EngineView {
    /// Whether the engine is on as [`crate::meta::mhc_profile::MhcProfileConfig::from_env_in`]
    /// decides it: `shared` (the hub env file entries) turns it on and `process` (this
    /// process's `FERRYX_HUB_MHC_SUPERVISOR`) does not turn it off. A process value never
    /// turns it on.
    pub fn enabled_for(
        shared: &std::collections::BTreeMap<String, String>,
        process: Option<&str>,
    ) -> bool {
        let process_off = process.is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        });
        crate::meta::mhc_profile::MhcProfileConfig::enabled_in(shared) && !process_off
    }

    /// The engine as this process sees it now: the hub env file read fresh, and the engine
    /// installed in this process, if any. Reads a file: call it off the async runtime threads.
    pub fn current() -> Self {
        let installed = crate::meta::mhc_supervisor::installed();
        let process = crate::hub_env::process_setting(crate::meta::mhc_profile::ENABLE_KEY);
        Self {
            enabled: Self::enabled_for(&crate::hub_env::read_file_env(), process.as_deref()),
            installed: installed.is_some(),
            health: installed.map(|engine| engine.health()),
        }
    }

    /// [`Self::current`] for async callers: the hub env file is read on the blocking pool so
    /// a slow disk never stalls a runtime worker. When that read cannot finish (its task
    /// panicked or was cancelled) the engine counts as off, and the installed engine is still
    /// reported as it is.
    pub async fn read() -> Self {
        Self::read_with(Self::current).await
    }

    /// [`Self::read`] with the blocking reader given (tests pass one that never touches the
    /// developer's hub env file).
    pub(crate) async fn read_with(reader: impl FnOnce() -> Self + Send + 'static) -> Self {
        match crate::running_bot::spawn_blocking(reader).await {
            Ok(view) => view,
            Err(error) => {
                tracing::warn!(%error, "the hub env file was not read; the supervisor engine counts as off");
                let installed = crate::meta::mhc_supervisor::installed();
                Self {
                    enabled: false,
                    installed: installed.is_some(),
                    health: installed.map(|engine| engine.health()),
                }
            }
        }
    }
}

/// The first unmet setup step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextAction {
    EnableEngine,
    RestartRequired,
    WaitEngine,
    FixEngine,
    CreateOwner,
    MapProjects,
    ImportMemory,
    Adopt,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineFault {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupOwner {
    pub supervisor_id: String,
    pub owner_principal: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
/// The intake as clients have always read it. The unified supervisor is the only intake, so
/// `unified_open` is always true. On an installation with legacy history `legacy` is `stopped`
/// and `origin` `cutover` once the startup conversion is recorded, and `converting` /
/// `upgrade` until then; `idle` and `fresh` without legacy history.
pub struct SetupIntake {
    pub unified_open: bool,
    /// `stopped`, `converting` or `idle`.
    pub legacy: String,
    /// `cutover`, `upgrade` or `fresh`.
    pub origin: String,
    pub legacy_history: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryImportStatus {
    pub enabled: bool,
    pub sessions: i64,
    pub turns: i64,
    pub last_at: Option<String>,
    #[serde(default)]
    pub last_pass: Option<serde_json::Value>,
    #[serde(default)]
    pub daily_tokens: Option<super::memory_import::DailyTokens>,
}

/// The shared setup status (camelCase on the wire).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupStatus {
    /// Whether the supervisor core can take a turn on this computer, and why not.
    #[serde(default)]
    pub core: super::core_agent::CoreStatus,
    pub engine_enabled: bool,
    pub engine_installed: bool,
    /// `absent`, `starting`, `ready`, `sleeping`, `waiting`, `degraded`, `stopped` or `exited`.
    /// `sleeping` is the hub's own idle sleep: the engine ended and its sessions are kept, so the
    /// next use relaunches it and it is a wait, never a fault.
    pub engine_state: String,
    pub engine_fault: Option<EngineFault>,
    /// False when the engine's own health, or its recorded calls, say it is failing. Unknown
    /// call history never makes it false.
    pub supervisor_healthy: bool,
    pub missing_capabilities: Vec<String>,
    pub restart_required: bool,
    pub owner: Option<SetupOwner>,
    pub projects: i64,
    pub intake: SetupIntake,
    /// Always true: the conversion from the legacy intake is automatic at startup.
    pub auto_cutover: bool,
    pub memory_import: MemoryImportStatus,
    pub adoptable: i64,
    pub next_action: NextAction,
    /// The last on-demand install of the supervisor runtime failed ([`MHC_INSTALL_FAILED`]).
    #[serde(default)]
    pub mhc_install: Option<EngineFault>,
    /// mhc's model configuration as the last hub setup probed it: the default model every turn
    /// runs on and the fallback chain mhc walks for it. `None` before the first probe.
    #[serde(default)]
    pub mhc_models: Option<crate::model_policy::ModelProbe>,
    /// Retired model keys the hub env file still sets; nothing reads them.
    #[serde(default)]
    pub retired_model_keys: Vec<String>,
}

impl SetupIntake {
    fn of(legacy_history: bool, converted: bool) -> Self {
        let (legacy, origin) = match (legacy_history, converted) {
            (false, _) => ("idle", "fresh"),
            (true, true) => ("stopped", "cutover"),
            (true, false) => ("converting", "upgrade"),
        };
        Self {
            unified_open: true,
            legacy: legacy.to_owned(),
            origin: origin.to_owned(),
            legacy_history,
        }
    }
}

/// How the engine stands for setup.
enum EngineStep {
    Absent,
    Wait,
    Fix,
    Ready,
}

/// The newest recorded engine calls inside the window, newest first. Outcomes are `ok` or the
/// typed fault code the turn ended in ([`CALL_CANCELLED`] among them).
async fn recorded_call_outcomes(pool: &SqlitePool) -> Result<Vec<String>, SupervisorError> {
    let since = (Utc::now() - Duration::minutes(CALL_WINDOW_MINUTES)).to_rfc3339();
    let outcomes: Vec<String> = sqlx::query_scalar(
        "SELECT outcome FROM supervisor_model_calls
          WHERE julianday(created_at) >= julianday(?)
          ORDER BY id DESC LIMIT ?",
    )
    .bind(since)
    .bind(CALL_WINDOW_CALLS)
    .fetch_all(pool)
    .await?;
    Ok(outcomes)
}

/// Whether a recorded outcome is an engine failure: a refusal, a crash, a timeout. A turn the
/// owner cancelled is not.
fn call_failed(outcome: &str) -> bool {
    outcome != CALL_OK && outcome != CALL_CANCELLED
}

/// The most frequent failure code, the most recent one on a tie (`failures` is newest first).
fn dominant_code<'a>(failures: &[&'a str]) -> Option<&'a str> {
    let mut counts: Vec<(&'a str, usize)> = Vec::new();
    for failure in failures.iter().copied() {
        match counts.iter_mut().find(|(code, _)| *code == failure) {
            Some((_, count)) => *count += 1,
            None => counts.push((failure, 1)),
        }
    }
    let mut best: Option<(&'a str, usize)> = None;
    for (code, count) in counts {
        if best.is_none_or(|(_, best_count)| count > best_count) {
            best = Some((code, count));
        }
    }
    best.map(|(code, _)| code)
}

/// The fault the recorded calls imply, `None` while they do not say the engine is failing.
///
/// No call in the window is an unknown engine, not a broken one: it stays as its own health
/// reports it. More than half the newest calls failing makes the engine degraded, as does a
/// newest run of [`EXITED_STREAK`] exits.
fn call_fault(outcomes: &[String]) -> Option<EngineFault> {
    let failures: Vec<&str> = outcomes
        .iter()
        .map(String::as_str)
        .filter(|outcome| call_failed(outcome))
        .collect();
    let exited_run = outcomes.len() >= EXITED_STREAK
        && outcomes[..EXITED_STREAK]
            .iter()
            .all(|outcome| outcome.as_str() == EXITED);
    let mostly_failing = failures.len() * 2 > outcomes.len();
    if !exited_run && !mostly_failing {
        return None;
    }
    let code = if exited_run {
        EXITED
    } else {
        dominant_code(&failures).unwrap_or(EXITED)
    };
    let message = if exited_run {
        format!("the supervisor engine exited on the last {EXITED_STREAK} calls")
    } else {
        format!(
            "{} of the last {} supervisor engine calls failed",
            failures.len(),
            outcomes.len()
        )
    };
    Some(EngineFault {
        code: code.to_owned(),
        message: format!("{message} ({code})"),
    })
}

/// [`call_fault`] over what this installation recorded.
async fn recorded_call_fault(pool: &SqlitePool) -> Result<Option<EngineFault>, SupervisorError> {
    Ok(call_fault(&recorded_call_outcomes(pool).await?))
}

/// Todo 2's `supervisorHealthy` for a caller that only has the pool: false when this
/// installation's newest recorded engine calls say the engine is failing. No recorded call is
/// an unknown engine, not a broken one, and reads healthy.
pub async fn supervisor_degraded(pool: &SqlitePool) -> bool {
    match recorded_call_fault(pool).await {
        Ok(fault) => fault.is_some(),
        // An unreadable log is not proof the engine works; the supervisor escalates instead.
        Err(error) => {
            tracing::warn!(%error, "the recorded engine calls could not be read");
            true
        }
    }
}

/// `GOAL_LAUNCH_FAILED` while any goal is degraded with a launch failure detail (every
/// `LAUNCH_FAILED` prefix the dispatcher writes), retried or not: work the owner asked for is
/// not running. Other degraded goals (a failed verifier) and held or finished goals are not
/// counted. The message names the count and the oldest failure's detail.
pub async fn goal_launch_fault(pool: &SqlitePool) -> Result<Option<EngineFault>, SupervisorError> {
    let prefix = super::dispatcher::LAUNCH_FAILED;
    let (count, first): (i64, Option<String>) = sqlx::query_as(
        "SELECT COUNT(*),
                (SELECT state_detail FROM supervisor_goals
                  WHERE run_state = 'degraded' AND substr(state_detail, 1, length(?1)) = ?1
                  ORDER BY updated_at, goal_id LIMIT 1)
           FROM supervisor_goals
          WHERE run_state = 'degraded' AND substr(state_detail, 1, length(?1)) = ?1",
    )
    .bind(prefix)
    .fetch_one(pool)
    .await?;
    Ok((count > 0).then(|| EngineFault {
        code: "GOAL_LAUNCH_FAILED".to_owned(),
        message: format!(
            "{count} goal(s) failed to launch: {}",
            first.unwrap_or_default()
        ),
    }))
}

/// (state text, fault, missing capabilities, step) of the engine view.
fn engine_reading(engine: &EngineView) -> (String, Option<EngineFault>, Vec<String>, EngineStep) {
    if !engine.installed {
        return ("absent".into(), None, Vec::new(), EngineStep::Absent);
    }
    let Some(health) = &engine.health else {
        return ("starting".into(), None, Vec::new(), EngineStep::Wait);
    };
    let fault = health.fault.as_ref().map(|fault| EngineFault {
        code: fault.code().to_owned(),
        message: fault.to_string(),
    });
    let missing: Vec<String> = REQUIRED_CAPABILITIES
        .iter()
        .filter(|capability| !health.capabilities.iter().any(|have| have == *capability))
        .map(|capability| (*capability).to_owned())
        .collect();
    match health.state {
        HealthState::Ready if missing.is_empty() => {
            ("ready".into(), fault, missing, EngineStep::Ready)
        }
        HealthState::Ready => {
            let fault = fault.or_else(|| {
                Some(EngineFault {
                    code: "MHC_CAPABILITY_MISSING".into(),
                    message: format!(
                        "the mhc supervisor engine does not advertise {}",
                        missing.join(", ")
                    ),
                })
            });
            ("ready".into(), fault, missing, EngineStep::Fix)
        }
        HealthState::Degraded => ("degraded".into(), fault, Vec::new(), EngineStep::Fix),
        // Never launched yet: the engine starts with the hub generation or its first use.
        HealthState::Stopped if health.generation == 0 && fault.is_none() => {
            ("starting".into(), None, Vec::new(), EngineStep::Wait)
        }
        // The hub ended the engine after an idle stretch and kept its sessions: the next use
        // relaunches it, so this is a normal wait, never a fault to fix.
        HealthState::Sleeping => ("sleeping".into(), fault, Vec::new(), EngineStep::Wait),
        HealthState::Stopped | HealthState::Waiting | HealthState::Exited => {
            let state = match health.state {
                HealthState::Stopped => "stopped",
                HealthState::Waiting => "waiting",
                _ => "exited",
            };
            let step = if fault.is_some() {
                EngineStep::Fix
            } else {
                EngineStep::Wait
            };
            (state.into(), fault, Vec::new(), step)
        }
    }
}

async fn meta_flag(pool: &SqlitePool, key: &str) -> Result<bool, SupervisorError> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(value.as_deref() == Some("1"))
}

/// Records the outcome of an on-demand supervisor runtime install: the reason it failed, or
/// `None` once an mhc is in place.
pub async fn record_mhc_install(
    pool: &SqlitePool,
    failure: Option<&str>,
) -> Result<(), SupervisorError> {
    match failure {
        Some(reason) => {
            sqlx::query(
                "INSERT INTO hub_meta(key, value) VALUES(?, ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(MHC_INSTALL_KEY)
            .bind(reason)
            .execute(pool)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM hub_meta WHERE key = ?")
                .bind(MHC_INSTALL_KEY)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

async fn mhc_install_fault(pool: &SqlitePool) -> Result<Option<EngineFault>, SupervisorError> {
    let reason: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(MHC_INSTALL_KEY)
        .fetch_optional(pool)
        .await?;
    Ok(reason.map(|reason| EngineFault {
        code: MHC_INSTALL_FAILED.to_owned(),
        message: format!("the supervisor runtime (mhc) was not installed: {reason}"),
    }))
}

/// Legacy lanes the owner could adopt: queued or blocked, not admitted by the supervisor and
/// not already adopted.
const ADOPTABLE_WHERE: &str = "FROM lanes l
          WHERE substr(l.key, 1, length(?)) <> ?
            AND l.status IN ('queued','blocked')
            AND NOT EXISTS(SELECT 1 FROM supervisor_goals g WHERE g.lane_key = l.key)
            AND NOT EXISTS(SELECT 1 FROM supervisor_requests r
                            WHERE r.source_message_id = ? || l.key)";

/// How many legacy lanes the owner could adopt ([`ADOPTABLE_WHERE`]).
pub async fn adoptable_lanes(pool: &SqlitePool) -> Result<i64, SupervisorError> {
    Ok(
        sqlx::query_scalar(&format!("SELECT COUNT(*) {ADOPTABLE_WHERE}"))
            .bind(LANE_KEY_PREFIX)
            .bind(LANE_KEY_PREFIX)
            .bind(ADOPT_MESSAGE_PREFIX)
            .fetch_one(pool)
            .await?,
    )
}

/// The keys of the lanes [`adoptable_lanes`] counts, in key order.
pub async fn adoptable_lane_keys(pool: &SqlitePool) -> Result<Vec<String>, SupervisorError> {
    Ok(
        sqlx::query_scalar(&format!("SELECT l.key {ADOPTABLE_WHERE} ORDER BY l.key"))
            .bind(LANE_KEY_PREFIX)
            .bind(LANE_KEY_PREFIX)
            .bind(ADOPT_MESSAGE_PREFIX)
            .fetch_all(pool)
            .await?,
    )
}

/// This installation's setup status. Reads only. The unified intake is the only one, so no
/// step ever asks for a cutover.
pub async fn setup_status(
    pool: &SqlitePool,
    engine: EngineView,
) -> Result<SetupStatus, SupervisorError> {
    let (mut engine_state, mut engine_fault, missing_capabilities, step) = engine_reading(&engine);
    // An installed engine that keeps failing its turns is degraded whatever it says about
    // itself. Its own fault, when it named one, stays the more specific diagnosis.
    if engine.installed {
        if let Some(fault) = recorded_call_fault(pool).await? {
            engine_state = DEGRADED.to_owned();
            engine_fault.get_or_insert(fault);
        }
    }
    let undelivered_answers = super::obligations::undelivered_answers(pool)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    let launch_fault = goal_launch_fault(pool).await?;
    let supervisor_healthy =
        engine_state != DEGRADED && undelivered_answers.is_empty() && launch_fault.is_none();
    if !undelivered_answers.is_empty() {
        engine_fault.get_or_insert(EngineFault {
            code: "OWNER_ANSWER_UNCERTAIN".to_owned(),
            message: format!(
                "{} answer(s) to the owner may not have reached him",
                undelivered_answers.len()
            ),
        });
    }
    if let Some(fault) = launch_fault {
        engine_fault.get_or_insert(fault);
    }
    let mhc_models = crate::model_policy::recorded(pool).await?;
    if let Some(error) = mhc_models.as_ref().and_then(|probe| probe.error.clone()) {
        engine_fault.get_or_insert(EngineFault {
            code: crate::model_policy::MHC_MODEL_UNRESOLVED.to_owned(),
            message: error,
        });
    }
    let retired_model_keys = match crate::hub_env::env_file_path() {
        Some(path) => tokio::fs::read_to_string(path)
            .await
            .map(|text| {
                crate::model_policy::retired_keys_in(&crate::hub_env::parse_env_file(&text))
            })
            .unwrap_or_default(),
        None => Vec::new(),
    };
    // A failed runtime install explains a missing or failing engine better than its own fault
    // (a missing executable), so it is named first.
    let mhc_install = mhc_install_fault(pool).await?;
    if let Some(fault) = &mhc_install {
        engine_fault = Some(fault.clone());
    }
    let restart_required = engine.enabled && !engine.installed;
    let owner = identities(pool)
        .await?
        .into_iter()
        .next()
        .map(|identity| SetupOwner {
            supervisor_id: identity.supervisor_id,
            owner_principal: identity.owner_principal,
        });
    let projects: i64 = match &owner {
        Some(owner) => {
            sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_projects WHERE supervisor_id = ?")
                .bind(&owner.supervisor_id)
                .fetch_one(pool)
                .await?
        }
        None => 0,
    };
    let legacy_history: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_legacy_history)")
            .fetch_one(pool)
            .await?;
    let totals = super::memory_import::import_totals(pool).await?;
    let memory_import = MemoryImportStatus {
        enabled: meta_flag(pool, MEMORY_IMPORT_KEY).await?,
        sessions: totals.sessions,
        turns: totals.turns,
        last_at: totals.last_at,
        last_pass: super::memory_import::last_pass(pool, super::memory_import::OMO_MEMORY_PASS_KEY)
            .await?,
        daily_tokens: Some(
            super::memory_import::daily_tokens(
                pool,
                chrono::Utc::now(),
                super::memory_import::daily_cap(),
            )
            .await?,
        ),
    };
    let adoptable = adoptable_lanes(pool).await?;
    let next_action = if !engine.enabled {
        NextAction::EnableEngine
    } else if restart_required {
        NextAction::RestartRequired
    } else {
        match step {
            EngineStep::Absent | EngineStep::Wait => NextAction::WaitEngine,
            EngineStep::Fix => NextAction::FixEngine,
            EngineStep::Ready if owner.is_none() => NextAction::CreateOwner,
            EngineStep::Ready if projects == 0 => NextAction::MapProjects,
            EngineStep::Ready if memory_import.enabled && memory_import.last_at.is_none() => {
                NextAction::ImportMemory
            }
            EngineStep::Ready if adoptable > 0 => NextAction::Adopt,
            EngineStep::Ready => NextAction::None,
        }
    };
    Ok(SetupStatus {
        core: super::core_agent::status().await,
        engine_enabled: engine.enabled,
        engine_installed: engine.installed,
        engine_state,
        engine_fault,
        supervisor_healthy,
        missing_capabilities,
        restart_required,
        owner,
        projects,
        intake: SetupIntake::of(
            legacy_history,
            super::cutover::conversion_recorded(pool).await?,
        ),
        auto_cutover: true,
        memory_import,
        adoptable,
        next_action,
        mhc_install,
        mhc_models,
        retired_model_keys,
    })
}

async fn set_flag(pool: &SqlitePool, key: &str, on: bool) -> Result<(), SupervisorError> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(if on { "1" } else { "0" })
    .execute(pool)
    .await?;
    Ok(())
}

/// Records the owner's setup choices; `None` leaves a choice unchanged.
pub async fn set_setup_flags(
    pool: &SqlitePool,
    memory_import: Option<bool>,
) -> Result<(), SupervisorError> {
    if let Some(on) = memory_import {
        set_flag(pool, MEMORY_IMPORT_KEY, on).await?;
    }
    Ok(())
}

/// The Slack team (workspace) id this hub has stored a Slack conversation for, when exactly
/// one is known; automatic setup uses it for the owner principal `slack:<team>:<user>`.
pub async fn known_slack_team(pool: &SqlitePool) -> Result<Option<String>, SupervisorError> {
    let teams: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT guild_id FROM sessions
          WHERE platform = 'slack' AND guild_id IS NOT NULL AND guild_id <> '' LIMIT 2",
    )
    .fetch_all(pool)
    .await?;
    Ok(match teams.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    })
}

/// `text` without surrounding whitespace or control characters; `None` when nothing is left.
fn principal_part(text: Option<&str>) -> Option<String> {
    let cleaned: String = text?.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// `principal` cut to the identity length limit, without trailing whitespace.
fn bounded_principal(principal: String) -> String {
    principal
        .chars()
        .take(MAX_PRINCIPAL_CHARS)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// The Slack owner principal `slack:<team>:<user>` (the principal the Slack adapter
/// authenticates) when both halves are known, else `None`. Bounded like
/// [`default_owner_principal`].
pub fn slack_owner_principal(slack_team: Option<&str>, slack_user: Option<&str>) -> Option<String> {
    let (team, user) = (principal_part(slack_team)?, principal_part(slack_user)?);
    Some(bounded_principal(format!("slack:{team}:{user}")))
}

/// The owner principal setup creates: the Slack owner ([`slack_owner_principal`]) when team and
/// user are known, else `local:<account>`. The result always passes the identity rules: no
/// surrounding whitespace or control characters, at most 256 characters, never empty.
pub fn default_owner_principal(
    slack_team: Option<&str>,
    slack_user: Option<&str>,
    local_account: &str,
) -> String {
    slack_owner_principal(slack_team, slack_user).unwrap_or_else(|| {
        bounded_principal(format!(
            "{LOCAL_OWNER_PREFIX}{}",
            principal_part(Some(local_account)).unwrap_or_else(|| "owner".to_owned())
        ))
    })
}

// ---------------------------------------------------------------------------------------
// Resumable file-backed setup state (`<bot_home>/setup-state.json`)
// ---------------------------------------------------------------------------------------

/// Per-bot resumable setup state filename inside `<bot_home>`.
pub const SETUP_STATE_FILE: &str = "setup-state.json";

/// Environment variable that deterministically halts setup after the named step (E2E resume hook).
pub const STOP_AFTER_ENV_KEY: &str = "FERRYX_SETUP_STOP_AFTER";

const SETUP_STATE_SCHEMA_VERSION: u32 = 1;

fn setup_state_version() -> u32 {
    SETUP_STATE_SCHEMA_VERSION
}

static SECRET_FIELD_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(secret|token|passw|passphrase|api[_-]?key|private[_-]?key|signing[_-]?key|encryption[_-]?key|credential|authorization)",
    )
    .expect("secret field key regex compiles")
});

/// Recursively inspects `value` for any JSON object key matching secret/token/password/api_key/
/// private_key patterns and returns the dotted path of the first offending key, if any.
pub fn find_secret_field(value: &serde_json::Value) -> Option<String> {
    find_secret_field_at(value, "")
}

fn find_secret_field_at(value: &serde_json::Value, prefix: &str) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                if SECRET_FIELD_KEY.is_match(key) {
                    return Some(path);
                }
                if let Some(found) = find_secret_field_at(child, &path) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(items) => {
            for (idx, child) in items.iter().enumerate() {
                let path = format!("{prefix}[{idx}]");
                if let Some(found) = find_secret_field_at(child, &path) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Resumable per-bot setup state persisted atomically to `<bot_home>/setup-state.json`.
///
/// Never stores credentials or tokens; [`Self::save_atomic_in`] refuses to write if
/// [`find_secret_field`] detects any secret-like JSON key or credential-shaped value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupState {
    #[serde(default = "setup_state_version")]
    pub version: u32,
    #[serde(default)]
    pub completed_steps: BTreeSet<String>,
    /// Phase-1 intents recorded before creating external/persistent resources (`step -> resource_id`).
    #[serde(default)]
    pub intents: BTreeMap<String, String>,
    /// Phase-2 confirmed created resources (`step -> resource_id`).
    #[serde(default)]
    pub created_resources: BTreeMap<String, String>,
    #[serde(default)]
    pub redeploy_needed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

impl Default for SetupState {
    fn default() -> Self {
        Self {
            version: SETUP_STATE_SCHEMA_VERSION,
            completed_steps: BTreeSet::new(),
            intents: BTreeMap::new(),
            created_resources: BTreeMap::new(),
            redeploy_needed: false,
            updated_at: None,
        }
    }
}

impl SetupState {
    /// Returns `<bot_home>/setup-state.json`.
    pub fn path_in(bot_home: &Path) -> PathBuf {
        bot_home.join(SETUP_STATE_FILE)
    }

    /// Loads `<bot_home>/setup-state.json`, returning [`Self::default`] when absent.
    pub fn load_in(bot_home: &Path) -> crate::Result<Self> {
        let path = Self::path_in(bot_home);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                crate::HubError::message(format!(
                    "failed to parse setup state {}: {error}",
                    path.display()
                ))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(crate::HubError::Io(error)),
        }
    }

    /// Atomically persists this setup state to `<bot_home>/setup-state.json` via a temp file
    /// (`0600` on Unix) + rename, refusing to write if any secret field or raw secret is present.
    pub fn save_atomic_in(&self, bot_home: &Path) -> crate::Result<()> {
        let value = serde_json::to_value(self).map_err(|error| {
            crate::HubError::message(format!("failed to serialize setup state: {error}"))
        })?;
        if let Some(secret_field) = find_secret_field(&value) {
            return Err(crate::HubError::message(format!(
                "refusing to persist setup state containing secret field `{secret_field}`"
            )));
        }
        let bytes = serde_json::to_vec_pretty(&value).map_err(|error| {
            crate::HubError::message(format!("failed to encode setup state: {error}"))
        })?;
        if std::str::from_utf8(&bytes)
            .is_ok_and(crate::supervisor::memory_import::looks_like_secret)
        {
            return Err(crate::HubError::message(
                "refusing to persist setup state containing credential-like data",
            ));
        }

        std::fs::create_dir_all(bot_home)?;
        let tmp_path = bot_home.join(format!(
            "{SETUP_STATE_FILE}.tmp-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write_result = (|| -> std::io::Result<()> {
            let mut file = options.open(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(crate::HubError::Io(error));
        }
        let target = Self::path_in(bot_home);
        if let Err(error) = std::fs::rename(&tmp_path, &target) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(crate::HubError::Io(error));
        }
        Ok(())
    }

    /// Phase 1 of 2-phase ownership: records intent to create `resource_id` before external side
    /// effects occur.
    pub fn record_intent(&mut self, step: impl Into<String>, resource_id: impl Into<String>) {
        self.intents.insert(step.into(), resource_id.into());
        self.updated_at = Some(crate::storage::now_rfc3339());
    }

    /// Phase 2 of 2-phase ownership: confirms `resource_id` was created and clears any pending
    /// intent for `step`.
    pub fn record_created(&mut self, step: impl Into<String>, resource_id: impl Into<String>) {
        let step = step.into();
        self.intents.remove(&step);
        self.created_resources.insert(step, resource_id.into());
        self.updated_at = Some(crate::storage::now_rfc3339());
    }

    /// Marks `step` as completed.
    pub fn mark_completed(&mut self, step: impl Into<String>) {
        self.completed_steps.insert(step.into());
        self.updated_at = Some(crate::storage::now_rfc3339());
    }

    /// Returns whether `step` has already completed.
    pub fn is_completed(&self, step: &str) -> bool {
        self.completed_steps.contains(step)
    }

    /// Sets or clears the `redeploy_needed` flag.
    pub fn mark_redeploy_needed(&mut self, needed: bool) {
        self.redeploy_needed = needed;
        self.updated_at = Some(crate::storage::now_rfc3339());
    }
}

/// Declaration of one resumable setup step and the downstream steps consuming its unpersisted
/// in-memory outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupStepSpec {
    pub id: String,
    /// Downstream step IDs that consume this step's in-memory/unpersisted output. When any
    /// consumer (directly or transitively) must run on resume, this producer is scheduled to
    /// re-run idempotently even if previously marked completed.
    pub consumers: Vec<String>,
}

impl SetupStepSpec {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            consumers: Vec::new(),
        }
    }

    pub fn with_consumers<I, S>(mut self, consumers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.consumers = consumers.into_iter().map(Into::into).collect();
        self
    }
}

/// Computes the ordered list of setup steps to execute when resuming from `state`.
///
/// Any uncompleted step must run. Additionally, any completed producer step whose `consumers`
/// include a step that must run (directly or transitively) is scheduled to re-run idempotently
/// so its in-memory output is available without ever persisting secrets to disk.
pub fn steps_to_run(steps: &[SetupStepSpec], state: &SetupState) -> Vec<String> {
    let mut needed: HashSet<&str> = steps
        .iter()
        .filter(|step| !state.is_completed(&step.id))
        .map(|step| step.id.as_str())
        .collect();

    loop {
        let mut added = false;
        for step in steps {
            if !needed.contains(step.id.as_str())
                && step
                    .consumers
                    .iter()
                    .any(|consumer| needed.contains(consumer.as_str()))
            {
                needed.insert(step.id.as_str());
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    steps
        .iter()
        .filter(|step| needed.contains(step.id.as_str()))
        .map(|step| step.id.clone())
        .collect()
}

/// Returns `true` when `FERRYX_SETUP_STOP_AFTER` is set to `step` (deterministic crash/resume
/// test hook).
pub fn stop_after_hook_matches(step: &str) -> bool {
    let wanted = step.trim();
    if wanted.is_empty() {
        return false;
    }
    crate::hub_env::var(STOP_AFTER_ENV_KEY)
        .ok()
        .is_some_and(|configured| configured.trim() == wanted)
}

#[cfg(test)]
mod setup_state_tests {
    use super::*;

    #[test]
    fn find_secret_field_rejects_secret_keys_and_allows_clean_state() {
        let clean = serde_json::json!({
            "version": 1,
            "completedSteps": ["preflight", "provision_owner"],
            "intents": {},
            "createdResources": { "provision_owner": "sup-123" },
            "redeployNeeded": false
        });
        assert_eq!(find_secret_field(&clean), None);

        for (payload, expected_path) in [
            (serde_json::json!({"botToken": "x"}), "botToken"),
            (
                serde_json::json!({"nested": {"clientSecret": "x"}}),
                "nested.clientSecret",
            ),
            (
                serde_json::json!({"items": [{"api_key": "x"}]}),
                "items[0].api_key",
            ),
            (serde_json::json!({"db": {"password": "x"}}), "db.password"),
            (
                serde_json::json!({"ssh": {"private_key": "x"}}),
                "ssh.private_key",
            ),
        ] {
            assert_eq!(
                find_secret_field(&payload).as_deref(),
                Some(expected_path),
                "expected secret detection for {payload}"
            );
        }
    }

    #[test]
    fn setup_state_atomic_round_trip_and_secret_rejection() {
        let dir = crate::test_dirs::ShortDir::new("setup-st");
        let bot_home = dir.join("bot");

        // Missing file loads as default empty state.
        let initial = SetupState::load_in(&bot_home).unwrap();
        assert_eq!(initial, SetupState::default());

        let mut state = initial;
        state.record_intent("provision_owner", "owner-pending-1");
        assert_eq!(
            state.intents.get("provision_owner").map(String::as_str),
            Some("owner-pending-1")
        );
        state.save_atomic_in(&bot_home).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(SetupState::path_in(&bot_home))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "setup-state.json must be mode 0600");
        }

        let loaded = SetupState::load_in(&bot_home).unwrap();
        assert_eq!(loaded, state);

        // Phase-2 confirmation clears pending intent and records created resource.
        let mut confirmed = loaded;
        confirmed.record_created("provision_owner", "owner-confirmed-1");
        confirmed.mark_completed("provision_owner");
        confirmed.mark_redeploy_needed(true);
        confirmed.save_atomic_in(&bot_home).unwrap();

        let reloaded = SetupState::load_in(&bot_home).unwrap();
        assert!(!reloaded.intents.contains_key("provision_owner"));
        assert_eq!(
            reloaded
                .created_resources
                .get("provision_owner")
                .map(String::as_str),
            Some("owner-confirmed-1")
        );
        assert!(reloaded.is_completed("provision_owner"));
        assert!(reloaded.redeploy_needed);

        // Secret-named step key is rejected before writing to disk.
        let mut tainted_key = reloaded.clone();
        tainted_key.record_intent("slack_bot_token", "placeholder");
        assert!(tainted_key.save_atomic_in(&bot_home).is_err());

        // Raw secret value is also rejected before writing to disk.
        let mut tainted_value = reloaded.clone();
        tainted_value.record_intent("channel_bind", "xoxb-1234567890-abcdef");
        assert!(tainted_value.save_atomic_in(&bot_home).is_err());

        // Rejected saves leave the prior committed file untouched.
        assert_eq!(SetupState::load_in(&bot_home).unwrap(), reloaded);
    }

    #[test]
    fn consumers_reverse_dependency_resume_reruns_required_producers_only() {
        let steps = vec![
            SetupStepSpec::new("auth").with_consumers(["configure_channel"]),
            SetupStepSpec::new("provision_db"),
            SetupStepSpec::new("configure_channel").with_consumers(["start_daemon"]),
            SetupStepSpec::new("start_daemon"),
        ];

        // Fresh state runs all steps in order.
        let mut state = SetupState::default();
        assert_eq!(
            steps_to_run(&steps, &state),
            vec!["auth", "provision_db", "configure_channel", "start_daemon"]
        );

        // First 3 completed, `start_daemon` interrupted: `configure_channel` and its upstream
        // producer `auth` must re-run transitively, while independent `provision_db` stays skipped.
        state.mark_completed("auth");
        state.mark_completed("provision_db");
        state.mark_completed("configure_channel");
        assert_eq!(
            steps_to_run(&steps, &state),
            vec!["auth", "configure_channel", "start_daemon"]
        );

        // Once all steps complete, nothing needs to run.
        state.mark_completed("start_daemon");
        assert!(steps_to_run(&steps, &state).is_empty());
    }

    #[tokio::test]
    async fn stop_after_hook_matches_configured_step() {
        let env = BTreeMap::from([(
            STOP_AFTER_ENV_KEY.to_owned(),
            "configure_channel".to_owned(),
        )]);
        crate::hub_env::with_fallback(env, async {
            assert!(stop_after_hook_matches("configure_channel"));
            assert!(!stop_after_hook_matches("provision_db"));
            assert!(!stop_after_hook_matches(""));
        })
        .await;
    }
}
