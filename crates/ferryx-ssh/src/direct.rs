//! Direct OpenSSH transport. Remote paths never enter local filesystem APIs.
use super::{SshAuthMethod, SshHost};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
pub use ferryx_foundation::util::quote_posix;
use ferryx_terminal::shell::ShellCommandPlan;
use std::process::Stdio;
use std::time::Duration;
#[cfg(not(windows))]
use tokio::io::AsyncReadExt;

#[cfg(windows)]
const WINDOWS_STDOUT_CHECK_INTERVAL: Duration = Duration::from_millis(200);

fn invalid(message: &str) -> IpcError {
    IpcError::new(IpcErrorCode::InvalidPath, message)
}

/// The single rule for what may appear as an ssh host token, shared by host validation and by the
/// argv builder so the two can never disagree about what is safe to hand ssh.
fn valid_token(value: &str, extra: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value.len() <= 1024
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// A jump host is a comma-separated list of tokens. Blank means "no jump host", which is what the
/// saved field defaults to.
/// [user@]host[:port], or a bracketed IPv6 literal with an optional :port.
fn validate_host_port(host: &str) -> Result<(), IpcError> {
    if let Some(after) = host.strip_prefix('[') {
        let Some((inner, tail)) = after.split_once(']') else {
            return Err(invalid("Unclosed bracket in SSH jump host"));
        };
        // Brackets mean an IPv6 literal. A character whitelist is not a literal: [::::] and
        // [not-an-ip] pass it. The address is parsed instead, so only a real IPv6 can be bracketed.
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(invalid("Invalid IPv6 literal in SSH jump host"));
        }
        if tail.is_empty() {
            return Ok(());
        }
        let Some(port) = tail.strip_prefix(':') else {
            return Err(invalid("Invalid SSH jump host"));
        };
        return validate_port(port);
    }
    // Unbracketed: brackets are not a legal hostname character, so a stray one is malformed
    // rather than something ssh might resolve.
    if host.contains('[') || host.contains(']') {
        return Err(invalid("Invalid SSH jump host"));
    }
    match host.split_once(':') {
        Some((name, port)) => {
            if name.is_empty() {
                return Err(invalid("Invalid SSH jump host"));
            }
            validate_port(port)
        }
        None => Ok(()),
    }
}

fn validate_port(port: &str) -> Result<(), IpcError> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid("Invalid SSH jump host port"));
    }
    match port.parse::<u32>() {
        Ok(value) if (1..=65535).contains(&value) => Ok(()),
        _ => Err(invalid("SSH jump host port out of range")),
    }
}

pub fn validate_jump_host(jump: &str) -> Result<(), IpcError> {
    let trimmed = jump.trim();
    if trimmed.is_empty() {
        return Err(invalid("Empty SSH jump host"));
    }
    // Each part is [user@]host[:port]. Validating the whole part as one token let `a@-Ffoo`
    // through: it does not START with `-`, yet the host after `@` does, and a leading dash is what
    // turns a destination into an option or a config override for ssh. The host half is therefore
    // checked on its own.
    for part in trimmed.split(',') {
        let part = part.trim();
        let (user, host) = match part.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, part),
        };
        if let Some(user) = user {
            if user.is_empty() || !valid_token(user, "._-") {
                return Err(invalid("Invalid SSH jump host user"));
            }
        }
        if !valid_token(host, "._-:[]") || host.starts_with('-') {
            return Err(invalid("Invalid SSH jump host"));
        }
        // Character safety is not structure: bastion:notaport, bastion:99999, [broken and []:22
        // are all made of allowed characters yet ssh cannot resolve them, and a bare host:abc
        // silently becomes a different destination. The shape is therefore parsed too.
        validate_host_port(host)?;
    }
    Ok(())
}

pub fn validate_host(host: &SshHost) -> Result<(), IpcError> {
    let token = valid_token;
    if !token(&host.hostname, "._-:[]")
        || host.username.as_deref().is_some_and(|u| !token(u, "._-"))
        || host.port == Some(0)
        // A blank jump host is absent, not invalid: the saved field defaults to empty, and
        // rejecting it would refuse every ordinary host that never configured a bastion. The
        // same trimming is applied when the argv is built (`ssh::exec::jump_target`), so
        // validation and execution agree on what counts as "no jump host".
        || host
            .jump_host
            .as_deref()
            .is_some_and(|j| !j.trim().is_empty() && validate_jump_host(j).is_err())
    {
        return Err(invalid("Invalid SSH hostname, username, port or jump host"));
    }
    if host.identity_file.as_deref().is_some_and(|p| {
        (!std::path::Path::new(p).is_absolute() && !p.starts_with("~/") && !p.starts_with(r"~\"))
            || p.len() > 4096
            || p.chars().any(char::is_control)
    }) || (host.auth_method == SshAuthMethod::Key && host.identity_file.is_none())
    {
        return Err(invalid("Invalid or missing SSH identity file"));
    }
    Ok(())
}

pub fn validate_remote_path(path: &str) -> Result<(), IpcError> {
    if !path.starts_with('/') || path.len() > 4096 || path.chars().any(char::is_control) {
        return Err(invalid(
            "Remote path must be an absolute POSIX path without control characters",
        ));
    }
    Ok(())
}

/// `local-split-qa` only: the known_hosts file of the QA harness's private sshd. Production builds
/// never read it, so their ssh keeps the user's own known_hosts under `StrictHostKeyChecking=yes`.
#[cfg(feature = "local-split-qa")]
pub const QA_SSH_KNOWN_HOSTS_ENV: &str = "FERRYX_QA_SSH_KNOWN_HOSTS";

/// The pinned file named by [`QA_SSH_KNOWN_HOSTS_ENV`]: `None` when unset, an error when it is not
/// an absolute path free of whitespace, quotes and control characters (ssh splits option values).
#[cfg(feature = "local-split-qa")]
pub fn qa_known_hosts(value: Option<std::ffi::OsString>) -> Result<Option<String>, IpcError> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match value.into_string() {
        Ok(file)
            if std::path::Path::new(&file).is_absolute()
                && !file
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\'') =>
        {
            Ok(Some(file))
        }
        _ => Err(invalid(
            "FERRYX_QA_SSH_KNOWN_HOSTS must be an absolute path without whitespace or quotes",
        )),
    }
}

/// Makes `file` the only known_hosts ssh consults. Host-key checking stays strict: an unpinned or
/// changed key still fails. Windows paths are passed with `/` so no `\` reaches ssh's option parser.
#[cfg(feature = "local-split-qa")]
pub fn pin_known_hosts(args: &mut Vec<String>, file: &str) {
    let file = if cfg!(windows) {
        file.replace('\\', "/")
    } else {
        file.to_string()
    };
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    args.splice(
        0..0,
        [
            "-o".to_string(),
            format!("UserKnownHostsFile={file}"),
            "-o".to_string(),
            format!("GlobalKnownHostsFile={null}"),
        ],
    );
}

pub fn ssh_plan(
    host: &SshHost,
    command: String,
    interactive: bool,
) -> Result<ShellCommandPlan, IpcError> {
    validate_host(host)?;
    super::password::require(host)?;
    let program = super::exec::resolve_ssh_program()?;
    let mut args = super::exec::interactive_argv(host)?;
    args.remove(0);
    if !interactive {
        args[0] = "-T".into();
    }
    // These precede user config and prevent prompts, forwarding, or connection reuse.
    // ConnectTimeout bounds the whole pre-session handshake (TCP connect, banner and kex),
    // so one hop gets 3 s. A `-J` host pays two handshakes - the proxy hop and then the
    // target through it - measured at 2.3-4.3 s median and up to 11 s under load, which made
    // 3 s expire mid banner exchange and surface as a fatal exit 255 with no retry.
    let connect_timeout = if host.jump_host.is_some() {
        "ConnectTimeout=10"
    } else {
        "ConnectTimeout=3"
    };
    let mut options = vec![
        if host.auth_method == SshAuthMethod::Password {
            "BatchMode=no"
        } else {
            "BatchMode=yes"
        },
        "StrictHostKeyChecking=yes",
        "UpdateHostKeys=no",
        connect_timeout,
        "ConnectionAttempts=1",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=2",
        "PermitLocalCommand=no",
        "RemoteCommand=none",
        "ControlMaster=no",
        "ControlPath=none",
    ];
    if !interactive {
        options.push("ClearAllForwardings=yes");
    }
    if host.auth_method == SshAuthMethod::Password {
        options.extend([
            "PreferredAuthentications=password",
            "PasswordAuthentication=yes",
            "PubkeyAuthentication=no",
            "KbdInteractiveAuthentication=no",
            "NumberOfPasswordPrompts=1",
        ]);
    }
    for option in options {
        args.splice(0..0, ["-o".to_string(), option.to_string()]);
    }
    #[cfg(feature = "local-split-qa")]
    {
        if let Some(file) = qa_known_hosts(std::env::var_os(QA_SSH_KNOWN_HOSTS_ENV))? {
            pin_known_hosts(&mut args, &file);
        }
    }
    args.push(command);
    Ok(ShellCommandPlan { program, args })
}

/// Builds a non-interactive OpenSSH plan that invokes the remote `sftp` subsystem (`ssh -T ... -s <target> sftp`).
pub fn sftp_plan(host: &SshHost) -> Result<ShellCommandPlan, IpcError> {
    let mut plan = ssh_plan(host, "sftp".to_string(), false)?;
    // OpenSSH requires `-s` before the destination host, which sits immediately before `"sftp"`.
    let insert_at = plan.args.len().saturating_sub(2);
    plan.args.insert(insert_at, "-s".to_string());
    Ok(plan)
}

/// Makes `plan` ride the daemon's existing master. The reuse options go first because OpenSSH
/// honours the earliest `-o` for a given keyword, and `ssh_plan` already sets `ControlPath=none`.
pub fn use_master(plan: &mut ShellCommandPlan, socket: &std::path::Path) {
    for (index, arg) in super::master::client_reuse_args(socket)
        .into_iter()
        .enumerate()
    {
        plan.args.insert(index, arg);
    }
}

/// Default terminal capability exports for interactive POSIX SSH panes. OpenSSH strips
/// `COLORTERM`, `TERM_PROGRAM`, and `PI_IMAGE_PROTOCOL` unless `SendEnv`/`AcceptEnv` is configured
/// on both ends; exporting them when unset lets remote TUIs keep truecolor and Kitty graphics
/// while preserving any explicitly forwarded values.
const REMOTE_TERMINAL_ENV_POSIX: &str = "[ -n \"${COLORTERM:-}\" ] || export COLORTERM=truecolor; \
     [ -n \"${TERM_PROGRAM:-}\" ] || export TERM_PROGRAM=ghostty; \
     [ -n \"${PI_IMAGE_PROTOCOL:-}\" ] || export PI_IMAGE_PROTOCOL=kitty;";

pub fn shell_plan_with_session(
    host: &SshHost,
    root: &str,
    session_id: Option<&str>,
    local_agent_socket: Option<&str>,
) -> Result<ShellCommandPlan, IpcError> {
    validate_remote_path(root)?;
    let remote_command = match (session_id, local_agent_socket) {
        (Some(sid), Some(_)) => {
            let remote_sock = format!("/tmp/ferryx-agent-{sid}.sock");
            // The forward ends at the daemon's unix agent-state listener, which also answers herdr
            // `pane.report_agent` lines (server.rs `serve_agent_state_connection`), so crush's
            // built-in herdr reporter can use it as on a local pane (pty.rs `apply_herdr_env`). A
            // remote shell that already has HERDR_ENV runs real herdr and keeps its own variables.
            format!(
                "{REMOTE_TERMINAL_ENV_POSIX} \
                 export FERRYX_SESSION_ID={sid} FERRYX_AGENT_STATE_SOCKET={sock}; \
                 [ -n \"${{HERDR_ENV:-}}\" ] || export HERDR_ENV=1 HERDR_SOCKET_PATH={sock} HERDR_PANE_ID={sid}; \
                 cd {} && exec \"${{SHELL:-/bin/sh}}\" -l",
                quote_posix(root),
                sid = quote_posix(sid),
                sock = quote_posix(&remote_sock),
            )
        }
        (Some(sid), None) => {
            format!(
                "{REMOTE_TERMINAL_ENV_POSIX} \
                 export FERRYX_SESSION_ID={}; cd {} && exec \"${{SHELL:-/bin/sh}}\" -l",
                quote_posix(sid),
                quote_posix(root)
            )
        }
        _ => {
            format!(
                "{REMOTE_TERMINAL_ENV_POSIX} \
                 cd {} && exec \"${{SHELL:-/bin/sh}}\" -l",
                quote_posix(root)
            )
        }
    };

    let mut plan = ssh_plan(host, remote_command, true)?;

    if let (Some(sid), Some(local_sock)) = (session_id, local_agent_socket) {
        let remote_sock = format!("/tmp/ferryx-agent-{sid}.sock");
        plan.args.splice(
            0..0,
            [
                "-o".to_string(),
                "StreamLocalBindUnlink=yes".to_string(),
                "-R".to_string(),
                format!("{remote_sock}:{local_sock}"),
            ],
        );
    }
    Ok(plan)
}

pub fn shell_plan(host: &SshHost, root: &str) -> Result<ShellCommandPlan, IpcError> {
    shell_plan_with_session(host, root, None, None)
}

pub async fn ensure_remote_extension_installed(host: &SshHost) -> Result<(), IpcError> {
    // A target that runs a Ferryx daemon installs its own extensions and agent hooks at boot,
    // pointing them at its own executable; hooks written from here would name the helper.
    if matches!(
        super::daemon_probe::probe(host).await?,
        super::daemon_probe::DaemonProbe::Daemon { .. }
    ) {
        return Ok(());
    }
    let environment = super::runtime::detect(host).await?;
    super::operations::prepare_integration(host, &environment)
        .await
        .inspect_err(|err| {
            if err.code == IpcErrorCode::IoError {
                super::runtime::invalidate(host);
            }
        })
}

pub fn upload_temp_command(file_name: &str) -> Result<String, IpcError> {
    if file_name.is_empty()
        || file_name.len() > 128
        || file_name.starts_with('.')
        || !file_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err(invalid("Invalid remote attachment file name"));
    }
    // Pasted attachments outlive the paste only long enough for the agent to read them, so
    // each upload also prunes what an earlier day left behind.
    Ok(format!(
        "set -e; d=\"${{TMPDIR:-/tmp}}\"; d=\"${{d%/}}/ferryx-paste\"; mkdir -p \"$d\"; \
         chmod 700 \"$d\"; find \"$d\" -type f -mtime +1 -delete 2>/dev/null || true; \
         umask 077; cat > \"$d/{file_name}\"; printf '%s' \"$d/{file_name}\""
    ))
}

/// Streams `bytes` into a fresh file on `host` and returns the absolute remote path.
pub async fn upload_temp_file(
    host: &SshHost,
    file_name: &str,
    bytes: Vec<u8>,
) -> Result<String, IpcError> {
    let environment = super::runtime::detect(host).await?;
    super::operations::upload(host, &environment, file_name, bytes)
        .await
        .inspect_err(|err| {
            if err.code == IpcErrorCode::IoError {
                super::runtime::invalidate(host);
            }
        })
}

pub fn probe_command(path: &str) -> Result<String, IpcError> {
    validate_remote_path(path)?;
    Ok(format!(
        "p={}; [ -d \"$p\" ] || exit 1; root=$(readlink -f \"$p\" 2>/dev/null || (cd \"$p\" && pwd -P)) || exit 1; cd / 2>/dev/null || true; printf 'FERRYX_REMOTE_V1\\0%s\\0' \"$root\" && if gitroot=$(git -C \"$root\" rev-parse --show-toplevel 2>/dev/null); then printf '%s\\0' \"$gitroot\"; else printf '\\0'; fi && if origin=$(git -C \"$root\" remote get-url origin 2>/dev/null); then printf '%s\\0' \"$origin\"; else printf '\\0'; fi",
        quote_posix(path)
    ))
}

pub fn parse_probe(bytes: &[u8]) -> Result<(String, Option<String>, Option<String>), IpcError> {
    let parts = bytes.split(|b| *b == 0).collect::<Vec<_>>();
    if (parts.len() != 4 && parts.len() != 5)
        || parts[0] != b"FERRYX_REMOTE_V1"
        || !parts.last().unwrap().is_empty()
    {
        return Err(invalid("Invalid remote directory probe response"));
    }
    let root = std::str::from_utf8(parts[1]).map_err(|_| invalid("Remote path is not UTF-8"))?;
    validate_remote_path(root)?;
    let git = std::str::from_utf8(parts[2]).map_err(|_| invalid("Remote Git path is not UTF-8"))?;
    let git_root = if git.is_empty() {
        None
    } else {
        validate_remote_path(git)?;
        Some(git.to_string())
    };
    let git_remote = if parts.len() == 5 {
        let remote =
            std::str::from_utf8(parts[3]).map_err(|_| invalid("Remote origin URL is not UTF-8"))?;
        if remote.trim().is_empty() {
            None
        } else {
            Some(remote.trim().to_string())
        }
    } else {
        None
    };
    Ok((root.to_string(), git_root, git_remote))
}

pub async fn probe(
    host: &SshHost,
    path: &str,
) -> Result<(String, Option<String>, Option<String>), IpcError> {
    let environment = super::runtime::detect(host).await?;
    let probed = super::operations::probe(host, &environment, path)
        .await
        .inspect_err(|err| {
            if err.code == IpcErrorCode::IoError {
                super::runtime::invalidate(host);
            }
        })?;
    Ok((probed.repo_root, probed.git_root, probed.git_remote))
}

fn windows_powershell_root_arg(root: &str) -> String {
    if (root.contains(' ') || root.contains('\t')) && root.ends_with('\\') {
        let mut escaped = root.to_string();
        let trailing = root.chars().rev().take_while(|&c| c == '\\').count();
        for _ in 0..trailing {
            escaped.push('\\');
        }
        super::runtime::powershell_data(&escaped)
    } else {
        super::runtime::powershell_data(root)
    }
}

pub fn bridge_command(
    env: &super::runtime::RemoteEnvironment,
    location: &super::helper_setup::HelperLocation,
) -> String {
    bridge_command_with_mode(env, location, "--stdio")
}

fn bridge_command_with_mode(
    env: &super::runtime::RemoteEnvironment,
    location: &super::helper_setup::HelperLocation,
    mode: &str,
) -> String {
    match env.platform {
        super::runtime::RemotePlatform::Posix => format!(
            "exec {} bridge {mode} --root {}",
            quote_posix(&location.executable),
            quote_posix(&location.root),
        ),
        super::runtime::RemotePlatform::Windows => {
            let root_arg = match env.executor {
                super::runtime::RemoteExecutor::Powershell => {
                    windows_powershell_root_arg(&location.root)
                }
                _ => super::runtime::powershell_data(&location.root),
            };
            format!(
                "& {} bridge {mode} --root {}",
                super::runtime::powershell_data(&location.executable),
                root_arg,
            )
        }
    }
}

fn quote_windows_cmd_arg(arg: &str) -> String {
    let mut quoted = String::from('"');
    let mut slashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                slashes += 1;
            }
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                quoted.push('"');
                slashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', slashes));
                quoted.push(ch);
                slashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', slashes * 2));
    quoted.push('"');
    quoted
}

pub fn windows_bridge_command(
    env: &super::runtime::RemoteEnvironment,
    location: &super::helper_setup::HelperLocation,
) -> Result<String, IpcError> {
    windows_bridge_command_with_mode(env, location, "--stdio")
}

fn windows_bridge_command_with_mode(
    env: &super::runtime::RemoteEnvironment,
    location: &super::helper_setup::HelperLocation,
    mode: &str,
) -> Result<String, IpcError> {
    super::runtime::RemotePlatform::Windows.validate_path(&location.executable)?;
    super::runtime::RemotePlatform::Windows.validate_path(&location.root)?;
    // Start the binary without PowerShell's native-command pipeline: bridge frames
    // must inherit the SSH channel's raw stdio, not be decoded as shell text.
    let arguments = format!(
        "bridge {mode} --root {}",
        quote_windows_cmd_arg(&location.root)
    );
    let script = format!(
        "$psi = New-Object System.Diagnostics.ProcessStartInfo; \
         $psi.FileName = {}; $psi.Arguments = {}; $psi.UseShellExecute = $false; \
         $child = [System.Diagnostics.Process]::Start($psi); $child.WaitForExit(); exit $child.ExitCode",
        super::runtime::powershell_data(&location.executable),
        super::runtime::powershell_data(&arguments),
    );
    Ok(env.executor.command(&script))
}

/// The shared per-host transport: `bridge --mux` instead of one `bridge --stdio` per connection.
pub fn mux_plan(
    host: &SshHost,
    env: &super::runtime::RemoteEnvironment,
    location: &super::helper_setup::HelperLocation,
) -> Result<ShellCommandPlan, IpcError> {
    match env.platform {
        super::runtime::RemotePlatform::Posix => {
            let command = bridge_command_with_mode(env, location, "--mux");
            ssh_plan(host, env.executor.command(&command), false)
        }
        super::runtime::RemotePlatform::Windows => {
            let command = windows_bridge_command_with_mode(env, location, "--mux")?;
            ssh_plan(host, command, false)
        }
    }
}

pub fn bridge_plan(
    host: &SshHost,
    env: &super::runtime::RemoteEnvironment,
    location: &super::helper_setup::HelperLocation,
) -> Result<ShellCommandPlan, IpcError> {
    match env.platform {
        super::runtime::RemotePlatform::Posix => {
            let command = bridge_command(env, location);
            ssh_plan(host, env.executor.command(&command), false)
        }
        super::runtime::RemotePlatform::Windows => {
            let command = windows_bridge_command(env, location)?;
            ssh_plan(host, command, false)
        }
    }
}

#[cfg(not(windows))]
pub fn spawn_child(
    plan: &ShellCommandPlan,
    stdin: Stdio,
) -> Result<tokio::process::Child, IpcError> {
    spawn_child_with_stdout(plan, stdin, Stdio::piped())
}

/// Spawns an SSH child with stdin and stdout piped and stderr discarded so unconsumed
/// OpenSSH banners/diagnostics can never fill the stderr pipe buffer and deadlock SFTP.
pub fn spawn_piped(plan: &ShellCommandPlan) -> Result<tokio::process::Child, IpcError> {
    ferryx_foundation::util::no_window_tokio_command(&plan.program)
        .args(&plan.args)
        .envs(super::password::environment(&plan.args)?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| IpcError::new(IpcErrorCode::IoError, format!("Failed to start SSH: {e}")))
}

fn spawn_child_with_stdout(
    plan: &ShellCommandPlan,
    stdin: Stdio,
    stdout: Stdio,
) -> Result<tokio::process::Child, IpcError> {
    ferryx_foundation::util::no_window_tokio_command(&plan.program)
        .args(&plan.args)
        .envs(super::password::environment(&plan.args)?)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| IpcError::new(IpcErrorCode::IoError, format!("Failed to start SSH: {e}")))
}

fn strip_ansi_colors(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for code in chars.by_ref() {
                if ('@'..='~').contains(&code) {
                    break;
                }
            }
        } else {
            plain.push(ch);
        }
    }
    plain
}

pub async fn bounded_output(
    plan: &ShellCommandPlan,
    deadline: Duration,
) -> Result<Vec<u8>, IpcError> {
    collect_finite_output(plan, Stdio::null(), deadline, PROBE_OUTPUT_LIMIT).await
}

/// For callers that legitimately expect a large body - a transcript file, not a probe.
///
/// The bound still exists so a misbehaving remote cannot stream without limit, but it is orders of
/// magnitude above [`PROBE_OUTPUT_LIMIT`], which is sized for directory listings and probe reports.
/// Callers should also bound the remote side (`tail -c`) so the wire carries only what is needed.
pub async fn bounded_output_with_limit(
    plan: &ShellCommandPlan,
    deadline: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, IpcError> {
    collect_finite_output(plan, Stdio::null(), deadline, max_bytes).await
}

pub async fn bounded_output_with_stdin(
    plan: &ShellCommandPlan,
    deadline: Duration,
    input: Vec<u8>,
) -> Result<Vec<u8>, IpcError> {
    bounded_output_with_stdin_limit(plan, deadline, input, PROBE_OUTPUT_LIMIT).await
}

/// [`bounded_output_with_stdin`] with the output ceiling of [`bounded_output_with_limit`].
#[cfg(not(windows))]
pub async fn bounded_output_with_stdin_limit(
    plan: &ShellCommandPlan,
    deadline: Duration,
    input: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, IpcError> {
    let mut child = spawn_child(plan, Stdio::piped())?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| IpcError::internal("Missing SSH stdin"))?;
    let write = async move {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(&input).await?;
        stdin.shutdown().await
    };
    let result = tokio::time::timeout(deadline, async {
        let output = collect_pipe_output(child, deadline, max_bytes);
        let write = async {
            write
                .await
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
        };
        tokio::try_join!(write, output).map(|(_, bytes)| bytes)
    })
    .await;
    match result {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(super::runtime::error(
            IpcErrorCode::IoError,
            "transport",
            "SSH operation timed out",
        )),
    }
}

#[cfg(windows)]
pub async fn bounded_output_with_stdin_limit(
    plan: &ShellCommandPlan,
    deadline: Duration,
    input: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, IpcError> {
    let (stdout_file, child_stdout) = ferryx_foundation::blocking::run_blocking(|| {
        let file = tempfile::tempfile()
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
        let child_file = file
            .try_clone()
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
        Ok((std::sync::Arc::new(file), child_file))
    })
    .await?;
    let mut child = spawn_child_with_stdout(plan, Stdio::piped(), Stdio::from(child_stdout))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| IpcError::internal("Missing SSH stdin"))?;
    let write = async move {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(&input).await?;
        stdin.shutdown().await
    };
    collect_windows_output(
        child,
        stdout_file,
        deadline,
        max_bytes,
        Some(Box::pin(write)),
    )
    .await
}

/// Ceiling for probe-style commands (listings, reports, probes). Not a universal limit: see
/// [`bounded_output_with_limit`].
pub const PROBE_OUTPUT_LIMIT: usize = 16 * 1024;

async fn collect_finite_output(
    plan: &ShellCommandPlan,
    stdin: Stdio,
    deadline: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, IpcError> {
    #[cfg(windows)]
    {
        let (stdout_file, child_stdout) = ferryx_foundation::blocking::run_blocking(|| {
            let file = tempfile::tempfile()
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
            let child_stdout = file
                .try_clone()
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
            Ok((std::sync::Arc::new(file), child_stdout))
        })
        .await?;
        let child = spawn_child_with_stdout(plan, stdin, Stdio::from(child_stdout))?;
        collect_windows_output(child, stdout_file, deadline, max_bytes, None).await
    }
    #[cfg(not(windows))]
    {
        let child = spawn_child(plan, stdin)?;
        collect_pipe_output(child, deadline, max_bytes).await
    }
}

#[cfg(all(test, unix))]
async fn collect_output(
    child: tokio::process::Child,
    deadline: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, IpcError> {
    collect_pipe_output(child, deadline, max_bytes).await
}

#[cfg(not(windows))]
async fn collect_pipe_output(
    mut child: tokio::process::Child,
    deadline: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, IpcError> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| IpcError::internal("Missing SSH stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| IpcError::internal("Missing SSH stderr"))?;
    let read = async |stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>| {
        let mut bytes = Vec::new();
        stream
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > max_bytes {
            return Err(std::io::Error::other(format!(
                "SSH output exceeds {max_bytes} bytes"
            )));
        }
        Ok::<_, std::io::Error>(bytes)
    };
    let result = tokio::time::timeout(deadline, async {
        tokio::try_join!(child.wait(), read(Box::new(stdout)), read(Box::new(stderr)))
    })
    .await;
    let error = match result {
        Ok(Ok((status, stdout, stderr))) => {
            return if status.success() {
                Ok(stdout)
            } else {
                use base64::{engine::general_purpose::STANDARD, Engine as _};
                let text = std::str::from_utf8(&stderr).ok();
                let diagnostic = if stderr.is_empty() {
                    "Remote stderr was empty; raw bytes are available in details".to_string()
                } else {
                    match text.map(str::trim) {
                        Some(s) if !s.is_empty() => strip_ansi_colors(s),
                        Some(_) => "Remote stderr was whitespace only; raw bytes are available in details".to_string(),
                        None => "Remote stderr contained non-UTF-8 data; raw bytes are available in details".to_string(),
                    }
                };
                Err(IpcError::new(
                    IpcErrorCode::IoError,
                    format!(
                        "SSH command failed (exit {}): {}",
                        status
                            .code()
                            .map_or_else(|| "signal".into(), |code| code.to_string()),
                        diagnostic
                    ),
                )
                .with_details(serde_json::json!({
                    "stage": "execution",
                    "exitCode": status.code(),
                    "stderr": text,
                    "stderrBase64": STANDARD.encode(&stderr),
                    "encoding": if text.is_some() { "utf-8" } else { "unknown" }
                })))
            };
        }
        Err(_) => super::runtime::error(
            IpcErrorCode::IoError,
            "transport",
            "SSH operation timed out",
        ),
        Ok(Err(error)) => IpcError::new(
            IpcErrorCode::IoError,
            format!("SSH probe output failed: {error}"),
        ),
    };
    // kill() also waits/reaps. Cancellation drops a kill_on_drop-owned child.
    child.kill().await.map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to terminate SSH probe: {e}"),
        )
    })?;
    Err(error)
}

#[cfg(any(windows, test))]
fn append_stderr_prefix(prefix: &mut Vec<u8>, chunk: &[u8], max_bytes: usize) {
    let remaining = max_bytes.saturating_sub(prefix.len());
    if remaining > 0 {
        let take = chunk.len().min(remaining);
        prefix.extend_from_slice(&chunk[..take]);
    }
}

#[cfg(windows)]
async fn collect_windows_output(
    mut child: tokio::process::Child,
    stdout_file: std::sync::Arc<std::fs::File>,
    deadline: Duration,
    max_bytes: usize,
    stdin_write: Option<
        std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>>,
    >,
) -> Result<Vec<u8>, IpcError> {
    use tokio::io::AsyncReadExt;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| IpcError::internal("Missing SSH stderr"))?;
    let stderr_prefix = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let stderr_prefix_reader = stderr_prefix.clone();
    let stderr_read = async move {
        let mut bytes = Vec::new();
        let mut stderr = stderr.take(max_bytes as u64 + 1);
        let mut chunk = [0u8; 1024];
        loop {
            let count = stderr.read(&mut chunk).await?;
            if count == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..count]);
            append_stderr_prefix(
                &mut stderr_prefix_reader.lock().unwrap(),
                &chunk[..count],
                max_bytes,
            );
        }
        if bytes.len() > max_bytes {
            return Err(std::io::Error::other(format!(
                "SSH stderr exceeds {max_bytes} bytes"
            )));
        }
        Ok::<_, std::io::Error>(bytes)
    };
    tokio::pin!(stderr_read);
    let mut stdin_write = stdin_write;
    let mut stderr_bytes = None;
    let mut stdin_done = stdin_write.is_none();
    let result = tokio::time::timeout(deadline, async {
        let mut interval = tokio::time::interval(WINDOWS_STDOUT_CHECK_INTERVAL);
        let mut status = None;
        loop {
            if status.is_some() && stderr_bytes.is_some() && stdin_done { break; }
            tokio::select! {
                result = child.wait(), if status.is_none() => {
                    status = Some(result?);
                }
                result = &mut stderr_read, if stderr_bytes.is_none() => {
                    stderr_bytes = Some(result?);
                }
                result = async { stdin_write.as_mut().expect("stdin writer present").as_mut().await }, if !stdin_done => {
                    stdin_done = true;
                    result?;
                }
                _ = interval.tick() => {
                    let file = stdout_file.clone();
                    let len = ferryx_foundation::blocking::run_blocking(move || {
                        let metadata_file = file.try_clone().map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
                        metadata_file.metadata().map(|metadata| metadata.len())
                            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
                    }).await.map_err(|error| std::io::Error::other(error.to_string()))?;
                    if len > max_bytes as u64 {
                        return Err(std::io::Error::other(format!("SSH output exceeds {max_bytes} bytes")));
                    }
                }
            }
        }
        let status = status.expect("child wait completed");
        let stderr = stderr_bytes.expect("stderr read completed");
        use std::io::{Read, Seek, SeekFrom};
        let file = stdout_file.clone();
        let stdout = ferryx_foundation::blocking::run_blocking(move || {
            let mut file = file.try_clone().map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
            file.seek(SeekFrom::Start(0)).map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
            let mut bytes = Vec::new();
            file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
            Ok(bytes)
        }).await.map_err(|error| std::io::Error::other(error.to_string()))?;
        if stdout.len() > max_bytes { return Err(std::io::Error::other(format!("SSH output exceeds {max_bytes} bytes"))); }
        Ok((status, stderr, stdout))
    }).await;
    match result {
        Ok(Ok((status, stderr, stdout))) => {
            if status.success() {
                return Ok(stdout);
            }
            Err(ssh_status_error(status, &stderr))
        }
        Err(_) => {
            child.kill().await.map_err(|error| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Failed to terminate SSH probe: {error}"),
                )
            })?;
            let stderr = stderr_prefix.lock().unwrap().clone();
            Err(timeout_error_with_stderr(&stderr))
        }
        Ok(Err(error)) => {
            child.kill().await.map_err(|kill_error| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Failed to terminate SSH probe: {kill_error}"),
                )
            })?;
            Err(IpcError::new(
                IpcErrorCode::IoError,
                format!("SSH probe output failed: {error}"),
            ))
        }
    }
}

#[cfg(windows)]
fn timeout_error_with_stderr(stderr: &[u8]) -> IpcError {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let text = std::str::from_utf8(stderr).ok();
    super::runtime::error(
        IpcErrorCode::IoError,
        "transport",
        "SSH operation timed out",
    )
    .with_details(serde_json::json!({
        "stage": "transport",
        "stderr": text,
        "stderrBase64": STANDARD.encode(stderr),
        "encoding": if text.is_some() { "utf-8" } else { "unknown" },
    }))
}

#[cfg(windows)]
fn ssh_status_error(status: std::process::ExitStatus, stderr: &[u8]) -> IpcError {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let text = std::str::from_utf8(stderr).ok();
    let diagnostic = if stderr.is_empty() {
        "Remote stderr was empty; raw bytes are available in details".to_string()
    } else {
        match text.map(str::trim) {
            Some(s) if !s.is_empty() => strip_ansi_colors(s),
            Some(_) => {
                "Remote stderr was whitespace only; raw bytes are available in details".to_string()
            }
            None => "Remote stderr contained non-UTF-8 data; raw bytes are available in details"
                .to_string(),
        }
    };
    IpcError::new(
        IpcErrorCode::IoError,
        format!(
            "SSH command failed (exit {}): {diagnostic}",
            status
                .code()
                .map_or_else(|| "signal".into(), |code| code.to_string())
        ),
    )
    .with_details(serde_json::json!({
        "stage":"execution", "exitCode":status.code(), "stderr":text,
        "stderrBase64":STANDARD.encode(stderr), "encoding":if text.is_some(){"utf-8"}else{"unknown"}
    }))
}

#[cfg(test)]
#[path = "direct_tests.rs"]
mod tests;

#[cfg(test)]
mod stderr_prefix_tests {
    use super::append_stderr_prefix;

    #[test]
    fn appends_incrementally_and_truncates_at_max_bytes() {
        let mut prefix = Vec::new();
        append_stderr_prefix(&mut prefix, b"abcd", 6);
        assert_eq!(prefix, b"abcd");
        append_stderr_prefix(&mut prefix, b"efgh", 6);
        assert_eq!(prefix, b"abcdef");
        append_stderr_prefix(&mut prefix, b"ijkl", 6);
        assert_eq!(prefix, b"abcdef");
    }
}
