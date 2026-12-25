//! Hub settings that omo-gateway read from its launchd environment.
//!
//! omo's plist carried `OMON_GITHUB_SOURCE_ENABLED`, `OMON_DEFAULT_EFFORT`, `SLACK_HOME_CHANNEL`,
//! and related settings in `EnvironmentVariables`. The ferryx daemon is started with its
//! own environment, so those settings are copied once into the hub env file (`env` in the hosted
//! bot's home, [`crate::supervisor_home`]; mode 0600,
//! `KEY=VALUE` lines) by `ferryx hub env import --from-plist <plist>`. The hub reads every
//! setting through [`var`]: the daemon's own environment wins, then the file. Child processes
//! get the file's entries too, unless the daemon already sets them, as omo's children did.
//! Values are never logged; only key names are reported.

use std::collections::BTreeMap;
use std::env::VarError;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::running_bot;
use crate::supervisor_home::SupervisorId;
use crate::{HubError, Result};

/// Keys that describe the process rather than a hub setting. They are not imported.
pub(crate) const PROCESS_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "__CF_USER_TEXT_ENCODING",
    "XPC_FLAGS",
    "XPC_SERVICE_NAME",
    "SSH_AUTH_SOCK",
];

/// Facts of the machine a daemon runs on that a hub reads by name: where the owner's tools keep
/// their homes, the platform's directories, locale and proxy, and the Ferryx directories and
/// programs installed here. With [`PROCESS_KEYS`] they are the only process variables a bot other
/// than `default` sees ([`var`]). A token, secret, channel, owner, account or model setting is
/// never one of them.
const MACHINE_KEYS: &[&str] = &[
    // Homes of the machine's tools.
    "USERPROFILE",
    "OMO_HOME",
    "HERMES_HOME",
    "MAHO_CODING_AGENT_DIR",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_REMOTE_MEMORY_DIR",
    "CLAUDE_CODE_PROJECT_DIR_NAME",
    "CODEX_HOME",
    // Platform.
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "PATHEXT",
    "XDG_RUNTIME_DIR",
    "LANG",
    "LC_ALL",
    "TZ",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    // Ferryx directories and programs.
    "FERRYX_RUNTIME_DIR",
    "FERRYX_DATA_DIR",
    "FERRYX_HUB_MHC_BIN",
    "FERRYX_HUB_WEB_ROOT",
    "DASHBOARD_WEB_ROOT",
    "FERRYX_HUB_EXTRA_PATH",
    "OMON_EXTRA_PATH",
    "EXTRA_PATH",
    "OMON_WHISPER_MODEL",
    crate::cron_exec::CRON_LLM_BIN_ENV,
    crate::cron_exec::CRON_ASIDE_BIN_ENV,
];

static FILE_ENV: OnceLock<BTreeMap<String, String>> = OnceLock::new();

/// Switches the active bot for process-wide helpers ([`var`], [`var_os`], [`read_file_env`],
/// [`env_file_path`], [`child_env`]). `default` clears the override so daemon env and
/// `~/.ferryx/hub/env` apply again; any other bot reads only `~/.ferryx/hubs/<id>/env` and the
/// facts of the machine ([`var`]).
pub fn set_active_bot(id: SupervisorId) {
    let own = (!id.is_default()).then(|| {
        let entries = Arc::new(read_file_env_for(&id));
        (id, entries)
    });
    running_bot::enter(own);
}

/// Switches the active bot using `home` as the user home directory (for isolated tests and
/// callers that already resolved home).
pub fn set_active_bot_in(home: &Path, id: SupervisorId) {
    let own = (!id.is_default()).then(|| {
        let entries = Arc::new(read_file_env_for_in(home, &id));
        (id, entries)
    });
    running_bot::enter(own);
}

/// The bot of the calling task: `default` unless [`set_active_bot`] selected another, or
/// [`running_bot::carry`] keeps the one the task began under.
pub fn active_bot() -> SupervisorId {
    running_bot::current()
        .own
        .map(|(id, _)| id)
        .unwrap_or_default()
}

fn active_non_default_env() -> Option<Arc<BTreeMap<String, String>>> {
    running_bot::current().own.map(|(_, entries)| entries)
}

/// The daemon environment's own value of a hub setting, which is one of `default` alone.
pub fn process_setting(key: &str) -> Option<String> {
    active_bot()
        .is_default()
        .then(|| std::env::var(key).ok())
        .flatten()
}

/// The user's home directory: `HOME`, else `USERPROFILE` (Windows). Empty values are unset.
/// `None` when neither resolves; callers must not fall back to a relative path.
pub fn home_dir() -> Option<PathBuf> {
    home_dir_from(|key| std::env::var_os(key))
}

fn home_dir_from(lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|key| lookup(key).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// The owner's home: `HOME`, else `USERPROFILE` (Windows). Same as [`home_dir`].
pub fn home() -> Option<PathBuf> {
    home_dir()
}

/// The hub workspace root for bot `id`: an explicit `OMON_WORKSPACE_ROOT` value if set (a blank
/// value counts as unset), else `workspace` in bot `id`'s home.
pub fn workspace_root_for(
    configured: Option<String>,
    home: Option<&std::path::Path>,
    id: &SupervisorId,
) -> Option<PathBuf> {
    configured
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.map(|home| {
                crate::supervisor_home::supervisor_home_in(home, id)
                    .join(crate::supervisor_home::WORKSPACE_DIR)
            })
        })
}

/// [`workspace_root_for`] the active bot, as its own settings name it. Lives here, not in the Slack
/// client, so a build without `hub-slack` still resolves the workspace every hub session runs in.
pub fn workspace_root() -> Option<PathBuf> {
    workspace_root_for(
        var("OMON_WORKSPACE_ROOT").ok(),
        home_dir().as_deref(),
        &active_bot(),
    )
}

/// `<home>/.ferryx/hub/env` for `default`, else `<home>/.ferryx/hubs/<id>/env`.
pub fn env_file_path_for_in(home: &Path, id: &SupervisorId) -> PathBuf {
    crate::supervisor_home::supervisor_home_in(home, id).join("env")
}

/// The env file for bot `id`. Only `default` honors `FERRYX_HUB_ENV_FILE`. Under tests or
/// `test-env-isolation`, returns `None` when not explicitly overridden for `default`.
pub fn env_file_path_for(id: &SupervisorId) -> Option<PathBuf> {
    if id.is_default() {
        return env_file_path_from(std::env::var_os("FERRYX_HUB_ENV_FILE"), home_dir());
    }
    bot_files_home().map(|home| env_file_path_for_in(&home, id))
}

/// The home a non-default bot's files resolve under. Under tests or `test-env-isolation` only a
/// home named in `FERRYX_HUB_ISOLATED_HOME` counts, never the machine's own.
pub(crate) fn bot_files_home() -> Option<PathBuf> {
    if cfg!(any(test, feature = "test-env-isolation")) {
        return std::env::var_os("FERRYX_HUB_ISOLATED_HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
    }
    home_dir()
}

/// `env` in the active bot's home (`default` also honors `FERRYX_HUB_ENV_FILE`). The home is
/// [`home_dir`].
///
/// A test of this crate, or of the app (feature `test-env-isolation`, which only the app's
/// dev-dependencies enable), never falls back to the default path: on the machine that runs the
/// hub that file holds the live Slack token and home channel, and a test that read them posted
/// a fixture alert to the owner's channel. An explicit `FERRYX_HUB_ENV_FILE` is still honored
/// for `default`.
pub fn env_file_path() -> Option<PathBuf> {
    env_file_path_for(&active_bot())
}

fn env_file_path_from(explicit: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = explicit.filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(path));
    }
    if cfg!(any(test, feature = "test-env-isolation")) {
        return None;
    }
    home.map(|home| env_file_path_for_in(&home, &SupervisorId::default()))
}

/// Entries from the default hub env file, read once. A missing or unreadable file is empty.
pub fn file_env() -> &'static BTreeMap<String, String> {
    FILE_ENV.get_or_init(|| {
        let entries = read_file_env_for(&SupervisorId::default());
        tracing::info!(keys = entries.len(), "hub env file loaded");
        entries
    })
}

/// Entries of bot `id`'s env file under `home`, read fresh from disk.
pub fn read_file_env_for_in(home: &Path, id: &SupervisorId) -> BTreeMap<String, String> {
    read_env_file_at(&env_file_path_for_in(home, id))
}

/// Entries of bot `id`'s env file as they are on disk now.
pub fn read_file_env_for(id: &SupervisorId) -> BTreeMap<String, String> {
    match env_file_path_for(id) {
        Some(path) => read_env_file_at(&path),
        None => BTreeMap::new(),
    }
}

/// Entries of the active bot's hub env file as they are on disk now, read again on every call
/// (unlike the cached [`file_env`]), so a setting written by [`set_file_entries`] is seen without
/// a process restart. A missing or unreadable file is empty.
pub fn read_file_env() -> BTreeMap<String, String> {
    read_file_env_for(&active_bot())
}

pub fn read_env_file_at(path: &Path) -> BTreeMap<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_env_file(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "hub env file was not read");
            BTreeMap::new()
        }
    }
}

/// Merges `entries` into the hub env file ([`env_file_path`]) with [`write_merged`], creating
/// its directory (mode 0700) when missing. Returns the key names the file holds; values are
/// never returned.
pub fn set_file_entries(entries: &BTreeMap<String, String>) -> Result<Vec<String>> {
    let dest = env_file_path()
        .ok_or_else(|| HubError::message("hub env file: neither HOME nor USERPROFILE is set"))?;
    set_entries_at(&dest, entries)
}

fn set_entries_at(dest: &Path, entries: &BTreeMap<String, String>) -> Result<Vec<String>> {
    if let Some(parent) = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if !parent.exists() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(parent)
                .map_err(|error| HubError::message(format!("{}: {error}", parent.display())))?;
        }
    }
    write_merged(dest, entries)
}

/// Looks up `key` for bot `id`: `default` reads `process`, then its `file`; every other bot reads
/// its own `file` and, for a fact of the machine alone, `process` ([`bot_value`]).
pub fn var_for(
    key: &str,
    id: &SupervisorId,
    file: &BTreeMap<String, String>,
    process: impl FnOnce(&str) -> std::result::Result<String, VarError>,
) -> std::result::Result<String, VarError> {
    if id.is_default() {
        lookup(key, process(key), file)
    } else {
        bot_value(key, file.get(key).cloned(), || process(key).ok()).ok_or(VarError::NotPresent)
    }
}

/// What a bot other than `default` reads for `key`. A [`PROCESS_KEYS`] entry describes the running
/// process, so the process answers first. Another fact of the machine ([`MACHINE_KEYS`]) comes from
/// the process unless the bot's own env file names it. Everything else is the bot's own file or
/// nothing: the process may carry the settings and secrets of `default`.
fn bot_value<T>(key: &str, own: Option<T>, process: impl FnOnce() -> Option<T>) -> Option<T> {
    if PROCESS_KEYS.contains(&key) {
        process().or(own)
    } else if MACHINE_KEYS.contains(&key) {
        own.or_else(process)
    } else {
        own
    }
}

/// For `default`: the daemon environment first, then `~/.ferryx/hub/env`, then the task's
/// [`with_fallback`] entries. For any other bot: that bot's env file and the facts of the machine
/// ([`bot_value`]), then the task's [`with_fallback`] entries.
pub fn var(key: &str) -> std::result::Result<String, VarError> {
    let Some(bot_env) = active_non_default_env() else {
        return default_var(key);
    };
    let found = bot_value(key, bot_env.get(key).cloned(), || std::env::var(key).ok());
    or_fallback(key, found.ok_or(VarError::NotPresent))
}

/// [var] as the default bot reads it, whichever bot is active.
pub fn default_var(key: &str) -> std::result::Result<String, VarError> {
    or_fallback(key, lookup(key, std::env::var(key), file_env()))
}

fn or_fallback(
    key: &str,
    found: std::result::Result<String, VarError>,
) -> std::result::Result<String, VarError> {
    match found {
        Err(VarError::NotPresent) => fallback(key).ok_or(VarError::NotPresent),
        other => other,
    }
}

/// [`var`] as an `OsString`.
pub fn var_os(key: &str) -> Option<OsString> {
    if let Some(bot_env) = active_non_default_env() {
        bot_value(key, bot_env.get(key).map(OsString::from), || {
            std::env::var_os(key)
        })
        .or_else(|| fallback(key).map(OsString::from))
    } else {
        std::env::var_os(key)
            .or_else(|| file_env().get(key).map(OsString::from))
            .or_else(|| fallback(key).map(OsString::from))
    }
}

tokio::task_local! {
    static FALLBACK: BTreeMap<String, String>;
}

/// Runs `future` with `entries` read by [`var`] and [`var_os`] for keys that neither the
/// daemon environment nor the hub env file sets: a machine's own setting always wins. The
/// entries live only in this task, never in the process environment or on disk.
pub async fn with_fallback<F: std::future::Future>(
    entries: BTreeMap<String, String>,
    future: F,
) -> F::Output {
    FALLBACK.scope(entries, future).await
}

pub(crate) fn fallback(key: &str) -> Option<String> {
    FALLBACK
        .try_with(|entries| entries.get(key).cloned())
        .ok()
        .flatten()
}

/// The keys a hub needs to post its owner lines to Slack: the bot token, the home channel and
/// the owner (the home channel's fallback).
pub const SLACK_DELIVERY_KEYS: &[&str] = &[
    "SLACK_BOT_TOKEN",
    "SLACK_HOME_CHANNEL",
    "FERRYX_HUB_SLACK_OWNER",
];

/// The [`SLACK_DELIVERY_KEYS`] a checkpoint archive's exported hub env carries (its
/// `env/hub.env` entry, already limited to machine-independent keys at export). Only that
/// entry is buffered. Blocking.
pub fn archive_delivery_env(archive: &[u8]) -> Result<BTreeMap<String, String>> {
    use std::io::Read;
    let mut env = BTreeMap::new();
    crate::checkpoint::visit_archive(
        archive,
        crate::checkpoint::CHECKPOINT_MAX_ARCHIVE_BYTES,
        |name, entry| {
            if name == crate::checkpoint::ARCHIVE_ENV {
                let mut text = String::new();
                Read::take(&mut *entry, 64 * 1024).read_to_string(&mut text)?;
                env = parse_env_file(&text);
            }
            Ok(())
        },
    )
    .map_err(|error| HubError::message(format!("checkpoint env: {error}")))?;
    env.retain(|key, value| SLACK_DELIVERY_KEYS.contains(&key.as_str()) && !value.is_empty());
    Ok(env)
}

fn lookup(
    key: &str,
    process: std::result::Result<String, VarError>,
    file: &BTreeMap<String, String>,
) -> std::result::Result<String, VarError> {
    match process {
        Err(VarError::NotPresent) => file.get(key).cloned().ok_or(VarError::NotPresent),
        other => other,
    }
}

/// File entries for child processes of bot `id`. For `default`, entries the daemon environment
/// already sets are skipped (the child inherits them); for any other bot, every non-process entry
/// of that bot's env file is passed so daemon process env never shadows it. The facts of the
/// machine reach every child by inheritance.
pub fn child_env_for(
    id: &SupervisorId,
    file: &BTreeMap<String, String>,
    present: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    if id.is_default() {
        child_env_from(file, present)
    } else {
        file.iter()
            .filter(|(key, _)| !PROCESS_KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
}

/// File entries for child processes of the active bot.
pub fn child_env() -> Vec<(String, String)> {
    if let Some(bot_env) = active_non_default_env() {
        child_env_for(&active_bot(), &bot_env, |_| false)
    } else {
        child_env_from(file_env(), |key| std::env::var_os(key).is_some())
    }
}

/// Prefixes of hub settings and chat credentials. In the daemon environment they are those of
/// `default`. A login of the tools themselves (`ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`,
/// `GH_TOKEN`) is not among them: it is the machine's, like the login files in the tools' homes
/// ([`MACHINE_KEYS`]), so the children of every bot inherit it. A model key (`*_API_KEY`) is a
/// bot's own and is withheld.
pub(crate) const SETTING_PREFIXES: &[&str] = &[
    "SLACK_",
    "DISCORD_",
    "TELEGRAM_",
    "FERRYX_HUB_",
    "OMON_",
    "TYPESAFE_",
];

/// The variables a child of the active bot must not inherit from the daemon: for a bot other than
/// `default`, every hub setting, chat credential and model key that is no fact of the machine.
pub fn withheld_from_children() -> Vec<OsString> {
    if active_bot().is_default() {
        return Vec::new();
    }
    std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| {
            key.to_str().is_some_and(|key| {
                let setting = key.ends_with("_API_KEY")
                    || SETTING_PREFIXES
                        .iter()
                        .any(|prefix| key.starts_with(prefix));
                setting && !MACHINE_KEYS.contains(&key)
            })
        })
        .collect()
}

fn child_env_from(
    file: &BTreeMap<String, String>,
    present: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    file.iter()
        .filter(|(key, _)| !present(key) && !PROCESS_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Parses `KEY=VALUE` lines. `export ` prefixes, blank lines and `#` comments are allowed;
/// a value wrapped in matching single or double quotes is unwrapped.
pub fn parse_env_file(text: &str) -> BTreeMap<String, String> {
    let mut entries = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !valid_key(key) {
            continue;
        }
        entries.insert(key.to_owned(), unquote(value.trim()).to_owned());
    }
    entries
}

fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !key.starts_with(|c: char| c.is_ascii_digit())
}

/// One line per entry. Values with newlines cannot round-trip through the file and are skipped.
pub fn render_env_file(entries: &BTreeMap<String, String>) -> String {
    let mut text = String::from(
        "# Hub settings imported from omo-gateway. Mode 0600; holds secrets, do not share.\n",
    );
    for (key, value) in entries {
        if value.contains('\n') || value.contains('\r') {
            continue;
        }
        text.push_str(key);
        text.push('=');
        text.push_str(value);
        text.push('\n');
    }
    text
}

/// `EnvironmentVariables` of a launchd plist, minus process keys.
pub fn plist_environment(plist: &Path) -> Result<BTreeMap<String, String>> {
    let value = plist::Value::from_file(plist)
        .map_err(|error| HubError::message(format!("{}: {error}", plist.display())))?;
    let Some(env) = value
        .as_dictionary()
        .and_then(|dict| dict.get("EnvironmentVariables"))
        .and_then(plist::Value::as_dictionary)
    else {
        return Ok(BTreeMap::new());
    };
    Ok(env
        .iter()
        .filter(|(key, _)| valid_key(key) && !PROCESS_KEYS.contains(&key.as_str()))
        .filter_map(|(key, value)| {
            value
                .as_string()
                .map(|value| (key.clone(), value.to_owned()))
        })
        .collect())
}

/// Removes every `DISCORD_*` key (and the `FERRYX_HUB_DISCORD` switch) from an import, so
/// importing an omo plist can never turn Discord on. Returns the removed names.
pub fn drop_discord_keys(incoming: &mut BTreeMap<String, String>) -> Vec<String> {
    let names: Vec<String> = incoming
        .keys()
        .filter(|key| key.starts_with("DISCORD_") || key.as_str() == "FERRYX_HUB_DISCORD")
        .cloned()
        .collect();
    for name in &names {
        incoming.remove(name);
    }
    names
}

/// Removes every Telegram key from an import (`TELEGRAM_*`, `FERRYX_HUB_TELEGRAM*`, and an
/// `OMON_HOME_PLATFORM` that names Telegram), so importing an omo plist can never turn Telegram
/// on: it runs only after the owner stores a token with `ferryx hub telegram set-token`.
/// Returns the removed names.
pub fn drop_telegram_keys(incoming: &mut BTreeMap<String, String>) -> Vec<String> {
    let names: Vec<String> = incoming
        .iter()
        .filter(|(key, value)| {
            key.starts_with("TELEGRAM_")
                || key.starts_with("FERRYX_HUB_TELEGRAM")
                || (key.as_str() == "OMON_HOME_PLATFORM"
                    && value.trim().eq_ignore_ascii_case("telegram"))
        })
        .map(|(key, _)| key.clone())
        .collect();
    for name in &names {
        incoming.remove(name);
    }
    names
}

/// Merges `incoming` over the existing file at `dest` and writes it with mode 0600 through a
/// temporary file and rename. An exclusive `<dest>.lock` is held from the read to the rename, so
/// saves that overlap, in this process or another, keep each other's keys. Returns the key names
/// written; values are never returned.
pub fn write_merged(dest: &Path, incoming: &BTreeMap<String, String>) -> Result<Vec<String>> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|error| HubError::message(error.to_string()))?;
    }
    let _lock = lock_writes(dest)
        .map_err(|error| HubError::message(format!("{}: {error}", dest.display())))?;
    let mut entries = match std::fs::read_to_string(dest) {
        Ok(text) => parse_env_file(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(HubError::message(format!("{}: {error}", dest.display()))),
    };
    for (key, value) in incoming {
        entries.insert(key.clone(), value.clone());
    }
    let staged = dest.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    crate::checkpoint_import::write_private_file(&staged, render_env_file(&entries).as_bytes())
        .and_then(|()| std::fs::rename(&staged, dest))
        .map_err(|error| {
            let _ = std::fs::remove_file(&staged);
            HubError::message(format!("{}: {error}", dest.display()))
        })?;
    Ok(entries.keys().cloned().collect())
}

/// Takes the exclusive lock file beside `dest` that every read-merge-replace of it holds; released when the
/// returned file drops. Blocking.
pub(crate) fn lock_writes(dest: &Path) -> std::io::Result<std::fs::File> {
    let mut name = dest.as_os_str().to_owned();
    name.push(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(PathBuf::from(name))?;
    file.lock()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    /// A fallback entry is read only for a key the machine does not set; it never leaks out
    /// of its task.
    #[tokio::test]
    async fn a_fallback_entry_fills_only_an_unset_key_in_its_task() {
        let key = "FERRYX_HUB_TEST_FALLBACK_ONLY_KEY";
        let entries = std::collections::BTreeMap::from([(key.to_owned(), "x".to_owned())]);
        assert_eq!(
            super::with_fallback(entries.clone(), async { super::var(key) }).await,
            Ok("x".to_owned())
        );
        assert_eq!(
            super::with_fallback(entries, async { super::var_os("PATH") }).await,
            std::env::var_os("PATH"),
            "the daemon's own value wins"
        );
        assert!(super::var(key).is_err(), "outside the task");
    }

    /// Only the Slack delivery keys of a checkpoint's exported env are taken.
    #[test]
    fn a_checkpoint_archive_yields_its_slack_delivery_keys() {
        let env = b"SLACK_BOT_TOKEN=xoxb-t\nSLACK_HOME_CHANNEL=CHOME\nOPENAI_API_KEY=sk\nSLACK_APP_TOKEN=\n";
        let mut tar = tar::Builder::new(Vec::new());
        for (name, body) in [
            ("manifest.json", &b"{}"[..]),
            (crate::checkpoint::ARCHIVE_ENV, &env[..]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            tar.append_data(&mut header, name, body).unwrap();
        }
        let archive = zstd::stream::encode_all(&tar.into_inner().unwrap()[..], 0).unwrap();
        let keys = super::archive_delivery_env(&archive).unwrap();
        assert_eq!(
            keys.keys().map(String::as_str).collect::<Vec<_>>(),
            ["SLACK_BOT_TOKEN", "SLACK_HOME_CHANNEL"]
        );
    }

    #[test]
    fn discord_keys_are_never_imported() {
        let mut incoming = BTreeMap::new();
        for key in [
            "DISCORD_BOT_TOKEN",
            "DISCORD_HOME_CHANNEL",
            "FERRYX_HUB_DISCORD",
            "SLACK_APP_TOKEN",
        ] {
            incoming.insert(key.to_owned(), "x".to_owned());
        }
        let dropped = super::drop_discord_keys(&mut incoming);
        assert_eq!(
            dropped,
            [
                "DISCORD_BOT_TOKEN",
                "DISCORD_HOME_CHANNEL",
                "FERRYX_HUB_DISCORD"
            ]
        );
        assert_eq!(incoming.keys().collect::<Vec<_>>(), ["SLACK_APP_TOKEN"]);
    }

    #[test]
    fn telegram_keys_are_never_imported() {
        let mut incoming = BTreeMap::new();
        for (key, value) in [
            ("TELEGRAM_BOT_TOKEN", "x"),
            ("FERRYX_HUB_TELEGRAM_TOKEN", "x"),
            ("FERRYX_HUB_TELEGRAM_OWNER", "42"),
            ("OMON_HOME_PLATFORM", " Telegram "),
            ("SLACK_APP_TOKEN", "x"),
        ] {
            incoming.insert(key.to_owned(), value.to_owned());
        }
        let dropped = super::drop_telegram_keys(&mut incoming);
        assert_eq!(
            dropped,
            [
                "FERRYX_HUB_TELEGRAM_OWNER",
                "FERRYX_HUB_TELEGRAM_TOKEN",
                "OMON_HOME_PLATFORM",
                "TELEGRAM_BOT_TOKEN"
            ]
        );
        assert_eq!(incoming.keys().collect::<Vec<_>>(), ["SLACK_APP_TOKEN"]);
        let mut slack_home =
            BTreeMap::from([("OMON_HOME_PLATFORM".to_owned(), "slack".to_owned())]);
        assert!(super::drop_telegram_keys(&mut slack_home).is_empty());
    }

    use super::*;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn home_is_home_then_userprofile_and_never_empty() {
        assert_eq!(
            home_dir_from(env_of(&[("HOME", "/home/me"), ("USERPROFILE", "/other")])),
            Some(PathBuf::from("/home/me"))
        );
        assert_eq!(
            home_dir_from(env_of(&[("HOME", ""), ("USERPROFILE", "/profile")])),
            Some(PathBuf::from("/profile"))
        );
        assert_eq!(home_dir_from(env_of(&[("HOME", "")])), None);
        assert_eq!(home_dir_from(env_of(&[])), None);
    }

    /// Windows sets `USERPROFILE`, not `HOME`: the home resolves to an absolute path.
    #[cfg(windows)]
    #[test]
    fn on_windows_userprofile_is_the_home() {
        let home = home_dir_from(env_of(&[("USERPROFILE", r"C:\Users\me")])).unwrap();
        assert!(home.is_absolute());
        assert_eq!(
            home.join(".ferryx").join("hub").join("env"),
            PathBuf::from(r"C:\Users\me\.ferryx\hub\env")
        );
        assert!(
            home_dir().is_some_and(|home| home.is_absolute()),
            "the test host resolves a home"
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-hub-env-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn env_file_lines_parse_with_exports_quotes_and_comments() {
        let parsed = parse_env_file(
            "# comment\nexport OMON_GITHUB_SOURCE_ENABLED=1\nSLACK_HOME_CHANNEL=\"C1,C2\"\nOMON_DEFAULT_EFFORT='high'\n\nbad line\n9X=no\nFERRYX_HUB_MHC_BIN=/Users/me/.local/bin/mhc\n",
        );
        assert_eq!(parsed.get("OMON_GITHUB_SOURCE_ENABLED").unwrap(), "1");
        assert_eq!(parsed.get("SLACK_HOME_CHANNEL").unwrap(), "C1,C2");
        assert_eq!(parsed.get("OMON_DEFAULT_EFFORT").unwrap(), "high");
        assert_eq!(
            parsed.get("FERRYX_HUB_MHC_BIN").unwrap(),
            "/Users/me/.local/bin/mhc"
        );
        assert_eq!(parsed.len(), 4);
    }

    #[test]
    fn the_daemon_environment_wins_over_the_file() {
        let mut file = BTreeMap::new();
        file.insert("OMON_DEFAULT_EFFORT".to_owned(), "high".to_owned());
        assert_eq!(
            lookup("OMON_DEFAULT_EFFORT", Err(VarError::NotPresent), &file).unwrap(),
            "high"
        );
        assert_eq!(
            lookup("OMON_DEFAULT_EFFORT", Ok("low".into()), &file).unwrap(),
            "low"
        );
        assert!(lookup("MISSING", Err(VarError::NotPresent), &file).is_err());
    }

    #[test]
    fn children_get_file_entries_the_daemon_does_not_set() {
        let mut file = BTreeMap::new();
        file.insert("FERRYX_HUB_MHC_BIN".to_owned(), "/x/mhc".to_owned());
        file.insert("SLACK_HOME_CHANNEL".to_owned(), "C1".to_owned());
        file.insert("PATH".to_owned(), "/nope".to_owned());
        let env = child_env_from(&file, |key| key == "SLACK_HOME_CHANNEL");
        assert_eq!(
            env,
            vec![("FERRYX_HUB_MHC_BIN".to_owned(), "/x/mhc".to_owned())]
        );
    }

    #[test]
    fn a_launchd_plist_imports_into_a_private_env_file() {
        let dir = scratch("plist");
        let plist = dir.join("ai.omon.gateway.plist");
        std::fs::write(
            &plist,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>ai.omon.gateway</string>
<key>EnvironmentVariables</key><dict>
<key>PATH</key><string>/opt/homebrew/bin:/usr/bin</string>
<key>HOME</key><string>/Users/me</string>
<key>OMON_GITHUB_SOURCE_ENABLED</key><string>1</string>
<key>OMON_DEFAULT_EFFORT</key><string>high</string>
<key>SLACK_HOME_CHANNEL</key><string>CHOME</string>
<key>FERRYX_HUB_MHC_BIN</key><string>/Users/me/.local/bin/mhc</string>
</dict></dict></plist>"#,
        )
        .unwrap();
        let env = plist_environment(&plist).unwrap();
        assert!(!env.contains_key("PATH") && !env.contains_key("HOME"));
        let dest = dir.join("hub/env");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, "KEEP=me\nOMON_DEFAULT_EFFORT=low\n").unwrap();
        let keys = write_merged(&dest, &env).unwrap();
        assert_eq!(
            keys,
            [
                "FERRYX_HUB_MHC_BIN",
                "KEEP",
                "OMON_DEFAULT_EFFORT",
                "OMON_GITHUB_SOURCE_ENABLED",
                "SLACK_HOME_CHANNEL"
            ]
        );
        let written = parse_env_file(&std::fs::read_to_string(&dest).unwrap());
        assert_eq!(written.get("OMON_DEFAULT_EFFORT").unwrap(), "high");
        assert_eq!(written.get("KEEP").unwrap(), "me");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_home_falls_back_to_userprofile() {
        assert_eq!(
            home_dir_from(env_of(&[
                ("HOME", "/home/me"),
                ("USERPROFILE", "C:\\Users\\me")
            ])),
            Some(PathBuf::from("/home/me"))
        );
        assert_eq!(
            home_dir_from(env_of(&[("USERPROFILE", "C:\\Users\\me")])),
            Some(PathBuf::from("C:\\Users\\me"))
        );
        assert_eq!(
            home_dir_from(env_of(&[("HOME", ""), ("USERPROFILE", "C:\\Users\\me")])),
            Some(PathBuf::from("C:\\Users\\me"))
        );
        assert_eq!(home_dir_from(env_of(&[])), None);
    }

    #[test]
    fn overlapping_writes_keep_every_key_and_leave_no_temporary_file() {
        const WRITERS: usize = 8;
        const ROUNDS: usize = 25;
        let dir = scratch("overlap");
        let dest = dir.join("env");
        let start = std::sync::Barrier::new(WRITERS);
        let entry = |writer: usize, round: usize| (format!("KEY_{writer}_{round}"), "1".to_owned());
        std::thread::scope(|scope| {
            for writer in 0..WRITERS {
                let (dest, start) = (&dest, &start);
                scope.spawn(move || {
                    let results: Vec<_> = (0..ROUNDS)
                        .map(|round| {
                            start.wait();
                            write_merged(dest, &BTreeMap::from([entry(writer, round)]))
                        })
                        .collect();
                    for result in results {
                        result.unwrap();
                    }
                });
            }
        });
        let expected: BTreeMap<String, String> = (0..WRITERS)
            .flat_map(|writer| (0..ROUNDS).map(move |round| entry(writer, round)))
            .collect();
        assert_eq!(read_env_file_at(&dest), expected);
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["env", "env.lock"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn entries_set_into_a_missing_directory_are_read_back_fresh() {
        let dir = scratch("set");
        let dest = dir.join("nested/hub/env");
        assert!(
            read_env_file_at(&dest).is_empty(),
            "a missing file is empty"
        );
        let mut entries = BTreeMap::new();
        entries.insert("FERRYX_HUB_MHC_SUPERVISOR".to_owned(), "1".to_owned());
        let keys = set_entries_at(&dest, &entries).unwrap();
        assert_eq!(keys, ["FERRYX_HUB_MHC_SUPERVISOR"]);
        assert_eq!(
            read_env_file_at(&dest)
                .get("FERRYX_HUB_MHC_SUPERVISOR")
                .map(String::as_str),
            Some("1")
        );
        entries.insert("FERRYX_HUB_MHC_SUPERVISOR".to_owned(), "0".to_owned());
        entries.insert("OTHER".to_owned(), "x".to_owned());
        set_entries_at(&dest, &entries).unwrap();
        let fresh = read_env_file_at(&dest);
        assert_eq!(
            fresh.get("FERRYX_HUB_MHC_SUPERVISOR").map(String::as_str),
            Some("0")
        );
        assert_eq!(fresh.len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dest.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The live hub's `~/.ferryx/hub/env` holds its Slack token and home channel; a test reads
    /// only an env file it names explicitly.
    #[test]
    fn live_endpoint_in_test_env_skips_the_default_hub_env_file() {
        let home = PathBuf::from("/home/owner");
        assert_eq!(env_file_path_from(None, Some(home.clone())), None);
        let empty = Some(OsString::new());
        assert_eq!(env_file_path_from(empty, Some(home.clone())), None);
        let explicit = PathBuf::from("/tmp/scratch/env");
        assert_eq!(
            env_file_path_from(Some(explicit.clone().into_os_string()), Some(home)),
            Some(explicit)
        );
    }
}
