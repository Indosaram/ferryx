use super::*;
use tempfile::tempdir;

#[test]
fn test_generate_plist_contains_required_fields() {
    let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
    let plist = generate_launchd_plist(PLIST_LABEL, "/opt/ferryx/bin/ferryx", log_dir, true);
    assert!(plist.contains(&format!("<string>{PLIST_LABEL}</string>")));
    assert!(plist.contains("<string>/opt/ferryx/bin/ferryx</string>"));
    assert!(plist.contains("<string>--daemon-crash-supervisor</string>"));
    assert!(
        !plist.contains("<string>--daemon</string>"),
        "the job must own the supervisor, not the daemon: {plist}"
    );
    assert!(plist.contains("<key>KeepAlive</key>"));
}

/// A world-writable `/tmp` output path lets another local user pre-create the file as a symlink
/// and redirect an always-running daemon's output; the agent's logs belong in the user's own
/// log directory.
#[test]
fn plist_never_writes_agent_output_to_a_shared_directory() {
    let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
    let plist = generate_launchd_plist(PLIST_LABEL, "/opt/ferryx/bin/ferryx", log_dir, true);
    let stdout_path = log_dir.join("daemon.stdout.log");
    let stderr_path = log_dir.join("daemon.stderr.log");
    assert!(plist.contains(&format!(
        "<key>StandardOutPath</key>\n    <string>{}</string>",
        stdout_path.display()
    )));
    assert!(plist.contains(&format!(
        "<key>StandardErrorPath</key>\n    <string>{}</string>",
        stderr_path.display()
    )));
    assert!(
        !plist.contains("/tmp/"),
        "agent output must not live in /tmp: {plist}"
    );
}

#[test]
fn keep_alive_restarts_only_abnormal_deaths() {
    let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
    let plist = generate_launchd_plist(PLIST_LABEL, "/opt/ferryx/bin/ferryx", log_dir, true);
    assert!(
        plist.contains("<key>RunAtLoad</key>"),
        "the agent must start the daemon at login: {plist}"
    );
    assert!(
        plist.contains("<key>SuccessfulExit</key>\n        <false/>"),
        "KeepAlive must be conditional on an abnormal exit, otherwise a committed handover or an \
             idle binary swap is relaunched straight back into the instance lock: {plist}"
    );
    assert!(
        !plist.contains("<key>KeepAlive</key>\n    <true/>"),
        "an unconditional KeepAlive is the failure this guards against: {plist}"
    );
}

#[test]
fn plist_raises_the_descriptor_limit_above_the_launchd_default() {
    let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
    let plist = generate_launchd_plist(PLIST_LABEL, "/opt/ferryx/bin/ferryx", log_dir, true);
    assert!(
        plist.contains("<key>NumberOfFiles</key>\n        <integer>4096</integer>"),
        "the agent must raise the soft descriptor limit: {plist}"
    );
}

mod generation_jobs {
    use super::super::generation::*;
    use crate::daemon::owner_admission::OwnerState;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    const UID: u32 = 501;
    const BASE: &str = "com.ferryx.daemon";
    const KEY: &str = "2026.1013.2-0a1b2c3d";

    /// Fake launchctl: answers `print` from a per-label script and records every call.
    #[derive(Default)]
    struct FakeLaunchctl {
        prints: HashMap<String, LaunchctlOutput>,
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl FakeLaunchctl {
        fn with_print(mut self, label: &str, success: bool, stdout: &str, stderr: &str) -> Self {
            self.prints.insert(
                format!("gui/{UID}/{label}"),
                LaunchctlOutput {
                    success,
                    stdout: stdout.to_string(),
                    stderr: stderr.to_string(),
                },
            );
            self
        }
        fn not_registered(self, label: &str) -> Self {
            self.with_print(
                label,
                false,
                "",
                "Bad request.\nCould not find service \"x\" in domain for user gui: 501\n",
            )
        }
        fn running(self, label: &str, pid: u32) -> Self {
            self.with_print(
                label,
                true,
                &format!("{label} = {{\n\tstate = running\n\tpid = {pid}\n}}\n"),
                "",
            )
        }
        fn idle(self, label: &str) -> Self {
            self.with_print(
                label,
                true,
                &format!("{label} = {{\n\tstate = not running\n\tlast exit code = 0\n}}\n"),
                "",
            )
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.borrow().clone()
        }
        /// Every call that is not a read-only `print`.
        fn mutations(&self) -> Vec<Vec<String>> {
            self.calls()
                .into_iter()
                .filter(|call| call[0] != "print")
                .collect()
        }
    }

    impl Launchctl for FakeLaunchctl {
        fn run(&self, args: &[&str]) -> io::Result<LaunchctlOutput> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|arg| arg.to_string()).collect());
            if args[0] == "print" {
                return self
                    .prints
                    .get(args[1])
                    .cloned()
                    .ok_or_else(|| io::Error::other("unscripted print"));
            }
            Ok(LaunchctlOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn job(dir: &Path) -> GenerationJob {
        let label = generation_label(BASE, KEY);
        GenerationJob {
            plist_path: dir.join(format!("{label}.plist")),
            label,
            executable: dir.join(format!(
                "daemon-runtime/{KEY}/Ferryx Daemon.app/Contents/MacOS/ferryx"
            )),
            log_dir: dir.join("logs"),
            environment: Vec::new(),
        }
    }

    /// Only `print`, `bootstrap` and a plain `kickstart` are ever allowed; anything else
    /// (bootout, unload, stop, remove, kickstart -k, ...) could end a live daemon.
    fn assert_never_stops(calls: &[Vec<String>]) {
        for call in calls {
            assert!(
                matches!(call[0].as_str(), "print" | "bootstrap" | "kickstart"),
                "forbidden launchctl call {call:?}"
            );
            assert!(
                !call.iter().any(|arg| arg == "-k"),
                "kickstart -k kills the running job: {call:?}"
            );
        }
    }

    #[test]
    fn generation_plist_names_staged_runtime_label_and_abandons_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        let plist = job.render(true);
        assert!(plist.contains(&format!("<string>{BASE}.{KEY}</string>")));
        assert!(plist.contains(&format!("<string>{}</string>", job.executable.display())));
        assert_eq!(
            plist_program(&plist),
            Some(job.executable.to_str().unwrap())
        );
        assert!(plist.contains("<key>AbandonProcessGroup</key>\n    <true/>"));
        assert!(plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
        assert!(plist.contains("<key>SuccessfulExit</key>\n        <false/>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(job
            .render(false)
            .contains("<key>RunAtLoad</key>\n    <false/>"));
        assert!(
            !plist.contains("EnvironmentVariables"),
            "a non-QA job carries no environment"
        );
    }

    fn env_from(
        pairs: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| std::ffi::OsString::from(v))
        }
    }

    #[test]
    fn a_qa_named_job_keeps_its_own_home_when_it_differs_from_the_accounts() {
        const QA_HOME: &[(&str, &str)] = &[
            ("FERRYX_DAEMON_SUPERVISOR_NAME", "ferryx-qa-run-1"),
            ("HOME", "/qa/home"),
        ];
        let account = Path::new("/Users/someone");
        let environment = job_environment_for(&env_from(QA_HOME), account);
        assert!(
            environment.contains(&("HOME".to_owned(), "/qa/home".to_owned())),
            "{environment:?}"
        );
        let same = job_environment_for(&env_from(QA_HOME), Path::new("/qa/home"));
        assert!(same.iter().all(|(key, _)| key != "HOME"), "{same:?}");
        const PLAIN_HOME: &[(&str, &str)] = &[("HOME", "/qa/home")];
        assert!(job_environment_for(&env_from(PLAIN_HOME), account).is_empty());
    }

    #[test]
    fn isolation_env_is_forwarded_only_into_a_qa_named_job() {
        const ISOLATED: &[(&str, &str)] = &[
            ("FERRYX_DATA_DIR", "/qa/data"),
            ("FERRYX_RUNTIME_DIR", "/qa/run"),
            ("FERRYX_SESSION_DIR", "/qa/sessions"),
            ("FERRYX_AGENT_STATE_TOKEN", "secret"),
            ("FERRYX_QA_BARRIER_DIR", "/qa/barrier"),
            ("FERRYX_QA_RUN_ID", "run-1"),
            ("PATH", "/usr/bin"),
        ];
        assert!(
            qa_job_environment(&env_from(ISOLATED)).is_empty(),
            "no QA name, no forwarding"
        );

        const QA: &[(&str, &str)] = &[
            ("FERRYX_DAEMON_SUPERVISOR_NAME", "ferryx-qa-run-1"),
            ("FERRYX_DATA_DIR", "/qa/data"),
            ("FERRYX_RUNTIME_DIR", "/qa/run & <x>"),
            ("FERRYX_SESSION_DIR", ""),
            ("FERRYX_AGENT_STATE_TOKEN", "secret"),
            ("FERRYX_QA_BARRIER_DIR", "/qa/barrier"),
            ("FERRYX_QA_RUN_ID", "run-1"),
            ("FERRYX_QA_FAULT", "kill-adopted"),
            ("PATH", "/usr/bin"),
        ];
        let environment = qa_job_environment(&env_from(QA));
        let keys: Vec<&str> = environment.iter().map(|(k, _)| k.as_str()).collect();
        let mut expected = vec![
            "FERRYX_DATA_DIR",
            "FERRYX_RUNTIME_DIR",
            "FERRYX_DAEMON_SUPERVISOR_NAME",
        ];
        if cfg!(feature = "local-split-qa") {
            expected.extend([
                "FERRYX_QA_BARRIER_DIR",
                "FERRYX_QA_RUN_ID",
                "FERRYX_QA_FAULT",
            ]);
        }
        assert_eq!(keys, expected, "only the allowlist, empty values dropped");

        let dir = tempfile::tempdir().unwrap();
        let qa_job = GenerationJob {
            environment,
            ..job(dir.path())
        };
        let plist = qa_job.render(true);
        assert!(plist.contains("<key>EnvironmentVariables</key>\n    <dict>\n        <key>FERRYX_DATA_DIR</key>\n        <string>/qa/data</string>"));
        assert!(plist.contains("<string>/qa/run &amp; &lt;x&gt;</string>"));
        assert!(!plist.contains("secret") && !plist.contains("/usr/bin"));
        assert!(plist.contains("    </dict>\n    <key>RunAtLoad</key>\n    <true/>"));
        assert_eq!(
            plist_program(&plist),
            Some(qa_job.executable.to_str().unwrap())
        );
        // Opt-out rewriting still finds RunAtLoad after the inserted dict.
        assert!(qa_job
            .render(false)
            .contains("<key>RunAtLoad</key>\n    <false/>"));
    }

    #[test]
    fn launchctl_print_maps_to_job_states() {
        let ok = |stdout: &str| {
            Ok(LaunchctlOutput {
                success: true,
                stdout: stdout.into(),
                stderr: String::new(),
            })
        };
        let failed = |stderr: &str| {
            Ok(LaunchctlOutput {
                success: false,
                stdout: String::new(),
                stderr: stderr.into(),
            })
        };
        assert_eq!(
            job_state_from_print(failed("Could not find service \"x\" in domain")),
            JobState::NotRegistered
        );
        assert_eq!(
            job_state_from_print(ok("x = {\n\tpid = 4242\n}")),
            JobState::Running { pid: 4242 }
        );
        assert_eq!(
            job_state_from_print(ok("x = {\n\tstate = not running\n}")),
            JobState::RegisteredIdle
        );
        assert!(matches!(
            job_state_from_print(failed("Operation not permitted")),
            JobState::Unverifiable { .. }
        ));
        assert!(matches!(
            job_state_from_print(ok("\tpid = nope")),
            JobState::Unverifiable { .. }
        ));
        assert!(matches!(
            job_state_from_print(Err(io::Error::other("spawn failed"))),
            JobState::Unverifiable { .. }
        ));
    }

    #[test]
    fn absent_owner_and_unregistered_job_writes_plist_and_bootstraps_once() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        let launchctl = FakeLaunchctl::default().not_registered(&job.label);
        let outcome =
            ensure_generation_job(&launchctl, UID, &job, &OwnerState::Absent, true).unwrap();
        assert_eq!(outcome, EnsureOutcome::Bootstrapped);
        assert_eq!(
            launchctl.mutations(),
            vec![vec![
                "bootstrap".to_string(),
                format!("gui/{UID}"),
                job.plist_path.to_string_lossy().into_owned()
            ]]
        );
        assert_eq!(
            fs::read_to_string(&job.plist_path).unwrap(),
            job.render(true)
        );
    }

    #[test]
    fn registered_idle_job_with_absent_owner_gets_exactly_one_kickstart_without_k() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        let launchctl = FakeLaunchctl::default().idle(&job.label);
        let outcome =
            ensure_generation_job(&launchctl, UID, &job, &OwnerState::Absent, true).unwrap();
        assert_eq!(outcome, EnsureOutcome::Kickstarted);
        assert_eq!(
            launchctl.mutations(),
            vec![vec![
                "kickstart".to_string(),
                format!("gui/{UID}/{}", job.label)
            ]]
        );
        assert!(
            !job.plist_path.exists(),
            "a kickstart must not rewrite the plist"
        );
        assert_never_stops(&launchctl.calls());
    }

    #[test]
    fn running_job_gets_zero_launchctl_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        let launchctl = FakeLaunchctl::default().running(&job.label, 4242);
        let outcome =
            ensure_generation_job(&launchctl, UID, &job, &OwnerState::Absent, true).unwrap();
        assert_eq!(
            outcome,
            EnsureOutcome::Untouched(JobState::Running { pid: 4242 })
        );
        assert!(launchctl.mutations().is_empty());
        assert!(!job.plist_path.exists());
    }

    #[test]
    fn unverifiable_job_gets_zero_launchctl_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        let launchctl =
            FakeLaunchctl::default().with_print(&job.label, false, "", "Operation not permitted");
        let outcome =
            ensure_generation_job(&launchctl, UID, &job, &OwnerState::Absent, true).unwrap();
        assert!(matches!(
            outcome,
            EnsureOutcome::Untouched(JobState::Unverifiable { .. })
        ));
        assert!(launchctl.mutations().is_empty());
        // A print that cannot even run is unverifiable too.
        let silent = FakeLaunchctl::default();
        let outcome = ensure_generation_job(&silent, UID, &job, &OwnerState::Absent, true).unwrap();
        assert!(matches!(
            outcome,
            EnsureOutcome::Untouched(JobState::Unverifiable { .. })
        ));
        assert!(silent.mutations().is_empty());
    }

    #[test]
    fn alive_or_unknown_owner_gets_zero_launchctl_calls() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        for owner in [
            OwnerState::Alive {
                pid: 7,
                start_time: 9,
            },
            OwnerState::Unknown {
                reason: "lock held, holder unreadable".into(),
            },
        ] {
            let launchctl = FakeLaunchctl::default().idle(&job.label);
            let outcome = ensure_generation_job(&launchctl, UID, &job, &owner, true).unwrap();
            assert_eq!(outcome, EnsureOutcome::OwnerPresent);
            assert!(
                launchctl.calls().is_empty(),
                "{owner:?} must not reach launchctl"
            );
            assert!(!job.plist_path.exists());
        }
    }

    #[test]
    fn older_generation_is_never_booted_out_or_unloaded() {
        let dir = tempfile::tempdir().unwrap();
        let newest = job(dir.path());
        let old_running = generation_label(BASE, "2026.1001.1-11111111");
        let old_idle = generation_label(BASE, "2026.1005.1-22222222");
        let old_unverifiable = generation_label(BASE, "2026.1007.1-33333333");
        for label in [&old_running, &old_idle, &old_unverifiable] {
            let older = GenerationJob {
                label: label.clone(),
                executable: dir.path().join(format!("daemon-runtime/{label}/ferryx")),
                plist_path: dir.path().join(format!("{label}.plist")),
                log_dir: newest.log_dir.clone(),
                environment: Vec::new(),
            };
            fs::write(&older.plist_path, older.render(true)).unwrap();
        }
        // The legacy single job is not a generation and is left alone here.
        let legacy = dir.path().join(format!("{BASE}.plist"));
        fs::write(&legacy, "legacy").unwrap();
        register_newest_for_login(&newest).unwrap();

        let launchctl = FakeLaunchctl::default()
            .running(&old_running, 100)
            .idle(&old_idle)
            .with_print(&old_unverifiable, false, "", "Operation not permitted");
        assert!(
            retire_older_generations(&launchctl, UID, dir.path(), BASE, &newest.label).unwrap()
        );

        assert!(
            launchctl.mutations().is_empty(),
            "only launchctl print may run: {:?}",
            launchctl.calls()
        );
        assert_never_stops(&launchctl.calls());
        let running_plist =
            fs::read_to_string(dir.path().join(format!("{old_running}.plist"))).unwrap();
        assert!(
            running_plist.contains("<key>RunAtLoad</key>\n    <false/>"),
            "a running older job loses login autostart only"
        );
        assert!(
            !running_plist.contains("SuccessfulExit"),
            "KeepAlive SuccessfulExit implies RunAtLoad: {running_plist}"
        );
        assert!(running_plist.contains("<key>KeepAlive</key>\n    <false/>"));
        let unverifiable_plist =
            fs::read_to_string(dir.path().join(format!("{old_unverifiable}.plist"))).unwrap();
        assert!(unverifiable_plist.contains("<key>RunAtLoad</key>\n    <false/>"));
        assert!(
            !unverifiable_plist.contains("SuccessfulExit"),
            "{unverifiable_plist}"
        );
        assert!(
            !dir.path().join(format!("{old_idle}.plist")).exists(),
            "an idle older job's plist is deleted"
        );
        assert_eq!(
            fs::read_to_string(&newest.plist_path).unwrap(),
            newest.render(true),
            "the newest generation keeps RunAtLoad and KeepAlive"
        );
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "legacy");

        // A second run changes nothing.
        assert!(
            !retire_older_generations(&launchctl, UID, dir.path(), BASE, &newest.label).unwrap()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(format!("{old_running}.plist"))).unwrap(),
            running_plist
        );
    }

    /// Backs `supervisor`'s macOS `remove_autostart` (opt-out) as well as retirement: a disabled
    /// plist has no load-time launch condition left, whatever `RunAtLoad` it was rendered with.
    #[test]
    fn disabled_plist_has_no_load_time_launch_condition_and_rewrite_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        for run_at_load in [true, false] {
            fs::write(&job.plist_path, job.render(run_at_load)).unwrap();
            assert!(disable_login_autostart(&job.plist_path).unwrap());
            let disabled = fs::read_to_string(&job.plist_path).unwrap();
            assert!(!disabled.contains("SuccessfulExit"), "{disabled}");
            assert!(
                !disabled.contains("<true/>\n    <key>KeepAlive</key>"),
                "{disabled}"
            );
            assert!(
                disabled.contains("<key>RunAtLoad</key>\n    <false/>"),
                "{disabled}"
            );
            assert!(
                disabled.contains("<key>KeepAlive</key>\n    <false/>"),
                "{disabled}"
            );
            assert_eq!(
                plist_program(&disabled),
                Some(job.executable.to_str().unwrap())
            );
            assert!(disabled.contains("<key>AbandonProcessGroup</key>\n    <true/>"));

            assert!(!disable_login_autostart(&job.plist_path).unwrap());
            assert_eq!(
                fs::read_to_string(&job.plist_path).unwrap(),
                disabled,
                "a second rewrite keeps the same bytes"
            );
        }
        let missing = dir.path().join("missing.plist");
        assert!(!disable_login_autostart(&missing).unwrap());
        assert!(!missing.exists());
    }

    #[test]
    fn newest_generation_login_registration_calls_no_launchctl_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        assert!(register_newest_for_login(&job).unwrap());
        assert!(!register_newest_for_login(&job).unwrap());
        assert!(job.log_dir.is_dir());
    }

    /// Opted out, an Absent owner still starts through the job (bootstrap, then one plain
    /// kickstart, since a plist without load-time launch is not started by bootstrap), and the
    /// plist it leaves has no login launch condition.
    #[test]
    fn opted_out_unregistered_job_is_bootstrapped_without_login_launch_and_kickstarted_once() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        let launchctl = FakeLaunchctl::default().not_registered(&job.label);
        let outcome =
            ensure_generation_job(&launchctl, UID, &job, &OwnerState::Absent, false).unwrap();
        assert_eq!(outcome, EnsureOutcome::Bootstrapped);
        assert_eq!(
            launchctl.mutations(),
            vec![
                vec![
                    "bootstrap".to_string(),
                    format!("gui/{UID}"),
                    job.plist_path.to_string_lossy().into_owned()
                ],
                vec!["kickstart".to_string(), format!("gui/{UID}/{}", job.label)],
            ]
        );
        assert_never_stops(&launchctl.calls());
        let plist = fs::read_to_string(&job.plist_path).unwrap();
        assert!(
            plist.contains("<key>RunAtLoad</key>\n    <false/>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>KeepAlive</key>\n    <false/>"),
            "{plist}"
        );
        assert!(
            !plist.contains("SuccessfulExit"),
            "KeepAlive SuccessfulExit implies RunAtLoad: {plist}"
        );
        assert_eq!(
            plist_program(&plist),
            Some(job.executable.to_str().unwrap())
        );
        assert!(
            !disable_login_autostart(&job.plist_path).unwrap(),
            "already without login launch"
        );

        // Opting back in registers the newest generation for login again.
        assert!(register_newest_for_login(&job).unwrap());
        assert_eq!(
            fs::read_to_string(&job.plist_path).unwrap(),
            job.render(true)
        );
    }

    #[test]
    fn opted_out_launch_never_touches_a_running_unverifiable_or_owned_job() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        let idle = FakeLaunchctl::default().idle(&job.label);
        assert_eq!(
            ensure_generation_job(&idle, UID, &job, &OwnerState::Absent, false).unwrap(),
            EnsureOutcome::Kickstarted
        );
        assert_eq!(
            idle.mutations(),
            vec![vec![
                "kickstart".to_string(),
                format!("gui/{UID}/{}", job.label)
            ]]
        );
        assert!(
            !job.plist_path.exists(),
            "a kickstart must not rewrite the plist"
        );

        let running = FakeLaunchctl::default().running(&job.label, 4242);
        assert_eq!(
            ensure_generation_job(&running, UID, &job, &OwnerState::Absent, false).unwrap(),
            EnsureOutcome::Untouched(JobState::Running { pid: 4242 })
        );
        assert!(running.mutations().is_empty());
        let unverifiable =
            FakeLaunchctl::default().with_print(&job.label, false, "", "Operation not permitted");
        assert!(matches!(
            ensure_generation_job(&unverifiable, UID, &job, &OwnerState::Absent, false).unwrap(),
            EnsureOutcome::Untouched(JobState::Unverifiable { .. })
        ));
        assert!(unverifiable.mutations().is_empty());
        let owned = FakeLaunchctl::default().not_registered(&job.label);
        assert_eq!(
            ensure_generation_job(
                &owned,
                UID,
                &job,
                &OwnerState::Alive {
                    pid: 7,
                    start_time: 9
                },
                false
            )
            .unwrap(),
            EnsureOutcome::OwnerPresent
        );
        assert!(owned.calls().is_empty());
        assert!(!job.plist_path.exists());
    }

    /// Opt-out over every generation plist (and the legacy one) is a file rewrite per plist: no
    /// launchctl runs at all, so no job is unloaded, booted out or stopped.
    #[test]
    fn opt_out_disables_every_generation_and_the_legacy_plist_by_file_rewrite_only() {
        let dir = tempfile::tempdir().unwrap();
        let newest = job(dir.path());
        let older_label = generation_label(BASE, "2026.1001.1-11111111");
        let older = GenerationJob {
            label: older_label.clone(),
            executable: dir
                .path()
                .join("daemon-runtime/2026.1001.1-11111111/ferryx"),
            plist_path: dir.path().join(format!("{older_label}.plist")),
            log_dir: newest.log_dir.clone(),
            environment: Vec::new(),
        };
        register_newest_for_login(&newest).unwrap();
        fs::write(&older.plist_path, older.render(false)).unwrap();
        let legacy = dir.path().join(format!("{BASE}.plist"));
        fs::write(
            &legacy,
            super::super::generate_launchd_plist(
                BASE,
                "/Applications/Ferryx.app/Contents/MacOS/ferryx",
                &newest.log_dir,
                true,
            ),
        )
        .unwrap();

        let mut changed = Vec::new();
        for (_, path) in generation_plists(dir.path(), BASE).unwrap() {
            changed.push(disable_login_autostart(&path).unwrap());
        }
        changed.push(disable_login_autostart(&legacy).unwrap());
        assert_eq!(
            changed,
            vec![true, true, true],
            "older, newest and legacy each lose their login launch"
        );
        for path in [&older.plist_path, &newest.plist_path, &legacy] {
            let plist = fs::read_to_string(path).unwrap();
            assert!(
                plist.contains("<key>RunAtLoad</key>\n    <false/>"),
                "{plist}"
            );
            assert!(!plist.contains("SuccessfulExit"), "{plist}");
            assert!(plist.contains("<key>AbandonProcessGroup</key>\n    <true/>"));
        }
        for (_, path) in generation_plists(dir.path(), BASE).unwrap() {
            assert!(!disable_login_autostart(&path).unwrap(), "idempotent");
        }
    }

    #[test]
    fn job_executables_report_every_generation_program_for_runtime_gc() {
        let dir = tempfile::tempdir().unwrap();
        let job = job(dir.path());
        register_newest_for_login(&job).unwrap();
        fs::write(dir.path().join("unrelated.plist"), "x").unwrap();
        assert_eq!(
            job_executables(dir.path(), BASE).unwrap(),
            vec![job.executable.clone()]
        );
        fs::write(
            dir.path().join(format!("{BASE}.broken.plist")),
            "no program",
        )
        .unwrap();
        assert!(
            job_executables(dir.path(), BASE).is_err(),
            "an unreadable job must block garbage collection"
        );
    }

    #[test]
    fn launch_agents_dir_honors_the_qa_override() {
        let home = std::ffi::OsStr::new("/Users/someone");
        assert_eq!(
            launch_agents_dir(None, Some(home)),
            Some(PathBuf::from("/Users/someone/Library/LaunchAgents"))
        );
        assert_eq!(
            launch_agents_dir(Some("/qa/agents".as_ref()), Some(home)),
            Some(PathBuf::from("/qa/agents"))
        );
        assert_eq!(
            launch_agents_dir(Some("/qa/agents/x.plist".as_ref()), Some(home)),
            Some(PathBuf::from("/qa/agents"))
        );
        assert_eq!(launch_agents_dir(Some("".as_ref()), Some(home)), None);
    }

    /// The pre-rebrand `com.rorca.daemon` plist: `RunAtLoad` and an unconditional `KeepAlive`.
    fn rorca_plist(executable: &str) -> String {
        format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n    <key>Label</key>\n    <string>com.rorca.daemon</string>\n    <key>ProgramArguments</key>\n    <array>\n        <string>{executable}</string>\n        <string>--daemon</string>\n    </array>\n    <key>RunAtLoad</key>\n    <true/>\n    <key>KeepAlive</key>\n    <true/>\n</dict>\n</plist>\n"
            )
    }

    /// Both legacy labels as they were written on disk: the Ferryx single job (rendered by
    /// the same template, label `com.ferryx.daemon`) and the pre-rebrand rorca job.
    fn legacy_plists(dir: &Path) -> Vec<(String, PathBuf, String)> {
        let ferryx = super::super::generate_launchd_plist(
            super::super::PLIST_LABEL,
            "/Applications/Ferryx.app/Contents/MacOS/ferryx",
            &dir.join("logs"),
            true,
        );
        let rorca = rorca_plist("/Applications/Rorca.app/Contents/MacOS/rorca");
        vec![
            (BASE.to_string(), dir.join(format!("{BASE}.plist")), ferryx),
            (
                super::super::RORCA_PLIST_LABEL.to_string(),
                dir.join(format!("{}.plist", super::super::RORCA_PLIST_LABEL)),
                rorca,
            ),
        ]
    }

    /// Todo 14: an Alive or Unknown legacy owner keeps its job loaded and running. The plist
    /// only loses every load-time launch condition by file rewrite, with zero launchctl calls,
    /// and a second run changes nothing and calls nothing.
    #[test]
    fn legacy_job_with_alive_or_unknown_owner_only_loses_login_autostart() {
        for owner in [
            OwnerState::Alive {
                pid: 7,
                start_time: 9,
            },
            OwnerState::Unknown {
                reason: "lock held, holder unreadable".into(),
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            for (label, path, content) in legacy_plists(dir.path()) {
                fs::write(&path, &content).unwrap();
                let launchctl = FakeLaunchctl::default().running(&label, 4242);
                assert!(
                    migrate_legacy_job(&launchctl, UID, &label, &path, &owner).unwrap(),
                    "{label}"
                );
                assert!(
                    launchctl.calls().is_empty(),
                    "{owner:?} {label}: {:?}",
                    launchctl.calls()
                );
                let disabled = fs::read_to_string(&path).expect("the legacy plist stays in place");
                assert!(
                    disabled.contains("<key>RunAtLoad</key>\n    <false/>"),
                    "{disabled}"
                );
                assert!(
                    disabled.contains("<key>KeepAlive</key>\n    <false/>"),
                    "{disabled}"
                );
                assert!(
                    !disabled.contains("<true/>\n    <key>KeepAlive</key>"),
                    "{disabled}"
                );
                assert!(!disabled.contains("SuccessfulExit"), "{disabled}");
                assert!(
                    !disabled.contains("<key>KeepAlive</key>\n    <true/>"),
                    "{disabled}"
                );
                assert_eq!(plist_program(&disabled), plist_program(&content), "{label}");

                let again = FakeLaunchctl::default();
                assert!(
                    !migrate_legacy_job(&again, UID, &label, &path, &owner).unwrap(),
                    "{label}"
                );
                assert!(
                    again.calls().is_empty(),
                    "the second run issues nothing: {:?}",
                    again.calls()
                );
                assert_eq!(fs::read_to_string(&path).unwrap(), disabled, "{label}");
            }
        }
    }

    /// Todo 14: an Absent legacy owner's job is removed once (only `launchctl print` runs,
    /// never bootout/unload/kickstart), and the second run issues no call at all.
    #[test]
    fn legacy_job_with_absent_owner_is_removed_once() {
        for idle in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            for (label, path, content) in legacy_plists(dir.path()) {
                fs::write(&path, &content).unwrap();
                let launchctl = if idle {
                    FakeLaunchctl::default().idle(&label)
                } else {
                    FakeLaunchctl::default().not_registered(&label)
                };
                assert!(
                    migrate_legacy_job(&launchctl, UID, &label, &path, &OwnerState::Absent)
                        .unwrap()
                );
                assert!(!path.exists(), "{label} must be removed");
                assert!(
                    launchctl.mutations().is_empty(),
                    "only print may run: {:?}",
                    launchctl.calls()
                );
                assert_eq!(launchctl.calls().len(), 1, "{:?}", launchctl.calls());

                let again = FakeLaunchctl::default();
                assert!(
                    !migrate_legacy_job(&again, UID, &label, &path, &OwnerState::Absent).unwrap()
                );
                assert!(
                    again.calls().is_empty(),
                    "the second run issues nothing: {:?}",
                    again.calls()
                );
            }
        }
    }

    /// An Absent owner classification with a legacy job that still reports a process (or an
    /// unreadable state) never removes or stops that job; it only loses login autostart.
    #[test]
    fn legacy_job_with_a_process_is_kept_even_for_an_absent_owner() {
        let dir = tempfile::tempdir().unwrap();
        for (label, path, content) in legacy_plists(dir.path()) {
            for running in [true, false] {
                fs::write(&path, &content).unwrap();
                let launchctl = if running {
                    FakeLaunchctl::default().running(&label, 77)
                } else {
                    FakeLaunchctl::default().with_print(
                        &label,
                        false,
                        "",
                        "Operation not permitted",
                    )
                };
                assert!(
                    migrate_legacy_job(&launchctl, UID, &label, &path, &OwnerState::Absent)
                        .unwrap()
                );
                assert!(path.exists(), "{label} with a process keeps its plist");
                assert!(launchctl.mutations().is_empty(), "{:?}", launchctl.calls());
                assert!(fs::read_to_string(&path)
                    .unwrap()
                    .contains("<key>RunAtLoad</key>\n    <false/>"));
            }
        }
    }
}

#[test]
fn write_launchd_plist_reports_only_real_rewrites() {
    let dir = tempdir().unwrap();
    let plist_path = dir.path().join(format!("{PLIST_LABEL}.plist"));
    let log_dir = dir.path().join("logs");
    let exe = Path::new("/opt/ferryx/bin/ferryx");

    assert!(write_launchd_plist(exe, &log_dir, &plist_path).unwrap());
    assert!(
        log_dir.is_dir(),
        "launchd does not create a missing StandardOutPath parent, so the writer must"
    );
    assert!(
        !write_launchd_plist(exe, &log_dir, &plist_path).unwrap(),
        "an unchanged plist must not be rewritten on every GUI start"
    );
    assert!(write_launchd_plist(
        Path::new("/opt/ferryx/bin/ferryx-next"),
        &log_dir,
        &plist_path
    )
    .unwrap());
    assert!(fs::read_to_string(&plist_path)
        .unwrap()
        .contains("/opt/ferryx/bin/ferryx-next"));
}

#[test]
fn plist_path_override_wins_over_the_real_launch_agents_directory() {
    let override_path = std::ffi::OsStr::new("/tmp/fixture/com.ferryx.daemon.plist");
    let home = std::ffi::OsStr::new("/Users/someone");
    assert_eq!(
        launchd_plist_path_for(Some(override_path), Some(home)),
        Some(PathBuf::from(override_path))
    );
    assert_eq!(
        launchd_plist_path_for(None, Some(home)),
        Some(PathBuf::from(format!(
            "/Users/someone/Library/LaunchAgents/{PLIST_LABEL}.plist"
        )))
    );
    assert_eq!(launchd_plist_path_for(None, None), None);
}

#[test]
fn agent_log_directory_is_inside_the_users_own_home() {
    assert_eq!(
        launchd_log_dir_for(Some(std::ffi::OsStr::new("/Users/someone"))),
        Some(PathBuf::from("/Users/someone/Library/Logs/Ferryx"))
    );
    assert_eq!(launchd_log_dir_for(None), None);
}

#[test]
fn an_isolated_runtime_never_manages_the_real_agent() {
    assert!(agent_management_supported_for(false, false));
    assert!(!agent_management_supported_for(true, false));
    assert!(!agent_management_supported_for(false, true));
}

#[cfg(target_os = "macos")]
#[test]
fn test_uninstall_surfaces_launchctl_failure() {
    let dir = tempdir().unwrap();
    let fake_plist = dir.path().join(format!("{PLIST_LABEL}.plist"));
    fs::write(&fake_plist, "invalid plist").unwrap();

    let result = uninstall_launchd_agent_from_path(&fake_plist);
    assert!(
        result.is_err(),
        "Expected error when unloading non-loaded/invalid plist via launchctl"
    );
    let err = result.unwrap_err();
    assert!(
        err.contains("launchctl unload failed"),
        "Error message should indicate launchctl unload failed: {err}"
    );
}

/// The job's chain is the supervisor, never a bare daemon: this is the ownership claim the plan
/// makes, and it is read from the rendered document rather than assumed from the call site.
#[test]
fn the_generated_job_runs_the_supervisor_and_never_a_bare_daemon() {
    let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
    let plist = generate_launchd_plist(PLIST_LABEL, "/opt/ferryx/bin/ferryx", log_dir, true);

    assert_eq!(
        plist_program_arguments(&plist),
        Some(vec![
            "/opt/ferryx/bin/ferryx".to_string(),
            crate::daemon::crash_supervisor::SUPERVISOR_ARG.to_string()
        ]),
        "the job runs the executable with exactly the supervisor argument:\n{plist}"
    );
    assert_eq!(
        supervisor_chain_from_plist(&plist),
        Some(vec![
            crate::daemon::crash_supervisor::SUPERVISOR_ARG.to_string()
        ]),
        "the chain is the supervisor and nothing else:\n{plist}"
    );
    assert_eq!(
        plist_program_arguments(&plist).unwrap().len(),
        2,
        "a third argument would let the job decide something the supervisor owns"
    );
}

/// `launchctl print` is the only reading that proves what launchd registered: a job bootstrapped
/// from an older plist keeps that plist's arguments in memory, so the plist on disk can be right
/// while the running chain is wrong.
#[test]
fn the_running_chain_and_pid_are_read_back_from_launchctl_print() {
    // The real shape: one unquoted argument per line.
    let print = "gui/501/com.ferryx.qa.daemon.2026.1013.2-0a1b2c3d = {\n\tactive count = 1\n\tpath = /Users/someone/Library/LaunchAgents/com.ferryx.qa.daemon.plist\n\targuments = {\n\t\t/opt/ferryx/bin/ferryx\n\t\t--daemon-crash-supervisor\n\t}\n\tpid = 43392\n}\n";
    assert_eq!(
        supervisor_chain_from_print(print),
        Some(vec!["--daemon-crash-supervisor".to_string()]),
        "the running chain must be read from launchd, not from the plist"
    );
    assert_eq!(launchctl_job_pid(print), Some(43392));
    assert_eq!(
        launchctl_print_program(print).as_deref(),
        Some("/opt/ferryx/bin/ferryx"),
        "the program launchd reports must be read from launchd, not assumed"
    );
    assert_eq!(
        plist_label(&generate_launchd_plist(
            PLIST_LABEL,
            "/opt/ferryx/bin/ferryx",
            Path::new("/Users/someone/Library/Logs/Ferryx"),
            true
        )),
        Some(PLIST_LABEL.to_string())
    );
    assert_eq!(plist_label("no label here"), None);

    // A quoted argument is still one argument, not two.
    let quoted =
        "arguments = {\n\t\"/opt/ferry x/bin/ferryx\"\n\t\"--daemon-crash-supervisor\"\n}\n";
    assert_eq!(
        supervisor_chain_from_print(quoted),
        Some(vec!["--daemon-crash-supervisor".to_string()])
    );
    assert_eq!(
        plist_program_arguments(&generate_launchd_plist(
            PLIST_LABEL,
            "/opt/ferryx/bin/ferryx",
            Path::new("/Users/someone/Library/Logs/Ferryx"),
            true
        ))
        .map(|arguments| arguments.len()),
        Some(2)
    );
}

/// A chain that is *only* a bare daemon must be visible as such, so the harness can fail on it
/// instead of asserting a substring that both shapes happen to contain.
#[test]
fn a_bare_daemon_chain_is_distinguishable_from_a_supervised_one() {
    let print =
        "gui/501/label = {\n\targuments = {\n\t\t/opt/ferryx/bin/ferryx\n\t\t--daemon\n\t}\n}\n";
    let chain = supervisor_chain_from_print(print).expect("a chain");
    assert_eq!(chain, vec!["--daemon".to_string()]);
    assert!(
        !chain
            .iter()
            .any(|argument| argument == crate::daemon::crash_supervisor::SUPERVISOR_ARG),
        "a daemon-only chain must not pass a supervisor-chain assertion"
    );
    assert_eq!(launchctl_job_pid(print), None, "an idle job reports no pid");
    assert_eq!(supervisor_chain_from_print("no arguments here"), None);
    assert_eq!(plist_program_arguments("no plist here"), None);
}

/// A job written for an isolated runtime must forward that runtime: launchd hands a job no shell
/// environment, so without these entries the daemon serves the user's real runtime.
#[test]
fn a_job_environment_is_inserted_before_run_at_load_and_never_for_an_empty_list() {
    let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
    let plist = generate_launchd_plist(PLIST_LABEL, "/opt/ferryx/bin/ferryx", log_dir, true);
    assert!(
        !plist.contains("EnvironmentVariables"),
        "a production job carries no environment at all"
    );
    assert_eq!(
        with_job_environment(plist.clone(), &[]),
        plist,
        "an empty list must leave the plist byte-identical"
    );

    let isolation = vec![(
        "FERRYX_RUNTIME_DIR".to_string(),
        "/tmp/fx-a/runtime".to_string(),
    )];
    let with_env = with_job_environment(plist, &isolation);
    let env_at = with_env
        .find("<key>EnvironmentVariables</key>")
        .expect("an env dict");
    let run_at = with_env.find("<key>RunAtLoad</key>").expect("RunAtLoad");
    assert!(env_at < run_at, "the dict must land before RunAtLoad");
    assert!(
        with_env.contains("<string>/tmp/fx-a/runtime</string>"),
        "the forwarded value must be the runtime the job was written for:\n{with_env}"
    );
    assert_eq!(
        supervisor_chain_from_plist(&with_env),
        Some(vec![
            crate::daemon::crash_supervisor::SUPERVISOR_ARG.to_string()
        ]),
        "forwarding an environment must not change the chain:\n{with_env}"
    );
}
