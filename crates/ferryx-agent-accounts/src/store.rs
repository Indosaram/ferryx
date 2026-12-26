//! `<data>/agent-accounts.json` and the managed homes `<data>/account-homes/<id>`.
//!
//! Every function here is blocking (disk I/O); IPC and hub callers go through
//! `ferryx_foundation::blocking::run_blocking`. A home path is only ever derived from a validated account id, never
//! taken from a request.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::{AccountError, AccountProvider, QuotaSnapshot};
use ferryx_terminal::spawn_env::AccountHomeEnv;

pub const STORE_FILE_NAME: &str = "agent-accounts.json";
pub const HOMES_DIR_NAME: &str = "account-homes";
const MAX_ACCOUNT_ID_LEN: usize = 64;
const MAX_LABEL_LEN: usize = 120;
/// Device names Windows reserves in every directory; refused on all platforms so a profile
/// created on one machine can be mirrored to any other.
const RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Serializes read-modify-write cycles of the store inside this process.
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// One named account of one provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAccountProfile {
    pub id: String,
    pub provider: AccountProvider,
    pub label: String,
    pub enabled: bool,
    /// Claude's hidden `/usage` probe runs only when the owner turned it on for this profile.
    #[serde(default)]
    pub claude_usage_probe_opt_in: bool,
    /// The directory name under `<data>/account-homes`; always a validated account id.
    pub home_dir_name: String,
    pub created_at_ms: u64,
    #[serde(default)]
    pub last_quota: Option<QuotaSnapshot>,
    /// Set by [`AgentAccountStore::mark_quota_blocked`]: automatic routing skips the profile
    /// until then. Manual launches ignore it.
    #[serde(default)]
    pub quota_blocked_until_ms: Option<u64>,
}

impl AgentAccountProfile {
    pub fn is_quota_blocked(&self, now_ms: u64) -> bool {
        self.quota_blocked_until_ms
            .is_some_and(|until| now_ms < until)
    }
}

/// The persisted store. An empty `fallback_chains` is the default and means no automatic
/// account switching at all.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAccountsFile {
    #[serde(default)]
    pub profiles: Vec<AgentAccountProfile>,
    #[serde(default)]
    pub fallback_chains: BTreeMap<AccountProvider, Vec<String>>,
}

/// What a client may set. Unknown fields (a raw `homeDir`, for one) are refused.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpsertAccountRequest {
    pub id: String,
    pub provider: AccountProvider,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub claude_usage_probe_opt_in: Option<bool>,
}

/// `[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}`, and not a Windows device name. This alone excludes `..`,
/// `/`, `\`, drive letters and every other way out of the homes directory.
pub fn validate_account_id(id: &str) -> Result<(), AccountError> {
    let bytes = id.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= MAX_ACCOUNT_ID_LEN
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
        && !RESERVED_NAMES.contains(&id.to_ascii_lowercase().as_str());
    if valid {
        Ok(())
    } else {
        Err(AccountError::InvalidAccountId)
    }
}

fn validate_label(label: &str) -> Result<String, AccountError> {
    let label = label.trim();
    if label.is_empty()
        || label.chars().count() > MAX_LABEL_LEN
        || label.chars().any(char::is_control)
    {
        return Err(AccountError::InvalidLabel);
    }
    Ok(label.to_owned())
}

/// The store rooted at one Ferryx data directory.
#[derive(Debug, Clone)]
pub struct AgentAccountStore {
    data_dir: PathBuf,
}

impl AgentAccountStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    /// The store of this process's Ferryx data directory (`FERRYX_DATA_DIR`, else the per-user
    /// location `ferryx_foundation::worktree_naming::data_dir_with_env` resolves).
    pub fn from_env() -> Result<Self, AccountError> {
        ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
            .map(Self::new)
            .ok_or(AccountError::NoDataDir)
    }

    pub fn path(&self) -> PathBuf {
        self.data_dir.join(STORE_FILE_NAME)
    }

    fn homes_root(&self) -> PathBuf {
        self.data_dir.join(HOMES_DIR_NAME)
    }

    /// The stored profiles and chains; a missing file is the empty default. A file that exists
    /// but does not parse is an error, so a later write never replaces it with an empty store.
    pub fn load(&self) -> Result<AgentAccountsFile, AccountError> {
        match std::fs::read(self.path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| AccountError::StoreCorrupt),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(AgentAccountsFile::default())
            }
            Err(error) => Err(AccountError::io(error)),
        }
    }

    fn save(&self, file: &AgentAccountsFile) -> Result<(), AccountError> {
        ferryx_foundation::remote_paths::write_private_json(&self.path(), file)
            .map_err(AccountError::io)
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut AgentAccountsFile) -> Result<T, AccountError>,
    ) -> Result<T, AccountError> {
        let _guard = STORE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut file = self.load()?;
        let result = change(&mut file)?;
        self.save(&file)?;
        Ok(result)
    }

    pub fn profile(&self, account_id: &str) -> Result<AgentAccountProfile, AccountError> {
        validate_account_id(account_id)?;
        self.load()?
            .profiles
            .into_iter()
            .find(|profile| profile.id == account_id)
            .ok_or(AccountError::NotFound)
    }

    /// Creates a profile (and its private home) or updates the label and switches of an existing
    /// one. A profile never changes provider.
    pub fn upsert(
        &self,
        request: UpsertAccountRequest,
        now_ms: u64,
    ) -> Result<AgentAccountProfile, AccountError> {
        validate_account_id(&request.id)?;
        let label = request.label.as_deref().map(validate_label).transpose()?;
        self.update(|file| {
            if let Some(profile) = file
                .profiles
                .iter_mut()
                .find(|profile| profile.id == request.id)
            {
                if profile.provider != request.provider {
                    return Err(AccountError::ProviderMismatch);
                }
                if let Some(label) = label {
                    profile.label = label;
                }
                if let Some(enabled) = request.enabled {
                    profile.enabled = enabled;
                }
                if let Some(opt_in) = request.claude_usage_probe_opt_in {
                    profile.claude_usage_probe_opt_in =
                        opt_in && profile.provider == AccountProvider::Claude;
                }
                return Ok(profile.clone());
            }
            // Ids that differ only by case would share one home on a case-insensitive filesystem.
            if file
                .profiles
                .iter()
                .any(|profile| profile.id.eq_ignore_ascii_case(&request.id))
            {
                return Err(AccountError::AlreadyExists);
            }
            self.ensure_home(&request.id)?;
            let profile = AgentAccountProfile {
                id: request.id.clone(),
                provider: request.provider,
                label: label.unwrap_or_else(|| request.id.clone()),
                enabled: request.enabled.unwrap_or(true),
                claude_usage_probe_opt_in: request.claude_usage_probe_opt_in.unwrap_or(false)
                    && request.provider == AccountProvider::Claude,
                home_dir_name: request.id.clone(),
                created_at_ms: now_ms,
                last_quota: None,
                quota_blocked_until_ms: None,
            };
            file.profiles.push(profile.clone());
            Ok(profile)
        })
    }

    /// Removes the profile and drops it from every chain. Its managed home, which holds the
    /// account's credentials, is left on disk: deleting credentials is never a side effect.
    pub fn delete(&self, account_id: &str) -> Result<bool, AccountError> {
        validate_account_id(account_id)?;
        self.update(|file| {
            let before = file.profiles.len();
            file.profiles.retain(|profile| profile.id != account_id);
            for chain in file.fallback_chains.values_mut() {
                chain.retain(|id| id != account_id);
            }
            file.fallback_chains.retain(|_, chain| !chain.is_empty());
            Ok(file.profiles.len() != before)
        })
    }

    /// Replaces one provider's owner chain. Every id must name an existing profile of that
    /// provider; duplicates are dropped in order. An empty chain turns automatic switching off.
    pub fn set_chain(
        &self,
        provider: AccountProvider,
        account_ids: &[String],
    ) -> Result<Vec<String>, AccountError> {
        let mut chain: Vec<String> = Vec::new();
        for id in account_ids {
            validate_account_id(id)?;
            if !chain.contains(id) {
                chain.push(id.clone());
            }
        }
        self.update(|file| {
            for id in &chain {
                let profile = file
                    .profiles
                    .iter()
                    .find(|profile| profile.id == *id)
                    .ok_or(AccountError::NotFound)?;
                if profile.provider != provider {
                    return Err(AccountError::ProviderMismatch);
                }
            }
            if chain.is_empty() {
                file.fallback_chains.remove(&provider);
            } else {
                file.fallback_chains.insert(provider, chain.clone());
            }
            Ok(chain)
        })
    }

    fn update_profile(
        &self,
        account_id: &str,
        change: impl FnOnce(&mut AgentAccountProfile),
    ) -> Result<AgentAccountProfile, AccountError> {
        validate_account_id(account_id)?;
        self.update(|file| {
            let profile = file
                .profiles
                .iter_mut()
                .find(|profile| profile.id == account_id)
                .ok_or(AccountError::NotFound)?;
            change(profile);
            Ok(profile.clone())
        })
    }

    pub fn set_enabled(
        &self,
        account_id: &str,
        enabled: bool,
    ) -> Result<AgentAccountProfile, AccountError> {
        self.update_profile(account_id, |profile| profile.enabled = enabled)
    }

    pub fn record_quota(
        &self,
        account_id: &str,
        snapshot: QuotaSnapshot,
    ) -> Result<AgentAccountProfile, AccountError> {
        self.update_profile(account_id, |profile| profile.last_quota = Some(snapshot))
    }

    /// Excludes the profile from automatic routing until `until_ms` (`None` clears it).
    pub fn mark_quota_blocked(
        &self,
        account_id: &str,
        until_ms: Option<u64>,
    ) -> Result<AgentAccountProfile, AccountError> {
        self.update_profile(account_id, |profile| {
            profile.quota_blocked_until_ms = until_ms
        })
    }

    /// `<data>/account-homes/<name>`, created owner-only (`0700` on Unix, an owner-only ACL on
    /// Windows). A symlink, or anything other than a directory, at either level is refused.
    pub fn ensure_home(&self, home_dir_name: &str) -> Result<PathBuf, AccountError> {
        validate_account_id(home_dir_name)?;
        let root = self.homes_root();
        ensure_private_dir(&root)?;
        let home = root.join(home_dir_name);
        ensure_private_dir(&home)?;
        Ok(home)
    }

    /// The managed home of `home_dir_name` when it already exists, without creating anything.
    pub fn existing_home(&self, home_dir_name: &str) -> Result<Option<PathBuf>, AccountError> {
        validate_account_id(home_dir_name)?;
        let root = self.homes_root();
        let home = root.join(home_dir_name);
        for path in [&root, &home] {
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    return Err(AccountError::HomeRejected)
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(AccountError::io(error)),
            }
        }
        Ok(Some(home))
    }

    /// The home env a pane of `account_id` spawns with (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`).
    pub fn resolve_account_home(&self, account_id: &str) -> Result<AccountHomeEnv, AccountError> {
        let profile = self.profile(account_id)?;
        let home = self.ensure_home(&profile.home_dir_name)?;
        Ok(home_env(profile.provider, home))
    }

    /// The home env of `account_id` for reading its history, when the home already exists.
    pub fn existing_account_home(
        &self,
        account_id: &str,
    ) -> Result<Option<AccountHomeEnv>, AccountError> {
        let profile = self.profile(account_id)?;
        Ok(self
            .existing_home(&profile.home_dir_name)?
            .map(|home| home_env(profile.provider, home)))
    }
}

fn home_env(provider: AccountProvider, home: PathBuf) -> AccountHomeEnv {
    match provider {
        AccountProvider::Claude => AccountHomeEnv::Claude(home),
        AccountProvider::Codex => AccountHomeEnv::Codex(home),
    }
}

/// [`AgentAccountStore::resolve_account_home`] on this process's data directory.
pub fn resolve_account_home(account_id: &str) -> Result<AccountHomeEnv, AccountError> {
    AgentAccountStore::from_env()?.resolve_account_home(account_id)
}

fn ensure_private_dir(path: &Path) -> Result<(), AccountError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(AccountError::HomeRejected)
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(path) {
                Ok(()) => {}
                // A concurrent creator won; the re-check below still refuses a symlink.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = std::fs::symlink_metadata(path).map_err(AccountError::io)?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(AccountError::HomeRejected);
                    }
                }
                Err(error) => return Err(AccountError::io(error)),
            }
        }
        Err(error) => return Err(AccountError::io(error)),
    }
    ferryx_foundation::private_file::private_file(path).map_err(|_| AccountError::HomeRejected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str, provider: AccountProvider) -> UpsertAccountRequest {
        UpsertAccountRequest {
            id: id.into(),
            provider,
            label: None,
            enabled: None,
            claude_usage_probe_opt_in: None,
        }
    }

    #[test]
    fn profiles_round_trip_with_safe_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        assert_eq!(store.load().unwrap(), AgentAccountsFile::default());

        let created = store
            .upsert(request("work-claude", AccountProvider::Claude), 7)
            .unwrap();
        assert!(
            !created.claude_usage_probe_opt_in,
            "the hidden Claude probe is opt-in"
        );
        assert!(created.enabled);
        assert_eq!(created.label, "work-claude");
        assert_eq!(created.home_dir_name, "work-claude");
        assert!(
            store.load().unwrap().fallback_chains.is_empty(),
            "no chain means no automatic switching"
        );

        let updated = store
            .upsert(
                UpsertAccountRequest {
                    label: Some(" Work ".into()),
                    claude_usage_probe_opt_in: Some(true),
                    ..request("work-claude", AccountProvider::Claude)
                },
                9,
            )
            .unwrap();
        assert_eq!(updated.label, "Work");
        assert!(updated.claude_usage_probe_opt_in);
        assert_eq!(updated.created_at_ms, 7);

        assert!(matches!(
            store.upsert(request("work-claude", AccountProvider::Codex), 9),
            Err(AccountError::ProviderMismatch)
        ));
        assert!(matches!(
            store.upsert(request("WORK-claude", AccountProvider::Claude), 9),
            Err(AccountError::AlreadyExists)
        ));

        let disabled = store.set_enabled("work-claude", false).unwrap();
        assert!(!disabled.enabled);
        assert!(store.delete("work-claude").unwrap());
        assert!(!store.delete("work-claude").unwrap());
        assert!(matches!(
            store.profile("work-claude"),
            Err(AccountError::NotFound)
        ));
        assert!(
            dir.path().join(HOMES_DIR_NAME).join("work-claude").is_dir(),
            "credentials are never deleted implicitly"
        );
    }

    #[test]
    fn codex_profiles_never_opt_into_the_claude_probe() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        let profile = store
            .upsert(
                UpsertAccountRequest {
                    claude_usage_probe_opt_in: Some(true),
                    ..request("cx", AccountProvider::Codex)
                },
                1,
            )
            .unwrap();
        assert!(!profile.claude_usage_probe_opt_in);
    }

    #[test]
    fn traversal_and_malformed_ids_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        let too_long = "a".repeat(65);
        for id in [
            "../escape",
            "..",
            "a/b",
            r"a\b",
            "",
            ".hidden",
            "-lead",
            "_lead",
            "C:",
            "con",
            "NUL",
            "a b",
            too_long.as_str(),
        ] {
            assert!(
                matches!(validate_account_id(id), Err(AccountError::InvalidAccountId)),
                "{id:?}"
            );
            assert!(
                matches!(
                    store.upsert(request(id, AccountProvider::Codex), 1),
                    Err(AccountError::InvalidAccountId)
                ),
                "{id:?}"
            );
            assert!(
                matches!(
                    store.resolve_account_home(id),
                    Err(AccountError::InvalidAccountId)
                ),
                "{id:?}"
            );
        }
        assert!(validate_account_id(&"a".repeat(64)).is_ok());
        assert!(validate_account_id("Team_1-a").is_ok());
        assert!(!dir.path().join("escape").exists());
    }

    #[test]
    fn a_raw_home_path_in_a_request_is_refused() {
        let raw = serde_json::json!({ "id": "a", "provider": "codex", "homeDir": "/etc" });
        assert!(serde_json::from_value::<UpsertAccountRequest>(raw).is_err());
        let ok = serde_json::json!({ "id": "a", "provider": "codex" });
        assert!(serde_json::from_value::<UpsertAccountRequest>(ok).is_ok());
    }

    #[test]
    fn chains_name_existing_profiles_of_their_provider() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(request("c1", AccountProvider::Claude), 1)
            .unwrap();
        store
            .upsert(request("x1", AccountProvider::Codex), 1)
            .unwrap();
        store
            .upsert(request("x2", AccountProvider::Codex), 1)
            .unwrap();

        let chain = store
            .set_chain(
                AccountProvider::Codex,
                &["x2".into(), "x1".into(), "x2".into()],
            )
            .unwrap();
        assert_eq!(chain, vec!["x2".to_owned(), "x1".to_owned()]);
        assert!(matches!(
            store.set_chain(AccountProvider::Codex, &["c1".into()]),
            Err(AccountError::ProviderMismatch)
        ));
        assert!(matches!(
            store.set_chain(AccountProvider::Codex, &["nope".into()]),
            Err(AccountError::NotFound)
        ));
        assert_eq!(
            store.load().unwrap().fallback_chains[&AccountProvider::Codex],
            vec!["x2".to_owned(), "x1".to_owned()]
        );

        store.delete("x2").unwrap();
        assert_eq!(
            store.load().unwrap().fallback_chains[&AccountProvider::Codex],
            vec!["x1".to_owned()]
        );
        store.set_chain(AccountProvider::Codex, &[]).unwrap();
        assert!(store.load().unwrap().fallback_chains.is_empty());
    }

    #[test]
    fn homes_resolve_by_provider_and_quota_blocks_expire() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(request("c1", AccountProvider::Claude), 1)
            .unwrap();
        store
            .upsert(request("x1", AccountProvider::Codex), 1)
            .unwrap();
        let root = dir.path().join(HOMES_DIR_NAME);
        assert_eq!(
            store.resolve_account_home("c1").unwrap(),
            AccountHomeEnv::Claude(root.join("c1"))
        );
        assert_eq!(
            store.resolve_account_home("x1").unwrap(),
            AccountHomeEnv::Codex(root.join("x1"))
        );
        assert_eq!(
            store.existing_account_home("x1").unwrap(),
            Some(AccountHomeEnv::Codex(root.join("x1")))
        );
        assert!(matches!(
            store.resolve_account_home("missing"),
            Err(AccountError::NotFound)
        ));

        let blocked = store.mark_quota_blocked("x1", Some(100)).unwrap();
        assert!(blocked.is_quota_blocked(99));
        assert!(!blocked.is_quota_blocked(100));
    }

    #[test]
    fn a_corrupt_store_is_an_error_and_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        std::fs::write(store.path(), b"{not json").unwrap();
        assert!(matches!(store.load(), Err(AccountError::StoreCorrupt)));
        assert!(matches!(
            store.upsert(request("a", AccountProvider::Codex), 1),
            Err(AccountError::StoreCorrupt)
        ));
        assert_eq!(std::fs::read(store.path()).unwrap(), b"{not json");
    }

    #[cfg(unix)]
    #[test]
    fn store_and_homes_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(request("x1", AccountProvider::Codex), 1)
            .unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.path()), 0o600);
        assert_eq!(mode(&dir.path().join(HOMES_DIR_NAME)), 0o700);
        assert_eq!(mode(&dir.path().join(HOMES_DIR_NAME).join("x1")), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_home_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        let root = dir.path().join(HOMES_DIR_NAME);
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("x1")).unwrap();
        assert!(matches!(
            store.upsert(request("x1", AccountProvider::Codex), 1),
            Err(AccountError::HomeRejected)
        ));
        assert!(matches!(
            store.existing_home("x1"),
            Err(AccountError::HomeRejected)
        ));

        let linked_root = tempfile::tempdir().unwrap();
        let other = AgentAccountStore::new(linked_root.path());
        std::os::unix::fs::symlink(outside.path(), linked_root.path().join(HOMES_DIR_NAME))
            .unwrap();
        assert!(matches!(
            other.ensure_home("x1"),
            Err(AccountError::HomeRejected)
        ));
    }
}
