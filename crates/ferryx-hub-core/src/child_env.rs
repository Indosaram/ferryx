//! PATH for every process the hub spawns.
//!
//! The daemon that hosts the hub is started by launchd or the GUI, so its own PATH is the
//! minimal `/usr/bin:/bin:/usr/sbin:/sbin`. Inbox watchers (`imsg`), cron scripts
//! (`bun`, `node`), the judge and button actions live in Homebrew, bun, or cargo directories.
//! omo-gateway got those from its launchd plist PATH plus `/opt/homebrew/bin:/usr/local/bin`
//! (`OMON_EXTRA_PATH` overrides the extra part). The hub resolves the user's login-shell PATH
//! once, then adds the same well-known directories, and every child gets that PATH. Programs
//! configured with an absolute path are run as given.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long the login shell may take to print its PATH before the fallback is used.
pub const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);

const MARKER: &str = "__FERRYX_HUB_PATH__=";

static CHILD_PATH: OnceLock<OsString> = OnceLock::new();

/// Resolves the owner's home directory from `HOME`, falling back to `USERPROFILE` on Windows.
fn resolve_home_dir() -> Option<PathBuf> {
    resolve_home_dir_from(|key| crate::hub_env::var_os(key))
}

fn resolve_home_dir_from(lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|key| lookup(key).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// Resolves the child PATH now (blocking up to [`LOGIN_SHELL_TIMEOUT`]) and returns it.
/// Later calls return the first result.
pub fn init() -> &'static OsString {
    CHILD_PATH.get_or_init(|| {
        let home = resolve_home_dir();
        #[cfg(windows)]
        let login: Option<OsString> = None;
        #[cfg(not(windows))]
        let login = {
            let shell = crate::hub_env::var_os("SHELL")
                .filter(|shell| !shell.is_empty())
                .unwrap_or_else(|| OsString::from(default_shell()));
            let login = login_shell_path(Path::new(&shell), LOGIN_SHELL_TIMEOUT);
            if login.is_none() {
                tracing::warn!(shell = %Path::new(&shell).display(), "login shell PATH was not read; using the current PATH plus the well-known tool directories");
            }
            login
        };
        let extra = crate::hub_env::var_os("FERRYX_HUB_EXTRA_PATH")
            .or_else(|| crate::hub_env::var_os("OMON_EXTRA_PATH"))
            .or_else(|| crate::hub_env::var_os("EXTRA_PATH"));
        let current = crate::hub_env::var_os("PATH");
        let path = build_child_path(
            extra.as_deref(),
            login.as_deref(),
            current.as_deref(),
            home.as_deref(),
        );
        // A cron goal's verifier runs `ferryx-cli`, which ships beside the binary hosting the
        // hub (the app bundle's or the install's bin directory).
        let own_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let path = with_cli_dir(path, own_dir.as_deref(), platform_pathext().as_deref());
        tracing::info!(path = %Path::new(&path).display(), from_login_shell = login.is_some(), "hub child PATH resolved");
        path
    })
}

/// Kills a spawned child's whole process tree when dropped while armed.
///
/// A program the hub starts often runs the real work as its own child: `sh -c` runs a job, and a
/// Windows `.cmd`/`.bat` shim runs cmd.exe, which starts node. `kill_on_drop` kills only the
/// direct child, so the grandchild would outlive a timeout or a cancelled caller. On unix the
/// child must be spawned with `process_group(0)` and dropping the guard kills that group; on
/// Windows it runs `taskkill /T /F` on the child's pid, which walks its descendants, so the guard
/// must drop before the `Child` while the root is still alive. A child that exits on its own
/// disarms the guard, so work it deliberately backgrounds keeps running.
pub struct ProcessTree {
    pid: Option<u32>,
    armed: bool,
}

impl ProcessTree {
    pub fn arm(child: &tokio::process::Child) -> Self {
        Self {
            pid: child.id(),
            armed: true,
        }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// Cooperatively terminates the spawned child's process tree, waiting up to `grace` for
    /// graceful exit before escalating to a forced kill, then disarms the drop guard.
    pub async fn terminate_gracefully(
        &mut self,
        child: &mut tokio::process::Child,
        grace: Duration,
    ) {
        let Some(pid) = self.pid.filter(|_| self.armed) else {
            return;
        };
        #[cfg(unix)]
        if let Some(pgid) = libc::pid_t::try_from(pid).ok().filter(|&pgid| pgid > 0) {
            // SAFETY: `process_group(0)` made the child a group leader, so its pid is the group
            // id; a positive pgid targets only that group.
            unsafe {
                libc::killpg(pgid, libc::SIGTERM);
            }
            let deadline = Instant::now() + grace;
            let mut child_exited = false;
            loop {
                if !child_exited {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => child_exited = true,
                        Ok(None) => {}
                    }
                }
                // SAFETY: signal 0 probes whether any process remains in the process group.
                let group_gone = unsafe { libc::killpg(pgid, 0) } != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
                if child_exited && group_gone {
                    break;
                }
                if Instant::now() >= deadline {
                    // SAFETY: escalates to SIGKILL for any surviving members of the group.
                    unsafe {
                        libc::killpg(pgid, libc::SIGKILL);
                    }
                    if !child_exited {
                        let _ = child.wait().await;
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ = tokio::process::Command::new("taskkill")
                .args(["/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .await;
            let deadline = Instant::now() + grace;
            let mut child_exited = false;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => {
                        child_exited = true;
                        break;
                    }
                    Ok(None) => {}
                }
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if !child_exited {
                let _ = tokio::process::Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW)
                    .status()
                    .await;
                let _ = child.wait().await;
            }
        }
        #[cfg(not(any(unix, windows)))]
        let _ = (pid, child, grace);
        self.disarm();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        let Some(pid) = self.pid.filter(|_| self.armed) else {
            return;
        };
        #[cfg(unix)]
        if let Some(pgid) = libc::pid_t::try_from(pid).ok().filter(|&pgid| pgid > 0) {
            // SAFETY: `process_group(0)` made the child a group leader, so its pid is the group
            // id; a positive pgid targets only that group.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            // Waited for, so the tree is gone before the caller's `kill_on_drop` ends its root.
            let _ = Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
        #[cfg(not(any(unix, windows)))]
        let _ = pid;
    }
}

/// PATH given to hub child processes.
pub fn child_path() -> &'static OsStr {
    init().as_os_str()
}

/// `tokio::process::Command` for `program` with the hub child PATH and the hub env file
/// entries the daemon does not set ([`crate::hub_env::child_env`]). A bare program name is
/// looked up in that PATH ([`spawn_program`]), not the daemon's.
pub fn command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    std_command(program).into()
}

/// Gives `command` the environment of a child of the active bot: the daemon's, without the
/// settings of another bot ([`crate::hub_env::withheld_from_children`]), and the bot's own hub env
/// file entries ([`crate::hub_env::child_env`]).
pub fn bot_env(command: &mut Command) {
    withhold(command);
    command.envs(crate::hub_env::child_env());
}

/// Only the first half of [`bot_env`]: takes the settings of another bot out of the inherited
/// environment, for a child that must not see this bot's either.
pub fn withhold(command: &mut Command) {
    crate::vault_pass::withhold(command);
    for key in crate::hub_env::withheld_from_children() {
        command.env_remove(key);
    }
}

/// Blocking variant of [`command`].
pub fn std_command(program: impl AsRef<OsStr>) -> Command {
    let path = spawn_path();
    let mut command = Command::new(spawn_program(program.as_ref(), &path));
    bot_env(&mut command);
    command.env("PATH", &path);
    command
}

/// The program a hub child runs: a bare name is resolved on `path` here instead of by the child.
///
/// On unix, std spawns with `posix_spawn` only when the program needs no PATH search under a
/// changed PATH; a command that sets PATH and names a bare program falls back to `fork` +
/// `execvp`. On macOS that `fork` of the multi-threaded daemon runs libSystem's atfork child
/// handlers, and on 2026-12-15 one faulted in `xpc_atfork_child`, std's SIGSEGV handler faulted
/// again with the signal masked, and the child spun forever without exec while holding every
/// daemon listener (the remote gateway, hub HTTP and the daemon lock).
///
/// On Windows, `CreateProcessW` searches the parent's `PATH` rather than the child's overridden
/// `PATH`, and npm-installed CLIs ship as `.cmd` shims, so bare names must also be resolved
/// against `path` with `PATHEXT` before spawning. A name found nowhere on `path` stays bare, so
/// the spawn still fails with `NotFound`.
fn spawn_program(program: &OsStr, path: &OsStr) -> OsString {
    spawn_program_with_pathext(program, path, platform_pathext().as_deref())
}

fn spawn_program_with_pathext(program: &OsStr, path: &OsStr, pathext: Option<&OsStr>) -> OsString {
    if let Some(name) = program.to_str() {
        let bare = !Path::new(name).is_absolute()
            && !name.contains('/')
            && (pathext.is_none() || !name.contains('\\'));
        if bare {
            if let Some(resolved) = which_with_pathext(name, path, pathext) {
                return resolved.into_os_string();
            }
        }
    }
    program.to_owned()
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    /// Test hook: a directory put first on the PATH of children spawned in this task, where a
    /// test keeps stand-ins for programs the hub runs (the `ferryx-cli` a cron verifier calls).
    pub static TEST_BIN_DIR: PathBuf;
}

/// The PATH a child gets: [`child_path`], behind a test's stand-in directory.
fn spawn_path() -> std::borrow::Cow<'static, OsStr> {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok(dir) = TEST_BIN_DIR.try_with(Clone::clone) {
        let entries = std::iter::once(dir).chain(std::env::split_paths(child_path()));
        if let Ok(path) = std::env::join_paths(entries) {
            return std::borrow::Cow::Owned(path);
        }
    }
    std::borrow::Cow::Borrowed(child_path())
}

/// First executable named `name` on the hub child PATH.
pub fn which(name: &str) -> Option<PathBuf> {
    which_in(name, child_path())
}

pub fn which_in(name: &str, path: &OsStr) -> Option<PathBuf> {
    if name.contains('/') {
        let candidate = PathBuf::from(name);
        return is_executable(&candidate).then_some(candidate);
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// Portable executable lookup. `pathext` is a Windows `PATHEXT` list (`.COM;.EXE;.BAT;.CMD`);
/// `None` keeps the unix rules of [`which_in`]. With a list, a name that already has an
/// extension is tried as given first, then the name plus each listed extension in list order.
/// A name with a path separator is resolved as a path, never searched on `path`.
pub fn which_with_pathext(name: &str, path: &OsStr, pathext: Option<&OsStr>) -> Option<PathBuf> {
    let Some(pathext) = pathext else {
        return which_in(name, path);
    };
    let extensions: Vec<String> = pathext
        .to_string_lossy()
        .split(';')
        .map(str::trim)
        .filter(|extension| !extension.is_empty())
        .map(|extension| {
            if extension.starts_with('.') {
                extension.to_owned()
            } else {
                format!(".{extension}")
            }
        })
        .collect();
    let resolve = |base: &Path| -> Option<PathBuf> {
        if base.extension().is_some() && base.is_file() {
            return Some(base.to_path_buf());
        }
        extensions.iter().find_map(|extension| {
            let lower = extension.to_ascii_lowercase();
            let mut try_ext = |ext: &str| {
                let mut candidate = base.as_os_str().to_owned();
                candidate.push(ext);
                let path = PathBuf::from(candidate);
                path.is_file().then_some(path)
            };
            try_ext(&lower).or_else(|| (lower != *extension).then(|| try_ext(extension)).flatten())
        })
    };
    let named = Path::new(name);
    if named.is_absolute() || name.contains('/') || name.contains('\\') {
        return resolve(named);
    }
    std::env::split_paths(path).find_map(|dir| resolve(&dir.join(name)))
}

/// This platform's `PATHEXT`: the hub environment's value (or the Windows default) on
/// Windows, `None` elsewhere.
pub fn platform_pathext() -> Option<OsString> {
    if cfg!(windows) {
        Some(
            crate::hub_env::var_os("PATHEXT")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD")),
        )
    } else {
        None
    }
}

/// [`which_with_pathext`] on the hub child PATH with [`platform_pathext`].
pub fn resolve_executable(name: &str) -> Option<PathBuf> {
    which_with_pathext(name, child_path(), platform_pathext().as_deref())
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(not(windows))]
fn default_shell() -> &'static str {
    if cfg!(target_os = "macos") {
        "/bin/zsh"
    } else {
        "/bin/sh"
    }
}

/// Well-known Windows tool directories appended after the current PATH (bun, npm global shims,
/// cargo, user local bin, Git for Windows, WinGet links).
pub fn windows_fallback_dirs(
    home: Option<&Path>,
    appdata: Option<&Path>,
    local_appdata: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(home) = home {
        push(home.join(".bun").join("bin"));
    }
    if let Some(appdata) = appdata {
        push(appdata.join("npm"));
    }
    if let Some(home) = home {
        push(home.join(".cargo").join("bin"));
        push(home.join(".local").join("bin"));
    }
    if let Some(local_appdata) = local_appdata {
        push(local_appdata.join("Programs").join("Git").join("cmd"));
        push(local_appdata.join("Microsoft").join("WinGet").join("Links"));
    }
    dirs
}

/// Well-known tool directories appended after the login and current PATH, in omo's order
/// (bun first, as in its plist), then cargo.
pub fn fallback_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        if home.is_none() {
            return Vec::new();
        }
        let appdata = crate::hub_env::var_os("APPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let local_appdata = crate::hub_env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        return windows_fallback_dirs(home, appdata.as_deref(), local_appdata.as_deref());
    }
    #[cfg(not(windows))]
    {
        let mut dirs = Vec::new();
        if let Some(home) = home {
            dirs.push(home.join(".bun/bin"));
        }
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        if let Some(home) = home {
            dirs.push(home.join(".cargo/bin"));
            dirs.push(home.join(".local/bin"));
        }
        dirs.extend(
            ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
                .into_iter()
                .map(PathBuf::from),
        );
        dirs
    }
}

/// The CLI the hub's own children call back into (`ferryx-cli hub cron run-now`).
pub const FERRYX_CLI: &str = "ferryx-cli";

/// `path` with `cli_dir` appended when `path` finds no [`FERRYX_CLI`] and `cli_dir` holds one;
/// otherwise `path` unchanged, so a CLI the owner put on the PATH keeps precedence.
pub fn with_cli_dir(path: OsString, cli_dir: Option<&Path>, pathext: Option<&OsStr>) -> OsString {
    let Some(dir) = cli_dir else {
        return path;
    };
    if which_with_pathext(FERRYX_CLI, &path, pathext).is_some() {
        return path;
    }
    let beside = std::env::join_paths([dir]).unwrap_or_default();
    if which_with_pathext(FERRYX_CLI, &beside, pathext).is_none() {
        return path;
    }
    let mut entries: Vec<PathBuf> = std::env::split_paths(&path).collect();
    entries.push(dir.to_path_buf());
    std::env::join_paths(entries).unwrap_or(path)
}

/// `extra` (an explicit override), then the login-shell PATH, then the current PATH, then
/// [`fallback_dirs`]. Empty and repeated entries are dropped; the first occurrence wins.
pub fn build_child_path(
    extra: Option<&OsStr>,
    login: Option<&OsStr>,
    current: Option<&OsStr>,
    home: Option<&Path>,
) -> OsString {
    let mut entries: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !entries.contains(&dir) {
            entries.push(dir);
        }
    };
    for list in [extra, login, current].into_iter().flatten() {
        std::env::split_paths(list).for_each(&mut push);
    }
    fallback_dirs(home).into_iter().for_each(&mut push);
    #[cfg(windows)]
    {
        // Git for Windows exposes git through cmd/, but its POSIX tools live in
        // usr/bin/. Cron scripts and verifiers share this child PATH.
        let git_tools: Vec<PathBuf> = entries
            .iter()
            .filter_map(|dir| {
                if !dir.join("git.exe").is_file() {
                    return None;
                }
                let tools = dir.parent()?.join("usr/bin");
                tools.join("sh.exe").is_file().then_some(tools)
            })
            .collect();
        for dir in git_tools {
            if !entries.contains(&dir) {
                entries.push(dir);
            }
        }
    }
    std::env::join_paths(entries).unwrap_or_default()
}

/// PATH printed by `shell -lc`, or `None` when the shell fails, times out, or prints nothing.
/// The value is read from a marked line so login banners on stdout are ignored.
pub fn login_shell_path(shell: &Path, timeout: Duration) -> Option<OsString> {
    let script = format!("printf '\\n{MARKER}%s\\n' \"$PATH\"");
    let mut child = Command::new(shell)
        .arg("-lc")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // A login shell can leave a background child holding stdout; never block past the deadline.
    let text = loop {
        if reader.is_finished() {
            break reader.join().ok()?;
        }
        if Instant::now() >= deadline + Duration::from_millis(200) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if !status?.success() {
        return None;
    }
    parse_marked_path(&text)
}

fn parse_marked_path(text: &str) -> Option<OsString> {
    text.lines()
        .rev()
        .find_map(|line| line.strip_prefix(MARKER))
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(OsString::from)
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn git_installation_tools_are_appended_without_overriding_explicit_path() {
        let root = std::env::temp_dir().join(format!("hub-git-path-{}", uuid::Uuid::new_v4()));
        let cmd = root.join("cmd");
        let tools = root.join("usr/bin");
        std::fs::create_dir_all(&cmd).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(cmd.join("git.exe"), b"").unwrap();
        std::fs::write(tools.join("sh.exe"), b"").unwrap();
        let path = build_child_path(Some(cmd.as_os_str()), None, None, None);
        let dirs: Vec<_> = std::env::split_paths(&path).collect();
        assert_eq!(dirs.first(), Some(&cmd));
        assert_eq!(dirs.last(), Some(&tools));
        let explicit = std::env::join_paths([&tools, &cmd]).unwrap();
        let path = build_child_path(Some(&explicit), None, None, None);
        let dirs: Vec<_> = std::env::split_paths(&path).collect();
        assert_eq!(dirs.first(), Some(&tools));
        assert_eq!(dirs.iter().filter(|dir| **dir == tools).count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("ferryx-child-env-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn split(path: &OsStr) -> Vec<String> {
        std::env::split_paths(path)
            .map(|dir| dir.display().to_string())
            .collect()
    }

    #[test]
    fn the_cli_beside_the_hub_joins_the_path_only_when_the_path_has_none() {
        let app = TempDir::new();
        let other = TempDir::new();
        let bare = std::env::join_paths([other.path()]).unwrap();
        // No CLI beside the hub: the PATH stays as it is.
        assert_eq!(with_cli_dir(bare.clone(), Some(app.path()), None), bare);
        script(app.path(), FERRYX_CLI, "exit 0");
        let joined = with_cli_dir(bare.clone(), Some(app.path()), None);
        assert_eq!(
            split(&joined).last(),
            Some(&app.path().display().to_string())
        );
        assert!(which_in(FERRYX_CLI, &joined).is_some());
        // A CLI already on the PATH keeps precedence.
        script(other.path(), FERRYX_CLI, "exit 0");
        assert_eq!(with_cli_dir(bare.clone(), Some(app.path()), None), bare);
    }

    #[test]
    fn minimal_launchd_path_gains_login_and_well_known_dirs_in_order() {
        let path = build_child_path(
            None,
            Some(OsStr::new("/login/bin:/usr/bin:/bin")),
            Some(OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin")),
            Some(Path::new("/Users/u")),
        );
        assert_eq!(
            split(&path),
            [
                "/login/bin",
                "/usr/bin",
                "/bin",
                "/usr/sbin",
                "/sbin",
                "/Users/u/.bun/bin",
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/Users/u/.cargo/bin",
                "/Users/u/.local/bin",
            ]
        );
    }

    #[test]
    fn without_login_shell_the_fallback_still_has_homebrew_bun_and_cargo() {
        let path = build_child_path(
            None,
            None,
            Some(OsStr::new("/usr/bin:/bin")),
            Some(Path::new("/h")),
        );
        let dirs = split(&path);
        for dir in [
            "/h/.bun/bin",
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/h/.cargo/bin",
        ] {
            assert!(dirs.iter().any(|d| d == dir), "{dir} missing from {dirs:?}");
        }
        assert_eq!(&dirs[..2], ["/usr/bin", "/bin"]);
    }

    #[test]
    fn explicit_extra_path_comes_first_and_empty_entries_are_dropped() {
        let path = build_child_path(
            Some(OsStr::new("/extra::/opt/homebrew/bin")),
            Some(OsStr::new("")),
            None,
            None,
        );
        let dirs = split(&path);
        assert_eq!(&dirs[..2], ["/extra", "/opt/homebrew/bin"]);
        assert_eq!(dirs.iter().filter(|d| *d == "/opt/homebrew/bin").count(), 1);
        assert!(!dirs.iter().any(String::is_empty));
    }

    #[test]
    fn login_shell_path_ignores_banners_and_reads_the_marked_line() {
        let dir = TempDir::new();
        let shell = script(
            dir.path(),
            "fake-shell",
            "echo 'Welcome banner'\nPATH=/from/login:/usr/bin\nexport PATH\nshift\nexec /bin/sh -c \"$1\"",
        );
        let path = login_shell_path(&shell, Duration::from_secs(5)).unwrap();
        assert_eq!(path, OsString::from("/from/login:/usr/bin"));
    }

    #[test]
    fn a_hanging_or_failing_login_shell_falls_back_within_the_timeout() {
        let dir = TempDir::new();
        let hang = script(dir.path(), "hang", "exec sleep 30");
        let started = Instant::now();
        assert!(login_shell_path(&hang, Duration::from_millis(300)).is_none());
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        let fail = script(dir.path(), "fail", "exit 3");
        assert!(login_shell_path(&fail, Duration::from_secs(2)).is_none());
        assert!(
            login_shell_path(Path::new("/nonexistent/shell"), Duration::from_secs(1)).is_none()
        );
    }

    #[test]
    fn which_in_finds_executables_and_honors_absolute_paths() {
        let dir = TempDir::new();
        let tool = script(dir.path(), "imsg", "exit 0");
        std::fs::write(dir.path().join("plain"), "x").unwrap();
        let path = std::env::join_paths([Path::new("/nonexistent"), dir.path()]).unwrap();
        assert_eq!(which_in("imsg", &path), Some(tool.clone()));
        assert_eq!(which_in("plain", &path), None);
        assert_eq!(which_in(tool.to_str().unwrap(), OsStr::new("")), Some(tool));
    }

    #[tokio::test]
    async fn a_command_built_here_finds_a_program_absent_from_the_daemon_path() {
        let dir = TempDir::new();
        script(dir.path(), "ferryx-child-env-probe", "printf ok");
        let path = build_child_path(
            Some(dir.path().as_os_str()),
            None,
            Some(OsStr::new("/usr/bin:/bin")),
            None,
        );
        let mut command = tokio::process::Command::new("ferryx-child-env-probe");
        command.env("PATH", &path);
        let output = command.output().await.unwrap();
        assert_eq!(output.stdout, b"ok");
    }

    #[test]
    fn a_bare_program_is_resolved_on_the_child_path_before_the_spawn() {
        let dir = TempDir::new();
        let tool = script(dir.path(), "ferryx-spawn-probe", "exit 0");
        let path = std::env::join_paths([Path::new("/nonexistent"), dir.path()]).unwrap();
        // Resolved here, so std can `posix_spawn` instead of forking the daemon to search PATH.
        assert_eq!(
            spawn_program(OsStr::new("ferryx-spawn-probe"), &path),
            tool.into_os_string()
        );
        // A name found nowhere stays bare and still fails the spawn with `NotFound`.
        assert_eq!(
            spawn_program(OsStr::new("ferryx-spawn-missing"), &path),
            OsString::from("ferryx-spawn-missing")
        );
        // A program given as a path is run as given.
        assert_eq!(
            spawn_program(OsStr::new("./ferryx-spawn-probe"), &path),
            OsString::from("./ferryx-spawn-probe")
        );
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn resolve_home_dir_falls_back_to_userprofile_when_home_is_absent_or_empty() {
        let userprofile = PathBuf::from(r"C:\Users\Alice");
        assert_eq!(
            resolve_home_dir_from(|key| match key {
                "USERPROFILE" => Some(userprofile.as_os_str().to_owned()),
                _ => None,
            }),
            Some(userprofile.clone())
        );
        assert_eq!(
            resolve_home_dir_from(|key| match key {
                "HOME" => Some(OsString::new()),
                "USERPROFILE" => Some(userprofile.as_os_str().to_owned()),
                _ => None,
            }),
            Some(userprofile)
        );
        assert_eq!(
            resolve_home_dir_from(|key| match key {
                "HOME" => Some(OsString::from("/Users/alice")),
                "USERPROFILE" => Some(OsString::from(r"C:\Users\Alice")),
                _ => None,
            }),
            Some(PathBuf::from("/Users/alice"))
        );
        assert_eq!(resolve_home_dir_from(|_| None), None);
    }

    #[test]
    fn windows_fallback_dirs_include_bun_npm_cargo_local_git_and_winget_without_posix_roots() {
        let home = Path::new("/win/Users/Alice");
        let appdata = Path::new("/win/Users/Alice/AppData/Roaming");
        let local_appdata = Path::new("/win/Users/Alice/AppData/Local");
        let dirs = windows_fallback_dirs(Some(home), Some(appdata), Some(local_appdata));
        assert_eq!(
            dirs,
            vec![
                home.join(".bun").join("bin"),
                appdata.join("npm"),
                home.join(".cargo").join("bin"),
                home.join(".local").join("bin"),
                local_appdata.join("Programs").join("Git").join("cmd"),
                local_appdata.join("Microsoft").join("WinGet").join("Links"),
            ]
        );
        assert!(!dirs.iter().any(|dir| dir == Path::new("/opt/homebrew/bin")));
        assert!(!dirs.iter().any(|dir| dir == Path::new("/usr/bin")));
    }

    #[test]
    fn spawn_program_with_pathext_resolves_bare_windows_shims_and_leaves_paths_alone() {
        let root = std::env::temp_dir().join(format!(
            "ferryx-spawn-pathext-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let npm = root.join("npm");
        let bin = root.join("bin");
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let claude_cmd = npm.join("claude.cmd");
        let mhc_exe = bin.join("mhc.exe");
        let mhc_cmd = bin.join("mhc.cmd");
        std::fs::write(&claude_cmd, b"@echo off\r\n").unwrap();
        std::fs::write(&mhc_exe, b"").unwrap();
        std::fs::write(&mhc_cmd, b"@echo off\r\n").unwrap();

        let path = std::env::join_paths([&npm, &bin]).unwrap();
        let pathext = OsStr::new(".COM;.EXE;.BAT;.CMD");

        assert_eq!(
            spawn_program_with_pathext(OsStr::new("claude"), &path, Some(pathext)),
            claude_cmd.clone().into_os_string()
        );
        assert_eq!(
            spawn_program_with_pathext(OsStr::new("claude.cmd"), &path, Some(pathext)),
            claude_cmd.into_os_string()
        );
        // .EXE precedes .CMD per PATHEXT order.
        assert_eq!(
            spawn_program_with_pathext(OsStr::new("mhc"), &path, Some(pathext)),
            mhc_exe.into_os_string()
        );
        // Missing programs stay bare so spawn surfaces NotFound.
        assert_eq!(
            spawn_program_with_pathext(OsStr::new("missing-cli"), &path, Some(pathext)),
            OsString::from("missing-cli")
        );
        // Relative paths with path separators are kept verbatim.
        assert_eq!(
            spawn_program_with_pathext(OsStr::new(r".\claude"), &path, Some(pathext)),
            OsString::from(r".\claude")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
