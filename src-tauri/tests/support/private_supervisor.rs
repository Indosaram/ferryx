use std::time::Duration;

/// Runs `test` of `module` (its `module_path!()`) again in a child process with private directories.
/// Returns false in that child, which then runs the test body.
pub async fn run(module: &str, test: &str) -> bool {
    // libtest names a test by its path without the crate.
    let (_, suite) = module.split_once("::").expect("module path");
    let test_name = format!("{suite}::{test}");
    let test_name = test_name.as_str();
    if std::env::var("FERRYX_PRIVATE_TEST").as_deref() == Ok(test_name) {
        let started = std::env::var_os("FERRYX_PRIVATE_TEST_STARTED").expect("started marker");
        std::fs::write(started, "").expect("write started marker");
        return false;
    }
    // Keep Unix socket paths below the platform sockaddr_un limit.
    #[cfg(unix)]
    let parent = std::path::PathBuf::from("/tmp");
    #[cfg(not(unix))]
    let parent = std::env::temp_dir();
    let root = tempfile::Builder::new()
        .prefix("a10-owner-")
        .tempdir_in(parent)
        .expect("private supervisor root");
    for name in [
        "home", "data", "runtime", "sessions", "tmp", "config", "cache",
    ] {
        std::fs::create_dir(root.path().join(name)).expect("private directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            root.path().join("runtime"),
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("private runtime directory permissions");
    }
    let started = root.path().join("started");
    let mut command =
        tokio::process::Command::new(std::env::current_exe().expect("test executable"));
    command
        .args(["--exact", test_name, "--nocapture"])
        .env("FERRYX_PRIVATE_TEST", test_name)
        .env("FERRYX_PRIVATE_TEST_STARTED", &started)
        .env("HOME", root.path().join("home"))
        .env("FERRYX_DATA_DIR", root.path().join("data"))
        .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
        .env("FERRYX_SESSION_DIR", root.path().join("sessions"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("TMPDIR", root.path().join("tmp"))
        .env("TEMP", root.path().join("tmp"))
        .env("TMP", root.path().join("tmp"))
        .kill_on_drop(true);
    // Pin the default shell: the developer's login shell finds no startup files under the
    // private HOME, and zsh then runs its interactive `zsh-newuser-install` menu, which eats
    // the test's typed input.
    #[cfg(unix)]
    command.env("SHELL", "/bin/sh");
    // A file, not a pipe: a process the test leaves behind cannot hold the read open.
    let stdout_path = root.path().join("child-stdout");
    command.stdout(std::fs::File::create(&stdout_path).expect("child stdout file"));
    let mut child = command.spawn().expect("private test child");
    let pid = child.id().expect("recorded child pid");
    let status = tokio::time::timeout(Duration::from_secs(180), child.wait()).await;
    if status.is_err() {
        child.kill().await.expect("stop owned test child");
        child.wait().await.expect("reap owned test child");
    }
    let stdout = std::fs::read(&stdout_path).expect("child stdout");
    let stdout = String::from_utf8_lossy(&stdout);
    print!("{stdout}");
    let status = match status {
        Ok(status) => status.expect("child exit"),
        Err(_) => {
            panic!("private test {test_name} pid={pid} exceeded deadline");
        }
    };
    // A child that matched no test exits 0 as well.
    let ran = started.exists();
    root.close().expect("remove private supervisor root");
    assert!(ran, "private test {test_name} pid={pid} did not run");
    assert!(
        status.success(),
        "private test {test_name} pid={pid} failed: {status}"
    );
    assert_ran_one_test(&stdout, test_name);
    true
}
