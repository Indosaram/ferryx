//! Daemon-owned SSH host and tunnel store paths and strict loading.

use super::*;

pub(crate) fn daemon_ssh_store_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRYX_DATA_DIR") {
        return PathBuf::from(dir).join("ssh_hosts.json");
    }
    let base = dirs_next()
        .unwrap_or_else(get_runtime_dir)
        .join("com.ferryx.app");
    if is_dev_runtime() {
        base.join("dev/ssh_hosts.json")
    } else {
        base.join("ssh_hosts.json")
    }
}

/// Tunnels are defined in their own file. `daemon_ssh_store_path` is the host
/// store, which the daemon never writes and must never carry tunnel rows.
pub(super) fn daemon_ssh_tunnels_store_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRYX_DATA_DIR") {
        return PathBuf::from(dir).join("ssh_tunnels.json");
    }
    let base = dirs_next()
        .unwrap_or_else(get_runtime_dir)
        .join("com.ferryx.app");
    if is_dev_runtime() {
        base.join("dev/ssh_tunnels.json")
    } else {
        base.join("ssh_tunnels.json")
    }
}

/// How much of the authoritative host file this read could decode. The tunnel
/// prune and the identity gate are gated on this rather than on a permissive
/// decode: `deserialize_resilient_hosts` is a GUI-side tolerance and must never
/// decide that a missing or truncated file means "this host has no definitions".
pub enum StrictHosts {
    /// No host file at all. Never an authoritative empty list.
    Absent,
    /// The file parsed, some rows did not. Usable, not authoritative.
    Degraded(Vec<crate::ssh::SshHost>),
    /// The whole file is unreadable as a host store.
    WholeFileInvalid,
    Ok(Vec<crate::ssh::SshHost>),
}

/// Strict twin of the host-store reader: reports what it could not read instead
/// of silently dropping it, so the tunnel side can refuse to act authoritatively.
pub fn load_hosts_strict(path: &Path) -> StrictHosts {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return StrictHosts::Absent,
        Err(error) => {
            tracing::warn!(path = %path.display(), "Cannot read the SSH host store: {error}");
            return StrictHosts::WholeFileInvalid;
        }
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(path = %path.display(), "The SSH host store is not JSON: {error}");
            return StrictHosts::WholeFileInvalid;
        }
    };
    let Some(root) = value.as_object() else {
        return StrictHosts::WholeFileInvalid;
    };
    let rows = match root.get("hosts") {
        None => Vec::new(),
        Some(serde_json::Value::Array(rows)) => rows.clone(),
        Some(_) => return StrictHosts::WholeFileInvalid,
    };
    let mut hosts = Vec::with_capacity(rows.len());
    let mut invalid = 0usize;
    for row in rows {
        match serde_json::from_value::<crate::ssh::SshHost>(row) {
            Ok(host) => hosts.push(host),
            Err(_) => invalid += 1,
        }
    }
    if invalid > 0 {
        tracing::warn!(invalid, path = %path.display(), "Some SSH host rows are unreadable");
        StrictHosts::Degraded(hosts)
    } else {
        StrictHosts::Ok(hosts)
    }
}
