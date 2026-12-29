use super::*;

#[test]
fn boot_staging_writes_hooks_and_an_initial_snapshot_but_never_replaces_one() {
    use crate::ssh::helper_runtime::agent_guard_core::{read_snapshot, GuardRuleSnapshot};
    let root = temp_root("git-guard");
    let data = root.path().join("data");
    let exe = root.path().join("bin").join("ferryx");
    let staged = stage_git_hooks_and_snapshot(&data, Some(&exe));
    let snapshot = agent_guard_snapshot_path(&data);
    assert_eq!(
        staged.guard_snapshot_path.as_deref(),
        Some(snapshot.as_path())
    );
    assert_eq!(
        staged.git_hooks_dir,
        Some(crate::daemon::git_hook_install::git_hooks_dir(&data))
    );
    assert_eq!(staged.attribution_bin.as_deref(), Some(exe.as_path()));
    let loaded = read_snapshot(&snapshot, 0);
    assert_eq!((loaded.revision, loaded.policy_degraded), (Some(1), None));

    GuardRuleSnapshot::new(7, None, Vec::new())
        .unwrap()
        .write_atomic(&snapshot)
        .unwrap();
    let again = stage_git_hooks_and_snapshot(&data, None);
    assert_eq!(
        read_snapshot(&snapshot, 0).revision,
        Some(7),
        "the owner's snapshot is kept"
    );
    assert_eq!(
        (again.git_hooks_dir, again.attribution_bin),
        (None, None),
        "no exe, no hooks"
    );
    let inputs = staged.pane_env_inputs(true);
    assert_eq!(inputs.guard_snapshot_path, Some(snapshot));
    assert!(inputs.agent_integration_enabled);
}

fn temp_root(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("ferryx-t8-{tag}-"))
        .tempdir()
        .expect("temp root")
}

fn agent_dirs(root: &Path) -> Vec<PathBuf> {
    EXTENSION_AGENTS
        .iter()
        .map(|(dir, _)| {
            let path = root.join(dir).join("agent").join("extensions");
            std::fs::create_dir_all(&path).unwrap();
            path
        })
        .collect()
}

#[test]
fn remove_deletes_files_matching_any_agent_payload() {
    let root = temp_root("remove-any");
    let dirs = agent_dirs(root.path());
    // .omo gets its own payload, .pi gets omo's (a wrong-identity install from an older
    // build), .omp gets pi's: all three are Ferryx bytes and must go.
    let payloads = [
        extension_source_for("omo").unwrap(),
        extension_source_for("omo").unwrap(),
        extension_source_for("pi").unwrap(),
    ];
    for (dir, payload) in dirs.iter().zip(payloads.iter()) {
        std::fs::write(dir.join(EXTENSION_FILE_NAME), payload).unwrap();
    }
    let report = remove_from_dirs(dirs.clone());
    assert_eq!(report.removed.len(), 3, "{report:?}");
    assert!(
        report.kept_modified.is_empty() && report.failed.is_empty(),
        "{report:?}"
    );
    for dir in &dirs {
        assert!(!dir.join(EXTENSION_FILE_NAME).exists());
        assert!(dir.is_dir(), "the extension directory itself must stay");
    }
    // A second removal finds nothing and reports nothing.
    assert_eq!(remove_from_dirs(dirs), RemovalReport::default());
}

#[test]
fn remove_keeps_user_modified_file_and_reports_path() {
    let root = temp_root("remove-kept");
    let dirs = agent_dirs(root.path());
    let edited = format!("{}\n// user edit\n", extension_source_for("omo").unwrap());
    let target = dirs[0].join(EXTENSION_FILE_NAME);
    std::fs::write(&target, &edited).unwrap();
    std::fs::write(
        dirs[1].join(EXTENSION_FILE_NAME),
        extension_source_for("pi").unwrap(),
    )
    .unwrap();

    let report = remove_from_dirs(dirs.clone());
    assert_eq!(
        report.kept_modified,
        vec![target.to_string_lossy().into_owned()]
    );
    assert_eq!(
        report.removed,
        vec![dirs[1]
            .join(EXTENSION_FILE_NAME)
            .to_string_lossy()
            .into_owned()]
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        edited,
        "a user file is never touched"
    );
}

#[test]
fn remove_never_deletes_directories() {
    let root = temp_root("remove-dirs");
    let dirs = agent_dirs(root.path());
    // A directory occupying the file name is kept and reported, with its contents intact.
    let squatter = dirs[0].join(EXTENSION_FILE_NAME);
    std::fs::create_dir(&squatter).unwrap();
    std::fs::write(
        squatter.join("inner.ts"),
        extension_source_for("omo").unwrap(),
    )
    .unwrap();
    // A missing extension directory is a no-op, not an error and not a creation.
    let absent = root.path().join("absent").join("extensions");
    let report = remove_from_dirs(vec![dirs[0].clone(), dirs[1].clone(), absent.clone()]);
    assert_eq!(
        report.kept_modified,
        vec![squatter.to_string_lossy().into_owned()]
    );
    assert!(
        report.removed.is_empty() && report.failed.is_empty(),
        "{report:?}"
    );
    assert!(squatter.join("inner.ts").is_file());
    assert!(dirs.iter().all(|dir| dir.is_dir()));
    assert!(!absent.exists());
}

#[test]
fn disabled_integration_skips_boot_install() {
    let root = temp_root("boot-install");
    let dirs: Vec<(&'static str, PathBuf)> = EXTENSION_AGENTS
        .iter()
        .zip(agent_dirs(root.path()))
        .map(|((_, agent), dir)| (*agent, dir))
        .collect();
    let off = AgentIntegration::in_memory(false);
    assert!(!install_into_dirs_if_enabled(&off, dirs.clone()));
    assert!(dirs
        .iter()
        .all(|(_, dir)| !dir.join(EXTENSION_FILE_NAME).exists()));

    let on = AgentIntegration::in_memory(true);
    assert!(install_into_dirs_if_enabled(&on, dirs.clone()));
    for (agent, dir) in &dirs {
        assert_eq!(
            std::fs::read_to_string(dir.join(EXTENSION_FILE_NAME)).unwrap(),
            extension_source_for(agent).unwrap()
        );
    }
}

fn hook_targets_in(home: &Path) -> Vec<crate::daemon::agent_hook_install::HookFileTarget> {
    let home = home.as_os_str().to_os_string();
    let targets = crate::daemon::agent_hook_install::hook_targets_with_env(move |key| {
        (key == "HOME").then(|| home.clone())
    });
    for target in &targets {
        std::fs::create_dir_all(&target.agent_dir).unwrap();
    }
    targets
}

fn plugin_dirs_in(home: &Path) -> Vec<(&'static str, PathBuf, PathBuf)> {
    let home = home.as_os_str().to_os_string();
    let dirs = plugin_dirs_with_env(move |key| (key == "HOME").then(|| home.clone()));
    for (_, agent_dir, _) in &dirs {
        std::fs::create_dir_all(agent_dir).unwrap();
    }
    dirs
}

/// Everything an install wrote for one target, whatever its shape: the hook file's text, or
/// every script in the hook directory.
fn installed_text(target: &crate::daemon::agent_hook_install::HookFileTarget) -> String {
    if target.file.is_dir() {
        let mut names: Vec<_> = std::fs::read_dir(&target.file)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        names.sort();
        return names
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect::<String>();
    }
    std::fs::read_to_string(&target.file).unwrap_or_default()
}

#[test]
fn isolated_or_dev_daemon_never_writes_hooks_into_the_real_home() {
    let real = temp_root("real-home");
    let fixture = temp_root("fixture-home");
    let (real, fixture) = (Some(real.path()), Some(fixture.path()));
    // A production daemon installs into its HOME, whatever it is.
    assert!(may_write_hooks_into_home(false, false, real, real));
    // A QA/test daemon or a debug build sharing the user's real HOME must not: its executable
    // lives under a throwaway dir, and the hooks would break once that dir is deleted.
    assert!(!may_write_hooks_into_home(false, true, real, real));
    assert!(!may_write_hooks_into_home(true, false, real, real));
    assert!(!may_write_hooks_into_home(true, true, real, real));
    // With a throwaway HOME of its own (the QA runners' setup) it still installs there.
    assert!(may_write_hooks_into_home(false, true, fixture, real));
    assert!(may_write_hooks_into_home(true, false, fixture, real));
    // When either home cannot be resolved, the isolated daemon stays out.
    assert!(!may_write_hooks_into_home(false, true, fixture, None));
    assert!(!may_write_hooks_into_home(false, true, None, real));
}

#[test]
fn disabled_integration_skips_the_hook_install() {
    let root = temp_root("hook-gate");
    let hooks = hook_targets_in(root.path());
    let plugins = plugin_dirs_in(root.path());
    let exe = root.path().join("bin").join("ferryx");
    let off = AgentIntegration::in_memory(false);
    assert!(!install_targets_if_enabled(
        &off,
        Vec::new(),
        plugins.clone(),
        &hooks,
        Some(&exe)
    ));
    assert!(hooks.iter().all(|target| !target.file.exists()));
    assert!(plugins
        .iter()
        .all(|(_, _, dir)| !dir.join(PLUGIN_FILE_NAME).exists()));

    let on = AgentIntegration::in_memory(true);
    assert!(install_targets_if_enabled(
        &on,
        Vec::new(),
        plugins.clone(),
        &hooks,
        Some(&exe)
    ));
    // Every agent's install, in whatever shape, has to end up naming the reporter command for
    // each of that agent's events.
    for target in &hooks {
        let written = installed_text(target);
        assert!(!written.is_empty(), "{} wrote nothing", target.agent);
        for event in target.events {
            let command =
                crate::daemon::agent_hook_install::hook_command(&exe, target.agent, event);
            // A JSON settings file holds the command as a JSON string: a Windows path's `\`
            // and the quotes around it are escaped there.
            let quoted = serde_json::to_string(&command).unwrap();
            let escaped = &quoted[1..quoted.len() - 1];
            assert!(
                written.contains(&command) || written.contains(escaped),
                "{} {event}: {written}",
                target.agent
            );
        }
    }
    for (_, _, dir) in &plugins {
        assert_eq!(
            std::fs::read_to_string(dir.join(PLUGIN_FILE_NAME)).unwrap(),
            PLUGIN_SOURCE
        );
    }
}

#[test]
fn removal_reports_settings_files_it_cleaned() {
    let root = temp_root("hook-remove");
    let hooks = hook_targets_in(root.path());
    let exe = root.path().join("bin").join("ferryx");
    let user = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"orca-hook"}]}]}}"#;
    std::fs::write(&hooks[0].file, user).unwrap();
    crate::daemon::agent_hook_install::install_hook_targets(&hooks, &exe);

    let mut report = RemovalReport::default();
    remove_hooks_into_report(&hooks, &mut report);
    let files: Vec<String> = hooks
        .iter()
        .flat_map(|target| {
            std::iter::once(&target.file).chain(target.skills.iter().map(|skill| &skill.path))
        })
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        report.removed, files,
        "every target and skill is cleaned: {report:?}"
    );
    assert!(
        report.failed.is_empty() && report.kept_modified.is_empty(),
        "{report:?}"
    );
    let kept: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&hooks[0].file).unwrap()).unwrap();
    assert_eq!(
        kept,
        serde_json::from_str::<serde_json::Value>(user).unwrap()
    );

    let mut again = RemovalReport::default();
    remove_hooks_into_report(&hooks, &mut again);
    assert_eq!(again, RemovalReport::default());
}

#[test]
fn the_opencode_plugin_is_installed_where_opencode_loads_it() {
    let root = temp_root("opencode-plugin");
    let dirs = plugin_dirs_in(root.path());
    let (agent, agent_dir, plugin_dir) = dirs[0].clone();
    assert_eq!(agent, "opencode");
    assert_eq!(agent_dir, root.path().join(".config").join("opencode"));
    assert_eq!(plugin_dir, agent_dir.join("plugins"));
    let target = plugin_dir.join(PLUGIN_FILE_NAME);

    // The plugin subdirectory is created on demand.
    assert!(!plugin_dir.exists());
    assert!(install_plugin_into(&agent_dir, &plugin_dir).unwrap());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), PLUGIN_SOURCE);
    assert!(
        !install_plugin_into(&agent_dir, &plugin_dir).unwrap(),
        "a reinstall is a no-op"
    );
    assert_eq!(
        std::fs::read_dir(&plugin_dir).unwrap().count(),
        1,
        "no temp file is left"
    );

    // Only the exact bytes Ferryx wrote are deleted.
    let report = remove_payload_files(vec![(
        target.clone(),
        is_ferryx_plugin as fn(&[u8]) -> bool,
    )]);
    assert_eq!(
        report.removed,
        vec![target.to_string_lossy().into_owned()],
        "{report:?}"
    );
    assert!(
        !target.exists() && plugin_dir.is_dir(),
        "the directory itself stays"
    );

    std::fs::write(&target, format!("{PLUGIN_SOURCE}// mine\n")).unwrap();
    let report = remove_payload_files(vec![(
        target.clone(),
        is_ferryx_plugin as fn(&[u8]) -> bool,
    )]);
    assert_eq!(
        report.kept_modified,
        vec![target.to_string_lossy().into_owned()],
        "{report:?}"
    );
    assert!(target.exists());
}

#[test]
fn an_opencode_install_that_is_not_there_is_skipped() {
    let root = temp_root("opencode-absent");
    let home = root.path().as_os_str().to_os_string();
    let dirs = plugin_dirs_with_env(move |key| (key == "HOME").then(|| home.clone()));
    let (_, agent_dir, plugin_dir) = &dirs[0];
    assert!(!install_plugin_into(agent_dir, plugin_dir).unwrap());
    assert!(!plugin_dir.exists());
    assert!(plugin_dirs_with_env(|_| None).is_empty());
}

#[test]
fn the_opencode_plugin_follows_the_xdg_config_home() {
    let root = temp_root("opencode-xdg");
    let xdg = root.path().join("elsewhere");
    let (home, config) = (
        root.path().as_os_str().to_os_string(),
        xdg.as_os_str().to_os_string(),
    );
    let dirs = plugin_dirs_with_env(move |key| match key {
        "HOME" => Some(home.clone()),
        "XDG_CONFIG_HOME" => Some(config.clone()),
        _ => None,
    });
    assert_eq!(dirs[0].2, xdg.join("opencode").join("plugins"));
}

/// The id the plugin publishes has to survive the daemon's resume-plan gate, exactly as the
/// reporter's does for the hook-style agents.
#[test]
fn an_opencode_provider_session_resolves_to_a_resume_plan() {
    let provider = crate::daemon::protocol::AgentProviderSession {
        launcher: None,
        key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
        id: "ses_e9d886f2bffeJp9DsEMPfnB25I".to_string(),
        transcript_path: None,
    };
    let plan = crate::terminal::shell::resolve_agent_resume_plan("opencode", &provider)
        .expect("opencode resumes by session id");
    assert_eq!(plan.program, "opencode");
    assert!(
        plan.args
            .iter()
            .any(|arg| arg == "ses_e9d886f2bffeJp9DsEMPfnB25I"),
        "{plan:?}"
    );
}

/// Runs \`env\` in a pane spawned by \`manager\` and returns everything it printed.
#[cfg(unix)]
pub(crate) async fn pane_env(manager: &crate::terminal::pty::PtyManager) -> String {
    let mut cmd = portable_pty::CommandBuilder::new("/usr/bin/env");
    // The variable must be absent because Ferryx withheld it, not because the test process
    // happened not to have it: seed it as an inherited value first.
    cmd.env(
        "FERRYX_AGENT_STATE_SOCKET",
        "/inherited/should-not-survive.sock",
    );
    let (_id, mut rx) = manager.spawn(cmd, 200, 50).expect("spawn env pane");
    let mut out = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Some(chunk) = rx.recv().await {
            out.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("env pane output ends when env exits");
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(unix)]
#[tokio::test]
async fn disabled_integration_skips_env_injection() {
    let setting = std::sync::Arc::new(AgentIntegration::in_memory(false));
    let manager = crate::terminal::pty::PtyManager::new().with_agent_integration(setting.clone());
    let env = pane_env(&manager).await;
    assert!(
        env.contains("FERRYX_SESSION_ID="),
        "the pane ran env: {env}"
    );
    assert!(!env.contains("FERRYX_AGENT_STATE_SOCKET"), "{env}");

    setting.set(true).unwrap();
    let env = pane_env(&manager).await;
    assert!(
        env.contains(&format!(
            "FERRYX_AGENT_STATE_SOCKET={}",
            crate::daemon::agent_state_socket_path()
        )),
        "{env}"
    );
}

#[test]
fn setting_file_respects_ferryx_data_dir() {
    let root = temp_root("data-dir");
    let data = root.path().join("data");
    let path = agent_integration_path_with_env(|key| {
        (key == "FERRYX_DATA_DIR").then(|| data.clone().into_os_string())
    })
    .unwrap();
    // Same directory remote-config.json lives in.
    assert_eq!(path, data.join("remote").join(AGENT_INTEGRATION_FILE_NAME));
    assert_eq!(
        path.parent().unwrap(),
        crate::remote::auth::resolve_canonical_remote_dir(|key| {
            (key == "FERRYX_DATA_DIR").then(|| data.clone().into_os_string())
        })
        .unwrap()
    );

    let setting = AgentIntegration::load(Some(path.clone()));
    assert!(setting.enabled(), "absent file means enabled");
    setting.set(false).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved, serde_json::json!({ "enabled": false }));
    assert!(
        !AgentIntegration::load(Some(path)).enabled(),
        "the opt-out survives a restart"
    );
}

#[test]
fn malformed_setting_file_defaults_to_enabled() {
    let root = temp_root("malformed");
    for body in ["", "{", "not json", "{\"enabled\":\"no\"}", "[]"] {
        let path = root.path().join("agent-integration.json");
        std::fs::write(&path, body).unwrap();
        assert!(
            AgentIntegration::load(Some(path)).enabled(),
            "{body:?} must read as enabled"
        );
    }
}

#[test]
fn userprofile_only_installs_existing_agent_extensions() {
    let root = std::env::temp_dir().join(format!("p09-home-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let result = std::panic::catch_unwind(|| {
        let expected: Vec<(&str, PathBuf)> = EXTENSION_AGENTS
            .iter()
            .map(|(dir, agent)| (*agent, root.join(dir).join("agent/extensions")))
            .chain(std::iter::once((
                "pi",
                root.join(".senpi/agent/extensions"),
            )))
            .collect();
        for (_, dir) in &expected {
            std::fs::create_dir_all(dir).unwrap();
        }
        let dirs = extension_dirs_with_env(|key| {
            (key == "USERPROFILE").then(|| root.clone().into_os_string())
        });
        assert_eq!(dirs, expected);
        for (agent, dir) in dirs {
            assert!(install_into(&dir, agent).unwrap());
            assert_eq!(
                std::fs::read_to_string(dir.join(EXTENSION_FILE_NAME)).unwrap(),
                extension_source_for(agent).unwrap(),
                "each directory must receive the payload of the agent that loads it"
            );
            assert!(!install_into(&dir, agent).unwrap());
        }
        assert!(extension_dirs_with_env(|_| None).is_empty());
    });
    std::fs::remove_dir_all(&root).unwrap();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

/// `HOME` at `home`, plus `SENPI_CODING_AGENT_DIR` when given; nothing else is visible.
fn senpi_env(home: &Path, senpi: Option<&Path>) -> impl Fn(&str) -> Option<OsString> {
    let home = home.as_os_str().to_os_string();
    let senpi = senpi.map(|dir| dir.as_os_str().to_os_string());
    move |key: &str| match key {
        "HOME" => Some(home.clone()),
        SENPI_AGENT_DIR_ENV => senpi.clone(),
        _ => None,
    }
}

#[test]
fn pi_installs_into_the_senpi_agent_dir() {
    // The measured pi is senpi; it autoloads ~/.senpi/agent/extensions (facts/local-1.md:373).
    let root = temp_root("senpi-default");
    let senpi = root.path().join(".senpi").join("agent").join("extensions");
    std::fs::create_dir_all(&senpi).unwrap();
    let dirs = extension_dirs_with_env(senpi_env(root.path(), None));
    assert!(dirs.contains(&("pi", senpi.clone())), "{dirs:?}");
    install_into_dirs(dirs);
    assert_eq!(
        std::fs::read_to_string(senpi.join(EXTENSION_FILE_NAME)).unwrap(),
        extension_source_for("pi").unwrap()
    );
    // Only directories that exist are installed into: no other agent home was created.
    assert!(!root.path().join(".pi").exists() && !root.path().join(".omo").exists());
}

#[test]
fn pi_honours_senpi_coding_agent_dir() {
    let root = temp_root("senpi-env");
    let custom = root.path().join("custom-agent");
    let target = custom.join("extensions");
    std::fs::create_dir_all(&target).unwrap();
    let default_dir = root.path().join(".senpi").join("agent").join("extensions");
    std::fs::create_dir_all(&default_dir).unwrap();
    let dirs = extension_dirs_with_env(senpi_env(root.path(), Some(&custom)));
    assert!(dirs.contains(&("pi", target.clone())), "{dirs:?}");
    assert!(
        !dirs.iter().any(|(_, dir)| *dir == default_dir),
        "the override replaces ~/.senpi/agent"
    );
    install_into_dirs(dirs);
    assert_eq!(
        std::fs::read_to_string(target.join(EXTENSION_FILE_NAME)).unwrap(),
        extension_source_for("pi").unwrap()
    );
    assert!(!default_dir.join(EXTENSION_FILE_NAME).exists());
    // An empty value is no override.
    let empty = extension_dirs_with_env(senpi_env(root.path(), Some(Path::new(""))));
    assert!(empty.contains(&("pi", default_dir)), "{empty:?}");
}

#[test]
fn upstream_pi_and_senpi_are_both_installed() {
    let root = temp_root("senpi-and-pi");
    let upstream = root.path().join(".pi").join("agent").join("extensions");
    let senpi = root.path().join(".senpi").join("agent").join("extensions");
    for dir in [&upstream, &senpi] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let dirs = extension_dirs_with_env(senpi_env(root.path(), None));
    assert!(
        dirs.contains(&("pi", upstream.clone())) && dirs.contains(&("pi", senpi.clone())),
        "{dirs:?}"
    );
    install_into_dirs(dirs);
    for dir in [&upstream, &senpi] {
        assert_eq!(
            std::fs::read_to_string(dir.join(EXTENSION_FILE_NAME)).unwrap(),
            extension_source_for("pi").unwrap(),
            "{}",
            dir.display()
        );
    }
}

#[test]
fn omo_and_pi_sharing_one_dir_install_once_and_resolve_identity_at_runtime() {
    let root = temp_root("senpi-shared");
    let omo = root.path().join(".omo").join("agent");
    std::fs::create_dir_all(omo.join("extensions")).unwrap();
    // Without the override senpi has its own directory.
    let separate = extension_dirs_with_env(senpi_env(root.path(), None));
    assert_eq!(separate.len(), EXTENSION_AGENTS.len() + 1, "{separate:?}");
    // omo's launcher exports SENPI_CODING_AGENT_DIR=~/.omo/agent, so a pi started there loads
    // omo's directory: it is listed once, under omo, and never rewritten per boot.
    let shared = extension_dirs_with_env(senpi_env(root.path(), Some(&omo)));
    let hits: Vec<_> = shared
        .iter()
        .filter(|(_, dir)| same_dir(dir, &omo.join("extensions")))
        .collect();
    assert_eq!(hits, vec![&("omo", omo.join("extensions"))], "{shared:?}");
    assert_eq!(shared.len(), EXTENSION_AGENTS.len(), "{shared:?}");
    install_into_dirs(shared.clone());
    let target = omo.join("extensions").join(EXTENSION_FILE_NAME);
    let written = std::fs::read(&target).unwrap();
    install_into_dirs(shared);
    assert_eq!(
        std::fs::read(&target).unwrap(),
        written,
        "a second boot leaves the file alone"
    );
    // The file in the shared directory decides omo versus pi from its own process, so either
    // declared payload reports the pane's real agent (ui/src/lib/agentStateExtension.test.ts).
    for agent in ["omo", "pi"] {
        let source = extension_source_for(agent).unwrap();
        assert!(source.contains("agent: reportedAgentId()"), "{agent}");
        assert!(source.contains("omo-ai[\\\\/]plugin"), "{agent}");
    }
}

#[test]
fn removal_covers_the_senpi_dir_byte_exactly() {
    let root = temp_root("senpi-remove");
    let senpi = root.path().join(".senpi").join("agent").join("extensions");
    let upstream = root.path().join(".pi").join("agent").join("extensions");
    for dir in [&senpi, &upstream] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let dirs = extension_dirs_with_env(senpi_env(root.path(), None));
    install_into_dirs(dirs.clone());
    // A stale omo-identity file in the senpi dir is still Ferryx's; a user edit is not.
    std::fs::write(
        senpi.join(EXTENSION_FILE_NAME),
        extension_source_for("omo").unwrap(),
    )
    .unwrap();
    let edited = format!("{}// mine\n", extension_source_for("pi").unwrap());
    std::fs::write(upstream.join(EXTENSION_FILE_NAME), &edited).unwrap();
    let report = remove_from_dirs(dirs.into_iter().map(|(_, dir)| dir));
    assert_eq!(
        report.removed,
        vec![senpi
            .join(EXTENSION_FILE_NAME)
            .to_string_lossy()
            .into_owned()],
        "{report:?}"
    );
    assert_eq!(
        report.kept_modified,
        vec![upstream
            .join(EXTENSION_FILE_NAME)
            .to_string_lossy()
            .into_owned()]
    );
    assert!(senpi.is_dir());
    assert_eq!(
        std::fs::read_to_string(upstream.join(EXTENSION_FILE_NAME)).unwrap(),
        edited
    );
}
