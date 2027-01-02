//! CLI for managing autonomous browser exec sessions:
//! `ferryx-cli browser session <list [-n <N>] [--offset <N>] [--all] | inspect <id> | resume <id> [prompt...] | steer <id> <prompt...> | queue <id> <prompt...> | stop <id> | archive <id> | delete <id> --yes> [--host <id>] [--json]`.
//!
//! Safety guardrail: `delete <id>` is strictly refused without explicit `--yes`.

use std::time::Duration;

use serde_json::{json, Value};

use super::browser_exec::{
    now_unix_ms, resolve_hub_base_url, resolve_hub_bearer_token, BrowserExecCliError,
    BrowserExecSessionRecord, BrowserExecStatus, BrowserExecTurnStatus, LocalBrowserExecStore,
    EXIT_INVALID, EXIT_NOT_FOUND, EXIT_OK, EXIT_REFUSED, EXIT_UNAVAILABLE,
};

pub const BROWSER_SESSION_CLI_USAGE: &str = "usage: ferryx-cli browser session <list [-n <N>] [--offset <N>] [--all] | inspect <id> | resume <id> [prompt...] | steer <id> <prompt...> | queue <id> <prompt...> | stop <id> | archive <id> | delete <id> --yes> [--host <id>] [--json]";

/// Route sentinel returned by `parse_browser_cli` when `browser session` is invoked directly.
pub const BROWSER_SESSION_ROUTE: &str = "`browser session` is handled by parse_browser_session_cli";

pub const DEFAULT_SESSION_LIST_LIMIT: usize = 20;
const HUB_SESSION_HTTP_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserSessionCliCommand {
    List {
        limit: usize,
        offset: usize,
        include_all: bool,
        host: Option<String>,
        json: bool,
    },
    Inspect {
        session_id: String,
        host: Option<String>,
        json: bool,
    },
    Resume {
        session_id: String,
        prompt: Option<String>,
        host: Option<String>,
        json: bool,
    },
    Steer {
        session_id: String,
        prompt: String,
        host: Option<String>,
        json: bool,
    },
    Queue {
        session_id: String,
        prompt: String,
        host: Option<String>,
        json: bool,
    },
    Stop {
        session_id: String,
        host: Option<String>,
        json: bool,
    },
    Archive {
        session_id: String,
        host: Option<String>,
        json: bool,
    },
    Delete {
        session_id: String,
        yes: bool,
        host: Option<String>,
        json: bool,
    },
}

impl BrowserSessionCliCommand {
    pub fn is_json(&self) -> bool {
        match self {
            Self::List { json, .. }
            | Self::Inspect { json, .. }
            | Self::Resume { json, .. }
            | Self::Steer { json, .. }
            | Self::Queue { json, .. }
            | Self::Stop { json, .. }
            | Self::Archive { json, .. }
            | Self::Delete { json, .. } => *json,
        }
    }

    pub fn host(&self) -> Option<&str> {
        match self {
            Self::List { host, .. }
            | Self::Inspect { host, .. }
            | Self::Resume { host, .. }
            | Self::Steer { host, .. }
            | Self::Queue { host, .. }
            | Self::Stop { host, .. }
            | Self::Archive { host, .. }
            | Self::Delete { host, .. } => host.as_deref(),
        }
    }
}

/// Parses `ferryx-cli browser session ...`; returns `None` for any other `browser` subcommand.
pub fn parse_browser_session_cli<I, T>(args: I) -> Option<Result<BrowserSessionCliCommand, String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|a| a.as_ref().to_string()).collect();
    if args.get(1).map(String::as_str) != Some("browser") {
        return None;
    }

    // Support `browser session ...`, `browser --host <id> session ...`, and `browser --host=<id> session ...`.
    let (leading_host, rest) = if args.get(2).map(String::as_str) == Some("session") {
        (None, &args[3..])
    } else if args.get(2).map(String::as_str) == Some("--host")
        && args.get(4).map(String::as_str) == Some("session")
    {
        let raw_host = args.get(3).map(String::as_str).unwrap_or("").trim();
        if raw_host.is_empty() {
            return Some(Err(format!(
                "missing value for --host; {BROWSER_SESSION_CLI_USAGE}"
            )));
        }
        (Some(raw_host.to_owned()), &args[5..])
    } else if let Some(raw_host) = args
        .get(2)
        .and_then(|s| s.strip_prefix("--host="))
        .filter(|_| args.get(3).map(String::as_str) == Some("session"))
    {
        let trimmed = raw_host.trim();
        if trimmed.is_empty() {
            return Some(Err(format!(
                "missing value for --host; {BROWSER_SESSION_CLI_USAGE}"
            )));
        }
        (Some(trimmed.to_owned()), &args[4..])
    } else {
        return None;
    };

    Some(parse_browser_session_subcommand(leading_host, rest))
}

fn take_val<'a>(args: &'a [String], idx: &mut usize, flag: &str) -> Result<&'a str, String> {
    let val = args
        .get(*idx + 1)
        .map(String::as_str)
        .filter(|v| !v.starts_with("--") && !v.trim().is_empty())
        .ok_or_else(|| format!("missing value for {flag}; {BROWSER_SESSION_CLI_USAGE}"))?;
    *idx += 1;
    Ok(val)
}

fn parse_usize_flag(flag: &str, raw: &str, min: usize) -> Result<usize, String> {
    let value: usize = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid {flag} `{raw}`: expected non-negative integer"))?;
    if value < min {
        return Err(format!("invalid {flag} `{raw}`: must be >= {min}"));
    }
    Ok(value)
}

fn parse_browser_session_subcommand(
    leading_host: Option<String>,
    args: &[String],
) -> Result<BrowserSessionCliCommand, String> {
    let mut host = leading_host;
    let mut json_out = false;
    let mut idx = 0;

    // Allow leading `--host <id>` and `--json` before the action verb.
    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "--json" {
            json_out = true;
            idx += 1;
        } else if tok == "--host" {
            host = Some(take_val(args, &mut idx, "--host")?.trim().to_owned());
            idx += 1;
        } else if let Some(val) = tok.strip_prefix("--host=") {
            if val.trim().is_empty() {
                return Err(format!("missing value for --host; {BROWSER_SESSION_CLI_USAGE}"));
            }
            host = Some(val.trim().to_owned());
            idx += 1;
        } else {
            break;
        }
    }

    let sub = args
        .get(idx)
        .map(String::as_str)
        .ok_or_else(|| BROWSER_SESSION_CLI_USAGE.to_owned())?;
    let tail = &args[idx + 1..];

    match sub {
        "list" => {
            let mut limit = DEFAULT_SESSION_LIST_LIMIT;
            let mut offset = 0usize;
            let mut include_all = false;
            let mut i = 0;
            while i < tail.len() {
                let tok = tail[i].as_str();
                if tok == "-n" || tok == "--limit" {
                    let raw = take_val(tail, &mut i, tok)?;
                    limit = parse_usize_flag(tok, raw, 1)?;
                } else if let Some(val) = tok.strip_prefix("--limit=") {
                    limit = parse_usize_flag("--limit", val, 1)?;
                } else if tok == "--offset" {
                    let raw = take_val(tail, &mut i, "--offset")?;
                    offset = parse_usize_flag("--offset", raw, 0)?;
                } else if let Some(val) = tok.strip_prefix("--offset=") {
                    offset = parse_usize_flag("--offset", val, 0)?;
                } else if tok == "--all" {
                    include_all = true;
                } else if tok == "--host" {
                    host = Some(take_val(tail, &mut i, "--host")?.trim().to_owned());
                } else if let Some(val) = tok.strip_prefix("--host=") {
                    if val.trim().is_empty() {
                        return Err(format!("missing value for --host; {BROWSER_SESSION_CLI_USAGE}"));
                    }
                    host = Some(val.trim().to_owned());
                } else if tok == "--json" {
                    json_out = true;
                } else {
                    return Err(format!(
                        "unknown argument `{tok}` for `browser session list`; {BROWSER_SESSION_CLI_USAGE}"
                    ));
                }
                i += 1;
            }
            Ok(BrowserSessionCliCommand::List {
                limit,
                offset,
                include_all,
                host,
                json: json_out,
            })
        }
        "inspect" | "stop" | "archive" => {
            let mut session_id: Option<String> = None;
            let mut i = 0;
            while i < tail.len() {
                let tok = tail[i].as_str();
                if tok == "--host" {
                    host = Some(take_val(tail, &mut i, "--host")?.trim().to_owned());
                } else if let Some(val) = tok.strip_prefix("--host=") {
                    if val.trim().is_empty() {
                        return Err(format!("missing value for --host; {BROWSER_SESSION_CLI_USAGE}"));
                    }
                    host = Some(val.trim().to_owned());
                } else if tok == "--json" {
                    json_out = true;
                } else if tok.starts_with('-') {
                    return Err(format!(
                        "unknown option `{tok}` for `browser session {sub}`; {BROWSER_SESSION_CLI_USAGE}"
                    ));
                } else if session_id.is_none() {
                    session_id = Some(tok.trim().to_owned());
                } else {
                    return Err(format!(
                        "unexpected extra argument `{tok}` for `browser session {sub}`; {BROWSER_SESSION_CLI_USAGE}"
                    ));
                }
                i += 1;
            }
            let session_id = session_id
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("missing session id for `browser session {sub}`; {BROWSER_SESSION_CLI_USAGE}"))?;
            Ok(match sub {
                "inspect" => BrowserSessionCliCommand::Inspect {
                    session_id,
                    host,
                    json: json_out,
                },
                "stop" => BrowserSessionCliCommand::Stop {
                    session_id,
                    host,
                    json: json_out,
                },
                _ => BrowserSessionCliCommand::Archive {
                    session_id,
                    host,
                    json: json_out,
                },
            })
        }
        "resume" | "steer" | "queue" => {
            let mut session_id: Option<String> = None;
            let mut words: Vec<String> = Vec::new();
            let mut literal = false;
            let mut i = 0;
            while i < tail.len() {
                let tok = tail[i].as_str();
                if !literal {
                    if tok == "--" {
                        literal = true;
                        i += 1;
                        continue;
                    }
                    if tok == "--host" {
                        host = Some(take_val(tail, &mut i, "--host")?.trim().to_owned());
                        i += 1;
                        continue;
                    }
                    if let Some(val) = tok.strip_prefix("--host=") {
                        if val.trim().is_empty() {
                            return Err(format!(
                                "missing value for --host; {BROWSER_SESSION_CLI_USAGE}"
                            ));
                        }
                        host = Some(val.trim().to_owned());
                        i += 1;
                        continue;
                    }
                    if tok == "--json" {
                        json_out = true;
                        i += 1;
                        continue;
                    }
                    if tok.starts_with('-') && words.is_empty() {
                        return Err(format!(
                            "unknown option `{tok}` for `browser session {sub}`; {BROWSER_SESSION_CLI_USAGE}"
                        ));
                    }
                }
                if session_id.is_none() {
                    session_id = Some(tok.trim().to_owned());
                } else {
                    words.push(tok.to_owned());
                }
                i += 1;
            }
            let session_id = session_id
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("missing session id for `browser session {sub}`; {BROWSER_SESSION_CLI_USAGE}"))?;
            let prompt = words.join(" ").trim().to_owned();
            match sub {
                "resume" => Ok(BrowserSessionCliCommand::Resume {
                    session_id,
                    prompt: (!prompt.is_empty()).then_some(prompt),
                    host,
                    json: json_out,
                }),
                "steer" => {
                    if prompt.is_empty() {
                        return Err(format!(
                            "missing prompt for `browser session steer`; {BROWSER_SESSION_CLI_USAGE}"
                        ));
                    }
                    Ok(BrowserSessionCliCommand::Steer {
                        session_id,
                        prompt,
                        host,
                        json: json_out,
                    })
                }
                _ => {
                    if prompt.is_empty() {
                        return Err(format!(
                            "missing prompt for `browser session queue`; {BROWSER_SESSION_CLI_USAGE}"
                        ));
                    }
                    Ok(BrowserSessionCliCommand::Queue {
                        session_id,
                        prompt,
                        host,
                        json: json_out,
                    })
                }
            }
        }
        "delete" => {
            let mut session_id: Option<String> = None;
            let mut yes = false;
            let mut i = 0;
            while i < tail.len() {
                let tok = tail[i].as_str();
                if tok == "--yes" {
                    yes = true;
                } else if tok == "--host" {
                    host = Some(take_val(tail, &mut i, "--host")?.trim().to_owned());
                } else if let Some(val) = tok.strip_prefix("--host=") {
                    if val.trim().is_empty() {
                        return Err(format!("missing value for --host; {BROWSER_SESSION_CLI_USAGE}"));
                    }
                    host = Some(val.trim().to_owned());
                } else if tok == "--json" {
                    json_out = true;
                } else if tok.starts_with('-') {
                    return Err(format!(
                        "unknown option `{tok}` for `browser session delete`; {BROWSER_SESSION_CLI_USAGE}"
                    ));
                } else if session_id.is_none() {
                    session_id = Some(tok.trim().to_owned());
                } else {
                    return Err(format!(
                        "unexpected extra argument `{tok}` for `browser session delete`; {BROWSER_SESSION_CLI_USAGE}"
                    ));
                }
                i += 1;
            }
            let session_id = session_id
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("missing session id for `browser session delete`; {BROWSER_SESSION_CLI_USAGE}"))?;
            if !yes {
                return Err(format!(
                    "refusing to delete browser session `{session_id}` without explicit --yes confirmation"
                ));
            }
            Ok(BrowserSessionCliCommand::Delete {
                session_id,
                yes,
                host,
                json: json_out,
            })
        }
        other => Err(format!(
            "unknown `browser session` subcommand `{other}`; {BROWSER_SESSION_CLI_USAGE}"
        )),
    }
}

/// Executes a parsed `browser session` command against the Hub HTTP API (when `hub_base_url` is
/// provided) or directly against `store` (local durable `<data>/browser/exec-sessions.json`).
pub async fn execute_browser_session_cli(
    command: &BrowserSessionCliCommand,
    store: &LocalBrowserExecStore,
    hub_base_url: Option<&str>,
) -> Result<String, BrowserExecCliError> {
    if let BrowserSessionCliCommand::Delete {
        session_id,
        yes: false,
        ..
    } = command
    {
        return Err(BrowserExecCliError::new(
            "DELETE_CONFIRM_REQUIRED",
            format!(
                "refusing to delete browser session `{session_id}` without explicit --yes confirmation"
            ),
            EXIT_REFUSED,
        ));
    }

    if let Some(base_url) = hub_base_url.map(str::trim).filter(|s| !s.is_empty()) {
        return execute_via_hub(command, base_url).await;
    }

    execute_via_local_store(command, store)
}

async fn execute_via_hub(
    command: &BrowserSessionCliCommand,
    base_url: &str,
) -> Result<String, BrowserExecCliError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(HUB_SESSION_HTTP_TIMEOUT_SECS))
        .build()
        .map_err(|err| {
            BrowserExecCliError::new(
                "HTTP_CLIENT_ERROR",
                format!("failed to initialize HTTP client: {err}"),
                EXIT_UNAVAILABLE,
            )
        })?;
    let base = base_url.trim_end_matches('/');
    let token = resolve_hub_bearer_token();

    let mut req = match command {
        BrowserSessionCliCommand::List {
            limit,
            offset,
            include_all,
            host,
            ..
        } => {
            let mut url = format!(
                "{base}/api/browser/sessions?limit={limit}&offset={offset}&includeArchived={include_all}&includeUnsaved={include_all}"
            );
            if let Some(h) = host.as_deref() {
                url.push_str(&format!("&host={}", percent_encode(h)));
            }
            client.get(url)
        }
        BrowserSessionCliCommand::Inspect {
            session_id, host, ..
        } => {
            let mut url = format!("{base}/api/browser/sessions/{}", percent_encode(session_id));
            if let Some(h) = host.as_deref() {
                url.push_str(&format!("?host={}", percent_encode(h)));
            }
            client.get(url)
        }
        BrowserSessionCliCommand::Resume {
            session_id,
            prompt,
            host,
            ..
        } => client
            .post(format!(
                "{base}/api/browser/sessions/{}/resume",
                percent_encode(session_id)
            ))
            .json(&json!({ "prompt": prompt, "host": host })),
        BrowserSessionCliCommand::Steer {
            session_id,
            prompt,
            host,
            ..
        } => client
            .post(format!(
                "{base}/api/browser/sessions/{}/steer",
                percent_encode(session_id)
            ))
            .json(&json!({ "prompt": prompt, "host": host })),
        BrowserSessionCliCommand::Queue {
            session_id,
            prompt,
            host,
            ..
        } => client
            .post(format!(
                "{base}/api/browser/sessions/{}/queue",
                percent_encode(session_id)
            ))
            .json(&json!({ "prompt": prompt, "host": host })),
        BrowserSessionCliCommand::Stop {
            session_id, host, ..
        } => client
            .post(format!(
                "{base}/api/browser/sessions/{}/stop",
                percent_encode(session_id)
            ))
            .json(&json!({ "host": host })),
        BrowserSessionCliCommand::Archive {
            session_id, host, ..
        } => client
            .post(format!(
                "{base}/api/browser/sessions/{}/archive",
                percent_encode(session_id)
            ))
            .json(&json!({ "host": host })),
        BrowserSessionCliCommand::Delete {
            session_id, host, ..
        } => {
            let mut url = format!("{base}/api/browser/sessions/{}", percent_encode(session_id));
            if let Some(h) = host.as_deref() {
                url.push_str(&format!("?host={}", percent_encode(h)));
            }
            client.delete(url)
        }
    };

    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }

    let resp = req.send().await.map_err(|err| {
        BrowserExecCliError::new(
            "HUB_UNAVAILABLE",
            format!("Ferryx Hub at {base} is unreachable: {err}"),
            EXIT_UNAVAILABLE,
        )
    })?;

    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let parsed = serde_json::from_str::<Value>(&body_text).ok();
        let code = parsed
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(Value::as_str)
            .unwrap_or(match status.as_u16() {
                400 => "INVALID_REQUEST",
                403 => "FORBIDDEN",
                404 => "SESSION_NOT_FOUND",
                _ => "HUB_SESSION_ERROR",
            })
            .to_owned();
        let message = parsed
            .as_ref()
            .and_then(|v| v.get("message").or_else(|| v.get("error")))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("hub returned HTTP {}: {}", status.as_u16(), body_text.trim()));
        let exit_code = match status.as_u16() {
            400 => EXIT_INVALID,
            403 => EXIT_REFUSED,
            404 => EXIT_NOT_FOUND,
            _ => EXIT_UNAVAILABLE,
        };
        return Err(BrowserExecCliError::new(code, message, exit_code));
    }

    let value: Value = serde_json::from_str(&body_text).map_err(|err| {
        BrowserExecCliError::new(
            "INVALID_RESPONSE",
            format!("hub returned invalid JSON: {err}"),
            EXIT_UNAVAILABLE,
        )
    })?;

    format_browser_session_value(command, &value)
        .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))
}

fn execute_via_local_store(
    command: &BrowserSessionCliCommand,
    store: &LocalBrowserExecStore,
) -> Result<String, BrowserExecCliError> {
    let mut data = store
        .load()
        .map_err(|msg| BrowserExecCliError::new("STORE_ERROR", msg, EXIT_UNAVAILABLE))?;

    match command {
        BrowserSessionCliCommand::List {
            limit,
            offset,
            include_all,
            host,
            json: json_out,
        } => {
            let mut sessions: Vec<BrowserExecSessionRecord> = data
                .sessions
                .into_iter()
                .filter(|s| *include_all || s.status != BrowserExecStatus::Archived)
                .filter(|s| *include_all || (s.save_session && !s.incognito))
                .filter(|s| {
                    host.as_deref()
                        .is_none_or(|h| s.host.as_deref().is_some_and(|sh| sh.eq_ignore_ascii_case(h)))
                })
                .collect();
            sessions.sort_by(|a, b| {
                b.updated_at_ms
                    .cmp(&a.updated_at_ms)
                    .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let total = sessions.len();
            let effective_limit = (*limit).clamp(1, 500);
            let page: Vec<BrowserExecSessionRecord> = sessions
                .into_iter()
                .skip(*offset)
                .take(effective_limit)
                .collect();
            let has_more = offset.saturating_add(page.len()) < total;
            let payload = json!({
                "ok": true,
                "sessions": page,
                "total": total,
                "limit": effective_limit,
                "offset": offset,
                "hasMore": has_more,
                "saveSessionsDefault": data.save_sessions_default,
            });
            format_list_output(&payload, *json_out)
                .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))
        }
        BrowserSessionCliCommand::Inspect {
            session_id,
            json: json_out,
            ..
        } => {
            let session = data
                .sessions
                .iter()
                .find(|s| s.id == *session_id)
                .ok_or_else(|| {
                    BrowserExecCliError::new(
                        "SESSION_NOT_FOUND",
                        format!("browser exec session `{session_id}` not found"),
                        EXIT_NOT_FOUND,
                    )
                })?;
            format_single_session_output("inspect", session, *json_out)
                .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))
        }
        BrowserSessionCliCommand::Resume {
            session_id,
            prompt,
            json: json_out,
            ..
        } => {
            let updated = {
                let session = data
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == *session_id)
                    .ok_or_else(|| {
                        BrowserExecCliError::new(
                            "SESSION_NOT_FOUND",
                            format!("browser exec session `{session_id}` not found"),
                            EXIT_NOT_FOUND,
                        )
                    })?;
                if session.status == BrowserExecStatus::Archived {
                    return Err(BrowserExecCliError::new(
                        "SESSION_ARCHIVED",
                        format!("cannot resume archived browser exec session `{session_id}`"),
                        EXIT_REFUSED,
                    ));
                }
                if let Some(p) = prompt.as_deref() {
                    session.queued_prompts.push_back(p.to_owned());
                } else if session.steer_prompt.is_none() && session.queued_prompts.is_empty() {
                    match session.status {
                        BrowserExecStatus::WaitingUser => {
                            session.queued_prompts.push_back(
                                "Continue from where you paused after user handoff.".to_owned(),
                            );
                        }
                        BrowserExecStatus::Stopped => {
                            let continuation = session
                                .turns
                                .iter()
                                .rev()
                                .find(|t| {
                                    matches!(
                                        t.status,
                                        BrowserExecTurnStatus::Stopped
                                            | BrowserExecTurnStatus::Interrupted
                                    )
                                })
                                .map(|t| t.prompt.clone())
                                .unwrap_or_else(|| "Continue the previous browser task.".to_owned());
                            session.queued_prompts.push_back(continuation);
                        }
                        _ => {
                            return Err(BrowserExecCliError::new(
                                "INVALID_REQUEST",
                                format!(
                                    "browser exec session `{session_id}` has no pending work; provide a follow-up prompt"
                                ),
                                EXIT_INVALID,
                            ));
                        }
                    }
                }
                session.status = BrowserExecStatus::Queued;
                session.error = None;
                session.updated_at_ms = now_unix_ms();
                session.clone()
            };
            store
                .save(&data)
                .map_err(|msg| BrowserExecCliError::new("STORE_ERROR", msg, EXIT_UNAVAILABLE))?;
            format_single_session_output("resume", &updated, *json_out)
                .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))
        }
        BrowserSessionCliCommand::Steer {
            session_id,
            prompt,
            json: json_out,
            ..
        } => {
            let updated = {
                let session = data
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == *session_id)
                    .ok_or_else(|| {
                        BrowserExecCliError::new(
                            "SESSION_NOT_FOUND",
                            format!("browser exec session `{session_id}` not found"),
                            EXIT_NOT_FOUND,
                        )
                    })?;
                if session.status == BrowserExecStatus::Archived {
                    return Err(BrowserExecCliError::new(
                        "SESSION_ARCHIVED",
                        format!("cannot steer archived browser exec session `{session_id}`"),
                        EXIT_REFUSED,
                    ));
                }
                let now = now_unix_ms();
                session.steer_prompt = Some(prompt.clone());
                for turn in session.turns.iter_mut().rev() {
                    if turn.status == BrowserExecTurnStatus::Running {
                        turn.status = BrowserExecTurnStatus::Interrupted;
                        turn.finished_at_ms.get_or_insert(now);
                        break;
                    }
                }
                if session.status != BrowserExecStatus::Running {
                    session.status = BrowserExecStatus::Queued;
                }
                session.updated_at_ms = now;
                session.clone()
            };
            store
                .save(&data)
                .map_err(|msg| BrowserExecCliError::new("STORE_ERROR", msg, EXIT_UNAVAILABLE))?;
            format_single_session_output("steer", &updated, *json_out)
                .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))
        }
        BrowserSessionCliCommand::Queue {
            session_id,
            prompt,
            json: json_out,
            ..
        } => {
            let updated = {
                let session = data
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == *session_id)
                    .ok_or_else(|| {
                        BrowserExecCliError::new(
                            "SESSION_NOT_FOUND",
                            format!("browser exec session `{session_id}` not found"),
                            EXIT_NOT_FOUND,
                        )
                    })?;
                if session.status == BrowserExecStatus::Archived {
                    return Err(BrowserExecCliError::new(
                        "SESSION_ARCHIVED",
                        format!("cannot queue prompt on archived browser exec session `{session_id}`"),
                        EXIT_REFUSED,
                    ));
                }
                session.queued_prompts.push_back(prompt.clone());
                if matches!(
                    session.status,
                    BrowserExecStatus::Completed
                        | BrowserExecStatus::Stopped
                        | BrowserExecStatus::Failed
                ) {
                    session.status = BrowserExecStatus::Queued;
                }
                session.updated_at_ms = now_unix_ms();
                session.clone()
            };
            store
                .save(&data)
                .map_err(|msg| BrowserExecCliError::new("STORE_ERROR", msg, EXIT_UNAVAILABLE))?;
            format_single_session_output("queue", &updated, *json_out)
                .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))
        }
        BrowserSessionCliCommand::Stop {
            session_id,
            json: json_out,
            ..
        } => {
            let updated = {
                let session = data
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == *session_id)
                    .ok_or_else(|| {
                        BrowserExecCliError::new(
                            "SESSION_NOT_FOUND",
                            format!("browser exec session `{session_id}` not found"),
                            EXIT_NOT_FOUND,
                        )
                    })?;
                if session.status == BrowserExecStatus::Archived {
                    return Err(BrowserExecCliError::new(
                        "SESSION_ARCHIVED",
                        format!("cannot stop archived browser exec session `{session_id}`"),
                        EXIT_REFUSED,
                    ));
                }
                let now = now_unix_ms();
                session.steer_prompt = None;
                session.status = BrowserExecStatus::Stopped;
                for turn in session.turns.iter_mut().rev() {
                    if turn.status == BrowserExecTurnStatus::Running {
                        turn.status = BrowserExecTurnStatus::Stopped;
                        turn.finished_at_ms.get_or_insert(now);
                    }
                }
                session.updated_at_ms = now;
                session.clone()
            };
            store
                .save(&data)
                .map_err(|msg| BrowserExecCliError::new("STORE_ERROR", msg, EXIT_UNAVAILABLE))?;
            format_single_session_output("stop", &updated, *json_out)
                .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))
        }
        BrowserSessionCliCommand::Archive {
            session_id,
            json: json_out,
            ..
        } => {
            let updated = {
                let session = data
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == *session_id)
                    .ok_or_else(|| {
                        BrowserExecCliError::new(
                            "SESSION_NOT_FOUND",
                            format!("browser exec session `{session_id}` not found"),
                            EXIT_NOT_FOUND,
                        )
                    })?;
                let now = now_unix_ms();
                session.steer_prompt = None;
                session.status = BrowserExecStatus::Archived;
                session.updated_at_ms = now;
                session.clone()
            };
            store
                .save(&data)
                .map_err(|msg| BrowserExecCliError::new("STORE_ERROR", msg, EXIT_UNAVAILABLE))?;
            format_single_session_output("archive", &updated, *json_out)
                .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err, EXIT_UNAVAILABLE))
        }
        BrowserSessionCliCommand::Delete {
            session_id,
            json: json_out,
            ..
        } => {
            let before = data.sessions.len();
            data.sessions.retain(|s| s.id != *session_id);
            if data.sessions.len() == before {
                return Err(BrowserExecCliError::new(
                    "SESSION_NOT_FOUND",
                    format!("browser exec session `{session_id}` not found"),
                    EXIT_NOT_FOUND,
                ));
            }
            store
                .save(&data)
                .map_err(|msg| BrowserExecCliError::new("STORE_ERROR", msg, EXIT_UNAVAILABLE))?;
            if *json_out {
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "deleted": true,
                    "sessionId": session_id,
                }))
                .map_err(|err| BrowserExecCliError::new("FORMAT_ERROR", err.to_string(), EXIT_UNAVAILABLE))
            } else {
                Ok(format!("Deleted browser exec session {session_id}."))
            }
        }
    }
}

fn format_browser_session_value(
    command: &BrowserSessionCliCommand,
    value: &Value,
) -> Result<String, String> {
    if command.is_json() {
        return serde_json::to_string_pretty(value).map_err(|e| e.to_string());
    }
    match command {
        BrowserSessionCliCommand::List { .. } => format_list_output(value, false),
        BrowserSessionCliCommand::Delete { session_id, .. } => {
            Ok(format!("Deleted browser exec session {session_id}."))
        }
        _ => {
            let session_val = value.get("session").unwrap_or(value);
            if let Ok(session) = serde_json::from_value::<BrowserExecSessionRecord>(session_val.clone())
            {
                let verb = match command {
                    BrowserSessionCliCommand::Inspect { .. } => "inspect",
                    BrowserSessionCliCommand::Resume { .. } => "resume",
                    BrowserSessionCliCommand::Steer { .. } => "steer",
                    BrowserSessionCliCommand::Queue { .. } => "queue",
                    BrowserSessionCliCommand::Stop { .. } => "stop",
                    BrowserSessionCliCommand::Archive { .. } => "archive",
                    _ => "session",
                };
                return format_single_session_output(verb, &session, false);
            }
            serde_json::to_string_pretty(value).map_err(|e| e.to_string())
        }
    }
}

fn format_list_output(value: &Value, json_out: bool) -> Result<String, String> {
    if json_out {
        return serde_json::to_string_pretty(value).map_err(|e| e.to_string());
    }
    let sessions = value
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = value
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(sessions.len() as u64);
    if sessions.is_empty() {
        return Ok("No browser exec sessions found.".to_owned());
    }
    let mut lines = Vec::with_capacity(sessions.len() + 1);
    for entry in &sessions {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("?");
        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let title = entry.get("title").and_then(Value::as_str).unwrap_or("");
        let profile = if entry.get("incognito").and_then(Value::as_bool) == Some(true) {
            "incognito"
        } else {
            entry
                .get("profile")
                .and_then(Value::as_str)
                .unwrap_or("default")
        };
        lines.push(format!("{id}\t{status}\t{profile}\t{title}"));
    }
    lines.push(format!("total: {total}"));
    Ok(lines.join("\n"))
}

fn format_single_session_output(
    action: &str,
    session: &BrowserExecSessionRecord,
    json_out: bool,
) -> Result<String, String> {
    if json_out {
        return serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": action,
            "session": session,
        }))
        .map_err(|e| e.to_string());
    }
    let mut lines = vec![
        format!("session: {}", session.id),
        format!("title: {}", session.title),
        format!("status: {}", session.status),
        format!("turns: {}", session.turns.len()),
        format!("queued: {}", session.queued_prompts.len()),
    ];
    if let Some(steer) = session.steer_prompt.as_deref() {
        lines.push(format!("steerPrompt: {steer}"));
    }
    if let Some(host) = session.host.as_deref() {
        lines.push(format!("host: {host}"));
    }
    if let Some(answer) = session.last_answer.as_deref() {
        lines.push(format!("lastAnswer: {answer}"));
    }
    Ok(lines.join("\n"))
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Entry point matching `browser_sync::run_browser_sync_cli` / `browser_login::run_browser_login_cli`.
pub fn run_browser_session_cli(command: BrowserSessionCliCommand) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    let store = LocalBrowserExecStore::default_location()?;
    let hub_url = resolve_hub_base_url();
    let output = runtime
        .block_on(execute_browser_session_cli(
            &command,
            &store,
            hub_url.as_deref(),
        ))
        .map_err(|err| err.format_display(command.is_json()))?;
    println!("{output}");
    Ok(())
}

/// Full exit-code entry point for `ferryx-cli browser session ...`.
pub fn run_browser_session_cli_with_exit(args: &[String]) -> i32 {
    let json_flag = args.iter().any(|a| a == "--json");
    let command = match parse_browser_session_cli(args) {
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
            eprintln!("{BROWSER_SESSION_CLI_USAGE}");
            return EXIT_INVALID;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let cli_err =
                BrowserExecCliError::new("INTERNAL_ERROR", err.to_string(), EXIT_UNAVAILABLE);
            if command.is_json() {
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
            if command.is_json() {
                println!("{}", cli_err.format_display(true));
            } else {
                eprintln!("{}", cli_err.format_display(false));
            }
            return EXIT_UNAVAILABLE;
        }
    };
    let hub_url = resolve_hub_base_url();
    match runtime.block_on(execute_browser_session_cli(
        &command,
        &store,
        hub_url.as_deref(),
    )) {
        Ok(output) => {
            println!("{output}");
            EXIT_OK
        }
        Err(err) => {
            if command.is_json() {
                println!("{}", err.format_display(true));
            } else {
                eprintln!("{}", err.format_display(false));
            }
            err.exit_code
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use super::super::browser_exec::{
        BrowserExecEffort, BrowserExecPermission, BrowserExecSpeed, BrowserExecStoreData,
    };
    use axum::{
        extract::Path as AxumPath,
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };

    fn sample_session(id: &str, status: BrowserExecStatus) -> BrowserExecSessionRecord {
        BrowserExecSessionRecord {
            id: id.to_owned(),
            title: format!("Session {id}"),
            status,
            profile: Some("work".to_owned()),
            incognito: false,
            host: Some("air".to_owned()),
            model: None,
            effort: BrowserExecEffort::Medium,
            speed: BrowserExecSpeed::Default,
            permission: BrowserExecPermission::Guard,
            timeout_secs: 300,
            save_session: true,
            agent_label: None,
            active_tab_id: Some("tab-1".to_owned()),
            turns: Vec::new(),
            queued_prompts: VecDeque::new(),
            steer_prompt: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
            last_answer: Some("initial answer".to_owned()),
            error: None,
        }
    }

    #[test]
    fn parse_browser_session_subcommands_flags_and_delete_guardrail() {
        assert!(parse_browser_session_cli(["ferryx-cli", "browser", "list"]).is_none());

        assert_eq!(
            parse_browser_session_cli([
                "ferryx-cli",
                "browser",
                "session",
                "list",
                "-n",
                "10",
                "--offset",
                "5",
                "--all",
                "--host",
                "air",
                "--json",
            ]),
            Some(Ok(BrowserSessionCliCommand::List {
                limit: 10,
                offset: 5,
                include_all: true,
                host: Some("air".into()),
                json: true,
            }))
        );

        assert_eq!(
            parse_browser_session_cli([
                "ferryx-cli",
                "browser",
                "session",
                "inspect",
                "bses_123",
                "--json",
            ]),
            Some(Ok(BrowserSessionCliCommand::Inspect {
                session_id: "bses_123".into(),
                host: None,
                json: true,
            }))
        );

        assert_eq!(
            parse_browser_session_cli([
                "ferryx-cli",
                "browser",
                "session",
                "resume",
                "bses_123",
                "continue",
                "checking",
                "pricing",
            ]),
            Some(Ok(BrowserSessionCliCommand::Resume {
                session_id: "bses_123".into(),
                prompt: Some("continue checking pricing".into()),
                host: None,
                json: false,
            }))
        );

        assert_eq!(
            parse_browser_session_cli([
                "ferryx-cli",
                "browser",
                "session",
                "steer",
                "bses_123",
                "switch",
                "tab",
            ]),
            Some(Ok(BrowserSessionCliCommand::Steer {
                session_id: "bses_123".into(),
                prompt: "switch tab".into(),
                host: None,
                json: false,
            }))
        );

        assert_eq!(
            parse_browser_session_cli([
                "ferryx-cli",
                "browser",
                "session",
                "queue",
                "bses_123",
                "export",
                "csv",
            ]),
            Some(Ok(BrowserSessionCliCommand::Queue {
                session_id: "bses_123".into(),
                prompt: "export csv".into(),
                host: None,
                json: false,
            }))
        );

        assert_eq!(
            parse_browser_session_cli(["ferryx-cli", "browser", "session", "stop", "bses_123"]),
            Some(Ok(BrowserSessionCliCommand::Stop {
                session_id: "bses_123".into(),
                host: None,
                json: false,
            }))
        );

        assert_eq!(
            parse_browser_session_cli(["ferryx-cli", "browser", "session", "archive", "bses_123"]),
            Some(Ok(BrowserSessionCliCommand::Archive {
                session_id: "bses_123".into(),
                host: None,
                json: false,
            }))
        );

        // Delete MUST refuse without --yes!
        let missing_yes =
            parse_browser_session_cli(["ferryx-cli", "browser", "session", "delete", "bses_123"])
                .unwrap()
                .unwrap_err();
        assert!(missing_yes.contains("--yes"), "{missing_yes}");

        assert_eq!(
            parse_browser_session_cli([
                "ferryx-cli",
                "browser",
                "session",
                "delete",
                "bses_123",
                "--yes",
                "--json",
            ]),
            Some(Ok(BrowserSessionCliCommand::Delete {
                session_id: "bses_123".into(),
                yes: true,
                host: None,
                json: true,
            }))
        );

        // Invalid usages rejected cleanly.
        assert!(parse_browser_session_cli(["ferryx-cli", "browser", "session"])
            .unwrap()
            .is_err());
        assert!(parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "steer",
            "bses_123"
        ])
        .unwrap()
        .is_err());
        assert!(parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "queue",
            "bses_123"
        ])
        .unwrap()
        .is_err());
        assert_eq!(
            parse_browser_session_cli([
                "ferryx-cli",
                "browser",
                "--host=air",
                "session",
                "list",
                "--json",
            ]),
            Some(Ok(BrowserSessionCliCommand::List {
                limit: DEFAULT_SESSION_LIST_LIMIT,
                offset: 0,
                include_all: false,
                host: Some("air".into()),
                json: true,
            }))
        );

        assert!(parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "list",
            "-n",
            "0"
        ])
        .unwrap()
        .is_err());
    }

    #[tokio::test]
    async fn local_store_session_lifecycle_list_inspect_steer_queue_stop_archive_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBrowserExecStore::at(dir.path().join("exec-sessions.json"));
        store
            .save(&BrowserExecStoreData {
                version: 1,
                save_sessions_default: true,
                sessions: vec![
                    sample_session("bses_a", BrowserExecStatus::Completed),
                    sample_session("bses_b", BrowserExecStatus::Archived),
                ],
            })
            .unwrap();

        // Default list excludes archived; --all includes it.
        let list_cmd =
            parse_browser_session_cli(["ferryx-cli", "browser", "session", "list", "--json"])
                .unwrap()
                .unwrap();
        let list_out: Value = serde_json::from_str(
            &execute_browser_session_cli(&list_cmd, &store, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_out["total"], 1);
        assert_eq!(list_out["sessions"][0]["id"], "bses_a");

        let all_cmd = parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "list",
            "--all",
            "--json",
        ])
        .unwrap()
        .unwrap();
        let all_out: Value = serde_json::from_str(
            &execute_browser_session_cli(&all_cmd, &store, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(all_out["total"], 2);

        // Queue and steer mutate durable state.
        let q_cmd = parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "queue",
            "bses_a",
            "next",
            "step",
            "--json",
        ])
        .unwrap()
        .unwrap();
        let q_out: Value = serde_json::from_str(
            &execute_browser_session_cli(&q_cmd, &store, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(q_out["session"]["queuedPrompts"][0], "next step");

        let steer_cmd = parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "steer",
            "bses_a",
            "urgent",
            "pivot",
            "--json",
        ])
        .unwrap()
        .unwrap();
        let steer_out: Value = serde_json::from_str(
            &execute_browser_session_cli(&steer_cmd, &store, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(steer_out["session"]["steerPrompt"], "urgent pivot");

        // Programmatic Delete with yes=false is still refused.
        let refused = execute_browser_session_cli(
            &BrowserSessionCliCommand::Delete {
                session_id: "bses_a".into(),
                yes: false,
                host: None,
                json: true,
            },
            &store,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, "DELETE_CONFIRM_REQUIRED");
        assert_eq!(refused.exit_code, EXIT_REFUSED);

        // Stop -> Archive -> Delete with --yes.
        let stop_cmd = parse_browser_session_cli(["ferryx-cli", "browser", "session", "stop", "bses_a"])
            .unwrap()
            .unwrap();
        execute_browser_session_cli(&stop_cmd, &store, None)
            .await
            .unwrap();

        let archive_cmd =
            parse_browser_session_cli(["ferryx-cli", "browser", "session", "archive", "bses_a"])
                .unwrap()
                .unwrap();
        execute_browser_session_cli(&archive_cmd, &store, None)
            .await
            .unwrap();

        let del_cmd = parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "delete",
            "bses_a",
            "--yes",
            "--json",
        ])
        .unwrap()
        .unwrap();
        let del_out: Value = serde_json::from_str(
            &execute_browser_session_cli(&del_cmd, &store, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(del_out["deleted"], true);

        // Inspecting deleted session returns SESSION_NOT_FOUND.
        let inspect_deleted =
            parse_browser_session_cli(["ferryx-cli", "browser", "session", "inspect", "bses_a"])
                .unwrap()
                .unwrap();
        let err = execute_browser_session_cli(&inspect_deleted, &store, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "SESSION_NOT_FOUND");
        assert_eq!(err.exit_code, EXIT_NOT_FOUND);
    }

    #[tokio::test]
    async fn hub_http_dispatch_routes_session_actions_and_maps_404() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBrowserExecStore::at(dir.path().join("exec-sessions.json"));

        let app = Router::new()
            .route(
                "/api/browser/sessions",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "sessions": [sample_session("bses_hub_1", BrowserExecStatus::Running)],
                        "total": 1
                    }))
                }),
            )
            .route(
                "/api/browser/sessions/{id}",
                get(|AxumPath(id): AxumPath<String>| async move {
                    if id == "bses_missing" {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({
                                "code": "SESSION_NOT_FOUND",
                                "message": "not found"
                            })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({ "session": sample_session(&id, BrowserExecStatus::Running) })),
                    )
                })
                .delete(|AxumPath(id): AxumPath<String>| async move {
                    Json(json!({ "ok": true, "deleted": true, "sessionId": id }))
                }),
            )
            .route(
                "/api/browser/sessions/{id}/steer",
                post(|AxumPath(id): AxumPath<String>, Json(body): Json<Value>| async move {
                    let mut s = sample_session(&id, BrowserExecStatus::Running);
                    s.steer_prompt = body["prompt"].as_str().map(str::to_owned);
                    Json(json!({ "session": s }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let list_cmd =
            parse_browser_session_cli(["ferryx-cli", "browser", "session", "list", "--json"])
                .unwrap()
                .unwrap();
        let list_val: Value = serde_json::from_str(
            &execute_browser_session_cli(&list_cmd, &store, Some(&base_url))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_val["total"], 1);
        assert_eq!(list_val["sessions"][0]["id"], "bses_hub_1");

        let steer_cmd = parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "steer",
            "bses_hub_1",
            "open",
            "settings",
            "--json",
        ])
        .unwrap()
        .unwrap();
        let steer_val: Value = serde_json::from_str(
            &execute_browser_session_cli(&steer_cmd, &store, Some(&base_url))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(steer_val["session"]["steerPrompt"], "open settings");

        let missing_cmd =
            parse_browser_session_cli(["ferryx-cli", "browser", "session", "inspect", "bses_missing"])
                .unwrap()
                .unwrap();
        let not_found = execute_browser_session_cli(&missing_cmd, &store, Some(&base_url))
            .await
            .unwrap_err();
        assert_eq!(not_found.code, "SESSION_NOT_FOUND");
        assert_eq!(not_found.exit_code, EXIT_NOT_FOUND);

        let del_cmd = parse_browser_session_cli([
            "ferryx-cli",
            "browser",
            "session",
            "delete",
            "bses_hub_1",
            "--yes",
            "--json",
        ])
        .unwrap()
        .unwrap();
        let del_val: Value = serde_json::from_str(
            &execute_browser_session_cli(&del_cmd, &store, Some(&base_url))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(del_val["deleted"], true);

        server.abort();
    }
}
