//! Supervisor bot ids, the single place a bot's hub directory is resolved, and the machine's
//! `<home>/.ferryx/supervisors.json`, which records the supervisor bots this machine hosts and the
//! singular bot group its coding-agent memory syncs with.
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineSupervisors {
    /// The supervisor bots this machine hosts (deduplicated, preserving order). Empty means the
    /// machine hosts none (`unhost`).
    pub hosted_bots: Vec<SupervisorId>,
    /// The singular bot group this machine's coding-agent memory syncs with. When empty
    /// (`hosted_bots.is_empty()`), may name any bot; when hosting one or more bots, must either
    /// be `None` or one of `hosted_bots`.
    pub memory_sync_group: Option<SupervisorId>,
}

fn dedup_preserve_order(bots: Vec<SupervisorId>) -> Vec<SupervisorId> {
    let mut out = Vec::with_capacity(bots.len());
    for bot in bots {
        if !out.contains(&bot) {
            out.push(bot);
        }
    }
    out
}

/// A missing file: the machine hosts `default` and names no explicit memory sync group.
impl Default for MachineSupervisors {
    fn default() -> Self {
        Self {
            hosted_bots: vec![SupervisorId::default()],
            memory_sync_group: None,
        }
    }
}

impl MachineSupervisors {
    /// Settings hosting at most one bot.
    pub fn single(
        hosted_bot: Option<SupervisorId>,
        memory_sync_group: Option<SupervisorId>,
    ) -> Self {
        Self {
            hosted_bots: hosted_bot.into_iter().collect(),
            memory_sync_group,
        }
    }

    /// Settings hosting zero or more bots (deduplicated preserving order).
    pub fn multi(hosted_bots: Vec<SupervisorId>, memory_sync_group: Option<SupervisorId>) -> Self {
        Self {
            hosted_bots: dedup_preserve_order(hosted_bots),
            memory_sync_group,
        }
    }

    /// The primary hosted bot for legacy single-bot callers and downgrade-safe `hostedBot`
    /// serialization: prefers `memory_sync_group` when it is hosted here so older single-bot
    /// binaries never hit `SUPERVISORS_GROUP_MISMATCH`, else the first hosted bot.
    pub fn primary_hosted_bot(&self) -> Option<&SupervisorId> {
        self.memory_sync_group
            .as_ref()
            .filter(|g| self.hosted_bots.contains(g))
            .or_else(|| self.hosted_bots.first())
    }

    /// Owned convenience wrapper over [`Self::primary_hosted_bot`].
    pub fn hosted_bot(&self) -> Option<SupervisorId> {
        self.primary_hosted_bot().cloned()
    }

    /// True when this machine hosts `id`.
    pub fn hosts(&self, id: &SupervisorId) -> bool {
        self.hosted_bots.contains(id)
    }

    /// True when this machine hosts no supervisor bots.
    pub fn is_unhosted(&self) -> bool {
        self.hosted_bots.is_empty()
    }

    /// The singular group this machine's coding-agent memory syncs with: the explicit
    /// `memory_sync_group`, else the first hosted bot, else none.
    pub fn effective_memory_sync_group(&self) -> Option<&SupervisorId> {
        self.memory_sync_group
            .as_ref()
            .or_else(|| self.hosted_bots.first())
    }

    fn check(&self, path: &Path) -> Result<(), SupervisorsFileError> {
        if let Some(group) = &self.memory_sync_group {
            if !self.hosted_bots.is_empty() && !self.hosted_bots.contains(group) {
                return Err(SupervisorsFileError::GroupMismatch {
                    path: path.to_path_buf(),
                    hosted: self.hosted_bots[0].clone(),
                    group: group.clone(),
                });
            }
        }
        Ok(())
    }
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMachineSupervisors {
    #[serde(default, deserialize_with = "deserialize_present")]
    hosted_bot: Option<Option<SupervisorId>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    hosted_bots: Option<Vec<SupervisorId>>,
    #[serde(default)]
    memory_sync_group: Option<SupervisorId>,
}

impl<'de> Deserialize<'de> for MachineSupervisors {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawMachineSupervisors::deserialize(deserializer)?;
        let hosted_bots = match (raw.hosted_bots, raw.hosted_bot) {
            (Some(list), _) => dedup_preserve_order(list),
            (None, Some(Some(bot))) => vec![bot],
            (None, Some(None)) => Vec::new(),
            (None, None) => vec![SupervisorId::default()],
        };
        Ok(Self {
            hosted_bots,
            memory_sync_group: raw.memory_sync_group,
        })
    }
}

impl Serialize for MachineSupervisors {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("MachineSupervisors", 3)?;
        state.serialize_field("hostedBot", &self.primary_hosted_bot())?;
        state.serialize_field("hostedBots", &self.hosted_bots)?;
        state.serialize_field("memorySyncGroup", &self.memory_sync_group)?;
        state.end()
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

        let hosting = MachineSupervisors::single(Some(id("work")), None);
        save_supervisors_in(&home.0, &hosting).unwrap();
        assert_eq!(load_supervisors_in(&home.0).unwrap(), hosting);
        assert_eq!(hosting.effective_memory_sync_group(), Some(&id("work")));

        let unhosted = MachineSupervisors::single(None, Some(id("home")));
        save_supervisors_in(&home.0, &unhosted).unwrap();
        let text = std::fs::read_to_string(supervisors_file_in(&home.0)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(
            json["hostedBot"].is_null(),
            "unhost is written as null: {text}"
        );
        assert_eq!(json["hostedBots"], serde_json::json!([]));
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
    fn supervisor_home_supervisors_file_deserializes_all_four_shapes() {
        // 1. Neither `hostedBot` nor `hostedBots` present -> `[default]`.
        let absent: MachineSupervisors = serde_json::from_str("{}").unwrap();
        assert_eq!(absent, MachineSupervisors::default());
        assert_eq!(absent.hosted_bots, vec![SupervisorId::default()]);
        assert_eq!(absent.hosted_bot(), Some(SupervisorId::default()));
        assert!(!absent.is_unhosted());
        assert!(absent.hosts(&SupervisorId::default()));

        // 2. `"hostedBot": null` (and no `hostedBots`) -> `[]`.
        let null: MachineSupervisors = serde_json::from_str(r#"{"hostedBot":null}"#).unwrap();
        assert_eq!(null.hosted_bots, Vec::<SupervisorId>::new());
        assert_eq!(null.hosted_bot(), None);
        assert!(null.is_unhosted());
        assert_eq!(null.effective_memory_sync_group(), None);

        // 3. `"hostedBot": "id"` (and no `hostedBots`) -> `["id"]`.
        let single: MachineSupervisors = serde_json::from_str(r#"{"hostedBot":"work"}"#).unwrap();
        assert_eq!(single.hosted_bots, vec![id("work")]);
        assert_eq!(single.hosted_bot(), Some(id("work")));
        assert!(single.hosts(&id("work")));
        assert!(!single.hosts(&SupervisorId::default()));

        // 4. `"hostedBots": [...]` -> deduped validated list (prioritized when both keys exist).
        let multi: MachineSupervisors = serde_json::from_str(
            r#"{"hostedBots":["work","bot2","work"],"memorySyncGroup":"bot2"}"#,
        )
        .unwrap();
        assert_eq!(multi.hosted_bots, vec![id("work"), id("bot2")]);
        assert_eq!(multi.primary_hosted_bot(), Some(&id("bot2")));
        assert_eq!(multi.effective_memory_sync_group(), Some(&id("bot2")));

        let both_present: MachineSupervisors = serde_json::from_str(
            r#"{"hostedBot":"bot2","hostedBots":["work","bot2"],"memorySyncGroup":"bot2"}"#,
        )
        .unwrap();
        assert_eq!(both_present.hosted_bots, vec![id("work"), id("bot2")]);
        assert_eq!(both_present.primary_hosted_bot(), Some(&id("bot2")));

        let empty_list: MachineSupervisors =
            serde_json::from_str(r#"{"hostedBot":null,"hostedBots":[]}"#).unwrap();
        assert!(empty_list.is_unhosted());
    }

    #[test]
    fn supervisor_home_supervisors_file_downgrade_safe_serialization_all_six_combinations() {
        let home = TempHome::new();
        let cases: Vec<(
            Vec<SupervisorId>,
            Option<SupervisorId>,
            serde_json::Value,
            Option<SupervisorId>,
        )> = vec![
            // 1. Unhosted, no sync group -> hostedBot: null (never hijacks default on downgrade)
            (vec![], None, serde_json::Value::Null, None),
            // 2. Unhosted + explicit sync group -> hostedBot: null
            (
                vec![],
                Some(id("home")),
                serde_json::Value::Null,
                Some(id("home")),
            ),
            // 3. Single hosted, no sync group -> hostedBot: "work"
            (
                vec![id("work")],
                None,
                serde_json::json!("work"),
                Some(id("work")),
            ),
            // 4. Single hosted + matching sync group -> hostedBot: "work"
            (
                vec![id("work")],
                Some(id("work")),
                serde_json::json!("work"),
                Some(id("work")),
            ),
            // 5. Multi hosted, no sync group -> hostedBot: first ("work")
            (
                vec![id("work"), id("bot2")],
                None,
                serde_json::json!("work"),
                Some(id("work")),
            ),
            // 6. Multi hosted + sync group on second bot -> hostedBot: "bot2" (matches sync group!)
            (
                vec![id("work"), id("bot2")],
                Some(id("bot2")),
                serde_json::json!("bot2"),
                Some(id("bot2")),
            ),
        ];

        for (bots, sync_group, expected_legacy_hosted, expected_effective_sync) in cases {
            let settings = MachineSupervisors::multi(bots.clone(), sync_group.clone());
            assert_eq!(
                settings.effective_memory_sync_group(),
                expected_effective_sync.as_ref()
            );
            save_supervisors_in(&home.0, &settings).unwrap();
            let text = std::fs::read_to_string(supervisors_file_in(&home.0)).unwrap();
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                json["hostedBot"], expected_legacy_hosted,
                "legacy hostedBot mismatch for {settings:?}: {text}"
            );
            assert_eq!(
                json["hostedBots"],
                serde_json::to_value(&bots).unwrap(),
                "hostedBots mismatch for {settings:?}: {text}"
            );
            assert_eq!(
                json["memorySyncGroup"],
                serde_json::to_value(&sync_group).unwrap(),
                "memorySyncGroup mismatch for {settings:?}: {text}"
            );
            // Verify an older single-bot binary's consistency check passes: whenever both
            // `hostedBot` and `memorySyncGroup` are non-null, they must be equal!
            if let (Some(h), Some(g)) = (
                json["hostedBot"].as_str(),
                json["memorySyncGroup"].as_str(),
            ) {
                assert_eq!(
                    h, g,
                    "downgrade to single-bot binary would fail GroupMismatch: {text}"
                );
            }
            // Lossless round-trip preserves exact hosted_bots ordering and memory_sync_group.
            assert_eq!(load_supervisors_in(&home.0).unwrap(), settings);
        }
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
            r#"{"hostedBots":["work","../x"]}"#,
            r#"{"hostedBots":null}"#,
            r#"{"hostedBot":"../x","hostedBots":["work"]}"#,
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
        std::fs::write(
            &path,
            r#"{"hostedBots":["work","bot2"],"memorySyncGroup":"home"}"#,
        )
        .unwrap();
        assert_eq!(
            load_supervisors_in(&home.0).unwrap_err().code(),
            "SUPERVISORS_GROUP_MISMATCH"
        );
        let mismatch = MachineSupervisors::single(Some(id("work")), Some(id("home")));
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
