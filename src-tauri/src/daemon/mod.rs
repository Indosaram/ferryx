//! Thin `src-tauri` re-export facade over [`ferryx_daemon::daemon`].
//!
//! Keeps `daemon/protocol.rs` (manifest feature-contract test) plus the thin `client.rs` and
//! `server.rs` shims holding the remaining `src-tauri`-coupled tests.

pub use ferryx_daemon::daemon::{
    agent_extension, agent_hook_install, agent_observer, agent_state, browser_command,
    browser_registry, browser_sync, control, crash_supervisor, dag_service, git_hook_install,
    git_shim_install, handover, handover_transaction, launchd, logging, mail_service, manifest,
    owner_admission, parent_notice, perf_counters, pid1_init, proxy, reaper, rescue,
    resource_usage, rollback, runtime_stage, session_lifecycle, session_service, sidebar_snapshot,
    split_journal, supervisor, supervisor_peer, supervisor_peer_win, supervisor_windows,
    tunnel_dispatch, turn_checkpoint, update_pending, workload_window, workspace_service,
    MachineServices,
};
#[cfg(unix)]
pub use ferryx_daemon::daemon::{
    handover_socket, handover_wire, keeper_adopt, keeper_client, keeper_session, supervisor_linux,
};
#[cfg(target_os = "macos")]
pub use ferryx_daemon::daemon::{keeper_launchd, keeper_startup};
#[cfg(feature = "local-split-qa")]
pub use ferryx_daemon::daemon::{qa_build_salt, qa_producers};
#[cfg(feature = "hub")]
pub use ferryx_daemon::daemon::{supervisor_lease_client, supervisor_lease_role};

#[cfg(test)]
mod browser_sync_tests;
pub mod client;
pub mod protocol;
pub mod server;

pub use client::*;
pub use handover::*;
#[cfg(unix)]
pub use handover_socket::*;
pub use handover_transaction::*;
#[cfg(unix)]
pub use handover_wire::*;
pub use launchd::*;
pub use manifest::*;
pub use protocol::*;
pub use proxy::*;
pub use server::*;
pub use session_lifecycle::*;
