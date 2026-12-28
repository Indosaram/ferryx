#![recursion_limit = "512"]

//! Always-on supervisor hub runtime, lease client/role state machine, checkpoint/move
//! orchestration, on-demand `mhc` installer, supervisor HTTP/CLI surfaces, and hub-specific
//! voice/calendar/mail/PR/fence adapters.
//!
//! This crate is GUI-, account-server-, and relay-server-free: it never depends on `tauri`,
//! `wgpu`, `winit`, `raw-window-handle`, `ferryx-account`, or `ferryx-relay`. Host daemon
//! lifecycle operations plug in through [`HubDaemonHost`].

pub mod agent_control_fence;
#[cfg(feature = "calendar")]
pub mod calendar_store;
pub mod cli;
pub mod daemon;
pub mod daemon_host;
pub mod gh_pr_source;
#[cfg(feature = "mail")]
pub mod hub_mail_source;
pub mod hub_runtime;
pub mod ipc_summary;
pub mod ipc_supervisor;
pub mod mhc_install;
pub mod remote;
pub mod supervisor_checkpoint;
pub mod supervisor_final_release;
pub mod supervisor_move;
pub mod supervisor_takeover;
pub mod voice_call;

pub use daemon_host::{HubDaemonHost, IntoHubDaemonHost};

// Crate-internal module facades matching the canonical paths of lower split crates so moved
// modules preserve their internal `crate::...` imports cleanly.
pub(crate) use ferryx_agent_accounts as agent_accounts;
pub(crate) use ferryx_agent_detect as agent_detect;
pub(crate) use ferryx_browser_host::browser;
pub(crate) use ferryx_foundation::scoped_contracts;
pub(crate) use ferryx_foundation::util;
pub(crate) use ferryx_notify as notification;
pub(crate) use ferryx_notify::permissions;
pub(crate) use ferryx_power as power;
pub(crate) use ferryx_remote_core as account;
pub(crate) use ferryx_worktree as worktree;
pub(crate) use ferryx_worktree::WorkspaceRegistry;

pub(crate) mod agent_history {
    pub use ferryx_scope::history;
}

pub(crate) mod agent_control {
    pub use ferryx_agent_control::{
        capability_advertised, derive_status, exit_code_for, failure, parse_agents_cli,
        request_daemon, request_daemon_value, required_capability, run_agents_cli,
        spawn_child_depth, AgentControlOp, AgentControlState, AgentStateSource, AgentTier, AskHold,
        AskPayload, AskSecretRequest, ClearUnknownDraftPayload, DerivedStatus,
        HostResourcesPayload, InboxAnswerPayload, InboxCancelPayload, Lineage, NextActionHint,
        ObserverTiming, ParsedAgents, ProviderReport, ScheduledSendPayload, SendMode, TeamMachineOp,
        TriagePayload, TriageState, UsageError, WaitMode, AGENTS_USAGE,
        AGENT_CONTROL_ACK_CAPABILITY, AGENT_CONTROL_CAPABILITY,
        AGENT_CONTROL_CHILD_RESULT_CAPABILITY, AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY,
        AGENT_CONTROL_EPISODE_ACK_CAPABILITY, AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY,
        AGENT_CONTROL_RECEIPTS_CAPABILITY, AGENT_CONTROL_REMOTE_CAPABILITY,
        AGENT_CONTROL_SPAWN_CAPABILITY, AGENT_CONTROL_WAIT_MULTI_CAPABILITY,
        AGENT_NOT_INSTALLED_CODE,
        EXIT_INVALID, EXIT_NOT_FOUND, EXIT_OK, EXIT_OTHER, EXIT_REFUSED, SPAWN_LIMIT_CODE,
        SPAWN_MAX_CHILDREN, SPAWN_MAX_DEPTH,
    };
    pub use ferryx_agent_control::{
        events, inbox, model_readback, observer_timing, parent_watch, policy, secret_seal,
        send_queue,
    };
    pub use ferryx_remote_gateway::agent_control::outcome;

    pub mod delivery {
        pub use crate::agent_control_fence::supervisor_fence;
        pub use ferryx_remote_gateway::agent_control::delivery::*;
    }

    pub mod fence {
        pub use crate::agent_control_fence::{
            admit_stamped, dispatcher_fence_gate, DaemonFencePush,
        };
        pub use ferryx_agent_control::fence::*;
    }
}

pub(crate) mod ipc {
    pub use ferryx_foundation::blocking::run_blocking;
    pub use ferryx_foundation::ipc_error as error;
    pub use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

    pub mod agent_history {
        pub use ferryx_remote_gateway::remote_ipc::agent_history::*;
    }

    pub mod agents {
        pub use ferryx_scope::agent_discovery::*;
    }

    pub mod github_pr {
        pub use crate::gh_pr_source::GhPrSource;
        pub use ferryx_remote_gateway::remote_ipc::github_pr::*;
    }

    pub mod voice_call {
        pub use crate::voice_call::*;
    }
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
