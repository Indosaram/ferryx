//! Installs Ferryx's managed `git` PATH shim into `<data>/shims/` and checks that a pane's login
//! shell still resolves `git` to it.
//!
//! The shim templates live in `ssh/git_shim_stage.rs`, which the remote helper shares for SSH
//! hosts; see that module for the runtime contract. Nothing here writes a user shell rc or profile
//! file (`~/.zshenv`, `~/.zprofile`, `~/.zlogin`, `~/.bashrc`, `~/.profile`, PowerShell
//! `$PROFILE`): when a login profile moves another `git` ahead of the shim directory, the
//! self-check reports [`ShimPathStatus::Reordered`] so the desktop can show an informational notice
//! while the PreToolUse hook stays the primary guard.
//!
//! Ferryx's own git calls (`worktree/git.rs` `run_git`) run with the daemon's process `PATH`,
//! which never contains the shim directory: only a pane's composed environment
//! (`terminal/spawn_env.rs`) prepends it.

// The daemon start-up path and the desktop notice are wired in a later integration step.
#![cfg_attr(not(test), allow(dead_code))]

use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::ssh::helper_runtime::git_shim_stage;
use crate::terminal::spawn_env::{compose_pane_env, PaneEnvInputs};
use ferryx_foundation::ipc_error::IpcError;

/// Upper bound for the login-shell PATH self-check.
pub const PATH_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// Output kept from the login shell; `command -v git` prints one line.
const PROBE_OUTPUT_LIMIT: u64 = 64 * 1024;

/// `<data>/shims`, the directory a pane puts first on `PATH`.
pub fn git_shims_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(git_shim_stage::SHIMS_DIR_NAME)
}

/// `<runtime>/git-guard-bypass.log`, where `FERRYX_GIT_GUARD=off` leaves a breadcrumb.
pub fn bypass_log_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(git_shim_stage::BYPASS_LOG_NAME)
}

/// Writes this platform's shim files into `dir` and returns how many changed. A foreign file
/// without the Ferryx marker is never replaced. Blocking: async callers use [`stage_git_shims`].
pub fn install_git_shims(dir: &Path, bypass_log: &Path) -> std::io::Result<usize> {
    git_shim_stage::stage_git_shims(dir, &bypass_log.to_string_lossy(), cfg!(windows))
}

/// Stages the shim at daemon start on a blocking worker and returns the shim directory.
pub async fn stage_git_shims(data_dir: PathBuf, runtime_dir: PathBuf) -> Result<PathBuf, IpcError> {
    ferryx_foundation::blocking::run_blocking(move || {
        let dir = git_shims_dir(&data_dir);
        install_git_shims(&dir, &bypass_log_path(&runtime_dir)).map_err(|error| {
            IpcError::internal(format!("cannot stage the git shim: {}", error.kind()))
        })?;
        Ok(dir)
    })
    .await
}

fn same_dir(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// The first absolute `git` executable on `path_var` outside `shim_dir`: the value a pane's
/// `FERRYX_REAL_GIT` should carry. Blocking: reads file metadata.
pub fn resolve_real_git(path_var: &OsStr, shim_dir: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    std::env::split_paths(path_var)
        .filter(|dir| dir.is_absolute() && !same_dir(dir, shim_dir))
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

/// Why the self-check could not tell where `git` resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFailure {
    /// The pane inputs name no shim directory.
    NotConfigured,
    /// The login shell could not be started.
    Spawn,
    /// The login shell did not answer within [`PATH_CHECK_TIMEOUT`].
    TimedOut,
}

/// Where a pane's login shell resolves `git`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShimPathStatus {
    /// The shim answers first.
    InOrder { path: PathBuf },
    /// Another `git` answers first, typically because a login profile (macOS `path_helper` in
    /// `/etc/zprofile`, or a user profile) rebuilt `PATH` after the pane prepended the shim.
    Reordered { expected: PathBuf, actual: PathBuf },
    /// The login shell resolves no `git` at all.
    NotFound,
    /// The check could not run.
    Unavailable { reason: ProbeFailure },
}

fn looks_absolute(line: &str, windows: bool) -> bool {
    if windows {
        line.starts_with("\\\\")
            || line
                .as_bytes()
                .get(1..3)
                .is_some_and(|s| s == b":\\" || s == b":/")
    } else {
        line.starts_with('/')
    }
}

fn normalized_dir(path: &str, windows: bool) -> String {
    if windows {
        path.replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    } else {
        path.trim_end_matches('/').to_string()
    }
}

/// Pure parser for the probe output. A Unix login shell may print profile noise first, so the last
/// absolute line is the `command -v git` answer; `where git` lists matches in order, so the first
/// absolute line wins on Windows.
pub fn classify_login_shell_git(output: &str, shim_dir: &Path, windows: bool) -> ShimPathStatus {
    let mut lines = output
        .lines()
        .map(str::trim)
        .filter(|line| looks_absolute(line, windows));
    let found = if windows { lines.next() } else { lines.last() };
    let Some(line) = found else {
        return ShimPathStatus::NotFound;
    };
    let separator = if windows {
        &['\\', '/'][..]
    } else {
        &['/'][..]
    };
    let parent = line
        .rsplit_once(separator)
        .map(|(parent, _)| parent)
        .unwrap_or("");
    let shim = shim_dir.to_string_lossy();
    if normalized_dir(parent, windows) == normalized_dir(&shim, windows) {
        return ShimPathStatus::InOrder {
            path: PathBuf::from(line),
        };
    }
    let shim_name = if windows {
        git_shim_stage::WINDOWS_CMD_SHIM_NAME
    } else {
        git_shim_stage::POSIX_SHIM_NAME
    };
    ShimPathStatus::Reordered {
        expected: shim_dir.join(shim_name),
        actual: PathBuf::from(line),
    }
}

/// Asks `shell` (as a login shell, `-lc 'command -v git'`) or, on Windows, `where git` which `git`
/// a pane with environment `env` runs. Only reads: the profiles the login shell sources are never
/// written. Blocking, bounded by `timeout`.
pub fn probe_login_shell_git(
    shell: &Path,
    env: &[(String, String)],
    shim_dir: &Path,
    timeout: Duration,
) -> ShimPathStatus {
    let mut command = if cfg!(windows) {
        let mut command = crate::util::no_window_command("where.exe");
        command.arg("git");
        command
    } else {
        let mut command = std::process::Command::new(shell);
        command.args(["-lc", "command -v git"]);
        command
    };
    command
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return ShimPathStatus::Unavailable {
            reason: ProbeFailure::Spawn,
        };
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return ShimPathStatus::Unavailable {
            reason: ProbeFailure::Spawn,
        };
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.take(PROBE_OUTPUT_LIMIT).read_to_end(&mut output);
        let _ = sender.send(output);
    });
    let answer = receiver.recv_timeout(timeout);
    // Reaps the shell in both cases; after a closed stdout it is already exiting.
    let _ = child.kill();
    let _ = child.wait();
    match answer {
        Ok(output) => {
            classify_login_shell_git(&String::from_utf8_lossy(&output), shim_dir, cfg!(windows))
        }
        Err(_) => ShimPathStatus::Unavailable {
            reason: ProbeFailure::TimedOut,
        },
    }
}

/// Start-up self-check: composes the pane environment exactly as a pane spawn does and asks the
/// pane's login shell where `git` resolves, on a blocking worker within [`PATH_CHECK_TIMEOUT`].
pub async fn check_login_shell_path_order(
    shell: PathBuf,
    inherited: Vec<(String, String)>,
    inputs: PaneEnvInputs,
) -> ShimPathStatus {
    let Some(shim_dir) = inputs.git_shim_dir.clone() else {
        return ShimPathStatus::Unavailable {
            reason: ProbeFailure::NotConfigured,
        };
    };
    let env = compose_pane_env(&inherited, &inputs, cfg!(windows)).env;
    ferryx_foundation::blocking::run_blocking(move || {
        Ok(probe_login_shell_git(
            &shell,
            &env,
            &shim_dir,
            PATH_CHECK_TIMEOUT,
        ))
    })
    .await
    .unwrap_or(ShimPathStatus::Unavailable {
        reason: ProbeFailure::Spawn,
    })
}

