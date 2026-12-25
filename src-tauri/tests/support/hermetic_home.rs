//! Moves a test process off the user's real home before `main`, so no test reads or writes
//! their Ferryx data (`~/.ferryx`, the account enrollment record, the attach identities).
//! Included by the library's `test_support` and by every integration test that uses Ferryx.

use std::{ffi::OsString, path::PathBuf, sync::OnceLock};

/// Names the home the first test process of a run chose. Test processes it starts inherit it and
/// keep whatever home they were given; one started after `env_clear` must be handed it.
pub const ISOLATED_HOME_ENV: &str = "FERRYX_TEST_HOME";

static HOME: OnceLock<PathBuf> = OnceLock::new();

extern "C" fn isolate_home() {
    if std::env::var_os(ISOLATED_HOME_ENV).is_some() {
        return;
    }
    let started = std::time::UNIX_EPOCH
        .elapsed()
        .map_or(0, |elapsed| elapsed.as_nanos());
    let home =
        std::env::temp_dir().join(format!("ferryx-test-home-{}-{started}", std::process::id()));
    std::fs::create_dir(&home).expect("create the test home");
    // Tests that run cargo keep the real toolchain.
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
        // Windows derives its application data folders from USERPROFILE and reports them
        // as unknown until they exist.
        for dir in ["Roaming", "Local"] {
            std::fs::create_dir_all(home.join("AppData").join(dir)).expect("create app data");
        }
    }
    std::env::set_var(ISOLATED_HOME_ENV, &value);
    let _ = HOME.set(home);
    // SAFETY: `remove_home` is a plain function that stays valid for the life of the process.
    unsafe { libc::atexit(remove_home) };
}

extern "C" fn remove_home() {
    if let Some(home) = HOME.get() {
        // Best effort: a child a test left running may still hold a file open.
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
