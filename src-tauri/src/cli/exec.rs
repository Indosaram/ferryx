use std::collections::BTreeMap;
use std::io::Write;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::cli::file_cp::{connect_daemon, exchange, handshake, map_service};
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::paired_host::inventory::{AuthStatus, HostView};
use crate::remote::exec_api::{
    ExecClientControl, ExecServerControl, ExecStartRequest, EXEC_CAPABILITY, EXEC_CHUNK_MAX_BYTES,
    EXEC_FRAME_STDERR, EXEC_FRAME_STDIN, EXEC_FRAME_STDOUT,
};

const EXIT_INVALID: i32 = 2;
const EXIT_NOT_FOUND: i32 = 3;
const EXIT_REFUSED: i32 = 4;
const EXIT_FAILURE: i32 = 1;

pub const EXEC_USAGE: &str =
    "usage: ferryx-cli exec --host <id> [--cwd <dir>] [--workspace <id>] [-n|--no-stdin] [--json] -- <command> [args...]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecCliCommand {
    pub host: String,
    pub cwd: Option<String>,
    pub workspace_id: Option<String>,
    pub no_stdin: bool,
    pub json: bool,
    pub command: String,
    pub args: Vec<String>,
}

pub fn parse_exec_cli(args: &[String]) -> Result<ExecCliCommand, String> {
    let mut host: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut workspace_id: Option<String> = None;
    let mut no_stdin = false;
    let mut json = false;
    let mut cmd_start: Option<usize> = None;

    let mut i = 2;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            cmd_start = Some(i + 1);
            break;
        }
        match arg {
            "--host" => {
                i += 1;
                let val = args.get(i).ok_or("--host requires a value")?;
                host = Some(val.clone());
            }
            "--cwd" => {
                i += 1;
                let val = args.get(i).ok_or("--cwd requires a value")?;
                cwd = Some(val.clone());
            }
            "--workspace" => {
                i += 1;
                let val = args.get(i).ok_or("--workspace requires a value")?;
                workspace_id = Some(val.clone());
            }
            "-n" | "--no-stdin" => {
                no_stdin = true;
            }
            "--json" => {
                json = true;
            }
            "--help" | "-h" => {
                return Err(EXEC_USAGE.into());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown flag `{other}`\n{EXEC_USAGE}"));
            }
            _ => {
                cmd_start = Some(i);
                break;
            }
        }
        i += 1;
    }

    let host = host.ok_or_else(|| format!("--host is required\n{EXEC_USAGE}"))?;
    let start = cmd_start.ok_or_else(|| format!("command is required\n{EXEC_USAGE}"))?;
    let command = args
        .get(start)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("command is required\n{EXEC_USAGE}"))?
        .clone();
    let rest = args[start + 1..].to_vec();

    Ok(ExecCliCommand {
        host,
        cwd,
        workspace_id,
        no_stdin,
        json,
        command,
        args: rest,
    })
}

pub fn run_exec_cli(args: &[String]) -> i32 {
    let command = match parse_exec_cli(args) {
        Ok(cmd) => cmd,
        Err(msg) => {
            eprintln!("{msg}");
            return EXIT_INVALID;
        }
    };
    let json_mode = command.json;
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(execute_remote(command)),
        Err(err) => {
            if json_mode {
                println!(
                    "{}",
                    json!({ "ok": false, "code": "INTERNAL", "message": err.to_string() })
                );
            } else {
                eprintln!("ferryx-cli exec: {err}");
            }
            EXIT_FAILURE
        }
    }
}

/// The one rule for turning a host token into a paired host: host id, display label or
/// machine id, first match in inventory order. The daemon's capability and browser
/// forwarding use it too, so every `ferryx <host> ...` command accepts the same names.
pub(crate) fn resolve_host(hosts: &[HostView], name: &str) -> Option<HostView> {
    hosts
        .iter()
        .find(|h| h.host_id == name || h.display_label == name || h.machine_id == name)
        .cloned()
}

fn report_err(json_mode: bool, code: &str, message: &str, exit_code: i32) -> i32 {
    if json_mode {
        println!(
            "{}",
            json!({ "ok": false, "code": code, "message": message })
        );
    } else {
        eprintln!("ferryx-cli exec ({code}): {message}");
    }
    exit_code
}

async fn write_uds_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    kind: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut header = [0u8; 5];
    header[0] = kind;
    header[1..5].copy_from_slice(&len.to_be_bytes());
    writer.write_all(&header).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await
}

async fn read_uds_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut header = [0u8; 5];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let kind = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if kind == 0x00 {
        return Ok(None);
    }
    if len > crate::remote::attach_crypto::MAX_ATTACH_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "oversized exec frame",
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok(Some((kind, payload)))
}

async fn execute_remote(cmd: ExecCliCommand) -> i32 {
    let json_mode = cmd.json;
    let stream = match connect_daemon().await {
        Ok(s) => s,
        Err((val, code)) => {
            let msg = val
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("daemon unavailable");
            let err_code = val
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("NOT_FOUND");
            return report_err(json_mode, err_code, msg, code);
        }
    };
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = tokio::io::BufReader::new(read_half);
    if let Err(msg) = handshake(&mut reader, &mut write_half).await {
        return report_err(json_mode, "INTERNAL", &msg, EXIT_FAILURE);
    }
    let hosts = match exchange(&mut reader, &mut write_half, &DaemonRequest::PairedHostList).await {
        Ok(DaemonResponse::PairedHostListOk { hosts }) => hosts,
        Ok(DaemonResponse::PairedHostError { error }) => {
            let (val, code) = map_service(&error);
            let msg = val
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("host list failed");
            return report_err(json_mode, &error.code, msg, code);
        }
        Ok(other) => {
            return report_err(
                json_mode,
                "INTERNAL",
                &format!("unexpected host list: {other:?}"),
                EXIT_FAILURE,
            )
        }
        Err(msg) => return report_err(json_mode, "INTERNAL", &msg, EXIT_FAILURE),
    };
    let Some(host) = resolve_host(&hosts, &cmd.host) else {
        return report_err(
            json_mode,
            "NOT_FOUND",
            &format!("no paired host named {}", cmd.host),
            EXIT_NOT_FOUND,
        );
    };
    if host.auth_status != AuthStatus::Paired {
        return report_err(
            json_mode,
            "UNAUTHORIZED",
            "machine authorization required for this paired host",
            EXIT_REFUSED,
        );
    }

    match exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::PairedExecAttach {
            host_id: host.host_id,
            generation: host.generation,
        },
    )
    .await
    {
        Ok(DaemonResponse::PairedExecAttachOk) => {}
        Ok(DaemonResponse::PairedHostOperationError { error }) => {
            let code_num = match error.code.as_str() {
                "HOST_UNAVAILABLE" | "NOT_FOUND" => EXIT_NOT_FOUND,
                "UNSUPPORTED" | "UNAUTHORIZED" | "PERMISSION_DENIED" => EXIT_REFUSED,
                _ => EXIT_FAILURE,
            };
            let detail = error
                .machine_error
                .as_ref()
                .map(|m| m.message.as_str())
                .filter(|m| !m.is_empty())
                .unwrap_or(error.code.as_str());
            return report_err(
                json_mode,
                &error.code,
                &format!("{detail} (requires remote capability {EXEC_CAPABILITY})"),
                code_num,
            );
        }
        Ok(other) => {
            return report_err(
                json_mode,
                "INTERNAL",
                &format!("unexpected attach response: {other:?}"),
                EXIT_FAILURE,
            )
        }
        Err(msg) => return report_err(json_mode, "INTERNAL", &msg, EXIT_FAILURE),
    }

    let start = ExecStartRequest {
        command: cmd.command,
        args: cmd.args,
        cwd: cmd.cwd,
        workspace_id: cmd.workspace_id,
        env: BTreeMap::new(),
        close_stdin: cmd.no_stdin,
    };
    let start_bytes = serde_json::to_vec(&start).unwrap_or_default();
    let mut uds_read = reader.into_inner();
    if let Err(err) = write_uds_frame(&mut write_half, 0x02, &start_bytes).await {
        return report_err(json_mode, "INTERNAL", &err.to_string(), EXIT_FAILURE);
    }

    let (tx_in, mut rx_in) = tokio::sync::mpsc::channel::<(u8, Vec<u8>)>(32);
    let stdin_task = if cmd.no_stdin {
        None
    } else {
        Some(tokio::spawn(async move {
            let mut stdin = tokio::io::stdin();
            let mut buf = vec![0u8; EXEC_CHUNK_MAX_BYTES];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) => {
                        let eof =
                            serde_json::to_vec(&ExecClientControl::StdinEof).unwrap_or_default();
                        let _ = tx_in.send((0x02, eof)).await;
                        break;
                    }
                    Ok(n) => {
                        let mut frame = Vec::with_capacity(n + 1);
                        frame.push(EXEC_FRAME_STDIN);
                        frame.extend_from_slice(&buf[..n]);
                        if tx_in.send((0x01, frame)).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }))
    };

    let writer_task = tokio::spawn(async move {
        while let Some((kind, payload)) = rx_in.recv().await {
            if write_uds_frame(&mut write_half, kind, &payload)
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut exit_code: Option<i32> = None;
    let mut exit_signal: Option<i32> = None;
    let mut remote_err: Option<(String, String)> = None;

    while let Ok(Some((kind, payload))) = read_uds_frame(&mut uds_read).await {
        match kind {
            0x01 => {
                if let Some((&ch, body)) = payload.split_first() {
                    if ch == EXEC_FRAME_STDOUT {
                        if json_mode {
                            stdout_buf.extend_from_slice(body);
                        } else {
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(body);
                            let _ = out.flush();
                        }
                    } else if ch == EXEC_FRAME_STDERR {
                        if json_mode {
                            stderr_buf.extend_from_slice(body);
                        } else {
                            let mut err = std::io::stderr().lock();
                            let _ = err.write_all(body);
                            let _ = err.flush();
                        }
                    }
                }
            }
            0x02 => {
                if let Ok(ctrl) = serde_json::from_slice::<ExecServerControl>(&payload) {
                    match ctrl {
                        ExecServerControl::Exit {
                            exit_code: code,
                            signal,
                        } => {
                            exit_code = code;
                            exit_signal = signal;
                            break;
                        }
                        ExecServerControl::Error { code, message } => {
                            remote_err = Some((code, message));
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(t) = stdin_task {
        t.abort();
    }
    writer_task.abort();

    if let Some((code, message)) = remote_err {
        return report_err(json_mode, &code, &message, EXIT_FAILURE);
    }

    let final_code =
        exit_code.unwrap_or_else(|| exit_signal.map(|sig| 128 + sig).unwrap_or(EXIT_FAILURE));

    if json_mode {
        println!(
            "{}",
            json!({
                "ok": final_code == 0,
                "exitCode": exit_code,
                "signal": exit_signal,
                "stdout": String::from_utf8_lossy(&stdout_buf),
                "stderr": String::from_utf8_lossy(&stderr_buf),
            })
        );
    }

    final_code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_host_flags_and_command_with_dashes() {
        let cmd = parse_exec_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "bb0cbcf0d1d3",
            "--cwd",
            "/tmp",
            "-n",
            "--",
            "sh",
            "-c",
            "echo ok",
        ]))
        .unwrap();
        assert_eq!(cmd.host, "bb0cbcf0d1d3");
        assert_eq!(cmd.cwd.as_deref(), Some("/tmp"));
        assert!(cmd.no_stdin);
        assert_eq!(cmd.command, "sh");
        assert_eq!(cmd.args, vec!["-c", "echo ok"]);
    }

    #[test]
    fn rejects_missing_host_or_command() {
        assert!(parse_exec_cli(&argv(&["ferryx-cli", "exec", "--", "uname"])).is_err());
        assert!(parse_exec_cli(&argv(&["ferryx-cli", "exec", "--host", "bb0c"])).is_err());
    }
}
