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
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::error::{HubError, Result};
use crate::lanes::kibitzer::ModelTurn;
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::memory_import::looks_like_secret;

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
}

/// Validates that `env_var` is a clean POSIX env variable identifier and never a raw secret.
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

pub async fn delete_harness(pool: &SqlitePool, id: &str) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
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

/// Executes one supervisor/worker turn through the selected BYO harness profile, recording an
/// immutable [`RuntimeStamp`] in SQLite.
pub async fn execute_turn(
    pool: &SqlitePool,
    harness_id: &str,
    mut req: HarnessTurnRequest,
) -> Result<HarnessTurnOutput> {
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
    check_turn_options(
        profile.kind,
        effective_model.as_deref(),
        req.effort_override.as_deref(),
        req.images.len(),
    )?;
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
    let run = match profile.kind {
        HarnessKind::Mhc => {
            let model_client = crate::meta::backend::RpcModel::new(&profile.command);
            let combined_prompt = match req.system_context.as_deref() {
                Some(ctx) if !ctx.trim().is_empty() => format!("{ctx}\n\n{}", req.prompt),
                _ => req.prompt.clone(),
            };
            // `complete_with`'s third argument is mhc toolsets, not attachments: an mhc turn takes
            // no images and no effort (`models_for(Mhc)` is empty, so `check_turn_options` has
            // already refused images).
            model_client
                .complete_with(&combined_prompt, effective_model.as_deref(), &[])
                .await
                .map(|reply| (reply, 0))
        }
        _ => {
            execute_cli_subprocess(
                &profile,
                &req,
                effective_model.as_deref(),
                effective_permission,
                view.byok.env_var.as_deref(),
                images.as_ref(),
            )
            .await
        }
    };
    if let Some(images) = images {
        images.remove().await;
    }
    let (reply, exit_code) = run?;
    let duration_ms = started.elapsed().as_millis() as u64;
    Ok(HarnessTurnOutput {
        reply,
        exit_code,
        duration_ms,
        stamp,
    })
}

async fn execute_cli_subprocess(
    profile: &HarnessProfile,
    req: &HarnessTurnRequest,
    model: Option<&str>,
    permission: PermissionMode,
    byok_env_var: Option<&str>,
    images: Option<&TurnImageDir>,
) -> Result<(String, i32)> {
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
    let prompt = catalog::prompt_with_images(profile.kind, &req.prompt, image_paths);
    let (mut resolved_args, prompt_on_stdin) = render_args(
        &profile.args,
        &prompt,
        model,
        effort,
        req.workspace_path.as_deref(),
        batch_script,
    );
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
    if let Some(ctx) = req.system_context.as_deref() {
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
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Declared after `child`, so it drops first: on a timeout or a dropped caller the tree is
    // killed while its root is still alive.
    let mut tree = crate::child_env::ProcessTree::arm(&child);
    let prompt = prompt_on_stdin.then_some(prompt.as_bytes());
    // The prompt is written inside the turn's timeout: a CLI that never reads stdin cannot hang
    // the turn on a full pipe.
    let turn = async {
        let feed = async move {
            if let (Some(mut stdin), Some(prompt)) = (stdin, prompt) {
                let _ = stdin.write_all(prompt).await;
                let _ = stdin.shutdown().await;
            }
        };
        let (status, stdout, stderr, ()) =
            tokio::join!(child.wait(), read_pipe(stdout), read_pipe(stderr), feed);
        Ok::<_, std::io::Error>((status?, stdout?, stderr?))
    };
    let (status, stdout, stderr) = tokio::time::timeout(req.timeout, turn)
        .await
        .map_err(|_| {
            HubError::message(format!(
                "harness '{}' timed out after {}s",
                profile.id,
                req.timeout.as_secs()
            ))
        })?
        .map_err(|e| HubError::message(format!("wait harness '{}': {e}", profile.id)))?;
    // The CLI finished on its own terms; work it deliberately backgrounded keeps running.
    tree.disarm();

    let code = status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
    if !status.success() {
        return Err(HubError::message(format!(
            "harness '{}' exited with {code}: {}",
            profile.id,
            if stderr.is_empty() { stdout } else { stderr }
        )));
    }
    Ok((stdout, code))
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
            if out.contains("{model}") {
                out = out.replace("{model}", model.unwrap_or("default"));
            }
            if out.contains("{workspace}") {
                out = out.replace("{workspace}", workspace.unwrap_or("."));
            }
            Some(out)
        })
        .collect();
    (rendered, !prompt_in_args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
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
                prompt: "describe".into(),
                system_context: None,
                model_override: model.map(str::to_owned),
                effort_override: Some("xhigh".into()),
                permission_override: None,
                workspace_path: None,
                host_id: "mac-studio".into(),
                timeout: Duration::from_secs(10),
                images,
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
                prompt: "hello supervisor".into(),
                system_context: Some("ctx".into()),
                model_override: None,
                effort_override: None,
                permission_override: Some(PermissionMode::Auto),
                workspace_path: None,
                host_id: "mac-studio".into(),
                timeout: Duration::from_secs(10),
                images: vec![],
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
        };
        let turn =
            execute_cli_subprocess(&profile, &req, None, PermissionMode::Supervised, None, None);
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
}
