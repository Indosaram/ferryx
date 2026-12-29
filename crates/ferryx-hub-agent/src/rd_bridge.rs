//! Bridge from `ferryx-hub-agent` tools / Supervisor Hub MCP to `ferryx-cli rd ...`
//! (`remoteDesktopAgentV1`), keeping `ferryx-hub-agent` free of FFmpeg and daemon-client deps.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

use crate::error::{HubError, Result};

const RD_CLI_TIMEOUT: Duration = Duration::from_secs(45);

fn resolve_rd_cli_binary() -> PathBuf {
    if let Some(explicit) = std::env::var_os("FERRYX_HUB_RD_CLI").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Ok(exe) = std::env::current_exe() {
        let name = exe
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == "ferryx"
            || name == "ferryx.exe"
            || name == "ferryx-cli"
            || name == "ferryx-cli.exe"
        {
            return exe;
        }
    }
    PathBuf::from(if cfg!(windows) {
        "ferryx-cli.exe"
    } else {
        "ferryx-cli"
    })
}

fn push_optional_host(argv: &mut Vec<String>, args: &Value) {
    if let Some(host) = args
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        argv.push("--host".to_owned());
        argv.push(host.to_owned());
    }
}

/// Builds the non-shell argv for `ferryx-cli rd ...` from a Hub `rd.<action>` call.
pub fn build_rd_argv(action: &str, args: &Value) -> Result<Vec<String>> {
    let mut argv = vec!["rd".to_owned()];
    push_optional_host(&mut argv, args);
    match action {
        "status" => argv.push("status".to_owned()),
        "screen_info" => argv.push("info".to_owned()),
        "screenshot" => {
            argv.push("screenshot".to_owned());
            if let Some(fmt) = args.get("format").and_then(Value::as_str) {
                argv.push("--format".to_owned());
                argv.push(fmt.to_owned());
            }
            if let Some(edge) = args
                .get("maxEdge")
                .or_else(|| args.get("max_edge"))
                .and_then(Value::as_u64)
            {
                argv.push("--max-edge".to_owned());
                argv.push(edge.to_string());
            }
            if args
                .get("includeCursor")
                .or_else(|| args.get("include_cursor"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                argv.push("--no-cursor".to_owned());
            }
            if args.get("base64").and_then(Value::as_bool) == Some(true) {
                argv.push("--base64".to_owned());
            }
        }
        "wait_change" => {
            argv.push("wait-change".to_owned());
            if let Some(fid) = args
                .get("lastFrameId")
                .or_else(|| args.get("last_frame_id"))
                .and_then(Value::as_u64)
            {
                argv.push("--last-frame-id".to_owned());
                argv.push(fid.to_string());
            }
            if let Some(ms) = args
                .get("timeoutMs")
                .or_else(|| args.get("timeout_ms"))
                .and_then(Value::as_u64)
            {
                argv.push("--timeout-ms".to_owned());
                argv.push(ms.to_string());
            }
        }
        "display" => {
            let idx = args
                .get("displayIndex")
                .or_else(|| args.get("display_index"))
                .and_then(Value::as_u64)
                .ok_or_else(|| HubError::message("rd.display requires integer displayIndex"))?;
            argv.push("display".to_owned());
            argv.push("switch".to_owned());
            argv.push(idx.to_string());
        }
        "clipboard" => {
            argv.push("clipboard".to_owned());
            if let Some(text) = args.get("text").and_then(Value::as_str) {
                argv.push("write".to_owned());
                argv.push("--".to_owned());
                argv.push(text.to_owned());
            } else {
                argv.push("read".to_owned());
            }
        }
        "request_help" => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| HubError::message("rd.request_help requires non-empty reason"))?;
            argv.push("handoff".to_owned());
            argv.push("request".to_owned());
            argv.push("--reason".to_owned());
            argv.push(reason.to_owned());
        }
        "act" => {
            let kind = args
                .get("kind")
                .or_else(|| args.get("action"))
                .and_then(Value::as_str)
                .ok_or_else(|| HubError::message("rd.act requires `kind` (click|move|drag|scroll|key|hotkey|type|release-all|driver-claim|driver-release)"))?;
            match kind {
                "driver-claim" | "driver_claim" => {
                    argv.push("driver".to_owned());
                    argv.push("claim".to_owned());
                }
                "driver-release" | "driver_release" => {
                    argv.push("driver".to_owned());
                    argv.push("release".to_owned());
                }
                "release-all" | "release_all" => argv.push("release-all".to_owned()),
                "click" | "move" => {
                    argv.push(kind.to_owned());
                    let x = args
                        .get("x")
                        .and_then(Value::as_f64)
                        .ok_or_else(|| HubError::message("x is required"))?;
                    let y = args
                        .get("y")
                        .and_then(Value::as_f64)
                        .ok_or_else(|| HubError::message("y is required"))?;
                    argv.push("--x".to_owned());
                    argv.push(x.to_string());
                    argv.push("--y".to_owned());
                    argv.push(y.to_string());
                    if kind == "click" {
                        if let Some(b) = args.get("button").and_then(Value::as_str) {
                            argv.push("--button".to_owned());
                            argv.push(b.to_owned());
                        }
                        if let Some(c) = args.get("count").and_then(Value::as_u64) {
                            argv.push("--count".to_owned());
                            argv.push(c.to_string());
                        }
                    }
                    if args.get("normalized").and_then(Value::as_bool) == Some(true) {
                        argv.push("--normalized".to_owned());
                    }
                }
                "drag" => {
                    argv.push("drag".to_owned());
                    for (flag, k1, k2) in [
                        ("--start-x", "startX", "start_x"),
                        ("--start-y", "startY", "start_y"),
                        ("--end-x", "endX", "end_x"),
                        ("--end-y", "endY", "end_y"),
                    ] {
                        let v = args
                            .get(k1)
                            .or_else(|| args.get(k2))
                            .and_then(Value::as_f64)
                            .ok_or_else(|| HubError::message(format!("{k1} is required")))?;
                        argv.push(flag.to_owned());
                        argv.push(v.to_string());
                    }
                    if args.get("normalized").and_then(Value::as_bool) == Some(true) {
                        argv.push("--normalized".to_owned());
                    }
                }
                "scroll" => {
                    argv.push("scroll".to_owned());
                    let dx = args.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
                    let dy = args.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
                    argv.push("--dx".to_owned());
                    argv.push(dx.to_string());
                    argv.push("--dy".to_owned());
                    argv.push(dy.to_string());
                    if let (Some(x), Some(y)) = (
                        args.get("x").and_then(Value::as_f64),
                        args.get("y").and_then(Value::as_f64),
                    ) {
                        argv.push("--x".to_owned());
                        argv.push(x.to_string());
                        argv.push("--y".to_owned());
                        argv.push(y.to_string());
                    }
                    if args.get("normalized").and_then(Value::as_bool) == Some(true) {
                        argv.push("--normalized".to_owned());
                    }
                }
                "key" | "key-down" | "key-up" => {
                    let key = args
                        .get("key")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| HubError::message("key is required"))?;
                    argv.push(kind.to_owned());
                    argv.push("--".to_owned());
                    argv.push(key.to_owned());
                }
                "hotkey" => {
                    let keys = args
                        .get("keys")
                        .and_then(Value::as_array)
                        .ok_or_else(|| HubError::message("keys array is required"))?;
                    argv.push("hotkey".to_owned());
                    argv.push("--".to_owned());
                    for k in keys {
                        let s = k
                            .as_str()
                            .ok_or_else(|| HubError::message("keys must be strings"))?;
                        argv.push(s.to_owned());
                    }
                }
                "type" | "type_text" => {
                    let text = args
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| HubError::message("text is required"))?;
                    argv.push("type".to_owned());
                    if args
                        .get("pasteMode")
                        .or_else(|| args.get("paste_mode"))
                        .and_then(Value::as_bool)
                        == Some(true)
                    {
                        argv.push("--paste".to_owned());
                    }
                    argv.push("--".to_owned());
                    argv.push(text.to_owned());
                }
                other => {
                    return Err(HubError::message(format!(
                        "unsupported rd.act kind `{other}`"
                    )));
                }
            }
        }
        other => {
            return Err(HubError::message(format!(
                "unsupported rd bridge action `{other}`"
            )));
        }
    }
    Ok(argv)
}

pub fn is_mutating_rd_action(action: &str, args: &Value) -> bool {
    match action {
        "status" | "screen_info" | "screenshot" | "wait_change" => false,
        "clipboard" => args.get("text").is_some(),
        _ => true,
    }
}

pub async fn execute(action: &str, args: &Value) -> Result<Value> {
    let argv = build_rd_argv(action, args)?;
    let bin = resolve_rd_cli_binary();
    let output = tokio::time::timeout(
        RD_CLI_TIMEOUT,
        tokio::process::Command::new(&bin)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| HubError::message("rd bridge timed out waiting for ferryx-cli"))?
    .map_err(|e| HubError::message(format!("failed to invoke {}: {e}", bin.display())))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|_| {
        json!({
            "ok": output.status.success(),
            "stdout": stdout,
            "stderr": String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    });
    if !output.status.success() || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        let code = parsed
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("RD_FAILED");
        let msg = parsed
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("remote desktop action failed");
        return Err(HubError::message(format!("{code}: {msg}")));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_rd_argv_for_read_and_mutating_ops() {
        let shot = build_rd_argv(
            "screenshot",
            &json!({"host": "maho-win", "format": "jpeg", "maxEdge": 1280}),
        )
        .unwrap();
        assert_eq!(
            shot,
            vec![
                "rd",
                "--host",
                "maho-win",
                "screenshot",
                "--format",
                "jpeg",
                "--max-edge",
                "1280"
            ]
        );
        assert!(!is_mutating_rd_action("screenshot", &json!({})));
        assert!(!is_mutating_rd_action("clipboard", &json!({})));
        assert!(is_mutating_rd_action("clipboard", &json!({"text": "hi"})));
        assert!(is_mutating_rd_action("act", &json!({"kind": "click"})));
        assert_eq!(
            build_rd_argv(
                "act",
                &json!({"kind": "type", "text": "--json --host prod"})
            )
            .unwrap(),
            vec!["rd", "type", "--", "--json --host prod"]
        );
        assert_eq!(
            build_rd_argv("clipboard", &json!({"text": "--stdin"})).unwrap(),
            vec!["rd", "clipboard", "write", "--", "--stdin"]
        );
    }
}
