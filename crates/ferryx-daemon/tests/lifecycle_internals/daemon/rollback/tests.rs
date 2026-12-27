use super::*;
use crate::daemon::crash_supervisor::SUPERVISOR_ARG;

fn keeper_sessions(count: usize) -> OwnershipAnswer {
    OwnershipAnswer::Known(LiveOwnership {
        keeper_owned: count,
        direct_owned: 0,
        unknown: 0,
    })
}

fn mixed() -> OwnershipAnswer {
    OwnershipAnswer::Known(LiveOwnership {
        keeper_owned: 2,
        direct_owned: 3,
        unknown: 0,
    })
}

/// A live keeper session refuses the rollback with its count in the message, and the same
/// rollback passes once that session is gone.
#[test]
fn a_keeper_session_refuses_and_its_absence_allows() {
    let refusal = decide_rollback("2026.1013.2", &keeper_sessions(1))
        .expect_err("one keeper session must refuse");
    assert_eq!(refusal.code(), ROLLBACK_REFUSED_KEEPER_SESSIONS);
    assert_eq!(refusal.keeper_session_count(), Some(1));
    assert!(refusal.to_string().contains('1'), "{refusal}");

    let decision = decide_rollback("2026.1013.2", &keeper_sessions(0))
        .expect("no keeper session means the rollback is allowed");
    assert_eq!(decision.keeper_owned, 0);
}

/// A keeper session the daemon could not adopt refuses every target, old or new: no shipped
/// manifest states which builds still service one.
#[test]
fn a_keeper_session_refuses_a_newer_target_too() {
    let refusal = decide_rollback("2027.0101.1", &keeper_sessions(3))
        .expect_err("no target is known to service a keeper session");
    assert_eq!(refusal.keeper_session_count(), Some(3));
}

/// Direct-owned sessions never block: every build services them exactly as this one does.
#[test]
fn direct_owned_sessions_alone_never_refuse() {
    let only_direct = OwnershipAnswer::Known(LiveOwnership {
        keeper_owned: 0,
        direct_owned: 5,
        unknown: 0,
    });
    let decision = decide_rollback("2026.1013.2", &only_direct).expect("allowed");
    assert_eq!(decision.direct_owned, 5);
}

/// Both ownership types at once: the refusal names the keeper count, not the total.
#[test]
fn mixed_ownership_names_the_keeper_count_not_the_total() {
    let refusal =
        decide_rollback("2026.1013.2", &mixed()).expect_err("refused while a keeper session lives");
    assert_eq!(refusal.keeper_session_count(), Some(2));
    assert!(refusal.to_string().contains("2 session(s)"), "{refusal}");
}

/// An unknown owner label fails closed: a build that cannot read the label cannot know whether the
/// keeper owns that session.
#[test]
fn an_unrecognized_owner_fails_closed() {
    let unknown = OwnershipAnswer::Known(LiveOwnership {
        keeper_owned: 0,
        direct_owned: 0,
        unknown: 1,
    });
    let refusal =
        decide_rollback("2026.1013.2", &unknown).expect_err("unknown ownership must refuse");
    assert_eq!(refusal.code(), ROLLBACK_OWNERSHIP_UNKNOWN);
}

/// An unreadable table is not an empty one.
#[test]
fn an_unreadable_ownership_table_refuses() {
    let refusal = decide_rollback(
        "2026.1013.2",
        &OwnershipAnswer::Unverified("pty-ownership.json is not JSON".to_string()),
    )
    .expect_err("unverified ownership must refuse");
    assert_eq!(refusal.code(), ROLLBACK_OWNERSHIP_UNKNOWN);
    assert!(refusal.to_string().contains("not JSON"), "{refusal}");
}

#[test]
fn a_target_that_is_not_a_version_is_refused() {
    for bad in ["", "latest", "2026.11", "-1.2.3"] {
        let refusal = decide_rollback(bad, &keeper_sessions(0)).expect_err("not a version");
        assert_eq!(refusal.code(), ROLLBACK_TARGET_UNAVAILABLE, "{bad}");
    }
}

fn stage_generation(root: &Path, key: &str) -> PathBuf {
    let dir = root.join(key);
    std::fs::create_dir_all(&dir).unwrap();
    let executable = dir.join(crate::daemon::runtime_stage::DAEMON_FILE_NAME);
    std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
    executable
}

/// A rollback resolves the newest staged generation for the version and names the plists it will
/// supersede; it writes nothing until `apply_rollback` runs.
#[test]
fn a_plan_resolves_the_newest_generation_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("daemon-runtime");
    let agents = dir.path().join("LaunchAgents");
    let logs = dir.path().join("Logs");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    let older = stage_generation(&root, "2026.1013.2-aaaaaaaa");
    let newer = stage_generation(&root, "2026.1013.2-bbbbbbbb");
    stage_generation(&root, "2026.1116.1-cccccccc");

    let paths = RollbackPaths {
        agents_dir: agents.clone(),
        log_dir: logs.clone(),
        runtime_root: root.clone(),
    };
    let plan = plan_rollback("2026.1013.2", &paths).expect("a staged generation exists");
    assert_eq!(plan.target_executable, newer);
    assert_ne!(plan.target_executable, older);
    assert!(
        plan.label.ends_with("2026.1013.2-bbbbbbbb"),
        "{}",
        plan.label
    );
    assert!(plan.superseded.is_empty());
    assert!(
        std::fs::read_dir(&agents).unwrap().next().is_none(),
        "planning must not write a plist"
    );
}

/// Applying the plan gives the target the login launch and takes it away from the others, and it
/// never touches a running daemon: only plists change.
#[test]
fn applying_a_plan_moves_the_login_launch_by_plist_rewrite_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("daemon-runtime");
    let agents = dir.path().join("LaunchAgents");
    let logs = dir.path().join("Logs");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    let old_executable = stage_generation(&root, "2026.1013.2-aaaaaaaa");
    let new_executable = stage_generation(&root, "2026.1013.2-bbbbbbbb");
    let paths = RollbackPaths {
        agents_dir: agents.clone(),
        log_dir: logs.clone(),
        runtime_root: root.clone(),
    };

    // The installed (old) generation currently owns the login launch.
    let old_label =
        crate::daemon::launchd::generation::generation_label(&label_base(), "2026.1013.2-aaaaaaaa");
    let old_plist = agents.join(format!("{old_label}.plist"));
    let old_content = crate::daemon::launchd::generate_launchd_plist(
        &old_label,
        &old_executable.to_string_lossy(),
        &logs,
        true,
    );
    std::fs::write(&old_plist, &old_content).unwrap();

    let plan = plan_rollback("2026.1013.2", &paths).expect("a staged generation exists");
    assert_eq!(plan.target_executable, new_executable);
    assert_eq!(plan.superseded, vec![old_plist.clone()]);

    assert!(apply_rollback(&plan, &paths).expect("plists are writable"));
    let installed = std::fs::read_to_string(&plan.target_plist).unwrap();
    assert!(installed.contains(&new_executable.to_string_lossy().into_owned()));
    assert!(
        installed.contains("<key>RunAtLoad</key>\n    <true/>"),
        "{installed}"
    );
    let superseded = std::fs::read_to_string(&old_plist).unwrap();
    assert!(
        !superseded.contains("<key>RunAtLoad</key>\n    <true/>"),
        "the superseded generation loses the login launch:\n{superseded}"
    );
    assert!(
        superseded.contains("<key>KeepAlive</key>\n    <false/>"),
        "it keeps no abnormal-exit keep-alive either:\n{superseded}"
    );
    assert_eq!(
        crate::daemon::launchd::supervisor_chain_from_plist(&superseded),
        Some(vec![SUPERVISOR_ARG.to_string()]),
        "losing the login launch must not drop the supervisor chain:\n{superseded}"
    );

    // Idempotent: a second apply changes nothing.
    assert!(!apply_rollback(&plan, &paths).expect("second apply"));
}

/// A rollback rewrites the job in place, so it is the one path that can silently change what
/// launchd runs. It must land on the same supervisor chain the forward install writes: a
/// downgrade to `<exe> --daemon` would drop crash supervision for every rolled-back user, and it
/// would do so invisibly, because the plist still names a plausible executable.
#[test]
fn a_rolled_back_job_still_runs_the_supervisor_and_never_a_bare_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("daemon-runtime");
    let agents = dir.path().join("LaunchAgents");
    let logs = dir.path().join("Logs");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    let old_executable = stage_generation(&root, "2026.1013.2-aaaaaaaa");
    stage_generation(&root, "2026.1116.1-cccccccc");
    let paths = RollbackPaths {
        agents_dir: agents.clone(),
        log_dir: logs.clone(),
        runtime_root: root.clone(),
    };
    let old_label =
        crate::daemon::launchd::generation::generation_label(&label_base(), "2026.1013.2-aaaaaaaa");
    let old_plist = agents.join(format!("{old_label}.plist"));
    std::fs::write(
        &old_plist,
        crate::daemon::launchd::generate_launchd_plist(
            &old_label,
            &old_executable.to_string_lossy(),
            &logs,
            true,
        ),
    )
    .unwrap();

    let plan = plan_rollback("2026.1116.1", &paths).expect("a newer generation is staged");
    apply_rollback(&plan, &paths).expect("plists are writable");

    let written = std::fs::read_to_string(&plan.target_plist).unwrap();
    let arguments = crate::daemon::launchd::plist_program_arguments(&written)
        .unwrap_or_else(|| panic!("a rolled-back job still names its program:\n{written}"));
    assert_eq!(
        arguments.len(),
        2,
        "the chain is the executable plus exactly one argument:\n{written}"
    );
    assert_eq!(
        arguments[0],
        plan.target_executable.to_string_lossy(),
        "the rolled-back executable is the one just installed:\n{written}"
    );
    assert_eq!(
        crate::daemon::launchd::supervisor_chain_from_plist(&written),
        Some(vec![SUPERVISOR_ARG.to_string()]),
        "a rollback must keep crash supervision, not downgrade the job:\n{written}"
    );
    assert!(
        !written.contains("<string>--daemon</string>"),
        "a bare daemon chain is the shape this test exists to forbid:\n{written}"
    );
    for plist in &plan.superseded {
        let superseded = std::fs::read_to_string(plist).unwrap();
        assert!(
                !superseded.contains("<key>RunAtLoad</key>\n    <true/>"),
                "the superseded generation loses the login launch, not its supervisor chain:\n{superseded}"
            );
        assert_eq!(
            crate::daemon::launchd::supervisor_chain_from_plist(&superseded),
            Some(vec![SUPERVISOR_ARG.to_string()]),
            "a disabled job keeps the chain it would run again if re-enabled:\n{superseded}"
        );
    }
}

/// A version this machine never staged is a refusal, and the refusal is the one an operator can
/// act on: install that build first.
#[test]
fn an_unstaged_target_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("daemon-runtime");
    std::fs::create_dir_all(root.join("2026.1116.1-aaaaaaaa")).unwrap();
    let paths = RollbackPaths {
        agents_dir: dir.path().join("LaunchAgents"),
        log_dir: dir.path().join("Logs"),
        runtime_root: root,
    };
    let refusal = plan_rollback("2026.1013.2", &paths).expect_err("that version was never staged");
    assert_eq!(refusal.code(), ROLLBACK_TARGET_UNAVAILABLE);
    assert!(!paths.agents_dir.exists(), "a refusal writes nothing");
}

#[test]
fn version_grammar_matches_three_numeric_components() {
    assert!(looks_like_version("2026.1116.1"));
    assert!(looks_like_version("2026.1116.1-rc.1"));
    for bad in ["", "2026", "2026.11", "v2026.1.1", "2026.11.x"] {
        assert!(!looks_like_version(bad), "{bad}");
    }
}

#[cfg(windows)]
#[test]
fn plan_rollback_finds_legacy_ferryx_exe_and_new_ferryx_daemon_exe_generations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("daemon-runtime");
    let agents = dir.path().join("LaunchAgents");
    let logs = dir.path().join("Logs");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::create_dir_all(&logs).unwrap();

    let legacy_dir = root.join("2026.1013.2-aaaaaaaa");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_exe = legacy_dir.join(crate::daemon::runtime_stage::LEGACY_WINDOWS_DAEMON_FILE_NAME);
    std::fs::write(&legacy_exe, b"legacy").unwrap();
    let current_exe = stage_generation(&root, "2026.1201.1-bbbbbbbb");

    let paths = RollbackPaths {
        agents_dir: agents,
        log_dir: logs,
        runtime_root: root,
    };
    let legacy_plan = plan_rollback("2026.1013.2", &paths).expect("legacy generation is found");
    assert_eq!(legacy_plan.target_executable, legacy_exe);
    let current_plan = plan_rollback("2026.1201.1", &paths).expect("new generation is found");
    assert_eq!(current_plan.target_executable, current_exe);
}
