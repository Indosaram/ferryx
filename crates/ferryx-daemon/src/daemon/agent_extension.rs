//! Installs the Ferryx agent-state extension into agents that expose a lifecycle extension API.
//!
//! Agents that report their own state are authoritative, so this integration replaces screen
//! inference for those sessions. The file is owned by Ferryx: it is rewritten whenever the bundled
//! version changes, and left untouched otherwise so an unchanged install costs no disk writes.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub use ferryx_scope::agent_extension::{
    agent_guard_snapshot_path, extension_source_for, AGENT_GUARD_SNAPSHOT_FILE_NAME,
    AGENT_INTEGRATION_FILE_NAME, BASE_AGENT_ID, EXTENSION_AGENTS, EXTENSION_FILE_NAME,
    EXTENSION_SOURCE, PLUGIN_AGENTS, PLUGIN_FILE_NAME, PLUGIN_SOURCE, SENPI_AGENT_DIR_ENV,
};

#[derive(Debug, Serialize, Deserialize)]
struct PersistedAgentIntegration {
    enabled: bool,
}

/// Whether Ferryx installs its agent-state extension and exposes the agent-state endpoint to new
/// panes. The daemon owns one instance; every pane it spawns reads the in-memory flag, so a change
/// applies to the next pane without a restart.
#[derive(Debug)]
pub struct AgentIntegration {
    enabled: AtomicBool,
    path: Option<PathBuf>,
    write_lock: std::sync::Mutex<()>,
}

impl AgentIntegration {
    /// An unpersisted setting, used where no daemon-owned setting exists.
    pub fn in_memory(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            path: None,
            write_lock: std::sync::Mutex::new(()),
        }
    }

    /// Loads the setting from \`path\`. An absent, unreadable or malformed file means enabled: the
    /// integration is on by default and only an explicit, readable opt-out turns it off.
    pub fn load(path: Option<PathBuf>) -> Self {
        let enabled = path.as_deref().is_none_or(read_enabled);
        Self {
            enabled: AtomicBool::new(enabled),
            path,
            write_lock: std::sync::Mutex::new(()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Persists \`enabled\` and then publishes it in memory. A failed write leaves both unchanged,
    /// so the flag never disagrees with what the next boot will read. Blocking: performs disk I/O.
    pub fn set(&self, enabled: bool) -> std::io::Result<()> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(path) = self.path.as_deref() {
            crate::remote::auth::write_private_json(path, &PersistedAgentIntegration { enabled })?;
        }
        self.enabled.store(enabled, Ordering::Release);
        Ok(())
    }
}

fn read_enabled(path: &Path) -> bool {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Unreadable agent integration setting; keeping it enabled");
            return true;
        }
    };
    match serde_json::from_slice::<PersistedAgentIntegration>(&bytes) {
        Ok(setting) => setting.enabled,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Malformed agent integration setting; keeping it enabled");
            true
        }
    }
}

/// The setting file path for the current environment: the same \`<data>/remote\` directory that
/// holds \`remote-config.json\`, so \`FERRYX_DATA_DIR\` relocates both together.
pub fn agent_integration_path() -> Option<PathBuf> {
    agent_integration_path_with_env(|key| std::env::var_os(key))
}

pub fn agent_integration_path_with_env(
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    crate::remote::auth::resolve_canonical_remote_dir(lookup)
        .map(|dir| dir.join(AGENT_INTEGRATION_FILE_NAME))
}

/// Extension directories of agents that share the same lifecycle extension API.
fn extension_dirs() -> Vec<(&'static str, PathBuf)> {
    extension_dirs_with_env(|key| std::env::var_os(key))
}

/// The gate directory and the plugin directory of each plugin-style agent.
fn plugin_dirs() -> Vec<(&'static str, PathBuf, PathBuf)> {
    plugin_dirs_with_env(|key| std::env::var_os(key))
}

pub fn plugin_dirs_with_env(
    get_env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, PathBuf, PathBuf)> {
    let Some(home) = get_env("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| get_env("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
    else {
        return Vec::new();
    };
    let config_home = get_env("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    PLUGIN_AGENTS
        .iter()
        .map(|(agent, dir, plugins)| {
            let agent_dir = config_home.join(dir);
            let plugin_dir = agent_dir.join(plugins);
            (*agent, agent_dir, plugin_dir)
        })
        .collect()
}

/// Writes the plugin where the agent loads it from. The plugin subdirectory is created on demand,
/// because an opencode install that has never had a plugin does not have one.
pub fn install_plugin_into(agent_dir: &Path, plugin_dir: &Path) -> std::io::Result<bool> {
    if !agent_dir.is_dir() {
        return Ok(false);
    }
    let target = plugin_dir.join(PLUGIN_FILE_NAME);
    if let Ok(existing) = std::fs::read_to_string(&target) {
        if existing == PLUGIN_SOURCE {
            return Ok(false);
        }
    }
    std::fs::create_dir_all(plugin_dir)?;
    let tmp = plugin_dir.join(format!(".{PLUGIN_FILE_NAME}.tmp"));
    std::fs::write(&tmp, PLUGIN_SOURCE)?;
    std::fs::rename(&tmp, &target)?;
    Ok(true)
}

fn install_plugin_dirs(dirs: Vec<(&'static str, PathBuf, PathBuf)>) {
    for (agent, agent_dir, plugin_dir) in dirs {
        match install_plugin_into(&agent_dir, &plugin_dir) {
            Ok(true) => {
                tracing::info!(agent, dir = %plugin_dir.display(), "Installed Ferryx agent state plugin")
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(agent, dir = %plugin_dir.display(), %error, "Failed to install Ferryx agent state plugin")
            }
        }
    }
}

pub fn extension_dirs_with_env(
    get_env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, PathBuf)> {
    let Some(home) = get_env("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| get_env("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
    else {
        return Vec::new();
    };
    EXTENSION_AGENTS
        .iter()
        .map(|(dir, agent)| (*agent, home.join(dir).join("agent").join("extensions")))
        .chain(std::iter::once((
            "pi",
            senpi_extension_dir(&home, &get_env),
        )))
        // omo's launcher points SENPI_CODING_AGENT_DIR at ~/.omo/agent, so senpi's directory can
        // be one already listed. A directory is installed once: the payload tells omo from pi at
        // runtime (`reportedAgentId` in the extension), and two declared identities for one file
        // would rewrite it on every boot.
        .fold(
            Vec::new(),
            |mut dirs: Vec<(&'static str, PathBuf)>, (agent, dir)| {
                if !dirs.iter().any(|(_, listed)| same_dir(listed, &dir)) {
                    dirs.push((agent, dir));
                }
                dirs
            },
        )
}

fn senpi_extension_dir(home: &Path, get_env: &impl Fn(&str) -> Option<OsString>) -> PathBuf {
    get_env(SENPI_AGENT_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".senpi").join("agent"))
        .join("extensions")
}

pub fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

pub fn install_into(dir: &Path, agent: &str) -> std::io::Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let Some(source) = extension_source_for(agent) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the bundled extension no longer declares its agent identity",
        ));
    };
    let target = dir.join(EXTENSION_FILE_NAME);
    if let Ok(existing) = std::fs::read_to_string(&target) {
        if existing == source {
            return Ok(false);
        }
    }
    let tmp = dir.join(format!(".{EXTENSION_FILE_NAME}.tmp"));
    std::fs::write(&tmp, &source)?;
    std::fs::rename(&tmp, &target)?;
    Ok(true)
}

pub fn install_agent_state_extension() {
    install_into_dirs(extension_dirs());
    install_plugin_dirs(plugin_dirs());
}

/// The daemon's boot install: skipped entirely while the integration is turned off.
pub fn install_agent_state_extension_if_enabled(setting: &AgentIntegration) -> bool {
    // The hook command names this executable: the daemon's own staged copy, which carries the
    // `agent-hook` reporter. Without a resolvable path only the hook install is skipped.
    let exe = std::env::current_exe().ok();
    let hooks = crate::daemon::agent_hook_install::hook_targets();
    if !may_write_hooks_into_home(
        crate::daemon::server::is_dev_runtime(),
        isolated_runtime_from_env(),
        home_from_env().as_deref(),
        account_home().as_deref(),
    ) {
        // Every hook command names this executable. A debug build or a QA/test daemon (any
        // runtime-dir override) runs from a throwaway path, usually under a temp dir that is
        // deleted after the run; writing that path into the user's real agent configs leaves
        // every later agent session failing its hooks with `No such file or directory`.
        tracing::info!(
            "Isolated or dev daemon with the user's real HOME; leaving the agent configs there alone"
        );
        return install_targets_if_enabled(setting, Vec::new(), Vec::new(), &[], None);
    }
    install_targets_if_enabled(
        setting,
        extension_dirs(),
        plugin_dirs(),
        &hooks,
        exe.as_deref(),
    )
}

/// Runs `install` (this build's integrations) once no pane runs an agent. A handover successor
/// adopts running agents, which reload whatever changes in the folders they watch, and a message
/// typed during that reload is lost; so it installs only when none would see the change, and new
/// panes get this build's reporter from then on. `agent_runs` says whether one runs now;
/// `changed` yields when that may have changed (a pane or its agent went), and its end gives up.
pub async fn install_once_no_agent_runs(
    agent_runs: impl Fn() -> bool,
    mut changed: tokio::sync::mpsc::Receiver<()>,
    install: impl FnOnce(),
) {
    loop {
        if !agent_runs() {
            install();
            return;
        }
        if changed.recv().await.is_none() {
            return;
        }
    }
}

/// What the daemon staged at boot for its panes' git guard and commit attribution. Each field
/// is absent when that piece could not be staged; a pane then runs without it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitGuardStaging {
    pub guard_snapshot_path: Option<PathBuf>,
    pub git_hooks_dir: Option<PathBuf>,
    pub git_shim_dir: Option<PathBuf>,
    pub real_git_path: Option<PathBuf>,
    pub attribution_bin: Option<PathBuf>,
}

impl GitGuardStaging {
    /// The pane environment inputs these staged paths produce.
    pub fn pane_env_inputs(
        &self,
        agent_integration_enabled: bool,
    ) -> crate::terminal::spawn_env::PaneEnvInputs {
        crate::terminal::spawn_env::PaneEnvInputs {
            agent_integration_enabled,
            resolved_account_home: None,
            guard_snapshot_path: self.guard_snapshot_path.clone(),
            git_shim_dir: self.git_shim_dir.clone(),
            real_git_path: self.real_git_path.clone(),
            git_hooks_dir: self.git_hooks_dir.clone(),
            attribution_bin: self.attribution_bin.clone(),
            path_prefix: None,
        }
    }
}

/// Installs the managed git hook wrappers into `<data>/git-hooks` and writes the initial guard
/// snapshot when none exists, so a pane's hook always reads a valid, hashed snapshot. An
/// existing snapshot is never replaced here: it carries the owner's rules and revision.
/// Blocking: async callers use [`stage_git_guard`].
pub fn stage_git_hooks_and_snapshot(data_dir: &Path, exe: Option<&Path>) -> GitGuardStaging {
    let mut staged = GitGuardStaging::default();
    if let Err(error) = std::fs::create_dir_all(data_dir) {
        tracing::warn!(dir = %data_dir.display(), %error, "Cannot create the Ferryx data directory; skipping git guard staging");
        return staged;
    }
    if let Some(exe) = exe {
        let hooks = crate::daemon::git_hook_install::git_hooks_dir(data_dir);
        match crate::daemon::git_hook_install::install_git_hooks(&hooks, exe) {
            Ok(changed) => {
                tracing::info!(dir = %hooks.display(), changed, "Staged Ferryx git hook wrappers");
                staged.git_hooks_dir = Some(hooks);
                staged.attribution_bin = Some(exe.to_path_buf());
            }
            Err(error) => {
                tracing::warn!(dir = %hooks.display(), %error, "Failed to stage Ferryx git hook wrappers")
            }
        }
    }
    let snapshot = agent_guard_snapshot_path(data_dir);
    if snapshot.exists() {
        staged.guard_snapshot_path = Some(snapshot);
        return staged;
    }
    // Revision 1 with no custom rules: the locked baseline rules are merged in on every read.
    match crate::ssh::helper_runtime::agent_guard_core::GuardRuleSnapshot::new(1, None, Vec::new())
        .and_then(|initial| initial.write_atomic(&snapshot))
    {
        Ok(()) => staged.guard_snapshot_path = Some(snapshot),
        Err(error) => {
            tracing::warn!(path = %snapshot.display(), %error, "Failed to write the initial agent guard snapshot")
        }
    }
    staged
}

/// The daemon's boot staging of the git guard: hook wrappers, the `git` PATH shim, the initial
/// guard snapshot, and a login-shell self-check that runs in the background and only reports.
/// Skipped entirely while the agent integration is turned off.
pub async fn stage_git_guard(
    setting: &AgentIntegration,
    data_dir: PathBuf,
    runtime_dir: PathBuf,
) -> GitGuardStaging {
    if !setting.enabled() {
        tracing::info!("Agent state integration is turned off; skipping the git guard staging");
        return GitGuardStaging::default();
    }
    // A dev or QA daemon runs from a throwaway executable and runtime directory; naming them in
    // the user's real data directory would leave every later pane's hooks pointing nowhere.
    let production = crate::daemon::launchd::agent_management_supported_for(
        crate::daemon::server::is_dev_runtime(),
        isolated_runtime_from_env(),
    );
    if !production && std::env::var_os("FERRYX_DATA_DIR").is_none() {
        tracing::info!("Isolated or dev daemon with the user's real data directory; skipping the git guard staging");
        return GitGuardStaging::default();
    }
    let exe = std::env::current_exe().ok();
    let hooks_data_dir = data_dir.clone();
    let mut staged = match ferryx_foundation::blocking::run_blocking(move || {
        Ok(stage_git_hooks_and_snapshot(
            &hooks_data_dir,
            exe.as_deref(),
        ))
    })
    .await
    {
        Ok(staged) => staged,
        Err(error) => {
            tracing::warn!(error = %error.message, "Git hook staging did not finish");
            GitGuardStaging::default()
        }
    };
    match crate::daemon::git_shim_install::stage_git_shims(data_dir, runtime_dir).await {
        Ok(shim_dir) => {
            let path_var = std::env::var_os("PATH").unwrap_or_default();
            let lookup_dir = shim_dir.clone();
            staged.real_git_path = match ferryx_foundation::blocking::run_blocking(move || {
                Ok(crate::daemon::git_shim_install::resolve_real_git(
                    &path_var,
                    &lookup_dir,
                ))
            })
            .await
            {
                Ok(real_git) => real_git,
                Err(error) => {
                    tracing::warn!(error = %error.message, "Could not resolve the real git behind the shim");
                    None
                }
            };
            staged.git_shim_dir = Some(shim_dir);
        }
        Err(error) => tracing::warn!(error = %error.message, "Failed to stage the Ferryx git shim"),
    }
    spawn_login_shell_path_check(staged.pane_env_inputs(true));
    staged
}

/// Asks the user's login shell, in the background, whether `git` still resolves to the shim
/// once its profiles ran. The answer is only reported: no profile is ever edited.
fn spawn_login_shell_path_check(inputs: crate::terminal::spawn_env::PaneEnvInputs) {
    use crate::daemon::git_shim_install::{check_login_shell_path_order, ShimPathStatus};
    if inputs.git_shim_dir.is_none() {
        return;
    }
    let shell = std::env::var_os("SHELL")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
    let inherited: Vec<(String, String)> = std::env::vars().collect();
    drop(ferryx_foundation::task::spawn(async move {
        match check_login_shell_path_order(shell, inherited, inputs).await {
            ShimPathStatus::InOrder { .. } => {
                tracing::debug!("Login shell resolves git to the Ferryx shim")
            }
            ShimPathStatus::Reordered { expected, actual } => tracing::warn!(
                expected = %expected.display(),
                actual = %actual.display(),
                "A login profile puts another git ahead of the Ferryx shim; the agent hook stays the guard"
            ),
            ShimPathStatus::NotFound => tracing::warn!("The login shell resolves no git at all"),
            ShimPathStatus::Unavailable { reason } => {
                tracing::info!(?reason, "The login shell git self-check could not run")
            }
        }
    }));
}

/// Whether this runtime was started with a runtime-dir override, the mark of a QA or test fixture
/// (the same signals `launchd::agent_management_supported` uses).
fn isolated_runtime_from_env() -> bool {
    [
        "FERRYX_DATA_DIR",
        "FERRYX_RUNTIME_DIR",
        "FERRYX_SESSION_DIR",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

/// The HOME the install targets resolve against, as `hook_targets` reads it.
fn home_from_env() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .iter()
        .find_map(|key| std::env::var_os(key).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// The account's own home directory, independent of `HOME`: the passwd entry on unix, the profile
/// known folder on Windows.
fn account_home() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        // SAFETY: getpwuid_r writes only into `pwd` and `buf`, both owned here and sized as passed;
        // `pw_dir` points into `buf` and is copied out before `buf` goes away.
        unsafe {
            let mut pwd: libc::passwd = std::mem::zeroed();
            let mut buf = vec![0 as libc::c_char; 16 * 1024];
            let mut result: *mut libc::passwd = std::ptr::null_mut();
            let rc = libc::getpwuid_r(
                libc::getuid(),
                &mut pwd,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            );
            if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
                return None;
            }
            let dir = std::ffi::CStr::from_ptr(pwd.pw_dir);
            use std::os::unix::ffi::OsStrExt;
            Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
        }
    }
    #[cfg(not(unix))]
    {
        dirs::home_dir()
    }
}

/// Pure policy: a production daemon installs into whatever HOME it has. A dev or isolated one
/// installs only into a HOME that is provably not the account's real one (the QA runners give it
/// a throwaway HOME and check the agent hooks land there); when the two match, or either cannot be
/// resolved, it leaves the user's agent configs alone.
pub fn may_write_hooks_into_home(
    dev_runtime: bool,
    isolated_runtime: bool,
    home: Option<&Path>,
    account_home: Option<&Path>,
) -> bool {
    if crate::daemon::launchd::agent_management_supported_for(dev_runtime, isolated_runtime) {
        return true;
    }
    match (home, account_home) {
        (Some(home), Some(account)) => !same_dir(home, account),
        _ => false,
    }
}

#[cfg(feature = "test-support")]
pub fn install_into_dirs_if_enabled(
    setting: &AgentIntegration,
    dirs: Vec<(&'static str, PathBuf)>,
) -> bool {
    install_targets_if_enabled(setting, dirs, Vec::new(), &[], None)
}

/// Installs every kind of target behind the one setting: extension files, plugin files and merged
/// hook entries.
pub fn install_targets_if_enabled(
    setting: &AgentIntegration,
    dirs: Vec<(&'static str, PathBuf)>,
    plugins: Vec<(&'static str, PathBuf, PathBuf)>,
    hooks: &[crate::daemon::agent_hook_install::HookFileTarget],
    exe: Option<&Path>,
) -> bool {
    if !setting.enabled() {
        tracing::info!("Agent state integration is turned off; skipping the extension install");
        return false;
    }
    install_into_dirs(dirs);
    install_plugin_dirs(plugins);
    if let Some(exe) = exe {
        crate::daemon::agent_hook_install::install_hook_targets(hooks, exe);
    }
    true
}

pub fn install_into_dirs(dirs: Vec<(&'static str, PathBuf)>) {
    for (agent, dir) in dirs {
        match install_into(&dir, agent) {
            Ok(true) => {
                tracing::info!(agent, dir = %dir.display(), "Installed Ferryx agent state extension")
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(agent, dir = %dir.display(), %error, "Failed to install Ferryx agent state extension")
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalFailure {
    pub path: String,
    pub error: String,
}

/// What a local removal did to each extension file Ferryx may have installed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalReport {
    /// Files deleted because their bytes were exactly a Ferryx payload.
    pub removed: Vec<String>,
    /// Paths left in place because they are not a byte-exact Ferryx payload (user-modified, a
    /// directory, or a symlink).
    pub kept_modified: Vec<String>,
    /// Paths that could not be inspected or deleted.
    pub failed: Vec<RemovalFailure>,
}

/// Deletes the Ferryx agent-state extension from every agent extension directory, but only where
/// the file is byte-for-byte a payload Ferryx writes. Directories are never deleted. Hook entries
/// Ferryx merged into an agent's settings file are deleted the same way: only groups with exactly
/// the shape Ferryx writes go, and the file itself stays.
pub fn remove_agent_state_extension() -> RemovalReport {
    let mut report = remove_payload_files(
        extension_dirs()
            .into_iter()
            .map(|(_, dir)| {
                (
                    dir.join(EXTENSION_FILE_NAME),
                    is_ferryx_payload as fn(&[u8]) -> bool,
                )
            })
            .chain(plugin_dirs().into_iter().map(|(_, _, dir)| {
                (
                    dir.join(PLUGIN_FILE_NAME),
                    is_ferryx_plugin as fn(&[u8]) -> bool,
                )
            })),
    );
    remove_hooks_into_report(
        &crate::daemon::agent_hook_install::hook_targets(),
        &mut report,
    );
    report
}

/// A settings file is listed under `removed` when Ferryx entries were deleted from it, and the
/// agent's skill file when it was a managed Ferryx skill and went.
pub fn remove_hooks_into_report(
    targets: &[crate::daemon::agent_hook_install::HookFileTarget],
    report: &mut RemovalReport,
) {
    for target in targets {
        let display = target.file.to_string_lossy().into_owned();
        match crate::daemon::agent_hook_install::remove_hooks_from(target) {
            Ok(0) => {}
            Ok(_) => report.removed.push(display),
            Err(error) => report.failed.push(RemovalFailure {
                path: display,
                error: error.to_string(),
            }),
        }
        for (skill, outcome) in crate::daemon::agent_hook_install::remove_skills_from(target) {
            let display = skill.to_string_lossy().into_owned();
            match outcome {
                Ok(false) => {}
                Ok(true) => report.removed.push(display),
                Err(error) => report.failed.push(RemovalFailure {
                    path: display,
                    error: error.to_string(),
                }),
            }
        }
    }
}

fn is_ferryx_payload(bytes: &[u8]) -> bool {
    // Any agent's payload counts, so a file written with another agent's identity is still ours.
    EXTENSION_AGENTS
        .iter()
        .filter_map(|(_, agent)| extension_source_for(agent))
        .any(|source| source.as_bytes() == bytes)
}

pub fn is_ferryx_plugin(bytes: &[u8]) -> bool {
    PLUGIN_SOURCE.as_bytes() == bytes
}

#[cfg(feature = "test-support")]
pub fn remove_from_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> RemovalReport {
    remove_payload_files(dirs.into_iter().map(|dir| {
        (
            dir.join(EXTENSION_FILE_NAME),
            is_ferryx_payload as fn(&[u8]) -> bool,
        )
    }))
}

/// Deletes each path whose bytes are exactly a payload Ferryx writes, and reports the rest.
pub fn remove_payload_files(
    targets: impl IntoIterator<Item = (PathBuf, fn(&[u8]) -> bool)>,
) -> RemovalReport {
    let mut report = RemovalReport::default();
    for (target, is_payload) in targets {
        let display = target.to_string_lossy().into_owned();
        let metadata = match std::fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                report.failed.push(RemovalFailure {
                    path: display,
                    error: error.to_string(),
                });
                continue;
            }
        };
        if !metadata.file_type().is_file() {
            report.kept_modified.push(display);
            continue;
        }
        match std::fs::read(&target) {
            Ok(bytes) if is_payload(&bytes) => match std::fs::remove_file(&target) {
                Ok(()) => report.removed.push(display),
                Err(error) => report.failed.push(RemovalFailure {
                    path: display,
                    error: error.to_string(),
                }),
            },
            Ok(_) => report.kept_modified.push(display),
            Err(error) => report.failed.push(RemovalFailure {
                path: display,
                error: error.to_string(),
            }),
        }
    }
    report
}

#[cfg(test)]
mod install_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn a_successor_installs_only_once_the_last_agent_is_gone() {
        let running = Arc::new(AtomicBool::new(true));
        let installs = Arc::new(AtomicUsize::new(0));
        let (changes, changed) = tokio::sync::mpsc::channel(4);
        let waiter = {
            let running = Arc::clone(&running);
            let installs = Arc::clone(&installs);
            tokio::spawn(super::install_once_no_agent_runs(
                move || running.load(Ordering::SeqCst),
                changed,
                move || {
                    installs.fetch_add(1, Ordering::SeqCst);
                },
            ))
        };
        // A change while an agent still runs installs nothing.
        changes.send(()).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(installs.load(Ordering::SeqCst), 0);
        running.store(false, Ordering::SeqCst);
        changes.send(()).await.unwrap();
        waiter.await.unwrap();
        assert_eq!(installs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn with_no_agent_running_it_installs_at_once_and_a_closed_feed_gives_up() {
        let installs = AtomicUsize::new(0);
        let (_changes, changed) = tokio::sync::mpsc::channel(1);
        super::install_once_no_agent_runs(
            || false,
            changed,
            || {
                installs.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(installs.load(Ordering::SeqCst), 1);

        let (changes, changed) = tokio::sync::mpsc::channel(1);
        drop(changes);
        super::install_once_no_agent_runs(|| true, changed, || unreachable!()).await;
    }
}
