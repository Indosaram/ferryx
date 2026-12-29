//! Detached async remote command job CLI (`ferryx-cli <host> exec start|status|logs|signal|delete`).
//!
//! Extends the existing `exec` CLI group (`CLI_GROUPS` / `host_ref::spelling("exec")`) without
//! altering the one-shot WebSocket streaming path (`ferryx-cli <host> exec -- <cmd...>`).

use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};

use crate::cli::file_cp::{connect_daemon, exchange, handshake, map_service};
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::paired_host::client::{Operation, OperationRequest, OperationResult};
use crate::paired_host::inventory::{AuthStatus, HostView};
use ferryx_daemon_client::remote::exec_api::{
    valid_exec_job_id, ExecJobOutputStream, ExecJobStartRequest, EXEC_JOBS_CAPABILITY,
    EXEC_JOB_MAX_OUTPUT_LIMIT,
};

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_INVALID: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;

const DEFAULT_POLL_INTERVAL_MS: u64 = 200;
const MIN_POLL_INTERVAL_MS: u64 = 25;
const MAX_POLL_INTERVAL_MS: u64 = 10_000;

pub const EXEC_JOBS_USAGE: &str = "\
usage:
  ferryx-cli <host> exec start [--cwd <dir>] [--workspace <id>] [--env KEY=VAL]... [--json] -- <command> [args...]
  ferryx-cli <host> exec status <job_id> [--json]
  ferryx-cli <host> exec logs <job_id> [--offset <n>] [--limit <n>] [--follow|-f] [--poll-ms <n>] [--json]
  ferryx-cli <host> exec signal <job_id> <INT|TERM|KILL|HUP|QUIT> [--json]
  ferryx-cli <host> exec delete <job_id> [--json]";

const SUBCOMMANDS: &[&str] = &["start", "status", "logs", "signal", "delete"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecJobsCliCommand {
    pub host: String,
    pub json: bool,
    pub action: ExecJobsAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecJobsAction {
    Start {
        command: String,
        args: Vec<String>,
        cwd: Option<String>,
        workspace_id: Option<String>,
        env: BTreeMap<String, String>,
    },
    Status {
        job_id: String,
    },
    Logs {
        job_id: String,
        offset: u64,
        limit: Option<usize>,
        follow: bool,
        poll_interval_ms: u64,
    },
    Signal {
        job_id: String,
        signal: String,
    },
    Delete {
        job_id: String,
    },
}

/// Returns `true` when `args` targets one of the detached job subcommands
/// (`start`, `status`, `logs`, `signal`, `delete`) before any `--` separator.
///
/// Any invocation where `--` appears first (e.g. `ferryx-cli <host> exec -- start`)
/// returns `false` so existing one-shot `exec` semantics remain untouched.
pub fn is_exec_job_invocation(args: &[String]) -> bool {
    let mut i = 2;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            return false;
        }
        match arg {
            "--host" | "--cwd" | "--workspace" => {
                i += 2;
                continue;
            }
            "-n" | "--no-stdin" | "--json" => {
                i += 1;
                continue;
            }
            other if other.starts_with('-') => return false,
            other => return SUBCOMMANDS.contains(&other),
        }
    }
    false
}

fn normalize_signal(raw: &str) -> Result<String, String> {
    let upper = raw.trim().to_ascii_uppercase();
    let canonical = upper.strip_prefix("SIG").unwrap_or(&upper);
    match canonical {
        "INT" | "TERM" | "KILL" | "HUP" | "QUIT" => Ok(canonical.to_owned()),
        _ => Err(format!(
            "unsupported signal `{raw}` (expected INT, TERM, KILL, HUP, or QUIT)\n{EXEC_JOBS_USAGE}"
        )),
    }
}

fn parse_env_pair(raw: &str) -> Result<(String, String), String> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(format!(
            "--env expects KEY=VALUE, got `{raw}`\n{EXEC_JOBS_USAGE}"
        ));
    };
    if k.trim().is_empty() {
        return Err(format!("--env key cannot be empty\n{EXEC_JOBS_USAGE}"));
    }
    Ok((k.to_owned(), v.to_owned()))
}

pub fn parse_exec_jobs_cli(args: &[String]) -> Result<ExecJobsCliCommand, String> {
    let mut host: Option<String> = None;
    let mut json = false;
    let mut subcommand: Option<&str> = None;
    let mut sub_index: usize = 2;

    let mut i = 2;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--host" => {
                i += 1;
                let val = args.get(i).ok_or("--host requires a value")?;
                host = Some(val.clone());
            }
            "--json" => {
                json = true;
            }
            "--help" | "-h" => {
                return Err(EXEC_JOBS_USAGE.into());
            }
            other if SUBCOMMANDS.contains(&other) => {
                subcommand = Some(other);
                sub_index = i + 1;
                break;
            }
            other => {
                return Err(format!(
                    "unknown exec job subcommand `{other}`\n{EXEC_JOBS_USAGE}"
                ));
            }
        }
        i += 1;
    }

    let sub =
        subcommand.ok_or_else(|| format!("exec job subcommand is required\n{EXEC_JOBS_USAGE}"))?;
    let rest = &args[sub_index..];

    let action = match sub {
        "start" => {
            let mut cwd: Option<String> = None;
            let mut workspace_id: Option<String> = None;
            let mut env: BTreeMap<String, String> = BTreeMap::new();
            let mut cmd_start: Option<usize> = None;
            let mut j = 0;
            while j < rest.len() {
                let tok = rest[j].as_str();
                if tok == "--" {
                    cmd_start = Some(j + 1);
                    break;
                }
                match tok {
                    "--host" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--host requires a value")?;
                        host = Some(val.clone());
                    }
                    "--cwd" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--cwd requires a value")?;
                        cwd = Some(val.clone());
                    }
                    "--workspace" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--workspace requires a value")?;
                        workspace_id = Some(val.clone());
                    }
                    "--env" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--env requires a KEY=VALUE pair")?;
                        let (k, v) = parse_env_pair(val)?;
                        env.insert(k, v);
                    }
                    "--json" => {
                        json = true;
                    }
                    "--help" | "-h" => return Err(EXEC_JOBS_USAGE.into()),
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag `{other}`\n{EXEC_JOBS_USAGE}"));
                    }
                    _ => {
                        cmd_start = Some(j);
                        break;
                    }
                }
                j += 1;
            }
            let start = cmd_start.ok_or_else(|| {
                format!("command is required for `exec start`\n{EXEC_JOBS_USAGE}")
            })?;
            let command = rest
                .get(start)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("command is required for `exec start`\n{EXEC_JOBS_USAGE}"))?
                .clone();
            let cmd_args = rest[start + 1..].to_vec();
            ExecJobsAction::Start {
                command,
                args: cmd_args,
                cwd,
                workspace_id,
                env,
            }
        }
        "status" => {
            let mut job_id: Option<String> = None;
            let mut j = 0;
            while j < rest.len() {
                match rest[j].as_str() {
                    "--host" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--host requires a value")?;
                        host = Some(val.clone());
                    }
                    "--json" => json = true,
                    "--help" | "-h" => return Err(EXEC_JOBS_USAGE.into()),
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag `{other}`\n{EXEC_JOBS_USAGE}"));
                    }
                    other => {
                        if job_id.is_some() {
                            return Err(format!(
                                "unexpected extra argument `{other}`\n{EXEC_JOBS_USAGE}"
                            ));
                        }
                        job_id = Some(other.to_owned());
                    }
                }
                j += 1;
            }
            let job_id = job_id.ok_or_else(|| {
                format!("job_id is required for `exec status`\n{EXEC_JOBS_USAGE}")
            })?;
            if !valid_exec_job_id(&job_id) {
                return Err(format!("invalid job id `{job_id}`\n{EXEC_JOBS_USAGE}"));
            }
            ExecJobsAction::Status { job_id }
        }
        "logs" => {
            let mut job_id: Option<String> = None;
            let mut offset: u64 = 0;
            let mut limit: Option<usize> = None;
            let mut follow = false;
            let mut poll_interval_ms: u64 = DEFAULT_POLL_INTERVAL_MS;
            let mut j = 0;
            while j < rest.len() {
                match rest[j].as_str() {
                    "--host" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--host requires a value")?;
                        host = Some(val.clone());
                    }
                    "--offset" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--offset requires a value")?;
                        offset = val.parse::<u64>().map_err(|_| {
                            format!("invalid --offset `{val}` (expected non-negative integer)")
                        })?;
                    }
                    "--limit" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--limit requires a value")?;
                        let parsed = val.parse::<usize>().map_err(|_| {
                            format!("invalid --limit `{val}` (expected positive integer)")
                        })?;
                        if parsed == 0 || parsed > EXEC_JOB_MAX_OUTPUT_LIMIT {
                            return Err(format!(
                                "--limit must be between 1 and {EXEC_JOB_MAX_OUTPUT_LIMIT}"
                            ));
                        }
                        limit = Some(parsed);
                    }
                    "-f" | "--follow" => follow = true,
                    "--poll-ms" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--poll-ms requires a value")?;
                        let parsed = val.parse::<u64>().map_err(|_| {
                            format!("invalid --poll-ms `{val}` (expected positive integer)")
                        })?;
                        if parsed == 0 {
                            return Err("--poll-ms must be greater than 0".into());
                        }
                        poll_interval_ms = parsed.clamp(MIN_POLL_INTERVAL_MS, MAX_POLL_INTERVAL_MS);
                    }
                    "--json" => json = true,
                    "--help" | "-h" => return Err(EXEC_JOBS_USAGE.into()),
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag `{other}`\n{EXEC_JOBS_USAGE}"));
                    }
                    other => {
                        if job_id.is_some() {
                            return Err(format!(
                                "unexpected extra argument `{other}`\n{EXEC_JOBS_USAGE}"
                            ));
                        }
                        job_id = Some(other.to_owned());
                    }
                }
                j += 1;
            }
            let job_id = job_id
                .ok_or_else(|| format!("job_id is required for `exec logs`\n{EXEC_JOBS_USAGE}"))?;
            if !valid_exec_job_id(&job_id) {
                return Err(format!("invalid job id `{job_id}`\n{EXEC_JOBS_USAGE}"));
            }
            ExecJobsAction::Logs {
                job_id,
                offset,
                limit,
                follow,
                poll_interval_ms,
            }
        }
        "signal" => {
            let mut job_id: Option<String> = None;
            let mut signal: Option<String> = None;
            let mut j = 0;
            while j < rest.len() {
                match rest[j].as_str() {
                    "--host" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--host requires a value")?;
                        host = Some(val.clone());
                    }
                    "--signal" | "-s" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--signal requires a value")?;
                        signal = Some(normalize_signal(val)?);
                    }
                    "--json" => json = true,
                    "--help" | "-h" => return Err(EXEC_JOBS_USAGE.into()),
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag `{other}`\n{EXEC_JOBS_USAGE}"));
                    }
                    other => {
                        if job_id.is_none() {
                            job_id = Some(other.to_owned());
                        } else if signal.is_none() {
                            signal = Some(normalize_signal(other)?);
                        } else {
                            return Err(format!(
                                "unexpected extra argument `{other}`\n{EXEC_JOBS_USAGE}"
                            ));
                        }
                    }
                }
                j += 1;
            }
            let job_id = job_id.ok_or_else(|| {
                format!("job_id is required for `exec signal`\n{EXEC_JOBS_USAGE}")
            })?;
            if !valid_exec_job_id(&job_id) {
                return Err(format!("invalid job id `{job_id}`\n{EXEC_JOBS_USAGE}"));
            }
            let signal = signal.ok_or_else(|| {
                format!("signal is required for `exec signal`\n{EXEC_JOBS_USAGE}")
            })?;
            ExecJobsAction::Signal { job_id, signal }
        }
        "delete" => {
            let mut job_id: Option<String> = None;
            let mut j = 0;
            while j < rest.len() {
                match rest[j].as_str() {
                    "--host" => {
                        j += 1;
                        let val = rest.get(j).ok_or("--host requires a value")?;
                        host = Some(val.clone());
                    }
                    "--json" => json = true,
                    "--help" | "-h" => return Err(EXEC_JOBS_USAGE.into()),
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag `{other}`\n{EXEC_JOBS_USAGE}"));
                    }
                    other => {
                        if job_id.is_some() {
                            return Err(format!(
                                "unexpected extra argument `{other}`\n{EXEC_JOBS_USAGE}"
                            ));
                        }
                        job_id = Some(other.to_owned());
                    }
                }
                j += 1;
            }
            let job_id = job_id.ok_or_else(|| {
                format!("job_id is required for `exec delete`\n{EXEC_JOBS_USAGE}")
            })?;
            if !valid_exec_job_id(&job_id) {
                return Err(format!("invalid job id `{job_id}`\n{EXEC_JOBS_USAGE}"));
            }
            ExecJobsAction::Delete { job_id }
        }
        _ => unreachable!(),
    };

    let host = host.ok_or_else(|| format!("--host is required\n{EXEC_JOBS_USAGE}"))?;

    Ok(ExecJobsCliCommand { host, json, action })
}

pub fn run_exec_jobs_cli(args: &[String]) -> i32 {
    let command = match parse_exec_jobs_cli(args) {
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
        Ok(rt) => rt.block_on(async move {
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            execute_exec_jobs_cli(&command, &mut out, &mut err).await
        }),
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

fn write_err<WOut: Write, WErr: Write>(
    json_mode: bool,
    code: &str,
    message: &str,
    exit_code: i32,
    out: &mut WOut,
    err: &mut WErr,
) -> i32 {
    if json_mode {
        let _ = writeln!(
            out,
            "{}",
            json!({ "ok": false, "code": code, "message": message })
        );
        let _ = out.flush();
    } else {
        let _ = writeln!(err, "ferryx-cli exec ({code}): {message}");
        let _ = err.flush();
    }
    exit_code
}

fn map_op_error_code(code: &str) -> i32 {
    match code {
        "HOST_UNAVAILABLE" | "NOT_FOUND" | "JOB_NOT_FOUND" => EXIT_NOT_FOUND,
        "UNSUPPORTED"
        | "UNAUTHORIZED"
        | "PERMISSION_DENIED"
        | "JOB_ACCESS_FORBIDDEN"
        | "MACHINE_ACCESS_REQUIRED" => EXIT_REFUSED,
        "INVALID_REQUEST" | "INVALID_SIGNAL" | "INVALID_PATH" => EXIT_INVALID,
        _ => EXIT_FAILURE,
    }
}

async fn send_operation<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    operation: Operation,
) -> Result<OperationResult, (String, String, i32)>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let response = exchange(
        reader,
        writer,
        &DaemonRequest::PairedHostOperation {
            request: OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation,
            },
        },
    )
    .await
    .map_err(|msg| ("INTERNAL".to_owned(), msg, EXIT_FAILURE))?;

    match response {
        DaemonResponse::PairedHostOperationOk { response } => Ok(response.result),
        DaemonResponse::PairedHostOperationError { error } => {
            let code_str = error
                .machine_error
                .as_ref()
                .map(|m| m.code.as_str())
                .filter(|c| !c.is_empty())
                .unwrap_or(error.code.as_str())
                .to_owned();
            let detail = error
                .machine_error
                .as_ref()
                .map(|m| m.message.as_str())
                .filter(|m| !m.is_empty())
                .unwrap_or(error.code.as_str());
            let message = if error.code == "UNSUPPORTED" {
                format!("{detail} (requires remote capability {EXEC_JOBS_CAPABILITY})")
            } else {
                detail.to_owned()
            };
            let exit_code = map_op_error_code(&code_str);
            Err((code_str, message, exit_code))
        }
        other => Err((
            "INTERNAL".to_owned(),
            format!("unexpected operation response: {other:?}"),
            EXIT_FAILURE,
        )),
    }
}

async fn execute_exec_jobs_cli<WOut: Write, WErr: Write>(
    cmd: &ExecJobsCliCommand,
    out: &mut WOut,
    err: &mut WErr,
) -> i32 {
    let stream = match connect_daemon().await {
        Ok(s) => s,
        Err((val, code)) => {
            let msg = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("daemon unavailable");
            let err_code = val
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("NOT_FOUND");
            return write_err(cmd.json, err_code, msg, code, out, err);
        }
    };
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = tokio::io::BufReader::new(read_half);
    if let Err(msg) = handshake(&mut reader, &mut write_half).await {
        return write_err(cmd.json, "INTERNAL", &msg, EXIT_FAILURE, out, err);
    }
    let hosts = match exchange(&mut reader, &mut write_half, &DaemonRequest::PairedHostList).await {
        Ok(DaemonResponse::PairedHostListOk { hosts }) => hosts,
        Ok(DaemonResponse::PairedHostError { error }) => {
            let (val, code) = map_service(&error);
            let msg = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("host list failed");
            return write_err(cmd.json, &error.code, msg, code, out, err);
        }
        Ok(other) => {
            return write_err(
                cmd.json,
                "INTERNAL",
                &format!("unexpected host list: {other:?}"),
                EXIT_FAILURE,
                out,
                err,
            );
        }
        Err(msg) => return write_err(cmd.json, "INTERNAL", &msg, EXIT_FAILURE, out, err),
    };
    let host = match crate::cli::host_ref::resolve_host(&hosts, &cmd.host) {
        Ok(host) => host,
        Err(miss) => {
            return write_err(
                cmd.json,
                miss.code,
                &miss.message,
                miss.exit_code(),
                out,
                err,
            );
        }
    };
    if host.auth_status != AuthStatus::Paired {
        return write_err(
            cmd.json,
            "UNAUTHORIZED",
            "machine authorization required for this paired host",
            EXIT_REFUSED,
            out,
            err,
        );
    }
    execute_exec_jobs_on_stream(&mut reader, &mut write_half, &host, cmd, out, err).await
}

pub(crate) async fn execute_exec_jobs_on_stream<R, W, WOut, WErr>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    cmd: &ExecJobsCliCommand,
    out: &mut WOut,
    err: &mut WErr,
) -> i32
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
    WOut: Write,
    WErr: Write,
{
    match &cmd.action {
        ExecJobsAction::Start {
            command,
            args,
            cwd,
            workspace_id,
            env,
        } => {
            let op = Operation::ExecJobStart {
                request: ExecJobStartRequest {
                    command: command.clone(),
                    args: args.clone(),
                    cwd: cwd.clone(),
                    workspace_id: workspace_id.clone(),
                    env: env.clone(),
                },
            };
            match send_operation(reader, writer, host, op).await {
                Ok(OperationResult::ExecJobStart(summary)) => {
                    if cmd.json {
                        let _ = writeln!(out, "{}", json!({ "ok": true, "job": summary }));
                    } else {
                        let _ = writeln!(out, "{}", summary.job_id);
                    }
                    let _ = out.flush();
                    EXIT_OK
                }
                Ok(other) => write_err(
                    cmd.json,
                    "INTERNAL",
                    &format!("unexpected ExecJobStart result: {other:?}"),
                    EXIT_FAILURE,
                    out,
                    err,
                ),
                Err((code, msg, exit)) => write_err(cmd.json, &code, &msg, exit, out, err),
            }
        }
        ExecJobsAction::Status { job_id } => {
            let op = Operation::ExecJobStatus {
                job_id: job_id.clone(),
            };
            match send_operation(reader, writer, host, op).await {
                Ok(OperationResult::ExecJobStatus(summary)) => {
                    if cmd.json {
                        let _ = writeln!(out, "{}", json!({ "ok": true, "job": summary }));
                    } else {
                        let exit_str = match (summary.exit_code, summary.signal) {
                            (Some(code), _) => code.to_string(),
                            (None, Some(sig)) => format!("signal:{sig}"),
                            (None, None) => "-".into(),
                        };
                        let _ = writeln!(
                            out,
                            "job={} status={} exit={} elapsed={}ms cursor={} truncated={}",
                            summary.job_id,
                            summary.status.as_str(),
                            exit_str,
                            summary.elapsed_ms,
                            summary.output_byte_cursor,
                            summary.truncated
                        );
                    }
                    let _ = out.flush();
                    EXIT_OK
                }
                Ok(other) => write_err(
                    cmd.json,
                    "INTERNAL",
                    &format!("unexpected ExecJobStatus result: {other:?}"),
                    EXIT_FAILURE,
                    out,
                    err,
                ),
                Err((code, msg, exit)) => write_err(cmd.json, &code, &msg, exit, out, err),
            }
        }
        ExecJobsAction::Logs {
            job_id,
            offset,
            limit,
            follow,
            poll_interval_ms,
        } => {
            let mut cursor = *offset;
            let mut combined_bytes = Vec::new();
            let mut any_truncated = false;
            let mut total_dropped = 0u64;
            let mut first_effective_offset: Option<u64> = None;

            loop {
                let op = Operation::ExecJobOutput {
                    job_id: job_id.clone(),
                    offset: cursor,
                    limit: *limit,
                };
                let resp = match send_operation(reader, writer, host, op).await {
                    Ok(OperationResult::ExecJobOutput(resp)) => resp,
                    Ok(other) => {
                        return write_err(
                            cmd.json,
                            "INTERNAL",
                            &format!("unexpected ExecJobOutput result: {other:?}"),
                            EXIT_FAILURE,
                            out,
                            err,
                        );
                    }
                    Err((code, msg, exit)) => {
                        return write_err(cmd.json, &code, &msg, exit, out, err);
                    }
                };

                if first_effective_offset.is_none() {
                    first_effective_offset = Some(resp.offset);
                }
                any_truncated |= resp.truncated;
                total_dropped = total_dropped.saturating_add(resp.dropped_bytes);

                if cmd.json {
                    if !*follow {
                        let _ = writeln!(out, "{}", json!({ "ok": true, "output": resp }));
                        let _ = out.flush();
                        return EXIT_OK;
                    }
                    if let Ok(raw) =
                        base64::engine::general_purpose::STANDARD.decode(&resp.data_base64)
                    {
                        combined_bytes.extend_from_slice(&raw);
                    }
                } else {
                    if !resp.chunks.is_empty() {
                        for chunk in &resp.chunks {
                            let bytes = base64::engine::general_purpose::STANDARD
                                .decode(&chunk.data_base64)
                                .unwrap_or_else(|_| chunk.data.as_bytes().to_vec());
                            match chunk.stream {
                                ExecJobOutputStream::Stdout => {
                                    let _ = out.write_all(&bytes);
                                    let _ = out.flush();
                                }
                                ExecJobOutputStream::Stderr => {
                                    let _ = err.write_all(&bytes);
                                    let _ = err.flush();
                                }
                            }
                        }
                    } else if !resp.data_base64.is_empty() {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(&resp.data_base64)
                            .unwrap_or_else(|_| resp.data.as_bytes().to_vec());
                        let _ = out.write_all(&bytes);
                        let _ = out.flush();
                    }
                }

                let advanced = resp.next_offset > cursor;
                cursor = resp.next_offset;

                if !*follow || resp.eof {
                    if cmd.json {
                        let data = String::from_utf8_lossy(&combined_bytes).into_owned();
                        let data_base64 =
                            base64::engine::general_purpose::STANDARD.encode(&combined_bytes);
                        let _ = writeln!(
                            out,
                            "{}",
                            json!({
                                "ok": true,
                                "output": {
                                    "jobId": resp.job_id,
                                    "status": resp.status,
                                    "offset": first_effective_offset.unwrap_or(*offset),
                                    "nextOffset": cursor,
                                    "totalBytes": resp.total_bytes,
                                    "baseOffset": resp.base_offset,
                                    "truncated": any_truncated,
                                    "droppedBytes": total_dropped,
                                    "eof": resp.eof,
                                    "data": data,
                                    "dataBase64": data_base64,
                                }
                            })
                        );
                        let _ = out.flush();
                    }
                    return EXIT_OK;
                }

                if !advanced {
                    tokio::time::sleep(Duration::from_millis(*poll_interval_ms)).await;
                }
            }
        }
        ExecJobsAction::Signal { job_id, signal } => {
            let op = Operation::ExecJobSignal {
                job_id: job_id.clone(),
                signal: signal.clone(),
            };
            match send_operation(reader, writer, host, op).await {
                Ok(OperationResult::ExecJobSignal(resp)) => {
                    if cmd.json {
                        let _ = writeln!(out, "{}", json!({ "ok": true, "result": resp }));
                    } else {
                        let _ = writeln!(
                            out,
                            "job={} signal={} delivered={} status={}",
                            resp.job_id,
                            resp.signal,
                            resp.delivered,
                            resp.status.as_str()
                        );
                    }
                    let _ = out.flush();
                    EXIT_OK
                }
                Ok(other) => write_err(
                    cmd.json,
                    "INTERNAL",
                    &format!("unexpected ExecJobSignal result: {other:?}"),
                    EXIT_FAILURE,
                    out,
                    err,
                ),
                Err((code, msg, exit)) => write_err(cmd.json, &code, &msg, exit, out, err),
            }
        }
        ExecJobsAction::Delete { job_id } => {
            let op = Operation::ExecJobDelete {
                job_id: job_id.clone(),
            };
            match send_operation(reader, writer, host, op).await {
                Ok(OperationResult::ExecJobDelete(resp)) => {
                    if cmd.json {
                        let _ = writeln!(out, "{}", json!({ "ok": true, "result": resp }));
                    } else {
                        let _ = writeln!(
                            out,
                            "job={} deleted={} was_running={}",
                            resp.job_id, resp.deleted, resp.was_running
                        );
                    }
                    let _ = out.flush();
                    EXIT_OK
                }
                Ok(other) => write_err(
                    cmd.json,
                    "INTERNAL",
                    &format!("unexpected ExecJobDelete result: {other:?}"),
                    EXIT_FAILURE,
                    out,
                    err,
                ),
                Err((code, msg, exit)) => write_err(cmd.json, &code, &msg, exit, out, err),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::host_ref::apply_host_prefix;
    use crate::paired_host::client::{map_operation_http_error, OperationResponse};
    use crate::paired_host::inventory::GrantScope;
    use crate::remote::machine_protocol as m;
    use crate::scoped_contracts::Epoch;
    use ferryx_daemon_client::remote::exec_api::{
        ExecJobDeleteResponse, ExecJobOutputChunk, ExecJobOutputResponse, ExecJobSignalResponse,
        ExecJobStatus, ExecJobSummary,
    };

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn host() -> HostView {
        HostView {
            host_id: "host-1".into(),
            relay_origin: "https://relay.ferryx.dev".into(),
            machine_id: "m-1".into(),
            display_label: "air".into(),
            grant_scope: GrantScope::Machine,
            generation: Epoch(1),
            auth_status: AuthStatus::Paired,
            online: true,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: None,
            published_origins: Vec::new(),
        }
    }

    fn ok_resp(result: OperationResult) -> DaemonResponse {
        DaemonResponse::PairedHostOperationOk {
            response: OperationResponse {
                host_id: "host-1".into(),
                generation: Epoch(1),
                result,
            },
        }
    }

    fn host_err(status: reqwest::StatusCode, code: &str, message: &str) -> DaemonResponse {
        let body = serde_json::to_vec(&m::ErrorEnvelope {
            error: m::MachineError {
                code: code.into(),
                message: message.into(),
                retryable: false,
                request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
                details: serde_json::Map::new(),
            },
        })
        .unwrap();
        DaemonResponse::PairedHostOperationError {
            error: map_operation_http_error(status, None, None, &body),
        }
    }

    type Reader = tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
    type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;

    fn fake_daemon<F>(answer: F) -> (Reader, Writer, tokio::task::JoinHandle<()>)
    where
        F: FnMut(Operation) -> DaemonResponse + Send + 'static,
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (client, server) = tokio::io::duplex(256 * 1024);
        let mut answer = answer;
        let daemon = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut lines = tokio::io::BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let response = match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
                    DaemonRequest::PairedHostOperation { request } => answer(request.operation),
                    other => panic!("unexpected daemon request: {other:?}"),
                };
                let mut text = serde_json::to_string(&response).unwrap();
                text.push('\n');
                write_half.write_all(text.as_bytes()).await.unwrap();
            }
        });
        let (read_half, write_half) = tokio::io::split(client);
        (tokio::io::BufReader::new(read_half), write_half, daemon)
    }

    #[test]
    fn exec_jobs_host_prefix_dispatch_and_oneshot_isolation() {
        // Host-prefixed job subcommands route to exec_jobs.
        for sub in ["start", "status", "logs", "signal", "delete"] {
            let prefixed = apply_host_prefix(&argv(&["ferryx-cli", "air", "exec", sub])).unwrap();
            assert!(
                is_exec_job_invocation(&prefixed),
                "expected `{sub}` to dispatch to exec_jobs: {prefixed:?}"
            );
        }

        // One-shot `exec -- start` must NOT be intercepted by exec_jobs.
        let oneshot = apply_host_prefix(&argv(&[
            "ferryx-cli",
            "air",
            "exec",
            "--",
            "start",
            "--flag",
        ]))
        .unwrap();
        assert!(!is_exec_job_invocation(&oneshot));

        // Plain one-shot command without `--` must NOT be intercepted.
        let plain =
            apply_host_prefix(&argv(&["ferryx-cli", "air", "exec", "uname", "-a"])).unwrap();
        assert!(!is_exec_job_invocation(&plain));
    }

    #[test]
    fn exec_jobs_parse_all_subcommands_and_reject_malformed_input() {
        let start_argv = apply_host_prefix(&argv(&[
            "ferryx-cli",
            "air",
            "exec",
            "start",
            "--cwd",
            "/tmp",
            "--workspace",
            "ws-1",
            "--env",
            "FOO=bar=baz",
            "--json",
            "--",
            "sh",
            "-c",
            "echo hi",
        ]))
        .unwrap();
        let start = parse_exec_jobs_cli(&start_argv).unwrap();
        assert_eq!(start.host, "air");
        assert!(start.json);
        assert_eq!(
            start.action,
            ExecJobsAction::Start {
                command: "sh".into(),
                args: vec!["-c".into(), "echo hi".into()],
                cwd: Some("/tmp".into()),
                workspace_id: Some("ws-1".into()),
                env: BTreeMap::from([("FOO".into(), "bar=baz".into())]),
            }
        );

        let status = parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "status",
            "job-123_abc",
        ]))
        .unwrap();
        assert_eq!(
            status.action,
            ExecJobsAction::Status {
                job_id: "job-123_abc".into()
            }
        );

        let logs = parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "logs",
            "job-123",
            "--offset",
            "42",
            "--limit",
            "1024",
            "-f",
            "--poll-ms",
            "50",
        ]))
        .unwrap();
        assert_eq!(
            logs.action,
            ExecJobsAction::Logs {
                job_id: "job-123".into(),
                offset: 42,
                limit: Some(1024),
                follow: true,
                poll_interval_ms: 50,
            }
        );

        let sig = parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "signal",
            "job-123",
            "sigterm",
        ]))
        .unwrap();
        assert_eq!(
            sig.action,
            ExecJobsAction::Signal {
                job_id: "job-123".into(),
                signal: "TERM".into(),
            }
        );

        let del = parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "delete",
            "job-123",
        ]))
        .unwrap();
        assert_eq!(
            del.action,
            ExecJobsAction::Delete {
                job_id: "job-123".into()
            }
        );

        // Malformed inputs must fail cleanly.
        assert!(parse_exec_jobs_cli(&argv(&["ferryx-cli", "exec", "start", "--", "ls"])).is_err());
        assert!(
            parse_exec_jobs_cli(&argv(&["ferryx-cli", "exec", "--host", "air", "start"])).is_err()
        );
        assert!(parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "start",
            "--env",
            "NOEQUALS",
            "--",
            "ls",
        ]))
        .is_err());
        assert!(parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "status",
            "../evil"
        ]))
        .is_err());
        assert!(parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "signal",
            "job-1",
            "BOGUS"
        ]))
        .is_err());
        assert!(parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "logs",
            "job-1",
            "--offset",
            "-5"
        ]))
        .is_err());
        assert!(parse_exec_jobs_cli(&argv(&[
            "ferryx-cli",
            "exec",
            "--host",
            "air",
            "logs",
            "job-1",
            "--limit",
            "0"
        ]))
        .is_err());
    }

    #[tokio::test]
    async fn exec_jobs_start_status_signal_delete_roundtrip() {
        let (mut reader, mut writer, daemon) = fake_daemon(|op| match op {
            Operation::ExecJobStart { request } => {
                assert_eq!(request.command, "echo");
                ok_resp(OperationResult::ExecJobStart(ExecJobSummary {
                    job_id: "job-abc".into(),
                    status: ExecJobStatus::Running,
                    exit_code: None,
                    signal: None,
                    elapsed_ms: 5,
                    output_byte_cursor: 0,
                    base_offset: 0,
                    truncated: false,
                    created_at_ms: 1000,
                    finished_at_ms: None,
                }))
            }
            Operation::ExecJobStatus { job_id } => {
                assert_eq!(job_id, "job-abc");
                ok_resp(OperationResult::ExecJobStatus(ExecJobSummary {
                    job_id,
                    status: ExecJobStatus::Completed,
                    exit_code: Some(0),
                    signal: None,
                    elapsed_ms: 2100,
                    output_byte_cursor: 12,
                    base_offset: 0,
                    truncated: false,
                    created_at_ms: 1000,
                    finished_at_ms: Some(3100),
                }))
            }
            Operation::ExecJobSignal { job_id, signal } => {
                assert_eq!(job_id, "job-abc");
                assert_eq!(signal, "TERM");
                ok_resp(OperationResult::ExecJobSignal(ExecJobSignalResponse {
                    job_id,
                    signal,
                    delivered: true,
                    status: ExecJobStatus::Running,
                }))
            }
            Operation::ExecJobDelete { job_id } => {
                assert_eq!(job_id, "job-abc");
                ok_resp(OperationResult::ExecJobDelete(ExecJobDeleteResponse {
                    job_id,
                    deleted: true,
                    was_running: true,
                }))
            }
            other => panic!("unexpected op: {other:?}"),
        });

        let h = host();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_exec_jobs_on_stream(
            &mut reader,
            &mut writer,
            &h,
            &ExecJobsCliCommand {
                host: "air".into(),
                json: false,
                action: ExecJobsAction::Start {
                    command: "echo".into(),
                    args: vec!["hi".into()],
                    cwd: None,
                    workspace_id: None,
                    env: BTreeMap::new(),
                },
            },
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, EXIT_OK);
        assert_eq!(String::from_utf8(out).unwrap().trim(), "job-abc");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_exec_jobs_on_stream(
            &mut reader,
            &mut writer,
            &h,
            &ExecJobsCliCommand {
                host: "air".into(),
                json: true,
                action: ExecJobsAction::Status {
                    job_id: "job-abc".into(),
                },
            },
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, EXIT_OK);
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["job"]["status"], "completed");
        assert_eq!(parsed["job"]["exitCode"], 0);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_exec_jobs_on_stream(
            &mut reader,
            &mut writer,
            &h,
            &ExecJobsCliCommand {
                host: "air".into(),
                json: false,
                action: ExecJobsAction::Signal {
                    job_id: "job-abc".into(),
                    signal: "TERM".into(),
                },
            },
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, EXIT_OK);
        assert!(String::from_utf8(out).unwrap().contains("delivered=true"));

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_exec_jobs_on_stream(
            &mut reader,
            &mut writer,
            &h,
            &ExecJobsCliCommand {
                host: "air".into(),
                json: false,
                action: ExecJobsAction::Delete {
                    job_id: "job-abc".into(),
                },
            },
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, EXIT_OK);
        assert!(String::from_utf8(out).unwrap().contains("deleted=true"));

        daemon.abort();
    }

    #[tokio::test]
    async fn exec_jobs_logs_follow_splits_stdout_stderr_and_advances_cursor() {
        let mut step = 0usize;
        let (mut reader, mut writer, daemon) = fake_daemon(move |op| {
            let Operation::ExecJobOutput { job_id, offset, .. } = op else {
                panic!("unexpected op: {op:?}");
            };
            step += 1;
            match step {
                1 => {
                    assert_eq!(offset, 0);
                    ok_resp(OperationResult::ExecJobOutput(ExecJobOutputResponse {
                        job_id,
                        status: ExecJobStatus::Running,
                        offset: 0,
                        next_offset: 6,
                        total_bytes: 6,
                        base_offset: 0,
                        truncated: false,
                        dropped_bytes: 0,
                        eof: false,
                        data: "hello\n".into(),
                        data_base64: base64::engine::general_purpose::STANDARD.encode(b"hello\n"),
                        chunks: vec![ExecJobOutputChunk {
                            stream: ExecJobOutputStream::Stdout,
                            offset: 0,
                            data: "hello\n".into(),
                            data_base64: base64::engine::general_purpose::STANDARD
                                .encode(b"hello\n"),
                        }],
                    }))
                }
                2 => {
                    assert_eq!(offset, 6);
                    ok_resp(OperationResult::ExecJobOutput(ExecJobOutputResponse {
                        job_id,
                        status: ExecJobStatus::Completed,
                        offset: 6,
                        next_offset: 11,
                        total_bytes: 11,
                        base_offset: 0,
                        truncated: false,
                        dropped_bytes: 0,
                        eof: true,
                        data: "warn\n".into(),
                        data_base64: base64::engine::general_purpose::STANDARD.encode(b"warn\n"),
                        chunks: vec![ExecJobOutputChunk {
                            stream: ExecJobOutputStream::Stderr,
                            offset: 6,
                            data: "warn\n".into(),
                            data_base64: base64::engine::general_purpose::STANDARD
                                .encode(b"warn\n"),
                        }],
                    }))
                }
                other => panic!("unexpected poll step {other}"),
            }
        });

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_exec_jobs_on_stream(
            &mut reader,
            &mut writer,
            &host(),
            &ExecJobsCliCommand {
                host: "air".into(),
                json: false,
                action: ExecJobsAction::Logs {
                    job_id: "job-stream".into(),
                    offset: 0,
                    limit: None,
                    follow: true,
                    poll_interval_ms: 25,
                },
            },
            &mut out,
            &mut err,
        )
        .await;
        daemon.abort();
        assert_eq!(code, EXIT_OK);
        assert_eq!(String::from_utf8(out).unwrap(), "hello\n");
        assert_eq!(String::from_utf8(err).unwrap(), "warn\n");
    }

    #[tokio::test]
    async fn exec_jobs_maps_revoked_unauthorized_and_not_found_exit_codes() {
        let (mut reader, mut writer, daemon) = fake_daemon(|op| match op {
            Operation::ExecJobStatus { .. } => {
                host_err(reqwest::StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "revoked")
            }
            Operation::ExecJobDelete { .. } => host_err(
                reqwest::StatusCode::NOT_FOUND,
                "JOB_NOT_FOUND",
                "job missing",
            ),
            other => panic!("unexpected op: {other:?}"),
        });

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_exec_jobs_on_stream(
            &mut reader,
            &mut writer,
            &host(),
            &ExecJobsCliCommand {
                host: "air".into(),
                json: true,
                action: ExecJobsAction::Status {
                    job_id: "job-1".into(),
                },
            },
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(
            code,
            EXIT_REFUSED,
            "out={} err={}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["code"], "UNAUTHORIZED");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_exec_jobs_on_stream(
            &mut reader,
            &mut writer,
            &host(),
            &ExecJobsCliCommand {
                host: "air".into(),
                json: false,
                action: ExecJobsAction::Delete {
                    job_id: "job-missing".into(),
                },
            },
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, EXIT_NOT_FOUND);
        assert!(String::from_utf8(err).unwrap().contains("JOB_NOT_FOUND"));

        daemon.abort();
    }
}
