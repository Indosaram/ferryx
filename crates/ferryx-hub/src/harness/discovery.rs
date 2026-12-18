//! Local harness discovery: which BYO harness CLIs this machine could run.
//!
//! Lookup only. Each candidate's command is resolved against `PATH` (with `PATHEXT` on Windows)
//! and nothing is executed. BYOK readiness carries the kind's env var name and whether it is set
//! here, never its value.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{env_var_configured, ByokStatus, DiscoveredHarness, HarnessKind};

/// `PATHEXT` when Windows leaves it unset.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

struct Candidate {
    kind: HarnessKind,
    command: &'static str,
    suggested_id: &'static str,
    display_name: &'static str,
    /// Arguments `execute_turn` needs to run one non-interactive turn. Without a `{prompt}`
    /// placeholder the prompt goes to stdin.
    default_args: &'static [&'static str],
    /// Provider named next to the kind's BYOK env var; `None` exactly when the kind has none.
    byok_provider: Option<&'static str>,
}

/// The harness CLIs discovery looks for, in the order they are offered.
///
/// The Cursor CLI's own program name is `cursor-agent` (cursor.com/docs/cli). Its installer also
/// adds an `agent` alias, which is not looked up: other tools on `PATH` claim that name too.
const CANDIDATES: &[Candidate] = &[
    Candidate {
        kind: HarnessKind::ClaudeCode,
        command: "claude",
        suggested_id: "claude-code",
        display_name: "Claude Code",
        default_args: &["-p", "--output-format", "text"],
        byok_provider: Some("anthropic"),
    },
    Candidate {
        kind: HarnessKind::Codex,
        command: "codex",
        suggested_id: "codex",
        display_name: "Codex",
        default_args: &["exec", "-"],
        byok_provider: Some("openai"),
    },
    Candidate {
        kind: HarnessKind::OpenCode,
        command: "opencode",
        suggested_id: "opencode",
        display_name: "OpenCode",
        default_args: &["run", "{prompt}"],
        byok_provider: None,
    },
    Candidate {
        kind: HarnessKind::Cursor,
        command: "cursor-agent",
        suggested_id: "cursor",
        display_name: "Cursor CLI",
        default_args: &["-p", "--output-format", "text", "{prompt}"],
        byok_provider: Some("cursor"),
    },
    Candidate {
        kind: HarnessKind::Mhc,
        command: "mhc",
        suggested_id: "mhc",
        display_name: "mhc",
        default_args: &[],
        byok_provider: None,
    },
];

/// The harness CLIs found on this machine's `PATH` (`PATHEXT` on Windows); nothing is run.
///
/// Every candidate is listed, found or not, so the caller can show what is missing. This touches
/// the filesystem: async callers run it on a blocking thread.
pub fn discover_local_harnesses() -> Vec<DiscoveredHarness> {
    let path = std::env::var_os("PATH");
    let exts = executable_extensions(cfg!(windows), std::env::var_os("PATHEXT").as_deref());
    discover_with(path.as_deref(), &exts, env_var_configured)
}

/// Resolves a bare command name against this process's `PATH` the way a shell would.
pub(super) fn resolve_command(command: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts = executable_extensions(cfg!(windows), std::env::var_os("PATHEXT").as_deref());
    resolve_on_path(command, &path, &exts)
}

/// The program `execute_turn` spawns for a harness command: a bare name as the file this lookup
/// finds (so `claude` is `claude.cmd` on Windows, as discovery reported it), a path or a name
/// nothing matches as given.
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

fn discover_with(
    path: Option<&OsStr>,
    exts: &[OsString],
    configured: impl Fn(&str) -> bool,
) -> Vec<DiscoveredHarness> {
    CANDIDATES
        .iter()
        .map(|candidate| {
            let resolved = path.and_then(|path| resolve_on_path(candidate.command, path, exts));
            DiscoveredHarness {
                kind: candidate.kind,
                suggested_id: candidate.suggested_id.to_owned(),
                display_name: candidate.display_name.to_owned(),
                command: candidate.command.to_owned(),
                available: resolved.is_some(),
                resolved_path: resolved.map(|p| p.to_string_lossy().into_owned()),
                default_args: candidate
                    .default_args
                    .iter()
                    .map(|arg| (*arg).to_owned())
                    .collect(),
                byok: candidate
                    .kind
                    .default_byok_env_var()
                    .map(|env_var| ByokStatus {
                        provider: candidate.byok_provider.map(str::to_owned),
                        env_var: Some(env_var.to_owned()),
                        configured: configured(env_var),
                    }),
            }
        })
        .collect()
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
    fn candidates_cover_every_lane_kind_with_matching_byok() {
        let kinds: Vec<_> = CANDIDATES.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            vec![
                HarnessKind::ClaudeCode,
                HarnessKind::Codex,
                HarnessKind::OpenCode,
                HarnessKind::Cursor,
                HarnessKind::Mhc,
            ]
        );
        let cursor = CANDIDATES
            .iter()
            .find(|c| c.kind == HarnessKind::Cursor)
            .unwrap();
        assert_eq!(cursor.command, "cursor-agent");
        for candidate in CANDIDATES {
            assert_eq!(
                candidate.byok_provider.is_some(),
                candidate.kind.default_byok_env_var().is_some(),
                "{} provider/env var mismatch",
                candidate.command
            );
        }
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

    #[test]
    fn discovery_reports_availability_and_byok_readiness_without_values() {
        let dir = TempDir::new();
        let claude = dir.file("claude", true);
        let path = joined(&[&dir.0]);
        let found = discover_with(Some(&path), &[], |var| var == "ANTHROPIC_API_KEY");
        assert_eq!(found.len(), CANDIDATES.len());

        let claude_row = &found[0];
        assert_eq!(claude_row.kind, HarnessKind::ClaudeCode);
        assert_eq!(claude_row.suggested_id, "claude-code");
        assert!(claude_row.available);
        assert_eq!(
            claude_row.resolved_path.as_deref(),
            Some(claude.to_string_lossy().as_ref())
        );
        assert_eq!(
            claude_row.byok,
            Some(ByokStatus {
                provider: Some("anthropic".into()),
                env_var: Some("ANTHROPIC_API_KEY".into()),
                configured: true,
            })
        );

        let codex = found.iter().find(|h| h.kind == HarnessKind::Codex).unwrap();
        assert!(!codex.available);
        assert_eq!(codex.resolved_path, None);
        assert_eq!(codex.byok.as_ref().map(|b| b.configured), Some(false));

        for kind in [HarnessKind::OpenCode, HarnessKind::Mhc] {
            let row = found.iter().find(|h| h.kind == kind).unwrap();
            assert_eq!(row.byok, None, "{kind:?} has no BYOK env var");
        }

        let none = discover_with(None, &[], |_| false);
        assert!(none
            .iter()
            .all(|h| !h.available && h.resolved_path.is_none()));
    }
}
