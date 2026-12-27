#![allow(dead_code, unused_imports)]

pub(crate) mod hermetic_home {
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
            "ferryx-daemon-nonremote-test-home-{}-{started}",
            std::process::id()
        ));
        std::fs::create_dir(&home).expect("create the test home");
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
                std::fs::create_dir_all(home.join("AppData").join(dir)).expect("create app data");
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

// The crate-root names the moved suites resolve through `crate::`, mirroring the backend's
// module tree.

pub(crate) mod daemon {
    pub use ferryx_daemon::daemon::*;
}

pub(crate) mod remote {
    pub use ferryx_daemon::remote::*;
}

pub(crate) mod hub_runtime {
    pub use ferryx_hub_runtime::hub_runtime::*;
}

pub(crate) mod supervisor_checkpoint {
    pub use ferryx_hub_runtime::supervisor_checkpoint::*;
}

pub(crate) mod supervisor_final_release {
    pub use ferryx_hub_runtime::supervisor_final_release::*;
}

pub(crate) mod supervisor_move {
    pub use ferryx_hub_runtime::supervisor_move::*;
}

pub(crate) mod supervisor_takeover {
    pub use ferryx_hub_runtime::supervisor_takeover::*;
}

// `test_e2e_relay` reaches its `paired_host` siblings through `super::`.
use ferryx_paired_host_runtime::{inventory, secure_http, service};

#[path = "../../../../src-tauri/src/paired_host/test_e2e_relay.rs"]
pub(crate) mod test_e2e_relay;

pub(crate) mod paired_host {
    pub(crate) use super::test_e2e_relay;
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

pub(crate) mod agent_control {
    pub use ferryx_agent_control::*;
    pub use ferryx_remote_gateway::agent_control::{outcome, pending_input};

    pub mod delivery {
        pub use ferryx_hub_runtime::agent_control_fence::supervisor_fence;
        pub use ferryx_remote_gateway::agent_control::delivery::*;
    }

    pub mod fence {
        pub use ferryx_agent_control::fence::*;
        pub use ferryx_hub_runtime::agent_control_fence::{
            admit_stamped, dispatcher_fence_gate, DaemonFencePush,
        };
    }
}

pub(crate) mod terminal {
    pub use ferryx_daemon::terminal::{paired_startup, service};
    pub use ferryx_terminal::{
        output_hub, preferences, protocol_dto, pty, screen_mirror, scrollback_budget, session,
        shell, PtyError,
    };
    pub use ferryx_terminal_runtime::{
        launch_startup, manual_ssh, paired_daemon, paired_runtime, remote,
    };

    pub use output_hub::*;
    pub use preferences::*;
    pub use protocol_dto::*;
    pub use pty::*;
    pub use scrollback_budget::*;
    pub use service::*;
    pub use session::*;
    pub use shell::*;
}

pub(crate) mod worktree {
    pub use ferryx_worktree::*;
}

pub(crate) mod ssh {
    pub use ferryx_paired_host_runtime::daemon_route;
    pub use ferryx_ssh::{
        bridge, browse, config, daemon_probe, direct, exec, helper_setup, manual, master,
        mux_client, operations, password, projects, remote_hooks, resources, runtime, state_bridge,
        tunnel, tunnel_store, worktree, SshAuthMethod, SshHost, SshHostSource,
    };
}

pub(crate) mod vault {
    pub use ferryx_browser_host::browser_cli::GuiBrowserFillProxy;
    pub use ferryx_vault::*;
}

pub(crate) mod account {
    pub use ferryx_remote_core::{
        billing, enroll_client, offer_sink, origin, peer_record, supervisor_lease,
    };
}

pub(crate) mod cli {
    pub use ferryx_daemon::DAEMON_WORKER_STACK_BYTES;
    pub use ferryx_hub_runtime::cli::supervisor_bots;
}

pub(crate) mod ipc {
    pub use ferryx_foundation::blocking::run_blocking;
    pub use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

    pub mod ssh {
        pub use ferryx_paired_host_runtime::ssh_install::{
            node_install_version, SSH_NODE_INSTALL_FAILED,
        };
        pub use ferryx_ssh::ipc_ssh::*;
    }
    pub mod ssh_tunnel {
        pub use ferryx_ssh::ipc_tunnel::*;
    }
    pub mod terminal {
        pub use ferryx_terminal_runtime::ipc_terminal::*;
    }
}

pub(crate) mod scoped_contracts {
    pub use ferryx_foundation::scoped_contracts::*;
}

pub(crate) mod test_support {
    pub(crate) use super::hermetic_home;

    #[cfg(unix)]
    pub(crate) fn stale_unix_socket(path: &std::path::Path) {
        use std::os::unix::ffi::OsStrExt;
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "socket");
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let bytes = path.as_os_str().as_bytes();
            assert!(bytes.len() < addr.sun_path.len(), "socket path too long");
            for (dst, src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
                *dst = *src as libc::c_char;
            }
            let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
            let rc = libc::bind(
                fd,
                (&raw const addr).cast::<libc::sockaddr>(),
                len as libc::socklen_t,
            );
            assert_eq!(rc, 0, "bind stale unix socket");
            libc::close(fd);
        }
    }

    pub(crate) fn remove_root(path: &std::path::Path) {
        if let Err(err) = std::fs::remove_dir_all(path) {
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::NotFound,
                "remove {}: {err}",
                path.display()
            );
        }
    }
}
