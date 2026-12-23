use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_MCP_PORT: u16 = 3847;
pub const MCP_CONFIG_FILENAME: &str = "mcp_config.json";
const BEARER_TOKEN_BYTES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_mcp_port")]
    pub port: u16,
    #[serde(default, alias = "bearer_token")]
    pub bearer_token: String,
}

fn default_mcp_port() -> u16 {
    DEFAULT_MCP_PORT
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_MCP_PORT,
            bearer_token: String::new(),
        }
    }
}

/// Generate a cryptographically random 32-byte lowercase hex Bearer token.
pub fn generate_bearer_token() -> String {
    let mut bytes = [0u8; BEARER_TOKEN_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(BEARER_TOKEN_BYTES * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Mask a Bearer token for safe display in status payloads and logs.
pub fn mask_token(token: &str) -> String {
    if token.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 8 {
        return "•".repeat(chars.len());
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

/// Constant-time byte-slice comparison to avoid timing side-channels on Bearer auth.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..max_len {
        let ab = if i < a.len() { a[i] } else { 0 };
        let bb = if i < b.len() { b[i] } else { 0 };
        diff |= ab ^ bb;
    }
    diff == 0
}

/// Resolve the MCP config path inside `base_dir`, honoring dev vs prod separation.
pub fn mcp_config_path_in_dir(base_dir: &Path, is_dev: bool) -> PathBuf {
    if is_dev {
        base_dir.join("dev").join(MCP_CONFIG_FILENAME)
    } else {
        base_dir.join(MCP_CONFIG_FILENAME)
    }
}

/// Resolve the default OS app data directory without requiring a Tauri `AppHandle`.
/// Used by the standalone `ferryx mcp` stdio bridge CLI.
pub fn resolve_default_mcp_config_path() -> Result<PathBuf, String> {
    resolve_mcp_config_path_with_env(
        |name| std::env::var_os(name),
        crate::daemon::server::is_dev_runtime(),
    )
}

pub(crate) fn resolve_mcp_config_path_with_env<F>(
    lookup: F,
    is_dev: bool,
) -> Result<PathBuf, String>
where
    F: Fn(&str) -> Option<std::ffi::OsString>,
{
    if let Some(root) = lookup("FERRYX_DATA_DIR") {
        let root_path = PathBuf::from(root);
        if !root_path.as_os_str().is_empty() {
            return Ok(root_path.join(MCP_CONFIG_FILENAME));
        }
    }

    let base = {
        #[cfg(target_os = "macos")]
        {
            lookup("HOME").map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("com.ferryx.app")
            })
        }
        #[cfg(target_os = "windows")]
        {
            lookup("APPDATA")
                .or_else(|| lookup("LOCALAPPDATA"))
                .map(|dir| PathBuf::from(dir).join("com.ferryx.app"))
        }
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            lookup("XDG_DATA_HOME")
                .map(|dir| PathBuf::from(dir).join("com.ferryx.app"))
                .or_else(|| {
                    lookup("HOME").map(|home| {
                        PathBuf::from(home)
                            .join(".local")
                            .join("share")
                            .join("com.ferryx.app")
                    })
                })
        }
    }
    .ok_or_else(|| "cannot resolve Ferryx app data directory for MCP config".to_string())?;

    Ok(mcp_config_path_in_dir(&base, is_dev))
}

pub fn load_config(path: &Path) -> Result<McpConfig, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("failed to parse MCP config at {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(McpConfig::default()),
        Err(error) => Err(format!(
            "failed to read MCP config at {}: {error}",
            path.display()
        )),
    }
}

pub fn save_config(path: &Path, config: &McpConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create MCP config dir {}: {error}",
                parent.display()
            )
        })?;
    }

    let payload = serde_json::to_vec_pretty(config)
        .map_err(|error| format!("failed to serialize MCP config: {error}"))?;

    let tmp_path = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).map_err(|error| {
            format!(
                "failed to open temp MCP config {}: {error}",
                tmp_path.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|error| {
                    let _ = std::fs::remove_file(&tmp_path);
                    format!(
                        "failed to set 0600 permissions on temp MCP config {}: {error}",
                        tmp_path.display()
                    )
                })?;
        }
        file.write_all(&payload).map_err(|error| {
            let _ = std::fs::remove_file(&tmp_path);
            format!(
                "failed to write temp MCP config {}: {error}",
                tmp_path.display()
            )
        })?;
        file.sync_all().map_err(|error| {
            let _ = std::fs::remove_file(&tmp_path);
            format!(
                "failed to sync temp MCP config {}: {error}",
                tmp_path.display()
            )
        })?;
    }

    std::fs::rename(&tmp_path, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp_path);
        format!(
            "failed to persist MCP config to {}: {error}",
            path.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| {
                format!(
                    "failed to set 0600 permissions on {}: {error}",
                    path.display()
                )
            },
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_disabled() {
        let cfg = McpConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.port, DEFAULT_MCP_PORT);
        assert!(cfg.bearer_token.is_empty());
    }

    #[test]
    fn bearer_token_is_64_hex_chars_and_unique() {
        let t1 = generate_bearer_token();
        let t2 = generate_bearer_token();
        assert_eq!(t1.len(), 64);
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(t1, t2);
    }

    #[test]
    fn constant_time_eq_checks_value_and_length() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"secret1"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn constant_time_eq_rejects_length_diff_multiple_of_256() {
        let short = vec![0u8; 4];
        let long = vec![0u8; 4 + 256];
        assert!(!constant_time_eq(&short, &long));
        assert!(!constant_time_eq(&long, &short));
    }

    #[test]
    fn mask_token_hides_middle() {
        assert_eq!(mask_token(""), "");
        assert_eq!(mask_token("short"), "•••••");
        assert_eq!(mask_token("abcdef1234567890"), "abcd…7890");
    }

    #[test]
    fn save_and_load_round_trip_with_private_mode() {
        let dir = std::env::temp_dir().join(format!("ferryx-mcp-cfg-{}", uuid::Uuid::new_v4()));
        let path = mcp_config_path_in_dir(&dir, true);
        let cfg = McpConfig {
            enabled: true,
            port: 4999,
            bearer_token: generate_bearer_token(),
        };
        save_config(&path, &cfg).expect("save config");
        let loaded = load_config(&path).expect("load config");
        assert_eq!(loaded, cfg);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
