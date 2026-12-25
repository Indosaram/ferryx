//! Path resolution, timestamped backup creation, and atomic config-file writes.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{McpAgent, McpRegisterError};

/// Environment variable overriding the resolved `ferryx-cli` executable path.
pub const FERRYX_CLI_PATH_ENV: &str = "FERRYX_CLI_PATH";

static TMP_NONCE: AtomicU64 = AtomicU64::new(0);

pub fn resolve_home(home_override: Option<&Path>) -> Result<PathBuf, McpRegisterError> {
    if let Some(home) = home_override {
        if home.as_os_str().is_empty() {
            return Err(McpRegisterError::HomeUnavailable);
        }
        return Ok(home.to_path_buf());
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .ok_or(McpRegisterError::HomeUnavailable)
}

/// Resolves the agent's MCP config file path. When `isolated` is true (`home_override` was
/// passed), ambient `XDG_CONFIG_HOME` / `MAHO_CODING_AGENT_DIR` env vars are ignored so tests
/// never escape their temporary home directory.
pub fn config_path_for(agent: McpAgent, home: &Path, isolated: bool) -> PathBuf {
    match agent {
        McpAgent::Claude => home.join(".claude.json"),
        McpAgent::Codex => home.join(".codex").join("config.toml"),
        McpAgent::OpenCode => {
            let config_home = if isolated {
                home.join(".config")
            } else {
                std::env::var_os("XDG_CONFIG_HOME")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".config"))
            };
            config_home.join("opencode").join("opencode.json")
        }
        McpAgent::Mhc => resolve_mhc_config_path(home, isolated),
    }
}

fn resolve_mhc_config_path(home: &Path, isolated: bool) -> PathBuf {
    if !isolated {
        if let Some(dir) = std::env::var_os("MAHO_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
            return PathBuf::from(dir).join("mcp.json");
        }
    }
    home.join(".omo").join("agent").join("mcp.json")
}

/// The mhc config earlier Ferryx builds registered into (`~/.maho/agent/mcp.json`). Nothing is
/// written there any more, but uninstall still has to remove what those builds left behind.
/// `None` for every other agent, and while `MAHO_CODING_AGENT_DIR` names the only store.
pub fn legacy_config_path_for(agent: McpAgent, home: &Path, isolated: bool) -> Option<PathBuf> {
    let env_store =
        !isolated && std::env::var_os("MAHO_CODING_AGENT_DIR").is_some_and(|dir| !dir.is_empty());
    if agent != McpAgent::Mhc || env_store {
        return None;
    }
    Some(home.join(".maho").join("agent").join("mcp.json"))
}

/// Resolves the stable `ferryx-cli` alias written into MCP configs.
///
/// The daemon runs from a generation-keyed staged copy whose path changes on every update, so an
/// MCP entry naming `current_exe()` would go stale after one upgrade. Registrations therefore name
/// the install alias `scripts/install.sh` writes (`$HOME/.local/bin/ferryx-cli`, or
/// `/usr/local/bin/ferryx-cli`), which survives updates the way `hook_command` survives them:
/// 1. `$FERRYX_CLI_PATH` when set and non-empty (packagers and tests pin the alias this way).
/// 2. `<home>/.local/bin/ferryx-cli` when that alias exists.
/// 3. `/usr/local/bin/ferryx-cli` when that alias exists.
/// 4. Bare `ferryx-cli` / `ferryx-cli.exe` for `PATH` lookup, which is stable without a path.
///
/// A sibling of `current_exe()` is deliberately not used: that is the build artifact path the plan
/// rules out.
#[must_use]
pub fn stable_ferryx_cli_path(home: Option<&Path>) -> PathBuf {
    if let Some(raw) = std::env::var_os(FERRYX_CLI_PATH_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(raw);
    }
    #[cfg(unix)]
    {
        let mut candidates: Vec<PathBuf> = Vec::with_capacity(2);
        if let Some(home) = home {
            candidates.push(home.join(".local").join("bin").join("ferryx-cli"));
        }
        candidates.push(PathBuf::from("/usr/local/bin/ferryx-cli"));
        for alias in candidates {
            if alias.is_file() {
                return alias;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = home;
    PathBuf::from(if cfg!(windows) {
        "ferryx-cli.exe"
    } else {
        "ferryx-cli"
    })
}

/// Reads an existing config file as UTF-8. Missing files return `Ok(None)`; non-UTF-8 files map
/// to [`McpRegisterError::ConfigUnparsable`].
pub fn read_existing_utf8(path: &Path) -> Result<Option<String>, McpRegisterError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(McpRegisterError::Io {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| McpRegisterError::ConfigUnparsable {
            path: path.to_path_buf(),
            detail: format!("file is not valid UTF-8: {error}"),
        })
}

/// Copies `path` verbatim to `<path>.ferryx-backup-<ts>` before any mutation.
/// Uses `create_new(true)` so repeated operations never overwrite an earlier backup.
pub fn create_backup(path: &Path) -> Result<PathBuf, McpRegisterError> {
    let original = fs::read(path).map_err(|source| McpRegisterError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let existing_perms = fs::metadata(path).ok().map(|meta| meta.permissions());
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());

    for attempt in 0u32..1000 {
        let suffix = if attempt == 0 {
            format!(".ferryx-backup-{ts}")
        } else {
            format!(".ferryx-backup-{ts}-{attempt}")
        };
        let mut os = path.as_os_str().to_os_string();
        os.push(&suffix);
        let backup_path = PathBuf::from(os);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup_path)
        {
            Ok(mut file) => {
                file.write_all(&original)
                    .and_then(|()| file.sync_all())
                    .map_err(|source| McpRegisterError::Io {
                        path: backup_path.clone(),
                        source,
                    })?;
                if let Some(perms) = existing_perms {
                    if let Err(error) = fs::set_permissions(&backup_path, perms) {
                        tracing::warn!(path = %backup_path.display(), %error, "failed to copy permissions to MCP backup");
                    }
                }
                return Ok(backup_path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(McpRegisterError::Io {
                    path: backup_path,
                    source,
                })
            }
        }
    }
    Err(McpRegisterError::Io {
        path: path.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "exhausted unique backup filenames",
        ),
    })
}

/// Atomically writes `contents` to `path` via a sibling temp file and rename.
pub fn write_atomic(path: &Path, contents: &str) -> Result<(), McpRegisterError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| McpRegisterError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let existing_perms = fs::metadata(path).ok().map(|meta| meta.permissions());
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("mcp-config");
    let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!(
        ".{file_name}.ferryx-{}-{nonce}.tmp",
        std::process::id()
    ));

    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .and_then(|mut file| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()
        });
    if let Err(source) = write_res {
        remove_temp_best_effort(&tmp_path);
        return Err(McpRegisterError::Io {
            path: tmp_path,
            source,
        });
    }
    apply_permissions(&tmp_path, existing_perms);
    if let Err(source) = fs::rename(&tmp_path, path) {
        remove_temp_best_effort(&tmp_path);
        return Err(McpRegisterError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

fn apply_permissions(path: &Path, existing_perms: Option<fs::Permissions>) {
    if let Some(perms) = existing_perms {
        if let Err(error) = fs::set_permissions(path, perms) {
            tracing::warn!(path = %path.display(), %error, "failed to preserve config permissions");
        }
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
                tracing::warn!(path = %path.display(), %error, "failed to set private config permissions");
            }
        }
    }
}

fn remove_temp_best_effort(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), %error, "failed to remove temporary MCP config");
        }
    }
}
