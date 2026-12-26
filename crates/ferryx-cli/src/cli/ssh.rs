//! `ferryx-cli ssh-proxy`, `ferryx-cli ssh` and `ferryx-cli ssh-config`: standard OpenSSH clients
//! reaching a paired host's built-in SSH server (`ssh_v1`) through the local daemon.
use std::path::PathBuf;

use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::cli::file_cp::{connect_daemon, exchange, handshake, map_service};
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::paired_host::inventory::{AuthStatus, GrantScope, HostView};
use crate::paired_host::ssh_config;
use crate::remote::ssh_server::SSH_CAPABILITY;

const EXIT_FAILURE: i32 = 1;
const EXIT_INVALID: i32 = 2;
const EXIT_NOT_FOUND: i32 = 3;
const EXIT_REFUSED: i32 = 4;

pub const SSH_PROXY_USAGE: &str = "usage: ferryx-cli ssh-proxy --host <id>";
pub const SSH_USAGE: &str = "usage: ferryx-cli ssh [<user>@]<host> [-- <ssh args...>]";
pub const SSH_CONFIG_USAGE: &str = "usage: ferryx-cli ssh-config [--install] [--json]";

struct Failure {
    code: String,
    message: String,
    exit: i32,
}

impl Failure {
    fn new(code: impl Into<String>, message: impl Into<String>, exit: i32) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit,
        }
    }

    /// stdout belongs to the SSH byte stream (`ssh-proxy`) or to `--json`, so every failure is
    /// reported on stderr.
    fn report(&self, command: &str, json_mode: bool) -> i32 {
        if json_mode {
            eprintln!(
                "{}",
                json!({ "ok": false, "code": self.code, "message": self.message })
            );
        } else {
            eprintln!("ferryx-cli {command} ({}): {}", self.code, self.message);
        }
        self.exit
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, Failure> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Failure::new("INTERNAL", error.to_string(), EXIT_FAILURE))
}

fn from_daemon((value, exit): (serde_json::Value, i32)) -> Failure {
    let field = |name: &str, fallback: &str| {
        value
            .get(name)
            .and_then(|v| v.as_str())
            .unwrap_or(fallback)
            .to_owned()
    };
    Failure::new(
        field("code", "NOT_FOUND"),
        field("message", "daemon unavailable"),
        exit,
    )
}

#[cfg(unix)]
type DaemonStream = tokio::net::UnixStream;
#[cfg(not(unix))]
type DaemonStream = tokio::net::TcpStream;

async fn session() -> Result<
    (
        BufReader<tokio::io::ReadHalf<DaemonStream>>,
        tokio::io::WriteHalf<DaemonStream>,
    ),
    Failure,
> {
    let stream = connect_daemon().await.map_err(from_daemon)?;
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    handshake(&mut reader, &mut write_half)
        .await
        .map_err(|message| Failure::new("INTERNAL", message, EXIT_FAILURE))?;
    Ok((reader, write_half))
}

async fn list_hosts<R, W>(
    reader: &mut BufReader<R>,
    writer: &mut W,
) -> Result<Vec<HostView>, Failure>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match exchange(reader, writer, &DaemonRequest::PairedHostList).await {
        Ok(DaemonResponse::PairedHostListOk { hosts }) => Ok(hosts),
        Ok(DaemonResponse::PairedHostError { error }) => {
            let (value, exit) = map_service(&error);
            let message = value
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("host list failed");
            Err(Failure::new(error.code.clone(), message, exit))
        }
        Ok(other) => Err(Failure::new(
            "INTERNAL",
            format!("unexpected host list: {other:?}"),
            EXIT_FAILURE,
        )),
        Err(message) => Err(Failure::new("INTERNAL", message, EXIT_FAILURE)),
    }
}

fn pick_host(hosts: &[HostView], token: &str) -> Result<HostView, Failure> {
    let host = crate::cli::host_ref::resolve_host(hosts, token)
        .map_err(|miss| Failure::new(miss.code, miss.message.clone(), miss.exit_code()))?;
    if host.auth_status != AuthStatus::Paired {
        return Err(Failure::new(
            "UNAUTHORIZED",
            "machine authorization required for this paired host",
            EXIT_REFUSED,
        ));
    }
    if host.grant_scope != GrantScope::Machine {
        return Err(Failure::new(
            "PERMISSION_DENIED",
            format!("{SSH_CAPABILITY} needs a machine-scope pairing"),
            EXIT_REFUSED,
        ));
    }
    Ok(host)
}

fn attach_failure(response: Result<DaemonResponse, String>) -> Option<Failure> {
    match response {
        Ok(DaemonResponse::PairedSshAttachOk) => None,
        Ok(DaemonResponse::PairedHostOperationError { error }) => {
            let exit = match error.code.as_str() {
                "HOST_UNAVAILABLE" | "NOT_FOUND" => EXIT_NOT_FOUND,
                "UNSUPPORTED" | "UNAUTHORIZED" | "PERMISSION_DENIED" | "FORBIDDEN" => EXIT_REFUSED,
                _ => EXIT_FAILURE,
            };
            let detail = error
                .machine_error
                .as_ref()
                .map(|machine| machine.message.clone())
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| error.code.clone());
            Some(Failure::new(
                error.code,
                format!("{detail} (requires remote capability {SSH_CAPABILITY})"),
                exit,
            ))
        }
        Ok(DaemonResponse::Error { message, code, .. }) => Some(Failure::new(
            code.unwrap_or_else(|| "INTERNAL".into()),
            message,
            EXIT_FAILURE,
        )),
        Ok(other) => Some(Failure::new(
            "INTERNAL",
            format!("unexpected attach response: {other:?}"),
            EXIT_FAILURE,
        )),
        Err(message) => Some(Failure::new("INTERNAL", message, EXIT_FAILURE)),
    }
}

fn parse_host_flag(args: &[String], usage: &str) -> Result<String, String> {
    let mut host = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                host = Some(args.get(i).ok_or("--host requires a value")?.clone());
            }
            "--help" | "-h" => return Err(usage.into()),
            other => return Err(format!("unknown argument `{other}`\n{usage}")),
        }
        i += 1;
    }
    host.ok_or_else(|| format!("--host is required\n{usage}"))
}

/// `ProxyCommand` bridge: stdin/stdout carry the SSH byte stream to the host's built-in server.
pub fn run_ssh_proxy_cli(args: &[String]) -> i32 {
    let token = match parse_host_flag(args, SSH_PROXY_USAGE) {
        Ok(token) => token,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_INVALID;
        }
    };
    let result = runtime().and_then(|rt| rt.block_on(proxy(&token)));
    match result {
        Ok(()) => 0,
        Err(failure) => failure.report("ssh-proxy", false),
    }
}

async fn proxy(token: &str) -> Result<(), Failure> {
    let (mut reader, mut writer) = session().await?;
    let hosts = list_hosts(&mut reader, &mut writer).await?;
    let host = pick_host(&hosts, token)?;
    let response = exchange(
        &mut reader,
        &mut writer,
        &DaemonRequest::PairedSshAttach {
            host_id: host.host_id.clone(),
            generation: host.generation,
        },
    )
    .await;
    if let Some(failure) = attach_failure(response) {
        return Err(failure);
    }
    let mut daemon = tokio::io::join(reader, writer);
    let mut stdio = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
    // copy_bidirectional shuts the daemon's write side down when stdin reaches EOF and keeps
    // reading until the server closes, which is the half-close OpenSSH expects of a proxy.
    match tokio::io::copy_bidirectional(&mut stdio, &mut daemon).await {
        Ok(_) => {
            let _ = tokio::io::stdout().flush().await;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(Failure::new("TRANSPORT", error.to_string(), EXIT_FAILURE)),
    }
}

struct SshArgs {
    user: Option<String>,
    host: String,
    extra: Vec<String>,
}

fn parse_ssh_args(args: &[String]) -> Result<SshArgs, String> {
    let mut host = None;
    let mut extra = Vec::new();
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                extra.extend(args[i + 1..].iter().cloned());
                break;
            }
            "--host" => {
                i += 1;
                host = Some(args.get(i).ok_or("--host requires a value")?.clone());
            }
            "--help" | "-h" => return Err(SSH_USAGE.into()),
            other if other.starts_with('-') || host.is_some() => {
                return Err(format!(
                    "unexpected argument `{other}`; put ssh options after `--`\n{SSH_USAGE}"
                ))
            }
            other => host = Some(other.to_owned()),
        }
        i += 1;
    }
    let target = host.ok_or_else(|| format!("a host is required\n{SSH_USAGE}"))?;
    let (user, host) = match target.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() && !host.is_empty() => {
            (Some(user.to_owned()), host.to_owned())
        }
        Some(_) => return Err(format!("invalid target `{target}`\n{SSH_USAGE}")),
        None => (None, target),
    };
    Ok(SshArgs { user, host, extra })
}

fn current_cli() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ferryx-cli"))
}

fn ssh_command(
    cli: &std::path::Path,
    host: &HostView,
    user: Option<&str>,
    extra: &[String],
) -> std::process::Command {
    let proxy = format!(
        "\"{}\" ssh-proxy --host {}",
        cli.display().to_string().replace('%', "%%"),
        host.machine_id
    );
    let mut command = std::process::Command::new("ssh");
    command
        .arg("-o")
        .arg(format!("ProxyCommand={proxy}"))
        .arg("-o")
        .arg(format!("HostKeyAlias=ferryx-{}", host.machine_id))
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-o")
        .arg("ServerAliveInterval=15")
        .arg("-l")
        .arg(user.unwrap_or(ssh_config::DEFAULT_SSH_USER))
        .arg(format!("ferryx-{}", host.machine_id))
        .args(extra);
    command
}

/// Resolves the host through the daemon first (so an unknown name exits 3 before ssh starts),
/// then runs the system `ssh` with this binary as its `ProxyCommand`.
pub fn run_ssh_cli(args: &[String]) -> i32 {
    let parsed = match parse_ssh_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_INVALID;
        }
    };
    let host = runtime().and_then(|rt| {
        rt.block_on(async {
            let (mut reader, mut writer) = session().await?;
            let hosts = list_hosts(&mut reader, &mut writer).await?;
            pick_host(&hosts, &parsed.host)
        })
    });
    let host = match host {
        Ok(host) => host,
        Err(failure) => return failure.report("ssh", false),
    };
    let mut command = ssh_command(&current_cli(), &host, parsed.user.as_deref(), &parsed.extra);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        Failure::new(
            "SSH_NOT_FOUND",
            format!("cannot run ssh: {error}"),
            EXIT_FAILURE,
        )
        .report("ssh", false)
    }
    #[cfg(not(unix))]
    match command.status() {
        Ok(status) => status.code().unwrap_or(EXIT_FAILURE),
        Err(error) => Failure::new(
            "SSH_NOT_FOUND",
            format!("cannot run ssh: {error}"),
            EXIT_FAILURE,
        )
        .report("ssh", false),
    }
}

/// Writes `~/.ferryx/ssh_config` from the daemon's paired hosts; `--install` also adds the
/// `Include` line to `~/.ssh/config`.
pub fn run_ssh_config_cli(args: &[String]) -> i32 {
    let mut install = false;
    let mut json_mode = false;
    for arg in &args[2.min(args.len())..] {
        match arg.as_str() {
            "--install" => install = true,
            "--json" => json_mode = true,
            "--help" | "-h" => {
                println!("{SSH_CONFIG_USAGE}");
                return 0;
            }
            other => {
                eprintln!("unknown argument `{other}`\n{SSH_CONFIG_USAGE}");
                return EXIT_INVALID;
            }
        }
    }
    let Some(home) = dirs::home_dir() else {
        return Failure::new("NO_HOME", "cannot find the home directory", EXIT_FAILURE)
            .report("ssh-config", json_mode);
    };
    let hosts = runtime().and_then(|rt| {
        rt.block_on(async {
            let (mut reader, mut writer) = session().await?;
            list_hosts(&mut reader, &mut writer).await
        })
    });
    let hosts = match hosts {
        Ok(hosts) => hosts,
        Err(failure) => return failure.report("ssh-config", json_mode),
    };
    let io = |error: std::io::Error| Failure::new("IO", error.to_string(), EXIT_FAILURE);
    let written = ssh_config::sync(&home, &hosts, Some(current_cli())).map_err(io);
    let (path, entries, _) = match written {
        Ok(written) => written,
        Err(failure) => return failure.report("ssh-config", json_mode),
    };
    let included = if install {
        match ssh_config::ensure_include(&home).map_err(io) {
            Ok(changed) => Some(changed),
            Err(failure) => return failure.report("ssh-config", json_mode),
        }
    } else {
        None
    };
    if json_mode {
        println!(
            "{}",
            json!({
                "ok": true,
                "path": path,
                "hosts": entries,
                "includeAdded": included,
            })
        );
    } else {
        println!("Wrote {}", path.display());
        for entry in &entries {
            println!("  {}  ->  {}", entry.alias, entry.display_label);
        }
        match included {
            Some(true) => println!(
                "Added `{}` to the top of ~/.ssh/config",
                ssh_config::INCLUDE_LINE
            ),
            Some(false) => println!("~/.ssh/config already includes it"),
            None => println!(
                "Run with --install to add `{}` to ~/.ssh/config",
                ssh_config::INCLUDE_LINE
            ),
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn ssh_target_splits_user_and_keeps_extra_args() {
        let parsed = parse_ssh_args(&argv(&[
            "ferryx-cli",
            "ssh",
            "root@box",
            "--",
            "-L",
            "1:h:2",
            "ls",
        ]))
        .unwrap();
        assert_eq!(parsed.user.as_deref(), Some("root"));
        assert_eq!(parsed.host, "box");
        assert_eq!(parsed.extra, ["-L", "1:h:2", "ls"]);
        let parsed = parse_ssh_args(&argv(&["ferryx-cli", "ssh", "--host", "box"])).unwrap();
        assert_eq!((parsed.user, parsed.host.as_str()), (None, "box"));
    }

    #[test]
    fn ssh_usage_errors() {
        assert!(parse_ssh_args(&argv(&["ferryx-cli", "ssh"])).is_err());
        assert!(parse_ssh_args(&argv(&["ferryx-cli", "ssh", "box", "-v"])).is_err());
        assert!(parse_ssh_args(&argv(&["ferryx-cli", "ssh", "@box"])).is_err());
        assert!(parse_host_flag(&argv(&["ferryx-cli", "ssh-proxy"]), SSH_PROXY_USAGE).is_err());
        assert_eq!(
            parse_host_flag(
                &argv(&["ferryx-cli", "ssh-proxy", "--host", "m"]),
                SSH_PROXY_USAGE
            )
            .unwrap(),
            "m"
        );
    }
}
