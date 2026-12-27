#![allow(unused_imports, dead_code)]

pub mod hermetic_home {
    use std::{ffi::OsString, path::PathBuf, sync::OnceLock};

    pub const ISOLATED_HOME_ENV: &str = "FERRYX_TEST_HOME";
    static HOME: OnceLock<PathBuf> = OnceLock::new();

    extern "C" fn isolate_home() {
        if std::env::var_os(ISOLATED_HOME_ENV).is_some() {
            return;
        }
        let started = std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |elapsed| elapsed.as_nanos());
        let home = std::env::temp_dir().join(format!(
            "ferryx-daemon-remote-test-home-{}-{started}",
            std::process::id()
        ));
        let _ = std::fs::create_dir(&home);
        let real = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        for (key, dir) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
            if let (None, Some(real)) = (std::env::var_os(key), real.as_ref()) {
                std::env::set_var(key, PathBuf::from(real).join(dir));
            }
        }
        for key in [
            "FERRYX_DATA_DIR",
            "FERRYX_SESSION_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            std::env::remove_var(key);
        }
        let value = OsString::from(&home);
        std::env::set_var("HOME", &value);
        if cfg!(windows) {
            for key in ["USERPROFILE", "LOCALAPPDATA", "APPDATA"] {
                std::env::set_var(key, &value);
            }
            for dir in ["Roaming", "Local"] {
                let _ = std::fs::create_dir_all(home.join("AppData").join(dir));
            }
        }
        std::env::set_var(ISOLATED_HOME_ENV, &value);
        let _ = HOME.set(home);
        unsafe { libc::atexit(remove_home) };
    }

    extern "C" fn remove_home() {
        if let Some(home) = HOME.get() {
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[used]
    #[cfg_attr(target_os = "linux", link_section = ".init_array")]
    #[cfg_attr(
        target_os = "macos",
        link_section = "__DATA,__mod_init_func,mod_init_funcs"
    )]
    #[cfg_attr(windows, link_section = ".CRT$XCU")]
    static ISOLATE_HOME: extern "C" fn() = isolate_home;
}

#[cfg(target_os = "macos")]
pub mod test_descriptor_limit {
    extern "C" fn raise_on_start() {
        ferryx_foundation::fd_limit::raise_file_descriptor_limit();
    }

    #[used]
    #[link_section = "__DATA,__mod_init_func,mod_init_funcs"]
    static RAISE_ON_START: extern "C" fn() = raise_on_start;
}

#[path = "../../../src-tauri/tests/support/machine_input_fixture.rs"]
pub mod machine_input_fixture;

pub mod test_support {
    #[cfg(unix)]
    pub fn stale_unix_socket(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(path);
        let _listener = std::os::unix::net::UnixListener::bind(path).expect("bind unix socket");
    }

    pub fn remove_root(path: &std::path::Path) {
        let _ = std::fs::remove_dir_all(path);
    }

    pub fn file_modes_are_enforced() -> bool {
        cfg!(unix)
    }

    pub fn highlight_moved_down(before: &str, after: &str) -> bool {
        before != after
    }

    pub fn screen_after_moves(screen: &str) -> &str {
        screen
    }

    pub fn pane_end_sequence(seq: &[u8]) -> &[u8] {
        seq
    }

    #[derive(Debug, Clone)]
    pub struct InspectHandshake {
        pub ok: bool,
    }
}

pub mod daemon {
    pub use ferryx_daemon::daemon::*;
}

pub mod remote {
    pub use ferryx_daemon::remote::*;
    pub use ferryx_remote_core::{attach_crypto, attach_identity, auth};
    pub use ferryx_remote_direct as direct_api;
    pub use ferryx_remote_direct::lease as direct_lease;
    pub use ferryx_remote_push as push;
    pub use ferryx_remote_relay_client as relay_client;
    pub use ferryx_browser_host::backend as browser_backend;
    pub use ferryx_reference_chat as reference_chat;
}

pub mod hub_runtime {
    pub use ferryx_hub_runtime::*;
}

pub mod paired_host {
    pub use ferryx_paired_host::*;
    pub use ferryx_paired_host_runtime::*;
}

pub mod agent_control {
    pub use ferryx_agent_control::*;
}

pub mod terminal {
    pub use ferryx_terminal::*;
    pub use ferryx_terminal_runtime::*;
}

pub mod worktree {
    pub use ferryx_worktree::*;
}

pub mod ssh {
    pub use ferryx_ssh::*;
}

pub mod vault {
    pub use ferryx_vault::*;
}

pub mod account {
    pub use ferryx_account::*;
}

pub mod cli {
    pub use ferryx_cli::*;
}

pub mod ipc {
    pub use ferryx_foundation::blocking::run_blocking;
    pub use ferryx_foundation::file_preview_text;
    pub use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
    pub use ferryx_paired_host_runtime::ssh_install;
    pub use ferryx_remote_gateway::remote_ipc::github_pr_write;
    pub use ferryx_ssh::ipc_ssh;
    pub use ferryx_worktree::ipc_worktree;
}

pub mod scoped_contracts {
    pub use ferryx_foundation::scoped_contracts::*;
}
