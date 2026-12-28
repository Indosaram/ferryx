//! Pluggable BYOK + BYO harness/agent registry and per-run [`RuntimeStamp`] log.
//!
//! Security invariant (matching GOAT 2): provider credentials stay on the executing machine.
//! Profiles store only an optional local environment variable name (`byok_env_var`), never raw
//! API keys or tokens; HTTP views expose only `{ provider, envVar, configured: bool }`.

mod core_turn;
mod custom;
mod discovery;
mod host_turn;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::sync::watch;

use crate::error::{HubError, Result};
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::core_agent::{self, SupervisorCore};
use crate::supervisor::fap_host::ListedModel;
use crate::supervisor::memory_import::looks_like_secret;
use crate::supervisor::orchestration::HarnessInfo;
use crate::supervisor_chat::cancel::{TurnCancelHandle, TurnCancellationRegistry};
use crate::supervisor_chat::ops::{ActivityState, SupervisorToolCall};

/// Default timeout for a single harness turn.
pub const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(120);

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

/// Request to execute one turn through a registered BYO harness.
#[derive(Debug, Clone)]
pub struct HarnessTurnRequest {
    pub thread_id: String,
    pub turn_id: String,
    pub request_id: Option<String>,
    pub prompt: String,
    pub system_context: Option<String>,
    /// The harness the supervisor core runs this turn on; its configured one when absent.
    pub core_harness: Option<String>,
    pub model_override: Option<String>,
    /// Reasoning effort for this turn, as the model's catalog entry spells it.
    pub effort_override: Option<String>,
    pub permission_override: Option<PermissionMode>,
    pub workspace_path: Option<String>,
    pub host_id: String,
    pub timeout: Duration,
    /// Images for this turn, already checked at the hub boundary.
    pub images: Vec<TurnImage>,
    /// True when the prompt originated from an untrusted external trigger (e.g. inbound webhook).
    pub tainted: bool,
}

/// Incremental progress emitted by a running harness turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessStreamEvent {
    TextDelta(String),
    Activity {
        state: ActivityState,
        label: Option<String>,
    },
    ToolStart {
        call_id: String,
        name: String,
        summary: Option<String>,
    },
    ToolEnd {
        call_id: String,
        name: String,
        ok: bool,
        summary: Option<String>,
    },
}

/// Outcome of executing one turn with cooperative cancellation and streaming progress.
#[derive(Debug, Clone)]
pub enum TurnExecutionOutcome {
    Completed(HarnessTurnOutput),
    Cancelled {
        partial_reply: String,
        tool_calls: Vec<SupervisorToolCall>,
        duration_ms: u64,
    },
}

/// One image a turn hands its harness: decoded bytes and their `image/*` MIME type.
#[derive(Clone, PartialEq, Eq)]
pub struct TurnImage {
    pub mime: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for TurnImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnImage")
            .field("mime", &self.mime)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

impl TurnImage {
    /// A file extension for the image, from its MIME subtype (`image/svg+xml` -> `svg`).
    fn extension(&self) -> String {
        let subtype = self.mime.split_once('/').map_or("", |(_, s)| s);
        let ext: String = subtype
            .split(['+', ';'])
            .next()
            .unwrap_or("")
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase();
        match ext.as_str() {
            "" => "img".to_owned(),
            "jpeg" => "jpg".to_owned(),
            _ => ext,
        }
    }
}

/// The per-turn directory a turn's images are written to, under the OS temp dir. The turn removes
/// it when the harness returns ([`TurnImageDir::remove`]); dropping it unremoved (a timed-out or
/// dropped turn task) removes it on a blocking thread instead.
struct TurnImageDir {
    dir: PathBuf,
    paths: Vec<PathBuf>,
}

fn remove_image_dir(dir: &Path) {
    if let Err(error) = std::fs::remove_dir_all(dir) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(dir = %dir.display(), %error, "turn image dir not removed");
        }
    }
}

impl TurnImageDir {
    async fn write(images: Vec<TurnImage>) -> Result<Option<Self>> {
        if images.is_empty() {
            return Ok(None);
        }
        let name = format!("ferryx-turn-images-{}", uuid::Uuid::new_v4());
        let dir = std::env::temp_dir().join(name);
        let written = crate::running_bot::spawn_blocking(move || {
            // Owned from here on: a failed write below still removes the directory.
            let mut written = Self {
                dir,
                paths: Vec::with_capacity(images.len()),
            };
            std::fs::create_dir_all(&written.dir)?;
            for (index, image) in images.iter().enumerate() {
                let file = format!("image-{}.{}", index + 1, image.extension());
                let path = written.dir.join(file);
                std::fs::write(&path, &image.bytes)?;
                written.paths.push(path);
            }
            Ok::<_, std::io::Error>(written)
        })
        .await
        .map_err(|error| HubError::message(format!("write turn images: {error}")))?;
        written
            .map(Some)
            .map_err(|error| HubError::message(format!("write turn images: {error}")))
    }

    /// Removes the directory now, off the async workers.
    async fn remove(mut self) {
        let dir = std::mem::take(&mut self.dir);
        let removed = crate::running_bot::spawn_blocking(move || remove_image_dir(&dir)).await;
        if let Err(error) = removed {
            tracing::warn!(%error, "turn image dir removal stopped");
        }
    }
}

impl Drop for TurnImageDir {
    fn drop(&mut self) {
        if self.dir.as_os_str().is_empty() {
            return;
        }
        let dir = std::mem::take(&mut self.dir);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(crate::running_bot::carry_blocking(move || {
                    remove_image_dir(&dir)
                }));
            }
            Err(_) => remove_image_dir(&dir),
        }
    }
}

/// Result of executing one turn through a BYO harness.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessTurnOutput {
    pub reply: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stamp: RuntimeStamp,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<SupervisorToolCall>,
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

static HARNESS_LOCKS: crate::running_bot::BotSlot<HashMap<String, Arc<tokio::sync::RwLock<()>>>> =
    crate::running_bot::BotSlot::new();

fn harness_lock(harness_id: &str) -> Arc<tokio::sync::RwLock<()>> {
    HARNESS_LOCKS.with(|map| {
        Arc::clone(
            map.entry(harness_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::RwLock::new(()))),
        )
    })
}

pub async fn delete_harness(pool: &SqlitePool, id: &str) -> Result<bool> {
    if core_harness(pool).await?.id == id {
        return Err(HubError::config(
            "the supervisor's own profile cannot be removed",
        ));
    }
    let lock = harness_lock(id);
    let _write_guard = lock
        .try_write()
        .map_err(|_| HubError::HarnessInUse(id.to_owned()))?;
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
    drop(_write_guard);
    if res.rows_affected() > 0 {
        HARNESS_LOCKS.with(|map| {
            if let Some(entry) = map.get(id) {
                if Arc::strong_count(entry) <= 2 {
                    map.remove(id);
                }
            }
        });
    }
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

async fn wait_generation_cancel(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    loop {
        if rx.changed().await.is_err() {
            // Sender dropped without signalling cancellation: wait forever rather than
            // spuriously cancelling an active turn.
            std::future::pending::<()>().await;
        }
        if *rx.borrow_and_update() {
            return;
        }
    }
}

fn record_tool_call_event(tools: &Mutex<Vec<SupervisorToolCall>>, event: &HarnessStreamEvent) {
    match event {
        HarnessStreamEvent::ToolStart {
            call_id,
            name,
            summary,
        } => {
            let mut list = tools.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = list.iter_mut().find(|t| t.call_id == *call_id) {
                existing.name = name.clone();
                existing.status = "running".to_owned();
                if summary.is_some() {
                    existing.summary = summary.clone();
                }
            } else {
                list.push(SupervisorToolCall {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    status: "running".to_owned(),
                    summary: summary.clone(),
                    ok: None,
                });
            }
        }
        HarnessStreamEvent::ToolEnd {
            call_id,
            name,
            ok,
            summary,
        } => {
            let mut list = tools.lock().unwrap_or_else(|e| e.into_inner());
            let status = if *ok { "completed" } else { "error" }.to_owned();
            if let Some(existing) = list.iter_mut().find(|t| t.call_id == *call_id) {
                if !name.is_empty() {
                    existing.name = name.clone();
                }
                existing.status = status;
                existing.ok = Some(*ok);
                if summary.is_some() {
                    existing.summary = summary.clone();
                }
            } else {
                list.push(SupervisorToolCall {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    status,
                    summary: summary.clone(),
                    ok: Some(*ok),
                });
            }
        }
        HarnessStreamEvent::TextDelta(_) | HarnessStreamEvent::Activity { .. } => {}
    }
}

/// Executes one supervisor/worker turn through the selected BYO harness profile, recording an
/// immutable [`RuntimeStamp`] in SQLite. Convenience wrapper without external cancellation or
/// streaming callbacks.
pub async fn execute_turn(
    pool: &SqlitePool,
    harness_id: &str,
    req: HarnessTurnRequest,
) -> Result<HarnessTurnOutput> {
    let reg = TurnCancellationRegistry::new();
    let cancel = reg.register(
        &req.thread_id,
        req.request_id.as_deref().unwrap_or(&req.turn_id),
    );
    let (_tx, gen_rx) = watch::channel(false);
    let on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync> = Arc::new(|_| {});
    match execute_turn_with_control(pool, harness_id, req, cancel, gen_rx, on_event).await? {
        TurnExecutionOutcome::Completed(output) => Ok(output),
        TurnExecutionOutcome::Cancelled { .. } => {
            Err(HubError::message(crate::supervisor_chat::TURN_STOPPED))
        }
    }
}

/// Whether a turn from an untrusted trigger is certain to be held to read-only access.
async fn untrusted_turn_held(
    profile: &HarnessProfile,
    permission: PermissionMode,
    core_harness: Option<&str>,
) -> Result<bool> {
    let held = |harness: &str| unattended_preset(harness, Unattendee::Guest).is_ok();
    if permission != PermissionMode::Supervised || profile.kind.one_shot().is_some() {
        return Ok(false);
    }
    if !profile.kind.is_core() {
        return Ok(held(profile.kind.as_str()));
    }
    let core = core_agent::installed().ok_or_else(core_stopped)?;
    let settings = core.settings().await?;
    let harness = core_harness.unwrap_or(&settings.core.harness);
    let fallback = settings.fallback.as_ref();
    Ok(held(harness) && fallback.is_none_or(|choice| held(&choice.harness)))
}

/// What goes between `text` and a new block of it, so the two read as paragraphs.
fn paragraph_gap(text: &str) -> &'static str {
    if text.is_empty() || text.ends_with("\n\n") {
        ""
    } else if text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    }
}

/// `prompt` after the turn's context (recalled memories, prior turns), if it has any.
fn prompt_with_context(context: Option<&str>, prompt: &str) -> String {
    match context.filter(|context| !context.trim().is_empty()) {
        Some(context) => format!("{context}\n\n{prompt}"),
        None => prompt.to_owned(),
    }
}

/// Executes one supervisor/worker turn through the selected BYO harness profile with cooperative
/// cancellation (`cancel`, `generation_cancel`) and incremental streaming progress (`on_event`).
pub async fn execute_turn_with_control(
    pool: &SqlitePool,
    harness_id: &str,
    mut req: HarnessTurnRequest,
    cancel: TurnCancelHandle,
    generation_cancel: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
) -> Result<TurnExecutionOutcome> {
    let _harness_read_guard = harness_lock(harness_id).read_owned().await;
    if cancel.is_cancelled() || *generation_cancel.borrow() {
        return Ok(TurnExecutionOutcome::Cancelled {
            partial_reply: String::new(),
            tool_calls: Vec::new(),
            duration_ms: 0,
        });
    }

    let profile = get_harness(pool, harness_id)
        .await?
        .ok_or_else(|| HubError::message(format!("harness not found: {harness_id}")))?;
    if !profile.enabled {
        return Err(HubError::message(format!(
            "harness '{harness_id}' is disabled"
        )));
    }
    let effective_model = req
        .model_override
        .clone()
        .or_else(|| profile.default_model.clone());
    let effective_permission = req.permission_override.unwrap_or(profile.permission_mode);
    if !req.images.is_empty() {
        let host = core_agent::installed().map(|core| core.host());
        host_turn::check_images(host, &profile.kind).await?;
    }
    if req.tainted
        && !untrusted_turn_held(&profile, effective_permission, req.core_harness.as_deref()).await?
    {
        return Err(HubError::PermissionUnenforced(profile.id));
    }
    let byok = profile.byok();
    let stamp = RuntimeStamp {
        stamp_id: format!("stamp-{}", uuid::Uuid::new_v4()),
        thread_id: req.thread_id.clone(),
        turn_id: req.turn_id.clone(),
        harness_id: profile.id.clone(),
        harness_kind: profile.kind.clone(),
        cli_binary: match &profile.kind {
            kind if kind.one_shot().is_some() => profile.command.clone(),
            kind => kind.as_str().to_owned(),
        },
        cli_version: None,
        model: effective_model.clone(),
        host_id: req.host_id.clone(),
        byok: byok.clone(),
        permission_mode: effective_permission,
        workspace_path: req.workspace_path.clone(),
        created_at: now_rfc3339(),
    };
    record_runtime_stamp(pool, &stamp).await?;
    let images = TurnImageDir::write(std::mem::take(&mut req.images)).await?;

    let started = Instant::now();
    #[cfg(any(test, feature = "test-support"))]
    if let Some(latch_outcome) = test_support::maybe_run_hold_latch(
        &profile.id,
        stamp.clone(),
        started,
        cancel.clone(),
        generation_cancel.clone(),
        Arc::clone(&on_event),
    )
    .await
    {
        if let Some(images) = images {
            images.remove().await;
        }
        return latch_outcome;
    }

    if cancel.is_cancelled() || *generation_cancel.borrow() {
        if let Some(images) = images {
            images.remove().await;
        }
        return Ok(TurnExecutionOutcome::Cancelled {
            partial_reply: String::new(),
            tool_calls: Vec::new(),
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }

    let paths = images.as_ref().map_or(&[][..], |dir| &dir.paths);
    let run: Result<CliExecutionOutcome> = match &profile.kind {
        kind if kind.one_shot().is_some() => {
            let goal = crate::usage::current_cause().and_then(|cause| cause.goal_id);
            match crate::spend_guard::hold(pool, &profile.id, goal.as_deref()).await {
                Ok(None) => {
                    let ran = custom::execute(
                        pool,
                        &profile,
                        &req,
                        effective_model.as_deref(),
                        effective_permission,
                        byok.env_var.as_deref(),
                        cancel,
                        generation_cancel,
                        on_event,
                    )
                    .await;
                    if let Err(error) = &ran {
                        let message = error.to_string();
                        let observed = crate::spend_guard::observe_failure(
                            pool,
                            &profile.id,
                            goal.as_deref(),
                            &message,
                        );
                        if let Err(error) = observed.await {
                            tracing::warn!(%error, "a failed run was not read for a spend signal");
                        }
                    }
                    ran
                }
                Ok(Some(why)) => Ok(host_turn::held_reply(&why)),
                Err(error) => Err(error),
            }
        }
        kind if kind.is_core() => {
            core_turn::execute(
                &req,
                effective_model.clone(),
                paths,
                cancel,
                generation_cancel,
                on_event,
            )
            .await
        }
        kind => {
            let core = core_agent::installed().ok_or_else(core_stopped)?;
            let turn = host_turn::HostTurn {
                core: &core,
                host: core.host(),
                cwd: core.cwd(),
                idle: host_turn::ANSWER_IDLE,
                kind,
                req: &req,
                model: effective_model.clone(),
                permission: effective_permission,
                byok_env_var: byok.env_var.as_deref(),
                images: paths,
            };
            host_turn::execute(turn, cancel, generation_cancel, on_event).await
        }
    };
    if let Some(images) = images {
        images.remove().await;
    }
    let duration_ms = started.elapsed().as_millis() as u64;
    match run? {
        CliExecutionOutcome::Completed {
            reply,
            exit_code,
            tool_calls,
        } => Ok(TurnExecutionOutcome::Completed(HarnessTurnOutput {
            reply,
            exit_code,
            duration_ms,
            stamp,
            tool_calls,
        })),
        CliExecutionOutcome::Cancelled {
            partial_reply,
            tool_calls,
        } => Ok(TurnExecutionOutcome::Cancelled {
            partial_reply,
            tool_calls,
            duration_ms,
        }),
    }
}

enum CliExecutionOutcome {
    Completed {
        reply: String,
        exit_code: i32,
        tool_calls: Vec<SupervisorToolCall>,
    },
    Cancelled {
        partial_reply: String,
        tool_calls: Vec<SupervisorToolCall>,
    },
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;
    use tokio::sync::Notify;

    /// Deterministic fake harness controlled by [`Notify`] for zero-sleep streaming, cancel,
    /// drain, and `HarnessInUse` tests.
    pub struct HoldLatch {
        harness_id: String,
        deltas: Mutex<Vec<String>>,
        tool_calls: Mutex<Vec<(String, String)>>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        entered_flag: AtomicBool,
        released_flag: AtomicBool,
        cancelled_flag: AtomicBool,
        /// What a cancelled turn waits for before it ends, when that is held.
        closing: Mutex<Option<Arc<Notify>>>,
    }

    fn latches() -> &'static Mutex<HashMap<String, Arc<HoldLatch>>> {
        static HOLD_LATCHES: OnceLock<Mutex<HashMap<String, Arc<HoldLatch>>>> = OnceLock::new();
        HOLD_LATCHES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    impl HoldLatch {
        pub fn install(harness_id: impl Into<String>, deltas: Vec<String>) -> Arc<Self> {
            let latch = Arc::new(Self {
                harness_id: harness_id.into(),
                deltas: Mutex::new(deltas),
                tool_calls: Mutex::new(Vec::new()),
                entered: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                entered_flag: AtomicBool::new(false),
                released_flag: AtomicBool::new(false),
                cancelled_flag: AtomicBool::new(false),
                closing: Mutex::new(None),
            });
            latches()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(latch.harness_id.clone(), Arc::clone(&latch));
            latch
        }

        pub fn with_tool_call(self: &Arc<Self>, call_id: &str, name: &str) -> &Arc<Self> {
            self.tool_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((call_id.to_owned(), name.to_owned()));
            self
        }

        /// Keeps a cancelled turn from ending until the returned signal, as a slow harness does.
        pub fn hold_close(&self) -> Arc<Notify> {
            let closing = Arc::new(Notify::new());
            *self.closing.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&closing));
            closing
        }

        pub async fn wait_entered(&self) {
            if self.entered_flag.load(Ordering::SeqCst) {
                return;
            }
            let notified = self.entered.notified();
            if self.entered_flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }

        pub fn release(&self) {
            self.released_flag.store(true, Ordering::SeqCst);
            self.release.notify_waiters();
        }

        pub fn was_cancelled(&self) -> bool {
            self.cancelled_flag.load(Ordering::SeqCst)
        }

        pub fn remove(&self) {
            latches()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.harness_id);
        }
    }

    pub(super) async fn maybe_run_hold_latch(
        harness_id: &str,
        stamp: RuntimeStamp,
        started: Instant,
        cancel: TurnCancelHandle,
        mut generation_cancel: watch::Receiver<bool>,
        on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
    ) -> Option<Result<TurnExecutionOutcome>> {
        let latch = latches()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(harness_id)
            .cloned()?;
        let deltas = latch
            .deltas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let scripted_tools = latch
            .tool_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut partial = String::new();
        let mut recorded_tools = Vec::new();
        for (call_id, name) in &scripted_tools {
            let summary = Some(format!("running {name}"));
            on_event(HarnessStreamEvent::ToolStart {
                call_id: call_id.clone(),
                name: name.clone(),
                summary: summary.clone(),
            });
            recorded_tools.push(SupervisorToolCall {
                call_id: call_id.clone(),
                name: name.clone(),
                status: "running".to_owned(),
                summary,
                ok: None,
            });
        }
        for delta in deltas {
            partial.push_str(&delta);
            on_event(HarnessStreamEvent::TextDelta(delta));
        }

        let wait_release = async {
            if latch.released_flag.load(Ordering::SeqCst) {
                return;
            }
            let notified = latch.release.notified();
            if latch.released_flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        };
        tokio::pin!(wait_release);
        latch.entered_flag.store(true, Ordering::SeqCst);
        latch.entered.notify_waiters();

        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                latch.cancelled_flag.store(true, Ordering::SeqCst);
                let closing = latch
                    .closing
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(closing) = closing {
                    closing.notified().await;
                }
                Some(Ok(TurnExecutionOutcome::Cancelled {
                    partial_reply: partial,
                    tool_calls: recorded_tools,
                    duration_ms: started.elapsed().as_millis() as u64,
                }))
            }
            () = wait_generation_cancel(&mut generation_cancel) => {
                latch.cancelled_flag.store(true, Ordering::SeqCst);
                Some(Ok(TurnExecutionOutcome::Cancelled {
                    partial_reply: partial,
                    tool_calls: recorded_tools,
                    duration_ms: started.elapsed().as_millis() as u64,
                }))
            }
            () = &mut wait_release => {
                for tool in &mut recorded_tools {
                    tool.status = "completed".to_owned();
                    tool.ok = Some(true);
                    on_event(HarnessStreamEvent::ToolEnd {
                        call_id: tool.call_id.clone(),
                        name: tool.name.clone(),
                        ok: true,
                        summary: tool.summary.clone(),
                    });
                }
                Some(Ok(TurnExecutionOutcome::Completed(HarnessTurnOutput {
                    reply: partial,
                    exit_code: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    stamp,
                    tool_calls: recorded_tools,
                })))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn an_untrusted_turn_runs_only_where_read_only_access_is_proven() {
        let pool = crate::storage::memory().await.unwrap();
        for (kind, permission, held) in [
            ("claude_code", PermissionMode::Supervised, true),
            ("claude_code", PermissionMode::Auto, false),
            ("codex", PermissionMode::Supervised, false),
            ("opencode", PermissionMode::Supervised, false),
            ("cursor", PermissionMode::Supervised, false),
            ("custom", PermissionMode::Supervised, false),
        ] {
            let profile = upsert_harness(
                &pool,
                HarnessUpsert {
                    id: Some("target".into()),
                    name: "Target".into(),
                    kind: HarnessKind::parse(kind).unwrap(),
                    command: "/bin/sh".into(),
                    args: vec![],
                    default_model: None,
                    byok_provider: None,
                    byok_env_var: None,
                    permission_mode: PermissionMode::Supervised,
                    enabled: true,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                untrusted_turn_held(&profile, permission, None)
                    .await
                    .unwrap(),
                held,
                "{kind} {permission:?}"
            );
        }
    }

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

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_turn_runs_cli_harness_and_records_runtime_stamp() {
        let pool = crate::storage::memory().await.unwrap();
        upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("echo-harness".into()),
                name: "Echo CLI".into(),
                kind: HarnessKind::Custom,
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "printf 'model=%s mode=%s body=' \"$FERRYX_SUPERVISOR_MODEL\" \"$FERRYX_SUPERVISOR_PERMISSION_MODE\"; cat".into(),
                ],
                default_model: Some("claude-opus-4-6".into()),
                byok_provider: Some("anthropic".into()),
                byok_env_var: Some("ANTHROPIC_API_KEY".into()),
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();

        let out = execute_turn(
            &pool,
            "echo-harness",
            HarnessTurnRequest {
                thread_id: "thread-1".into(),
                turn_id: "turn-1".into(),
                request_id: None,
                prompt: "hello supervisor".into(),
                system_context: Some("ctx".into()),
                core_harness: None,
                model_override: None,
                effort_override: None,
                permission_override: Some(PermissionMode::Auto),
                workspace_path: None,
                host_id: "mac-studio".into(),
                timeout: Duration::from_secs(10),
                images: vec![],
                tainted: false,
            },
        )
        .await
        .unwrap();

        assert_eq!(out.exit_code, 0);
        assert_eq!(
            out.reply,
            "model=claude-opus-4-6 mode=auto body=hello supervisor"
        );
        assert_eq!(out.stamp.harness_id, "echo-harness");
        assert_eq!(out.stamp.host_id, "mac-studio");
        assert_eq!(out.stamp.permission_mode, PermissionMode::Auto);

        let stamps = list_runtime_stamps(&pool, Some("thread-1"), 10)
            .await
            .unwrap();
        assert_eq!(stamps.len(), 1);
        assert_eq!(stamps[0].stamp_id, out.stamp.stamp_id);
        assert_eq!(
            get_runtime_stamp(&pool, &out.stamp.stamp_id).await.unwrap(),
            Some(stamps[0].clone())
        );
        assert_eq!(get_runtime_stamp(&pool, "stamp-none").await.unwrap(), None);
    }

    /// The owner's own command is held by the same limits as every harness, and what it reports
    /// it used counts toward them.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_of_the_owner_counts_toward_the_limits_and_is_held_by_them() {
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::usage_limits::set_limit(
            &pool,
            crate::supervisor::usage_limits::Scope::Day,
            Some(30),
        )
        .await
        .unwrap();
        let result =
            r#"{"type":"result","result":"done","usage":{"inputTokens":20,"outputTokens":10}}"#;
        upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("counted".into()),
                name: "Counted".into(),
                kind: HarnessKind::parse("cursor").unwrap(),
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!("printf '%s' '{result}'"),
                    "--output-format=stream-json".into(),
                ],
                default_model: None,
                byok_provider: None,
                byok_env_var: None,
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();
        let turn = |id: &str| HarnessTurnRequest {
            thread_id: "thread".into(),
            turn_id: id.into(),
            request_id: None,
            prompt: "hello".into(),
            system_context: None,
            core_harness: None,
            model_override: None,
            effort_override: None,
            permission_override: None,
            workspace_path: None,
            host_id: "mac-studio".into(),
            timeout: Duration::from_secs(10),
            images: vec![],
            tainted: false,
        };
        let first = execute_turn(&pool, "counted", turn("t1")).await.unwrap();
        assert_eq!(first.reply, "done");
        let held = execute_turn(&pool, "counted", turn("t2")).await.unwrap();
        assert!(held.reply.contains("daily usage limit"), "{}", held.reply);
    }

    /// A timed-out turn kills the harness's whole process tree: `sh -c` backgrounds a grandchild
    /// that `kill_on_drop` alone (it ends only `sh`) would leave running. The script never reads
    /// its stdin, so the prompt write must not hold the turn past its timeout either.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_turn_kills_the_harness_grandchild() {
        let pidfile = std::env::temp_dir().join(format!(
            "ferryx-harness-grandchild-{}",
            uuid::Uuid::new_v4()
        ));
        let profile = HarnessProfile {
            id: "tree".into(),
            name: "Tree".into(),
            kind: HarnessKind::Custom,
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "sleep 300 & echo $! > \"$0\"; wait".into(),
                pidfile.to_string_lossy().into_owned(),
            ],
            default_model: None,
            byok_provider: None,
            byok_env_var: None,
            permission_mode: PermissionMode::Supervised,
            enabled: true,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let req = HarnessTurnRequest {
            thread_id: "thread-tree".into(),
            turn_id: "turn-tree".into(),
            request_id: None,
            // Larger than a pipe buffer: written outside the timeout, it would block forever.
            prompt: "x".repeat(1024 * 1024),
            system_context: None,
            core_harness: None,
            model_override: None,
            effort_override: None,
            permission_override: None,
            workspace_path: None,
            host_id: "mac-studio".into(),
            timeout: Duration::from_secs(3),
            images: vec![],
            tainted: false,
        };
        let reg = TurnCancellationRegistry::new();
        let cancel = reg.register(&req.thread_id, &req.turn_id);
        let (_tx, gen_rx) = watch::channel(false);
        let pool = crate::storage::memory().await.unwrap();
        let turn = custom::execute(
            &pool,
            &profile,
            &req,
            None,
            PermissionMode::Supervised,
            None,
            cancel,
            gen_rx,
            Arc::new(|_| {}),
        );
        let outcome = tokio::time::timeout(Duration::from_secs(30), turn)
            .await
            .expect("the turn ends at its own timeout");
        assert!(outcome.is_err(), "a turn past its timeout fails");

        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .expect("the harness recorded its grandchild")
            .trim()
            .parse()
            .unwrap();
        let _ = std::fs::remove_file(&pidfile);
        let alive = |pid: libc::pid_t| {
            // SAFETY: signal 0 only probes whether the pid exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return false;
            }
            // A killed grandchild stays a zombie until its new parent reaps it.
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => !stat
                    .rsplit(')')
                    .next()
                    .is_some_and(|rest| rest.trim_start().starts_with('Z')),
                Err(_) => true,
            }
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while alive(pid) {
            if Instant::now() > deadline {
                // SAFETY: cleans up the grandchild this test started before failing.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                panic!("the harness grandchild {pid} outlived the timed-out turn");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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
    async fn delete_harness_returns_harness_in_use_while_turn_is_running() {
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

        // 1. In-process RwLock blocks delete_harness while HoldLatch turn is executing.
        let latch = test_support::HoldLatch::install(&hid, vec!["part".into()]);
        let reg = TurnCancellationRegistry::new();
        let cancel = reg.register("thr-del", "req-del");
        let (_tx, gen_rx) = watch::channel(false);
        let turn_task = tokio::spawn({
            let pool = pool.clone();
            let hid = hid.clone();
            async move {
                execute_turn_with_control(
                    &pool,
                    &hid,
                    HarnessTurnRequest {
                        thread_id: "thr-del".into(),
                        turn_id: "turn-del".into(),
                        request_id: Some("req-del".into()),
                        prompt: "hi".into(),
                        system_context: None,
                        core_harness: None,
                        model_override: None,
                        effort_override: None,
                        permission_override: None,
                        workspace_path: None,
                        host_id: "local".into(),
                        timeout: Duration::from_secs(10),
                        images: vec![],
                        tainted: false,
                    },
                    cancel,
                    gen_rx,
                    Arc::new(|_| {}),
                )
                .await
            }
        });
        latch.wait_entered().await;

        let err = delete_harness(&pool, &hid).await.unwrap_err();
        assert_eq!(err.code(), Some("HARNESS_IN_USE"));

        latch.release();
        let _ = turn_task.await.unwrap().unwrap();
        latch.remove();

        // 2. DB running turn row with matching harness_id also blocks delete_harness.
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
