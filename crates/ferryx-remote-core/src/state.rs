//! Persisted remote gateway configuration and state directory resolution.

use crate::auth::write_private_json;
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(not(any(test, feature = "test-support")))]
pub const REMOTE_GATEWAY_PORT: u16 = 43821;
#[cfg(any(test, feature = "test-support"))]
pub const REMOTE_GATEWAY_PORT: u16 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteNetworkMode {
    Off,
    LocalNetwork,
    Tailscale,
    Relay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum RemoteRestartPolicy {
    SessionOnly,
    #[default]
    RestoreListener,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGatewayConfig {
    pub mode: RemoteNetworkMode,
    pub port: u16,
    pub allow_control: bool,
    #[serde(default)]
    pub relay_url: Option<String>,
}

impl Default for RemoteGatewayConfig {
    fn default() -> Self {
        Self {
            mode: RemoteNetworkMode::Off,
            port: REMOTE_GATEWAY_PORT,
            allow_control: true,
            relay_url: None,
        }
    }
}

impl RemoteGatewayConfig {
    pub fn restart_policy(&self) -> RemoteRestartPolicy {
        RemoteRestartPolicy::RestoreListener
    }

    pub fn persisted_snapshot(&self) -> PersistedRemoteGatewayConfig {
        PersistedRemoteGatewayConfig {
            mode: self.mode,
            port: self.port,
            allow_control: self.allow_control,
            restart_policy: self.restart_policy(),
            relay_url: self.relay_url.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedRemoteGatewayConfig {
    pub mode: RemoteNetworkMode,
    pub port: u16,
    pub allow_control: bool,
    #[serde(default)]
    pub restart_policy: RemoteRestartPolicy,
    #[serde(default)]
    pub relay_url: Option<String>,
}

/// Per-user directory sources consulted in order, as `(environment variable, subdirectory)`.
///
/// Windows does not define `HOME`; per-user application state belongs under `LOCALAPPDATA`,
/// whose default ACL excludes other standard users.
#[cfg(windows)]
const DATA_DIR_SOURCES: &[(&str, &str)] = &[("LOCALAPPDATA", "Ferryx"), ("USERPROFILE", ".ferryx")];
#[cfg(not(windows))]
const DATA_DIR_SOURCES: &[(&str, &str)] = &[("HOME", ".ferryx")];

/// Resolves the remote data directory from an arbitrary environment lookup.
///
/// Returns `None` when no per-user location can be determined. Callers then run without
/// persistence: this file holds plaintext device tokens, so falling back to a shared
/// scratch directory such as [`std::env::temp_dir`] would place credentials somewhere
/// other accounts may read and automated cleaners routinely purge.
pub fn resolve_remote_data_dir<F>(lookup: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(path) = lookup("FERRYX_DATA_DIR") {
        return Some(PathBuf::from(path).join("remote"));
    }
    DATA_DIR_SOURCES
        .iter()
        .find_map(|(variable, subdirectory)| {
            lookup(variable).map(|base| PathBuf::from(base).join(subdirectory).join("remote"))
        })
}

pub fn remote_data_dir() -> Option<PathBuf> {
    resolve_remote_data_dir(|variable| std::env::var_os(variable))
}

/// The gateway config a persistent daemon restores at boot (`remote-config.json`).
pub fn remote_config_path() -> Option<PathBuf> {
    remote_data_dir().map(|dir| dir.join("remote-config.json"))
}

/// The saved gateway config at `path`, read the way a daemon reads it at boot. `None` when the
/// file is missing or unreadable, in which case the daemon starts from the default (Off).
pub fn load_persisted_config(path: &Path) -> Option<RemoteGatewayConfig> {
    let bytes = std::fs::read(path).ok()?;
    let persisted = serde_json::from_slice::<PersistedRemoteGatewayConfig>(&bytes).ok()?;
    Some(RemoteGatewayConfig {
        mode: persisted.mode,
        // Port is fixed; ignore persisted value so stale custom ports heal on load.
        port: REMOTE_GATEWAY_PORT,
        allow_control: persisted.allow_control,
        relay_url: persisted.relay_url,
    })
}

/// Saves Relay through `relay_url` at `path` when the saved mode is Off (or nothing is saved),
/// so the next daemon boot connects to the relay. A mode the user chose is left untouched, and so
/// is a file that exists but does not parse (corrupt, or a mode from a newer build).
/// Returns whether the config was written.
pub fn persist_relay_if_off(path: &Path, relay_url: &str) -> std::io::Result<bool> {
    let saved = match load_persisted_config(path) {
        Some(saved) => saved,
        None if path.exists() => return Ok(false),
        None => RemoteGatewayConfig::default(),
    };
    if saved.mode != RemoteNetworkMode::Off {
        return Ok(false);
    }
    let config = RemoteGatewayConfig {
        mode: RemoteNetworkMode::Relay,
        relay_url: Some(relay_url.to_string()),
        ..saved
    };
    write_private_json(path, &config.persisted_snapshot())?;
    Ok(true)
}
