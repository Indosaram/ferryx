pub mod agent_extension;
pub mod agent_hook_install;
pub use ferryx_remote_gateway::daemon::agent_observer;
pub(crate) use ferryx_daemon_client::daemon::agent_state;
pub mod browser_command;
pub mod client;
// Frozen, version-stable control channel ("control-v1"), separate from the data protocol.
pub use ferryx_daemon_protocol::control;
// Abnormal-exit supervision: the restart decision, its crash log, and the gate that keeps
// supervised restart off unless a PTY keeper an older release left running is still registered
// (`crash_supervisor::KeeperPresence`).
pub mod crash_supervisor;
pub use ferryx_remote_gateway::daemon::dag_service;
pub(crate) mod gateway_restore;
pub mod git_hook_install;
pub mod git_shim_install;
pub mod handover;
pub(crate) mod instance_lock;
pub mod pid1_init;
// Predecessor-authored handover request that authorizes one HandoverCandidate start (todo 8).
pub(crate) mod handover_request;
#[cfg(unix)]
pub mod handover_socket;
pub mod handover_transaction;
#[cfg(unix)]
pub mod handover_wire;
// Moves every PTY a running keeper still owns into this daemon over the keeper's SCM_RIGHTS handoff,
// then stops the keeper's job once it owns nothing. The keeper is no longer installed; this is how
// its sessions survive it. Remove keeper_adopt, keeper_client, keeper_launchd, keeper_session,
// keeper_startup and the keeper-only parts of crates/ferryx-ptykeeper in the release after
// `remove-ssh-remote-helper`. Its `rawlog` module stays: `terminal::output_hub` uses it as the
// ring record format, so move it into `src-tauri` before deleting the crate.
#[cfg(unix)]
pub mod keeper_adopt;
pub mod keeper_client;
// The PTY keeper's macOS LaunchAgent: label and plist resolution, the job rendering the real-keeper
// acceptance harness still uses, and the job stop (plist delete, `launchctl bootout`, wait for the
// pid to exit, delete the generations) that follows a complete adoption.
#[cfg(target_os = "macos")]
pub mod keeper_launchd;
// Production keeper integration: durable per-session ownership, the enable/disable and rollback
// gates, keeper-backed session I/O, attach/recovery with checkpoint plus bounded replay, and the
// checkpoint producer. The keeper is a separate binary reached only across `keeper_client`'s wire.
#[cfg(unix)]
pub mod keeper_session;
#[cfg(target_os = "macos")]
pub mod keeper_startup;
// macOS LaunchAgent ownership of the daemon's lifetime. The GUI arms it on startup and the daemon
// client arms it on demand; the `launchctl`-spawning paths inside are gated to
// `#[cfg(target_os = "macos")]`.
pub mod launchd;
// The daemon-owned mail backend behind `DaemonRequest::Mail` / `SubscribeMail`.
pub(crate) use ferryx_foundation::logging;
pub mod mail_service;
pub use ferryx_daemon_protocol::manifest;
pub(crate) mod owner_admission;
pub(crate) mod paired_ssh_panes;
pub mod parent_notice;
pub(crate) use ferryx_foundation::perf_counters;
pub mod protocol;
pub mod proxy;
pub mod reaper;
pub mod rescue;
// Pane-liveness QA barrier producers (handover transfer/rollback, held remote RPC).
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub mod qa_producers;
// QA-only compile-time salt that makes builds B and C hash to distinct generation keys (todo 12).
#[cfg(feature = "local-split-qa")]
pub mod qa_build_salt;
pub use ferryx_remote_gateway::daemon::resource_usage;
// Heavy/quiet workload windows: the daemon semaphore behind `ferryx-cli run --window`.
pub use ferryx_remote_gateway::daemon::workload_window;
// The production daemon rollback: refused while any keeper-owned session lives (a session the daemon
// could not adopt), with the typed count, plus the plist-only switch that a successful rollback
// performs. `service rollback` reaches this, and nothing here signals, stops or restarts a daemon.
pub mod rollback;
pub(crate) mod runtime_fs;
// Immutable generation-keyed copies of the daemon runtime outside the GUI install; the OS job of
// each generation runs its own copy, so replacing or moving the app never changes a live daemon.
pub mod runtime_stage;
pub mod server;
pub use ferryx_terminal::session_lifecycle;
pub mod session_service;
pub mod sidebar_snapshot;
// Todo 7: daemon ownership of tunnel definitions, runtimes and the host observer.
pub mod split_journal;
pub mod tunnel_dispatch;
#[cfg(all(test, unix))]
mod tunnel_dispatch_tests;
// Portable facade over the OS service manager that owns the daemon's lifetime (macOS: `launchd`).
pub mod supervisor;
// Todo 3 part A: pure supervisor lease role machine (Holder/Provisional/Standby/Unleased).
#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::daemon::supervisor_lease_role;
// Windows backend of the facade: per-user scheduled task + `--daemon-supervisor` watchdog. Its pure
// parts (task XML, watchdog decisions) build and test on every target.
pub mod supervisor_windows;
// systemd user unit and sd_notify for the Linux supervisor backend.
#[cfg(unix)]
pub mod supervisor_linux;
// Todo 3: talks to the relay supervisor lease and publishes the hub role.
#[cfg(feature = "hub")]
pub mod supervisor_lease_client;
// Todo 9: the pending-update state when the live owner speaks another data protocol; only the
// control channel is used, and the owner is never ended without the user's exact-count consent.
pub mod update_pending;
pub use ferryx_remote_gateway::daemon::workspace_service;
// Todo 9: the end-to-end forwarding proof runs a real loopback sshd, so it is Unix-only.
#[cfg(all(test, unix))]
pub mod tunnel_forwarding;
// Todo 13: refuse supervisor mutations from processes inside worker panes.
#[cfg(test)]
pub mod recovery_consistency_tests;
pub mod supervisor_peer;
pub mod supervisor_peer_win;

pub use ferryx_remote_gateway::machine_backend::MachineServices;

/// Whether a refusal to arm a socket timeout is Darwin's `EINVAL` for a socket whose peer has already
/// both half-closed, rather than a real failure to bound the socket.
///
/// xnu's `sosetopt` answers `EINVAL` for `SO_RCVTIMEO`/`SO_SNDTIMEO` once `SS_CANTRCVMORE` and
/// `SS_CANTSENDMORE` are both set, while Linux accepts the same call on the same socket. On such a
/// socket the bound is moot - every read returns `EOF` and every write fails immediately - so a
/// caller may carry on without it and let the following read or write report the real outcome.
///
/// Only that exact combination answers `true`. An `EINVAL` on a still-connected socket, and every
/// other error, stays a real error: this predicate exists to skip a bound that cannot matter, never
/// to swallow a failure to bound a live peer.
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
