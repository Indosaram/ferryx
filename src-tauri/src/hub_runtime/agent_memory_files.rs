//! What the adapters of harnesses that keep their memory in plain files share: the state that says
//! what is synced, the rows of an export, and reads and writes that follow no link and undo no
//! edit.
//!
//! The state of a memory is in Ferryx's own data directory, never beside the harness's files. It
//! holds hashes, names and times, no content. Losing it exports everything again.
//!
//! A missing file is not a deletion ([`SyncState::look`]). It counts as one only when single files
//! went from a folder that otherwise went on living:
//!
//! - the folder is the same directory as at the last export, by its inode (or file index) and
//!   creation time. Where a platform has no such identity, no deletion leaves this machine;
//! - at least half of the memories known to the sync are still there. So the last one of a folder
//!   is not deleted elsewhere either: that cannot be told from a cleared folder. Copies of other
//!   versions do not count: the owner is told to remove those;
//! - two looks in a row miss the file, so a folder that is being cleared is not seen halfway.
//!
//! Everything else starts the view over: nothing is deleted or settled, the store forgets what this
//! machine held (`AgentExport::restarted`), and what the group has comes back. A memory that is
//! still in its very file is known all the same, so an edit of it follows the version it changed.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ferryx_hub::supervisor::memory_import::looks_like_secret;
use ferryx_hub::sync::{
    AgentExport, AgentMemoryKey, AgentMemoryRow, Ancestor, AGENT_ROW_MAX_BYTES,
};
use ferryx_hub::usage::sha256_hex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::agent_memory::PortError;

/// A peer's clock moves this machine's by at most this much.
const MAX_CLOCK_LEAD_MS: u64 = 5 * 60 * 1000;
/// Settled versions an exported row names at most.
const MAX_MERGED: usize = 20;
/// The part of a file name that marks a version kept beside a memory.
pub(super) const CONFLICT_MARK: &str = ".sync-conflict-";
const TEMP_PREFIX: &str = ".ferryx-sync-";

/// Runs blocking file work of a port off the async threads.
pub(super) async fn blocking<P: Send + Sync + 'static, T: Send + 'static>(
    port: &Arc<P>,
    work: impl FnOnce(&P) -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    let port = Arc::clone(port);
    crate::ipc::run_blocking(move || Ok(work(&port)))
        .await
        .map_err(|error| PortError::new("INTERNAL", error.message))?
}

/// The folder `key` names when it is absolute, else `name` in the home directory.
pub(super) fn config_dir(home: &Path, key: &str, name: &str) -> PathBuf {
    ferryx_hub::hub_env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(name))
}

/// The text of a memory as it is synced: line endings are the machine's, not the memory's.
pub(super) fn portable(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Whether `name` is a Markdown file every platform can hold.
pub(super) fn portable_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    !reserved
        && name.len() <= 200
        && name.len() > ".md".len()
        && name.ends_with(".md")
        && !name.starts_with(['.', ' '])
        && !name.contains(|c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c))
}

/// Whether a memory may leave or enter this machine.
pub(super) fn shareable(key: &str, content: &str) -> bool {
    content.len() <= AGENT_ROW_MAX_BYTES && !looks_like_secret(content) && !looks_like_secret(key)
}

/// Whether `path` is a directory. A link is an error: what it points at is not the harness's.
pub(super) fn real_dir(path: &Path) -> Result<bool, PortError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(PortError::new(
            "UNSUPPORTED_PATH",
            "the memory folder is a link or a file",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(unreadable(&error)),
    }
}

pub(super) fn unreadable(error: &std::io::Error) -> PortError {
    PortError::new(
        "UNREADABLE",
        format!("the memory folder cannot be read: {}", error.kind()),
    )
}

/// Creates `dir` below `base`, which exists, one real directory at a time.
pub(super) fn create_dirs(base: &Path, dir: &Path) -> Result<(), PortError> {
    let mut path = base.to_owned();
    for part in dir.strip_prefix(base).unwrap_or(dir).components() {
        path.push(part);
        if !real_dir(&path)? {
            match std::fs::create_dir(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(unreadable(&error));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// The names in `dir`; none when it does not exist.
pub(super) fn names_in(dir: &Path) -> Result<Vec<String>, PortError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(unreadable(&error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        // Half a listing would read as deleted memories.
        let entry = entry.map_err(|error| unreadable(&error))?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// Changes whenever a file in one of `dirs` was added, removed or written.
pub(super) fn listing_version(dirs: &[&Path]) -> Result<String, PortError> {
    let mut listing = String::new();
    for dir in dirs {
        for name in names_in(dir)? {
            if name.starts_with(TEMP_PREFIX) {
                continue;
            }
            let stamp = std::fs::symlink_metadata(dir.join(&name)).ok().map(|m| {
                let at = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
                Some((m.len(), at.as_nanos()))
            });
            listing.push_str(&format!("{name}\0{stamp:?}\n"));
        }
        listing.push('\n');
    }
    Ok(sha256_hex(&listing))
}

/// The folder a harness keeps memories in, as one look found it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Folder {
    pub path: PathBuf,
    /// Another one when the folder was removed and created again. Empty when there is none or the
    /// platform does not tell.
    pub id: String,
}

impl Folder {
    pub(super) fn at(path: &Path) -> Result<Self, PortError> {
        let id = if real_dir(path)? {
            file_id(path)
        } else {
            None
        };
        Ok(Self {
            path: path.to_owned(),
            id: id.unwrap_or_default(),
        })
    }

    /// What the owner should know of a folder without an identity.
    pub(super) fn problem(&self) -> Option<&'static str> {
        (self.path.is_dir() && self.id.is_empty())
            .then_some("DELETIONS_STAY: this disk does not tell a deletion from a cleared folder")
    }
}

/// An inode alone is given to the next directory again, and Windows gives a directory of the same
/// name the old creation time. The device is left out: it changes when a disk is mounted again.
pub(super) fn file_id(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    let created = metadata.created().ok()?.duration_since(UNIX_EPOCH).ok()?;
    let (_, index) = crate::remote::reference_chat::watch::file_identity(&metadata, path)?;
    Some(format!("{index}-{}", created.as_nanos()))
}

/// Why a file was not read or written. The memory is refused and offered again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileError {
    /// A link, a directory, no text or too large.
    Unfit,
    /// It is not what it was when it was looked at.
    Changed,
    Io,
}

impl From<std::io::Error> for FileError {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            Self::Changed
        } else {
            Self::Io
        }
    }
}

/// The text of the regular file `path`; `None` when there is none.
pub(super) fn read_text(path: &Path) -> Result<Option<String>, FileError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= 4 * AGENT_ROW_MAX_BYTES as u64 => {}
        Ok(_) => return Err(FileError::Unfit),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(FileError::Io),
    }
    let bytes = std::fs::read(path).map_err(|_| FileError::Io)?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| FileError::Unfit)
}

/// `text` in a file of its own next to `path`, for a rename onto it.
fn temp_beside(path: &Path, text: &str) -> Result<tempfile::NamedTempFile, FileError> {
    let mut temp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(path.parent().ok_or(FileError::Io)?)?;
    temp.write_all(text.as_bytes())?;
    temp.as_file().sync_all()?;
    Ok(temp)
}

/// Puts `text` (or nothing) in place of `found`, the text the caller saw. A file that changed since
/// is left alone. A reader sees the old text or the new one.
pub(super) fn swap(path: &Path, found: Option<&str>, text: Option<&str>) -> Result<(), FileError> {
    let unchanged = || match read_text(path)?.as_deref() == found {
        true => Ok(()),
        false => Err(FileError::Changed),
    };
    let Some(text) = text else {
        unchanged()?;
        if found.is_some() {
            std::fs::remove_file(path)?;
        }
        return Ok(());
    };
    let temp = temp_beside(path, text)?;
    #[cfg(unix)]
    if let (Some(_), Ok(metadata)) = (found, std::fs::symlink_metadata(path)) {
        std::fs::set_permissions(temp.path(), metadata.permissions())?;
    }
    if found.is_none() {
        temp.persist_noclobber(path).map_err(|error| error.error)?;
    } else {
        unchanged()?;
        temp.persist(path).map_err(|error| error.error)?;
    }
    Ok(())
}

/// Removes what a write that was killed left in `dir`.
pub(super) fn sweep(dir: &Path) -> Result<(), PortError> {
    for name in names_in(dir)? {
        if name.starts_with(TEMP_PREFIX) {
            if let Err(error) = std::fs::remove_file(dir.join(name)) {
                tracing::debug!(kind = %error.kind(), "a leftover of a memory write stays");
            }
        }
    }
    Ok(())
}

/// What an adapter remembers in `path`; nothing when that is missing or damaged.
pub(super) fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(kind = %error.kind(), "the memory sync state cannot be read; everything is exported again");
            }
            return T::default();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|_| {
        tracing::warn!("the memory sync state is damaged; everything is exported again");
        T::default()
    })
}

pub(super) fn save<T: Serialize>(path: &Path, state: &T) -> Result<(), PortError> {
    let failed = || PortError::new("STORAGE", "the memory sync state could not be written");
    let text = serde_json::to_string(state).map_err(|_| failed())?;
    let dir = path.parent().ok_or_else(failed)?;
    std::fs::create_dir_all(dir).map_err(|_| failed())?;
    let temp = temp_beside(path, &text).map_err(|_| failed())?;
    temp.persist(path).map_err(|_| failed())?;
    Ok(())
}

/// A version this machine last had in common with the group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Known {
    /// The hash the store knows it by.
    pub sha: String,
    /// The hash of what counts as its content; see [`Item::same`].
    pub same: String,
    pub hlc: String,
    #[serde(default)]
    pub deleted: bool,
    /// The file it was in at the last export; see [`file_id`].
    #[serde(default)]
    pub file: Option<String>,
}

/// A peer's version that was kept beside the memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Beside {
    pub kind: String,
    pub key: String,
    /// The file name of the copy.
    pub file: String,
    pub sha: String,
    pub hlc: String,
}

/// What one memory of a harness has in common with the group; `X` is the adapter's own part.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct SyncState<X> {
    /// Names what this state knows; another one after every start over. Part of the cursor.
    view: String,
    /// Where the memories were at the last look.
    pub folder: Folder,
    /// Files the last look missed for the first time.
    missing: BTreeSet<String>,
    /// Counts the exports that changed something; part of the cursor.
    generation: u64,
    clock_ms: u64,
    clock_count: u32,
    /// By `<kind>/<key>`.
    pub known: BTreeMap<String, Known>,
    #[serde(default)]
    pub beside: Vec<Beside>,
    /// Versions the owner settled, by `<kind>/<key>`.
    #[serde(default)]
    merged: BTreeMap<String, Vec<Ancestor>>,
    /// Memories whose settled versions no export named yet, by `<kind>/<key>`.
    #[serde(default)]
    unsaid: BTreeSet<String>,
    #[serde(default)]
    pub own: X,
}

pub(super) fn slot(kind: &str, key: &str) -> String {
    format!("{kind}/{key}")
}

/// One memory the harness has now.
pub(super) struct Item {
    pub kind: &'static str,
    pub key: String,
    pub text: String,
    /// The hash of the part of the text whose change makes a new version.
    pub same: String,
    /// The file it is in, taken before the text was read; see [`file_id`].
    pub file: Option<String>,
}

/// Where an export comes from and what it covers.
pub(super) struct ExportOf<'a> {
    pub identity: &'a str,
    pub machine: &'a str,
    pub cursor: Option<&'a str>,
}

impl<X> SyncState<X> {
    /// The files of the live memories this state knows whose slot starts with `prefix`.
    pub(super) fn files(&self, prefix: &str) -> BTreeSet<String> {
        let live = self.known.iter().filter(|(_, known)| !known.deleted);
        live.filter_map(|(slot, _)| slot.strip_prefix(prefix))
            .map(str::to_owned)
            .collect()
    }

    /// Whether `folder` with `names` in it is not the one of the last look any more, which had the
    /// memories `live` and the copies beside them; see the module docs.
    fn is_another(&self, folder: &Folder, names: &[String], live: &BTreeSet<String>) -> bool {
        if self.folder.path != folder.path {
            return !self.folder.path.as_os_str().is_empty();
        }
        let gone = live.iter().filter(|name| !names.contains(name)).count();
        let copy_gone = || self.beside.iter().any(|copy| !names.contains(&copy.file));
        !(live.is_empty() && self.beside.is_empty())
            && (self.folder.id != folder.id
                || (folder.id.is_empty() && (gone > 0 || copy_gone()))
                || 2 * gone > live.len())
    }

    /// Takes in what is in `folder` now. Returns the memories of `live` and the copies that were
    /// deleted, or `None` when the view started over. `file_of` tells which file a slot is in now.
    pub(super) fn look(
        &mut self,
        folder: Folder,
        names: &[String],
        live: &BTreeSet<String>,
        file_of: impl Fn(&str) -> Option<String>,
    ) -> Option<BTreeSet<String>> {
        let another = self.is_another(&folder, names, live);
        let same_folder = !folder.id.is_empty() && self.folder == folder;
        self.folder = folder;
        if another || self.view.is_empty() {
            // Written anew it may be another memory under the old name.
            self.known.retain(|slot, known| {
                same_folder
                    && !known.deleted
                    && known.file.is_some()
                    && known.file == file_of(slot)
            });
            self.beside.clear();
            self.merged.clear();
            self.unsaid.clear();
            self.missing.clear();
            self.view = uuid::Uuid::new_v4().simple().to_string();
            return None;
        }
        let copies = self.beside.iter().map(|copy| &copy.file);
        let gone = live
            .iter()
            .chain(copies)
            .filter(|name| !names.contains(name));
        let (deleted, missing) = gone.cloned().partition(|name| self.missing.contains(name));
        self.missing = missing;
        Some(deleted)
    }

    /// Whether a file is missing that the next look has to decide about.
    pub(super) fn is_waiting(&self) -> bool {
        !self.missing.is_empty()
    }

    /// Before peers' memories are written to `folder`: an error when it is another one or was
    /// cleared since the last look, which the next one has to take in first.
    pub(super) fn check_same(
        &self,
        folder: &Folder,
        names: &[String],
        live: &BTreeSet<String>,
    ) -> Result<(), PortError> {
        if self.is_another(folder, names, live) {
            return Err(PortError::new(
                "CHANGED",
                "the memory folder was replaced or cleared just now",
            ));
        }
        Ok(())
    }

    fn cursor(&self) -> String {
        format!("{}.{}", self.view, self.generation)
    }

    fn tick(&mut self, machine: &str) -> String {
        let now = now_ms();
        if now > self.clock_ms {
            (self.clock_ms, self.clock_count) = (now, 0);
        } else if self.clock_count < 999_999 {
            self.clock_count += 1;
        } else {
            (self.clock_ms, self.clock_count) = (self.clock_ms + 1, 0);
        }
        format!("{:013}.{:06}.{machine}", self.clock_ms, self.clock_count)
    }

    /// Later versions from here compare greater than `hlc`.
    pub(super) fn observe(&mut self, hlc: &str) {
        let mut parts = hlc.splitn(3, '.');
        let mut next = || parts.next()?.parse::<u64>().ok();
        let (Some(ms), Some(count)) = (next(), next()) else {
            return;
        };
        let count = u32::try_from(count).unwrap_or(999_999).min(999_999);
        if ms <= now_ms() + MAX_CLOCK_LEAD_MS && (ms, count) > (self.clock_ms, self.clock_count) {
            (self.clock_ms, self.clock_count) = (ms, count);
        }
    }

    /// The hash the store knows `item` by: a change that makes no new version has none of its own.
    pub(super) fn held(&self, item: &Item) -> String {
        match self.known.get(&slot(item.kind, &item.key)) {
            Some(known) if !known.deleted && known.same == item.same => known.sha.clone(),
            _ => sha256_hex(&item.text),
        }
    }

    pub(super) fn settled(&self, row: &AgentMemoryRow) -> bool {
        self.merged
            .get(&slot(&row.id.kind, &row.id.key))
            .is_some_and(|versions| {
                versions
                    .iter()
                    .any(|v| v.content_sha256 == row.content_sha256 && v.hlc >= row.hlc)
            })
    }

    /// The owner removed copies: the versions in them are settled by what the memory is now, which
    /// the next export of it says.
    pub(super) fn settle(&mut self, gone: impl Fn(&Beside) -> bool) {
        let (settled, open) = std::mem::take(&mut self.beside)
            .into_iter()
            .partition::<Vec<_>, _>(gone);
        self.beside = open;
        for copy in settled {
            let slot = slot(&copy.kind, &copy.key);
            let versions = self.merged.entry(slot.clone()).or_default();
            versions.push(Ancestor {
                content_sha256: copy.sha,
                deleted: false,
                hlc: copy.hlc,
            });
            versions.drain(..versions.len().saturating_sub(MAX_MERGED));
            self.unsaid.insert(slot);
        }
    }

    /// Whether the memory `slot` has settled versions that no export named yet.
    pub(super) fn settles(&self, slot: &str) -> bool {
        self.unsaid.contains(slot)
    }

    /// The rows of an export: every item that is a new version, all of them when the cursor is not
    /// the last one given out, and a tombstone for each known memory `gone` says was deleted. A
    /// cursor of another view tells the store that this one started over.
    pub(super) fn export(
        &mut self,
        of: &ExportOf<'_>,
        items: Vec<Item>,
        gone: impl Fn(&str, &str) -> bool,
    ) -> AgentExport {
        let full = of.cursor != Some(self.cursor().as_str());
        let restarted = of.cursor.is_some_and(|cursor| {
            cursor.split_once('.').map(|(view, _)| view) != Some(self.view.as_str())
        });
        let mut rows = Vec::new();
        let mut present = BTreeSet::new();
        for item in items {
            let slot = slot(item.kind, &item.key);
            present.insert(slot.clone());
            let known = self.known.get(&slot).cloned();
            let changed = known
                .as_ref()
                .is_none_or(|known| known.deleted || known.same != item.same);
            let settles = self.unsaid.remove(&slot);
            // A row that goes out anyway takes along what makes no version by itself.
            let sha = sha256_hex(&item.text);
            if !(changed || settles || full) {
                if let Some(known) = self.known.get_mut(&slot) {
                    known.file = item.file;
                }
                continue;
            }
            let moved = known
                .as_ref()
                .is_none_or(|known| changed || known.sha != sha);
            let hlc = match &known {
                Some(known) if !moved && !settles => known.hlc.clone(),
                _ => self.tick(of.machine),
            };
            self.known.insert(
                slot.clone(),
                Known {
                    sha: sha.clone(),
                    same: item.same,
                    hlc: hlc.clone(),
                    deleted: false,
                    file: item.file,
                },
            );
            rows.push(AgentMemoryRow {
                content: item.text,
                parent_sha256: known.filter(|k| moved && !k.deleted).map(|k| k.sha),
                ..self.row(of, item.kind, &item.key, sha, hlc)
            });
        }
        let absent: Vec<String> = self
            .known
            .keys()
            .filter(|slot| !present.contains(*slot))
            .cloned()
            .collect();
        for slot in absent {
            let (Some((kind, key)), Some(mut known)) =
                (slot.split_once('/'), self.known.get(&slot).cloned())
            else {
                continue;
            };
            if !known.deleted && !gone(kind, key) {
                continue;
            }
            let settles = self.unsaid.remove(&slot);
            if known.deleted && !full && !settles {
                continue;
            }
            if !known.deleted || settles {
                known.deleted = true;
                known.hlc = self.tick(of.machine);
                self.known.insert(slot.clone(), known.clone());
            }
            rows.push(AgentMemoryRow {
                parent_sha256: Some(known.sha.clone()),
                deleted: true,
                ..self.row(of, kind, key, known.sha, known.hlc)
            });
        }
        if !rows.is_empty() || full {
            self.generation += 1;
        }
        AgentExport {
            cursor: self.cursor(),
            rows,
            restarted,
            ..AgentExport::default()
        }
    }

    /// A row without content that names the versions the owner settled.
    fn row(
        &self,
        of: &ExportOf<'_>,
        kind: &str,
        key: &str,
        content_sha256: String,
        hlc: String,
    ) -> AgentMemoryRow {
        let settled = self.merged.get(&slot(kind, key));
        AgentMemoryRow {
            id: AgentMemoryKey {
                identity_key: of.identity.to_owned(),
                kind: kind.to_owned(),
                key: key.to_owned(),
            },
            content: String::new(),
            content_sha256,
            parent_sha256: None,
            deleted: false,
            origin_machine: of.machine.to_owned(),
            hlc,
            supersedes: settled.cloned().unwrap_or_default(),
            revision: 0,
        }
    }
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |at| u64::try_from(at.as_millis()).unwrap_or(u64::MAX))
}
