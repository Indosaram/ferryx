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
            "ferryx-terminal-runtime-test-home-{}-{started}",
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

use ferryx_daemon_client::ssh::bridge::RemoteCursor;
use ferryx_terminal_runtime::remote::{
    RemoteConnectionState, RemoteFailure, RemoteFailureKind, RemoteReplayGap, RemoteSessionDetails,
};
use ferryx_terminal_types::remote_status_key::{RemoteStatusDedup, RemoteStatusKey};

fn details() -> RemoteSessionDetails {
    RemoteSessionDetails {
        descriptor: serde_json::from_value(serde_json::json!({
            "backendSessionId": "ssh-1",
            "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"target-1"},
            "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
            "clientRequestId": "ssh-1-request",
            "remoteCursor": "0",
            "cols": 80,
            "rows": 24
        }))
        .unwrap(),
        state: RemoteConnectionState::Connected,
        generation: 1,
        attempts: 0,
        failure: None,
        replay_gap: None,
        pid: None,
    }
}

fn key(details: &RemoteSessionDetails) -> RemoteStatusKey {
    RemoteStatusKey::from_parts(
        &details.state,
        details.generation,
        &details.failure,
        &details.replay_gap,
        &details.descriptor,
    )
}

/// The daemon's typed per-stream comparison (`server.rs`, `RemoteStatusSource::Remote`):
/// the cursor is copied over before comparing, so it never counts.
fn typed_unchanged(last: &RemoteSessionDetails, next: &RemoteSessionDetails) -> bool {
    let mut last = last.clone();
    last.descriptor.remote_cursor = next.descriptor.remote_cursor;
    last.state == next.state
        && last.generation == next.generation
        && last.failure == next.failure
        && last.replay_gap == next.replay_gap
        && last.descriptor == next.descriptor
}

#[test]
fn remote_status_key_agrees_with_the_typed_server_comparison() {
    let base = details();
    let cases: [(&str, fn(&mut RemoteSessionDetails), bool); 9] = [
        ("identical", |_: &mut RemoteSessionDetails| {}, true),
        (
            "cursor only",
            |d: &mut RemoteSessionDetails| d.descriptor.remote_cursor = RemoteCursor(4096),
            true,
        ),
        (
            "attempts only",
            |d: &mut RemoteSessionDetails| d.attempts = 7,
            true,
        ),
        (
            "state",
            |d: &mut RemoteSessionDetails| d.state = RemoteConnectionState::Reconnecting,
            false,
        ),
        (
            "generation",
            |d: &mut RemoteSessionDetails| d.generation = 2,
            false,
        ),
        (
            "failure",
            |d: &mut RemoteSessionDetails| {
                d.failure = Some(RemoteFailure {
                    kind: RemoteFailureKind::Transport,
                    message: "reset".into(),
                })
            },
            false,
        ),
        (
            "replay gap",
            |d: &mut RemoteSessionDetails| {
                d.replay_gap = Some(RemoteReplayGap {
                    requested_after_cursor: RemoteCursor(1),
                    available_from_cursor: RemoteCursor(9),
                })
            },
            false,
        ),
        (
            "descriptor size",
            |d: &mut RemoteSessionDetails| d.descriptor.cols = 120,
            false,
        ),
        (
            "descriptor request",
            |d: &mut RemoteSessionDetails| d.descriptor.client_request_id = "other".into(),
            false,
        ),
    ];
    for (name, change, expected_unchanged) in cases {
        let mut next = base.clone();
        change(&mut next);
        assert_eq!(
            typed_unchanged(&base, &next),
            expected_unchanged,
            "typed: {name}"
        );
        assert_eq!(key(&base) == key(&next), expected_unchanged, "key: {name}");
        let mut dedup = RemoteStatusDedup::default();
        assert!(dedup.should_emit("ssh-1", key(&base)), "first: {name}");
        assert_eq!(
            dedup.should_emit("ssh-1", key(&next)),
            !expected_unchanged,
            "dedup: {name}"
        );
    }
}

#[test]
fn remote_status_key_ignores_only_the_descriptor_cursor_of_wire_descriptors() {
    let wire = |cursor: &str, host: &str| {
        RemoteStatusKey::from_parts(
            &"connected",
            3,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            &serde_json::json!({"backendSessionId":"s","hostId":host,"remoteCursor":cursor}),
        )
    };
    assert_eq!(wire("1", "a"), wire("2000", "a"));
    assert_ne!(wire("1", "a"), wire("1", "b"));
    let absent = RemoteStatusKey::from_parts(
        &"connected",
        3,
        &None::<RemoteFailure>,
        &None::<RemoteReplayGap>,
        &None::<serde_json::Value>,
    );
    let null = RemoteStatusKey::from_parts(
        &"connected",
        3,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
    );
    assert_eq!(absent, null);
    assert_ne!(absent, wire("1", "a"));
}

#[test]
fn remote_status_key_dedup_emits_again_on_a_fresh_instance() {
    let status = key(&details());
    let mut dedup = RemoteStatusDedup::default();
    assert!(dedup.should_emit("ssh-1", status.clone()));
    assert!(!dedup.should_emit("ssh-1", status.clone()));
    assert!(
        dedup.should_emit("ssh-2", status.clone()),
        "sessions are independent"
    );
    assert!(!dedup.should_emit("ssh-2", status.clone()));
    assert!(RemoteStatusDedup::default().should_emit("ssh-1", status));
}
