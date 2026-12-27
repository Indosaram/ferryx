#![recursion_limit = "512"]

//! Headless HTTP/WebSocket remote gateway, daemon workspace/observer/resource services,
//! and remote git/agent-control APIs.
//!
//! This crate is GUI-, hub-, mail-, account-, and relay-free: it depends on neither `tauri`
//! nor `ferryx-hub`, `ferryx-mail`, `ferryx-account`, or `ferryx-relay`. Host-specific
//! daemon session, mail, and supervisor integrations plug in through [`machine_backend`],
//! [`mail_service`], and [`supervisor_bridge`].

use std::sync::Arc;

pub mod agent_control;
pub mod daemon;
pub mod machine_backend;
pub mod mail_service;
pub mod remote;
pub mod remote_ipc;
pub mod supervisor_bridge;

/// Implemented directly on local wrapper types (such as `src-tauri`'s `TerminalService`) so
/// `Arc<T>` automatically satisfies [`IntoTerminalRuntimeArc`] without violating orphan rules.
pub trait AsTerminalRuntimeArc {
    fn as_terminal_runtime_arc(
        self: Arc<Self>,
    ) -> Arc<ferryx_terminal_runtime::service::TerminalService>;
}

impl AsTerminalRuntimeArc for ferryx_terminal_runtime::service::TerminalService {
    fn as_terminal_runtime_arc(
        self: Arc<Self>,
    ) -> Arc<ferryx_terminal_runtime::service::TerminalService> {
        self
    }
}

/// Conversion into `Arc<ferryx_terminal_runtime::service::TerminalService>` so `src-tauri` can
/// pass its wrapper `Arc<crate::terminal::TerminalService>` directly to `RemoteGatewayState::new*`.
pub trait IntoTerminalRuntimeArc {
    fn into_terminal_runtime_arc(self) -> Arc<ferryx_terminal_runtime::service::TerminalService>;
}

impl<T: AsTerminalRuntimeArc> IntoTerminalRuntimeArc for Arc<T> {
    fn into_terminal_runtime_arc(self) -> Arc<ferryx_terminal_runtime::service::TerminalService> {
        self.as_terminal_runtime_arc()
    }
}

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
pub(crate) use ferryx_notify as notification;
pub(crate) use ferryx_reference_chat::agent_transcript;
pub(crate) use ferryx_remote_core as account;
pub(crate) use ferryx_theme as theme;
pub(crate) use ferryx_vault as vault;
pub(crate) use ferryx_worktree as worktree;
pub(crate) use ferryx_worktree::attribution;

pub(crate) mod agent_history {
    pub use ferryx_scope::history;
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

pub(crate) mod terminal {
    pub use ferryx_terminal::{
        admission_store, output_hub, preferences, program_status, program_status_ingest,
        protocol_dto, pty, screen_mirror, scrollback_budget, session, shell, spawn_env, suspension,
        PtyError,
    };
    pub use ferryx_terminal_runtime::{
        continue_startup, launch_startup, manual_ssh, paired_daemon, paired_runtime, remote,
        resume_cwd, service,
    };

    pub use output_hub::*;
    pub use preferences::*;
    pub use protocol_dto::*;
    pub use pty::*;
    pub use scrollback_budget::*;
    pub use service::TerminalService;
    pub use session::*;
    pub use shell::*;
}
