//! Injectable CLI execution seam for external agent CLIs (`claude`, `codex`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Captured result of running an external agent CLI command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutput {
    /// Returns `true` when the CLI exited with status code 0.
    #[must_use]
    pub const fn success(&self) -> bool {
        matches!(self.exit_code, Some(0))
    }
}

/// Injectable runner for agent CLIs (`claude`, `codex`).
pub trait CliRunner: Send + Sync {
    /// Returns `true` when `program` is executable in the configured search path.
    fn is_available(&self, program: &str) -> bool;

    /// Executes `program` with `args`. When `home_override` is `Some`, isolates `HOME`/`USERPROFILE`.
    fn run(
        &self,
        program: &str,
        args: &[String],
        home_override: Option<&Path>,
    ) -> Result<CliOutput, std::io::Error>;
}

/// Production [`CliRunner`] that resolves binaries on `PATH` (or an explicit test directory list).
#[derive(Debug, Clone, Default)]
pub struct SystemCliRunner {
    search_dirs: Option<Vec<PathBuf>>,
}

impl SystemCliRunner {
    /// Creates a runner searching only `dirs` instead of the ambient process `PATH`.
    #[must_use]
    pub fn with_search_dirs(dirs: Vec<PathBuf>) -> Self {
        Self {
            search_dirs: Some(dirs),
        }
    }

    fn resolve_program(&self, program: &str) -> Option<PathBuf> {
        let dirs: Vec<PathBuf> = match &self.search_dirs {
            Some(explicit) => explicit.clone(),
            None => std::env::var_os("PATH")
                .map(|raw| std::env::split_paths(&raw).collect())
                .unwrap_or_default(),
        };
        let candidates = program_candidates(program);
        for dir in dirs {
            for candidate in &candidates {
                let path = dir.join(candidate);
                if is_executable_file(&path) {
                    return Some(path);
                }
            }
        }
        None
    }
}

impl CliRunner for SystemCliRunner {
    fn is_available(&self, program: &str) -> bool {
        self.resolve_program(program).is_some()
    }

    fn run(
        &self,
        program: &str,
        args: &[String],
        home_override: Option<&Path>,
    ) -> Result<CliOutput, std::io::Error> {
        let executable = self
            .resolve_program(program)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, program))?;
        let mut command = Command::new(executable);
        command.args(args);
        if let Some(home) = home_override {
            command.env("HOME", home);
            command.env("USERPROFILE", home);
            command.env_remove("XDG_CONFIG_HOME");
            command.env_remove("MAHO_CODING_AGENT_DIR");
        }
        let output = command.output()?;
        Ok(CliOutput {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// [`CliRunner`] that always reports no CLI available, forcing direct config-file merge.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoCliRunner;

impl CliRunner for NoCliRunner {
    fn is_available(&self, _program: &str) -> bool {
        false
    }

    fn run(
        &self,
        program: &str,
        _args: &[String],
        _home_override: Option<&Path>,
    ) -> Result<CliOutput, std::io::Error> {
        Err(std::io::Error::new(std::io::ErrorKind::NotFound, program))
    }
}

fn program_candidates(program: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        if Path::new(program).extension().is_some() {
            return vec![program.to_owned()];
        }
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned());
        exts.split(';')
            .filter(|ext| !ext.is_empty())
            .map(|ext| format!("{program}{}", ext.to_ascii_lowercase()))
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec![program.to_owned()]
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}
