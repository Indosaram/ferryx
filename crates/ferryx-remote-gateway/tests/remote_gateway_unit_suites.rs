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

pub mod remote {
    pub use ferryx_remote_core::{
        attach_crypto, attach_identity, auth,
    };
    pub use ferryx_remote_direct as direct_api;
    pub use ferryx_remote_direct::lease as direct_lease;
    pub use ferryx_remote_gateway::*;
    pub use ferryx_remote_relay_client as relay_client;
    pub use ferryx_browser_host::backend as browser_backend;
    pub use ferryx_reference_chat as reference_chat;
}

pub mod terminal {
    pub use ferryx_terminal::*;
    pub use ferryx_terminal_runtime::*;
}

pub mod worktree {
    pub use ferryx_worktree::*;
}

pub mod agent_control {
    pub use ferryx_agent_control::*;
}

pub mod vault {
    pub use ferryx_vault::*;
}

pub mod paired_host {
    pub use ferryx_paired_host::*;
}

pub mod account {
    pub use ferryx_account::*;
}

pub mod scoped_contracts {
    pub use ferryx_foundation::scoped_contracts::*;
}

pub mod daemon {
    pub use ferryx_remote_gateway::workspace_service;
}

#[path = "remote_gateway_unit_suites/agent_observation_journal_tests.rs"]
mod agent_observation_journal_tests;
#[path = "remote_gateway_unit_suites/api_catalog_tests.rs"]
mod api_catalog_tests;
#[path = "remote_gateway_unit_suites/cors_allowlist_tests.rs"]
mod cors_allowlist_tests;
#[path = "remote_gateway_unit_suites/events_socket_lease_tests.rs"]
mod events_socket_lease_tests;
#[path = "remote_gateway_unit_suites/machine_output_writer_tests.rs"]
mod machine_output_writer_tests;
#[path = "remote_gateway_unit_suites/p19_insecure_direct_tests.rs"]
mod p19_insecure_direct_tests;
#[path = "remote_gateway_unit_suites/p20_insecure_relay_tests.rs"]
mod p20_insecure_relay_tests;
#[path = "remote_gateway_unit_suites/preference_http_tests.rs"]
mod preference_http_tests;
#[path = "remote_gateway_unit_suites/token_lifetime_tests.rs"]
mod token_lifetime_tests;
#[path = "remote_gateway_unit_suites/webrtc_direct_tests.rs"]
mod webrtc_direct_tests;

mod server {
    pub use ferryx_remote_gateway::server::*;
    pub use ferryx_remote_core::machine_protocol;
    #[path = "../remote_gateway_unit_suites/server/acknowledge_outcome_status_tests.rs"]
    mod acknowledge_outcome_status_tests;
    #[path = "../remote_gateway_unit_suites/server/attention_inventory_tests.rs"]
    mod attention_inventory_tests;
    #[path = "../remote_gateway_unit_suites/server/file_read_session_base_tests.rs"]
    mod file_read_session_base_tests;
    #[path = "../remote_gateway_unit_suites/server/gateway_capability_name_tests.rs"]
    mod gateway_capability_name_tests;
    #[path = "../remote_gateway_unit_suites/server/install_progress_tests.rs"]
    mod install_progress_tests;
    #[path = "../remote_gateway_unit_suites/server/paired_browser_command_tests.rs"]
    mod paired_browser_command_tests;
    #[path = "../remote_gateway_unit_suites/server/published_origin_tests.rs"]
    mod published_origin_tests;
    #[path = "../remote_gateway_unit_suites/server/reference_card_answer_status_tests.rs"]
    mod reference_card_answer_status_tests;
    #[path = "../remote_gateway_unit_suites/server/reference_history_watch_route_tests.rs"]
    mod reference_history_watch_route_tests;
    #[path = "../remote_gateway_unit_suites/server/user_activity_tests.rs"]
    mod user_activity_tests;
    #[path = "../remote_gateway_unit_suites/server/vault_routes_tests.rs"]
    mod vault_routes_tests;
}
