//! The default shell a pane starts and the PATH it is looked up in.

use portable_pty::CommandBuilder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPlatform {
    Windows,
    MacOS,
    Linux,
}

impl TargetPlatform {
    pub const CURRENT: TargetPlatform = if cfg!(windows) {
        TargetPlatform::Windows
    } else if cfg!(target_os = "macos") {
        TargetPlatform::MacOS
    } else {
        TargetPlatform::Linux
    };

    #[allow(non_upper_case_globals)]
    pub const Current: TargetPlatform = Self::CURRENT;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommandPlan {
    pub program: String,
    pub args: Vec<String>,
}

pub fn resolve_shell_command_pure<P, E>(
    preference: Option<&str>,
    platform: TargetPlatform,
    is_executable_on_path: P,
    get_env: E,
) -> ShellCommandPlan
where
    P: Fn(&str) -> bool,
    E: Fn(&str) -> Option<String>,
{
    let clean_pref = preference
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"));

    match platform {
        TargetPlatform::Windows => match clean_pref {
            Some("pwsh") | Some("pwsh.exe") => ShellCommandPlan {
                program: "pwsh.exe".to_string(),
                args: Vec::new(),
            },
            Some("powershell") | Some("powershell.exe") => ShellCommandPlan {
                program: "powershell.exe".to_string(),
                args: Vec::new(),
            },
            Some("cmd") | Some("cmd.exe") => ShellCommandPlan {
                program: "cmd.exe".to_string(),
                args: Vec::new(),
            },
            Some("wsl") | Some("wsl.exe") => ShellCommandPlan {
                program: "wsl.exe".to_string(),
                args: Vec::new(),
            },
            Some(custom) => ShellCommandPlan {
                program: custom.to_string(),
                args: Vec::new(),
            },
            None => {
                let program = if is_executable_on_path("pwsh.exe") || is_executable_on_path("pwsh")
                {
                    "pwsh.exe"
                } else {
                    "powershell.exe"
                };
                ShellCommandPlan {
                    program: program.to_string(),
                    args: Vec::new(),
                }
            }
        },
        TargetPlatform::MacOS => match clean_pref {
            Some(custom) => ShellCommandPlan {
                program: custom.to_string(),
                args: Vec::new(),
            },
            None => {
                let program = get_env("SHELL")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "/bin/zsh".to_string());
                ShellCommandPlan {
                    program,
                    // Login shells source ~/.zprofile, where Homebrew's brew shellenv and
                    // similar PATH setup live. Without this, GUI-launched daemons pass a
                    // minimal PATH and panes lose /opt/homebrew/bin entirely (starship,
                    // brew, etc. "command not found"). Matches Ghostty's login default.
                    args: vec!["-l".to_string()],
                }
            }
        },
        TargetPlatform::Linux => match clean_pref {
            Some(custom) => ShellCommandPlan {
                program: custom.to_string(),
                args: Vec::new(),
            },
            None => {
                let program = resolve_linux_default_shell(
                    get_env("SHELL"),
                    |path: &str| std::path::Path::new(path).exists(),
                    |exe: &str| is_executable_on_path(exe),
                );
                ShellCommandPlan {
                    program,
                    args: vec!["-l".to_string()],
                }
            }
        },
    }
}

/// Linux has no guaranteed login shell. `SHELL` wins when the user set it, but a
/// headless (systemd-launched) gateway has none, and Alpine/busybox, NixOS and
/// minimal container images ship no bash at all - spawning a nonexistent
/// `/bin/bash` fails the pane outright. Prefer `/bin/bash` only when it really
/// exists, then `/bin/sh`, then `sh` resolved through PATH at exec time.
fn resolve_linux_default_shell<P, X>(shell_env: Option<String>, exists: X, is_on_path: P) -> String
where
    P: Fn(&str) -> bool,
    X: Fn(&str) -> bool,
{
    if let Some(shell) = shell_env
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return shell;
    }
    if exists("/bin/bash") {
        return "/bin/bash".to_string();
    }
    if exists("/bin/sh") {
        return "/bin/sh".to_string();
    }
    if is_on_path("sh") {
        return "sh".to_string();
    }
    "sh".to_string()
}

#[cfg(any(test, feature = "test-support"))]
pub type PathDiscovery = std::sync::Arc<dyn Fn() -> Vec<std::path::PathBuf> + Send + Sync>;
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static PATH_DISCOVERY: std::cell::RefCell<Option<PathDiscovery>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
pub fn with_path_discovery<T>(discovery: PathDiscovery, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<PathDiscovery>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PATH_DISCOVERY.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(PATH_DISCOVERY.with(|slot| slot.replace(Some(discovery))));
    work()
}

pub fn legacy_search_paths() -> Vec<std::path::PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(discovery) = PATH_DISCOVERY.with(|slot| slot.borrow().clone()) {
        return discovery();
    }
    // `search_paths()` now hands out the process-wide slice instead of cloning it on every call;
    // this legacy `Vec`-returning wrapper is the one place that still needs an owned copy.
    crate::search_paths::search_paths().to_vec()
}

pub fn is_on_path(exe: &str) -> bool {
    let search_paths = legacy_search_paths();
    if search_paths.iter().any(|dir| dir.join(exe).is_file()) {
        return true;
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let full = dir.join(exe);
            if full.is_file() {
                return true;
            }
        }
    }
    false
}

/// Reliable ordinary shells never consult the legacy login-shell PATH cache.
/// Lookup uses the command's inherited environment, including Windows PATHEXT.
#[cfg(any(test, feature = "test-support"))]
pub fn resolve_ordinary_shell_command(
    preference: Option<&str>,
) -> Result<CommandBuilder, crate::PtyError> {
    let environment = CommandBuilder::new("");
    ordinary_shell_command_with_env(preference, TargetPlatform::CURRENT, |key| {
        environment.get_env(key).map(std::ffi::OsStr::to_os_string)
    })
}

#[cfg(any(test, feature = "test-support"))]
fn ordinary_shell_command_with_env<E>(
    preference: Option<&str>,
    platform: TargetPlatform,
    get_env: E,
) -> Result<CommandBuilder, crate::PtyError>
where
    E: Fn(&str) -> Option<std::ffi::OsString>,
{
    let paths: Vec<_> = get_env("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    let extensions = get_env("PATHEXT");
    let lookup =
        |program: &str| inherited_executable(program, &paths, extensions.as_deref(), platform);
    let plan = resolve_shell_command_pure(
        preference,
        platform,
        |program| lookup(program).is_some(),
        |key| get_env(key).and_then(|value| value.into_string().ok()),
    );
    let program = if plan.program.contains('/') || plan.program.contains('\\') {
        std::path::PathBuf::from(&plan.program)
    } else {
        lookup(&plan.program).ok_or_else(|| {
            crate::PtyError::SpawnError(format!(
                "Shell '{}' was not found in inherited PATH; configure an absolute path",
                plan.program
            ))
        })?
    };
    let mut command = CommandBuilder::new(program);
    command.args(&plan.args);
    Ok(command)
}

#[cfg(any(test, feature = "test-support"))]
fn inherited_executable(
    program: &str,
    paths: &[std::path::PathBuf],
    pathext: Option<&std::ffi::OsStr>,
    platform: TargetPlatform,
) -> Option<std::path::PathBuf> {
    let extensions: Vec<_> = match platform {
        TargetPlatform::Windows => pathext
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or(".COM;.EXE;.BAT;.CMD")
            .split(';')
            .filter(|extension| !extension.is_empty())
            .collect(),
        TargetPlatform::MacOS | TargetPlatform::Linux => Vec::new(),
    };
    for dir in paths {
        let candidate = dir.join(program);
        if inherited_candidate_is_executable(&candidate, platform) {
            return Some(candidate);
        }
        if std::path::Path::new(program).extension().is_none() {
            for extension in &extensions {
                let candidate = dir.join(format!("{program}{extension}"));
                if inherited_candidate_is_executable(&candidate, platform) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(any(test, feature = "test-support"))]
fn inherited_candidate_is_executable(path: &std::path::Path, platform: TargetPlatform) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if platform != TargetPlatform::Windows {
            return std::fs::metadata(path)
                .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
                .unwrap_or(false);
        }
    }
    #[cfg(not(unix))]
    let _ = platform;
    path.is_file()
}

pub fn resolve_shell_command(preference: Option<&str>) -> CommandBuilder {
    let plan = resolve_shell_command_pure(preference, TargetPlatform::CURRENT, is_on_path, |var| {
        std::env::var(var).ok()
    });
    let mut cmd = CommandBuilder::new(&plan.program);
    for arg in &plan.args {
        cmd.arg(arg);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_ordinary_shell_inherited_path_and_arguments() {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("custom-shell");
        std::fs::write(&executable, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = std::env::join_paths([root.path()]).unwrap();
        let command =
            ordinary_shell_command_with_env(Some("custom-shell"), TargetPlatform::Linux, |key| {
                (key == "PATH").then(|| path.clone())
            })
            .unwrap();
        assert_eq!(command.get_argv(), &[executable.into_os_string()]);
        let login = ordinary_shell_command_with_env(None, TargetPlatform::MacOS, |key| {
            (key == "SHELL").then(|| std::ffi::OsString::from("/custom/login-shell"))
        })
        .unwrap();
        assert_eq!(login.get_argv(), &["/custom/login-shell", "-l"]);
        let missing =
            ordinary_shell_command_with_env(Some("missing-shell"), TargetPlatform::Linux, |_| None);
        assert!(matches!(
            missing,
            Err(crate::PtyError::SpawnError(_))
        ));
    }

    #[test]
    fn preparation_ordinary_shell_windows_pathext_and_default() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("pwsh.exe"), b"").unwrap();
        std::fs::write(root.path().join("custom.CMD"), b"").unwrap();
        let path = std::env::join_paths([root.path()]).unwrap();
        // The environment lookup is written inline at each call site: a closure stored in a local
        // binding is not inferred as higher-ranked over its `&str` key, so it cannot satisfy the
        // `Fn(&str)` bound ("implementation of `Fn` is not general enough").
        let default =
            ordinary_shell_command_with_env(None, TargetPlatform::Windows, |key| match key {
                "PATH" => Some(path.clone()),
                "PATHEXT" => Some(std::ffi::OsString::from(".CMD;.EXE")),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            default.get_argv(),
            &[root.path().join("pwsh.exe").into_os_string()]
        );
        let custom = ordinary_shell_command_with_env(
            Some("custom"),
            TargetPlatform::Windows,
            |key| match key {
                "PATH" => Some(path.clone()),
                "PATHEXT" => Some(std::ffi::OsString::from(".CMD;.EXE")),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(
            custom.get_argv(),
            &[root.path().join("custom.CMD").into_os_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn preparation_inherited_path_skips_non_executable_shadow() {
        use std::os::unix::fs::PermissionsExt;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for (root, mode) in [(first.path(), 0o600), (second.path(), 0o700)] {
            let executable = root.join("custom-shell");
            std::fs::write(&executable, b"").unwrap();
            std::fs::set_permissions(executable, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let resolved = inherited_executable(
            "custom-shell",
            &[first.path().to_owned(), second.path().to_owned()],
            None,
            TargetPlatform::Linux,
        );
        assert_eq!(resolved, Some(second.path().join("custom-shell")));
    }

    #[test]
    fn test_windows_explicit_choices() {
        for (pref, expected) in [
            ("pwsh", "pwsh.exe"),
            ("powershell", "powershell.exe"),
            ("cmd", "cmd.exe"),
            ("wsl", "wsl.exe"),
        ] {
            let plan = resolve_shell_command_pure(
                Some(pref),
                TargetPlatform::Windows,
                |_| false,
                |_| None,
            );
            assert_eq!(
                plan,
                ShellCommandPlan {
                    program: expected.to_string(),
                    args: vec![],
                },
                "failed for preference: {}",
                pref
            );
        }
    }

    #[test]
    fn test_custom_path_passthrough() {
        let custom_win = "C:\\Tools\\nu.exe";
        let plan_win = resolve_shell_command_pure(
            Some(custom_win),
            TargetPlatform::Windows,
            |_| false,
            |_| None,
        );
        assert_eq!(
            plan_win,
            ShellCommandPlan {
                program: custom_win.to_string(),
                args: vec![],
            }
        );

        let custom_unix = "/usr/local/bin/fish";
        let plan_mac = resolve_shell_command_pure(
            Some(custom_unix),
            TargetPlatform::MacOS,
            |_| false,
            |_| None,
        );
        assert_eq!(
            plan_mac,
            ShellCommandPlan {
                program: custom_unix.to_string(),
                args: vec![],
            }
        );
    }

    #[test]
    fn test_linux_default() {
        let with_env = resolve_shell_command_pure(
            None,
            TargetPlatform::Linux,
            |_| false,
            |var| {
                if var == "SHELL" {
                    Some("/bin/zsh".into())
                } else {
                    None
                }
            },
        );
        assert_eq!(
            with_env,
            ShellCommandPlan {
                program: "/bin/zsh".to_string(),
                args: vec!["-l".to_string()],
            }
        );

        let without_env =
            resolve_shell_command_pure(None, TargetPlatform::Linux, |_| false, |_| None);
        let expected_program = if std::path::Path::new("/bin/bash").exists() {
            "/bin/bash"
        } else if std::path::Path::new("/bin/sh").exists() {
            "/bin/sh"
        } else {
            "sh"
        };
        assert_eq!(
            without_env,
            ShellCommandPlan {
                program: expected_program.to_string(),
                args: vec!["-l".to_string()],
            }
        );
    }

    #[test]
    fn test_linux_default_shell_falls_back_when_bash_missing() {
        // Alpine/busybox, NixOS and minimal container images: no /bin/bash.
        let with_sh =
            resolve_linux_default_shell(None, |path: &str| path == "/bin/sh", |_: &str| false);
        assert_eq!(with_sh, "/bin/sh");

        // `/bin/sh` is absent but `sh` resolves through PATH: return the bare
        // name so exec resolves it, rather than a path that does not exist.
        let via_path = resolve_linux_default_shell(None, |_: &str| false, |exe: &str| exe == "sh");
        assert_eq!(via_path, "sh");

        // Nothing found anywhere: keep a bare `sh` for exec-time resolution.
        let last_resort = resolve_linux_default_shell(None, |_: &str| false, |_: &str| false);
        assert_eq!(last_resort, "sh");

        // An existing bash wins over the fallbacks, and `$SHELL` wins over bash unless blank.
        let bash =
            resolve_linux_default_shell(None, |path: &str| path == "/bin/bash", |_: &str| false);
        assert_eq!(bash, "/bin/bash");

        let from_env = resolve_linux_default_shell(
            Some("  /usr/bin/fish\n".to_string()),
            |_: &str| true,
            |_: &str| true,
        );
        assert_eq!(from_env, "/usr/bin/fish");

        let blank_env =
            resolve_linux_default_shell(Some("   ".to_string()), |_: &str| false, |_: &str| false);
        assert_eq!(blank_env, "sh");
    }

    #[test]
    fn test_empty_and_whitespace_preference_treated_as_default() {
        for pref in [
            None,
            Some(""),
            Some("   "),
            Some("\t\n"),
            Some("default"),
            Some("DEFAULT"),
        ] {
            let plan_mac =
                resolve_shell_command_pure(pref, TargetPlatform::MacOS, |_| false, |_| None);
            assert_eq!(
                plan_mac,
                ShellCommandPlan {
                    program: "/bin/zsh".to_string(),
                    args: vec!["-l".to_string()],
                },
                "failed for macos pref: {:?}",
                pref
            );

            let plan_win = resolve_shell_command_pure(
                pref,
                TargetPlatform::Windows,
                |exe| exe == "pwsh.exe",
                |_| None,
            );
            assert_eq!(
                plan_win,
                ShellCommandPlan {
                    program: "pwsh.exe".to_string(),
                    args: vec![],
                },
                "failed for windows pref: {:?}",
                pref
            );
        }

        // The default also covers a Windows host without pwsh and a macOS `$SHELL`.
        assert_eq!(
            resolve_shell_command_pure(None, TargetPlatform::Windows, |_| false, |_| None),
            ShellCommandPlan {
                program: "powershell.exe".to_string(),
                args: vec![],
            }
        );
        assert_eq!(
            resolve_shell_command_pure(
                None,
                TargetPlatform::MacOS,
                |_| false,
                |var| (var == "SHELL").then(|| "/opt/homebrew/bin/fish".to_string()),
            ),
            ShellCommandPlan {
                program: "/opt/homebrew/bin/fish".to_string(),
                args: vec!["-l".to_string()],
            }
        );
    }
}
