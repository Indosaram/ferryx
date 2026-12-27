//! Core foundation layer for `ferryx-hub`: storage, SQLite migrations, errors, bot scoping,
//! environment, holder lease, SSRF, webhooks, agent-control contract, and pure shared helpers.
#![deny(clippy::print_stdout)]

pub mod account_routing;
pub mod agent_backend;
pub mod agent_control;
pub mod archive;
pub mod chat;
pub mod chat_gate;
pub mod chat_stream;
pub mod child_env;
pub mod clock;
pub mod config;
pub mod context;
pub mod control_state;
pub mod cron_machine;
pub mod effect;
pub mod engine_children;
pub mod error;
pub mod goals;
pub mod holder;
pub mod hub_env;
pub mod lane_state;
pub mod locale;
pub mod memory;
pub mod meta;
pub mod mirror;
pub mod model_policy;
pub mod outbound_redact;
pub mod process;
pub mod request_failure;
pub mod running_bot;
pub mod runs;
pub mod runtime_signals;
pub mod skills;
pub mod ssrf;
pub mod staged_swap;
pub mod storage;
pub mod supervisor;
pub mod supervisor_home;
pub mod table_image;
pub mod text_guard;
pub mod tool_exec;
pub mod tracker;
pub mod vault_pass;
pub mod webhooks;

pub use config::{secret_from_env, HubConfig};
pub use error::{HubError, Result};

/// Short-lived directories for tests that bind unix sockets.
#[cfg(any(test, feature = "test-support"))]
pub mod test_dirs {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);

    /// A fresh empty directory that removes itself and everything in it on drop.
    pub struct ShortDir {
        path: PathBuf,
    }

    impl ShortDir {
        /// A directory tagged `tag`, unique to this process and this call.
        pub fn new(tag: &str) -> Self {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = base().join(format!("fx-{}-{n}-{tag}", std::process::id()));
            std::fs::create_dir_all(&path).expect("a short test directory is created");
            Self { path }
        }

        /// `name` inside the directory.
        pub fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for ShortDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn base() -> PathBuf {
        #[cfg(unix)]
        {
            let tmp = Path::new("/tmp");
            if tmp.is_dir() {
                return tmp.to_path_buf();
            }
        }
        std::env::temp_dir()
    }
}
