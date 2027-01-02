//! CLI for autonomous browser execution:
//! `ferryx-cli browser exec [options] <prompt...>`.
//!
//! Wire-compatible with `ferryx_hub_agent::browser_exec` and its durable session store at
//! `<data>/browser/exec-sessions.json` (0600 on Unix; private/incognito sessions are strictly
//! RAM-only and never written to disk). Progress is emitted to stderr; structured JSON or text
//! results are emitted to stdout.

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const BROWSER_EXEC_CLI_USAGE: &str = "usage: ferryx-cli browser exec [--profile <id>] [--incognito] [--host <id>] [--model <m>] [--effort <off|minimal|low|medium|high|xhigh|max|ultrabrowse>] [--speed <default|fast|ultrafast>] [--permission <ask|guard|full-access>] [--timeout <30s|5m|1h>] [--title <title>] [--agent <name>] [--save-session] [--json] [--] <prompt...>";

/// Route sentinel returned by `parse_browser_cli` when `browser exec` is invoked directly.
pub const BROWSER_EXEC_ROUTE: &str = "`browser exec` is handled by parse_browser_exec_cli";

pub const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 300;
pub const MAX_EXEC_TIMEOUT_SECS: u64 = 86_400;
pub const BROWSER_EXEC_STORE_VERSION: u32 = 1;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_INVALID: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;
pub const EXIT_UNAVAILABLE: i32 = 5;

/// Returns `true` when `profile` names a private/incognito profile (`"private"`, `"private-*"`,
/// `"private:*"`, or `"subprofile:private:*"`, case-insensitively) that must never be persisted.
pub fn is_private_profile_name(profile: Option<&str>) -> bool {
    let Some(raw) = profile.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    lower == "private"
        || lower.starts_with("private-")
        || lower.starts_with("private:")
        || lower == "subprofile:private"
        || lower.starts_with("subprofile:private:")
}

/// Returns `true` when `host` targets the local desktop browser (`None`, blank, or `"local"`).
pub fn is_local_host_target(host: Option<&str>) -> bool {
    host.map(str::trim)
        .filter(|h| !h.is_empty())
        .is_none_or(|h| h.eq_ignore_ascii_case("local"))
}

/// Reasoning / browsing effort level (wire-compatible with `ferryx_hub_agent::browser_exec::ExecEffort`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BrowserExecEffort {
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "minimal")]
    Minimal,
    #[serde(rename = "low")]
    Low,
    #[default]
    #[serde(rename = "medium")]
    Medium,
    #[serde(rename = "high")]
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    #[serde(rename = "max")]
    Max,
    #[serde(rename = "ultrabrowse")]
    Ultrabrowse,
}

impl BrowserExecEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultrabrowse => "ultrabrowse",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "x-high" | "x_high" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            "ultrabrowse" | "ultra-browse" | "ultra_browse" => Ok(Self::Ultrabrowse),
            other => Err(format!(
                "invalid --effort `{other}`: expected off, minimal, low, medium, high, xhigh, max, or ultrabrowse"
            )),
        }
    }
}

impl fmt::Display for BrowserExecEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution pacing preference (wire-compatible with `ferryx_hub_agent::browser_exec::ExecSpeed`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BrowserExecSpeed {
    #[default]
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "fast")]
    Fast,
    #[serde(rename = "ultrafast")]
    Ultrafast,
}

impl BrowserExecSpeed {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Fast => "fast",
            Self::Ultrafast => "ultrafast",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" => Ok(Self::Default),
            "fast" => Ok(Self::Fast),
            "ultrafast" | "ultra-fast" | "ultra_fast" => Ok(Self::Ultrafast),
            other => Err(format!(
                "invalid --speed `{other}`: expected default, fast, or ultrafast"
            )),
        }
    }
}

impl fmt::Display for BrowserExecSpeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Action guardrail mode (wire-compatible with `ferryx_hub_agent::browser_exec::ExecPermission`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BrowserExecPermission {
    #[serde(rename = "ask")]
    Ask,
    #[default]
    #[serde(rename = "guard")]
    Guard,
    #[serde(rename = "full-access")]
    FullAccess,
}

impl BrowserExecPermission {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Guard => "guard",
            Self::FullAccess => "full-access",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "guard" => Ok(Self::Guard),
            "full-access" | "full_access" | "fullaccess" => Ok(Self::FullAccess),
            other => Err(format!(
                "invalid --permission `{other}`: expected ask, guard, or full-access"
            )),
        }
    }
}

impl fmt::Display for BrowserExecPermission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserExecStatus {
    Queued,
    Running,
    WaitingUser,
    Completed,
    Failed,
    Stopped,
    Archived,
}

impl BrowserExecStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::WaitingUser => "waiting_user",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Archived => "archived",
        }
    }
}

impl fmt::Display for BrowserExecStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserExecTurnStatus {
    Running,
    Completed,
    Failed,
    Interrupted,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecStepRecord {
    pub step_index: u32,
    pub action: String,
    pub summary: String,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecTurnRecord {
    pub turn_id: String,
    pub prompt: String,
    #[serde(default)]
    pub steered: bool,
    pub status: BrowserExecTurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab_id: Option<String>,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<BrowserExecStepRecord>,
}

/// Wire-compatible session record shared with `ferryx_hub_agent::browser_exec::BrowserExecSession`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecSessionRecord {
    pub id: String,
    pub title: String,
    pub status: BrowserExecStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default)]
    pub incognito: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: BrowserExecEffort,
    #[serde(default)]
    pub speed: BrowserExecSpeed,
    #[serde(default)]
    pub permission: BrowserExecPermission,
    #[serde(default = "default_exec_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub save_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab_id: Option<String>,
    #[serde(default)]
    pub turns: Vec<BrowserExecTurnRecord>,
    #[serde(default)]
    pub queued_prompts: VecDeque<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_prompt: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

const fn default_exec_timeout_secs() -> u64 {
    DEFAULT_EXEC_TIMEOUT_SECS
}

const fn default_store_version() -> u32 {
    BROWSER_EXEC_STORE_VERSION
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecStoreData {
    #[serde(default = "default_store_version")]
    pub version: u32,
    #[serde(default = "default_true")]
    pub save_sessions_default: bool,
    #[serde(default)]
    pub sessions: Vec<BrowserExecSessionRecord>,
}

impl Default for BrowserExecStoreData {
    fn default() -> Self {
        Self {
            version: BROWSER_EXEC_STORE_VERSION,
            save_sessions_default: true,
            sessions: Vec::new(),
        }
    }
}

/// Durable local store backed by `<data>/browser/exec-sessions.json` (0600 on Unix).
///
/// Strictly enforces the incognito privacy fence: private/incognito sessions are never persisted.
#[derive(Debug, Clone)]
pub struct LocalBrowserExecStore {
    path: PathBuf,
}

impl LocalBrowserExecStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn default_location() -> Result<Self, String> {
        let base = ferryx_foundation::worktree_naming::data_dir_with_env(|k| std::env::var_os(k))
            .ok_or_else(|| {
                "cannot resolve Ferryx data directory for browser exec sessions".to_owned()
            })?;
        Ok(Self::at(base.join("browser").join("exec-sessions.json")))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<BrowserExecStoreData, String> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BrowserExecStoreData::default());
            }
            Err(err) => {
                return Err(format!(
                    "failed to read browser exec session store {}: {err}",
                    self.path.display()
                ));
            }
        };
        let mut parsed: BrowserExecStoreData = serde_json::from_slice(&bytes).map_err(|err| {
            format!(
                "failed to parse browser exec session store {}: {err}",
                self.path.display()
            )
        })?;
        if parsed.version > BROWSER_EXEC_STORE_VERSION {
            return Err(format!(
                "browser exec session store {} uses newer version {} (max {})",
                self.path.display(),
                parsed.version,
                BROWSER_EXEC_STORE_VERSION
            ));
        }
        parsed
            .sessions
            .retain(|s| !s.incognito && !is_private_profile_name(s.profile.as_deref()));
        Ok(parsed)
    }

    pub fn save(&self, data: &BrowserExecStoreData) -> Result<(), String> {
        let mut sanitized = data.clone();
        sanitized.version = BROWSER_EXEC_STORE_VERSION;
        sanitized.sessions.retain(|s| {
            s.save_session && !s.incognito && !is_private_profile_name(s.profile.as_deref())
        });
        sanitized.sessions.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        let bytes = serde_json::to_vec_pretty(&sanitized)
            .map_err(|err| format!("failed to serialize browser exec session store: {err}"))?;
        write_private_atomically(&self.path, &bytes)
    }

    /// Upserts a non-incognito, saved session into the local store. Incognito, private-profile,
    /// or unsaved sessions are intentionally ignored without touching disk.
    pub fn upsert_session(&self, session: &BrowserExecSessionRecord) -> Result<(), String> {
        if session.incognito
            || !session.save_session
            || is_private_profile_name(session.profile.as_deref())
        {
            return Ok(());
        }
        let mut data = self.load()?;
        match data.sessions.iter_mut().find(|s| s.id == session.id) {
            Some(existing) => *existing = session.clone(),
            None => data.sessions.push(session.clone()),
        }
        self.save(&data)
    }
}

/// Parsed `ferryx-cli browser exec [options] <prompt...>` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserExecCliCommand {
    pub prompt: String,
    pub profile: Option<String>,
    pub incognito: bool,
    pub host: Option<String>,
    pub model: Option<String>,
    pub effort: BrowserExecEffort,
    pub speed: BrowserExecSpeed,
    pub permission: BrowserExecPermission,
    pub timeout_secs: u64,
    pub title: Option<String>,
    pub agent: Option<String>,
    pub save_session: bool,
    pub json: bool,
}

/// Structured CLI execution error with stable wire code and process exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserExecCliError {
    pub code: String,
    pub message: String,
    pub exit_code: i32,
}

impl BrowserExecCliError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, exit_code: i32) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code,
        }
    }

    pub fn format_display(&self, json_output: bool) -> String {
        if json_output {
            serde_json::to_string_pretty(&json!({
                "ok": false,
                "code": self.code,
                "message": self.message,
            }))
            .unwrap_or_else(|_| format!("{}: {}", self.code, self.message))
        } else {
            format!("{}: {}", self.code, self.message)
        }
    }
}

impl fmt::Display for BrowserExecCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Parses timeout durations such as `30s`, `5m`, `1h`, or bare seconds (`90`).
pub fn parse_exec_duration(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("timeout must not be empty; expected e.g. 30s, 5m, or 1h".to_owned());
    }
    let last = trimmed.chars().last();
    let (digits, multiplier) = match last {
        Some('s' | 'S') => (&trimmed[..trimmed.len() - 1], 1u64),
        Some('m' | 'M') => (&trimmed[..trimmed.len() - 1], 60u64),
        Some('h' | 'H') => (&trimmed[..trimmed.len() - 1], 3_600u64),
        _ => (trimmed, 1u64),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid --timeout `{raw}`: expected duration like 30s, 5m, or 1h"
        ));
    }
    let amount: u64 = digits.parse().map_err(|_| {
        format!("invalid --timeout `{raw}`: expected duration like 30s, 5m, or 1h")
    })?;
    if amount == 0 {
        return Err("invalid --timeout: must be at least 1s".to_owned());
    }
    let secs = amount
        .checked_mul(multiplier)
        .ok_or_else(|| format!("invalid --timeout `{raw}`: duration overflow"))?;
    if secs > MAX_EXEC_TIMEOUT_SECS {
        return Err(format!(
            "invalid --timeout `{raw}`: exceeds maximum of 24h ({MAX_EXEC_TIMEOUT_SECS}s)"
        ));
    }
    Ok(secs)
}

/// Parses `ferryx-cli browser exec [options] <prompt...>`; returns `None` for any other
/// `browser` subcommand.
pub fn parse_browser_exec_cli<I, T>(args: I) -> Option<Result<BrowserExecCliCommand, String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|a| a.as_ref().to_string()).collect();
    if args.get(1).map(String::as_str) != Some("browser") {
        return None;
    }

    // Support `browser exec ...`, `browser --host <id> exec ...`, and `browser --host=<id> exec ...`.
    let (leading_host, rest) = if args.get(2).map(String::as_str) == Some("exec") {
        (None, &args[3..])
    } else if args.get(2).map(String::as_str) == Some("--host")
        && args.get(4).map(String::as_str) == Some("exec")
    {
        let raw_host = args.get(3).map(String::as_str).unwrap_or("").trim();
        if raw_host.is_empty() {
            return Some(Err(format!(
                "missing value for --host; {BROWSER_EXEC_CLI_USAGE}"
            )));
        }
        (Some(raw_host.to_owned()), &args[5..])
    } else if let Some(raw_host) = args
        .get(2)
        .and_then(|s| s.strip_prefix("--host="))
        .filter(|_| args.get(3).map(String::as_str) == Some("exec"))
    {
        let trimmed = raw_host.trim();
        if trimmed.is_empty() {
            return Some(Err(format!(
                "missing value for --host; {BROWSER_EXEC_CLI_USAGE}"
            )));
        }
        (Some(trimmed.to_owned()), &args[4..])
    } else {
        return None;
    };

    Some(parse_browser_exec_args(leading_host, rest))
}

fn take_opt_val<'a>(
    args: &'a [String],
    idx: &mut usize,
    flag: &str,
) -> Result<&'a str, String> {
    let val = args
        .get(*idx + 1)
        .map(String::as_str)
        .filter(|v| !v.starts_with("--") && !v.trim().is_empty())
        .ok_or_else(|| format!("missing value for {flag}; {BROWSER_EXEC_CLI_USAGE}"))?;
    *idx += 1;
    Ok(val)
}

fn parse_browser_exec_args(
    leading_host: Option<String>,
    rest: &[String],
) -> Result<BrowserExecCliCommand, String> {
    let mut profile: Option<String> = None;
    let mut incognito = false;
    let mut host = leading_host;
    let mut model: Option<String> = None;
    let mut effort = BrowserExecEffort::default();
    let mut speed = BrowserExecSpeed::default();
    let mut permission = BrowserExecPermission::default();
    let mut timeout_secs = DEFAULT_EXEC_TIMEOUT_SECS;
    let mut title: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut save_session = false;
    let mut json_out = false;
    let mut prompt_words: Vec<String> = Vec::new();
    let mut literal = false;

    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i].as_str();
        if !literal {
            if tok == "--" {
                literal = true;
                i += 1;
                continue;
            }
            if tok == "--incognito" {
                incognito = true;
                i += 1;
                continue;
            }
            if tok == "--save-session" {
                save_session = true;
                i += 1;
                continue;
            }
            if tok == "--json" {
                json_out = true;
                i += 1;
                continue;
            }
            if tok == "--profile" {
                profile = Some(take_opt_val(rest, &mut i, "--profile")?.trim().to_owned());
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--profile=") {
                if val.trim().is_empty() {
                    return Err(format!("missing value for --profile; {BROWSER_EXEC_CLI_USAGE}"));
                }
                profile = Some(val.trim().to_owned());
                i += 1;
                continue;
            }
            if tok == "--host" {
                host = Some(take_opt_val(rest, &mut i, "--host")?.trim().to_owned());
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--host=") {
                if val.trim().is_empty() {
                    return Err(format!("missing value for --host; {BROWSER_EXEC_CLI_USAGE}"));
                }
                host = Some(val.trim().to_owned());
                i += 1;
                continue;
            }
            if tok == "--model" {
                model = Some(take_opt_val(rest, &mut i, "--model")?.trim().to_owned());
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--model=") {
                if val.trim().is_empty() {
                    return Err(format!("missing value for --model; {BROWSER_EXEC_CLI_USAGE}"));
                }
                model = Some(val.trim().to_owned());
                i += 1;
                continue;
            }
            if tok == "--effort" {
                effort = BrowserExecEffort::parse(take_opt_val(rest, &mut i, "--effort")?)?;
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--effort=") {
                effort = BrowserExecEffort::parse(val)?;
                i += 1;
                continue;
            }
            if tok == "--speed" {
                speed = BrowserExecSpeed::parse(take_opt_val(rest, &mut i, "--speed")?)?;
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--speed=") {
                speed = BrowserExecSpeed::parse(val)?;
                i += 1;
                continue;
            }
            if tok == "--permission" {
                permission =
                    BrowserExecPermission::parse(take_opt_val(rest, &mut i, "--permission")?)?;
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--permission=") {
                permission = BrowserExecPermission::parse(val)?;
                i += 1;
                continue;
            }
            if tok == "--timeout" {
                timeout_secs = parse_exec_duration(take_opt_val(rest, &mut i, "--timeout")?)?;
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--timeout=") {
                timeout_secs = parse_exec_duration(val)?;
                i += 1;
                continue;
            }
            if tok == "--title" {
                title = Some(take_opt_val(rest, &mut i, "--title")?.trim().to_owned());
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--title=") {
                if val.trim().is_empty() {
                    return Err(format!("missing value for --title; {BROWSER_EXEC_CLI_USAGE}"));
                }
                title = Some(val.trim().to_owned());
                i += 1;
                continue;
            }
            if tok == "--agent" {
                agent = Some(take_opt_val(rest, &mut i, "--agent")?.trim().to_owned());
                i += 1;
                continue;
            }
            if let Some(val) = tok.strip_prefix("--agent=") {
                if val.trim().is_empty() {
                    return Err(format!("missing value for --agent; {BROWSER_EXEC_CLI_USAGE}"));
                }
                agent = Some(val.trim().to_owned());
                i += 1;
                continue;
            }
            if tok.starts_with('-') && prompt_words.is_empty() {
                return Err(format!(
                    "unknown option `{tok}`; {BROWSER_EXEC_CLI_USAGE}"
                ));
            }
            // Once the first positional prompt word begins, stop parsing flags so words like
            // `--model` or `--json` inside the natural-language prompt stay literal.
            literal = true;
        }
        prompt_words.push(tok.to_owned());
        i += 1;
    }

    if (incognito || is_private_profile_name(profile.as_deref())) && save_session {
        return Err(
            "cannot combine --incognito or a private --profile with --save-session: private sessions are strictly RAM-only and never persisted to disk".to_owned(),
        );
    }

    let prompt = prompt_words.join(" ").trim().to_owned();
    if prompt.is_empty() {
        return Err(format!(
            "missing browser exec prompt; {BROWSER_EXEC_CLI_USAGE}"
        ));
    }

    Ok(BrowserExecCliCommand {
        prompt,
        profile,
        incognito,
        host,
        model,
        effort,
        speed,
        permission,
        timeout_secs,
        title,
        agent,
        save_session,
        json: json_out,
    })
}

const DEFAULT_HUB_TRACKER_ADDR: &str = "127.0.0.1:9119";

fn normalize_hub_base_url(addr: &str) -> Option<String> {
    let trimmed = addr.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    if let Ok(mut parsed) = url::Url::parse(&with_scheme) {
        match parsed.host_str() {
            Some("0.0.0.0") => {
                let _ = parsed.set_host(Some("127.0.0.1"));
            }
            Some("::") | Some("[::]") => {
                let _ = parsed.set_host(Some("[::1]"));
            }
            _ => {}
        }
        return Some(parsed.as_str().trim_end_matches('/').to_owned());
    }
    Some(with_scheme)
}

fn read_tracker_addr_from_hub_config(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let addr = value
        .get("trackerAddr")
        .or_else(|| value.get("tracker_addr"))
        .and_then(Value::as_str)?;
    normalize_hub_base_url(addr)
}

fn resolve_hub_base_url_with(
    env_lookup: impl Fn(&str) -> Option<String>,
    config_candidates: &[PathBuf],
    legacy_port_file: Option<&Path>,
) -> String {
    if let Some(raw) = env_lookup("FERRYX_HUB_URL") {
        if let Some(url) = normalize_hub_base_url(&raw) {
            return url;
        }
    }
    if let Some(raw_port) = env_lookup("FERRYX_HUB_PORT") {
        if let Ok(port) = raw_port.trim().parse::<u16>() {
            if port > 0 {
                return format!("http://127.0.0.1:{port}");
            }
        }
    }
    if let Some(raw_tracker) = env_lookup("FERRYX_HUB_TRACKER_ADDR") {
        if let Some(url) = normalize_hub_base_url(&raw_tracker) {
            return url;
        }
    }
    for path in config_candidates {
        if let Some(url) = read_tracker_addr_from_hub_config(path) {
            return url;
        }
    }
    if let Some(port_file) = legacy_port_file {
        if let Ok(raw) = std::fs::read_to_string(port_file) {
            if let Ok(port) = raw.trim().parse::<u16>() {
                if port > 0 {
                    return format!("http://127.0.0.1:{port}");
                }
            }
        }
    }
    format!("http://{DEFAULT_HUB_TRACKER_ADDR}")
}

/// Resolves the Ferryx Hub HTTP base URL from `FERRYX_HUB_URL`, `FERRYX_HUB_PORT`,
/// `FERRYX_HUB_TRACKER_ADDR`, Hub config (`trackerAddr` / `tracker_addr`), legacy
/// `<data>/hub/http.port`, or the default `http://127.0.0.1:9119` (matching `ipc_supervisor.rs`).
pub fn resolve_hub_base_url() -> Option<String> {
    let mut config_candidates = Vec::new();
    if let Ok(cfg) = std::env::var("FERRYX_HUB_CONFIG") {
        let trimmed = cfg.trim();
        if !trimmed.is_empty() {
            config_candidates.push(PathBuf::from(trimmed));
        }
    }
    if let Some(home) = dirs::home_dir() {
        config_candidates.push(home.join(".ferryx").join("hub").join("config.json"));
    }
    let data_dir = ferryx_foundation::worktree_naming::data_dir_with_env(|k| std::env::var_os(k));
    if let Some(ref dir) = data_dir {
        config_candidates.push(dir.join("hub").join("config.json"));
    }
    let legacy_port = data_dir.map(|d| d.join("hub").join("http.port"));
    Some(resolve_hub_base_url_with(
        |key| std::env::var(key).ok(),
        &config_candidates,
        legacy_port.as_deref(),
    ))
}

/// Resolves an optional bearer token for local Hub HTTP requests (`FERRYX_HUB_TOKEN`).
pub fn resolve_hub_bearer_token() -> Option<String> {
    std::env::var("FERRYX_HUB_TOKEN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Dispatches a parsed `browser exec` command to the Hub HTTP endpoint, syncing non-incognito
/// saved sessions into `store` and returning `(formatted_stdout, exit_code)`.
///
/// Fails closed when `--host` targets a non-local machine and returns [`EXIT_FAILED`] when the
/// session completes with [`BrowserExecStatus::Failed`] while still returning its formatted output.
pub async fn execute_browser_exec_cli_with_status(
    command: &BrowserExecCliCommand,
    store: &LocalBrowserExecStore,
    hub_base_url: Option<&str>,
) -> Result<(String, i32), BrowserExecCliError> {
    if !is_local_host_target(command.host.as_deref()) {
        let remote = command.host.as_deref().unwrap_or("").trim();
        return Err(BrowserExecCliError::new(
            "INVALID_REQUEST",
            format!(
                "remote-host `browser exec` (--host {remote}) is not supported yet; omit --host or use --host local to run against the local browser"
            ),
            EXIT_INVALID,
        ));
    }

    let Some(base_url) = hub_base_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(BrowserExecCliError::new(
            "HUB_UNAVAILABLE",
            "Ferryx Hub browser exec backend is not running. Start the hub with `ferryx-cli hub start` or configure FERRYX_HUB_URL.",
            EXIT_UNAVAILABLE,
        ));
    };

    let effective_incognito =
        command.incognito || is_private_profile_name(command.profile.as_deref());
    let effective_save = if effective_incognito {
        false
    } else if command.save_session {
        true
    } else {
        store
            .load()
            .map(|d| d.save_sessions_default)
            .unwrap_or(true)
    };

    let target_desc = command.host.as_deref().unwrap_or("local");
    let profile_desc = if effective_incognito {
        "incognito"
    } else {
        command.profile.as_deref().unwrap_or("default")
    };
    eprintln!(
        "[browser exec] dispatching to {base_url} (host={target_desc}, profile={profile_desc}, effort={}, speed={}, permission={}, timeout={}s)",
        command.effort, command.speed, command.permission, command.timeout_secs
    );

    let payload = json!({
        "prompt": command.prompt,
        "profile": if effective_incognito { Value::Null } else { json!(command.profile) },
        "incognito": effective_incognito,
        "host": command.host,
        "model": command.model,
        "effort": command.effort,
        "speed": command.speed,
        "permission": command.permission,
        "timeoutSecs": command.timeout_secs,
        "title": command.title,
        "saveSession": effective_save,
        "agentLabel": command.agent,
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(command.timeout_secs.saturating_add(15)))
        .build()
        .map_err(|err| {
            BrowserExecCliError::new(
                "HTTP_CLIENT_ERROR",
                format!("failed to initialize HTTP client: {err}"),
                EXIT_UNAVAILABLE,
            )
        })?;

    let endpoint = format!("{}/api/browser/exec", base_url.trim_end_matches('/'));
    let mut req = client.post(&endpoint).json(&payload);
    if let Some(token) = resolve_hub_bearer_token() {
        req = req.bearer_auth(token);
    }

    let resp = req.send().await.map_err(|err| {
        BrowserExecCliError::new(
            "HUB_UNAVAILABLE",
            format!(
                "Ferryx Hub browser exec backend at {endpoint} is unreachable: {err}. Start the hub with `ferryx-cli hub start`."
            ),
            EXIT_UNAVAILABLE,
        )
    })?;

    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let parsed_err = serde_json::from_str::<Value>(&body_text).ok();
        let code = parsed_err
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| match status.as_u16() {
                400 => "INVALID_REQUEST",
                403 => "FORBIDDEN",
                404 => "NOT_FOUND",
                _ => "HUB_EXEC_FAILED",
            })
            .to_owned();
        let message = parsed_err
            .as_ref()
            .and_then(|v| v.get("message").or_else(|| v.get("error")))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if body_text.trim().is_empty() {
                    format!("hub returned HTTP {}", status.as_u16())
                } else {
                    format!("hub returned HTTP {}: {}", status.as_u16(), body_text.trim())
                }
            });
        let exit_code = match status.as_u16() {
            400 => EXIT_INVALID,
            403 => EXIT_REFUSED,
            404 => EXIT_NOT_FOUND,
            _ => EXIT_UNAVAILABLE,
        };
        return Err(BrowserExecCliError::new(code, message, exit_code));
    }

    let raw_json: Value = serde_json::from_str(&body_text).map_err(|err| {
        BrowserExecCliError::new(
            "INVALID_RESPONSE",
            format!("hub returned invalid JSON for browser exec: {err}"),
            EXIT_UNAVAILABLE,
        )
    })?;
    let session_value = raw_json.get("session").cloned().unwrap_or(raw_json);
    let mut session: BrowserExecSessionRecord =
        serde_json::from_value(session_value).map_err(|err| {
            BrowserExecCliError::new(
                "INVALID_RESPONSE",
                format!("hub returned unexpected browser exec session shape: {err}"),
                EXIT_UNAVAILABLE,
            )
        })?;

    // Enforce incognito/private privacy fence client-side too.
    if effective_incognito
        || session.incognito
        || is_private_profile_name(session.profile.as_deref())
    {
        session.incognito = true;
        session.profile = None;
        session.save_session = false;
    } else if effective_save && session.save_session {
        if let Err(err) = store.upsert_session(&session) {
            eprintln!("[browser exec] warning: failed to cache session locally: {err}");
        }
    }

    eprintln!(
        "[browser exec] session {} finished with status {}",
        session.id, session.status
    );
    let formatted = format_browser_exec_output(&session, command.json)
        .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))?;
    let exit_code = if session.status == BrowserExecStatus::Failed {
        EXIT_FAILED
    } else {
        EXIT_OK
    };
    Ok((formatted, exit_code))
}

/// Dispatches a parsed `browser exec` command to the Hub HTTP endpoint, syncing non-incognito
/// saved sessions into `store` and returning formatted stdout output.
pub async fn execute_browser_exec_cli(
    command: &BrowserExecCliCommand,
    store: &LocalBrowserExecStore,
    hub_base_url: Option<&str>,
) -> Result<String, BrowserExecCliError> {
    execute_browser_exec_cli_with_status(command, store, hub_base_url)
        .await
        .map(|(output, _)| output)
}

/// Formats a [`BrowserExecSessionRecord`] for stdout (JSON or concise human summary).
pub fn format_browser_exec_output(
    session: &BrowserExecSessionRecord,
    json_out: bool,
) -> Result<String, String> {
    if json_out {
        return serde_json::to_string_pretty(&json!({
            "ok": session.status != BrowserExecStatus::Failed,
            "session": session,
        }))
        .map_err(|e| e.to_string());
    }
    let mut lines = vec![
        format!("session: {}", session.id),
        format!("title: {}", session.title),
        format!("status: {}", session.status),
        format!(
            "mode: {}",
            if session.incognito {
                "incognito (unsaved)".to_owned()
            } else {
                format!(
                    "profile={} saved={}",
                    session.profile.as_deref().unwrap_or("default"),
                    session.save_session
                )
            }
        ),
        format!(
            "policy: effort={} speed={} permission={}",
            session.effort, session.speed, session.permission
        ),
    ];
    if let Some(host) = session.host.as_deref() {
        lines.push(format!("host: {host}"));
    }
    if let Some(tab) = session.active_tab_id.as_deref() {
        lines.push(format!("activeTab: {tab}"));
    }
    if let Some(answer) = session.last_answer.as_deref() {
        lines.push(String::new());
        lines.push(answer.to_owned());
    }
    if let Some(err) = session.error.as_deref() {
        lines.push(format!("error: {err}"));
    }
    Ok(lines.join("\n"))
}

/// Entry point matching `browser_sync::run_browser_sync_cli` / `browser_login::run_browser_login_cli`.
pub fn run_browser_exec_cli(command: BrowserExecCliCommand) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    let store = LocalBrowserExecStore::default_location()?;
    let hub_url = resolve_hub_base_url();
    let (output, exit_code) = runtime
        .block_on(execute_browser_exec_cli_with_status(
            &command,
            &store,
            hub_url.as_deref(),
        ))
        .map_err(|err| err.format_display(command.json))?;
    println!("{output}");
    if exit_code != EXIT_OK {
        return Err("browser exec session finished with status failed".to_owned());
    }
    Ok(())
}

/// Full exit-code entry point for `ferryx-cli browser exec ...`.
pub fn run_browser_exec_cli_with_exit(args: &[String]) -> i32 {
    let json_flag = args.iter().any(|a| a == "--json");
    let command = match parse_browser_exec_cli(args) {
        Some(Ok(cmd)) => cmd,
        Some(Err(msg)) => {
            let err = BrowserExecCliError::new("INVALID_REQUEST", msg, EXIT_INVALID);
            if json_flag {
                println!("{}", err.format_display(true));
            } else {
                eprintln!("{}", err.format_display(false));
            }
            return EXIT_INVALID;
        }
        None => {
            eprintln!("{BROWSER_EXEC_CLI_USAGE}");
            return EXIT_INVALID;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let cli_err = BrowserExecCliError::new("INTERNAL_ERROR", err.to_string(), EXIT_UNAVAILABLE);
            if command.json {
                println!("{}", cli_err.format_display(true));
            } else {
                eprintln!("{}", cli_err.format_display(false));
            }
            return EXIT_UNAVAILABLE;
        }
    };
    let store = match LocalBrowserExecStore::default_location() {
        Ok(store) => store,
        Err(msg) => {
            let cli_err = BrowserExecCliError::new("IO_ERROR", msg, EXIT_UNAVAILABLE);
            if command.json {
                println!("{}", cli_err.format_display(true));
            } else {
                eprintln!("{}", cli_err.format_display(false));
            }
            return EXIT_UNAVAILABLE;
        }
    };
    let hub_url = resolve_hub_base_url();
    match runtime.block_on(execute_browser_exec_cli_with_status(
        &command,
        &store,
        hub_url.as_deref(),
    )) {
        Ok((output, exit_code)) => {
            println!("{output}");
            exit_code
        }
        Err(err) => {
            if command.json {
                println!("{}", err.format_display(true));
            } else {
                eprintln!("{}", err.format_display(false));
            }
            err.exit_code
        }
    }
}

pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn write_private_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "browser exec session store path has no parent directory".to_owned())?;
    if !parent.is_dir() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(parent).map_err(|err| {
            format!(
                "failed to create browser exec session directory {}: {err}",
                parent.display()
            )
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }

    let tmp_path = parent.join(format!(
        ".exec-sessions.json.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .map_err(|err| format!("failed to create temp store {}: {err}", tmp_path.display()))?;
        file.write_all(bytes)
            .map_err(|err| format!("failed to write temp store {}: {err}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|err| format!("failed to sync temp store {}: {err}", tmp_path.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("failed to chmod temp store {}: {err}", tmp_path.display()))?;
    }
    std::fs::rename(&tmp_path, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp_path);
        format!(
            "failed to replace browser exec store {}: {err}",
            path.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};

    #[test]
    fn parse_exec_duration_handles_s_m_h_and_rejects_invalid() {
        assert_eq!(parse_exec_duration("30s").unwrap(), 30);
        assert_eq!(parse_exec_duration("5m").unwrap(), 300);
        assert_eq!(parse_exec_duration("1h").unwrap(), 3_600);
        assert_eq!(parse_exec_duration("45").unwrap(), 45);
        assert_eq!(parse_exec_duration("2H").unwrap(), 7_200);

        for bad in ["", "0", "0s", "0m", "-5s", "5d", "abc", "25h", "10m5s"] {
            assert!(
                parse_exec_duration(bad).is_err(),
                "`{bad}` must be rejected"
            );
        }
    }

    #[test]
    fn parse_browser_exec_cli_parses_all_flags_and_rejects_invalid_combinations() {
        assert!(parse_browser_exec_cli(["ferryx-cli", "browser", "list"]).is_none());

        let parsed = parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "exec",
            "--profile",
            "work",
            "--host",
            "studio",
            "--model",
            "claude-opus",
            "--effort",
            "ultrabrowse",
            "--speed",
            "ultrafast",
            "--permission",
            "full-access",
            "--timeout",
            "5m",
            "--title",
            "Release Audit",
            "--agent",
            "qa-runner",
            "--save-session",
            "--json",
            "Check",
            "the",
            "latest",
            "release",
        ])
        .unwrap()
        .unwrap();

        assert_eq!(parsed.prompt, "Check the latest release");
        assert_eq!(parsed.profile.as_deref(), Some("work"));
        assert!(!parsed.incognito);
        assert_eq!(parsed.host.as_deref(), Some("studio"));
        assert_eq!(parsed.model.as_deref(), Some("claude-opus"));
        assert_eq!(parsed.effort, BrowserExecEffort::Ultrabrowse);
        assert_eq!(parsed.speed, BrowserExecSpeed::Ultrafast);
        assert_eq!(parsed.permission, BrowserExecPermission::FullAccess);
        assert_eq!(parsed.timeout_secs, 300);
        assert_eq!(parsed.title.as_deref(), Some("Release Audit"));
        assert_eq!(parsed.agent.as_deref(), Some("qa-runner"));
        assert!(parsed.save_session);
        assert!(parsed.json);

        // Supports leading `--host` rewrite from `ferryx-cli <host> browser exec ...` and `--`.
        let leading = parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "--host",
            "air",
            "exec",
            "--incognito",
            "--effort=xhigh",
            "--speed=fast",
            "--permission=ask",
            "--timeout=30s",
            "--",
            "--weird-literal-prompt",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(leading.host.as_deref(), Some("air"));
        assert!(leading.incognito);
        assert_eq!(leading.effort, BrowserExecEffort::XHigh);
        assert_eq!(leading.speed, BrowserExecSpeed::Fast);
        assert_eq!(leading.permission, BrowserExecPermission::Ask);
        assert_eq!(leading.timeout_secs, 30);
        assert_eq!(leading.prompt, "--weird-literal-prompt");

        // Incognito + --save-session must be rejected.
        assert!(parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "exec",
            "--incognito",
            "--save-session",
            "secret"
        ])
        .unwrap()
        .is_err());

        // Missing prompt, unknown option, bad effort/speed/permission rejected.
        assert!(parse_browser_exec_cli(["ferryx-cli", "browser", "exec"])
            .unwrap()
            .is_err());
        assert!(parse_browser_exec_cli(["ferryx-cli", "browser", "exec", "--bogus", "hi"])
            .unwrap()
            .is_err());
        assert!(parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "exec",
            "--effort",
            "turbo",
            "hi"
        ])
        .unwrap()
        .is_err());
        assert!(parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "exec",
            "--permission",
            "sudo",
            "hi"
        ])
        .unwrap()
        .is_err());

        // Accepts `--host=<id>` before `exec` and stops flag parsing at the first positional prompt word.
        let eq_host = parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "--host=studio-mac",
            "exec",
            "--profile",
            "work",
            "search",
            "for",
            "--model",
            "foo",
            "--json",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(eq_host.host.as_deref(), Some("studio-mac"));
        assert_eq!(eq_host.profile.as_deref(), Some("work"));
        assert_eq!(eq_host.model, None);
        assert!(!eq_host.json);
        assert_eq!(eq_host.prompt, "search for --model foo --json");
    }

    #[test]
    fn resolve_hub_base_url_checks_env_tracker_addr_hub_config_and_defaults_to_9119() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        std::fs::write(&cfg_path, r#"{"trackerAddr":"0.0.0.0:9220"}"#).unwrap();

        // Default when no env or config exists matches ipc_supervisor.rs (127.0.0.1:9119).
        assert_eq!(
            resolve_hub_base_url_with(|_| None, &[], None),
            "http://127.0.0.1:9119"
        );
        // Reads Hub config trackerAddr and normalizes 0.0.0.0 -> 127.0.0.1.
        assert_eq!(
            resolve_hub_base_url_with(|_| None, std::slice::from_ref(&cfg_path), None),
            "http://127.0.0.1:9220"
        );
        // FERRYX_HUB_TRACKER_ADDR overrides hub config.
        assert_eq!(
            resolve_hub_base_url_with(
                |k| (k == "FERRYX_HUB_TRACKER_ADDR").then(|| "127.0.0.1:9333".into()),
                std::slice::from_ref(&cfg_path),
                None,
            ),
            "http://127.0.0.1:9333"
        );
        // FERRYX_HUB_PORT overrides FERRYX_HUB_TRACKER_ADDR.
        assert_eq!(
            resolve_hub_base_url_with(
                |k| match k {
                    "FERRYX_HUB_PORT" => Some("9444".into()),
                    "FERRYX_HUB_TRACKER_ADDR" => Some("127.0.0.1:9333".into()),
                    _ => None,
                },
                &[],
                None,
            ),
            "http://127.0.0.1:9444"
        );
        // FERRYX_HUB_URL takes highest priority.
        assert_eq!(
            resolve_hub_base_url_with(
                |k| match k {
                    "FERRYX_HUB_URL" => Some("http://127.0.0.1:9555/".into()),
                    "FERRYX_HUB_PORT" => Some("9444".into()),
                    _ => None,
                },
                &[],
                None,
            ),
            "http://127.0.0.1:9555"
        );
    }

    #[tokio::test]
    async fn execute_browser_exec_dispatches_to_hub_persists_saved_and_keeps_incognito_off_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBrowserExecStore::at(dir.path().join("browser").join("exec-sessions.json"));

        // Without hub URL, reports HUB_UNAVAILABLE cleanly.
        let cmd = parse_browser_exec_cli(["ferryx-cli", "browser", "exec", "--json", "check page"])
            .unwrap()
            .unwrap();
        let offline = execute_browser_exec_cli(&cmd, &store, None)
            .await
            .unwrap_err();
        assert_eq!(offline.code, "HUB_UNAVAILABLE");
        assert_eq!(offline.exit_code, EXIT_UNAVAILABLE);

        // Spin up mock Hub HTTP server.
        let app = Router::new().route(
            "/api/browser/exec",
            post(|Json(body): Json<Value>| async move {
                let incognito = body["incognito"].as_bool().unwrap_or(false);
                let save = !incognito && body["saveSession"].as_bool().unwrap_or(false);
                let prompt = body["prompt"].as_str().unwrap_or("").to_owned();
                let now = now_unix_ms();
                Json(json!({
                    "session": {
                        "id": if incognito { "bses_private_1" } else { "bses_saved_1" },
                        "title": prompt,
                        "status": "completed",
                        "profile": if incognito { Value::Null } else { body["profile"].clone() },
                        "incognito": incognito,
                        "host": body["host"],
                        "model": body["model"],
                        "effort": body["effort"],
                        "speed": body["speed"],
                        "permission": body["permission"],
                        "timeoutSecs": body["timeoutSecs"],
                        "saveSession": save,
                        "activeTabId": "tab-9",
                        "turns": [],
                        "queuedPrompts": [],
                        "createdAtMs": now,
                        "updatedAtMs": now,
                        "lastAnswer": "Verified page ok"
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let saved_cmd = parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "exec",
            "--profile",
            "ops",
            "--save-session",
            "--json",
            "Verify status page",
        ])
        .unwrap()
        .unwrap();
        let out = execute_browser_exec_cli(&saved_cmd, &store, Some(&base_url))
            .await
            .unwrap();
        let parsed_out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed_out["ok"], true);
        assert_eq!(parsed_out["session"]["id"], "bses_saved_1");
        assert_eq!(parsed_out["session"]["lastAnswer"], "Verified page ok");

        // Saved session is cached locally on disk.
        let loaded = store.load().unwrap();
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.sessions[0].id, "bses_saved_1");

        // Incognito run succeeds over HTTP but is NEVER persisted to disk.
        let incog_cmd = parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "exec",
            "--incognito",
            "Private lookup",
        ])
        .unwrap()
        .unwrap();
        let incog_out = execute_browser_exec_cli(&incog_cmd, &store, Some(&base_url))
            .await
            .unwrap();
        assert!(incog_out.contains("bses_private_1"));
        assert!(incog_out.contains("incognito (unsaved)"));
        let disk_text = std::fs::read_to_string(store.path()).unwrap();
        assert!(!disk_text.contains("bses_private_1"));
        assert!(!disk_text.contains("Private lookup"));

        server.abort();
    }

    #[tokio::test]
    async fn cli_enforces_private_profile_fence_remote_host_refusal_and_failed_exit_code() {
        // 1. `--profile private --save-session` (and private-* / private:*) rejected at parse time.
        for bad_profile in ["private", "Private", "private-qa", "private:1"] {
            assert!(
                parse_browser_exec_cli([
                    "ferryx-cli",
                    "browser",
                    "exec",
                    "--profile",
                    bad_profile,
                    "--save-session",
                    "secret task"
                ])
                .unwrap()
                .is_err(),
                "`--profile {bad_profile} --save-session` must be rejected"
            );
        }

        // 2. LocalBrowserExecStore::{upsert_session, save, load} strip private profiles.
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBrowserExecStore::at(dir.path().join("browser").join("exec-sessions.json"));
        let now = now_unix_ms();
        let make_rec = |id: &str, profile: Option<&str>| BrowserExecSessionRecord {
            id: id.to_owned(),
            title: id.to_owned(),
            status: BrowserExecStatus::Completed,
            profile: profile.map(str::to_owned),
            incognito: false,
            host: None,
            model: None,
            effort: BrowserExecEffort::Medium,
            speed: BrowserExecSpeed::Default,
            permission: BrowserExecPermission::Guard,
            timeout_secs: DEFAULT_EXEC_TIMEOUT_SECS,
            save_session: true,
            agent_label: None,
            active_tab_id: None,
            turns: Vec::new(),
            queued_prompts: VecDeque::new(),
            steer_prompt: None,
            created_at_ms: now,
            updated_at_ms: now,
            last_answer: None,
            error: None,
        };
        store
            .upsert_session(&make_rec("bses_priv_upsert", Some("Private")))
            .unwrap();
        assert!(!store.path().exists());

        store
            .save(&BrowserExecStoreData {
                version: BROWSER_EXEC_STORE_VERSION,
                save_sessions_default: true,
                sessions: vec![
                    make_rec("bses_ok_save", Some("work")),
                    make_rec("bses_priv_save", Some("private-1")),
                ],
            })
            .unwrap();
        let raw_disk = std::fs::read_to_string(store.path()).unwrap();
        assert!(raw_disk.contains("bses_ok_save"));
        assert!(!raw_disk.contains("bses_priv_save"));

        // Hand-edited private profile record on disk is stripped on load.
        std::fs::write(
            store.path(),
            serde_json::to_vec(&BrowserExecStoreData {
                version: BROWSER_EXEC_STORE_VERSION,
                save_sessions_default: true,
                sessions: vec![
                    make_rec("bses_ok_load", Some("work")),
                    make_rec("bses_priv_load", Some("private:secret")),
                ],
            })
            .unwrap(),
        )
        .unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.sessions[0].id, "bses_ok_load");

        // 3. Non-local --host fails closed with EXIT_INVALID before touching Hub.
        let remote_cmd = parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "exec",
            "--host",
            "studio-mac",
            "check remote page",
        ])
        .unwrap()
        .unwrap();
        let remote_err = execute_browser_exec_cli_with_status(&remote_cmd, &store, None)
            .await
            .unwrap_err();
        assert_eq!(remote_err.code, "INVALID_REQUEST");
        assert_eq!(remote_err.exit_code, EXIT_INVALID);
        assert!(remote_err.message.contains("not supported"));

        // 4. Failed session still renders output (with ok:false) and returns non-zero EXIT_FAILED.
        let app = Router::new().route(
            "/api/browser/exec",
            post(|Json(body): Json<Value>| async move {
                let now = now_unix_ms();
                Json(json!({
                    "ok": false,
                    "session": {
                        "id": "bses_failed_1",
                        "title": body["prompt"].as_str().unwrap_or("fail"),
                        "status": "failed",
                        "profile": body["profile"],
                        "incognito": body["incognito"],
                        "host": body["host"],
                        "effort": body["effort"],
                        "speed": body["speed"],
                        "permission": body["permission"],
                        "timeoutSecs": body["timeoutSecs"],
                        "saveSession": false,
                        "turns": [],
                        "queuedPrompts": [],
                        "createdAtMs": now,
                        "updatedAtMs": now,
                        "error": "bridge rejected navigation"
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let fail_json_cmd = parse_browser_exec_cli([
            "ferryx-cli",
            "browser",
            "exec",
            "--json",
            "trigger failure",
        ])
        .unwrap()
        .unwrap();
        let (json_out, exit_code) =
            execute_browser_exec_cli_with_status(&fail_json_cmd, &store, Some(&base_url))
                .await
                .unwrap();
        assert_eq!(exit_code, EXIT_FAILED);
        let parsed: Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["session"]["status"], "failed");
        assert_eq!(parsed["session"]["error"], "bridge rejected navigation");

        let fail_human_cmd =
            parse_browser_exec_cli(["ferryx-cli", "browser", "exec", "trigger failure"])
                .unwrap()
                .unwrap();
        let (human_out, human_exit) =
            execute_browser_exec_cli_with_status(&fail_human_cmd, &store, Some(&base_url))
                .await
                .unwrap();
        assert_eq!(human_exit, EXIT_FAILED);
        assert!(human_out.contains("status: failed"));
        assert!(human_out.contains("error: bridge rejected navigation"));

        server.abort();
    }
}
