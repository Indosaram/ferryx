#![recursion_limit = "512"]

//! Headless Ferryx CLI command parsers, runners, standalone RD host entrypoint, and browser MCP
//! stdio bridge & agent registration.
//!
//! This crate is GUI-, account-server-, and relay-server-free in production: it never depends on
//! `tauri`, `wgpu`, `winit`, `raw-window-handle`, `ferryx-native-terminal`, `ferryx-browser-desktop`,
//! `ferryx-account`, or `ferryx-relay`.

mod bin_entry;
pub mod browser_mcp;
pub mod cli;
pub mod rd_mcp;
/// Front end of the remote desktop host, reached as `ferryx rd-host`.
#[cfg(feature = "remote-desktop")]
pub mod rd_host;

pub use bin_entry::main as bin_main;

// Root helpers matching `src-tauri/src/lib.rs` so moved CLI modules preserve `crate::...` imports.
pub(crate) use ferryx_foundation::fd_limit::raise_file_descriptor_limit;
pub(crate) use ferryx_foundation::runtime_config::{
    runtime_worker_threads, RUNTIME_BLOCKING_KEEP_ALIVE, RUNTIME_MAX_BLOCKING_THREADS,
};
pub(crate) use ferryx_remote_core::install_crypto_provider;

// Crate-internal module facades matching the canonical paths of lower split crates.
pub(crate) use ferryx_agent_control as agent_control;
#[cfg(feature = "cloud-host")]
pub(crate) use ferryx_cloud_host as cloud_host;
pub(crate) use ferryx_daemon::daemon;
#[cfg(not(feature = "hub"))]
pub(crate) use ferryx_daemon::hub_disabled as hub_runtime;
pub(crate) use ferryx_daemon::remote;
pub(crate) use ferryx_foundation::scoped_contracts;
pub(crate) use ferryx_foundation::util;
#[cfg(feature = "hub")]
pub(crate) use ferryx_hub_runtime::hub_runtime;
pub(crate) use ferryx_mcp_server as mcp;
pub(crate) use ferryx_notify::permissions;
pub(crate) use ferryx_remote_core as account;
pub(crate) use ferryx_terminal as terminal;
pub(crate) use ferryx_theme as theme;
pub(crate) use ferryx_vault as vault;
pub(crate) use ferryx_worktree as worktree;
pub(crate) use ferryx_worktree::attribution;

pub(crate) mod browser {
    pub use ferryx_browser::browser::model::*;
    pub use ferryx_browser_host::browser::{
        adoption, bridge, certificate_overrides, cookies, data_paths, download, engine_install,
        extensions, find, guest, hard_reload, import, library, load_error, login_handoff, manager,
        model, picker, popup, profile_lock, remote_bridge_protocol, remote_driver, remote_input,
        remote_service, security, sign_in_handoff, site_permissions, snapshot_source,
        state_cookies, sync, system, validate_url, vault, webview_ready, BrowserError,
        BrowserManager,
    };

    pub mod agent {
        pub use crate::browser_mcp::{mcp, mcp_registration};
        pub use ferryx_browser_host::browser::agent::*;
    }
}

pub(crate) mod ipc {
    pub use ferryx_browser_host::browser_cli;
    pub use ferryx_foundation::blocking::run_blocking;
    pub use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

    pub mod agents {
        pub use ferryx_scope::agent_discovery::prewarm_search_paths;
    }

    pub mod project {
        pub use ferryx_worktree::ipc_project::initial_project;
    }
}

pub(crate) mod notification {
    pub use ferryx_notify::notification_model::*;
    pub use ferryx_notify::permission::*;
    pub use ferryx_notify::{
        activation, badge, capture_guard, diagnostics, kernel, mute, notification_model as model,
        permission, permissions, presence, settings_store,
    };
}

pub(crate) mod paired_host {
    pub use ferryx_paired_host::{
        direct, direct_connect, direct_metrics, direct_route, direct_wire, local_route,
        path_select, relay_mux, resume_link, route_view,
    };
    pub use ferryx_paired_host_runtime::{
        account_reconcile, attach, client, direct_autotrust, direct_client, direct_trust,
        file_read, file_tree, file_write, fleet_watcher, home_route, inventory, platform_view,
        projects, reachability, secure_http, service, socket_forward, ssh_config, ssh_forward,
        upload,
    };
}

pub(crate) mod ssh {
    pub use ferryx_paired_host_runtime::daemon_route;
    pub use ferryx_scope::ssh as helper_runtime;
    #[cfg(windows)]
    pub use ferryx_ssh::transport_windows;
    pub use ferryx_ssh::{
        bridge, browse, config, daemon_probe, direct, exec, helper_setup, manual, master,
        mux_client, operations, password, projects, remote_hooks, resources, runtime, state_bridge,
        tunnel, tunnel_store, worktree, SshAuthMethod, SshHost, SshHostSource,
    };
    #[cfg(unix)]
    pub use ferryx_ssh::{socket_forward, transport_unix};
}
