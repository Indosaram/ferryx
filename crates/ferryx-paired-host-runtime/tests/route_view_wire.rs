//! The daemon wire shape of the route list, beside the backend's request and response types.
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
            "ferryx-paired-host-runtime-test-home-{}-{started}",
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

use ferryx_paired_host_runtime::route_view::{
    HostRoute, HostRouteState, PAIRED_HOST_ROUTE_CHANGED_EVENT,
};
use serde_json::json;

#[test]
fn route_list_request_and_response_round_trip() {
    use ferryx_daemon_client::daemon::protocol::{DaemonRequest, DaemonResponse};
    assert_eq!(
        serde_json::to_value(DaemonRequest::PairedHostRouteList).unwrap(),
        json!({"type": "pairedHostRouteList"})
    );
    let response: DaemonResponse = serde_json::from_value(json!({
        "type": "pairedHostRouteListOk", "entries": [{"hostId": "h", "state": "attempting"}]
    }))
    .unwrap();
    match response {
        DaemonResponse::PairedHostRouteListOk { entries } => assert_eq!(
            entries,
            vec![HostRoute {
                host_id: "h".into(),
                state: HostRouteState::Attempting
            }]
        ),
        other => panic!("unexpected response {other:?}"),
    }
    assert_ne!(
        PAIRED_HOST_ROUTE_CHANGED_EVENT,
        ferryx_paired_host_runtime::service::PAIRED_HOST_INVENTORY_CHANGED_EVENT
    );
    assert_ne!(
        PAIRED_HOST_ROUTE_CHANGED_EVENT,
        ferryx_paired_host_runtime::reachability::PAIRED_HOST_REACHABILITY_CHANGED_EVENT
    );
}
