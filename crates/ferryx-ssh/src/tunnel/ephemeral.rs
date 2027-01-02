//! Cross-platform ephemeral session-bound SSH localhost port forwards.
//!
//! Ephemeral forwards are never persisted to `ssh_tunnels.json`, bind strictly on
//! `127.0.0.1:<ephemeral_port>`, target only canonical remote loopback addresses
//! (`127.0.0.1`, `localhost`, or `[::1]`), deduplicate per `(host_id, remote_port)`,
//! and auto-reap when their owning session(s) exit or the host disconnects.
//!
//! - On Unix (macOS & Linux): delegates directly to [`super::registry::TunnelRegistry`].
//! - On Windows: runs a portable OpenSSH `ssh.exe -N -T -L 127.0.0.1:<local>:<remote>:<port>`
//!   fallback with loopback port allocation, readiness probing, deduplication, and
//!   session/host reaping.

use super::{TunnelFailureCode, TunnelRuntimeId, TunnelState};
use crate::SshHost;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::{Deserialize, Serialize};

/// Snapshot of an ephemeral session-bound SSH loopback port forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EphemeralTunnelView {
    pub runtime_id: TunnelRuntimeId,
    pub host_id: String,
    pub remote_host: String,
    pub remote_port: u16,
    pub local_port: u16,
    pub state: TunnelState,
    pub ephemeral: bool,
    pub owner_session_ids: Vec<String>,
    pub since: Option<u64>,
    pub failure: Option<TunnelFailureCode>,
    pub failure_piece: Option<String>,
    pub reused: bool,
}

/// Validates that an ephemeral SSH localhost forward targets ONLY a canonical loopback address
/// and a non-zero TCP port, normalizing `"localhost"` -> `"127.0.0.1"` and `"[::1]"` -> `"::1"`.
pub fn validate_ephemeral_loopback_target(
    remote_host: &str,
    remote_port: u16,
) -> Result<&'static str, IpcError> {
    if remote_port == 0 {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "Remote loopback port must be between 1 and 65535",
        )
        .with_details(serde_json::json!({ "field": "remotePort" })));
    }
    let trimmed = remote_host.trim();
    if trimmed == "127.0.0.1" || trimmed.eq_ignore_ascii_case("localhost") {
        return Ok("127.0.0.1");
    }
    if trimmed == "::1" || trimmed == "[::1]" {
        return Ok("::1");
    }
    Err(IpcError::new(
        IpcErrorCode::InvalidArgument,
        "Ephemeral localhost forward only accepts localhost, 127.0.0.1, or [::1]",
    )
    .with_details(serde_json::json!({
        "field": "remoteHost",
        "reason": "target_not_loopback",
    })))
}

#[cfg(unix)]
mod platform {
    use super::*;
    use crate::tunnel::argv::ConfigSource;
    use crate::tunnel::registry::{ProbeSocketFactory, ProcessSpawner, TunnelRegistry};
    use crate::tunnel_store::SystemClock;
    use std::sync::Arc;

    pub struct EphemeralSshForwardManager {
        registry: TunnelRegistry,
    }

    impl Default for EphemeralSshForwardManager {
        fn default() -> Self {
            Self::new()
        }
    }

    impl EphemeralSshForwardManager {
        pub fn new() -> Self {
            Self {
                registry: TunnelRegistry::new(
                    Arc::new(ProcessSpawner),
                    ConfigSource::Real,
                    Arc::new(ProbeSocketFactory::default()),
                    Arc::new(SystemClock),
                ),
            }
        }

        pub fn from_registry(registry: TunnelRegistry) -> Self {
            Self { registry }
        }

        pub async fn open(
            &self,
            host: &SshHost,
            remote_host: &str,
            remote_port: u16,
            owner_session_id: impl Into<String>,
        ) -> Result<EphemeralTunnelView, IpcError> {
            self.registry
                .start_ephemeral(host, remote_host, remote_port, owner_session_id)
                .await
        }

        pub fn list(
            &self,
            host_id: Option<&str>,
            session_id: Option<&str>,
        ) -> Vec<EphemeralTunnelView> {
            self.registry.list_ephemeral(host_id, session_id)
        }

        pub async fn stop(&self, runtime_id: &TunnelRuntimeId) -> Result<bool, IpcError> {
            if self.registry.subscribe_state(runtime_id).is_none() {
                return Ok(false);
            }
            self.registry.stop(runtime_id).await?;
            Ok(true)
        }

        pub async fn reap_session(
            &self,
            session_id: &str,
        ) -> Result<Vec<TunnelRuntimeId>, IpcError> {
            self.registry.reap_session(session_id).await
        }

        pub async fn reap_host(&self, host_id: &str) -> Result<Vec<TunnelRuntimeId>, IpcError> {
            self.registry.reap_host(host_id).await
        }

        pub async fn shutdown(&self) -> Result<(), IpcError> {
            self.registry.shutdown().await
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use crate::password;
    use crate::tunnel::argv::{self, ConfigSource};
    use crate::tunnel::{classify_ssh_stderr, TunnelSpec, TunnelSpecId};
    use std::collections::{HashMap, HashSet};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::process::Stdio;
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;
    use tokio::process::{Child, Command};
    use tokio::time::{timeout, Instant};

    const START_DEADLINE: Duration = Duration::from_secs(10);
    const POLL_STEP: Duration = Duration::from_millis(50);

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64
    }

    fn allocate_loopback_port() -> Result<u16, IpcError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to allocate local loopback port: {e}"),
            )
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Failed to read allocated local loopback port: {e}"),
                )
            })?
            .port();
        drop(listener);
        Ok(port)
    }

    struct WindowsEphemeralEntry {
        runtime_id: TunnelRuntimeId,
        host_id: String,
        remote_host: String,
        remote_port: u16,
        local_port: u16,
        state: TunnelState,
        since: u64,
        owner_sessions: HashSet<String>,
        child: Child,
    }

    impl WindowsEphemeralEntry {
        fn view(&self, reused: bool) -> EphemeralTunnelView {
            let mut owners: Vec<String> = self.owner_sessions.iter().cloned().collect();
            owners.sort();
            EphemeralTunnelView {
                runtime_id: self.runtime_id.clone(),
                host_id: self.host_id.clone(),
                remote_host: self.remote_host.clone(),
                remote_port: self.remote_port,
                local_port: self.local_port,
                state: self.state,
                ephemeral: true,
                owner_session_ids: owners,
                since: Some(self.since),
                failure: None,
                failure_piece: None,
                reused,
            }
        }
    }

    pub struct EphemeralSshForwardManager {
        entries: Mutex<HashMap<TunnelRuntimeId, WindowsEphemeralEntry>>,
    }

    impl Default for EphemeralSshForwardManager {
        fn default() -> Self {
            Self::new()
        }
    }

    impl EphemeralSshForwardManager {
        pub fn new() -> Self {
            Self {
                entries: Mutex::new(HashMap::new()),
            }
        }

        fn prune_dead(entries: &mut HashMap<TunnelRuntimeId, WindowsEphemeralEntry>) {
            entries.retain(|_, entry| matches!(entry.child.try_wait(), Ok(None)));
        }

        pub async fn open(
            &self,
            host: &SshHost,
            remote_host: &str,
            remote_port: u16,
            owner_session_id: impl Into<String>,
        ) -> Result<EphemeralTunnelView, IpcError> {
            let canonical_remote = validate_ephemeral_loopback_target(remote_host, remote_port)?;
            let owner_session_id = owner_session_id.into();
            if owner_session_id.trim().is_empty() {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    "sessionId must be non-empty",
                ));
            }

            {
                let mut entries = self.entries.lock().unwrap();
                Self::prune_dead(&mut entries);
                if let Some(existing) = entries
                    .values_mut()
                    .find(|e| e.host_id == host.id && e.remote_port == remote_port)
                {
                    existing.owner_sessions.insert(owner_session_id);
                    return Ok(existing.view(true));
                }
            }

            password::require(host)?;
            let local_port = allocate_loopback_port()?;
            let spec = TunnelSpec {
                id: TunnelSpecId(uuid::Uuid::new_v4().to_string()),
                label: format!("localhost:{remote_port}"),
                local_port: None,
                remote_host: canonical_remote.to_owned(),
                remote_port,
                enabled: true,
            };

            let runtime_dir = ferryx_foundation::runtime_paths::get_runtime_dir();
            let empty_config = runtime_dir.join("ssh-tunnel-empty.conf");
            let host_clone = host.clone();
            let spec_clone = spec.clone();
            let empty_cfg_clone = empty_config.clone();
            let args = tokio::task::spawn_blocking(move || {
                ferryx_foundation::runtime_paths::ensure_runtime_directory(&runtime_dir)
                    .map_err(|e| IpcError::new(IpcErrorCode::IoError, e.to_string()))?;
                if !empty_cfg_clone.exists() {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&empty_cfg_clone)
                        .ok();
                }
                argv::tunnel_argv(
                    &host_clone,
                    &spec_clone,
                    local_port,
                    &empty_cfg_clone,
                    &ConfigSource::Real,
                )
            })
            .await
            .map_err(|_| IpcError::internal("SSH ephemeral tunnel argv task failed"))??;

            let mut command = Command::new(&args[0]);
            command
                .args(&args[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            for (k, v) in password::environment(&args)? {
                command.env(k, v);
            }
            let mut child = command.spawn().map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Failed to start ssh forward process: {e}"),
                )
            })?;
            let mut stderr = child.stderr.take();

            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, local_port));
            let deadline = Instant::now() + START_DEADLINE;
            let mut ready = false;
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                if timeout(Duration::from_millis(200), TcpStream::connect(addr))
                    .await
                    .is_ok_and(|res| res.is_ok())
                {
                    ready = true;
                    break;
                }
                tokio::time::sleep(POLL_STEP).await;
            }

            if !ready {
                let _ = child.kill().await;
                let mut err_buf = String::new();
                if let Some(mut pipe) = stderr.take() {
                    let _ = timeout(
                        Duration::from_millis(250),
                        pipe.read_to_string(&mut err_buf),
                    )
                    .await;
                }
                let code = classify_ssh_stderr(&err_buf, false)
                    .unwrap_or(TunnelFailureCode::HostUnreachable);
                return Err(IpcError::new(
                    IpcErrorCode::HostUnavailable,
                    format!("SSH localhost forward failed ({code:?})"),
                )
                .with_details(serde_json::json!({ "failureCode": code })));
            }

            let runtime_id = TunnelRuntimeId(uuid::Uuid::new_v4().to_string());
            let mut owners = HashSet::new();
            owners.insert(owner_session_id.clone());

            let mut entries = self.entries.lock().unwrap();
            Self::prune_dead(&mut entries);
            if let Some(existing) = entries
                .values_mut()
                .find(|e| e.host_id == host.id && e.remote_port == remote_port)
            {
                let _ = child.start_kill();
                existing.owner_sessions.insert(owner_session_id);
                return Ok(existing.view(true));
            }
            let entry = WindowsEphemeralEntry {
                runtime_id: runtime_id.clone(),
                host_id: host.id.clone(),
                remote_host: canonical_remote.to_owned(),
                remote_port,
                local_port,
                state: TunnelState::Listening,
                since: now_ms(),
                owner_sessions: owners,
                child,
            };
            let view = entry.view(false);
            entries.insert(runtime_id, entry);
            Ok(view)
        }

        pub fn list(
            &self,
            host_id: Option<&str>,
            session_id: Option<&str>,
        ) -> Vec<EphemeralTunnelView> {
            let mut entries = self.entries.lock().unwrap();
            Self::prune_dead(&mut entries);
            let mut views: Vec<EphemeralTunnelView> = entries
                .values()
                .filter(|e| host_id.is_none_or(|h| e.host_id == h))
                .filter(|e| session_id.is_none_or(|s| e.owner_sessions.contains(s)))
                .map(|e| e.view(false))
                .collect();
            views.sort_by(|a, b| {
                (&a.host_id, a.remote_port, &a.runtime_id.0).cmp(&(
                    &b.host_id,
                    b.remote_port,
                    &b.runtime_id.0,
                ))
            });
            views
        }

        pub async fn stop(&self, runtime_id: &TunnelRuntimeId) -> Result<bool, IpcError> {
            let removed = self.entries.lock().unwrap().remove(runtime_id);
            match removed {
                Some(mut entry) => {
                    let _ = entry.child.kill().await;
                    Ok(true)
                }
                None => Ok(false),
            }
        }

        pub async fn reap_session(
            &self,
            session_id: &str,
        ) -> Result<Vec<TunnelRuntimeId>, IpcError> {
            let doomed: Vec<WindowsEphemeralEntry> = {
                let mut entries = self.entries.lock().unwrap();
                let mut ids = Vec::new();
                for (id, entry) in entries.iter_mut() {
                    if entry.owner_sessions.remove(session_id) && entry.owner_sessions.is_empty() {
                        ids.push(id.clone());
                    }
                }
                ids.into_iter()
                    .filter_map(|id| entries.remove(&id))
                    .collect()
            };
            let mut reaped = Vec::with_capacity(doomed.len());
            for mut entry in doomed {
                let _ = entry.child.kill().await;
                reaped.push(entry.runtime_id);
            }
            reaped.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(reaped)
        }

        pub async fn reap_host(&self, host_id: &str) -> Result<Vec<TunnelRuntimeId>, IpcError> {
            let doomed: Vec<WindowsEphemeralEntry> = {
                let mut entries = self.entries.lock().unwrap();
                let ids: Vec<TunnelRuntimeId> = entries
                    .iter()
                    .filter(|(_, e)| e.host_id == host_id)
                    .map(|(id, _)| id.clone())
                    .collect();
                ids.into_iter()
                    .filter_map(|id| entries.remove(&id))
                    .collect()
            };
            let mut reaped = Vec::with_capacity(doomed.len());
            for mut entry in doomed {
                let _ = entry.child.kill().await;
                reaped.push(entry.runtime_id);
            }
            reaped.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(reaped)
        }

        pub async fn shutdown(&self) -> Result<(), IpcError> {
            let entries: Vec<WindowsEphemeralEntry> = {
                let mut guard = self.entries.lock().unwrap();
                guard.drain().map(|(_, e)| e).collect()
            };
            for mut entry in entries {
                let _ = entry.child.kill().await;
            }
            Ok(())
        }
    }

    impl Drop for EphemeralSshForwardManager {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.entries.lock() {
                for (_, mut entry) in guard.drain() {
                    let _ = entry.child.start_kill();
                }
            }
        }
    }
}

pub use platform::EphemeralSshForwardManager;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_normalizes_ephemeral_loopback_targets() {
        assert_eq!(
            validate_ephemeral_loopback_target("localhost", 3000).unwrap(),
            "127.0.0.1"
        );
        assert_eq!(
            validate_ephemeral_loopback_target("LOCALHOST", 8080).unwrap(),
            "127.0.0.1"
        );
        assert_eq!(
            validate_ephemeral_loopback_target("127.0.0.1", 5173).unwrap(),
            "127.0.0.1"
        );
        assert_eq!(
            validate_ephemeral_loopback_target("::1", 8443).unwrap(),
            "::1"
        );
        assert_eq!(
            validate_ephemeral_loopback_target("[::1]", 8443).unwrap(),
            "::1"
        );

        assert!(validate_ephemeral_loopback_target("127.0.0.1", 0).is_err());
        for bad in [
            "",
            "localhost.evil.com",
            "127.0.0.1@evil.com",
            "127.0.0.2",
            "0.0.0.0",
            "169.254.169.254",
            "::ffff:127.0.0.1",
            "example.com",
        ] {
            assert!(
                validate_ephemeral_loopback_target(bad, 3000).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }
}
