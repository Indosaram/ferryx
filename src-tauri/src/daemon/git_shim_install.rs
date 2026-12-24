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

use ferryx_foundation::ipc_error::IpcError;
use crate::ssh::helper_runtime::git_shim_stage;
use crate::terminal::spawn_env::{compose_pane_env, PaneEnvInputs};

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

#[cfg(test)]
mod tests {
    use super::git_shim_stage::{
        is_ferryx_shim, render_windows_cmd_shim, render_windows_ps1_shim,
        stage_git_shims as stage_for, SCRIPT_MARKER,
    };
    use super::*;

    #[test]
    fn staging_is_idempotent_and_never_replaces_a_foreign_file() {
        let root = tempfile::tempdir().unwrap();
        let log = bypass_log_path(&root.path().join("runtime"));
        let shims = git_shims_dir(&root.path().join("data"));
        let files = if cfg!(windows) { 2 } else { 1 };
        assert_eq!(install_git_shims(&shims, &log).unwrap(), files);
        assert_eq!(install_git_shims(&shims, &log).unwrap(), 0);
        // A shim rendered for another runtime directory is ours and is refreshed.
        assert_eq!(
            install_git_shims(&shims, &root.path().join("other.log")).unwrap(),
            files
        );

        let foreign = git_shims_dir(&root.path().join("foreign"));
        std::fs::create_dir_all(&foreign).unwrap();
        for name in ["git", "git.cmd"] {
            std::fs::write(foreign.join(name), "#!/bin/sh\nexec /usr/bin/git \"$@\"\n").unwrap();
        }
        assert_eq!(stage_for(&foreign, "", false).unwrap(), 0);
        assert_eq!(
            stage_for(&foreign, "", true).unwrap(),
            1,
            "only git.ps1 is new"
        );
        for name in ["git", "git.cmd"] {
            assert_eq!(
                std::fs::read_to_string(foreign.join(name)).unwrap(),
                "#!/bin/sh\nexec /usr/bin/git \"$@\"\n"
            );
        }
        assert!(is_ferryx_shim(
            &std::fs::read_to_string(foreign.join("git.ps1")).unwrap()
        ));
        let leftovers = std::fs::read_dir(&foreign).unwrap().filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        });
        assert_eq!(leftovers.count(), 0);
    }

    #[test]
    fn windows_shims_carry_the_same_contract() {
        let cmd =
            render_windows_cmd_shim(r"C:\Users\dev\AppData\Local\Ferryx\git-guard-bypass.log");
        for needle in [
            "setlocal EnableExtensions DisableDelayedExpansion\r\n",
            "if %FERRYX_GIT_SHIM_DEPTH% GTR 8 (\r\n",
            "echo ferryx git shim: recursion depth limit ^(8^) exceeded 1>&2\r\n",
            "exit /b 126\r\n",
            "exit /b 127\r\n",
            "for %%G in (git.exe) do set \"FERRYX_SHIM_GIT=%%~$PATH:G\"\r\n",
            "if /i \"%FERRYX_GIT_GUARD%\"==\"off\" goto ferryx_bypass\r\n",
            "powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"%FERRYX_SHIM_SELF%git.ps1\" %*\r\n",
            "\"%FERRYX_SHIM_GIT%\" %*\r\n",
            ":ferryx_real\r\n",
        ] {
            assert!(cmd.contains(needle), "git.cmd lacks {needle:?}");
        }
        assert_eq!(
            cmd.matches('(').count(),
            cmd.matches(')').count(),
            "unbalanced cmd blocks"
        );

        let ps1 =
            render_windows_ps1_shim(r"C:\Users\dev\AppData\Local\Ferryx\git-guard-bypass.log");
        assert!(ps1.starts_with(SCRIPT_MARKER));
        for needle in [
            "'ferryx git shim: recursion depth limit (8) exceeded'",
            "Ferryx-Fail 126 (",
            "Ferryx-Fail 127 'ferryx git shim: no real git found on PATH'",
            "[Console]::IsInputRedirected",
            "$env:FERRYX_AGENT_TOOL -cne '1'",
            "$env:FERRYX_GIT_GUARD -ceq 'off'",
            "$env:FERRYX_GIT_HOOK_ACTIVE -cne '1'",
            "rev-parse --absolute-git-dir --git-common-dir --show-toplevel",
            "status --porcelain --untracked-files=normal",
            "FERRYX_GIT_GUARD=off",
            "$ferryxLog = 'C:\\Users\\dev\\AppData\\Local\\Ferryx\\git-guard-bypass.log'",
        ] {
            assert!(ps1.contains(needle), "git.ps1 lacks {needle:?}");
        }
        assert_eq!(
            ps1.matches('{').count(),
            ps1.matches('}').count(),
            "unbalanced ps1 braces"
        );
        for script in [&cmd, &ps1] {
            for dotfile in [
                "$PROFILE",
                ".zshenv",
                ".zprofile",
                ".zlogin",
                ".bashrc",
                ".profile",
            ] {
                assert!(!script.contains(dotfile), "shim mentions {dotfile}");
            }
        }
    }

    #[test]
    fn login_shell_output_is_classified_against_the_shim_directory() {
        let shims = Path::new("/home/dev/.local/share/ferryx/shims");
        assert_eq!(
            classify_login_shell_git("/home/dev/.local/share/ferryx/shims/git\n", shims, false),
            ShimPathStatus::InOrder {
                path: "/home/dev/.local/share/ferryx/shims/git".into()
            }
        );
        // macOS path_helper put /usr/bin first; profile noise before the answer is ignored.
        assert_eq!(
            classify_login_shell_git("Welcome back\n/usr/bin/git\n", shims, false),
            ShimPathStatus::Reordered {
                expected: shims.join("git"),
                actual: "/usr/bin/git".into()
            }
        );
        assert_eq!(
            classify_login_shell_git("", shims, false),
            ShimPathStatus::NotFound
        );
        assert_eq!(
            classify_login_shell_git("alias git=hub\n", shims, false),
            ShimPathStatus::NotFound
        );

        let windows_shims = Path::new("C:/Users/Dev/AppData/Local/Ferryx/shims");
        assert_eq!(
            classify_login_shell_git(
                "C:\\Users\\dev\\AppData\\Local\\Ferryx\\Shims\\git.cmd\r\nC:\\Program Files\\Git\\cmd\\git.exe\r\n",
                windows_shims,
                true
            ),
            ShimPathStatus::InOrder { path: "C:\\Users\\dev\\AppData\\Local\\Ferryx\\Shims\\git.cmd".into() }
        );
        assert_eq!(
            classify_login_shell_git(
                "C:\\Program Files\\Git\\cmd\\git.exe\r\n",
                windows_shims,
                true
            ),
            ShimPathStatus::Reordered {
                expected: windows_shims.join("git.cmd"),
                actual: "C:\\Program Files\\Git\\cmd\\git.exe".into()
            }
        );
    }

    #[tokio::test]
    async fn the_self_check_needs_a_shim_directory() {
        let status = check_login_shell_path_order(
            PathBuf::from("/bin/sh"),
            Vec::new(),
            PaneEnvInputs::default(),
        )
        .await;
        assert_eq!(
            status,
            ShimPathStatus::Unavailable {
                reason: ProbeFailure::NotConfigured
            }
        );
    }
}

/// End-to-end checks that run the staged POSIX shim against real temporary repositories.
#[cfg(all(test, unix))]
mod repo_tests {
    use super::*;
    use std::process::{Command, Output};

    const DOTFILES: [&str; 6] = [
        ".zshenv",
        ".zprofile",
        ".zlogin",
        ".bashrc",
        ".profile",
        ".bash_profile",
    ];

    fn quoted(path: &Path) -> String {
        format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
    }

    fn write_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct Fixture {
        root: tempfile::TempDir,
        system_path: std::ffi::OsString,
        system_git: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            for dir in ["home", "runtime", "bin", "elsewhere", "repos"] {
                std::fs::create_dir_all(root.path().join(dir)).unwrap();
            }
            let system_path = std::env::var_os("PATH").unwrap_or_default();
            let fixture = Self {
                system_git: resolve_real_git(&system_path, &root.path().join("data/shims"))
                    .expect("git on PATH"),
                system_path,
                root,
            };
            install_git_shims(&fixture.shims(), &fixture.bypass_log()).unwrap();
            // The pane's FERRYX_REAL_GIT: records every call, then runs the system git.
            write_script(
                &fixture.real_git(),
                &format!(
                    "printf '%s\\n' \"$*\" >> {}\nexec {} \"$@\"\n",
                    quoted(&fixture.path("bin/calls")),
                    quoted(&fixture.system_git)
                ),
            );
            fixture
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.root.path().join(rel)
        }

        fn shims(&self) -> PathBuf {
            git_shims_dir(&self.path("data"))
        }

        fn shim(&self) -> PathBuf {
            self.shims().join("git")
        }

        fn real_git(&self) -> PathBuf {
            self.path("bin/real-git")
        }

        fn bypass_log(&self) -> PathBuf {
            bypass_log_path(&self.path("runtime"))
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.path("bin/calls"))
                .map(|log| log.lines().map(str::to_string).collect())
                .unwrap_or_default()
        }

        fn clear_calls(&self) {
            let _ = std::fs::remove_file(self.path("bin/calls"));
        }

        fn pane_path(&self, first: &[PathBuf]) -> std::ffi::OsString {
            std::env::join_paths(
                first
                    .iter()
                    .cloned()
                    .chain(std::env::split_paths(&self.system_path)),
            )
            .unwrap()
        }

        /// A clean pane-like environment: no inherited git config, profile or Ferryx variables.
        fn command(&self, program: &Path, dir: &Path) -> Command {
            let mut command = Command::new(program);
            command
                .current_dir(dir)
                .env_clear()
                .env("PATH", self.pane_path(&[self.shims()]))
                .env("HOME", self.path("home"))
                .env("XDG_CONFIG_HOME", self.path("home"))
                .env("TMPDIR", self.root.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Ferryx Test")
                .env("GIT_AUTHOR_EMAIL", "test@ferryx.invalid")
                .env("GIT_COMMITTER_NAME", "Ferryx Test")
                .env("GIT_COMMITTER_EMAIL", "test@ferryx.invalid")
                .env("LC_ALL", "C")
                .stdin(std::process::Stdio::null());
            command
        }

        /// Runs the shim as an agent tool would: non-terminal stdin, `FERRYX_REAL_GIT` set.
        fn shim_run(&self, dir: &Path, args: &[&str], extra: &[(&str, &str)]) -> Output {
            let mut command = self.command(&self.shim(), dir);
            command
                .env("FERRYX_REAL_GIT", self.real_git())
                .envs(extra.iter().copied())
                .args(args);
            command.output().unwrap()
        }

        fn git(&self, dir: &Path, args: &[&str]) -> Output {
            let output = self
                .command(&self.system_git, dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            output
        }

        /// A primary checkout with one committed file, `a.txt` = `one`.
        fn repo(&self, rel: &str) -> PathBuf {
            let repo = self.path(rel);
            std::fs::create_dir_all(&repo).unwrap();
            self.git(&repo, &["init", "-q"]);
            std::fs::write(repo.join("a.txt"), "one\n").unwrap();
            self.git(&repo, &["add", "a.txt"]);
            self.git(&repo, &["commit", "-q", "-m", "init"]);
            repo
        }

        fn dirty(&self, checkout: &Path) {
            std::fs::write(checkout.join("a.txt"), "changed\n").unwrap();
            std::fs::write(checkout.join("untracked.txt"), "new\n").unwrap();
        }

        fn assert_still_dirty(&self, checkout: &Path) {
            assert_eq!(
                std::fs::read_to_string(checkout.join("a.txt")).unwrap(),
                "changed\n"
            );
            assert!(checkout.join("untracked.txt").exists());
        }

        fn assert_home_untouched(&self) {
            let entries: Vec<_> = std::fs::read_dir(self.path("home"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert!(entries.is_empty(), "files created in HOME: {entries:?}");
        }
    }

    fn code(output: &Output) -> Option<i32> {
        output.status.code()
    }

    fn stderr(output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    #[test]
    fn the_staged_shim_is_an_executable_posix_sh_script() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        let mode = std::fs::metadata(fixture.shim())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
        let syntax = Command::new("/bin/sh")
            .arg("-n")
            .arg(fixture.shim())
            .output()
            .unwrap();
        assert!(syntax.status.success(), "{}", stderr(&syntax));
    }

    #[test]
    fn ordinary_and_read_only_commands_run_git_once_without_a_status_probe() {
        let fixture = Fixture::new();
        let repo = fixture.repo("repos/main");
        fixture.dirty(&repo);
        let cases: &[&[&str]] = &[
            &["status"],
            &["log", "--oneline"],
            &["-c", "core.pager=cat", "status", "--short"],
            &["stash", "list"],
            &["stash", "create"],
            &["clean", "-nd"],
            &["clean", "--dry-run", "-f"],
            &["checkout", "-b", "feature"],
        ];
        for &args in cases {
            fixture.clear_calls();
            let output = fixture.shim_run(&repo, args, &[]);
            assert_eq!(code(&output), Some(0), "{args:?}: {}", stderr(&output));
            assert_eq!(fixture.calls(), vec![args.join(" ")], "{args:?}");
        }
        fixture.assert_still_dirty(&repo);
        fixture.assert_home_untouched();
    }

    #[test]
    fn destructive_commands_in_a_dirty_primary_checkout_exit_126() {
        let fixture = Fixture::new();
        let repo = fixture.repo("repos/main");
        fixture.dirty(&repo);
        let cases: &[&[&str]] = &[
            &["reset", "--hard"],
            &["stash"],
            &["stash", "push"],
            &["stash", "-u"],
            &["clean", "-fd"],
            &["checkout", "--", "a.txt"],
            &["checkout", "-f"],
            &["restore", "a.txt"],
        ];
        for &args in cases {
            fixture.clear_calls();
            let output = fixture.shim_run(&repo, args, &[]);
            assert_eq!(code(&output), Some(126), "{args:?}");
            let message = stderr(&output);
            assert!(
                message.contains(&format!("refused \"git {}\"", args[0])),
                "{message}"
            );
            assert!(
                message.contains("primary checkout") && message.contains("worktree"),
                "{message}"
            );
            assert!(message.contains("FERRYX_GIT_GUARD=off"), "{message}");
            let calls = fixture.calls();
            assert!(
                calls.iter().any(|call| call.contains("status --porcelain")),
                "{calls:?}"
            );
            assert!(
                !calls.iter().any(|call| call.ends_with(&args.join(" "))),
                "the command ran: {calls:?}"
            );
            fixture.assert_still_dirty(&repo);
        }
        fixture.assert_home_untouched();
    }

    #[test]
    fn a_clean_primary_checkout_is_not_guarded() {
        let fixture = Fixture::new();
        let repo = fixture.repo("repos/main");
        let output = fixture.shim_run(&repo, &["reset", "--hard"], &[]);
        assert_eq!(code(&output), Some(0), "{}", stderr(&output));
        assert_eq!(
            fixture.calls().last().map(String::as_str),
            Some("reset --hard")
        );
        fixture.assert_home_untouched();
    }

    #[test]
    fn a_dirty_linked_worktree_is_not_guarded() {
        let fixture = Fixture::new();
        let repo = fixture.repo("repos/main");
        let linked = fixture.path("repos/linked");
        fixture.git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().unwrap(),
                "-b",
                "side",
            ],
        );
        fixture.dirty(&linked);
        fixture.clear_calls();
        let output = fixture.shim_run(&linked, &["reset", "--hard"], &[]);
        assert_eq!(code(&output), Some(0), "{}", stderr(&output));
        assert_eq!(
            std::fs::read_to_string(linked.join("a.txt")).unwrap(),
            "one\n"
        );
        let calls = fixture.calls();
        assert!(
            calls.iter().any(|call| call.contains("rev-parse")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.contains("status --porcelain")),
            "{calls:?}"
        );
        fixture.assert_home_untouched();
    }

    #[test]
    fn hook_stash_and_guard_off_pass_in_a_dirty_primary_checkout() {
        let fixture = Fixture::new();
        let repo = fixture.repo("repos/main");
        fixture.dirty(&repo);
        fixture.clear_calls();
        let output = fixture.shim_run(&repo, &["stash"], &[("FERRYX_GIT_HOOK_ACTIVE", "1")]);
        assert_eq!(code(&output), Some(0), "{}", stderr(&output));
        assert_eq!(fixture.calls(), vec!["stash".to_string()]);
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt")).unwrap(),
            "one\n"
        );

        fixture.dirty(&repo);
        fixture.clear_calls();
        let output = fixture.shim_run(&repo, &["reset", "--hard"], &[("FERRYX_GIT_GUARD", "off")]);
        assert_eq!(code(&output), Some(0), "{}", stderr(&output));
        assert_eq!(fixture.calls(), vec!["reset --hard".to_string()]);
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt")).unwrap(),
            "one\n"
        );
        let log = std::fs::read_to_string(fixture.bypass_log()).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.ends_with(" reset\n"), "{log}");
        fixture.assert_home_untouched();
    }

    #[test]
    fn dash_c_git_dir_and_work_tree_locate_the_dirty_primary_checkout() {
        let fixture = Fixture::new();
        let repo = fixture.repo("repos/main");
        let clean = fixture.repo("repos/clean");
        fixture.dirty(&repo);
        let repo_text = repo.to_string_lossy().into_owned();
        let repos_text = fixture.path("repos").to_string_lossy().into_owned();
        let git_dir = format!("--git-dir={repo_text}/.git");
        let work_tree = format!("--work-tree={repo_text}");
        let elsewhere = fixture.path("elsewhere");
        let repos = fixture.path("repos");
        let cases: Vec<(&Path, Vec<&str>)> = vec![
            (
                elsewhere.as_path(),
                vec!["-C", repo_text.as_str(), "reset", "--hard"],
            ),
            (
                clean.as_path(),
                vec!["-C", repo_text.as_str(), "reset", "--hard"],
            ),
            (
                elsewhere.as_path(),
                vec!["-C", repos_text.as_str(), "-C", "main", "reset", "--hard"],
            ),
            (repos.as_path(), vec!["-C", "main", "clean", "-fd"]),
            (
                elsewhere.as_path(),
                vec![git_dir.as_str(), work_tree.as_str(), "reset", "--hard"],
            ),
            (
                elsewhere.as_path(),
                vec![
                    "--git-dir",
                    ".git",
                    "--work-tree",
                    ".",
                    "-C",
                    repo_text.as_str(),
                    "-c",
                    "a.b=c",
                    "checkout",
                    "-f",
                ],
            ),
        ];
        for (dir, args) in cases {
            let output = fixture.shim_run(dir, &args, &[]);
            assert_eq!(code(&output), Some(126), "{args:?}: {}", stderr(&output));
            fixture.assert_still_dirty(&repo);
        }
        // The target, not the shell's directory, decides: a clean checkout named by -C passes.
        let clean_text = clean.to_string_lossy().into_owned();
        let output = fixture.shim_run(&repo, &["-C", &clean_text, "reset", "--hard"], &[]);
        assert_eq!(code(&output), Some(0), "{}", stderr(&output));
        fixture.assert_still_dirty(&repo);
        fixture.assert_home_untouched();
    }

    #[test]
    fn recursion_is_bounded_and_the_shim_never_execs_itself() {
        let fixture = Fixture::new();
        let repo = fixture.repo("repos/main");
        fixture.clear_calls();
        let output = fixture.shim_run(&repo, &["status"], &[("FERRYX_GIT_SHIM_DEPTH", "8")]);
        assert_eq!(code(&output), Some(126));
        assert!(stderr(&output).contains("ferryx git shim: recursion depth limit (8) exceeded"));
        assert!(fixture.calls().is_empty());
        let output = fixture.shim_run(&repo, &["status"], &[("FERRYX_GIT_SHIM_DEPTH", "7")]);
        assert_eq!(code(&output), Some(0), "{}", stderr(&output));

        // FERRYX_REAL_GIT naming the shim itself falls back to the system git on PATH.
        let shim = fixture.shim().to_string_lossy().into_owned();
        let output = fixture.shim_run(&repo, &["status"], &[("FERRYX_REAL_GIT", &shim)]);
        assert_eq!(code(&output), Some(0), "{}", stderr(&output));

        // Two shim directories pointing at each other stop at the depth limit.
        let other = git_shims_dir(&fixture.path("other-data"));
        install_git_shims(&other, &fixture.bypass_log()).unwrap();
        let other_git = other.join("git").to_string_lossy().into_owned();
        let path = fixture.pane_path(&[fixture.shims(), other.clone()]);
        let output = fixture
            .command(&fixture.shim(), &repo)
            .env("PATH", &path)
            .env("FERRYX_REAL_GIT", &other_git)
            .arg("status")
            .output()
            .unwrap();
        assert_eq!(code(&output), Some(126));
        assert!(stderr(&output).contains("recursion depth limit (8) exceeded"));

        // No git outside the shim directory at all.
        let output = fixture
            .command(&fixture.shim(), &repo)
            .env("PATH", fixture.shims())
            .arg("status")
            .output()
            .unwrap();
        assert_eq!(code(&output), Some(127));
        assert!(stderr(&output).contains("no real git found"));
        fixture.assert_home_untouched();
    }

    #[test]
    fn a_human_terminal_passes_but_an_agent_flag_is_guarded_even_on_a_terminal() {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        let fixture = Fixture::new();
        let repo = fixture.repo("repos/main");
        fixture.dirty(&repo);
        let run_on_terminal = |agent: bool| -> u32 {
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let mut command = CommandBuilder::new(fixture.shim());
            command.env_clear();
            command.cwd(&repo);
            command.env("PATH", fixture.pane_path(&[fixture.shims()]));
            command.env("HOME", fixture.path("home"));
            command.env("XDG_CONFIG_HOME", fixture.path("home"));
            command.env("GIT_CONFIG_NOSYSTEM", "1");
            command.env("LC_ALL", "C");
            command.env("FERRYX_REAL_GIT", fixture.real_git());
            if agent {
                command.env("FERRYX_AGENT_TOOL", "1");
            }
            command.args(["reset", "--hard"]);
            let mut child = pair.slave.spawn_command(command).unwrap();
            drop(pair.slave);
            // Drain the terminal so the child never blocks on a full buffer.
            let mut reader = pair.master.try_clone_reader().unwrap();
            std::thread::spawn(move || {
                let mut sink = Vec::new();
                let _ = reader.read_to_end(&mut sink);
            });
            let status = child.wait().unwrap();
            drop(pair.master);
            status.exit_code()
        };
        assert_eq!(run_on_terminal(true), 126);
        fixture.assert_still_dirty(&repo);
        assert_eq!(run_on_terminal(false), 0);
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt")).unwrap(),
            "one\n"
        );
        fixture.assert_home_untouched();
    }

    #[test]
    fn the_daemon_git_never_resolves_through_the_shim_directory() {
        let fixture = Fixture::new();
        let before = std::env::var_os("PATH");
        install_git_shims(&fixture.shims(), &fixture.bypass_log()).unwrap();
        assert_eq!(
            std::env::var_os("PATH"),
            before,
            "staging must not touch the daemon PATH"
        );
        let shims = fixture.shims();
        assert!(!std::env::split_paths(&fixture.system_path).any(|dir| same_dir(&dir, &shims)));
        // A pane PATH with the shim first still yields the system git as FERRYX_REAL_GIT.
        let pane = fixture.pane_path(&[shims.clone()]);
        let resolved = resolve_real_git(&pane, &shims).unwrap();
        assert_eq!(resolved, fixture.system_git);
        assert!(!resolved.starts_with(&shims));
    }

    #[test]
    fn the_path_self_check_reports_a_reordered_login_shell_without_touching_home() {
        let fixture = Fixture::new();
        let env = vec![
            (
                "PATH".to_string(),
                fixture
                    .pane_path(&[fixture.shims()])
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "HOME".to_string(),
                fixture.path("home").to_string_lossy().into_owned(),
            ),
        ];
        // A login profile whose path_helper put /usr/bin ahead of the shim.
        let reordering = fixture.path("bin/reordering-shell");
        write_script(
            &reordering,
            "printf '%s\\n' 'Last login: today' /usr/bin/git\n",
        );
        assert_eq!(
            probe_login_shell_git(&reordering, &env, &fixture.shims(), PATH_CHECK_TIMEOUT),
            ShimPathStatus::Reordered {
                expected: fixture.shim(),
                actual: "/usr/bin/git".into()
            }
        );
        // A login shell that keeps the pane PATH resolves the shim.
        let keeping = fixture.path("bin/keeping-shell");
        write_script(&keeping, "shift\nexec /bin/sh -c \"$1\"\n");
        assert_eq!(
            probe_login_shell_git(&keeping, &env, &fixture.shims(), PATH_CHECK_TIMEOUT),
            ShimPathStatus::InOrder {
                path: fixture.shim()
            }
        );
        // A login shell that never answers is cut off at the bound.
        let hanging = fixture.path("bin/hanging-shell");
        write_script(&hanging, "exec sleep 60\n");
        assert_eq!(
            probe_login_shell_git(&hanging, &env, &fixture.shims(), Duration::from_millis(200)),
            ShimPathStatus::Unavailable {
                reason: ProbeFailure::TimedOut
            }
        );
        assert_eq!(
            probe_login_shell_git(
                &fixture.path("bin/missing-shell"),
                &env,
                &fixture.shims(),
                PATH_CHECK_TIMEOUT
            ),
            ShimPathStatus::Unavailable {
                reason: ProbeFailure::Spawn
            }
        );
        fixture.assert_home_untouched();
    }

    #[tokio::test]
    async fn the_start_up_self_check_runs_the_real_login_shell_read_only() {
        let fixture = Fixture::new();
        let inherited = vec![
            (
                "PATH".to_string(),
                fixture.system_path.to_string_lossy().into_owned(),
            ),
            (
                "HOME".to_string(),
                fixture.path("home").to_string_lossy().into_owned(),
            ),
        ];
        let inputs = PaneEnvInputs {
            agent_integration_enabled: true,
            git_shim_dir: Some(fixture.shims()),
            real_git_path: Some(fixture.system_git.clone()),
            ..Default::default()
        };
        // Which git answers depends on the host's /etc/profile; the check itself must run.
        let status =
            check_login_shell_path_order(PathBuf::from("/bin/sh"), inherited, inputs).await;
        assert!(
            !matches!(
                status,
                ShimPathStatus::Unavailable {
                    reason: ProbeFailure::Spawn | ProbeFailure::NotConfigured
                }
            ),
            "{status:?}"
        );
        fixture.assert_home_untouched();
        for dotfile in DOTFILES {
            assert!(!fixture.path("home").join(dotfile).exists(), "{dotfile}");
        }
    }
}
