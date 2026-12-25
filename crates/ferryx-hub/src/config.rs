use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::chat::router::ProfileRoute;
use crate::error::{HubError, Result};

/// Browser bridge settings in hub config (`browser.loopback_allowlist`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BrowserConfig {
    /// Exact `scheme://host:port` loopback origins allowed for hub browser navigation.
    #[serde(alias = "loopback_allowlist")]
    pub loopback_allowlist: Vec<String>,
}

/// Settings the hub reads from a JSON file plus `FERRYX_HUB_*` and token env vars.
///
/// The importer stays off until `FERRYX_HUB_IMPORT=1`. Discord and voice stay off unless
/// the crate was built with those features and a token is present.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HubConfig {
    pub database_path: Option<PathBuf>,
    /// Existing omo-gateway sqlite file. Read only when import is invoked.
    pub import_from: Option<PathBuf>,
    pub import_invoked: bool,
    pub supervisor_cwd: Option<PathBuf>,
    /// Launch the supervisor pane preset. The headless engine starts either way.
    pub supervisor_pane: bool,
    /// The owner's Slack user id (`FERRYX_HUB_SLACK_OWNER`, else the first
    /// `SLACK_ALLOWED_USERS` entry). There is no built-in owner: unset, the hub runs without
    /// one and logs a configuration error at load.
    pub owner_slack_id: Option<String>,
    /// Slack channel for owner notices and approval cards (`SLACK_HOME_CHANNEL`).
    /// Absent means those posts go to the owner DM.
    pub slack_home_channel: Option<String>,
    /// The owner's Discord user id (`FERRYX_HUB_DISCORD_OWNER`). With
    /// `home_platform = "discord"` this is the DM owner notices go to.
    pub owner_discord_id: Option<String>,
    /// Discord channel for owner notices when `home_platform` is Discord
    /// (`DISCORD_HOME_CHANNEL`). Absent means those posts go to the owner DM.
    pub discord_home_channel: Option<String>,
    /// The owner's numeric Telegram user id (`FERRYX_HUB_TELEGRAM_OWNER`). Only private-chat
    /// messages from this id reach the supervisor; with `home_platform = "telegram"` owner
    /// notices go to the private chat with it (a private chat's id is the user's id).
    pub owner_telegram_id: Option<String>,
    /// Where owner-facing traffic (lead, digest, alerts) goes. omo-gateway reads
    /// `OMON_HOME_PLATFORM`: `discord` stays Discord, `telegram` is Telegram, everything else is
    /// Slack.
    #[serde(default)]
    pub home_platform: Option<String>,
    pub tracker_addr: Option<String>,
    pub tracker_owner_token: Option<String>,
    pub meta_session_id: Option<String>,
    /// Profile routes. A route with `paneSessionId` sends that channel to a lane pane.
    #[serde(default)]
    pub profile_routes: Vec<ProfileRoute>,
    /// `TYPESAFE_*` values. The judge reads these and does not scrape `~/.zshenv`.
    pub typesafe: BTreeMap<String, String>,
    /// The owner's language as a BCP 47 tag (`ko`, `en-US`): the config-file counterpart of
    /// `FERRYX_HUB_OWNER_LANGUAGE`. The environment and the hub env file win over it.
    pub owner_language: Option<String>,
    /// The owner's IANA time zone (`Asia/Seoul`, `Europe/Paris`): the config-file counterpart of
    /// `FERRYX_HUB_OWNER_TIMEZONE`. The environment and the hub env file win over it.
    pub owner_timezone: Option<String>,
    /// Browser bridge configuration (`browser.loopback_allowlist`).
    #[serde(default)]
    pub browser: BrowserConfig,
}

impl HubConfig {
    /// File at `FERRYX_HUB_CONFIG`, then env overrides. Missing file is an empty config.
    ///
    /// For the `default` bot, daemon process env and `~/.ferryx/hub/env` apply; for any other
    /// bot, only `~/.ferryx/hubs/<id>/config.json` and `~/.ferryx/hubs/<id>/env` apply (D5).
    ///
    /// The file's `ownerLanguage` / `ownerTimezone` are exported as `FERRYX_HUB_OWNER_LANGUAGE`
    /// / `FERRYX_HUB_OWNER_TIMEZONE` when neither the environment nor the hub env file sets
    /// them (only for `default`, so switching bots never pollutes process env).
    pub fn load() -> Result<Self> {
        let bot = crate::hub_env::active_bot();
        if !bot.is_default() {
            if let Some(bot_home) = crate::supervisor_home::supervisor_home(&bot) {
                return Self::load_for(&bot_home, &bot);
            }
            return Ok(Self::default());
        }
        Self::load_default()
    }

    /// The default bot's config, whichever bot is active.
    fn load_default() -> Result<Self> {
        let mut config = match crate::hub_env::default_var("FERRYX_HUB_CONFIG") {
            Ok(path) => Self::from_file(Path::new(&path))?,
            Err(_) => Self::default(),
        };
        for (key, value) in config.owner_locale_exports(|key| crate::hub_env::default_var(key).ok())
        {
            // Startup, before the locale is first read; the key is unset everywhere, so no
            // other reader can observe a change.
            std::env::set_var(key, value);
        }
        config.apply_env_overrides(|key| crate::hub_env::default_var(key).ok());
        Ok(config)
    }

    /// Loads config for bot `id` from its resolved `bot_home` (`~/.ferryx/hub` for `default`,
    /// `~/.ferryx/hubs/<id>` otherwise). Only `default` reads the daemon process environment and
    /// `FERRYX_HUB_CONFIG` / `FERRYX_HUB_ENV_FILE`; every other bot reads only `bot_home/config.json`
    /// and `bot_home/env`, and defaults its database to `bot_home/hub.sqlite` (D5).
    pub fn load_for(bot_home: &Path, id: &crate::supervisor_home::SupervisorId) -> Result<Self> {
        if id.is_default() {
            return Self::load_default();
        }
        let config_path = bot_home.join("config.json");
        let mut config = if config_path.exists() {
            Self::from_file(&config_path)?
        } else {
            Self::default()
        };
        let env_entries = crate::hub_env::read_env_file_at(&bot_home.join("env"));
        config.apply_env_overrides(|key| env_entries.get(key).cloned());
        if config.database_path.is_none() {
            config.database_path = Some(bot_home.join("hub.sqlite"));
        }
        Ok(config)
    }

    fn apply_env_overrides(&mut self, lookup: impl Fn(&str) -> Option<String>) {
        let config = self;
        if let Some(path) = lookup("FERRYX_HUB_DB") {
            config.database_path = Some(PathBuf::from(path));
        }
        if let Some(path) = lookup("FERRYX_HUB_IMPORT_FROM") {
            config.import_from = Some(PathBuf::from(path));
        }
        if lookup("FERRYX_HUB_IMPORT").as_deref() == Some("1") {
            config.import_invoked = true;
        }
        if lookup("FERRYX_HUB_SUPERVISOR_PANE").as_deref() == Some("1") {
            config.supervisor_pane = true;
        }
        if let Some(addr) = lookup("FERRYX_HUB_TRACKER_ADDR") {
            config.tracker_addr = Some(addr);
        }
        if let Some(token) = lookup("FERRYX_HUB_TRACKER_TOKEN") {
            config.tracker_owner_token = Some(token);
        }
        if let Some(id) = lookup("FERRYX_HUB_SLACK_OWNER") {
            config.owner_slack_id = Some(id);
        }
        if config
            .owner_slack_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            config.owner_slack_id = slack_owner_from(lookup("SLACK_ALLOWED_USERS").as_deref());
        }
        if let Some(id) = lookup("FERRYX_HUB_DISCORD_OWNER") {
            config.owner_discord_id = Some(id);
        }
        if let Some(id) = lookup("FERRYX_HUB_TELEGRAM_OWNER") {
            config.owner_telegram_id = Some(id);
        }
        config.owner_telegram_id = config
            .owner_telegram_id
            .as_deref()
            .and_then(telegram_owner_from);
        if let Some(channel) = lookup("DISCORD_HOME_CHANNEL") {
            config.discord_home_channel = normalize_channel_home(&channel);
        }
        config.apply_slack_home_override(lookup("SLACK_HOME_CHANNEL").as_deref());
        config.home_platform = Some(
            home_platform_from(
                lookup("OMON_HOME_PLATFORM").as_deref(),
                config.home_platform.as_deref(),
            )
            .to_owned(),
        );
        // The hub has one owner, named on the platform that carries owner traffic: the id of the
        // other platform is not a substitute, and the hub never falls back to a person.
        if config.home_platform.as_deref() == Some("telegram") {
            if config.owner_telegram_id.is_none() {
                tracing::error!(
                    "no hub owner is configured: set FERRYX_HUB_TELEGRAM_OWNER (or ownerTelegramId in the hub config file) to the owner's numeric Telegram user id, since OMON_HOME_PLATFORM is telegram; owner messages, approvals and notices are disabled until then"
                );
            }
        } else if config.home_platform.as_deref() == Some("discord") {
            if config
                .owner_discord_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
            {
                tracing::error!(
                    "no hub owner is configured: set FERRYX_HUB_DISCORD_OWNER (or ownerDiscordId in the hub config file) to the owner's Discord user id, since OMON_HOME_PLATFORM is discord; owner DMs, approvals and notices are disabled until then"
                );
            }
        } else if config.owner_slack_id.is_none() {
            tracing::error!(
                "no hub owner is configured: set FERRYX_HUB_SLACK_OWNER (or SLACK_ALLOWED_USERS, or ownerSlackId in the hub config file) to the owner's Slack user id; owner DMs, approvals and button clicks are disabled until then"
            );
        }
    }

    /// `(env key, value)` for each of the file's owner locale settings that `lookup` (the
    /// environment, then the hub env file) leaves unset. Blank values count as unset.
    pub fn owner_locale_exports(
        &self,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Vec<(&'static str, String)> {
        [
            ("FERRYX_HUB_OWNER_LANGUAGE", self.owner_language.as_deref()),
            ("FERRYX_HUB_OWNER_TIMEZONE", self.owner_timezone.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, value)| {
            let value = value.map(str::trim).filter(|value| !value.is_empty())?;
            let set = lookup(key).is_some_and(|current| !current.trim().is_empty());
            (!set).then(|| (key, value.to_owned()))
        })
        .collect()
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|error| {
            HubError::config(format!(
                "cannot read hub config {}: {error}",
                path.display()
            ))
        })?;
        serde_json::from_str(&text)
            .map_err(|error| HubError::config(format!("hub config: {error}")))
    }

    /// `SLACK_HOME_CHANNEL` wins over the file. A blank value leaves the file alone.
    /// The first id is the channel, matching omo-gateway's list.
    pub fn apply_slack_home_override(&mut self, raw: Option<&str>) {
        if let Some(channel) = raw.and_then(normalize_slack_home) {
            self.slack_home_channel = Some(channel);
        }
    }
}

/// `OMON_HOME_PLATFORM`, resolved to a platform name. Owner traffic follows the configured
/// platform: `discord` stays Discord, `telegram` stays Telegram, and Slack is the fallback for
/// `slack`, an empty value and anything unrecognised, so a typo never silently moves the
/// owner's alerts.
pub fn home_platform(raw: Option<&str>) -> &'static str {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) if value.eq_ignore_ascii_case("discord") => "discord",
        Some(value) if value.eq_ignore_ascii_case("telegram") => "telegram",
        Some(value) if value.eq_ignore_ascii_case("slack") => "slack",
        Some(value) => {
            tracing::warn!(
                value,
                "OMON_HOME_PLATFORM is not a known platform; owner traffic stays on Slack"
            );
            "slack"
        }
        None => "slack",
    }
}

/// The home platform to keep: `OMON_HOME_PLATFORM` when it names one, else the config file's
/// `homePlatform`, else Slack. An unset variable must not discard the file's value, and a
/// value naming neither platform is not a decision to move the owner's traffic.
pub fn home_platform_from(env: Option<&str>, file: Option<&str>) -> &'static str {
    fn trimmed(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|value| !value.is_empty())
    }
    let written = [trimmed(env), trimmed(file)];
    for value in written.into_iter().flatten() {
        if ["discord", "telegram", "slack"]
            .iter()
            .any(|platform| value.eq_ignore_ascii_case(platform))
        {
            return home_platform(Some(value));
        }
    }
    // Neither setting names a platform: warn about whichever one was written, and stay on Slack.
    home_platform(written[0].or(written[1]))
}

/// A Telegram user id as the owner setting gives it: digits only (surrounding whitespace is
/// dropped). Anything else is not an id, so nobody is the owner rather than a wrong person.
pub fn telegram_owner_from(raw: &str) -> Option<String> {
    let id = raw.trim();
    (!id.is_empty() && id.len() <= 20 && id.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| id.to_owned())
}

/// First Slack channel id in a comma-separated list. A leading `#` is dropped.
pub fn normalize_slack_home(raw: &str) -> Option<String> {
    let channel = raw
        .split(',')
        .map(str::trim)
        .find(|part| !part.is_empty())?
        .trim_start_matches('#')
        .trim()
        .to_owned();
    (!channel.is_empty()).then_some(channel)
}

/// One channel id from `DISCORD_HOME_CHANNEL`. A leading `#` (a copied channel link) and
/// surrounding whitespace are dropped; an empty value means the owner DM.
pub fn normalize_channel_home(raw: &str) -> Option<String> {
    let channel = raw.trim().trim_start_matches('#').trim().to_owned();
    (!channel.is_empty()).then_some(channel)
}

/// [`configured_secret`], except that a chat token is handed out only as
/// [`crate::chat_gate`] confirms it for the bot it came from.
pub fn secret_from_env(name: &str) -> Option<String> {
    usable_secret_for(name, &crate::hub_env::active_bot())
}

/// [`secret_from_env`] for `bot`, whichever bot is active: the value and the confirmation are
/// always the same bot's.
pub fn usable_secret_for(name: &str, bot: &crate::supervisor_home::SupervisorId) -> Option<String> {
    let value = configured_secret_for(name, bot)?;
    let Some(platform) = crate::chat_gate::platform_of(name) else {
        return Some(value);
    };
    if !crate::chat_gate::needs_check(bot) {
        return Some(value);
    }
    let bot_home = crate::supervisor_home::supervisor_home_in(&secret_home_for(bot)?, bot);
    crate::chat_gate::gate().admit(platform, value, &bot_home, bot, true)
}

/// Token from `NAME_FILE`, then `NAME`, then `secrets/<file>` in the active bot's home for the
/// known gateway files. Only `default` reads daemon process env and `~/.ferryx/hub/env`; every
/// other bot reads only its own `env` and `secrets/` directory (D5).
pub fn configured_secret(name: &str) -> Option<String> {
    configured_secret_for(name, &crate::hub_env::active_bot())
}

/// [`configured_secret`] for `bot`, whichever bot is active. A chat token has one value under
/// all its names ([`crate::chat_gate::names_of`]), so every reader gets the same token.
pub fn configured_secret_for(
    name: &str,
    bot: &crate::supervisor_home::SupervisorId,
) -> Option<String> {
    match crate::chat_gate::names_of(name) {
        Some(names) => names.iter().find_map(|name| secret_named(name, bot)),
        None => secret_named(name, bot),
    }
}

fn secret_named(name: &str, bot: &crate::supervisor_home::SupervisorId) -> Option<String> {
    let home = secret_home_for(bot);
    if bot.is_default() {
        return secret_from_lookup(
            name,
            |key| crate::hub_env::default_var(key).ok(),
            |path| std::fs::read_to_string(path).ok(),
            home.as_deref(),
        );
    }
    // Under test isolation a non-default bot reads only an explicitly isolated home.
    let home = if cfg!(any(test, feature = "test-env-isolation")) {
        crate::hub_env::bot_files_home()
    } else {
        home
    };
    let bot_home = crate::supervisor_home::supervisor_home_in(&home?, bot);
    secret_from_env_for(name, &bot_home, bot)
}

/// Token for bot `id` from `bot_home` (`~/.ferryx/hub` for `default`, `~/.ferryx/hubs/<id>`
/// otherwise). Only `default` consults the daemon process environment; non-default bots read only
/// `bot_home/env` and `bot_home/secrets/<file>` (D5), plus what the task lends with
/// [`crate::hub_env::with_fallback`].
pub fn secret_from_env_for(
    name: &str,
    bot_home: &Path,
    id: &crate::supervisor_home::SupervisorId,
) -> Option<String> {
    if id.is_default() {
        return secret_from_bot_lookup(
            name,
            |key| crate::hub_env::var(key).ok(),
            |path| std::fs::read_to_string(path).ok(),
            bot_home,
        );
    }
    let env_entries = crate::hub_env::read_env_file_at(&bot_home.join("env"));
    secret_from_bot_lookup(
        name,
        |key| {
            let own = env_entries.get(key).cloned();
            own.or_else(|| crate::hub_env::fallback(key))
        },
        |path| std::fs::read_to_string(path).ok(),
        bot_home,
    )
}

fn secret_from_bot_lookup(
    name: &str,
    lookup: impl Fn(&str) -> Option<String>,
    read: impl Fn(&Path) -> Option<String>,
    bot_home: &Path,
) -> Option<String> {
    let file_key = format!("{name}_FILE");
    if let Some(path) = lookup(&file_key) {
        let text = read(Path::new(path.trim()))?;
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return None;
        }
        return Some(trimmed);
    }
    if let Some(value) = lookup(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return Some(value);
    }
    let file = omon_secret_name(name)?;
    let text = read(&bot_home.join("secrets").join(file))?;
    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() || !omon_prefix_ok(name, &trimmed) {
        return None;
    }
    Some(trimmed)
}

pub fn secret_from_lookup(
    name: &str,
    lookup: impl Fn(&str) -> Option<String>,
    read: impl Fn(&Path) -> Option<String>,
    home: Option<&Path>,
) -> Option<String> {
    let file_key = format!("{name}_FILE");
    if let Some(path) = lookup(&file_key) {
        let text = read(Path::new(path.trim()))?;
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return None;
        }
        return Some(trimmed);
    }
    if let Some(value) = lookup(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return Some(value);
    }
    let file = omon_secret_name(name)?;
    let home = home?;
    let text = read(&secrets_dir(home).join(file))?;
    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() || !omon_prefix_ok(name, &trimmed) {
        return None;
    }
    Some(trimmed)
}

/// The owner from `SLACK_ALLOWED_USERS`: its first entry. `None` when the list is empty; there
/// is no built-in owner.
pub fn slack_owner_from(allowed_users: Option<&str>) -> Option<String> {
    slack_allowed_from(allowed_users).into_iter().next()
}

/// omo-gateway's `SLACK_ALLOWED_USERS` list (comma or whitespace separated).
pub fn slack_allowed_from(allowed_users: Option<&str>) -> Vec<String> {
    allowed_users
        .unwrap_or("")
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Who may press buttons and talk to the bot: `SLACK_ALLOWED_USERS` plus the configured owner.
/// With neither set nobody may.
pub fn slack_allowed_users(owner: &str) -> Vec<String> {
    allowed_users_with(
        crate::hub_env::var("SLACK_ALLOWED_USERS").ok().as_deref(),
        owner,
    )
}

fn allowed_users_with(allowed_users: Option<&str>, owner: &str) -> Vec<String> {
    let mut users = slack_allowed_from(allowed_users);
    let owner = owner.trim();
    if !owner.is_empty() && !users.iter().any(|id| id == owner) {
        users.push(owner.to_owned());
    }
    users
}

/// [`secret_home_for`] the active bot.
pub fn secret_home() -> Option<PathBuf> {
    secret_home_for(&crate::hub_env::active_bot())
}

/// The home `bot`'s secret and claims files live under: the platform home
/// ([`crate::hub_env::home_dir`], `USERPROFILE` on Windows). `default` first reads `HOME` from
/// the daemon environment, then the hub env file.
pub fn secret_home_for(bot: &crate::supervisor_home::SupervisorId) -> Option<PathBuf> {
    bot.is_default()
        .then(|| crate::hub_env::default_var("HOME").ok())
        .flatten()
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(crate::hub_env::home_dir)
}

/// `secrets/<file>` in bot `id`'s home under `home`. `None` for a name without a secret file.
pub fn secret_file_path_for(
    name: &str,
    home: &Path,
    id: &crate::supervisor_home::SupervisorId,
) -> Option<PathBuf> {
    let file = omon_secret_name(name)?;
    Some(secrets_dir_for(home, id).join(file))
}

/// `secrets/<file>` in the default bot's home under `home`: the file [`secret_from_env`] reads for the secret
/// `name`. `None` for a name without a secret file.
pub fn secret_file_path(name: &str, home: &Path) -> Option<PathBuf> {
    secret_file_path_for(name, home, &crate::supervisor_home::SupervisorId::default())
}

pub fn secrets_dir_for(home: &Path, id: &crate::supervisor_home::SupervisorId) -> PathBuf {
    crate::supervisor_home::supervisor_home_in(home, id).join("secrets")
}

fn secrets_dir(home: &Path) -> PathBuf {
    secrets_dir_for(home, &crate::supervisor_home::SupervisorId::default())
}

/// Stores `value` as the hub secret `name` in bot `id`'s secret directory under `home`.
pub fn store_secret_for(
    name: &str,
    value: &str,
    home: &Path,
    id: &crate::supervisor_home::SupervisorId,
) -> Result<PathBuf> {
    let path = secret_file_path_for(name, home, id)
        .ok_or_else(|| HubError::message(format!("{name} has no hub secret file")))?;
    let value = value.trim();
    if value.is_empty() {
        return Err(HubError::message(format!(
            "{name}: an empty secret is not stored"
        )));
    }
    let dir = path.parent().expect("a secret file has a directory");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|error| HubError::message(format!("{}: {error}", dir.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| HubError::message(format!("{}: {error}", dir.display())))?;
    }
    let staged = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&staged)
            .map_err(|error| HubError::message(format!("{}: {error}", staged.display())))?;
        file.write_all(format!("{value}\n").as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| HubError::message(format!("{}: {error}", staged.display())))?;
    }
    std::fs::rename(&staged, &path).map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        HubError::message(format!("{}: {error}", path.display()))
    })?;
    Ok(path)
}

/// Stores `value` as the hub secret `name` in its secret file ([`secret_file_path`]): the
/// directory is created with mode 0700, the file is written with mode 0600 through a temporary
/// file and a rename. The value is never logged or returned. Returns the file's path.
pub fn store_secret_at(name: &str, value: &str, home: &Path) -> Result<PathBuf> {
    store_secret_for(
        name,
        value,
        home,
        &crate::supervisor_home::SupervisorId::default(),
    )
}

/// Removes bot `id`'s hub secret file of `name`. `Ok(false)` when there was none.
pub fn remove_secret_for(
    name: &str,
    home: &Path,
    id: &crate::supervisor_home::SupervisorId,
) -> Result<bool> {
    let path = secret_file_path_for(name, home, id)
        .ok_or_else(|| HubError::message(format!("{name} has no hub secret file")))?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(HubError::message(format!("{}: {error}", path.display()))),
    }
}

/// Removes the hub secret file of `name`. `Ok(false)` when there was none.
pub fn remove_secret_at(name: &str, home: &Path) -> Result<bool> {
    remove_secret_for(name, home, &crate::supervisor_home::SupervisorId::default())
}

fn omon_secret_name(name: &str) -> Option<&'static str> {
    match name {
        "SLACK_BOT_TOKEN" => Some("slack-bot-token"),
        "SLACK_APP_TOKEN" => Some("slack-app-token"),
        "DISCORD_TOKEN" | "DISCORD_BOT_TOKEN" => Some("discord-bot-token"),
        "FERRYX_HUB_TELEGRAM_TOKEN" => Some("telegram-bot-token"),
        "OPENAI_API_KEY" | "OMON_STT_API_KEY" | "OMON_TTS_API_KEY" => Some("openai-api-key"),
        _ => None,
    }
}

fn omon_prefix_ok(name: &str, value: &str) -> bool {
    match name {
        "SLACK_BOT_TOKEN" => value.starts_with("xoxb-"),
        "SLACK_APP_TOKEN" => value.starts_with("xapp-"),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_secret_wins_over_the_environment_variable() {
        let dir = tempfile_dir();
        let path = dir.join("token");
        std::fs::write(&path, "from-file\n").unwrap();
        // SAFETY: the test process is single-threaded for this env pair.
        unsafe {
            std::env::set_var("FERRYX_TEST_TOKEN_FILE", &path);
            std::env::set_var("FERRYX_TEST_TOKEN", "from-env");
        }
        assert_eq!(
            secret_from_env("FERRYX_TEST_TOKEN").as_deref(),
            Some("from-file")
        );
        unsafe {
            std::env::remove_var("FERRYX_TEST_TOKEN_FILE");
            std::env::remove_var("FERRYX_TEST_TOKEN");
        }
    }

    #[test]
    fn there_is_no_built_in_slack_owner() {
        assert_eq!(slack_owner_from(None), None);
        assert_eq!(slack_owner_from(Some("  ")), None);
        assert_eq!(slack_owner_from(Some("UA, UB")).as_deref(), Some("UA"));
        assert_eq!(slack_allowed_from(Some("UA,UB UC")), ["UA", "UB", "UC"]);
        // Nobody is allowed when neither the list nor the owner is set.
        assert!(allowed_users_with(None, " ").is_empty());
        assert_eq!(allowed_users_with(None, "UOWNER"), ["UOWNER"]);
        assert_eq!(allowed_users_with(Some("UA"), "UOWNER"), ["UA", "UOWNER"]);
        assert_eq!(allowed_users_with(Some("UA"), "UA"), ["UA"]);
    }

    #[test]
    fn file_owner_locale_is_exported_only_where_the_environment_is_silent() {
        let config: HubConfig =
            serde_json::from_str(r#"{"ownerLanguage":"en-US","ownerTimezone":" Europe/Paris "}"#)
                .unwrap();
        assert_eq!(config.owner_language.as_deref(), Some("en-US"));
        assert_eq!(
            config.owner_locale_exports(|_| None),
            [
                ("FERRYX_HUB_OWNER_LANGUAGE", "en-US".to_owned()),
                ("FERRYX_HUB_OWNER_TIMEZONE", "Europe/Paris".to_owned()),
            ]
        );
        // The environment (or hub env file) wins; a blank value there counts as unset.
        let env = |key: &str| match key {
            "FERRYX_HUB_OWNER_LANGUAGE" => Some("ko".to_owned()),
            _ => Some("  ".to_owned()),
        };
        assert_eq!(
            config.owner_locale_exports(env),
            [("FERRYX_HUB_OWNER_TIMEZONE", "Europe/Paris".to_owned())]
        );
        assert!(HubConfig::default()
            .owner_locale_exports(|_| None)
            .is_empty());
    }

    #[test]
    fn slack_home_channel_takes_the_first_id_and_a_blank_override_keeps_the_file() {
        assert_eq!(
            normalize_slack_home(" #C0C9XG5FP8W , COTHER ").as_deref(),
            Some("C0C9XG5FP8W")
        );
        assert_eq!(normalize_slack_home(" , ").as_deref(), None);
        let parsed: HubConfig =
            serde_json::from_str(r#"{"slackHomeChannel":" from-file "}"#).unwrap();
        assert_eq!(parsed.slack_home_channel.as_deref(), Some(" from-file "));
        let mut config = parsed;
        config.apply_slack_home_override(Some("  "));
        assert_eq!(config.slack_home_channel.as_deref(), Some(" from-file "));
        config.apply_slack_home_override(Some("CHOME,COTHER"));
        assert_eq!(config.slack_home_channel.as_deref(), Some("CHOME"));
    }

    #[test]
    fn a_hub_secret_file_is_used_when_the_environment_is_empty() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-secret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".ferryx/hub/secrets")).unwrap();
        std::fs::write(
            dir.join(".ferryx/hub/secrets/slack-bot-token"),
            "xoxb-from-file\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".ferryx/hub/secrets/slack-app-token"),
            "not-an-app-token\n",
        )
        .unwrap();
        let bot = secret_from_lookup(
            "SLACK_BOT_TOKEN",
            |_| None,
            |path| std::fs::read_to_string(path).ok(),
            Some(&dir),
        );
        assert_eq!(bot.as_deref(), Some("xoxb-from-file"));
        let app = secret_from_lookup(
            "SLACK_APP_TOKEN",
            |_| None,
            |path| std::fs::read_to_string(path).ok(),
            Some(&dir),
        );
        assert!(app.is_none());
        let env = secret_from_lookup(
            "SLACK_BOT_TOKEN",
            |key| (key == "SLACK_BOT_TOKEN").then(|| "xoxb-from-env".into()),
            |_| None,
            Some(&dir),
        );
        assert_eq!(env.as_deref(), Some("xoxb-from-env"));
    }

    fn tempfile_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!("ferryx-hub-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn home_platform_follows_the_configured_platform() {
        assert_eq!(home_platform(Some("discord")), "discord");
        assert_eq!(home_platform(Some("Discord")), "discord");
        assert_eq!(home_platform(Some(" discord ")), "discord");
        for raw in [None, Some(""), Some("slack"), Some("Slack")] {
            assert_eq!(home_platform(raw), "slack");
        }
        assert_eq!(home_platform(Some("telegram")), "telegram");
        assert_eq!(home_platform(Some(" Telegram ")), "telegram");
        // A platform the hub cannot post to keeps the owner's alerts where they work.
        assert_eq!(home_platform(Some("whatsapp")), "slack");
    }

    #[test]
    fn discord_home_channel_drops_the_hash_prefix() {
        assert_eq!(
            normalize_channel_home("#123456789012345678").as_deref(),
            Some("123456789012345678")
        );
        assert_eq!(normalize_channel_home("  "), None);
    }

    /// The file's `homePlatform` is a decision of its own: an unset environment variable must
    /// not silently move a Discord hub's owner traffic back to Slack.
    #[test]
    fn the_file_platform_survives_an_unset_environment() {
        assert_eq!(home_platform_from(None, Some("discord")), "discord");
        assert_eq!(home_platform_from(Some("  "), Some("Discord")), "discord");
        assert_eq!(home_platform_from(Some("slack"), Some("discord")), "slack");
        assert_eq!(home_platform_from(None, None), "slack");
        assert_eq!(
            home_platform_from(Some("telegram"), Some("discord")),
            "telegram"
        );
        assert_eq!(home_platform_from(None, Some("telegram")), "telegram");
        assert_eq!(
            home_platform_from(Some("whatsapp"), Some("telegram")),
            "telegram"
        );
        assert_eq!(home_platform_from(Some("whatsapp"), None), "slack");
    }

    #[test]
    fn the_telegram_owner_is_a_numeric_user_id_from_the_file_or_the_environment() {
        assert_eq!(
            telegram_owner_from(" 123456789 ").as_deref(),
            Some("123456789")
        );
        for raw in [
            "",
            "  ",
            "@owner",
            "-100123",
            "12a",
            "123456789012345678901",
        ] {
            assert_eq!(telegram_owner_from(raw), None, "{raw:?} is not a user id");
        }
        let parsed: HubConfig =
            serde_json::from_str(r#"{"ownerTelegramId":"42","homePlatform":"telegram"}"#).unwrap();
        assert_eq!(parsed.owner_telegram_id.as_deref(), Some("42"));
        assert_eq!(
            home_platform_from(None, parsed.home_platform.as_deref()),
            "telegram"
        );
    }

    #[test]
    fn a_stored_telegram_token_is_read_back_from_a_private_file() {
        let dir =
            std::env::temp_dir().join(format!("ferryx-hub-telegram-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(store_secret_at("FERRYX_HUB_TELEGRAM_TOKEN", "  ", &dir).is_err());
        assert!(store_secret_at("NOT_A_SECRET", "x", &dir).is_err());
        let path = store_secret_at("FERRYX_HUB_TELEGRAM_TOKEN", " 123:stored \n", &dir).unwrap();
        assert_eq!(path, dir.join(".ferryx/hub/secrets/telegram-bot-token"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        assert_eq!(
            secret_from_lookup("FERRYX_HUB_TELEGRAM_TOKEN", |_| None, read, Some(&dir)).as_deref(),
            Some("123:stored")
        );
        assert!(remove_secret_at("FERRYX_HUB_TELEGRAM_TOKEN", &dir).unwrap());
        assert!(!remove_secret_at("FERRYX_HUB_TELEGRAM_TOKEN", &dir).unwrap());
        assert_eq!(
            secret_from_lookup("FERRYX_HUB_TELEGRAM_TOKEN", |_| None, read, Some(&dir)),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_telegram_token_reads_its_hub_secret_file_and_the_environment() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-telegram-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".ferryx/hub/secrets")).unwrap();
        std::fs::write(
            dir.join(".ferryx/hub/secrets/telegram-bot-token"),
            "123:from-file\n",
        )
        .unwrap();
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        assert_eq!(
            secret_from_lookup("FERRYX_HUB_TELEGRAM_TOKEN", |_| None, read, Some(&dir)).as_deref(),
            Some("123:from-file")
        );
        let env =
            |key: &str| (key == "FERRYX_HUB_TELEGRAM_TOKEN").then(|| " 123:from-env ".to_owned());
        assert_eq!(
            secret_from_lookup("FERRYX_HUB_TELEGRAM_TOKEN", env, read, Some(&dir)).as_deref(),
            Some("123:from-env")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
