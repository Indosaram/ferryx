use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

pub const SECRETS_REL_PATH: &str = ".config/compute-secrets.env";
pub const SECRETS_FILE_ENV: &str = "FERRYX_CLOUD_SECRETS_FILE";

pub const ALLOWED_KEYS: &[&str] = &[
    "DAYTONA_API_KEY",
    "DAYTONA_ALT_API_KEY",
    "E2B_API_KEY",
    "FREESTYLE_API_KEY",
    "BL_API_KEY",
    "BL_WORKSPACE",
    "FERRYX_CODESPACE_REPO",
    "FERRYX_CODESPACE_MACHINE",
];

pub const AUTO_PROVIDER_ORDER: &[&str] = &[
    "daytona",
    "daytona-alt",
    "e2b",
    "freestyle",
    "blaxel",
    "codespaces",
    "instabox",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    pub id: String,
    pub label: String,
    pub transport: String,
    pub free_quota: String,
    pub configured: bool,
    pub secret_keys: Vec<String>,
    pub missing_keys: Vec<String>,
    pub note: String,
}

pub fn secrets_file_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(SECRETS_FILE_ENV) {
        let trimmed = explicit.trim();
        if trimmed.is_empty() {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(SECRETS_REL_PATH))
}

pub fn load_var(key: &str) -> Option<String> {
    if let Ok(value) = std::env::var(key) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    load_var_from_sources(
        key,
        cached,
        secrets_file_path().as_deref(),
    )
}

/// Resolves one key from the vault, then the legacy file.
///
/// The vault half is a cache lookup, not a store read: the daemon decrypts values after OS
/// presence and publishes them through [`cache_install`]. A fresh
/// `ferryx-cli cloud` call with a vault home first fills its cache through the daemon owner op,
/// starting the headless daemon if absent. Broker failures stop the call before this resolver
/// can consult the legacy file. Environment overrides remain first in [`load_var`].
pub fn load_var_from_sources(
    key: &str,
    vault_cached: impl Fn(&str) -> Option<String>,
    legacy_path: Option<&Path>,
) -> Option<String> {
    if let Some(value) = vault_cached(key) {
        return Some(value);
    }
    let path = legacy_path?;
    let value = load_var_from(path, key)?;
    warn_legacy_plaintext_once();
    Some(value)
}

/// Warns once per process that a key came from the plaintext file.
///
/// This goes to stderr rather than through `tracing`: `ferryx-cli` installs no subscriber, so a
/// `tracing::warn!` here would be dropped in exactly the process a user would read it in.
fn warn_legacy_plaintext_once() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        eprintln!(
            "ferryx: cloud provider keys were read from a plaintext file; \
             move them into the vault (Settings -> Remote -> Move cloud keys into the vault); \
             migration leaves the file unchanged"
        );
    });
}

pub fn load_var_from(path: &Path, key: &str) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    parse_env_map(&contents).remove(key)
}

pub fn parse_env_map(contents: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let stripped = line
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(line);
        let Some((k, v)) = stripped.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let val = unquote_env_value(v.trim());
        if !val.is_empty() {
            out.insert(key.to_string(), val);
        }
    }
    out
}

fn unquote_env_value(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        raw[1..raw.len() - 1].to_string()
    } else {
        raw.to_string()
    }
}

pub fn save_var(key: &str, value: Option<&str>) -> Result<(), String> {
    let path = secrets_file_path()
        .ok_or_else(|| "cannot resolve ~/.config/compute-secrets.env path".to_string())?;
    save_var_in(&path, key, value)
}

pub fn save_var_in(path: &Path, key: &str, value: Option<&str>) -> Result<(), String> {
    if !ALLOWED_KEYS.contains(&key) {
        return Err(format!("unsupported cloud secret key `{key}`"));
    }
    let clean_value = match value.map(str::trim) {
        Some("") | None => None,
        Some(v) => {
            if v.chars().any(|c| c == '\n' || c == '\r' || c == '\0') {
                return Err(format!(
                    "value for `{key}` must be a single line without control characters"
                ));
            }
            Some(v)
        }
    };

    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };

    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for raw in existing.lines() {
        let trimmed = raw.trim();
        let entry = trimmed
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let matches_key = entry.split_once('=').is_some_and(|(k, _)| k.trim() == key);
        if matches_key {
            if let Some(val) = clean_value {
                if !replaced {
                    lines.push(format_env_line(key, val));
                    replaced = true;
                }
            }
        } else {
            lines.push(raw.to_string());
        }
    }
    if let Some(val) = clean_value {
        if !replaced {
            lines.push(format_env_line(key, val));
        }
    }

    let mut rendered = lines.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("compute-secrets.env");
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    write_private_file(&tmp, rendered.as_bytes())?;
    std::fs::rename(&tmp, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot replace {}: {error}", path.display())
    })?;
    Ok(())
}

fn format_env_line(key: &str, value: &str) -> String {
    let escaped = value.replace('\'', "'\\''");
    format!("export {key}='{escaped}'")
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("cannot sync {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn provider_statuses() -> Vec<ProviderStatus> {
    provider_statuses_with(load_var)
}

/// Provider statuses against an explicit resolver.
///
/// The daemon-owned caller passes a resolver that reads a revealed vault map, so status reflects
/// a key that lives only in the vault. A caller with no vault resolver passes [`load_var`].
pub fn provider_statuses_with(
    mut resolve: impl FnMut(&str) -> Option<String>,
) -> Vec<ProviderStatus> {
    let mut check_keys = |keys: &[&str]| -> Vec<String> {
        keys.iter()
            .copied()
            .filter(|k| resolve(k).is_none())
            .map(str::to_owned)
            .collect()
    };

    let daytona_missing = check_keys(&["DAYTONA_API_KEY"]);
    let daytona_alt_missing = check_keys(&["DAYTONA_ALT_API_KEY"]);
    let e2b_missing = check_keys(&["E2B_API_KEY"]);
    let freestyle_missing = check_keys(&["FREESTYLE_API_KEY"]);
    let blaxel_missing = check_keys(&["BL_API_KEY", "BL_WORKSPACE"]);
    let codespaces_missing = check_keys(&["FERRYX_CODESPACE_REPO"]);
    let gh_present = command_on_path("gh");
    let instabox_present = command_on_path("instabox");

    vec![
        ProviderStatus {
            id: "daytona".to_owned(),
            label: "Daytona".to_owned(),
            transport: "ssh".to_owned(),
            free_quota: "$200 credit (no card)".to_owned(),
            configured: daytona_missing.is_empty(),
            secret_keys: vec!["DAYTONA_API_KEY".to_owned()],
            missing_keys: daytona_missing,
            note: "Default auto provider · SSH + model bridge".to_owned(),
        },
        ProviderStatus {
            id: "daytona-alt".to_owned(),
            label: "Daytona (second organization)".to_owned(),
            transport: "ssh".to_owned(),
            free_quota: "That organization's credit".to_owned(),
            configured: daytona_alt_missing.is_empty(),
            secret_keys: vec!["DAYTONA_ALT_API_KEY".to_owned()],
            missing_keys: daytona_alt_missing,
            note: "Another Daytona organization's key · SSH + model bridge".to_owned(),
        },
        ProviderStatus {
            id: "e2b".to_owned(),
            label: "E2B".to_owned(),
            transport: "relay".to_owned(),
            free_quota: "$100 credit · 1h max/box".to_owned(),
            configured: e2b_missing.is_empty(),
            secret_keys: vec!["E2B_API_KEY".to_owned()],
            missing_keys: e2b_missing,
            note: "Fallback auto provider · automatic relay enrollment".to_owned(),
        },
        ProviderStatus {
            id: "freestyle".to_owned(),
            label: "Freestyle".to_owned(),
            transport: "ssh".to_owned(),
            free_quota: "200 vCPU-h / mo".to_owned(),
            configured: freestyle_missing.is_empty(),
            secret_keys: vec!["FREESTYLE_API_KEY".to_owned()],
            missing_keys: freestyle_missing,
            note: "Monthly recurring free tier · SSH".to_owned(),
        },
        ProviderStatus {
            id: "blaxel".to_owned(),
            label: "Blaxel".to_owned(),
            transport: "relay".to_owned(),
            free_quota: "Up to $200 credit".to_owned(),
            configured: blaxel_missing.is_empty(),
            secret_keys: vec!["BL_API_KEY".to_owned(), "BL_WORKSPACE".to_owned()],
            missing_keys: blaxel_missing,
            note: "Requires BL_API_KEY and BL_WORKSPACE".to_owned(),
        },
        ProviderStatus {
            id: "codespaces".to_owned(),
            label: "GitHub Codespaces".to_owned(),
            transport: "ssh".to_owned(),
            free_quota: "120 core-h / mo".to_owned(),
            configured: gh_present && codespaces_missing.is_empty(),
            secret_keys: vec!["FERRYX_CODESPACE_REPO".to_owned()],
            missing_keys: codespaces_missing,
            note: if gh_present {
                "Uses signed-in `gh` CLI + target repository (owner/repo)"
            } else {
                "Install & sign in with `gh` CLI first"
            }
            .to_owned(),
        },
        ProviderStatus {
            id: "instabox".to_owned(),
            label: "InstaBox".to_owned(),
            transport: "ssh".to_owned(),
            free_quota: "1 always-on slot (4 vCPU / 8 GB)".to_owned(),
            configured: instabox_present,
            secret_keys: vec![],
            missing_keys: vec![],
            note: if instabox_present {
                "Uses `instabox` CLI session (1-slot limit)"
            } else {
                "Install & sign in with `instabox` CLI"
            }
            .to_owned(),
        },
    ]
}

pub fn configured_providers_in_order() -> Vec<&'static str> {
    let statuses = provider_statuses();
    AUTO_PROVIDER_ORDER
        .iter()
        .copied()
        .filter(|id| statuses.iter().any(|s| s.id == *id && s.configured))
        .collect()
}

fn command_on_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return true;
            }
        }
    }
    false
}

/// Adds one provider's payload to the cache without dropping providers already revealed.
pub fn merge_into_cache(payload: &BTreeMap<String, String>) {
    let mut guard = cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let values = guard.get_or_insert_with(BTreeMap::new);
    for (key, value) in payload {
        values.insert(key.clone(), value.clone());
    }
}

/// Publishes revealed values to the synchronous `load_var` path.
pub fn cache_install(values: BTreeMap<String, String>) {
    *cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(values);
}

/// Drops the cached values, so a later read falls back to the env file.
pub fn cache_clear() {
    *cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// One cached value, without touching the store or prompting.
#[must_use]
pub fn cached(key: &str) -> Option<String> {
    cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|values| values.get(key).cloned())
}

/// Whether any value is cached, so a caller can skip a redundant prompt.
#[must_use]
pub fn cache_is_populated() -> bool {
    cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

pub fn cache_snapshot() -> Option<BTreeMap<String, String>> {
    cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn cache() -> &'static RwLock<Option<BTreeMap<String, String>>> {
    static CACHE: RwLock<Option<BTreeMap<String, String>>> = RwLock::new(None);
    &CACHE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_env_map_handles_export_quotes_and_comments() {
        let text = "\
# comment
export DAYTONA_API_KEY=\"dtn_test_123\"
E2B_API_KEY='e2b_test_456'
FREESTYLE_API_KEY=fs_plain
EMPTY_KEY=
not a valid line
";
        let map = parse_env_map(text);
        assert_eq!(
            map.get("DAYTONA_API_KEY").map(String::as_str),
            Some("dtn_test_123")
        );
        assert_eq!(
            map.get("E2B_API_KEY").map(String::as_str),
            Some("e2b_test_456")
        );
        assert_eq!(
            map.get("FREESTYLE_API_KEY").map(String::as_str),
            Some("fs_plain")
        );
        assert!(!map.contains_key("EMPTY_KEY"));
    }

    #[test]
    fn save_var_in_creates_updates_preserves_siblings_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compute-secrets.env");

        save_var_in(&path, "DAYTONA_API_KEY", Some("val-1")).unwrap();
        save_var_in(&path, "E2B_API_KEY", Some("val-2")).unwrap();
        assert_eq!(
            load_var_from(&path, "DAYTONA_API_KEY").as_deref(),
            Some("val-1")
        );
        assert_eq!(
            load_var_from(&path, "E2B_API_KEY").as_deref(),
            Some("val-2")
        );

        save_var_in(&path, "DAYTONA_API_KEY", Some("val-1-new")).unwrap();
        assert_eq!(
            load_var_from(&path, "DAYTONA_API_KEY").as_deref(),
            Some("val-1-new")
        );
        assert_eq!(
            load_var_from(&path, "E2B_API_KEY").as_deref(),
            Some("val-2")
        );

        save_var_in(&path, "DAYTONA_API_KEY", None).unwrap();
        assert_eq!(load_var_from(&path, "DAYTONA_API_KEY"), None);
        assert_eq!(
            load_var_from(&path, "E2B_API_KEY").as_deref(),
            Some("val-2")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn save_var_in_rejects_unlisted_keys_and_multiline_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compute-secrets.env");

        assert!(save_var_in(&path, "PATH", Some("/evil")).is_err());
        assert!(save_var_in(&path, "DAYTONA_API_KEY", Some("a\nb")).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn vault_value_is_preferred_over_the_file_and_survives_its_removal() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("compute-secrets.env");
        std::fs::write(&legacy, "DAYTONA_API_KEY=from-legacy\n").unwrap();
        let key = "DAYTONA_API_KEY";
        assert_eq!(
            load_var_from_sources(key, |_| Some("from-vault".into()), Some(&legacy)).as_deref(),
            Some("from-vault")
        );
        std::fs::remove_file(&legacy).unwrap();
        assert_eq!(
            load_var_from_sources(key, |_| Some("from-vault".into()), None).as_deref(),
            Some("from-vault")
        );
        assert_eq!(load_var_from_sources(key, |_| None, None), None);
    }

    #[test]
    fn the_file_is_consulted_only_when_the_vault_has_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("compute-secrets.env");
        std::fs::write(&legacy, "DAYTONA_API_KEY=from-legacy\n").unwrap();
        let calls = std::cell::RefCell::new(Vec::new());
        let value = load_var_from_sources(
            "DAYTONA_API_KEY",
            |key| {
                calls.borrow_mut().push(key.to_owned());
                None
            },
            Some(&legacy),
        );
        assert_eq!(value.as_deref(), Some("from-legacy"));
        assert_eq!(calls.into_inner(), vec!["DAYTONA_API_KEY".to_owned()]);
    }

    #[test]
    fn status_counts_a_key_that_exists_only_in_the_vault() {
        // Without this, Settings keeps telling the user to add a key they already moved.
        let statuses = provider_statuses_with(|key| {
            (key == "DAYTONA_API_KEY").then(|| "from-vault".to_owned())
        });
        let daytona = statuses
            .iter()
            .find(|status| status.id == "daytona")
            .expect("daytona row");
        assert!(daytona.configured, "{daytona:?}");
        assert!(daytona.missing_keys.is_empty(), "{daytona:?}");
    }
}
