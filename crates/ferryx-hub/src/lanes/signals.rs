//! Done-signal grammar ported from omo-gateway. Checks run locally: there is no SSH runner.
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum SignalParseError {
    #[error("signals list is empty")]
    Empty,
    #[error("unknown signal kind: {0}")]
    UnknownKind(String),
    #[error("uncheckable command: {0}")]
    UncheckableCommand(String),
    #[error("malformed JSON value: {0}")]
    MalformedJson(String),
    #[error("invalid regex: {0}")]
    InvalidRegex(String),
    #[error("invalid syntax: {0}")]
    InvalidSyntax(String),
}

/// One done check: the typed model lanes and supervisor goals share. Stored as JSON (the
/// `kind` tag) in `lanes.done_signals` and in a goal requirement's `verifier`; the text grammar
/// of [`parse_signals`] reads the older one-line form. Model-facing names are accepted as
/// aliases: `pr_merged` (`repo`, `number` or `branch`), `file_hash`, `http` (`body_pattern`),
/// `stdout_pattern`, `timeout`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DoneSignal {
    /// A pull request is merged, named by number or by its head branch.
    #[serde(alias = "pr_merged")]
    Merged {
        #[serde(alias = "repo")]
        owner_repo: String,
        #[serde(default, alias = "number", skip_serializing_if = "Option::is_none")]
        pr_number: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    Closed {
        owner_repo: String,
        issue_number: u64,
    },
    Published {
        package: String,
        version: String,
    },
    /// A program run without a shell (`argv`), in `cwd` (relative to the worktree), within
    /// `timeout_secs` (at most [`MAX_COMMAND_TIMEOUT_SECS`]); it passes on exit 0 and, when
    /// given, a stdout match of `stdout_regex`.
    Command {
        argv: Vec<String>,
        #[serde(default, alias = "stdout_pattern", skip_serializing_if = "Option::is_none")]
        stdout_regex: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, alias = "timeout", skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// A file's content: with `sha256` it is a `file_hash` check. A bare existence check is
    /// something a worker can create itself, so admission never accepts one.
    #[serde(alias = "file_hash")]
    File {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    /// A JSON file's field (`pointer`, RFC 6901) equals `equals`: a string field compares as
    /// text, any other value by its JSON rendering.
    JsonField {
        path: PathBuf,
        pointer: String,
        equals: String,
    },
    #[serde(alias = "http")]
    Url {
        url: String,
        #[serde(default = "default_http_status")]
        status: u16,
        #[serde(default, alias = "body_pattern", skip_serializing_if = "Option::is_none")]
        body_regex: Option<String>,
    },
    /// Nothing Ferryx can run: the owner answers `question`. The explicit last resort, held for
    /// the owner after every other check passed; the owner's waiver is the confirmation.
    OwnerConfirms { question: String },
}

/// Longest a command check may run; a longer `timeout_secs` is refused at admission.
pub const MAX_COMMAND_TIMEOUT_SECS: u64 = 120;

fn default_http_status() -> u16 {
    200
}

impl DoneSignal {
    /// A command check with only an argv.
    pub fn command(argv: Vec<String>) -> Self {
        DoneSignal::Command {
            argv,
            stdout_regex: None,
            cwd: None,
            timeout_secs: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalResult {
    pub signal: String,
    pub passed: bool,
    pub detail: String,
}

#[async_trait::async_trait]
pub trait HostCommandRunner: Send + Sync {
    async fn run(&self, host_id: &str, argv: &[String], cwd: &Path) -> Result<SignalResult, String>;
}

pub async fn check_signals_for_host(
    signals: &[DoneSignal],
    cwd: &Path,
    host_id: Option<&str>,
    runner: Option<&dyn HostCommandRunner>,
) -> Vec<SignalResult> {
    if let Some(host_id) = host_id.filter(|id| !id.is_empty() && *id != crate::agent_control::LOCAL_HOST_ID) {
        return match runner {
            Some(runner) => {
                let mut results = Vec::with_capacity(signals.len());
                for signal in signals {
                    match signal {
                        DoneSignal::Command { argv, .. } => results.push(runner.run(host_id, argv, cwd).await.unwrap_or_else(|_| SignalResult { signal: format!("command {argv:?}"), passed: false, detail: "cannot evaluate on host".into() })),
                        other => results.push(SignalResult { signal: format!("{other:?}"), passed: false, detail: "cannot evaluate on host".into() }),
                    }
                }
                results
            }
            None => signals.iter().map(|signal| SignalResult { signal: format!("{signal:?}"), passed: false, detail: "cannot evaluate on host".into() }).collect(),
        };
    }
    check_signals(signals, cwd).await
}

/// Removes a leading `done =` prefix if present.
pub fn strip_done_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("done") {
        let rest_trimmed = rest.trim_start();
        if rest_trimmed.starts_with('=') {
            let offset = trimmed.len() - rest_trimmed.len() + 1;
            return trimmed[offset..].trim();
        }
    }
    trimmed
}

pub fn parse_signals(input: &str) -> Result<Vec<DoneSignal>, SignalParseError> {
    if let Ok(signals) = serde_json::from_str::<Vec<DoneSignal>>(input.trim()) {
        return if signals.is_empty() { Err(SignalParseError::Empty) } else { Ok(signals) };
    }
    let trimmed = strip_done_prefix(input).trim();
    if trimmed.is_empty() {
        return Err(SignalParseError::Empty);
    }
    let mut signals = Vec::new();
    for segment in split_top_level_semicolons(trimmed)? {
        signals.push(parse_single_signal(&segment)?);
    }
    Ok(signals)
}

fn split_top_level_semicolons(input: &str) -> Result<Vec<String>, SignalParseError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        if in_quote {
            current.push(ch);
            if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_quote = true;
                current.push(ch);
            }
            '[' => {
                bracket_depth += 1;
                current.push(ch);
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                current.push(ch);
            }
            '{' => {
                brace_depth += 1;
                current.push(ch);
            }
            '}' => {
                brace_depth = brace_depth.saturating_sub(1);
                current.push(ch);
            }
            ';' if bracket_depth == 0 && brace_depth == 0 => {
                let piece = current.trim();
                if piece.is_empty() {
                    return Err(SignalParseError::InvalidSyntax(
                        "empty signal before semicolon".into(),
                    ));
                }
                parts.push(piece.to_owned());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let piece = current.trim();
    if !piece.is_empty() {
        parts.push(piece.to_owned());
    }
    if parts.is_empty() {
        return Err(SignalParseError::Empty);
    }
    Ok(parts)
}

fn parse_single_signal(raw: &str) -> Result<DoneSignal, SignalParseError> {
    let (kind, rest) = match raw.trim().split_once(char::is_whitespace) {
        Some((kind, rest)) => (kind.trim(), rest.trim()),
        None => (raw.trim(), ""),
    };
    match kind {
        "merged" => parse_merged(rest),
        "closed" => parse_closed(rest),
        "published" => parse_published(rest),
        "command" => parse_command(rest),
        "file" => parse_file(rest),
        "url" => parse_url(rest),
        unknown => Err(SignalParseError::UnknownKind(unknown.to_owned())),
    }
}

fn parse_github_target(rest: &str, kind: &str) -> Result<(String, u64), SignalParseError> {
    let trimmed = rest.trim();
    let (repo_part, num_str) = if let Some((repo, number)) = trimmed.split_once('#') {
        (repo, number)
    } else if let Some((repo, number)) = trimmed.split_once("/pull/") {
        (repo, number)
    } else if let Some((repo, number)) = trimmed.split_once("/issues/") {
        (repo, number)
    } else {
        return Err(SignalParseError::InvalidSyntax(format!(
            "missing '#', '/pull/' or '/issues/' in {kind} signal: {rest}"
        )));
    };
    let (owner, repo) = repo_part.split_once('/').ok_or_else(|| {
        SignalParseError::InvalidSyntax(format!(
            "missing '/' in owner/repo for {kind} signal: {repo_part}"
        ))
    })?;
    let number: u64 = num_str.trim().parse().map_err(|error| {
        SignalParseError::InvalidSyntax(format!(
            "invalid {kind} number '{}': {error}",
            num_str.trim()
        ))
    })?;
    if owner.trim().is_empty() || repo.trim().is_empty() || number == 0 {
        return Err(SignalParseError::InvalidSyntax(format!(
            "invalid {kind} target: {rest}"
        )));
    }
    Ok((format!("{}/{}", owner.trim(), repo.trim()), number))
}

fn parse_merged(rest: &str) -> Result<DoneSignal, SignalParseError> {
    let (owner_repo, pr_number) = parse_github_target(rest, "merged")?;
    Ok(DoneSignal::Merged {
        owner_repo,
        pr_number: Some(pr_number),
        branch: None,
    })
}

fn parse_closed(rest: &str) -> Result<DoneSignal, SignalParseError> {
    let (owner_repo, issue_number) = parse_github_target(rest, "closed")?;
    Ok(DoneSignal::Closed {
        owner_repo,
        issue_number,
    })
}

fn parse_published(rest: &str) -> Result<DoneSignal, SignalParseError> {
    let (package, version) = rest.split_once('@').ok_or_else(|| {
        SignalParseError::InvalidSyntax(format!("missing '@' in published signal: {rest}"))
    })?;
    if package.trim().is_empty() || version.trim().is_empty() {
        return Err(SignalParseError::InvalidSyntax(format!(
            "invalid published signal: {rest}"
        )));
    }
    Ok(DoneSignal::Published {
        package: package.trim().to_owned(),
        version: version.trim().to_owned(),
    })
}

fn parse_command(rest: &str) -> Result<DoneSignal, SignalParseError> {
    if !rest.starts_with('[') {
        return Err(SignalParseError::InvalidSyntax(format!(
            "command argv must be a JSON array starting with '[': {rest}"
        )));
    }
    let value: serde_json::Value =
        serde_json::from_str(rest.split_whitespace().next().unwrap_or(rest))
            .or_else(|_| serde_json::from_str(rest))
            .map_err(|error| {
                SignalParseError::InvalidSyntax(format!(
                    "malformed command argv JSON array: {error}"
                ))
            })?;
    let argv = match value {
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(|item| match item {
                serde_json::Value::String(text) => Ok(text),
                _ => Err(SignalParseError::InvalidSyntax(
                    "command argv elements must be strings".into(),
                )),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(SignalParseError::InvalidSyntax(
                "command argv must be a JSON array".into(),
            ))
        }
    };
    if argv.is_empty()
        || argv
            .iter()
            .any(|arg| arg == "true" || arg == ":" || arg == "/bin/true" || arg == "/usr/bin/true")
            && argv.len() == 1
    {
        return Err(SignalParseError::UncheckableCommand(format!(
            "uncheckable command: {argv:?}"
        )));
    }
    if argv.first().is_some_and(|arg| arg == "true" || arg == ":") {
        return Err(SignalParseError::UncheckableCommand(format!(
            "uncheckable command: {argv:?}"
        )));
    }
    Ok(DoneSignal::command(argv))
}

fn parse_file(rest: &str) -> Result<DoneSignal, SignalParseError> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Err(SignalParseError::InvalidSyntax(
            "missing path for file signal".into(),
        ));
    }
    let (path, sha) = if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"').ok_or_else(|| {
            SignalParseError::InvalidSyntax("unterminated quote in file path".into())
        })?;
        (quoted[..end].to_owned(), quoted[end + 1..].trim())
    } else {
        match rest.split_once(char::is_whitespace) {
            Some((path, rest)) => (path.to_owned(), rest.trim()),
            None => (rest.to_owned(), ""),
        }
    };
    let mut sha256 = None;
    if let Some(hex) = sha.strip_prefix("sha256=") {
        let hex = hex.trim();
        if hex.len() != 64 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(SignalParseError::InvalidSyntax(
                "sha256= takes 64 hex characters".into(),
            ));
        }
        sha256 = Some(hex.to_ascii_lowercase());
    } else if !sha.is_empty() {
        return Err(SignalParseError::InvalidSyntax(format!(
            "unexpected file option: {sha}"
        )));
    }
    Ok(DoneSignal::File {
        path: PathBuf::from(path),
        sha256,
    })
}

fn parse_url(rest: &str) -> Result<DoneSignal, SignalParseError> {
    let url = rest.split_whitespace().next().unwrap_or("").trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(SignalParseError::InvalidSyntax(format!(
            "invalid URL: {rest}"
        )));
    }
    Ok(DoneSignal::Url {
        url: url.to_owned(),
        status: 200,
        body_regex: None,
    })
}

/// Runs every check on this machine: file, JSON-field and command checks against `cwd`; a
/// merged pull request through `gh` and an HTTP check through `curl` ([`network_checks`]). A
/// closed issue, a published package and an owner confirmation are reported as not checked.
pub async fn check_signals(signals: &[DoneSignal], cwd: &Path) -> Vec<SignalResult> {
    let mut results = Vec::new();
    for signal in signals {
        results.push(check_one(signal, cwd).await);
    }
    results
}

/// The checks that reach the network: GitHub through `gh`, a URL through `curl`. Each is a
/// child process with a bounded run time, so no HTTP client is linked for them.
#[async_trait::async_trait]
pub trait NetworkChecks: Send + Sync {
    async fn pr_merged(&self, owner_repo: &str, number: Option<u64>, branch: Option<&str>)
        -> SignalResult;
    async fn http(&self, url: &str, status: u16, body_regex: Option<&str>) -> SignalResult;
}

/// The network checks the hub uses. Under `cfg(test)` they report "not checked", so no test
/// reaches GitHub or the network.
#[cfg(test)]
pub fn network_checks() -> &'static dyn NetworkChecks {
    &OfflineChecks
}

/// The network checks the hub uses: `gh` and `curl` child processes.
#[cfg(not(test))]
pub fn network_checks() -> &'static dyn NetworkChecks {
    &ProcessChecks
}

/// Reports every network check as not checked.
pub struct OfflineChecks;

#[async_trait::async_trait]
impl NetworkChecks for OfflineChecks {
    async fn pr_merged(
        &self,
        owner_repo: &str,
        number: Option<u64>,
        branch: Option<&str>,
    ) -> SignalResult {
        SignalResult {
            signal: merged_label(owner_repo, number, branch),
            passed: false,
            detail: "not checked: no network in this build".into(),
        }
    }

    async fn http(&self, url: &str, _status: u16, _body_regex: Option<&str>) -> SignalResult {
        SignalResult {
            signal: format!("http {url}"),
            passed: false,
            detail: "not checked: no network in this build".into(),
        }
    }
}

/// `gh` and `curl` as child processes.
pub struct ProcessChecks;

/// How long a network check may take.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(60);
/// The most body bytes an HTTP check matches against.
const HTTP_BODY_MAX: usize = 1 << 20;

fn merged_label(owner_repo: &str, number: Option<u64>, branch: Option<&str>) -> String {
    match (number, branch) {
        (Some(number), _) => format!("pr_merged {owner_repo}#{number}"),
        (None, Some(branch)) => format!("pr_merged {owner_repo} branch {branch}"),
        (None, None) => format!("pr_merged {owner_repo}"),
    }
}

#[async_trait::async_trait]
impl NetworkChecks for ProcessChecks {
    async fn pr_merged(
        &self,
        owner_repo: &str,
        number: Option<u64>,
        branch: Option<&str>,
    ) -> SignalResult {
        let signal = merged_label(owner_repo, number, branch);
        let target = match (number, branch) {
            (Some(number), _) => number.to_string(),
            (None, Some(branch)) => branch.to_owned(),
            (None, None) => {
                return SignalResult {
                    signal,
                    passed: false,
                    detail: "names neither a pull request number nor a branch".into(),
                }
            }
        };
        let mut command = crate::child_env::command("gh");
        command.args(["pr", "view", &target, "--repo", owner_repo, "--json", "state", "--jq", ".state"]);
        match tokio::time::timeout(NETWORK_TIMEOUT, command.output()).await {
            Ok(Ok(output)) if output.status.success() => {
                let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                SignalResult {
                    signal,
                    passed: state == "MERGED",
                    detail: format!("state {state}"),
                }
            }
            Ok(Ok(output)) => SignalResult {
                signal,
                passed: false,
                detail: format!(
                    "gh exited {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            },
            Ok(Err(error)) => SignalResult {
                signal,
                passed: false,
                detail: format!("gh could not run: {error}"),
            },
            Err(_) => SignalResult {
                signal,
                passed: false,
                detail: "timed out".into(),
            },
        }
    }

    async fn http(&self, url: &str, status: u16, body_regex: Option<&str>) -> SignalResult {
        let signal = format!("http {url}");
        let mut command = crate::child_env::command("curl");
        command.args(["-sS", "-L", "--max-time", "30", "-w", "\n%{http_code}", "--", url]);
        match tokio::time::timeout(NETWORK_TIMEOUT, command.output()).await {
            Ok(Ok(output)) => {
                let text = String::from_utf8_lossy(&output.stdout);
                let (body, code) = text.rsplit_once('\n').unwrap_or(("", text.as_ref()));
                let code: u16 = code.trim().parse().unwrap_or(0);
                let body: String = body.chars().take(HTTP_BODY_MAX).collect();
                let matched = match body_regex {
                    Some(pattern) => regex::Regex::new(pattern).is_ok_and(|re| re.is_match(&body)),
                    None => true,
                };
                SignalResult {
                    signal,
                    passed: code == status && matched,
                    detail: format!(
                        "status {code} (expected {status}){}",
                        if matched { "" } else { "; the body does not match" }
                    ),
                }
            }
            Ok(Err(error)) => SignalResult {
                signal,
                passed: false,
                detail: format!("curl could not run: {error}"),
            },
            Err(_) => SignalResult {
                signal,
                passed: false,
                detail: "timed out".into(),
            },
        }
    }
}

/// `path` under `cwd` when relative.
fn under(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

async fn check_one(signal: &DoneSignal, cwd: &Path) -> SignalResult {
    match signal {
        DoneSignal::File { path, sha256 } => {
            let full = under(cwd, path);
            match std::fs::read(&full) {
                Err(error) => SignalResult {
                    signal: format!("file {}", path.display()),
                    passed: false,
                    detail: error.to_string(),
                },
                Ok(bytes) => {
                    let passed = match sha256 {
                        Some(expected) => {
                            use sha2::{Digest, Sha256};
                            let digest = Sha256::digest(&bytes);
                            let actual = digest
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>();
                            actual.eq_ignore_ascii_case(expected)
                        }
                        None => true,
                    };
                    SignalResult {
                        signal: format!("file {}", path.display()),
                        passed,
                        detail: full.display().to_string(),
                    }
                }
            }
        }
        DoneSignal::JsonField {
            path,
            pointer,
            equals,
        } => {
            let label = format!("json_field {}{pointer}", path.display());
            let read = std::fs::read(under(cwd, path))
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    serde_json::from_slice::<serde_json::Value>(&bytes)
                        .map_err(|error| format!("not JSON: {error}"))
                });
            match read {
                Err(detail) => SignalResult {
                    signal: label,
                    passed: false,
                    detail,
                },
                Ok(value) => match value.pointer(pointer) {
                    None => SignalResult {
                        signal: label,
                        passed: false,
                        detail: format!("{pointer} is not in the file"),
                    },
                    Some(found) => {
                        let text = match found {
                            serde_json::Value::String(text) => text.clone(),
                            other => other.to_string(),
                        };
                        SignalResult {
                            signal: label,
                            passed: &text == equals,
                            detail: format!("found {text}"),
                        }
                    }
                },
            }
        }
        DoneSignal::Command {
            argv,
            stdout_regex,
            cwd: subdir,
            timeout_secs,
        } => {
            let Some(executable) = argv.first() else {
                return SignalResult { signal: format!("command {argv:?}"), passed: false, detail: "empty argv".into() };
            };
            let dir = match subdir {
                Some(subdir) => cwd.join(subdir),
                None => cwd.to_path_buf(),
            };
            let limit = timeout_secs
                .unwrap_or(MAX_COMMAND_TIMEOUT_SECS)
                .clamp(1, MAX_COMMAND_TIMEOUT_SECS);
            let mut command = crate::child_env::command(executable);
            command.args(&argv[1..]).current_dir(dir);
            match tokio::time::timeout(Duration::from_secs(limit), command.output()).await {
                Ok(Ok(output)) if output.status.success() => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let passed = match stdout_regex {
                        Some(pattern) => {
                            regex::Regex::new(pattern).is_ok_and(|re| re.is_match(&stdout))
                        }
                        None => true,
                    };
                    SignalResult {
                        signal: format!("command {argv:?}"),
                        passed,
                        detail: stdout.trim().to_owned(),
                    }
                }
                Ok(Ok(output)) => SignalResult {
                    signal: format!("command {argv:?}"),
                    passed: false,
                    detail: format!("exit {}", output.status),
                },
                Ok(Err(error)) => SignalResult {
                    signal: format!("command {argv:?}"),
                    passed: false,
                    detail: error.to_string(),
                },
                Err(_) => SignalResult {
                    signal: format!("command {argv:?}"),
                    passed: false,
                    detail: "timed out".into(),
                },
            }
        }
        DoneSignal::Merged {
            owner_repo,
            pr_number,
            branch,
        } => {
            network_checks()
                .pr_merged(owner_repo, *pr_number, branch.as_deref())
                .await
        }
        DoneSignal::Url {
            url,
            status,
            body_regex,
        } => network_checks().http(url, *status, body_regex.as_deref()).await,
        DoneSignal::OwnerConfirms { question } => SignalResult {
            signal: format!("owner_confirms {question}"),
            passed: false,
            detail: "awaits the owner's confirmation".into(),
        },
        other => SignalResult {
            signal: format!("{other:?}"),
            passed: false,
            detail: "not checked by the in-process hub".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_file_signal_and_rejects_an_uncheckable_true_command() {
        let signals = parse_signals("done = file \"/tmp/marker\"; merged acme/app#12").unwrap();
        assert!(matches!(signals[0], DoneSignal::File { .. }));
        assert!(matches!(
            signals[1],
            DoneSignal::Merged { pr_number: Some(12), .. }
        ));
        let error = parse_signals(r#"command ["true"]"#).unwrap_err();
        assert!(matches!(error, SignalParseError::UncheckableCommand(_)));
    }

    struct PairedRunner;

    #[async_trait::async_trait]
    impl HostCommandRunner for PairedRunner {
        async fn run(&self, host_id: &str, argv: &[String], _cwd: &Path) -> Result<SignalResult, String> {
            Ok(SignalResult { signal: format!("{host_id}:{argv:?}"), passed: true, detail: "host result".into() })
        }
    }

    #[tokio::test]
    async fn a_paired_lane_check_runs_on_its_host_or_fails_closed() {
        let signals = parse_signals(r#"command ["false"]"#).unwrap();
        let local_only = check_signals_for_host(&signals, Path::new("/tmp"), Some("paired-host"), None).await;
        assert!(!local_only[0].passed);
        assert_eq!(local_only[0].detail, "cannot evaluate on host");
        let routed = check_signals_for_host(&signals, Path::new("/tmp"), Some("paired-host"), Some(&PairedRunner)).await;
        assert!(routed[0].passed);
        assert!(routed[0].signal.starts_with("paired-host:"));
    }

    #[tokio::test]
    async fn a_file_signal_passes_only_when_the_file_exists() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-sig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker"), "ok").unwrap();
        let signals = parse_signals("file marker").unwrap();
        let results = check_signals(&signals, &dir).await;
        assert!(results[0].passed, "{results:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
