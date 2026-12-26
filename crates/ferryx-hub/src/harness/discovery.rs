//! Program lookup on `PATH` (with `PATHEXT` on Windows) for a `custom` profile's command; nothing
//! is executed.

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

/// The program a custom command spawns: a bare name as the file this lookup finds (so a shim is
/// found with its suffix on Windows), a path or a name nothing matches as given.
pub(super) fn spawn_program(command: &str) -> PathBuf {
    let path = std::env::var_os("PATH");
    let exts = executable_extensions(cfg!(windows), std::env::var_os("PATHEXT").as_deref());
    spawn_program_with(command, path.as_deref(), &exts)
}

fn spawn_program_with(command: &str, path: Option<&OsStr>, exts: &[OsString]) -> PathBuf {
    let command = command.trim();
    if Path::new(command).components().count() == 1 {
        if let Some(found) = path.and_then(|path| resolve_on_path(command, path, exts)) {
            return found;
        }
    }
    PathBuf::from(command)
}

/// Whether `program` is a Windows batch script (`.cmd`/`.bat`), which runs through cmd.exe.
pub(super) fn is_batch_script(program: &Path) -> bool {
    program
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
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
    fn a_bare_command_spawns_the_shim_discovery_found() {
        let dir = TempDir::new();
        let shim = dir.file("claude.CMD", true);
        let path = joined(&[&dir.0]);
        let exts = executable_extensions(true, Some(OsStr::new(".EXE;.CMD")));
        let program = spawn_program_with(" claude ", Some(&path), &exts);
        assert_eq!(program, shim);
        assert!(is_batch_script(&program));
        assert!(is_batch_script(Path::new("codex.bat")));
        assert!(!is_batch_script(Path::new("claude.exe")));
        assert!(!is_batch_script(Path::new("claude")));
        assert_eq!(
            spawn_program_with("missing", Some(&path), &exts),
            PathBuf::from("missing")
        );
        assert_eq!(
            spawn_program_with("claude", None, &exts),
            PathBuf::from("claude")
        );
        let explicit = dir.0.join("elsewhere").join("claude");
        assert_eq!(
            spawn_program_with(explicit.to_str().unwrap(), Some(&path), &exts),
            explicit,
            "a path is spawned as given"
        );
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
