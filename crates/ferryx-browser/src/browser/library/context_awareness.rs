//! Local Context Awareness store (`<data>/browser/context.sqlite`) and opt-in settings
//! (`<data>/browser/context-settings.json`).
//!
//! Security & privacy invariants:
//! - Strictly opt-in: [`ContextAwarenessSettings::default`] has `enabled = false`, and
//!   [`ContextAwarenessStore::record_capture`] hard-refuses every write while disabled.
//! - Private browsing is never captured: `profile_id == "private"` (case-insensitive) is
//!   hard-refused.
//! - Non-`http(s)` URLs (`about:`, `file:`, `chrome:`, `data:`, `javascript:`, etc.) are
//!   hard-refused.
//! - Excluded domains (exact or subdomain) and excluded apps (case-insensitive) are hard-refused.
//! - Every stored URL, title, summary, and content body is passed through
//!   [`crate::browser::agent::redact`] plus password-assignment redaction before persisting, and
//!   `content_text` is bounded to 64 KiB.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::browser::agent::redact;
use super::history::{history_guid, HistoryError, HistoryStore};

const DB_FILE_NAME: &str = "context.sqlite";
const SETTINGS_FILE_NAME: &str = "context-settings.json";
const SCHEMA_VERSION: i64 = 1;

/// Default capture retention period in days.
pub const DEFAULT_RETENTION_DAYS: u32 = 30;
/// Maximum byte length persisted for [`ContextCapture::content_text`] (64 KiB).
pub const MAX_CONTENT_TEXT_BYTES: usize = 64 * 1024;
const MAX_TITLE_BYTES: usize = 1024;
const MAX_SUMMARY_BYTES: usize = 4096;
const MAX_SEARCH_LIMIT: usize = 1_000;
const ID_BATCH_SIZE: usize = 500;
const MS_PER_DAY: i64 = 86_400_000;

/// Redacts explicit inline secret/password assignments (`password=foo`, `"db_password": "bar"`,
/// `'api_key': 'baz'`, `client_secret=qux`, `access_token=...`, `private_key=...`, etc.)
/// without mangling normal prose such as "Reset your password in settings".
static SECRET_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:["'])?([a-zA-Z0-9_.-]*(?:password|passwd|pwd|passphrase|secret|api[_-]?key|access[_-]?token|private[_-]?key)[a-zA-Z0-9_.-]*)(?:["'])?\s*[:=]\s*(?:"[^"\r\n]+"|'[^'\r\n]+'|[^\s,;}\]]+)"#,
    )
    .expect("valid secret assignment pattern")
});

/// Redacts explicit `Authorization: Basic ...` / `Proxy-Authorization: Basic ...` headers.
static BASIC_AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b((?:proxy-)?authorization\s*:\s*basic)\s+[A-Za-z0-9+/=]{4,}")
        .expect("valid basic auth header pattern")
});

/// Redacts standalone `Basic <base64>` credentials when the token looks like Base64 credentials
/// (never mangling prose like "Basic settings").
static BASIC_AUTH_STANDALONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(Basic)\s+([A-Za-z0-9+/]{8,}={0,2})\b")
        .expect("valid standalone basic auth pattern")
});

/// Redacts full PEM private key blocks (`-----BEGIN ... PRIVATE KEY----- ... -----END ...-----`).
static PEM_PRIVATE_KEY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
    )
    .expect("valid PEM private key block pattern")
});

/// Redacts truncated PEM private key headers + body if clipped before the END marker.
static PEM_PRIVATE_KEY_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\sA-Za-z0-9+/=]+")
        .expect("valid PEM private key header pattern")
});

/// Redacts inline credentialed URLs (`scheme://user:pass@host`) embedded inside body text.
static URL_USERINFO_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([a-zA-Z][a-zA-Z0-9+.-]*://)([^\s/@:]+):([^\s/@]+)@")
        .expect("valid URL userinfo pattern")
});

fn looks_like_basic_b64(token: &str) -> bool {
    if token.contains('=') || token.contains('+') || token.contains('/') {
        return true;
    }
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_lower = token.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper_after_first = token.bytes().skip(1).any(|b| b.is_ascii_uppercase());
    has_digit || (has_lower && has_upper_after_first)
}

fn is_private_profile_id(profile_id: &str) -> bool {
    let lower = profile_id.trim().to_ascii_lowercase();
    lower == "private"
        || lower.starts_with("private-")
        || lower == "subprofile:private"
        || lower.starts_with("subprofile:private:")
}

fn history_url_allowed(raw_url: &str, settings: &ContextAwarenessSettings) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    !settings.is_domain_excluded(host)
}

/// Origin of a context capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureSource {
    Browser,
    App,
}

impl CaptureSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::App => "app",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "browser" => Some(Self::Browser),
            "app" => Some(Self::App),
            _ => None,
        }
    }
}

impl fmt::Display for CaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CaptureSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_str_opt(s)
            .ok_or_else(|| format!("invalid capture source `{s}`: expected `browser` or `app`"))
    }
}

/// One persisted context capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextCapture {
    /// Capture identifier (`cap_<uuid>`).
    pub id: String,
    pub source: CaptureSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub title: String,
    pub summary: String,
    pub content_text: String,
    /// Milliseconds since the Unix epoch.
    pub captured_at_ms: i64,
    pub profile_id: String,
}

/// Caller-supplied capture fields passed to [`ContextAwarenessStore::record_capture`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextCaptureInput {
    pub source: CaptureSource,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub app_name: Option<String>,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    pub content_text: String,
    /// Milliseconds since the Unix epoch.
    pub captured_at_ms: i64,
    pub profile_id: String,
}

/// Compact search/timeline hit returned by [`ContextAwarenessStore::search`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSearchHit {
    pub id: String,
    pub source: CaptureSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub title: String,
    pub summary: String,
    pub snippet: String,
    pub captured_at_ms: i64,
    pub profile_id: String,
    /// FTS5 BM25 rank (more negative is a stronger match); `0.0` for timeline queries.
    pub rank: f64,
}

/// Why [`ContextAwarenessStore::record_capture`] refused to persist a capture.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaptureRefusal {
    #[error("context awareness is disabled (opt-in required)")]
    Disabled,
    #[error("private browsing profiles are never captured")]
    PrivateProfile,
    #[error("only http(s) URLs may be captured")]
    NonHttpUrl,
    #[error("domain `{0}` is excluded from context awareness")]
    ExcludedDomain(String),
    #[error("app `{0}` is excluded from context awareness")]
    ExcludedApp(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ContextAwarenessError {
    #[error("capture refused: {0}")]
    Refused(#[from] CaptureRefusal),
    #[error("context awareness sql: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("context awareness io: {0}")]
    Io(#[from] std::io::Error),
    #[error("context awareness json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("context awareness history: {0}")]
    History(#[from] HistoryError),
    #[error("invalid setting: {0}")]
    InvalidSetting(String),
}

impl From<ContextAwarenessError> for IpcError {
    fn from(error: ContextAwarenessError) -> Self {
        let code = match &error {
            ContextAwarenessError::Refused(_) => IpcErrorCode::Custom("CONTEXT_CAPTURE_REFUSED".into()),
            ContextAwarenessError::InvalidSetting(_) => IpcErrorCode::InvalidArgument,
            ContextAwarenessError::Io(_) => IpcErrorCode::IoError,
            ContextAwarenessError::Sql(_)
            | ContextAwarenessError::Json(_)
            | ContextAwarenessError::History(_) => IpcErrorCode::InternalError,
        };
        IpcError::new(code, error.to_string())
    }
}

fn default_retention_days() -> u32 {
    DEFAULT_RETENTION_DAYS
}

/// User-controlled opt-in settings persisted at `<data>/browser/context-settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextAwarenessSettings {
    /// Strictly opt-in: defaults to `false`.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub excluded_domains: Vec<String>,
    #[serde(default)]
    pub excluded_apps: Vec<String>,
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
}

impl Default for ContextAwarenessSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            excluded_domains: Vec::new(),
            excluded_apps: Vec::new(),
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

impl ContextAwarenessSettings {
    /// `<data>/browser/context-settings.json`.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join(SETTINGS_FILE_NAME)
    }

    /// Loads settings from `path`, returning `Default::default()` (opt-in disabled) if the file
    /// does not exist yet.
    pub fn load(path: &Path) -> Result<Self, ContextAwarenessError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let mut parsed: Self = serde_json::from_str(&raw)?;
                parsed.normalize_in_place();
                Ok(parsed)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(ContextAwarenessError::Io(err)),
        }
    }

    /// Atomically persists settings to `path`.
    pub fn save(&self, path: &Path) -> Result<(), ContextAwarenessError> {
        let mut normalized = self.clone();
        normalized.normalize_in_place();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let payload = serde_json::to_string_pretty(&normalized)?;
        let temp_name = format!(
            ".{}.tmp.{}.{}",
            SETTINGS_FILE_NAME,
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let temp_path = path.with_file_name(temp_name);
        std::fs::write(&temp_path, payload)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(err) = std::fs::rename(&temp_path, path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(ContextAwarenessError::Io(err));
        }
        Ok(())
    }

    fn normalize_in_place(&mut self) {
        let mut seen_domains = HashSet::new();
        let mut domains = Vec::new();
        for raw in &self.excluded_domains {
            if let Some(norm) = normalize_domain(raw) {
                if seen_domains.insert(norm.clone()) {
                    domains.push(norm);
                }
            }
        }
        self.excluded_domains = domains;

        let mut seen_apps = HashSet::new();
        let mut apps = Vec::new();
        for raw in &self.excluded_apps {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if seen_apps.insert(key) {
                apps.push(trimmed.to_owned());
            }
        }
        self.excluded_apps = apps;
    }

    /// Adds a domain to `excluded_domains`. Returns `Ok(true)` if newly added, `Ok(false)` if
    /// already present.
    pub fn add_excluded_domain(&mut self, domain: &str) -> Result<bool, ContextAwarenessError> {
        let normalized = normalize_domain(domain).ok_or_else(|| {
            ContextAwarenessError::InvalidSetting(format!("invalid domain `{domain}`"))
        })?;
        if self
            .excluded_domains
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&normalized))
        {
            return Ok(false);
        }
        self.excluded_domains.push(normalized);
        Ok(true)
    }

    /// Adds an app name to `excluded_apps`. Returns `Ok(true)` if newly added, `Ok(false)` if
    /// already present.
    pub fn add_excluded_app(&mut self, app: &str) -> Result<bool, ContextAwarenessError> {
        let trimmed = app.trim();
        if trimmed.is_empty() {
            return Err(ContextAwarenessError::InvalidSetting(
                "app name cannot be empty".into(),
            ));
        }
        if self
            .excluded_apps
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            return Ok(false);
        }
        self.excluded_apps.push(trimmed.to_owned());
        Ok(true)
    }

    /// True when `host_or_url` matches any entry in `excluded_domains` (exact or subdomain).
    pub fn is_domain_excluded(&self, host_or_url: &str) -> bool {
        let host = if host_or_url.contains("://") {
            match url::Url::parse(host_or_url.trim()) {
                Ok(parsed) => match parsed.host_str() {
                    Some(h) => h.trim_matches('.').to_ascii_lowercase(),
                    None => return false,
                },
                Err(_) => return false,
            }
        } else {
            host_or_url.trim().trim_matches('.').to_ascii_lowercase()
        };
        if host.is_empty() {
            return false;
        }
        self.excluded_domains.iter().any(|entry| {
            let Some(excl) = normalize_domain(entry) else {
                return false;
            };
            host == excl || host.ends_with(&format!(".{excl}"))
        })
    }

    /// True when `app_name` matches any entry in `excluded_apps` (case-insensitive).
    pub fn is_app_excluded(&self, app_name: &str) -> bool {
        let candidate = app_name.trim();
        if candidate.is_empty() {
            return false;
        }
        self.excluded_apps
            .iter()
            .any(|entry| entry.trim().eq_ignore_ascii_case(candidate))
    }
}

/// Normalizes a domain pattern (or URL) to a lowercase bare host without leading/trailing dots.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        url::Url::parse(trimmed)
            .ok()?
            .host_str()?
            .to_owned()
    } else {
        trimmed
            .trim_start_matches("*.")
            .trim_matches('.')
            .to_owned()
    };
    let lower = candidate.trim().trim_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || lower.contains(char::is_whitespace)
        || lower.contains('/')
        || lower.contains('\\')
        || lower.contains(':')
        || lower.contains('@')
    {
        return None;
    }
    Some(lower)
}

/// Truncates `text` to at most `max_bytes` bytes without splitting a UTF-8 codepoint.
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Redacts credentials, tokens, Basic auth, PEM private keys, inline URL userinfo, and
/// secret/password assignments before persisting or returning text.
pub fn redact_capture_text(text: &str) -> String {
    let pem_block = PEM_PRIVATE_KEY_BLOCK.replace_all(text, redact::REDACTED);
    let pem_redacted = PEM_PRIVATE_KEY_HEADER.replace_all(&pem_block, redact::REDACTED);
    let url_redacted = URL_USERINFO_PATTERN.replace_all(&pem_redacted, |caps: &regex::Captures<'_>| {
        format!("{}{}@", &caps[1], redact::REDACTED)
    });
    let basic_hdr = BASIC_AUTH_HEADER.replace_all(&url_redacted, |caps: &regex::Captures<'_>| {
        format!("{} {}", &caps[1], redact::REDACTED)
    });
    let basic_redacted = BASIC_AUTH_STANDALONE.replace_all(&basic_hdr, |caps: &regex::Captures<'_>| {
        if looks_like_basic_b64(&caps[2]) {
            format!("{} {}", &caps[1], redact::REDACTED)
        } else {
            caps[0].to_owned()
        }
    });
    let pw_redacted = SECRET_ASSIGNMENT.replace_all(&basic_redacted, |caps: &regex::Captures<'_>| {
        format!("{}={}", &caps[1], redact::REDACTED)
    });
    redact::redact_text(&pw_redacted).into_owned()
}

fn escape_like(term: &str) -> String {
    term.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn build_fts5_query(query: &str) -> Option<String> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .filter(|term| !term.contains('\0') && term.chars().any(char::is_alphanumeric))
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

fn default_snippet(summary: &str, content_text: &str) -> String {
    let source = if !summary.trim().is_empty() {
        summary.trim()
    } else {
        content_text.trim()
    };
    let collapsed: String = source.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 240 {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(237).collect();
        out.push_str("...");
        out
    }
}

pub struct ContextAwarenessStore {
    conn: Connection,
}

impl ContextAwarenessStore {
    /// `<data>/browser/context.sqlite`.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join(DB_FILE_NAME)
    }

    pub fn open(path: &Path) -> Result<Self, ContextAwarenessError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Self::with_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self, ContextAwarenessError> {
        Self::with_connection(Connection::open_in_memory()?)
    }

    fn with_connection(conn: Connection) -> Result<Self, ContextAwarenessError> {
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;",
        )?;
        let mut store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<(), ContextAwarenessError> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if version < 1 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS captures (
                     seq INTEGER PRIMARY KEY,
                     id TEXT NOT NULL UNIQUE,
                     source TEXT NOT NULL,
                     url TEXT,
                     app_name TEXT,
                     title TEXT NOT NULL,
                     summary TEXT NOT NULL,
                     content_text TEXT NOT NULL,
                     captured_at_ms INTEGER NOT NULL,
                     profile_id TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS captures_by_time
                     ON captures(captured_at_ms DESC, seq DESC);
                 CREATE INDEX IF NOT EXISTS captures_by_source_time
                     ON captures(source, captured_at_ms DESC, seq DESC);
                 CREATE VIRTUAL TABLE IF NOT EXISTS captures_fts USING fts5(
                     title,
                     url,
                     summary,
                     content_text,
                     content='captures',
                     content_rowid='seq'
                 );
                 CREATE TRIGGER IF NOT EXISTS captures_fts_ai AFTER INSERT ON captures BEGIN
                     INSERT INTO captures_fts(rowid, title, url, summary, content_text)
                     VALUES (new.seq, new.title, new.url, new.summary, new.content_text);
                 END;
                 CREATE TRIGGER IF NOT EXISTS captures_fts_ad AFTER DELETE ON captures BEGIN
                     INSERT INTO captures_fts(captures_fts, rowid, title, url, summary, content_text)
                     VALUES ('delete', old.seq, old.title, old.url, old.summary, old.content_text);
                 END;
                 CREATE TRIGGER IF NOT EXISTS captures_fts_au
                 AFTER UPDATE OF title, url, summary, content_text ON captures BEGIN
                     INSERT INTO captures_fts(captures_fts, rowid, title, url, summary, content_text)
                     VALUES ('delete', old.seq, old.title, old.url, old.summary, old.content_text);
                     INSERT INTO captures_fts(rowid, title, url, summary, content_text)
                     VALUES (new.seq, new.title, new.url, new.summary, new.content_text);
                 END;",
            )?;
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    /// Validates privacy/opt-in rules, redacts secrets, bounds `content_text` to 64 KiB, and
    /// persists one capture.
    pub fn record_capture(
        &mut self,
        settings: &ContextAwarenessSettings,
        input: ContextCaptureInput,
    ) -> Result<ContextCapture, ContextAwarenessError> {
        // 1. Strictly opt-in.
        if !settings.enabled {
            return Err(ContextAwarenessError::Refused(CaptureRefusal::Disabled));
        }

        // 2. Private profiles (including `subprofile:private:*`) are never captured.
        let profile_trimmed = input.profile_id.trim();
        if is_private_profile_id(profile_trimmed) {
            return Err(ContextAwarenessError::Refused(
                CaptureRefusal::PrivateProfile,
            ));
        }
        let profile_id = if profile_trimmed.is_empty() {
            "default".to_owned()
        } else {
            profile_trimmed.to_owned()
        };

        // 3. Excluded apps are refused.
        let app_name = input
            .app_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(app) = app_name.as_deref() {
            if settings.is_app_excluded(app) {
                return Err(ContextAwarenessError::Refused(CaptureRefusal::ExcludedApp(
                    app.to_owned(),
                )));
            }
        }

        // 4. URL validation (http(s) only) and excluded-domain enforcement.
        let raw_url = input
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let redacted_url = match (input.source, raw_url) {
            (CaptureSource::Browser, None) => {
                return Err(ContextAwarenessError::Refused(CaptureRefusal::NonHttpUrl));
            }
            (_, Some(raw)) => {
                let parsed = url::Url::parse(raw)
                    .map_err(|_| ContextAwarenessError::Refused(CaptureRefusal::NonHttpUrl))?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(ContextAwarenessError::Refused(CaptureRefusal::NonHttpUrl));
                }
                let host = parsed
                    .host_str()
                    .ok_or(ContextAwarenessError::Refused(CaptureRefusal::NonHttpUrl))?;
                if settings.is_domain_excluded(host) {
                    return Err(ContextAwarenessError::Refused(
                        CaptureRefusal::ExcludedDomain(host.to_ascii_lowercase()),
                    ));
                }
                Some(redact::redact_url(raw))
            }
            (CaptureSource::App, None) => None,
        };

        // 5. Redact secrets and enforce size bounds before persisting.
        let title = truncate_utf8_bytes(&redact_capture_text(input.title.trim()), MAX_TITLE_BYTES);
        let summary =
            truncate_utf8_bytes(&redact_capture_text(input.summary.trim()), MAX_SUMMARY_BYTES);
        let content_text = truncate_utf8_bytes(
            &redact_capture_text(&input.content_text),
            MAX_CONTENT_TEXT_BYTES,
        );

        let capture = ContextCapture {
            id: format!("cap_{}", uuid::Uuid::new_v4()),
            source: input.source,
            url: redacted_url,
            app_name,
            title,
            summary,
            content_text,
            captured_at_ms: input.captured_at_ms,
            profile_id,
        };

        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO captures (id, source, url, app_name, title, summary, content_text, captured_at_ms, profile_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                capture.id,
                capture.source.as_str(),
                capture.url,
                capture.app_name,
                capture.title,
                capture.summary,
                capture.content_text,
                capture.captured_at_ms,
                capture.profile_id,
            ],
        )?;
        tx.commit()?;
        Ok(capture)
    }

    /// Searches captures via FTS5 BM25 when `query` is non-empty, or returns a reverse-chronological
    /// timeline when `query` is `None` or blank.
    pub fn search(
        &self,
        query: Option<&str>,
        limit: usize,
        since_ms: Option<i64>,
        source: Option<CaptureSource>,
    ) -> Result<Vec<ContextSearchHit>, ContextAwarenessError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit.min(MAX_SEARCH_LIMIT)).unwrap_or(1_000);
        let trimmed_query = query.map(str::trim).filter(|q| !q.is_empty());

        let Some(raw_query) = trimmed_query else {
            return self.timeline(limit_i64, since_ms, source);
        };

        if let Some(fts_expr) = build_fts5_query(raw_query) {
            let mut sql = String::from(
                "SELECT c.id, c.source, c.url, c.app_name, c.title, c.summary,
                        snippet(captures_fts, -1, '[', ']', '...', 24) AS snip,
                        c.captured_at_ms, c.profile_id,
                        bm25(captures_fts, 4.0, 2.0, 3.0, 1.0) AS rank
                 FROM captures_fts
                 JOIN captures c ON c.seq = captures_fts.rowid
                 WHERE captures_fts MATCH ?1",
            );
            let mut values: Vec<rusqlite::types::Value> = vec![fts_expr.into()];
            if let Some(since) = since_ms {
                let idx = values.len() + 1;
                sql.push_str(&format!(" AND c.captured_at_ms >= ?{idx}"));
                values.push(since.into());
            }
            if let Some(src) = source {
                let idx = values.len() + 1;
                sql.push_str(&format!(" AND c.source = ?{idx}"));
                values.push(src.as_str().to_owned().into());
            }
            let limit_idx = values.len() + 1;
            sql.push_str(&format!(
                " ORDER BY rank ASC, c.captured_at_ms DESC, c.seq DESC LIMIT ?{limit_idx}"
            ));
            values.push(limit_i64.into());

            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
                let source_raw: String = row.get(1)?;
                let title: String = row.get(4)?;
                let summary: String = row.get(5)?;
                let snippet: Option<String> = row.get(6)?;
                Ok(ContextSearchHit {
                    id: row.get(0)?,
                    source: CaptureSource::from_str_opt(&source_raw)
                        .unwrap_or(CaptureSource::Browser),
                    url: row.get(2)?,
                    app_name: row.get(3)?,
                    title,
                    summary: summary.clone(),
                    snippet: snippet
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(summary),
                    captured_at_ms: row.get(7)?,
                    profile_id: row.get(8)?,
                    rank: row.get(9)?,
                })
            })?;
            return Ok(rows.collect::<Result<Vec<_>, _>>()?);
        }

        // Pure-punctuation fallback using escaped LIKE.
        let pattern = format!("%{}%", escape_like(&raw_query.to_lowercase()));
        let mut sql = String::from(
            "SELECT id, source, url, app_name, title, summary, content_text, captured_at_ms, profile_id
             FROM captures
             WHERE (lower(title) LIKE ?1 ESCAPE '\\'
                 OR lower(COALESCE(url, '')) LIKE ?1 ESCAPE '\\'
                 OR lower(summary) LIKE ?1 ESCAPE '\\'
                 OR lower(content_text) LIKE ?1 ESCAPE '\\')",
        );
        let mut values: Vec<rusqlite::types::Value> = vec![pattern.into()];
        if let Some(since) = since_ms {
            let idx = values.len() + 1;
            sql.push_str(&format!(" AND captured_at_ms >= ?{idx}"));
            values.push(since.into());
        }
        if let Some(src) = source {
            let idx = values.len() + 1;
            sql.push_str(&format!(" AND source = ?{idx}"));
            values.push(src.as_str().to_owned().into());
        }
        let limit_idx = values.len() + 1;
        sql.push_str(&format!(
            " ORDER BY captured_at_ms DESC, seq DESC LIMIT ?{limit_idx}"
        ));
        values.push(limit_i64.into());
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
            let source_raw: String = row.get(1)?;
            let summary: String = row.get(5)?;
            let content_text: String = row.get(6)?;
            Ok(ContextSearchHit {
                id: row.get(0)?,
                source: CaptureSource::from_str_opt(&source_raw).unwrap_or(CaptureSource::Browser),
                url: row.get(2)?,
                app_name: row.get(3)?,
                title: row.get(4)?,
                snippet: default_snippet(&summary, &content_text),
                summary,
                captured_at_ms: row.get(7)?,
                profile_id: row.get(8)?,
                rank: 0.0,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn timeline(
        &self,
        limit_i64: i64,
        since_ms: Option<i64>,
        source: Option<CaptureSource>,
    ) -> Result<Vec<ContextSearchHit>, ContextAwarenessError> {
        let mut sql = String::from(
            "SELECT id, source, url, app_name, title, summary, content_text, captured_at_ms, profile_id
             FROM captures WHERE 1=1",
        );
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(since) = since_ms {
            let idx = values.len() + 1;
            sql.push_str(&format!(" AND captured_at_ms >= ?{idx}"));
            values.push(since.into());
        }
        if let Some(src) = source {
            let idx = values.len() + 1;
            sql.push_str(&format!(" AND source = ?{idx}"));
            values.push(src.as_str().to_owned().into());
        }
        let limit_idx = values.len() + 1;
        sql.push_str(&format!(
            " ORDER BY captured_at_ms DESC, seq DESC LIMIT ?{limit_idx}"
        ));
        values.push(limit_i64.into());

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
            let source_raw: String = row.get(1)?;
            let summary: String = row.get(5)?;
            let content_text: String = row.get(6)?;
            Ok(ContextSearchHit {
                id: row.get(0)?,
                source: CaptureSource::from_str_opt(&source_raw).unwrap_or(CaptureSource::Browser),
                url: row.get(2)?,
                app_name: row.get(3)?,
                title: row.get(4)?,
                snippet: default_snippet(&summary, &content_text),
                summary,
                captured_at_ms: row.get(7)?,
                profile_id: row.get(8)?,
                rank: 0.0,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Loads full capture bodies by ID, preserving the requested order and skipping missing IDs.
    pub fn read_by_ids(&self, ids: &[String]) -> Result<Vec<ContextCapture>, ContextAwarenessError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut by_id: HashMap<String, ContextCapture> = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(ID_BATCH_SIZE) {
            let mut sql = String::from(
                "SELECT id, source, url, app_name, title, summary, content_text, captured_at_ms, profile_id
                 FROM captures WHERE id IN (",
            );
            for (idx, _) in chunk.iter().enumerate() {
                if idx > 0 {
                    sql.push(',');
                }
                sql.push('?');
            }
            sql.push(')');
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                let source_raw: String = row.get(1)?;
                Ok(ContextCapture {
                    id: row.get(0)?,
                    source: CaptureSource::from_str_opt(&source_raw)
                        .unwrap_or(CaptureSource::Browser),
                    url: row.get(2)?,
                    app_name: row.get(3)?,
                    title: row.get(4)?,
                    summary: row.get(5)?,
                    content_text: row.get(6)?,
                    captured_at_ms: row.get(7)?,
                    profile_id: row.get(8)?,
                })
            })?;
            for item in rows {
                let capture = item?;
                by_id.insert(capture.id.clone(), capture);
            }
        }

        let mut seen = HashSet::new();
        let mut ordered = Vec::with_capacity(by_id.len());
        for id in ids {
            if seen.insert(id.as_str()) {
                if let Some(capture) = by_id.remove(id) {
                    ordered.push(capture);
                }
            }
        }
        Ok(ordered)
    }

    /// Removes captures older than `retention_days` relative to `now_ms`. Returns deleted count.
    pub fn prune_expired(
        &mut self,
        retention_days: u32,
        now_ms: i64,
    ) -> Result<usize, ContextAwarenessError> {
        let cutoff = now_ms.saturating_sub(i64::from(retention_days).saturating_mul(MS_PER_DAY));
        let tx = self.conn.transaction()?;
        let deleted = tx.execute("DELETE FROM captures WHERE captured_at_ms < ?1", [cutoff])?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Removes captures whose `captured_at_ms` falls in `[from_ms, to_ms)`. Returns deleted count.
    pub fn clear_range(
        &mut self,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<usize, ContextAwarenessError> {
        let tx = self.conn.transaction()?;
        let deleted = tx.execute(
            "DELETE FROM captures WHERE captured_at_ms >= ?1 AND captured_at_ms < ?2",
            params![from_ms, to_ms],
        )?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Total persisted captures.
    pub fn count(&self) -> Result<usize, ContextAwarenessError> {
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM captures", [], |row| row.get(0))?;
        Ok(usize::try_from(total).unwrap_or(0))
    }

    /// Latest capture timestamp (ms), if any.
    pub fn latest_captured_at_ms(&self) -> Result<Option<i64>, ContextAwarenessError> {
        let latest: Option<i64> = self
            .conn
            .query_row("SELECT MAX(captured_at_ms) FROM captures", [], |row| row.get(0))
            .optional()?
            .flatten();
        Ok(latest)
    }
}

/// One merged search result spanning `context.sqlite` captures and `history.sqlite` URL visits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedHistoryHit {
    /// Capture id (`cap_<uuid>`) or history visit id (`hist_<guid>`).
    pub id: String,
    /// `"capture"` or `"visit"`.
    pub kind: String,
    pub source: CaptureSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub title: String,
    pub snippet: String,
    pub timestamp_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit_count: Option<u32>,
}

/// Detailed record returned by [`read_unified_entries`] for capture and visit IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedHistoryDetail {
    pub id: String,
    /// `"capture"` or `"visit"`.
    pub kind: String,
    pub source: CaptureSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    pub content_text: String,
    pub timestamp_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit_count: Option<u32>,
}

/// Merges `context.sqlite` captures and `history.sqlite` URL visits under `data_dir`.
/// Does not create missing database files on disk.
pub fn merged_history_search(
    data_dir: &Path,
    query: Option<&str>,
    limit: usize,
    since_ms: Option<i64>,
    source: Option<CaptureSource>,
) -> Result<Vec<UnifiedHistoryHit>, ContextAwarenessError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let limit = limit.min(MAX_SEARCH_LIMIT);
    let trimmed_query = query.map(str::trim).filter(|q| !q.is_empty());
    let settings =
        ContextAwarenessSettings::load(&ContextAwarenessSettings::default_path(data_dir))
            .unwrap_or_default();

    let mut captures: Vec<UnifiedHistoryHit> = Vec::new();
    let context_path = ContextAwarenessStore::default_path(data_dir);
    if context_path.is_file() {
        let store = ContextAwarenessStore::open(&context_path)?;
        let hits = store.search(trimmed_query, limit, since_ms, source)?;
        for hit in hits {
            if hit
                .app_name
                .as_deref()
                .is_some_and(|app| settings.is_app_excluded(app))
            {
                continue;
            }
            if let Some(ref url) = hit.url {
                if !history_url_allowed(url, &settings) {
                    continue;
                }
            }
            captures.push(UnifiedHistoryHit {
                id: hit.id,
                kind: "capture".to_owned(),
                source: hit.source,
                url: hit.url.as_deref().map(redact::redact_url),
                app_name: hit.app_name,
                title: redact_capture_text(&hit.title),
                snippet: redact_capture_text(&hit.snippet),
                timestamp_ms: hit.captured_at_ms,
                visit_count: None,
            });
        }
    }

    let mut visits: Vec<UnifiedHistoryHit> = Vec::new();
    let include_history = source != Some(CaptureSource::App);
    let history_path = HistoryStore::default_path(data_dir);
    if include_history && history_path.is_file() {
        let history = HistoryStore::open(&history_path)?;
        let query_str = trimmed_query.unwrap_or("");
        let fetch_limit = limit.saturating_mul(2).min(MAX_SEARCH_LIMIT);
        for entry in history.list(query_str, None, fetch_limit)? {
            if let Some(since) = since_ms {
                if entry.last_visited_at < since {
                    continue;
                }
            }
            if !history_url_allowed(&entry.url, &settings) {
                continue;
            }
            let id = format!("hist_{}", history_guid(&entry.url));
            let safe_url = redact::redact_url(&entry.url);
            let raw_title = entry
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| safe_url.clone());
            let title = redact_capture_text(&raw_title);
            let snippet = format!(
                "{} ({} visit{})",
                safe_url,
                entry.visit_count,
                if entry.visit_count == 1 { "" } else { "s" }
            );
            visits.push(UnifiedHistoryHit {
                id,
                kind: "visit".to_owned(),
                source: CaptureSource::Browser,
                url: Some(safe_url),
                app_name: None,
                title,
                snippet,
                timestamp_ms: entry.last_visited_at,
                visit_count: Some(entry.visit_count),
            });
        }
    }

    let mut merged = Vec::with_capacity(captures.len() + visits.len());
    if trimmed_query.is_some() {
        // Relevance-ranked captures first, followed by matching URL visits (deduped by URL when
        // identical URL was already captured with richer body text).
        let captured_urls: HashSet<String> = captures
            .iter()
            .filter_map(|item| item.url.clone())
            .collect();
        merged.extend(captures);
        for visit in visits {
            if visit
                .url
                .as_ref()
                .is_some_and(|u| captured_urls.contains(u))
            {
                continue;
            }
            merged.push(visit);
        }
    } else {
        // Timeline mode: interleave captures and visits reverse-chronologically.
        merged.extend(captures);
        merged.extend(visits);
        merged.sort_by(|a, b| {
            b.timestamp_ms
                .cmp(&a.timestamp_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
    }
    merged.truncate(limit);
    Ok(merged)
}

/// Reads full capture bodies (`cap_*`) from `context.sqlite` and visit metadata (`hist_*`)
/// from `history.sqlite` in the order requested.
pub fn read_unified_entries(
    data_dir: &Path,
    ids: &[String],
) -> Result<Vec<UnifiedHistoryDetail>, ContextAwarenessError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut capture_ids = Vec::new();
    let mut history_guids = Vec::new();
    for id in ids {
        if let Some(guid) = id.strip_prefix("hist_") {
            history_guids.push((id.clone(), guid.to_owned()));
        } else {
            capture_ids.push(id.clone());
        }
    }

    let settings =
        ContextAwarenessSettings::load(&ContextAwarenessSettings::default_path(data_dir))
            .unwrap_or_default();

    let mut by_id: HashMap<String, UnifiedHistoryDetail> = HashMap::new();
    let context_path = ContextAwarenessStore::default_path(data_dir);
    if !capture_ids.is_empty() && context_path.is_file() {
        let store = ContextAwarenessStore::open(&context_path)?;
        for cap in store.read_by_ids(&capture_ids)? {
            if cap
                .app_name
                .as_deref()
                .is_some_and(|app| settings.is_app_excluded(app))
            {
                continue;
            }
            if let Some(ref url) = cap.url {
                if !history_url_allowed(url, &settings) {
                    continue;
                }
            }
            by_id.insert(
                cap.id.clone(),
                UnifiedHistoryDetail {
                    id: cap.id,
                    kind: "capture".to_owned(),
                    source: cap.source,
                    url: cap.url.as_deref().map(redact::redact_url),
                    app_name: cap.app_name,
                    title: redact_capture_text(&cap.title),
                    summary: redact_capture_text(&cap.summary),
                    content_text: redact_capture_text(&cap.content_text),
                    timestamp_ms: cap.captured_at_ms,
                    profile_id: Some(cap.profile_id),
                    visit_count: None,
                },
            );
        }
    }

    let history_path = HistoryStore::default_path(data_dir);
    if !history_guids.is_empty() && history_path.is_file() {
        let history = HistoryStore::open(&history_path)?;
        for (full_id, guid) in history_guids {
            if let Some(state) = history.sync_get(&guid)? {
                if state.visits.is_empty() || !history_url_allowed(&state.url, &settings) {
                    continue;
                }
                let safe_url = redact::redact_url(&state.url);
                let raw_title = state
                    .title
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| safe_url.clone());
                let title = redact_capture_text(&raw_title);
                let last_visit = state.visits.iter().copied().max().unwrap_or(state.updated_at);
                let content_text = format!(
                    "URL: {}\nTitle: {}\nVisits: {}",
                    safe_url, title, state.visit_count
                );
                by_id.insert(
                    full_id.clone(),
                    UnifiedHistoryDetail {
                        id: full_id,
                        kind: "visit".to_owned(),
                        source: CaptureSource::Browser,
                        url: Some(safe_url),
                        app_name: None,
                        title,
                        summary: String::new(),
                        content_text,
                        timestamp_ms: last_visit,
                        profile_id: None,
                        visit_count: Some(state.visit_count),
                    },
                );
            }
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(by_id.len());
    for id in ids {
        if seen.insert(id.as_str()) {
            if let Some(detail) = by_id.remove(id) {
                out.push(detail);
            }
        }
    }
    Ok(out)
}

/// Parses a `--since` filter relative to `now_ms`.
///
/// Accepts:
/// - Relative durations: `30s`, `15m`, `2h`, `7d`, `2w`, `1y`
/// - Keywords: `today` (24h), `yesterday` (48h)
/// - Calendar dates: `YYYY-MM-DD` (UTC midnight)
/// - Unix timestamps in milliseconds (13+ digits) or seconds (10 digits)
pub fn parse_since_duration_ms(raw: &str, now_ms: i64) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("`--since` value cannot be empty".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "today" {
        return Ok(now_ms.saturating_sub(MS_PER_DAY));
    }
    if lower == "yesterday" {
        return Ok(now_ms.saturating_sub(2 * MS_PER_DAY));
    }
    if let Some(ms) = parse_iso_date_utc_ms(trimmed) {
        return Ok(ms);
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        if num < 0 {
            return Err(format!("invalid negative timestamp `{raw}`"));
        }
        // Heuristic: values < 10_000_000_000 are Unix seconds, otherwise milliseconds.
        return Ok(if num < 10_000_000_000 {
            num.saturating_mul(1_000)
        } else {
            num
        });
    }
    let unit = lower
        .chars()
        .last()
        .ok_or_else(|| format!("invalid `--since` duration `{raw}`"))?;
    let amount_str = &lower[..lower.len() - unit.len_utf8()];
    let amount: i64 = amount_str
        .parse()
        .map_err(|_| format!("invalid `--since` duration `{raw}` (expected e.g. 30m, 2h, 7d, 2w, or YYYY-MM-DD)"))?;
    if amount < 0 {
        return Err(format!("invalid negative duration `{raw}`"));
    }
    let multiplier = match unit {
        's' => 1_000_i64,
        'm' => 60_000_i64,
        'h' => 3_600_000_i64,
        'd' => MS_PER_DAY,
        'w' => 7 * MS_PER_DAY,
        'y' => 365 * MS_PER_DAY,
        _ => {
            return Err(format!(
                "unknown duration unit `{unit}` in `{raw}` (use s, m, h, d, w, or y)"
            ));
        }
    };
    Ok(now_ms.saturating_sub(amount.saturating_mul(multiplier)))
}

/// Parses `YYYY-MM-DD` (and optional `THH:MM:SSZ`) into Unix epoch milliseconds (UTC).
fn parse_iso_date_utc_ms(raw: &str) -> Option<i64> {
    let date_part = raw.split('T').next()?;
    let mut parts = date_part.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut sec_of_day: i64 = 0;
    if let Some(time_raw) = raw.split_once('T').map(|(_, rest)| rest) {
        let time_core = time_raw.trim_end_matches('Z').split('.').next()?;
        let mut tparts = time_core.split(':');
        let h: i64 = tparts.next()?.parse().ok()?;
        let m: i64 = tparts.next()?.parse().ok()?;
        let s: i64 = tparts.next().unwrap_or("0").parse().ok()?;
        if !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..60).contains(&s) {
            return None;
        }
        sec_of_day = h * 3600 + m * 60 + s;
    }
    // Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = i64::from(month) + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days.saturating_mul(MS_PER_DAY).saturating_add(sec_of_day * 1_000))
}

/// Current time in milliseconds since the Unix epoch.
pub fn current_time_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_settings() -> ContextAwarenessSettings {
        ContextAwarenessSettings {
            enabled: true,
            excluded_domains: vec!["bank.example.com".into(), "internal.corp".into()],
            excluded_apps: vec!["1Password".into(), "Keychain Access".into()],
            retention_days: 30,
        }
    }

    fn sample_browser_input(url: &str, title: &str, content: &str, ts: i64) -> ContextCaptureInput {
        ContextCaptureInput {
            source: CaptureSource::Browser,
            url: Some(url.to_owned()),
            app_name: None,
            title: title.to_owned(),
            summary: format!("Summary of {title}"),
            content_text: content.to_owned(),
            captured_at_ms: ts,
            profile_id: "default".to_owned(),
        }
    }

    #[test]
    fn settings_default_is_strictly_opt_in_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = ContextAwarenessSettings::default_path(dir.path());
        let initial = ContextAwarenessSettings::load(&path).unwrap();
        assert!(!initial.enabled, "context awareness must default to disabled");
        assert_eq!(initial.retention_days, 30);
        assert!(initial.excluded_domains.is_empty());
        assert!(initial.excluded_apps.is_empty());

        let mut updated = initial;
        updated.enabled = true;
        assert!(updated.add_excluded_domain("  .Bank.Example.COM ").unwrap());
        assert!(!updated.add_excluded_domain("bank.example.com").unwrap());
        assert!(updated.add_excluded_app("1Password").unwrap());
        assert!(!updated.add_excluded_app("1password").unwrap());
        updated.save(&path).unwrap();

        let reloaded = ContextAwarenessSettings::load(&path).unwrap();
        assert!(reloaded.enabled);
        assert_eq!(reloaded.excluded_domains, vec!["bank.example.com"]);
        assert_eq!(reloaded.excluded_apps, vec!["1Password"]);
    }

    #[test]
    fn opt_in_off_hard_refuses_capture() {
        let mut store = ContextAwarenessStore::open_in_memory().unwrap();
        let disabled = ContextAwarenessSettings::default();
        let err = store
            .record_capture(
                &disabled,
                sample_browser_input("https://docs.rs/tokio", "Tokio", "async runtime", 1_000),
            )
            .expect_err("disabled settings must refuse capture");
        assert!(matches!(
            err,
            ContextAwarenessError::Refused(CaptureRefusal::Disabled)
        ));
        assert_eq!(store.count().unwrap(), 0);
    }

    #[test]
    fn private_profile_is_hard_refused() {
        let mut store = ContextAwarenessStore::open_in_memory().unwrap();
        let settings = enabled_settings();
        for profile in [
            "private",
            "PRIVATE",
            " Private ",
            "subprofile:private:work",
            "SUBPROFILE:PRIVATE:1",
            "private-tab-1",
        ] {
            let mut input = sample_browser_input(
                "https://docs.rs/serde",
                "Serde",
                "serialization",
                2_000,
            );
            input.profile_id = profile.to_owned();
            let err = store
                .record_capture(&settings, input)
                .expect_err("private profile must be refused");
            assert!(matches!(
                err,
                ContextAwarenessError::Refused(CaptureRefusal::PrivateProfile)
            ));
        }
        assert_eq!(store.count().unwrap(), 0);
    }

    #[test]
    fn non_http_urls_and_excluded_domains_and_subdomains_and_apps_are_refused() {
        let mut store = ContextAwarenessStore::open_in_memory().unwrap();
        let settings = enabled_settings();

        for bad_url in [
            "about:blank",
            "file:///etc/passwd",
            "chrome://settings",
            "data:text/html,hello",
            "javascript:alert(1)",
            "ftp://files.example.com/a",
        ] {
            let err = store
                .record_capture(
                    &settings,
                    sample_browser_input(bad_url, "Bad", "body", 3_000),
                )
                .expect_err(bad_url);
            assert!(
                matches!(err, ContextAwarenessError::Refused(CaptureRefusal::NonHttpUrl)),
                "expected NonHttpUrl for {bad_url}, got {err:?}"
            );
        }

        // Exact domain and subdomain exclusions.
        for blocked_url in [
            "https://bank.example.com/accounts",
            "https://sub.bank.example.com/transfer",
            "https://a.b.internal.corp/secret",
        ] {
            let err = store
                .record_capture(
                    &settings,
                    sample_browser_input(blocked_url, "Blocked", "body", 4_000),
                )
                .expect_err(blocked_url);
            assert!(
                matches!(
                    err,
                    ContextAwarenessError::Refused(CaptureRefusal::ExcludedDomain(_))
                ),
                "expected ExcludedDomain for {blocked_url}, got {err:?}"
            );
        }

        // Sibling suffix that is NOT a subdomain must still be allowed.
        let allowed = store
            .record_capture(
                &settings,
                sample_browser_input(
                    "https://notbank.example.com/info",
                    "NotBank",
                    "public guide",
                    4_500,
                ),
            )
            .expect("non-matching domain must be allowed");
        assert!(allowed.id.starts_with("cap_"));

        // Excluded app refusal (case-insensitive).
        let err = store
            .record_capture(
                &settings,
                ContextCaptureInput {
                    source: CaptureSource::App,
                    url: None,
                    app_name: Some("1password".into()),
                    title: "Vault".into(),
                    summary: String::new(),
                    content_text: "sensitive".into(),
                    captured_at_ms: 5_000,
                    profile_id: "default".into(),
                },
            )
            .expect_err("excluded app must be refused");
        assert!(matches!(
            err,
            ContextAwarenessError::Refused(CaptureRefusal::ExcludedApp(_))
        ));
    }

    #[test]
    fn tokens_passwords_and_url_secrets_are_redacted_and_content_bounded_to_64k() {
        let mut store = ContextAwarenessStore::open_in_memory().unwrap();
        let settings = enabled_settings();
        let huge_tail = "word ".repeat(20_000); // > 64 KiB
        let content = format!(
            "Authorization: Bearer abcdefghijklmnop12345\n\
             api=sk-ABCDEFGHIJKLMNOPqrst\n\
             gh=ghp_ABCDEFGHIJKLMNOPQRSTuvwx\n\
             password=SuperSecretPass123\n\
             {huge_tail}"
        );
        let capture = store
            .record_capture(
                &settings,
                ContextCaptureInput {
                    source: CaptureSource::Browser,
                    url: Some(
                        "https://user:pw@docs.example.com/cb?token=secret123&page=2#access_token=abc"
                            .into(),
                    ),
                    app_name: None,
                    title: "Docs key sk-ABCDEFGHIJKLMNOPqrst".into(),
                    summary: "pwd: MyPassword99".into(),
                    content_text: content,
                    captured_at_ms: 10_000,
                    profile_id: "default".into(),
                },
            )
            .unwrap();

        assert!(capture.content_text.len() <= MAX_CONTENT_TEXT_BYTES);
        let stored = store.read_by_ids(&[capture.id.clone()]).unwrap();
        assert_eq!(stored.len(), 1);
        let row = &stored[0];
        let url = row.url.as_deref().unwrap();
        assert!(!url.contains("pw@"), "url leaked password: {url}");
        assert!(!url.contains("secret123"), "url leaked query token: {url}");
        assert!(!url.contains("=abc"), "url leaked fragment token: {url}");
        assert!(!row.title.contains("sk-ABCDEFGHIJKLMNOPqrst"));
        assert!(!row.summary.contains("MyPassword99"));
        assert!(!row.content_text.contains("abcdefghijklmnop12345"));
        assert!(!row.content_text.contains("sk-ABCDEFGHIJKLMNOPqrst"));
        assert!(!row.content_text.contains("ghp_ABCDEFGHIJKLMNOPQRSTuvwx"));
        assert!(!row.content_text.contains("SuperSecretPass123"));
        assert!(row.content_text.contains(redact::REDACTED));
    }

    #[test]
    fn fts5_search_timeline_read_by_ids_prune_and_clear_range() {
        let mut store = ContextAwarenessStore::open_in_memory().unwrap();
        let settings = enabled_settings();
        let day = MS_PER_DAY;
        let now = 1_800_000_000_000_i64;

        let old_cap = store
            .record_capture(
                &settings,
                sample_browser_input(
                    "https://archive.example.com/old",
                    "Legacy Notes",
                    "historical archive about rust lifetimes",
                    now - 45 * day,
                ),
            )
            .unwrap();
        let rust_cap = store
            .record_capture(
                &settings,
                sample_browser_input(
                    "https://doc.rust-lang.org/book",
                    "Rust Ownership Guide",
                    "Understanding ownership, borrowing, and lifetimes in Rust",
                    now - 2 * day,
                ),
            )
            .unwrap();
        let app_cap = store
            .record_capture(
                &settings,
                ContextCaptureInput {
                    source: CaptureSource::App,
                    url: None,
                    app_name: Some("Notes".into()),
                    title: "Meeting Notes".into(),
                    summary: "Q3 roadmap review".into(),
                    content_text: "Discussed Rust performance goals and deployment timeline".into(),
                    captured_at_ms: now - day,
                    profile_id: "default".into(),
                },
            )
            .unwrap();

        // FTS5 ranked search with snippet.
        let hits = store.search(Some("lifetimes"), 10, None, None).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].snippet.contains("[lifetimes]"));

        // Source + since filter.
        let app_hits = store
            .search(
                Some("Rust"),
                10,
                Some(now - 5 * day),
                Some(CaptureSource::App),
            )
            .unwrap();
        assert_eq!(app_hits.len(), 1);
        assert_eq!(app_hits[0].id, app_cap.id);

        // Timeline without query: reverse chronological.
        let timeline = store.search(None, 10, None, None).unwrap();
        assert_eq!(
            timeline.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec![app_cap.id.as_str(), rust_cap.id.as_str(), old_cap.id.as_str()]
        );

        // read_by_ids preserves order and ignores unknown IDs.
        let read = store
            .read_by_ids(&[
                rust_cap.id.clone(),
                "cap_nonexistent".into(),
                app_cap.id.clone(),
                rust_cap.id.clone(),
            ])
            .unwrap();
        assert_eq!(
            read.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec![rust_cap.id.as_str(), app_cap.id.as_str()]
        );
        assert!(read[0].content_text.contains("borrowing"));

        // Retention pruning removes >30d captures and keeps FTS index clean.
        let pruned = store.prune_expired(30, now).unwrap();
        assert_eq!(pruned, 1);
        assert_eq!(store.count().unwrap(), 2);
        let after_prune = store.search(Some("lifetimes"), 10, None, None).unwrap();
        assert_eq!(after_prune.len(), 1);
        assert_eq!(after_prune[0].id, rust_cap.id);

        // clear_range removes captures in [from, to).
        let cleared = store.clear_range(now - 3 * day, now - day).unwrap();
        assert_eq!(cleared, 1);
        let remaining = store.search(None, 10, None, None).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, app_cap.id);
    }

    #[test]
    fn merged_history_search_and_read_combine_captures_and_visits() {
        let dir = tempfile::tempdir().unwrap();
        let settings = enabled_settings();
        let mut ctx =
            ContextAwarenessStore::open(&ContextAwarenessStore::default_path(dir.path())).unwrap();
        let cap = ctx
            .record_capture(
                &settings,
                sample_browser_input(
                    "https://docs.example.com/ferryx",
                    "Ferryx Architecture",
                    "Daemon socket protocol and browser library",
                    20_000,
                ),
            )
            .unwrap();

        let mut hist = HistoryStore::open(&HistoryStore::default_path(dir.path())).unwrap();
        hist.record_visit(
            "https://news.example.com/ferryx",
            Some("Ferryx Release"),
            30_000,
            false,
        )
        .unwrap();

        // Timeline interleaves newest first.
        let timeline = merged_history_search(dir.path(), None, 10, None, None).unwrap();
        assert_eq!(timeline.len(), 2);
        assert_eq!(timeline[0].kind, "visit");
        assert_eq!(timeline[1].kind, "capture");

        // Search finds both and returns full bodies via read_unified_entries.
        let search = merged_history_search(dir.path(), Some("ferryx"), 10, None, None).unwrap();
        assert_eq!(search.len(), 2);
        let ids: Vec<String> = search.iter().map(|h| h.id.clone()).collect();
        let details = read_unified_entries(dir.path(), &ids).unwrap();
        assert_eq!(details.len(), 2);
        assert!(details.iter().any(|d| d.id == cap.id && d.kind == "capture"));
        assert!(details.iter().any(|d| d.id.starts_with("hist_") && d.kind == "visit"));

        // Source=app excludes browser URL visits.
        let app_only =
            merged_history_search(dir.path(), None, 10, None, Some(CaptureSource::App)).unwrap();
        assert!(app_only.is_empty());
    }

    #[test]
    fn parse_since_duration_handles_relative_and_calendar_dates() {
        let now = 1_800_000_000_000_i64;
        assert_eq!(parse_since_duration_ms("30m", now).unwrap(), now - 30 * 60_000);
        assert_eq!(parse_since_duration_ms("2h", now).unwrap(), now - 2 * 3_600_000);
        assert_eq!(parse_since_duration_ms("7d", now).unwrap(), now - 7 * MS_PER_DAY);
        assert_eq!(parse_since_duration_ms("1w", now).unwrap(), now - 7 * MS_PER_DAY);
        assert_eq!(parse_since_duration_ms("1970-01-02", now).unwrap(), MS_PER_DAY);
        assert_eq!(
            parse_since_duration_ms("1970-01-01T01:00:00Z", now).unwrap(),
            3_600_000
        );
        assert!(parse_since_duration_ms("bad", now).is_err());
    }

    #[test]
    fn broadened_redaction_strips_compound_keys_basic_auth_pem_and_inline_url_userinfo() {
        let raw = "\
'db_password': 'MyDbSecret99'\n\
\"my_api_key\": \"raw-key-12345\"\n\
service_access_token=tok_xyz_98765\n\
client_secret=\"shh-client-secret\"\n\
private_key=ed25519-raw-secret\n\
Authorization: Basic dXNlcjpwYXNz\n\
Standalone Basic YWRtaW46c2VjcmV0 header\n\
Basic settings should stay untouched\n\
-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAsecretkeybytes\n-----END RSA PRIVATE KEY-----\n\
Clone https://alice:s3cr3tpw@git.example.com/org/repo.git now\n";
        let redacted = redact_capture_text(raw);
        for leaked in [
            "MyDbSecret99",
            "raw-key-12345",
            "tok_xyz_98765",
            "shh-client-secret",
            "ed25519-raw-secret",
            "dXNlcjpwYXNz",
            "YWRtaW46c2VjcmV0",
            "MIIEpAIBAAKCAQEAsecretkeybytes",
            "s3cr3tpw",
        ] {
            assert!(!redacted.contains(leaked), "leaked `{leaked}` in:\n{redacted}");
        }
        assert!(
            redacted.contains("Basic settings should stay untouched"),
            "prose must not be mangled: {redacted}"
        );
    }

    #[test]
    fn merged_history_and_unified_read_filter_non_http_excluded_domains_and_redact_history() {
        let dir = tempfile::tempdir().unwrap();
        let settings = enabled_settings();
        settings
            .save(&ContextAwarenessSettings::default_path(dir.path()))
            .unwrap();

        let mut hist = HistoryStore::open(&HistoryStore::default_path(dir.path())).unwrap();
        hist.record_visit(
            "https://bank.example.com/statement",
            Some("Bank Statement"),
            10_000,
            false,
        )
        .unwrap();
        hist.record_visit(
            "https://sub.internal.corp/admin",
            Some("Internal Admin"),
            20_000,
            false,
        )
        .unwrap();
        hist.record_visit("file:///etc/passwd", Some("Local Passwd"), 30_000, false)
            .unwrap();
        let secret_url =
            "https://bob:topsecretpw@docs.example.com/auth?token=tok123&page=1";
        hist.record_visit(
            secret_url,
            Some("Login password=VisibleTitlePw"),
            40_000,
            false,
        )
        .unwrap();

        let hits = merged_history_search(dir.path(), None, 20, None, None).unwrap();
        assert_eq!(hits.len(), 1, "only non-excluded http(s) visit should appear: {hits:?}");
        let hit = &hits[0];
        let hit_url = hit.url.as_deref().unwrap();
        assert!(!hit_url.contains("topsecretpw"), "url leaked pw: {hit_url}");
        assert!(!hit_url.contains("tok123"), "url leaked token: {hit_url}");
        assert!(!hit.title.contains("VisibleTitlePw"), "title leaked pw: {}", hit.title);
        assert!(!hit.snippet.contains("topsecretpw"));

        // Direct read_unified_entries also enforces excluded domains, http(s)-only, and redaction.
        let excluded_id = format!("hist_{}", history_guid("https://bank.example.com/statement"));
        let file_id = format!("hist_{}", history_guid("file:///etc/passwd"));
        let details =
            read_unified_entries(dir.path(), &[excluded_id, file_id, hit.id.clone()]).unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].id, hit.id);
        assert!(!details[0].content_text.contains("topsecretpw"));
        assert!(!details[0].content_text.contains("tok123"));
        assert!(!details[0].content_text.contains("VisibleTitlePw"));
    }

    #[test]
    fn retroactive_excluded_apps_filters_already_stored_captures() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = ContextAwarenessSettings::default_path(dir.path());
        let mut settings = ContextAwarenessSettings {
            enabled: true,
            excluded_domains: Vec::new(),
            excluded_apps: Vec::new(),
            retention_days: 30,
        };
        settings.save(&settings_path).unwrap();

        let mut store =
            ContextAwarenessStore::open(&ContextAwarenessStore::default_path(dir.path())).unwrap();
        let signal_cap = store
            .record_capture(
                &settings,
                ContextCaptureInput {
                    source: CaptureSource::App,
                    url: None,
                    app_name: Some("Signal".into()),
                    title: "Private Chat".into(),
                    summary: "Sensitive roadmap notes".into(),
                    content_text: "Retroactive filter check keyword alpha".into(),
                    captured_at_ms: 100_000,
                    profile_id: "default".into(),
                },
            )
            .unwrap();
        let notes_cap = store
            .record_capture(
                &settings,
                ContextCaptureInput {
                    source: CaptureSource::App,
                    url: None,
                    app_name: Some("Notes".into()),
                    title: "Public Notes".into(),
                    summary: "General roadmap notes".into(),
                    content_text: "Retroactive filter check keyword alpha".into(),
                    captured_at_ms: 90_000,
                    profile_id: "default".into(),
                },
            )
            .unwrap();

        // Both captures appear before exclusion is added.
        let before = merged_history_search(dir.path(), Some("alpha"), 10, None, None).unwrap();
        assert_eq!(before.len(), 2);

        // Retroactively exclude Signal (case-insensitive) and persist settings.
        assert!(settings.add_excluded_app("signal").unwrap());
        settings.save(&settings_path).unwrap();

        // Both search and timeline merged queries must filter out the already-stored Signal capture.
        let after_search =
            merged_history_search(dir.path(), Some("alpha"), 10, None, None).unwrap();
        assert_eq!(after_search.len(), 1);
        assert_eq!(after_search[0].id, notes_cap.id);

        let after_timeline = merged_history_search(dir.path(), None, 10, None, None).unwrap();
        assert_eq!(after_timeline.len(), 1);
        assert_eq!(after_timeline[0].id, notes_cap.id);

        // Direct read_unified_entries by ID must also skip the retroactively excluded app capture.
        let details =
            read_unified_entries(dir.path(), &[signal_cap.id.clone(), notes_cap.id.clone()])
                .unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].id, notes_cap.id);
    }
}
