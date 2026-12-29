//! The PATH agents and panes are resolved against: the process PATH, the login shell's and
//! the app-bundle fallbacks, plus executable lookup in it.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

static SEARCH_PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();
/// Set when the user has a login shell but it did not report its PATH in time.
static LOGIN_PATH_MISSED: AtomicBool = AtomicBool::new(false);

pub fn search_paths() -> &'static [PathBuf] {
    SEARCH_PATHS
        .get_or_init(|| {
            let mut dirs: Vec<PathBuf> = Vec::new();
            let mut push_all = |value: OsString| {
                for dir in env::split_paths(&value) {
                    if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
                        dirs.push(dir);
                    }
                }
            };
            if let Some(value) = env::var_os("PATH") {
                push_all(value);
            }
            match login_shell_path() {
                Some(value) => push_all(value),
                None if env::var("SHELL").is_ok_and(|shell| !shell.trim().is_empty()) => {
                    LOGIN_PATH_MISSED.store(true, Ordering::Relaxed);
                }
                None => {}
            }
            // Probed last: a user-installed binary on PATH must always win over a bundle copy.
            append_bundle_fallback_dirs(&mut dirs, &platform_bundle_fallback_candidates());
            dirs
        })
        .as_slice()
}

/// True when `search_paths()` lacks the login shell's PATH: it is not resolved yet, or the login
/// shell did not report it in time. A program missing from it may then still be on the PATH the
/// shell a pane spawns through has.
pub fn login_path_unknown() -> bool {
    SEARCH_PATHS.get().is_none() || LOGIN_PATH_MISSED.load(Ordering::Relaxed)
}

/// `search_paths()` once it has been resolved, without ever resolving it: for a caller on a
/// tokio worker, which must not wait on the login shell.
pub fn resolved_search_paths() -> Option<&'static [PathBuf]> {
    SEARCH_PATHS.get().map(Vec::as_slice)
}

/// Resolves `search_paths()` on a blocking worker, so the login shell it runs never blocks a
/// tokio worker. Called once at daemon boot.
pub fn prewarm_search_paths() {
    tokio::spawn(async {
        if let Err(error) =
            ferryx_foundation::blocking::run_blocking(|| Ok(search_paths().len())).await
        {
            tracing::warn!(%error, "Login PATH prewarm failed");
        }
    });
}

/// Waits at most `budget` for `search_paths()` to be resolved, resolving it on a blocking worker
/// when nothing has yet. Past the budget the caller proceeds; its own blocking worker then waits
/// for the same one-time resolution, which the login shell bounds.
pub async fn await_search_paths(budget: Duration) {
    if SEARCH_PATHS.get().is_some() {
        return;
    }
    let resolve = ferryx_foundation::blocking::run_blocking(|| Ok(search_paths().len()));
    if tokio::time::timeout(budget, resolve).await.is_err() {
        tracing::debug!("Login PATH still resolving; spawning without waiting for it");
    }
}

/// Appends app-bundle bin directories to `dirs` when the probe binary inside them is executable.
///
/// Pure and cross-platform so the precedence rule is testable without the real `/Applications`
/// tree; `search_paths()` calls it after PATH so a user-installed binary always wins.
pub fn append_bundle_fallback_dirs(dirs: &mut Vec<PathBuf>, candidates: &[(&Path, &str)]) {
    for (bin_dir, probe_binary_name) in candidates {
        if bin_dir.as_os_str().is_empty() {
            continue;
        }
        let dir_buf = bin_dir.to_path_buf();
        if !dirs.contains(&dir_buf) && is_executable_file(&bin_dir.join(probe_binary_name)) {
            dirs.push(dir_buf);
        }
    }
}

// A GUI `.app` or a launchd daemon inherits neither the user's login-shell PATH nor the
// Homebrew/`~/.local/bin` entries a terminal export would add, so an agent shipped inside
// another app bundle stays invisible even though the bundle sits in /Applications. Probed
// after PATH (see `search_paths`) so a user-installed binary always takes precedence.
#[cfg(target_os = "macos")]
const MACOS_BUNDLE_FALLBACK_CANDIDATES: &[(&str, &str)] = &[(
    "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin",
    "codex",
)];

// `Path::new` is not const-stable, so the `&Path` view is built here rather than in the const.
#[cfg(target_os = "macos")]
fn platform_bundle_fallback_candidates() -> Vec<(&'static Path, &'static str)> {
    MACOS_BUNDLE_FALLBACK_CANDIDATES
        .iter()
        .map(|&(bin_dir, probe_binary_name)| (Path::new(bin_dir), probe_binary_name))
        .collect()
}

/// Every other target has no app-bundle layout to probe; the call site stays unconditional so
/// the helper above is live on all platforms and never trips `dead_code`.
#[cfg(not(target_os = "macos"))]
fn platform_bundle_fallback_candidates() -> Vec<(&'static Path, &'static str)> {
    Vec::new()
}

// Terminals spawn through the user's login shell, so its PATH (Homebrew, nvm,
// mise, ~/.local/bin) is the search space that matches what a launched agent
// would actually resolve against - the GUI process PATH alone misses most of it.
//
// The wait below is bounded because of a measured hang: `-lic` makes the shell
// source the user's whole rc chain, and on a host whose rc chain runs `pyenv
// rehash` (pyenv's 60 s lock wait) the spawned child outlives any fixed caller
// budget - a live sample showed `zsh -lic printf %s "$PATH"` hanging alongside
// an 18 s-old `pyenv-rehash`, with `zsh -lic true` measuring 60.41 s wall, so
// session creation (`POST /api/v1/sessions`) never returned inside its 10 s
// budget. Resolution is now capped: on expiry the child is killed and reaped,
// and `None` keeps meaning "could not resolve", so callers fall back to the
// process PATH that `search_paths()` already collected.
//
// The daemon resolves it at boot through `prewarm_search_paths`, and a spawn waits for that
// value at most 2 s through `await_search_paths`; both run it on a blocking worker, so a spawn
// never makes a tokio worker wait on the login shell.
fn login_shell_path() -> Option<OsString> {
    // 2 s: a healthy login shell resolves PATH in the tens-to-hundreds of ms
    // range (the measured pathological case was 60 s, 30x this bound), this
    // OnceLock runs at most once per process, and the caller's session-creation
    // budget is 10 s - leaving room for the rest of spawn on the fallback path.
    const RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    let shell = env::var("SHELL").ok().filter(|s| !s.trim().is_empty())?;
    let mut command = ferryx_foundation::util::no_window_command(&shell);
    command
        .args(["-lic", "printf %s \"$PATH\""])
        .env("PROMPT_EOL_MARK", "")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        // Captured-and-discarded, matching the old `.output()` semantics; we
        // never read stderr, so piping it could let a chatty rc chain fill the
        // pipe and trip the deadline.
        .stderr(std::process::Stdio::null());
    without_controlling_terminal(&mut command);
    let mut child = command.spawn().ok()?;
    // Drain stdout on its own thread so a shell that writes more than a pipe
    // buffer cannot block on write until the deadline kills it (same pattern as
    // `run_clipboard_tool` in clipboard_image.rs).
    let Some(mut stdout_pipe) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let drain = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout_pipe, &mut bytes);
        bytes
    });
    let deadline = std::time::Instant::now() + RESOLVE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // Deadline expired or the child is unreapable: kill so it cannot
            // leak, then reap it, and treat the resolution as "could not
            // resolve" (None). Note this reaps the direct child only; a
            // grandchild the rc chain already spawned (e.g. `pyenv-rehash`)
            // is orphaned and finishes on its own.
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = drain.join();
                return None;
            }
        }
    };
    let bytes = drain.join().unwrap_or_default();
    if !status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&bytes).trim().to_string();
    if value.is_empty() {
        return None;
    }
    Some(OsString::from(value))
}

/// Runs the child in a new session with no controlling terminal.
///
/// `-i` turns on job control, and an interactive shell that inherits a terminal makes its own
/// process group that terminal's foreground group. When this process was started from a terminal
/// (the app binary run as a command), the shell took that terminal; once the deadline above killed
/// it, the foreground stayed with a dead group and the user's shell or agent stopped on its next
/// read with "suspended (tty input)". A child with no controlling terminal cannot take one.
#[cfg(unix)]
fn without_controlling_terminal(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY:
    // Category: Foreign Function Interface (FFI).
    // Invariant: `pre_exec` runs between fork and exec, where only async-signal-safe calls are
    // legal; `setsid` qualifies - it takes no pointers, allocates nothing, and returns a value
    // instead of unwinding. A failure is returned as an `io::Error`, which fails the spawn.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Windows consoles have no foreground process group for a child to take.
#[cfg(not(unix))]
fn without_controlling_terminal(_command: &mut std::process::Command) {}

pub fn resolve_binary(name: &str, search_paths: &[PathBuf]) -> Option<PathBuf> {
    resolve_binary_with_env(
        name,
        search_paths,
        cfg!(windows),
        env::var("PATHEXT").ok().as_deref(),
    )
}

fn resolve_binary_with_env(
    name: &str,
    search_paths: &[PathBuf],
    windows: bool,
    pathext: Option<&str>,
) -> Option<PathBuf> {
    if name.contains('/') || name.contains('\\') {
        return None;
    }
    if windows {
        // Only extensions with a supported native or command-script launch policy.
        let extensions: Vec<String> = pathext
            .unwrap_or(".COM;.EXE;.BAT;.CMD")
            .split(';')
            .map(|ext| ext.trim().to_ascii_lowercase())
            .filter(|ext| matches!(ext.as_str(), ".com" | ".exe" | ".bat" | ".cmd"))
            .collect();
        let candidates: Vec<String> = if Path::new(name).extension().is_some() {
            if !extensions
                .iter()
                .any(|ext| name.to_ascii_lowercase().ends_with(ext))
            {
                return None;
            }
            vec![name.to_string()]
        } else {
            extensions
                .iter()
                .map(|ext| format!("{name}{ext}"))
                .collect()
        };
        for dir in search_paths {
            for candidate in &candidates {
                // Preserve the directory entry's spelling on both case-sensitive and
                // case-insensitive filesystems (the returned path is displayed in the UI).
                if let Ok(entries) = std::fs::read_dir(dir) {
                    if let Some(path) = entries
                        .filter_map(Result::ok)
                        .find(|entry| {
                            entry
                                .file_name()
                                .to_string_lossy()
                                .eq_ignore_ascii_case(candidate)
                                && entry.path().is_file()
                        })
                        .map(|entry| entry.path())
                    {
                        return Some(path);
                    }
                }
            }
        }
        return None;
    }
    search_paths
        .iter()
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The login-shell probe must not be able to take the terminal of the process that ran it.
    /// A child in its own session has no controlling terminal, so `/dev/tty` cannot be opened.
    #[cfg(unix)]
    #[test]
    fn login_shell_probe_child_has_no_controlling_terminal() {
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "if (exec 3</dev/tty) 2>/dev/null; then echo has-tty; else echo no-tty; fi; ps -o pgid= -p $$"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        without_controlling_terminal(&mut command);
        let output = command.output().expect("spawn probe child");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.starts_with("no-tty"),
            "child still has a controlling terminal: {text}"
        );
        let own_group = unsafe { libc::getpgrp() } as u32;
        let child_group: u32 = text
            .lines()
            .nth(1)
            .and_then(|line| line.split_whitespace().last())
            .and_then(|pgid| pgid.parse().ok())
            .expect("child pgid");
        assert_ne!(
            child_group, own_group,
            "child must lead its own session and group"
        );
    }

    #[cfg(unix)]
    fn write_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().expect("parent dir")).expect("create dir");
        std::fs::write(path, b"#!/bin/sh\n").expect("write file");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }

    // Given only a bundle copy of codex and an empty PATH dir list,
    // when the bundle fallback runs, then the bundle bin dir is appended and codex resolves.
    #[cfg(unix)]
    #[test]
    fn bundle_fallback_supplies_codex_when_path_has_none() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bundle_bin = temp
            .path()
            .join("ChatGPT.app/Contents/Resources/codex-cli/bin");
        write_mode(&bundle_bin.join("codex"), 0o755);

        let mut dirs: Vec<PathBuf> = Vec::new();
        append_bundle_fallback_dirs(&mut dirs, &[(bundle_bin.as_path(), "codex")]);

        assert_eq!(dirs, vec![bundle_bin.clone()]);
        assert_eq!(
            resolve_binary("codex", &dirs),
            Some(bundle_bin.join("codex"))
        );
    }

    // Given a PATH bin dir ahead of the bundle fallback, both holding codex,
    // when both are offered, then the PATH copy wins.
    #[cfg(unix)]
    #[test]
    fn path_binary_takes_precedence_over_bundle_fallback() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path_bin = temp.path().join("path-bin");
        write_mode(&path_bin.join("codex"), 0o755);
        let bundle_bin = temp
            .path()
            .join("ChatGPT.app/Contents/Resources/codex-cli/bin");
        write_mode(&bundle_bin.join("codex"), 0o755);

        let mut dirs: Vec<PathBuf> = vec![path_bin.clone()];
        append_bundle_fallback_dirs(&mut dirs, &[(bundle_bin.as_path(), "codex")]);

        assert_eq!(resolve_binary("codex", &dirs), Some(path_bin.join("codex")));
    }

    // Given a non-executable codex file and a missing bundle dir,
    // when the bundle fallback runs, then neither is appended.
    #[cfg(unix)]
    #[test]
    fn bundle_fallback_skips_non_executable_and_missing_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let plain_bin = temp.path().join("plain/bin");
        write_mode(&plain_bin.join("codex"), 0o644);
        let missing_bin = temp.path().join("missing/bin");

        let mut dirs: Vec<PathBuf> = Vec::new();
        append_bundle_fallback_dirs(
            &mut dirs,
            &[
                (plain_bin.as_path(), "codex"),
                (missing_bin.as_path(), "codex"),
            ],
        );

        assert!(dirs.is_empty(), "unexpected dirs: {dirs:?}");
        assert_eq!(resolve_binary("codex", &dirs), None);
    }

    // Given the bundle dir already present in the search path,
    // when the bundle fallback runs, then it is not pushed a second time.
    #[cfg(unix)]
    #[test]
    fn bundle_fallback_does_not_duplicate_an_existing_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bundle_bin = temp
            .path()
            .join("ChatGPT.app/Contents/Resources/codex-cli/bin");
        write_mode(&bundle_bin.join("codex"), 0o755);

        let mut dirs: Vec<PathBuf> = vec![bundle_bin.clone()];
        append_bundle_fallback_dirs(&mut dirs, &[(bundle_bin.as_path(), "codex")]);

        assert_eq!(dirs, vec![bundle_bin]);
    }

    // Given the absolute bundle binary path, when resolution runs, then the `/` rejection still
    // holds: the fallback dir is a search root, never an absolute binary path for the resolver.
    #[test]
    fn resolve_binary_rejects_the_absolute_bundle_binary_path() {
        let dirs = [PathBuf::from(
            "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin",
        )];
        assert_eq!(
            resolve_binary(
                "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex",
                &dirs
            ),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_bundle_candidates_include_the_chatgpt_codex_bin_dir() {
        let bin_dirs: Vec<&Path> = platform_bundle_fallback_candidates()
            .iter()
            .map(|(bin_dir, _)| *bin_dir)
            .collect();
        assert!(bin_dirs.contains(&Path::new(
            "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin"
        )));
    }
}

#[cfg(test)]
mod p09_tests {
    use super::*;

    #[test]
    fn windows_pathext_order_case_and_explicit_extension() {
        let dir = std::env::temp_dir().join(format!("p09-path-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let result = std::panic::catch_unwind(|| {
            for ext in ["EXE", "COM", "CmD", "bat"] {
                std::fs::write(dir.join(format!("fixture.{ext}")), b"fixture").unwrap();
            }
            for (extensions, expected) in [
                (".EXE;.COM;.CMD;.BAT", "fixture.EXE"),
                (".COM;.EXE;.CMD;.BAT", "fixture.COM"),
                (".CMD;.BAT;.EXE", "fixture.CmD"),
                (".BAT;.CMD", "fixture.bat"),
            ] {
                assert_eq!(
                    resolve_binary_with_env(
                        "fixture",
                        std::slice::from_ref(&dir),
                        true,
                        Some(extensions)
                    ),
                    Some(dir.join(expected))
                );
            }
            assert_eq!(
                resolve_binary_with_env(
                    "FIXTURE.cmd",
                    std::slice::from_ref(&dir),
                    true,
                    Some(".CMD")
                ),
                Some(dir.join("fixture.CmD"))
            );
            std::fs::write(dir.join("data.txt"), b"data").unwrap();
            assert_eq!(
                resolve_binary_with_env(
                    "data.txt",
                    std::slice::from_ref(&dir),
                    true,
                    Some(".TXT;.CMD")
                ),
                None
            );
            assert_eq!(
                resolve_binary_with_env(
                    "../fixture",
                    std::slice::from_ref(&dir),
                    true,
                    Some(".EXE")
                ),
                None
            );
        });
        std::fs::remove_dir_all(&dir).unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_requires_executable_permission() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("p09-unix-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let result = std::panic::catch_unwind(|| {
            let file = dir.join("fixture");
            std::fs::write(&file, b"fixture").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                resolve_binary_with_env("fixture", std::slice::from_ref(&dir), false, None),
                None
            );
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                resolve_binary_with_env("fixture", std::slice::from_ref(&dir), false, None),
                Some(file)
            );
        });
        std::fs::remove_dir_all(&dir).unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }
}
