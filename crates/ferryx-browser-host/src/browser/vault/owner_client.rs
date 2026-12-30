//! The production [`OwnerTransport`]: the running daemon's broker over `VaultOwnerV1`.

use std::path::PathBuf;
use std::sync::OnceLock;

use serde_json::Value;

pub use ferryx_browser::browser::vault::owner_client::*;
use ferryx_browser::browser::vault::store::VaultError;

use ferryx_vault::cli::transport::{call_owner, OwnerCallError};

/// Shared Tokio runtime for non-runtime threads calling the vault broker, so each IPC call does
/// not construct and tear down a reactor and timer wheel.
fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, std::io::Error> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(RUNTIME.get_or_init(|| rt))
}

/// The running Ferryx daemon's broker, reached over `VaultOwnerV1`. Never starts a daemon.
pub struct DaemonOwner {
    socket: PathBuf,
}

impl DaemonOwner {
    #[must_use]
    pub fn new() -> Self {
        Self {
            socket: ferryx_daemon_client::daemon::client::DaemonClient::<
                ferryx_daemon_client::daemon::client::ConnectOnlyLifecycle,
            >::resolve_default_socket_path(),
        }
    }
}

impl Default for DaemonOwner {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnerTransport for DaemonOwner {
    fn call(&self, method: &str, params: Value) -> Result<Value, VaultError> {
        let request = call_owner(&self.socket, method, params);
        let reply = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle.block_on(request),
            Err(_) => shared_runtime()?.block_on(request),
        };
        reply.map_err(owner_error)
    }
}

fn owner_error(error: OwnerCallError) -> VaultError {
    match error {
        OwnerCallError::Daemon { code, message } => wire_error(&code, message),
        OwnerCallError::Unreachable(message) => {
            VaultError::Unavailable(format!("the Ferryx daemon is not reachable: {message}"))
        }
        OwnerCallError::Unexpected(reply) => {
            VaultError::Unavailable(format!("unexpected Ferryx daemon reply: {reply}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shared_runtime;

    #[test]
    fn shared_runtime_reuses_one_instance_across_calls() {
        let first = shared_runtime().expect("build shared runtime") as *const _;
        let second = shared_runtime().expect("reuse shared runtime") as *const _;
        assert_eq!(
            first, second,
            "non-runtime calls must reuse one cached runtime"
        );
    }
}
