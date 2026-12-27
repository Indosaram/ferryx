use super::*;
use std::collections::HashMap;

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let map: HashMap<String, OsString> = pairs
        .iter()
        .map(|(key, value)| (key.to_string(), OsString::from(value)))
        .collect();
    move |key| map.get(key).cloned()
}

#[test]
fn supervisor_is_unsupported_for_isolated_runtimes() {
    for key in ISOLATED_RUNTIME_ENV {
        let isolated = env_of(&[(key, "/tmp/ferryx-fixture")]);
        assert!(
            !supported_in(&isolated, false),
            "{key} must disable the supervisor"
        );
        assert!(
            !supported_for(true, false, isolated_runtime(&isolated), false),
            "{key} must disable the supervisor even where a backend exists"
        );
        let qa = env_of(&[
            (key, "/tmp/ferryx-fixture"),
            (SUPERVISOR_NAME_ENV, "com.ferryx.qa"),
        ]);
        assert_eq!(
            supported_in(&qa, false),
            backend::TARGET_HAS_BACKEND,
            "the QA name override re-enables the backend under {key}"
        );
    }
    let empty = env_of(&[("FERRYX_DATA_DIR", "")]);
    assert!(
        !isolated_runtime(&empty),
        "an empty override is not an isolated runtime"
    );
    assert!(
        !supported_for(true, true, false, false),
        "a dev runtime is unsupported"
    );
    assert!(supported_for(true, false, false, false));
}

#[test]
fn supervisor_is_unsupported_on_unknown_targets() {
    assert!(!supported_for(false, false, false, false));
    assert!(
        !supported_for(false, false, false, true),
        "the QA override cannot conjure a backend on a target without one"
    );
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    assert!(!supported());
}

#[test]
fn ensure_is_a_no_op_for_an_isolated_runtime() {
    let home = tempfile::tempdir().unwrap();
    let fixture = home.path().join("data");
    let env = env_of(&[
        ("HOME", home.path().to_str().unwrap()),
        ("FERRYX_DATA_DIR", fixture.to_str().unwrap()),
    ]);
    assert_eq!(
        ensure_in(&env, false, Path::new("/opt/ferryx/bin/ferryx"), true),
        Ok(false)
    );
    assert_eq!(
        ensure_in(&env, false, Path::new("/opt/ferryx/bin/ferryx"), false),
        Ok(false),
        "an isolated runtime starts nothing, opted out or not"
    );
    assert_eq!(
        std::fs::read_dir(home.path()).unwrap().count(),
        0,
        "an isolated runtime must not create any unit or log file"
    );
}

/// The opt-out is a persisted marker. It changes only login registration: the per-backend
/// tests (`launchd`, `supervisor_linux`, `supervisor_windows`) prove an opted-out start
/// still goes through the OS job and that opting out never stops a job.
#[test]
fn opt_out_marker_persists_and_clears() {
    let data = tempfile::tempdir().unwrap();
    let marker = optout_path_in(data.path());
    assert!(!user_opted_out_at(&marker));
    set_user_opt_out_at(&marker, true).unwrap();
    assert!(user_opted_out_at(&marker), "the opt-out persists as a file");
    set_user_opt_out_at(&marker, false).unwrap();
    assert!(!user_opted_out_at(&marker));
    assert_eq!(
        set_user_opt_out_at(&marker, false),
        Ok(()),
        "clearing a missing opt-out is success"
    );
}

/// The macOS job of a generation runs the staged runtime copy, never the GUI's executable in
/// the app bundle, under the per-generation label (QA override included).
#[cfg(target_os = "macos")]
#[test]
fn macos_generation_job_runs_the_staged_runtime() {
    let home = tempfile::tempdir().unwrap();
    let staged = crate::daemon::runtime_stage::StagedRuntime {
        key: "2026.1013.2-0a1b2c3d".to_string(),
        executable: home
            .path()
            .join("daemon-runtime/2026.1013.2-0a1b2c3d/Ferryx Daemon.app/Contents/MacOS/ferryx"),
    };
    let env = env_of(&[("HOME", home.path().to_str().unwrap())]);
    let job = backend::job_for(&env, &staged).unwrap();
    assert_eq!(job.label, "com.ferryx.daemon.2026.1013.2-0a1b2c3d");
    assert_eq!(
        job.plist_path,
        home.path()
            .join("Library/LaunchAgents/com.ferryx.daemon.2026.1013.2-0a1b2c3d.plist")
    );
    let rendered = job.render(true);
    assert_eq!(
        crate::daemon::launchd::generation::plist_program(&rendered),
        Some(staged.executable.to_str().unwrap())
    );
    assert!(
        !rendered.contains("/Applications/"),
        "the job must not run the app bundle"
    );

    let agents = home.path().join("qa-agents");
    let qa = env_of(&[
        ("HOME", home.path().to_str().unwrap()),
        (SUPERVISOR_NAME_ENV, "ferryx-qa-1"),
        (
            crate::daemon::launchd::PLIST_PATH_ENV,
            agents.to_str().unwrap(),
        ),
    ]);
    let job = backend::job_for(&qa, &staged).unwrap();
    assert_eq!(job.label, "ferryx-qa-1.2026.1013.2-0a1b2c3d");
    assert_eq!(
        job.plist_path,
        agents.join("ferryx-qa-1.2026.1013.2-0a1b2c3d.plist")
    );
}

/// The barrier env reaches the job daemon only through a QA-named generation plist: job_for
/// renders it into EnvironmentVariables, and the user's job (no QA name) carries none.
#[cfg(target_os = "macos")]
#[test]
fn macos_qa_job_plist_carries_the_barrier_env_to_its_daemon() {
    let home = tempfile::tempdir().unwrap();
    let staged = crate::daemon::runtime_stage::StagedRuntime {
        key: "2026.1013.2-0a1b2c3d".to_string(),
        executable: home
            .path()
            .join("daemon-runtime/2026.1013.2-0a1b2c3d/Ferryx Daemon.app/Contents/MacOS/ferryx"),
    };
    let home_str = home.path().to_str().unwrap();
    let barrier = [
        ("FERRYX_QA_BARRIER_DIR", "/qa/barrier"),
        ("FERRYX_QA_RUN_ID", "run-1"),
    ];
    let user: Vec<(&str, &str)> = [("HOME", home_str)].into_iter().chain(barrier).collect();
    let plist = backend::job_for(&env_of(&user), &staged)
        .unwrap()
        .render(true);
    assert!(!plist.contains("EnvironmentVariables") && !plist.contains("/qa/barrier"));

    let qa: Vec<(&str, &str)> = [
        ("HOME", home_str),
        (SUPERVISOR_NAME_ENV, "ferryx-qa-run-1"),
        ("FERRYX_RUNTIME_DIR", "/qa/run"),
    ]
    .into_iter()
    .chain(barrier)
    .collect();
    let plist = backend::job_for(&env_of(&qa), &staged)
        .unwrap()
        .render(true);
    let forwarded = cfg!(feature = "local-split-qa");
    for (key, value) in barrier.iter().chain([&("FERRYX_RUNTIME_DIR", "/qa/run")]) {
        let pair = format!("<key>{key}</key>\n        <string>{value}</string>");
        let expected = forwarded || !key.starts_with("FERRYX_QA_");
        assert_eq!(plist.contains(&pair), expected, "{key} in\n{plist}");
    }
}

/// The macOS legacy migration covers `com.ferryx.daemon` and the pre-rebrand
/// `com.rorca.daemon`; a QA run (name override) migrates only its own QA-named legacy job and
/// never the user's real ones.
#[cfg(target_os = "macos")]
#[test]
fn macos_legacy_jobs_cover_both_legacy_labels_and_qa_only_its_own() {
    let home = tempfile::tempdir().unwrap();
    let agents = home.path().join("Library/LaunchAgents");
    let env = env_of(&[("HOME", home.path().to_str().unwrap())]);
    assert_eq!(
        backend::legacy_jobs(&env).unwrap(),
        vec![
            (
                "com.ferryx.daemon".to_string(),
                agents.join("com.ferryx.daemon.plist")
            ),
            (
                "com.rorca.daemon".to_string(),
                agents.join("com.rorca.daemon.plist")
            ),
        ]
    );
    let qa_agents = home.path().join("qa-agents");
    let qa = env_of(&[
        ("HOME", home.path().to_str().unwrap()),
        (SUPERVISOR_NAME_ENV, "ferryx-qa-1"),
        (
            crate::daemon::launchd::PLIST_PATH_ENV,
            qa_agents.to_str().unwrap(),
        ),
    ]);
    assert_eq!(
        backend::legacy_jobs(&qa).unwrap(),
        vec![(
            "ferryx-qa-1".to_string(),
            qa_agents.join("ferryx-qa-1.plist")
        )]
    );
}

/// A handover successor registers its own staged generation for login. Its job was started
/// with no load-time launch and the predecessor's plist still has `RunAtLoad` true; afterwards
/// the successor autostarts at login and the predecessor does not, while the predecessor's
/// plist is kept because its daemon is still running (draining). Only `print` runs.
#[cfg(target_os = "macos")]
#[test]
fn macos_successor_registers_its_staged_generation_and_demotes_the_predecessor() {
    use crate::daemon::launchd::generation::{Launchctl, LaunchctlOutput};
    struct Printer(std::cell::RefCell<Vec<Vec<String>>>);
    impl Launchctl for Printer {
        fn run(&self, args: &[&str]) -> std::io::Result<LaunchctlOutput> {
            self.0
                .borrow_mut()
                .push(args.iter().map(|a| a.to_string()).collect());
            Ok(LaunchctlOutput {
                success: true,
                stdout: "state = running\n\tpid = 4242\n".to_string(),
                stderr: String::new(),
            })
        }
    }
    let home = tempfile::tempdir().unwrap();
    let env = env_of(&[("HOME", home.path().to_str().unwrap())]);
    let staged = |key: &str| crate::daemon::runtime_stage::StagedRuntime {
        key: key.to_string(),
        executable: home.path().join(format!(
            "daemon-runtime/{key}/Ferryx Daemon.app/Contents/MacOS/ferryx"
        )),
    };
    let old = backend::job_for(&env, &staged("2026.1023.3-8f33b601")).unwrap();
    let new = backend::job_for(&env, &staged("2026.1024.1-f83e7ee2")).unwrap();
    std::fs::create_dir_all(old.plist_path.parent().unwrap()).unwrap();
    std::fs::write(&old.plist_path, old.render(true)).unwrap();
    std::fs::write(&new.plist_path, new.render(false)).unwrap();
    let run_at_load = |path: &std::path::Path| {
        let content = std::fs::read_to_string(path).unwrap();
        content.contains("<key>RunAtLoad</key>\n    <true/>")
    };
    assert!(run_at_load(&old.plist_path) && !run_at_load(&new.plist_path));

    let launchctl = Printer(Default::default());
    let (changed, _, _) = backend::login_registration_with(&launchctl, 501, &env, &new).unwrap();
    assert!(changed);
    assert!(
        run_at_load(&new.plist_path),
        "the successor must autostart at the next login"
    );
    assert!(
        old.plist_path.exists(),
        "a running predecessor keeps its plist"
    );
    assert!(
        !run_at_load(&old.plist_path),
        "the predecessor must lose login autostart"
    );
    assert!(
        launchctl.0.borrow().iter().all(|call| call[0] == "print"),
        "registration never starts, stops or reloads a job"
    );
    let (again, _, _) = backend::login_registration_with(&launchctl, 501, &env, &new).unwrap();
    assert!(!again, "a second registration changes nothing");
}

/// Scripted liveness: loaded jobs by key, live processes by generation dir.
struct FakeLiveness {
    loaded: Vec<String>,
    live_dirs: Vec<PathBuf>,
}

impl GenerationLiveness for FakeLiveness {
    fn job_loaded(&self, key: &str, _dir: &Path) -> bool {
        self.loaded.iter().any(|loaded| loaded == key)
    }
    fn has_live_process(&self, dir: &Path) -> bool {
        self.live_dirs.iter().any(|live| live == dir)
    }
}

#[test]
fn retire_keeps_live_generations_and_one_previous() {
    let root = tempfile::tempdir().unwrap();
    let stage = |key: &str, staged_at: u128| {
        let dir = root.path().join(key);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::daemon::runtime_stage::STAGED_AT_FILE),
            staged_at.to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("ferryx"), "exe").unwrap();
        dir
    };
    let newer = stage("2026.1021.1-55555555", 500);
    let current = stage("2026.1020.1-44444444", 400);
    let previous = stage("2026.1015.1-33333333", 300);
    let older_loaded = stage("2026.1010.1-22222222", 200);
    let older_live_pid = stage("2026.1008.1-21212121", 150);
    let older_dead = stage("2026.1005.1-11111111", 100);
    let staging = root.path().join("2026.1022.1-66666666.tmp-1-2");
    std::fs::create_dir_all(&staging).unwrap();

    let liveness = FakeLiveness {
        loaded: vec!["2026.1010.1-22222222".to_string()],
        live_dirs: vec![older_live_pid.clone()],
    };
    let removed = prune_stale_runtime_generations(root.path(), "2026.1020.1-44444444", &liveness);
    assert_eq!(removed, vec!["2026.1005.1-11111111".to_string()]);
    assert!(
        !older_dead.exists(),
        "an older generation with no job and no process is pruned"
    );
    for kept in [
        &newer,
        &current,
        &previous,
        &older_loaded,
        &older_live_pid,
        &staging,
    ] {
        assert!(kept.exists(), "{} must be kept", kept.display());
    }

    assert!(
        prune_stale_runtime_generations(root.path(), "2026.1020.1-44444444", &liveness).is_empty(),
        "a second run removes nothing"
    );
    assert!(
        prune_stale_runtime_generations(root.path(), "2026.0101.1-00000000", &liveness).is_empty(),
        "an unknown current generation prunes nothing"
    );
    assert!(previous.exists() && older_loaded.exists() && older_live_pid.exists());
}
