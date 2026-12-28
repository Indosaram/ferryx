use super::*;
use std::collections::HashMap;
use std::ffi::OsString;

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let map: HashMap<String, OsString> = pairs
        .iter()
        .map(|(key, value)| (key.to_string(), OsString::from(value)))
        .collect();
    move |key| map.get(key).cloned()
}

#[test]
fn task_xml_runs_the_watchdog_per_user_without_elevation() {
    let arguments = task_arguments(&[
        ("FERRYX_RUNTIME_DIR".into(), r"C:\qa dir\".into()),
        (SUPERVISOR_NAME_ENV.into(), "DaemonQa".into()),
    ]);
    let xml = render_task_xml(
        "DESKTOP-1\\sook",
        r"C:\Program Files\Ferryx\ferryx.exe",
        &arguments,
    );
    for fragment in [
        "<LogonTrigger>",
        "<UserId>DESKTOP-1\\sook</UserId>",
        "<LogonType>InteractiveToken</LogonType>",
        "<RunLevel>LeastPrivilege</RunLevel>",
        "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
        "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
        "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
        "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
        r"<Command>C:\Program Files\Ferryx\ferryx.exe</Command>",
        r#"<Arguments>--daemon-supervisor --env &quot;FERRYX_RUNTIME_DIR=C:\qa dir\\&quot; --env FERRYX_DAEMON_SUPERVISOR_NAME=DaemonQa</Arguments>"#,
    ] {
        assert!(xml.contains(fragment), "missing {fragment} in\n{xml}");
    }
    assert!(
        !xml.contains("HighestAvailable"),
        "the task must never request elevation"
    );
    assert_eq!(
        task_command(&xml).as_deref(),
        Some(r"C:\Program Files\Ferryx\ferryx.exe")
    );
    let escaped = render_task_xml("u", r"C:\a&b\<x>.exe", SUPERVISOR_ARG);
    assert_eq!(task_command(&escaped).as_deref(), Some(r"C:\a&b\<x>.exe"));
    assert_eq!(
        decode_utf16_with_bom(&encode_utf16_with_bom(&xml)).as_deref(),
        Some(xml.as_str())
    );

    // The arguments must come back unchanged through the watchdog's own parser.
    assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
    assert_eq!(
        parse_supervisor_args(&[SUPERVISOR_ARG, ENV_ARG, r"FERRYX_RUNTIME_DIR=C:\qa dir\"]),
        Some(Ok(vec![(
            "FERRYX_RUNTIME_DIR".to_string(),
            r"C:\qa dir\".to_string()
        )]))
    );
    assert_eq!(parse_supervisor_args(&["--daemon"]), None);
    // QA barrier variables are forwarded only for a QA-named task, and accepted by the parser.
    let plain = env_of(&[("FERRYX_QA_BARRIER_DIR", r"C:\qa\b")]);
    assert!(forwarded_env(&plain).is_empty());
    let qa = env_of(&[
        (SUPERVISOR_NAME_ENV, "DaemonQa"),
        ("FERRYX_QA_BARRIER_DIR", r"C:\qa\b"),
        ("FERRYX_QA_RUN_ID", "r1"),
    ]);
    let keys: Vec<String> = forwarded_env(&qa).into_iter().map(|(key, _)| key).collect();
    if cfg!(feature = "local-split-qa") {
        assert_eq!(
            keys,
            [
                SUPERVISOR_NAME_ENV,
                "FERRYX_QA_BARRIER_DIR",
                "FERRYX_QA_RUN_ID"
            ]
        );
        assert!(matches!(
            parse_supervisor_args(&[SUPERVISOR_ARG, ENV_ARG, "FERRYX_QA_RUN_ID=r1"]),
            Some(Ok(_))
        ));
        // Q09 part 3: the no-control switch reaches the task's daemon only through the task.
        let off = env_of(&[
            (SUPERVISOR_NAME_ENV, "DaemonQa"),
            ("FERRYX_QA_DISABLE_CONTROL", "1"),
        ]);
        assert_eq!(
            forwarded_env(&off),
            [
                (SUPERVISOR_NAME_ENV.to_string(), "DaemonQa".to_string()),
                ("FERRYX_QA_DISABLE_CONTROL".to_string(), "1".to_string())
            ]
        );
        assert!(
            forwarded_env(&env_of(&[("FERRYX_QA_DISABLE_CONTROL", "1")])).is_empty(),
            "never into a user task"
        );
        assert!(matches!(
            parse_supervisor_args(&[SUPERVISOR_ARG, ENV_ARG, "FERRYX_QA_DISABLE_CONTROL=1"]),
            Some(Ok(_))
        ));
    } else {
        assert_eq!(keys, [SUPERVISOR_NAME_ENV]);
        assert!(matches!(
            parse_supervisor_args(&[SUPERVISOR_ARG, ENV_ARG, "FERRYX_QA_RUN_ID=r1"]),
            Some(Err(_))
        ));
    }
    assert!(matches!(
        parse_supervisor_args(&[SUPERVISOR_ARG, ENV_ARG, "PATH=x"]),
        Some(Err(_))
    ));
    assert_eq!(
        task_name(&env_of(&[(SUPERVISOR_NAME_ENV, "DaemonQa")])),
        "Ferryx\\DaemonQa"
    );
    assert_eq!(task_name(&env_of(&[])), "Ferryx\\Daemon");
}

#[test]
fn respawns_only_on_nonzero_exit() {
    let now = Instant::now();
    let mut watchdog = Watchdog::new();
    assert_eq!(
        watchdog.on_exit(10, Some(0), None, now),
        WatchdogAction::Stop
    );
    assert_eq!(
        watchdog.on_exit(10, Some(1), None, now),
        WatchdogAction::Respawn {
            after: RESPAWN_BACKOFF
        }
    );
    assert_eq!(
        watchdog.on_exit(11, None, None, now + Duration::from_secs(5)),
        WatchdogAction::Respawn {
            after: RESPAWN_BACKOFF
        },
        "an unreadable exit status is not a deliberate exit"
    );
    assert_eq!(
        watchdog.on_exit(12, Some(0), Some(12), now),
        WatchdogAction::Stop,
        "the exited process is never its own successor"
    );
}

#[test]
fn follows_successor_after_exit_zero() {
    let mut watchdog = Watchdog::new();
    let now = Instant::now();
    assert_eq!(
        watchdog.on_exit(10, Some(0), Some(20), now),
        WatchdogAction::Follow(20)
    );
    assert_eq!(
        watchdog.on_exit(20, Some(1), Some(30), now),
        WatchdogAction::Follow(30),
        "a lock-race loser exits while the winner serves; follow the winner"
    );
}

#[test]
fn backs_off_after_repeated_crashes() {
    let mut watchdog = Watchdog::new();
    let start = Instant::now();
    let mut now = start;
    for _ in 0..MAX_CRASHES_PER_WINDOW {
        assert_eq!(
            watchdog.on_exit(1, Some(1), None, now),
            WatchdogAction::Respawn {
                after: RESPAWN_BACKOFF
            }
        );
        now += RESPAWN_BACKOFF;
    }
    let WatchdogAction::Respawn { after } = watchdog.on_exit(1, Some(1), None, now) else {
        panic!("a crash is always respawned");
    };
    assert!(
        after > Duration::from_secs(50),
        "the sixth crash in a minute must wait, got {after:?}"
    );
    let restart_at = now + after;
    assert!(
        restart_at.duration_since(start) >= CRASH_WINDOW,
        "at most 5 restarts per minute"
    );
    assert_eq!(
        watchdog.on_exit(1, Some(1), None, restart_at + Duration::from_secs(120)),
        WatchdogAction::Respawn {
            after: RESPAWN_BACKOFF
        },
        "the cap resets once the window has passed"
    );
}

#[test]
fn store_installs_are_unsupported() {
    assert!(!supported_for_install(true));
    assert!(supported_for_install(false));
}

#[test]
fn task_name_is_per_generation() {
    assert_eq!(
        generation_task_name(&env_of(&[]), "2026.1018.1-ab12cd34"),
        "Ferryx\\Daemon-2026.1018.1-ab12cd34"
    );
    assert_eq!(
        generation_task_name(&env_of(&[(SUPERVISOR_NAME_ENV, "DaemonQa")]), "k"),
        "Ferryx\\DaemonQa-k"
    );
}

/// A fake Task Scheduler: records every call and answers `/Query` from a set of registered
/// task names with the definitions it was given. `state` is the invariant State every task
/// reports; `None` makes the State unreadable.
#[derive(Default)]
struct FakeScheduler {
    calls: Vec<String>,
    registered: HashMap<String, String>,
    state: Option<String>,
}

impl FakeScheduler {
    fn with_task(mut self, name: &str, xml: &str) -> Self {
        self.registered.insert(name.to_string(), xml.to_string());
        self
    }

    fn with_state(mut self, state: &str) -> Self {
        self.state = Some(state.to_string());
        self
    }

    fn mutations(&self) -> Vec<&String> {
        self.calls
            .iter()
            .filter(|call| !call.starts_with("/Query"))
            .collect()
    }
}

impl TaskScheduler for FakeScheduler {
    fn run(&mut self, args: &[&str]) -> Result<bool> {
        self.calls.push(args.join(" "));
        Ok(match args[0] {
            "/Query" => self.registered.contains_key(args[2]),
            "/Create" => {
                let xml = read_task_xml(Path::new(args[4])).expect("utf-16 task xml");
                self.registered.insert(args[2].to_string(), xml);
                true
            }
            _ => true,
        })
    }

    fn query_xml(&mut self, name: &str) -> Result<Option<String>> {
        self.calls.push(format!("/Query /TN {name} /XML"));
        Ok(self.registered.get(name).cloned())
    }

    fn task_state(&mut self, name: &str) -> Result<String> {
        self.calls.push(format!("/Query /TN {name} State"));
        self.state
            .clone()
            .ok_or_else(|| format!("Get-ScheduledTask failed for task {name}"))
    }

    fn account(&mut self) -> Result<String> {
        Ok(FAKE_ACCOUNT.to_string())
    }
}

/// The token account the fake scheduler reports; deliberately not what USERDOMAIN says.
const FAKE_ACCOUNT: &str = "DESKTOP-1LAPJMP\\sook";

/// An OpenSSH logon sets USERDOMAIN to the workgroup; the task must still name the token's
/// account, or `/Create` fails with 0x80070534 (no mapping between account names and SIDs).
#[test]
fn the_task_principal_is_the_token_account_not_userdomain() {
    let f = Fixture::new();
    let staged = f.staged("v2-00000002");
    let env = env_of(&[
        ("LOCALAPPDATA", f.local.to_str().unwrap()),
        ("USERNAME", "sook"),
        ("USERDOMAIN", "WORKGROUP"),
    ]);
    let mut scheduler = FakeScheduler::default();
    assert_eq!(
        ensure_with(&env, &staged, &mut scheduler, true, true),
        Ok(true)
    );
    let xml = &scheduler.registered["Ferryx\\Daemon-v2-00000002"];
    assert!(!xml.contains("WORKGROUP"), "{xml}");
    assert_eq!(
        xml.matches(&format!("<UserId>{}</UserId>", xml_escape(FAKE_ACCOUNT)))
            .count(),
        2,
        "logon trigger and principal: {xml}"
    );
}

/// maho-win: the token account is the one `whoami` prints, whatever USERDOMAIN says.
#[cfg(windows)]
#[test]
fn process_account_matches_whoami() {
    let output = std::process::Command::new("whoami").output().unwrap();
    let whoami = String::from_utf8_lossy(&output.stdout)
        .trim()
        .to_lowercase();
    assert_eq!(
        super::platform::process_account().unwrap().to_lowercase(),
        whoami
    );
}

struct Fixture {
    dir: tempfile::TempDir,
    local: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("LocalAppData");
        Self { dir, local }
    }

    fn env(&self) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        env_of(&[
            ("LOCALAPPDATA", self.local.to_str().unwrap()),
            ("USERNAME", "sook"),
            ("USERDOMAIN", "DESKTOP-1"),
        ])
    }

    /// A staged generation under the runtime root; the GUI executable lives elsewhere.
    fn staged(&self, key: &str) -> StagedRuntime {
        let executable = self
            .local
            .join("Ferryx")
            .join("daemon-runtime")
            .join(key)
            .join(crate::daemon::runtime_stage::WINDOWS_DAEMON_FILE_NAME);
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, key.as_bytes()).unwrap();
        StagedRuntime {
            key: key.to_string(),
            executable,
        }
    }

    /// A legacy generation staged under the pre-rename `ferryx.exe` name.
    fn staged_legacy(&self, key: &str) -> StagedRuntime {
        let executable = self
            .local
            .join("Ferryx")
            .join("daemon-runtime")
            .join(key)
            .join("ferryx.exe");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, key.as_bytes()).unwrap();
        StagedRuntime {
            key: key.to_string(),
            executable,
        }
    }

    fn gui_exe(&self) -> PathBuf {
        self.dir
            .path()
            .join("Program Files")
            .join("Ferryx")
            .join("ferryx.exe")
    }

    fn xml_path(&self, name: &str) -> PathBuf {
        self.local
            .join("Ferryx")
            .join("supervisor")
            .join(format!("{}.xml", name.replace('\\', "-")))
    }

    fn definition(&self, staged: &StagedRuntime) -> String {
        generation_definition(&self.env(), FAKE_ACCOUNT, staged)
    }
}

/// The task XML is the only channel to the watchdog (a scheduled task has no environment
/// block): the barrier env is rendered into its Arguments only for a QA-named task, and the
/// watchdog's own parser gives it back so run_daemon_supervisor sets it before spawning the
/// daemon, which inherits it.
#[test]
fn qa_task_arguments_carry_the_barrier_env_to_the_watchdog() {
    let f = Fixture::new();
    let staged = f.staged("2026.1013.2-0a1b2c3d");
    let base = [
        ("LOCALAPPDATA", f.local.to_str().unwrap()),
        ("USERNAME", "sook"),
        ("USERDOMAIN", "DESKTOP-1"),
    ];
    let barrier = [
        ("FERRYX_QA_BARRIER_DIR", r"C:\qa\barrier"),
        ("FERRYX_QA_RUN_ID", "run-1"),
    ];
    let user: Vec<(&str, &str)> = base.into_iter().chain(barrier).collect();
    assert!(!generation_definition(&env_of(&user), FAKE_ACCOUNT, &staged).contains("FERRYX_QA_"));

    let qa: Vec<(&str, &str)> = base
        .into_iter()
        .chain([(SUPERVISOR_NAME_ENV, "DaemonQa")])
        .chain(barrier)
        .collect();
    let forwarded = forwarded_env(&env_of(&qa));
    let xml = generation_definition(&env_of(&qa), FAKE_ACCOUNT, &staged);
    assert!(
        xml.contains(&xml_escape(&task_arguments(&forwarded))),
        "{xml}"
    );
    let args: Vec<String> = std::iter::once(SUPERVISOR_ARG.to_string())
        .chain(
            forwarded
                .iter()
                .flat_map(|(k, v)| [ENV_ARG.to_string(), format!("{k}={v}")]),
        )
        .collect();
    let parsed = parse_supervisor_args(&args).unwrap().unwrap();
    let keys: Vec<&str> = parsed.iter().map(|(k, _)| k.as_str()).collect();
    if cfg!(feature = "local-split-qa") {
        assert_eq!(
            keys,
            [
                SUPERVISOR_NAME_ENV,
                "FERRYX_QA_BARRIER_DIR",
                "FERRYX_QA_RUN_ID"
            ]
        );
    } else {
        assert_eq!(keys, [SUPERVISOR_NAME_ENV]);
    }
}

#[test]
fn missing_task_is_created_from_the_staged_runtime_and_run_when_absent() {
    let f = Fixture::new();
    let staged = f.staged("v2-00000002");
    let mut scheduler = FakeScheduler::default();
    assert_eq!(
        ensure_with(&f.env(), &staged, &mut scheduler, true, true),
        Ok(true)
    );
    let name = "Ferryx\\Daemon-v2-00000002";
    assert_eq!(scheduler.calls[0], format!("/Query /TN {name}"));
    assert!(
        scheduler.calls[1].starts_with(&format!("/Create /TN {name} /XML ")),
        "{:?}",
        scheduler.calls
    );
    assert!(scheduler.calls[1].ends_with(" /F"));
    assert_eq!(scheduler.calls[2], format!("/Run /TN {name}"));
    assert_eq!(scheduler.calls.len(), 3);
    let registered = &scheduler.registered[name];
    assert_eq!(
        task_command(registered).as_deref(),
        staged.executable.to_str()
    );
    assert_ne!(
        task_command(registered),
        f.gui_exe().to_str().map(str::to_owned)
    );
    assert!(registered.contains("<Arguments>--daemon-supervisor"));
    assert!(has_logon_trigger(registered));
}

#[test]
fn existing_task_with_absent_owner_is_only_run() {
    let f = Fixture::new();
    let staged = f.staged("v2-00000002");
    let name = "Ferryx\\Daemon-v2-00000002";
    let mut scheduler = FakeScheduler::default().with_task(name, "<Task/>");
    assert_eq!(
        ensure_with(&f.env(), &staged, &mut scheduler, true, true),
        Ok(true)
    );
    assert_eq!(
        scheduler.calls,
        vec![format!("/Query /TN {name}"), format!("/Run /TN {name}")]
    );
}

#[test]
fn existing_task_with_alive_or_unknown_owner_gets_zero_mutations() {
    let f = Fixture::new();
    let staged = f.staged("v2-00000002");
    let name = "Ferryx\\Daemon-v2-00000002";
    // The registered definition names an executable that no longer exists: HEAD deleted and
    // recreated such a task. Now it is left alone, because its instance may own every terminal.
    let stale = render_task_xml("u", r"C:\gone\ferryx.exe", SUPERVISOR_ARG);
    let mut scheduler = FakeScheduler::default().with_task(name, &stale);
    assert_eq!(
        ensure_with(&f.env(), &staged, &mut scheduler, false, true),
        Ok(false)
    );
    assert_eq!(scheduler.calls, vec![format!("/Query /TN {name}")]);
    assert!(scheduler.mutations().is_empty(), "{:?}", scheduler.calls);
    assert_eq!(
        scheduler.registered[name], stale,
        "the definition is untouched"
    );
}

#[test]
fn missing_task_with_alive_owner_is_created_but_never_run() {
    let f = Fixture::new();
    let staged = f.staged("v2-00000002");
    let mut scheduler = FakeScheduler::default();
    assert_eq!(
        ensure_with(&f.env(), &staged, &mut scheduler, false, true),
        Ok(false)
    );
    assert!(scheduler
        .calls
        .iter()
        .any(|call| call.starts_with("/Create")));
    assert!(
        !scheduler.calls.iter().any(|call| {
            call.starts_with("/Run") || call.starts_with("/End") || call.starts_with("/Delete")
        }),
        "{:?}",
        scheduler.calls
    );
}

#[test]
fn strip_logon_trigger_removes_only_the_trigger() {
    let xml = render_task_xml(
        "DESKTOP-1\\sook",
        r"C:\rt\k\ferryx-daemon.exe",
        SUPERVISOR_ARG,
    );
    let stripped = strip_logon_trigger(&xml);
    assert!(!has_logon_trigger(&stripped), "{stripped}");
    assert!(stripped.contains("<Triggers>\n  </Triggers>"), "{stripped}");
    assert_eq!(task_command(&stripped), task_command(&xml));
    for kept in [
        "<LogonType>InteractiveToken</LogonType>",
        "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
        "<Arguments>--daemon-supervisor</Arguments>",
    ] {
        assert!(stripped.contains(kept), "lost {kept}");
    }
    assert_eq!(strip_logon_trigger(&stripped), stripped, "idempotent");
    let crlf = xml.replace('\n', "\r\n");
    assert!(!has_logon_trigger(&strip_logon_trigger(&crlf)));
    assert_eq!(
        strip_logon_trigger("<a><LogonTrigger>unterminated"),
        "<a><LogonTrigger>unterminated",
        "a malformed definition is never truncated"
    );
}

#[test]
fn older_generation_with_alive_owner_loses_only_its_logon_trigger() {
    let f = Fixture::new();
    let old = f.staged("v1-00000001");
    let new = f.staged("v2-00000002");
    let old_name = "Ferryx\\Daemon-v1-00000001";
    let new_name = "Ferryx\\Daemon-v2-00000002";
    // The old generation was registered (and recorded) earlier and its instance is running.
    let old_definition = f.definition(&old);
    write_task_xml(&f.xml_path(old_name), &old_definition).unwrap();
    let mut scheduler = FakeScheduler::default().with_task(old_name, &old_definition);

    assert_eq!(
        register_for_login_with(&f.env(), &new, &mut scheduler),
        Ok(true)
    );

    let old_calls: Vec<&String> = scheduler
        .calls
        .iter()
        .filter(|call| call.contains(old_name))
        .collect();
    assert_eq!(old_calls.len(), 2, "{:?}", scheduler.calls);
    assert_eq!(*old_calls[0], format!("/Query /TN {old_name} /XML"));
    assert!(old_calls[1].starts_with(&format!("/Create /TN {old_name} /XML ")));
    assert!(old_calls[1].ends_with(" /F"));
    let demoted = &scheduler.registered[old_name];
    assert!(!has_logon_trigger(demoted), "{demoted}");
    assert_eq!(task_command(demoted).as_deref(), old.executable.to_str());
    assert!(
        has_logon_trigger(&scheduler.registered[new_name]),
        "the newest keeps it"
    );
    assert!(
        !scheduler.calls.iter().any(|call| {
            call.starts_with("/Run") || call.starts_with("/End") || call.starts_with("/Delete")
        }),
        "registration never runs, ends or deletes a task: {:?}",
        scheduler.calls
    );

    // A second reconcile changes nothing and re-imports nothing.
    scheduler.calls.clear();
    assert_eq!(
        register_for_login_with(&f.env(), &new, &mut scheduler),
        Ok(false)
    );
    assert!(scheduler.mutations().is_empty(), "{:?}", scheduler.calls);
}

#[test]
fn legacy_staged_generation_with_alive_owner_loses_only_its_logon_trigger() {
    let f = Fixture::new();
    let old = f.staged_legacy("v1-00000001");
    let new = f.staged("v2-00000002");
    let old_name = "Ferryx\\Daemon-v1-00000001";
    let new_name = "Ferryx\\Daemon-v2-00000002";
    let old_definition = f.definition(&old);
    write_task_xml(&f.xml_path(old_name), &old_definition).unwrap();
    let mut scheduler = FakeScheduler::default().with_task(old_name, &old_definition);

    assert_eq!(
        register_for_login_with(&f.env(), &new, &mut scheduler),
        Ok(true)
    );

    let demoted = &scheduler.registered[old_name];
    assert!(!has_logon_trigger(demoted), "{demoted}");
    assert_eq!(task_command(demoted).as_deref(), old.executable.to_str());
    assert!(demoted.contains("ferryx.exe"));
    assert!(has_logon_trigger(&scheduler.registered[new_name]));
    assert!(scheduler.registered[new_name].contains("ferryx-daemon.exe"));
}

#[test]
fn a_vanished_older_task_only_loses_its_record() {
    let f = Fixture::new();
    let old = f.staged("v1-00000001");
    let new = f.staged("v2-00000002");
    let old_name = "Ferryx\\Daemon-v1-00000001";
    write_task_xml(&f.xml_path(old_name), &f.definition(&old)).unwrap();
    let mut scheduler = FakeScheduler::default();
    register_for_login_with(&f.env(), &new, &mut scheduler).unwrap();
    assert!(!f.xml_path(old_name).exists());
    assert!(!scheduler
        .calls
        .iter()
        .any(|call| call.contains(old_name) && !call.starts_with("/Query")));
}

/// No `/Run`, `/End` or `/Delete`: opting out of autostart must never start, end or remove a
/// task whose watchdog may own every terminal.
fn assert_no_run_end_or_delete(calls: &[String]) {
    assert!(
        !calls.iter().any(|call| {
            call.starts_with("/Run") || call.starts_with("/End") || call.starts_with("/Delete")
        }),
        "{calls:?}"
    );
}

#[test]
fn strip_login_launch_removes_the_trigger_and_restart_on_failure_only() {
    let xml = render_task_xml(
        "DESKTOP-1\\sook",
        r"C:\rt\k\ferryx-daemon.exe",
        SUPERVISOR_ARG,
    );
    assert!(has_login_launch(&xml));
    let stripped = strip_login_launch(&xml);
    assert!(!has_login_launch(&stripped), "{stripped}");
    assert!(!stripped.contains("RestartOnFailure"), "{stripped}");
    assert!(!has_logon_trigger(&stripped), "{stripped}");
    assert_eq!(task_command(&stripped), task_command(&xml));
    for kept in [
        "<AllowStartOnDemand>true</AllowStartOnDemand>",
        "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
        "<Arguments>--daemon-supervisor</Arguments>",
        "<LogonType>InteractiveToken</LogonType>",
    ] {
        assert!(stripped.contains(kept), "lost {kept}");
    }
    assert_eq!(strip_login_launch(&stripped), stripped, "idempotent");
    assert!(!has_login_launch(&strip_login_launch(
        &xml.replace('\n', "\r\n")
    )));
}

#[test]
fn opt_out_strips_login_launch_from_every_generation_and_the_legacy_task_without_ending_any() {
    let f = Fixture::new();
    let old = f.staged("v1-00000001");
    let new = f.staged("v2-00000002");
    let old_name = "Ferryx\\Daemon-v1-00000001";
    let new_name = "Ferryx\\Daemon-v2-00000002";
    let legacy_name = "Ferryx\\Daemon";
    // The older generation was already demoted (no logon trigger, RestartOnFailure kept, as todo
    // 6 leaves it); the newest has its trigger; the legacy task has both. All three may be running.
    let old_definition = strip_logon_trigger(&f.definition(&old));
    let new_definition = f.definition(&new);
    let legacy_definition = render_task_xml(
        "DESKTOP-1\\sook",
        r"C:\Program Files\Ferryx\ferryx.exe",
        SUPERVISOR_ARG,
    );
    write_task_xml(&f.xml_path(old_name), &old_definition).unwrap();
    write_task_xml(&f.xml_path(new_name), &new_definition).unwrap();
    let mut scheduler = FakeScheduler::default()
        .with_task(old_name, &old_definition)
        .with_task(new_name, &new_definition)
        .with_task(legacy_name, &legacy_definition);

    assert_eq!(
        remove_login_autostart_with(&f.env(), &mut scheduler),
        Ok(true)
    );

    assert_no_run_end_or_delete(&scheduler.calls);
    for name in [old_name, new_name, legacy_name] {
        let calls: Vec<&String> = scheduler
            .calls
            .iter()
            .filter(|call| call.contains(&format!("{name} ")))
            .collect();
        assert_eq!(calls.len(), 2, "{name}: {:?}", scheduler.calls);
        assert_eq!(*calls[0], format!("/Query /TN {name} /XML"));
        assert!(
            calls[1].starts_with(&format!("/Create /TN {name} /XML ")),
            "{calls:?}"
        );
        assert!(calls[1].ends_with(" /F"), "{calls:?}");
        let registered = &scheduler.registered[name];
        assert!(!has_login_launch(registered), "{name}: {registered}");
        assert!(
            registered.contains("<AllowStartOnDemand>true</AllowStartOnDemand>"),
            "{name} must stay runnable on demand"
        );
    }
    assert_eq!(
        task_command(&scheduler.registered[old_name]).as_deref(),
        old.executable.to_str()
    );
    assert_eq!(
        task_command(&scheduler.registered[new_name]).as_deref(),
        new.executable.to_str()
    );
    for name in [old_name, new_name, legacy_name] {
        assert!(
            f.xml_path(name).exists(),
            "{name} stays recorded, so its runtime is kept"
        );
    }

    // A second opt-out reads only the records: no schtasks call at all.
    scheduler.calls.clear();
    assert_eq!(
        remove_login_autostart_with(&f.env(), &mut scheduler),
        Ok(false)
    );
    assert!(scheduler.calls.is_empty(), "{:?}", scheduler.calls);

    // Re-enabling registers the newest with its trigger again; the older generation stays demoted.
    assert_eq!(
        register_for_login_with(&f.env(), &new, &mut scheduler),
        Ok(true)
    );
    assert!(has_logon_trigger(&scheduler.registered[new_name]));
    assert!(!has_logon_trigger(&scheduler.registered[old_name]));
    assert_no_run_end_or_delete(&scheduler.calls);
}

#[test]
fn opt_out_leaves_an_unregistered_task_and_its_record_alone() {
    let f = Fixture::new();
    let old = f.staged("v1-00000001");
    let old_name = "Ferryx\\Daemon-v1-00000001";
    let definition = f.definition(&old);
    write_task_xml(&f.xml_path(old_name), &definition).unwrap();
    let mut scheduler = FakeScheduler::default();
    assert_eq!(
        remove_login_autostart_with(&f.env(), &mut scheduler),
        Ok(false)
    );
    assert!(scheduler.mutations().is_empty(), "{:?}", scheduler.calls);
    assert_eq!(
        read_task_xml(&f.xml_path(old_name)).as_deref(),
        Some(definition.as_str())
    );
}

#[test]
fn opted_out_launch_with_absent_owner_runs_the_newest_task_without_a_logon_trigger() {
    let f = Fixture::new();
    let staged = f.staged("v2-00000002");
    let name = "Ferryx\\Daemon-v2-00000002";
    let mut scheduler = FakeScheduler::default();
    assert_eq!(
        ensure_with(&f.env(), &staged, &mut scheduler, true, false),
        Ok(true)
    );
    assert_eq!(scheduler.calls.len(), 3, "{:?}", scheduler.calls);
    assert!(scheduler.calls[1].starts_with(&format!("/Create /TN {name} /XML ")));
    assert_eq!(
        scheduler.calls[2],
        format!("/Run /TN {name}"),
        "the start goes through the task, not a GUI child"
    );
    let registered = scheduler.registered[name].clone();
    assert!(!has_login_launch(&registered), "{registered}");
    assert_eq!(
        task_command(&registered).as_deref(),
        staged.executable.to_str()
    );
    assert_eq!(
        read_task_xml(&f.xml_path(name)).as_deref(),
        Some(registered.as_str())
    );

    // An existing task is only run, whatever its definition, and a second opt-out finds nothing to do.
    scheduler.calls.clear();
    assert_eq!(
        ensure_with(&f.env(), &staged, &mut scheduler, true, false),
        Ok(true)
    );
    assert_eq!(
        scheduler.calls,
        vec![format!("/Query /TN {name}"), format!("/Run /TN {name}")]
    );
    scheduler.calls.clear();
    assert_eq!(
        remove_login_autostart_with(&f.env(), &mut scheduler),
        Ok(false)
    );
    assert!(scheduler.mutations().is_empty(), "{:?}", scheduler.calls);

    // An Alive or Unknown owner is never run, opted out or not.
    let mut scheduler = FakeScheduler::default().with_task(name, &registered);
    assert_eq!(
        ensure_with(&f.env(), &staged, &mut scheduler, false, false),
        Ok(false)
    );
    assert!(scheduler.mutations().is_empty(), "{:?}", scheduler.calls);
}

#[test]
fn the_legacy_task_is_not_a_generation() {
    let f = Fixture::new();
    let new = f.staged("v2-00000002");
    write_task_xml(
        &f.xml_path("Ferryx\\Daemon"),
        "<Task><LogonTrigger/></Task>",
    )
    .unwrap();
    let mut scheduler = FakeScheduler::default().with_task("Ferryx\\Daemon", "x");
    register_for_login_with(&f.env(), &new, &mut scheduler).unwrap();
    assert!(
        !scheduler
            .calls
            .iter()
            .any(|call| call.contains("Ferryx\\Daemon ") || call.ends_with("Ferryx\\Daemon")),
        "the legacy task is the migration's (todo 14): {:?}",
        scheduler.calls
    );
}

/// The legacy single task as baseline `ensure_with` registered it: the GUI's own executable,
/// with a logon trigger, recorded as `Ferryx-Daemon.xml`.
fn install_legacy_task(f: &Fixture) -> (String, String) {
    let name = "Ferryx\\Daemon".to_string();
    let xml = render_task_xml(
        "DESKTOP-1\\sook",
        &f.gui_exe().to_string_lossy(),
        &task_arguments(&[]),
    );
    assert!(has_logon_trigger(&xml));
    write_task_xml(&f.xml_path(&name), &xml).unwrap();
    (name, xml)
}

fn assert_never_ends(calls: &[String]) {
    for call in calls {
        assert!(!call.starts_with("/End"), "forbidden schtasks call {call}");
        assert!(
            !call.starts_with("/Run"),
            "the migration never starts a task: {call}"
        );
    }
}

/// Todo 14: an Alive or Unknown legacy owner keeps its running task; the task only loses its
/// logon trigger through exactly one `/Query /XML` and one `/Create /XML /F`, with zero
/// `/End` or `/Delete`, and a second run issues no call.
#[test]
fn legacy_task_with_alive_or_unknown_owner_only_loses_its_logon_trigger() {
    let f = Fixture::new();
    let (name, xml) = install_legacy_task(&f);
    let mut scheduler = FakeScheduler::default().with_task(&name, &xml);
    assert_eq!(
        migrate_legacy_task_with(&f.env(), &mut scheduler, false),
        Ok(true)
    );
    assert_eq!(scheduler.calls.len(), 2, "{:?}", scheduler.calls);
    assert_eq!(scheduler.calls[0], format!("/Query /TN {name} /XML"));
    assert!(scheduler.calls[1].starts_with(&format!("/Create /TN {name} /XML ")));
    assert!(scheduler.calls[1].ends_with(" /F"));
    assert!(
        !scheduler
            .calls
            .iter()
            .any(|call| call.starts_with("/Delete")),
        "{:?}",
        scheduler.calls
    );
    assert_never_ends(&scheduler.calls);
    let registered = scheduler.registered.get(&name).unwrap().clone();
    assert!(!has_logon_trigger(&registered), "{registered}");
    assert_eq!(
        task_command(&registered),
        task_command(&xml),
        "only the trigger changes"
    );
    assert!(
        f.xml_path(&name).exists(),
        "the legacy task stays registered"
    );

    scheduler.calls.clear();
    assert_eq!(
        migrate_legacy_task_with(&f.env(), &mut scheduler, false),
        Ok(false)
    );
    assert!(
        scheduler.calls.is_empty(),
        "the second run issues nothing: {:?}",
        scheduler.calls
    );
}

/// Todo 14: an Absent legacy owner's `Ready` task is deleted once and its record removed; the
/// second run issues no call. A task that is already gone only loses its record.
#[test]
fn legacy_task_with_absent_owner_is_removed_once() {
    let f = Fixture::new();
    let (name, xml) = install_legacy_task(&f);
    let mut scheduler = FakeScheduler::default()
        .with_task(&name, &xml)
        .with_state("Ready");
    assert_eq!(
        migrate_legacy_task_with(&f.env(), &mut scheduler, true),
        Ok(true)
    );
    assert_eq!(
        scheduler.calls,
        vec![
            format!("/Query /TN {name}"),
            format!("/Query /TN {name} State"),
            format!("/Delete /TN {name} /F"),
        ]
    );
    assert_never_ends(&scheduler.calls);
    assert!(!f.xml_path(&name).exists());

    scheduler.calls.clear();
    assert_eq!(
        migrate_legacy_task_with(&f.env(), &mut scheduler, true),
        Ok(false)
    );
    assert!(
        scheduler.calls.is_empty(),
        "the second run issues nothing: {:?}",
        scheduler.calls
    );

    let (_, _) = install_legacy_task(&f);
    let mut gone = FakeScheduler::default();
    assert_eq!(
        migrate_legacy_task_with(&f.env(), &mut gone, true),
        Ok(true)
    );
    assert_eq!(gone.calls, vec![format!("/Query /TN {name}")]);
    assert!(!f.xml_path(&name).exists());
}

/// Todo 14: an Absent owner's legacy task whose State is not idle (`Running`, so its watchdog may
/// still respawn the daemon) or cannot be read is kept: zero `/Delete`, it only loses its logon
/// trigger, and its record stays. A second run issues no mutation.
#[test]
fn legacy_task_with_absent_owner_is_kept_while_running_or_unreadable() {
    for state in [Some("Running"), None] {
        let f = Fixture::new();
        let (name, xml) = install_legacy_task(&f);
        let mut scheduler = FakeScheduler::default().with_task(&name, &xml);
        scheduler.state = state.map(str::to_string);
        assert_eq!(
            migrate_legacy_task_with(&f.env(), &mut scheduler, true),
            Ok(true),
            "{state:?}"
        );
        assert_eq!(scheduler.calls.len(), 4, "{state:?}: {:?}", scheduler.calls);
        assert_eq!(scheduler.calls[0], format!("/Query /TN {name}"));
        assert_eq!(scheduler.calls[1], format!("/Query /TN {name} State"));
        assert_eq!(scheduler.calls[2], format!("/Query /TN {name} /XML"));
        assert!(scheduler.calls[3].starts_with(&format!("/Create /TN {name} /XML ")));
        assert!(
            !scheduler
                .calls
                .iter()
                .any(|call| call.starts_with("/Delete")),
            "{state:?}: {:?}",
            scheduler.calls
        );
        assert_never_ends(&scheduler.calls);
        let registered = scheduler.registered.get(&name).unwrap().clone();
        assert!(!has_logon_trigger(&registered), "{registered}");
        assert!(
            f.xml_path(&name).exists(),
            "the legacy task stays registered"
        );

        scheduler.calls.clear();
        assert_eq!(
            migrate_legacy_task_with(&f.env(), &mut scheduler, true),
            Ok(false)
        );
        assert!(
            scheduler.mutations().is_empty(),
            "{state:?}: {:?}",
            scheduler.calls
        );
    }
}

#[test]
fn registered_executables_cover_every_recorded_task() {
    let f = Fixture::new();
    let old = f.staged_legacy("v1-00000001");
    let new = f.staged("v2-00000002");
    write_task_xml(
        &f.xml_path("Ferryx\\Daemon-v1-00000001"),
        &f.definition(&old),
    )
    .unwrap();
    write_task_xml(
        &f.xml_path("Ferryx\\Daemon-v2-00000002"),
        &f.definition(&new),
    )
    .unwrap();
    let mut found = registered_executables(&f.env());
    found.sort();
    assert_eq!(found, vec![old.executable.clone(), new.executable.clone()]);
}

#[test]
fn watchdog_spawns_only_its_own_staged_runtime() {
    let root = Path::new(r"C:\Users\u\AppData\Local\Ferryx\daemon-runtime");
    let staged = root.join("v1-00000001").join("ferryx-daemon.exe");
    assert_eq!(staged_daemon_executable(&staged, root), Ok(staged.clone()));
    assert_eq!(generation_key_of(&staged).as_deref(), Some("v1-00000001"));
    let legacy_staged = root.join("v1-00000001").join("ferryx.exe");
    assert_eq!(
        staged_daemon_executable(&legacy_staged, root),
        Ok(legacy_staged.clone())
    );
    assert_eq!(
        generation_key_of(&legacy_staged).as_deref(),
        Some("v1-00000001")
    );
    assert!(
        staged_daemon_executable(Path::new(r"C:\Program Files\Ferryx\ferryx.exe"), root).is_err()
    );
    assert!(staged_daemon_executable(&root.join("ferryx-daemon.exe"), root).is_err());
    assert!(staged_daemon_executable(&root.join("ferryx.exe"), root).is_err());
}

#[test]
fn retirement_marker_must_name_the_exited_pid() {
    assert_eq!(
        retirement_marker_names(Some("v1-00000001"), 7),
        vec![
            "retired-v1-00000001.json".to_string(),
            "retired-7.json".to_string()
        ]
    );
    assert_eq!(
        retirement_marker_names(None, 7),
        vec!["retired-7.json".to_string()]
    );
    assert!(marker_names_pid(
        r#"{"pid":7,"reason":"control-v1 Shutdown"}"#,
        7
    ));
    assert!(
        !marker_names_pid(r#"{"pid":8}"#, 7),
        "an earlier daemon's marker"
    );
    assert!(!marker_names_pid("not json", 7));
}

#[test]
fn utf16_task_query_output_decodes() {
    let xml = "<Task><LogonTrigger/></Task>";
    assert_eq!(decode_task_xml(&encode_utf16_with_bom(xml)), xml);
    assert_eq!(decode_task_xml(&encode_utf16_with_bom(xml)[2..]), xml);
    assert_eq!(decode_task_xml(xml.as_bytes()), xml);
}

/// A scripted watchdog host: probes, successor waits and exit codes come from queues; every
/// spawn and retirement check is counted.
#[derive(Default)]
struct FakeHost {
    probes: VecDeque<Seen>,
    successors: VecDeque<Seen>,
    exits: VecDeque<Option<u32>>,
    retired_pids: Vec<u32>,
    next_pid: u32,
    spawns: u32,
    log: Vec<String>,
}

impl WatchdogHost for FakeHost {
    fn probe(&mut self) -> Seen {
        self.probes.pop_front().unwrap_or(Seen::Nothing)
    }
    fn wait_for_successor(&mut self, _exited_pid: u32) -> Seen {
        self.successors.pop_front().unwrap_or(Seen::Nothing)
    }
    fn spawn(&mut self) -> Result<u32> {
        self.spawns += 1;
        self.next_pid += 1;
        Ok(100 + self.next_pid)
    }
    fn wait(&mut self, _pid: u32) -> Result<Option<u32>> {
        Ok(self.exits.pop_front().expect("the script ran out of exits"))
    }
    fn retired(&mut self, exited_pid: u32) -> bool {
        self.retired_pids.contains(&exited_pid)
    }
    fn sleep(&mut self, _duration: Duration) {}
    fn log(&mut self, message: &str) {
        self.log.push(message.to_string());
    }
}

#[test]
fn other_version_at_start_stops_with_zero_spawns() {
    let mut host = FakeHost {
        probes: VecDeque::from([Seen::OtherVersion]),
        ..FakeHost::default()
    };
    assert_eq!(run_watchdog_with(&mut host), 0);
    assert_eq!(host.spawns, 0);

    let mut after_crash = FakeHost {
        probes: VecDeque::from([Seen::Nothing, Seen::OtherVersion]),
        exits: VecDeque::from([Some(1)]),
        ..FakeHost::default()
    };
    assert_eq!(run_watchdog_with(&mut after_crash), 0);
    assert_eq!(after_crash.spawns, 1, "only the first spawn");

    let mut after_exit_zero = FakeHost {
        successors: VecDeque::from([Seen::OtherVersion]),
        exits: VecDeque::from([Some(0)]),
        ..FakeHost::default()
    };
    assert_eq!(run_watchdog_with(&mut after_exit_zero), 0);
    assert_eq!(after_exit_zero.spawns, 1);
}

#[test]
fn exit_zero_with_retirement_marker_stops_without_waiting() {
    let mut host = FakeHost {
        exits: VecDeque::from([Some(0)]),
        retired_pids: vec![101],
        // A successor would be followed; the marker must win before any successor wait.
        successors: VecDeque::from([Seen::Owner(555)]),
        ..FakeHost::default()
    };
    assert_eq!(run_watchdog_with(&mut host), 0);
    assert_eq!(host.spawns, 1);
    assert_eq!(
        host.successors.len(),
        1,
        "no successor wait after a retirement"
    );
}

#[test]
fn exit_zero_without_marker_keeps_following_a_successor() {
    let mut host = FakeHost {
        exits: VecDeque::from([Some(0), Some(0)]),
        successors: VecDeque::from([Seen::Owner(555), Seen::Nothing]),
        ..FakeHost::default()
    };
    assert_eq!(run_watchdog_with(&mut host), 0);
    assert_eq!(host.spawns, 1, "the successor is followed, not respawned");
    assert!(
        host.log.iter().any(|line| line.contains("Follow(555)")),
        "{:?}",
        host.log
    );
}

#[test]
fn nonzero_exit_respawns_this_generation() {
    let mut host = FakeHost {
        exits: VecDeque::from([Some(3), Some(0)]),
        ..FakeHost::default()
    };
    assert_eq!(run_watchdog_with(&mut host), 0);
    assert_eq!(host.spawns, 2);
}

#[test]
fn ignore_own_pending_start_hides_only_this_process() {
    struct Probe(u32);
    impl OwnerProbe for Probe {
        fn lock_state(&self) -> LockState {
            LockState::Free
        }
        fn read_record(&self) -> std::result::Result<Option<OwnerRecord>, String> {
            Ok(None)
        }
        fn process_start_time(&self, _pid: u32) -> Option<u64> {
            None
        }
        fn endpoint(&self) -> std::result::Result<Endpoint, String> {
            Ok(Endpoint::Missing)
        }
        fn read_starting(&self) -> std::result::Result<Option<StartingRecord>, String> {
            Ok(Some(StartingRecord {
                launcher_pid: self.0,
                launcher_start_time: 1,
                generation_key: "g".to_string(),
                started_at_unix_ms: 0,
            }))
        }
        fn now_unix_ms(&self) -> u64 {
            0
        }
    }
    let own = Probe(std::process::id());
    assert_eq!(IgnoreOwnPendingStart(&own).read_starting(), Ok(None));
    let other = Probe(std::process::id().wrapping_add(1));
    assert!(IgnoreOwnPendingStart(&other)
        .read_starting()
        .unwrap()
        .is_some());
}

/// maho-win only (run with --ignored): the running instance of an older generation's task
/// survives the logon-trigger re-import, and the task still shows Running. The test creates,
/// runs, ends and deletes only its own QA-named task.
#[cfg(windows)]
#[test]
#[ignore = "drives the real Task Scheduler; run on maho-win with --ignored"]
fn real_task_instance_survives_logon_trigger_removal() {
    use super::platform::SystemScheduler;

    struct QaTask(String);
    impl Drop for QaTask {
        fn drop(&mut self) {
            let _ = SystemScheduler.run(&["/End", "/TN", &self.0]);
            let _ = SystemScheduler.run(&["/Delete", "/TN", &self.0, "/F"]);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let qa = format!("FerryxQaT6-{}", std::process::id());
    let env = env_of(&[
        ("LOCALAPPDATA", dir.path().to_str().unwrap()),
        (SUPERVISOR_NAME_ENV, qa.as_str()),
    ]);
    let name = generation_task_name(&env, "qa-old");
    // The instance reports its pid over loopback: the test waits on that signal, never polls.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        "$c = New-Object System.Net.Sockets.TcpClient('127.0.0.1', {port}); \
             $b = [Text.Encoding]::ASCII.GetBytes([string]$PID); \
             $c.GetStream().Write($b, 0, $b.Length); $c.Close(); Start-Sleep -Seconds 300"
    );
    let xml = render_task_xml(
        &super::platform::process_account().unwrap(),
        "powershell.exe",
        &format!("-NoProfile -WindowStyle Hidden -Command \"{script}\""),
    );
    let mut scheduler = SystemScheduler;
    import_definition(
        &mut scheduler,
        &name,
        &task_xml_path(&env, &name).unwrap(),
        &xml,
    )
    .unwrap();
    let _task = QaTask(name.clone());
    assert_eq!(scheduler.run(&["/Run", "/TN", &name]), Ok(true));

    let (sender, accepted) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(listener.accept().map(|(stream, _)| stream));
    });
    let mut stream = accepted
        .recv_timeout(Duration::from_secs(30))
        .expect("the QA task never connected")
        .expect("accepting the QA task's connection failed");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut stream, &mut text).expect("the QA task never sent its pid");
    let pid: u32 = text.trim().parse().expect("the QA task sent a pid");
    let started = crate::daemon::owner_admission::process_start_time(pid)
        .expect("the task instance is running");

    assert_eq!(remove_logon_trigger(&env, &mut scheduler, &name), Ok(true));

    let registered = scheduler
        .query_xml(&name)
        .unwrap()
        .expect("task still registered");
    assert!(!has_logon_trigger(&registered), "{registered}");
    assert_eq!(
        crate::daemon::owner_admission::process_start_time(pid),
        Some(started),
        "the running instance must survive the re-import"
    );
    // schtasks' Status column is localized; the MSFT_ScheduledTask State enum prints the
    // invariant name on every display language.
    let (folder, leaf) = name.rsplit_once('\\').expect("the task name has a folder");
    let state = crate::util::no_window_command("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!("(Get-ScheduledTask -TaskPath '\\{folder}\\' -TaskName '{leaf}').State"),
        ])
        .output()
        .unwrap();
    assert!(state.status.success(), "{state:?}");
    let state = String::from_utf8_lossy(&state.stdout);
    assert_eq!(state.trim(), "Running", "{state}");
}

/// The legacy logon task counts, and a task disabled in Task Scheduler starts nothing.
#[test]
fn autostart_counts_the_legacy_task_and_ignores_a_disabled_one() {
    let logon = render_task_xml("u", r"C:\ferryx.exe", SUPERVISOR_ARG);
    let names = [
        "Ferryx\\Daemon".to_string(),
        "Ferryx\\Daemon-v2-00000001".to_string(),
    ];
    let legacy = || FakeScheduler::default().with_task(&names[0], &logon);

    assert!(login_autostart_of(
        &mut legacy().with_state("Ready"),
        &names
    ));
    assert!(!login_autostart_of(
        &mut legacy().with_state("Disabled"),
        &names
    ));
    assert!(!login_autostart_of(&mut legacy(), &names));
    assert!(!login_autostart_of(
        &mut FakeScheduler::default().with_state("Ready"),
        &names
    ));
}
