//! Memory rows of the agent harnesses on a machine, shared by the machines of one bot group.
//!
//! A harness (mhc first) hands its memory over as rows keyed by a project identity that is the
//! same on every machine, never a path. This module stores, merges and pages those rows; it knows
//! harnesses only by id, so every harness follows the same rules.
//!
//! - Key: (group, harness, identity, kind, key). The group is the bot whose memory a machine
//!   shares; every query here names it, so rows of one group are never read for another.
//! - Compare-and-append: a version replaces the stored ones it descends from, which are its
//!   `parent_sha256` and the `supersedes` list it carries. A version that descends from none of them
//!   was written concurrently: both are kept, and both reach every harness of the group.
//! - `supersedes` exists because a machine sends only its current version. Without it an edit made
//!   twice while a machine was offline would look like a conflict to every other machine.
//! - A version whose hash the lineage already replaced at the same or a later `hlc` is an old copy
//!   and is dropped. An `hlc` compares as text.
//! - Echoes: a version already stored is not taken again, takes no new revision, and is never
//!   sent back to the machine it came from.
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
use crate::supervisor::memory_import::looks_like_secret;
use crate::supervisor_home::SupervisorId;

/// Most content bytes one row holds: the largest file mhc still syncs. The 64 KiB limit of
/// supervisor memories does not apply to this kind.
pub const AGENT_ROW_MAX_BYTES: usize = 256 * 1024;
/// Most serialized bytes one row takes when it is stored. The rest of a page is left for the
/// ancestors a store adds to it on the way.
const ROW_WIRE_MAX_BYTES: usize = EXCHANGE_PAGE_BYTES - 64 * 1024;
/// Ancestors a version names at most, nearest first.
const MAX_SUPERSEDES: usize = 64;
const MAX_KEY_BYTES: usize = 4 * 1024;
const MAX_NAME_BYTES: usize = 512;

const PENDING: &str = "pending";
const OFFERED: &str = "offered";
const HELD: &str = "held";
const REFUSED: &str = "refused";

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
    /// Every content this version replaces, as far as its senders know.
    #[serde(default)]
    pub supersedes: Vec<String>,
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
    /// Whether the row may be stored: bounded names, a hash that matches the content, and nothing
    /// in it that looks like a secret.
    fn check(&self) -> std::result::Result<(), Unfit> {
        let named = |text: &str, max: usize| !text.is_empty() && text.len() <= max;
        let sha = |text: &str| text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit());
        if !named(&self.id.identity_key, MAX_NAME_BYTES)
            || !named(&self.id.kind, MAX_NAME_BYTES)
            || !named(&self.id.key, MAX_KEY_BYTES)
            || !named(&self.origin_machine, MAX_NAME_BYTES)
            || !named(&self.hlc, MAX_NAME_BYTES)
            || !sha(&self.content_sha256)
            || !self.parent_sha256.iter().all(|parent| sha(parent))
            || self.supersedes.len() > MAX_SUPERSEDES
            || !self.supersedes.iter().all(|old| sha(old))
        {
            return Err(Unfit::Malformed);
        }
        if looks_like_secret(&self.content) || looks_like_secret(&self.id.key) {
            return Err(Unfit::Secret);
        }
        if self.content.len() > AGENT_ROW_MAX_BYTES
            || self.serialized_len()? > ROW_WIRE_MAX_BYTES
        {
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
    /// This machine's harness, whose current content they are.
    Harness,
    Peer(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
enum Merged {
    Stored,
    Unchanged,
}

/// A stored version, without its content.
struct Version {
    sha: String,
    deleted: bool,
    hlc: String,
    supersedes: Vec<String>,
    conflict: bool,
    state: String,
    base: Option<String>,
    revision: i64,
}

impl Version {
    /// Whether the harness here was given this version or wrote it.
    fn known_here(&self) -> bool {
        self.state == HELD || self.state == OFFERED
    }
}

/// The rows one statement is about.
#[derive(Clone, Copy)]
struct Scope<'a> {
    group: &'a str,
    harness: &'a str,
}

type VersionRow = (
    String,
    bool,
    String,
    String,
    bool,
    String,
    Option<String>,
    i64,
);

async fn versions_of(tx: &mut Tx, scope: Scope<'_>, id: &AgentMemoryKey) -> Result<Vec<Version>> {
    let rows: Vec<VersionRow> = sqlx::query_as(
        "SELECT content_sha256, deleted, hlc, supersedes, conflict, local_state, base_sha256,
                revision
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
                sha: row.0,
                deleted: row.1,
                hlc: row.2,
                supersedes: parse_supersedes(&row.3)?,
                conflict: row.4,
                state: row.5,
                base: row.6,
                revision: row.7,
            })
        })
        .collect()
}

fn parse_supersedes(json: &str) -> Result<Vec<String>> {
    serde_json::from_str(json)
        .map_err(|_| HubError::message("a stored agent memory version has a malformed lineage"))
}

/// Records that the harness's current content is the version with `revision`.
async fn hold(tx: &mut Tx, scope: Scope<'_>, id: &AgentMemoryKey, revision: i64) -> Result<()> {
    sqlx::query(
        "UPDATE agent_memory
            SET local_state = CASE WHEN revision = ? THEN 'held' ELSE 'offered' END
          WHERE group_id = ? AND harness = ? AND identity_key = ? AND kind = ? AND row_key = ?
            AND (revision = ? OR local_state = 'held')",
    )
    .bind(revision)
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&id.identity_key)
    .bind(&id.kind)
    .bind(&id.key)
    .bind(revision)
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

/// Merges one checked version (the module docs' compare-and-append).
async fn merge_version(
    tx: &mut Tx,
    scope: Scope<'_>,
    source: Source<'_>,
    row: &AgentMemoryRow,
) -> Result<Merged> {
    let versions = versions_of(tx, scope, &row.id).await?;
    let local = matches!(source, Source::Harness);
    let same = versions
        .iter()
        .find(|v| v.sha == row.content_sha256 && v.deleted == row.deleted);
    if let Some(same) = same.filter(|same| row.hlc <= same.hlc) {
        if local && same.state != HELD {
            hold(tx, scope, &row.id, same.revision).await?;
        }
        return Ok(Merged::Unchanged);
    }

    // What this version descends from. The content a harness exports descends from everything it
    // was given, whatever parent it names.
    let mut ancestors: Vec<String> = Vec::new();
    let known_here = versions.iter().filter(|v| local && v.known_here());
    for sha in row
        .parent_sha256
        .iter()
        .chain(known_here.map(|v| &v.sha))
        .chain(&row.supersedes)
    {
        if !ancestors.contains(sha) {
            ancestors.push(sha.clone());
        }
    }

    let replaced_at: Option<String> = sqlx::query_scalar(
        "SELECT hlc FROM agent_memory_lineage
          WHERE group_id = ? AND harness = ? AND identity_key = ? AND kind = ? AND row_key = ?
            AND content_sha256 = ?",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&row.id.identity_key)
    .bind(&row.id.kind)
    .bind(&row.id.key)
    .bind(&row.content_sha256)
    .fetch_optional(&mut **tx)
    .await?;
    if same.is_none() && replaced_at.as_ref().is_some_and(|at| *at >= row.hlc) {
        return Ok(Merged::Unchanged);
    }

    let is_same = |v: &Version| same.is_some_and(|same| same.revision == v.revision);
    let replaced: Vec<&Version> = versions
        .iter()
        .filter(|v| !is_same(v) && ancestors.contains(&v.sha))
        .collect();
    if replaced.is_empty() {
        if let Some(same) = same {
            if local && same.state != HELD {
                hold(tx, scope, &row.id, same.revision).await?;
            }
            return Ok(Merged::Unchanged);
        }
        // An edit wins over a delete of the version it was made from.
        if row.deleted && !versions.is_empty() && replaced_at.is_some() {
            return Ok(Merged::Unchanged);
        }
    }

    let heads = versions
        .iter()
        .any(|v| !v.conflict && !is_same(v) && !ancestors.contains(&v.sha));
    let held = versions.iter().find(|v| v.state == HELD);
    let (state, base) = match (source, held) {
        (Source::Harness, _) => (HELD, None),
        (Source::Peer(_), Some(held)) if is_same(held) => (HELD, None),
        (Source::Peer(_), Some(held)) => (
            PENDING,
            (!held.deleted && ancestors.contains(&held.sha)).then(|| held.sha.clone()),
        ),
        (Source::Peer(_), None) => (PENDING, replaced.iter().find_map(|v| v.base.clone())),
    };
    for version in &replaced {
        for sha in std::iter::once(&version.sha).chain(&version.supersedes) {
            if !ancestors.contains(sha) {
                ancestors.push(sha.clone());
            }
        }
    }
    ancestors.truncate(MAX_SUPERSEDES);
    let revision = newest_revision(tx).await? + 1;
    for version in replaced.iter().copied().chain(same) {
        sqlx::query("DELETE FROM agent_memory WHERE revision = ?")
            .bind(version.revision)
            .execute(&mut **tx)
            .await?;
    }
    for sha in &ancestors {
        let hlc = replaced
            .iter()
            .filter(|v| v.sha == *sha)
            .map(|v| v.hlc.as_str())
            .fold(row.hlc.as_str(), Ord::max);
        sqlx::query(
            "INSERT INTO agent_memory_lineage
                (group_id, harness, identity_key, kind, row_key, content_sha256, hlc)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET hlc = MAX(hlc, excluded.hlc)",
        )
        .bind(scope.group)
        .bind(scope.harness)
        .bind(&row.id.identity_key)
        .bind(&row.id.kind)
        .bind(&row.id.key)
        .bind(sha)
        .bind(hlc)
        .execute(&mut **tx)
        .await?;
    }
    let supersedes = serde_json::to_string(&ancestors)
        .map_err(|_| HubError::message("an agent memory lineage does not serialize"))?;
    sqlx::query(
        "INSERT INTO agent_memory
            (group_id, harness, identity_key, kind, row_key, content_sha256, deleted, content,
             parent_sha256, supersedes, origin_machine, hlc, conflict, local_state, base_sha256,
             revision, received_from)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .bind(&row.id.identity_key)
    .bind(&row.id.kind)
    .bind(&row.id.key)
    .bind(&row.content_sha256)
    .bind(row.deleted)
    .bind(&row.content)
    .bind(&row.parent_sha256)
    .bind(&supersedes)
    .bind(&row.origin_machine)
    .bind(&row.hlc)
    .bind(heads)
    .bind(state)
    .bind(&base)
    .bind(revision)
    .bind(match source {
        Source::Harness => None,
        Source::Peer(peer) => Some(peer),
    })
    .execute(&mut **tx)
    .await?;
    Ok(Merged::Stored)
}

/// What this machine shared in groups other than the one it is in now. A machine that changes its
/// bot keeps one local memory per harness, so without this the next group would receive the rows
/// of the last one:
///
/// - a memory another group's rows name here is left alone in both directions, and
/// - when another group exported an identity after this one did, whatever that harness holds that
///   this group does not know was written or merged there, so it is withheld for good.
#[derive(Debug, Clone, Default)]
pub struct ForeignMemory {
    keys: BTreeSet<(String, AgentMemoryKey)>,
    epochs: BTreeMap<(String, String), i64>,
}

impl ForeignMemory {
    /// Adds what `store` records of groups other than `group`.
    pub async fn add(&mut self, store: &MemoryStore, group: &SupervisorId) -> Result<()> {
        let keys: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT DISTINCT harness, identity_key, kind, row_key FROM agent_memory
              WHERE group_id <> ? AND local_state IN ('held', 'offered')",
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

    fn names(&self, harness: &str, id: &AgentMemoryKey) -> bool {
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
    pub rows: Vec<AgentMemoryRow>,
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
    let epoch: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(epoch), 0) FROM agent_memory_exports
          WHERE group_id = ? AND harness = ? AND identity_key = ?",
    )
    .bind(scope.group)
    .bind(harness)
    .bind(identity)
    .fetch_one(&mut *tx)
    .await?;
    let foreign_epoch = foreign.epoch(harness, identity);
    let from_another_group = foreign_epoch > epoch;
    let mut withheld = withheld_keys(&mut tx, scope, identity).await?;
    for row in &export.rows {
        if row.id.identity_key != identity || row.check().is_err() {
            report.refused += 1;
            continue;
        }
        if foreign.names(harness, &row.id) || withheld.contains(&row.id) {
            report.withheld += 1;
            continue;
        }
        if from_another_group
            && !versions_of(&mut tx, scope, &row.id)
                .await?
                .iter()
                .any(Version::known_here)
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
        match merge_version(&mut tx, scope, Source::Harness, row).await? {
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

async fn withheld_keys(
    tx: &mut Tx,
    scope: Scope<'_>,
    identity: &str,
) -> Result<BTreeSet<AgentMemoryKey>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, row_key FROM agent_memory_withheld
          WHERE group_id = ? AND harness = ? AND identity_key = ?",
    )
    .bind(scope.group)
    .bind(scope.harness)
    .bind(identity)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(kind, key)| AgentMemoryKey {
            identity_key: identity.to_owned(),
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
    Option<String>,
);

const SELECT_ROW: &str = "SELECT identity_key, kind, row_key, content, content_sha256,
        parent_sha256, deleted, origin_machine, hlc, supersedes, revision, received_from,
        base_sha256
   FROM agent_memory";

/// A stored version with the peer it came from and the base its harness holds.
fn split_row(row: FullRow) -> Result<(AgentMemoryRow, Option<String>, Option<String>)> {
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
            supersedes: parse_supersedes(&row.9)?,
            revision: row.10,
        },
        row.11,
        row.12,
    ))
}

/// The next versions of `identity` this machine's harness has not been given, oldest first, one of
/// each memory at a time and at most `max_bytes` of content (one row at least). `parent_sha256` names the version that harness
/// holds when the row replaces it, so an edit that crossed several machines still applies as one.
/// Rows of memories that belong to another group here stay pending.
pub async fn pending_rows(
    store: &MemoryStore,
    group: &SupervisorId,
    harness: &str,
    identity: &str,
    foreign: &ForeignMemory,
    max_bytes: usize,
) -> Result<Vec<AgentMemoryRow>> {
    let scope = Scope {
        group: group.as_str(),
        harness,
    };
    let mut tx = store.pool().begin().await?;
    let withheld = withheld_keys(&mut tx, scope, identity).await?;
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
        let (mut row, _, base) = split_row(row)?;
        bytes += row.content.len();
        if !rows.is_empty() && bytes > max_bytes {
            break;
        }
        if base.is_some() {
            row.parent_sha256 = base;
        }
        rows.push(row);
    }
    tx.rollback().await?;
    Ok(rows)
}

/// What a harness did with a row it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowOutcome {
    /// The row is its content now.
    Held,
    /// It merged the row or kept it beside its own content.
    Kept,
    /// It kept both, and the version with the greater hash is its content for this key (a rule
    /// that needs no word between machines).
    GreaterHashHeld,
    /// It does not take the row.
    Refused,
}

/// Records what this machine's harness did with rows of [`pending_rows`], by their revision. A
/// version replaced in the meantime is gone and is passed over.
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
        let takes_over = match outcome {
            RowOutcome::Held => true,
            RowOutcome::GreaterHashHeld => versions_of(&mut tx, scope, &row.id)
                .await?
                .iter()
                .all(|v| v.state != HELD || v.sha < row.content_sha256),
            RowOutcome::Kept | RowOutcome::Refused => false,
        };
        let state = match outcome {
            RowOutcome::Held | RowOutcome::GreaterHashHeld | RowOutcome::Kept => OFFERED,
            RowOutcome::Refused => REFUSED,
        };
        let updated = sqlx::query(
            "UPDATE agent_memory SET local_state = ?
              WHERE group_id = ? AND harness = ? AND revision = ? AND local_state = 'pending'",
        )
        .bind(state)
        .bind(scope.group)
        .bind(harness)
        .bind(row.revision)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() > 0 && takes_over {
            hold(&mut tx, scope, &row.id, row.revision).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Offers rows a harness refused once more (a new start may have a harness that takes them).
pub async fn retry_refused(store: &MemoryStore, group: &SupervisorId, harness: &str) -> Result<()> {
    sqlx::query(
        "UPDATE agent_memory SET local_state = 'pending'
          WHERE group_id = ? AND harness = ? AND local_state = 'refused'",
    )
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
                        SUM(local_state = 'refused') AS refused,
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
            let (row, received_from, _) = split_row(row)?;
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
async fn take(
    tx: &mut Tx,
    scope: Scope<'_>,
    peer: &str,
    rows: &[AgentMemoryRow],
) -> Result<usize> {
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
