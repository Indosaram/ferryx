//! Pluggable BYOK + BYO harness/agent registry and per-run [`RuntimeStamp`] log.
//!
//! Security invariant (matching GOAT 2): provider credentials stay on the executing machine.
//! Profiles store only an optional local environment variable name (`byok_env_var`), never raw
//! API keys or tokens; HTTP views expose only `{ provider, envVar, configured: bool }`.

pub mod api;
mod catalog;
mod discovery;

pub use catalog::{find_model, models_for, HarnessModel};
pub use discovery::discover_local_harnesses;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;

use crate::error::{HubError, Result};
#[cfg(feature = "hub-slack")]
use crate::lanes::kibitzer::ModelTurn;
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::memory_import::looks_like_secret;
use crate::supervisor_chat::cancel::{TurnCancelHandle, TurnCancellationRegistry};
use crate::supervisor_chat::ops::{ActivityState, SupervisorToolCall};

/// Default timeout for a single BYO CLI harness turn.
pub const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(120);

/// Supported supervisor/worker harness kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Mhc,
    ClaudeCode,
    Codex,
    OpenCode,
    Cursor,
    Acp,
    Custom,
}

impl HarnessKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mhc => "mhc",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Cursor => "cursor",
            Self::Acp => "acp",
            Self::Custom => "custom",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mhc" => Ok(Self::Mhc),
            "claude_code" | "claude-code" | "claude" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "opencode" | "open_code" => Ok(Self::OpenCode),
            "cursor" => Ok(Self::Cursor),
            "acp" => Ok(Self::Acp),
            "custom" => Ok(Self::Custom),
            other => Err(HubError::message(format!(
                "unsupported harness kind: {other}"
            ))),
        }
    }

    pub fn default_byok_env_var(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some("ANTHROPIC_API_KEY"),
            Self::Codex => Some("OPENAI_API_KEY"),
            Self::Cursor => Some("CURSOR_API_KEY"),
            Self::Mhc | Self::OpenCode | Self::Acp | Self::Custom => None,
        }
    }
}

/// Execution permission mode recorded on every [`RuntimeStamp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Supervised,
    Auto,
    Plan,
    FullAccess,
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supervised => "supervised",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::FullAccess => "full_access",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "supervised" => Ok(Self::Supervised),
            "auto" => Ok(Self::Auto),
            "plan" => Ok(Self::Plan),
            "full_access" | "full-access" => Ok(Self::FullAccess),
            other => Err(HubError::message(format!(
                "unsupported permission mode: {other}"
            ))),
        }
    }
}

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
    pub kind: HarnessKind,
    pub command: String,
    pub args: Vec<String>,
    pub default_model: Option<String>,
    /// The models this harness's kind can run ([`models_for`]); empty when the kind lists none,
    /// and the picker then offers `default_model` alone.
    pub models: Vec<HarnessModel>,
    pub byok: ByokStatus,
    pub permission_mode: PermissionMode,
    pub enabled: bool,
    pub available: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl HarnessProfile {
    pub fn to_view(&self) -> HarnessView {
        let env_var = self
            .byok_env_var
            .clone()
            .or_else(|| self.kind.default_byok_env_var().map(str::to_owned));
        let configured = env_var.as_deref().is_some_and(env_var_configured);
        HarnessView {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            command: self.command.clone(),
            args: self.args.clone(),
            default_model: self.default_model.clone(),
            models: models_for(self.kind),
            byok: ByokStatus {
                provider: self.byok_provider.clone(),
                env_var,
                configured,
            },
            permission_mode: self.permission_mode,
            enabled: self.enabled,
            available: command_exists(&self.command),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

/// Input payload to register or update a BYO harness profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessUpsert {
    pub id: Option<String>,
    pub name: String,
    pub kind: HarnessKind,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub default_model: Option<String>,
    pub byok_provider: Option<String>,
    pub byok_env_var: Option<String>,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// One harness CLI this machine could run, found on `PATH` without executing anything.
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

/// Refuses a turn its model cannot take: images on a model that does not accept them, or an
/// effort the model's catalog entry does not list. A model the kind does not list takes no
/// images and passes its effort only to an `{effort}` arg template.
fn check_turn_options(
    kind: HarnessKind,
    model: Option<&str>,
    effort: Option<&str>,
    image_count: usize,
) -> Result<()> {
    let entry = model.and_then(|m| find_model(kind, m));
    if image_count > 0 && !entry.as_ref().is_some_and(|e| e.images) {
        return Err(HubError::message(format!(
            "model '{}' on a {} harness does not accept images",
            model.unwrap_or("default"),
            kind.as_str()
        )));
    }
    if let (Some(effort), Some(entry)) = (effort, entry.as_ref()) {
        if !entry.efforts.iter().any(|e| e == effort) {
            let message = if entry.efforts.is_empty() {
                format!("model '{}' takes no reasoning effort", entry.id)
            } else {
                let known = entry.efforts.join("/");
                format!("model '{}' takes effort {known}, not '{effort}'", entry.id)
            };
            return Err(HubError::message(message));
        }
    }
    Ok(())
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
    let command = input.command.trim();
    if command.is_empty() {
        return Err(HubError::message("harness command must not be empty"));
    }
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

/// Returns whether a turn for `profile` with the given overrides will delegate to the retained
/// `MhcSupervisor` engine (rather than a stateless CLI subprocess or `RpcModel` fallback).
pub(crate) fn will_use_retained_mhc(
    profile: &HarnessProfile,
    model_override: Option<&str>,
    workspace_path: Option<&str>,
    effective_permission: PermissionMode,
    has_images: bool,
) -> bool {
    profile.kind == HarnessKind::Mhc
        && mhc_delegation_fallback_reason(
            profile,
            model_override.is_some(),
            workspace_path.is_some(),
            effective_permission,
            has_images,
            crate::meta::mhc_supervisor::installed().is_some(),
        )
        .is_none()
}

fn mhc_delegation_fallback_reason(
    profile: &HarnessProfile,
    has_model_override: bool,
    has_workspace_path: bool,
    effective_permission: PermissionMode,
    has_images: bool,
    has_installed_mhc: bool,
) -> Option<&'static str> {
    if crate::hub_env::var("FERRYX_HUB_MHC_RETAINED_HARNESS")
        .ok()
        .as_deref()
        == Some("0")
    {
        return Some("disabled_by_env");
    }
    if !has_installed_mhc {
        return Some("mhc_not_installed");
    }
    if has_model_override {
        return Some("model_override");
    }
    // The retained engine takes no per-turn model, so it would answer with its own.
    if profile.default_model.is_some() {
        return Some("default_model");
    }
    if profile.byok_env_var.is_some() {
        return Some("byok_env_var");
    }
    if has_workspace_path {
        return Some("workspace_path");
    }
    if effective_permission != PermissionMode::Supervised {
        return Some("non_supervised_permission");
    }
    if has_images {
        return Some("images_attached");
    }
    None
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

/// Executes one supervisor/worker turn through the selected BYO harness profile with cooperative
/// cancellation (`cancel`, `generation_cancel`) and incremental streaming progress (`on_event`).
pub async fn execute_turn_with_control(
    pool: &SqlitePool,
    harness_id: &str,
    mut req: HarnessTurnRequest,
    cancel: TurnCancelHandle,
    mut generation_cancel: watch::Receiver<bool>,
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
    // `to_view` looks the command up on PATH: filesystem work, off the async workers.
    let (profile, view) = crate::running_bot::spawn_blocking(move || {
        let view = profile.to_view();
        (profile, view)
    })
    .await
    .map_err(|error| HubError::message(format!("harness view: {error}")))?;
    let effective_model = req
        .model_override
        .clone()
        .or_else(|| profile.default_model.clone());
    let effective_permission = req.permission_override.unwrap_or(profile.permission_mode);
    let had_images = !req.images.is_empty();
    check_turn_options(
        profile.kind,
        effective_model.as_deref(),
        req.effort_override.as_deref(),
        req.images.len(),
    )?;
    let installed_mhc = crate::meta::mhc_supervisor::installed();
    let mhc_fallback_reason = mhc_delegation_fallback_reason(
        &profile,
        req.model_override.is_some(),
        req.workspace_path.is_some(),
        effective_permission,
        had_images,
        installed_mhc.is_some(),
    );
    if req.tainted {
        let enforced = effective_permission == PermissionMode::Supervised
            && match profile.kind {
                // The retained engine is told the turn is not the owner's; a one-shot mhc is not.
                HarnessKind::Mhc => mhc_fallback_reason.is_none(),
                kind => catalog::enforces_supervised(kind, &profile.args),
            };
        if !enforced {
            return Err(HubError::PermissionUnenforced(profile.id));
        }
    }
    let stamp = RuntimeStamp {
        stamp_id: format!("stamp-{}", uuid::Uuid::new_v4()),
        thread_id: req.thread_id.clone(),
        turn_id: req.turn_id.clone(),
        harness_id: profile.id.clone(),
        harness_kind: profile.kind,
        cli_binary: profile.command.clone(),
        cli_version: None,
        model: effective_model.clone(),
        host_id: req.host_id.clone(),
        byok: view.byok.clone(),
        permission_mode: effective_permission,
        workspace_path: req.workspace_path.clone(),
        created_at: now_rfc3339(),
    };
    record_runtime_stamp(pool, &stamp).await?;
    let images = TurnImageDir::write(std::mem::take(&mut req.images)).await?;

    let started = Instant::now();
    #[cfg(test)]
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

    let run: Result<CliExecutionOutcome> = match profile.kind {
        HarnessKind::Mhc => {
            let combined_prompt = prompt_with_context(req.system_context.as_deref(), &req.prompt);
            if let (None, Some(mhc)) = (mhc_fallback_reason, installed_mhc) {
                let channel_key = format!("chat:{}", req.thread_id);
                let scope = crate::meta::mhc_profile::ConversationScope {
                    project_id: None,
                    channel_key: channel_key.clone(),
                };
                let guard = crate::supervisor::app_work::AppTurnGuard::begin_on(
                    &mhc.turns(),
                    crate::supervisor::app_work::OwnerChannel {
                        channel_key: std::borrow::Cow::Owned(channel_key),
                        adapter: crate::supervisor::ChannelProvider::Desktop,
                        owner_authored: !req.tainted,
                    },
                    req.request_id.as_deref().unwrap_or(&req.turn_id),
                    &req.prompt,
                );
                let recorded_tools: Arc<Mutex<Vec<SupervisorToolCall>>> =
                    Arc::new(Mutex::new(Vec::new()));
                let mhc_on_event: Arc<
                    dyn Fn(crate::meta::mhc_supervisor::MhcStreamEvent) + Send + Sync,
                > = {
                    let on_event = Arc::clone(&on_event);
                    let recorded_tools = Arc::clone(&recorded_tools);
                    Arc::new(move |ev| {
                        let mapped = match ev {
                            crate::meta::mhc_supervisor::MhcStreamEvent::TextDelta(delta) => {
                                HarnessStreamEvent::TextDelta(delta)
                            }
                            crate::meta::mhc_supervisor::MhcStreamEvent::ToolStart {
                                call_id,
                                name,
                                summary,
                            } => HarnessStreamEvent::ToolStart {
                                call_id,
                                name,
                                summary,
                            },
                            crate::meta::mhc_supervisor::MhcStreamEvent::ToolEnd {
                                call_id,
                                name,
                                ok,
                                summary,
                            } => HarnessStreamEvent::ToolEnd {
                                call_id,
                                name,
                                ok,
                                summary,
                            },
                        };
                        record_tool_call_event(&recorded_tools, &mapped);
                        on_event(mapped);
                    })
                };
                let mhc_result = mhc
                    .converse_stream(
                        &scope,
                        Some(guard.token()),
                        &combined_prompt,
                        true,
                        mhc_on_event,
                        cancel,
                        generation_cancel,
                    )
                    .await;
                drop(guard);
                let tool_calls = recorded_tools
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                match mhc_result {
                    Ok(crate::meta::mhc_supervisor::MhcStreamOutcome::Completed(reply)) => {
                        Ok(CliExecutionOutcome::Completed {
                            reply,
                            exit_code: 0,
                            tool_calls,
                        })
                    }
                    Ok(crate::meta::mhc_supervisor::MhcStreamOutcome::Cancelled {
                        partial_reply,
                    }) => Ok(CliExecutionOutcome::Cancelled {
                        partial_reply,
                        tool_calls,
                    }),
                    Err(fault) => Err(HubError::from(fault)),
                }
            } else {
                let reason = mhc_fallback_reason.unwrap_or("mhc_not_installed");
                tracing::info!(
                    harness_id = %profile.id,
                    thread_id = %req.thread_id,
                    delegation_fallback_reason = reason,
                    "mhc harness bypassing retained supervisor delegation"
                );
                #[cfg(feature = "hub-slack")]
                {
                    let model_client = crate::meta::backend::RpcModel::new(&profile.command);
                    let call = model_client.complete_with(
                        &combined_prompt,
                        effective_model.as_deref(),
                        &[],
                    );
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => Ok(CliExecutionOutcome::Cancelled {
                            partial_reply: String::new(),
                            tool_calls: Vec::new(),
                        }),
                        () = wait_generation_cancel(&mut generation_cancel) => Ok(CliExecutionOutcome::Cancelled {
                            partial_reply: String::new(),
                            tool_calls: Vec::new(),
                        }),
                        () = tokio::time::sleep(req.timeout) => Err(HubError::message(format!(
                            "harness '{}' timed out after {}s",
                            profile.id,
                            req.timeout.as_secs()
                        ))),
                        res = call => res.map(|reply| {
                            if !reply.is_empty() {
                                on_event(HarnessStreamEvent::TextDelta(reply.clone()));
                            }
                            CliExecutionOutcome::Completed {
                                reply,
                                exit_code: 0,
                                tool_calls: Vec::new(),
                            }
                        }),
                    }
                }
                #[cfg(not(feature = "hub-slack"))]
                {
                    let _ = (&combined_prompt, &cancel, &mut generation_cancel, &on_event);
                    Err(HubError::message(format!(
                        "CAPABILITY_UNAVAILABLE: retained mhc supervisor unavailable ({reason}) and RpcModel requires hub-slack"
                    )))
                }
            }
        }
        _ => {
            execute_cli_subprocess(
                &profile,
                &req,
                effective_model.as_deref(),
                effective_permission,
                view.byok.env_var.as_deref(),
                images.as_ref(),
                cancel,
                generation_cancel,
                on_event,
            )
            .await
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

/// Transforms rendered CLI arguments to request incremental JSON streaming where supported.
///
/// - `ClaudeCode`: normalizes `--output-format text` / `--output-format=text` (or injects when
///   omitted) to `["--output-format", "stream-json"]` and appends `--verbose` if absent.
/// - `Cursor`: normalizes `--output-format text` / `--output-format=text` (or injects when
///   omitted) to `["--output-format", "stream-json"]` WITHOUT injecting Claude-only `--verbose`.
/// - `Codex`: inserts `"--json"` immediately after `"exec"` and BEFORE `"-"` when `"exec"` is
///   present and `--json` is absent.
/// - Other kinds: unchanged (incremental UTF-8 stdout streaming).
pub(crate) fn apply_streaming_args(kind: HarnessKind, args: Vec<String>) -> Vec<String> {
    match kind {
        HarnessKind::ClaudeCode => {
            let mut out = Vec::with_capacity(args.len() + 3);
            let mut has_output_format = false;
            let mut is_stream_json = false;
            let mut iter = args.into_iter().peekable();
            while let Some(arg) = iter.next() {
                if arg == "--output-format" {
                    has_output_format = true;
                    out.push(arg);
                    if let Some(val) = iter.next() {
                        if val == "text" {
                            out.push("stream-json".to_owned());
                            is_stream_json = true;
                        } else {
                            is_stream_json = val == "stream-json";
                            out.push(val);
                        }
                    }
                } else if arg == "--output-format=text" {
                    has_output_format = true;
                    is_stream_json = true;
                    out.push("--output-format".to_owned());
                    out.push("stream-json".to_owned());
                } else if let Some(val) = arg.strip_prefix("--output-format=") {
                    has_output_format = true;
                    is_stream_json = val == "stream-json";
                    out.push(arg);
                } else {
                    out.push(arg);
                }
            }
            if !has_output_format {
                out.push("--output-format".to_owned());
                out.push("stream-json".to_owned());
                is_stream_json = true;
            }
            if is_stream_json && !out.iter().any(|a| a == "--verbose") {
                out.push("--verbose".to_owned());
            }
            out
        }
        HarnessKind::Cursor => {
            let mut out = Vec::with_capacity(args.len() + 2);
            let mut has_output_format = false;
            let mut iter = args.into_iter().peekable();
            while let Some(arg) = iter.next() {
                if arg == "--output-format" {
                    has_output_format = true;
                    out.push(arg);
                    if let Some(val) = iter.next() {
                        if val == "text" {
                            out.push("stream-json".to_owned());
                        } else {
                            out.push(val);
                        }
                    }
                } else if arg == "--output-format=text" {
                    has_output_format = true;
                    out.push("--output-format".to_owned());
                    out.push("stream-json".to_owned());
                } else if arg.starts_with("--output-format=") {
                    has_output_format = true;
                    out.push(arg);
                } else {
                    out.push(arg);
                }
            }
            if !has_output_format {
                let insert_at = out
                    .iter()
                    .position(|a| a == "-p" || a == "--print")
                    .map_or(0, |pos| pos + 1);
                out.insert(insert_at, "--output-format".to_owned());
                out.insert(insert_at + 1, "stream-json".to_owned());
            }
            out
        }
        HarnessKind::Codex => {
            if args
                .iter()
                .any(|a| a == "--json" || a == "--experimental-json")
            {
                return args;
            }
            let Some(exec_pos) = args.iter().position(|a| a == "exec") else {
                return args;
            };
            let mut out = args;
            out.insert(exec_pos + 1, "--json".to_owned());
            out
        }
        HarnessKind::Mhc | HarnessKind::OpenCode | HarnessKind::Acp | HarnessKind::Custom => args,
    }
}

/// Incremental stdout parser for streaming CLI harnesses.
struct CliStreamParser {
    kind: HarnessKind,
    stream_enabled: bool,
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
    utf8_carry: Vec<u8>,
    line_buf: String,
    reply: String,
    saw_incremental_deltas: bool,
    /// The text so far ended a block: the next text starts a new paragraph.
    block_ended: bool,
    tool_calls: Vec<SupervisorToolCall>,
}

impl CliStreamParser {
    fn new(
        kind: HarnessKind,
        stream_enabled: bool,
        on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
    ) -> Self {
        Self {
            kind,
            stream_enabled,
            on_event,
            utf8_carry: Vec::new(),
            line_buf: String::new(),
            reply: String::new(),
            saw_incremental_deltas: false,
            block_ended: false,
            tool_calls: Vec::new(),
        }
    }

    fn uses_ndjson(&self) -> bool {
        self.stream_enabled
            && matches!(
                self.kind,
                HarnessKind::ClaudeCode | HarnessKind::Cursor | HarnessKind::Codex
            )
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        self.utf8_carry.extend_from_slice(bytes);
        let text = self.drain_valid_utf8(false);
        if text.is_empty() {
            return;
        }
        if self.uses_ndjson() {
            self.line_buf.push_str(&text);
            while let Some(nl) = self.line_buf.find('\n') {
                let line = self.line_buf[..nl].to_owned();
                self.line_buf.drain(..=nl);
                self.process_ndjson_line(&line, true);
            }
        } else {
            self.reply.push_str(&text);
            if self.stream_enabled {
                (self.on_event)(HarnessStreamEvent::TextDelta(text));
            }
        }
    }

    fn finish(&mut self) {
        let trailing = self.drain_valid_utf8(true);
        if !trailing.is_empty() {
            if self.uses_ndjson() {
                self.line_buf.push_str(&trailing);
            } else {
                self.reply.push_str(&trailing);
                if self.stream_enabled {
                    (self.on_event)(HarnessStreamEvent::TextDelta(trailing));
                }
            }
        }
        if self.uses_ndjson() && !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            self.process_ndjson_line(&line, false);
        }
    }

    fn drain_valid_utf8(&mut self, flush_incomplete: bool) -> String {
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.utf8_carry) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.utf8_carry.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) = std::str::from_utf8(&self.utf8_carry[..valid_up_to]) {
                            out.push_str(valid);
                        }
                        self.utf8_carry.drain(..valid_up_to);
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            self.utf8_carry.drain(..invalid_len);
                        }
                        None => {
                            if flush_incomplete && !self.utf8_carry.is_empty() {
                                out.push('\u{FFFD}');
                                self.utf8_carry.clear();
                            }
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    fn emit_delta(&mut self, text: &str, incremental: bool) {
        if text.is_empty() {
            return;
        }
        if incremental {
            self.saw_incremental_deltas = true;
        }
        let separator = if !std::mem::take(&mut self.block_ended)
            || self.reply.is_empty()
            || self.reply.ends_with("\n\n")
        {
            ""
        } else if self.reply.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        let delta = format!("{separator}{text}");
        self.reply.push_str(&delta);
        (self.on_event)(HarnessStreamEvent::TextDelta(delta));
    }

    fn record_tool_start(&mut self, call_id: String, name: String, summary: Option<String>) {
        if self.tool_calls.iter().any(|t| t.call_id == call_id) {
            return;
        }
        self.block_ended = true;
        self.tool_calls.push(SupervisorToolCall {
            call_id: call_id.clone(),
            name: name.clone(),
            status: "running".to_owned(),
            summary: summary.clone(),
            ok: None,
        });
        (self.on_event)(HarnessStreamEvent::ToolStart {
            call_id,
            name,
            summary,
        });
    }

    fn record_tool_end(
        &mut self,
        call_id: String,
        name: Option<String>,
        ok: bool,
        summary: Option<String>,
    ) {
        let resolved_name =
            if let Some(existing) = self.tool_calls.iter_mut().find(|t| t.call_id == call_id) {
                if let Some(n) = name.filter(|s| !s.is_empty()) {
                    existing.name = n;
                }
                existing.status = if ok { "completed" } else { "error" }.to_owned();
                existing.ok = Some(ok);
                if summary.is_some() {
                    existing.summary = summary.clone();
                }
                existing.name.clone()
            } else {
                let resolved = name.unwrap_or_else(|| "tool".to_owned());
                self.tool_calls.push(SupervisorToolCall {
                    call_id: call_id.clone(),
                    name: resolved.clone(),
                    status: if ok { "completed" } else { "error" }.to_owned(),
                    summary: summary.clone(),
                    ok: Some(ok),
                });
                resolved
            };
        (self.on_event)(HarnessStreamEvent::ToolEnd {
            call_id,
            name: resolved_name,
            ok,
            summary,
        });
    }

    fn process_ndjson_line(&mut self, raw_line: &str, had_newline: bool) {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            // Non-JSON plain text fallback (e.g. shell-script test harnesses or plain text CLI output).
            let mut text = raw_line.to_owned();
            if had_newline {
                text.push('\n');
            }
            self.emit_delta(&text, true);
            return;
        };
        let Some(obj) = value.as_object() else {
            let mut text = raw_line.to_owned();
            if had_newline {
                text.push('\n');
            }
            self.emit_delta(&text, true);
            return;
        };

        match self.kind {
            HarnessKind::ClaudeCode | HarnessKind::Cursor => self.parse_claude_cursor_json(obj),
            HarnessKind::Codex => self.parse_codex_json(obj),
            _ => {}
        }
    }

    fn parse_claude_cursor_json(&mut self, obj: &serde_json::Map<String, serde_json::Value>) {
        let event_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match event_type {
            "stream_event" => {
                if let Some(inner) = obj.get("event").and_then(|v| v.as_object()) {
                    self.parse_claude_cursor_json(inner);
                }
            }
            "content_block_delta" => {
                if let Some(delta) = obj.get("delta") {
                    if delta.get("type").and_then(|v| v.as_str()) == Some("text_delta") {
                        if let Some(text) = delta.get("text").and_then(|v| v.as_str()) {
                            self.emit_delta(text, true);
                        }
                    }
                }
            }
            "content_block_start" => {
                if let Some(block) = obj.get("content_block") {
                    self.block_ended = true;
                    if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                        let call_id = block
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool-call")
                            .to_owned();
                        let name = block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool")
                            .to_owned();
                        self.record_tool_start(call_id, name, None);
                    }
                }
            }
            "assistant" => {
                if let Some(parts) = obj
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array())
                {
                    for part in parts {
                        match part.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                if !self.saw_incremental_deltas {
                                    if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                                        self.emit_delta(text, false);
                                        // Cursor can be asked to send a message in fragments.
                                        if self.kind == HarnessKind::ClaudeCode {
                                            self.block_ended = true;
                                        }
                                    }
                                }
                            }
                            Some("tool_use") => {
                                let call_id = part
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("tool-call")
                                    .to_owned();
                                let name = part
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("tool")
                                    .to_owned();
                                let summary = summarize_tool_input(part.get("input"));
                                self.record_tool_start(call_id, name, summary);
                            }
                            _ => {}
                        }
                    }
                }
            }
            "user" => {
                if let Some(parts) = obj
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array())
                {
                    for part in parts {
                        if part.get("type").and_then(|v| v.as_str()) == Some("tool_result") {
                            let call_id = part
                                .get("tool_use_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool-call")
                                .to_owned();
                            let ok = !part
                                .get("is_error")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            self.record_tool_end(call_id, None, ok, None);
                        }
                    }
                }
            }
            "tool_call" => {
                let call_id = obj
                    .get("call_id")
                    .or_else(|| obj.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool-call")
                    .to_owned();
                let name = obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_owned();
                match obj.get("subtype").and_then(|v| v.as_str()) {
                    Some("started") => self.record_tool_start(call_id, name, None),
                    Some("completed") => {
                        let ok = !obj
                            .get("is_error")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        self.record_tool_end(call_id, Some(name), ok, None);
                    }
                    _ => {}
                }
            }
            "text" => {
                if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
                    self.emit_delta(text, true);
                }
            }
            "result" => {
                if self.reply.is_empty() {
                    if let Some(text) = obj.get("result").and_then(|v| v.as_str()) {
                        self.emit_delta(text, false);
                    }
                }
            }
            _ => {}
        }
    }

    fn parse_codex_json(&mut self, obj: &serde_json::Map<String, serde_json::Value>) {
        let event_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match event_type {
            "item.started" => {
                if let Some(item) = obj.get("item") {
                    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if matches!(
                        item_type,
                        "command_execution" | "mcp_tool_call" | "tool_call" | "function_call"
                    ) {
                        let call_id = item
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("codex-tool")
                            .to_owned();
                        let name = item
                            .get("tool")
                            .or_else(|| item.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or(item_type)
                            .to_owned();
                        let summary = item
                            .get("command")
                            .and_then(|v| v.as_str())
                            .map(|s| s.chars().take(160).collect());
                        self.record_tool_start(call_id, name, summary);
                    }
                }
            }
            "item.updated" | "item.delta" | "response.output_text.delta" => {
                if let Some(delta) = obj
                    .get("delta")
                    .or_else(|| obj.get("text"))
                    .and_then(|v| v.as_str())
                {
                    self.emit_delta(delta, true);
                }
            }
            "item.completed" => {
                if let Some(item) = obj.get("item") {
                    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match item_type {
                        "agent_message" | "message" => {
                            if !self.saw_incremental_deltas {
                                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                                    self.emit_delta(text, false);
                                }
                            }
                            self.block_ended = true;
                        }
                        "command_execution" | "mcp_tool_call" | "tool_call" | "function_call" => {
                            let call_id = item
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("codex-tool")
                                .to_owned();
                            let name = item
                                .get("tool")
                                .or_else(|| item.get("name"))
                                .and_then(|v| v.as_str())
                                .map(str::to_owned);
                            let exit_ok = item
                                .get("exit_code")
                                .and_then(|v| v.as_i64())
                                .is_none_or(|code| code == 0);
                            let status_ok = item
                                .get("status")
                                .and_then(|v| v.as_str())
                                .is_none_or(|s| s != "failed" && s != "error");
                            self.record_tool_end(call_id, name, exit_ok && status_ok, None);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn into_output(self) -> (String, Vec<SupervisorToolCall>) {
        (self.reply.trim().to_owned(), self.tool_calls)
    }
}

fn summarize_tool_input(input: Option<&serde_json::Value>) -> Option<String> {
    let map = input?.as_object()?;
    for key in ["command", "file_path", "path", "pattern", "query", "url"] {
        if let Some(val) = map.get(key).and_then(|v| v.as_str()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(160).collect());
            }
        }
    }
    None
}

/// `prompt` after the turn's context (recalled memories, prior turns), if it has any.
fn prompt_with_context(context: Option<&str>, prompt: &str) -> String {
    match context.filter(|context| !context.trim().is_empty()) {
        Some(context) => format!("{context}\n\n{prompt}"),
        None => prompt.to_owned(),
    }
}

/// Whether `prompt` is a CLI command such as `/review main`, which a CLI runs only when nothing
/// comes before it. A path (`/tmp/a.log is empty`) is not one.
fn is_slash_command(prompt: &str) -> bool {
    prompt
        .strip_prefix('/')
        .and_then(|rest| rest.split_whitespace().next())
        .is_some_and(|name| {
            name.starts_with(|first: char| first.is_ascii_alphabetic()) && !name.contains('/')
        })
}

/// The most bytes of context and prompt passed as one argument: below Windows' 32,767-character
/// command line and Linux's 128 KiB per argument, with room for the other arguments.
const ARG_PROMPT_MAX_BYTES: usize = if cfg!(windows) { 16 * 1024 } else { 96 * 1024 };

#[allow(clippy::too_many_arguments)]
async fn execute_cli_subprocess(
    profile: &HarnessProfile,
    req: &HarnessTurnRequest,
    model: Option<&str>,
    permission: PermissionMode,
    byok_env_var: Option<&str>,
    images: Option<&TurnImageDir>,
    cancel: TurnCancelHandle,
    mut generation_cancel: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
) -> Result<CliExecutionOutcome> {
    // A bare name is spawned as the file discovery found (`claude.cmd` on Windows): `Command`
    // alone looks only for `.exe`, so an npm shim shown as installed would fail to start.
    // The PATH/PATHEXT search and the workspace check touch the filesystem: off the async workers.
    let command = profile.command.clone();
    let workspace = req.workspace_path.clone();
    let (program, workspace_dir) = crate::running_bot::spawn_blocking(move || {
        let workspace_dir = workspace.filter(|ws| Path::new(ws).is_dir());
        (discovery::spawn_program(&command), workspace_dir)
    })
    .await
    .map_err(|error| HubError::message(format!("resolve harness program: {error}")))?;
    let effort = req.effort_override.as_deref();
    let image_paths = images.map_or(&[][..], |dir| dir.paths.as_slice());
    let batch_script = discovery::is_batch_script(&program);
    check_image_args(profile.kind, image_paths, batch_script)?;
    // A built-in CLI starts a new session each turn and reads only its prompt; a custom or ACP
    // harness reads the context from the environment instead.
    let context_in_env = matches!(profile.kind, HarnessKind::Custom | HarnessKind::Acp);
    let context = req.system_context.as_deref();
    let prompt = if context_in_env || is_slash_command(&req.prompt) {
        req.prompt.clone()
    } else if !batch_script && profile.args.iter().any(|arg| arg.contains("{prompt}")) {
        let room = ARG_PROMPT_MAX_BYTES.saturating_sub(req.prompt.len());
        let bounded = context.map(|c| crate::supervisor_chat::bounded_turn_context(c, room));
        prompt_with_context(bounded.as_deref(), &req.prompt)
    } else {
        prompt_with_context(context, &req.prompt)
    };
    let prompt = catalog::prompt_with_images(profile.kind, &prompt, image_paths);
    let (resolved_args, prompt_on_stdin) = render_args(
        &profile.args,
        &prompt,
        model,
        effort,
        req.workspace_path.as_deref(),
        batch_script,
    );
    let stream_turns = crate::hub_env::var("FERRYX_HUB_STREAM_TURNS")
        .ok()
        .as_deref()
        != Some("0");
    let mut resolved_args = if stream_turns {
        apply_streaming_args(profile.kind, resolved_args)
    } else {
        resolved_args
    };
    resolved_args.extend(catalog::kind_args(
        profile.kind,
        &profile.args,
        &catalog::KindTurn {
            model,
            // A built-in flag carries only an effort the model's catalog entry lists.
            effort: effort.filter(|e| {
                model
                    .and_then(|m| find_model(profile.kind, m))
                    .is_some_and(|entry| entry.efforts.iter().any(|known| known == *e))
            }),
            permission,
            images: image_paths,
            image_dir: images.map(|dir| dir.dir.as_path()),
        },
    ));

    let mut cmd = Command::new(&program);
    crate::child_env::bot_env(cmd.as_std_mut());
    // A turn abandoned by its task (timeout, generation end) never leaves the CLI running: the
    // `ProcessTree` guard below kills its whole tree, `kill_on_drop` the direct child.
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.args(&resolved_args)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("FERRYX_SUPERVISOR_THREAD_ID", &req.thread_id)
        .env("FERRYX_SUPERVISOR_TURN_ID", &req.turn_id)
        .env("FERRYX_SUPERVISOR_PERMISSION_MODE", permission.as_str());
    if let Some(m) = model {
        cmd.env("FERRYX_SUPERVISOR_MODEL", m);
    }
    if let Some(e) = effort {
        cmd.env("FERRYX_SUPERVISOR_EFFORT", e);
    }
    if let Some(ctx) = context.filter(|_| context_in_env) {
        cmd.env("FERRYX_SUPERVISOR_SYSTEM_CONTEXT", ctx);
    }
    if let Some(ws) = workspace_dir {
        cmd.current_dir(ws);
    }
    // Local-only BYOK pass-through: reads on the executing host and never persists/echoes. A key
    // the bot does not have is not inherited from the daemon either.
    if let Some(env_name) = byok_env_var {
        match byok_secret(env_name) {
            Some(secret) => cmd.env(env_name, secret),
            None => cmd.env_remove(env_name),
        };
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| HubError::message(format!("spawn harness '{}': {e}", profile.command)))?;

    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Declared after `child`, so it drops first: on a timeout or a dropped caller the tree is
    // killed while its root is still alive.
    let mut tree = crate::child_env::ProcessTree::arm(&child);

    let feed_task = prompt_on_stdin.then(|| {
        let prompt_bytes = prompt.into_bytes();
        crate::running_bot::spawn(async move {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&prompt_bytes).await;
                let _ = stdin.shutdown().await;
            }
        })
    });
    let stderr_task =
        crate::running_bot::spawn(async move { read_pipe(stderr).await.unwrap_or_default() });

    let deadline = tokio::time::Instant::now() + req.timeout;
    let mut parser = CliStreamParser::new(profile.kind, stream_turns, on_event);
    let mut buf = [0_u8; 4096];
    let mut cancelled = false;
    let mut timed_out = false;

    if let Some(ref mut out) = stdout {
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                () = wait_generation_cancel(&mut generation_cancel) => {
                    cancelled = true;
                    break;
                }
                () = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    break;
                }
                read_res = out.read(&mut buf) => {
                    match read_res {
                        Ok(0) => break,
                        Ok(n) => parser.push_bytes(&buf[..n]),
                        Err(e) => {
                            if let Some(task) = feed_task {
                                task.abort();
                            }
                            stderr_task.abort();
                            tree.terminate_gracefully(&mut child, Duration::from_secs(3)).await;
                            return Err(HubError::message(format!(
                                "read harness '{}' stdout: {e}",
                                profile.id
                            )));
                        }
                    }
                }
            }
        }
    }
    parser.finish();

    if cancelled {
        if let Some(task) = feed_task {
            task.abort();
        }
        stderr_task.abort();
        tree.terminate_gracefully(&mut child, Duration::from_secs(3))
            .await;
        let (partial_reply, tool_calls) = parser.into_output();
        return Ok(CliExecutionOutcome::Cancelled {
            partial_reply,
            tool_calls,
        });
    }

    if timed_out {
        if let Some(task) = feed_task {
            task.abort();
        }
        stderr_task.abort();
        tree.terminate_gracefully(&mut child, Duration::from_secs(1))
            .await;
        return Err(HubError::message(format!(
            "harness '{}' timed out after {}s",
            profile.id,
            req.timeout.as_secs()
        )));
    }

    let status = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            if let Some(task) = feed_task {
                task.abort();
            }
            stderr_task.abort();
            tree.terminate_gracefully(&mut child, Duration::from_secs(3)).await;
            let (partial_reply, tool_calls) = parser.into_output();
            return Ok(CliExecutionOutcome::Cancelled {
                partial_reply,
                tool_calls,
            });
        }
        () = wait_generation_cancel(&mut generation_cancel) => {
            if let Some(task) = feed_task {
                task.abort();
            }
            stderr_task.abort();
            tree.terminate_gracefully(&mut child, Duration::from_secs(3)).await;
            let (partial_reply, tool_calls) = parser.into_output();
            return Ok(CliExecutionOutcome::Cancelled {
                partial_reply,
                tool_calls,
            });
        }
        () = tokio::time::sleep_until(deadline) => {
            if let Some(task) = feed_task {
                task.abort();
            }
            stderr_task.abort();
            tree.terminate_gracefully(&mut child, Duration::from_secs(1)).await;
            return Err(HubError::message(format!(
                "harness '{}' timed out after {}s",
                profile.id,
                req.timeout.as_secs()
            )));
        }
        res = child.wait() => {
            res.map_err(|e| HubError::message(format!("wait harness '{}': {e}", profile.id)))?
        }
    };
    if let Some(task) = feed_task {
        task.abort();
    }
    // The CLI finished on its own terms; work it deliberately backgrounded keeps running.
    tree.disarm();

    let stderr_bytes = tokio::time::timeout(Duration::from_secs(1), stderr_task)
        .await
        .ok()
        .and_then(|res| res.ok())
        .unwrap_or_default();
    let code = status.code().unwrap_or(-1);
    let (reply, tool_calls) = parser.into_output();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
    if !status.success() {
        return Err(HubError::message(format!(
            "harness '{}' exited with {code}: {}",
            profile.id,
            if stderr.is_empty() { reply } else { stderr }
        )));
    }
    Ok(CliExecutionOutcome::Completed {
        reply,
        exit_code: code,
        tool_calls,
    })
}

/// Everything a child's output pipe carries until it closes; an absent pipe is empty.
async fn read_pipe(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

/// Refuses turn image paths a CLI argument cannot carry intact. Codex splits an `--image` value on
/// commas, so a path holding one would name two files; the per-turn dir name is only
/// `[a-z0-9-]`, so only a temp dir with a comma trips this. cmd.exe re-parses a `.cmd`/`.bat`
/// program's arguments, so a path holding a cmd.exe metacharacter is refused rather than passed,
/// as a prompt never is (see [`render_args`]).
fn check_image_args(kind: HarnessKind, paths: &[PathBuf], batch_script: bool) -> Result<()> {
    for path in paths {
        let text = path.to_string_lossy();
        if kind == HarnessKind::Codex && text.contains(',') {
            return Err(HubError::message(format!(
                "turn image path {text} contains a comma, which codex --image splits on; \
                 point the temp dir (TMPDIR/TEMP) at a path without one"
            )));
        }
        if batch_script
            && text
                .chars()
                .any(|c| c.is_control() || "\"%!^&|<>".contains(c))
        {
            return Err(HubError::message(format!(
                "turn image path {text} holds a character cmd.exe would re-parse; \
                 point the temp dir (TEMP) at a plain path"
            )));
        }
    }
    Ok(())
}

/// The harness arguments with `{prompt}`, `{model}`, `{effort}` and `{workspace}` filled in, and
/// whether the prompt goes to stdin (no `{prompt}` placeholder). An argument holding `{effort}` is
/// left out when the turn names no effort, so a template writes it as one token
/// (`--effort={effort}`). cmd.exe re-parses a batch script's arguments, so for a `.cmd`/`.bat`
/// program the placeholder is dropped and the prompt goes to stdin: a prompt is never passed to
/// cmd.exe as an argument.
fn render_args(
    args: &[String],
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    workspace: Option<&str>,
    batch_script: bool,
) -> (Vec<String>, bool) {
    let mut prompt_in_args = false;
    let rendered = args
        .iter()
        .filter_map(|arg| {
            let mut out = arg.clone();
            if out.contains("{effort}") {
                out = out.replace("{effort}", effort?);
            }
            if out.contains("{model}") {
                out = out.replace("{model}", model.unwrap_or("default"));
            }
            if out.contains("{workspace}") {
                out = out.replace("{workspace}", workspace.unwrap_or("."));
            }
            // Last, so a placeholder the prompt itself holds stays as written.
            if out.contains("{prompt}") {
                if batch_script {
                    out = out.replace("{prompt}", "");
                    if out.is_empty() {
                        return None;
                    }
                } else {
                    prompt_in_args = true;
                    out = out.replace("{prompt}", prompt);
                }
            }
            Some(out)
        })
        .collect();
    (rendered, !prompt_in_args)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;
    use tokio::sync::Notify;

    /// Deterministic fake harness controlled by [`Notify`] for zero-sleep streaming, cancel,
    /// drain, and `HarnessInUse` tests.
    pub(crate) struct HoldLatch {
        harness_id: String,
        deltas: Mutex<Vec<String>>,
        tool_calls: Mutex<Vec<(String, String)>>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        entered_flag: AtomicBool,
        released_flag: AtomicBool,
        cancelled_flag: AtomicBool,
    }

    fn latches() -> &'static Mutex<HashMap<String, Arc<HoldLatch>>> {
        static HOLD_LATCHES: OnceLock<Mutex<HashMap<String, Arc<HoldLatch>>>> = OnceLock::new();
        HOLD_LATCHES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    impl HoldLatch {
        pub(crate) fn install(harness_id: impl Into<String>, deltas: Vec<String>) -> Arc<Self> {
            let latch = Arc::new(Self {
                harness_id: harness_id.into(),
                deltas: Mutex::new(deltas),
                tool_calls: Mutex::new(Vec::new()),
                entered: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                entered_flag: AtomicBool::new(false),
                released_flag: AtomicBool::new(false),
                cancelled_flag: AtomicBool::new(false),
            });
            latches()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(latch.harness_id.clone(), Arc::clone(&latch));
            latch
        }

        pub(crate) fn with_tool_call(self: &Arc<Self>, call_id: &str, name: &str) -> &Arc<Self> {
            self.tool_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((call_id.to_owned(), name.to_owned()));
            self
        }

        pub(crate) async fn wait_entered(&self) {
            if self.entered_flag.load(Ordering::SeqCst) {
                return;
            }
            let notified = self.entered.notified();
            if self.entered_flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }

        pub(crate) fn release(&self) {
            self.released_flag.store(true, Ordering::SeqCst);
            self.release.notify_waiters();
        }

        pub(crate) fn was_cancelled(&self) -> bool {
            self.cancelled_flag.load(Ordering::SeqCst)
        }

        pub(crate) fn remove(&self) {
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
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    #[test]
    fn a_batch_shim_gets_its_prompt_on_stdin_never_as_an_argument() {
        let args: Vec<String> = ["run", "{prompt}", "--model={model}", "--ask={prompt}"]
            .map(str::to_owned)
            .to_vec();
        let (plain, on_stdin) = render_args(&args, "hi\n\"there\"", Some("m1"), None, None, false);
        assert_eq!(
            plain,
            ["run", "hi\n\"there\"", "--model=m1", "--ask=hi\n\"there\""]
        );
        assert!(!on_stdin);
        let (batch, on_stdin) = render_args(&args, "hi\n\"there\"", Some("m1"), None, None, true);
        assert_eq!(batch, ["run", "--model=m1", "--ask="]);
        assert!(on_stdin, "a batch shim reads the prompt from stdin");
        let (literal, _) = render_args(&args, "{model} {workspace}", Some("m1"), None, None, false);
        assert_eq!(literal[1], "{model} {workspace}", "the prompt is not a template");
        let (none, on_stdin) = render_args(&["-p".to_owned()], "x", None, None, None, false);
        assert_eq!(none, ["-p"]);
        assert!(on_stdin);
    }

    #[test]
    fn an_effort_template_renders_the_effort_or_drops_its_argument() {
        let args: Vec<String> = ["run", "--effort={effort}", "--model={model}"]
            .map(str::to_owned)
            .to_vec();
        let (with, _) = render_args(&args, "p", Some("m1"), Some("high"), None, false);
        assert_eq!(with, ["run", "--effort=high", "--model=m1"]);
        let (without, _) = render_args(&args, "p", Some("m1"), None, None, false);
        assert_eq!(without, ["run", "--model=m1"]);
    }

    fn image(mime: &str, bytes: &[u8]) -> TurnImage {
        TurnImage {
            mime: mime.to_owned(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn the_catalog_lists_models_for_claude_and_codex_only() {
        let claude = models_for(HarnessKind::ClaudeCode);
        let ids: Vec<_> = claude.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "claude-opus-5-5",
                "claude-fable-5-2",
                "claude-sonnet-5-5",
                "claude-haiku-5-5"
            ]
        );
        for model in &claude {
            assert!(model.images);
            assert_eq!(model.efforts, ["low", "medium", "high", "xhigh", "max"]);
            let default = model.default_effort.clone().unwrap();
            assert!(model.efforts.contains(&default));
        }
        let codex = models_for(HarnessKind::Codex);
        assert!(codex.iter().any(|m| m.id == "gpt-6-luna"));
        for model in &codex {
            assert!(model.images);
            assert!(model.efforts.iter().any(|e| e == "xhigh"));
        }
        for kind in [
            HarnessKind::Mhc,
            HarnessKind::OpenCode,
            HarnessKind::Cursor,
            HarnessKind::Acp,
            HarnessKind::Custom,
        ] {
            assert!(models_for(kind).is_empty(), "{kind:?} lists no models");
        }
        let luna = find_model(HarnessKind::Codex, "gpt-6-luna").unwrap();
        assert_eq!(luna.context_tokens, 272_000);
        assert!(find_model(HarnessKind::Codex, "claude-opus-5-5").is_none());

        let profile = HarnessProfile {
            id: "c".into(),
            name: "C".into(),
            kind: HarnessKind::ClaudeCode,
            command: "claude".into(),
            args: vec![],
            default_model: None,
            byok_provider: None,
            byok_env_var: None,
            permission_mode: PermissionMode::Supervised,
            enabled: true,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let json = serde_json::to_value(profile.to_view()).unwrap();
        let first = &json["models"][0];
        assert_eq!(first["id"], "claude-opus-5-5");
        assert_eq!(first["contextTokens"], 1_000_000);
        assert_eq!(first["images"], true);
        assert_eq!(first["efforts"][4], "max");
        assert_eq!(first["defaultEffort"], "medium");
    }

    #[test]
    fn built_in_kinds_get_their_model_effort_and_image_flags() {
        let images = [
            PathBuf::from("/t/image-1.png"),
            PathBuf::from("/t/image-2.jpg"),
        ];
        let turn = catalog::KindTurn {
            model: Some("gpt-6-luna"),
            effort: Some("high"),
            permission: PermissionMode::Supervised,
            images: &images,
            image_dir: Some(Path::new("/t")),
        };
        let codex_args = ["exec".to_owned(), "-".to_owned()];
        let codex = catalog::kind_args(HarnessKind::Codex, &codex_args, &turn);
        assert_eq!(
            codex,
            [
                "-m",
                "gpt-6-luna",
                "-c",
                "model_reasoning_effort=high",
                "-s",
                "read-only",
                "--image=/t/image-1.png",
                "--image=/t/image-2.jpg"
            ]
        );
        // A Codex profile that sets the effort config itself gets no second one.
        let preset = ["-c".to_owned(), "model_reasoning_effort=low".to_owned()];
        assert_eq!(
            catalog::kind_args(HarnessKind::Codex, &preset, &turn),
            [
                "-m",
                "gpt-6-luna",
                "-s",
                "read-only",
                "--image=/t/image-1.png",
                "--image=/t/image-2.jpg"
            ]
        );
        let claude_args = ["-p".to_owned(), "text".to_owned()];
        let claude_turn = catalog::KindTurn {
            model: Some("claude-opus-5-5"),
            ..turn
        };
        let claude = catalog::kind_args(HarnessKind::ClaudeCode, &claude_args, &claude_turn);
        assert_eq!(
            claude,
            [
                "--model",
                "claude-opus-5-5",
                "--effort",
                "high",
                "--permission-mode",
                "dontAsk",
                "--add-dir",
                "/t"
            ]
        );
        // A profile that templates the model, effort or access mode itself gets no flag twice.
        let templated = [
            "--model={model}".to_owned(),
            "--effort".to_owned(),
            "{effort}".to_owned(),
            "--permission-mode=plan".to_owned(),
        ];
        let text_only = catalog::KindTurn {
            images: &[],
            image_dir: None,
            ..claude_turn
        };
        let kind = HarnessKind::ClaudeCode;
        assert!(catalog::kind_args(kind, &templated, &text_only).is_empty());
        let custom = catalog::kind_args(HarnessKind::Custom, &[], &turn);
        assert!(custom.is_empty());

        let named = catalog::prompt_with_images(kind, "look", &images[..1]);
        assert_eq!(
            named,
            "look\n\nAttached images (read each file to see it):\n- /t/image-1.png"
        );
        let codex_prompt = catalog::prompt_with_images(HarnessKind::Codex, "look", &images);
        assert_eq!(codex_prompt, "look");
    }

    #[test]
    fn built_in_kinds_get_their_access_mode_flags_once() {
        let flags = |kind, args: &[String], permission| {
            let turn = catalog::KindTurn {
                model: None,
                effort: None,
                permission,
                images: &[],
                image_dir: None,
            };
            catalog::kind_args(kind, args, &turn)
        };
        let (claude, codex) = (HarnessKind::ClaudeCode, HarnessKind::Codex);
        let cases: [(PermissionMode, &[&str], &[&str]); 4] = [
            (
                PermissionMode::Supervised,
                &["--permission-mode", "dontAsk"],
                &["-s", "read-only"],
            ),
            (
                PermissionMode::Auto,
                &["--permission-mode", "auto"],
                &["-s", "workspace-write"],
            ),
            (
                PermissionMode::Plan,
                &["--permission-mode", "plan"],
                &["-s", "read-only"],
            ),
            (
                PermissionMode::FullAccess,
                &["--permission-mode", "bypassPermissions"],
                &["--dangerously-bypass-approvals-and-sandbox"],
            ),
        ];
        for (mode, claude_flags, codex_flags) in cases {
            assert_eq!(flags(claude, &[], mode), claude_flags, "{mode:?}");
            assert_eq!(flags(codex, &[], mode), codex_flags, "{mode:?}");
        }
        // A profile that already picks an access mode gets no second one.
        for preset in ["--permission-mode", "--dangerously-skip-permissions"] {
            let args = [preset.to_owned()];
            assert!(flags(claude, &args, PermissionMode::FullAccess).is_empty());
        }
        for preset in [
            "-s",
            "--sandbox=workspace-write",
            "--dangerously-bypass-approvals-and-sandbox",
            "--full-auto",
        ] {
            let args = [preset.to_owned()];
            assert!(flags(codex, &args, PermissionMode::Auto).is_empty());
        }
        assert!(flags(HarnessKind::Custom, &[], PermissionMode::FullAccess).is_empty());
    }

    #[test]
    fn image_paths_a_cli_argument_would_mangle_are_refused() {
        let plain = [PathBuf::from(
            r"C:\Users\a b\Temp\ferryx-turn-images-1\image-1.png",
        )];
        assert!(check_image_args(HarnessKind::Codex, &plain, true).is_ok());
        let comma = [PathBuf::from("/tmp/a,b/ferryx-turn-images-1/image-1.png")];
        let split = check_image_args(HarnessKind::Codex, &comma, false).unwrap_err();
        assert!(split.to_string().contains("comma"));
        // Claude Code names its images in the prompt, where a comma is harmless.
        assert!(check_image_args(HarnessKind::ClaudeCode, &comma, false).is_ok());
        for bad in [
            r"C:\a&b\image-1.png",
            r"C:\100%\image-1.png",
            "C:\\a\"b\\i.png",
        ] {
            let path = [PathBuf::from(bad)];
            assert!(
                check_image_args(HarnessKind::Codex, &path, true).is_err(),
                "{bad}"
            );
            assert!(
                check_image_args(HarnessKind::Codex, &path, false).is_ok(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_turn_its_model_cannot_take_is_refused() {
        let codex = HarnessKind::Codex;
        let luna = Some("gpt-6-luna");
        assert!(check_turn_options(codex, luna, Some("xhigh"), 2).is_ok());
        let effort = check_turn_options(codex, luna, Some("ultra"), 0);
        let effort = effort.unwrap_err().to_string();
        assert!(effort.contains("takes effort low/medium/high/xhigh/max"));
        let mhc = check_turn_options(HarnessKind::Mhc, Some("any"), None, 1);
        let mhc = mhc.unwrap_err().to_string();
        assert!(mhc.contains("does not accept images"));
        let no_model = check_turn_options(HarnessKind::ClaudeCode, None, None, 1);
        assert!(no_model.is_err());
        // A model the kind does not list passes its effort only to an `{effort}` template.
        let custom = HarnessKind::Custom;
        let byo = check_turn_options(custom, Some("byo"), Some("turbo"), 0);
        assert!(byo.is_ok());
        assert_eq!(image("image/svg+xml", b"").extension(), "svg");
        assert_eq!(image("image/jpeg", b"").extension(), "jpg");
        assert_eq!(image("image/", b"").extension(), "img");
    }

    /// A Codex-kind turn with an effort and two images runs the CLI with `-m`, the effort config,
    /// the supervised sandbox and one `--image=<path>` per image file, each file holding the
    /// image's bytes while the turn runs; the per-turn image directory is gone once the turn has
    /// returned.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_codex_turn_passes_effort_and_image_files_and_removes_them_after() {
        let pool = crate::storage::memory().await.unwrap();
        // Prints every argument after the script, the effort env, then each `--image` file's bytes.
        let script = "printf '%s|' \"$@\"; printf 'effort=%s|' \"$FERRYX_SUPERVISOR_EFFORT\"; \
                      while [ $# -gt 0 ]; do \
                      case \"$1\" in --image=*) cat \"${1#--image=}\"; printf '|';; esac; \
                      shift; done";
        upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("codex-sh".into()),
                name: "Codex shell".into(),
                kind: HarnessKind::Codex,
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into(), "sh".into()],
                default_model: Some("gpt-6-luna".into()),
                byok_provider: None,
                byok_env_var: None,
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();
        fn request(
            turn_id: &str,
            model: Option<&str>,
            images: Vec<TurnImage>,
        ) -> HarnessTurnRequest {
            HarnessTurnRequest {
                thread_id: "thread-img".into(),
                turn_id: turn_id.into(),
                request_id: None,
                prompt: "describe".into(),
                system_context: None,
                model_override: model.map(str::to_owned),
                effort_override: Some("xhigh".into()),
                permission_override: None,
                workspace_path: None,
                host_id: "mac-studio".into(),
                timeout: Duration::from_secs(10),
                images,
                tainted: false,
            }
        }

        let images = vec![
            image("image/png", b"PNGDATA"),
            image("image/jpeg", b"JPGDATA"),
        ];
        let out = execute_turn(&pool, "codex-sh", request("turn-1", None, images))
            .await
            .unwrap();
        let parts: Vec<&str> = out.reply.split('|').collect();
        let effort = ["-m", "gpt-6-luna", "-c", "model_reasoning_effort=xhigh"];
        assert_eq!(&parts[..4], effort);
        assert_eq!(&parts[4..6], ["-s", "read-only"]);
        let png = parts[6].strip_prefix("--image=").unwrap();
        assert!(png.ends_with("image-1.png"), "{}", out.reply);
        let jpg = parts[7].strip_prefix("--image=").unwrap();
        assert!(jpg.ends_with("image-2.jpg"), "{}", out.reply);
        assert_eq!(parts[8], "effort=xhigh");
        assert_eq!(&parts[9..11], ["PNGDATA", "JPGDATA"]);
        let dir = Path::new(png).parent().unwrap();
        assert!(!dir.exists(), "{dir:?} outlived the turn");

        // A model that does not accept images is refused before a stamp is kept or a file written.
        let one = vec![image("image/png", b"x")];
        let refused = execute_turn(&pool, "codex-sh", request("turn-2", Some("byo"), one))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("does not accept images"));
        let stamps = list_runtime_stamps(&pool, Some("thread-img"), 10)
            .await
            .unwrap();
        assert_eq!(stamps.len(), 1);
    }

    /// A turn from an untrusted trigger runs only where supervised access is certain to hold.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_untrusted_turn_is_refused_where_supervised_access_is_not_enforced() {
        let pool = crate::storage::memory().await.unwrap();
        let run = |kind: HarnessKind, extra: &'static [&'static str], tainted: bool| {
            let pool = pool.clone();
            async move {
                let mut args = vec!["-c".to_owned(), "echo ran".to_owned(), "sh".to_owned()];
                args.extend(extra.iter().map(|arg| (*arg).to_owned()));
                upsert_harness(
                    &pool,
                    HarnessUpsert {
                        id: Some("target".into()),
                        name: "Target".into(),
                        kind,
                        command: "/bin/sh".into(),
                        args,
                        default_model: None,
                        byok_provider: None,
                        byok_env_var: None,
                        permission_mode: PermissionMode::Supervised,
                        enabled: true,
                    },
                )
                .await
                .unwrap();
                let request = HarnessTurnRequest {
                    thread_id: "thread-hook".into(),
                    turn_id: "turn-hook".into(),
                    request_id: None,
                    prompt: "from outside".into(),
                    system_context: None,
                    model_override: (kind == HarnessKind::Mhc).then(|| "m1".to_owned()),
                    effort_override: None,
                    permission_override: Some(PermissionMode::Supervised),
                    workspace_path: None,
                    host_id: "mac-studio".into(),
                    timeout: Duration::from_secs(10),
                    images: vec![],
                    tainted,
                };
                execute_turn(&pool, "target", request).await
            }
        };
        const SKIP: &[&str] = &["--dangerously-skip-permissions"];
        let refused: [(HarnessKind, &'static [&'static str]); 10] = [
            (HarnessKind::OpenCode, &[]),
            (HarnessKind::Cursor, &[]),
            (HarnessKind::Acp, &[]),
            (HarnessKind::Custom, &[]),
            // Its model override sends an mhc turn past the retained engine.
            (HarnessKind::Mhc, &[]),
            (HarnessKind::ClaudeCode, SKIP),
            (HarnessKind::ClaudeCode, &["--allowedTools=Bash"]),
            (HarnessKind::ClaudeCode, &["--settings", "s.json"]),
            (HarnessKind::Codex, &["--full-auto"]),
            (HarnessKind::Codex, &["-s", "danger-full-access"]),
        ];
        for (kind, extra) in refused {
            let error = run(kind, extra, true).await.unwrap_err();
            assert_eq!(
                error.code(),
                Some("PERMISSION_UNENFORCED"),
                "{kind:?} {extra:?}: {error}"
            );
        }
        let stamps = list_runtime_stamps(&pool, None, 10).await.unwrap();
        assert!(stamps.is_empty(), "a refused turn leaves no stamp");
        for kind in [HarnessKind::ClaudeCode, HarnessKind::Codex] {
            assert_eq!(run(kind, &[], true).await.unwrap().reply, "ran");
        }
        let trusted = run(HarnessKind::Custom, &[], false).await.unwrap();
        assert_eq!(trusted.reply, "ran");
    }

    /// A built-in CLI gets the turn's context in its prompt, on stdin or as an argument; a custom
    /// harness gets it once, in the environment.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cli_turn_receives_its_context_once() {
        let pool = crate::storage::memory().await.unwrap();
        let script = "printf 'env=%s arg=%s in=' \"$FERRYX_SUPERVISOR_SYSTEM_CONTEXT\" \"$1\"; cat";
        for (kind, prompt_arg, prompt, expected) in [
            (
                HarnessKind::OpenCode,
                "{prompt}",
                "hi",
                "env= arg=ctx\n\nhi in=",
            ),
            (
                HarnessKind::OpenCode,
                "-",
                "hi",
                "env= arg=- in=ctx\n\nhi",
            ),
            (HarnessKind::Custom, "-", "hi", "env=ctx arg=- in=hi"),
            // A CLI command runs only as the whole prompt; a path is ordinary text.
            (
                HarnessKind::OpenCode,
                "-",
                "/review a",
                "env= arg=- in=/review a",
            ),
            (
                HarnessKind::OpenCode,
                "-",
                "/tmp/a b",
                "env= arg=- in=ctx\n\n/tmp/a b",
            ),
        ] {
            upsert_harness(
                &pool,
                HarnessUpsert {
                    id: Some("context".into()),
                    name: "Context".into(),
                    kind,
                    command: "/bin/sh".into(),
                    args: ["-c", script, "sh", prompt_arg].map(str::to_owned).to_vec(),
                    default_model: None,
                    byok_provider: None,
                    byok_env_var: None,
                    permission_mode: PermissionMode::Supervised,
                    enabled: true,
                },
            )
            .await
            .unwrap();
            let request = HarnessTurnRequest {
                thread_id: "thread-context".into(),
                turn_id: "turn-context".into(),
                request_id: None,
                prompt: prompt.into(),
                system_context: Some("ctx".into()),
                model_override: None,
                effort_override: None,
                permission_override: None,
                workspace_path: None,
                host_id: "mac-studio".into(),
                timeout: Duration::from_secs(10),
                images: vec![],
                tainted: false,
            };
            let out = execute_turn(&pool, "context", request).await.unwrap();
            assert_eq!(out.reply, expected);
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
                kind: HarnessKind::ClaudeCode,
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
                kind: HarnessKind::Codex,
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
        let view = saved.to_view();
        assert_eq!(view.byok.env_var.as_deref(), Some("FERRYX_TEST_BYOK_KEY"));
        assert!(view.available);

        let all = list_harnesses(&pool).await.unwrap();
        assert_eq!(all.len(), 1);
        assert!(delete_harness(&pool, "codex-local").await.unwrap());
        assert!(list_harnesses(&pool).await.unwrap().is_empty());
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
        let turn = execute_cli_subprocess(
            &profile,
            &req,
            None,
            PermissionMode::Supervised,
            None,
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

    #[tokio::test]
    async fn http_api_manages_harnesses_and_stamps() {
        let pool = crate::storage::memory().await.unwrap();
        let app = crate::http::router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool),
            std::path::PathBuf::from("/nonexistent"),
        );

        let create_req = Request::builder()
            .method("POST")
            .uri("/api/supervisor/harnesses")
            .header("host", "127.0.0.1:7777")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "id": "sh-custom",
                    "name": "Shell Custom",
                    "kind": "custom",
                    "command": "/bin/sh",
                    "args": ["-c", "cat"],
                    "defaultModel": "custom-1",
                    "byokProvider": "openai",
                    "byokEnvVar": "OPENAI_API_KEY",
                    "permissionMode": "auto"
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(create_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        let list_req = Request::builder()
            .method("GET")
            .uri("/api/supervisor/harnesses")
            .header("host", "127.0.0.1:7777")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(list_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["harnesses"].as_array().unwrap().len(), 1);
        assert_eq!(json["harnesses"][0]["id"], "sh-custom");

        let stamps_req = Request::builder()
            .method("GET")
            .uri("/api/supervisor/runtime-stamps")
            .header("host", "127.0.0.1:7777")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(stamps_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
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

    /// The retained engine answers with its own model, so a profile naming one bypasses it.
    #[tokio::test]
    async fn an_mhc_profile_with_a_default_model_bypasses_the_retained_engine() {
        let pool = crate::storage::memory().await.unwrap();
        let mut reasons = Vec::new();
        for default_model in [None, Some("m1".to_owned())] {
            let profile = upsert_harness(
                &pool,
                HarnessUpsert {
                    id: Some("mhc".into()),
                    name: "mhc".into(),
                    kind: HarnessKind::Mhc,
                    command: "mhc".into(),
                    args: vec![],
                    default_model,
                    byok_provider: None,
                    byok_env_var: None,
                    permission_mode: PermissionMode::Supervised,
                    enabled: true,
                },
            )
            .await
            .unwrap();
            reasons.push(mhc_delegation_fallback_reason(
                &profile,
                false,
                false,
                PermissionMode::Supervised,
                false,
                true,
            ));
        }
        assert_eq!(reasons, [None, Some("default_model")]);
    }

    /// Text, a tool, then text again are two paragraphs, live and stored alike; pieces of one
    /// message stay joined.
    #[test]
    fn a_new_text_block_starts_a_new_paragraph() {
        let claude_text = |text: &str| {
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
        };
        let claude_tool = json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "a.rs"}}
        ]}});
        let claude_delta = |text: &str| {
            json!({"type": "stream_event", "event": {
                "type": "content_block_delta", "delta": {"type": "text_delta", "text": text}
            }})
        };
        let claude_start = |block: Value| {
            json!({"type": "stream_event", "event": {
                "type": "content_block_start", "content_block": block
            }})
        };
        let codex_item = |event: &str, item: Value| json!({"type": event, "item": item});
        let cases = [
            (
                HarnessKind::ClaudeCode,
                vec![
                    claude_text("Checking the file."),
                    claude_tool,
                    claude_text("# Result"),
                ],
                "Checking the file.\n\n# Result",
            ),
            (
                HarnessKind::ClaudeCode,
                vec![
                    claude_start(json!({"type": "text"})),
                    claude_delta("Checking "),
                    claude_delta("the file."),
                    claude_start(json!({"type": "tool_use", "id": "t1", "name": "Read"})),
                    claude_start(json!({"type": "text"})),
                    claude_delta("# Res"),
                    claude_delta("ult"),
                ],
                "Checking the file.\n\n# Result",
            ),
            (
                HarnessKind::Codex,
                vec![
                    codex_item(
                        "item.completed",
                        json!({"type": "agent_message", "text": "Checking the file.\n"}),
                    ),
                    codex_item(
                        "item.started",
                        json!({"type": "command_execution", "id": "c1", "command": "ls"}),
                    ),
                    codex_item(
                        "item.completed",
                        json!({"type": "agent_message", "text": "# Result"}),
                    ),
                ],
                "Checking the file.\n\n# Result",
            ),
            (
                HarnessKind::Cursor,
                vec![claude_text("Checking "), claude_text("the file.")],
                "Checking the file.",
            ),
        ];
        for (kind, lines, expected) in cases {
            let live = Arc::new(Mutex::new(String::new()));
            let on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync> = {
                let live = Arc::clone(&live);
                Arc::new(move |event| {
                    if let HarnessStreamEvent::TextDelta(delta) = event {
                        live.lock().unwrap().push_str(&delta);
                    }
                })
            };
            let mut parser = CliStreamParser::new(kind, true, on_event);
            for line in lines {
                parser.push_bytes(format!("{line}\n").as_bytes());
            }
            parser.finish();
            assert_eq!(parser.into_output().0, expected, "{kind:?}");
            assert_eq!(*live.lock().unwrap(), expected, "{kind:?}");
        }
    }

    #[test]
    fn streaming_arg_transforms_match_claude_cursor_and_codex_contracts() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();

        // ClaudeCode: normalizes --output-format text / =text, injects if missing, adds --verbose once.
        assert_eq!(
            apply_streaming_args(
                HarnessKind::ClaudeCode,
                s(&["-p", "--output-format", "text"])
            ),
            s(&["-p", "--output-format", "stream-json", "--verbose"])
        );
        assert_eq!(
            apply_streaming_args(
                HarnessKind::ClaudeCode,
                s(&["-p", "--output-format=text", "--verbose"])
            ),
            s(&["-p", "--output-format", "stream-json", "--verbose"])
        );
        assert_eq!(
            apply_streaming_args(HarnessKind::ClaudeCode, s(&["-p"])),
            s(&["-p", "--output-format", "stream-json", "--verbose"])
        );

        // Cursor: normalizes text -> stream-json WITHOUT injecting Claude-only --verbose.
        assert_eq!(
            apply_streaming_args(
                HarnessKind::Cursor,
                s(&["-p", "--output-format", "text", "hello"])
            ),
            s(&["-p", "--output-format", "stream-json", "hello"])
        );
        assert_eq!(
            apply_streaming_args(
                HarnessKind::Cursor,
                s(&["-p", "--output-format=text", "hello"])
            ),
            s(&["-p", "--output-format", "stream-json", "hello"])
        );

        // Codex: inserts --json immediately after "exec" and before "-"; skips when no "exec".
        assert_eq!(
            apply_streaming_args(HarnessKind::Codex, s(&["exec", "-"])),
            s(&["exec", "--json", "-"])
        );
        assert_eq!(
            apply_streaming_args(HarnessKind::Codex, s(&["exec", "--json", "-"])),
            s(&["exec", "--json", "-"])
        );
        assert_eq!(
            apply_streaming_args(HarnessKind::Codex, s(&["-c", "echo ok", "sh"])),
            s(&["-c", "echo ok", "sh"])
        );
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
