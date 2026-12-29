//! Paths that no preview reads on behalf of a document or a session mention.
use std::path::{Path, PathBuf};

/// Directories whose contents are credentials, keys, browser state or Ferryx's own data,
/// matched as whole components anywhere in a lower-cased, `/`-separated path.
const SENSITIVE_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".password-store",
    ".ferryx",
    ".ferryx-vault",
    "com.ferryx.app",
    ".config/gcloud",
    ".config/gh",
    ".config/ferryx",
    ".local/share/ferryx",
    ".local/share/keyrings",
    "appdata/local/ferryx",
    "appdata/roaming/ferryx",
    "application support/ferryx",
    "library/keychains",
    "library/cookies",
    "library/safari",
    "library/containers/com.apple.safari",
    "application support/google/chrome",
    "application support/chromium",
    "application support/bravesoftware",
    "application support/microsoft edge",
    "application support/firefox",
    "application support/arc",
    ".config/google-chrome",
    ".config/chromium",
    ".config/bravesoftware",
    ".config/microsoft-edge",
    ".mozilla",
    "snap/firefox",
    "google/chrome/user data",
    "microsoft/edge/user data",
    "bravesoftware/brave-browser/user data",
    "mozilla/firefox",
    "microsoft/credentials",
    "microsoft/protect",
    "microsoft/vault",
];

const SENSITIVE_NAMES: &[&str] = &[
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".envrc",
    "credentials",
    "credentials.json",
    ".credentials.json",
    "auth.json",
    "oauth_creds.json",
    "application_default_credentials.json",
    "mcp.json",
];

const SENSITIVE_SUFFIXES: &[&str] = &[
    ".env",
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".kdbx",
    ".ppk",
    ".asc",
    ".gpg",
    ".keychain",
    ".keychain-db",
];

/// Paths that are never served from outside a worktree, even when the session showed them.
pub fn is_sensitive_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().replace('\\', "/").to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or_default();
    let bounded = format!("/{}/", lower.trim_matches('/'));
    lower.starts_with("/proc/")
        || SENSITIVE_NAMES.contains(&name)
        || SENSITIVE_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || name.starts_with(".env.")
        || ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"]
            .iter()
            .any(|key| name.starts_with(key))
        || SENSITIVE_DIRS
            .iter()
            .any(|dir| bounded.contains(&format!("/{dir}/")))
        || ferryx_private_dirs()
            .iter()
            .any(|dir| path.starts_with(dir))
}

/// Where this process keeps its own state when overrides move it off the default locations.
fn ferryx_private_dirs() -> Vec<PathBuf> {
    let data = crate::worktree_naming::data_dir_with_env(|key| std::env::var_os(key));
    data.into_iter()
        .chain([crate::runtime_paths::get_runtime_dir()])
        .flat_map(|dir| {
            let canonical = std::fs::canonicalize(&dir).ok();
            [Some(dir), canonical].into_iter().flatten()
        })
        .collect()
}
