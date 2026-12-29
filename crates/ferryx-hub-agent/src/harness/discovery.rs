//! Program lookup on `PATH` (with `PATHEXT` on Windows) for a `custom` profile's command, to tell
//! whether it is installed; nothing is executed.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// `PATHEXT` when Windows leaves it unset.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Resolves a bare command name against this process's `PATH` the way a shell would.
pub(super) fn resolve_command(command: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts = executable_extensions(cfg!(windows), std::env::var_os("PATHEXT").as_deref());
    resolve_on_path(command, &path, &exts)
}

/// The suffixes a bare command may carry: `PATHEXT` (or its default) on Windows, none elsewhere.
fn executable_extensions(windows: bool, pathext: Option<&OsStr>) -> Vec<OsString> {
    if !windows {
        return Vec::new();
    }
    let raw = pathext
        .map(|v| v.to_string_lossy().into_owned())
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PATHEXT.to_owned());
    raw.split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .map(OsString::from)
        .collect()
}

/// First `PATH` entry holding `command` as an executable file. With `exts` (Windows) the name is
/// tried as given only when it already ends in one of them, then with each suffix appended.
/// Empty `PATH` entries are skipped rather than read as the current directory.
fn resolve_on_path(command: &str, path: &OsStr, exts: &[OsString]) -> Option<PathBuf> {
    let has_known_ext = exts.iter().any(|ext| {
        command
            .to_ascii_lowercase()
            .ends_with(&ext.to_string_lossy().to_ascii_lowercase())
    });
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            if exts.is_empty() || has_known_ext {
                let exact = dir.join(command);
                if is_executable(&exact) {
                    return Some(exact);
                }
            }
            exts.iter().find_map(|ext| {
                let mut name = OsString::from(command);
                name.push(ext);
                let candidate = dir.join(name);
                is_executable(&candidate).then_some(candidate)
            })
        })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("ferryx-harness-discovery-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, executable: bool) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, b"").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if executable { 0o755 } else { 0o644 };
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            #[cfg(not(unix))]
            let _ = executable;
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn joined(dirs: &[&Path]) -> OsString {
        std::env::join_paths(dirs).unwrap()
    }

    #[test]
    fn resolves_first_executable_match_and_skips_plain_files() {
        let first = TempDir::new();
        let second = TempDir::new();
        #[cfg(unix)]
        first.file("codex", false);
        let expected = second.file("codex", true);
        let path = joined(&[&first.0, &second.0]);
        assert_eq!(resolve_on_path("codex", &path, &[]), Some(expected));
        assert_eq!(resolve_on_path("claude", &path, &[]), None);
    }

    #[test]
    fn skips_empty_path_entries() {
        let dir = TempDir::new();
        let expected = dir.file("mhc", true);
        let mut path = OsString::from(if cfg!(windows) { ";" } else { ":" });
        path.push(dir.0.as_os_str());
        assert_eq!(resolve_on_path("mhc", &path, &[]), Some(expected));
    }

    #[test]
    fn windows_lookup_appends_pathext_suffixes() {
        let exts = executable_extensions(true, Some(OsStr::new(".EXE;;.CMD")));
        assert_eq!(exts, vec![OsString::from(".EXE"), OsString::from(".CMD")]);
        let dir = TempDir::new();
        dir.file("claude", true);
        let expected = dir.file("claude.CMD", true);
        let path = joined(&[&dir.0]);
        assert_eq!(
            resolve_on_path("claude", &path, &exts),
            Some(expected.clone())
        );
        assert_eq!(resolve_on_path("claude.CMD", &path, &exts), Some(expected));
        dir.file("codex", true);
        assert_eq!(resolve_on_path("codex", &path, &exts), None);
    }

    #[test]
    fn pathext_defaults_on_windows_and_is_unused_elsewhere() {
        assert_eq!(
            executable_extensions(true, None),
            [".COM", ".EXE", ".BAT", ".CMD"]
                .map(OsString::from)
                .to_vec()
        );
        assert_eq!(
            executable_extensions(true, Some(OsStr::new("  "))),
            executable_extensions(true, None)
        );
        assert!(executable_extensions(false, Some(OsStr::new(".EXE"))).is_empty());
    }
}
