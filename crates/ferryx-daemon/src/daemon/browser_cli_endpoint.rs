//! Daemon-side browser CLI endpoint lock & peer-verification helpers.
//!
//! Kept in `ferryx-daemon` (100% `tauri`-free) so `ferryx-browser-desktop` never depends on
//! `ferryx-daemon`; `src-tauri/src/browser/desktop_hooks.rs` wires these helpers into
//! `ferryx_browser_desktop::hooks::DesktopHooks`.

use std::any::Any;
use std::path::Path;

use ferryx_browser::browser::BrowserError;
use ferryx_browser_host::browser_cli::endpoint_lock_path;
#[cfg(any(unix, windows))]
use ferryx_foundation::ipc_error::IpcError;

use crate::daemon::instance_lock::DaemonLockFile;
use crate::daemon::runtime_fs::open_secure_lock_file;

/// Claims the browser CLI endpoint for this process. Only the holder of this lock may unlink,
/// bind or rewrite the endpoint and its token, and it keeps the lock for the listener's lifetime,
/// so a concurrent start can never delete a live peer's socket or replace its token. The lock is
/// released by the OS when the holder exits, which lets the next start replace a stale endpoint.
/// `Ok(None)` means a live peer holds it.
pub fn claim_browser_cli_endpoint(
    endpoint_path: &Path,
) -> Result<Option<Box<dyn Any + Send>>, BrowserError> {
    let lock_path = endpoint_lock_path(endpoint_path);
    let file = open_secure_lock_file(&lock_path).map_err(|error| {
        BrowserError::Internal(format!("Failed to open browser CLI endpoint lock: {error}"))
    })?;
    Ok(DaemonLockFile::try_lock(file)
        .ok()
        .map(|lock| Box::new(lock) as Box<dyn Any + Send>))
}

/// Whether the accepted Unix connection's kernel-attested peer is the daemon that owns this
/// machine's runtime: the same uid, and the pid and start time `owner.json` records. The daemon
/// is the only process that can be that pid, and `SO_PEERCRED`/`LOCAL_PEERPID` cannot be spoofed
/// by a client. Anything that cannot be checked refuses.
#[cfg(unix)]
pub async fn daemon_peer_verified_unix(stream: &tokio::net::UnixStream) -> bool {
    use crate::daemon::owner_admission::{
        process_start_time, read_record, AdmissionPaths, OwnerRecord,
    };

    let (uid, pid) = {
        let Ok(cred) = stream.peer_cred() else {
            return false;
        };
        let Some(raw_pid) = cred.pid() else {
            return false;
        };
        let Ok(pid) = u32::try_from(raw_pid) else {
            return false;
        };
        (cred.uid(), pid)
    };
    // SAFETY: `getuid` takes no arguments, dereferences no pointers, and has no side effects.
    let own_uid = unsafe { libc::getuid() };
    if own_uid != uid {
        return false;
    }
    // The record read and the start-time probe are filesystem work: keep them off this thread.
    let recorded = ferryx_foundation::blocking::run_blocking(move || {
        let paths = AdmissionPaths::for_runtime();
        Ok::<_, IpcError>(
            read_record::<OwnerRecord>(&paths.owner)
                .ok()
                .flatten()
                .map(|record| (record.pid, record.start_time, process_start_time(pid))),
        )
    })
    .await
    .ok()
    .flatten();
    matches!(recorded, Some((recorded_pid, start, Some(live))) if recorded_pid == pid && live == start)
}

/// Whether the accepted Windows loopback TCP connection's kernel-attributed peer is the daemon
/// that owns this machine's runtime: same user SID and the pid and start time `owner.json`
/// records. Anything that cannot be checked refuses.
#[cfg(windows)]
pub async fn daemon_peer_verified_windows(stream: &tokio::net::TcpStream) -> bool {
    use crate::daemon::owner_admission::{read_record, AdmissionPaths, OwnerRecord};
    use ferryx_vault::browser_fill_proxy::peer;

    let (Ok(local), Ok(remote)) = (stream.local_addr(), stream.peer_addr()) else {
        return false;
    };
    ferryx_foundation::blocking::run_blocking(move || {
        let verified = (|| {
            let pid = peer::tcp_peer_pid(remote.port(), local.port())?;
            let record = read_record::<OwnerRecord>(&AdmissionPaths::for_runtime().owner)
                .ok()
                .flatten()?;
            Some(
                record.pid == pid
                    && peer::same_user(pid)
                    && peer::process_start(pid) == Some(record.start_time),
            )
        })()
        .unwrap_or(false);
        Ok::<_, IpcError>(verified)
    })
    .await
    .unwrap_or(false)
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn claim_browser_cli_endpoint_is_exclusive_until_guard_drops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let endpoint = dir.path().join("browser.sock");

        let first = claim_browser_cli_endpoint(&endpoint)
            .expect("first claim succeeds")
            .expect("first claim acquires lock");
        let second = claim_browser_cli_endpoint(&endpoint).expect("second claim checks cleanly");
        assert!(second.is_none(), "live guard must block a concurrent claim");

        drop(first);

        let reclaimed = claim_browser_cli_endpoint(&endpoint)
            .expect("reclaim succeeds")
            .expect("reclaim acquires lock after drop");
        drop(reclaimed);
    }
}
