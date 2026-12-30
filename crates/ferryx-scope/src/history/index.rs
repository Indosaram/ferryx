//! Private, disposable cross-provider index. All callers run on a blocking worker.
use super::*;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SCHEMA: &str = "
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS indexed_sources (
 source_id INTEGER PRIMARY KEY, provider TEXT NOT NULL, account_id TEXT NOT NULL DEFAULT 'default',
 path TEXT NOT NULL, locator TEXT NOT NULL, content_hash TEXT NOT NULL, modified_ms INTEGER NOT NULL,
 cwd TEXT, tags TEXT NOT NULL DEFAULT '', scan_epoch INTEGER NOT NULL, entry_json TEXT NOT NULL,
 file_size INTEGER NOT NULL DEFAULT 0, stat_stamp TEXT NOT NULL DEFAULT '', partial INTEGER NOT NULL DEFAULT 0,
 UNIQUE(provider,account_id,path,locator));
CREATE TABLE IF NOT EXISTS messages (
 rowid INTEGER PRIMARY KEY, source_id INTEGER NOT NULL REFERENCES indexed_sources(source_id) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL, message_id TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
 timestamp_ms INTEGER NOT NULL, normalized_text TEXT NOT NULL DEFAULT '');
CREATE INDEX IF NOT EXISTS messages_source ON messages(source_id);
CREATE INDEX IF NOT EXISTS messages_recent ON messages(timestamp_ms);
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(text, content='messages', content_rowid='rowid', tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
 INSERT INTO messages_fts(rowid,text) VALUES (NEW.rowid,NEW.text); END;
CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
 INSERT INTO messages_fts(messages_fts,rowid,text) VALUES ('delete',OLD.rowid,OLD.text); END;
CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
 INSERT INTO messages_fts(messages_fts,rowid,text) VALUES ('delete',OLD.rowid,OLD.text);
 INSERT INTO messages_fts(rowid,text) VALUES (NEW.rowid,NEW.text); END;
CREATE TABLE IF NOT EXISTS index_meta (key TEXT PRIMARY KEY,value TEXT NOT NULL);";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SearchError {
    InvalidRequest,
    DeadlineExceeded,
    Io,
    SourceChanged,
}
impl From<rusqlite::Error> for SearchError {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::OperationInterrupted) => Self::DeadlineExceeded,
            _ => Self::Io,
        }
    }
}
type SearchResult<T> = std::result::Result<T, SearchError>;
/// Columns added after the first schema; an older index gains them in place.
const ADDED_COLUMNS: [(&str, &str); 3] = [
    ("file_size", "INTEGER NOT NULL DEFAULT 0"),
    ("stat_stamp", "TEXT NOT NULL DEFAULT ''"),
    ("partial", "INTEGER NOT NULL DEFAULT 0"),
];
/// `(provider, account_id, path, locator)`: the scan order and the resume cursor of a bounded scan.
type ScanKey = (String, String, String, String);
/// What a refresh learns from metadata alone, before reading any source bytes.
struct SourceStat {
    modified_ms: i64,
    file_size: i64,
    stamp: String,
}
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RefreshStats {
    decoded: usize,
    skipped_unchanged: usize,
}

#[derive(Debug, Clone)]
pub struct HistoryRoot {
    pub provider: CanonicalProvider,
    pub account_id: String,
    pub path: PathBuf,
    /// Relative subtrees or files omitted before decoding.
    pub exclusions: Vec<PathBuf>,
    pub tags: Vec<String>,
}
#[derive(Debug, Clone, Default)]
pub struct HistoryRootSet {
    pub roots: Vec<HistoryRoot>,
}
impl HistoryRootSet {
    /// The profile registry supplies named homes; the resolver also controls env overrides.
    pub fn resolve(
        homes: &[(String, PathBuf)],
        resolver: impl Fn(&Path) -> Vec<(CanonicalProvider, PathBuf)>,
    ) -> Self {
        Self {
            roots: homes
                .iter()
                .flat_map(|(account_id, home)| {
                    resolver(home)
                        .into_iter()
                        .map(move |(provider, path)| HistoryRoot {
                            provider,
                            account_id: account_id.clone(),
                            path,
                            exclusions: vec![],
                            tags: vec![],
                        })
                })
                .collect(),
        }
    }
}
#[derive(Debug, Clone)]
pub struct IndexConfig {
    pub retention: Duration,
    pub max_bytes: u64,
    pub scan_deadline: Duration,
}
impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            retention: Duration::from_secs(30 * 86400),
            max_bytes: 512 * 1024 * 1024,
            scan_deadline: Duration::from_secs(1),
        }
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Coverage {
    pub indexed_sources: u64,
    pub evicted_sources: u64,
    pub excluded_roots: Vec<String>,
    pub cap_reached: bool,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStatus {
    pub coverage: Coverage,
    pub scan_complete: bool,
    pub scan_epoch: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    pub text: String,
    pub matches: Vec<(usize, usize)>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedHit {
    #[serde(flatten)]
    pub entry: Entry,
    pub account_id: String,
    pub message_id: String,
    pub ordinal: usize,
    pub role: String,
    pub snippet: Snippet,
    pub score: f64,
    pub timestamp_ms: i64,
    pub rank_bucket: i64,
    pub rowid: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedSearchPage {
    pub items: Vec<IndexedHit>,
    pub next_cursor: Option<String>,
    pub partial: bool,
    pub warnings: Vec<String>,
    pub coverage: Coverage,
}
pub struct IndexedSearchQuery<'a> {
    pub provider: Option<&'a str>,
    pub account_id: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub tags: &'a [String],
    pub human_only: bool,
    pub query: &'a str,
    pub cursor: Option<&'a str>,
    pub limit: usize,
}

pub struct HistoryIndex {
    conn: Connection,
    path: PathBuf,
    pub config: IndexConfig,
    status: IndexStatus,
    #[cfg(test)]
    stats: RefreshStats,
    /// Ends a scan after this many decodes, as a deterministic stand-in for `scan_deadline`.
    #[cfg(test)]
    decode_limit: Option<usize>,
}
impl HistoryIndex {
    pub fn open(data: &Path, config: IndexConfig) -> SearchResult<Self> {
        fs::create_dir_all(data).map_err(|_| SearchError::Io)?;
        ferryx_foundation::private_file::private_file(data).map_err(|_| SearchError::Io)?;
        let path = data.join("history-index.sqlite");
        // Create privately before SQLite sees the file; WAL inherits the database mode.
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(SearchError::Io);
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        drop(options.open(&path).map_err(|_| SearchError::Io)?);
        ferryx_foundation::private_file::private_file(&path).map_err(|_| SearchError::Io)?;
        let conn = Connection::open(&path)?;
        conn.busy_timeout(Duration::from_millis(3000))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        conn.execute_batch(SCHEMA)?;
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('indexed_sources')")?
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, rusqlite::Error>>()?;
        for (name, definition) in ADDED_COLUMNS {
            if !columns.iter().any(|column| column == name) {
                conn.execute_batch(&format!(
                    "ALTER TABLE indexed_sources ADD COLUMN {name} {definition};"
                ))?;
            }
        }
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
            if sidecar.exists() {
                ferryx_foundation::private_file::private_file(&sidecar)
                    .map_err(|_| SearchError::Io)?;
            }
        }
        let status = conn
            .query_row("SELECT value FROM index_meta WHERE key='status'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .map(|s| serde_json::from_str(&s).map_err(|_| SearchError::Io))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            conn,
            path,
            config,
            status,
            #[cfg(test)]
            stats: RefreshStats::default(),
            #[cfg(test)]
            decode_limit: None,
        })
    }
    pub fn status(&self) -> IndexStatus {
        self.status.clone()
    }
    pub fn purge_and_rebuild(
        &mut self,
        roots: &HistoryRootSet,
        history: &mut History,
        now_ms: i64,
    ) -> SearchResult<IndexStatus> {
        self.conn.execute("DELETE FROM indexed_sources", [])?;
        history.sources.clear();
        self.status = IndexStatus::default();
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
        self.refresh(roots, history, now_ms)
    }
    /// A failed or bounded scan never prunes unseen sources, including sources from other roots.
    /// A source whose metadata matches its indexed row is not read again; a scan cut short by
    /// `scan_deadline` resumes at the first unvisited source, so later roots are never starved.
    pub fn refresh(
        &mut self,
        roots: &HistoryRootSet,
        history: &mut History,
        now_ms: i64,
    ) -> SearchResult<IndexStatus> {
        let started = Instant::now();
        #[cfg(test)]
        {
            self.stats = RefreshStats::default();
        }
        self.status.scan_epoch += 1;
        self.status.scan_complete = true;
        self.status.coverage.excluded_roots.clear();
        let cutoff =
            now_ms.saturating_sub(self.config.retention.as_millis().min(i64::MAX as u128) as i64);
        let mut candidates: Vec<(ScanKey, &HistoryRoot, Candidate)> = vec![];
        for root in &roots.roots {
            if self.out_of_time(started) {
                self.status.scan_complete = false;
                break;
            }
            match fs::symlink_metadata(&root.path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    self.status.scan_complete = false;
                    self.status.coverage.excluded_roots.push(format!(
                        "{}:{}:ROOT_SYMLINK_REJECTED",
                        provider_wire(root.provider),
                        root.account_id
                    ));
                    continue;
                }
                Err(_) => {
                    self.status.scan_complete = false;
                    continue;
                }
                Ok(_) => {}
            }
            let canonical = match root.path.canonicalize() {
                Ok(v) => v,
                Err(_) => {
                    self.status.scan_complete = false;
                    continue;
                }
            };
            if excluded(&canonical, root) {
                self.status.coverage.excluded_roots.push(format!(
                    "{}:{}",
                    provider_wire(root.provider),
                    root.account_id
                ));
                continue;
            }
            let mut found = vec![];
            let mut warnings = vec![];
            collect(root.provider, &canonical, &mut found, &mut 0, &mut warnings);
            if !warnings.is_empty() {
                self.status.scan_complete = false;
            }
            let mut canonical_root = root.clone();
            canonical_root.path = canonical;
            for cand in found {
                if excluded(&cand.path, &canonical_root) {
                    continue;
                }
                let key = (
                    provider_wire(root.provider).to_owned(),
                    root.account_id.clone(),
                    cand.path.to_string_lossy().into_owned(),
                    cand.locator.clone().unwrap_or_default(),
                );
                candidates.push((key, root, cand));
            }
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0));
        let resume: Option<ScanKey> = self
            .conn
            .query_row(
                "SELECT value FROM index_meta WHERE key='scan_resume_key'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|value| serde_json::from_str(&value).ok());
        if let Some(resume) = resume {
            let start = candidates.partition_point(|candidate| candidate.0 < resume);
            candidates.rotate_left(start);
        }
        let mut stopped_at: Option<ScanKey> = None;
        let mut unchanged_updates: Vec<(i64, String)> = Vec::new();
        let mut sqlite_cache = readers_sqlite::SqliteCache::default();
        for (key, root, cand) in candidates {
            if self.out_of_time(started) {
                self.status.scan_complete = false;
                stopped_at = Some(key);
                break;
            }
            // Crush project roots are supplied by its index; refuse symlinks there too.
            if !fs::symlink_metadata(&cand.root).is_ok_and(|m| !m.file_type().is_symlink())
                || guard(&cand.root, &cand.path).is_err()
            {
                self.status.scan_complete = false;
                continue;
            }
            let Some(stat) = source_stat(root.provider, &cand) else {
                self.status.scan_complete = false;
                continue;
            };
            if stat.modified_ms < cutoff {
                continue;
            }
            if self.reuse_unchanged(root, &cand, &stat, history, &mut unchanged_updates)? {
                continue;
            }
            #[cfg(test)]
            {
                self.stats.decoded += 1;
            }
            let mut decoded =
                match decode_cached(root.provider, &cand, MAX_BYTES, Some(&mut sqlite_cache)) {
                    Ok(v) => v,
                    Err(_) => {
                        self.status.scan_complete = false;
                        continue;
                    }
                };
            if !decoded.warnings.is_empty() {
                self.status.scan_complete = false;
            }
            decoded.entry.modified_ms = Some(stat.modified_ms.max(0) as u64);
            decoded.entry.entry_key = digest(
                format!(
                    "{:?}:{}:{}:{}",
                    root.provider,
                    cand.path.display(),
                    cand.locator.as_deref().unwrap_or(""),
                    decoded.hash
                )
                .as_bytes(),
            );
            self.ingest(root, &cand, &decoded, &stat)?;
            history.sources.insert(
                decoded.entry.entry_key.clone(),
                Source {
                    cand,
                    hash: decoded.hash,
                    entry: decoded.entry,
                },
            );
        }
        self.flush_unchanged_updates(&unchanged_updates)?;
        match stopped_at {
            Some(key) => {
                self.conn.execute(
                    "INSERT OR REPLACE INTO index_meta(key,value) VALUES('scan_resume_key',?1)",
                    [serde_json::to_string(&key).map_err(|_| SearchError::Io)?],
                )?;
            }
            None => {
                self.conn
                    .execute("DELETE FROM index_meta WHERE key='scan_resume_key'", [])?;
            }
        }
        self.finish_scan(cutoff)?;
        Ok(self.status())
    }
    fn out_of_time(&self, started: Instant) -> bool {
        #[cfg(test)]
        let capped = self
            .decode_limit
            .is_some_and(|limit| self.stats.decoded >= limit);
        #[cfg(not(test))]
        let capped = false;
        capped || started.elapsed() >= self.config.scan_deadline
    }
    /// Refreshes the row of a fully indexed source whose metadata is unchanged without decoding it,
    /// and restores its read handle for a `History` that has not seen it since startup.
    /// Buffers the `(source_id, tags)` epoch update so the caller flushes all unchanged rows in one
    /// WAL transaction instead of one fsync per source.
    fn reuse_unchanged(
        &mut self,
        root: &HistoryRoot,
        cand: &Candidate,
        stat: &SourceStat,
        history: &mut History,
        unchanged_updates: &mut Vec<(i64, String)>,
    ) -> SearchResult<bool> {
        let locator = cand.locator.as_deref().unwrap_or("");
        let row: Option<(i64, String, String, bool)> = self.conn.query_row(
            "SELECT source_id,content_hash,entry_json,partial FROM indexed_sources WHERE provider=?1 AND account_id=?2 AND path=?3 AND locator=?4 AND content_hash<>'' AND modified_ms=?5 AND file_size=?6 AND stat_stamp=?7",
            params![provider_wire(root.provider), root.account_id, cand.path.to_string_lossy(), locator, stat.modified_ms, stat.file_size, stat.stamp],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).optional()?;
        let Some((source_id, hash, entry_json, partial)) = row else {
            return Ok(false);
        };
        let key = digest(
            format!(
                "{:?}:{}:{}:{}",
                root.provider,
                cand.path.display(),
                locator,
                hash
            )
            .as_bytes(),
        );
        if !history.sources.contains_key(&key) {
            let Ok(entry) = serde_json::from_str::<Entry>(&entry_json) else {
                return Ok(false);
            };
            history.sources.insert(
                key,
                Source {
                    cand: cand.clone(),
                    hash,
                    entry,
                },
            );
        }
        let tags = serde_json::to_string(&root.tags).map_err(|_| SearchError::Io)?;
        unchanged_updates.push((source_id, tags));
        if partial {
            self.status.scan_complete = false;
        }
        #[cfg(test)]
        {
            self.stats.skipped_unchanged += 1;
        }
        Ok(true)
    }
    fn flush_unchanged_updates(&mut self, updates: &[(i64, String)]) -> SearchResult<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let epoch = self.status.scan_epoch;
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE indexed_sources SET scan_epoch=?1,tags=?2 WHERE source_id=?3",
            )?;
            for (source_id, tags) in updates {
                stmt.execute(params![epoch, tags, source_id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    fn ingest(
        &mut self,
        root: &HistoryRoot,
        cand: &Candidate,
        decoded: &Decoded,
        stat: &SourceStat,
    ) -> SearchResult<()> {
        let modified_ms = stat.modified_ms;
        let partial = !decoded.warnings.is_empty();
        let provider = provider_wire(root.provider);
        let path = cand.path.to_string_lossy();
        let locator = cand.locator.as_deref().unwrap_or("");
        let existing: Option<(i64, String)> = self.conn.query_row(
            "SELECT source_id,content_hash FROM indexed_sources WHERE provider=?1 AND account_id=?2 AND path=?3 AND locator=?4",
            params![provider, root.account_id, path, locator], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        let tags = serde_json::to_string(&root.tags).map_err(|_| SearchError::Io)?;
        if let Some((id, hash)) = &existing {
            if hash == &decoded.hash {
                self.conn.execute("UPDATE indexed_sources SET scan_epoch=?1,tags=?2,modified_ms=?3,file_size=?4,stat_stamp=?5,partial=?6 WHERE source_id=?7", params![self.status.scan_epoch, tags, modified_ms, stat.file_size, stat.stamp, partial, id])?;
                return Ok(());
            }
        }
        // Single transaction per source: either the source row, all messages, and its final
        // content_hash commit together or none of them become visible.
        let tx = self.conn.transaction()?;
        if let Some((id, _)) = existing {
            tx.execute("DELETE FROM indexed_sources WHERE source_id=?1", [id])?;
        }
        tx.execute("INSERT INTO indexed_sources(provider,account_id,path,locator,content_hash,modified_ms,cwd,tags,scan_epoch,entry_json,file_size,stat_stamp,partial) VALUES(?1,?2,?3,?4,'',?5,?6,?7,?8,?9,?10,?11,?12)",
            params![provider, root.account_id, path, locator, modified_ms, decoded.entry.cwd, tags, self.status.scan_epoch,
                serde_json::to_string(&decoded.entry).map_err(|_| SearchError::Io)?, stat.file_size, stat.stamp, partial])?;
        let source_id = tx.last_insert_rowid();
        {
            let mut insert = tx.prepare_cached("INSERT INTO messages(source_id,ordinal,message_id,role,text,timestamp_ms,normalized_text) VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
            for message in &decoded.messages {
                let message_id = message.id.clone().unwrap_or_else(|| {
                    message_identity(root.provider, &decoded.entry.provider_session.id, message)
                });
                insert.execute(params![
                    source_id,
                    message.ordinal as i64,
                    message_id,
                    message.role,
                    message.text,
                    modified_ms,
                    normalize(&message.text)
                ])?;
            }
        }
        tx.execute(
            "UPDATE indexed_sources SET content_hash=?1 WHERE source_id=?2",
            params![decoded.hash, source_id],
        )?;
        tx.commit()?;
        Ok(())
    }
    fn finish_scan(&mut self, cutoff: i64) -> SearchResult<()> {
        if self.status.scan_complete {
            self.conn.execute(
                "DELETE FROM indexed_sources WHERE scan_epoch<>?1",
                [self.status.scan_epoch],
            )?;
        }
        self.status.coverage.evicted_sources += self.conn.execute(
            "DELETE FROM indexed_sources WHERE modified_ms<?1 AND (?2 OR scan_epoch=?3)",
            params![cutoff, self.status.scan_complete, self.status.scan_epoch],
        )? as u64;
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let mut disk = self.disk_bytes()?;
        self.status.coverage.cap_reached = disk > self.config.max_bytes;
        // Hysteresis target so the next scan does not immediately re-trigger eviction.
        let target_bytes = self.config.max_bytes.saturating_mul(9) / 10;
        while disk > self.config.max_bytes {
            let excess = disk.saturating_sub(target_bytes).max(1);
            let candidates: Vec<(i64, i64)> = {
                let mut stmt = self.conn.prepare(
                    "SELECT source_id, CASE WHEN file_size > 0 THEN file_size ELSE 4096 END
                       FROM indexed_sources
                      WHERE ?1 OR scan_epoch=?2
                      ORDER BY modified_ms ASC, source_id ASC
                      LIMIT 500",
                )?;
                let rows = stmt
                    .query_map(
                        params![self.status.scan_complete, self.status.scan_epoch],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?
                    .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?;
                rows
            };
            if candidates.is_empty() {
                break;
            }
            let mut batch: Vec<i64> = Vec::new();
            let mut accumulated: u64 = 0;
            for (source_id, approx_bytes) in candidates {
                batch.push(source_id);
                accumulated = accumulated.saturating_add(approx_bytes.max(1) as u64);
                if accumulated >= excess {
                    break;
                }
            }
            let removed = {
                let tx = self.conn.transaction()?;
                let mut count = 0usize;
                {
                    let mut del =
                        tx.prepare_cached("DELETE FROM indexed_sources WHERE source_id=?1")?;
                    for id in &batch {
                        count += del.execute([id])?;
                    }
                }
                tx.commit()?;
                count
            };
            if removed == 0 {
                break;
            }
            self.status.coverage.evicted_sources += removed as u64;
            self.conn.execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
            )?;
            disk = self.disk_bytes()?;
        }
        self.status.coverage.indexed_sources = self.conn.query_row(
            "SELECT count(*) FROM indexed_sources WHERE content_hash<>''",
            [],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT OR REPLACE INTO index_meta(key,value) VALUES('status',?1)",
            [serde_json::to_string(&self.status).map_err(|_| SearchError::Io)?],
        )?;
        Ok(())
    }
    fn disk_bytes(&self) -> SearchResult<u64> {
        let size = fs::metadata(&self.path).map_err(|_| SearchError::Io)?.len();
        let wal = PathBuf::from(format!("{}-wal", self.path.display()));
        let wal_size = match fs::metadata(wal) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(_) => return Err(SearchError::Io),
        };
        Ok(size.saturating_add(wal_size))
    }
    pub fn search_indexed(&self, query: IndexedSearchQuery<'_>) -> SearchResult<IndexedSearchPage> {
        self.search_with_deadline(query, Duration::from_millis(1000))
    }
    fn search_with_deadline(
        &self,
        query: IndexedSearchQuery<'_>,
        deadline: Duration,
    ) -> SearchResult<IndexedSearchPage> {
        if query.query.len() > 4096
            || query.limit == 0
            || query
                .provider
                .is_some_and(|p| provider_from_wire(p).is_none())
        {
            return Err(SearchError::InvalidRequest);
        }
        let expression = sanitize_query(query.query);
        if !query.query.trim().is_empty() && expression.is_empty() {
            return Ok(IndexedSearchPage {
                items: vec![],
                next_cursor: None,
                partial: !self.status.scan_complete,
                warnings: vec![],
                coverage: self.status.coverage.clone(),
            });
        }
        let cursor = query.cursor.map(decode_cursor).transpose()?;
        let started = Instant::now();
        let handle = self.conn.get_interrupt_handle();
        let (sender, receiver) = mpsc::channel::<()>();
        let watcher = std::thread::spawn(move || {
            if matches!(
                receiver.recv_timeout(deadline),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                handle.interrupt();
            }
        });
        let result = self.query_rows(&query, &expression, cursor);
        drop(sender);
        watcher.join().map_err(|_| SearchError::Io)?;
        if started.elapsed() >= deadline {
            return Err(SearchError::DeadlineExceeded);
        }
        result
    }
    fn query_rows(
        &self,
        query: &IndexedSearchQuery<'_>,
        expression: &str,
        cursor: Option<(i64, i64, i64)>,
    ) -> SearchResult<IndexedSearchPage> {
        use rusqlite::types::Value as SqlValue;
        let phrase = normalize(query.query);
        let scored = !expression.is_empty();
        let score = if scored {
            "CAST((-bm25(messages_fts)+CASE WHEN instr(m.normalized_text,?2)>0 THEN 2.0 ELSE 0 END)*1000000 AS INTEGER)"
        } else {
            "0"
        };
        let join = if scored {
            "JOIN messages_fts ON messages_fts.rowid=m.rowid"
        } else {
            ""
        };
        let mut values = vec![];
        let mut sql = if scored {
            values.extend([SqlValue::Text(expression.into()), SqlValue::Text(phrase)]);
            format!(
                "WITH ranked AS MATERIALIZED (SELECT s.entry_json,s.account_id,m.message_id,m.ordinal,m.role,m.text,m.timestamp_ms,m.rowid,{score} AS rank_bucket FROM messages m JOIN indexed_sources s ON s.source_id=m.source_id {join} WHERE s.content_hash<>'' AND messages_fts MATCH ?1"
            )
        } else {
            // Unscored browse skips `WITH ranked AS MATERIALIZED` so SQLite can walk the
            // `messages_recent(timestamp_ms)` index backward and stop after `LIMIT`.
            "SELECT s.entry_json,s.account_id,m.message_id,m.ordinal,m.role,m.text,m.timestamp_ms,m.rowid,0 AS rank_bucket FROM messages m JOIN indexed_sources s ON s.source_id=m.source_id WHERE s.content_hash<>''".to_owned()
        };
        for (column, value) in [
            ("s.provider", query.provider),
            ("s.account_id", query.account_id),
            ("s.cwd", query.cwd),
        ] {
            if let Some(value) = value {
                values.push(SqlValue::Text(value.into()));
                sql.push_str(&format!(" AND {column}=?{}", values.len()));
            }
        }
        if query.human_only {
            sql.push_str(" AND m.role='user'");
        }
        for tag in query.tags {
            values.push(SqlValue::Text(tag.clone()));
            sql.push_str(&format!(" AND EXISTS(SELECT 1 FROM json_each(CASE WHEN json_valid(s.tags) THEN s.tags ELSE '[]' END) WHERE value=?{})", values.len()));
        }
        if scored {
            sql.push_str(") SELECT * FROM ranked");
            if let Some((rank, time, rowid)) = cursor {
                let start = values.len() + 1;
                values.extend([
                    SqlValue::Integer(rank),
                    SqlValue::Integer(time),
                    SqlValue::Integer(rowid),
                ]);
                sql.push_str(&format!(
                    " WHERE (rank_bucket,timestamp_ms,rowid)<(?{start},?{},?{})",
                    start + 1,
                    start + 2
                ));
            }
            values.push(SqlValue::Integer(query.limit.min(100) as i64 + 1));
            sql.push_str(&format!(
                " ORDER BY rank_bucket DESC,timestamp_ms DESC,rowid DESC LIMIT ?{}",
                values.len()
            ));
        } else {
            if let Some((_rank, time, rowid)) = cursor {
                let start = values.len() + 1;
                values.extend([SqlValue::Integer(time), SqlValue::Integer(rowid)]);
                sql.push_str(&format!(
                    " AND (m.timestamp_ms,m.rowid)<(?{start},?{})",
                    start + 1
                ));
            }
            values.push(SqlValue::Integer(query.limit.min(100) as i64 + 1));
            sql.push_str(&format!(
                " ORDER BY m.timestamp_ms DESC,m.rowid DESC LIMIT ?{}",
                values.len()
            ));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(values))?;
        let mut items = vec![];
        while let Some(row) = rows.next()? {
            let entry_json: String = row.get(0)?;
            let text: String = row.get(5)?;
            let rank_bucket: i64 = row.get(8)?;
            items.push(IndexedHit {
                entry: serde_json::from_str(&entry_json).map_err(|_| SearchError::Io)?,
                account_id: row.get(1)?,
                message_id: row.get(2)?,
                ordinal: row.get::<_, i64>(3)? as usize,
                role: row.get(4)?,
                snippet: make_snippet(&text, query.query),
                score: rank_bucket as f64 / 1_000_000.0,
                timestamp_ms: row.get(6)?,
                rowid: row.get(7)?,
                rank_bucket,
            });
        }
        let more = items.len() > query.limit.min(100);
        items.truncate(query.limit.min(100));
        let next_cursor = if more {
            items
                .last()
                .map(|hit| encode_cursor((hit.rank_bucket, hit.timestamp_ms, hit.rowid)))
                .transpose()?
        } else {
            None
        };
        Ok(IndexedSearchPage {
            items,
            next_cursor,
            partial: !self.status.scan_complete,
            warnings: vec![],
            coverage: self.status.coverage.clone(),
        })
    }
}

/// The O(1) change detector checked before any decode: the source's own metadata (a symlink is
/// refused) plus every companion its reader opens. `None` means the source cannot be scanned.
fn source_stat(provider: CanonicalProvider, cand: &Candidate) -> Option<SourceStat> {
    let meta = fs::symlink_metadata(&cand.path)
        .ok()
        .filter(fs::Metadata::is_file)?;
    let modified_ms = modified_millis(&meta)?;
    // Versioned so rows written before this column existed never match.
    let mut stamp = format!("v1|{}", cand.context.as_deref().unwrap_or(""));
    for companion in companions(provider, cand) {
        match fs::symlink_metadata(&companion) {
            Ok(meta) => stamp.push_str(&format!(
                "|{}:{}:{}",
                meta.file_type().is_symlink(),
                modified_millis(&meta).unwrap_or(-1),
                meta.len()
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => stamp.push_str("|-"),
            Err(_) => return None,
        }
    }
    Some(SourceStat {
        modified_ms,
        file_size: meta.len().min(i64::MAX as u64) as i64,
        stamp,
    })
}
fn modified_millis(meta: &fs::Metadata) -> Option<i64> {
    let since = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Some(since.as_millis().min(i64::MAX as u128) as i64)
}
/// Files besides `cand.path` whose contents reach the decoded conversation. A SQLite store's
/// committed pages may sit in its `-wal` without touching the main file.
fn companions(provider: CanonicalProvider, cand: &Candidate) -> Vec<PathBuf> {
    use CanonicalProvider::*;
    let mut wal = cand.path.as_os_str().to_owned();
    wal.push("-wal");
    match provider {
        Kimi => [
            Some(cand.path.with_file_name("wire.jsonl")),
            cand.root.parent().map(|home| home.join("kimi.json")),
        ]
        .into_iter()
        .flatten()
        .collect(),
        Grok => vec![cand.path.with_file_name("updates.jsonl")],
        // The transcript name comes from the metadata's session id, so every sibling transcript counts.
        Cline => {
            let mut files: Vec<PathBuf> = cand
                .path
                .parent()
                .and_then(|dir| fs::read_dir(dir).ok())
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.to_string_lossy().ends_with(".messages.json"))
                .collect();
            files.sort();
            files
        }
        Antigravity => {
            let transcript = cand.locator.as_deref().map(|id| {
                cand.root
                    .join("brain")
                    .join(id)
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript_full.jsonl")
            });
            [Some(PathBuf::from(wal)), transcript]
                .into_iter()
                .flatten()
                .collect()
        }
        Opencode | Crush | Cursor => vec![PathBuf::from(wal)],
        Codex | Claude | Omo | Pi | Omp | Gjc | Copilot | Droid => vec![],
    }
}
fn excluded(path: &Path, root: &HistoryRoot) -> bool {
    let relative = path.strip_prefix(&root.path).unwrap_or(path);
    if root
        .exclusions
        .iter()
        .any(|p| relative.starts_with(p) || path.starts_with(p))
    {
        return true;
    }
    path.components().any(|part| {
        let name = part
            .as_os_str()
            .to_string_lossy()
            .to_ascii_lowercase()
            .replace('_', "-");
        matches!(
            name.as_str(),
            "secret-requests"
                | "secret-request"
                | "secret-inbox"
                | "vault"
                | "vault-output"
                | "vault-outputs"
                | "device-logs"
                | "credentials.json"
                | "auth.json"
                | "auth-credentials.json"
        ) || name.starts_with("secret-request-")
    })
}
fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
/// Every token becomes a quoted literal. User operators, punctuation and quotes cannot reach FTS syntax.
fn sanitize_query(query: &str) -> String {
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .take(128)
        .map(|s| format!("\"{s}\"*"))
        .collect::<Vec<_>>()
        .join(" OR ")
}
fn encode_cursor(value: (i64, i64, i64)) -> SearchResult<String> {
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&value).map_err(|_| SearchError::Io)?))
}
fn decode_cursor(text: &str) -> SearchResult<(i64, i64, i64)> {
    if text.len() > 512 {
        return Err(SearchError::InvalidRequest);
    }
    serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| SearchError::InvalidRequest)?,
    )
    .map_err(|_| SearchError::InvalidRequest)
}
pub fn make_snippet(text: &str, query: &str) -> Snippet {
    let tokens: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut folded = String::new();
    let mut map = vec![];
    for (byte, ch) in text.char_indices() {
        for lower in ch.to_lowercase() {
            for _ in 0..lower.len_utf8() {
                map.push((byte, byte + ch.len_utf8()));
            }
            folded.push(lower);
        }
    }
    let first = tokens
        .iter()
        .filter_map(|t| folded.find(t))
        .min()
        .and_then(|p| map.get(p))
        .map_or(0, |p| p.0);
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let center = chars.partition_point(|(byte, _)| *byte < first);
    let start_char = center.saturating_sub(60);
    let start = chars.get(start_char).map_or(0, |c| c.0);
    let end = chars.get(start_char + 240).map_or(text.len(), |c| c.0);
    let mut matches = vec![];
    for token in &tokens {
        for (position, _) in folded.match_indices(token) {
            if let (Some(&(a, _)), Some(&(_, b))) =
                (map.get(position), map.get(position + token.len() - 1))
            {
                if a >= start && b <= end {
                    matches.push((a - start, b - start));
                }
            }
        }
    }
    matches.sort_unstable();
    matches.dedup();
    Snippet {
        text: text[start..end].into(),
        matches,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn query(text: &str) -> IndexedSearchQuery<'_> {
        IndexedSearchQuery {
            provider: None,
            account_id: None,
            cwd: None,
            tags: &[],
            human_only: false,
            query: text,
            cursor: None,
            limit: 100,
        }
    }
    fn index(dir: &Path) -> HistoryIndex {
        HistoryIndex::open(
            dir,
            IndexConfig {
                scan_deadline: Duration::from_secs(60),
                ..IndexConfig::default()
            },
        )
        .unwrap()
    }
    fn root(provider: CanonicalProvider, path: &Path, account: &str) -> HistoryRoot {
        HistoryRoot {
            provider,
            account_id: account.into(),
            path: path.into(),
            exclusions: vec![],
            tags: vec!["project".into()],
        }
    }
    fn seed(index: &mut HistoryIndex, text: &str, role: &str, account: &str, timestamp: i64) {
        let root = root(CanonicalProvider::Codex, Path::new("/synthetic"), account);
        let cand = Candidate {
            root: root.path.clone(),
            path: root.path.join(format!("{timestamp}.jsonl")),
            locator: None,
            context: None,
        };
        let decoded = Decoded {
            used: text.len(),
            hash: digest(text.as_bytes()),
            entry: make_entry(
                CanonicalProvider::Codex,
                format!("session-{timestamp}"),
                "/project".into(),
                None,
                None,
                None,
            ),
            messages: vec![Message {
                ordinal: 7,
                role: role.into(),
                text: text.into(),
                id: None,
                parent_id: None,
            }],
            warnings: vec![],
        };
        index
            .ingest(
                &root,
                &cand,
                &decoded,
                &SourceStat {
                    modified_ms: timestamp,
                    file_size: 0,
                    stamp: String::new(),
                },
            )
            .unwrap();
    }
    fn codex(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("{}\n{}\n", json!({"type":"session_meta","payload":{"id":"019ec598-c800-7000-8000-000000000001","cwd":path.parent().unwrap()}}), json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}}))).unwrap();
    }
    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    #[test]
    fn literal_queries_unicode_cjk_lenses_tags_and_phrase_ranking() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        seed(
            &mut index,
            "hello brave world hello",
            "assistant",
            "default",
            1,
        );
        seed(
            &mut index,
            "hello world 안녕하세요 中文 café",
            "user",
            "work",
            2,
        );
        let hits = index.search_indexed(query("hello world")).unwrap();
        assert_eq!(hits.items[0].account_id, "work");
        assert!(hits.items[0].score >= 2.0);
        assert_eq!(hits.items[0].ordinal, 7);
        assert!(!hits.items[0].message_id.is_empty());
        for term in [
            "안녕하세요",
            "中文",
            "cafe",
            "\"unclosed AND OR (",
            "NEAR(foo) NOT bar",
            "\"",
            "---",
        ] {
            assert!(index.search_indexed(query(term)).is_ok(), "{term}");
        }
        assert_eq!(index.search_indexed(query("中文")).unwrap().items.len(), 1);
        let tags = vec!["project".into()];
        let mut q = query("hello");
        q.tags = &tags;
        q.human_only = true;
        assert_eq!(index.search_indexed(q).unwrap().items.len(), 1);
        let tags = vec!["absent".into()];
        let mut q = query("hello");
        q.tags = &tags;
        assert!(index.search_indexed(q).unwrap().items.is_empty());
        let mut q = query("hello");
        q.account_id = Some("work");
        assert_eq!(index.search_indexed(q).unwrap().items.len(), 1);
        assert_eq!(
            index.search_indexed(query(&"x".repeat(4097))).unwrap_err(),
            SearchError::InvalidRequest
        );
    }
    #[test]
    fn stable_cursor_has_no_duplicates_for_equal_ranks_and_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        for n in 0..4 {
            seed(&mut index, "search token", "user", &format!("a{n}"), 1);
        }
        let mut q = query("token");
        q.limit = 2;
        let first = index.search_indexed(q).unwrap();
        let mut q = query("token");
        q.limit = 2;
        q.cursor = first.next_cursor.as_deref();
        let second = index.search_indexed(q).unwrap();
        assert_eq!(second.items.len(), 2);
        assert!(second
            .items
            .iter()
            .all(|b| first.items.iter().all(|a| a.rowid != b.rowid)));
        assert!(second.next_cursor.is_none());
    }
    #[test]
    fn zero_deadline_returns_typed_deadline_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        seed(&mut index, "deadline sentinel", "user", "default", 1);
        assert_eq!(
            index
                .search_with_deadline(query("sentinel"), Duration::ZERO)
                .unwrap_err(),
            SearchError::DeadlineExceeded
        );
    }
    #[test]
    fn structured_snippet_preserves_utf8_offsets_and_character_bound() {
        let text = format!("{} İ 안녕하세요 中文 <script> hello", "가".repeat(300));
        let snippet = make_snippet(&text, "中文 hello");
        assert!(snippet.text.chars().count() <= 240);
        assert!(snippet
            .matches
            .iter()
            .any(|&(a, b)| &snippet.text[a..b] == "中文"));
        for (a, b) in snippet.matches {
            assert!(snippet.text.is_char_boundary(a));
            assert!(snippet.text.is_char_boundary(b));
        }
    }
    #[test]
    fn incomplete_scan_retains_every_unseen_source_even_under_retention_and_cap() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        seed(&mut index, "unseen sentinel", "user", "default", 1);
        index.config.scan_deadline = Duration::ZERO;
        index.config.max_bytes = 1;
        let roots = HistoryRootSet {
            roots: vec![root(CanonicalProvider::Codex, dir.path(), "default")],
        };
        let status = index
            .refresh(&roots, &mut History::new(vec![]), now())
            .unwrap();
        assert!(!status.scan_complete);
        assert_eq!(
            index.search_indexed(query("sentinel")).unwrap().items.len(),
            1
        );
    }
    #[test]
    fn io_failure_retains_unseen_rows_and_complete_scan_prunes_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        seed(&mut index, "unseen sentinel", "user", "default", now());
        let blocked = dir.path().join("not-a-directory");
        fs::write(&blocked, "blocked").unwrap();
        let roots = HistoryRootSet {
            roots: vec![root(CanonicalProvider::Codex, &blocked, "default")],
        };
        let status = index
            .refresh(&roots, &mut History::new(vec![]), now())
            .unwrap();
        assert!(!status.scan_complete);
        assert_eq!(
            index.search_indexed(query("sentinel")).unwrap().items.len(),
            1
        );
        let status = index
            .refresh(&HistoryRootSet::default(), &mut History::new(vec![]), now())
            .unwrap();
        assert!(status.scan_complete);
        assert!(index
            .search_indexed(query("sentinel"))
            .unwrap()
            .items
            .is_empty());
    }
    #[test]
    fn rewrite_reindexes_and_original_read_detects_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let path = logs.join("session.jsonl");
        codex(&path, "original sentinel");
        let roots = HistoryRootSet {
            roots: vec![root(CanonicalProvider::Codex, &logs, "default")],
        };
        let mut history = History::new(vec![(CanonicalProvider::Codex, logs)]);
        let mut index = index(&dir.path().join("index"));
        index.refresh(&roots, &mut history, now()).unwrap();
        let initial = index
            .search_indexed(query("original"))
            .unwrap()
            .items
            .remove(0);
        let key = initial.entry.entry_key;
        let read = history.read(&key, None, 100).unwrap();
        assert_eq!(
            read.items[0].id.as_deref(),
            Some(initial.message_id.as_str())
        );
        index.refresh(&roots, &mut history, now()).unwrap();
        assert_eq!(
            index.search_indexed(query("original")).unwrap().items[0].rowid,
            initial.rowid
        );
        codex(&path, "replacement");
        assert_eq!(
            history.read(&key, None, 100).unwrap_err(),
            HistoryError::SourceChanged
        );
        index.refresh(&roots, &mut history, now()).unwrap();
        assert!(index
            .search_indexed(query("original"))
            .unwrap()
            .items
            .is_empty());
        assert_eq!(
            index
                .search_indexed(query("replacement"))
                .unwrap()
                .items
                .len(),
            1
        );
        fs::write(&path, "").unwrap();
        let status = index.refresh(&roots, &mut history, now()).unwrap();
        assert!(!status.scan_complete);
        assert_eq!(
            index
                .search_indexed(query("replacement"))
                .unwrap()
                .items
                .len(),
            1
        );
    }
    #[test]
    fn unchanged_source_skips_decode_and_changed_source_reindexes() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let path = logs.join("session.jsonl");
        codex(&path, "stable sentinel");
        let roots = HistoryRootSet {
            roots: vec![root(CanonicalProvider::Codex, &logs, "default")],
        };
        let mut index = index(&dir.path().join("index"));
        index
            .refresh(&roots, &mut History::new(vec![]), now())
            .unwrap();
        assert_eq!(
            index.stats,
            RefreshStats {
                decoded: 1,
                skipped_unchanged: 0
            }
        );
        let first = index
            .search_indexed(query("stable"))
            .unwrap()
            .items
            .remove(0);
        // A History that never saw the source, as after an app restart, still gets its read handle.
        let mut history = History::new(vec![]);
        let status = index.refresh(&roots, &mut history, now()).unwrap();
        assert_eq!(
            index.stats,
            RefreshStats {
                decoded: 0,
                skipped_unchanged: 1
            }
        );
        assert!(status.scan_complete);
        let epoch: i64 = index
            .conn
            .query_row("SELECT scan_epoch FROM indexed_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(epoch, status.scan_epoch);
        assert_eq!(
            index.search_indexed(query("stable")).unwrap().items[0].rowid,
            first.rowid
        );
        assert!(!history
            .read(&first.entry.entry_key, None, 100)
            .unwrap()
            .items
            .is_empty());
        codex(&path, "changed sentinel with a longer body");
        index.refresh(&roots, &mut history, now()).unwrap();
        assert_eq!(
            index.stats,
            RefreshStats {
                decoded: 1,
                skipped_unchanged: 0
            }
        );
        assert!(index
            .search_indexed(query("stable"))
            .unwrap()
            .items
            .is_empty());
        assert_eq!(
            index.search_indexed(query("changed")).unwrap().items.len(),
            1
        );
    }
    #[test]
    fn bounded_scan_resumes_at_first_unvisited_source_without_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        codex(&logs.join("a.jsonl"), "alpha");
        codex(&logs.join("b.jsonl"), "bravo");
        let roots = HistoryRootSet {
            roots: vec![root(CanonicalProvider::Codex, &logs, "default")],
        };
        let mut index = index(&dir.path().join("index"));
        seed(&mut index, "unseen sentinel", "user", "default", now());
        let resume_key = |index: &HistoryIndex| {
            index
                .conn
                .query_row(
                    "SELECT value FROM index_meta WHERE key='scan_resume_key'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .unwrap()
        };
        let hits = |index: &HistoryIndex, term: &str| {
            index.search_indexed(query(term)).unwrap().items.len()
        };
        index.decode_limit = Some(1);
        let status = index
            .refresh(&roots, &mut History::new(vec![]), now())
            .unwrap();
        assert!(!status.scan_complete);
        assert_eq!(index.stats.decoded, 1);
        assert!(resume_key(&index).is_some_and(|key| key.contains("b.jsonl")));
        assert_eq!(
            (
                hits(&index, "alpha"),
                hits(&index, "bravo"),
                hits(&index, "unseen")
            ),
            (1, 0, 1)
        );
        let status = index
            .refresh(&roots, &mut History::new(vec![]), now())
            .unwrap();
        assert!(!status.scan_complete);
        assert_eq!(index.stats.decoded, 1);
        assert!(resume_key(&index).is_some_and(|key| key.contains("a.jsonl")));
        assert_eq!(
            (
                hits(&index, "alpha"),
                hits(&index, "bravo"),
                hits(&index, "unseen")
            ),
            (1, 1, 1)
        );
        index.decode_limit = None;
        let status = index
            .refresh(&roots, &mut History::new(vec![]), now())
            .unwrap();
        assert!(status.scan_complete);
        assert_eq!(
            index.stats,
            RefreshStats {
                decoded: 0,
                skipped_unchanged: 2
            }
        );
        assert!(resume_key(&index).is_none());
        assert_eq!(
            (
                hits(&index, "alpha"),
                hits(&index, "bravo"),
                hits(&index, "unseen")
            ),
            (1, 1, 0)
        );
    }
    #[test]
    fn cap_eviction_never_touches_transcripts_and_rebuild_applies_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let path = logs.join("session.jsonl");
        codex(&path, &"sentinel ".repeat(3000));
        let mut roots = HistoryRootSet {
            roots: vec![root(CanonicalProvider::Codex, &logs, "default")],
        };
        let mut history = History::new(vec![]);
        let mut index = index(&dir.path().join("index"));
        index.config.max_bytes = 1;
        let status = index.refresh(&roots, &mut history, now()).unwrap();
        assert!(status.coverage.cap_reached);
        assert!(status.coverage.evicted_sources > 0);
        assert!(path.exists());
        assert!(index
            .search_indexed(query("sentinel"))
            .unwrap()
            .items
            .is_empty());
        index.config.max_bytes = u64::MAX;
        roots.roots[0]
            .exclusions
            .push(PathBuf::from("session.jsonl"));
        index
            .purge_and_rebuild(&roots, &mut history, now())
            .unwrap();
        assert!(index
            .search_indexed(query("sentinel"))
            .unwrap()
            .items
            .is_empty());
        for name in [
            "secret-requests/inbox.jsonl",
            "vault/output.jsonl",
            "device-logs/raw.jsonl",
            "auth.json",
            "credentials.json",
        ] {
            assert!(excluded(&logs.join(name), &roots.roots[0]));
        }
    }
    #[cfg(unix)]
    #[test]
    fn symlink_root_and_escape_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        codex(&outside.path().join("real.jsonl"), "escape sentinel");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let mut index = index(&dir.path().join("index"));
        let roots = HistoryRootSet {
            roots: vec![root(
                CanonicalProvider::Codex,
                &dir.path().join("link"),
                "default",
            )],
        };
        let status = index
            .refresh(&roots, &mut History::new(vec![]), now())
            .unwrap();
        assert!(status.coverage.excluded_roots[0].contains("ROOT_SYMLINK_REJECTED"));
        std::os::unix::fs::symlink(
            outside.path().join("real.jsonl"),
            dir.path().join("escape.jsonl"),
        )
        .unwrap();
        let roots = HistoryRootSet {
            roots: vec![root(CanonicalProvider::Codex, dir.path(), "default")],
        };
        index
            .refresh(&roots, &mut History::new(vec![]), now())
            .unwrap();
        assert!(index
            .search_indexed(query("sentinel"))
            .unwrap()
            .items
            .is_empty());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&index.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    #[test]
    fn profiles_resolve_every_provider_and_reuse_all_decoder_families() {
        let dir = tempfile::tempdir().unwrap();
        let resolved = HistoryRootSet::resolve(
            &[
                ("default".into(), dir.path().into()),
                ("work".into(), dir.path().join("work")),
            ],
            |home| {
                PROVIDERS
                    .into_iter()
                    .map(|p| (p, home.join(provider_wire(p))))
                    .collect()
            },
        );
        assert_eq!(resolved.roots.len(), 30);
        let mut index = index(&dir.path().join("index"));
        let mut roots = vec![];
        for (provider, account, body, name) in [
            (
                CanonicalProvider::Pi,
                "personal",
                include_str!("fixtures/omo/session.jsonl"),
                "session.jsonl",
            ),
            (
                CanonicalProvider::Copilot,
                "work",
                include_str!("fixtures/copilot/session.jsonl"),
                "session.jsonl",
            ),
            (
                CanonicalProvider::Cline,
                "work",
                include_str!("fixtures/cline/session.json"),
                "1792653340197_ys4yu.json",
            ),
        ] {
            let path = dir.path().join(provider_wire(provider));
            fs::create_dir_all(&path).unwrap();
            let cwd = serde_json::to_string(&path.to_string_lossy()).unwrap();
            fs::write(
                path.join(name),
                body.replace("__CWD__", &cwd[1..cwd.len() - 1]),
            )
            .unwrap();
            if provider == CanonicalProvider::Cline {
                fs::write(
                    path.join("1792653340197_ys4yu.messages.json"),
                    include_str!("fixtures/cline/messages.json"),
                )
                .unwrap();
            }
            roots.push(root(provider, &path, account));
        }
        let path = dir.path().join("opencode");
        fs::create_dir_all(&path).unwrap();
        let db = Connection::open(path.join("opencode.db")).unwrap();
        db.execute_batch("CREATE TABLE session(id TEXT,parent_id TEXT,directory TEXT,version TEXT); CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,data TEXT); CREATE TABLE part(id TEXT,message_id TEXT,time_created INTEGER,data TEXT);").unwrap();
        db.execute(
            "INSERT INTO session VALUES('session-open',NULL,?1,NULL)",
            [dir.path().to_string_lossy()],
        )
        .unwrap();
        db.execute_batch("INSERT INTO message VALUES('m','session-open',1,'{\"role\":\"user\"}'); INSERT INTO part VALUES('p','m',1,'{\"type\":\"text\",\"text\":\"sqlite sentinel\"}');").unwrap();
        roots.push(root(CanonicalProvider::Opencode, &path, "work"));
        index
            .refresh(&HistoryRootSet { roots }, &mut History::new(vec![]), now())
            .unwrap();
        let hits = index.search_indexed(query("")).unwrap();
        for provider in [
            CanonicalProvider::Pi,
            CanonicalProvider::Copilot,
            CanonicalProvider::Cline,
            CanonicalProvider::Opencode,
        ] {
            assert!(
                hits.items.iter().any(|hit| hit.entry.provider == provider),
                "{provider:?}"
            );
        }
        assert!(hits.items.iter().any(|hit| hit.account_id == "personal"));
    }
    #[test]
    fn history_index_100k_warm_p95_under_200ms() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        seed(&mut index, "seed", "user", "default", 1);
        let tx = index.conn.transaction().unwrap();
        {
            let mut insert = tx.prepare("INSERT INTO messages(source_id,ordinal,message_id,role,text,timestamp_ms,normalized_text) VALUES(1,?1,?2,'user',?3,1,?3)").unwrap();
            for n in 0..100_000 {
                let text = format!("token{} quick brown fox jumps today", n % 1000);
                insert.execute(params![n, format!("m{n}"), text]).unwrap();
            }
        }
        tx.commit().unwrap();
        index.search_indexed(query("token42")).unwrap();
        let mut samples = vec![];
        for n in 0..30 {
            let term = format!("token{}", n * 7);
            let start = Instant::now();
            let page = index.search_indexed(query(&term)).unwrap();
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
            assert!(!page.items.is_empty());
        }
        samples.sort_by(f64::total_cmp);
        let cpu = fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("model name"))
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| {
                #[cfg(target_os = "macos")]
                {
                    return std::process::Command::new("sysctl")
                        .args(["-n", "machdep.cpu.brand_string"])
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                        .unwrap_or_else(|| std::env::consts::ARCH.into());
                }
                #[cfg(not(target_os = "macos"))]
                {
                    std::env::var("PROCESSOR_IDENTIFIER")
                        .unwrap_or_else(|_| std::env::consts::ARCH.into())
                }
            });
        println!(
            "history-index 100k p50={:.2} p95={:.2} max={:.2} ms profile={} cpu={}",
            samples[15],
            samples[28],
            samples[29],
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            cpu
        );
        assert!(
            samples[28] <= 200.0,
            "warm p95 exceeded 200 ms: {}",
            samples[28]
        );
    }

    #[test]
    fn unscored_browse_uses_recent_index_and_preserves_cursor_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        seed(&mut index, "seed", "user", "default", 1);
        let tx = index.conn.transaction().unwrap();
        {
            let mut insert = tx.prepare("INSERT INTO messages(source_id,ordinal,message_id,role,text,timestamp_ms,normalized_text) VALUES(1,?1,?2,'user',?3,?4,?3)").unwrap();
            for n in 0..50_000i64 {
                insert
                    .execute(params![n, format!("m{n}"), format!("msg {n}"), 1_000 + n])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        let plan: Vec<String> = index
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT s.entry_json,s.account_id,m.message_id,m.ordinal,m.role,m.text,m.timestamp_ms,m.rowid,0 AS rank_bucket FROM messages m JOIN indexed_sources s ON s.source_id=m.source_id WHERE s.content_hash<>'' ORDER BY m.timestamp_ms DESC,m.rowid DESC LIMIT 51",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter().any(|p| p.contains("messages_recent")),
            "expected messages_recent index scan, got plan: {plan:?}"
        );
        assert!(
            !plan.iter().any(|p| p.contains("TEMP B-TREE FOR ORDER BY")),
            "unexpected temp B-tree sort in plan: {plan:?}"
        );
        let page1 = index.search_indexed(query("")).unwrap();
        assert!(!page1.items.is_empty());
        assert_eq!(page1.items[0].timestamp_ms, 50_999);
        let cursor = page1.next_cursor.as_deref().unwrap();
        let mut q2 = query("");
        q2.cursor = Some(cursor);
        let page2 = index.search_indexed(q2).unwrap();
        assert!(!page2.items.is_empty());
        assert!(page2.items[0].timestamp_ms < page1.items.last().unwrap().timestamp_ms);
    }

    #[test]
    fn batched_eviction_removes_oldest_sources_and_updates_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        idx.status.scan_complete = true;
        idx.status.scan_epoch = 1;
        for n in 0..20i64 {
            let sid = n + 1;
            idx.conn.execute(
                "INSERT INTO indexed_sources(source_id,provider,account_id,path,locator,content_hash,modified_ms,cwd,tags,scan_epoch,entry_json,file_size,stat_stamp,partial) VALUES(?1,'codex','default',?2,'',?3,?4,'/tmp','[]',1,?5,8192,'v1|',0)",
                params![sid, format!("/tmp/s{n}.jsonl"), format!("h{n}"), 1_000 + n, serde_json::to_string(&make_entry(CanonicalProvider::Codex, format!("s{n}"), "/tmp".into(), None, None, None)).unwrap()],
            ).unwrap();
            idx.conn.execute(
                "INSERT INTO messages(source_id,ordinal,message_id,role,text,timestamp_ms,normalized_text) VALUES(?1,0,?2,'user',?3,?4,?3)",
                params![sid, format!("m{n}"), "x".repeat(2_048), 1_000 + n],
            ).unwrap();
        }
        idx.config.max_bytes = 1024;
        idx.finish_scan(0).unwrap();
        assert!(idx.status.coverage.cap_reached);
        assert!(idx.status.coverage.evicted_sources >= 1);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_scope_history_browse_50k() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        seed(&mut index, "seed", "user", "default", 1);
        let tx = index.conn.transaction().unwrap();
        {
            let mut insert = tx.prepare("INSERT INTO messages(source_id,ordinal,message_id,role,text,timestamp_ms,normalized_text) VALUES(1,?1,?2,'user',?3,?4,?3)").unwrap();
            for n in 0..50_000i64 {
                insert
                    .execute(params![n, format!("m{n}"), format!("msg {n}"), 1_000 + n])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        index.search_indexed(query("")).unwrap();
        let start = Instant::now();
        for _ in 0..50 {
            let page = index.search_indexed(query("")).unwrap();
            assert!(!page.items.is_empty());
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH scope_history_browse_50k total_ms={elapsed_ms:.3} per_query_ms={:.4}",
            elapsed_ms / 50.0
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_scope_history_reuse_unchanged_500() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = index(dir.path());
        index.status.scan_epoch = 2;
        let updates: Vec<(i64, String)> = (1..=500)
            .map(|id| {
                index.conn.execute(
                    "INSERT INTO indexed_sources(source_id,provider,account_id,path,locator,content_hash,modified_ms,cwd,tags,scan_epoch,entry_json,file_size,stat_stamp,partial) VALUES(?1,'codex','default',?2,'',?3,1000,'/tmp','[]',1,'{}',100,'v1|',0)",
                    params![id, format!("/tmp/u{id}.jsonl"), format!("h{id}")],
                ).unwrap();
                (id, "[]".to_owned())
            })
            .collect();
        let start = Instant::now();
        index.flush_unchanged_updates(&updates).unwrap();
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!("10WH_BENCH scope_history_reuse_unchanged_500 total_ms={elapsed_ms:.3}");
    }
}
