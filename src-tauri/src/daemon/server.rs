//! Thin `src-tauri` re-export of [`ferryx_daemon::daemon::server`] plus the two
//! `crate::cli::DAEMON_WORKER_STACK_BYTES`-coupled paired-host process/operation test suites
//! (kept under `daemon::server::*` so `process_tests.rs`'s `--exact` child test path stays intact).

pub use ferryx_daemon::daemon::server::*;

#[cfg(all(test, unix))]
#[allow(unused_imports)]
use {
    std::fs,
    std::path::{Path, PathBuf},
    std::sync::Arc,
    std::time::Duration,
    tokio::net::{UnixListener, UnixStream},
};
