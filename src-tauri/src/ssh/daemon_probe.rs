//! Asks an SSH target whether it has a Ferryx daemon install, and which machine it is.
//!
//! One non-interactive SSH command finds `ferryx-cli` in the standard install locations and runs
//! `ferryx-cli --version` and `ferryx-cli direct-trust identity`, which prints the machine's
//! public identity and the loopback gateway port its daemon binds. The probe only reads: it never
//! starts, stops or installs anything.
//!
//! The identity is a claim made by whatever answered on that SSH account, not proof. A caller
//! must still bind it with the Noise IK handshake (`paired_host::ssh_forward`) before it trusts
//! the daemon behind the port.

use super::runtime::{self, RemoteExecutor};
use super::{direct, master::ConnectionKey, SshHost};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// A found identity changes only when the target's Ferryx data is replaced, and a stale one is
/// caught by the Noise IK handshake, so it is kept for a while. The other outcomes are never
/// cached: an install or upgrade on the target must show up on the next probe.
const DAEMON_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const MARKER_PREFIX: &str = "FERRYX_DAEMON_PROBE_V1_";
const MAX_MACHINE_ID_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonProbe {
    /// `ferryx-cli` reported an identity complete enough to attach to its daemon.
    Daemon {
        machine_id: String,
        /// Standard base64 X25519 public key the daemon's Noise IK responder presents.
        attach_public_key: String,
        /// Loopback port the target's daemon gateway binds.
        gateway_port: u16,
        version: String,
    },
    /// No `ferryx-cli` in any standard install location.
    NotInstalled,
    /// A `ferryx-cli` exists but cannot report an attachable identity (too old or broken).
    /// `version` is `None` when it did not even print a version.
    Incompatible { version: Option<String> },
}

struct CachedProbe {
    connection: ConnectionKey,
    probe: DaemonProbe,
    cached_at: Instant,
}

/// Found daemons by `SshHost::id`. The connection key is kept with each entry so an edited host
/// (new hostname, port, key or jump host) under the same id is probed again.
#[derive(Default)]
struct ProbeCache {
    entries: Mutex<HashMap<String, CachedProbe>>,
}

impl ProbeCache {
    fn get(&self, host: &SshHost, now: Instant) -> Option<DaemonProbe> {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let fresh = entries.get(&host.id).is_some_and(|entry| {
            entry.connection == ConnectionKey::of(host)
                && now.saturating_duration_since(entry.cached_at) < DAEMON_CACHE_TTL
        });
        if !fresh {
            entries.remove(&host.id);
            return None;
        }
        entries.get(&host.id).map(|entry| entry.probe.clone())
    }

    fn record(&self, host: &SshHost, probe: &DaemonProbe, now: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(probe, DaemonProbe::Daemon { .. }) {
            entries.insert(
                host.id.clone(),
                CachedProbe {
                    connection: ConnectionKey::of(host),
                    probe: probe.clone(),
                    cached_at: now,
                },
            );
        } else {
            entries.remove(&host.id);
        }
    }

    fn forget(&self, host_id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(host_id);
    }
}

static CACHE: LazyLock<ProbeCache> = LazyLock::new(ProbeCache::default);

/// Probes `host` over SSH, answering from the per-host cache when a daemon was found recently.
pub async fn probe(host: &SshHost) -> Result<DaemonProbe, IpcError> {
    let environment = runtime::detect(host).await?;
    probe_cached_with(
        &CACHE,
        host,
        environment.executor,
        Instant::now(),
        |command, deadline| async move {
            let plan = direct::ssh_plan(host, command, false)?;
            direct::bounded_output(&plan, deadline).await
        },
    )
    .await
    .inspect_err(|err| {
        if err.code == IpcErrorCode::IoError {
            runtime::invalidate(host);
        }
    })
}

/// Drops the cached identity for `host_id`, e.g. after a handshake proved it wrong.
pub fn forget(host_id: &str) {
    CACHE.forget(host_id);
}

async fn probe_cached_with<F, Fut>(
    cache: &ProbeCache,
    host: &SshHost,
    executor: RemoteExecutor,
    now: Instant,
    run: F,
) -> Result<DaemonProbe, IpcError>
where
    F: FnOnce(String, Duration) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, IpcError>>,
{
    if let Some(cached) = cache.get(host, now) {
        return Ok(cached);
    }
    let marker = format!("{MARKER_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let command = executor.command(&probe_script(executor, &marker));
    let result = run(command, probe_budget(executor, host.jump_host.is_some()))
        .await
        .and_then(|bytes| parse_probe(&bytes, &marker));
    match &result {
        Ok(probe) => cache.record(host, probe, now),
        Err(_) => cache.forget(&host.id),
    }
    result
}

/// The connect timeout alone is up to 10 s through a jump host (`direct::ssh_plan`), and a
/// Windows shell start was measured at 6.7-12.0 s, before two `ferryx-cli` runs.
fn probe_budget(executor: RemoteExecutor, jump_host: bool) -> Duration {
    let base = match executor {
        RemoteExecutor::Sh => 12,
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => 30,
    };
    Duration::from_secs(base + if jump_host { 10 } else { 0 })
}

/// Prints `marker\0state\0version\0identity\0`, `state` being `none` or `found`. The script
/// always exits 0 so a CLI that rejects `direct-trust` reads as an empty identity, not as a
/// transport failure.
fn probe_script(executor: RemoteExecutor, marker: &str) -> String {
    match executor {
        RemoteExecutor::Sh => format!(
            "{} \
             v=$(\"$c\" --version </dev/null 2>/dev/null | head -n 1); \
             i=$(\"$c\" direct-trust identity </dev/null 2>/dev/null | tail -n 1); \
             printf '{marker}\\000found\\000%s\\000%s\\000' \"$v\" \"$i\"; exit 0",
            ferryx_cli_locator(
                executor,
                &format!("printf '{marker}\\000none\\000\\000\\000'; exit 0")
            )
        ),
        // `Continue` because Windows PowerShell turns a native command's stderr into a
        // terminating error under the executor's `Stop` preference.
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => format!(
            "$ErrorActionPreference='Continue'; {} \
             $v=[string](& $c --version 2>$null | Select-Object -First 1); \
             $i=[string](& $c direct-trust identity 2>$null | Select-Object -Last 1); \
             [Console]::Write(('{marker}','found',$v,$i,'' -join [char]0)); exit 0",
            ferryx_cli_locator(
                executor,
                &format!("[Console]::Write(('{marker}','none','','','' -join [char]0)); exit 0")
            )
        ),
    }
}

/// Script prefix that sets `$c` to the first `ferryx-cli` in the standard install locations, or
/// runs `on_missing` when there is none. The probe, `remote ssh-grant` and `service install` all
/// use it, so they always agree on which CLI they drive.
pub(crate) fn ferryx_cli_locator(executor: RemoteExecutor, on_missing: &str) -> String {
    match executor {
        RemoteExecutor::Sh => format!(
            "c=; for p in \"$HOME/.ferryx/bin/ferryx-cli\" \"$(command -v ferryx-cli 2>/dev/null)\" \
             \"$HOME/.local/bin/ferryx-cli\" /usr/local/bin/ferryx-cli \
             /Applications/Ferryx.app/Contents/MacOS/ferryx-cli; do \
             if [ -n \"$p\" ] && [ -f \"$p\" ] && [ -x \"$p\" ]; then c=$p; break; fi; done; \
             if [ -z \"$c\" ]; then {on_missing}; fi;"
        ),
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => format!(
            "$cands=@(); \
             if ($env:USERPROFILE) {{ $cands += (Join-Path $env:USERPROFILE '.ferryx\\bin\\ferryx-cli.exe') }}; \
             $g=Get-Command ferryx-cli.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1; \
             if ($g) {{ $cands += $g.Source }}; \
             if ($env:LOCALAPPDATA) {{ $cands += (Join-Path $env:LOCALAPPDATA 'Ferryx\\bin\\ferryx-cli.exe'); \
             $cands += (Join-Path $env:LOCALAPPDATA 'Ferryx\\ferryx-cli.exe') }}; \
             if ($env:USERPROFILE) {{ $cands += (Join-Path $env:USERPROFILE '.local\\bin\\ferryx-cli.exe') }}; \
             $c=$null; foreach ($p in $cands) {{ if (Test-Path -LiteralPath $p -PathType Leaf) {{ $c=$p; break }} }}; \
             if (-not $c) {{ {on_missing} }};"
        ),
    }
}

fn malformed(message: &str) -> IpcError {
    runtime::error(IpcErrorCode::ParseError, "daemon_probe", message)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityLine {
    machine_id: String,
    /// Absent from `ferryx-cli` builds older than the daemon probe.
    attach_public_key: Option<String>,
    gateway_port: Option<u16>,
}

fn parse_probe(bytes: &[u8], marker: &str) -> Result<DaemonProbe, IpcError> {
    let fields = runtime::parse_fields(bytes, marker, 3)?;
    let (state, version_line, identity) = (fields[0], fields[1].trim(), fields[2].trim());
    match state {
        "none" => return Ok(DaemonProbe::NotInstalled),
        "found" => {}
        _ => return Err(malformed("Unknown daemon probe state")),
    }
    let version = version_line
        .strip_prefix("ferryx-cli ")
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .map(str::to_owned);
    if identity.is_empty() {
        return Ok(DaemonProbe::Incompatible { version });
    }
    let line: IdentityLine = serde_json::from_str(identity)
        .map_err(|_| malformed("ferryx-cli printed an unreadable identity"))?;
    if line.machine_id.is_empty()
        || line.machine_id.len() > MAX_MACHINE_ID_LEN
        || line
            .machine_id
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(malformed("ferryx-cli printed an invalid machine id"));
    }
    let (Some(attach_public_key), Some(gateway_port)) = (line.attach_public_key, line.gateway_port)
    else {
        return Ok(DaemonProbe::Incompatible { version });
    };
    if !STANDARD
        .decode(&attach_public_key)
        .is_ok_and(|key| key.len() == 32)
    {
        return Err(malformed("ferryx-cli printed an invalid attach key"));
    }
    if gateway_port == 0 {
        return Err(malformed("ferryx-cli printed no gateway port"));
    }
    let version =
        version.ok_or_else(|| malformed("ferryx-cli printed an identity but no version"))?;
    Ok(DaemonProbe::Daemon {
        machine_id: line.machine_id,
        attach_public_key,
        gateway_port,
        version,
    })
}

#[cfg(test)]
#[path = "daemon_probe_tests.rs"]
mod tests;
