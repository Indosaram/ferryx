//! Safari History.db (SQLite) parser.
//!
//! Ports the Safari history import logic to Rust.
//! Reads `<safari_dir>/History.db` and extracts visited URLs with timestamps.

use std::path::Path;

use crate::{HistoryEntry, ImportError, ImportResult};

const MAX_HISTORY_ROWS: u32 = 100_000;

pub fn parse_safari_history(safari_dir: &Path) -> ImportResult<Vec<HistoryEntry>> {
    let db_path = safari_dir.join("History.db");

    if !db_path.exists() {
        return Err(ImportError::FileNotFound(db_path.display().to_string()));
    }

    // Copying fails with PermissionDenied without Full Disk Access; Safari may hold the live file.
    let conn = crate::sqlite_snapshot::open_snapshot(&db_path)?;

    // Safari stores visit_time as seconds since 2001-01-01 (Core Data epoch).
    // Convert to Unix epoch by adding the offset.
    const CORE_DATA_EPOCH_OFFSET: f64 = 978_307_200.0;

    let mut stmt = conn
        .prepare(
            "SELECT hi.url, hv.title, MAX(hv.visit_time) AS latest_visit, hi.visit_count \
             FROM history_items hi \
             JOIN history_visits hv ON hi.id = hv.history_item \
             WHERE hi.url IS NOT NULL AND hi.url != '' \
             GROUP BY hi.id \
             ORDER BY latest_visit DESC \
             LIMIT ?1",
        )
        .map_err(|e| ImportError::Parse(format!("History.db query: {}", e)))?;

    let entries = stmt
        .query_map([MAX_HISTORY_ROWS], |row| {
            let url: String = row.get(0)?;
            let title: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            let visit_time: f64 = row.get(2)?;
            let visit_count: u32 = row.get::<_, Option<u32>>(3)?.unwrap_or(1);
            Ok(HistoryEntry {
                url,
                title,
                visit_time: visit_time + CORE_DATA_EPOCH_OFFSET,
                visit_count,
            })
        })
        .map_err(|e| ImportError::Parse(format!("History.db rows: {}", e)))?;

    let mut result = Vec::new();
    for e in entries.flatten() {
        if !e.url.is_empty() {
            result.push(e);
        }
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn create_test_db(dir: &Path) {
        let db_path = dir.join("History.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE history_items (
                id INTEGER PRIMARY KEY,
                url TEXT NOT NULL,
                visit_count INTEGER DEFAULT 1
            );
            CREATE TABLE history_visits (
                id INTEGER PRIMARY KEY,
                history_item INTEGER,
                title TEXT,
                visit_time REAL
            );
            INSERT INTO history_items (id, url, visit_count) VALUES (1, 'https://example.com', 3);
            INSERT INTO history_items (id, url, visit_count) VALUES (2, 'https://rust-lang.org', 1);
            INSERT INTO history_visits (history_item, title, visit_time)
                VALUES (1, 'Example', 700000000.0);
            INSERT INTO history_visits (history_item, title, visit_time)
                VALUES (2, 'Rust', 700001000.0);",
        )
        .unwrap();
    }

    #[test]
    fn missing_file_returns_file_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let err = parse_safari_history(tmp.path()).unwrap_err();
        assert!(matches!(err, ImportError::FileNotFound(_)), "got {:?}", err);
    }

    #[test]
    fn corrupted_db_returns_error() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("History.db"), b"not a sqlite db").unwrap();
        let err = parse_safari_history(tmp.path()).unwrap_err();
        assert!(
            matches!(err, ImportError::Io(_) | ImportError::Parse(_)),
            "got {:?}",
            err
        );
    }

    #[test]
    fn parses_valid_history() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_db(tmp.path());

        let entries = parse_safari_history(tmp.path()).unwrap();
        assert_eq!(entries.len(), 2);

        // Entries ordered by visit_time DESC
        assert_eq!(entries[0].url, "https://rust-lang.org");
        assert_eq!(entries[0].title, "Rust");
        assert_eq!(entries[0].visit_count, 1);
        // 700001000 + 978307200 = 1678308200
        assert!((entries[0].visit_time - 1_678_308_200.0).abs() < 0.01);

        assert_eq!(entries[1].url, "https://example.com");
        assert_eq!(entries[1].visit_count, 3);
    }

    #[test]
    fn empty_db_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("History.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE history_items (id INTEGER PRIMARY KEY, url TEXT, visit_count INTEGER);
             CREATE TABLE history_visits (id INTEGER PRIMARY KEY, history_item INTEGER, title TEXT, visit_time REAL);",
        )
        .unwrap();

        let entries = parse_safari_history(tmp.path()).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn deduplicates_multiple_visits_per_url_keeping_latest_title_and_time() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("History.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE history_items (id INTEGER PRIMARY KEY, url TEXT NOT NULL, visit_count INTEGER DEFAULT 1);
             CREATE TABLE history_visits (id INTEGER PRIMARY KEY, history_item INTEGER, title TEXT, visit_time REAL);
             INSERT INTO history_items (id, url, visit_count) VALUES (1, 'https://example.com', 5);
             INSERT INTO history_items (id, url, visit_count) VALUES (2, '', 1);
             INSERT INTO history_visits (history_item, title, visit_time) VALUES (1, 'Old Title', 700000000.0);
             INSERT INTO history_visits (history_item, title, visit_time) VALUES (1, 'Latest Title', 700005000.0);
             INSERT INTO history_visits (history_item, title, visit_time) VALUES (2, 'Empty URL', 700009000.0);",
        )
        .unwrap();

        let entries = parse_safari_history(tmp.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.com");
        assert_eq!(entries[0].title, "Latest Title");
        assert_eq!(entries[0].visit_count, 5);
        assert!((entries[0].visit_time - (700_005_000.0 + 978_307_200.0)).abs() < 0.01);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_safari_history_50k_visits() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("History.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA synchronous = OFF;
             PRAGMA journal_mode = MEMORY;
             CREATE TABLE history_items (id INTEGER PRIMARY KEY, url TEXT NOT NULL, visit_count INTEGER DEFAULT 1);
             CREATE TABLE history_visits (id INTEGER PRIMARY KEY, history_item INTEGER, title TEXT, visit_time REAL);
             CREATE INDEX history_visits_item_time ON history_visits(history_item, visit_time);",
        )
        .unwrap();
        let urls = 10_000i64;
        let visits_per_url = 5i64;
        conn.execute_batch("BEGIN").unwrap();
        {
            let mut ins_item = conn
                .prepare("INSERT INTO history_items (id, url, visit_count) VALUES (?1, ?2, ?3)")
                .unwrap();
            let mut ins_visit = conn
                .prepare("INSERT INTO history_visits (history_item, title, visit_time) VALUES (?1, ?2, ?3)")
                .unwrap();
            for id in 1..=urls {
                ins_item
                    .execute(rusqlite::params![
                        id,
                        format!("https://site-{id:05}.example/"),
                        visits_per_url
                    ])
                    .unwrap();
                for v in 0..visits_per_url {
                    let ts = 700_000_000.0 + (id as f64) * 10.0 + (v as f64);
                    ins_visit
                        .execute(rusqlite::params![id, format!("Page {id} v{v}"), ts])
                        .unwrap();
                }
            }
        }
        conn.execute_batch("COMMIT").unwrap();
        drop(conn);

        let t0 = std::time::Instant::now();
        let entries = parse_safari_history(tmp.path()).unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(entries.len(), urls as usize);
        println!(
            "10WH_BENCH safari_history_parse urls={urls} total_visits={} returned={} elapsed_ms={elapsed_ms:.2}",
            urls * visits_per_url,
            entries.len()
        );
    }
}
