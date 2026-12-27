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
            "ferryx-cli-test-home-{}-{started}",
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

// The crate-root names the suites resolve through `crate::` and `super::*`.
pub mod remote {
    pub use ferryx_daemon::remote::*;
}
pub mod account {
    pub use ferryx_account::peer_record;
    pub use ferryx_remote_core::{billing, enroll_client};
}
pub mod cli {
    pub use ferryx_cli::cli::direct;
}
pub mod terminal {
    pub use ferryx_daemon::terminal::service::TerminalService;
}
pub mod worktree {
    pub use ferryx_worktree::WorkspaceRegistry;
}
pub mod paired_host {
    pub use ferryx_paired_host::{
        direct, direct_connect, direct_metrics, direct_route, direct_wire,
    };
    pub use ferryx_paired_host_runtime::direct_trust;
}

use crate::paired_host::direct::{generate_ephemeral_cert, DirectConnectionAnswer, NatClass};
use crate::paired_host::direct_connect::{DIRECT_CAPACITY_CODE, DIRECT_SYMMETRIC_NAT_CODE};
use crate::paired_host::direct_metrics::{DirectFailureReason, DirectSide};
use crate::paired_host::direct_trust::{trusted_key, DirectTrustStore};
use crate::paired_host::direct_wire::{
    DirectAnswerEnvelope, DirectAnswerEnvelopeV2, DirectAnswerV2, DirectOfferEnvelope,
    DirectOfferEnvelopeV2, DIRECT_NAT_CLASS_CAPABILITY, DIRECT_OFFER_V2_CAPABILITY,
    MAX_DIRECT_BODY_BYTES,
};
use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::direct_api::*;
use crate::remote::server::machine_error;
use crate::remote::state::RemoteGatewayState;
use axum::http::{header, HeaderMap, StatusCode};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_remote_core::direct_lease::{HostLeaseState, HostLeaseWiring};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

mod direct_api_tests;
