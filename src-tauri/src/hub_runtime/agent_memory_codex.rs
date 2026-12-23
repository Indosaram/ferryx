//! Codex's side of agent memory sync. Codex keeps one memory for all projects in
//! `$CODEX_HOME/memories` and writes the consolidated files there itself, so it has one identity per
//! bot group, and nothing of a peer goes into a file Codex owns.
//!
//! - Out go the notes the owner or Codex added on this machine (`extensions/ad_hoc/notes`) and the
//!   summaries of its sessions (`rollout_summaries`). Codex writes a summary only from a rollout of
//!   its own thread database, so it is this machine's knowledge. A summary that disappears was
//!   pruned by Codex; that deletes nothing elsewhere. One of a session that went on replaces the
//!   older one, whatever Codex names it now.
//! - In come notes: what a peer has is written as a new ad-hoc note, the input Codex documents for
//!   others. Its next consolidation takes it up.
//! - Every note written here is in a ledger and is never exported, and neither is a consolidated
//!   file: what came from a peer goes nowhere from here.
//! - The key of a row starts with the machine it came from, so only that machine writes new
//!   versions of it. One that does not follow the version here is written as a note of its own.
//! - Only a note this sync wrote, and that nobody edited, is ever replaced or removed.
//! - When Codex's memory was cleared, the peers' notes come back, and so do this machine's own.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::harness::HarnessKind;
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::sync::{AgentMemoryRow, RowOutcome};
use ferryx_hub::usage::sha256_hex;
use serde::{Deserialize, Serialize};

use super::agent_memory::{AgentMemoryPort, PortError, PortExport, PortIdentities, PortIdentity};
use super::agent_memory_files::{
    blocking, config_dir, create_dirs, file_id, listing_version, load, names_in, portable, portable_name,
    read_text, real_dir, save, shareable, slot, swap, sweep, ExportOf, FileError, Folder, Item,
    Known, SyncState,
};

/// The one identity; which group's it is, the store says.
const IDENTITY: &str = "codex";
const NOTE_KIND: &str = "note";
const SUMMARY_KIND: &str = "summary";
/// Most characters of a note's slug taken from the memory it came from.
const SLUG_MAX: usize = 60;
const RETRY: RowOutcome = RowOutcome::Refused { permanent: false };
const NEVER: RowOutcome = RowOutcome::Refused { permanent: true };

/// A note this sync wrote.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Written {
    /// Empty when the same text is here already or the owner removed the note.
    name: String,
    sha: String,
    hlc: String,
    #[serde(default)]
    deleted: bool,
    /// The owner removed the note.
    #[serde(default)]
    removed: bool,
}

/// The adapter's part of the state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Ledger {
    /// By `<kind>/<key>` of the row.
    notes: BTreeMap<String, Written>,
    /// Every note name ever written here, also of notes that were edited or replaced since.
    names: BTreeSet<String>,
}

type State = SyncState<Ledger>;

pub(super) struct CodexPort(Arc<Files>);

struct Files {
    /// `$CODEX_HOME` or `~/.codex`.
    home: PathBuf,
    states: PathBuf,
    machine: String,
}

impl CodexPort {
    pub(super) fn new(home: &Path, states: &Path, machine: &str) -> Self {
        Self::at(config_dir(home, "CODEX_HOME", ".codex"), states, machine)
    }

    pub(super) fn at(home: PathBuf, states: &Path, machine: &str) -> Self {
        Self(Arc::new(Files {
            home,
            states: states.to_owned(),
            machine: machine.to_owned(),
        }))
    }
}

#[async_trait]
impl AgentMemoryPort for CodexPort {
    fn harness(&self) -> &'static str {
        HarnessKind::Codex.as_str()
    }

    async fn status(&self) -> Result<(), PortError> {
        blocking(&self.0, Files::check).await
    }

    async fn identities(&self, _group: &SupervisorId) -> Result<PortIdentities, PortError> {
        blocking(&self.0, Files::identities).await
    }

    async fn export(&self, _identity: &str, cursor: Option<&str>) -> Result<PortExport, PortError> {
        let cursor = cursor.map(str::to_owned);
        blocking(&self.0, move |files| files.export(cursor.as_deref())).await
    }

    async fn apply(
        &self,
        _identity: &str,
        rows: &[AgentMemoryRow],
    ) -> Result<Vec<RowOutcome>, PortError> {
        let rows = rows.to_vec();
        blocking(&self.0, move |files| files.apply(&rows)).await
    }
}

/// The header fields of a session summary that mean something on its own machine only.
const LOCAL_FIELDS: [&str; 4] = ["thread_id", "rollout_path", "cwd", "git_branch"];

/// A session summary without [`LOCAL_FIELDS`].
fn portable_summary(text: &str) -> String {
    let mut header = true;
    portable(text)
        .split_inclusive('\n')
        .filter(|line| {
            header &= !line.trim().is_empty();
            let field = line.split(':').next().unwrap_or_default();
            !(header && LOCAL_FIELDS.contains(&field))
        })
        .collect()
}

/// The `YYYY-MM-DDTHH-MM-SS` a note or summary name starts with.
fn name_time(name: &str) -> Option<&str> {
    let time = name.get(..19)?;
    let shaped = time
        .bytes()
        .zip(b"0000-00-00T00-00-00")
        .all(|(b, shape)| match shape {
            b'0' => b.is_ascii_digit(),
            shape => b == *shape,
        });
    (shaped && name[19..].starts_with('-')).then_some(time)
}

/// What the summaries of one session are known by. Codex names the file by the session's start, four
/// characters of its id and a title that may change when the session goes on.
fn summary_key(name: &str) -> String {
    let session = name.get(..24).filter(|session| {
        name_time(name).is_some()
            && session[20..].bytes().all(|b| b.is_ascii_alphanumeric())
            && name[24..].starts_with(['-', '.'])
    });
    session.map_or_else(|| name.to_owned(), |session| format!("{session}.md"))
}

/// The time of an hlc in the form of a note name.
fn hlc_time(hlc: &str) -> Option<String> {
    let ms: i64 = hlc.split('.').next()?.parse().ok()?;
    let at = time::OffsetDateTime::from_unix_timestamp(ms / 1000).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}-{:02}-{:02}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    ))
}

/// The hash a note name ends with.
fn name_hash(content: &str) -> String {
    sha256_hex(content)[..12].to_owned()
}

/// The note `row` is written as, by Codex's rule for note names. The same row has the same name
/// everywhere, and another content another one.
fn note_name(row: &AgentMemoryRow) -> Option<String> {
    let name = row.id.key.rsplit('/').next()?;
    let (time, rest) = match name_time(name) {
        Some(time) => (time.to_owned(), &name[20..]),
        None => (hlc_time(&row.hlc)?, name),
    };
    let mut slug = String::new();
    for c in rest.trim_end_matches(".md").chars() {
        match c.to_ascii_lowercase() {
            c if c.is_ascii_lowercase() || c.is_ascii_digit() => slug.push(c),
            _ if !slug.is_empty() && !slug.ends_with('-') => slug.push('-'),
            _ => {}
        }
        if slug.len() >= SLUG_MAX {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    let hash = name_hash(&row.content);
    Some(match slug {
        "" => format!("{time}-{hash}.md"),
        slug => format!("{time}-{slug}-{hash}.md"),
    })
}

/// Whether the file is a note of this sync by its name alone, for a ledger that was lost.
fn is_synced(name: &str, text: &str) -> bool {
    let stem = name.trim_end_matches(".md");
    name_time(name).is_some() && stem.ends_with(&format!("-{}", name_hash(text)))
}

impl Files {
    fn root(&self) -> PathBuf {
        self.home.join("memories")
    }

    fn notes(&self) -> PathBuf {
        self.root().join("extensions").join("ad_hoc").join("notes")
    }

    fn summaries(&self) -> PathBuf {
        self.root().join("rollout_summaries")
    }

    /// One, whichever home Codex has: a change of it has to be seen as one.
    fn state_path(&self) -> PathBuf {
        self.states.join("codex.json")
    }

    /// The note files `state` knows: this machine's own and those written here.
    fn tracked(&self, state: &State) -> BTreeSet<String> {
        let mut files = state.files(&slot(NOTE_KIND, &format!("{}/", self.machine)));
        let written = state.own.notes.values();
        files.extend(
            written
                .filter(|note| !note.deleted && !note.name.is_empty())
                .map(|note| note.name.clone()),
        );
        files
    }

    fn check(&self) -> Result<(), PortError> {
        if !self.home.is_dir() {
            return Err(PortError::new("NOT_INSTALLED", "Codex is not here"));
        }
        if !real_dir(&self.root())? {
            return Err(PortError::new("NO_MEMORY", "Codex keeps no memory here"));
        }
        // On the way to the files as well: nothing is followed out of the memory folder.
        for dir in [
            self.root().join("extensions"),
            self.root().join("extensions").join("ad_hoc"),
            self.notes(),
            self.summaries(),
        ] {
            real_dir(&dir)?;
        }
        Ok(())
    }

    fn identities(&self) -> Result<PortIdentities, PortError> {
        self.check()?;
        let dirs = [self.notes(), self.summaries()];
        let version = listing_version(&[&dirs[0], &dirs[1]])?;
        let folder = Folder::at(&dirs[0])?;
        // A missing note is looked for once more.
        let waiting = load::<State>(&self.state_path()).is_waiting();
        Ok(PortIdentities {
            identities: vec![PortIdentity {
                key: IDENTITY.to_owned(),
                version: (!waiting).then(|| format!("{version} {}", folder.id)),
                watch: dirs.into_iter().filter(|dir| dir.is_dir()).collect(),
            }],
            unreadable: folder
                .problem()
                .map(|problem| (IDENTITY.to_owned(), problem.to_owned()))
                .into_iter()
                .collect(),
        })
    }

    /// The notes and summaries of this machine that may be shared, and how many are not. An item's
    /// key is a file name here.
    fn own_items(&self, state: &State) -> Result<(Vec<Item>, usize), PortError> {
        let mut items: Vec<Item> = Vec::new();
        let mut left_out = 0;
        // Of the last summary: Codex may still have an older one of the same session.
        let mut written = None;
        for (kind, dir) in [(NOTE_KIND, self.notes()), (SUMMARY_KIND, self.summaries())] {
            for name in names_in(&dir)? {
                if !name.ends_with(".md") || state.own.names.contains(&name) {
                    continue;
                }
                let file = file_id(&dir.join(&name));
                let text = match read_text(&dir.join(&name)) {
                    Ok(Some(text)) => text,
                    Ok(None) => continue,
                    Err(FileError::Io) => {
                        return Err(PortError::new("UNREADABLE", "a memory cannot be read"));
                    }
                    Err(_) => {
                        left_out += 1;
                        continue;
                    }
                };
                if kind == NOTE_KIND && is_synced(&name, &text) {
                    continue;
                }
                let text = if kind == SUMMARY_KIND {
                    portable_summary(&text)
                } else {
                    portable(&text)
                };
                if text.trim().is_empty() {
                    continue;
                }
                if !portable_name(&name) || !shareable(&name, &text) {
                    left_out += 1;
                    continue;
                }
                let known_by = match kind {
                    SUMMARY_KIND => summary_key(&name),
                    _ => name.clone(),
                };
                let key = format!("{}/{known_by}", self.machine);
                let modified = std::fs::symlink_metadata(dir.join(&name))
                    .and_then(|metadata| metadata.modified())
                    .ok();
                if items
                    .last()
                    .is_some_and(|last| last.kind == kind && last.key == key)
                {
                    if modified < written {
                        continue;
                    }
                    items.pop();
                }
                written = modified;
                items.push(Item {
                    kind,
                    key,
                    same: sha256_hex(&text),
                    text,
                    file,
                });
            }
        }
        Ok((items, left_out))
    }

    fn export(&self, cursor: Option<&str>) -> Result<PortExport, PortError> {
        let path = self.state_path();
        let mut state = load::<State>(&path);
        let notes = self.notes();
        let folder = Folder::at(&notes)?;
        sweep(&notes)?;
        let names = names_in(&notes)?;
        let tracked = self.tracked(&state);
        let own_note = format!("{NOTE_KIND}/{}/", self.machine);
        let same_place = state.folder.path == folder.path;
        let deleted = state.look(folder, &names, &tracked, |slot| {
            file_id(&notes.join(slot.strip_prefix(&own_note)?))
        });
        let deleted = deleted.unwrap_or_else(|| {
            // They are offered again, but for those the owner removed before. The names stay: what
            // is still here is no memory of this machine.
            state
                .own
                .notes
                .retain(|_, note| note.removed && same_place);
            BTreeSet::new()
        });
        // A peer's note the owner removed stays away.
        for note in state.own.notes.values_mut() {
            if deleted.contains(&note.name) {
                note.name.clear();
                note.removed = true;
            }
        }
        let (items, left_out) = self.own_items(&state)?;
        let gone = |kind: &str, key: &str| {
            kind == NOTE_KIND
                && key
                    .strip_prefix(&self.machine)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .is_some_and(|name| deleted.contains(name))
        };
        let of = ExportOf {
            identity: IDENTITY,
            machine: &self.machine,
            cursor,
        };
        let export = state.export(&of, items, gone);
        save(&path, &state)?;
        Ok(PortExport { export, left_out })
    }

    fn apply(&self, rows: &[AgentMemoryRow]) -> Result<Vec<RowOutcome>, PortError> {
        self.check()?;
        let path = self.state_path();
        let mut state = load::<State>(&path);
        let notes = self.notes();
        state.check_same(
            &Folder::at(&notes)?,
            &names_in(&notes)?,
            &self.tracked(&state),
        )?;
        create_dirs(&self.root(), &notes)?;
        state.folder = Folder::at(&notes)?;
        let own: BTreeMap<String, String> = self
            .own_items(&state)?
            .0
            .into_iter()
            .map(|item| (sha256_hex(&item.text), slot(item.kind, &item.key)))
            .collect();
        // In the ledger before they are written: an apply that is killed must not leave a note
        // that would then pass for the owner's.
        state.own.names.extend(rows.iter().filter_map(note_name));
        save(&path, &state)?;
        let mut outcomes = Vec::with_capacity(rows.len());
        for row in rows {
            state.observe(&row.hlc);
            outcomes.push(
                self.apply_row(&notes, &mut state, &own, row)
                    .unwrap_or(RETRY),
            );
        }
        save(&path, &state)?;
        Ok(outcomes)
    }

    fn apply_row(
        &self,
        notes: &Path,
        state: &mut State,
        own: &BTreeMap<String, String>,
        row: &AgentMemoryRow,
    ) -> Result<RowOutcome, FileError> {
        let landed = |holds: Option<&String>, contains| {
            Ok(RowOutcome::Landed {
                holds: holds.cloned(),
                contains,
            })
        };
        let slot = slot(&row.id.kind, &row.id.key);
        let own_name = row
            .id
            .key
            .strip_prefix(&self.machine)
            .and_then(|rest| rest.strip_prefix('/'));
        if let Some(name) = own_name {
            let here = own.iter().find(|(_, at)| **at == slot).map(|(sha, _)| sha);
            if here.is_none() && !row.deleted && row.id.kind == NOTE_KIND {
                match state.known.get(&slot) {
                    // Deleted since the last export, which has to say so first.
                    Some(known) if !known.deleted => return Ok(RETRY),
                    Some(_) => return landed(None, false),
                    None => return restore(notes, state, slot, name, row),
                }
            }
            // A summary is Codex's to write; one it pruned stays with the peers.
            let contains = match here {
                Some(sha) => !row.deleted && *sha == row.content_sha256,
                None => row.deleted,
            };
            return landed(here, contains);
        }
        let old = state.own.notes.get(&slot).cloned();
        let live = old.as_ref().filter(|old| !old.deleted);
        if row.deleted {
            if let Some(old) = live {
                if old.hlc > row.hlc {
                    return landed(Some(&old.sha), true);
                }
                if old.sha != row.content_sha256 {
                    return landed(Some(&old.sha), false);
                }
                release(notes, state, &slot, old)?;
            }
            state.own.notes.insert(
                slot,
                Written {
                    name: old.map(|old| old.name).unwrap_or_default(),
                    sha: row.content_sha256.clone(),
                    hlc: row.hlc.clone(),
                    deleted: true,
                    removed: false,
                },
            );
            return landed(None, true);
        }
        let known_kind = matches!(row.id.kind.as_str(), NOTE_KIND | SUMMARY_KIND);
        let Some(name) = note_name(row).filter(|_| {
            known_kind && !row.content.trim().is_empty() && shareable(&row.id.key, &row.content)
        }) else {
            return Ok(NEVER);
        };
        // Already applied, or deleted since. A note the owner removed stays away.
        let applied = |old: &Written| match old.deleted {
            true => old.hlc >= row.hlc,
            false => old.sha == row.content_sha256,
        };
        if old.as_ref().is_some_and(applied) {
            return landed(live.map(|old| &old.sha), true);
        }
        // The same text from a copied Codex folder or another machine is here once.
        let elsewhere = own.contains_key(&row.content_sha256)
            || state.own.notes.iter().any(|(other, note)| {
                *other != slot && !note.deleted && note.sha == row.content_sha256
            });
        if !elsewhere {
            let path = notes.join(&name);
            match swap(&path, None, Some(&row.content)) {
                // Written earlier: the name ends with the hash of this text. What the owner made of
                // the note since stays.
                Err(FileError::Changed) => {}
                done => done?,
            }
        }
        if let Some(old) = live {
            if row.parent_sha256.as_ref() != Some(&old.sha) {
                // It does not come after the one here: both stay.
                return landed(Some(&old.sha), false);
            }
            // The new note is there; one that cannot be removed only says the old thing twice.
            if release(notes, state, &slot, old).is_err() {
                tracing::debug!("a replaced Codex note stays");
            }
        }
        state.own.notes.insert(
            slot,
            Written {
                name: if elsewhere { String::new() } else { name },
                sha: row.content_sha256.clone(),
                hlc: row.hlc.clone(),
                deleted: false,
                removed: false,
            },
        );
        landed(Some(&row.content_sha256), true)
    }
}

/// Puts a note of this machine back that went when Codex's memory was cleared.
fn restore(
    notes: &Path,
    state: &mut State,
    slot: String,
    name: &str,
    row: &AgentMemoryRow,
) -> Result<RowOutcome, FileError> {
    if !portable_name(name) || !shareable(name, &row.content) {
        return Ok(NEVER);
    }
    swap(&notes.join(name), None, Some(&row.content))?;
    let sha = &row.content_sha256;
    state.known.insert(
        slot,
        Known {
            sha: sha.clone(),
            same: sha.clone(),
            hlc: row.hlc.clone(),
            deleted: false,
            file: None,
        },
    );
    Ok(RowOutcome::Landed {
        holds: Some(sha.clone()),
        contains: true,
    })
}

/// Removes the note of the row `slot`, unless another row has the same text and needs it. One that
/// was edited since is the owner's and stays.
fn release(notes: &Path, state: &mut State, slot: &str, note: &Written) -> Result<(), FileError> {
    if note.name.is_empty() {
        return Ok(());
    }
    let heir = state.own.notes.iter_mut().find(|(other, heir)| {
        *other != slot && !heir.deleted && heir.name.is_empty() && heir.sha == note.sha
    });
    if let Some((_, heir)) = heir {
        heir.name.clone_from(&note.name);
        return Ok(());
    }
    let path = notes.join(&note.name);
    match read_text(&path) {
        Ok(Some(text)) if sha256_hex(&text) == note.sha => swap(&path, Some(&text), None),
        Ok(_) | Err(FileError::Unfit) => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "agent_memory_codex_tests.rs"]
mod tests;
