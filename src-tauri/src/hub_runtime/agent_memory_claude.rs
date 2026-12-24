//! Claude Code's side of agent memory sync: the topic files of a project's auto memory folder
//! (`<config>/projects/<folder>/memory/*.md`) and the entries of its index, `MEMORY.md`.
//!
//! - A project is what its repository's `origin` says ([`super::agent_memory_project`]). All its
//!   sessions, subfolders and worktrees share the memory folder of the main checkout. Claude Code
//!   names that folder after the checkout's path; the rule is known only for plain paths
//!   ([`folder_name`]). For others the folder must exist already: one with a session recorded there.
//! - Two clones of one repository have two memory folders. One of them syncs, and stays the one;
//!   the other is reported. While the disk with its checkout is away nothing syncs, for
//!   [`AWAY_MAX_MS`] at most; a checkout that was deleted makes room for the other at once.
//! - The index is never replaced. Each of its lines that links one topic is a memory of its own
//!   (kind `index`, keyed by the topic): Claude Code reads only the index at the start of a
//!   session, so every topic that arrives gets a line, its peer's or one made from its header.
//!   What else is in the index stays on its machine, and so does the removal of a line, until its
//!   topic is deleted: a line, and every version of it, ends with its topic.
//! - A line whose topic is not here yet is refused, and so offered again, until the topic is.
//! - A topic or line changed on both sides keeps the own text; the peer's is put beside it as
//!   `<topic>.sync-conflict-<date>-<machine>.md` (`MEMORY.<topic>.sync-conflict-…` for a line), which
//!   is not linked. Removing that file settles it. A line that was removed as well, or that says
//!   no more than one made from the topic, is settled by the made one.
//! - `metadata.modified` alone makes no new version: Claude Code stamps it on every write.
//!   `originSessionId` names a session of one machine and stays there.
//! - Claude Code deletes old sessions and keeps the memory, so where the sessions of a folder were
//!   started is remembered.
//! - Of a session file only `cwd` is read. Settings, credentials, transcripts and instruction files
//!   are never read for sync or written.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead as _, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ferryx_hub::harness::HarnessKind;
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::sync::{AgentMemoryRow, RowOutcome};
use ferryx_hub::usage::sha256_hex;
use serde::{Deserialize, Serialize};

use super::agent_memory::{AgentMemoryPort, PortError, PortExport, PortIdentities, PortIdentity};
use super::agent_memory_files::{
    blocking, config_dir, create_dirs, file_id, listing_version, load, names_in, now_ms, portable,
    portable_name, read_text, real_dir, save, shareable, slot, swap, sweep, Beside, ExportOf,
    FileError, Folder, Item, Known, SyncState, CONFLICT_MARK,
};
use super::agent_memory_project::{repository, Repository};

const INDEX: &str = "MEMORY.md";
const TOPIC_KIND: &str = "topic";
const INDEX_KIND: &str = "index";
/// What the slots of topics start with.
const TOPICS: &str = "topic/";
/// How long the memory of a checkout whose disk is away keeps its place.
const AWAY_MAX_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Most bytes of a topic's name in the name of a copy.
const COPY_STEM_MAX: usize = 120;
/// Files Claude Code reads as the owner's instructions; never memory.
const INSTRUCTIONS: [&str; 3] = ["CLAUDE.md", "CLAUDE.local.md", "AGENTS.md"];
/// What Claude Code reads of the index at the start of a session.
const INDEX_MAX_LINES: usize = 200;
const INDEX_MAX_BYTES: usize = 25_000;
/// The longest index line taken from a peer.
const ENTRY_MAX_BYTES: usize = 2_000;
/// The longest path [`folder_name`] is known to be right for.
const PATH_MAX: usize = 200;
/// How much of a session file is searched for its `cwd`.
const SESSION_HEAD_BYTES: u64 = 1024 * 1024;
/// Session files of a folder that are looked at, when the first ones name no folder.
const SESSIONS_MAX: usize = 50;
const CHECKOUT_AWAY: &str = "CHECKOUT_AWAY: the checkout that syncs is not reachable";
const RETRY: RowOutcome = RowOutcome::Refused { permanent: false };
const NEVER: RowOutcome = RowOutcome::Refused { permanent: true };

/// The adapter's part of the state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Own {
    /// Since when the disk with the checkout that syncs is away.
    away_since: Option<u64>,
    /// Index lines made here for topics that came without one, by topic.
    made: BTreeMap<String, String>,
    /// Topics that arrived and whose index line is not checked yet.
    unlinked: BTreeSet<String>,
}

type State = SyncState<Own>;

/// Where the sessions of a project folder were started, with the repository last seen there.
type Started = BTreeMap<PathBuf, Option<Repository>>;

pub(super) struct ClaudePort(Arc<Files>);

struct Files {
    /// `$CLAUDE_CONFIG_DIR` or `~/.claude`.
    config: PathBuf,
    /// Whether the environment moves the memory out of `config`.
    moved: bool,
    states: PathBuf,
    machine: String,
    /// Where each session file of an earlier look was started.
    sessions: Mutex<HashMap<PathBuf, PathBuf>>,
    /// Held while the remembered folders are read and written.
    remembered: Mutex<()>,
    /// The memory folder of each identity, from the last listing.
    folders: Mutex<BTreeMap<String, PathBuf>>,
}

/// The memory folders of one project.
#[derive(Default)]
struct Project {
    /// That exist.
    memories: BTreeSet<PathBuf>,
    /// Where one may be created.
    places: BTreeSet<PathBuf>,
    /// Of checkouts whose disk is away.
    away: BTreeSet<PathBuf>,
}

/// Whether the checkout `root`, which cannot be read now, may be on a disk that is away: its mount
/// point went with it or is empty. Next to other files it was deleted.
fn is_away(root: &Path) -> bool {
    let empty = |dir: &Path| std::fs::read_dir(dir).is_ok_and(|mut all| all.next().is_none());
    if root.is_dir() {
        return empty(root);
    }
    root.parent()
        .is_none_or(|parent| !parent.is_dir() || empty(parent))
}

/// The name Claude Code gives the project folder of `path`; `None` where its rule is not known:
/// Windows paths, long ones and characters it was not seen to map.
fn folder_name(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    let known = path.starts_with('/')
        && path.len() <= PATH_MAX
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-'));
    known.then(|| path.replace(['/', '.'], "-"))
}

/// Where the session of `file` was started. Nothing else of the file is kept.
fn session_cwd(file: &Path) -> Option<PathBuf> {
    #[derive(Deserialize)]
    struct Line {
        cwd: Option<PathBuf>,
    }
    let head = std::fs::File::open(file).ok()?.take(SESSION_HEAD_BYTES);
    std::io::BufReader::new(head)
        .lines()
        .map_while(Result::ok)
        .find_map(|line| serde_json::from_str::<Line>(&line).ok()?.cwd)
}

/// Whether `name` is a topic file that syncs.
fn is_topic(name: &str) -> bool {
    portable_name(name)
        && !name.contains(CONFLICT_MARK)
        && !name.eq_ignore_ascii_case(INDEX)
        && !INSTRUCTIONS
            .iter()
            .any(|other| name.eq_ignore_ascii_case(other))
}

/// `text` without the header lines of the `metadata` fields `left_out`.
fn without_fields(text: &str, left_out: &[&str]) -> String {
    let Some((header, rest)) = text
        .strip_prefix("---\n")
        .and_then(|text| Some(text.split_at(text.find("\n---")?)))
    else {
        return text.to_owned();
    };
    let mut in_metadata = false;
    let kept: Vec<&str> = header
        .split('\n')
        .filter(|line| {
            let nested = line.starts_with([' ', '\t']);
            if !nested {
                in_metadata = line.trim_end() == "metadata:";
            }
            let field = line.trim_start().split(':').next().unwrap_or_default();
            !(nested && in_metadata && left_out.contains(&field))
        })
        .collect();
    format!("---\n{}{rest}", kept.join("\n"))
}

/// A topic as it is shared.
fn shared(text: &str) -> String {
    without_fields(&portable(text), &["originSessionId"])
}

/// The hash of a topic without what changes with every write.
fn topic_hash(text: &str) -> String {
    sha256_hex(&without_fields(&shared(text), &["modified"]))
}

/// `text` is what [`shared`] made of the file `file`.
fn topic_item(key: &str, text: String, file: Option<String>) -> Item {
    Item {
        kind: TOPIC_KIND,
        key: key.to_owned(),
        same: topic_hash(&text),
        text,
        file,
    }
}

/// `line` is in the index file `file`.
fn entry_item(key: &str, line: &str, file: Option<String>) -> Item {
    Item {
        kind: INDEX_KIND,
        key: key.to_owned(),
        text: line.to_owned(),
        same: sha256_hex(line),
        file,
    }
}

/// The topics a line of the index links.
fn linked_topics(line: &str) -> Vec<String> {
    line.split("](")
        .skip(1)
        .filter_map(|rest| {
            let target = match rest.strip_prefix('<') {
                Some(rest) => rest.split_once('>')?.0,
                None => rest.split_once(')')?.0,
            };
            let target = target.split('#').next().unwrap_or_default().trim();
            let target = target.strip_prefix("./").unwrap_or(target);
            let target = target.replace("%20", " ");
            is_topic(&target).then_some(target)
        })
        .collect()
}

/// The topic whose entry `line` is: the only one it links.
fn entry_of(line: &str) -> Option<String> {
    let mut topics = linked_topics(line);
    match topics.len() {
        1 => topics.pop(),
        _ => None,
    }
}

fn entry_line<'a>(index: &'a str, topic: &str) -> Option<&'a str> {
    index
        .lines()
        .find(|line| entry_of(line).as_deref() == Some(topic))
}

/// `index` with `line` as the entry of `topic`. Every other byte stays.
fn with_entry(index: &str, topic: &str, line: &str) -> String {
    let end = if index.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(index.len() + ENTRY_MAX_BYTES);
    let mut line = Some(line);
    for old in index.split_inclusive('\n') {
        let text = old.trim_end_matches(['\n', '\r']);
        // The owner may have it twice; the first one is the entry.
        match line.take_if(|_| entry_of(text).as_deref() == Some(topic)) {
            Some(line) => {
                out.push_str(line);
                out.push_str(&old[text.len()..]);
            }
            None => out.push_str(old),
        }
    }
    if let Some(line) = line {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(end);
        }
        out.push_str(line);
        out.push_str(end);
    }
    out
}

/// `index` without the entries of `topic` that `which` names.
fn without_entry(index: &str, topic: &str, which: impl Fn(&str) -> bool) -> String {
    index
        .split_inclusive('\n')
        .filter(|line| {
            let line = line.trim_end_matches(['\n', '\r']);
            !(entry_of(line).as_deref() == Some(topic) && which(line))
        })
        .collect()
}

/// An index line for a topic that came without one. `text` is the topic as it is shared.
fn made_entry(topic: &str, text: &str) -> String {
    let header = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---"))
        .map_or("", |(header, _)| header);
    let field = |name: &str| {
        let value = header
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?;
        let value = value.trim().trim_matches(['"', '\'']);
        let plain: String = value
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '[' | ']' | '<' | '>'))
            .take(150)
            .collect();
        (!plain.is_empty()).then_some(plain)
    };
    let title = field("name").unwrap_or_else(|| topic.trim_end_matches(".md").to_owned());
    let target = if topic.contains([' ', '(', ')']) {
        format!("<{topic}>")
    } else {
        topic.to_owned()
    };
    match field("description") {
        Some(description) => format!("- [{title}]({target}) — {description}"),
        None => format!("- [{title}]({target})"),
    }
}

/// Rewrites the index in `dir`; one that a session writes meanwhile is read again.
fn edit_index(dir: &Path, edit: impl Fn(&str) -> String) -> Result<(), FileError> {
    let path = dir.join(INDEX);
    for _ in 0..5 {
        let found = read_text(&path)?;
        let old = found.as_deref().unwrap_or_default();
        let new = edit(old);
        if new == old {
            return Ok(());
        }
        match swap(&path, found.as_deref(), Some(&new)) {
            Err(FileError::Changed) => {}
            done => return done,
        }
    }
    Err(FileError::Changed)
}

fn over_cap(index: &str) -> bool {
    index.lines().count() > INDEX_MAX_LINES || index.len() > INDEX_MAX_BYTES
}

impl ClaudePort {
    pub(super) fn new(home: &Path, states: &Path, machine: &str) -> Self {
        let moved = [
            "CLAUDE_CODE_REMOTE_MEMORY_DIR",
            "CLAUDE_CODE_PROJECT_DIR_NAME",
        ]
        .iter()
        .any(|key| ferryx_hub::hub_env::var_os(key).is_some_and(|value| !value.is_empty()));
        Self::at(
            config_dir(home, "CLAUDE_CONFIG_DIR", ".claude"),
            moved,
            states,
            machine,
        )
    }

    pub(super) fn at(config: PathBuf, moved: bool, states: &Path, machine: &str) -> Self {
        Self(Arc::new(Files {
            config,
            moved,
            states: states.to_owned(),
            machine: machine.to_owned(),
            sessions: Mutex::default(),
            remembered: Mutex::default(),
            folders: Mutex::default(),
        }))
    }
}

#[async_trait]
impl AgentMemoryPort for ClaudePort {
    fn harness(&self) -> &'static str {
        HarnessKind::ClaudeCode.as_str()
    }

    async fn status(&self) -> Result<(), PortError> {
        blocking(&self.0, Files::check).await
    }

    async fn identities(&self, _group: &SupervisorId) -> Result<PortIdentities, PortError> {
        blocking(&self.0, Files::identities).await
    }

    async fn export(&self, identity: &str, cursor: Option<&str>) -> Result<PortExport, PortError> {
        let (identity, cursor) = (identity.to_owned(), cursor.map(str::to_owned));
        blocking(&self.0, move |files| {
            files.export(&identity, cursor.as_deref())
        })
        .await
    }

    async fn apply(
        &self,
        identity: &str,
        rows: &[AgentMemoryRow],
    ) -> Result<Vec<RowOutcome>, PortError> {
        let (identity, rows) = (identity.to_owned(), rows.to_vec());
        blocking(&self.0, move |files| files.apply(&identity, &rows)).await
    }
}

impl Files {
    /// Whether Claude Code is here and keeps its memory where this looks.
    fn check(&self) -> Result<(), PortError> {
        #[derive(Deserialize)]
        struct Settings {
            #[serde(rename = "autoMemoryDirectory")]
            directory: Option<String>,
        }
        if !self.config.is_dir() {
            return Err(PortError::new("NOT_INSTALLED", "Claude Code is not here"));
        }
        let elsewhere = std::fs::read_to_string(self.config.join("settings.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Settings>(&text).ok()?.directory)
            .is_some();
        if self.moved || elsewhere {
            return Err(PortError::new(
                "UNSUPPORTED_PATH",
                "Claude Code is set to keep its memory in another folder",
            ));
        }
        Ok(())
    }

    /// The folders in which sessions of the project folder `dir` were started.
    fn started_in(&self, dir: &Path) -> Result<BTreeSet<PathBuf>, PortError> {
        let mut known = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut found = BTreeSet::new();
        let sessions = names_in(dir)?
            .into_iter()
            .filter(|name| name.ends_with(".jsonl"))
            .take(SESSIONS_MAX);
        for name in sessions {
            let file = dir.join(name);
            if !known.contains_key(&file) {
                let regular = std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file());
                let Some(cwd) = regular.then(|| session_cwd(&file)).flatten() else {
                    continue;
                };
                known.insert(file.clone(), cwd);
            }
            found.extend(known.get(&file).cloned());
        }
        Ok(found)
    }

    /// The projects of this machine by identity.
    fn projects(&self) -> Result<BTreeMap<String, Project>, PortError> {
        let base = self.config.join("projects");
        real_dir(&base)?;
        let mut projects: BTreeMap<String, Project> = BTreeMap::new();
        // Where sessions were started, by project folder.
        let _held = self.remembered.lock().unwrap_or_else(|e| e.into_inner());
        let started_path = self.started_path();
        let before: BTreeMap<String, Started> = load(&started_path);
        let mut started = BTreeMap::new();
        // Two paths may give one folder name; whose memory is in it then is unknown.
        let mut owners: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
        for name in names_in(&base)? {
            let folder = base.join(&name);
            if !std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let mut from = before.get(&name).cloned().unwrap_or_default();
            for cwd in self.started_in(&folder)? {
                from.entry(cwd).or_default();
            }
            for (cwd, seen) in &mut from {
                // A session may move on to other folders; its file stays with the first.
                if folder_name(cwd).is_some_and(|expected| expected != name) {
                    continue;
                }
                let root = seen.as_ref().and_then(|seen| seen.root.clone());
                let found = match &root {
                    _ if cwd.is_dir() => repository(cwd),
                    // A worktree or subfolder that is gone; its checkout may still be there.
                    Some(root) if root.join(".git").exists() => repository(root),
                    _ => None,
                };
                let away = found.is_none() && root.is_some_and(|root| is_away(&root));
                if found.is_some() {
                    seen.clone_from(&found);
                } else if !away {
                    if cwd.is_dir() {
                        let nobody = owners.entry(folder.join("memory")).or_default();
                        nobody.insert(String::new());
                    }
                    continue;
                }
                let Some(repository) = seen.clone() else {
                    continue;
                };
                let project = projects.entry(repository.key.clone()).or_default();
                let mut candidates = vec![folder.join("memory")];
                if let Some(root) = &repository.root {
                    let same = |a: &Path, b: &Path| {
                        a == b
                            || a.canonicalize()
                                .ok()
                                .is_some_and(|a| b.canonicalize().ok() == Some(a))
                    };
                    let place = match folder_name(root) {
                        Some(name) => Some(base.join(name)),
                        None => same(root, cwd).then(|| folder.clone()),
                    };
                    let place = place.map(|place| place.join("memory"));
                    candidates.extend(place.clone());
                    if !away {
                        project.places.extend(place);
                    }
                }
                for memory in candidates {
                    if away {
                        project.away.insert(memory.clone());
                    } else if std::fs::symlink_metadata(&memory).is_ok() {
                        project.memories.insert(memory.clone());
                    }
                    owners
                        .entry(memory)
                        .or_default()
                        .insert(repository.key.clone());
                }
            }
            started.insert(name, from);
        }
        if started != before {
            save(&started_path, &started)?;
        }
        for project in projects.values_mut() {
            let shared = |memory: &PathBuf| owners.get(memory).is_some_and(|keys| keys.len() > 1);
            project.memories.retain(|memory| !shared(memory));
            project.places.retain(|memory| !shared(memory));
        }
        Ok(projects)
    }

    /// One for a project, whichever config folder and checkout it is in: a change of either has to
    /// be seen as one.
    fn state_path(&self, identity: &str) -> PathBuf {
        let id = sha256_hex(identity);
        self.states.join(format!("claude-code-{}.json", &id[..32]))
    }

    fn started_path(&self) -> PathBuf {
        let id = sha256_hex(&self.config.display().to_string());
        let name = format!("claude-code-sessions-{}.json", &id[..32]);
        self.states.join(name)
    }

    fn identities(&self) -> Result<PortIdentities, PortError> {
        self.check()?;
        let mut listed = PortIdentities::default();
        let mut folders = BTreeMap::new();
        for (key, project) in self.projects()? {
            let path = self.state_path(&key);
            let mut state = load::<State>(&path);
            let own = &state.folder.path;
            let (here, elsewhere) = (
                project
                    .memories
                    .get(own)
                    .or_else(|| project.places.get(own)),
                !project.memories.is_empty() || !project.places.is_empty(),
            );
            let away = here.is_none() && project.away.contains(own);
            if away != state.own.away_since.is_some() {
                state.own.away_since = away.then(now_ms);
                save(&path, &state)?;
            }
            let since = state.own.away_since;
            if since.is_some_and(|since| now_ms().saturating_sub(since) < AWAY_MAX_MS) {
                listed.unreadable.insert(key, CHECKOUT_AWAY.into());
                continue;
            }
            if !elsewhere && !project.away.is_empty() {
                listed.unreadable.insert(key, CHECKOUT_AWAY.into());
                continue;
            }
            let count = |memory: &PathBuf| {
                let names = names_in(memory).unwrap_or_default();
                names.iter().filter(|name| is_topic(name)).count()
            };
            let chosen = here
                .or_else(|| {
                    let by_size =
                        |a: &&PathBuf, b: &&PathBuf| count(a).cmp(&count(b)).then(b.cmp(a));
                    project.memories.iter().max_by(by_size)
                })
                .or_else(|| project.places.first());
            let Some(memory) = chosen else {
                listed.unreadable.insert(
                    key,
                    "UNSUPPORTED_PATH: Claude Code's folder for this project is not known".into(),
                );
                continue;
            };
            let found = memory
                .parent()
                .map_or(Ok(false), real_dir)
                .and_then(|_| Folder::at(memory))
                .and_then(|folder| Ok((listing_version(&[memory])?, folder)));
            let (version, folder) = match found {
                Ok(found) => found,
                Err(error) => {
                    listed.unreadable.insert(key, error.to_string());
                    continue;
                }
            };
            let mut problems = Vec::new();
            match read_text(&memory.join(INDEX)) {
                Ok(index) if index.as_deref().is_some_and(over_cap) => {
                    problems.push("INDEX_OVER_CAP: MEMORY.md is longer than what a session reads");
                }
                Err(FileError::Unfit) => {
                    problems.push("UNREADABLE: MEMORY.md is a link or no text file");
                }
                _ => {}
            }
            if project.memories.len() > 1 {
                problems.push("OTHER_CHECKOUT: another checkout has a memory of its own");
            }
            problems.extend(folder.problem());
            if !problems.is_empty() {
                listed.unreadable.insert(key.clone(), problems.join("\n"));
            }
            folders.insert(key.clone(), memory.clone());
            listed.identities.push(PortIdentity {
                key,
                // Index lines that are still to be written are tried again in every round, and a
                // missing file is looked for once more.
                version: (state.own.unlinked.is_empty() && !state.is_waiting())
                    .then(|| format!("{version} {}", folder.id)),
                watch: if memory.is_dir() {
                    vec![memory.clone()]
                } else {
                    Vec::new()
                },
            });
        }
        *self.folders.lock().unwrap_or_else(|e| e.into_inner()) = folders;
        Ok(listed)
    }

    /// The memory folder of `identity` and its state.
    fn open(&self, identity: &str) -> Result<(PathBuf, PathBuf, State), PortError> {
        let folder = self
            .folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(identity)
            .cloned()
            .ok_or_else(|| PortError::new("UNKNOWN_IDENTITY", "this project is not here"))?;
        let path = self.state_path(identity);
        let state = load::<State>(&path);
        Ok((folder, path, state))
    }

    fn export(&self, identity: &str, cursor: Option<&str>) -> Result<PortExport, PortError> {
        let (dir, path, mut state) = self.open(identity)?;
        let folder = Folder::at(&dir)?;
        sweep(&dir)?;
        let names = names_in(&dir)?;
        let live = state.files(TOPICS);
        let index_path = dir.join(INDEX);
        let index_file = file_id(&index_path);
        let gone = state.look(folder, &names, &live, |slot| {
            match slot.strip_prefix(TOPICS) {
                Some(topic) => file_id(&dir.join(topic)),
                None => index_file.clone(),
            }
        });
        let gone = gone.unwrap_or_default();
        // The line of a deleted topic goes with it.
        let ended: BTreeSet<String> = state
            .known
            .iter()
            .filter_map(|(slot, known)| Some((slot.strip_prefix(TOPICS)?, known.deleted)))
            .filter(|(topic, deleted)| {
                (*deleted || gone.contains(*topic)) && !names.iter().any(|name| name == topic)
            })
            .map(|(topic, _)| topic.to_owned())
            .collect();
        state.close(&dir, &gone, &ended);
        self.link(&dir, &mut state);
        let mut left_out = 0;
        let mut items = Vec::new();
        for name in names.iter().filter(|name| name.ends_with(".md")) {
            if name.contains(CONFLICT_MARK) || name == INDEX {
                continue;
            }
            let file = file_id(&dir.join(name));
            match read_text(&dir.join(name)) {
                Ok(Some(text)) if is_topic(name) && shareable(name, &shared(&text)) => {
                    items.push(topic_item(name, shared(&text), file));
                }
                // Deleted since the listing: the next one says so.
                Ok(None) => {}
                Err(FileError::Io) => {
                    return Err(PortError::new("UNREADABLE", "a memory cannot be read"));
                }
                _ => left_out += 1,
            }
        }
        let topics: BTreeMap<String, String> = items
            .iter()
            .map(|item| (item.key.clone(), made_entry(&item.key, &item.text)))
            .collect();
        let index_file = file_id(&index_path);
        let index = read_text(&index_path).ok().flatten();
        let mut entries = BTreeSet::new();
        for line in index.iter().flat_map(|index| index.lines()) {
            let Some((topic, made)) = entry_of(line).and_then(|topic| topics.get_key_value(&topic))
            else {
                continue;
            };
            // Any line after the first is the owner's second one, or was made here.
            if state.is_made(topic, line, made) || !entries.insert(topic.clone()) {
                continue;
            }
            if line.len() <= ENTRY_MAX_BYTES && shareable(topic, line) {
                items.push(entry_item(topic, line, index_file.clone()));
            } else {
                left_out += 1;
            }
        }
        // The owner settled a line and has none of their own. It counts on as here once it went out:
        // the store may not have taken that export.
        if index.is_some() {
            for (topic, made) in &topics {
                let slot = slot(INDEX_KIND, topic);
                let is_out = state
                    .known
                    .get(&slot)
                    .is_some_and(|known| !known.deleted && known.sha == sha256_hex(made));
                if !entries.contains(topic) && (is_out || state.settles(&slot)) {
                    items.push(entry_item(topic, made, index_file.clone()));
                }
            }
        }
        let of = ExportOf {
            identity,
            machine: &self.machine,
            cursor,
        };
        let mut export = state.export(&of, items, |_, key| ended.contains(key));
        // A line, or its end, means nothing to a peer before its topic does.
        export.rows.sort_by_key(|row| row.id.kind != TOPIC_KIND);
        save(&path, &state)?;
        Ok(PortExport { export, left_out })
    }

    fn apply(&self, identity: &str, rows: &[AgentMemoryRow]) -> Result<Vec<RowOutcome>, PortError> {
        let (dir, path, mut state) = self.open(identity)?;
        state.check_same(&Folder::at(&dir)?, &names_in(&dir)?, &state.files(TOPICS))?;
        create_dirs(&self.config, &dir)?;
        state.folder = Folder::at(&dir)?;
        // Said before anything is written: an apply that is killed still links what it wrote.
        for row in rows {
            if row.id.kind == TOPIC_KIND && !row.deleted && is_topic(&row.id.key) {
                state.own.unlinked.insert(row.id.key.clone());
            }
        }
        save(&path, &state)?;
        let mut outcomes = vec![RETRY; rows.len()];
        // A line needs its topic.
        let (topics, others): (Vec<usize>, Vec<usize>) =
            (0..rows.len()).partition(|at| rows[*at].id.kind == TOPIC_KIND);
        for at in topics.into_iter().chain(others) {
            let row = &rows[at];
            state.observe(&row.hlc);
            let outcome = if !is_topic(&row.id.key) || !shareable(&row.id.key, &row.content) {
                Ok(NEVER)
            } else if row.id.kind == TOPIC_KIND {
                apply_topic(&dir, &mut state, row)
            } else if row.id.kind == INDEX_KIND {
                apply_entry(&dir, &mut state, row)
            } else {
                Ok(NEVER)
            };
            let outcome = outcome.unwrap_or(RETRY);
            let written = matches!(&outcome, RowOutcome::Landed { holds, .. }
                if holds.as_ref() == Some(&row.content_sha256));
            if row.id.kind == TOPIC_KIND && !written {
                state.own.unlinked.remove(&row.id.key);
            }
            outcomes[at] = outcome;
        }
        self.link(&dir, &mut state);
        save(&path, &state)?;
        Ok(outcomes)
    }

    /// Gives every topic that arrived an index line, unless it has one.
    fn link(&self, dir: &Path, state: &mut State) {
        for topic in std::mem::take(&mut state.own.unlinked) {
            let text = match read_text(&dir.join(&topic)) {
                Ok(Some(text)) => shared(&text),
                Ok(None) | Err(FileError::Unfit) => continue,
                Err(_) => {
                    state.own.unlinked.insert(topic);
                    continue;
                }
            };
            let made = made_entry(&topic, &text);
            let linked = |index: &str| {
                index
                    .lines()
                    .any(|line| linked_topics(line).contains(&topic))
            };
            let result = edit_index(dir, |index| {
                if linked(index) {
                    index.to_owned()
                } else {
                    with_entry(index, &topic, &made)
                }
            });
            match result {
                Ok(()) => {
                    let index = read_text(&dir.join(INDEX))
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    if entry_line(&index, &topic) == Some(made.as_str()) {
                        state.own.made.insert(topic, made);
                    }
                }
                Err(_) => {
                    state.own.unlinked.insert(topic);
                }
            }
        }
    }
}

impl State {
    /// Settles what the owner decided by removing the files `gone`: the versions in copies, and
    /// those of the lines of the topics in `ended` with no other version left.
    fn close(&mut self, dir: &Path, gone: &BTreeSet<String>, ended: &BTreeSet<String>) {
        let open: BTreeSet<String> = self
            .beside
            .iter()
            .filter(|copy| copy.kind == TOPIC_KIND && !gone.contains(&copy.file))
            .map(|copy| copy.key.clone())
            .collect();
        self.settle(|copy| {
            let line_ends =
                copy.kind == INDEX_KIND && ended.contains(&copy.key) && !open.contains(&copy.key);
            if line_ends && !remove_copy(dir, copy) {
                tracing::debug!("the copy of a deleted memory's index line stays");
            }
            line_ends || gone.contains(&copy.file)
        });
    }

    /// Whether `line` was made here for `topic`, or is what would be made now (`made`): it says
    /// nothing the topic does not.
    fn is_made(&self, topic: &str, line: &str, made: &str) -> bool {
        line == made || self.own.made.get(topic).is_some_and(|made| made == line)
    }
}

fn landed(holds: Option<String>, contains: bool) -> RowOutcome {
    RowOutcome::Landed { holds, contains }
}

fn known_of(row: &AgentMemoryRow, same: String) -> Known {
    Known {
        sha: row.content_sha256.clone(),
        same,
        hlc: row.hlc.clone(),
        deleted: row.deleted,
        file: None,
    }
}

fn apply_topic(
    dir: &Path,
    state: &mut State,
    row: &AgentMemoryRow,
) -> Result<RowOutcome, FileError> {
    let key = &row.id.key;
    let path = dir.join(key);
    let slot = slot(TOPIC_KIND, key);
    let names = names_in(dir).map_err(|_| FileError::Io)?;
    // Not by reading: `A.md` opens `a.md` on some machines.
    let found = match names.contains(key) {
        true => read_text(&path)?,
        false => None,
    };
    let here = found
        .as_deref()
        .map(|text| topic_item(key, shared(text), None));
    let holds = here.as_ref().map(|item| state.held(item));
    if row.deleted {
        return match (here, &holds) {
            (None, _) => {
                state.known.insert(slot, known_of(row, String::new()));
                drop_copies(dir, state, row, |_| true);
                Ok(landed(None, true))
            }
            (here @ Some(_), Some(held)) if *held == row.content_sha256 => {
                swap(&path, found.as_deref(), None)?;
                state.known.insert(slot, known_of(row, String::new()));
                let made = here
                    .map(|item| made_entry(key, &item.text))
                    .unwrap_or_default();
                let known = state.known.get(&self::slot(INDEX_KIND, key));
                // One that was edited since is the owner's.
                let unedited = |line: &str| {
                    state.is_made(key, line, &made)
                        || known.is_some_and(|known| known.sha == sha256_hex(line))
                };
                // A line that stays leads nowhere; the topic is gone all the same.
                if edit_index(dir, |index| without_entry(index, key, &unedited)).is_err() {
                    tracing::debug!("the index line of a deleted memory stays");
                }
                state.own.made.remove(key);
                drop_copies(dir, state, row, |_| true);
                Ok(landed(None, true))
            }
            _ => Ok(landed(holds, false)),
        };
    }
    drop_replaced(dir, state, row);
    let same = topic_hash(&row.content);
    let Some(here) = here else {
        match state.known.get(&slot) {
            // Deleted since the last export, which has to say so first.
            Some(known) if !known.deleted => return Ok(RETRY),
            Some(known) if known.sha == row.content_sha256 && known.hlc >= row.hlc => {
                return Ok(landed(None, true));
            }
            _ => {}
        }
        // Names that differ only by case are one file on some machines.
        let folded = key.to_lowercase();
        if names.iter().any(|name| name.to_lowercase() == folded) {
            return Ok(RETRY);
        }
        swap(&path, None, Some(&row.content))?;
        state.known.insert(slot, known_of(row, same));
        drop_copies(dir, state, row, |copy| copy.sha == row.content_sha256);
        return Ok(landed(Some(row.content_sha256.clone()), true));
    };
    if here.same == same || state.settled(row) {
        drop_copies(dir, state, row, |copy| copy.sha == row.content_sha256);
        return Ok(landed(holds, true));
    }
    if holds.is_some() && holds == row.parent_sha256 {
        swap(&path, found.as_deref(), Some(&row.content))?;
        state.known.insert(slot, known_of(row, same));
        drop_copies(dir, state, row, |copy| copy.sha == row.content_sha256);
        return Ok(landed(Some(row.content_sha256.clone()), true));
    }
    put_beside(dir, state, row)?;
    Ok(landed(holds, false))
}

/// Keeps the version of `row` as a copy the owner sees, once.
fn put_beside(dir: &Path, state: &mut State, row: &AgentMemoryRow) -> Result<(), FileError> {
    let kept = state.beside.iter_mut().find(|copy| {
        copy.kind == row.id.kind && copy.key == row.id.key && copy.sha == row.content_sha256
    });
    if let Some(copy) = kept {
        // Another machine had the same text later.
        if copy.hlc < row.hlc {
            copy.hlc.clone_from(&row.hlc);
        }
        return Ok(());
    }
    let file = match earlier_copy(dir, state, row)? {
        Some(file) => file,
        None => keep_beside(dir, row)?,
    };
    state.beside.push(Beside {
        kind: row.id.kind.clone(),
        key: row.id.key.clone(),
        file,
        sha: row.content_sha256.clone(),
        hlc: row.hlc.clone(),
    });
    Ok(())
}

/// Removes copies of versions that `row` replaces.
fn drop_replaced(dir: &Path, state: &mut State, row: &AgentMemoryRow) {
    drop_copies(dir, state, row, |copy| {
        copy.sha != row.content_sha256
            && (row.parent_sha256.as_ref() == Some(&copy.sha)
                || row
                    .supersedes
                    .iter()
                    .any(|old| old.content_sha256 == copy.sha && old.hlc >= copy.hlc))
    });
}

/// Removes the copies of the memory of `row` that `which` names, unless the owner wrote in them.
/// Where a tombstone lands that is all of them: the group keeps none next to a live version.
fn drop_copies(
    dir: &Path,
    state: &mut State,
    row: &AgentMemoryRow,
    which: impl Fn(&Beside) -> bool,
) {
    state.beside.retain(|copy| {
        copy.kind != row.id.kind
            || copy.key != row.id.key
            || !which(copy)
            || !remove_copy(dir, copy)
    });
}

/// Whether `copy` is gone now. One the owner wrote in stays.
fn remove_copy(dir: &Path, copy: &Beside) -> bool {
    let path = dir.join(&copy.file);
    match read_text(&path) {
        Ok(Some(text)) if sha256_hex(&text) == copy.sha => swap(&path, Some(&text), None).is_ok(),
        found => found == Ok(None),
    }
}

/// What the names of copies of the memory of `row` start with.
fn copy_stem(row: &AgentMemoryRow) -> String {
    let mut topic = row.id.key.trim_end_matches(".md");
    while topic.len() > COPY_STEM_MAX {
        topic = &topic[..topic.char_indices().next_back().map_or(0, |(at, _)| at)];
    }
    let of = if row.id.kind == INDEX_KIND {
        "MEMORY."
    } else {
        ""
    };
    format!("{of}{topic}{CONFLICT_MARK}")
}

/// The copy of the version of `row` from before the view started over, whatever its date.
fn earlier_copy(
    dir: &Path,
    state: &State,
    row: &AgentMemoryRow,
) -> Result<Option<String>, FileError> {
    let stem = copy_stem(row);
    for name in names_in(dir).map_err(|_| FileError::Io)? {
        if name.starts_with(&stem)
            && !state.beside.iter().any(|copy| copy.file == name)
            && read_text(&dir.join(&name)).is_ok_and(|text| text.as_ref() == Some(&row.content))
        {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Writes the version of `row` beside its topic or the index; returns the file name.
fn keep_beside(dir: &Path, row: &AgentMemoryRow) -> Result<String, FileError> {
    let today = time::OffsetDateTime::now_utc().date();
    let machine: String = row
        .origin_machine
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(32)
        .collect();
    let stem = format!(
        "{}{:04}{:02}{:02}-{machine}",
        copy_stem(row),
        today.year(),
        u8::from(today.month()),
        today.day()
    );
    for number in 1..100 {
        let file = match number {
            1 => format!("{stem}.md"),
            number => format!("{stem}-{number}.md"),
        };
        match swap(&dir.join(&file), None, Some(&row.content)) {
            Err(FileError::Changed) => {}
            done => return done.map(|()| file),
        }
    }
    Err(FileError::Changed)
}

fn apply_entry(
    dir: &Path,
    state: &mut State,
    row: &AgentMemoryRow,
) -> Result<RowOutcome, FileError> {
    let (topic, line) = (&row.id.key, row.content.as_str());
    let slot = slot(INDEX_KIND, topic);
    let index = read_text(&dir.join(INDEX))?.unwrap_or_default();
    let names = names_in(dir).map_err(|_| FileError::Io)?;
    let text = match names.contains(topic) {
        true => read_text(&dir.join(topic))?,
        false => None,
    };
    let made = text.as_ref().map(|text| made_entry(topic, &shared(text)));
    let found = entry_line(&index, topic);
    // A line made here is nobody's: the peer's takes its place.
    let here =
        found.filter(|line| !state.is_made(topic, line, made.as_deref().unwrap_or_default()));
    let holds = here.map(|line| state.held(&entry_item(topic, line, None)));
    if row.deleted {
        // Goes out with a deleted topic. A topic that is here, edited since, keeps its line and
        // says so with the next export.
        return match (here, &text) {
            (Some(_), Some(_)) => {
                state.known.remove(&slot);
                state.own.unlinked.insert(topic.clone());
                Ok(landed(holds, false))
            }
            (Some(line), None) if holds.as_ref() == Some(&row.content_sha256) => {
                edit_index(dir, |index| without_entry(index, topic, |old| old == line))?;
                state.known.insert(slot, known_of(row, String::new()));
                drop_copies(dir, state, row, |_| true);
                Ok(landed(None, true))
            }
            (Some(_), None) => Ok(landed(holds, false)),
            (None, _) => {
                state.known.insert(slot, known_of(row, String::new()));
                drop_copies(dir, state, row, |_| true);
                Ok(landed(None, true))
            }
        };
    }
    if entry_of(line).as_ref() != Some(topic)
        || line.contains(['\n', '\r'])
        || line.len() > ENTRY_MAX_BYTES
    {
        return Ok(NEVER);
    }
    if text.is_none() {
        // Its topic is on the way.
        return Ok(RETRY);
    }
    drop_replaced(dir, state, row);
    if here == Some(line) || (here.is_some() && state.settled(row)) {
        drop_copies(dir, state, row, |copy| copy.sha == row.content_sha256);
        return Ok(landed(holds, true));
    }
    if here.is_some() && holds != row.parent_sha256 {
        put_beside(dir, state, row)?;
        return Ok(landed(holds, false));
    }
    edit_index(dir, |index| match entry_line(index, topic) {
        now if now == found || now.is_none() => with_entry(index, topic, line),
        _ => index.to_owned(),
    })?;
    let index = read_text(&dir.join(INDEX))?.unwrap_or_default();
    if entry_line(&index, topic) != Some(line) {
        return Ok(RETRY);
    }
    state.own.made.remove(topic);
    state.known.insert(slot, known_of(row, sha256_hex(line)));
    drop_copies(dir, state, row, |copy| copy.sha == row.content_sha256);
    Ok(landed(Some(row.content_sha256.clone()), true))
}

#[cfg(test)]
#[path = "agent_memory_claude_tests.rs"]
pub(super) mod tests;
