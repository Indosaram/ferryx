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

pub(crate) mod daemon {
    pub use ferryx_daemon::*;
}

pub(crate) mod remote {
    pub use ferryx_remote_gateway::*;
}

pub(crate) mod hub_runtime {
    pub use ferryx_hub_runtime::*;
}

pub(crate) mod paired_host {
    pub use ferryx_paired_host_runtime::*;
    pub mod test_e2e_relay {
        include!("../../../src-tauri/src/paired_host/test_e2e_relay.rs");
    }
}

pub(crate) mod agent_control {
    pub use ferryx_agent_control::*;
}

pub(crate) mod terminal {
    pub use ferryx_terminal::*;
    pub use ferryx_terminal_runtime::*;
}

pub(crate) mod worktree {
    pub use ferryx_worktree::*;
}

pub(crate) mod ssh {
    pub use ferryx_ssh::*;
}

pub(crate) mod vault {
    pub use ferryx_browser_host::vault_browser_fill_proxy as browser_fill_proxy;
    pub use ferryx_vault::*;
}

pub(crate) mod account {
    pub use ferryx_account::*;
}

pub(crate) mod cli {
    pub use ferryx_daemon::DAEMON_WORKER_STACK_BYTES;
    pub use ferryx_hub_runtime::cli::supervisor_bots;
}

pub(crate) mod ipc {
    pub mod foundation {
        pub use ferryx_foundation::ipc_error::*;
    }
    pub mod ssh {
        pub use ferryx_ssh::ipc_ssh::*;
    }
    pub mod terminal_runtime {
        pub use ferryx_terminal_runtime::ipc::*;
    }
}

pub(crate) mod scoped_contracts {
    pub use ferryx_scope::scoped_contracts::*;
}

pub(crate) mod test_support {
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
