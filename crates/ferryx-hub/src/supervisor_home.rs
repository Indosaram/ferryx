//! Supervisor bot ids, the single place a bot's hub directory is resolved, and the machine's
//! `<home>/.ferryx/supervisors.json`, which records the one bot this machine hosts and the bot
//! group its coding-agent memory syncs with.
//!
//! Bot `default` keeps the hub directory every earlier build used (`<home>/.ferryx/hub`); any
//! other bot lives in `<home>/.ferryx/hubs/<id>`. Nothing here moves an existing directory, and
//! no other module spells a hub path out: they all go through [`supervisor_home_in`].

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

/// [`supervisor_home_in`] under the hub's home: `HOME` (the daemon environment, then the hub env
/// file), else `USERPROFILE`. `None` when neither is set.
pub fn supervisor_home(id: &SupervisorId) -> Option<PathBuf> {
    let home = crate::hub_env::var_os("HOME").or_else(|| crate::hub_env::var_os("USERPROFILE"))?;
    Some(supervisor_home_in(Path::new(&home), id))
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

/// What this machine hosts, from `<home>/.ferryx/supervisors.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineSupervisors {
    /// The one bot this machine hosts. A file without the field hosts `default` (today's
    /// behaviour); `null` is written by `unhost` and hosts none.
    #[serde(default = "hosted_default")]
    pub hosted_bot: Option<SupervisorId>,
    /// The bot group this machine's coding-agent memory syncs with when it hosts no bot. A
    /// hosting machine always syncs with its hosted bot and may only repeat it here.
    #[serde(default)]
    pub memory_sync_group: Option<SupervisorId>,
}

fn hosted_default() -> Option<SupervisorId> {
    Some(SupervisorId::default())
}

/// A missing file: the machine hosts `default` and names no other group.
impl Default for MachineSupervisors {
    fn default() -> Self {
        Self {
            hosted_bot: hosted_default(),
            memory_sync_group: None,
        }
    }
}

impl MachineSupervisors {
    /// The group this machine's memory syncs with: the hosted bot, else the named group, else
    /// none.
    pub fn effective_memory_sync_group(&self) -> Option<&SupervisorId> {
        self.hosted_bot.as_ref().or(self.memory_sync_group.as_ref())
    }

    fn check(&self, path: &Path) -> Result<(), SupervisorsFileError> {
        match (&self.hosted_bot, &self.memory_sync_group) {
            (Some(hosted), Some(group)) if hosted != group => {
                Err(SupervisorsFileError::GroupMismatch {
                    path: path.to_path_buf(),
                    hosted: hosted.clone(),
                    group: group.clone(),
                })
            }
            _ => Ok(()),
        }
    }
}

/// A `supervisors.json` that cannot be used. A corrupt file is an error, never read as the
/// default: hosting `default` by mistake would compete for another machine's lease.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorsFileError {
    #[error("cannot read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{} is not a valid supervisors file: {source}", path.display())]
    Corrupt {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{}: memorySyncGroup {group} differs from hostedBot {hosted}", path.display())]
    GroupMismatch {
        path: PathBuf,
        hosted: SupervisorId,
        group: SupervisorId,
    },
    #[error("cannot write {}: {source}", path.display())]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl SupervisorsFileError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Read { .. } => "SUPERVISORS_FILE_UNREADABLE",
            Self::Corrupt { .. } => "SUPERVISORS_FILE_CORRUPT",
            Self::GroupMismatch { .. } => "SUPERVISORS_GROUP_MISMATCH",
            Self::Write { .. } => "SUPERVISORS_FILE_UNWRITABLE",
        }
    }
}

/// `<home>/.ferryx/supervisors.json`, next to the hub directories.
pub fn supervisors_file_in(home: &Path) -> PathBuf {
    home.join(STATE_DIR).join(SUPERVISORS_FILE)
}

/// Reads the machine's bot settings. A missing file is [`MachineSupervisors::default`]; an
/// unreadable, malformed or inconsistent one is an error. Blocking file I/O.
pub fn load_supervisors_in(home: &Path) -> Result<MachineSupervisors, SupervisorsFileError> {
    let path = supervisors_file_in(home);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MachineSupervisors::default());
        }
        Err(source) => return Err(SupervisorsFileError::Read { path, source }),
    };
    let settings: MachineSupervisors =
        serde_json::from_str(&text).map_err(|source| SupervisorsFileError::Corrupt {
            path: path.clone(),
            source,
        })?;
    settings.check(&path)?;
    Ok(settings)
}

/// Writes the machine's bot settings through a temporary file and a rename, so a reader never
/// sees half a file. Both fields are always written (`hostedBot: null` after `unhost`).
/// Blocking file I/O.
pub fn save_supervisors_in(
    home: &Path,
    settings: &MachineSupervisors,
) -> Result<(), SupervisorsFileError> {
    let path = supervisors_file_in(home);
    settings.check(&path)?;
    let write = |source| SupervisorsFileError::Write {
        path: path.clone(),
        source,
    };
    let dir = path.parent().expect("the supervisors file has a directory");
    std::fs::create_dir_all(dir).map_err(write)?;
    let mut text = serde_json::to_string_pretty(settings).expect("bot settings serialize");
    text.push('\n');
    let staged = dir.join(format!(
        ".{SUPERVISORS_FILE}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    if let Err(error) = std::fs::write(&staged, text) {
        let _ = std::fs::remove_file(&staged);
        return Err(write(error));
    }
    std::fs::rename(&staged, &path).map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        write(error)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: &str) -> SupervisorId {
        SupervisorId::parse(raw).expect("a valid id")
    }

    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ferryx-supervisor-home-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn supervisor_id_grammar_admits_only_lowercase_slugs() {
        let longest = "a".repeat(32);
        let too_long = "a".repeat(33);
        for raw in ["default", "work", "a", "home-2", "b0t", longest.as_str()] {
            assert_eq!(SupervisorId::parse(raw).unwrap().as_str(), raw);
        }
        for raw in [
            "",
            "../x",
            "..",
            "a/b",
            "a\\b",
            "Default",
            "WORK",
            "1bot",
            "-bot",
            "bot_1",
            "bot.1",
            " work",
            "wörk",
            too_long.as_str(),
        ] {
            let error = SupervisorId::parse(raw).unwrap_err();
            assert_eq!(error.0, raw);
        }
        assert!(SupervisorId::default().is_default());
        assert!(!id("work").is_default());
    }

    #[test]
    fn supervisor_id_serde_rejects_an_invalid_id() {
        assert_eq!(
            serde_json::from_str::<SupervisorId>("\"work\"").unwrap(),
            id("work")
        );
        assert!(serde_json::from_str::<SupervisorId>("\"../x\"").is_err());
        assert_eq!(serde_json::to_string(&id("work")).unwrap(), "\"work\"");
    }

    #[test]
    fn supervisor_home_keeps_default_in_hub_and_puts_other_bots_under_hubs() {
        let home = Path::new("/home/owner");
        assert_eq!(
            supervisor_home_in(home, &SupervisorId::default()),
            home.join(".ferryx").join("hub")
        );
        assert_eq!(
            supervisor_home_in(home, &id("work")),
            home.join(".ferryx").join("hubs").join("work")
        );
        assert_eq!(
            supervisor_home_in(Path::new(""), &SupervisorId::default()),
            PathBuf::from(".ferryx").join("hub")
        );
    }

    #[test]
    fn supervisor_home_hub_workspace_span_finds_every_bot_workspace() {
        let default = "/Users/me/.ferryx/hub/workspace/agents/bot-1";
        let (start, end) = hub_workspace_span(default).unwrap();
        assert_eq!(&default[start..end], "/.ferryx/hub/workspace");
        let work = "~/.ferryx/hubs/work/workspace/agents/bot-1";
        let (start, end) = hub_workspace_span(work).unwrap();
        assert_eq!(&work[start..end], "/.ferryx/hubs/work/workspace");
        assert_eq!(
            hub_workspace_span("/Users/me/.ferryx/hubs/../workspace"),
            None
        );
        assert_eq!(
            hub_workspace_span("/Users/me/.ferryx/remote/workspace"),
            None
        );
        assert_eq!(hub_workspace_span("/Users/me/project"), None);
    }

    #[test]
    fn supervisor_home_supervisors_file_round_trips_and_keeps_unhost_null() {
        let home = TempHome::new();
        assert_eq!(
            load_supervisors_in(&home.0).unwrap(),
            MachineSupervisors::default(),
            "a missing file hosts default"
        );
        assert_eq!(
            MachineSupervisors::default().effective_memory_sync_group(),
            Some(&SupervisorId::default())
        );

        let hosting = MachineSupervisors {
            hosted_bot: Some(id("work")),
            memory_sync_group: None,
        };
        save_supervisors_in(&home.0, &hosting).unwrap();
        assert_eq!(load_supervisors_in(&home.0).unwrap(), hosting);
        assert_eq!(hosting.effective_memory_sync_group(), Some(&id("work")));

        let unhosted = MachineSupervisors {
            hosted_bot: None,
            memory_sync_group: Some(id("home")),
        };
        save_supervisors_in(&home.0, &unhosted).unwrap();
        let text = std::fs::read_to_string(supervisors_file_in(&home.0)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(
            json["hostedBot"].is_null(),
            "unhost is written as null: {text}"
        );
        assert_eq!(json["memorySyncGroup"], "home");
        assert_eq!(load_supervisors_in(&home.0).unwrap(), unhosted);
        assert_eq!(unhosted.effective_memory_sync_group(), Some(&id("home")));

        let leftovers: Vec<_> = std::fs::read_dir(home.0.join(".ferryx"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from(SUPERVISORS_FILE)]);
    }

    #[test]
    fn supervisor_home_supervisors_file_absent_field_hosts_default_and_null_hosts_none() {
        let absent: MachineSupervisors = serde_json::from_str("{}").unwrap();
        assert_eq!(absent, MachineSupervisors::default());
        let null: MachineSupervisors = serde_json::from_str(r#"{"hostedBot":null}"#).unwrap();
        assert_eq!(null.hosted_bot, None);
        assert_eq!(null.effective_memory_sync_group(), None);
    }

    #[test]
    fn supervisor_home_supervisors_file_errors_are_typed_never_a_silent_default() {
        let home = TempHome::new();
        let path = supervisors_file_in(&home.0);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        for corrupt in [
            "{not json",
            r#"{"hostedBot":"../x"}"#,
            r#"{"hostedBot":"Default"}"#,
        ] {
            std::fs::write(&path, corrupt).unwrap();
            let error = load_supervisors_in(&home.0).unwrap_err();
            assert_eq!(
                error.code(),
                "SUPERVISORS_FILE_CORRUPT",
                "{corrupt}: {error}"
            );
        }

        std::fs::write(&path, r#"{"hostedBot":"work","memorySyncGroup":"home"}"#).unwrap();
        assert_eq!(
            load_supervisors_in(&home.0).unwrap_err().code(),
            "SUPERVISORS_GROUP_MISMATCH"
        );
        let mismatch = MachineSupervisors {
            hosted_bot: Some(id("work")),
            memory_sync_group: Some(id("home")),
        };
        assert_eq!(
            save_supervisors_in(&home.0, &mismatch).unwrap_err().code(),
            "SUPERVISORS_GROUP_MISMATCH"
        );

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            load_supervisors_in(&home.0).unwrap_err().code(),
            "SUPERVISORS_FILE_UNREADABLE"
        );
    }
}
