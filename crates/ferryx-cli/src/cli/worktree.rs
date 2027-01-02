//! `ferryx-cli worktree checkpoint <create|list|restore|delete> [--path <dir>] [--json]`
//!
//! Routes all synchronous git/filesystem checkpoint custody calls through
//! [`ferryx_foundation::blocking::run_blocking`] and [`ferryx_worktree::worktree_custody`].

use crate::ipc::run_blocking;
use crate::worktree::checkpoint::{
    is_auto_pre_restore_checkpoint_label, is_auto_turn_checkpoint_label, RestoreCheckpointResult,
    WorktreeCheckpoint,
};
use crate::worktree::worktree_custody::{
    unix_now_ms, worktree_checkpoint_create_at_path, worktree_checkpoint_delete_at_path,
    worktree_checkpoint_list_at_path, worktree_checkpoint_restore_at_path,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde_json::{json, Value};
use std::path::PathBuf;

pub const WORKTREE_SUBCOMMAND: &str = "worktree";
pub const WORKTREE_CHECKPOINT_USAGE: &str = "usage: ferryx-cli worktree checkpoint <create [--label <text>]|list|restore <ref-or-id>|delete <ref-or-id>> [--path <dir>] [--json]";

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_INVALID: i32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeCheckpointAction {
    Create { label: Option<String> },
    List,
    Restore { target: String },
    Delete { target: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeCheckpointCliCommand {
    pub action: WorktreeCheckpointAction,
    pub path: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeCliParse {
    Help,
    Command(WorktreeCheckpointCliCommand),
}

/// Parses the full argv (`<program> worktree checkpoint ...`).
pub fn parse_worktree_cli(args: &[String]) -> Result<WorktreeCliParse, String> {
    if args.get(1).map(String::as_str) != Some(WORKTREE_SUBCOMMAND) {
        return Err(WORKTREE_CHECKPOINT_USAGE.into());
    }
    let Some(topic) = args.get(2).map(String::as_str) else {
        return Err(WORKTREE_CHECKPOINT_USAGE.into());
    };
    if matches!(topic, "--help" | "-h" | "help") {
        return Ok(WorktreeCliParse::Help);
    }
    if topic != "checkpoint" {
        return Err(format!(
            "unknown worktree subcommand `{topic}`\n{WORKTREE_CHECKPOINT_USAGE}"
        ));
    }
    let Some(verb) = args.get(3).map(String::as_str) else {
        return Err(WORKTREE_CHECKPOINT_USAGE.into());
    };
    if matches!(verb, "--help" | "-h" | "help") {
        return Ok(WorktreeCliParse::Help);
    }

    let mut path: Option<PathBuf> = None;
    let mut json = false;
    let mut label: Option<String> = None;
    let mut target: Option<String> = None;
    let mut rest = args.iter().skip(4);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(WorktreeCliParse::Help),
            "--json" => json = true,
            "--path" | "--worktree-path" => {
                let value = rest.next().ok_or_else(|| {
                    format!("missing value for {arg}\n{WORKTREE_CHECKPOINT_USAGE}")
                })?;
                path = Some(PathBuf::from(value));
            }
            "--label" | "-m" if verb == "create" => {
                let value = rest.next().ok_or_else(|| {
                    format!("missing value for {arg}\n{WORKTREE_CHECKPOINT_USAGE}")
                })?;
                label = Some(value.clone());
            }
            "--ref" if matches!(verb, "restore" | "delete") => {
                let value = rest.next().ok_or_else(|| {
                    format!("missing value for {arg}\n{WORKTREE_CHECKPOINT_USAGE}")
                })?;
                target = Some(value.clone());
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown option {other}\n{WORKTREE_CHECKPOINT_USAGE}"
                ));
            }
            other => match verb {
                "create" if label.is_none() => label = Some(other.to_string()),
                "restore" | "delete" if target.is_none() => target = Some(other.to_string()),
                _ => {
                    return Err(format!(
                        "unexpected argument `{other}`\n{WORKTREE_CHECKPOINT_USAGE}"
                    ));
                }
            },
        }
    }

    let action = match verb {
        "create" => WorktreeCheckpointAction::Create { label },
        "list" => WorktreeCheckpointAction::List,
        "restore" => WorktreeCheckpointAction::Restore {
            target: target.ok_or_else(|| {
                format!("restore requires <ref-or-id>\n{WORKTREE_CHECKPOINT_USAGE}")
            })?,
        },
        "delete" => WorktreeCheckpointAction::Delete {
            target: target.ok_or_else(|| {
                format!("delete requires <ref-or-id>\n{WORKTREE_CHECKPOINT_USAGE}")
            })?,
        },
        other => {
            return Err(format!(
                "unknown checkpoint action `{other}`\n{WORKTREE_CHECKPOINT_USAGE}"
            ));
        }
    };

    Ok(WorktreeCliParse::Command(WorktreeCheckpointCliCommand {
        action,
        path,
        json,
    }))
}

fn ipc_error_code_string(code: &IpcErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "WORKTREE_ERROR".to_string())
}

fn exit_code_for_ipc_error(error: &IpcError) -> i32 {
    match error.code {
        IpcErrorCode::InvalidNamespace
        | IpcErrorCode::InvalidPath
        | IpcErrorCode::NotAGitRepository
        | IpcErrorCode::WorktreeNotFound
        | IpcErrorCode::PathOutsideWorkspace
        | IpcErrorCode::Unsupported => EXIT_INVALID,
        _ => EXIT_FAILURE,
    }
}

fn failure_json(code: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "code": code,
        "message": message,
    })
}

fn checkpoint_kind_tag(label: &str) -> &'static str {
    if is_auto_turn_checkpoint_label(label) {
        "turn"
    } else if is_auto_pre_restore_checkpoint_label(label) {
        "safety"
    } else {
        "manual"
    }
}

fn render_created(cp: &WorktreeCheckpoint) -> String {
    format!("created {} ({}) label=\"{}\"", cp.id, cp.ref_name, cp.label)
}

fn render_list(checkpoints: &[WorktreeCheckpoint]) -> String {
    if checkpoints.is_empty() {
        return "no checkpoints".to_string();
    }
    checkpoints
        .iter()
        .map(|cp| {
            format!(
                "{}\t[{}]\t{}\t{}",
                cp.id,
                checkpoint_kind_tag(&cp.label),
                cp.label,
                cp.ref_name
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_restored(outcome: &RestoreCheckpointResult) -> String {
    format!(
        "restored {} ({})\nsafety checkpoint: {} ({})",
        outcome.restored.id,
        outcome.restored.ref_name,
        outcome.safety_checkpoint.id,
        outcome.safety_checkpoint.ref_name
    )
}

/// Executes a parsed `worktree checkpoint` command via `run_blocking` and returns `(output, exit_code)`.
pub async fn execute_worktree_checkpoint(
    command: WorktreeCheckpointCliCommand,
    now_ms_override: Option<u64>,
) -> (String, i32) {
    let target_path = match command.path {
        Some(path) => path,
        None => match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(error) => {
                let message = format!("failed to determine current directory: {error}");
                let output = if command.json {
                    failure_json("IO_ERROR", &message).to_string()
                } else {
                    message
                };
                return (output, EXIT_FAILURE);
            }
        },
    };
    let json_output = command.json;
    let action = command.action;

    let outcome = run_blocking(move || match action {
        WorktreeCheckpointAction::Create { label } => {
            let now_ms = match now_ms_override {
                Some(ms) => ms,
                None => unix_now_ms()?,
            };
            let created =
                worktree_checkpoint_create_at_path(&target_path, label.as_deref(), now_ms)?;
            if json_output {
                Ok(json!({ "ok": true, "checkpoint": created }).to_string())
            } else {
                Ok(render_created(&created))
            }
        }
        WorktreeCheckpointAction::List => {
            let checkpoints = worktree_checkpoint_list_at_path(&target_path)?;
            if json_output {
                Ok(json!({ "ok": true, "checkpoints": checkpoints }).to_string())
            } else {
                Ok(render_list(&checkpoints))
            }
        }
        WorktreeCheckpointAction::Restore { target } => {
            let now_ms = match now_ms_override {
                Some(ms) => ms,
                None => unix_now_ms()?,
            };
            let result = worktree_checkpoint_restore_at_path(&target_path, &target, now_ms)?;
            if json_output {
                Ok(json!({
                    "ok": true,
                    "checkpoint": result.restored,
                    "safetyCheckpoint": result.safety_checkpoint,
                })
                .to_string())
            } else {
                Ok(render_restored(&result))
            }
        }
        WorktreeCheckpointAction::Delete { target } => {
            let ref_name = worktree_checkpoint_delete_at_path(&target_path, &target)?;
            if json_output {
                Ok(json!({ "ok": true, "refName": ref_name }).to_string())
            } else {
                Ok(format!("deleted {ref_name}"))
            }
        }
    })
    .await;

    match outcome {
        Ok(line) => (line, EXIT_OK),
        Err(error) => {
            let code = exit_code_for_ipc_error(&error);
            let error_code = ipc_error_code_string(&error.code);
            let output = if json_output {
                failure_json(&error_code, &error.message).to_string()
            } else {
                format!("{error_code}: {}", error.message)
            };
            (output, code)
        }
    }
}

/// Entrypoint for `ferryx-cli worktree ...` (and `ferryx worktree ...`).
pub fn run_worktree_cli(args: &[String]) -> i32 {
    let want_json = args.iter().any(|arg| arg == "--json");
    let command = match parse_worktree_cli(args) {
        Ok(WorktreeCliParse::Help) => {
            println!("{WORKTREE_CHECKPOINT_USAGE}");
            return EXIT_OK;
        }
        Ok(WorktreeCliParse::Command(command)) => command,
        Err(message) => {
            if want_json {
                println!("{}", failure_json("INVALID_REQUEST", &message));
            } else {
                eprintln!("{message}");
            }
            return EXIT_INVALID;
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let message = format!("failed to start async runtime: {error}");
            if command.json {
                println!("{}", failure_json("INTERNAL", &message));
            } else {
                eprintln!("{message}");
            }
            return EXIT_FAILURE;
        }
    };

    let is_json = command.json;
    let (output, code) = runtime.block_on(execute_worktree_checkpoint(command, None));
    if code == EXIT_OK || is_json {
        println!("{output}");
    } else {
        eprintln!("{output}");
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::test_support::setup_test_repo;
    use crate::worktree::CreateWorktreeOptions;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parser_accepts_all_checkpoint_subcommands_and_flags() {
        assert_eq!(
            parse_worktree_cli(&argv(&[
                "ferryx-cli",
                "worktree",
                "checkpoint",
                "create",
                "--label",
                "before refactor",
                "--path",
                "/tmp/wt",
                "--json",
            ]))
            .unwrap(),
            WorktreeCliParse::Command(WorktreeCheckpointCliCommand {
                action: WorktreeCheckpointAction::Create {
                    label: Some("before refactor".into()),
                },
                path: Some(PathBuf::from("/tmp/wt")),
                json: true,
            })
        );

        assert_eq!(
            parse_worktree_cli(&argv(&[
                "ferryx-cli",
                "worktree",
                "checkpoint",
                "list",
                "--worktree-path",
                "/tmp/wt",
            ]))
            .unwrap(),
            WorktreeCliParse::Command(WorktreeCheckpointCliCommand {
                action: WorktreeCheckpointAction::List,
                path: Some(PathBuf::from("/tmp/wt")),
                json: false,
            })
        );

        assert_eq!(
            parse_worktree_cli(&argv(&[
                "ferryx-cli",
                "worktree",
                "checkpoint",
                "restore",
                "1765000000000-abcdef12",
                "--json",
            ]))
            .unwrap(),
            WorktreeCliParse::Command(WorktreeCheckpointCliCommand {
                action: WorktreeCheckpointAction::Restore {
                    target: "1765000000000-abcdef12".into(),
                },
                path: None,
                json: true,
            })
        );

        assert_eq!(
            parse_worktree_cli(&argv(&[
                "ferryx-cli",
                "worktree",
                "checkpoint",
                "delete",
                "refs/ferryx/checkpoints/1765000000000-abcdef12",
            ]))
            .unwrap(),
            WorktreeCliParse::Command(WorktreeCheckpointCliCommand {
                action: WorktreeCheckpointAction::Delete {
                    target: "refs/ferryx/checkpoints/1765000000000-abcdef12".into(),
                },
                path: None,
                json: false,
            })
        );

        assert_eq!(
            parse_worktree_cli(&argv(&["ferryx-cli", "worktree", "--help"])).unwrap(),
            WorktreeCliParse::Help
        );
    }

    #[test]
    fn parser_rejects_missing_targets_and_unknown_options() {
        assert!(parse_worktree_cli(&argv(&["ferryx-cli", "worktree"])).is_err());
        assert!(parse_worktree_cli(&argv(&["ferryx-cli", "worktree", "unknown"])).is_err());
        assert!(
            parse_worktree_cli(&argv(&["ferryx-cli", "worktree", "checkpoint", "restore"]))
                .is_err()
        );
        assert!(
            parse_worktree_cli(&argv(&["ferryx-cli", "worktree", "checkpoint", "delete"])).is_err()
        );
        assert!(parse_worktree_cli(&argv(&[
            "ferryx-cli",
            "worktree",
            "checkpoint",
            "list",
            "--bogus"
        ]))
        .is_err());
    }

    #[tokio::test]
    async fn dispatch_round_trips_create_list_restore_with_safety_and_delete_json() {
        let (_temp, manager) = setup_test_repo();
        let wt_path = manager.worktree_path_for("ws-cli", "demo").unwrap();
        let worktree = manager
            .create_worktree(CreateWorktreeOptions::new("ws-cli", "demo", &wt_path))
            .unwrap();
        std::fs::write(worktree.path.join("app.txt"), "state-1\n").unwrap();

        let (create_out, create_code) = execute_worktree_checkpoint(
            WorktreeCheckpointCliCommand {
                action: WorktreeCheckpointAction::Create {
                    label: Some("cli-v1".into()),
                },
                path: Some(worktree.path.clone()),
                json: true,
            },
            Some(1_000),
        )
        .await;
        assert_eq!(create_code, EXIT_OK);
        let create_json: Value = serde_json::from_str(&create_out).unwrap();
        assert_eq!(create_json["ok"], true);
        let cp_id = create_json["checkpoint"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let cp_ref = create_json["checkpoint"]["refName"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(create_json["checkpoint"]["label"], "cli-v1");

        let (list_out, list_code) = execute_worktree_checkpoint(
            WorktreeCheckpointCliCommand {
                action: WorktreeCheckpointAction::List,
                path: Some(worktree.path.clone()),
                json: true,
            },
            None,
        )
        .await;
        assert_eq!(list_code, EXIT_OK);
        let list_json: Value = serde_json::from_str(&list_out).unwrap();
        assert_eq!(list_json["ok"], true);
        assert_eq!(list_json["checkpoints"].as_array().unwrap().len(), 1);

        // Modify file and restore using the bare id.
        std::fs::write(worktree.path.join("app.txt"), "state-2\n").unwrap();
        let (restore_out, restore_code) = execute_worktree_checkpoint(
            WorktreeCheckpointCliCommand {
                action: WorktreeCheckpointAction::Restore {
                    target: cp_id.clone(),
                },
                path: Some(worktree.path.clone()),
                json: true,
            },
            Some(2_000),
        )
        .await;
        assert_eq!(restore_code, EXIT_OK);
        let restore_json: Value = serde_json::from_str(&restore_out).unwrap();
        assert_eq!(restore_json["ok"], true);
        assert_eq!(restore_json["checkpoint"]["id"], cp_id);
        assert_eq!(
            restore_json["safetyCheckpoint"]["label"],
            format!("auto-pre-restore:{cp_id}")
        );
        assert_eq!(
            std::fs::read_to_string(worktree.path.join("app.txt")).unwrap(),
            "state-1\n"
        );

        let (delete_out, delete_code) = execute_worktree_checkpoint(
            WorktreeCheckpointCliCommand {
                action: WorktreeCheckpointAction::Delete {
                    target: cp_ref.clone(),
                },
                path: Some(worktree.path.clone()),
                json: true,
            },
            None,
        )
        .await;
        assert_eq!(delete_code, EXIT_OK);
        let delete_json: Value = serde_json::from_str(&delete_out).unwrap();
        assert_eq!(delete_json["ok"], true);
        assert_eq!(delete_json["refName"], cp_ref);
    }
}
