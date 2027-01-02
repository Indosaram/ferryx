//! CLI for unified browser history & opt-in Context Awareness:
//! - `ferryx-cli browser history search [query...] [--limit <N>] [--since <dur>] [--source browser|app] [--json]`
//! - `ferryx-cli browser history read <id...> [--json]`
//! - `ferryx-cli browser history context-awareness <status|enable|disable|exclude-domain <d>|exclude-app <a>> [--json]`

use std::path::Path;

use serde_json::json;

use ferryx_browser::browser::library::context_awareness::{
    current_time_ms, merged_history_search, parse_since_duration_ms, read_unified_entries,
    CaptureSource, ContextAwarenessSettings, ContextAwarenessStore,
};

pub const BROWSER_HISTORY_CLI_USAGE: &str = "usage:\n  \
  ferryx-cli browser history search [query...] [--limit <N>] [--since <dur>] [--source browser|app] [--json]\n  \
  ferryx-cli browser history read <id...> [--json]\n  \
  ferryx-cli browser history context-awareness <status|enable|disable|exclude-domain <d>|exclude-app <a>> [--json]";

/// Route sentinel returned by `parse_browser_cli` when `browser history` is invoked directly.
#[allow(dead_code)]
pub(crate) const BROWSER_HISTORY_ROUTE: &str =
    "`browser history` is handled by parse_browser_history_cli";

const DEFAULT_SEARCH_LIMIT: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextAwarenessCliAction {
    Status,
    Enable,
    Disable,
    ExcludeDomain(String),
    ExcludeApp(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserHistoryCliCommand {
    Search {
        query: Option<String>,
        limit: usize,
        since: Option<String>,
        source: Option<CaptureSource>,
        json: bool,
    },
    Read {
        ids: Vec<String>,
        json: bool,
    },
    ContextAwareness {
        action: ContextAwarenessCliAction,
        json: bool,
    },
}

/// Parses `ferryx-cli browser history <search|read|context-awareness> ...`; returns `None` for
/// any other `browser` subcommand.
pub fn parse_browser_history_cli<I, T>(args: I) -> Option<Result<BrowserHistoryCliCommand, String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    if args.get(1).is_none_or(|arg| arg != "browser")
        || args.get(2).is_none_or(|arg| arg != "history")
    {
        return None;
    }
    Some(parse_browser_history_subcommand(&args[3..]))
}

fn parse_browser_history_subcommand(args: &[String]) -> Result<BrowserHistoryCliCommand, String> {
    let sub = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| BROWSER_HISTORY_CLI_USAGE.to_owned())?;
    let rest = &args[1..];
    match sub {
        "search" => {
            let mut query_words: Vec<String> = Vec::new();
            let mut limit = DEFAULT_SEARCH_LIMIT;
            let mut since: Option<String> = None;
            let mut source: Option<CaptureSource> = None;
            let mut json_out = false;
            let mut i = 0;
            while i < rest.len() {
                let arg = rest[i].as_str();
                if arg == "--json" {
                    json_out = true;
                    i += 1;
                } else if arg == "--limit" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| format!("missing value for --limit\n{BROWSER_HISTORY_CLI_USAGE}"))?;
                    limit = parse_limit(val)?;
                    i += 2;
                } else if let Some(val) = arg.strip_prefix("--limit=") {
                    limit = parse_limit(val)?;
                    i += 1;
                } else if arg == "--since" {
                    let val = rest
                        .get(i + 1)
                        .filter(|v| !v.starts_with("--") && !v.trim().is_empty())
                        .ok_or_else(|| format!("missing value for --since\n{BROWSER_HISTORY_CLI_USAGE}"))?;
                    since = Some(val.trim().to_owned());
                    i += 2;
                } else if let Some(val) = arg.strip_prefix("--since=") {
                    if val.trim().is_empty() {
                        return Err(format!("missing value for --since\n{BROWSER_HISTORY_CLI_USAGE}"));
                    }
                    since = Some(val.trim().to_owned());
                    i += 1;
                } else if arg == "--source" {
                    let val = rest
                        .get(i + 1)
                        .ok_or_else(|| format!("missing value for --source\n{BROWSER_HISTORY_CLI_USAGE}"))?;
                    source = Some(val.parse::<CaptureSource>()?);
                    i += 2;
                } else if let Some(val) = arg.strip_prefix("--source=") {
                    source = Some(val.parse::<CaptureSource>()?);
                    i += 1;
                } else if arg.starts_with("--") {
                    return Err(format!("unknown option `{arg}`\n{BROWSER_HISTORY_CLI_USAGE}"));
                } else {
                    query_words.push(arg.to_owned());
                    i += 1;
                }
            }
            let query = if query_words.is_empty() {
                None
            } else {
                Some(query_words.join(" "))
            };
            Ok(BrowserHistoryCliCommand::Search {
                query,
                limit,
                since,
                source,
                json: json_out,
            })
        }
        "read" => {
            let mut ids = Vec::new();
            let mut json_out = false;
            for arg in rest {
                if arg == "--json" {
                    json_out = true;
                } else if arg.starts_with("--") {
                    return Err(format!("unknown option `{arg}`\n{BROWSER_HISTORY_CLI_USAGE}"));
                } else if !arg.trim().is_empty() {
                    ids.push(arg.trim().to_owned());
                }
            }
            if ids.is_empty() {
                return Err(format!("missing capture/history id\n{BROWSER_HISTORY_CLI_USAGE}"));
            }
            Ok(BrowserHistoryCliCommand::Read {
                ids,
                json: json_out,
            })
        }
        "context-awareness" => {
            let mut positional = Vec::new();
            let mut json_out = false;
            for arg in rest {
                if arg == "--json" {
                    json_out = true;
                } else if arg.starts_with("--") {
                    return Err(format!("unknown option `{arg}`\n{BROWSER_HISTORY_CLI_USAGE}"));
                } else {
                    positional.push(arg.as_str());
                }
            }
            let action = match positional.as_slice() {
                ["status"] => ContextAwarenessCliAction::Status,
                ["enable"] => ContextAwarenessCliAction::Enable,
                ["disable"] => ContextAwarenessCliAction::Disable,
                ["exclude-domain", domain] if !domain.trim().is_empty() => {
                    ContextAwarenessCliAction::ExcludeDomain((*domain).trim().to_owned())
                }
                ["exclude-app", app] if !app.trim().is_empty() => {
                    ContextAwarenessCliAction::ExcludeApp((*app).trim().to_owned())
                }
                _ => return Err(BROWSER_HISTORY_CLI_USAGE.to_owned()),
            };
            Ok(BrowserHistoryCliCommand::ContextAwareness {
                action,
                json: json_out,
            })
        }
        _ => Err(BROWSER_HISTORY_CLI_USAGE.to_owned()),
    }
}

fn parse_limit(raw: &str) -> Result<usize, String> {
    let n = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("invalid `--limit` value `{raw}`: expected positive integer"))?;
    if n == 0 {
        return Err("`--limit` must be at least 1".to_owned());
    }
    Ok(n.min(500))
}

/// Executes a parsed `browser history` command against `data_dir` and returns formatted stdout.
pub fn execute_browser_history_cli(
    data_dir: &Path,
    command: BrowserHistoryCliCommand,
) -> Result<String, String> {
    execute_browser_history_cli_at(data_dir, command, current_time_ms())
}

fn execute_browser_history_cli_at(
    data_dir: &Path,
    command: BrowserHistoryCliCommand,
    now_ms: i64,
) -> Result<String, String> {
    match command {
        BrowserHistoryCliCommand::Search {
            query,
            limit,
            since,
            source,
            json: json_out,
        } => {
            let since_ms = since
                .as_deref()
                .map(|raw| parse_since_duration_ms(raw, now_ms))
                .transpose()?;
            let entries = merged_history_search(data_dir, query.as_deref(), limit, since_ms, source)
                .map_err(|e| e.to_string())?;
            if json_out {
                return serde_json::to_string_pretty(&json!({
                    "count": entries.len(),
                    "entries": entries,
                }))
                .map_err(|e| e.to_string());
            }
            if entries.is_empty() {
                return Ok("No matching history or context captures found.".to_owned());
            }
            let mut lines = Vec::with_capacity(entries.len());
            for entry in entries {
                let location = entry
                    .url
                    .as_deref()
                    .or(entry.app_name.as_deref())
                    .unwrap_or("-");
                lines.push(format!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    entry.id,
                    entry.kind,
                    entry.source,
                    entry.timestamp_ms,
                    entry.title,
                    location
                ));
            }
            Ok(lines.join("\n"))
        }
        BrowserHistoryCliCommand::Read { ids, json: json_out } => {
            let entries = read_unified_entries(data_dir, &ids).map_err(|e| e.to_string())?;
            if json_out {
                return serde_json::to_string_pretty(&json!({
                    "count": entries.len(),
                    "entries": entries,
                }))
                .map_err(|e| e.to_string());
            }
            if entries.is_empty() {
                return Err("no matching history or context entries found for the given IDs".into());
            }
            let mut blocks = Vec::with_capacity(entries.len());
            for entry in entries {
                let mut header = format!(
                    "=== {} ({}, {}) ===\nTitle: {}\nTimestamp: {}",
                    entry.id, entry.kind, entry.source, entry.title, entry.timestamp_ms
                );
                if let Some(url) = &entry.url {
                    header.push_str(&format!("\nURL: {url}"));
                }
                if let Some(app) = &entry.app_name {
                    header.push_str(&format!("\nApp: {app}"));
                }
                if !entry.summary.is_empty() {
                    header.push_str(&format!("\nSummary: {}", entry.summary));
                }
                header.push_str("\n\n");
                header.push_str(&entry.content_text);
                blocks.push(header);
            }
            Ok(blocks.join("\n\n"))
        }
        BrowserHistoryCliCommand::ContextAwareness {
            action,
            json: json_out,
        } => {
            let settings_path = ContextAwarenessSettings::default_path(data_dir);
            let db_path = ContextAwarenessStore::default_path(data_dir);
            let mut settings =
                ContextAwarenessSettings::load(&settings_path).map_err(|e| e.to_string())?;

            let mut changed = false;
            match &action {
                ContextAwarenessCliAction::Status => {}
                ContextAwarenessCliAction::Enable => {
                    if !settings.enabled {
                        settings.enabled = true;
                        changed = true;
                    }
                    settings.save(&settings_path).map_err(|e| e.to_string())?;
                }
                ContextAwarenessCliAction::Disable => {
                    if settings.enabled {
                        settings.enabled = false;
                        changed = true;
                    }
                    settings.save(&settings_path).map_err(|e| e.to_string())?;
                }
                ContextAwarenessCliAction::ExcludeDomain(domain) => {
                    changed = settings
                        .add_excluded_domain(domain)
                        .map_err(|e| e.to_string())?;
                    settings.save(&settings_path).map_err(|e| e.to_string())?;
                }
                ContextAwarenessCliAction::ExcludeApp(app) => {
                    changed = settings
                        .add_excluded_app(app)
                        .map_err(|e| e.to_string())?;
                    settings.save(&settings_path).map_err(|e| e.to_string())?;
                }
            }

            let capture_count = if db_path.is_file() {
                ContextAwarenessStore::open(&db_path)
                    .and_then(|s| s.count())
                    .unwrap_or(0)
            } else {
                0
            };

            if json_out {
                return serde_json::to_string_pretty(&json!({
                    "enabled": settings.enabled,
                    "retentionDays": settings.retention_days,
                    "excludedDomains": settings.excluded_domains,
                    "excludedApps": settings.excluded_apps,
                    "captureCount": capture_count,
                    "changed": changed,
                    "settingsPath": settings_path,
                    "databasePath": db_path,
                }))
                .map_err(|e| e.to_string());
            }

            let mut lines = vec![
                format!("enabled: {}", settings.enabled),
                format!("retentionDays: {}", settings.retention_days),
                format!("captureCount: {capture_count}"),
                format!(
                    "excludedDomains: {}",
                    if settings.excluded_domains.is_empty() {
                        "(none)".to_owned()
                    } else {
                        settings.excluded_domains.join(", ")
                    }
                ),
                format!(
                    "excludedApps: {}",
                    if settings.excluded_apps.is_empty() {
                        "(none)".to_owned()
                    } else {
                        settings.excluded_apps.join(", ")
                    }
                ),
            ];
            match action {
                ContextAwarenessCliAction::Status => {}
                ContextAwarenessCliAction::Enable => {
                    lines.push("Context Awareness enabled (opt-in active).".into());
                }
                ContextAwarenessCliAction::Disable => {
                    lines.push("Context Awareness disabled.".into());
                }
                ContextAwarenessCliAction::ExcludeDomain(d) => {
                    lines.push(format!("Excluded domain `{d}`."));
                }
                ContextAwarenessCliAction::ExcludeApp(a) => {
                    lines.push(format!("Excluded app `{a}`."));
                }
            }
            Ok(lines.join("\n"))
        }
    }
}

/// Entry point invoked by `cli::dispatch::run_browser`.
pub fn run_browser_history_cli(command: BrowserHistoryCliCommand) -> Result<(), String> {
    let data_dir = crate::browser::data_paths::process_data_root()
        .ok_or_else(|| "cannot determine Ferryx data directory".to_owned())?;
    let output = execute_browser_history_cli(&data_dir, command)?;
    println!("{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_browser::browser::library::context_awareness::ContextCaptureInput;
    use ferryx_browser::browser::library::history::HistoryStore;

    #[test]
    fn parses_history_search_read_and_context_awareness_commands() {
        assert_eq!(
            parse_browser_history_cli([
                "ferryx-cli",
                "browser",
                "history",
                "search",
                "rust",
                "async",
                "--limit",
                "15",
                "--since",
                "7d",
                "--source",
                "browser",
                "--json",
            ]),
            Some(Ok(BrowserHistoryCliCommand::Search {
                query: Some("rust async".into()),
                limit: 15,
                since: Some("7d".into()),
                source: Some(CaptureSource::Browser),
                json: true,
            }))
        );
        assert_eq!(
            parse_browser_history_cli(["ferryx-cli", "browser", "history", "search"]),
            Some(Ok(BrowserHistoryCliCommand::Search {
                query: None,
                limit: DEFAULT_SEARCH_LIMIT,
                since: None,
                source: None,
                json: false,
            }))
        );
        assert_eq!(
            parse_browser_history_cli([
                "ferryx-cli",
                "browser",
                "history",
                "read",
                "cap_1",
                "cap_2",
                "--json",
            ]),
            Some(Ok(BrowserHistoryCliCommand::Read {
                ids: vec!["cap_1".into(), "cap_2".into()],
                json: true,
            }))
        );
        assert_eq!(
            parse_browser_history_cli([
                "ferryx-cli",
                "browser",
                "history",
                "context-awareness",
                "exclude-domain",
                "bank.example.com",
            ]),
            Some(Ok(BrowserHistoryCliCommand::ContextAwareness {
                action: ContextAwarenessCliAction::ExcludeDomain("bank.example.com".into()),
                json: false,
            }))
        );
        assert!(parse_browser_history_cli(["ferryx-cli", "browser", "list"]).is_none());
        assert!(parse_browser_history_cli(["ferryx-cli", "browser", "history", "read"])
            .unwrap()
            .is_err());
    }

    #[test]
    fn executes_context_awareness_toggle_and_unified_search_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let status_raw = execute_browser_history_cli(
            dir.path(),
            BrowserHistoryCliCommand::ContextAwareness {
                action: ContextAwarenessCliAction::Status,
                json: true,
            },
        )
        .unwrap();
        let status_val: serde_json::Value = serde_json::from_str(&status_raw).unwrap();
        assert_eq!(status_val["enabled"], false);

        execute_browser_history_cli(
            dir.path(),
            BrowserHistoryCliCommand::ContextAwareness {
                action: ContextAwarenessCliAction::Enable,
                json: false,
            },
        )
        .unwrap();
        execute_browser_history_cli(
            dir.path(),
            BrowserHistoryCliCommand::ContextAwareness {
                action: ContextAwarenessCliAction::ExcludeDomain("bank.example.com".into()),
                json: false,
            },
        )
        .unwrap();
        execute_browser_history_cli(
            dir.path(),
            BrowserHistoryCliCommand::ContextAwareness {
                action: ContextAwarenessCliAction::ExcludeApp("1Password".into()),
                json: false,
            },
        )
        .unwrap();

        let settings = ContextAwarenessSettings::load(&ContextAwarenessSettings::default_path(
            dir.path(),
        ))
        .unwrap();
        assert!(settings.enabled);
        assert_eq!(settings.excluded_domains, vec!["bank.example.com"]);
        assert_eq!(settings.excluded_apps, vec!["1Password"]);

        let mut ctx =
            ContextAwarenessStore::open(&ContextAwarenessStore::default_path(dir.path())).unwrap();
        let cap = ctx
            .record_capture(
                &settings,
                ContextCaptureInput {
                    source: CaptureSource::Browser,
                    url: Some("https://docs.rs/sqlite".into()),
                    app_name: None,
                    title: "SQLite FTS5 Guide".into(),
                    summary: "Full-text search notes".into(),
                    content_text: "FTS5 supports BM25 ranking and snippet extraction.".into(),
                    captured_at_ms: 100_000,
                    profile_id: "default".into(),
                },
            )
            .unwrap();
        let mut hist = HistoryStore::open(&HistoryStore::default_path(dir.path())).unwrap();
        hist.record_visit(
            "https://sqlite.org/fts5.html",
            Some("SQLite FTS5 Extension"),
            200_000,
            false,
        )
        .unwrap();

        let search_json = execute_browser_history_cli_at(
            dir.path(),
            BrowserHistoryCliCommand::Search {
                query: Some("FTS5".into()),
                limit: 10,
                since: None,
                source: None,
                json: true,
            },
            300_000,
        )
        .unwrap();
        let search_val: serde_json::Value = serde_json::from_str(&search_json).unwrap();
        assert_eq!(search_val["count"], 2);

        let read_json = execute_browser_history_cli(
            dir.path(),
            BrowserHistoryCliCommand::Read {
                ids: vec![cap.id.clone()],
                json: true,
            },
        )
        .unwrap();
        let read_val: serde_json::Value = serde_json::from_str(&read_json).unwrap();
        assert_eq!(read_val["entries"][0]["id"], cap.id);
        assert!(read_val["entries"][0]["contentText"]
            .as_str()
            .unwrap()
            .contains("BM25"));
    }
}
