//! Memory rows of the agent harnesses on a machine, shared by the machines of one bot group.
//!
//! A harness (mhc first) hands its memory over as rows keyed by a project identity that is the
//! same on every machine, never a path. This module stores, merges and pages those rows; it knows
//! harnesses only by id, so every harness follows the same rules.
//!
//! - Key: (group, harness, identity, kind, key). The group is the bot whose memory a machine
//!   shares; every query here names it, so rows of one group are never read for another.
//! - Compare-and-append: a version replaces the stored ones it descends from: the content its
//!   `parent_sha256` names and the versions in `supersedes`, which it carries because a machine sends
//!   only its current version. A version that descends from none of them was written concurrently:
//!   both are kept, and both reach every harness of the group.
//! - An ancestor is a version (content hash, deleted, `hlc`), not only a content: a memory that goes
//!   back to an earlier content, or is deleted and written again, is a new version of it.
//! - What descends from what is never guessed from what a harness was given. After every apply it
//!   says which content it holds and whether that contains the row ([`RowOutcome`]), and only
//!   contained versions are ancestors of what it exports next. A version it kept beside its own
//!   stays live, and shown as a conflict, until a version that contains both arrives.
//! - A live version wins over a tombstone that does not name it, on every machine.
//! - A version some stored one descends from is an old copy and is dropped. So is content the group
//!   has replaced when it comes without any ancestor: a machine that joins with an earlier state
//!   gets the current one. Ancestors are cut at [`MAX_SUPERSEDES`]; what falls off is then kept as a
//!   conflict, never replaced.
//! - Echoes: a version already stored is not taken again, takes no new revision, and is never
//!   sent back to the machine it came from.
//! - A harness whose view of an identity started over ([`AgentExport::restarted`]) joins again like a
//!   new machine: nothing it held before is an ancestor of what it has now, and it is given every
//!   version of the group once more.
//! - A machine that changes its group keeps what it shared before apart ([`ForeignMemory`]).
//! - Size: a row holds up to [`AGENT_ROW_MAX_BYTES`] and travels whole. Agent rows fill what the
//!   supervisor rows of the same page leave free of `EXCHANGE_PAGE_BYTES`, so an exchange body keeps
//!   its bound; a row that cannot fit an empty page is refused when it is stored.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::exchange::Tx;
use super::{sha256_hex, MemoryStore, EXCHANGE_PAGE_BYTES};
use crate::error::{HubError, Result};
use crate::storage::WriteTx;
use crate::supervisor_home::SupervisorId;
use crate::text_guard::looks_like_secret;

/// Most content bytes one row holds: the largest file mhc still syncs. The 64 KiB limit of
/// supervisor memories does not apply to this kind.
pub const AGENT_ROW_MAX_BYTES: usize = 256 * 1024;
/// Most serialized bytes one row takes when it is stored. The rest of a page is left for the
/// ancestors a store adds to it on the way.
const ROW_WIRE_MAX_BYTES: usize = EXCHANGE_PAGE_BYTES - 64 * 1024;
/// Ancestors a version names at most, nearest first.
pub(super) const MAX_SUPERSEDES: usize = 200;
const MAX_KEY_BYTES: usize = 4 * 1024;
const MAX_NAME_BYTES: usize = 512;
/// Bounds what the ancestors of a row take on the wire with [`MAX_SUPERSEDES`].
const MAX_HLC_BYTES: usize = 160;

const PENDING: &str = "pending";
const OFFERED: &str = "offered";
const REFUSED: &str = "refused";
/// Refused until something about the harness changes; see [`RowOutcome::Refused`].
const DECLINED: &str = "declined";

/// Which memory of a harness a row is a version of.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMemoryKey {
    /// The project identity the harness gives this memory on every machine.
    pub identity_key: String,
    /// What the harness calls this sort of row (mhc: `file` or `recall`).
    pub kind: String,
    pub key: String,
}

/// A version of a memory by name: its content, whether it is the tombstone of it, and when it was
/// written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ancestor {
    pub content_sha256: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    pub hlc: String,
}

impl Ancestor {
    pub(super) fn names(&self, other: &Self) -> bool {
        self.content_sha256 == other.content_sha256 && self.deleted == other.deleted
    }
}

/// Whether `known` holds `version` or a later one of the same content, unless `version` itself
/// (by its own ancestors, `own`) comes after that one: clocks of machines may disagree.
fn covers(known: &[Ancestor], version: &Ancestor, own: &[Ancestor]) -> bool {
    known.iter().any(|seen| {
        seen.names(version)
            && seen.hlc >= version.hlc
            && !own
                .iter()
                .any(|before| before.names(seen) && before.hlc >= seen.hlc)
    })
}

/// Adds `version` to `list`, which names each content once with its latest version.
fn note(list: &mut Vec<Ancestor>, version: Ancestor) {
    match list.iter_mut().find(|known| known.names(&version)) {
        Some(known) if known.hlc < version.hlc => known.hlc = version.hlc,
        Some(_) => {}
        None => list.push(version),
    }
}

/// One version of one memory of a harness.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMemoryRow {
    #[serde(flatten)]
    pub id: AgentMemoryKey,
    /// Empty for a tombstone.
    pub content: String,
    /// The hash of `content`; for a tombstone, of the content it deletes.
    pub content_sha256: String,
    pub parent_sha256: Option<String>,
    pub deleted: bool,
    pub origin_machine: String,
    /// The harness's logical clock; later versions compare greater as text.
    pub hlc: String,
    /// Every version this one replaces, as far as its senders know, nearest first.
    #[serde(default)]
    pub supersedes: Vec<Ancestor>,
    /// The sending store's change sequence.
    #[serde(default)]
    pub revision: i64,
}

/// Never prints the content: a row must not reach a log through `{:?}`.
impl std::fmt::Debug for AgentMemoryRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentMemoryRow")
            .field("id", &self.id)
            .field("bytes", &self.content.len())
            .field("content_sha256", &self.content_sha256)
            .field("deleted", &self.deleted)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

impl AgentMemoryRow {
    pub(super) fn version(&self) -> Ancestor {
        Ancestor {
            content_sha256: self.content_sha256.clone(),
            deleted: self.deleted,
            hlc: self.hlc.clone(),
        }
    }

    /// Whether the row may be stored: bounded names, a hash that matches the content, and nothing
    /// in it that looks like a secret.
    fn check(&self) -> std::result::Result<(), Unfit> {
        let named = |text: &str, max: usize| !text.is_empty() && text.len() <= max;
        let sha = |text: &str| text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit());
        if !named(&self.id.identity_key, MAX_NAME_BYTES)
            || !named(&self.id.kind, MAX_NAME_BYTES)
            || !named(&self.id.key, MAX_KEY_BYTES)
            || !named(&self.origin_machine, MAX_NAME_BYTES)
            || !named(&self.hlc, MAX_HLC_BYTES)
            || !sha(&self.content_sha256)
            || !self.parent_sha256.iter().all(|parent| sha(parent))
            || self.supersedes.len() > MAX_SUPERSEDES
            || !self
                .supersedes
                .iter()
                .all(|old| sha(&old.content_sha256) && named(&old.hlc, MAX_HLC_BYTES))
        {
            return Err(Unfit::Malformed);
        }
        if looks_like_secret(&self.content) || looks_like_secret(&self.id.key) {
            return Err(Unfit::Secret);
        }
        if self.content.len() > AGENT_ROW_MAX_BYTES || self.serialized_len()? > ROW_WIRE_MAX_BYTES {
            return Err(Unfit::TooLarge);
        }
        let matches = if self.deleted {
            self.content.is_empty()
        } else {
            sha256_hex(&self.content) == self.content_sha256
        };
        matches.then_some(()).ok_or(Unfit::Malformed)
    }

    fn serialized_len(&self) -> std::result::Result<usize, Unfit> {
        serde_json::to_vec(self)
            .map(|bytes| bytes.len())
            .map_err(|_| Unfit::Malformed)
    }
}

/// Why a row was not stored.
enum Unfit {
    Malformed,
    Secret,
    TooLarge,
}

/// One harness's part of an exchange request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMemoryPush {
    pub harness: String,
    pub pull_since: i64,
    pub rows: Vec<AgentMemoryRow>,
}

/// The agent memory part of an exchange request. It lists every harness the requester supports;
/// rows go only to a harness the peer listed in an earlier answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMemoryOffer {
    pub harnesses: Vec<AgentMemoryPush>,
}

/// One harness's part of an exchange answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMemoryPage {
    pub harness: String,
    /// Pushed rows the responder stored.
    pub applied: usize,
    pub rows: Vec<AgentMemoryRow>,
    pub rows_through: i64,
    pub more: bool,
}

/// The agent memory part of an exchange answer: one page for each offered harness the responder
/// supports. A harness it does not support is left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMemoryAnswer {
    pub harnesses: Vec<AgentMemoryPage>,
}

impl AgentMemoryAnswer {
    /// Rows the responder stored, over every harness.
    pub fn applied(&self) -> usize {
        self.harnesses.iter().map(|page| page.applied).sum()
    }
}

/// Where rows come from.
#[derive(Clone, Copy)]
enum Source<'a> {
    /// This machine's harness, whose current content they are; see [`AgentExport::restarted`].
    Harness {
        restarted: bool,
    },
    Peer(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Merged {
    Stored,
    Unchanged,
}

/// A stored version, without its content.
struct Version {
    id: Ancestor,
    supersedes: Vec<Ancestor>,
    conflict: bool,
    revision: i64,
}

/// The rows one statement is about.
#[derive(Clone, Copy)]
struct Scope<'a> {
    group: &'a str,
    harness: &'a str,
}

async fn versions_of(tx: &mut Tx, scope: Scope<'_>, id: &AgentMemoryKey) -> Result<Vec<Version>> {
    let rows: Vec<(String, bool, String, String, bool, i64)> = sqlx::query_as(
        "SELECT content_sha256, deleted, hlc, supersedes, conflict, revision
           FROM agent_memory
          WHERE group_id = ? AND harness = ? AND identity_key = ? AND kind = ? AND row_key = ?
          ORDER BY revision ASC",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&id.identity_key)
    .bind(&id.kind)
    .bind(&id.key)
    .fetch_all(&mut **tx)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(Version {
                id: Ancestor {
                    content_sha256: row.0,
                    deleted: row.1,
                    hlc: row.2,
                },
                supersedes: parse_ancestors(&row.3)?,
                conflict: row.4,
                revision: row.5,
            })
        })
        .collect()
}

fn parse_ancestors(json: &str) -> Result<Vec<Ancestor>> {
    serde_json::from_str(json)
        .map_err(|_| HubError::message("a stored agent memory version has a malformed lineage"))
}

fn ancestors_json(ancestors: &[Ancestor]) -> Result<String> {
    serde_json::to_string(ancestors)
        .map_err(|_| HubError::message("an agent memory lineage does not serialize"))
}

/// What this machine's harness has of one memory.
#[derive(Default)]
struct Local {
    /// The hash of its content; `None` when it has none.
    holds: Option<String>,
    /// The versions its content contains or came after.
    contained: Vec<Ancestor>,
}

/// `None` for a memory the harness never exported and was never given.
async fn local_of(tx: &mut Tx, scope: Scope<'_>, id: &AgentMemoryKey) -> Result<Option<Local>> {
    let row: Option<(Option<String>, String)> = sqlx::query_as(
        "SELECT holds_sha256, contained FROM agent_memory_local
          WHERE group_id = ? AND harness = ? AND identity_key = ? AND kind = ? AND row_key = ?",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&id.identity_key)
    .bind(&id.kind)
    .bind(&id.key)
    .fetch_optional(&mut **tx)
    .await?;
    row.map(|(holds, contained)| {
        Ok(Local {
            holds,
            contained: parse_ancestors(&contained)?,
        })
    })
    .transpose()
}

async fn save_local(
    tx: &mut Tx,
    scope: Scope<'_>,
    id: &AgentMemoryKey,
    local: &Local,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO agent_memory_local
            (group_id, harness, identity_key, kind, row_key, holds_sha256, contained)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT DO UPDATE SET
            holds_sha256 = excluded.holds_sha256, contained = excluded.contained",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&id.identity_key)
    .bind(&id.kind)
    .bind(&id.key)
    .bind(&local.holds)
    .bind(ancestors_json(&local.contained)?)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Every version the group replaced of one memory.
async fn lineage_of(tx: &mut Tx, scope: Scope<'_>, id: &AgentMemoryKey) -> Result<Vec<Ancestor>> {
    let rows: Vec<(String, bool, String)> = sqlx::query_as(
        "SELECT content_sha256, deleted, hlc FROM agent_memory_lineage
          WHERE group_id = ? AND harness = ? AND identity_key = ? AND kind = ? AND row_key = ?",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&id.identity_key)
    .bind(&id.kind)
    .bind(&id.key)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(content_sha256, deleted, hlc)| Ancestor {
            content_sha256,
            deleted,
            hlc,
        })
        .collect())
}

async fn add_lineage(
    tx: &mut Tx,
    scope: Scope<'_>,
    id: &AgentMemoryKey,
    ancestors: &[Ancestor],
) -> Result<()> {
    let known = lineage_of(tx, scope, id).await?;
    for ancestor in ancestors {
        if covers(&known, ancestor, &[]) {
            continue;
        }
        sqlx::query(
            "INSERT INTO agent_memory_lineage
                (group_id, harness, identity_key, kind, row_key, content_sha256, deleted, hlc)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET hlc = MAX(hlc, excluded.hlc)",
        )
        .bind(scope.group)
        .bind(scope.harness)
        .bind(&id.identity_key)
        .bind(&id.kind)
        .bind(&id.key)
        .bind(&ancestor.content_sha256)
        .bind(ancestor.deleted)
        .bind(&ancestor.hlc)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn set_state(tx: &mut Tx, revision: i64, state: &str) -> Result<()> {
    sqlx::query("UPDATE agent_memory SET local_state = ? WHERE revision = ?")
        .bind(state)
        .bind(revision)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Makes `keeper` the version that replaced `gone` and what those descend from, and sends it on to
/// every machine: the versions in `gone` are resolved in it.
async fn absorb(
    tx: &mut Tx,
    scope: Scope<'_>,
    id: &AgentMemoryKey,
    keeper: &Version,
    gone: &[&Version],
    extra: &[Ancestor],
) -> Result<()> {
    // Taken before anything is deleted: a peer only asks for revisions after the last it saw.
    let revision = newest_revision(tx).await? + 1;
    let mut added: Vec<Ancestor> = extra.to_vec();
    for version in gone {
        note(&mut added, version.id.clone());
        for ancestor in &version.supersedes {
            note(&mut added, ancestor.clone());
        }
        sqlx::query("DELETE FROM agent_memory WHERE revision = ?")
            .bind(version.revision)
            .execute(&mut **tx)
            .await?;
    }
    for ancestor in &keeper.supersedes {
        note(&mut added, ancestor.clone());
    }
    added.truncate(MAX_SUPERSEDES);
    add_lineage(tx, scope, id, &added).await?;
    sqlx::query(
        "UPDATE agent_memory SET supersedes = ?, revision = ?, received_from = NULL
          WHERE revision = ?",
    )
    .bind(ancestors_json(&added)?)
    .bind(revision)
    .bind(keeper.revision)
    .execute(&mut **tx)
    .await?;
    // The head may have been among the resolved ones.
    sqlx::query(
        "UPDATE agent_memory SET conflict = 0
          WHERE revision = ? AND NOT EXISTS (
            SELECT 1 FROM agent_memory
             WHERE group_id = ? AND harness = ? AND identity_key = ? AND kind = ? AND row_key = ?
               AND conflict = 0)",
    )
    .bind(revision)
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&id.identity_key)
    .bind(&id.kind)
    .bind(&id.key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn newest_revision(tx: &mut Tx) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT COALESCE(MAX(revision), 0) FROM agent_memory")
            .fetch_one(&mut **tx)
            .await?,
    )
}

/// The versions a harness's row names by content only, as the versions the store knows of them.
fn known_version(name: &Ancestor, versions: &[Version], lineage: &[Ancestor]) -> Option<Ancestor> {
    versions
        .iter()
        .map(|version| &version.id)
        .chain(lineage)
        .find(|known| known.names(name))
        .cloned()
}

/// Merges one checked version (the module docs' compare-and-append).
async fn merge_version(
    tx: &mut Tx,
    scope: Scope<'_>,
    source: Source<'_>,
    row: &AgentMemoryRow,
) -> Result<Merged> {
    let versions = versions_of(tx, scope, &row.id).await?;
    let lineage = lineage_of(tx, scope, &row.id).await?;
    let local = local_of(tx, scope, &row.id).await?;
    let exported = matches!(source, Source::Harness { .. });
    let restarted = matches!(source, Source::Harness { restarted: true });
    let me = row.version();

    // What this version descends from.
    let mut ancestors: Vec<Ancestor> = Vec::new();
    let parent = row.parent_sha256.as_ref().map(|sha| Ancestor {
        content_sha256: sha.clone(),
        deleted: false,
        hlc: row.hlc.clone(),
    });
    let holds_me = local.as_ref().is_some_and(|local| match &local.holds {
        Some(sha) => !me.deleted && *sha == me.content_sha256,
        None => me.deleted,
    });
    if exported {
        if let Some(parent) = &parent {
            note(
                &mut ancestors,
                known_version(parent, &versions, &lineage).unwrap_or_else(|| parent.clone()),
            );
        }
        for contained in local.iter().flat_map(|local| &local.contained) {
            // Unless the harness went back to this content, its own version is no ancestor.
            if !(holds_me && contained.names(&me)) {
                note(&mut ancestors, contained.clone());
            }
        }
    }
    for ancestor in &row.supersedes {
        note(&mut ancestors, ancestor.clone());
    }

    let same = versions.iter().find(|v| v.id.names(&me));
    // Content the group replaced that names no ancestor is an earlier state, whenever its machine
    // first wrote it down. A deleted memory is not brought down to that: the live copy wins.
    let earlier_state = parent.is_none()
        && ancestors.is_empty()
        && (local.is_none() || holds_me || restarted)
        && lineage.iter().any(|old| old.names(&me))
        && versions.iter().any(|v| !v.id.deleted);
    if same.is_none() && (earlier_state || covers(&lineage, &me, &ancestors)) {
        if exported {
            let mut local = local.unwrap_or_default();
            local.holds = (!me.deleted).then(|| me.content_sha256.clone());
            note(
                &mut local.contained,
                known_version(&me, &[], &lineage).unwrap_or(me),
            );
            save_local(tx, scope, &row.id, &local).await?;
        }
        return Ok(Merged::Unchanged);
    }

    let is_same = |v: &Version| same.is_some_and(|same| same.revision == v.revision);
    // An edit of a content replaces it even when it was written again meanwhile: both changed the
    // same text, and one of them left it as it was. And it replaces a copy of an earlier state.
    let edits = |v: &Version| {
        !me.deleted
            && (parent.as_ref().is_some_and(|parent| parent.names(&v.id))
                || (v.supersedes.is_empty() && ancestors.iter().any(|old| old.names(&v.id))))
    };
    let (mut replaced, remaining): (Vec<&Version>, Vec<&Version>) = versions
        .iter()
        .filter(|v| !is_same(v))
        .partition(|v| edits(v) || covers(&ancestors, &v.id, &v.supersedes));

    if let Some(same) = same {
        let known = same.supersedes.len() >= MAX_SUPERSEDES
            || ancestors
                .iter()
                .all(|ancestor| ancestor.names(&me) || covers(&same.supersedes, ancestor, &[]));
        // Two machines had this content before they met. Each names its own time when it deletes or
        // settles it, so all of them must come to know the latest.
        let later = matches!(source, Source::Peer(_)) && me.hlc > same.id.hlc;
        if replaced.is_empty() && known && !later {
            if exported {
                save_exported(tx, scope, row, same.id.clone()).await?;
                set_state(tx, same.revision, OFFERED).await?;
            }
            return Ok(Merged::Unchanged);
        }
    }

    if me.deleted {
        // A live version this delete does not name wins over it; the one with the greater hash
        // carries the delete on, so machines that kept what it deletes learn of it.
        let live = remaining.iter().filter(|v| !v.id.deleted);
        if let Some(keeper) = live.max_by(|a, b| a.id.content_sha256.cmp(&b.id.content_sha256)) {
            let news = !replaced.is_empty() || !covers(&keeper.supersedes, &me, &[]);
            if news {
                note(&mut ancestors, me.clone());
                absorb(tx, scope, &row.id, keeper, &replaced, &ancestors).await?;
                // The harness here may still hold what was deleted, or have it beside this one.
                if local.is_some() {
                    let carried_on = newest_revision(tx).await?;
                    set_state(tx, carried_on, PENDING).await?;
                }
            }
            if exported {
                save_exported(tx, scope, row, me).await?;
                // The harness has nothing now, so what it kept beside comes back.
                sqlx::query(
                    "UPDATE agent_memory SET local_state = 'pending'
                      WHERE group_id = ? AND harness = ? AND identity_key = ? AND kind = ?
                        AND row_key = ?",
                )
                .bind(scope.group)
                .bind(scope.harness)
                .bind(&row.id.identity_key)
                .bind(&row.id.kind)
                .bind(&row.id.key)
                .execute(&mut **tx)
                .await?;
            }
            return Ok(if news {
                Merged::Stored
            } else {
                Merged::Unchanged
            });
        }
    }
    // The other half of that rule: this live version wins over tombstones that do not name it.
    let mut learned = false;
    for tombstone in remaining.iter().filter(|v| v.id.deleted && !me.deleted) {
        replaced.push(tombstone);
        note(&mut ancestors, tombstone.id.clone());
        learned = true;
    }
    let conflict = remaining
        .iter()
        .any(|v| !v.conflict && !replaced.iter().any(|gone| gone.revision == v.revision));
    // Taken before anything is deleted: a peer only asks for revisions after the last it saw.
    let revision = newest_revision(tx).await? + 1;
    for version in replaced.iter().copied().chain(same) {
        if !is_same(version) {
            note(&mut ancestors, version.id.clone());
        }
        for ancestor in &version.supersedes {
            learned |= is_same(version) && !covers(&ancestors, ancestor, &[]);
            note(&mut ancestors, ancestor.clone());
        }
        sqlx::query("DELETE FROM agent_memory WHERE revision = ?")
            .bind(version.revision)
            .execute(&mut **tx)
            .await?;
    }
    ancestors.truncate(MAX_SUPERSEDES);
    add_lineage(tx, scope, &row.id, &ancestors).await?;
    let version = Ancestor {
        hlc: same
            .map_or(&me.hlc, |same| (&same.id.hlc).max(&me.hlc))
            .clone(),
        ..me
    };
    let holds = local.as_ref().and_then(|local| local.holds.as_ref());
    // The harness has the version, but may have one beside it that this one replaces.
    let beside = local.as_ref().is_some_and(|local| {
        replaced.iter().any(|gone| {
            !gone.id.deleted
                && local.holds.as_ref() != Some(&gone.id.content_sha256)
                && !covers(&local.contained, &gone.id, &gone.supersedes)
        })
    });
    let given = exported || (!version.deleted && holds == Some(&version.content_sha256) && !beside);
    sqlx::query(
        "INSERT INTO agent_memory
            (group_id, harness, identity_key, kind, row_key, content_sha256, deleted, content,
             parent_sha256, supersedes, origin_machine, hlc, conflict, local_state, revision,
             received_from)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&row.id.identity_key)
    .bind(&row.id.kind)
    .bind(&row.id.key)
    .bind(&version.content_sha256)
    .bind(version.deleted)
    .bind(&row.content)
    .bind(&row.parent_sha256)
    .bind(ancestors_json(&ancestors)?)
    .bind(&row.origin_machine)
    .bind(&version.hlc)
    .bind(conflict)
    .bind(if given { OFFERED } else { PENDING })
    .bind(revision)
    .bind(match source {
        Source::Peer(peer) if !learned => Some(peer),
        _ => None,
    })
    .execute(&mut **tx)
    .await?;
    if exported {
        save_exported(tx, scope, row, version).await?;
    } else if let Some(mut local) = local.filter(|_| given) {
        note(&mut local.contained, version);
        save_local(tx, scope, &row.id, &local).await?;
    }
    Ok(Merged::Stored)
}

/// The harness holds exactly `version` now, whose ancestors the store has.
async fn save_exported(
    tx: &mut Tx,
    scope: Scope<'_>,
    row: &AgentMemoryRow,
    version: Ancestor,
) -> Result<()> {
    let local = Local {
        holds: (!version.deleted).then(|| version.content_sha256.clone()),
        contained: vec![version],
    };
    save_local(tx, scope, &row.id, &local).await
}

/// What this machine shared in groups other than the one it is in now. A machine that changes its
/// bot keeps one local memory per harness, so without this the next group would receive the rows
/// of the last one:
///
/// - a memory another group's harness here had is left alone in both directions,
/// - when another group exported an identity after this one did, whatever that harness holds that
///   this group does not know was written or merged there, so it is withheld for good, and
/// - a memory the harness took over from another identity of this machine ([`AgentExport::shared_with`])
///   is withheld when that one would be, or while that one was not exported in this group since.
///
/// Rather too much is withheld than a memory leaked; [`summary`] counts it.
#[derive(Debug, Clone, Default)]
pub struct ForeignMemory {
    keys: BTreeSet<(String, AgentMemoryKey)>,
    epochs: BTreeMap<(String, String), i64>,
}

impl ForeignMemory {
    /// Adds what `store` records of groups other than `group`.
    pub async fn add(&mut self, store: &MemoryStore, group: &SupervisorId) -> Result<()> {
        let keys: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT DISTINCT harness, identity_key, kind, row_key FROM agent_memory_local
              WHERE group_id <> ?",
        )
        .bind(group.as_str())
        .fetch_all(store.pool())
        .await?;
        self.keys
            .extend(keys.into_iter().map(|(harness, identity_key, kind, key)| {
                (
                    harness,
                    AgentMemoryKey {
                        identity_key,
                        kind,
                        key,
                    },
                )
            }));
        let epochs: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT harness, identity_key, MAX(epoch) FROM agent_memory_exports
              WHERE group_id <> ? GROUP BY harness, identity_key",
        )
        .bind(group.as_str())
        .fetch_all(store.pool())
        .await?;
        for (harness, identity, epoch) in epochs {
            let known = self.epochs.entry((harness, identity)).or_default();
            *known = epoch.max(*known);
        }
        Ok(())
    }

    pub(super) fn names(&self, harness: &str, id: &AgentMemoryKey) -> bool {
        self.keys.contains(&(harness.to_owned(), id.clone()))
    }

    fn epoch(&self, harness: &str, identity: &str) -> i64 {
        self.epochs
            .get(&(harness.to_owned(), identity.to_owned()))
            .copied()
            .unwrap_or_default()
    }
}

/// What a harness exported of one identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentExport {
    /// Where the next export resumes.
    pub cursor: String,
    /// A row's `supersedes` names versions the harness merged into it since the last export.
    pub rows: Vec<AgentMemoryRow>,
    /// Rows whose memory came from, or is shared with, other identities on this machine.
    pub shared_with: BTreeMap<AgentMemoryKey, Vec<String>>,
    /// The harness knows nothing of what it held of this identity before: its memory was replaced as
    /// a whole, or its records of it were lost. `rows` is all it has now.
    pub restarted: bool,
}

/// What [`append_export`] did with the rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AppendReport {
    pub stored: usize,
    pub unchanged: usize,
    /// Rows that look like a secret, are malformed or are too large.
    pub refused: usize,
    /// Rows that belong to another group of this machine.
    pub withheld: usize,
}

/// Where the next export of `identity` resumes in `group`, `None` before its first one.
pub async fn export_cursor(
    store: &MemoryStore,
    group: &SupervisorId,
    harness: &str,
    identity: &str,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT cursor FROM agent_memory_exports
          WHERE group_id = ? AND harness = ? AND identity_key = ?",
    )
    .bind(group.as_str())
    .bind(harness)
    .bind(identity)
    .fetch_optional(store.pool())
    .await?)
}

/// Stores what this machine's harness exported of `identity`, with its next cursor in the same
/// transaction: a crash before the commit exports the same rows again.
pub async fn append_export(
    store: &MemoryStore,
    group: &SupervisorId,
    harness: &str,
    identity: &str,
    export: &AgentExport,
    foreign: &ForeignMemory,
) -> Result<AppendReport> {
    let scope = Scope {
        group: group.as_str(),
        harness,
    };
    let mut report = AppendReport::default();
    let mut tx = store.pool().begin_write().await?;
    let epochs: BTreeMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT identity_key, epoch FROM agent_memory_exports
          WHERE group_id = ? AND harness = ?",
    )
    .bind(scope.group)
    .bind(harness)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let epoch_of = |identity: &str| epochs.get(identity).copied().unwrap_or_default();
    let epoch = epoch_of(identity);
    let foreign_epoch = foreign.epoch(harness, identity);
    let from_another_group = foreign_epoch > epoch;
    let mut withheld = withheld_keys(&mut tx, scope).await?;
    if export.restarted {
        forget_local(&mut tx, scope, identity).await?;
    }
    let source = Source::Harness {
        restarted: export.restarted,
    };
    for row in &export.rows {
        if row.id.identity_key != identity || row.check().is_err() {
            report.refused += 1;
            continue;
        }
        if withheld.contains(&row.id) {
            report.withheld += 1;
            continue;
        }
        let taken_over = export.shared_with.get(&row.id).into_iter().flatten();
        let from_foreign_identity = taken_over.into_iter().any(|source| {
            let there = AgentMemoryKey {
                identity_key: source.clone(),
                ..row.id.clone()
            };
            foreign.names(harness, &there)
                || withheld.contains(&there)
                || foreign.epoch(harness, source) > epoch_of(source)
        });
        if from_foreign_identity
            || foreign.names(harness, &row.id)
            || (from_another_group && local_of(&mut tx, scope, &row.id).await?.is_none())
        {
            sqlx::query(
                "INSERT INTO agent_memory_withheld
                    (group_id, harness, identity_key, kind, row_key) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(scope.group)
            .bind(harness)
            .bind(identity)
            .bind(&row.id.kind)
            .bind(&row.id.key)
            .execute(&mut *tx)
            .await?;
            withheld.insert(row.id.clone());
            report.withheld += 1;
            continue;
        }
        match merge_version(&mut tx, scope, source, row).await? {
            Merged::Stored => report.stored += 1,
            Merged::Unchanged => report.unchanged += 1,
        }
    }
    sqlx::query(
        "INSERT INTO agent_memory_exports (group_id, harness, identity_key, cursor, epoch)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT DO UPDATE SET cursor = excluded.cursor, epoch = excluded.epoch",
    )
    .bind(scope.group)
    .bind(harness)
    .bind(identity)
    .bind(&export.cursor)
    .bind(if from_another_group {
        foreign_epoch + 1
    } else {
        epoch.max(1)
    })
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(report)
}

/// Forgets what the harness held of `identity` and offers it every version again. The memories stay
/// known as this group's; see [`ForeignMemory`].
async fn forget_local(tx: &mut Tx, scope: Scope<'_>, identity: &str) -> Result<()> {
    for statement in [
        "UPDATE agent_memory_local SET holds_sha256 = NULL, contained = '[]'
          WHERE group_id = ? AND harness = ? AND identity_key = ?",
        "UPDATE agent_memory SET local_state = 'pending'
          WHERE group_id = ? AND harness = ? AND identity_key = ?",
    ] {
        sqlx::query(statement)
            .bind(scope.group)
            .bind(scope.harness)
            .bind(identity)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn withheld_keys(tx: &mut Tx, scope: Scope<'_>) -> Result<BTreeSet<AgentMemoryKey>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT identity_key, kind, row_key FROM agent_memory_withheld
          WHERE group_id = ? AND harness = ?",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(identity_key, kind, key)| AgentMemoryKey {
            identity_key,
            kind,
            key,
        })
        .collect())
}

type FullRow = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    bool,
    String,
    String,
    String,
    i64,
    Option<String>,
);

const SELECT_ROW: &str = "SELECT identity_key, kind, row_key, content, content_sha256,
        parent_sha256, deleted, origin_machine, hlc, supersedes, revision, received_from
   FROM agent_memory";

/// A stored version with the peer it came from.
fn split_row(row: FullRow) -> Result<(AgentMemoryRow, Option<String>)> {
    Ok((
        AgentMemoryRow {
            id: AgentMemoryKey {
                identity_key: row.0,
                kind: row.1,
                key: row.2,
            },
            content: row.3,
            content_sha256: row.4,
            parent_sha256: row.5,
            deleted: row.6,
            origin_machine: row.7,
            hlc: row.8,
            supersedes: parse_ancestors(&row.9)?,
            revision: row.10,
        },
        row.11,
    ))
}

/// The next versions of `identity` this machine's harness has not been given, oldest first, one of
/// each memory at a time and at most `max_rows` of them with `max_bytes` of content (one row at least). `parent_sha256`
/// names the content the harness holds when the row replaces it, so an edit that crossed several
/// machines still applies as one, and a tombstone names that content as the one it deletes. A row
/// that does not replace it names no parent. Rows of memories that belong to another group here stay pending.
pub async fn pending_rows(
    store: &MemoryStore,
    group: &SupervisorId,
    harness: &str,
    identity: &str,
    foreign: &ForeignMemory,
    max_rows: usize,
    max_bytes: usize,
) -> Result<Vec<AgentMemoryRow>> {
    let scope = Scope {
        group: group.as_str(),
        harness,
    };
    let mut tx = store.pool().begin().await?;
    let withheld = withheld_keys(&mut tx, scope).await?;
    let waiting: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT kind, row_key, revision FROM agent_memory
          WHERE group_id = ? AND harness = ? AND identity_key = ? AND local_state = 'pending'
          ORDER BY revision ASC",
    )
    .bind(scope.group)
    .bind(harness)
    .bind(identity)
    .fetch_all(&mut *tx)
    .await?;
    let mut rows: Vec<AgentMemoryRow> = Vec::new();
    let mut bytes = 0_usize;
    for (kind, key, revision) in waiting {
        if !rows.is_empty() && rows.len() >= max_rows {
            break;
        }
        let id = AgentMemoryKey {
            identity_key: identity.to_owned(),
            kind,
            key,
        };
        if foreign.names(harness, &id)
            || withheld.contains(&id)
            || rows.iter().any(|row| row.id == id)
        {
            continue;
        }
        let row: FullRow = sqlx::query_as(&format!("{SELECT_ROW} WHERE revision = ?"))
            .bind(revision)
            .fetch_one(&mut *tx)
            .await?;
        let (mut row, _) = split_row(row)?;
        bytes += row.content.len();
        if !rows.is_empty() && bytes > max_bytes {
            break;
        }
        let local = local_of(&mut tx, scope, &row.id).await?.unwrap_or_default();
        if let Some(holds) = local.holds {
            let hlc = local
                .contained
                .iter()
                .find(|version| !version.deleted && version.content_sha256 == holds)
                .map(|version| version.hlc.clone())
                .unwrap_or_default();
            let held = Ancestor {
                content_sha256: holds,
                deleted: false,
                hlc,
            };
            let live = versions_of(&mut tx, scope, &row.id)
                .await?
                .iter()
                .any(|version| version.id.names(&held));
            let replaces = !live
                && (row.parent_sha256.as_ref() == Some(&held.content_sha256)
                    || covers(&row.supersedes, &held, &[]));
            if replaces && row.deleted {
                row.content_sha256.clone_from(&held.content_sha256);
            }
            row.parent_sha256 = replaces.then_some(held.content_sha256);
        }
        rows.push(row);
    }
    tx.rollback().await?;
    Ok(rows)
}

/// What a harness did with a row it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowOutcome {
    /// It looked at the row.
    Landed {
        /// The hash of the content it holds for the memory now, whichever that is; `None` when it
        /// holds none.
        holds: Option<String>,
        /// Whether that takes the row into account: it is the row, was merged with it, or came
        /// after it. `false`: the row was left out or only kept beside it, so what the harness
        /// writes next does not replace the row.
        contains: bool,
    },
    /// It did not take the row; it is offered again later.
    Refused {
        /// It will refuse the same row again until its settings change, so the row is offered
        /// again only when a driver starts.
        permanent: bool,
    },
}

/// Records what this machine's harness did with rows of [`pending_rows`], by their revision.
pub async fn record_outcomes(
    store: &MemoryStore,
    group: &SupervisorId,
    harness: &str,
    outcomes: &[(AgentMemoryRow, RowOutcome)],
) -> Result<()> {
    let scope = Scope {
        group: group.as_str(),
        harness,
    };
    let mut tx = store.pool().begin_write().await?;
    for (row, outcome) in outcomes {
        let versions = versions_of(&mut tx, scope, &row.id).await?;
        // Replaced in the meantime: what the harness did with it still says what it holds.
        let given = versions.iter().find(|v| v.revision == row.revision);
        let (holds, contains) = match outcome {
            RowOutcome::Landed { holds, contains } => (holds, contains),
            RowOutcome::Refused { permanent } => {
                if let Some(given) = given {
                    let state = if *permanent { DECLINED } else { REFUSED };
                    set_state(&mut tx, given.revision, state).await?;
                }
                continue;
            }
        };
        if let Some(given) = given {
            set_state(&mut tx, given.revision, OFFERED).await?;
        }
        let mut local = local_of(&mut tx, scope, &row.id).await?.unwrap_or_default();
        local.holds.clone_from(holds);
        if *contains {
            note(
                &mut local.contained,
                given.map_or_else(|| row.version(), |given| given.id.clone()),
            );
        }
        let extra = local.contained.len().saturating_sub(MAX_SUPERSEDES);
        local.contained.drain(..extra);
        save_local(&mut tx, scope, &row.id, &local).await?;

        // The harness settled a conflict without writing anything new: it holds one version and
        // that contains others. Two machines may settle it each their own way, so only a version
        // with a greater hash takes another in.
        let held = versions
            .iter()
            .find(|v| !v.id.deleted && Some(&v.id.content_sha256) == holds.as_ref());
        if let Some(held) = held {
            let settled: Vec<&Version> = versions
                .iter()
                .filter(|v| {
                    v.id.content_sha256 < held.id.content_sha256
                        && covers(&local.contained, &v.id, &v.supersedes)
                })
                .collect();
            if !settled.is_empty() {
                absorb(&mut tx, scope, &row.id, held, &settled, &[]).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Offers rows a harness refused once more (a locked recall bank); with `permanent` also those it
/// refused for good (a new version or setting).
pub async fn retry_refused(
    store: &MemoryStore,
    group: &SupervisorId,
    harness: &str,
    permanent: bool,
) -> Result<()> {
    let sql = if permanent {
        "UPDATE agent_memory SET local_state = 'pending'
          WHERE group_id = ? AND harness = ?
            AND local_state IN ('refused', 'declined')"
    } else {
        "UPDATE agent_memory SET local_state = 'pending'
          WHERE group_id = ? AND harness = ?
            AND local_state IN ('refused', 'declined')
            AND local_state = 'refused'"
    };
    sqlx::query(sql)
        .bind(group.as_str())
        .bind(harness)
        .execute(store.pool())
        .await?;
    Ok(())
}

/// How one identity's memory stands in a group's store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentIdentitySummary {
    pub harness: String,
    pub identity_key: String,
    /// Memories, without deleted ones.
    pub memories: i64,
    /// Versions kept beside a head.
    pub conflicts: i64,
    /// Versions this machine's harness has not been given.
    pub pending: i64,
    /// Versions it refused.
    pub refused: i64,
    /// Local memories kept out of this group.
    pub withheld: i64,
}

/// Every identity `group` knows, by harness.
pub async fn summary(
    store: &MemoryStore,
    group: &SupervisorId,
) -> Result<Vec<AgentIdentitySummary>> {
    let rows: Vec<(String, String, i64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT harness, identity_key, SUM(memories), SUM(conflicts), SUM(pending), SUM(refused),
                SUM(withheld)
           FROM (SELECT harness, identity_key,
                        SUM(conflict = 0 AND deleted = 0) AS memories,
                        SUM(conflict) AS conflicts,
                        SUM(local_state = 'pending') AS pending,
                        SUM(local_state IN ('refused', 'declined')) AS refused,
                        0 AS withheld
                   FROM agent_memory WHERE group_id = ? GROUP BY harness, identity_key
                 UNION ALL
                 SELECT harness, identity_key, 0, 0, 0, 0, COUNT(*)
                   FROM agent_memory_withheld WHERE group_id = ? GROUP BY harness, identity_key)
          GROUP BY harness, identity_key
          ORDER BY harness, identity_key",
    )
    .bind(group.as_str())
    .bind(group.as_str())
    .fetch_all(store.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| AgentIdentitySummary {
            harness: row.0,
            identity_key: row.1,
            memories: row.2,
            conflicts: row.3,
            pending: row.4,
            refused: row.5,
            withheld: row.6,
        })
        .collect())
}

#[derive(Default)]
struct PeerCursor {
    pulled_through: i64,
    pushed_through: i64,
    supported: bool,
}

async fn peer_cursor(tx: &mut Tx, scope: Scope<'_>, peer: &str) -> Result<PeerCursor> {
    let row: Option<(i64, i64, bool)> = sqlx::query_as(
        "SELECT pulled_through, pushed_through, supported FROM agent_memory_peers
          WHERE group_id = ? AND peer_machine_id = ? AND harness = ?",
    )
    .bind(scope.group)
    .bind(peer)
    .bind(scope.harness)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row
        .map(|(pulled_through, pushed_through, supported)| PeerCursor {
            pulled_through,
            pushed_through,
            supported,
        })
        .unwrap_or_default())
}

async fn save_peer(tx: &mut Tx, scope: Scope<'_>, peer: &str, cursor: &PeerCursor) -> Result<()> {
    sqlx::query(
        "INSERT INTO agent_memory_peers
            (group_id, peer_machine_id, harness, pulled_through, pushed_through, supported)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT DO UPDATE SET
            pulled_through = excluded.pulled_through,
            pushed_through = excluded.pushed_through,
            supported = excluded.supported",
    )
    .bind(scope.group)
    .bind(peer)
    .bind(scope.harness)
    .bind(cursor.pulled_through)
    .bind(cursor.pushed_through)
    .bind(cursor.supported)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// What one exchange page may still carry.
pub(super) struct Room {
    pub rows: usize,
    pub bytes: usize,
}

const SCAN_ROWS: i64 = 100;

/// One page of `scope`'s versions after `since` for `peer`, within `room` (which it uses up): never a
/// version that came from `peer`. Returns the rows, the revision the page covers and whether more
/// follow.
async fn page_for(
    tx: &mut Tx,
    scope: Scope<'_>,
    peer: &str,
    since: i64,
    room: &mut Room,
) -> Result<(Vec<AgentMemoryRow>, i64, bool)> {
    let mut rows = Vec::new();
    let mut through = since;
    loop {
        let batch: Vec<FullRow> = sqlx::query_as(&format!(
            "{SELECT_ROW} WHERE group_id = ? AND harness = ? AND revision > ?
              ORDER BY revision ASC LIMIT ?"
        ))
        .bind(scope.group)
        .bind(scope.harness)
        .bind(through)
        .bind(SCAN_ROWS)
        .fetch_all(&mut **tx)
        .await?;
        let last = (batch.len() as i64) < SCAN_ROWS;
        for row in batch {
            let (row, received_from) = split_row(row)?;
            if received_from.as_deref() == Some(peer) || looks_like_secret(&row.content) {
                through = row.revision;
                continue;
            }
            let Ok(size) = row.serialized_len() else {
                return Err(HubError::message("an agent memory row does not serialize"));
            };
            if room.rows == 0 || size > room.bytes {
                return Ok((rows, through, true));
            }
            room.rows -= 1;
            room.bytes -= size;
            through = row.revision;
            rows.push(row);
        }
        if last {
            return Ok((rows, through, false));
        }
    }
}

/// Stores the rows `peer` sent, each under the group and harness of this exchange. Returns how
/// many were stored.
async fn take(tx: &mut Tx, scope: Scope<'_>, peer: &str, rows: &[AgentMemoryRow]) -> Result<usize> {
    let mut stored = 0;
    for row in rows {
        if row.check().is_ok()
            && merge_version(tx, scope, Source::Peer(peer), row).await? == Merged::Stored
        {
            stored += 1;
        }
    }
    Ok(stored)
}

/// What a prepared offer covers, by harness: the push cursor and whether more rows wait.
pub(super) type Offered = Vec<(String, i64, bool)>;

/// The requester's offer to `peer`: every harness of `harnesses`, with rows only for those the
/// peer is known to support.
pub(super) async fn offer(
    tx: &mut Tx,
    group: &SupervisorId,
    peer: &str,
    harnesses: &[String],
    room: &mut Room,
) -> Result<(AgentMemoryOffer, Offered)> {
    let mut offer = AgentMemoryOffer::default();
    let mut offered = Offered::new();
    for harness in harnesses {
        let scope = Scope {
            group: group.as_str(),
            harness,
        };
        let cursor = peer_cursor(tx, scope, peer).await?;
        let (rows, through, more) = if cursor.supported {
            page_for(tx, scope, peer, cursor.pushed_through, room).await?
        } else {
            (Vec::new(), cursor.pushed_through, false)
        };
        offer.harnesses.push(AgentMemoryPush {
            harness: harness.clone(),
            pull_since: cursor.pulled_through,
            rows,
        });
        offered.push((harness.clone(), through, more));
    }
    Ok((offer, offered))
}

/// Serves the agent memory part of a round for `peer`: stores its rows and answers one page of each
/// offered harness that is in `harnesses`. `take_rows` is false when the peer knew a store that no
/// longer exists here; see [`super::apply_exchange`] for that rule, which holds here per harness too.
pub(super) async fn serve(
    tx: &mut Tx,
    group: &SupervisorId,
    peer: &str,
    harnesses: &[String],
    offer: &AgentMemoryOffer,
    room: &mut Room,
) -> Result<AgentMemoryAnswer> {
    let newest = newest_revision(tx).await?;
    let mut answer = AgentMemoryAnswer::default();
    for harness in harnesses {
        let Some(push) = offer.harnesses.iter().find(|push| push.harness == *harness) else {
            continue;
        };
        let scope = Scope {
            group: group.as_str(),
            harness,
        };
        let replaced = push.pull_since > newest;
        let applied = if replaced {
            0
        } else {
            take(tx, scope, peer, &push.rows).await?
        };
        let since = if replaced { 0 } else { push.pull_since.max(0) };
        let (rows, rows_through, more) = page_for(tx, scope, peer, since, room).await?;
        let mut cursor = peer_cursor(tx, scope, peer).await?;
        cursor.pushed_through = since;
        cursor.supported = true;
        if let Some(sent) = push.rows.iter().map(|row| row.revision).max() {
            if !replaced {
                cursor.pulled_through = cursor.pulled_through.max(sent);
            }
        }
        save_peer(tx, scope, peer, &cursor).await?;
        answer.harnesses.push(AgentMemoryPage {
            harness: harness.clone(),
            applied,
            rows,
            rows_through,
            more,
        });
    }
    Ok(answer)
}

/// What the agent memory part of an answered round moved.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Settled {
    /// Rows stored here.
    pub applied: usize,
    pub more: bool,
}

/// Records the answer to an [`offer`]. A harness the answer leaves out is one the peer does not
/// support: its cursors stay, so it catches up when the peer lists it.
pub(super) async fn settle(
    tx: &mut Tx,
    group: &SupervisorId,
    peer: &str,
    offer: &AgentMemoryOffer,
    offered: &Offered,
    answer: Option<&AgentMemoryAnswer>,
) -> Result<Settled> {
    let mut settled = Settled::default();
    for (push, (harness, push_through, push_more)) in offer.harnesses.iter().zip(offered) {
        let scope = Scope {
            group: group.as_str(),
            harness,
        };
        let mut cursor = peer_cursor(tx, scope, peer).await?;
        let page = answer.and_then(|answer| {
            answer
                .harnesses
                .iter()
                .find(|page| page.harness == *harness)
        });
        let Some(page) = page else {
            cursor.supported = false;
            save_peer(tx, scope, peer, &cursor).await?;
            continue;
        };
        // Rows wait until the peer lists the harness, so its first answer asks for another round.
        let first = !cursor.supported;
        cursor.supported = true;
        let replaced = page.rows_through < push.pull_since;
        if replaced {
            sqlx::query(
                "UPDATE agent_memory SET received_from = NULL
                  WHERE group_id = ? AND harness = ? AND received_from = ?",
            )
            .bind(scope.group)
            .bind(harness)
            .bind(peer)
            .execute(&mut **tx)
            .await?;
            cursor.pushed_through = 0;
        } else {
            cursor.pushed_through = cursor.pushed_through.max(*push_through);
        }
        cursor.pulled_through = page.rows_through;
        settled.applied += take(tx, scope, peer, &page.rows).await?;
        settled.more |= first || replaced || *push_more || page.more;
        save_peer(tx, scope, peer, &cursor).await?;
    }
    Ok(settled)
}
