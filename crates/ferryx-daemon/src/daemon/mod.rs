pub mod agent_extension;
pub mod agent_hook_install;
pub use ferryx_daemon_client::daemon::agent_state;
pub use ferryx_remote_gateway::daemon::agent_observer;
pub mod browser_cli_endpoint;
pub mod browser_command;
pub use ferryx_remote_gateway::daemon::browser_registry;
#[cfg(all(test, unix))]
mod browser_registry_daemon_tests;
pub mod browser_sync;
pub mod client;
// Frozen, version-stable control channel ("control-v1"), separate from the data protocol.
pub use ferryx_daemon_protocol::control;
// Abnormal-exit supervision: the restart decision, its crash log, and the gate that keeps
// supervised restart off unless a PTY keeper an older release left running is still registered
// (`crash_supervisor::KeeperPresence`).
pub mod crash_supervisor;
pub use ferryx_remote_gateway::daemon::dag_service;
pub mod gateway_restore;
pub mod git_hook_install;
pub mod git_shim_install;
pub mod handover;
pub mod instance_lock;
pub mod pid1_init;
// Predecessor-authored handover request that authorizes one HandoverCandidate start (todo 8).
pub mod handover_request;
#[cfg(unix)]
pub mod handover_socket;
pub mod handover_transaction;
#[cfg(unix)]
pub mod handover_wire;
// Moves every PTY a running keeper still owns into this daemon over the keeper's SCM_RIGHTS handoff,
// then stops the keeper's job once it owns nothing.
#[cfg(unix)]
pub mod keeper_adopt;
pub mod keeper_client;
#[cfg(target_os = "macos")]
pub mod keeper_launchd;
#[cfg(unix)]
pub mod keeper_session;
#[cfg(target_os = "macos")]
pub mod keeper_startup;
pub mod launch_profiles;
pub mod launchd;
pub mod role_panes;
pub mod vault_gate;
pub use ferryx_foundation::logging;
pub mod mail_service;
pub use ferryx_daemon_protocol::manifest;
#[cfg(feature = "mail")]
pub use ferryx_remote_gateway::daemon::mail_watcher_host;
pub mod owner_admission;
pub mod paired_close;
pub mod paired_ssh_panes;
pub mod pane_continuity;
pub mod parent_notice;
mod plain_ssh_targets;
mod ssh_layouts;
pub use ferryx_daemon_client::daemon::protocol;
pub use ferryx_foundation::perf_counters;
pub mod proxy;
pub mod reaper;
pub mod rescue;
// Pane-liveness QA barrier producers (handover transfer/rollback, held remote RPC).
#[cfg(feature = "local-split-qa")]
pub mod qa_producers;
#[cfg(feature = "local-split-qa")]
pub mod qa_split_producers;
// QA-only compile-time salt that makes builds B and C hash to distinct generation keys (todo 12).
#[cfg(feature = "local-split-qa")]
pub mod qa_build_salt;
pub use ferryx_remote_gateway::daemon::resource_usage;
// Heavy/quiet workload windows: the daemon semaphore behind `ferryx-cli run --window`.
pub use ferryx_remote_gateway::daemon::workload_window;
pub mod rollback;
pub mod runtime_fs;
pub mod runtime_stage;
pub mod scrollback_persistence;
pub mod server;
pub use ferryx_terminal::session_lifecycle;
#[cfg(windows)]
pub mod session_end;
pub mod input_fencing;
pub mod session_service;
pub mod sidebar_snapshot;
pub mod split_journal;
pub mod supervisor;
pub mod tunnel_dispatch;
pub mod turn_checkpoint;
#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::daemon::supervisor_lease_role;
#[cfg(feature = "hub")]
pub mod supervisor_lease_client;
#[cfg(unix)]
pub mod supervisor_linux;
pub mod supervisor_windows;
pub mod update_pending;
pub use ferryx_remote_gateway::daemon::workspace_service;
pub mod supervisor_peer;
pub mod supervisor_peer_win;

pub use ferryx_remote_gateway::machine_backend::MachineServices;

/// Whether a refusal to arm a socket timeout is Darwin's `EINVAL` for a socket whose peer has already
/// both half-closed, rather than a real failure to bound the socket.
#[cfg(unix)]
pub(crate) fn refused_timeout_on_hung_up_peer(
    stream: &std::os::unix::net::UnixStream,
    error: &std::io::Error,
) -> bool {
    use std::os::fd::AsRawFd as _;

    if error.kind() != std::io::ErrorKind::InvalidInput {
        return false;
    }
    let mut descriptor = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `descriptor` is one valid pollfd and a zero millisecond timeout only inspects state.
    let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
    ready > 0 && descriptor.revents & libc::POLLHUP != 0
}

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
