//! Headless daemon helper modules moved out of `src-tauri/src/daemon/` with zero cycles.

pub mod agent_observer;
pub mod browser_registry;
pub mod dag_service;
pub mod mail_watcher_host;
pub mod resource_usage;
pub mod sidebar_snapshot;
pub mod workload_window;
pub mod workspace_service;

pub use crate::machine_backend::MachineServices;
pub use crate::mail_service;
pub use ferryx_daemon_client::daemon::{agent_state, protocol};

/// Pure session/controller DTOs and layout helpers lifted out of `daemon::session_service`.
pub mod session_service {
    #[cfg(any(test, feature = "test-support"))]
    pub use crate::machine_backend::acquire_machine_controller;
    pub use crate::machine_backend::{
        acquire_machine_controller_with, is_terminal_report, machine_controller_holder,
        validate_layout_tabs, validate_layout_workspace_id, AgentPaneRequest, AgentSpawnRecord,
        LayoutPutError, MachineClose, MachineController, MachineSocketLease, SpawnPaneFailure,
        ViewPutError, LAYOUT_LONG_POLL_TIMEOUT, MAX_LAYOUT_BUCKETS, MAX_SHARED_LAYOUT_TABS,
        MAX_SHARED_PANE_DEPTH, MAX_SHARED_PANE_LEAVES,
    };
    pub use ferryx_foundation::util::normalize_process_cwd;
}
