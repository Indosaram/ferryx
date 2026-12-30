//! Keeps the login of a private agent folder ([`super::agent_home`]) and the owner's in step.
//!
//! A rotating login (maho's `"type": "oauth"` entry) is spent by its refresh: whichever side
//! refreshes first holds the only live refresh token, so the other side's copy dies with it. Each
//! provider entry of the two `auth.json` files is therefore carried both ways, the one refreshed
//! last winning. maho stores no refresh time, but a refresh always moves `expires` (milliseconds)
//! forward, so the entry with the later `expires` is the newer one; an equal or older one never
//! replaces it. Only entries of the providers in the owner's file are touched: none is added to
//! or removed from his file, and nothing else in it changes.
//!
//! - An API key (`"type": "api_key"`) does not rotate: the owner's is shared as it is.
//! - An entry that cannot be compared (any other type, no finite `expires`, an account list whose
//!   expiries are not all readable) is never shared with a pane for someone else, nor taken from
//!   one, when it may be a rotating login: sharing it could log the owner out.
//!
//! Every write goes the way maho writes: under its lock (`auth.json.lock`, a folder made and
//! removed), as a temporary file renamed over the store, with owner-only rights. The contents
//! are never logged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

/// The login file of an agent folder.
pub const AUTH_FILE: &str = "auth.json";

/// maho's own lock timings (maho-core `lockfile_policy`): a lock older than this is abandoned,
/// and a writer gives up after the retry budget.
const LOCK_STALE: Duration = Duration::from_secs(30);
const LOCK_BUDGET: Duration = Duration::from_millis(5_500);
const LOCK_MIN_DELAY: Duration = Duration::from_millis(100);
const LOCK_MAX_DELAY: Duration = Duration::from_secs(1);

/// What a provider entry is, for sharing.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Entry {
    /// An API key stored in the file: shared from the owner as it is.
    Key,
    /// An API key that comes from the owner's environment or a command (or is missing): a pane for
    /// someone else gets none of his environment, so it is not shared.
    EnvKey,
    /// A rotating login refreshed until `expires` (the latest expiry of the entry and its accounts).
    Login(f64),
    /// Not comparable: kept out of the pane's file.
    Unknown,
}

fn classify(entry: &Value) -> Entry {
    let Some(object) = entry.as_object() else {
        return Entry::Unknown;
    };
    let expires = |value: &Value| {
        value
            .get("expires")
            .and_then(Value::as_f64)
            .filter(|at| at.is_finite())
    };
    match object.get("type").and_then(Value::as_str) {
        Some("api_key") => match object.get("key").and_then(Value::as_str) {
            Some(key) if key_stands_alone(key, object.get("env").and_then(Value::as_object)) => {
                Entry::Key
            }
            // A command, a variable of the owner's environment, or no key (maho then reads the
            // provider's own variable).
            _ => Entry::EnvKey,
        },
        Some("oauth") => {
            let Some(mut latest) = expires(entry) else {
                return Entry::Unknown;
            };
            for account in object
                .get("accounts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match (account.get("refresh").is_some(), expires(account)) {
                    (_, Some(at)) => latest = latest.max(at),
                    // An account whose refresh state is not readable cannot be compared.
                    (true, None) => return Entry::Unknown,
                    (false, None) => {}
                }
            }
            Entry::Login(latest)
        }
        _ => Entry::Unknown,
    }
}

/// Whether maho's value `key` (an `auth.json` key or a `models.json` `apiKey`) gives the key by
/// itself in a pane that has none of the owner's environment, by maho's own rule
/// (maho-core `resolve_config_value`): `!command` runs a command, `$NAME` and `${NAME}` read a
/// variable (`$$` and `$!` are a plain `$` and `!`), anything else is literal. A variable the
/// entry's own `env` map gives counts as given.
fn key_stands_alone(key: &str, own: Option<&Map<String, Value>>) -> bool {
    if key.is_empty() || key.starts_with('!') {
        return false;
    }
    let given = |name: &str| {
        own.and_then(|own| own.get(name))
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    };
    let name_start = |c: char| c.is_ascii_alphabetic() || c == '_';
    let name_char = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let chars: Vec<char> = key.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            index += 1;
            continue;
        }
        match chars.get(index + 1) {
            Some('$' | '!') => index += 2,
            Some('{') => {
                let Some(end) = chars[index + 2..].iter().position(|c| *c == '}') else {
                    index += 1;
                    continue;
                };
                let name: String = chars[index + 2..index + 2 + end].iter().collect();
                let is_name = name.starts_with(name_start) && name.chars().all(name_char);
                if is_name && !given(&name) {
                    return false;
                }
                index += end + 3;
            }
            Some(c) if name_start(*c) => {
                let name: String = chars[index + 1..]
                    .iter()
                    .take_while(|c| name_char(**c))
                    .collect();
                if !given(&name) {
                    return false;
                }
                index += 1 + name.chars().count();
            }
            _ => index += 1,
        }
    }
    true
}

/// The providers of `<agent folder>/models.json` that log in by themselves, and those that do not:
/// a provider with an `apiKey` that stands alone ([`key_stands_alone`]), or a server with a
/// `baseUrl` and no key or OAuth (a local one). Disabled providers are neither. A missing file
/// gives none. `Ok(None)` when the file exists but is not plain JSON (maho also accepts comments
/// and trailing commas, and the tree has no reader for those): its logins are then unknown. An
/// error when the file exists and cannot be read at all: maho cannot read it either.
fn models_logins(agent: &Path) -> Result<Option<(Vec<String>, Vec<String>)>, String> {
    let path = agent.join("models.json");
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(Default::default()))
        }
        Err(error) => return Err(format!("{} cannot be read ({error})", path.display())),
    };
    let Ok(models) = serde_json::from_slice::<Value>(&text) else {
        return Ok(None);
    };
    let disabled: Vec<&str> = models
        .get("disabledProviders")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let (mut usable, mut not) = (Vec::new(), Vec::new());
    for (name, provider) in models
        .get("providers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if disabled.contains(&name.as_str()) {
            continue;
        }
        let alone = match provider.get("apiKey").and_then(Value::as_str) {
            Some(key) => key_stands_alone(key, None),
            None => provider.get("baseUrl").is_some() && provider.get("oauth").is_none(),
        };
        (if alone { &mut usable } else { &mut not }).push(name.clone());
    }
    Ok(Some((usable, not)))
}

/// What one pass changed and what it kept from the pane.
#[derive(Debug, Default, PartialEq)]
pub struct SyncReport {
    /// Providers of the owner's file not shared with the pane, because their login cannot be
    /// compared.
    pub withheld: Vec<String>,
    /// Providers of the owner's file whose API key lives only in his environment.
    pub from_env: Vec<String>,
    /// Providers the pane holds a login of after the pass.
    pub shared: Vec<String>,
    pub owner_changed: bool,
    pub pane_changed: bool,
}

/// The two files after one pass of the rule in the module documentation.
fn merge(
    owner: &Map<String, Value>,
    pane: &Map<String, Value>,
) -> (Map<String, Value>, Map<String, Value>, SyncReport) {
    let mut next_owner = owner.clone();
    let mut next_pane = Map::new();
    let mut report = SyncReport::default();
    for (provider, mine) in owner {
        match classify(mine) {
            Entry::Key => {
                next_pane.insert(provider.clone(), mine.clone());
            }
            Entry::Login(owner_expires) => {
                let theirs = pane.get(provider);
                let newer = theirs.filter(|theirs| {
                    matches!(classify(theirs), Entry::Login(pane_expires) if pane_expires > owner_expires)
                });
                let winner = newer.unwrap_or(mine).clone();
                next_owner.insert(provider.clone(), winner.clone());
                next_pane.insert(provider.clone(), winner);
            }
            Entry::EnvKey => {
                report.from_env.push(provider.clone());
                continue;
            }
            Entry::Unknown => {
                report.withheld.push(provider.clone());
                continue;
            }
        }
        report.shared.push(provider.clone());
    }
    report.owner_changed = &next_owner != owner;
    report.pane_changed = &next_pane != pane;
    (next_owner, next_pane, report)
}

/// maho's lock of `file`: the folder `<file>.lock`, made to hold it and removed to free it.
struct LockGuard(PathBuf);

impl LockGuard {
    /// Takes the lock within [`LOCK_BUDGET`] in every case: a held lock is waited for, a stale
    /// one is removed and tried again, and a stale one that cannot be removed (a file, a folder
    /// another process keeps open) is waited for like a held one. Past the budget it says which.
    fn acquire(file: &Path) -> std::io::Result<Self> {
        let mut name = file.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        let dir = file.with_file_name(name);
        let started = Instant::now();
        let mut delay = LOCK_MIN_DELAY;
        loop {
            let why = match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&dir)
                        .and_then(|meta| meta.modified())
                        .ok()
                        .and_then(|at| at.elapsed().ok())
                        .is_some_and(|age| age > LOCK_STALE);
                    if !stale {
                        "is held by another writer".to_owned()
                    } else {
                        match std::fs::remove_dir_all(&dir) {
                            // Freed: try at once, still within the budget.
                            Ok(()) if started.elapsed() < LOCK_BUDGET => continue,
                            Ok(()) => "was abandoned and freed too late".to_owned(),
                            Err(error) => format!("is abandoned but cannot be removed ({error})"),
                        }
                    }
                }
                Err(error) => return Err(error),
            };
            let left = LOCK_BUDGET.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!("{} {why}", dir.display()),
                ));
            }
            std::thread::sleep(delay.min(left));
            delay = (delay * 2).min(LOCK_MAX_DELAY);
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// The entries of `file`; an absent file has none. `None` for a file that is not a JSON object,
/// which is left as it is.
fn read_entries(file: &Path) -> std::io::Result<Option<Map<String, Value>>> {
    match std::fs::read(file) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            Ok(
                match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
                    Ok(Value::Object(entries)) => Some(entries),
                    _ => None,
                },
            )
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(Map::new())),
        Err(error) => Err(error),
    }
}

/// Writes `entries` to `file` as maho does: a 0600 temporary file renamed over the store.
fn write_entries(file: &Path, entries: &Map<String, Value>) -> std::io::Result<()> {
    let staged = file.with_file_name(format!("{AUTH_FILE}.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(&Value::Object(entries.clone()))
        .map_err(std::io::Error::other)?;
    let written = super::agent_home::write_private(&staged, text.as_bytes());
    if let Err(error) = written.and_then(|()| std::fs::rename(&staged, file)) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    Ok(())
}

/// One pass between the owner's agent folder `owner` and the private one `pane`, under both
/// locks (the owner's first, always). Blocking.
pub fn sync(owner: &Path, pane: &Path) -> std::io::Result<SyncReport> {
    let owner_file = owner.join(AUTH_FILE);
    let pane_file = pane.join(AUTH_FILE);
    let _owner_lock = LockGuard::acquire(&owner_file)?;
    let _pane_lock = LockGuard::acquire(&pane_file)?;
    let Some(owner_entries) = read_entries(&owner_file)? else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the owner's auth.json is not a JSON object; nothing was shared",
        ));
    };
    // A pane file that is not an object holds nothing worth keeping.
    let pane_entries = read_entries(&pane_file)?.unwrap_or_default();
    let (next_owner, next_pane, report) = merge(&owner_entries, &pane_entries);
    if report.pane_changed || !pane_file.exists() {
        write_entries(&pane_file, &next_pane)?;
    }
    if report.owner_changed {
        write_entries(&owner_file, &next_owner)?;
    }
    Ok(report)
}

/// The reason a pane for someone else cannot start with its private agent folder `agent` after the
/// pass `report`: the provider of `model` (`provider/model`, else the folder's `defaultProvider`)
/// has no login there, or, with none named, no provider has. Logins count from `auth.json` (as
/// shared) and from `models.json` providers that log in by themselves. `None` when it can start,
/// and when `models.json` is in a form only maho reads: maho then starts and says itself what it
/// lacks. A `models.json` that cannot be read at all is a reason of its own (MINOR 13: the pane
/// started and failed inside maho with no reason sent to the messenger).
pub fn no_login(report: &SyncReport, agent: &Path, model: Option<&str>) -> Option<String> {
    let (from_models, models_not) = match models_logins(agent) {
        Ok(logins) => logins?,
        Err(why) => return Some(format!("its settings file {why}")),
    };
    let usable = |provider: &str| {
        report
            .shared
            .iter()
            .chain(&from_models)
            .any(|name| name == provider)
    };
    let provider = model
        .and_then(|model| model.split_once('/'))
        .map(|(provider, _)| provider.to_owned())
        .or_else(|| {
            std::fs::read(agent.join("settings.json"))
                .ok()
                .and_then(|text| serde_json::from_slice::<Value>(&text).ok())
                .and_then(|settings| settings.get("defaultProvider")?.as_str().map(str::to_owned))
        });
    match &provider {
        Some(provider) if usable(provider.as_str()) => return None,
        None if !report.shared.is_empty() || !from_models.is_empty() => return None,
        _ => {}
    }
    let mut reasons = Vec::new();
    if let Some(provider) = &provider {
        reasons.push(format!(
            "the model it would use is from {provider}, which has no login it can use"
        ));
    }
    if !report.withheld.is_empty() {
        reasons.push(format!(
            "the owner's login ({}) is in a form Ferryx cannot keep in step between his own agent and a pane for someone else, and sharing it could sign him out",
            report.withheld.join(", ")
        ));
    }
    let from_env: Vec<&str> = report
        .from_env
        .iter()
        .chain(&models_not)
        .map(String::as_str)
        .collect();
    if !from_env.is_empty() {
        reasons.push(format!(
            "the owner's API key ({}) comes from an environment variable or a command, and a pane for someone else gets none of his environment",
            from_env.join(", ")
        ));
    }
    if reasons.is_empty() {
        reasons.push("the owner's agent has no login stored to share with a pane for someone else (an API key given only by an environment variable is not passed on)".to_owned());
    }
    Some(format!(
        "{}; store an API key in maho's auth.json or models.json on this computer to let such panes answer",
        reasons.join("; ")
    ))
}

/// The pairs of folders kept in step while this hub runs, each with its watcher.
static WATCHED: OnceLock<Mutex<BTreeMap<PathBuf, notify::RecommendedWatcher>>> = OnceLock::new();

/// Keeps `pane`'s login in step with `owner`'s whenever either `auth.json` changes, from now on
/// for the life of this hub process (once per private folder). The watcher reacts to the rename
/// maho writes with; a pass that finds both in step writes nothing, so its own write ends there.
pub fn watch(owner: &Path, pane: &Path) -> notify::Result<()> {
    use notify::Watcher as _;
    let mut watched = WATCHED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if watched.contains_key(pane) {
        return Ok(());
    }
    let (owner_dir, pane_dir) = (owner.to_path_buf(), pane.to_path_buf());
    let (owner_in, pane_in) = (owner_dir.clone(), pane_dir.clone());
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        if matches!(event.kind, notify::EventKind::Access(_)) {
            return;
        }
        let touches_login = event.paths.iter().any(|path| {
            path.file_name().is_some_and(|name| name == AUTH_FILE)
                && (path.parent() == Some(owner_in.as_path())
                    || path.parent() == Some(pane_in.as_path()))
        });
        if touches_login {
            if let Err(error) = sync(&owner_in, &pane_in) {
                tracing::warn!(%error, "the login of the panes for others was not kept in step with the owner's");
            }
        }
    })?;
    watcher.watch(&owner_dir, notify::RecursiveMode::NonRecursive)?;
    watcher.watch(&pane_dir, notify::RecursiveMode::NonRecursive)?;
    watched.insert(pane_dir, watcher);
    Ok(())
}

/// Stops keeping `pane` in step: its folder is being removed.
pub fn unwatch(pane: &Path) {
    if let Some(watched) = WATCHED.get() {
        watched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(pane);
    }
}

/// One pass for every private folder this hub keeps in step, as a pane ends. Blocking.
pub fn sync_all(owner: &Path) {
    let panes: Vec<PathBuf> = WATCHED
        .get()
        .map(|watched| {
            watched
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .keys()
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for pane in panes {
        if let Err(error) = sync(owner, &pane) {
            tracing::warn!(%error, "the login of the panes for others was not kept in step with the owner's");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn login(refresh: &str, expires: f64) -> Value {
        json!({"type": "oauth", "access": format!("a-{refresh}"), "refresh": refresh, "expires": expires})
    }

    fn folders() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let owner = root.path().join("owner");
        let pane = root.path().join("pane");
        std::fs::create_dir_all(&owner).unwrap();
        std::fs::create_dir_all(&pane).unwrap();
        (root, owner, pane)
    }

    fn put(folder: &Path, value: Value) {
        std::fs::write(folder.join(AUTH_FILE), value.to_string()).unwrap();
    }

    fn get(folder: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(folder.join(AUTH_FILE)).unwrap()).unwrap()
    }

    /// A login the pane refreshed reaches the owner, and the owner's refresh reaches the pane;
    /// nothing else in the owner's file changes and no provider is added to it.
    #[test]
    fn a_refresh_on_either_side_reaches_the_other() {
        let (_root, owner, pane) = folders();
        put(
            &owner,
            json!({"anthropic": login("r1", 1000.0), "openai": {"type": "api_key", "key": "k"}, "note": {"type": "custom"}}),
        );
        sync(&owner, &pane).unwrap();
        assert_eq!(
            get(&pane),
            json!({"anthropic": login("r1", 1000.0), "openai": {"type": "api_key", "key": "k"}})
        );

        let mut refreshed = get(&pane);
        refreshed["anthropic"] = login("r2", 2000.0);
        refreshed["extra"] = login("x", 9000.0);
        put(&pane, refreshed);
        let report = sync(&owner, &pane).unwrap();
        assert!(report.owner_changed);
        assert_eq!(
            get(&owner),
            json!({"anthropic": login("r2", 2000.0), "openai": {"type": "api_key", "key": "k"}, "note": {"type": "custom"}})
        );
        assert!(
            get(&pane).get("extra").is_none(),
            "the pane holds no login the owner has not"
        );

        let mut owner_side = get(&owner);
        owner_side["anthropic"] = login("r3", 3000.0);
        put(&owner, owner_side);
        sync(&owner, &pane).unwrap();
        assert_eq!(get(&pane)["anthropic"], login("r3", 3000.0));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for folder in [&owner, &pane] {
                let mode = std::fs::metadata(folder.join(AUTH_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600);
            }
        }
    }

    /// An older or equally old login never replaces a valid one, in either direction.
    #[test]
    fn an_older_login_never_wins() {
        let (_root, owner, pane) = folders();
        put(&owner, json!({"anthropic": login("new", 5000.0)}));
        put(&pane, json!({"anthropic": login("old", 4000.0)}));
        let report = sync(&owner, &pane).unwrap();
        assert!(!report.owner_changed);
        assert_eq!(get(&owner)["anthropic"], login("new", 5000.0));
        assert_eq!(get(&pane)["anthropic"], login("new", 5000.0));

        put(&pane, json!({"anthropic": login("same", 5000.0)}));
        sync(&owner, &pane).unwrap();
        assert_eq!(get(&owner)["anthropic"], login("new", 5000.0));
        assert_eq!(get(&pane)["anthropic"], login("new", 5000.0));
    }

    /// A login whose refresh state cannot be read is kept out of the pane and never taken from
    /// it, and a pane with no shareable login says why; an API key is always shared.
    #[test]
    fn a_login_that_cannot_be_compared_is_not_shared() {
        let (_root, owner, pane) = folders();
        let odd = json!({"type": "oauth", "access": "a", "refresh": "r"});
        let pooled = json!({"type": "oauth", "access": "a", "refresh": "r", "expires": 10.0, "accounts": [{"name": "x", "refresh": "y"}]});
        put(&owner, json!({"anthropic": odd, "openai-codex": pooled}));
        put(&pane, json!({"anthropic": login("p", 99_999.0)}));
        let report = sync(&owner, &pane).unwrap();
        assert_eq!(report.withheld, ["anthropic", "openai-codex"]);
        assert_eq!(get(&pane), json!({}));
        assert_eq!(
            get(&owner)["anthropic"],
            odd,
            "never replaced from the pane"
        );
        let reason = no_login(&report, &pane, None).expect("no login to start on");
        assert!(reason.contains("anthropic") && reason.contains("openai-codex"));

        put(
            &owner,
            json!({"anthropic": odd, "openai": {"type": "api_key", "key": "k"}}),
        );
        let report = sync(&owner, &pane).unwrap();
        assert_eq!(report.shared, ["openai"]);
        assert_eq!(no_login(&report, &pane, None), None);
    }

    /// An API key the owner's file only names the environment variable of is not passed to a pane
    /// for someone else (it gets none of his environment); when it is his only login the pane is
    /// refused saying so, instead of starting without a login.
    #[test]
    fn an_api_key_from_the_environment_is_refused_with_the_reason() {
        let (_root, owner, pane) = folders();
        put(
            &owner,
            json!({"anthropic": {"type": "api_key", "key": "$ANTHROPIC_API_KEY"}}),
        );
        let report = sync(&owner, &pane).unwrap();
        assert_eq!(report.from_env, ["anthropic"]);
        assert!(report.shared.is_empty());
        let reason = no_login(&report, &pane, None).expect("no login to start on");
        assert!(
            reason.contains("anthropic") && reason.contains("environment variable"),
            "{reason}"
        );

        // No stored login at all (maho then reads only its environment): refused, and said so.
        let empty = tempfile::tempdir().unwrap();
        let none = sync(empty.path(), &pane).unwrap();
        assert!(no_login(&none, &pane, None)
            .unwrap()
            .contains("environment variable"));
    }

    /// Passes run while maho holds its lock wait for it, and passes from several threads at once
    /// leave both files whole and equal, the newest login kept.
    #[test]
    fn concurrent_passes_and_a_held_lock_keep_both_files_whole() {
        let (_root, owner, pane) = folders();
        put(&owner, json!({"anthropic": login("o", 1000.0)}));
        put(&pane, json!({"anthropic": login("p", 2000.0)}));
        let held = owner.join(format!("{AUTH_FILE}.lock"));
        std::fs::create_dir(&held).unwrap();
        let passes: Vec<_> = (0..4)
            .map(|_| {
                let (owner, pane) = (owner.clone(), pane.clone());
                std::thread::spawn(move || sync(&owner, &pane))
            })
            .collect();
        // The holder writes its own refresh under the lock, then frees it, as maho does.
        let holder = {
            let owner = owner.clone();
            std::thread::spawn(move || {
                write_entries(
                    &owner.join(AUTH_FILE),
                    &json!({"anthropic": login("held", 3000.0)})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
                .unwrap();
                std::fs::remove_dir(&held).unwrap();
            })
        };
        holder.join().unwrap();
        for pass in passes {
            pass.join().unwrap().unwrap();
        }
        assert_eq!(get(&owner)["anthropic"], login("held", 3000.0));
        assert_eq!(get(&pane)["anthropic"], login("held", 3000.0));
        assert!(!owner.join(format!("{AUTH_FILE}.lock")).exists());
        assert!(!pane.join(format!("{AUTH_FILE}.lock")).exists());
    }

    /// M4: an abandoned lock that is a file, not a folder, cannot be removed as one; the pass
    /// waits within maho's budget and then gives up saying why, instead of spinning.
    #[test]
    fn an_abandoned_lock_that_cannot_be_removed_ends_within_the_budget() {
        let (_root, owner, pane) = folders();
        put(&owner, json!({"anthropic": login("o", 1000.0)}));
        let lock = owner.join(format!("{AUTH_FILE}.lock"));
        std::fs::write(&lock, "").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(120);
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let started = Instant::now();
        let error = sync(&owner, &pane).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert!(error.to_string().contains("cannot be removed"), "{error}");
        assert!(
            started.elapsed() < LOCK_BUDGET + LOCK_MAX_DELAY,
            "{:?}",
            started.elapsed()
        );
        assert!(lock.is_file(), "nothing of another writer's is deleted");
    }

    /// m4: the temporary file beside the owner's login is owner-only from the moment it exists,
    /// whatever the process umask.
    #[cfg(unix)]
    #[test]
    fn the_temporary_login_file_is_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let staged = root.path().join("auth.json.1.tmp");
        super::super::agent_home::write_private(&staged, b"{}").unwrap();
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fn models(agent: &Path, value: Value) {
        std::fs::write(agent.join("models.json"), value.to_string()).unwrap();
    }

    /// A models.json provider with a literal key is a login of its own: the pane starts.
    #[test]
    fn a_literal_models_key_alone_lets_the_pane_start() {
        let (_root, owner, pane) = folders();
        put(&owner, json!({}));
        let report = sync(&owner, &pane).unwrap();
        models(
            &pane,
            json!({"providers": {"p": {"baseUrl": "https://x/v1", "apiKey": "sk-1$$"}}}),
        );
        assert_eq!(no_login(&report, &pane, None), None);
        assert_eq!(no_login(&report, &pane, Some("p/sol")), None);
    }

    /// MINOR 13: a models.json that cannot be read at all (here a folder of that name) is named
    /// as the reason the pane does not start. The old code let it start, and it failed inside
    /// maho with no reason sent to the messenger.
    #[test]
    fn an_unreadable_models_file_is_the_reason_the_pane_does_not_start() {
        let (_root, owner, pane) = folders();
        put(&owner, json!({}));
        let report = sync(&owner, &pane).unwrap();
        std::fs::create_dir(pane.join("models.json")).unwrap();
        let reason = no_login(&report, &pane, None).expect("refused with a reason");
        assert!(reason.contains("models.json"), "{reason}");
        assert!(reason.contains("cannot be read"), "{reason}");
    }

    /// A local server needs no key: the pane starts.
    #[test]
    fn a_keyless_local_provider_lets_the_pane_start() {
        let (_root, owner, pane) = folders();
        put(&owner, json!({}));
        let report = sync(&owner, &pane).unwrap();
        models(
            &pane,
            json!({"providers": {"local": {"baseUrl": "http://localhost:11434/v1"}}}),
        );
        assert_eq!(no_login(&report, &pane, None), None);
    }

    /// A models.json key that names a variable or runs a command is not the pane's: refused,
    /// naming the provider; so is a model whose provider has no login while another has one.
    #[test]
    fn a_models_key_from_the_environment_is_refused_with_the_reason() {
        let (_root, owner, pane) = folders();
        put(&owner, json!({}));
        let report = sync(&owner, &pane).unwrap();
        models(
            &pane,
            json!({"providers": {
                "envp": {"baseUrl": "https://x/v1", "apiKey": "${OWNER_KEY}"},
                "cmdp": {"baseUrl": "https://y/v1", "apiKey": "!op read key"}
            }}),
        );
        let reason = no_login(&report, &pane, None).expect("refused");
        assert!(
            reason.contains("envp") && reason.contains("cmdp"),
            "{reason}"
        );

        models(
            &pane,
            json!({"providers": {
                "envp": {"baseUrl": "https://x/v1", "apiKey": "$OWNER_KEY"},
                "local": {"baseUrl": "http://localhost/v1"}
            }}),
        );
        assert_eq!(no_login(&report, &pane, None), None);
        let reason =
            no_login(&report, &pane, Some("envp/m")).expect("its model's provider has none");
        assert!(reason.contains("envp"), "{reason}");
    }

    /// A models.json maho reads but plain JSON does not (comments, a trailing comma) is not a
    /// reason to refuse: maho starts and speaks for itself.
    #[test]
    fn a_models_file_with_comments_does_not_refuse_the_pane() {
        let (_root, owner, pane) = folders();
        put(&owner, json!({}));
        let report = sync(&owner, &pane).unwrap();
        std::fs::write(
            pane.join("models.json"),
            "{\n  // local\n  \"providers\": {\"local\": {\"baseUrl\": \"http://localhost/v1\",},},\n}\n",
        )
        .unwrap();
        assert_eq!(no_login(&report, &pane, None), None);
        assert_eq!(no_login(&report, &pane, Some("local/m")), None);
    }

    /// maho's escapes and the entry's own env map count as standing alone.
    #[test]
    fn a_key_stands_alone_by_mahos_rule() {
        assert!(key_stands_alone("sk-abc", None));
        assert!(key_stands_alone("cost$$5", None));
        assert!(key_stands_alone("a$!b", None));
        assert!(key_stands_alone("${A}", json!({"A": "v"}).as_object()));
        assert!(!key_stands_alone("$A", None));
        assert!(!key_stands_alone("pre${A}post", None));
        assert!(!key_stands_alone("!cat key", None));
        assert!(!key_stands_alone("", None));
    }
}
