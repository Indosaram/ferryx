//! Pluggable BYOK + BYO harness/agent registry and per-run [`RuntimeStamp`] log.
//!
//! Security invariant (matching GOAT 2): provider credentials stay on the executing machine.
//! Profiles store only an optional local environment variable name (`byok_env_var`), never raw
//! API keys or tokens; HTTP views expose only `{ provider, envVar, configured: bool }`.

mod discovery;

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::core_agent::{self, SupervisorCore};
use crate::supervisor::fap_host::ListedModel;
use crate::supervisor::memory_import::looks_like_secret;
use crate::supervisor::orchestration::HarnessInfo;

pub use ferryx_hub_proto::harness::{
    runs_configured_model, takes_model, tool_args, unattended_preset, HarnessKind, PermissionMode,
    Unattendee,
};

/// Redacted BYOK status surfaced over HTTP and runtime stamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByokStatus {
    pub provider: Option<String>,
    pub env_var: Option<String>,
    pub configured: bool,
}

/// Stored harness/agent profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessProfile {
    pub id: String,
    pub name: String,
    pub kind: HarnessKind,
    pub command: String,
    pub args: Vec<String>,
    pub default_model: Option<String>,
    pub byok_provider: Option<String>,
    pub byok_env_var: Option<String>,
    pub permission_mode: PermissionMode,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Public API view of a harness profile with local-only BYOK readiness and binary availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessView {
    pub id: String,
    pub name: String,
    /// What the harness host calls the harness this profile runs; the profile's own name for a
    /// custom command.
    pub label: String,
    pub kind: HarnessKind,
    pub command: String,
    pub args: Vec<String>,
    pub default_model: Option<String>,
    /// The models the profile's harness lists; empty when it lists none, and the picker then offers
    /// `default_model` alone.
    pub models: Vec<HarnessModel>,
    pub byok: ByokStatus,
    pub permission_mode: PermissionMode,
    /// The permission modes the harness takes; empty when the host does not say.
    pub permission_modes: Vec<PermissionMode>,
    /// The supervisor itself, on whatever harness its core runs: what an app chat talks to.
    pub core: bool,
    /// The harnesses a chat can put the supervisor on, the configured one first and those that
    /// cannot run last; empty for any other profile.
    #[serde(default)]
    pub core_harnesses: Vec<CoreHarness>,
    pub enabled: bool,
    pub available: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// One harness the supervisor can run on (`coreHarness` of a send), as the composer shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreHarness {
    pub id: String,
    pub label: String,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    /// The model a turn that names none runs on; `None` leaves it to the harness.
    pub default_model: Option<String>,
    pub models: Vec<HarnessModel>,
    pub permission_modes: Vec<PermissionMode>,
    /// Accepts image input.
    pub images: bool,
}

/// One model a harness can run, as the composer's model picker shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessModel {
    /// Sent back as `modelOverride`.
    pub id: String,
    pub name: String,
    /// Zero when the harness does not say.
    pub context_tokens: u64,
    /// Accepts image input.
    pub images: bool,
    /// Reasoning effort levels, lowest first (`effortOverride`); empty when the model takes none.
    pub efforts: Vec<String>,
    /// The level the model runs at when a turn names none; `None` when the harness does not say.
    pub default_effort: Option<String>,
}

impl HarnessModel {
    fn listed(model: ListedModel, images: bool) -> Self {
        Self {
            id: model.id,
            name: model.label,
            context_tokens: 0,
            images,
            efforts: model.efforts,
            default_effort: None,
        }
    }
}

impl HarnessProfile {
    /// The key the profile's turns are handed, and whether it is set here.
    fn byok(&self) -> ByokStatus {
        let env_var = self
            .byok_env_var
            .clone()
            .or_else(|| self.kind.default_byok_env_var().map(str::to_owned));
        ByokStatus {
            provider: self.byok_provider.clone(),
            configured: env_var.as_deref().is_some_and(env_var_configured),
            env_var,
        }
    }

    fn view(
        &self,
        available: bool,
        models: Vec<HarnessModel>,
        info: Option<&HarnessInfo>,
    ) -> HarnessView {
        let label = match (&self.kind, info) {
            (HarnessKind::Custom, _) => self.name.clone(),
            (_, Some(info)) => info.label.clone(),
            (kind, None) => kind.as_str().to_owned(),
        };
        let permission_modes =
            info.map_or_else(Vec::new, |info| permission_modes(&self.kind, info));
        HarnessView {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            default_model: self.default_model.clone(),
            models,
            byok: self.byok(),
            permission_mode: self.permission_mode,
            permission_modes,
            core: self.kind.is_core(),
            core_harnesses: Vec::new(),
            label,
            enabled: self.enabled,
            available,
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

/// The modes of `kind` that the harness offers for a new thread.
fn permission_modes(kind: &HarnessKind, info: &HarnessInfo) -> Vec<PermissionMode> {
    [
        PermissionMode::Supervised,
        PermissionMode::Auto,
        PermissionMode::Plan,
        PermissionMode::FullAccess,
    ]
    .into_iter()
    .filter(|mode| {
        kind.preset(*mode)
            .is_some_and(|preset| info.permissions.contains(&preset))
    })
    .collect()
}

/// The harnesses the supervisor can be put on, each with its models.
async fn core_harnesses(
    core: &core_agent::AgentCore,
    listed: &[HarnessInfo],
) -> Result<Vec<CoreHarness>> {
    let configured = core.settings().await?.core;
    let ids: Vec<String> = listed
        .iter()
        .filter(|info| info.available)
        .map(|info| info.id.clone())
        .collect();
    let mut catalogs = core.catalogs(&ids).await;
    let host = core.host();
    let mut offered = Vec::with_capacity(listed.len());
    for info in listed {
        let own = configured
            .model
            .clone()
            .filter(|_| info.id == configured.harness);
        let default_model = match own {
            Some(model) => Some(model),
            None => host.default_model(&info.id).await,
        };
        offered.push(CoreHarness {
            id: info.id.clone(),
            label: info.label.clone(),
            available: info.available,
            unavailable_reason: info.unavailable_reason.clone(),
            default_model,
            models: catalogs
                .remove(&info.id)
                .into_iter()
                .flatten()
                .map(|model| HarnessModel::listed(model, info.images))
                .collect(),
            permission_modes: HarnessKind::parse(&info.id)
                .map(|kind| permission_modes(&kind, info))
                .unwrap_or_default(),
            images: info.images,
        });
    }
    offered.sort_by_key(|harness| (!harness.available, harness.id != configured.harness));
    Ok(offered)
}

/// The views of `profiles`, each with what its harness reports now.
pub async fn views(profiles: Vec<HarnessProfile>) -> Result<Vec<HarnessView>> {
    let core = core_agent::installed();
    let mut listed: Vec<HarnessInfo> = Vec::new();
    if let Some(core) = &core {
        match core.host().listing().await {
            Ok(rows) => listed = rows,
            Err(error) => tracing::warn!(%error, "the harnesses were not listed"),
        }
    }
    let mut catalogs: HashMap<String, Vec<HarnessModel>> = HashMap::new();
    let core_harness = match &core {
        Some(core) => core
            .readiness()
            .await
            .inspect_err(|error| tracing::warn!(%error, "the core's readiness was not read"))
            .ok(),
        None => None,
    };
    let mut views = Vec::with_capacity(profiles.len());
    for profile in profiles {
        let harness = if profile.kind.is_core() {
            core_harness
                .as_ref()
                .and_then(|status| status.harness.as_deref())
        } else {
            Some(profile.kind.as_str())
        };
        let info = listed.iter().find(|info| Some(info.id.as_str()) == harness);
        let (available, models) = match (&profile.kind, &core) {
            (kind, _) if kind.one_shot().is_some() => {
                let command = profile.command.clone();
                // A PATH lookup: filesystem work, off the async workers.
                let found = crate::running_bot::spawn_blocking(move || command_exists(&command))
                    .await
                    .map_err(|error| HubError::message(format!("harness view: {error}")))?;
                (found, Vec::new())
            }
            (_, None) | (HarnessKind::Custom, _) => (false, Vec::new()),
            (kind, Some(core)) if kind.is_core() => match &core_harness {
                Some(status) => (
                    status.available,
                    core_models(core, status.harness.as_deref()).await,
                ),
                None => (false, Vec::new()),
            },
            (HarnessKind::Registered(id), Some(core)) => match info {
                Some(info) if info.available => {
                    if !catalogs.contains_key(id) {
                        let models = core.host().catalog(id).await;
                        let models = models
                            .into_iter()
                            .map(|model| HarnessModel::listed(model, info.images))
                            .collect();
                        catalogs.insert(id.clone(), models);
                    }
                    (true, catalogs[id].clone())
                }
                _ => (false, Vec::new()),
            },
        };
        let mut view = profile.view(available, models, info);
        if let (true, Some(core)) = (view.core, &core) {
            match core_harnesses(core, &listed).await {
                Ok(harnesses) => view.core_harnesses = harnesses,
                Err(error) => tracing::warn!(%error, "the core's harnesses were not listed"),
            }
        }
        views.push(view);
    }
    Ok(views)
}

/// [`views`] of one profile.
pub async fn view(profile: HarnessProfile) -> Result<HarnessView> {
    views(vec![profile])
        .await?
        .pop()
        .ok_or_else(|| HubError::message("the harness has no view"))
}

/// The models the core's harness lists, for an app that does not know `coreHarnesses`.
async fn core_models(core: &core_agent::AgentCore, harness: Option<&str>) -> Vec<HarnessModel> {
    let Some(harness) = harness else {
        return Vec::new();
    };
    let mut catalogs = core.catalogs(&[harness.to_owned()]).await;
    catalogs
        .remove(harness)
        .into_iter()
        .flatten()
        // The core answers for what its harness takes, so images are not ruled out here.
        .map(|model| HarnessModel::listed(model, true))
        .collect()
}

/// The harnesses the host runs on this machine, to register as profiles.
pub async fn discover_local_harnesses() -> Result<Vec<DiscoveredHarness>> {
    let core = core_agent::installed().ok_or_else(core_stopped)?;
    let listed = core.host().listing().await?;
    // The supervisor core is offered beside the harnesses it could run on.
    let core_kind = HarnessKind::core();
    let status = core.readiness().await?;
    let own = DiscoveredHarness {
        suggested_id: core_kind.as_str().to_owned(),
        display_name: "Supervisor core".to_owned(),
        command: core_kind.as_str().to_owned(),
        kind: core_kind,
        available: status.available,
        resolved_path: None,
        default_args: Vec::new(),
        byok: None,
    };
    Ok(std::iter::once(own)
        .chain(listed.into_iter().map(|info| {
            let kind = HarnessKind::Registered(info.id.clone());
            let byok = kind.byok().map(|byok| ByokStatus {
                provider: Some(byok.provider.clone()),
                env_var: Some(byok.env_var.clone()),
                configured: env_var_configured(&byok.env_var),
            });
            DiscoveredHarness {
                kind,
                suggested_id: info.id.clone(),
                display_name: info.label,
                command: info.id,
                available: info.available,
                resolved_path: None,
                default_args: Vec::new(),
                byok,
            }
        }))
        .collect())
}

fn core_stopped() -> HubError {
    HubError::Agent {
        code: core_agent::CORE_STOPPED,
        message: "the supervisor core has not started on this computer".to_owned(),
    }
}

/// Input payload to register or update a BYO harness profile.
pub use ferryx_hub_proto::harness::HarnessUpsert;

/// One harness the host reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredHarness {
    pub kind: HarnessKind,
    pub suggested_id: String,
    pub display_name: String,
    pub command: String,
    pub available: bool,
    pub resolved_path: Option<String>,
    pub default_args: Vec<String>,
    /// The kind's BYOK env var and whether it is set here; `None` for a kind that has none.
    pub byok: Option<ByokStatus>,
}

/// The `discoverHarnesses` answer: candidates and the machine they were found on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDiscovery {
    pub candidates: Vec<DiscoveredHarness>,
    pub machine_id: String,
}

/// The active bot's own BYOK key named `var`: a bot other than `default` never gets the key the
/// daemon's environment holds.
fn byok_secret(var: &str) -> Option<String> {
    crate::hub_env::var(var)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// Whether `var` holds a non-blank value for the active bot. Only this bool ever leaves the hub.
fn env_var_configured(var: &str) -> bool {
    byok_secret(var).is_some()
}

/// Immutable execution stamp persisted for every supervisor/worker turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeStamp {
    pub stamp_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub harness_id: String,
    pub harness_kind: HarnessKind,
    pub cli_binary: String,
    pub cli_version: Option<String>,
    pub model: Option<String>,
    pub host_id: String,
    pub byok: ByokStatus,
    pub permission_mode: PermissionMode,
    pub workspace_path: Option<String>,
    pub created_at: String,
}

/// Validates that `env_var` is a clean POSIX env variable identifier, never a raw secret, and
/// never a reserved hub, process, cloud/git credential, or loader/shell injection variable.
pub fn validate_byok_env_var(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HubError::message("byok_env_var must not be empty"));
    }
    if looks_like_secret(trimmed) {
        return Err(HubError::message(
            "byok_env_var must be an environment variable name, not a raw secret",
        ));
    }
    let mut chars = trimmed.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_uppercase() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !first_ok || !rest_ok || trimmed.len() > 128 {
        return Err(HubError::message(format!(
            "invalid byok_env_var '{trimmed}': expected uppercase POSIX identifier (e.g. ANTHROPIC_API_KEY)"
        )));
    }
    const FORBIDDEN_EXACT: &[&str] = &[
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "DATABASE_URL",
        "NODE_OPTIONS",
        "BASH_ENV",
    ];
    const FORBIDDEN_PREFIXES: &[&str] = &["AWS_", "SSH_", "LD_", "DYLD_", "PYTHON"];
    let disallowed = crate::hub_env::PROCESS_KEYS.contains(&trimmed)
        || crate::hub_env::SETTING_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
        || FORBIDDEN_EXACT.contains(&trimmed)
        || FORBIDDEN_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix));
    if disallowed {
        return Err(HubError::message(format!(
            "byok_env_var '{trimmed}' is reserved or disallowed"
        )));
    }
    Ok(trimmed.to_owned())
}

fn command_exists(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = Path::new(trimmed);
    if path.components().count() > 1 {
        return path.is_file();
    }
    discovery::resolve_command(trimmed).is_some()
}

type HarnessRow = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    i64,
    String,
    String,
);

fn row_to_profile(row: HarnessRow) -> Result<HarnessProfile> {
    let args: Vec<String> = serde_json::from_str(&row.4).unwrap_or_default();
    Ok(HarnessProfile {
        id: row.0,
        name: row.1,
        kind: HarnessKind::parse(&row.2)?,
        command: row.3,
        args,
        default_model: row.5,
        byok_provider: row.6,
        byok_env_var: row.7,
        permission_mode: PermissionMode::parse(&row.8)?,
        enabled: row.9 != 0,
        created_at: row.10,
        updated_at: row.11,
    })
}

/// Inserts or updates a BYO harness profile.
pub async fn upsert_harness(pool: &SqlitePool, input: HarnessUpsert) -> Result<HarnessProfile> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(HubError::message("harness name must not be empty"));
    }
    let command = match (&input.kind, input.command.trim()) {
        (kind, "") if kind.one_shot().is_some_and(|line| line.command.is_empty()) => {
            return Err(HubError::message("harness command must not be empty"));
        }
        // A registered harness is run by its id; the column is kept for the API.
        (kind, "") => kind
            .one_shot()
            .map_or(kind.as_str(), |line| line.command.as_str()),
        (_, command) => command,
    };
    let byok_env_var = match input.byok_env_var.as_deref().map(str::trim) {
        Some(v) if !v.is_empty() => Some(validate_byok_env_var(v)?),
        _ => None,
    };
    let byok_provider = input
        .byok_provider
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    if let Some(provider) = byok_provider.as_deref() {
        if looks_like_secret(provider) {
            return Err(HubError::message(
                "byok_provider must be a provider name, not a secret",
            ));
        }
    }
    let id = input
        .id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("harness-{}", uuid::Uuid::new_v4()));
    if !(input.enabled && input.kind.is_core()) && core_harness(pool).await?.id == id {
        return Err(HubError::config(
            "the supervisor's own profile stays enabled and keeps its kind",
        ));
    }
    let args_json = serde_json::to_string(&input.args)
        .map_err(|e| HubError::message(format!("serialize args: {e}")))?;
    let default_model = input
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let now = now_rfc3339();
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO supervisor_harnesses
            (id, name, kind, command, args_json, default_model, byok_provider, byok_env_var,
             permission_mode, enabled, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            kind = excluded.kind,
            command = excluded.command,
            args_json = excluded.args_json,
            default_model = excluded.default_model,
            byok_provider = excluded.byok_provider,
            byok_env_var = excluded.byok_env_var,
            permission_mode = excluded.permission_mode,
            enabled = excluded.enabled,
            updated_at = excluded.updated_at",
    )
    .bind(&id)
    .bind(name)
    .bind(input.kind.as_str())
    .bind(command)
    .bind(args_json)
    .bind(default_model)
    .bind(byok_provider)
    .bind(byok_env_var)
    .bind(input.permission_mode.as_str())
    .bind(if input.enabled { 1_i64 } else { 0_i64 })
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    get_harness(pool, &id)
        .await?
        .ok_or_else(|| HubError::message("saved harness could not be read back"))
}

pub async fn get_harness(pool: &SqlitePool, id: &str) -> Result<Option<HarnessProfile>> {
    let row: Option<HarnessRow> = sqlx::query_as(
        "SELECT id, name, kind, command, args_json, default_model, byok_provider, byok_env_var,
                permission_mode, enabled, created_at, updated_at
           FROM supervisor_harnesses
          WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(row_to_profile).transpose()
}

pub async fn list_harnesses(pool: &SqlitePool) -> Result<Vec<HarnessProfile>> {
    let rows: Vec<HarnessRow> = sqlx::query_as(
        "SELECT id, name, kind, command, args_json, default_model, byok_provider, byok_env_var,
                permission_mode, enabled, created_at, updated_at
           FROM supervisor_harnesses
          ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(row_to_profile).collect()
}

/// The supervisor's own profile, which a chat runs on unless its creator names another.
pub async fn core_harness(pool: &SqlitePool) -> Result<HarnessProfile> {
    list_harnesses(pool)
        .await?
        .into_iter()
        .find(|profile| profile.kind.is_core())
        .ok_or_else(|| HubError::message("the supervisor has no profile on this hub"))
}

pub async fn delete_harness(pool: &SqlitePool, id: &str) -> Result<bool> {
    if core_harness(pool).await?.id == id {
        return Err(HubError::config(
            "the supervisor's own profile cannot be removed",
        ));
    }
    let mut tx = pool.begin_write().await?;
    let in_use: i64 = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM supervisor_chat_turns
             WHERE status = 'running' AND harness_id = ?
         )",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if in_use != 0 {
        return Err(HubError::HarnessInUse(id.to_owned()));
    }
    let res = sqlx::query("DELETE FROM supervisor_harnesses WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(res.rows_affected() > 0)
}

/// Persists an immutable [`RuntimeStamp`].
pub async fn record_runtime_stamp(pool: &SqlitePool, stamp: &RuntimeStamp) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO supervisor_runtime_stamps
            (stamp_id, thread_id, turn_id, harness_id, harness_kind, cli_binary, cli_version,
             model, host_id, byok_provider, byok_env_var, byok_configured, permission_mode,
             workspace_path, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&stamp.stamp_id)
    .bind(&stamp.thread_id)
    .bind(&stamp.turn_id)
    .bind(&stamp.harness_id)
    .bind(stamp.harness_kind.as_str())
    .bind(&stamp.cli_binary)
    .bind(&stamp.cli_version)
    .bind(&stamp.model)
    .bind(&stamp.host_id)
    .bind(&stamp.byok.provider)
    .bind(&stamp.byok.env_var)
    .bind(if stamp.byok.configured { 1_i64 } else { 0_i64 })
    .bind(stamp.permission_mode.as_str())
    .bind(&stamp.workspace_path)
    .bind(&stamp.created_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

type StampRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    i64,
    String,
    Option<String>,
    String,
);

/// Lists recent runtime stamps, optionally filtered by `thread_id`.
pub async fn list_runtime_stamps(
    pool: &SqlitePool,
    thread_id: Option<&str>,
    limit: usize,
) -> Result<Vec<RuntimeStamp>> {
    let limit = limit.clamp(1, 200) as i64;
    let rows: Vec<StampRow> = match thread_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(tid) => {
            sqlx::query_as(
                "SELECT stamp_id, thread_id, turn_id, harness_id, harness_kind, cli_binary,
                        cli_version, model, host_id, byok_provider, byok_env_var, byok_configured,
                        permission_mode, workspace_path, created_at
                   FROM supervisor_runtime_stamps
                  WHERE thread_id = ?
                  ORDER BY created_at DESC, rowid DESC
                  LIMIT ?",
            )
            .bind(tid)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT stamp_id, thread_id, turn_id, harness_id, harness_kind, cli_binary,
                        cli_version, model, host_id, byok_provider, byok_env_var, byok_configured,
                        permission_mode, workspace_path, created_at
                   FROM supervisor_runtime_stamps
                  ORDER BY created_at DESC, rowid DESC
                  LIMIT ?",
            )
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
    };
    rows.into_iter().map(stamp_from_row).collect()
}

/// The runtime stamp `stamp_id`, however old.
pub async fn get_runtime_stamp(pool: &SqlitePool, stamp_id: &str) -> Result<Option<RuntimeStamp>> {
    let row: Option<StampRow> = sqlx::query_as(
        "SELECT stamp_id, thread_id, turn_id, harness_id, harness_kind, cli_binary,
                cli_version, model, host_id, byok_provider, byok_env_var, byok_configured,
                permission_mode, workspace_path, created_at
           FROM supervisor_runtime_stamps
          WHERE stamp_id = ?",
    )
    .bind(stamp_id)
    .fetch_optional(pool)
    .await?;
    row.map(stamp_from_row).transpose()
}

fn stamp_from_row(row: StampRow) -> Result<RuntimeStamp> {
    Ok(RuntimeStamp {
        stamp_id: row.0,
        thread_id: row.1,
        turn_id: row.2,
        harness_id: row.3,
        harness_kind: HarnessKind::parse(&row.4)?,
        cli_binary: row.5,
        cli_version: row.6,
        model: row.7,
        host_id: row.8,
        byok: ByokStatus {
            provider: row.9,
            env_var: row.10,
            configured: row.11 != 0,
        },
        permission_mode: PermissionMode::parse(&row.12)?,
        workspace_path: row.13,
        created_at: row.14,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_crud_redacts_byok_and_rejects_raw_secrets() {
        let pool = crate::storage::memory().await.unwrap();

        // Raw secret in byok_env_var must be rejected.
        let bad = upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("bad".into()),
                name: "Bad".into(),
                kind: HarnessKind::parse("claude_code").unwrap(),
                command: "claude".into(),
                args: vec![],
                default_model: None,
                byok_provider: Some("anthropic".into()),
                byok_env_var: Some("sk-ant-api03-secretvalue1234567890".into()),
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await;
        assert!(bad.is_err(), "raw secret must be rejected");

        // Valid BYO harness + BYOK env var reference succeeds and never serializes secret values.
        let saved = upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("codex-local".into()),
                name: "Codex Local".into(),
                kind: HarnessKind::parse("codex").unwrap(),
                command: "/bin/sh".into(),
                args: vec!["-c".into(), "cat".into()],
                default_model: Some("gpt-5.3-codex".into()),
                byok_provider: Some("openai".into()),
                byok_env_var: Some("FERRYX_TEST_BYOK_KEY".into()),
                permission_mode: PermissionMode::Auto,
                enabled: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(saved.id, "codex-local");
        let view = view(saved).await.unwrap();
        assert_eq!(view.byok.env_var.as_deref(), Some("FERRYX_TEST_BYOK_KEY"));
        // Without a running core nothing can say the harness is there.
        assert!(!view.available);

        // The supervisor's own profile is always there, and neither removed nor turned off.
        let core = core_harness(&pool).await.unwrap();
        assert_eq!(list_harnesses(&pool).await.unwrap().len(), 2);
        assert!(delete_harness(&pool, "codex-local").await.unwrap());
        assert!(delete_harness(&pool, &core.id).await.is_err());
        let disabled = HarnessUpsert {
            id: Some(core.id.clone()),
            name: core.name.clone(),
            kind: core.kind.clone(),
            command: core.command.clone(),
            args: vec![],
            default_model: None,
            byok_provider: None,
            byok_env_var: None,
            permission_mode: PermissionMode::Supervised,
            enabled: false,
        };
        assert!(upsert_harness(&pool, disabled).await.is_err());
        let left = list_harnesses(&pool).await.unwrap();
        assert_eq!(left.len(), 1);
        assert!(left[0].enabled && left[0].id == core.id);
    }

    #[test]
    fn validate_byok_env_var_hardens_denylist_and_preserves_test_keys() {
        for allowed in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "CURSOR_API_KEY",
            "FERRYX_TEST_BYOK_KEY",
            "FERRYX_CHAT_TEST_KEY",
            "FERRYX_E2E_BYOK_KEY",
        ] {
            assert_eq!(
                validate_byok_env_var(allowed).unwrap(),
                allowed,
                "expected {allowed} to remain valid"
            );
        }
        for rejected in [
            "PATH",
            "HOME",
            "SSH_AUTH_SOCK",
            "SSH_AGENT_PID",
            "SLACK_BOT_TOKEN",
            "DISCORD_BOT_TOKEN",
            "TELEGRAM_BOT_TOKEN",
            "FERRYX_HUB_TELEGRAM_TOKEN",
            "OMON_WORKSPACE_ROOT",
            "TYPESAFE_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "DATABASE_URL",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "NODE_OPTIONS",
            "BASH_ENV",
            "PYTHONPATH",
            "PYTHONSTARTUP",
        ] {
            assert!(
                validate_byok_env_var(rejected).is_err(),
                "expected {rejected} to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn delete_harness_returns_harness_in_use_while_a_turn_is_left_running() {
        let pool = crate::storage::memory().await.unwrap();
        let hid = format!("hold-del-{}", uuid::Uuid::new_v4());
        upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some(hid.clone()),
                name: "Hold Delete".into(),
                kind: HarnessKind::Custom,
                command: "/bin/sh".into(),
                args: vec!["-c".into(), "cat".into()],
                default_model: None,
                byok_provider: None,
                byok_env_var: None,
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();

        // A turn an earlier build left running on the harness blocks delete_harness.
        sqlx::query(
            "INSERT INTO supervisor_chat_turns
                (turn_id, thread_id, role, content, status, created_at, harness_id)
             VALUES ('turn-db-running', 'thr-del', 'user', 'hi', 'running', '2026-12-25T00:00:00Z', ?)",
        )
        .bind(&hid)
        .execute(&pool)
        .await
        .unwrap();
        let db_err = delete_harness(&pool, &hid).await.unwrap_err();
        assert_eq!(db_err.code(), Some("HARNESS_IN_USE"));

        // Once settled, delete succeeds.
        sqlx::query("UPDATE supervisor_chat_turns SET status = 'completed' WHERE turn_id = 'turn-db-running'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(delete_harness(&pool, &hid).await.unwrap());
    }
}
