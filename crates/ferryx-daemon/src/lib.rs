#![recursion_limit = "512"]

//! Headless Ferryx daemon server, client, handover/keeper/supervisor lifecycle,
//! terminal service bridge, and mail/machine backends.
//!
//! This crate is GUI-, account-server-, and relay-server-free in production: it never depends
//! on `tauri`, `wgpu`, `winit`, `raw-window-handle`, `ferryx-native-terminal`, `ferryx-account`,
//! or `ferryx-relay` in `[dependencies]`.

pub mod daemon;
#[cfg(not(feature = "hub"))]
pub mod hub_disabled;
pub mod remote;
pub mod terminal;

/// Thread stack size used by daemon Tokio workers (8 MiB) so unoptimized debug builds do not
/// overflow on deep request-dispatch futures.
pub const DAEMON_WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

#[cfg(feature = "hub")]
pub(crate) use ferryx_hub_runtime::hub_runtime;
#[cfg(not(feature = "hub"))]
pub(crate) use hub_disabled as hub_runtime;

#[cfg(feature = "hub")]
pub(crate) use ferryx_hub_runtime::supervisor_move;

// Crate-internal module facades matching the canonical paths of lower split crates so moved
// modules preserve their internal `crate::...` imports cleanly.
pub(crate) use ferryx_agent_accounts as agent_accounts;
pub(crate) use ferryx_agent_detect as agent_detect;
pub(crate) use ferryx_browser_host::browser;
pub(crate) use ferryx_dag as dag;
pub(crate) use ferryx_foundation::host_boot;
pub(crate) use ferryx_foundation::paste_storage as clipboard_image;
pub(crate) use ferryx_foundation::scoped_contracts;
pub(crate) use ferryx_foundation::util;
pub(crate) use ferryx_notify::permissions;
pub(crate) use ferryx_reference_chat::agent_transcript;
pub(crate) use ferryx_remote_core as account;
pub(crate) use ferryx_session as session;
pub(crate) use ferryx_worktree as worktree;
pub(crate) use ferryx_worktree::attribution;

pub(crate) mod agent_history {
    pub use ferryx_scope::history;
}

pub(crate) mod agent_control {
    pub use ferryx_agent_control::{events, model_readback, parent_watch};
    pub use ferryx_agent_control::{
        AgentControlOp, AgentControlState, ProviderReport, AGENT_CONTROL_ACK_CAPABILITY,
        AGENT_CONTROL_CAPABILITY, AGENT_CONTROL_CHILD_RESULT_CAPABILITY,
        AGENT_CONTROL_CLOSE_REQUEST_CAPABILITY, AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY,
        AGENT_CONTROL_EPISODE_ACK_CAPABILITY, AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY,
        AGENT_CONTROL_RECEIPTS_CAPABILITY, AGENT_CONTROL_REMOTE_CAPABILITY,
        AGENT_CONTROL_SPAWN_CAPABILITY, AGENT_CONTROL_TURN_RESULT_CAPABILITY,
        AGENT_CONTROL_WAIT_MULTI_CAPABILITY,
    };

    pub mod fence {
        pub use ferryx_agent_control::fence::*;
    }
}

pub(crate) mod paired_host {
    pub use ferryx_paired_host::{direct_metrics, direct_route, direct_wire, route_view};
    pub use ferryx_paired_host_runtime::{
        account_reconcile, attach, client, file_read, file_tree, file_write, fleet_watcher,
        inventory, platform_view, projects, reachability, secure_http, service, ssh_config,
    };
}

pub(crate) mod ssh {
    pub use ferryx_paired_host_runtime::daemon_route;
    pub use ferryx_scope::ssh as helper_runtime;
    #[cfg(feature = "local-split-qa")]
    pub use ferryx_ssh::direct;
    #[cfg(windows)]
    pub use ferryx_ssh::transport_windows;
    pub use ferryx_ssh::{
        bridge, password, projects, runtime, tunnel, tunnel_store, worktree, SshHost,
    };
}

#[cfg(feature = "hub")]
mod supervisor_pass;

pub(crate) mod vault {
    #[cfg(feature = "hub")]
    pub use crate::supervisor_pass::SupervisorPasses;
    pub use ferryx_browser_host::browser_cli::GuiBrowserFillProxy;
    pub use ferryx_browser_host::vault_tab_fill::TabFillHandler;
    pub use ferryx_vault::*;
}
