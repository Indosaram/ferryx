//! The scope the state suite resolves through `super::*`.

pub use ferryx_remote_gateway::remote::state::*;

#[allow(unused_imports)]
use {
    crate::remote::auth::{write_private_json, AuthManager},
    crate::remote::backend::RemoteSessionBackend,
    crate::remote::browser_admission::AdmissionController,
    crate::remote::browser_backend::RemoteBrowserBackend,
    crate::remote::protocol::{RemoteActiveDesktopSelection, RemoteEventMessage},
    crate::terminal::TerminalService,
    crate::worktree::WorkspaceRegistry,
    ferryx_remote_core::state::resolve_remote_data_dir,
    parking_lot::RwLock,
    std::ffi::OsString,
    std::path::PathBuf,
    std::sync::atomic::{AtomicU64, Ordering},
    std::sync::Arc,
    tokio::sync::{broadcast, watch, Notify},
};

#[path = "agent_observation_journal_tests.rs"]
mod agent_observation_journal_tests;
