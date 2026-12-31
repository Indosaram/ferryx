//! One-action diagnostic export: one zip with this machine's logs, session state and settings,
//! redacted so the user can attach it to a bug report.
//!
//! Two redaction rules, by what the source is:
//!
//! * **Logs** are free text. [`Redactor::text`] masks credentials, pairing codes, URLs past the
//!   host, accounts and private paths, and leaves the rest of each line readable.
//! * **Session state and settings** are structured, and hold terminal scrollback, commands and tab
//!   titles. [`Redactor::outline`] therefore keeps the shape, numbers and flags, and only the
//!   strings of an allowlist. A field added later is masked until it is listed here.
//!
//! Ids become `id:<hash>` under a salt that exists only during one export: the same session reads
//! the same in every file of one bundle, and nothing links it to the real id or to another bundle.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferryx_browser::browser::agent::redact::{redact_text, REDACTED};
use regex::{Captures, Regex, RegexBuilder};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use tauri::{AppHandle, Runtime};

use crate::browser::system::unique_download_path;
use crate::daemon::client::DaemonClient;
use crate::daemon::crash_supervisor::RESTART_LOG_NAME;
use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
use ferryx_foundation::logging::HANDOVER_LOG_FILE;

/// Newest bytes kept of each log file.
const LOG_TAIL_BYTES: u64 = 1024 * 1024;
/// A state or settings file above this is reported as too large instead of being parsed.
const JSON_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// The daemon is often the thing that is broken, so the export never waits longer for it.
const DAEMON_WAIT: Duration = Duration::from_secs(3);

const MASKED_PATH: &str = "[path]";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticBundle {
    /// The zip that was written.
    pub path: String,
    /// Where the unredacted logs live on this machine.
    pub logs_dir: String,
}

/// Everything one export reads, resolved by the command so tests can point it at a fixture.
struct BundleSources {
    data_dir: PathBuf,
    runtime_dir: PathBuf,
    /// The primary window's session file; secondary windows keep theirs beside it.
    session_file: PathBuf,
    /// The daemon's own view of its sessions, or the code it could not be read with.
    live_sessions: Result<Value, String>,
}

/// Writes the redacted bundle into the Downloads folder.
#[tauri::command]
pub async fn cmd_diagnostics_export<R: Runtime>(
    app: AppHandle<R>,
) -> Result<DiagnosticBundle, IpcError> {
    let data_dir =
        ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
            .ok_or_else(|| {
                IpcError::new(IpcErrorCode::IoError, "no Ferryx data directory resolves")
            })?;
    let sources = BundleSources {
        data_dir,
        runtime_dir: ferryx_foundation::runtime_paths::get_runtime_dir(),
        session_file: super::session::get_session_file_path(&app)?,
        live_sessions: live_sessions().await,
    };
    let downloads = super::remote_file::resolve_download_dir(&app)?;
    run_blocking(move || export_bundle(&sources, &downloads)).await
}

/// Asks only a daemon that is already running: collecting evidence must not start or upgrade one.
async fn live_sessions() -> Result<Value, String> {
    let client = DaemonClient::existing_only(Duration::ZERO);
    match tokio::time::timeout(DAEMON_WAIT, client.describe_live_sessions()).await {
        Ok(Ok(sessions)) => Ok(json!(sessions)),
        Ok(Err(error)) => Err(format!("{:?}", error.code)),
        Err(_) => Err("timed out".to_string()),
    }
}

fn io_error(context: &str, error: impl std::fmt::Display) -> IpcError {
    IpcError::new(IpcErrorCode::IoError, format!("{context}: {error}"))
}

/// Synchronous; only ever invoked on a `run_blocking` worker.
fn export_bundle(sources: &BundleSources, dest_dir: &Path) -> Result<DiagnosticBundle, IpcError> {
    let logs_dir = sources.data_dir.join("logs");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| io_error("system clock is before the epoch", error))?;

    // Structured sources are read first: the paths they name are masked in the logs as well.
    let documents: Vec<(String, Result<Value, String>)> = document_files(sources)
        .into_iter()
        .map(|(name, path)| (name, read_json(&path)))
        .chain([(
            "state/daemon-sessions.json".to_string(),
            sources.live_sessions.clone(),
        )])
        .collect();
    let redactor = Redactor::new(
        &sources.data_dir,
        &sources.runtime_dir,
        documents.iter().filter_map(|(_, doc)| doc.as_ref().ok()),
    )?;

    let mut entries: Vec<(String, String)> = Vec::new();
    let mut manifest: Vec<Value> = Vec::new();
    for (name, path) in log_files(sources) {
        match read_tail(&path, LOG_TAIL_BYTES) {
            Ok((text, truncated)) => {
                let status = if truncated { "truncated" } else { "included" };
                manifest.push(json!({ "file": name, "status": status }));
                entries.push((name, redactor.text(&text)));
            }
            Err(reason) => {
                manifest.push(json!({ "file": name, "status": "unavailable", "reason": reason }));
            }
        }
    }
    for (name, document) in &documents {
        match document {
            Ok(value) => {
                manifest.push(json!({ "file": name, "status": "included" }));
                entries.push((name.clone(), pretty(&redactor.outline("", value))?));
            }
            Err(reason) => {
                manifest.push(json!({ "file": name, "status": "unavailable", "reason": reason }));
            }
        }
    }
    let manifest = json!({
        "schema": "ferryx-diagnostics/v1",
        "createdAtUnixSeconds": now.as_secs(),
        "appVersion": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "files": manifest,
    });
    entries.insert(0, ("manifest.json".to_string(), pretty(&manifest)?));

    let name = format!(
        "ferryx-diagnostics-{}.zip",
        crate::cli::crash_report::utc_stamp(now.as_secs())
    );
    let path = write_zip(dest_dir, &name, &entries)?;
    Ok(DiagnosticBundle {
        path: path.to_string_lossy().into_owned(),
        logs_dir: logs_dir.to_string_lossy().into_owned(),
    })
}

fn log_files(sources: &BundleSources) -> Vec<(String, PathBuf)> {
    let logs = sources.data_dir.join("logs");
    let mut files: Vec<(String, PathBuf)> = [
        RESTART_LOG_NAME,
        "daemon.log",
        "daemon.log.1",
        "daemon.log.2",
        "daemon.log.3",
    ]
    .into_iter()
    .map(|name| (format!("logs/{name}"), logs.join(name)))
    .collect();
    // The detached fallback daemon's stdout and stderr, outside the log directory.
    files.push((
        "logs/daemon-detached.log".to_string(),
        sources.data_dir.join("daemon.log"),
    ));
    files.extend(
        [HANDOVER_LOG_FILE, "boot-trace.log.1", "boot-trace.log"]
            .into_iter()
            .map(|name| (format!("logs/{name}"), sources.runtime_dir.join(name))),
    );
    files
}

fn document_files(sources: &BundleSources) -> Vec<(String, PathBuf)> {
    let mut files = vec![(
        "state/session_state.json".to_string(),
        sources.session_file.clone(),
    )];
    let mut windows: Vec<PathBuf> = sources
        .session_file
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("session-ws-") && name.ends_with(".json"))
        })
        .collect();
    windows.sort();
    for (index, path) in windows.into_iter().enumerate() {
        files.push((format!("state/window-{}.json", index + 1), path));
    }
    files.extend(
        [
            (
                "config/worktree-settings.json",
                sources
                    .data_dir
                    .join(ferryx_foundation::worktree_naming::SETTINGS_FILE_NAME),
            ),
            (
                "config/notification-settings.json",
                sources.data_dir.join("notification-settings.json"),
            ),
            (
                "config/remote-config.json",
                sources.data_dir.join("remote").join("remote-config.json"),
            ),
        ]
        .map(|(name, path)| (name.to_string(), path)),
    );
    files
}

/// Opens a regular file only: a FIFO left at one of these paths would block the export.
fn open_regular(path: &Path) -> Result<(File, u64), String> {
    let describe = |error: std::io::Error| error.kind().to_string();
    let entry = std::fs::symlink_metadata(path).map_err(describe)?;
    if !entry.is_file() {
        return Err("not a regular file".to_string());
    }
    let file = File::open(path).map_err(describe)?;
    let len = file.metadata().map_err(describe)?.len();
    Ok((file, len))
}

/// The last `max` bytes, and whether anything was cut. A cut starts at the next full line: half a
/// line may hold a secret whose label, which is what the redaction recognizes, was cut off.
fn read_tail(path: &Path, max: u64) -> Result<(String, bool), String> {
    let (mut file, len) = open_regular(path)?;
    let start = len.saturating_sub(max);
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(start))
        .and_then(|_| file.take(max).read_to_end(&mut bytes))
        .map_err(|error| error.kind().to_string())?;
    if start > 0 {
        let line_end = bytes.iter().position(|byte| *byte == b'\n');
        bytes.drain(..line_end.map_or(bytes.len(), |index| index + 1));
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), start > 0))
}

fn read_json(path: &Path) -> Result<Value, String> {
    let (file, len) = open_regular(path)?;
    if len > JSON_MAX_BYTES {
        return Err("too large".to_string());
    }
    serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|_| "not valid JSON".to_string())
}

fn pretty(value: &Value) -> Result<String, IpcError> {
    serde_json::to_string_pretty(value).map_err(IpcError::internal)
}

/// Published by rename, so a failed export leaves no partial zip under the final name.
fn write_zip(dir: &Path, name: &str, entries: &[(String, String)]) -> Result<PathBuf, IpcError> {
    let failed = |error: &dyn std::fmt::Display| io_error("cannot write the bundle", error);
    std::fs::create_dir_all(dir).map_err(|e| failed(&e))?;
    let mut temp = tempfile::Builder::new()
        .prefix(".ferryx-diagnostics-")
        .tempfile_in(dir)
        .map_err(|error| failed(&error))?;
    let mut zip = zip::ZipWriter::new(temp.as_file_mut());
    for (entry, body) in entries {
        zip.start_file(entry.as_str(), zip::write::SimpleFileOptions::default())
            .map_err(|error| failed(&error))?;
        zip.write_all(body.as_bytes())
            .map_err(|error| failed(&error))?;
    }
    zip.finish().map_err(|error| failed(&error))?;
    let path = unique_download_path(dir, name, |path| path.exists());
    temp.persist_noclobber(&path)
        .map_err(|error| failed(&error))?;
    Ok(path)
}

/// Names whose value is a credential or a pairing code, as the end of a field name.
const SECRET_NAMES: &str = concat!(
    r"(?:token|secret|password|passwd|passphrase|passcode|pwd|credential|signature|otp|pin|grant",
    r"|(?:api|access|private|signing|session)[_-]?key",
    r"|(?:pairing|user|device|auth|verification)[ _-]?code)",
    r"(?:s|[_-]?(?:hash|value|id|b64|hex))?",
);

/// Session-state and settings fields whose string is a word from a fixed vocabulary.
const VOCABULARY_FIELDS: [&str; 13] = [
    "agentSource",
    "agentType",
    "availability",
    "customSoundId",
    "direction",
    "kind",
    "lifecycle",
    "mode",
    "phoneFinishedMode",
    "processState",
    "splitMode",
    "state",
    "type",
];

const UUID: &str = r"[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}";

/// How an absolute path starts: `~/`, `/x`, `C:\` or `\\server\`.
const PATH_START: &str = r"(?:~[A-Za-z0-9_-]*[\\/]|/[^/\s]|[A-Za-z]:[\\/]|\\\\[^\\\s]+\\)";

fn rule(pattern: &str) -> Regex {
    Regex::new(pattern).expect("diagnostic redaction pattern compiles")
}

static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    rule(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)")
});
/// Everything after the host of a URL can be a secret or a private name; so can its userinfo.
static URLS: LazyLock<Regex> = LazyLock::new(|| {
    rule(concat!(
        r#"([A-Za-z][A-Za-z0-9+.-]*)://(?:[^\s/"'<>]*@)?"#,
        r#"([^\s/?#"'<>\\),]*)([^\s"'<>]*)"#,
    ))
});
static AUTH_HEADERS: LazyLock<Regex> = LazyLock::new(|| {
    rule(r#"(?i)((?:proxy-)?authorization|(?:set-)?cookie)([\\"']*\s*[=:]\s*)[^\r\n]+"#)
});
static BEARER: LazyLock<Regex> = LazyLock::new(|| rule(r"(?i)\b(bearer)\s+[A-Za-z0-9._~+/=-]{6,}"));
/// `name=value`, `name: value`, `"name":"value"` and the `Debug` forms `Some("..")`, `T { .. }`.
static LABELED_SECRETS: LazyLock<Regex> = LazyLock::new(|| {
    rule(&format!(
        "(?i){}{}{}",
        format_args!("([A-Za-z0-9_.-]*{SECRET_NAMES})"),
        r#"([\\"']*\s*[=:]\s*(?:[A-Za-z_]+\()*)"#,
        concat!(
            r#"(?:[0-9]{3}[ -][0-9]{3}\b|\\+"[^"\r\n]*"?|"(?:[^"\\\r\n]|\\.)*"?|'[^'\r\n]*'?"#,
            r#"|(?:[A-Za-z_][A-Za-z0-9_]*\s*)?\{[^\r\n]*|\[[^\]\r\n]*\]?|[^\s"',;&)}\]]+)"#,
        ),
    ))
});
static SECRET_FLAGS: LazyLock<Regex> = LazyLock::new(|| {
    rule(&format!(
        r#"(?i)(--?[a-z0-9-]*{SECRET_NAMES})(\s+)(?:"[^"\r\n]*"?|'[^'\r\n]*'?|\S+)"#
    ))
});
/// `PIN 4821`, `pairing code 169 399`: a code in a sentence, without a separator.
static SPOKEN_CODES: LazyLock<Regex> = LazyLock::new(|| {
    rule(concat!(
        r"(?i)\b(pin|passcode|otp|(?:pairing|verification|user|device|security) code)",
        r"(\s+(?:is\s+)?)(?:[0-9]{3}[ -][0-9]{3}\b|[A-Za-z0-9-]*[0-9][A-Za-z0-9-]*)",
    ))
});
/// The `XXXX-XXXX` code of a machine sign-in (`machine_requests::USER_CODE_ALPHABET`).
static USER_CODES: LazyLock<Regex> =
    LazyLock::new(|| rule(r"\b[A-HJ-NP-Z2-9]{4}-[A-HJ-NP-Z2-9]{4}\b"));
/// Six digits alone are how a pairing code looks; a counter that names itself is kept.
static SIX_DIGITS: LazyLock<Regex> =
    LazyLock::new(|| rule(r#"((?:pid|sequence|bytes|count|epoch|_ms)["']?[=: ]+)?\b[0-9]{6}\b"#));
static WORKSPACE_IDS: LazyLock<Regex> = LazyLock::new(|| {
    rule(concat!(
        r#"(?i)(workspace_?id[\\"']*\s*[=:]\s*(?:Some\()?[\\"']*)"#,
        r#"([^\s"'\\,;&)}\]]+)"#,
    ))
});
static ACCOUNTS: LazyLock<Regex> =
    LazyLock::new(|| rule(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9][A-Za-z0-9.-]*"));
static QUOTED_PATHS: LazyLock<[(char, Regex); 3]> = LazyLock::new(|| {
    ['"', '\'', '`'].map(|quote| {
        let pattern = format!(r"{quote}({PATH_START}[^{quote}\n]*?)(\\*){quote}");
        (quote, rule(&pattern))
    })
});
/// An unquoted path ends at a space unless a later word still holds a separator
/// (`/Users/a/My Project/src`).
static BARE_PATHS: LazyLock<Regex> = LazyLock::new(|| {
    rule(&format!(
        "{}({PATH_START}{}{})",
        r#"(^|[\s=(\[{,<|"'`&;!]/*|:)"#,
        r#"[^\s"'`<>|]*"#,
        r#"(?:(?: [^\s/\\"'=:`<>|]+){1,3}[/\\][^\s"'`<>|]*)*"#,
    ))
});
/// Install and API locations that say nothing about the user.
static SYSTEM_PATH: LazyLock<Regex> = LazyLock::new(|| {
    rule(r"^/(?:api|usr|bin|sbin|etc|dev|proc|System|Library|Applications|rustc)(?:/|$)")
});
/// A second path inside a match, such as the next entry of a `PATH` list.
static JOINED_PATH: LazyLock<Regex> = LazyLock::new(|| rule(r"[^A-Za-z0-9._@+/-][/~]"));
static UUIDS: LazyLock<Regex> = LazyLock::new(|| rule(UUID));
/// `session:<uuid>`: the prefix is the id's kind, not a name.
static PREFIXED_UUID: LazyLock<Regex> =
    LazyLock::new(|| rule(&format!("^(?:[a-z]{{1,16}}:)?{UUID}$")));
static BASE64_RUN: LazyLock<Regex> = LazyLock::new(|| rule(r"[A-Za-z0-9+/=_-]{40,}"));
static SECRET_FIELD: LazyLock<Regex> =
    LazyLock::new(|| rule(&format!("(?i)^[A-Za-z0-9_.-]*{SECRET_NAMES}$")));
static FIELD_NAME: LazyLock<Regex> = LazyLock::new(|| rule(r"^[a-z][A-Za-z0-9]*$"));
static WORD: LazyLock<Regex> = LazyLock::new(|| rule(r"^[A-Za-z][A-Za-z_-]{0,31}$"));

fn is_system_path(path: &str) -> bool {
    SYSTEM_PATH.is_match(path)
        && !path.contains(char::is_whitespace)
        && !JOINED_PATH.is_match(path)
}

fn is_absolute_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    text.starts_with('/')
        || text.starts_with(r"\\")
        || (bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

fn is_id_field(key: &str) -> bool {
    matches!(key, "id" | "incarnation")
        || ["Id", "Ids", "Identity"]
            .iter()
            .any(|suffix| key.ends_with(suffix))
}

struct Redactor {
    salt: String,
    /// The user's own project paths and Ferryx's two directories, as they appear verbatim.
    known_paths: Regex,
    /// Workspace ids are derived from project names and look like field names when used as keys.
    workspace_ids: HashSet<String>,
}

impl Redactor {
    fn new<'a>(
        data_dir: &Path,
        runtime_dir: &Path,
        documents: impl Iterator<Item = &'a Value>,
    ) -> Result<Self, IpcError> {
        let mut paths = HashSet::new();
        let mut workspace_ids = HashSet::new();
        for document in documents {
            harvest("", document, &mut paths, &mut workspace_ids);
        }
        let data = data_dir.to_string_lossy().into_owned();
        let runtime = runtime_dir.to_string_lossy().into_owned();
        let mut paths: Vec<String> = paths.into_iter().collect();
        // A longer path first, so a project is never masked only up to its parent's name.
        paths.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let (inside, outside): (Vec<String>, Vec<String>) = paths
            .into_iter()
            .partition(|path| path.starts_with(&data) || path.starts_with(&runtime));

        // JSON and `Debug` output double a Windows separator.
        let literal = |path: &str| {
            let escaped = path.replace('\\', r"\\");
            if escaped == path {
                regex::escape(path)
            } else {
                format!("{}|{}", regex::escape(&escaped), regex::escape(path))
            }
        };
        let project = |path: &String| format!(r#"(?:{})[^\s"'`<>|]*"#, literal(path));
        let mut alternatives: Vec<String> = inside.iter().map(project).collect();
        alternatives.push(format!(
            r#"(?:(?P<data>{})|(?P<runtime>{}))(?P<end>[/\\"'\s]|$)"#,
            literal(&data),
            literal(&runtime)
        ));
        alternatives.extend(outside.iter().map(project));
        let known_paths = RegexBuilder::new(&alternatives.join("|"))
            .size_limit(64 * 1024 * 1024)
            .build()
            .map_err(IpcError::internal)?;
        Ok(Self {
            salt: uuid::Uuid::new_v4().to_string(),
            known_paths,
            workspace_ids,
        })
    }

    fn tag(&self, value: &str) -> String {
        let digest = Sha256::new()
            .chain_update(&self.salt)
            .chain_update(value.to_ascii_lowercase())
            .finalize();
        let short: String = digest[..4]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("id:{short}")
    }

    fn tag_uuids(&self, text: &str) -> String {
        UUIDS
            .replace_all(text, |caps: &Captures<'_>| self.tag(&caps[0]))
            .into_owned()
    }

    /// The tag an id gets in every file, whether it stands in a log line or in a state field.
    fn identifier(&self, value: &str) -> String {
        if PREFIXED_UUID.is_match(value) {
            self.tag_uuids(value)
        } else {
            self.tag(value)
        }
    }

    /// Free text, line by line. A JSON line is redacted by field, so a nested secret is masked
    /// under its name whatever its value looks like.
    fn text(&self, raw: &str) -> String {
        let raw = PRIVATE_KEY.replace_all(raw, REDACTED);
        let mut out = String::with_capacity(raw.len());
        for line in raw.lines() {
            match serde_json::from_str::<Value>(line) {
                Ok(value @ Value::Object(_)) => out.push_str(&self.record("", &value).to_string()),
                _ => out.push_str(&self.line(line)),
            }
            out.push('\n');
        }
        out
    }

    fn record(&self, key: &str, value: &Value) -> Value {
        match value {
            Value::Null | Value::Bool(_) => value.clone(),
            _ if SECRET_FIELD.is_match(key) => json!(REDACTED),
            Value::Number(_) => value.clone(),
            Value::String(text) if key.ends_with("orkspaceId") => json!(self.identifier(text)),
            Value::String(text) => json!(self.line(text)),
            Value::Array(items) => items.iter().map(|item| self.record(key, item)).collect(),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(name, field)| (self.line(name), self.record(name, field)))
                    .collect(),
            ),
        }
    }

    fn line(&self, raw: &str) -> String {
        let text = self.known_paths.replace_all(raw, |caps: &Captures<'_>| {
            let end = caps.name("end").map_or("", |end| end.as_str());
            if caps.name("data").is_some() {
                format!("<data>{end}")
            } else if caps.name("runtime").is_some() {
                format!("<runtime>{end}")
            } else if is_system_path(&caps[0]) {
                caps[0].to_string()
            } else {
                MASKED_PATH.to_string()
            }
        });
        let text = URLS.replace_all(&text, |caps: &Captures<'_>| {
            let rest = if matches!(&caps[3], "" | "/") {
                caps[3].to_string()
            } else {
                format!("/{REDACTED}")
            };
            format!("{}://{}{rest}", &caps[1], &caps[2])
        });
        let masked = format!("${{1}}${{2}}{REDACTED}");
        let text = AUTH_HEADERS.replace_all(&text, masked.as_str());
        let text = BEARER.replace_all(&text, format!("${{1}} {REDACTED}"));
        let text = LABELED_SECRETS.replace_all(&text, masked.as_str());
        let text = SECRET_FLAGS.replace_all(&text, masked.as_str());
        let text = SPOKEN_CODES.replace_all(&text, masked.as_str());
        let mut text = WORKSPACE_IDS
            .replace_all(&text, |caps: &Captures<'_>| match &caps[2] {
                absent @ ("None" | "null") => format!("{}{absent}", &caps[1]),
                id => format!("{}{}", &caps[1], self.identifier(id)),
            })
            .into_owned();
        for (quote, pattern) in QUOTED_PATHS.iter() {
            text = pattern
                .replace_all(&text, |caps: &Captures<'_>| {
                    if is_system_path(&caps[1]) {
                        caps[0].to_string()
                    } else {
                        format!("{quote}{MASKED_PATH}{}{quote}", &caps[2])
                    }
                })
                .into_owned();
        }
        let text = BARE_PATHS.replace_all(&text, |caps: &Captures<'_>| {
            if is_system_path(&caps[2]) {
                caps[0].to_string()
            } else {
                format!("{}{MASKED_PATH}", &caps[1])
            }
        });
        let text = ACCOUNTS.replace_all(&text, "[account]");
        let text = self.tag_uuids(&text);
        let text = redact_text(&text);
        let text = BASE64_RUN.replace_all(&text, |caps: &Captures<'_>| {
            let run = &caps[0];
            let random = run.contains(|ch: char| ch.is_ascii_digit())
                && run.contains(|ch: char| ch.is_ascii_uppercase())
                && run.contains(|ch: char| ch.is_ascii_lowercase());
            let shown = if random { REDACTED } else { run };
            shown.to_string()
        });
        let text = USER_CODES.replace_all(&text, REDACTED);
        SIX_DIGITS
            .replace_all(&text, |caps: &Captures<'_>| {
                if caps.get(1).is_some() {
                    caps[0].to_string()
                } else {
                    REDACTED.to_string()
                }
            })
            .into_owned()
    }

    /// The shape of a state or settings document: see the module docs.
    fn outline(&self, key: &str, value: &Value) -> Value {
        match value {
            Value::Null | Value::Bool(_) => value.clone(),
            _ if SECRET_FIELD.is_match(key) => json!(REDACTED),
            Value::Number(_) => value.clone(),
            Value::String(text) if text.is_empty() => value.clone(),
            Value::String(text) if VOCABULARY_FIELDS.contains(&key) && WORD.is_match(text) => {
                value.clone()
            }
            Value::String(text) if is_id_field(key) => json!(self.identifier(text)),
            // The scheme and host say which relay is in use; `line` drops the rest of the URL.
            Value::String(text) if key == "relayUrl" => json!(self.line(text)),
            Value::String(_) => json!(REDACTED),
            Value::Array(items) => items.iter().map(|item| self.outline(key, item)).collect(),
            Value::Object(fields) => {
                let mut out = Map::new();
                for (name, field) in fields {
                    let shown = if FIELD_NAME.is_match(name) && !self.workspace_ids.contains(name) {
                        name.clone()
                    } else {
                        self.identifier(name)
                    };
                    out.insert(shown, self.outline(name, field));
                }
                Value::Object(out)
            }
        }
    }
}

/// One component (`/`, `/tmp`) is not a project, and masking it would hide everything.
fn names_a_project(text: &str) -> bool {
    is_absolute_path(text)
        && text.matches(['/', '\\']).count() > 1
        && text.len() < 1024
        && !text.contains('\n')
}

/// Collects the absolute paths and workspace ids a document names.
fn harvest(
    key: &str,
    value: &Value,
    paths: &mut HashSet<String>,
    workspace_ids: &mut HashSet<String>,
) {
    match value {
        Value::String(text) => {
            if names_a_project(text) {
                paths.insert(text.clone());
            }
            if key.ends_with("orkspaceId") {
                workspace_ids.insert(text.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                harvest(key, item, paths, workspace_ids);
            }
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                if names_a_project(name) {
                    paths.insert(name.clone());
                }
                if key == "workspaces" {
                    workspace_ids.insert(name.clone());
                }
                harvest(name, field, paths, workspace_ids);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;

    const SESSION: &str = "3f2b8c1e-5a6d-4e7f-8a9b-0c1d2e3f4a5b";

    /// Values planted across the sources; none may reach the bundle.
    const PLANTED: [&str; 16] = [
        "ghp_plantedGithubToken0123456789abcd",
        "planted-bearer-value",
        "planted-debug-secret",
        "planted-nested-secret",
        "planted-relay-password",
        "planted-query-value",
        "planted-setup-command",
        "planted scrollback line",
        "planted-last-command",
        "planted tab title",
        "482913",
        "169 399",
        "ABCD-2345",
        "MIIEplantedKeyBody",
        "Secret Project",
        "owner@example.com",
    ];

    fn fixture(root: &Path) -> BundleSources {
        let data_dir = root.join("data");
        let runtime_dir = root.join("runtime");
        let session_dir = root.join("app");
        for dir in [
            data_dir.join("logs"),
            data_dir.join("remote"),
            runtime_dir.clone(),
            session_dir.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(
            data_dir.join("logs").join(RESTART_LOG_NAME),
            "ts=1 event=exit signal=11\nts=2 event=stop reason=restart_limit restarts=5\n",
        )
        .unwrap();
        fs::write(
            data_dir.join("logs/daemon.log"),
            format!(
                "INFO ferryx_daemon: attach session_ref=session:{SESSION} sequence=123456\n\
                 WARN pairing code 169 399 refused, PIN 482913 from owner@example.com\n\
                 WARN push failed token=ghp_plantedGithubToken0123456789abcd status=401\n\
                 WARN request Authorization: Bearer planted-bearer-value\n\
                 WARN state Grant {{ token: Some(\"planted-debug-secret\") }}\n\
                 WARN sign in with ABCD-2345\n\
                 ERROR open /Users/dev/Secret Project/src/main.rs: not found\n\
                 ERROR socket at {}\n\
                 -----BEGIN OPENSSH PRIVATE KEY-----\nMIIEplantedKeyBody\n\
                 -----END OPENSSH PRIVATE KEY-----\n",
                runtime_dir.join("daemon.sock").display()
            ),
        )
        .unwrap();
        fs::write(
            runtime_dir.join("boot-trace.log"),
            json!({ "stage": "initial.error", "details": {
                "token": { "value": "planted-nested-secret" }
            }})
            .to_string(),
        )
        .unwrap();
        let session_file = session_dir.join("session_state.json");
        let session = json!({
            "version": 5,
            "activeWorkspaceId": "secretproject",
            "workspaces": { "secretproject": {
                "workspaceId": "secretproject",
                "repoRoot": "/Users/dev/Secret Project",
                "layout": { "splitMode": "none", "tabs": [
                    { "id": "tab:1", "kind": "terminal", "label": "planted tab title" }
                ]},
                "terminalSessions": { (format!("session:{SESSION}")): {
                    "localSessionId": format!("session:{SESSION}"),
                    "cwd": "/Users/dev/Secret Project",
                    "processState": "running",
                    "lastCommand": "planted-last-command",
                    "recentScrollback": "planted scrollback line"
                }}
            }}
        });
        fs::write(&session_file, session.to_string()).unwrap();
        fs::write(
            data_dir.join("worktree-settings.json"),
            json!({ "version": 1, "repos": { "/Users/dev/Secret Project": {
                "setupCommand": "planted-setup-command"
            }}})
            .to_string(),
        )
        .unwrap();
        fs::write(
            data_dir.join("remote/remote-config.json"),
            json!({
                "mode": "relay",
                "port": 4567,
                "relayUrl": "https://u:planted-relay-password@relay.example/x?k=planted-query-value"
            })
            .to_string(),
        )
        .unwrap();
        BundleSources {
            data_dir,
            runtime_dir,
            session_file,
            live_sessions: Err("HostUnavailable".to_string()),
        }
    }

    fn unzip(path: &str) -> BTreeMap<String, String> {
        let mut archive = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        (0..archive.len())
            .map(|index| {
                let mut entry = archive.by_index(index).unwrap();
                let mut body = String::new();
                entry.read_to_string(&mut body).unwrap();
                (entry.name().to_string(), body)
            })
            .collect()
    }

    #[test]
    fn export_writes_one_zip_with_logs_state_and_config_and_no_planted_secret() {
        let root = tempfile::tempdir().unwrap();
        let sources = fixture(root.path());
        let dest = tempfile::tempdir().unwrap();

        let bundle = export_bundle(&sources, dest.path()).unwrap();

        let written: Vec<PathBuf> = fs::read_dir(dest.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(written, [PathBuf::from(&bundle.path)]);
        assert_eq!(
            Path::new(&bundle.logs_dir),
            sources.data_dir.join("logs").as_path()
        );

        let files = unzip(&bundle.path);
        for (name, body) in &files {
            for secret in PLANTED.iter().chain(&[SESSION, "secretproject"]) {
                assert!(!body.contains(secret), "{name} leaks {secret:?}:\n{body}");
            }
        }

        // What a bug report needs is still there.
        assert!(files["logs/daemon-crash.log"].contains("event=stop reason=restart_limit"));
        let log = &files["logs/daemon.log"];
        assert!(log.contains("sequence=123456"), "{log}");
        assert!(log.contains("status=401"), "{log}");
        assert!(log.contains("socket at <runtime>"), "{log}");
        assert!(files["logs/boot-trace.log"].contains("initial.error"));

        // One session carries one tag across the log and the saved state.
        let tag = log
            .split("session_ref=session:")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap();
        assert!(tag.starts_with("id:"), "{tag}");
        let state = &files["state/session_state.json"];
        assert!(state.contains(&format!("session:{tag}")), "{state}");
        assert!(state.contains("\"processState\": \"running\""), "{state}");

        let remote: Value = serde_json::from_str(&files["config/remote-config.json"]).unwrap();
        assert_eq!(remote["mode"], "relay");
        assert_eq!(remote["port"], 4567);
        assert_eq!(remote["relayUrl"], "https://relay.example/[redacted]");

        // A source that could not be read is named, not silently left out.
        let manifest: Value = serde_json::from_str(&files["manifest.json"]).unwrap();
        let entries = manifest["files"].as_array().unwrap();
        let status = |file: &str| {
            entries
                .iter()
                .find(|entry| entry["file"] == file)
                .map(|entry| entry["status"].clone())
        };
        assert_eq!(status("logs/daemon-crash.log"), Some(json!("included")));
        assert_eq!(status("logs/daemon.log.1"), Some(json!("unavailable")));
        assert_eq!(
            status("state/daemon-sessions.json"),
            Some(json!("unavailable"))
        );
    }

    #[test]
    fn a_second_export_keeps_the_first_bundle() {
        let root = tempfile::tempdir().unwrap();
        let sources = fixture(root.path());
        let dest = tempfile::tempdir().unwrap();
        let first = export_bundle(&sources, dest.path()).unwrap();
        let second = export_bundle(&sources, dest.path()).unwrap();
        assert_ne!(first.path, second.path);
        assert!(Path::new(&first.path).is_file() && Path::new(&second.path).is_file());
    }

    #[test]
    fn a_cut_log_starts_at_a_full_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        fs::write(&path, "token=first-secret-value\nkept\n").unwrap();
        // The cut lands inside the value, past the `token=` that marks it as a secret.
        assert_eq!(read_tail(&path, 12).unwrap(), ("kept\n".to_string(), true));
        assert!(!read_tail(&path, 1024).unwrap().1);
    }

    #[test]
    fn lines_lose_secrets_and_private_paths_but_stay_readable() {
        let data = Path::new("/home/dev/.ferryx");
        let redactor =
            Redactor::new(data, Path::new("/tmp/ferryx-1000"), std::iter::empty()).unwrap();
        for (raw, expected) in [
            (
                r#"{"password":"a \"quoted\" one","code":"HOST_BUSY"}"#,
                r#"{"password":"[redacted]","code":"HOST_BUSY"}"#,
            ),
            (
                "api_key = 'abc def' next=1",
                "api_key = [redacted] next=1",
            ),
            (
                "run --token abc123 --verbose",
                "run --token [redacted] --verbose",
            ),
            (
                "log /home/dev/.ferryx/logs/daemon.log full",
                "log <data>/logs/daemon.log full",
            ),
            (
                r#"cwd="C:\Users\dev\My App" rows=24"#,
                r#"cwd="[path]" rows=24"#,
            ),
            (
                "PATH=/usr/bin:/home/dev/bin shell=/bin/zsh",
                "PATH=[path] shell=/bin/zsh",
            ),
            (
                "at crates/ferryx-daemon/src/daemon/server/serve_loop.rs:120:9",
                "at crates/ferryx-daemon/src/daemon/server/serve_loop.rs:120:9",
            ),
            (
                "2026-12-31T12:29:32.421123Z  INFO pid=123456 pinned=true",
                "2026-12-31T12:29:32.421123Z  INFO pid=123456 pinned=true",
            ),
        ] {
            assert_eq!(redactor.text(raw), format!("{expected}\n"));
        }
    }
}
