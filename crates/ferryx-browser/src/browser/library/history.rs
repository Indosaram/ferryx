//! Host-side browsing history in SQLite (`<data>/browser/history.sqlite`): one row per URL with
//! its visit count and last visit, plus a visits table for clear-by-range. Private tabs are never
//! recorded: [`HistoryStore::record_visit`] refuses the private profile. All functions do blocking
//! I/O: call them through `crate::ipc::run_blocking`.
//!
//! Sync: schema version 1 gives each URL a GUID derived from the URL itself ([`history_guid`],
//! so every device names one URL alike), an `updated_at` and the writing `device_id` (empty =
//! this device). Deleting a URL leaves a tombstone, and clearing a time range (or everything)
//! leaves a [`ClearedRange`], so `browser::sync` can union visits across devices without
//! bringing deleted ones back. A version-0 database migrates in place without losing rows.
//!
//! Import lane contract: [`HistoryStore::import`] takes plain [`ImportedVisit`] values (url,
//! title, visit time in ms since the Unix epoch, visit count).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "history.sqlite";
/// Per-URL visit rows kept for range deletes; older rows are trimmed per URL beyond this.
pub const VISITS_PER_URL: i64 = 50;
/// Current schema version (`PRAGMA user_version`).
const SCHEMA_VERSION: i64 = 2;
/// Maximum rows per transaction during bulk history imports to bound WAL growth.
const IMPORT_CHUNK_SIZE: usize = 5_000;
/// Maximum URL ids per `IN (...)` batch when loading visits for sync export.
const VISIT_BATCH_SIZE: usize = 500;
/// Meta key recording when the last bulk import inserted rows, so incremental sync knows when to
/// fall back to a full history export for historical imported timestamps.
const META_LAST_IMPORT_AT: &str = "last_import_at";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub url: String,
    pub title: Option<String>,
    pub visit_count: u32,
    /// Milliseconds since the Unix epoch.
    pub last_visited_at: i64,
    /// Frecency score (visit count weighted by recency) at query time.
    pub frecency: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedVisit {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    pub visited_at: i64,
    #[serde(default = "one")]
    pub visit_count: u32,
}

fn one() -> u32 {
    1
}

/// One URL as sync sees it: live (with visits) or a tombstone (`deleted_at` set, no visits newer
/// than it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryUrlState {
    pub guid: String,
    pub url: String,
    pub title: Option<String>,
    pub visit_count: u32,
    /// Visit times in ms, newest first, at most [`VISITS_PER_URL`].
    pub visits: Vec<i64>,
    pub updated_at: i64,
    pub device_id: String,
    /// Visits at or before this time are deleted everywhere.
    pub deleted_at: Option<i64>,
}

/// "Clear history from `from` to `to`" (ms, half-open), kept so the clear reaches other devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearedRange {
    pub id: String,
    pub from: i64,
    pub to: i64,
    pub created_at: i64,
    pub device_id: String,
}

/// The sync GUID of a URL: the same URL gets the same GUID on every device.
pub fn history_guid(url: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::new()
        .chain_update(b"ferryx-history-guid-v1\0")
        .chain_update(url.trim().as_bytes())
        .finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_bytes(bytes).into_uuid().to_string()
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("history store: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("history store io: {0}")]
    Io(#[from] std::io::Error),
}

pub struct HistoryStore {
    conn: Connection,
}

/// Only http(s) and file pages are history; about:, data:, chrome: and similar are not.
pub fn is_recordable_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("file://")
}

/// Recency-weighted visit count, Firefox-style buckets.
pub fn frecency(visit_count: u32, last_visited_at: i64, now: i64) -> f64 {
    let age_days = (now.saturating_sub(last_visited_at)).max(0) as f64 / 86_400_000.0;
    let weight = if age_days < 4.0 {
        100.0
    } else if age_days < 14.0 {
        70.0
    } else if age_days < 31.0 {
        50.0
    } else if age_days < 90.0 {
        30.0
    } else {
        10.0
    };
    f64::from(visit_count.max(1)) * weight
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn escape_like(term: &str) -> String {
    term.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn quote_fts5_term(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

/// Upserts one url row and adds its visit on `conn`, which the caller wraps in a transaction.
fn insert_row(
    conn: &Connection,
    url: &str,
    title: Option<&str>,
    visited_at: i64,
    count: u32,
) -> Result<(), HistoryError> {
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    let (url_id, visit_count): (i64, i64) = {
        let mut upsert = conn.prepare_cached(
            "INSERT INTO urls (url, title, visit_count, last_visited_at, guid, updated_at, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?4, '')
             ON CONFLICT(url) DO UPDATE SET
                 title = COALESCE(excluded.title, urls.title),
                 visit_count = urls.visit_count + excluded.visit_count,
                 last_visited_at = MAX(urls.last_visited_at, excluded.last_visited_at),
                 updated_at = MAX(urls.updated_at, excluded.updated_at),
                 device_id = ''
             RETURNING id, visit_count",
        )?;
        upsert.query_row(
            params![url, title, count.max(1), visited_at, history_guid(url)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
    };
    {
        let mut insert_visit =
            conn.prepare_cached("INSERT INTO visits (url_id, visited_at) VALUES (?1, ?2)")?;
        insert_visit.execute(params![url_id, visited_at])?;
    }
    if visit_count > VISITS_PER_URL {
        let mut trim = conn.prepare_cached(
            "DELETE FROM visits WHERE url_id = ?1 AND id NOT IN
                 (SELECT id FROM visits WHERE url_id = ?1 ORDER BY visited_at DESC LIMIT ?2)",
        )?;
        trim.execute(params![url_id, VISITS_PER_URL])?;
    }
    Ok(())
}

impl HistoryStore {
    /// `<data>/browser/history.sqlite`.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join(FILE_NAME)
    }

    pub fn open(path: &Path) -> Result<Self, HistoryError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Self::with_connection(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self, HistoryError> {
        Self::with_connection(Connection::open_in_memory()?)
    }

    fn with_connection(conn: Connection) -> Result<Self, HistoryError> {
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS urls (
                 id INTEGER PRIMARY KEY,
                 url TEXT NOT NULL UNIQUE,
                 title TEXT,
                 visit_count INTEGER NOT NULL DEFAULT 0,
                 last_visited_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS visits (
                 id INTEGER PRIMARY KEY,
                 url_id INTEGER NOT NULL REFERENCES urls(id) ON DELETE CASCADE,
                 visited_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS visits_by_time ON visits(visited_at);
             CREATE INDEX IF NOT EXISTS visits_by_url ON visits(url_id);
             CREATE INDEX IF NOT EXISTS urls_by_time ON urls(last_visited_at);
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        let mut store = Self { conn };
        store.migrate()?;
        store.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS tombstones_by_guid ON tombstones(guid);
             CREATE INDEX IF NOT EXISTS tombstones_by_deleted ON tombstones(deleted_at);
             CREATE INDEX IF NOT EXISTS visits_by_url_time ON visits(url_id, visited_at DESC);",
        )?;
        Ok(store)
    }

    /// Runs additive schema migrations in one transaction so a failure leaves the previous version.
    ///
    /// * Version 0 -> 1: sync columns on `urls` (backfilled from each row), `tombstones` and
    ///   `cleared_ranges` tables.
    /// * Version 1 -> 2: covering visit-time index, `urls(updated_at)` index for delta sync, and
    ///   external-content FTS5 trigram index `urls_fts` with sync triggers + one-time rebuild.
    fn migrate(&mut self) -> Result<(), HistoryError> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if version < 1 {
            tx.execute_batch(
                "ALTER TABLE urls ADD COLUMN guid TEXT;
                 ALTER TABLE urls ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE urls ADD COLUMN device_id TEXT NOT NULL DEFAULT '';
                 UPDATE urls SET updated_at = last_visited_at;
                 CREATE TABLE IF NOT EXISTS tombstones (
                     url TEXT PRIMARY KEY,
                     guid TEXT NOT NULL,
                     deleted_at INTEGER NOT NULL,
                     device_id TEXT NOT NULL DEFAULT ''
                 );
                 CREATE TABLE IF NOT EXISTS cleared_ranges (
                     id TEXT PRIMARY KEY,
                     from_ms INTEGER NOT NULL,
                     to_ms INTEGER NOT NULL,
                     created_at INTEGER NOT NULL,
                     device_id TEXT NOT NULL DEFAULT ''
                 );",
            )?;
            {
                let urls: Vec<(i64, String)> = tx
                    .prepare("SELECT id, url FROM urls")?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                let mut update = tx.prepare("UPDATE urls SET guid = ?2 WHERE id = ?1")?;
                for (id, url) in urls {
                    update.execute(params![id, history_guid(&url)])?;
                }
            }
            tx.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS urls_by_guid ON urls(guid);")?;
        }
        if version < 2 {
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS visits_by_url_time ON visits(url_id, visited_at DESC);
                 CREATE INDEX IF NOT EXISTS urls_by_updated ON urls(updated_at);
                 CREATE VIRTUAL TABLE IF NOT EXISTS urls_fts USING fts5(
                     url,
                     title,
                     content='urls',
                     content_rowid='id',
                     tokenize='trigram'
                 );
                 CREATE TRIGGER IF NOT EXISTS urls_fts_ai AFTER INSERT ON urls BEGIN
                     INSERT INTO urls_fts(rowid, url, title) VALUES (new.id, new.url, new.title);
                 END;
                 CREATE TRIGGER IF NOT EXISTS urls_fts_ad AFTER DELETE ON urls BEGIN
                     INSERT INTO urls_fts(urls_fts, rowid, url, title)
                     VALUES ('delete', old.id, old.url, old.title);
                 END;
                 CREATE TRIGGER IF NOT EXISTS urls_fts_au AFTER UPDATE OF url, title ON urls BEGIN
                     INSERT INTO urls_fts(urls_fts, rowid, url, title)
                     VALUES ('delete', old.id, old.url, old.title);
                     INSERT INTO urls_fts(rowid, url, title) VALUES (new.id, new.url, new.title);
                 END;
                 INSERT INTO urls_fts(urls_fts) VALUES('rebuild');",
            )?;
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    /// Records one visit. Returns false (and stores nothing) for a private tab or a URL that is
    /// not history (about:blank, data:, ...).
    pub fn record_visit(
        &mut self,
        url: &str,
        title: Option<&str>,
        visited_at: i64,
        private: bool,
    ) -> Result<bool, HistoryError> {
        if private || !is_recordable_url(url) {
            return Ok(false);
        }
        self.insert(url.trim(), title, visited_at, 1)?;
        Ok(true)
    }

    fn insert(
        &mut self,
        url: &str,
        title: Option<&str>,
        visited_at: i64,
        count: u32,
    ) -> Result<(), HistoryError> {
        let tx = self.conn.transaction()?;
        insert_row(&tx, url, title, visited_at, count)?;
        tx.commit()?;
        Ok(())
    }

    /// Updates the title of a URL already in history (titles often arrive after the address).
    pub fn update_title(&mut self, url: &str, title: &str) -> Result<(), HistoryError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE urls SET title = ?2, updated_at = MAX(updated_at, ?3), device_id = ''
             WHERE url = ?1 AND COALESCE(title, '') != ?2",
            params![url.trim(), title, now_ms()],
        )?;
        Ok(())
    }

    fn map_entry(row: &rusqlite::Row<'_>, now: i64) -> rusqlite::Result<HistoryEntry> {
        let visit_count: u32 = row.get(2)?;
        let last_visited_at: i64 = row.get(3)?;
        Ok(HistoryEntry {
            url: row.get(0)?,
            title: row.get(1)?,
            visit_count,
            last_visited_at,
            frecency: frecency(visit_count, last_visited_at, now),
        })
    }

    /// Newest first; `query` filters by every whitespace-separated term in url or title;
    /// `before` pages by last visit time (exclusive).
    pub fn list(
        &self,
        query: &str,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<HistoryEntry>, HistoryError> {
        let now = now_ms();
        let before_ms = before.unwrap_or(i64::MAX);
        let limit = limit.min(10_000);
        let raw_terms: Vec<&str> = query.split_whitespace().collect();
        let use_fts = !raw_terms.is_empty()
            && raw_terms
                .iter()
                .all(|term| term.chars().count() >= 3 && !term.contains('\0'));
        if use_fts {
            let match_expr = raw_terms
                .iter()
                .map(|term| quote_fts5_term(term))
                .collect::<Vec<_>>()
                .join(" ");
            let mut statement = self.conn.prepare_cached(
                "SELECT urls.url, urls.title, urls.visit_count, urls.last_visited_at
                 FROM urls_fts
                 JOIN urls ON urls.id = urls_fts.rowid
                 WHERE urls_fts MATCH ?2 AND urls.last_visited_at < ?1
                 ORDER BY urls.last_visited_at DESC
                 LIMIT ?3",
            )?;
            let rows = statement.query_map(
                params![
                    before_ms,
                    match_expr,
                    i64::try_from(limit).unwrap_or(10_000)
                ],
                |row| Self::map_entry(row, now),
            )?;
            return Ok(rows.collect::<Result<Vec<_>, _>>()?);
        }

        let terms: Vec<String> = raw_terms
            .into_iter()
            .map(|t| format!("%{}%", escape_like(&t.to_lowercase())))
            .collect();
        let mut sql = String::from(
            "SELECT url, title, visit_count, last_visited_at FROM urls WHERE last_visited_at < ?1",
        );
        for index in 0..terms.len() {
            let n = index + 2;
            sql.push_str(&format!(
                " AND (lower(url) LIKE ?{n} ESCAPE '\\' OR lower(COALESCE(title, '')) LIKE ?{n} ESCAPE '\\')"
            ));
        }
        sql.push_str(&format!(" ORDER BY last_visited_at DESC LIMIT {limit}"));
        let mut statement = self.conn.prepare(&sql)?;
        let mut values: Vec<rusqlite::types::Value> = vec![before_ms.into()];
        values.extend(terms.into_iter().map(rusqlite::types::Value::from));
        let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
            Self::map_entry(row, now)
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Omnibox candidates: entries matching the query, ranked by frecency (match quality is
    /// scored in the UI, which merges these with bookmarks and open tabs).
    pub fn suggest(&self, query: &str, limit: usize) -> Result<Vec<HistoryEntry>, HistoryError> {
        let mut entries = self.list(query, None, 500)?;
        entries.sort_by(|a, b| {
            b.frecency
                .total_cmp(&a.frecency)
                .then(b.last_visited_at.cmp(&a.last_visited_at))
        });
        entries.truncate(limit);
        Ok(entries)
    }

    /// Deletes a URL and leaves a tombstone so the delete syncs.
    pub fn delete_url(&mut self, url: &str) -> Result<bool, HistoryError> {
        let tx = self.conn.transaction()?;
        let removed = tx.execute("DELETE FROM urls WHERE url = ?1", [url])? > 0;
        if removed {
            tx.execute(
                "INSERT INTO tombstones (url, guid, deleted_at, device_id) VALUES (?1, ?2, ?3, '')
                 ON CONFLICT(url) DO UPDATE SET deleted_at = excluded.deleted_at, device_id = ''",
                params![url, history_guid(url), now_ms()],
            )?;
        }
        tx.commit()?;
        Ok(removed)
    }

    fn record_cleared_range(conn: &Connection, from: i64, to: i64) -> Result<(), HistoryError> {
        conn.execute(
            "INSERT INTO cleared_ranges (id, from_ms, to_ms, created_at, device_id) VALUES (?1, ?2, ?3, ?4, '')",
            params![format!("range-{}", uuid::Uuid::new_v4()), from, to, now_ms()],
        )?;
        Ok(())
    }

    /// Removes every visit in `[from, to)` (ms); URLs left with no visit disappear, the rest get
    /// their last visit and count recomputed. Returns the number of URLs removed.
    pub fn clear_range(&mut self, from: i64, to: i64) -> Result<usize, HistoryError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM visits WHERE visited_at >= ?1 AND visited_at < ?2",
            params![from, to],
        )?;
        // URLs touched in the range that kept no visit row.
        let removed = tx.execute(
            "DELETE FROM urls WHERE last_visited_at >= ?1 AND last_visited_at < ?2
                 AND NOT EXISTS (SELECT 1 FROM visits WHERE visits.url_id = urls.id)",
            params![from, to],
        )?;
        tx.execute(
            "UPDATE urls SET
                 last_visited_at = (SELECT MAX(visited_at) FROM visits WHERE visits.url_id = urls.id),
                 visit_count = MIN(visit_count, (SELECT COUNT(*) FROM visits WHERE visits.url_id = urls.id)),
                 updated_at = MAX(updated_at, ?3)
             WHERE last_visited_at >= ?1 AND last_visited_at < ?2",
            params![from, to, now_ms()],
        )?;
        Self::record_cleared_range(&tx, from, to)?;
        tx.commit()?;
        Ok(removed)
    }

    pub fn clear_all(&mut self) -> Result<(), HistoryError> {
        let tx = self.conn.transaction()?;
        tx.execute_batch("DELETE FROM visits; DELETE FROM urls; DELETE FROM tombstones;")?;
        Self::record_cleared_range(&tx, 0, now_ms().saturating_add(1))?;
        tx.commit()?;
        Ok(())
    }

    /// Loads up to [`VISITS_PER_URL`] deduplicated newest-first visit timestamps per URL id in
    /// bounded `IN (...)` batches using the covering `visits_by_url_time(url_id, visited_at DESC)`
    /// index.
    fn load_visits_batched(&self, url_ids: &[i64]) -> Result<HashMap<i64, Vec<i64>>, HistoryError> {
        let cap = usize::try_from(VISITS_PER_URL).unwrap_or(50);
        let mut by_url: HashMap<i64, Vec<i64>> = HashMap::with_capacity(url_ids.len());
        if url_ids.is_empty() {
            return Ok(by_url);
        }
        for chunk in url_ids.chunks(VISIT_BATCH_SIZE) {
            let mut sql = String::from("SELECT url_id, visited_at FROM visits WHERE url_id IN (");
            for (index, _) in chunk.iter().enumerate() {
                if index > 0 {
                    sql.push(',');
                }
                sql.push('?');
            }
            sql.push_str(") ORDER BY url_id, visited_at DESC");
            let mut statement = self.conn.prepare(&sql)?;
            let mut rows = statement.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(row) = rows.next()? {
                let url_id: i64 = row.get(0)?;
                let visited_at: i64 = row.get(1)?;
                let times = by_url.entry(url_id).or_default();
                if times.len() < cap && times.last() != Some(&visited_at) {
                    times.push(visited_at);
                }
            }
        }
        Ok(by_url)
    }

    /// Live URLs visited at or after `since` (newest first, at most `limit`) plus every
    /// tombstone newer than `since`: what this device offers to sync.
    pub fn sync_export(
        &self,
        since: i64,
        limit: usize,
    ) -> Result<Vec<HistoryUrlState>, HistoryError> {
        self.sync_export_filtered(since, None, limit)
    }

    /// Delta sync export for steady-state pushes after a completed sync: returns only live URLs
    /// within the retention window (`last_visited_at >= since_last_visited`) whose `updated_at >=
    /// since_updated_at` (indexed by `urls_by_updated`), plus tombstones with `deleted_at >=
    /// since_updated_at.max(since_last_visited)`.
    pub fn sync_export_updated_since(
        &self,
        since_last_visited: i64,
        since_updated_at: i64,
        limit: usize,
    ) -> Result<Vec<HistoryUrlState>, HistoryError> {
        self.sync_export_filtered(since_last_visited, Some(since_updated_at), limit)
    }

    fn sync_export_filtered(
        &self,
        since_last_visited: i64,
        since_updated_at: Option<i64>,
        limit: usize,
    ) -> Result<Vec<HistoryUrlState>, HistoryError> {
        type Row = (
            i64,
            Option<String>,
            String,
            Option<String>,
            u32,
            i64,
            String,
            Option<i64>,
        );
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows: Vec<Row> = if let Some(updated_since) = since_updated_at {
            let mut urls = self.conn.prepare_cached(
                "SELECT urls.id, urls.guid, urls.url, urls.title, urls.visit_count, urls.updated_at,
                        urls.device_id, tombstones.deleted_at
                 FROM urls LEFT JOIN tombstones ON tombstones.url = urls.url
                 WHERE urls.updated_at >= ?1 AND urls.last_visited_at >= ?2
                 ORDER BY urls.last_visited_at DESC LIMIT ?3",
            )?;
            let mapped = urls.query_map(
                params![updated_since, since_last_visited, limit_i64],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )?;
            mapped.collect::<Result<_, _>>()?
        } else {
            let mut urls = self.conn.prepare_cached(
                "SELECT urls.id, urls.guid, urls.url, urls.title, urls.visit_count, urls.updated_at,
                        urls.device_id, tombstones.deleted_at
                 FROM urls LEFT JOIN tombstones ON tombstones.url = urls.url
                 WHERE urls.last_visited_at >= ?1 ORDER BY urls.last_visited_at DESC LIMIT ?2",
            )?;
            let mapped = urls.query_map(params![since_last_visited, limit_i64], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })?;
            mapped.collect::<Result<_, _>>()?
        };

        let url_ids: Vec<i64> = rows.iter().map(|row| row.0).collect();
        let mut visits_by_url = self.load_visits_batched(&url_ids)?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, guid, url, title, visit_count, updated_at, device_id, deleted_at) in rows {
            let times = visits_by_url.remove(&id).unwrap_or_default();
            out.push(HistoryUrlState {
                guid: guid.unwrap_or_else(|| history_guid(&url)),
                url,
                title,
                visit_count,
                visits: times,
                updated_at,
                device_id,
                deleted_at,
            });
        }

        let tombstone_since = since_updated_at
            .map(|updated_since| updated_since.max(since_last_visited))
            .unwrap_or(since_last_visited);
        let mut tombstones = self.conn.prepare_cached(
            "SELECT guid, url, deleted_at, device_id FROM tombstones
             WHERE deleted_at >= ?1 AND NOT EXISTS (SELECT 1 FROM urls WHERE urls.url = tombstones.url)",
        )?;
        let dead = tombstones.query_map([tombstone_since], |row| {
            let deleted_at: i64 = row.get(2)?;
            Ok(HistoryUrlState {
                guid: row.get(0)?,
                url: row.get(1)?,
                title: None,
                visit_count: 0,
                visits: Vec::new(),
                updated_at: deleted_at,
                device_id: row.get(3)?,
                deleted_at: Some(deleted_at),
            })
        })?;
        for state in dead {
            out.push(state?);
        }
        Ok(out)
    }

    /// Timestamp (ms since Unix epoch) of the most recent bulk history import that inserted rows,
    /// if any.
    pub fn last_import_at(&self) -> Result<Option<i64>, HistoryError> {
        Ok(self
            .meta(META_LAST_IMPORT_AT)?
            .and_then(|value| value.parse::<i64>().ok()))
    }

    /// The live state of one URL by GUID, or its tombstone.
    pub fn sync_get(&self, guid: &str) -> Result<Option<HistoryUrlState>, HistoryError> {
        let row: Option<(i64, String, Option<String>, u32, i64, String)> = {
            let mut stmt = self.conn.prepare_cached(
                "SELECT id, url, title, visit_count, updated_at, device_id FROM urls WHERE guid = ?1",
            )?;
            let found = stmt
                .query_row([guid], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })
                .optional()?;
            found
        };
        let tombstone: Option<(String, i64, String)> = {
            let mut stmt = self.conn.prepare_cached(
                "SELECT url, deleted_at, device_id FROM tombstones WHERE guid = ?1",
            )?;
            let found = stmt
                .query_row([guid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .optional()?;
            found
        };
        let Some((id, url, title, visit_count, updated_at, device_id)) = row else {
            return Ok(
                tombstone.map(|(url, deleted_at, device_id)| HistoryUrlState {
                    guid: guid.to_string(),
                    url,
                    title: None,
                    visit_count: 0,
                    visits: Vec::new(),
                    updated_at: deleted_at,
                    device_id,
                    deleted_at: Some(deleted_at),
                }),
            );
        };
        let visits: Vec<i64> = {
            let mut stmt = self.conn.prepare_cached(
                "SELECT visited_at FROM visits WHERE url_id = ?1 ORDER BY visited_at DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![id, VISITS_PER_URL], |row| row.get(0))?;
            let collected = rows.collect::<Result<Vec<_>, _>>()?;
            collected
        };
        Ok(Some(HistoryUrlState {
            guid: guid.to_string(),
            url,
            title,
            visit_count,
            visits,
            updated_at,
            device_id,
            deleted_at: tombstone.map(|(_, deleted_at, _)| deleted_at),
        }))
    }

    /// Every cleared range created at or after `since`.
    pub fn cleared_ranges(&self, since: i64) -> Result<Vec<ClearedRange>, HistoryError> {
        let mut statement = self.conn.prepare(
            "SELECT id, from_ms, to_ms, created_at, device_id FROM cleared_ranges WHERE created_at >= ?1 ORDER BY id",
        )?;
        let rows = statement.query_map([since], |row| {
            Ok(ClearedRange {
                id: row.get(0)?,
                from: row.get(1)?,
                to: row.get(2)?,
                created_at: row.get(3)?,
                device_id: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Writes merged sync state in one transaction: each URL's visits, title, count and
    /// tombstone become exactly `states`' values, and remote cleared ranges are recorded and
    /// applied. A URL left with no visit is removed (its tombstone, if any, stays).
    pub fn sync_apply(
        &mut self,
        states: &[HistoryUrlState],
        ranges: &[ClearedRange],
    ) -> Result<(), HistoryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for range in ranges {
            let inserted = tx.execute(
                "INSERT INTO cleared_ranges (id, from_ms, to_ms, created_at, device_id) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO NOTHING",
                params![range.id, range.from, range.to, range.created_at, range.device_id],
            )?;
            if inserted > 0 {
                tx.execute(
                    "DELETE FROM visits WHERE visited_at >= ?1 AND visited_at < ?2",
                    params![range.from, range.to],
                )?;
                tx.execute(
                    "DELETE FROM urls WHERE NOT EXISTS (SELECT 1 FROM visits WHERE visits.url_id = urls.id)",
                    [],
                )?;
                tx.execute(
                    "UPDATE urls SET last_visited_at = (SELECT MAX(visited_at) FROM visits WHERE visits.url_id = urls.id)",
                    [],
                )?;
            }
        }
        for state in states {
            let url = state.url.trim();
            if !is_recordable_url(url) {
                continue;
            }
            match state.deleted_at {
                Some(deleted_at) => {
                    tx.execute(
                        "INSERT INTO tombstones (url, guid, deleted_at, device_id) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(url) DO UPDATE SET deleted_at = excluded.deleted_at, device_id = excluded.device_id",
                        params![url, state.guid, deleted_at, state.device_id],
                    )?;
                }
                None => {
                    tx.execute("DELETE FROM tombstones WHERE url = ?1", [url])?;
                }
            }
            if state.visits.is_empty() {
                tx.execute("DELETE FROM urls WHERE url = ?1", [url])?;
                continue;
            }
            let last = state.visits.iter().copied().max().unwrap_or(0);
            let title = state
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty());
            tx.execute(
                "INSERT INTO urls (url, title, visit_count, last_visited_at, guid, updated_at, device_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(url) DO UPDATE SET title = excluded.title, visit_count = excluded.visit_count,
                     last_visited_at = excluded.last_visited_at, guid = excluded.guid,
                     updated_at = excluded.updated_at, device_id = excluded.device_id",
                params![url, title, state.visit_count.max(1), last, state.guid, state.updated_at, state.device_id],
            )?;
            let url_id: i64 = tx.query_row("SELECT id FROM urls WHERE url = ?1", [url], |row| {
                row.get(0)
            })?;
            tx.execute("DELETE FROM visits WHERE url_id = ?1", [url_id])?;
            for visited_at in state
                .visits
                .iter()
                .take(usize::try_from(VISITS_PER_URL).unwrap_or(50))
            {
                tx.execute(
                    "INSERT INTO visits (url_id, visited_at) VALUES (?1, ?2)",
                    params![url_id, visited_at],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Drops tombstones and cleared ranges older than `before` (ms).
    pub fn prune_sync_markers(&mut self, before: i64) -> Result<(), HistoryError> {
        self.conn
            .execute("DELETE FROM tombstones WHERE deleted_at < ?1", [before])?;
        self.conn
            .execute("DELETE FROM cleared_ranges WHERE created_at < ?1", [before])?;
        Ok(())
    }

    /// Bulk insert for importers and the one-time localStorage migration. Returns rows inserted.
    pub fn import(&mut self, visits: &[ImportedVisit]) -> Result<usize, HistoryError> {
        if visits.is_empty() {
            return Ok(0);
        }
        let mut inserted = 0;
        for chunk in visits.chunks(IMPORT_CHUNK_SIZE) {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for visit in chunk {
                if !is_recordable_url(&visit.url) || visit.visited_at <= 0 {
                    continue;
                }
                insert_row(
                    &tx,
                    visit.url.trim(),
                    visit.title.as_deref(),
                    visit.visited_at,
                    visit.visit_count,
                )?;
                inserted += 1;
            }
            tx.commit()?;
        }
        if inserted > 0 {
            self.set_meta(META_LAST_IMPORT_AT, &now_ms().to_string())?;
        }
        Ok(inserted)
    }

    /// One-time import guarded by meta `key`: the check, every visit and `key = stamp` commit in
    /// one transaction, so a failure leaves nothing behind and a retry starts over. Returns the
    /// rows inserted, or `None` when `key` is already set.
    pub fn import_once(
        &mut self,
        key: &str,
        stamp: &str,
        visits: &[ImportedVisit],
    ) -> Result<Option<usize>, HistoryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let done = tx
            .query_row("SELECT 1 FROM meta WHERE key = ?1", [key], |_| Ok(()))
            .optional()?
            .is_some();
        if done {
            return Ok(None);
        }
        let mut inserted = 0;
        for visit in visits {
            if !is_recordable_url(&visit.url) || visit.visited_at <= 0 {
                continue;
            }
            insert_row(
                &tx,
                visit.url.trim(),
                visit.title.as_deref(),
                visit.visited_at,
                visit.visit_count,
            )?;
            inserted += 1;
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)",
            params![key, stamp],
        )?;
        if inserted > 0 {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![META_LAST_IMPORT_AT, now_ms().to_string()],
            )?;
        }
        tx.commit()?;
        Ok(Some(inserted))
    }

    /// [`Self::import`] for another browser's history: a visit whose url already has a visit at
    /// the same time is a duplicate and is not added again. Returns (inserted, duplicates).
    pub fn import_new(&mut self, visits: &[ImportedVisit]) -> Result<(usize, usize), HistoryError> {
        if visits.is_empty() {
            return Ok((0, 0));
        }
        let (mut inserted, mut duplicates) = (0, 0);
        for chunk in visits.chunks(IMPORT_CHUNK_SIZE) {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for visit in chunk {
                let url = visit.url.trim();
                if !is_recordable_url(url) || visit.visited_at <= 0 {
                    continue;
                }
                let seen: bool = {
                    let mut check = tx.prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM urls WHERE url = ?1 AND (last_visited_at = ?2
                             OR EXISTS (SELECT 1 FROM visits WHERE visits.url_id = urls.id AND visited_at = ?2)))",
                    )?;
                    check.query_row(params![url, visit.visited_at], |row| row.get(0))?
                };
                if seen {
                    duplicates += 1;
                    continue;
                }
                insert_row(
                    &tx,
                    url,
                    visit.title.as_deref(),
                    visit.visited_at,
                    visit.visit_count,
                )?;
                inserted += 1;
            }
            tx.commit()?;
        }
        if inserted > 0 {
            self.set_meta(META_LAST_IMPORT_AT, &now_ms().to_string())?;
        }
        Ok((inserted, duplicates))
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>, HistoryError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn set_meta(&mut self, key: &str, value: &str) -> Result<(), HistoryError> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

impl From<HistoryError> for IpcError {
    fn from(error: HistoryError) -> Self {
        let code = match &error {
            HistoryError::Io(_) => IpcErrorCode::IoError,
            HistoryError::Sql(_) => IpcErrorCode::InternalError,
        };
        IpcError::new(code, error.to_string())
    }
}
