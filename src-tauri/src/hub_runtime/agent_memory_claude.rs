//! Claude Code's side of agent memory sync: the topic files of a project's auto memory folder
//! (`<config>/projects/<folder>/memory/*.md`) and the entries of its index, `MEMORY.md`.
//!
//! - A project is what its repository's `origin` says ([`super::agent_memory_project`]). All its
//!   sessions, subfolders and worktrees share the memory folder of the main checkout. Claude Code
//!   names that folder after the checkout's path; the rule is known only for plain paths
//!   ([`folder_name`]). For others the folder must exist already: one with a session recorded there.
//! - Two clones of one repository have two memory folders. One of them syncs, and stays the one;
//!   the other is reported.
//! - The index is never replaced. Each of its lines that links one topic is a memory of its own
//!   (kind `index`, keyed by the topic): Claude Code reads only the index at the start of a
//!   session, so every topic that arrives gets a line, its peer's or one made from its header.
//!   What else is in the index stays on its machine, and so does the removal of a line.
//! - A topic changed on both sides keeps the own text; the peer's is put beside it as
//!   `<topic>.sync-conflict-<date>-<machine>.md`, which is not linked. Removing that file settles it.
//! - `metadata.modified` alone makes no new version: Claude Code stamps it on every write.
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
    blocking, config_dir, create_dirs, listing_version, load, names_in, portable, portable_name,
    read_text, real_dir, save, shareable, slot, swap, sweep, Beside, ExportOf, FileError, Item,
    Known, SyncState, CONFLICT_MARK,
};
use super::agent_memory_project::repository;

const INDEX: &str = "MEMORY.md";
const TOPIC_KIND: &str = "topic";
const INDEX_KIND: &str = "index";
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
const RETRY: RowOutcome = RowOutcome::Refused { permanent: false };
const NEVER: RowOutcome = RowOutcome::Refused { permanent: true };

/// The adapter's part of the state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Own {
    /// The memory folder that syncs.
    folder: PathBuf,
    /// Index lines made here for topics that came without one, by topic.
    made: BTreeMap<String, String>,
    /// Topics that arrived and whose index line is not checked yet.
    unlinked: BTreeSet<String>,
}

type State = SyncState<Own>;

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

/// The hash of a topic without its `metadata.modified`.
fn topic_hash(text: &str) -> String {
    let Some(header) = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---").map(|(header, _)| header))
    else {
        return sha256_hex(text);
    };
    let mut in_metadata = false;
    let kept: Vec<&str> = header
        .lines()
        .filter(|line| {
            let nested = line.starts_with([' ', '\t']);
            if !nested {
                in_metadata = line.trim_end() == "metadata:";
            }
            !(nested && in_metadata && line.trim_start().starts_with("modified:"))
        })
        .collect();
    sha256_hex(&format!(
        "{}\n{}",
        kept.join("\n"),
        &text["---\n".len() + header.len()..]
    ))
}

fn topic_item(key: &str, text: String) -> Item {
    Item {
        kind: TOPIC_KIND,
        key: key.to_owned(),
        same: topic_hash(&text),
        text,
    }
}

fn entry_item(key: &str, line: &str) -> Item {
    Item {
        kind: INDEX_KIND,
        key: key.to_owned(),
        text: line.to_owned(),
        same: sha256_hex(line),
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

/// `index` with `line` as the entry of `topic`, or without one. Every other byte stays.
fn with_entry(index: &str, topic: &str, line: Option<&str>) -> String {
    let end = if index.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(index.len() + ENTRY_MAX_BYTES);
    let removes = line.is_none();
    let mut line = line;
    for old in index.split_inclusive('\n') {
        let text = old.trim_end_matches(['\n', '\r']);
        if entry_of(text).as_deref() != Some(topic) {
            out.push_str(old);
            continue;
        }
        if let Some(line) = line.take() {
            out.push_str(line);
            out.push_str(&old[text.len()..]);
        } else if !removes {
            // The owner has it twice.
            out.push_str(old);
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

/// An index line for a topic that came without one.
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
        let started_path = self.state_path("");
        let before: BTreeMap<String, BTreeSet<PathBuf>> = load(&started_path);
        let mut started = BTreeMap::new();
        // Two paths may give one folder name; whose memory is in it then is unknown.
        let mut owners: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
        for name in names_in(&base)? {
            let folder = base.join(&name);
            if !std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let mut from = before.get(&name).cloned().unwrap_or_default();
            from.extend(self.started_in(&folder)?);
            for cwd in from.clone() {
                // A session may move on to other folders; its file stays with the first.
                let elsewhere = folder_name(&cwd).is_some_and(|expected| expected != name);
                if elsewhere || !cwd.is_dir() {
                    continue;
                }
                let Some(repository) = repository(&cwd) else {
                    let nobody = owners.entry(folder.join("memory")).or_default();
                    nobody.insert(String::new());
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
                        None => same(root, &cwd).then(|| folder.clone()),
                    };
                    candidates.extend(place.iter().map(|place| place.join("memory")));
                    project
                        .places
                        .extend(place.map(|place| place.join("memory")));
                }
                for memory in candidates {
                    if std::fs::symlink_metadata(&memory).is_ok() {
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

    fn state_path(&self, identity: &str) -> PathBuf {
        // Another config folder is another memory.
        let id = sha256_hex(&format!("{}\0{identity}", self.config.display()));
        self.states.join(format!("claude-code-{}.json", &id[..32]))
    }

    fn identities(&self) -> Result<PortIdentities, PortError> {
        self.check()?;
        let mut listed = PortIdentities::default();
        let mut folders = BTreeMap::new();
        for (key, project) in self.projects()? {
            let state = load::<State>(&self.state_path(&key));
            let count = |memory: &PathBuf| {
                let names = names_in(memory).unwrap_or_default();
                names.iter().filter(|name| is_topic(name)).count()
            };
            let chosen = project
                .memories
                .get(&state.own.folder)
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
            let readable = memory
                .parent()
                .map_or(Ok(false), real_dir)
                .and_then(|_| real_dir(memory));
            let version = match readable.and_then(|_| listing_version(&[memory])) {
                Ok(version) => version,
                Err(error) => {
                    listed.unreadable.insert(key, error.to_string());
                    continue;
                }
            };
            match read_text(&memory.join(INDEX)) {
                Ok(index) if index.as_deref().is_some_and(over_cap) => {
                    listed.unreadable.insert(
                        key.clone(),
                        "INDEX_OVER_CAP: MEMORY.md is longer than what a session reads".into(),
                    );
                }
                Err(FileError::Unfit) => {
                    listed.unreadable.insert(
                        key.clone(),
                        "UNREADABLE: MEMORY.md is a link or no text file".into(),
                    );
                }
                _ if project.memories.len() > 1 => {
                    listed.unreadable.insert(
                        key.clone(),
                        "OTHER_CHECKOUT: another checkout has a memory of its own".into(),
                    );
                }
                _ => {}
            }
            folders.insert(key.clone(), memory.clone());
            listed.identities.push(PortIdentity {
                key,
                // Index lines that are still to be written are tried again in every round.
                version: state.own.unlinked.is_empty().then_some(version),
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
        let mut state = load::<State>(&path);
        // A folder that is another one or was removed as a whole says nothing about its memories.
        if state.own.folder != folder || !real_dir(&folder)? {
            if !state.known.is_empty() {
                state.restart();
            }
            state.own.folder.clone_from(&folder);
        }
        Ok((folder, path, state))
    }

    fn export(&self, identity: &str, cursor: Option<&str>) -> Result<PortExport, PortError> {
        let (dir, path, mut state) = self.open(identity)?;
        sweep(&dir)?;
        self.link(&dir, &mut state);
        let names = names_in(&dir)?;
        let mut left_out = 0;
        let mut items = Vec::new();
        for name in names.iter().filter(|name| name.ends_with(".md")) {
            if name.contains(CONFLICT_MARK) || name == INDEX {
                continue;
            }
            match read_text(&dir.join(name)) {
                Ok(Some(text)) if is_topic(name) && shareable(name, &portable(&text)) => {
                    items.push(topic_item(name, portable(&text)));
                }
                // Deleted since the listing: the next one says so.
                Ok(None) => {}
                Err(FileError::Io) => {
                    return Err(PortError::new("UNREADABLE", "a memory cannot be read"));
                }
                _ => left_out += 1,
            }
        }
        let topics: BTreeSet<String> = items.iter().map(|item| item.key.clone()).collect();
        let index = read_text(&dir.join(INDEX))
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut entries = BTreeSet::new();
        for line in index.lines() {
            let Some(topic) = entry_of(line).filter(|topic| topics.contains(topic)) else {
                continue;
            };
            if state.own.made.get(&topic).is_some_and(|made| made == line)
                || !entries.insert(topic.clone())
            {
                continue;
            }
            if line.len() <= ENTRY_MAX_BYTES && shareable(&topic, line) {
                items.push(entry_item(&topic, line));
            } else {
                left_out += 1;
            }
        }
        let gone = |name: &str| names.binary_search_by(|n| n.as_str().cmp(name)).is_err();
        // Removing a line is a choice of this index; a deleted topic takes its line along.
        state.known.retain(|slot, _| {
            slot.strip_prefix("index/")
                .is_none_or(|topic| entries.contains(topic))
        });
        let settled = state.settle(|copy| gone(&copy.file));
        let of = ExportOf {
            identity,
            machine: &self.machine,
            cursor,
        };
        let export = state.export(&of, items, &settled, |_, key| gone(key));
        save(&path, &state)?;
        Ok(PortExport { export, left_out })
    }

    fn apply(&self, identity: &str, rows: &[AgentMemoryRow]) -> Result<Vec<RowOutcome>, PortError> {
        let (dir, path, mut state) = self.open(identity)?;
        create_dirs(&self.config, &dir)?;
        // Said before anything is written: an apply that is killed still links what it wrote.
        for row in rows {
            if row.id.kind == TOPIC_KIND && !row.deleted && is_topic(&row.id.key) {
                state.own.unlinked.insert(row.id.key.clone());
            }
        }
        save(&path, &state)?;
        let mut outcomes = Vec::with_capacity(rows.len());
        for row in rows {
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
            outcomes.push(outcome);
        }
        self.link(&dir, &mut state);
        save(&path, &state)?;
        Ok(outcomes)
    }

    /// Gives every topic that arrived an index line, unless it has one.
    fn link(&self, dir: &Path, state: &mut State) {
        for topic in std::mem::take(&mut state.own.unlinked) {
            let text = match read_text(&dir.join(&topic)) {
                Ok(Some(text)) => portable(&text),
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
                    with_entry(index, &topic, Some(&made))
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

fn landed(holds: Option<String>, contains: bool) -> RowOutcome {
    RowOutcome::Landed { holds, contains }
}

fn known_of(row: &AgentMemoryRow, same: String) -> Known {
    Known {
        sha: row.content_sha256.clone(),
        same,
        hlc: row.hlc.clone(),
        deleted: row.deleted,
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
    let here = found.as_deref().map(|text| topic_item(key, portable(text)));
    let holds = here.as_ref().map(|item| state.held(item));
    if row.deleted {
        return match (&here, &holds) {
            (None, _) => {
                state.known.insert(slot, known_of(row, String::new()));
                Ok(landed(None, true))
            }
            (Some(_), Some(held)) if *held == row.content_sha256 => {
                swap(&path, found.as_deref(), None)?;
                state.known.insert(slot, known_of(row, String::new()));
                state.own.made.remove(key);
                // A line that stays leads nowhere and is gone with the next edit; the topic is not.
                if edit_index(dir, |index| with_entry(index, key, None)).is_err() {
                    tracing::debug!("the index line of a deleted memory stays");
                }
                Ok(landed(None, true))
            }
            _ => Ok(landed(holds, false)),
        };
    }
    drop_replaced(dir, state, row);
    let same = topic_hash(&portable(&row.content));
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
    let kept = state
        .beside
        .iter()
        .any(|copy| copy.key == *key && copy.sha == row.content_sha256);
    if !kept {
        let file = keep_beside(dir, row)?;
        state.beside.push(Beside {
            kind: TOPIC_KIND.to_owned(),
            key: key.clone(),
            file,
            sha: row.content_sha256.clone(),
            hlc: row.hlc.clone(),
        });
    }
    Ok(landed(holds, false))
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

/// Removes the copies of the topic of `row` that `which` names, unless the owner wrote in them.
fn drop_copies(
    dir: &Path,
    state: &mut State,
    row: &AgentMemoryRow,
    which: impl Fn(&Beside) -> bool,
) {
    state.beside.retain(|copy| {
        if copy.key != row.id.key || !which(copy) {
            return true;
        }
        let path = dir.join(&copy.file);
        let text = match read_text(&path) {
            Ok(Some(text)) if sha256_hex(&text) == copy.sha => text,
            Ok(None) => return false,
            _ => return true,
        };
        swap(&path, Some(&text), None).is_err()
    });
}

/// Writes the version of `row` beside its topic; returns the file name.
fn keep_beside(dir: &Path, row: &AgentMemoryRow) -> Result<String, FileError> {
    let today = time::OffsetDateTime::now_utc().date();
    let machine: String = row
        .origin_machine
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(32)
        .collect();
    let stem = format!(
        "{}{CONFLICT_MARK}{:04}{:02}{:02}-{machine}",
        row.id.key.trim_end_matches(".md"),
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
    let index = read_text(&dir.join(INDEX))?.unwrap_or_default();
    let made = state.own.made.get(topic).cloned();
    // A line made here is nobody's: the peer's takes its place.
    let here = entry_line(&index, topic).filter(|line| made.as_deref() != Some(*line));
    let holds = here.map(|line| state.held(&entry_item(topic, line)));
    if row.deleted {
        return Ok(landed(holds.clone(), holds.is_none()));
    }
    if entry_of(line).as_ref() != Some(topic)
        || line.contains(['\n', '\r'])
        || line.len() > ENTRY_MAX_BYTES
    {
        return Ok(NEVER);
    }
    if here == Some(line) {
        return Ok(landed(holds, true));
    }
    if here.is_some() && holds != row.parent_sha256 {
        // Both describe the same topic; the own line stays.
        return Ok(landed(holds, true));
    }
    let elsewhere = index
        .lines()
        .any(|other| linked_topics(other).len() > 1 && linked_topics(other).contains(topic));
    let names = names_in(dir).map_err(|_| FileError::Io)?;
    if !names.contains(topic) || (here.is_none() && elsewhere) {
        return Ok(landed(holds, false));
    }
    let seen = here.map(str::to_owned).or(made);
    edit_index(dir, |index| match entry_line(index, topic) {
        now if now == seen.as_deref() || now.is_none() => with_entry(index, topic, Some(line)),
        _ => index.to_owned(),
    })?;
    let index = read_text(&dir.join(INDEX))?.unwrap_or_default();
    if entry_line(&index, topic) != Some(line) {
        return Ok(RETRY);
    }
    state.own.made.remove(topic);
    state
        .known
        .insert(slot(INDEX_KIND, topic), known_of(row, sha256_hex(line)));
    Ok(landed(Some(row.content_sha256.clone()), true))
}

#[cfg(test)]
#[path = "agent_memory_claude_tests.rs"]
pub(super) mod tests;
