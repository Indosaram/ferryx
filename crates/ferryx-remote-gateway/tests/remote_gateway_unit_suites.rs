#![allow(unused_imports, dead_code)]

mod hermetic_home {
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
            "ferryx-gateway-test-home-{}-{started}",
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
mod test_descriptor_limit {
    extern "C" fn raise_on_start() {
        ferryx_foundation::fd_limit::raise_file_descriptor_limit();
    }

    #[used]
    #[link_section = "__DATA,__mod_init_func,mod_init_funcs"]
    static RAISE_ON_START: extern "C" fn() = raise_on_start;
}

// The crate-root names the suites resolve through `crate::`.
pub mod remote {
    pub use ferryx_remote_gateway::remote::*;
}

pub mod terminal {
    pub use ferryx_terminal_runtime::*;
}

pub mod worktree {
    pub use ferryx_worktree::*;
}

pub mod agent_control {
    pub use ferryx_agent_control::*;
    pub use ferryx_remote_gateway::agent_control::{outcome, pending_input};
}

pub mod vault {
    pub use ferryx_vault::*;
}

pub mod paired_host {
    pub use ferryx_paired_host::*;
    pub use ferryx_paired_host_runtime::{file_read, inventory};
}

pub mod account {
    pub use ferryx_remote_core::billing;
}

pub mod scoped_contracts {
    pub use ferryx_foundation::scoped_contracts::*;
}

pub mod daemon {
    pub use ferryx_remote_gateway::daemon::workspace_service;
}

use remote::machine_protocol;

#[path = "remote_gateway_unit_suites/api_catalog.rs"]
mod api_catalog;
#[path = "remote_gateway_unit_suites/machine_output_writer.rs"]
mod machine_output_writer;
#[path = "remote_gateway_unit_suites/reference_image_thumbnail_tests.rs"]
mod reference_image_thumbnail_tests;
#[path = "remote_gateway_unit_suites/server.rs"]
mod server;
#[path = "remote_gateway_unit_suites/state.rs"]
mod state;
#[path = "remote_gateway_unit_suites/webrtc_direct.rs"]
mod webrtc_direct;
