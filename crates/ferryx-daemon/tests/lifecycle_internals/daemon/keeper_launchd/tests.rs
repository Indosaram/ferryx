use super::*;

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let owned: Vec<(String, OsString)> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), OsString::from(*value)))
        .collect();
    move |key| {
        owned
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    }
}

/// The strings launchd would hand the job as argv[0..], read out of the rendered plist.
fn program_arguments(plist: &str) -> Vec<String> {
    let start = plist
        .find("<key>ProgramArguments</key>")
        .expect("a plist always has ProgramArguments");
    let rest = &plist[start..];
    let open = rest.find("<array>").expect("an array") + "<array>".len();
    let close = rest.find("</array>").expect("a closed array");
    rest[open..close]
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("<string>")
                .and_then(|line| line.strip_suffix("</string>"))
                .map(str::to_owned)
        })
        .collect()
}

/// The `StandardOutPath`/`StandardErrorPath` values of a plist.
fn standard_paths(plist: &str) -> Vec<String> {
    ["StandardOutPath", "StandardErrorPath"]
        .iter()
        .map(|key| {
            let marker = format!("<key>{key}</key>\n    <string>");
            let start = plist.find(&marker).unwrap_or_else(|| panic!("{key}")) + marker.len();
            let end = start + plist[start..].find("</string>").expect("a closed string");
            plist[start..end].to_string()
        })
        .collect()
}

fn plant(root: &Path, version: &str, body: &[u8]) -> PathBuf {
    let dir = root.join(version);
    fs::create_dir_all(&dir).expect("create generation");
    let binary = dir.join("ferryx-ptykeeper");
    fs::write(&binary, body).expect("write binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("executable");
    }
    binary
}

#[test]
fn the_keeper_job_runs_the_keeper_binary_and_never_the_supervisor() {
    let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
    let executable = "/Users/someone/.ferryx/keeper/0.4.0/ferryx-ptykeeper";
    let plist = generate_keeper_launchd_plist(PLIST_LABEL, executable, log_dir, true);

    assert_eq!(program_arguments(&plist), vec![executable.to_string()]);
    assert!(
        plist.contains(executable),
        "the generation's binary is the program"
    );
    assert!(!plist.contains("--daemon-crash-supervisor"));
    assert!(
        !plist.contains("--daemon"),
        "the daemon is never the keeper's program"
    );
    assert!(
        !plist.contains("--socket"),
        "the endpoint stays derived from the runtime, never frozen into argv"
    );
    assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
    assert!(plist.contains(
            "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>"
        ));
    assert!(plist.contains("<key>AbandonProcessGroup</key>\n    <true/>"));
    assert!(plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
    assert!(plist.contains("<key>NumberOfFiles</key>\n        <integer>4096</integer>"));
    assert!(plist.contains(&format!("<string>{PLIST_LABEL}</string>")));

    let disabled = generate_keeper_launchd_plist(PLIST_LABEL, executable, log_dir, false);
    assert!(disabled.contains("<key>RunAtLoad</key>\n    <false/>"));
    assert_eq!(program_arguments(&disabled), program_arguments(&plist));
}

#[test]
fn the_qa_label_and_plist_path_differ_from_the_production_ones() {
    assert_eq!(label_for(false, false), PLIST_LABEL);
    assert_eq!(label_for(true, false), QA_PLIST_LABEL);
    assert_eq!(label_for(false, true), QA_PLIST_LABEL);
    assert_ne!(QA_PLIST_LABEL, PLIST_LABEL);
    assert_ne!(QA_PLIST_LABEL, launchd::PLIST_LABEL);
    assert_ne!(PLIST_LABEL, launchd::PLIST_LABEL, "one job, one label");
    assert_ne!(
        PLIST_PATH_ENV,
        launchd::PLIST_PATH_ENV,
        "one override, one plist"
    );

    let home = OsStr::new("/Users/someone");
    let production = keeper_plist_path_for(PLIST_LABEL, None, Some(home)).expect("production");
    let qa = keeper_plist_path_for(QA_PLIST_LABEL, None, Some(home)).expect("qa");
    assert_eq!(
        production,
        PathBuf::from("/Users/someone/Library/LaunchAgents/com.ferryx.ptykeeper.plist")
    );
    assert_eq!(
        qa,
        PathBuf::from("/Users/someone/Library/LaunchAgents/com.ferryx.qa.ptykeeper.plist")
    );
    assert_ne!(production, qa);
    assert_eq!(
        keeper_plist_path_for(
            PLIST_LABEL,
            Some(OsStr::new("/tmp/fixture/keeper.plist")),
            Some(home)
        ),
        Some(PathBuf::from("/tmp/fixture/keeper.plist"))
    );
    assert_eq!(keeper_plist_path_for(PLIST_LABEL, None, None), None);
}

#[test]
fn the_keeper_logs_are_distinct_from_the_daemons() {
    let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
    let daemon = launchd::generate_launchd_plist(
        launchd::PLIST_LABEL,
        "/Applications/Ferryx.app/Contents/MacOS/ferryx",
        log_dir,
        true,
    );
    let keeper = generate_keeper_launchd_plist(
        PLIST_LABEL,
        "/Users/someone/.ferryx/keeper/0.4.0/ferryx-ptykeeper",
        log_dir,
        true,
    );
    let daemon_paths = standard_paths(&daemon);
    let keeper_paths = standard_paths(&keeper);

    assert!(
        keeper_paths.iter().all(|path| path.contains("keeper.")),
        "{keeper_paths:?}"
    );
    assert!(
        keeper_paths.iter().all(|path| !path.contains("daemon.")),
        "a keeper must never write into the daemon's capture file: {keeper_paths:?}"
    );
    for path in &keeper_paths {
        assert!(
            !daemon_paths.contains(path),
            "{path} is shared with the daemon"
        );
    }
    assert_ne!(keeper_paths, daemon_paths);
}

#[test]
fn an_isolated_runtime_refuses_to_install_the_production_label() {
    let env = env_of(&[("HOME", "/Users/someone")]);

    for (dev, isolated) in [(true, false), (false, true), (true, true)] {
        let refused = keeper_service_with_label(PLIST_LABEL, dev, isolated, &env)
            .expect_err("an isolated runtime must not install the production label");
        assert_eq!(
            refused,
            KeeperServiceError::ProductionLabelRefused {
                label: PLIST_LABEL.to_string()
            }
        );

        let service = keeper_service_for(dev, isolated, &env).expect("the QA job is installable");
        assert_eq!(service.label, QA_PLIST_LABEL);
        assert_eq!(
            service.plist_path.file_name().unwrap().to_str().unwrap(),
            format!("{QA_PLIST_LABEL}.plist")
        );
    }

    let production = keeper_service_with_label(PLIST_LABEL, false, false, &env)
        .expect("a real runtime installs the production label");
    assert_eq!(production.label, PLIST_LABEL);
    assert!(
        production.environment.is_empty(),
        "a production job forwards no environment"
    );
}

#[test]
fn a_qa_job_forwards_the_isolation_environment_and_a_production_job_does_not() {
    let env = env_of(&[
        ("HOME", "/Users/someone"),
        ("FERRYX_RUNTIME_DIR", "/tmp/ferryx-qa"),
        ("FERRYX_DAEMON_SUPERVISOR_NAME", "com.ferryx.qa"),
    ]);
    let qa = keeper_service_for(false, true, &env).expect("qa job");
    assert_eq!(
        qa.environment,
        vec![
            (
                "FERRYX_RUNTIME_DIR".to_string(),
                "/tmp/ferryx-qa".to_string()
            ),
            (
                crate::daemon::supervisor::SUPERVISOR_NAME_ENV.to_string(),
                "com.ferryx.qa".to_string()
            ),
        ],
        "a QA job forwards its isolation variables in fixed order"
    );
    let plist = qa.render(
        Path::new("/Users/someone/.ferryx/keeper/0.4.0/ferryx-ptykeeper"),
        true,
    );
    assert!(plist.contains("<key>EnvironmentVariables</key>"));
    assert!(plist.contains("<string>/tmp/ferryx-qa</string>"));
    assert_eq!(
        program_arguments(&plist),
        vec!["/Users/someone/.ferryx/keeper/0.4.0/ferryx-ptykeeper".to_string()],
        "the environment never becomes an argument"
    );
    assert!(!plist.contains("--daemon-crash-supervisor"));
}

/// A label this module has never seen - an acceptance run's own `com.ferryx.qa.<run>` - must
/// forward the isolation environment exactly as the QA label does. Without it the job's keeper
/// binds the user's `/tmp/ferryx-<uid>/keeper.sock`, which is the real incident this rule
/// prevents; a per-run label must therefore not fall into the production branch.
#[test]
fn a_private_label_forwards_the_isolation_environment_like_the_qa_label() {
    let env = env_of(&[
        ("HOME", "/Users/someone"),
        ("FERRYX_RUNTIME_DIR", "/tmp/fx-run/runtime"),
        ("FERRYX_DATA_DIR", "/tmp/fx-run/data"),
    ]);
    let private = keeper_service_with_label("com.ferryx.qa.supervisor-abc123", true, true, &env)
        .expect("a private label is usable in an isolated runtime");
    assert!(
        is_private_label(&private.label),
        "{} must be private",
        private.label
    );
    assert_eq!(
        private.environment,
        vec![
            (
                "FERRYX_DATA_DIR".to_string(),
                "/tmp/fx-run/data".to_string()
            ),
            (
                "FERRYX_RUNTIME_DIR".to_string(),
                "/tmp/fx-run/runtime".to_string()
            ),
        ],
        "a private label forwards the same keys, in the same fixed order"
    );

    for shipped in [
        PLIST_LABEL,
        QA_PLIST_LABEL,
        launchd::PLIST_LABEL,
        launchd::RORCA_PLIST_LABEL,
    ] {
        assert!(
            !is_private_label(shipped),
            "{shipped} is a shipped job, never a private run's"
        );
    }
}

#[test]
fn the_install_root_matches_the_installers_rule() {
    assert_eq!(
        default_keeper_install_root_for(None, Some(OsStr::new("/Users/someone"))),
        Some(PathBuf::from("/Users/someone/.ferryx/keeper"))
    );
    assert_eq!(
        default_keeper_install_root_for(
            Some(OsStr::new("/qa/keeper")),
            Some(OsStr::new("/Users/someone"))
        ),
        Some(PathBuf::from("/qa/keeper")),
        "the explicit root wins"
    );
    assert_eq!(
        default_keeper_install_root_for(Some(OsStr::new("")), None),
        None,
        "an empty root is unset, never the filesystem root"
    );
}

#[test]
fn a_retired_keepers_generations_are_deleted_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("keeper");
    plant(&root, "2026.1101.1", b"old");
    plant(&root, "2026.1201.1", b"new");
    fs::write(root.join(".keeper-install.lock"), "").unwrap();
    fs::create_dir_all(root.join("logs")).unwrap();

    let removed = remove_generations(&root).expect("remove the retired keeper");

    assert_eq!(removed, vec!["2026.1201.1", "2026.1101.1"]);
    assert!(!root.join("2026.1101.1").exists() && !root.join("2026.1201.1").exists());
    assert!(
        root.join(".keeper-install.lock").exists() && root.join("logs").is_dir(),
        "entries that are not generations are left alone"
    );
    assert!(
        remove_generations(&root).unwrap().is_empty(),
        "a second pass is a no-op"
    );
}

/// A scripted `launchctl`: `print` answers from `prints` in order, `bootout` answers `bootout`.
struct ScriptedLaunchctl {
    calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    prints: std::sync::Mutex<Vec<generation::LaunchctlOutput>>,
    bootout: bool,
}

impl generation::Launchctl for ScriptedLaunchctl {
    fn run(&self, args: &[&str]) -> io::Result<generation::LaunchctlOutput> {
        self.calls.lock().unwrap().push(args.join(" "));
        if args[0] == "print" {
            let mut prints = self.prints.lock().unwrap();
            return Ok(if prints.is_empty() {
                generation::LaunchctlOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: "Could not find service".into(),
                }
            } else {
                prints.remove(0)
            });
        }
        Ok(generation::LaunchctlOutput {
            success: self.bootout,
            stdout: String::new(),
            stderr: if self.bootout {
                String::new()
            } else {
                "Operation not permitted".into()
            },
        })
    }
}

fn running(pid: u32) -> generation::LaunchctlOutput {
    generation::LaunchctlOutput {
        success: true,
        stdout: format!("state = running\n\tpid = {pid}\n"),
        stderr: String::new(),
    }
}

fn scripted_job(
    dir: &Path,
    prints: Vec<generation::LaunchctlOutput>,
    bootout: bool,
) -> (
    LaunchdKeeperJob,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    PathBuf,
) {
    let plist = dir.join(format!("{PLIST_LABEL}.plist"));
    fs::write(&plist, "<plist/>").unwrap();
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let job = LaunchdKeeperJob::with_launchctl(
        PLIST_LABEL.into(),
        plist.clone(),
        dir.join("keeper"),
        Box::new(ScriptedLaunchctl {
            calls: std::sync::Arc::clone(&calls),
            prints: std::sync::Mutex::new(prints),
            bootout,
        }),
    );
    (job, calls, plist)
}

#[test]
fn stopping_the_job_deletes_the_plist_before_the_bootout() {
    use crate::daemon::keeper_adopt::KeeperRetirement as _;
    let dir = tempfile::tempdir().unwrap();
    let (job, calls, plist) = scripted_job(dir.path(), vec![running(4321)], true);
    assert_eq!(job.job_pid(), Ok(Some(4321)));
    job.stop().expect("the bootout succeeds");
    assert!(!plist.exists(), "the plist is gone");
    let uid = unsafe { libc::getuid() };
    assert_eq!(
        calls.lock().unwrap().last().map(String::as_str),
        Some(format!("bootout gui/{uid}/{PLIST_LABEL}").as_str())
    );
}

#[test]
fn a_refused_bootout_of_a_loaded_job_puts_the_plist_back() {
    use crate::daemon::keeper_adopt::KeeperRetirement as _;
    let dir = tempfile::tempdir().unwrap();
    let (job, _calls, plist) = scripted_job(dir.path(), vec![running(4321)], false);
    let error = job.stop().expect_err("the job is still loaded");
    assert!(error.contains("Operation not permitted"), "{error}");
    assert_eq!(fs::read_to_string(&plist).unwrap(), "<plist/>");
}

#[test]
fn only_a_production_runtime_stops_a_keeper_and_only_the_production_label() {
    let env = env_of(&[
        ("HOME", "/Users/someone"),
        (PLIST_PATH_ENV, "/qa/k.plist"),
        (INSTALL_ROOT_ENV, "/qa/keeper"),
    ]);
    for (dev, isolated) in [(true, false), (false, true), (true, true)] {
        assert!(LaunchdKeeperJob::for_runtime(dev, isolated, &env).is_none());
    }
    let job = LaunchdKeeperJob::for_runtime(false, false, &env_of(&[("HOME", "/Users/someone")]))
        .expect("a production runtime");
    assert_eq!(job.label, PLIST_LABEL);
    assert_eq!(
        job.plist,
        PathBuf::from(format!(
            "/Users/someone/Library/LaunchAgents/{PLIST_LABEL}.plist"
        ))
    );
    assert_eq!(job.root, PathBuf::from("/Users/someone/.ferryx/keeper"));
}

#[test]
fn an_exited_pid_is_reported_gone_by_its_exit_event() {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id();
    assert!(
        !wait_for_exit(pid, std::time::Duration::from_millis(50)).unwrap(),
        "still running"
    );
    child.kill().unwrap();
    assert!(
        wait_for_exit(pid, std::time::Duration::from_secs(10)).unwrap(),
        "the exit is an event"
    );
    child.wait().unwrap();
    assert!(
        wait_for_exit(pid, std::time::Duration::from_millis(1)).unwrap(),
        "a reaped pid is gone"
    );
}

#[test]
fn a_pid_outside_pid_t_cannot_be_awaited() {
    let error = wait_for_exit(u32::MAX, std::time::Duration::from_millis(1)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}
