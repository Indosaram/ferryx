pub use ferryx_paired_host_runtime::daemon_route;
pub use ferryx_scope::ssh as helper_runtime;
pub use ferryx_ssh::bridge;
pub use ferryx_ssh::browse;
pub use ferryx_ssh::config;
pub use ferryx_ssh::daemon_probe;
pub use ferryx_ssh::direct;
pub use ferryx_ssh::exec;
/// Persisted helper descriptors and the helper drain. Remove in the release after
/// `remove-ssh-remote-helper`.
pub use ferryx_ssh::helper_setup;
pub use ferryx_ssh::manual;
pub use ferryx_ssh::master;
pub use ferryx_ssh::mux_client;
pub use ferryx_ssh::operations;
pub use ferryx_ssh::password;
pub use ferryx_ssh::projects;
pub use ferryx_ssh::remote_hooks;
pub use ferryx_ssh::resources;
pub use ferryx_ssh::runtime;
#[cfg(unix)]
pub use ferryx_ssh::socket_forward;
pub use ferryx_ssh::state_bridge;
#[cfg(unix)]
pub use ferryx_ssh::transport_unix;
#[cfg(windows)]
pub use ferryx_ssh::transport_windows;
pub use ferryx_ssh::tunnel;
pub mod tunnel_store {
    pub use ferryx_ssh::tunnel_store::*;

    #[cfg(feature = "desktop")]
    pub fn get_tunnel_store_path<R: tauri::Runtime>(
        app: &tauri::AppHandle<R>,
    ) -> Result<std::path::PathBuf, ferryx_foundation::ipc_error::IpcError> {
        use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
        use tauri::Manager;
        if let Some(dir) = std::env::var_os("FERRYX_DATA_DIR") {
            return Ok(std::path::PathBuf::from(dir).join("ssh_tunnels.json"));
        }
        let directory = app.path().app_data_dir().map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to resolve app data dir: {e}"),
            )
        })?;
        Ok(store_path(
            &directory,
            crate::daemon::server::is_dev_runtime(),
        ))
    }
}
pub use ferryx_ssh::worktree;

pub use ferryx_ssh::{SshAuthMethod, SshHost, SshHostSource};

#[cfg(test)]
mod daemon_route_tests;
#[cfg(all(test, feature = "desktop"))]
mod password_cli_tests;
#[cfg(all(test, feature = "desktop"))]
mod projects_tests;
#[cfg(test)]
#[path = "tunnel_refusals_tests.rs"]
mod tunnel_refusals;
