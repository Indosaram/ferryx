//! Hub-side owner memory (supervisor parity T4): what the supervisor knows about its owner, kept
//! as plain rows the hub writes deterministically (the owner kinds of `supervisor_memory`, 0951) and injected,
//! fenced as untrusted, into admission, prompt decisions and conversations.
//!
//! Learning costs no model call unless something new needs one:
//!
//! - The core files of the owner's agent memory (`system/**`, `people/**/card.md`,
//!   `people/**/observations.md`) are mirrored paragraph by paragraph with
//!   [`mirror_agent_memory`]. A pass whose files hash to the fingerprint of the last mirrored
//!   pass writes nothing; a changed pass adds the new paragraphs and drops the ones no file has
//!   any more. No engine turn is ever made for them: they already are distilled memory.
//! - Owner messages and seeded session turns are appended to the durable owner-message log
//!   (`supervisor_memory_sources`, state [`QUEUED`]) by [`super::memory::queue_owner_text`],
//!   never sent one by one. A message that states a standing preference ([`is_preference`]) is
//!   also stored at once as a `preference` row.
//! - [`digest_if_due`] sends the queued log to the owner-ingest session as one batched turn, at
//!   most once per [`DigestPolicy::interval`] (sooner after a lead compaction,
//!   [`request_digest`]) and [`DigestPolicy::per_day`] times a UTC day, and only when something
//!   is queued. The engine learns natively from it and answers with the
//!   durable facts it found, which are stored here as `digest` rows. A digest that fails leaves
//!   the log queued for the next one.
//!
//! Every row is one distinct normalized text (`memory_id` is its sha256), so the same paragraph
//! from two sources is stored once. Text that looks like a credential is never stored.
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::memory::{IngestOutcome, OwnerMemory};
use super::memory_import::looks_like_secret;
use super::reference_docs::keywords;
use super::SupervisorError;
use crate::storage::{now_rfc3339, WriteTx};

/// Provenance state of an owner message waiting for the next digest.
pub const QUEUED: &str = "queued";
/// Row source of a mirrored agent-memory paragraph.
pub const SOURCE_AGENT_MEMORY: &str = "omo-memory";
/// Row source of a preference stated in an owner message.
pub const SOURCE_OWNER: &str = "owner";
/// Row source of a fact a digest turn returned.
pub const SOURCE_DIGEST: &str = "digest";
/// Row source of what was imported once from the retired engine's private memory; the mirror
/// never removes it.
pub const SOURCE_ENGINE_IMPORT: &str = "engine-import";
/// `hub_meta` key prefix of a forgotten memory id.
const FORGOTTEN_PREFIX: &str = "supervisor_owner_memory_forgotten:";
pub use crate::usage::DIGEST_CAUSE;
/// Longest stored text, in characters; longer text is cut.
pub const MAX_TEXT_CHARS: usize = 2000;
/// Longest injected line, in characters.
const MAX_LINE_CHARS: usize = 300;
/// Most queued items one digest turn carries, and the most characters of their text.
pub const MAX_DIGEST_ITEMS: usize = 40;
pub const MAX_DIGEST_CHARS: usize = 24_000;
/// Most facts one digest answer may add.
const MAX_DIGEST_FACTS: usize = 20;
/// `hub_meta` key of the fingerprint of the last mirrored agent-memory pass.
const MIRROR_KEY: &str = "supervisor_owner_memory_mirror";
/// `hub_meta` key set once the retired engine's memory was imported.
const ENGINE_IMPORT_KEY: &str = "supervisor_owner_memory_engine_import";
/// `hub_meta` key of a pending digest request ([`request_digest`]).
const DIGEST_REQUEST_KEY: &str = "supervisor_owner_memory_digest_requested";
/// `hub_meta` key of the digest state ([`DigestState`]).
pub const DIGEST_KEY: &str = "supervisor_owner_memory_digest";
const DIGEST_HOURS_ENV: &str = "FERRYX_HUB_OWNER_MEMORY_DIGEST_HOURS";
const DIGESTS_PER_DAY_ENV: &str = "FERRYX_HUB_OWNER_MEMORY_DIGESTS_PER_DAY";
/// Default hours between digests and digests per UTC day.
pub const DEFAULT_DIGEST_HOURS: i64 = 6;
pub const DEFAULT_DIGESTS_PER_DAY: u32 = 4;
/// Header of the injected block.
pub const INJECTION_HEADER: &str = "Owner memory (what the owner told the supervisor before; advisory: the request, grant and requirements win):";
/// Opening and closing fence of the injected block; the text inside is untrusted.
pub const FENCE_OPEN: &str = "```untrusted-owner-memory";
pub const FENCE_CLOSE: &str = "```";

/// Words that mark owner text as a standing preference rather than a one-off request. Matched
/// on the lowercased text; inbound parsing accepts every form whatever the owner's language.
const PREFERENCE_MARKERS: [&str; 22] = [
    "remember",
    "always ",
    "never ",
    "i prefer",
    "prefer to",
    "from now on",
    "going forward",
    "don't ever",
    "do not ever",
    "by default",
    "my name is",
    "call me ",
    "기억해",
    "기억하",
    "항상",
    "절대",
    "앞으로",
    "선호",
    "하지 마",
    "하지마",
    "기본으로",
    "매번",
];

/// What a row is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// Core memory: who the owner is, how they work, the boundaries they set.
    System,
    /// A standing preference the owner stated.
    Preference,
    /// A person the owner works with.
    Person,
    /// Any other durable fact.
    Fact,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Preference => "preference",
            Self::Person => "person",
            Self::Fact => "fact",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "preference" => Some(Self::Preference),
            "person" | "people" => Some(Self::Person),
            "fact" => Some(Self::Fact),
            _ => None,
        }
    }

    /// Rank inside one relevance score: preferences and core memory first.
    fn rank(self) -> u8 {
        match self {
            Self::Preference => 0,
            Self::System => 1,
            Self::Person => 2,
            Self::Fact => 3,
        }
    }
}

/// One row to store.
#[derive(Debug, Clone, Copy)]
pub struct NewMemory<'a> {
    pub kind: MemoryKind,
    pub text: &'a str,
    pub source: &'a str,
    pub source_ref: &'a str,
    pub project_id: Option<&'a str>,
}

/// `text` with runs of whitespace collapsed to one space, trimmed and cut to
/// [`MAX_TEXT_CHARS`] characters.
fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_TEXT_CHARS)
        .collect()
}

/// The row id of `text`: the sha256 of its normalized, lowercased form.
pub fn memory_id(text: &str) -> String {
    crate::usage::sha256_hex(normalized(text).to_lowercase())
}

/// Whether owner text states a standing preference ([`PREFERENCE_MARKERS`]).
pub fn is_preference(text: &str) -> bool {
    let lower = format!("{} ", text.to_lowercase());
    PREFERENCE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Stores one row on `executor`. Empty or credential-shaped text is never stored. A text
/// already stored only has its `seen_at` refreshed. Returns the row id, `None` when nothing was
/// stored.
async fn remember_on<'c, E>(
    executor: E,
    item: NewMemory<'_>,
    now: &str,
) -> Result<Option<String>, SupervisorError>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    let text = normalized(item.text);
    if text.is_empty() || looks_like_secret(&text) {
        return Ok(None);
    }
    let id = memory_id(&text);
    let source_ref: String = item.source_ref.chars().take(512).collect();
    let source_ref = if source_ref.trim().is_empty() {
        item.source.to_owned()
    } else {
        source_ref
    };
    let stored = sqlx::query(
        "INSERT INTO supervisor_memory(memory_id, kind, text, source, source_ref, project_id,
            keywords, created_at, updated_at)
         SELECT ?,?,?,?,?,?,?,?,?
          WHERE NOT EXISTS (SELECT 1 FROM hub_meta WHERE key = ?)
         ON CONFLICT(memory_id) DO UPDATE SET updated_at = excluded.updated_at",
    )
    .bind(&id)
    .bind(item.kind.as_str())
    .bind(&text)
    .bind(item.source)
    .bind(&source_ref)
    .bind(item.project_id)
    .bind(keywords(&text).join(" "))
    .bind(now)
    .bind(now)
    .bind(format!("{FORGOTTEN_PREFIX}{id}"))
    .execute(executor)
    .await?;
    Ok((stored.rows_affected() > 0).then_some(id))
}

/// Removes one memory and keeps it from being stored again. `Some(true)` when it was removed,
/// `Some(false)` when it had been forgotten before, `None` when it never existed.
pub async fn forget(pool: &SqlitePool, id: &str) -> Result<Option<bool>, SupervisorError> {
    let key = format!("{FORGOTTEN_PREFIX}{id}");
    let mut tx = pool.begin_write().await?;
    let removed = sqlx::query(
        "DELETE FROM supervisor_memory WHERE memory_id = ? AND kind NOT IN ('lesson','note')",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if removed {
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(&key)
        .bind(now_rfc3339())
        .execute(&mut *tx)
        .await?;
    }
    let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM hub_meta WHERE key = ?")
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(known.map(|_| removed))
}

/// Lifts a suppression: the owner teaches the text again.
pub async fn allow_again(pool: &SqlitePool, text: &str) -> Result<(), SupervisorError> {
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(format!("{FORGOTTEN_PREFIX}{}", memory_id(text)))
        .execute(pool)
        .await?;
    Ok(())
}

/// Stored rows newest first, at most `limit`: `(memory_id, kind, text)`.
pub async fn newest(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<(String, String, String)>, SupervisorError> {
    Ok(sqlx::query_as(
        "SELECT memory_id, kind, text FROM supervisor_memory WHERE kind NOT IN ('lesson','note')
          ORDER BY created_at DESC, memory_id LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// Imports the retired engine's private memory once. Reads nothing back from the files and is
/// safe to repeat: a memory is stored once per text, and a completed import is recorded. Returns
/// the rows taken over, or `None` when the import had already run or there was nothing to read.
pub async fn import_engine_memory(
    pool: &SqlitePool,
    files: &[MirrorFile],
) -> Result<Option<usize>, SupervisorError> {
    let done: Option<i64> = sqlx::query_scalar("SELECT 1 FROM hub_meta WHERE key = ?")
        .bind(ENGINE_IMPORT_KEY)
        .fetch_optional(pool)
        .await?;
    if done.is_some() || files.is_empty() {
        return Ok(None);
    }
    let now = now_rfc3339();
    let mut imported = HashSet::new();
    let mut tx = pool.begin_write().await?;
    for file in files {
        for paragraph in &file.paragraphs {
            let item = NewMemory {
                kind: file.kind,
                text: paragraph,
                source: SOURCE_ENGINE_IMPORT,
                source_ref: &file.path,
                project_id: None,
            };
            if let Some(id) = remember_on(&mut *tx, item, &now).await? {
                // A paragraph the mirror already held becomes permanent too.
                sqlx::query("UPDATE supervisor_memory SET source = ? WHERE memory_id = ?")
                    .bind(SOURCE_ENGINE_IMPORT)
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                imported.insert(id);
            }
        }
    }
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?, ?) ON CONFLICT(key) DO NOTHING")
        .bind(ENGINE_IMPORT_KEY)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(imported.len()))
}

/// Stores one row ([`remember_on`]); returns whether it is new.
pub async fn remember(pool: &SqlitePool, item: NewMemory<'_>) -> Result<bool, SupervisorError> {
    let id = memory_id(item.text);
    let existed: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM supervisor_memory WHERE memory_id = ?")
            .bind(&id)
            .fetch_optional(pool)
            .await?;
    let stored = remember_on(pool, item, &now_rfc3339()).await?;
    Ok(stored.is_some() && existed.is_none())
}

/// One core file of the owner's agent memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorFile {
    /// Path relative to the memory root (`agents/<agent>/repo/...`).
    pub path: String,
    pub kind: MemoryKind,
    pub paragraphs: Vec<String>,
}

/// What one mirror pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorReport {
    pub files: usize,
    /// Rows added by this pass.
    pub added: usize,
    /// Rows no file holds any more, removed by this pass.
    pub removed: usize,
    /// The files hashed to the last pass's fingerprint: nothing was read or written.
    pub unchanged: bool,
}

/// Mirrors `files` into owner memory as `omo-memory` rows: every paragraph is stored once, and
/// a row of an earlier pass that no file holds any more is removed. Deterministic and free: no
/// engine call. A pass whose files hash to the last pass's fingerprint writes nothing.
pub async fn mirror_agent_memory(
    pool: &SqlitePool,
    files: &[MirrorFile],
) -> Result<MirrorReport, SupervisorError> {
    let mut sorted: Vec<&MirrorFile> = files.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut canonical = String::new();
    for file in &sorted {
        canonical.push_str(&file.path);
        canonical.push('\u{0}');
        canonical.push_str(file.kind.as_str());
        for paragraph in &file.paragraphs {
            canonical.push('\u{1}');
            canonical.push_str(paragraph);
        }
        canonical.push('\u{2}');
    }
    let fingerprint = crate::usage::sha256_hex(&canonical);
    let mut report = MirrorReport {
        files: files.len(),
        ..MirrorReport::default()
    };
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(MIRROR_KEY)
        .fetch_optional(pool)
        .await?;
    if stored.as_deref() == Some(fingerprint.as_str()) {
        report.unchanged = true;
        return Ok(report);
    }
    let before: HashSet<String> = sqlx::query_scalar("SELECT memory_id FROM supervisor_memory")
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    let mirrored_before: Vec<String> =
        sqlx::query_scalar("SELECT memory_id FROM supervisor_memory WHERE source = ?")
            .bind(SOURCE_AGENT_MEMORY)
            .fetch_all(pool)
            .await?;
    let now = now_rfc3339();
    let mut kept = HashSet::new();
    let mut tx = pool.begin_write().await?;
    for file in &sorted {
        for paragraph in &file.paragraphs {
            let item = NewMemory {
                kind: file.kind,
                text: paragraph,
                source: SOURCE_AGENT_MEMORY,
                source_ref: &file.path,
                project_id: None,
            };
            if let Some(id) = remember_on(&mut *tx, item, &now).await? {
                if !before.contains(&id) && !kept.contains(&id) {
                    report.added += 1;
                }
                kept.insert(id);
            }
        }
    }
    for id in mirrored_before.iter().filter(|id| !kept.contains(*id)) {
        sqlx::query("DELETE FROM supervisor_memory WHERE memory_id = ? AND source = ?")
            .bind(id)
            .bind(SOURCE_AGENT_MEMORY)
            .execute(&mut *tx)
            .await?;
        report.removed += 1;
    }
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(MIRROR_KEY)
    .bind(&fingerprint)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(report)
}

/// One injected row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryLine {
    pub memory_id: String,
    pub kind: MemoryKind,
    pub text: String,
    /// Distinct distinctive tokens the row shares with the situation.
    pub score: usize,
}

/// Quotes a lowercase keyword token for an FTS5 column-restricted `MATCH` clause.
fn fts5_keyword_term(token: &str) -> String {
    format!("keywords:\"{}\"", token.replace('"', "\"\""))
}

/// The `limit` rows most relevant to `situation` (optionally limited to rows of no project or
/// of `project_id`): ranked by how many distinctive tokens they share with it, then by kind
/// ([`MemoryKind::rank`]), then newest first. A token found in more than one row in twenty (and
/// in more than three rows) is not distinctive and never counts, so common words do not match. A row
/// must share at least `min_shared` distinctive tokens.
pub async fn relevant(
    pool: &SqlitePool,
    situation: &[&str],
    project_id: Option<&str>,
    limit: usize,
    min_shared: usize,
) -> Result<Vec<MemoryLine>, SupervisorError> {
    let wanted: HashSet<String> = situation.iter().flat_map(|text| keywords(text)).collect();
    if wanted.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    match relevant_fts5(pool, &wanted, project_id, limit, min_shared).await {
        Ok(lines) => Ok(lines),
        Err(error) => {
            tracing::debug!(
                %error,
                "owner_memory FTS5 pre-filter unavailable; falling back to full scan"
            );
            relevant_full_scan(pool, &wanted, project_id, limit, min_shared).await
        }
    }
}

async fn relevant_fts5(
    pool: &SqlitePool,
    wanted: &HashSet<String>,
    project_id: Option<&str>,
    limit: usize,
    min_shared: usize,
) -> Result<Vec<MemoryLine>, SupervisorError> {
    let total_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_memory WHERE kind NOT IN ('lesson','note')",
    )
    .fetch_one(pool)
    .await?;
    if total_rows <= 0 {
        return Ok(Vec::new());
    }
    let common = (usize::try_from(total_rows).unwrap_or(0) / 20).max(3);
    let cutoff = i64::try_from(common.saturating_add(1)).unwrap_or(i64::MAX);
    let min_hits = min_shared.max(1);

    let mut sorted_wanted: Vec<&str> = wanted.iter().map(String::as_str).collect();
    sorted_wanted.sort_unstable();
    let mut distinctive: HashSet<String> = HashSet::new();
    let mut distinctive_terms: Vec<String> = Vec::new();
    for token in sorted_wanted {
        let term = fts5_keyword_term(token);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM (
                 SELECT 1 FROM supervisor_memory_fts f
                 JOIN supervisor_memory m ON m.rowid = f.rowid
                 WHERE supervisor_memory_fts MATCH ?1
                   AND m.kind NOT IN ('lesson','note')
                 LIMIT ?2
             )",
        )
        .bind(&term)
        .bind(cutoff)
        .fetch_one(pool)
        .await?;
        if count > 0 && usize::try_from(count).unwrap_or(usize::MAX) <= common {
            distinctive.insert(token.to_owned());
            distinctive_terms.push(term);
        }
    }
    if distinctive.len() < min_hits {
        return Ok(Vec::new());
    }

    let match_query = distinctive_terms.join(" OR ");
    let candidate_limit = i64::try_from(limit.saturating_mul(16).clamp(256, 1024)).unwrap_or(256);
    let rows: Vec<(String, String, String, String, Option<String>, String)> = match project_id {
        Some(project) => {
            sqlx::query_as(
                "SELECT m.memory_id, m.kind, m.text, m.keywords, m.project_id, m.updated_at
                   FROM supervisor_memory_fts f
                   JOIN supervisor_memory m ON m.rowid = f.rowid
                  WHERE supervisor_memory_fts MATCH ?1
                    AND m.kind NOT IN ('lesson','note')
                    AND (m.project_id IS NULL OR m.project_id = ?2)
                  ORDER BY bm25(supervisor_memory_fts)
                  LIMIT ?3",
            )
            .bind(&match_query)
            .bind(project)
            .bind(candidate_limit)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT m.memory_id, m.kind, m.text, m.keywords, m.project_id, m.updated_at
                   FROM supervisor_memory_fts f
                   JOIN supervisor_memory m ON m.rowid = f.rowid
                  WHERE supervisor_memory_fts MATCH ?1
                    AND m.kind NOT IN ('lesson','note')
                    AND m.project_id IS NULL
                  ORDER BY bm25(supervisor_memory_fts)
                  LIMIT ?2",
            )
            .bind(&match_query)
            .bind(candidate_limit)
            .fetch_all(pool)
            .await?
        }
    };

    let mut hits: Vec<(MemoryLine, String)> = rows
        .iter()
        .filter_map(|(id, kind, text, row_keywords, _, seen_at)| {
            let kind = MemoryKind::parse(kind)?;
            let score = row_keywords
                .split(' ')
                .filter(|token| distinctive.contains(*token))
                .collect::<HashSet<_>>()
                .len();
            (score >= min_hits).then(|| {
                (
                    MemoryLine {
                        memory_id: id.clone(),
                        kind,
                        text: text.clone(),
                        score,
                    },
                    seen_at.clone(),
                )
            })
        })
        .collect();
    hits.sort_by(|(a, a_seen), (b, b_seen)| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.kind.rank().cmp(&b.kind.rank()))
            .then_with(|| b_seen.cmp(a_seen))
            .then_with(|| a.memory_id.cmp(&b.memory_id))
    });
    hits.truncate(limit);
    Ok(hits.into_iter().map(|(line, _)| line).collect())
}

async fn relevant_full_scan(
    pool: &SqlitePool,
    wanted: &HashSet<String>,
    project_id: Option<&str>,
    limit: usize,
    min_shared: usize,
) -> Result<Vec<MemoryLine>, SupervisorError> {
    let rows: Vec<(String, String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT memory_id, kind, text, keywords, project_id, updated_at FROM supervisor_memory
          WHERE kind NOT IN ('lesson','note')",
    )
    .fetch_all(pool)
    .await?;
    let mut frequency: HashMap<&str, usize> = HashMap::new();
    for (_, _, _, row_keywords, _, _) in &rows {
        for token in row_keywords
            .split(' ')
            .filter(|token| wanted.contains(*token))
        {
            *frequency.entry(token).or_default() += 1;
        }
    }
    let common = (rows.len() / 20).max(3);
    let mut hits: Vec<(MemoryLine, String)> = rows
        .iter()
        .filter(|(_, _, _, _, project, _)| project.is_none() || project.as_deref() == project_id)
        .filter_map(|(id, kind, text, row_keywords, _, seen_at)| {
            let kind = MemoryKind::parse(kind)?;
            let score = row_keywords
                .split(' ')
                .collect::<HashSet<_>>()
                .into_iter()
                .filter(|token| {
                    wanted.contains(*token)
                        && frequency.get(token).is_some_and(|count| *count <= common)
                })
                .count();
            (score >= min_shared.max(1)).then(|| {
                (
                    MemoryLine {
                        memory_id: id.clone(),
                        kind,
                        text: text.clone(),
                        score,
                    },
                    seen_at.clone(),
                )
            })
        })
        .collect();
    hits.sort_by(|(a, a_seen), (b, b_seen)| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.kind.rank().cmp(&b.kind.rank()))
            .then_with(|| b_seen.cmp(a_seen))
            .then_with(|| a.memory_id.cmp(&b.memory_id))
    });
    hits.truncate(limit);
    Ok(hits.into_iter().map(|(line, _)| line).collect())
}

/// One row as a single line that cannot close the fence or start another line.
fn fenced_line(line: &MemoryLine) -> String {
    let flat: String = line
        .text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .replace('`', "'");
    let flat: String = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = flat.chars().take(MAX_LINE_CHARS).collect();
    format!("- [{}] {cut}", line.kind.as_str())
}

/// The injected block of `lines`, or `None` when there are none.
pub fn block(lines: &[MemoryLine]) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let mut out = format!("{INJECTION_HEADER}\n{FENCE_OPEN}\n");
    for line in lines {
        out.push_str(&fenced_line(line));
        out.push('\n');
    }
    out.push_str(FENCE_CLOSE);
    Some(out)
}

/// The rows of `ids` that are still kept.
pub(super) async fn kept_lines(
    pool: &SqlitePool,
    ids: &[&str],
) -> Result<Vec<MemoryLine>, SupervisorError> {
    let mut lines = Vec::with_capacity(ids.len());
    for id in ids {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT kind, text FROM supervisor_memory WHERE memory_id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await?;
        if let Some((kind, text)) = row {
            if let Some(kind) = MemoryKind::parse(&kind) {
                lines.push(MemoryLine {
                    memory_id: (*id).to_owned(),
                    kind,
                    text,
                    score: 0,
                });
            }
        }
    }
    Ok(lines)
}

/// Counts an injection of `lines`. Bookkeeping only: a failure is logged.
pub(super) async fn note_injected(pool: &SqlitePool, lines: &[MemoryLine]) {
    let now = now_rfc3339();
    for line in lines {
        if let Err(error) = sqlx::query(
            "UPDATE supervisor_memory SET injected = injected + 1, last_injected_at = ?
              WHERE memory_id = ?",
        )
        .bind(&now)
        .bind(&line.memory_id)
        .execute(pool)
        .await
        {
            tracing::warn!(%error, "an owner memory injection was not counted");
            return;
        }
    }
}

/// Lines a worker instruction or a decision carries at most.
pub const CONTEXT_LINES: usize = 8;
/// Lines a conversation turn carries at most.
pub const CONVERSATION_LINES: usize = 5;

/// The fenced owner-memory block relevant to `situation`, counted as injected; `None` when no
/// row is relevant or the store cannot be read (a read failure never blocks the caller).
pub async fn context_block(
    pool: &SqlitePool,
    situation: &[&str],
    project_id: Option<&str>,
    limit: usize,
) -> Option<String> {
    let lines = match relevant(pool, situation, project_id, limit, 2).await {
        Ok(lines) => lines,
        Err(error) => {
            tracing::warn!(%error, "owner memory was not read; continuing without it");
            return None;
        }
    };
    let block = block(&lines)?;
    note_injected(pool, &lines).await;
    Some(block)
}

/// `message` with the owner memory relevant to it in front, for one conversation turn. In
/// front, so a trailer the message ends with (the addressed sessions) stays its end.
pub async fn conversation_message(pool: &SqlitePool, message: &str) -> String {
    match context_block(pool, &[message], None, CONVERSATION_LINES).await {
        Some(block) => format!("{block}\n\n{message}"),
        None => message.to_owned(),
    }
}

/// When and how often the owner-message log is digested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestPolicy {
    /// Least time between two digests.
    pub interval: Duration,
    /// Most digests per UTC day.
    pub per_day: u32,
}

impl Default for DigestPolicy {
    fn default() -> Self {
        Self {
            interval: Duration::hours(DEFAULT_DIGEST_HOURS),
            per_day: DEFAULT_DIGESTS_PER_DAY,
        }
    }
}

impl DigestPolicy {
    /// `FERRYX_HUB_OWNER_MEMORY_DIGEST_HOURS` (1-168) and
    /// `FERRYX_HUB_OWNER_MEMORY_DIGESTS_PER_DAY` (0-24; 0 turns digests off), else the defaults.
    pub fn from_env() -> Self {
        let read = |key: &str| {
            crate::hub_env::var(key)
                .ok()
                .and_then(|value| value.trim().parse::<i64>().ok())
        };
        let mut policy = Self::default();
        if let Some(hours) = read(DIGEST_HOURS_ENV).filter(|hours| (1..=168).contains(hours)) {
            policy.interval = Duration::hours(hours);
        }
        if let Some(per_day) = read(DIGESTS_PER_DAY_ENV).filter(|count| (0..=24).contains(count)) {
            policy.per_day = u32::try_from(per_day).unwrap_or(DEFAULT_DIGESTS_PER_DAY);
        }
        policy
    }
}

/// The persisted digest state (`hub_meta` [`DIGEST_KEY`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DigestState {
    /// When the last digest turn was started.
    pub last_at: Option<String>,
    /// UTC day of [`Self::today`].
    pub day: Option<String>,
    /// Digest turns started on [`Self::day`].
    pub today: u32,
    /// The last digest's report.
    pub last: Option<DigestReport>,
}

/// What one [`digest_if_due`] call did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DigestReport {
    /// Whether an engine turn was made.
    pub ran: bool,
    /// Why no turn was made: `nothing_queued`, `not_due`, `daily_limit`, `disabled`.
    pub skipped: Option<String>,
    /// Queued owner messages at the start.
    pub queued: usize,
    /// Owner messages the turn carried.
    pub items: usize,
    /// Facts the answer added to owner memory.
    pub stored: usize,
    pub source_id: Option<String>,
    pub error: Option<String>,
}

pub async fn digest_state(pool: &SqlitePool) -> Result<DigestState, SupervisorError> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(DIGEST_KEY)
        .fetch_optional(pool)
        .await?;
    Ok(stored
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default())
}

async fn save_digest_state(pool: &SqlitePool, state: &DigestState) -> Result<(), SupervisorError> {
    let value = serde_json::to_string(state)
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(DIGEST_KEY)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

/// Asks for a digest at the next [`digest_if_due`] even inside the interval (a lead
/// compaction): the daily limit still holds. Bookkeeping only: a failure is logged.
pub async fn request_digest(pool: &SqlitePool) {
    if let Err(error) = sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(DIGEST_REQUEST_KEY)
    .bind(now_rfc3339())
    .execute(pool)
    .await
    {
        tracing::warn!(%error, "an owner-memory digest request was not recorded");
    }
}

/// Owner messages waiting for the next digest.
pub async fn queued_count(pool: &SqlitePool) -> Result<usize, SupervisorError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_memory_sources WHERE action = 'ingest' AND state = ?",
    )
    .bind(QUEUED)
    .fetch_one(pool)
    .await?;
    Ok(usize::try_from(count).unwrap_or(0))
}

/// The digest turn's text for `items` (`(source id, body)`, oldest first).
pub fn digest_text(items: &[(String, String)]) -> String {
    let mut out = format!(
        "Owner-memory digest: {} owner message(s) since the last digest, oldest first. Learn only \
         what stays true about the owner: standing preferences, the people they work with, their \
         systems and accounts, recurring decisions. One-off task requests are not memory. Then \
         answer with one JSON object only:\n\
         {{\"memories\": [{{\"kind\": \"preference|fact|person|system\", \"text\": \"<one \
         self-contained sentence>\"}}]}}\n\
         At most {MAX_DIGEST_FACTS} entries; an empty list when nothing is durable.\n",
        items.len()
    );
    for (index, (source, body)) in items.iter().enumerate() {
        out.push_str(&format!(
            "\n--- message {} ({source})\n{}\n",
            index + 1,
            body.trim()
        ));
    }
    out
}

/// The facts of a digest answer: `(kind, text)` of every valid entry, at most
/// [`MAX_DIGEST_FACTS`]. An answer that is not the asked JSON yields none.
pub fn digest_facts(reply: &str) -> Vec<(MemoryKind, String)> {
    let Some(value) = crate::judge::parse_json_loose(reply) else {
        return Vec::new();
    };
    value
        .get("memories")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let kind = MemoryKind::parse(entry.get("kind")?.as_str()?)?;
            let text = normalized(entry.get("text")?.as_str()?);
            (!text.is_empty()).then_some((kind, text.chars().take(MAX_LINE_CHARS).collect()))
        })
        .take(MAX_DIGEST_FACTS)
        .collect()
}

/// Moves the queued log rows `ids` to `ingested`.
async fn settle_ingested(pool: &SqlitePool, ids: &[String]) -> Result<(), SupervisorError> {
    let now = now_rfc3339();
    for id in ids {
        sqlx::query(
            "UPDATE supervisor_memory_sources SET state = 'ingested', last_error = NULL, updated_at = ?
              WHERE source_id = ? AND state = ?",
        )
        .bind(&now)
        .bind(id)
        .bind(QUEUED)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Digests the owner-message log when it is due: nothing queued, a digest within
/// `policy.interval`, or `policy.per_day` digests already started this UTC day make no engine
/// call. Otherwise one owner-ingest turn carries the oldest queued messages (at most
/// [`MAX_DIGEST_ITEMS`] and [`MAX_DIGEST_CHARS`]); the facts it answers are stored as
/// `digest` rows and the carried messages settle `ingested`. The turn counts against the
/// interval and the day before it is sent, so a failing engine is asked at most
/// `policy.per_day` times a day; a failed turn leaves the messages queued with the error.
pub async fn digest_if_due(
    pool: &SqlitePool,
    memory: &dyn OwnerMemory,
    now: DateTime<Utc>,
    policy: DigestPolicy,
) -> Result<DigestReport, SupervisorError> {
    let mut report = DigestReport {
        queued: queued_count(pool).await?,
        ..DigestReport::default()
    };
    let mut state = digest_state(pool).await?;
    let today = now.date_naive().to_string();
    let requested: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(DIGEST_REQUEST_KEY)
        .fetch_optional(pool)
        .await?;
    let skip = if report.queued == 0 {
        Some("nothing_queued")
    } else if policy.per_day == 0 {
        Some("disabled")
    } else if requested.is_none()
        && state
            .last_at
            .as_deref()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| now < at.with_timezone(&Utc) + policy.interval)
    {
        Some("not_due")
    } else if state.day.as_deref() == Some(today.as_str()) && state.today >= policy.per_day {
        Some("daily_limit")
    } else {
        None
    };
    if let Some(reason) = skip {
        report.skipped = Some(reason.to_owned());
        return Ok(report);
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT source_id, body FROM supervisor_memory_sources
          WHERE action = 'ingest' AND state = ? ORDER BY created_at, rowid LIMIT ?",
    )
    .bind(QUEUED)
    .bind(i64::try_from(MAX_DIGEST_ITEMS).unwrap_or(i64::MAX))
    .fetch_all(pool)
    .await?;
    let mut items = Vec::new();
    let mut chars = 0usize;
    for (source, body) in rows {
        let size = body.chars().count();
        if !items.is_empty() && chars + size > MAX_DIGEST_CHARS {
            break;
        }
        chars += size;
        let body: String = body.chars().take(MAX_DIGEST_CHARS).collect();
        items.push((source, body));
    }
    let ids: Vec<String> = items.iter().map(|(source, _)| source.clone()).collect();
    let source_id = format!("digest:{}", crate::usage::sha256_hex(ids.join("\u{0}")));
    report.items = items.len();
    report.source_id = Some(source_id.clone());
    if state.day.as_deref() != Some(today.as_str()) {
        state.day = Some(today);
        state.today = 0;
    }
    state.today += 1;
    state.last_at = Some(now.to_rfc3339());
    save_digest_state(pool, &state).await?;
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(DIGEST_REQUEST_KEY)
        .execute(pool)
        .await?;
    report.ran = true;
    let cause = crate::usage::CallCause::new(DIGEST_CAUSE).events([source_id.clone()]);
    let outcome = crate::usage::with_cause(
        cause,
        memory.ingest_owner_text(&source_id, &digest_text(&items)),
    )
    .await;
    match outcome {
        Ok(learned) => {
            if let IngestOutcome::Learned { reply } = learned {
                let stamp = now_rfc3339();
                for (kind, text) in digest_facts(&reply) {
                    let item = NewMemory {
                        kind,
                        text: &text,
                        source: SOURCE_DIGEST,
                        source_ref: &source_id,
                        project_id: None,
                    };
                    let existed: Option<i64> =
                        sqlx::query_scalar("SELECT 1 FROM supervisor_memory WHERE memory_id = ?")
                            .bind(memory_id(&text))
                            .fetch_optional(pool)
                            .await?;
                    if remember_on(pool, item, &stamp).await?.is_some() && existed.is_none() {
                        report.stored += 1;
                    }
                }
            }
            settle_ingested(pool, &ids).await?;
        }
        Err(fault) => {
            let code = fault.code().to_owned();
            tracing::warn!(code = %code, items = ids.len(), "the owner-memory digest failed; its messages stay queued");
            let now = now_rfc3339();
            for id in &ids {
                sqlx::query("UPDATE supervisor_memory_sources SET last_error = ?, updated_at = ? WHERE source_id = ?")
                    .bind(&code)
                    .bind(&now)
                    .bind(id)
                    .execute(pool)
                    .await?;
            }
            report.error = Some(code);
        }
    }
    state.last = Some(report.clone());
    save_digest_state(pool, &state).await?;
    Ok(report)
}

/// Stored rows ordered by text, at most `limit`: `(kind, text, source_ref)`.
pub async fn list(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<(String, String, String)>, SupervisorError> {
    Ok(sqlx::query_as(
        "SELECT kind, text, source_ref FROM supervisor_memory
          WHERE kind NOT IN ('lesson','note') ORDER BY text LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// [`digest_if_due`] at the current time with [`DigestPolicy::from_env`].
pub async fn digest_now(
    pool: &SqlitePool,
    memory: &dyn OwnerMemory,
) -> Result<DigestReport, SupervisorError> {
    digest_if_due(pool, memory, Utc::now(), DigestPolicy::from_env()).await
}

/// Counts and the digest state for health surfaces: rows per kind, queued owner messages, the
/// last digest.
pub async fn summary(pool: &SqlitePool) -> Result<Value, SupervisorError> {
    let kinds: Vec<(String, i64)> = sqlx::query_as(
        "SELECT kind, COUNT(*) FROM supervisor_memory
          WHERE kind NOT IN ('lesson','note') GROUP BY kind ORDER BY kind",
    )
    .fetch_all(pool)
    .await?;
    let mut by_kind = serde_json::Map::new();
    let mut total = 0;
    for (kind, count) in kinds {
        total += count;
        by_kind.insert(kind, json!(count));
    }
    Ok(json!({
        "memories": total,
        "byKind": by_kind,
        "queuedOwnerMessages": queued_count(pool).await?,
        "digest": digest_state(pool).await?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn explain_plan(pool: &SqlitePool, sql: &str) -> Vec<String> {
        sqlx::query_as::<_, (i64, i64, i64, String)>(&format!("EXPLAIN QUERY PLAN {sql}"))
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect()
    }

    #[tokio::test]
    async fn owner_memory_relevant_uses_fts5_and_covering_index() {
        let pool = crate::storage::memory().await.unwrap();

        let count_plan = explain_plan(
            &pool,
            "SELECT COUNT(*) FROM supervisor_memory WHERE kind NOT IN ('lesson','note')",
        )
        .await;
        assert!(
            count_plan
                .iter()
                .any(|d| d.contains("COVERING INDEX idx_supervisor_memory_owner_kind")),
            "owner count should use partial covering index: {count_plan:?}"
        );

        let fts_plan = explain_plan(
            &pool,
            "SELECT m.memory_id, m.kind, m.text, m.keywords, m.project_id, m.updated_at
               FROM supervisor_memory_fts f
               JOIN supervisor_memory m ON m.rowid = f.rowid
              WHERE supervisor_memory_fts MATCH 'keywords:\"tailscale\" OR keywords:\"ssh\"'
                AND m.kind NOT IN ('lesson','note')
                AND m.project_id IS NULL
              ORDER BY bm25(supervisor_memory_fts)
              LIMIT 256",
        )
        .await;
        assert!(
            fts_plan.iter().any(|d| d.contains("VIRTUAL TABLE INDEX")),
            "candidate lookup should use FTS5 virtual table index: {fts_plan:?}"
        );
        assert!(
            fts_plan
                .iter()
                .any(|d| d.contains("SEARCH m USING INTEGER PRIMARY KEY")),
            "candidate lookup should join supervisor_memory by rowid: {fts_plan:?}"
        );
    }

    #[tokio::test]
    async fn owner_memory_fts5_migration_rebuilds_existing_rows_and_triggers_stay_in_sync() {
        let pool = crate::storage::memory().await.unwrap();

        // Simulate a pre-FTS5 database that already contains rows before 0960 runs.
        sqlx::raw_sql(
            "DROP TRIGGER IF EXISTS supervisor_memory_fts_ai;
             DROP TRIGGER IF EXISTS supervisor_memory_fts_ad;
             DROP TRIGGER IF EXISTS supervisor_memory_fts_au;
             DROP TABLE IF EXISTS supervisor_memory_fts;",
        )
        .execute(&pool)
        .await
        .unwrap();

        remember(
            &pool,
            NewMemory {
                kind: MemoryKind::Preference,
                text: "Always connect to bastion via tailscale wireguard",
                source: SOURCE_OWNER,
                source_ref: "pre-fts",
                project_id: None,
            },
        )
        .await
        .unwrap();

        // Apply 0960 migration SQL directly to verify idempotent creation + one-time rebuild.
        sqlx::raw_sql(include_str!(
            "../../../ferryx-hub-core/migrations/0960_hub_sqlite_indexes_and_fts5.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let pre_hits = relevant(&pool, &["tailscale bastion"], None, 5, 2)
            .await
            .unwrap();
        assert_eq!(pre_hits.len(), 1);
        let pre_id = pre_hits[0].memory_id.clone();

        // INSERT trigger indexes newly remembered rows.
        remember(
            &pool,
            NewMemory {
                kind: MemoryKind::Fact,
                text: "Deploy staging clusters on kubernetes euwest",
                source: SOURCE_DIGEST,
                source_ref: "post-fts",
                project_id: None,
            },
        )
        .await
        .unwrap();
        let inserted_hits = relevant(&pool, &["kubernetes euwest"], None, 5, 2)
            .await
            .unwrap();
        assert_eq!(inserted_hits.len(), 1);

        // Non-FTS UPDATE (updated_at / injected) preserves existing FTS entries cleanly.
        sqlx::query(
            "UPDATE supervisor_memory SET injected = injected + 1, updated_at = '2026-12-30T12:00:00Z'
              WHERE memory_id = ?",
        )
        .bind(&pre_id)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            relevant(&pool, &["tailscale bastion"], None, 5, 2)
                .await
                .unwrap()
                .len(),
            1
        );

        // UPDATE OF text, keywords replaces the old FTS terms with the new ones.
        sqlx::query("UPDATE supervisor_memory SET text = ?, keywords = ? WHERE memory_id = ?")
            .bind("Always connect via nebula overlay")
            .bind(keywords("Always connect via nebula overlay").join(" "))
            .bind(&pre_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(relevant(&pool, &["tailscale bastion"], None, 5, 2)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            relevant(&pool, &["nebula overlay"], None, 5, 2)
                .await
                .unwrap()
                .len(),
            1
        );

        // DELETE trigger removes forgotten rows from FTS.
        assert_eq!(forget(&pool, &pre_id).await.unwrap(), Some(true));
        assert!(relevant(&pool, &["nebula overlay"], None, 5, 1)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn owner_memory_relevant_matches_full_scan_across_unicode_punctuation_and_common_tokens()
    {
        let pool = crate::storage::memory().await.unwrap();

        // Seed 25 rows containing the common word "commonword" so it exceeds max(25/20, 3) = 3.
        for i in 0..25usize {
            remember(
                &pool,
                NewMemory {
                    kind: MemoryKind::Fact,
                    text: &format!("commonword filler entry number {i:02} alpha{i:02}"),
                    source: SOURCE_DIGEST,
                    source_ref: "seed",
                    project_id: None,
                },
            )
            .await
            .unwrap();
        }

        // Seed diverse Unicode, diacritic, punctuation, FTS5 reserved words, and project-scoped rows.
        for (kind, text, project) in [
            (
                MemoryKind::Preference,
                "대표님은 항상 카페 café 에서 세금계산서 검토를 선호합니다",
                None,
            ),
            (
                MemoryKind::System,
                "Use OR and NOT carefully with NEAR queries in C++ foo-bar \"quoted\" configs",
                None,
            ),
            (
                MemoryKind::Person,
                "Minji handles Tailscale WireGuard bastion SSH keys for proj-a",
                Some("proj-a"),
            ),
            (
                MemoryKind::Fact,
                "Tailscale bastion SSH keys for proj-b are rotated weekly",
                Some("proj-b"),
            ),
        ] {
            remember(
                &pool,
                NewMemory {
                    kind,
                    text,
                    source: SOURCE_OWNER,
                    source_ref: "diverse",
                    project_id: project,
                },
            )
            .await
            .unwrap();
        }

        // Insert a lesson row that must be ignored by owner memory recall.
        sqlx::query(
            "INSERT INTO supervisor_memory
                (memory_id, kind, text, source, source_ref, project_id, keywords,
                 domain, rationale, state, created_at, updated_at)
             VALUES ('lesson-1', 'lesson', 'Tailscale bastion SSH lesson', 'reflection', 'r', 'proj-a',
                     'tailscale bastion ssh lesson', 'goal', 'r', 'effective', '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let cases: &[(&[&str], Option<&str>, usize, usize)] = &[
            (&["commonword"], None, 5, 1),
            (&["commonword alpha07"], None, 5, 1),
            (&["대표님은 카페 café 세금계산서"], None, 5, 2),
            (&["OR NOT NEAR C++ foo-bar \"quoted\""], None, 5, 2),
            (&["Tailscale bastion SSH"], None, 5, 2),
            (&["Tailscale bastion SSH"], Some("proj-a"), 5, 2),
            (&["Tailscale bastion SSH"], Some("proj-b"), 5, 2),
            (&["!!! ??? ..."], None, 5, 1),
        ];

        for (situation, project, limit, min_shared) in cases {
            let wanted: HashSet<String> = situation.iter().flat_map(|t| keywords(t)).collect();
            let got = relevant(&pool, situation, *project, *limit, *min_shared)
                .await
                .unwrap();
            let expected = if wanted.is_empty() || *limit == 0 {
                Vec::new()
            } else {
                relevant_full_scan(&pool, &wanted, *project, *limit, *min_shared)
                    .await
                    .unwrap()
            };
            assert_eq!(
                got, expected,
                "parity mismatch for situation={situation:?} project={project:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_owner_memory_relevant_50k() {
        let pool = crate::storage::memory().await.unwrap();
        let mut tx = pool.begin_write().await.unwrap();
        for i in 0..50_000usize {
            let id = format!("mem-{i:06}");
            let text = if i % 10_000 == 42 {
                format!("Owner uses tailscale bastion ssh wireguard cluster node{i}")
            } else {
                format!(
                    "Routine project note bucket{} topic{} detail{} item{i}",
                    i % 200,
                    i % 500,
                    i % 1000
                )
            };
            let kw = keywords(&text).join(" ");
            sqlx::query(
                "INSERT INTO supervisor_memory
                    (memory_id, kind, text, source, source_ref, project_id, keywords, created_at, updated_at)
                 VALUES (?, 'fact', ?, 'digest', 'bench', NULL, ?, '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z')",
            )
            .bind(&id)
            .bind(&text)
            .bind(&kw)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        let t0 = std::time::Instant::now();
        let mut found = 0usize;
        for _ in 0..10 {
            let hits = relevant(&pool, &["tailscale bastion ssh wireguard"], None, 8, 2)
                .await
                .unwrap();
            found = hits.len();
        }
        let avg_ms = (t0.elapsed().as_secs_f64() * 1000.0) / 10.0;
        eprintln!(
            "10WH_BENCH ferryx-hub-supervisor owner_memory_50k relevant_avg_ms={avg_ms:.3} hits={found}"
        );
    }
}
