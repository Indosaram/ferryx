//! Supervisor bot ids and hub home path helpers.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The bot every account has, and the one an older client or a machine with no
/// `supervisors.json` addresses.
pub const DEFAULT_SUPERVISOR_ID: &str = "default";
/// The longest id the grammar `^[a-z][a-z0-9-]{0,31}$` admits.
pub const MAX_SUPERVISOR_ID_LEN: usize = 32;
/// The machine's bot settings file name inside `<home>/.ferryx`.
pub const SUPERVISORS_FILE: &str = "supervisors.json";
/// The directory of a bot's hub workspace inside its home.
pub const WORKSPACE_DIR: &str = "workspace";

const STATE_DIR: &str = ".ferryx";
const DEFAULT_HUB_DIR: &str = "hub";
const BOT_HUBS_DIR: &str = "hubs";

/// A validated supervisor bot id: `^[a-z][a-z0-9-]{0,31}$`. Ids are path segments, so a value
/// that could leave `hubs/` (`..`, `/`, upper case, empty) never becomes one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SupervisorId(String);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid supervisor id {0:?}: expected ^[a-z][a-z0-9-]{{0,31}}$")]
pub struct InvalidSupervisorId(pub String);

impl InvalidSupervisorId {
    pub const CODE: &'static str = "SUPERVISOR_ID_INVALID";
}

impl SupervisorId {
    pub fn parse(raw: &str) -> Result<Self, InvalidSupervisorId> {
        let mut chars = raw.chars();
        let valid = raw.len() <= MAX_SUPERVISOR_ID_LEN
            && chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(InvalidSupervisorId(raw.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_default(&self) -> bool {
        self.0 == DEFAULT_SUPERVISOR_ID
    }
}

impl Default for SupervisorId {
    fn default() -> Self {
        Self(DEFAULT_SUPERVISOR_ID.to_owned())
    }
}

impl fmt::Display for SupervisorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SupervisorId {
    type Err = InvalidSupervisorId;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for SupervisorId {
    type Error = InvalidSupervisorId;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl From<SupervisorId> for String {
    fn from(id: SupervisorId) -> Self {
        id.0
    }
}

/// The hub directory of bot `id` under `home`: `<home>/.ferryx/hub` for `default`, else
/// `<home>/.ferryx/hubs/<id>`. An empty `home` gives the relative path.
pub fn supervisor_home_in(home: &Path, id: &SupervisorId) -> PathBuf {
    let state = home.join(STATE_DIR);
    if id.is_default() {
        state.join(DEFAULT_HUB_DIR)
    } else {
        state.join(BOT_HUBS_DIR).join(id.as_str())
    }
}

/// The byte range of a bot's hub workspace segment in `path`, from the `/` before `.ferryx` to
/// the end of `workspace`: `/.ferryx/hub/workspace` or `/.ferryx/hubs/<id>/workspace` for a
/// valid id. Used to recognise workspace paths in free text, where no home is known.
pub fn hub_workspace_span(path: &str) -> Option<(usize, usize)> {
    let marker = format!("/{STATE_DIR}/");
    let mut from = 0;
    while let Some(found) = path[from..].find(&marker) {
        let start = from + found;
        let rest = &path[start + marker.len()..];
        let bot_dir_len = if rest.starts_with(&format!("{DEFAULT_HUB_DIR}/{WORKSPACE_DIR}")) {
            Some(DEFAULT_HUB_DIR.len())
        } else {
            rest.strip_prefix(&format!("{BOT_HUBS_DIR}/"))
                .and_then(|bot| {
                    let (id, tail) = bot.split_once('/')?;
                    (SupervisorId::parse(id).is_ok() && tail.starts_with(WORKSPACE_DIR))
                        .then_some(BOT_HUBS_DIR.len() + 1 + id.len())
                })
        };
        if let Some(bot_dir_len) = bot_dir_len {
            let end = start + marker.len() + bot_dir_len + 1 + WORKSPACE_DIR.len();
            return Some((start, end));
        }
        from = start + 1;
    }
    None
}
