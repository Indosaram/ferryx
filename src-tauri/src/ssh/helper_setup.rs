//! Remote helper installation and SSH-independent startup lifecycle.

use crate::ipc::{IpcError, IpcErrorCode};
use crate::ssh::direct;
use crate::ssh::helper_runtime::hygiene::drain;
use crate::ssh::runtime::{self, RemoteEnvironment, RemoteExecutor, RemotePlatform};
use crate::ssh::SshHost;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperLocation {
    pub executable: String,
    pub root: String,
}

/// Stdout marker printed by the upload script when installation succeeded.
pub const INSTALL_READY_MARKER: &str = "FERRYX_INSTALL_OK";

/// Stdout marker prefix printed when helper binary replacement was deferred.
pub const INSTALL_DEFERRED_MARKER: &str = "FERRYX_INSTALL_DEFERRED:";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeferredPayload {
    reason: String,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    running_version: Option<String>,
    #[serde(default)]
    installed_version: Option<String>,
}

/// Honest Terminal Helper readiness from a bounded, non-installing remote check.
///
/// `Installed` means the helper binary was observed present (and executable on
/// POSIX) at the default location. `Missing` means the remote explicitly
/// reported the binary absent or not executable. `Unknown` covers every other
/// outcome (timeout, transport failure, unexpected output): no claim is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HelperProbeState {
    Installed,
    Missing,
    Unknown,
}

/// Stdout marker printed by the probe script when the helper binary checks out.
const PROBE_READY_MARKER: &str = "FERRYX_HELPER_READY";

#[derive(Debug, Deserialize)]
struct HelperReadyEvent {
    event: String,
    protocol: u32,
}

/// 32 lowercase hex characters of the host-id digest: the collision-resistant
/// value [`host_slug`] appends, reused as the compact runtime-root component so
/// the helper's socket path stays inside the Unix socket limit (`SUN_LEN`).
pub(crate) fn host_digest(host_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(host_id.as_bytes());
    let digest = hasher.finalize();
    let hex_hash: String = digest.iter().map(|b| format!("{:02x}", b)).collect();
    hex_hash[..32].to_string()
}

pub(crate) fn host_slug(host_id: &str) -> String {
    let hex_hash = host_digest(host_id);
    let safe_prefix: String = host_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(16)
        .collect();
    if safe_prefix.is_empty() {
        format!("host-{hex_hash}")
    } else {
        format!("{safe_prefix}-{hex_hash}")
    }
}

pub fn default_location(
    host: &SshHost,
    env: &RemoteEnvironment,
) -> Result<HelperLocation, IpcError> {
    env.platform.validate_path(&env.home)?;
    let slug = host_slug(&host.id);
    let (executable, root) = match env.platform {
        RemotePlatform::Posix => {
            let home = env.home.trim_end_matches('/');
            (
                format!("{home}/.ferryx/bin/ferryx-remote-helper"),
                format!("{home}/.ferryx/helper/{slug}"),
            )
        }
        RemotePlatform::Windows => {
            let home = env.home.trim_end_matches(&['\\', '/'][..]);
            (
                format!("{home}\\.ferryx\\bin\\ferryx-remote-helper.exe"),
                format!("{home}\\.ferryx\\helper\\{slug}"),
            )
        }
    };
    env.platform.validate_path(&executable)?;
    env.platform.validate_path(&root)?;
    Ok(HelperLocation { executable, root })
}

pub fn parse_install_output(stdout: &[u8], location: &HelperLocation) -> Result<(), IpcError> {
    let text = std::str::from_utf8(stdout).map_err(|_| {
        IpcError::new(
            IpcErrorCode::IoError,
            "Remote helper installation output is not valid UTF-8",
        )
    })?;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(INSTALL_DEFERRED_MARKER) {
            let rest = rest.trim();
            let payload: DeferredPayload = serde_json::from_str(rest).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("Malformed helper deferral payload: {e}"),
                )
                .with_details(serde_json::json!({
                    "stage": "install",
                    "output": trimmed,
                }))
            })?;

            if payload.reason != "live_daemon" {
                return Err(IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("Unrecognized helper deferral reason: {}", payload.reason),
                )
                .with_details(serde_json::json!({
                    "stage": "install",
                    "reason": payload.reason,
                    "output": trimmed,
                })));
            }

            let pid_str = payload
                .pid
                .map(|p| format!(" (PID {p})"))
                .unwrap_or_default();
            let running = payload.running_version.as_deref().unwrap_or("unknown");
            let installed = payload.installed_version.as_deref().unwrap_or("unknown");

            return Err(IpcError::new(
                IpcErrorCode::Unsupported,
                format!(
                    "Remote helper upgrade deferred: helper daemon is already running{pid_str} (running version: {running}, installed version: {installed}). Existing sessions remain active and usable without interruption.",
                ),
            )
            .with_details(serde_json::json!({
                "stage": "helper_upgrade_deferred",
                "reason": "live_daemon",
                "pid": payload.pid,
                "runningVersion": payload.running_version,
                "installedVersion": payload.installed_version,
                "executable": location.executable,
                "root": location.root,
            })));
        }
        if trimmed == INSTALL_READY_MARKER {
            return Ok(());
        }
    }

    Err(IpcError::new(
        IpcErrorCode::IoError,
        "Remote helper install script did not produce a valid installation marker",
    )
    .with_details(serde_json::json!({
        "stage": "install",
        "output": text.trim(),
    })))
}

/// Raw stdin-mode PowerShell invocation for Windows helper uploads.
///
/// [`RemoteExecutor::command`] wraps its argument as an `-EncodedCommand`
/// script, so passing "-Command -" through it makes the remote shell decode
/// and *execute a program named* `-Command` (exit 1: the term is not
/// recognized). The upload script itself arrives on stdin, which is exactly
/// what the POSIX arm's `sh -c 'sh -s'` achieves.
fn windows_stdin_command(executor: RemoteExecutor) -> String {
    format!(
        "{} -NoLogo -NoProfile -NonInteractive -Command -",
        executor.program()
    )
}

/// Pure pairing of the upload transport command with the payload bytes for
/// one platform, so tests can bind `install` to a stdin-mode command without
/// touching SSH.
fn install_invocation(
    env: &RemoteEnvironment,
    location: &HelperLocation,
    binary_data: Vec<u8>,
) -> (String, Vec<u8>) {
    match env.platform {
        RemotePlatform::Posix => {
            let script = build_posix_upload_script(location, &binary_data);
            (env.executor.command("sh -s"), script.into_bytes())
        }
        RemotePlatform::Windows => {
            let script = build_windows_upload_script(location, &binary_data);
            (windows_stdin_command(env.executor), script.into_bytes())
        }
    }
}

pub async fn install(
    host: &SshHost,
    env: &RemoteEnvironment,
    location: &HelperLocation,
    local_binary: &Path,
) -> Result<(), IpcError> {
    env.platform.validate_path(&location.executable)?;
    env.platform.validate_path(&location.root)?;

    let local_path = local_binary.to_path_buf();
    let binary_data = tokio::task::spawn_blocking(move || {
        let metadata = std::fs::metadata(&local_path).map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!(
                    "Local helper binary not accessible at {}: {}",
                    local_path.display(),
                    e
                ),
            )
        })?;
        if !metadata.is_file() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidPath,
                format!(
                    "Local helper binary path {} is not a regular file",
                    local_path.display()
                ),
            ));
        }
        let bytes = std::fs::read(&local_path).map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!(
                    "Failed to read local helper binary from {}: {}",
                    local_path.display(),
                    e
                ),
            )
        })?;
        if bytes.is_empty() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidPath,
                format!("Local helper binary at {} is empty", local_path.display()),
            ));
        }
        Ok(bytes)
    })
    .await
    .map_err(|e| {
        IpcError::new(
            IpcErrorCode::InternalError,
            format!("Join error in blocking offload: {e}"),
        )
    })??;

    let (cmd, input_bytes) = install_invocation(env, location, binary_data);

    let plan = direct::ssh_plan(host, cmd, false)?;
    let output = direct::bounded_output_with_stdin(&plan, Duration::from_secs(60), input_bytes)
        .await
        .map_err(|mut err| {
            if let Some(details) = err.details.as_mut() {
                details["stage"] = "install".into();
                details["executable"] = location.executable.clone().into();
            }
            err
        })?;

    parse_install_output(&output, location)
}

pub(crate) fn parse_ready_output(bytes: &[u8]) -> Result<(), IpcError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        IpcError::new(
            IpcErrorCode::IoError,
            "Remote helper startup output is not valid UTF-8",
        )
    })?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(event) = serde_json::from_str::<HelperReadyEvent>(trimmed) {
            if event.event == "ready" && event.protocol == 1 {
                return Ok(());
            }
        }
    }
    Err(IpcError::new(
        IpcErrorCode::IoError,
        "Remote helper startup did not produce a valid ready event",
    )
    .with_details(serde_json::json!({
        "stage": "startup",
        "operation": "helper_startup_readiness",
        "output": text.trim(),
    })))
}

pub(crate) fn map_ensure_started_error(err: IpcError, location: &HelperLocation) -> IpcError {
    let stage = err
        .details
        .as_ref()
        .and_then(|d| d.get("stage"))
        .and_then(|s| s.as_str());
    let exit_code = err
        .details
        .as_ref()
        .and_then(|d| d.get("exitCode"))
        .and_then(|c| c.as_i64());
    let stderr = err
        .details
        .as_ref()
        .and_then(|d| d.get("stderr"))
        .and_then(|s| s.as_str())
        .unwrap_or("");

    // Preserve transport/connection errors (exit 255 or transport stage)
    if exit_code == Some(255) || stage == Some("transport") {
        return err;
    }

    let has_missing_marker = stderr.contains("FERRYX_ERR_HELPER_MISSING")
        || err.message.contains("FERRYX_ERR_HELPER_MISSING");
    let has_not_executable_marker = stderr.contains("FERRYX_ERR_HELPER_NOT_EXECUTABLE")
        || err.message.contains("FERRYX_ERR_HELPER_NOT_EXECUTABLE");

    // Reject contradictory markers or exit codes
    if (has_missing_marker && (has_not_executable_marker || exit_code == Some(126)))
        || (exit_code == Some(127) && has_not_executable_marker)
    {
        return err;
    }

    let is_missing = exit_code == Some(127) || (exit_code == Some(1) && has_missing_marker);
    let is_permissions =
        exit_code == Some(126) || (exit_code == Some(1) && has_not_executable_marker);

    let cause = err.details.clone();

    if is_missing {
        let mut details = serde_json::json!({
            "stage": "helper_missing",
            "operation": "helper_startup_readiness",
            "executable": location.executable,
            "root": location.root,
        });
        if let Some(c) = cause {
            details["cause"] = c;
        }
        IpcError::new(
            IpcErrorCode::CliExecutableNotFound,
            format!(
                "Remote helper binary is not installed at '{}'. Run install to set up the helper.",
                location.executable
            ),
        )
        .with_details(details)
    } else if is_permissions {
        let mut details = serde_json::json!({
            "stage": "helper_permissions",
            "operation": "helper_startup_readiness",
            "executable": location.executable,
            "root": location.root,
        });
        if let Some(c) = cause {
            details["cause"] = c;
        }
        IpcError::new(
            IpcErrorCode::Unsupported,
            format!(
                "Remote helper binary at '{}' is not executable. Please verify permissions.",
                location.executable
            ),
        )
        .with_details(details)
    } else {
        err
    }
}

/// Bound on `start`: a live older helper of this host is upgraded in place (or retired on
/// Windows) instead of being left beside the new one, and that waits up to 30s for its
/// connections to go idle.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// The remote `start` invocation. `--upgrade-older` makes the helper replace any live helper of
/// an older version for this host: re-executed in place as the new binary on Unix, so its
/// sessions keep running, or retired on Windows. Older helpers ignore the flag.
fn start_script(host: &SshHost, env: &RemoteEnvironment, location: &HelperLocation) -> String {
    match env.platform {
        RemotePlatform::Posix => format!(
            "exe={}; root={}; host_id={}; \
             if [ ! -f \"$exe\" ]; then printf 'FERRYX_ERR_HELPER_MISSING\\n'; printf 'FERRYX_ERR_HELPER_MISSING\\n' >&2; exit 127; fi; \
             if [ ! -x \"$exe\" ]; then printf 'FERRYX_ERR_HELPER_NOT_EXECUTABLE\\n'; printf 'FERRYX_ERR_HELPER_NOT_EXECUTABLE\\n' >&2; exit 126; fi; \
             exec \"$exe\" start --root \"$root\" --host-id \"$host_id\" --upgrade-older",
            direct::quote_posix(&location.executable),
            direct::quote_posix(&location.root),
            direct::quote_posix(&host.id)
        ),
        RemotePlatform::Windows => format!(
            "$exe = {}; $root = {}; $hostId = {}; \
             if (-not [System.IO.File]::Exists($exe)) {{ [Console]::Out.WriteLine('FERRYX_ERR_HELPER_MISSING'); [Console]::Error.WriteLine('FERRYX_ERR_HELPER_MISSING'); exit 127; }}; \
             & $exe start --root $root --host-id $hostId --upgrade-older 2>&1 | ForEach-Object {{ \
                 if ($_ -is [System.Management.Automation.ErrorRecord]) {{ [Console]::Error.WriteLine($_.ToString()) }} \
                 else {{ [Console]::Out.WriteLine($_.ToString()) }} \
             }}; exit $LASTEXITCODE",
            runtime::powershell_data(&location.executable),
            runtime::powershell_data(&location.root),
            runtime::powershell_data(&host.id)
        ),
    }
}

pub async fn ensure_started(
    host: &SshHost,
    env: &RemoteEnvironment,
    location: &HelperLocation,
) -> Result<(), IpcError> {
    env.platform.validate_path(&location.executable)?;
    env.platform.validate_path(&location.root)?;

    let script = start_script(host, env, location);

    let plan = direct::ssh_plan(host, env.executor.command(&script), false)?;
    let output = direct::bounded_output(&plan, START_TIMEOUT)
        .await
        .map_err(|mut err| {
            let details = err.details.get_or_insert_with(|| serde_json::json!({}));
            details["operation"] = "helper_startup_readiness".into();
            err
        });

    match output {
        Ok(stdout_bytes) => parse_ensure_started_output(&stdout_bytes, location),
        Err(err) => Err(map_ensure_started_error(err, location)),
    }
}

pub(crate) fn parse_ensure_started_output(
    stdout_bytes: &[u8],
    location: &HelperLocation,
) -> Result<(), IpcError> {
    // A server that reports every command as exit 0 turns a missing helper into an
    // apparent success; the sentinel the script also prints on stdout still says so.
    if let Some(sentinel) = stdout_sentinel(stdout_bytes) {
        let exit_code = if sentinel == HELPER_MISSING_SENTINEL {
            127
        } else {
            126
        };
        return Err(map_ensure_started_error(
            IpcError::new(IpcErrorCode::IoError, sentinel).with_details(serde_json::json!({
                "stage": "execution",
                "exitCode": exit_code,
                "stderr": sentinel,
            })),
            location,
        ));
    }
    parse_ready_output(stdout_bytes).map_err(|mut err| {
        let details = err.details.get_or_insert_with(|| serde_json::json!({}));
        details["operation"] = "helper_startup_readiness".into();
        err
    })
}

/// Pure classification of a probe outcome: no I/O, unit-testable.
///
/// `Ok(stdout)` with the success marker means the binary was observed ready.
/// Either explicit stderr sentinel (missing or not-executable) means the helper
/// is not usable. Timeouts, transport failures, and anything else stay
/// `Unknown` so the UI never claims readiness it did not observe.
pub(crate) fn classify_probe_result(result: Result<&[u8], &IpcError>) -> HelperProbeState {
    match result {
        Ok(stdout) => {
            let text = std::str::from_utf8(stdout).unwrap_or("");
            if text.contains(PROBE_READY_MARKER) {
                HelperProbeState::Installed
            } else if stdout_sentinel(stdout).is_some() {
                // Reported as exit 0 by a server that drops exit status: the sentinel decides.
                HelperProbeState::Missing
            } else {
                HelperProbeState::Unknown
            }
        }
        Err(err) => classify_probe_error(err),
    }
}

const HELPER_MISSING_SENTINEL: &str = "FERRYX_ERR_HELPER_MISSING";
const HELPER_NOT_EXECUTABLE_SENTINEL: &str = "FERRYX_ERR_HELPER_NOT_EXECUTABLE";

/// The missing/not-executable sentinel when the helper scripts printed one on stdout. They print
/// it there as well as on stderr because some SSH servers report every command as exit 0.
fn stdout_sentinel(stdout: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(stdout);
    let mut lines = text.lines().map(str::trim);
    lines.find_map(|line| match line {
        HELPER_MISSING_SENTINEL => Some(HELPER_MISSING_SENTINEL),
        HELPER_NOT_EXECUTABLE_SENTINEL => Some(HELPER_NOT_EXECUTABLE_SENTINEL),
        _ => None,
    })
}

fn classify_probe_error(err: &IpcError) -> HelperProbeState {
    let details = err.details.as_ref();
    let stage = details
        .and_then(|d| d.get("stage"))
        .and_then(|s| s.as_str());
    let exit_code = details
        .and_then(|d| d.get("exitCode"))
        .and_then(|c| c.as_i64());
    let stderr = details
        .and_then(|d| d.get("stderr"))
        .and_then(|s| s.as_str())
        .unwrap_or("");

    // Transport and connection failures (exit 255, timeouts) say nothing about
    // the helper binary, so they must not read as Missing.
    if exit_code == Some(255) || stage == Some("transport") {
        return HelperProbeState::Unknown;
    }

    let has_missing_marker = stderr.contains("FERRYX_ERR_HELPER_MISSING")
        || err.message.contains("FERRYX_ERR_HELPER_MISSING");
    let has_not_executable_marker = stderr.contains("FERRYX_ERR_HELPER_NOT_EXECUTABLE")
        || err.message.contains("FERRYX_ERR_HELPER_NOT_EXECUTABLE");

    // Contradictory signals are untrustworthy: claim nothing.
    if (has_missing_marker && (has_not_executable_marker || exit_code == Some(126)))
        || (exit_code == Some(127) && has_not_executable_marker)
    {
        return HelperProbeState::Unknown;
    }

    // Windows sshd.exe normalizes child exit codes to 1, so the explicit
    // stderr sentinels are the reliable signal there; POSIX adds 127/126.
    // Both sentinels mean the helper is not usable at its default location.
    if has_missing_marker
        || has_not_executable_marker
        || exit_code == Some(127)
        || exit_code == Some(126)
    {
        HelperProbeState::Missing
    } else {
        HelperProbeState::Unknown
    }
}

pub fn probe_locations(
    host: &SshHost,
    environment: &RemoteEnvironment,
) -> Result<Vec<HelperLocation>, IpcError> {
    let mut locations = Vec::with_capacity(2);
    if let Ok(qualified) = qualified_location(
        host,
        environment,
        crate::ssh::helper_runtime::process::HELPER_VERSION,
    ) {
        locations.push(qualified);
    }
    locations.push(default_location(host, environment)?);
    Ok(locations)
}

/// Bounded (<=15s), non-installing readiness check for the helper binary.
///
/// Tests existence (plus executability on POSIX) at candidate locations:
/// first checks `qualified_location` for the current bundled helper version,
/// falling back to unversioned `default_location` for legacy installs.
/// It never writes, never installs, and never executes or spawns the helper,
/// so no persistent remote process can linger. Remote platform dispatch and
/// the bounded exec helper mirror `ensure_started`.
fn probe_ready_script(environment: &RemoteEnvironment, location: &HelperLocation) -> String {
    match environment.platform {
        RemotePlatform::Posix => format!(
            "exe={}; \
             if [ ! -f \"$exe\" ]; then printf 'FERRYX_ERR_HELPER_MISSING\\n'; printf 'FERRYX_ERR_HELPER_MISSING\\n' >&2; exit 127; fi; \
             if [ ! -x \"$exe\" ]; then printf 'FERRYX_ERR_HELPER_NOT_EXECUTABLE\\n'; printf 'FERRYX_ERR_HELPER_NOT_EXECUTABLE\\n' >&2; exit 126; fi; \
             printf 'FERRYX_HELPER_READY\\n'",
            direct::quote_posix(&location.executable)
        ),
        RemotePlatform::Windows => format!(
            "$exe = {}; \
             if (-not [System.IO.File]::Exists($exe)) {{ [Console]::Out.WriteLine('FERRYX_ERR_HELPER_MISSING'); [Console]::Error.WriteLine('FERRYX_ERR_HELPER_MISSING'); exit 127; }}; \
             [Console]::WriteLine('FERRYX_HELPER_READY')",
            runtime::powershell_data(&location.executable)
        ),
    }
}

pub(super) async fn probe_ready_at_with<F, Fut>(
    environment: &RemoteEnvironment,
    location: &HelperLocation,
    mut run: F,
) -> HelperProbeState
where
    F: FnMut(RemoteExecutor, String, Duration) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, IpcError>>,
{
    let script = probe_ready_script(environment, location);
    match run(environment.executor, script, Duration::from_secs(10)).await {
        Ok(stdout) => classify_probe_result(Ok(&stdout)),
        Err(err) => classify_probe_result(Err(&err)),
    }
}

pub(super) async fn probe_ready_with<F, Fut>(
    host: &SshHost,
    environment: &RemoteEnvironment,
    mut run: F,
) -> HelperProbeState
where
    F: FnMut(RemoteExecutor, String, Duration) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, IpcError>>,
{
    let locations = match probe_locations(host, environment) {
        Ok(locs) => locs,
        Err(_) => return HelperProbeState::Unknown,
    };
    let mut last_state = HelperProbeState::Missing;
    for location in &locations {
        let state = probe_ready_at_with(environment, location, &mut run).await;
        if state == HelperProbeState::Installed {
            return HelperProbeState::Installed;
        }
        last_state = state;
    }
    last_state
}

pub async fn probe_ready(host: &SshHost, environment: &RemoteEnvironment) -> HelperProbeState {
    probe_ready_with(host, environment, |executor, script, timeout| async move {
        let plan = direct::ssh_plan(host, executor.command(&script), false)?;
        direct::bounded_output(&plan, timeout)
            .await
            .map_err(|mut err| {
                let details = err.details.get_or_insert_with(|| serde_json::json!({}));
                details["operation"] = "helper_readiness_probe".into();
                details["executor"] = executor.program().into();
                err
            })
    })
    .await
}

pub async fn probe_ready_at(
    host: &SshHost,
    environment: &RemoteEnvironment,
    location: &HelperLocation,
) -> HelperProbeState {
    probe_ready_at_with(
        environment,
        location,
        |executor, script, timeout| async move {
            let plan = direct::ssh_plan(host, executor.command(&script), false)?;
            direct::bounded_output(&plan, timeout)
                .await
                .map_err(|mut err| {
                    let details = err.details.get_or_insert_with(|| serde_json::json!({}));
                    details["operation"] = "helper_readiness_probe".into();
                    details["executor"] = executor.program().into();
                    err
                })
        },
    )
    .await
}

pub fn chunk_base64(bytes: &[u8], line_length: usize) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let encoded = STANDARD.encode(bytes);
    let mut chunked = String::with_capacity(encoded.len() + (encoded.len() / line_length) * 2);
    for chunk in encoded.as_bytes().chunks(line_length) {
        chunked.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        chunked.push('\n');
    }
    chunked
}

pub fn build_posix_upload_script(location: &HelperLocation, binary_bytes: &[u8]) -> String {
    let chunked = chunk_base64(binary_bytes, 76);
    format!(
        "dest={}; root={}; \
         parent=$(dirname \"$dest\"); mkdir -p \"$parent\" && chmod 700 \"$parent\"; \
         tmp=\"${{dest}}.tmp.$$\"; trap 'rm -f \"$tmp\"' EXIT HUP INT TERM; \
         (base64 -d 2>/dev/null || base64 -D 2>/dev/null || openssl enc -base64 -d 2>/dev/null) << 'FERRYX_HELPER_PAYLOAD_EOF' > \"$tmp\"\n\
{}\
FERRYX_HELPER_PAYLOAD_EOF\n\
         decode_ok=$?; \
         if [ \"$decode_ok\" -ne 0 ] || [ ! -s \"$tmp\" ]; then rm -f \"$tmp\"; exit 1; fi; \
         chmod 700 \"$tmp\" && \
         daemon_pid=\"\" && \
         if [ -f \"$root/endpoint.json\" ]; then \
             pid=$(tr -d ' \\t\\r\\n' < \"$root/endpoint.json\" 2>/dev/null | sed -n 's/.*\"pid\":\\([0-9]\\{{1,\\}}\\).*/\\1/p'); \
             if [ -n \"$pid\" ] && [ \"$pid\" -gt 0 ] 2>/dev/null; then \
                 if kill -0 \"$pid\" 2>/dev/null && ps -p \"$pid\" -o comm= 2>/dev/null | grep -Eq '(^|/)ferryx-remote-h(elper)?$'; then \
                     daemon_pid=\"$pid\"; \
                 fi; \
             fi; \
         fi; \
         if [ -n \"$daemon_pid\" ]; then \
             rm -f \"$tmp\"; \
             printf 'FERRYX_INSTALL_DEFERRED:{{\"reason\":\"live_daemon\",\"pid\":%d}}\\n' \"$daemon_pid\"; \
             exit 0; \
         fi; \
         mv -f \"$tmp\" \"$dest\" && printf 'FERRYX_INSTALL_OK\\n'",
        direct::quote_posix(&location.executable),
        direct::quote_posix(&location.root),
        chunked
    )
}

pub fn build_windows_upload_script(location: &HelperLocation, binary_bytes: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    // Delivered on stdin to `<shell> -Command -`: that mode silently discards
    // multi-line here-strings on live Windows hosts (pwsh 7.6.6 and
    // powershell.exe both exit 0 with no output), so the payload is assigned as
    // one newline-free single-quoted literal instead.
    let encoded = STANDARD.encode(binary_bytes);
    format!(
        "$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; \
         [Console]::OutputEncoding = New-Object Text.UTF8Encoding($false); \
         try {{ \
             $dest = {}; \
             $root = {}; \
             $dir = [System.IO.Path]::GetDirectoryName($dest); \
             if (-not [System.IO.Directory]::Exists($dir)) {{ [System.IO.Directory]::CreateDirectory($dir) | Out-Null }}; \
             $tmp = \"$dest.tmp.\" + [System.Guid]::NewGuid().ToString('N'); \
             $b64 = '{}'; \
             [System.IO.File]::WriteAllBytes($tmp, [System.Convert]::FromBase64String($b64.Trim())); \
             $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent(); \
             $userAcc = if ($identity.User) {{ '*' + $identity.User.Value }} else {{ \"$($env:USERDOMAIN)\\$($env:USERNAME)\" }}; \
             $aclRes = & icacls $tmp /inheritance:r /grant:r \"$($userAcc):(F)\" 2>&1; \
             if ($LASTEXITCODE -ne 0) {{ $aclRes = & icacls $tmp /inheritance:r /grant:r \"$($env:USERNAME):(F)\" 2>&1 }}; \
             if ($LASTEXITCODE -ne 0) {{ throw \"Failed to set private ACL on helper binary: $aclRes\" }}; \
             $epPath = Join-Path $root 'endpoint.json'; \
             $daemonProc = $null; \
             if ([System.IO.File]::Exists($epPath)) {{ \
                 try {{ \
                     $ep = Get-Content -Raw $epPath | ConvertFrom-Json; \
                     if ($ep.pid) {{ \
                         $proc = Get-Process -Id $ep.pid -ErrorAction SilentlyContinue; \
                         if ($proc -and $proc.ProcessName -eq 'ferryx-remote-helper') {{ \
                             $daemonProc = $proc; \
                         }} \
                     }} \
                 }} catch {{}} \
             }}; \
             if ($daemonProc) {{ \
                 if ([System.IO.File]::Exists($tmp)) {{ try {{ [System.IO.File]::Delete($tmp); }} catch {{}} }}; \
                 $json = @{{ reason = 'live_daemon'; pid = [int]$daemonProc.Id }} | ConvertTo-Json -Compress; \
                 [Console]::WriteLine(\"FERRYX_INSTALL_DEFERRED:$json\"); \
                 exit 0; \
             }}; \
             $old = \"$dest.old\"; \
             if ([System.IO.File]::Exists($old)) {{ [System.IO.File]::Delete($old); }}; \
             if ([System.IO.File]::Exists($dest)) {{ [System.IO.File]::Move($dest, $old); }}; \
             [System.IO.File]::Move($tmp, $dest); \
             if ([System.IO.File]::Exists($old)) {{ try {{ [System.IO.File]::Delete($old); }} catch {{}} }}; \
             [Console]::WriteLine('FERRYX_INSTALL_OK'); \
         }} catch {{ \
             if ($old -and -not [System.IO.File]::Exists($dest) -and [System.IO.File]::Exists($old)) {{ \
                 try {{ [System.IO.File]::Move($old, $dest) | Out-Null; }} catch {{}} \
             }}; \
             [Console]::Error.Write($_.Exception.Message); \
             exit 1; \
         }}",
        runtime::powershell_data(&location.executable),
        runtime::powershell_data(&location.root),
        encoded
    )
}

fn is_macos_environment(env: &RemoteEnvironment) -> bool {
    env.os == Some(crate::remote::machine_protocol::Platform::Macos)
        || env.version.starts_with("Darwin")
}

pub fn qualified_location(
    host: &SshHost,
    env: &RemoteEnvironment,
    version_tag: &str,
) -> Result<HelperLocation, IpcError> {
    env.platform.validate_path(&env.home)?;
    // On Linux and Windows the executable stays under the version-qualified
    // `versions/<tag>` tree. On macOS, TCC keys bare Mach-O binaries
    // (`client_type = 1`) by absolute executable path rather than bundle id, so
    // rotating the path on every release invalidates Full Disk Access and
    // Removable Volumes grants even with a stable Developer ID signature. Keep
    // the macOS executable at the stable `~/.ferryx/bin/ferryx-remote-helper`
    // path (replaced atomically via unlink-and-rename in
    // `build_posix_upload_script`, leaving already-running helper inodes alive)
    // while keeping the runtime root version- and host-digest-scoped (`r/<tag>/<digest>`)
    // so concurrent helper generations stay isolated within the 103-byte Unix
    // socket limit. Existing sessions keep the location persisted in their descriptor.
    let digest = host_digest(&host.id);

    let (executable, root) = match env.platform {
        RemotePlatform::Posix => {
            let home = env.home.trim_end_matches('/');
            let executable = if is_macos_environment(env) {
                format!("{home}/.ferryx/bin/ferryx-remote-helper")
            } else {
                format!("{home}/.ferryx/versions/{version_tag}/bin/ferryx-remote-helper")
            };
            (
                executable,
                format!("{home}/.ferryx/r/{version_tag}/{digest}"),
            )
        }
        RemotePlatform::Windows => {
            let home = env.home.trim_end_matches(&['\\', '/'][..]);
            (
                format!("{home}\\.ferryx\\versions\\{version_tag}\\bin\\ferryx-remote-helper.exe"),
                format!("{home}\\.ferryx\\r\\{version_tag}\\{digest}"),
            )
        }
    };
    env.platform.validate_path(&executable)?;
    env.platform.validate_path(&root)?;
    Ok(HelperLocation { executable, root })
}

pub async fn provision_qualified(
    host: &SshHost,
    env: &RemoteEnvironment,
    local_binary: &Path,
    version_or_tag: &str,
) -> Result<HelperLocation, IpcError> {
    let location = qualified_location(host, env, version_or_tag)?;
    install(host, env, &location, local_binary).await?;
    ensure_started(host, env, &location).await?;
    Ok(location)
}

pub async fn provision(
    host: &SshHost,
    env: &RemoteEnvironment,
    local_binary: &Path,
) -> Result<HelperLocation, IpcError> {
    let location = default_location(host, env)?;
    install(host, env, &location, local_binary).await?;
    ensure_started(host, env, &location).await?;
    Ok(location)
}

/// Budget for each drain script: the survey asks every live helper for `pty.list` (bounded per
/// helper on the host), the action waits for each stopped helper to exit.
const DRAIN_SCRIPT_TIMEOUT: Duration = Duration::from_secs(300);

/// Stops this host's remote helpers that own no session and removes their `r/<tag>/<digest>`
/// roots and unused `versions/<tag>` trees (`helper_runtime::hygiene::drain`). A helper that
/// lists any PTY, or does not answer `pty.list`, is left alone with its root.
pub(crate) async fn drain_idle_helpers_with<F, Fut>(
    env: &RemoteEnvironment,
    mut run: F,
) -> Result<drain::DrainOutcome, IpcError>
where
    F: FnMut(RemoteExecutor, String, Duration) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, IpcError>>,
{
    env.platform.validate_path(&env.home)?;
    let (platform, home) = match env.platform {
        RemotePlatform::Posix => (
            drain::Platform::Posix,
            direct::quote_posix(env.home.trim_end_matches('/')),
        ),
        RemotePlatform::Windows => (
            drain::Platform::Windows,
            runtime::powershell_data(env.home.trim_end_matches(&['\\', '/'][..])),
        ),
    };
    let survey = run(
        env.executor,
        drain::survey_script(platform, &home),
        DRAIN_SCRIPT_TIMEOUT,
    )
    .await?;
    let survey = drain::parse_survey(&survey).map_err(|message| {
        IpcError::new(
            IpcErrorCode::Custom(SSH_HELPER_DRAIN_FAILED.into()),
            message,
        )
    })?;
    let plan = drain::plan(&survey, platform);
    let mut outcome = if plan.has_work() {
        drain::parse_outcome(
            &run(
                env.executor,
                drain::action_script(&plan, platform, &home),
                DRAIN_SCRIPT_TIMEOUT,
            )
            .await?,
        )
    } else {
        drain::DrainOutcome::default()
    };
    outcome.kept.extend(
        plan.kept
            .into_iter()
            .map(|(root, why)| (format!("r/{}/{}", root.tag, root.digest), why.to_string())),
    );
    Ok(outcome)
}

pub(crate) const SSH_HELPER_DRAIN_FAILED: &str = "SSH_HELPER_DRAIN_FAILED";

/// The SSH command and stdin for one drain script. The script travels on stdin, never in the
/// command line: as an `-EncodedCommand` argument the Windows survey alone (UTF-16, then base64)
/// is longer than the 8191 characters cmd.exe, the default OpenSSH shell on Windows, accepts
/// ("The command line is too long"), and a POSIX action for many roots can pass the 128 KiB a
/// single Linux argument may hold. Windows reads it with `[Console]::In`: a
/// `[Console]::OpenStandardInput()` stream never sees the end of more than 4096 bytes from Windows
/// OpenSSH (measured on maho-win, PowerShell 5.1).
fn drain_invocation(executor: RemoteExecutor, script: String) -> (String, Vec<u8>) {
    let command = match executor {
        RemoteExecutor::Sh => executor.command("sh -s"),
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => executor.command(
            "[Console]::InputEncoding = New-Object Text.UTF8Encoding($false); \
             & ([scriptblock]::Create([Console]::In.ReadToEnd()))",
        ),
    };
    (command, script.into_bytes())
}

pub(crate) async fn drain_idle_helpers(host: &SshHost) -> Result<drain::DrainOutcome, IpcError> {
    let env = runtime::detect(host).await?;
    drain_idle_helpers_with(&env, |executor, script, timeout| async move {
        let (command, input) = drain_invocation(executor, script);
        let plan = direct::ssh_plan(host, command, false)?;
        direct::bounded_output_with_stdin_limit(&plan, timeout, input, drain::OUTPUT_LIMIT).await
    })
    .await
}

#[cfg(all(test, feature = "desktop"))]
#[path = "helper_setup_tests.rs"]
mod tests;
