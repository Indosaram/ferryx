use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::json;

use crate::cli::file_cp::{connect_daemon, exchange, handshake, map_service};
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::paired_host::client::{Operation, OperationRequest};
use crate::paired_host::inventory::AuthStatus;
use crate::remote::tcp_forward::{validate_forward_target, TCP_FORWARD_CAPABILITY};

const EXIT_INVALID: i32 = 2;
const EXIT_NOT_FOUND: i32 = 3;
const EXIT_REFUSED: i32 = 4;
const EXIT_FAILURE: i32 = 1;

pub const TUNNEL_USAGE: &str =
    "usage: ferryx-cli tunnel --host <id> -L <[bind_addr:]local_port:remote_host:remote_port> [-L ...] [--json]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardSpecArg {
    pub bind_addr: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelCliCommand {
    pub host: String,
    pub forwards: Vec<ForwardSpecArg>,
    pub json: bool,
}

pub fn parse_forward_spec(raw: &str) -> Result<ForwardSpecArg, String> {
    let parts: Vec<&str> = raw.split(':').collect();
    let (bind_addr, local_port_str, remote_host, remote_port_str) = match parts.as_slice() {
        [local_port, remote_port] => ("127.0.0.1", *local_port, "127.0.0.1", *remote_port),
        [local_port, remote_host, remote_port] => {
            ("127.0.0.1", *local_port, *remote_host, *remote_port)
        }
        [bind_addr, local_port, remote_host, remote_port] => {
            let bind = if bind_addr.is_empty() {
                "127.0.0.1"
            } else {
                *bind_addr
            };
            (bind, *local_port, *remote_host, *remote_port)
        }
        _ => {
            return Err(format!(
                "invalid forward spec `{raw}`; expected [bind:]local_port:remote_host:remote_port"
            ))
        }
    };
    let local_port: u16 = local_port_str
        .parse()
        .map_err(|_| format!("invalid local port `{local_port_str}` in `{raw}`"))?;
    let remote_port: u16 = remote_port_str
        .parse()
        .map_err(|_| format!("invalid remote port `{remote_port_str}` in `{raw}`"))?;
    let (remote_host, remote_port) =
        validate_forward_target(Some(remote_host), remote_port).map_err(|m| m.to_owned())?;
    Ok(ForwardSpecArg {
        bind_addr: bind_addr.to_owned(),
        local_port,
        remote_host,
        remote_port,
    })
}

pub fn parse_tunnel_cli(args: &[String]) -> Result<TunnelCliCommand, String> {
    let mut host: Option<String> = None;
    let mut forwards = Vec::new();
    let mut json = false;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                host = Some(args.get(i).ok_or("--host requires a value")?.clone());
            }
            "-L" | "--forward" => {
                i += 1;
                let spec = args.get(i).ok_or("-L requires a forward spec")?;
                forwards.push(parse_forward_spec(spec)?);
            }
            "--json" => json = true,
            "--help" | "-h" => return Err(TUNNEL_USAGE.into()),
            other => return Err(format!("unknown argument `{other}`\n{TUNNEL_USAGE}")),
        }
        i += 1;
    }

    let host = host.ok_or_else(|| format!("--host is required\n{TUNNEL_USAGE}"))?;
    if forwards.is_empty() {
        return Err(format!("at least one -L spec is required\n{TUNNEL_USAGE}"));
    }

    Ok(TunnelCliCommand {
        host,
        forwards,
        json,
    })
}

pub fn run_tunnel_cli(args: &[String]) -> i32 {
    let cmd = match parse_tunnel_cli(args) {
        Ok(cmd) => cmd,
        Err(msg) => {
            eprintln!("{msg}");
            return EXIT_INVALID;
        }
    };
    let json_mode = cmd.json;
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(run_forwards(cmd)),
        Err(err) => report_err(json_mode, "INTERNAL", &err.to_string(), EXIT_FAILURE),
    }
}

fn report_err(json_mode: bool, code: &str, message: &str, exit_code: i32) -> i32 {
    if json_mode {
        println!(
            "{}",
            json!({ "ok": false, "code": code, "message": message })
        );
    } else {
        eprintln!("ferryx-cli tunnel ({code}): {message}");
    }
    exit_code
}

/// How long a forward waits after a failed accept before it accepts again.
const ACCEPT_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(250);

/// One forwarded connection that failed while the tunnel keeps running. It goes to stderr in
/// both modes: with `--json`, stdout carries only the ready line.
fn report_connection_error(json_mode: bool, code: &str, message: &str) {
    if json_mode {
        eprintln!(
            "{}",
            json!({ "ok": false, "event": "connection", "code": code, "message": message })
        );
    } else {
        eprintln!("ferryx-cli tunnel ({code}): {message}");
    }
}

/// The code and message of a forward attach the daemon refused, read from its structured
/// answer; `None` when the attach succeeded.
fn attach_failure(response: Result<DaemonResponse, String>) -> Option<(String, String)> {
    match response {
        Ok(DaemonResponse::PairedTcpForwardAttachOk) => None,
        Ok(DaemonResponse::PairedHostOperationError { error }) => {
            let message = error
                .machine_error
                .as_ref()
                .map(|machine| machine.message.clone())
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| error.code.clone());
            Some((error.code, message))
        }
        Ok(DaemonResponse::Error { message, code, .. }) => {
            Some((code.unwrap_or_else(|| "INTERNAL".into()), message))
        }
        Ok(other) => Some((
            "INTERNAL".into(),
            format!("unexpected attach response: {other:?}"),
        )),
        Err(message) => Some(("INTERNAL".into(), message)),
    }
}

async fn run_forwards(cmd: TunnelCliCommand) -> i32 {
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
    let host = match crate::cli::host_ref::resolve_host(&hosts, &cmd.host) {
        Ok(host) => host,
        Err(miss) => return report_err(json_mode, miss.code, &miss.message, miss.exit_code()),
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
        &DaemonRequest::PairedHostOperation {
            request: OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation: Operation::TcpForward,
            },
        },
    )
    .await
    {
        Ok(DaemonResponse::PairedHostOperationOk { .. }) => {}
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
                &format!("{detail} (requires remote capability {TCP_FORWARD_CAPABILITY})"),
                code_num,
            );
        }
        Ok(other) => {
            return report_err(
                json_mode,
                "INTERNAL",
                &format!("unexpected probe response: {other:?}"),
                EXIT_FAILURE,
            )
        }
        Err(msg) => return report_err(json_mode, "INTERNAL", &msg, EXIT_FAILURE),
    }

    drop(reader);
    drop(write_half);

    let mut listeners = Vec::with_capacity(cmd.forwards.len());
    let mut ready_rows = Vec::with_capacity(cmd.forwards.len());
    for spec in &cmd.forwards {
        let addr_str = format!("{}:{}", spec.bind_addr, spec.local_port);
        let addr: SocketAddr = match addr_str.parse() {
            Ok(a) => a,
            Err(err) => {
                return report_err(
                    json_mode,
                    "INVALID_REQUEST",
                    &format!("invalid bind address `{addr_str}`: {err}"),
                    EXIT_INVALID,
                )
            }
        };
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(err) => {
                return report_err(
                    json_mode,
                    "BIND_FAILED",
                    &format!("failed to bind {addr}: {err}"),
                    EXIT_FAILURE,
                )
            }
        };
        let bound = listener.local_addr().unwrap_or(addr);
        ready_rows.push(json!({
            "localAddr": bound.to_string(),
            "remoteHost": spec.remote_host,
            "remotePort": spec.remote_port,
        }));
        listeners.push((listener, spec.clone()));
    }

    if json_mode {
        println!(
            "{}",
            json!({ "ok": true, "hostId": host.host_id, "forwards": ready_rows })
        );
    } else {
        for row in &ready_rows {
            println!(
                "Forwarding {} -> {}:{} via {}",
                row["localAddr"].as_str().unwrap_or(""),
                row["remoteHost"].as_str().unwrap_or(""),
                row["remotePort"].as_u64().unwrap_or(0),
                host.display_label
            );
        }
    }

    let host = Arc::new(host);
    let mut tasks = Vec::with_capacity(listeners.len());
    for (listener, spec) in listeners {
        let host = Arc::clone(&host);
        tasks.push(ferryx_foundation::task::spawn(async move {
            loop {
                let (mut client_tcp, peer) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        // A failed accept (a reset handshake, a full fd table) ends one client,
                        // not the forward. The pause keeps a persistent failure from spinning.
                        report_connection_error(
                            json_mode,
                            "ACCEPT_FAILED",
                            &format!("accept on {}:{}: {error}", spec.bind_addr, spec.local_port),
                        );
                        tokio::time::sleep(ACCEPT_RETRY_PAUSE).await;
                        continue;
                    }
                };
                let _ = client_tcp.set_nodelay(true);
                let host = Arc::clone(&host);
                let remote_host = spec.remote_host.clone();
                let remote_port = spec.remote_port;
                ferryx_foundation::task::spawn(async move {
                    let target = format!("{peer} -> {remote_host}:{remote_port}");
                    let daemon = match connect_daemon().await {
                        Ok(daemon) => daemon,
                        Err((value, _)) => {
                            let code = value["code"].as_str().unwrap_or("NOT_FOUND");
                            let detail = value["message"].as_str().unwrap_or("no daemon");
                            let message = format!("{target}: {detail}");
                            report_connection_error(json_mode, code, &message);
                            return;
                        }
                    };
                    let (read_half, mut write_half) = tokio::io::split(daemon);
                    let mut reader = tokio::io::BufReader::new(read_half);
                    if let Err(detail) = handshake(&mut reader, &mut write_half).await {
                        let message = format!("{target}: {detail}");
                        report_connection_error(json_mode, "INTERNAL", &message);
                        return;
                    }
                    let resp = exchange(
                        &mut reader,
                        &mut write_half,
                        &DaemonRequest::PairedTcpForwardAttach {
                            host_id: host.host_id.clone(),
                            generation: host.generation,
                            remote_host,
                            remote_port,
                        },
                    )
                    .await;
                    if let Some((code, detail)) = attach_failure(resp) {
                        let message = format!("{target}: {detail}");
                        report_connection_error(json_mode, &code, &message);
                        return;
                    }
                    let mut daemon_stream = tokio::io::join(reader.into_inner(), write_half);
                    let _ =
                        tokio::io::copy_bidirectional(&mut client_tcp, &mut daemon_stream).await;
                });
            }
        }));
    }

    let _ = tokio::signal::ctrl_c().await;
    for t in tasks {
        t.abort();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_forward_specs() {
        let full = parse_forward_spec("127.0.0.1:8080:10.0.0.5:80").unwrap();
        assert_eq!(full.bind_addr, "127.0.0.1");
        assert_eq!(full.local_port, 8080);
        assert_eq!(full.remote_host, "10.0.0.5");
        assert_eq!(full.remote_port, 80);

        let three = parse_forward_spec("9000:localhost:5432").unwrap();
        assert_eq!(three.bind_addr, "127.0.0.1");
        assert_eq!(three.local_port, 9000);
        assert_eq!(three.remote_host, "localhost");
        assert_eq!(three.remote_port, 5432);

        let two = parse_forward_spec("0:3000").unwrap();
        assert_eq!(two.local_port, 0);
        assert_eq!(two.remote_host, "127.0.0.1");
        assert_eq!(two.remote_port, 3000);

        assert!(parse_forward_spec("8080:127.0.0.1:0").is_err());
    }

    #[test]
    fn a_refused_attach_is_reported_with_its_code() {
        assert_eq!(
            attach_failure(Ok(DaemonResponse::PairedTcpForwardAttachOk)),
            None
        );
        let refused = attach_failure(Ok(DaemonResponse::PairedHostOperationError {
            error: crate::paired_host::client::ClientError::local("HOST_UNAVAILABLE"),
        }));
        let code = "HOST_UNAVAILABLE".to_string();
        assert_eq!(refused, Some((code.clone(), code)));
        let lost = attach_failure(Err("the daemon closed the connection".into()))
            .expect("a lost daemon is a failure");
        assert_eq!(lost.0, "INTERNAL");
    }
}
