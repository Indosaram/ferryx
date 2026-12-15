use super::super::helper::StopReason;
use super::*;
#[cfg(unix)]
use base64::Engine as _;
use std::time::{Duration, Instant};

const HOST: &str = "lifecycle-host";

fn private_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    super::super::private_file(dir.path()).unwrap();
    dir
}

/// A helper serving `root` from this process, set up the way `daemon` sets one up.
fn serve(root: &Path) -> Arc<Runtime> {
    let bound = bind_runtime(root, HOST.into()).unwrap();
    let runtime = bound.runtime.clone();
    runtime.hold_root(HeldRoot {
        root: runtime.root().to_path_buf(),
        lock: bound._lock,
        #[cfg(unix)]
        listener_fd: std::os::fd::AsRawFd::as_raw_fd(&bound.listener),
    });
    runtime.listen(
        bound.listener,
        Box::new(|event: &str| eprintln!("SSH_HELPER_TEST: {event}")),
    );
    runtime
}

fn request(root: &Path, op: &str, params: Value) -> Result<Value, String> {
    call(root, op, params, Duration::from_secs(60))
}

fn register(root: &Path, project: &Path) {
    request(
        root,
        "project.register",
        json!({ "id": "p", "path": project.to_string_lossy() }),
    )
    .unwrap();
}

fn spawn(root: &Path, mut params: Value) -> Result<Value, String> {
    params["projectId"] = json!("p");
    request(root, "pty.spawn", params)
}

fn shell() -> Value {
    if cfg!(windows) {
        json!({ "program": "cmd.exe" })
    } else {
        json!({ "program": "/bin/sh" })
    }
}

/// Everything one session has printed, read through a helper root from sequence 0.
#[cfg(unix)]
struct Reader {
    target: Value,
    cursor: String,
    bytes: Vec<u8>,
}

#[cfg(unix)]
impl Reader {
    fn new(target: &Value) -> Self {
        Self {
            target: target.clone(),
            cursor: "0".into(),
            bytes: Vec::new(),
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    /// Reads until `done` holds for the output so far and the last response.
    fn until(&mut self, root: &Path, done: impl Fn(&str, &Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let response = request(
                root,
                "pty.read",
                json!({ "target": self.target, "cursor": self.cursor, "waitMs": 1000 }),
            )
            .unwrap();
            assert_eq!(response["gap"], false, "ring lost output: {response}");
            for chunk in response["chunks"].as_array().unwrap() {
                self.bytes.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(chunk["data"].as_str().unwrap())
                        .unwrap(),
                );
            }
            self.cursor = response["cursor"].as_str().unwrap().to_string();
            if done(&self.text(), &response) {
                return response;
            }
            assert!(
                Instant::now() < deadline,
                "session output never matched; got {:?}",
                self.text()
            );
        }
    }
}

#[test]
fn ssh_helper_idle_exit_after_timeout_without_ptys_or_connections() {
    let dir = private_tempdir();
    let runtime = serve(dir.path());
    let armed = Instant::now();
    runtime.set_idle_exit(Some(Duration::from_millis(300)));

    assert_eq!(
        runtime.wait_for_stop(Some(Duration::from_secs(10))),
        Some(StopReason::Idle)
    );
    assert!(armed.elapsed() >= Duration::from_millis(300));
    unpublish(&runtime);
    assert!(!dir.path().join("endpoint.json").exists());
    #[cfg(unix)]
    assert!(!dir.path().join("helper.sock").exists());
}

#[test]
fn ssh_helper_idle_exit_waits_until_the_last_connection_closes() {
    let dir = private_tempdir();
    let runtime = serve(dir.path());
    let client = connect_endpoint(
        &endpoint(dir.path()).unwrap().address,
        Duration::from_secs(5),
    )
    .unwrap();
    runtime.set_idle_exit(Some(Duration::from_millis(200)));

    assert_eq!(
        runtime.wait_for_stop(Some(Duration::from_millis(800))),
        None
    );
    drop(client);
    let closed = Instant::now();
    assert_eq!(
        runtime.wait_for_stop(Some(Duration::from_secs(10))),
        Some(StopReason::Idle)
    );
    assert!(closed.elapsed() >= Duration::from_millis(200));
}

#[test]
fn ssh_helper_idle_exit_waits_for_live_sessions() {
    let dir = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let runtime = serve(dir.path());
    register(dir.path(), project.path());
    let target = spawn(dir.path(), shell()).unwrap()["target"].clone();
    runtime.set_idle_exit(Some(Duration::from_millis(200)));

    assert_eq!(
        runtime.wait_for_stop(Some(Duration::from_millis(800))),
        None
    );
    request(dir.path(), "pty.stop", json!({ "target": target })).unwrap();
    assert_eq!(
        runtime.wait_for_stop(Some(Duration::from_secs(10))),
        Some(StopReason::Idle)
    );
}

/// The Windows replacement for an in-place upgrade, and the same contract everywhere.
#[test]
fn ssh_helper_retire_refuses_new_sessions_and_exits_when_the_last_one_ends() {
    let dir = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let runtime = serve(dir.path());
    register(dir.path(), project.path());
    let token = endpoint(dir.path()).unwrap().token;
    let target = spawn(dir.path(), shell()).unwrap()["target"].clone();

    let retired = request(dir.path(), "retire", json!({})).unwrap();
    assert_eq!(retired["retiring"], true);
    assert_eq!(retired["liveSessions"], 1);
    let refused = spawn(dir.path(), shell()).unwrap_err();
    assert!(refused.starts_with("REMOTE_RETIRED"), "{refused}");
    assert_eq!(
        runtime.wait_for_stop(Some(Duration::from_millis(500))),
        None
    );
    request(dir.path(), "pty.describe", json!({ "target": target })).unwrap();

    // A ConPTY does not report its child's exit, so Windows ends the session the way a closed
    // tab does; Unix lets the shell exit by itself.
    #[cfg(unix)]
    request(
        dir.path(),
        "pty.write",
        json!({ "target": target, "text": "exit 7\n" }),
    )
    .unwrap();
    #[cfg(windows)]
    request(dir.path(), "pty.stop", json!({ "target": target })).unwrap();

    assert_eq!(
        runtime.wait_for_stop(Some(Duration::from_secs(15))),
        Some(StopReason::Retired)
    );
    #[cfg(unix)]
    {
        let described = runtime
            .handle(super::super::helper::Request {
                protocol: 1,
                token,
                op: "pty.describe".into(),
                params: json!({ "target": target }),
            })
            .unwrap();
        assert_eq!(described["exited"], true);
        assert_eq!(described["exitCode"], 7);
    }
    #[cfg(windows)]
    let _ = token;
}

#[cfg(unix)]
#[test]
fn ssh_helper_reports_the_exit_code_of_a_finished_session() {
    let dir = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let _runtime = serve(dir.path());
    register(dir.path(), project.path());
    let target = spawn(
        dir.path(),
        json!({ "program": "/bin/sh", "args": ["-c", "echo done; exit 3"] }),
    )
    .unwrap()["target"]
        .clone();

    let last = Reader::new(&target).until(dir.path(), |_, response| response["exited"] == true);
    assert_eq!(last["exitCode"], 3, "{last}");
    let listed = request(dir.path(), "pty.list", json!({})).unwrap();
    assert_eq!(listed[0]["exitCode"], 3, "{listed}");
}

/// A stand-in for the new helper binary: answers the preflight, then deletes itself so the
/// `execve` that follows fails for real.
#[cfg(unix)]
fn vanishing_binary(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join("vanishing-helper");
    std::fs::write(
        &path,
        "#!/bin/sh\nif [ \"$1\" = --resume-state-format ]; then rm -f -- \"$0\"; echo 1; exit 0; fi\nexit 99\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn ssh_helper_upgrade_that_cannot_exec_keeps_serving_every_session() {
    let dir = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let _runtime = serve(dir.path());
    register(dir.path(), project.path());
    let before = request(dir.path(), "handshake", json!({})).unwrap();
    let target = spawn(dir.path(), shell()).unwrap()["target"].clone();
    let mut reader = Reader::new(&target);
    request(
        dir.path(),
        "pty.write",
        json!({ "target": target, "text": "echo be''fore\n" }),
    )
    .unwrap();
    reader.until(dir.path(), |text, _| text.contains("before"));

    let error = request(
        dir.path(),
        "upgrade",
        json!({ "binary": vanishing_binary(scratch.path()), "root": scratch.path().join("next") }),
    )
    .unwrap_err();
    assert!(error.starts_with("UPGRADE_FAILED: execve"), "{error}");

    let not_executable = scratch.path().join("not-executable");
    std::fs::write(&not_executable, "not a program").unwrap();
    let error = request(dir.path(), "upgrade", json!({ "binary": not_executable })).unwrap_err();
    assert!(error.starts_with("UPGRADE_FAILED"), "{error}");
    assert!(error.contains("cannot resume"), "{error}");

    let after = request(dir.path(), "handshake", json!({})).unwrap();
    assert_eq!(after["pid"], before["pid"]);
    assert_eq!(after["generation"], 0);
    assert_eq!(after["ownerId"], before["ownerId"]);
    request(
        dir.path(),
        "pty.write",
        json!({ "target": target, "text": "echo af''ter\n" }),
    )
    .unwrap();
    reader.until(dir.path(), |text, _| text.contains("after"));
    spawn(dir.path(), shell()).unwrap();
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("resume-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "resume state left behind: {leftovers:?}"
    );
}

#[cfg(unix)]
#[test]
fn ssh_helper_upgrade_gives_up_while_a_request_stays_in_flight() {
    let dir = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let runtime = serve(dir.path());
    register(dir.path(), project.path());
    let target = spawn(dir.path(), shell()).unwrap()["target"].clone();
    let session = target["backendSessionId"].as_str().unwrap().to_string();
    let held = runtime.hold_input_for_test(&session);
    let root = dir.path().to_path_buf();
    let write_target = target.clone();
    let write = std::thread::spawn(move || {
        request(
            &root,
            "pty.write",
            json!({ "target": write_target, "text": "echo x\n" }),
        )
    });
    assert!(runtime.wait_input_pending_for_test(&held, Duration::from_secs(5)));

    let started = Instant::now();
    let error = request(
        dir.path(),
        "upgrade",
        json!({ "binary": vanishing_binary(scratch.path()), "waitMs": 300 }),
    )
    .unwrap_err();
    assert!(error.starts_with("REMOTE_BUSY"), "{error}");
    assert!(started.elapsed() >= Duration::from_millis(300));

    runtime.release_input_for_test(&held);
    assert_eq!(write.join().unwrap().unwrap()["accepted"], true);
    assert_eq!(
        request(dir.path(), "handshake", json!({})).unwrap()["generation"],
        0
    );
}

/// Set in a helper process this test binary started: the CLI arguments, separated by 0x1f.
#[cfg(unix)]
const HELPER_ARGS_ENV: &str = "FERRYX_SSH_HELPER_TEST_ARGS";

/// Runs the helper CLI when the upgrade test started this binary as a helper; a no-op test in
/// every other run.
#[cfg(unix)]
#[test]
fn ssh_helper_test_process_entry() {
    let Ok(args) = std::env::var(HELPER_ARGS_ENV) else {
        return;
    };
    let args: Vec<String> = args
        .split('\u{1f}')
        .filter(|arg| !arg.is_empty())
        .map(String::from)
        .collect();
    let code = match run(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    };
    std::process::exit(code);
}

/// A helper process running this test binary, killed if the test ends before it exits.
#[cfg(unix)]
struct HelperProcess {
    pid: libc::pid_t,
    exited: std::sync::mpsc::Receiver<std::process::ExitStatus>,
    log: PathBuf,
}

#[cfg(unix)]
impl HelperProcess {
    fn entry_name() -> String {
        let module = module_path!().split_once("::").unwrap().1;
        format!("{module}::ssh_helper_test_process_entry")
    }

    fn start(args: &[&str], log: PathBuf, env: &[(&str, &str)]) -> Self {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                &Self::entry_name(),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HELPER_ARGS_ENV, args.join("\u{1f}"))
            .env("FERRYX_HELPER_IDLE_EXIT_SECS", "0")
            .stdin(std::process::Stdio::null())
            .stdout(std::fs::File::create(log.with_extension("out")).unwrap())
            .stderr(std::fs::File::create(&log).unwrap());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let (done, exited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = done.send(status);
            }
        });
        Self { pid, exited, log }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

#[cfg(unix)]
impl Drop for HelperProcess {
    fn drop(&mut self) {
        // SAFETY: kill takes no pointers; the pid is this test's own child.
        unsafe { libc::kill(self.pid, libc::SIGKILL) };
    }
}

/// A stand-in helper binary: this test binary started as a helper with the given environment
/// changes. It answers the preflight with this build's state format.
#[cfg(unix)]
fn helper_stub(dir: &Path, name: &str, exports: &[(&str, &str)], unsets: &[&str]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(name);
    let unsets: String = unsets.iter().map(|key| format!("unset {key}\n")).collect();
    let exports: String = exports
        .iter()
        .map(|(key, value)| format!("export {key}='{value}'\n"))
        .collect();
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = --resume-state-format ]; then echo {format}; exit 0; fi\n\
             {env}=$(printf '%s\\037' \"$@\")\n\
             export {env}\n\
             {unsets}{exports}{loader}\
             exec '{exe}' --exact '{entry}' --nocapture --test-threads=1\n",
            format = super::super::helper::upgrade::STATE_FORMAT,
            env = HELPER_ARGS_ENV,
            exe = std::env::current_exe().unwrap().display(),
            entry = HelperProcess::entry_name(),
            loader = loader_path_exports(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

/// The new binary for the upgrade test: this test binary started as a helper, reporting the
/// real version again.
#[cfg(unix)]
fn next_generation_binary(dir: &Path) -> PathBuf {
    helper_stub(dir, "next-helper", &[], &["FERRYX_SSH_HELPER_TEST_VERSION"])
}

/// The test binary's dynamic-loader search path, re-exported by the stub: macOS strips
/// `DYLD_*` from the environment whenever a protected binary such as `/bin/sh` starts.
#[cfg(unix)]
fn loader_path_exports() -> String {
    [
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "LD_LIBRARY_PATH",
    ]
    .into_iter()
    .filter_map(|key| {
        let value = std::env::var(key).ok()?;
        Some(format!("export {key}='{}'\n", value.replace('\'', "'\\''")))
    })
    .collect()
}

/// Lines `<tag>-<n>` the session printed, in order.
#[cfg(unix)]
fn numbered_lines(text: &str, tag: &str) -> Vec<u32> {
    text.split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .filter_map(|line| line.strip_prefix(&format!("{tag}-"))?.parse().ok())
        .collect()
}

#[cfg(unix)]
#[test]
fn ssh_helper_upgrade_in_place_keeps_pid_children_bytes_and_exit_codes() {
    const LINES: u32 = 150;
    let base = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let old_root = base.path().join("r").join("2026.1.1").join("host");
    let new_root = base.path().join("r").join("2026.1.2").join("host");
    let old_root_arg = old_root.to_string_lossy().into_owned();
    let old_root_as_listed = old_root.clone();
    let helper = HelperProcess::start(
        &["daemon", "--root", &old_root_arg, "--host-id", HOST],
        base.path().join("helper.log"),
        &[("FERRYX_SSH_HELPER_TEST_VERSION", "2026.1.1")],
    );
    let ready = wait_for_spawned_helper(
        &old_root,
        HOST,
        Instant::now() + Duration::from_secs(30),
        || {
            helper
                .exited
                .try_recv()
                .ok()
                .map(|status| format!("helper exited {status}"))
        },
    );
    assert!(matches!(ready, SpawnWait::Ready), "{}", helper.log());
    let old_root = old_root.canonicalize().unwrap();
    std::fs::create_dir_all(new_root.parent().unwrap()).unwrap();
    assert_eq!(
        older_live_helpers(&new_root, HOST),
        vec![old_root_as_listed]
    );

    let before = request(&old_root, "handshake", json!({})).unwrap();
    assert_eq!(before["pid"], helper.pid);
    assert_eq!(before["helperVersion"], "2026.1.1");
    register(&old_root, project.path());
    let mut sessions = Vec::new();
    for tag in ["S1", "S2", "S3"] {
        let script = format!(
            "n=0; while [ $n -lt {LINES} ]; do echo {tag}-$n; n=$((n+1)); sleep 0.01; done; \
             read code; exit $code"
        );
        let spawned = spawn(
            &old_root,
            json!({ "program": "/bin/sh", "args": ["-c", script] }),
        )
        .unwrap();
        sessions.push((tag, spawned["target"].clone(), spawned["pid"].clone()));
    }
    let mut readers: Vec<Reader> = sessions
        .iter()
        .map(|(_, target, _)| Reader::new(target))
        .collect();
    for ((tag, _, _), reader) in sessions.iter().zip(&mut readers) {
        reader.until(&old_root, |text, _| !numbered_lines(text, tag).is_empty());
    }

    let upgraded = request(
        &old_root,
        "upgrade",
        json!({ "binary": next_generation_binary(base.path()), "root": new_root }),
    )
    .unwrap_or_else(|error| panic!("{error}\n{}", helper.log()));
    assert_eq!(upgraded["upgraded"], true);
    assert_eq!(upgraded["pid"], helper.pid);
    assert_eq!(upgraded["generation"], 1);
    assert_eq!(upgraded["helperVersion"], HELPER_VERSION);

    let new_root = new_root.canonicalize().unwrap();
    for root in [&old_root, &new_root] {
        let handshake = request(root, "handshake", json!({})).unwrap();
        assert_eq!(handshake["pid"], helper.pid, "{}", root.display());
        assert_eq!(handshake["generation"], 1);
        assert_eq!(handshake["helperVersion"], HELPER_VERSION);
        assert_eq!(handshake["ownerId"], before["ownerId"]);
        assert_eq!(handshake["epoch"], before["epoch"]);
    }
    let listed = request(&new_root, "pty.list", json!({})).unwrap();
    for (_, target, pid) in &sessions {
        let entry = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["target"] == *target)
            .unwrap_or_else(|| panic!("session lost: {listed}"));
        assert_eq!(entry["pid"], *pid);
        assert_eq!(entry["exited"], false);
    }

    for (((tag, target, _), reader), code) in sessions.iter().zip(&mut readers).zip([7, 8, 9]) {
        reader.until(&new_root, |text, _| {
            numbered_lines(text, tag).last() == Some(&(LINES - 1))
        });
        assert_eq!(
            numbered_lines(&reader.text(), tag),
            (0..LINES).collect::<Vec<_>>(),
            "{tag} lost or repeated output across the upgrade"
        );
        request(
            &old_root,
            "pty.write",
            json!({ "target": target, "text": format!("{code}\n") }),
        )
        .unwrap();
        let last = reader.until(&old_root, |_, response| response["exited"] == true);
        assert_eq!(last["exitCode"], code, "{tag}: {last}");
    }

    request(&new_root, "retire", json!({})).unwrap();
    let status = helper
        .exited
        .recv_timeout(Duration::from_secs(15))
        .unwrap_or_else(|_| panic!("retired helper kept running\n{}", helper.log()));
    assert!(status.success(), "{status}\n{}", helper.log());
    for root in [&old_root, &new_root] {
        assert!(!root.join("endpoint.json").exists(), "{}", root.display());
        assert!(!root.join("helper.sock").exists(), "{}", root.display());
    }
}

/// Waits, up to `limit`, for the helper's lifecycle journal under `root` to contain `line`.
#[cfg(unix)]
fn journal_contains(root: &Path, line: &str, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        let journal = std::fs::read_to_string(root.join(LIFECYCLE_JOURNAL)).unwrap_or_default();
        if journal.contains(line) {
            return true;
        }
        std::thread::yield_now();
    }
    false
}

/// A request that arrives while an upgrade waits for idle connections is served, the upgrade
/// waits for it, and every idle client connection (here one with a half-sent request) is carried
/// across the exec and keeps working in the new image.
#[cfg(unix)]
#[test]
fn ssh_helper_upgrade_serves_requests_arriving_while_it_waits_and_keeps_every_connection() {
    let base = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let old_root = base.path().join("r").join("2026.1.1").join("host");
    let new_root = base.path().join("r").join("2026.1.2").join("host");
    let old_root_arg = old_root.to_string_lossy().into_owned();
    let helper = HelperProcess::start(
        &["daemon", "--root", &old_root_arg, "--host-id", HOST],
        base.path().join("helper.log"),
        &[("FERRYX_SSH_HELPER_TEST_VERSION", "2026.1.1")],
    );
    let ready = wait_for_spawned_helper(
        &old_root,
        HOST,
        Instant::now() + Duration::from_secs(30),
        || {
            helper
                .exited
                .try_recv()
                .ok()
                .map(|status| format!("helper exited {status}"))
        },
    );
    assert!(matches!(ready, SpawnWait::Ready), "{}", helper.log());
    let old_root = old_root.canonicalize().unwrap();
    std::fs::create_dir_all(new_root.parent().unwrap()).unwrap();
    register(&old_root, project.path());
    let target = spawn(&old_root, json!({ "program": "/bin/sh" })).unwrap()["target"].clone();
    let ep = endpoint(&old_root).unwrap();

    // A connection stuck inside a frame keeps the upgrade waiting.
    let mut partial = connect_endpoint(&ep.address, Duration::from_secs(60)).unwrap();
    let mut frame = Vec::new();
    write_frame(
        &mut frame,
        &json!({ "protocol": 1, "token": ep.token, "op": "handshake", "params": {} }),
    )
    .unwrap();
    let (head, tail) = frame.split_at(frame.len() / 2);
    partial.write_all(head).unwrap();
    // An idle connection that sends its request only after the upgrade.
    let mut idle = connect_endpoint(&ep.address, Duration::from_secs(60)).unwrap();
    write_frame(
        &mut idle,
        &json!({ "protocol": 1, "token": ep.token, "op": "handshake", "params": {} }),
    )
    .unwrap();
    assert_eq!(
        read_frame(&mut idle).unwrap().unwrap()["data"]["generation"],
        0
    );

    let root = old_root.clone();
    let binary = next_generation_binary(base.path());
    let next = new_root.clone();
    let upgrade = std::thread::spawn(move || {
        request(&root, "upgrade", json!({ "binary": binary, "root": next }))
    });
    assert!(
        journal_contains(&old_root, "upgrade requested", Duration::from_secs(30)),
        "{}",
        helper.log()
    );

    let late = request(
        &old_root,
        "pty.write",
        json!({ "target": target, "text": "echo MARK''ER\n" }),
    )
    .unwrap_or_else(|error| panic!("request during the upgrade wait was dropped: {error}"));
    assert_eq!(late["accepted"], true, "{late}");
    Reader::new(&target).until(&old_root, |text, _| {
        text.replace("MARK''ER", "").contains("MARKER")
    });

    partial.write_all(tail).unwrap();
    let answered = read_frame(&mut partial)
        .unwrap()
        .expect("half-sent request lost");
    assert_eq!(answered["ok"], true, "{answered}");
    let upgraded = upgrade
        .join()
        .unwrap()
        .unwrap_or_else(|error| panic!("{error}\n{}", helper.log()));
    assert_eq!(upgraded["generation"], 1, "{upgraded}");

    for connection in [&mut idle, &mut partial] {
        write_frame(
            connection,
            &json!({ "protocol": 1, "token": ep.token, "op": "handshake", "params": {} }),
        )
        .unwrap();
        let reply = read_frame(connection)
            .unwrap()
            .expect("connection was not carried across the upgrade");
        assert_eq!(reply["data"]["generation"], 1, "{reply}");
        assert_eq!(reply["data"]["pid"], helper.pid);
    }
    let leftovers: Vec<_> = std::fs::read_dir(&old_root)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("resume-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "resume state left behind: {leftovers:?}"
    );
}

/// The new image fails at the last fallible step of its resume, after its event loop started
/// (where it used to own every PTY already). Every PTY stays open: the previous binary takes
/// the sessions back in the same process and the requester is told the upgrade failed.
#[cfg(unix)]
#[test]
fn ssh_helper_upgrade_whose_new_image_fails_late_hands_every_pty_back() {
    use super::super::helper::upgrade::{PREVIOUS_BINARY_TEST_ENV, RESUME_FAILURE_TEST_ENV};
    let base = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let old_root = base.path().join("r").join("2026.1.1").join("host");
    let new_root = base.path().join("r").join("2026.1.2").join("host");
    let old_root_arg = old_root.to_string_lossy().into_owned();
    let previous = helper_stub(
        base.path(),
        "previous-helper",
        &[("FERRYX_SSH_HELPER_TEST_VERSION", "2026.1.1")],
        &[RESUME_FAILURE_TEST_ENV],
    );
    let previous_arg = previous.to_string_lossy().into_owned();
    let helper = HelperProcess::start(
        &["daemon", "--root", &old_root_arg, "--host-id", HOST],
        base.path().join("helper.log"),
        &[
            ("FERRYX_SSH_HELPER_TEST_VERSION", "2026.1.1"),
            (PREVIOUS_BINARY_TEST_ENV, &previous_arg),
        ],
    );
    let ready = wait_for_spawned_helper(
        &old_root,
        HOST,
        Instant::now() + Duration::from_secs(30),
        || {
            helper
                .exited
                .try_recv()
                .ok()
                .map(|status| format!("helper exited {status}"))
        },
    );
    assert!(matches!(ready, SpawnWait::Ready), "{}", helper.log());
    let old_root = old_root.canonicalize().unwrap();
    std::fs::create_dir_all(new_root.parent().unwrap()).unwrap();
    register(&old_root, project.path());
    let before = request(&old_root, "handshake", json!({})).unwrap();
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let spawned = spawn(&old_root, shell()).unwrap();
        let target = spawned["target"].clone();
        let mut reader = Reader::new(&target);
        request(
            &old_root,
            "pty.write",
            json!({ "target": target, "text": "echo be''fore\n" }),
        )
        .unwrap();
        reader.until(&old_root, |text, _| text.contains("before"));
        sessions.push((target, spawned["pid"].clone(), reader));
    }

    let failing = helper_stub(
        base.path(),
        "failing-helper",
        &[(RESUME_FAILURE_TEST_ENV, "1")],
        &["FERRYX_SSH_HELPER_TEST_VERSION"],
    );
    let error = request(
        &old_root,
        "upgrade",
        json!({ "binary": failing, "root": new_root }),
    )
    .unwrap_err();
    assert!(
        error.starts_with("UPGRADE_FAILED: the new helper could not resume"),
        "{error}\n{}",
        helper.log()
    );
    assert!(error.contains("failure injected by test"), "{error}");
    assert!(
        helper.exited.try_recv().is_err(),
        "helper exited\n{}",
        helper.log()
    );

    let after = request(&old_root, "handshake", json!({})).unwrap();
    assert_eq!(after["pid"], helper.pid);
    assert_eq!(after["helperVersion"], "2026.1.1");
    assert_eq!(after["ownerId"], before["ownerId"]);
    assert_eq!(after["epoch"], before["epoch"]);
    assert!(
        !new_root.join("endpoint.json").exists(),
        "the previous binary must not take the new version's root"
    );
    let listed = request(&old_root, "pty.list", json!({})).unwrap();
    for ((target, pid, reader), code) in sessions.iter_mut().zip([4, 5]) {
        let entry = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["target"] == *target)
            .unwrap_or_else(|| panic!("session lost: {listed}"));
        assert_eq!(entry["pid"], *pid);
        assert_eq!(entry["exited"], false, "{entry}");
        request(
            &old_root,
            "pty.write",
            json!({ "target": target, "text": "echo af''ter\n" }),
        )
        .unwrap();
        reader.until(&old_root, |text, _| text.contains("after"));
        request(
            &old_root,
            "pty.write",
            json!({ "target": target, "text": format!("exit {code}\n") }),
        )
        .unwrap();
        let last = reader.until(&old_root, |_, response| response["exited"] == true);
        assert_eq!(last["exitCode"], code, "{last}");
    }
    let leftovers: Vec<_> = std::fs::read_dir(&old_root)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("resume-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "resume state left behind: {leftovers:?}"
    );
}

/// An agent-state report still being read holds the exec: its connection is not carried across,
/// so the update would be lost. Once the report ends it is applied and the upgrade goes ahead.
#[cfg(unix)]
#[test]
fn ssh_helper_upgrade_waits_for_an_agent_state_report_in_flight() {
    use std::net::TcpStream;
    let dir = private_tempdir();
    let project = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let runtime = serve(dir.path());
    register(dir.path(), project.path());
    let target = spawn(dir.path(), shell()).unwrap()["target"].clone();
    let session = target["backendSessionId"].as_str().unwrap().to_string();
    let server = runtime
        .agent_state_server()
        .expect("agent state server")
        .clone();
    let token = runtime.session_token(&session).expect("agent state token");
    let report = |state: &str| {
        format!(
            "{}\n",
            json!({
                "type": "agentState",
                "sessionId": session,
                "state": state,
                "agent": "omo",
                "token": token,
            })
        )
    };

    // Half a report stays in flight. A complete one on a later connection is accepted after
    // it, so once that one is applied the event loop is reading the half one.
    let line = report("working");
    let (head, tail) = line.as_bytes().split_at(line.len() / 2);
    let mut in_flight = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
    in_flight.write_all(head).unwrap();
    let mut probe = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
    probe.write_all(report("idle").as_bytes()).unwrap();
    drop(probe);
    assert!(server.wait_for_agent_revision_for_test(&session, 1, Duration::from_secs(5)));

    // Well inside the report's own deadline (TOTAL_DEADLINE).
    let error = request(
        dir.path(),
        "upgrade",
        json!({ "binary": vanishing_binary(scratch.path()), "waitMs": 200 }),
    )
    .unwrap_err();
    assert!(error.starts_with("REMOTE_BUSY"), "{error}");

    in_flight.write_all(tail).unwrap();
    drop(in_flight);
    assert!(
        server.wait_for_agent_revision_for_test(&session, 2, Duration::from_secs(5)),
        "the report in flight during the upgrade wait was lost"
    );
    let error = request(
        dir.path(),
        "upgrade",
        json!({ "binary": vanishing_binary(scratch.path()), "waitMs": 5000 }),
    )
    .unwrap_err();
    assert!(error.starts_with("UPGRADE_FAILED: execve"), "{error}");
}
