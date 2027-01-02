//! Read-only Markdown memory inspector CLI over Ferryx's memory directories (`<data>/memory` +
//! Hub agent memory directories, configurable via `FERRYX_MEMORY_DIR`):
//! - `ferryx-cli browser memory list [--json]`
//! - `ferryx-cli browser memory show <rel-path> [--json]`
//! - `ferryx-cli browser memory search <query...> [--limit <N>] [--json]`
//! - `ferryx-cli browser memory path [--json]`
//!
//! Security invariants:
//! - Strictly read-only.
//! - `show` canonicalizes inside the memory root and rejects `..`, absolute paths, non-`.md`
//!   files, and symlinks at any path component.

use serde_json::json;

pub use crate::browser_mcp::memory_mcp::memory_fs::{
    list_memory_files, read_memory_file, resolve_memory_roots, search_memory_files,
    validate_rel_memory_path, MemoryFileContent, MemoryFileEntry, MemoryRootsInfo,
    MemorySearchHit, FERRYX_MEMORY_DIR_ENV, MAX_MEMORY_FILE_BYTES,
};

pub const BROWSER_MEMORY_CLI_USAGE: &str = "usage:\n  \
  ferryx-cli browser memory list [--json]\n  \
  ferryx-cli browser memory show <rel-path> [--json]\n  \
  ferryx-cli browser memory search <query...> [--limit <N>] [--json]\n  \
  ferryx-cli browser memory path [--json]";

/// Route sentinel returned by `parse_browser_cli` when `browser memory` is invoked directly.
#[allow(dead_code)]
pub(crate) const BROWSER_MEMORY_ROUTE: &str =
    "`browser memory` is handled by parse_browser_memory_cli";

const DEFAULT_MEMORY_SEARCH_LIMIT: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserMemoryCliCommand {
    List {
        json: bool,
    },
    Show {
        rel_path: String,
        json: bool,
    },
    Search {
        query: String,
        limit: usize,
        json: bool,
    },
    Path {
        json: bool,
    },
}

/// Parses `ferryx-cli browser memory <list|show|search|path> ...`; returns `None` for any other
/// `browser` subcommand.
pub fn parse_browser_memory_cli<I, T>(args: I) -> Option<Result<BrowserMemoryCliCommand, String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    if args.get(1).is_none_or(|arg| arg != "browser")
        || args.get(2).is_none_or(|arg| arg != "memory")
    {
        return None;
    }
    Some(parse_browser_memory_subcommand(&args[3..]))
}

fn parse_limit(raw: &str) -> Result<usize, String> {
    let n = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("invalid `--limit` value `{raw}`: expected positive integer"))?;
    if n == 0 {
        return Err("`--limit` must be at least 1".to_owned());
    }
    Ok(n.min(100))
}

fn parse_browser_memory_subcommand(args: &[String]) -> Result<BrowserMemoryCliCommand, String> {
    let sub = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| BROWSER_MEMORY_CLI_USAGE.to_owned())?;
    let rest = &args[1..];
    match sub {
        "list" => {
            let mut json_out = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    other => {
                        return Err(format!("unknown option `{other}`\n{BROWSER_MEMORY_CLI_USAGE}"));
                    }
                }
            }
            Ok(BrowserMemoryCliCommand::List { json: json_out })
        }
        "path" => {
            let mut json_out = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    other => {
                        return Err(format!("unknown option `{other}`\n{BROWSER_MEMORY_CLI_USAGE}"));
                    }
                }
            }
            Ok(BrowserMemoryCliCommand::Path { json: json_out })
        }
        "show" => {
            let mut rel_path: Option<String> = None;
            let mut json_out = false;
            for arg in rest {
                if arg == "--json" {
                    json_out = true;
                } else if arg.starts_with("--") {
                    return Err(format!("unknown option `{arg}`\n{BROWSER_MEMORY_CLI_USAGE}"));
                } else if rel_path.is_some() {
                    return Err(format!(
                        "unexpected extra argument `{arg}`\n{BROWSER_MEMORY_CLI_USAGE}"
                    ));
                } else {
                    rel_path = Some(arg.clone());
                }
            }
            let rel_path = rel_path
                .filter(|p| !p.trim().is_empty())
                .ok_or_else(|| format!("missing relative memory path\n{BROWSER_MEMORY_CLI_USAGE}"))?;
            Ok(BrowserMemoryCliCommand::Show {
                rel_path,
                json: json_out,
            })
        }
        "search" => {
            let mut query_words: Vec<String> = Vec::new();
            let mut limit = DEFAULT_MEMORY_SEARCH_LIMIT;
            let mut json_out = false;
            let mut i = 0;
            while i < rest.len() {
                let arg = rest[i].as_str();
                if arg == "--json" {
                    json_out = true;
                    i += 1;
                } else if arg == "--limit" {
                    let val = rest.get(i + 1).ok_or_else(|| {
                        format!("missing value for --limit\n{BROWSER_MEMORY_CLI_USAGE}")
                    })?;
                    limit = parse_limit(val)?;
                    i += 2;
                } else if let Some(val) = arg.strip_prefix("--limit=") {
                    limit = parse_limit(val)?;
                    i += 1;
                } else if arg.starts_with("--") {
                    return Err(format!("unknown option `{arg}`\n{BROWSER_MEMORY_CLI_USAGE}"));
                } else {
                    query_words.push(arg.to_owned());
                    i += 1;
                }
            }
            if query_words.is_empty() {
                return Err(format!("missing search query\n{BROWSER_MEMORY_CLI_USAGE}"));
            }
            Ok(BrowserMemoryCliCommand::Search {
                query: query_words.join(" "),
                limit,
                json: json_out,
            })
        }
        _ => Err(BROWSER_MEMORY_CLI_USAGE.to_owned()),
    }
}

/// Executes a parsed `browser memory` command against `roots_info` and returns formatted stdout.
pub fn execute_browser_memory_cli(
    roots_info: &MemoryRootsInfo,
    command: BrowserMemoryCliCommand,
) -> Result<String, String> {
    match command {
        BrowserMemoryCliCommand::Path { json: json_out } => {
            if json_out {
                return serde_json::to_string_pretty(roots_info).map_err(|e| e.to_string());
            }
            let mut lines = vec![roots_info.primary.display().to_string()];
            for root in &roots_info.existing_roots {
                if root != &roots_info.primary {
                    lines.push(root.display().to_string());
                }
            }
            Ok(lines.join("\n"))
        }
        BrowserMemoryCliCommand::List { json: json_out } => {
            let files = list_memory_files(&roots_info.roots)?;
            if json_out {
                return serde_json::to_string_pretty(&json!({
                    "count": files.len(),
                    "files": files,
                }))
                .map_err(|e| e.to_string());
            }
            if files.is_empty() {
                return Ok("No memory files found.".to_owned());
            }
            let lines: Vec<String> = files
                .iter()
                .map(|f| format!("{}\t{}\t{}B", f.path, f.title, f.bytes))
                .collect();
            Ok(lines.join("\n"))
        }
        BrowserMemoryCliCommand::Show {
            rel_path,
            json: json_out,
        } => {
            let file = read_memory_file(&roots_info.roots, &rel_path)?;
            if json_out {
                return serde_json::to_string_pretty(&file).map_err(|e| e.to_string());
            }
            Ok(file.content)
        }
        BrowserMemoryCliCommand::Search {
            query,
            limit,
            json: json_out,
        } => {
            let hits = search_memory_files(&roots_info.roots, &query, limit)?;
            if json_out {
                return serde_json::to_string_pretty(&json!({
                    "query": query,
                    "count": hits.len(),
                    "hits": hits,
                }))
                .map_err(|e| e.to_string());
            }
            if hits.is_empty() {
                return Ok("No matching memory files found.".to_owned());
            }
            let lines: Vec<String> = hits
                .iter()
                .map(|h| {
                    let heading = h.heading.as_deref().unwrap_or("-");
                    format!("{:.3}\t{}\t{}\t{}", h.score, h.path, heading, h.snippet)
                })
                .collect();
            Ok(lines.join("\n"))
        }
    }
}

/// Entry point invoked by `cli::dispatch::run_browser`.
pub fn run_browser_memory_cli(command: BrowserMemoryCliCommand) -> Result<(), String> {
    let roots_info = resolve_memory_roots();
    let output = execute_browser_memory_cli(&roots_info, command)?;
    println!("{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_roots(dir: &std::path::Path) -> MemoryRootsInfo {
        let primary = dir.join("memory");
        std::fs::create_dir_all(primary.join("people")).unwrap();
        std::fs::write(
            primary.join("people/alice.md"),
            "# Alice\n\n## Role\nStaff Rust engineer working on Ferryx browser engine.\n",
        )
        .unwrap();
        std::fs::write(
            primary.join("workflow.md"),
            "# Release Workflow\n\nAlways verify sccache and run remote tests before tagging.\n",
        )
        .unwrap();
        MemoryRootsInfo {
            primary: primary.clone(),
            roots: vec![primary.clone()],
            existing_roots: vec![primary],
            from_env: true,
        }
    }

    #[test]
    fn parses_memory_list_show_search_and_path_commands() {
        assert_eq!(
            parse_browser_memory_cli(["ferryx-cli", "browser", "memory", "list", "--json"]),
            Some(Ok(BrowserMemoryCliCommand::List { json: true }))
        );
        assert_eq!(
            parse_browser_memory_cli(["ferryx-cli", "browser", "memory", "show", "people/alice.md"]),
            Some(Ok(BrowserMemoryCliCommand::Show {
                rel_path: "people/alice.md".into(),
                json: false,
            }))
        );
        assert_eq!(
            parse_browser_memory_cli([
                "ferryx-cli",
                "browser",
                "memory",
                "search",
                "rust",
                "engineer",
                "--limit",
                "5",
                "--json",
            ]),
            Some(Ok(BrowserMemoryCliCommand::Search {
                query: "rust engineer".into(),
                limit: 5,
                json: true,
            }))
        );
        assert_eq!(
            parse_browser_memory_cli(["ferryx-cli", "browser", "memory", "path"]),
            Some(Ok(BrowserMemoryCliCommand::Path { json: false }))
        );
        assert!(parse_browser_memory_cli(["ferryx-cli", "browser", "list"]).is_none());
        assert!(parse_browser_memory_cli(["ferryx-cli", "browser", "memory", "search"])
            .unwrap()
            .is_err());
    }

    #[test]
    fn list_show_search_path_and_traversal_symlink_guards() {
        let dir = tempfile::tempdir().unwrap();
        let roots = fixture_roots(dir.path());

        let listed_json =
            execute_browser_memory_cli(&roots, BrowserMemoryCliCommand::List { json: true })
                .unwrap();
        let listed: serde_json::Value = serde_json::from_str(&listed_json).unwrap();
        assert_eq!(listed["count"], 2);

        let shown = execute_browser_memory_cli(
            &roots,
            BrowserMemoryCliCommand::Show {
                rel_path: "people/alice.md".into(),
                json: false,
            },
        )
        .unwrap();
        assert!(shown.contains("Staff Rust engineer"));

        let searched_json = execute_browser_memory_cli(
            &roots,
            BrowserMemoryCliCommand::Search {
                query: "Rust browser engine".into(),
                limit: 5,
                json: true,
            },
        )
        .unwrap();
        let searched: serde_json::Value = serde_json::from_str(&searched_json).unwrap();
        assert_eq!(searched["hits"][0]["path"], "people/alice.md");

        // Traversal and absolute paths must be rejected.
        for bad in [
            "../outside.md",
            "people/../../outside.md",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "people/secret.txt",
        ] {
            assert!(
                execute_browser_memory_cli(
                    &roots,
                    BrowserMemoryCliCommand::Show {
                        rel_path: bad.into(),
                        json: false,
                    },
                )
                .is_err(),
                "{bad} must be rejected"
            );
        }

        // Symlinked file and symlinked directory escapes must be rejected and unlisted.
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.md");
            std::fs::write(&outside, "# Outside\nSecret data").unwrap();
            std::os::unix::fs::symlink(&outside, roots.primary.join("link.md")).unwrap();

            let listed_after = execute_browser_memory_cli(
                &roots,
                BrowserMemoryCliCommand::List { json: true },
            )
            .unwrap();
            assert!(!listed_after.contains("link.md"));

            let err = execute_browser_memory_cli(
                &roots,
                BrowserMemoryCliCommand::Show {
                    rel_path: "link.md".into(),
                    json: false,
                },
            )
            .unwrap_err();
            assert!(err.contains("symlink"), "{err}");
        }
    }
}
