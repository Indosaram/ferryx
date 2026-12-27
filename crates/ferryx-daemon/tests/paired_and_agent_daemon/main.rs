#![recursion_limit = "512"]

#[path = "../nonremote_support/mod.rs"]
mod nonremote_support;

use nonremote_support::{
    account, agent_control, cli, daemon, hub_runtime, ipc, paired_host, remote, scoped_contracts,
    ssh, supervisor_checkpoint, supervisor_final_release, supervisor_move, supervisor_takeover,
    terminal, test_e2e_relay, test_support, vault, worktree,
};

// The scopes the suites resolve through `super::*`: the paired-host, SSH, agent-control and
// daemon-server modules they were written beside.
use ferryx_agent_control::{
    events, AgentControlOp, AgentControlState, AgentStateSource, AgentTier,
};
use ferryx_paired_host::direct_route;
use ferryx_paired_host_runtime::{client, daemon_route, inventory, service};

#[cfg(unix)]
#[allow(unused_imports)]
use {
    ferryx_daemon::daemon::server::*,
    std::fs,
    std::path::{Path, PathBuf},
    std::sync::Arc,
    std::time::Duration,
    tokio::net::{UnixListener, UnixStream},
};

#[cfg(unix)]
mod broker_handover_tests;
mod client_tests;
mod daemon_route_tests;
#[cfg(unix)]
mod native_operation_tests;
#[cfg(unix)]
mod process_tests;
mod proxy_tests;
mod rollout_tests;
mod status_projection_invariants_tests;
mod tunnel_refusals_tests;
