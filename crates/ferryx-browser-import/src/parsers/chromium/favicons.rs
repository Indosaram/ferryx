//! Chromium Favicons SQLite parser.
//!
//! Ports `maho-chromium/browser/importer/favicon_parser.cc` to Rust.
//! Reads the `Favicons` SQLite database from a Chromium profile directory and
//! extracts favicon image data with associated page URLs.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::{ImportError, ImportResult};

/// Maximum favicon data size (1 MB).
const MAX_FAVICON_SIZE: usize = 1024 * 1024;

/// A favicon entry with its image data and associated page URLs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FaviconEntry {
    /// The URL of the favicon image itself.
    pub favicon_url: String,
    /// Page URLs that use this favicon.
    pub page_urls: Vec<String>,
    /// Raw image data (PNG, ICO, JPEG, GIF, WebP, or SVG).
    pub image_data: Vec<u8>,
}

/// Validates favicon data by checking magic bytes for known image formats.
fn is_valid_favicon_data(data: &[u8]) -> bool {
    if data.len() > MAX_FAVICON_SIZE {
        return false;
    }
    if !match_mime_type(data) {
        return false;
    }
    // PNG dimension check
    if data.len() >= 24 && data[0] == 0x89 && data[1] == 0x50 && data[2] == 0x4E && data[3] == 0x47
    {
        let width = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let height = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        if width > 256 || height > 256 {
            return false;
        }
    }
    // ICO dimension check
    if data.len() >= 8 && data[0] == 0x00 && data[1] == 0x00 && data[2] == 0x01 && data[3] == 0x00 {
        let num_images = u16::from_le_bytes([data[4], data[5]]) as usize;
        if data.len() >= 6 + num_images * 16 {
            for i in 0..num_images {
                let entry_offset = 6 + i * 16;
                let w_byte = data[entry_offset];
                let h_byte = data[entry_offset + 1];
                let width: u32 = if w_byte == 0 { 256 } else { w_byte as u32 };
                let height: u32 = if h_byte == 0 { 256 } else { h_byte as u32 };
                if width > 256 || height > 256 {
                    return false;
                }
            }
        }
    }
    true
}

/// Checks magic bytes for supported image formats.
fn match_mime_type(data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    // PNG
    if data[0] == 0x89 && data[1] == 0x50 && data[2] == 0x4E && data[3] == 0x47 {
        return true;
    }
    // ICO
    if data[0] == 0x00 && data[1] == 0x00 && data[2] == 0x01 && data[3] == 0x00 {
        return true;
    }
    // JPEG
    if data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
        return true;
    }
    // GIF
    if data.len() >= 6
        && data[0] == b'G'
        && data[1] == b'I'
        && data[2] == b'F'
        && data[3] == b'8'
        && (data[4] == b'7' || data[4] == b'9')
        && data[5] == b'a'
    {
        return true;
    }
    // WebP
    if data.len() >= 12
        && data[0] == b'R'
        && data[1] == b'I'
        && data[2] == b'F'
        && data[3] == b'F'
        && data[8] == b'W'
        && data[9] == b'E'
        && data[10] == b'B'
        && data[11] == b'P'
    {
        return true;
    }
    // SVG (XML or <svg tag)
    let check_len = data.len().min(100);
    if let Ok(text) = std::str::from_utf8(&data[..check_len]) {
        if text.contains("<svg") || text.contains("<?xml") {
            return true;
        }
    }
    false
}

/// Parses Chromium favicons from a profile directory.
///
/// The `profile_dir` should contain a file named `Favicons`.
pub fn parse_chromium_favicons(profile_dir: &Path) -> ImportResult<Vec<FaviconEntry>> {
    let favicons_path = profile_dir.join("Favicons");

    if !favicons_path.exists() {
        return Err(ImportError::FileNotFound(
            favicons_path.display().to_string(),
        ));
    }

    let conn = open_readonly(&favicons_path)?;

    // Verify required tables exist
    if !table_exists(&conn, "icon_mapping")
        || !table_exists(&conn, "favicon_bitmaps")
        || !table_exists(&conn, "favicons")
    {
        return Err(ImportError::Parse(
            "required favicon tables not found".into(),
        ));
    }

    // Step 1: Load and validate favicon bitmaps once per icon without joining `icon_mapping`
    // or sorting BLOBs in SQLite. Keep the largest valid bitmap per favicon URL.
    let mut icon_stmt = conn
        .prepare(
            "SELECT f.id, f.url, fb.image_data \
             FROM favicons f \
             JOIN favicon_bitmaps fb ON fb.icon_id = f.id \
             WHERE fb.image_data IS NOT NULL AND length(fb.image_data) > 0",
        )
        .map_err(|e| ImportError::Parse(format!("preparing favicons query: {e}")))?;

    let mut entries: Vec<(FaviconEntry, HashSet<String>)> = Vec::new();
    let mut url_to_idx: HashMap<String, usize> = HashMap::new();
    let mut icon_id_to_idx: HashMap<i64, usize> = HashMap::new();

    let icon_rows = icon_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })
        .map_err(|e| ImportError::Parse(format!("querying favicons: {e}")))?;

    for row in icon_rows {
        let (icon_id, favicon_url, image_data) =
            row.map_err(|e| ImportError::Parse(format!("reading favicon row: {e}")))?;

        if !is_valid_favicon_data(&image_data) {
            continue;
        }

        if let Some(&idx) = url_to_idx.get(&favicon_url) {
            if image_data.len() > entries[idx].0.image_data.len() {
                entries[idx].0.image_data = image_data;
            }
            icon_id_to_idx.entry(icon_id).or_insert(idx);
        } else {
            let idx = entries.len();
            url_to_idx.insert(favicon_url.clone(), idx);
            icon_id_to_idx.insert(icon_id, idx);
            entries.push((
                FaviconEntry {
                    favicon_url,
                    page_urls: Vec::new(),
                    image_data,
                },
                HashSet::new(),
            ));
        }
    }

    if icon_id_to_idx.is_empty() {
        return Ok(Vec::new());
    }

    // Step 2: Stream page mappings with zero BLOB I/O and O(1) deduplication.
    let mut map_stmt = conn
        .prepare("SELECT icon_id, page_url FROM icon_mapping")
        .map_err(|e| ImportError::Parse(format!("preparing icon_mapping query: {e}")))?;

    let map_rows = map_stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| ImportError::Parse(format!("querying icon_mapping: {e}")))?;

    for row in map_rows {
        let (icon_id, page_url) =
            row.map_err(|e| ImportError::Parse(format!("reading icon_mapping row: {e}")))?;

        let Some(&idx) = icon_id_to_idx.get(&icon_id) else {
            continue;
        };

        if url::Url::parse(&page_url).is_ok() && entries[idx].1.insert(page_url.clone()) {
            entries[idx].0.page_urls.push(page_url);
        }
    }

    let mut results: Vec<FaviconEntry> = entries
        .into_iter()
        .map(|(entry, _)| entry)
        .filter(|entry| !entry.page_urls.is_empty())
        .collect();
    results.sort_by(|a, b| a.favicon_url.cmp(&b.favicon_url));
    Ok(results)
}

/// Reads a private copy: the browser may hold the live file open or keep rows in its WAL.
fn open_readonly(path: &Path) -> ImportResult<crate::sqlite_snapshot::Snapshot> {
    crate::sqlite_snapshot::open_snapshot(path)
}

fn table_exists(conn: &Connection, table_name: &str) -> bool {
    conn.prepare(&format!(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='{table_name}'"
    ))
    .and_then(|mut stmt| stmt.query_row([], |_| Ok(())))
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ferryx-import-test-chromium-favicons-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Minimal valid 1x1 PNG.
    fn minimal_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
            0x00, 0x00, 0x00, 0x0D, // IHDR length
            0x49, 0x48, 0x44, 0x52, // "IHDR"
            0x00, 0x00, 0x00, 0x01, // width = 1
            0x00, 0x00, 0x00, 0x01, // height = 1
            0x08, 0x02, // bit depth 8, color type 2 (RGB)
            0x00, 0x00, 0x00, // compression, filter, interlace
            0x90, 0x77, 0x53, 0xDE, // CRC
        ]
    }

    fn create_favicons_db(dir: &Path) {
        let db_path = dir.join("Favicons");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE favicons (id INTEGER PRIMARY KEY, url TEXT NOT NULL);
             CREATE TABLE favicon_bitmaps (id INTEGER PRIMARY KEY, icon_id INTEGER NOT NULL, image_data BLOB);
             CREATE TABLE icon_mapping (id INTEGER PRIMARY KEY, page_url TEXT NOT NULL, icon_id INTEGER NOT NULL);",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO favicons (id, url) VALUES (1, 'https://example.com/favicon.png')",
            [],
        )
        .unwrap();

        let png = minimal_png();
        conn.execute(
            "INSERT INTO favicon_bitmaps (icon_id, image_data) VALUES (1, ?1)",
            [&png],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO icon_mapping (page_url, icon_id) VALUES ('https://example.com', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO icon_mapping (page_url, icon_id) VALUES ('https://example.com/page', 1)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn missing_file_returns_file_not_found() {
        let dir = create_test_dir("missing");
        let err = parse_chromium_favicons(&dir).unwrap_err();
        assert!(matches!(err, ImportError::FileNotFound(_)), "got {err:?}");
    }

    #[test]
    fn corrupted_db_returns_error() {
        let dir = create_test_dir("corrupted");
        std::fs::write(dir.join("Favicons"), b"not a sqlite database").unwrap();
        let err = parse_chromium_favicons(&dir).unwrap_err();
        assert!(
            matches!(err, ImportError::Io(_) | ImportError::Parse(_)),
            "got {err:?}",
        );
    }

    #[test]
    fn parses_valid_favicons_db() {
        let dir = create_test_dir("valid");
        create_favicons_db(&dir);

        let entries = parse_chromium_favicons(&dir).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].favicon_url, "https://example.com/favicon.png");
        assert_eq!(entries[0].page_urls.len(), 2);
        assert!(entries[0]
            .page_urls
            .contains(&"https://example.com".to_string()));
        assert!(entries[0]
            .page_urls
            .contains(&"https://example.com/page".to_string()));
        assert!(!entries[0].image_data.is_empty());
    }

    #[test]
    fn rejects_invalid_image_data() {
        let dir = create_test_dir("invalid-img");
        let db_path = dir.join("Favicons");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE favicons (id INTEGER PRIMARY KEY, url TEXT NOT NULL);
             CREATE TABLE favicon_bitmaps (id INTEGER PRIMARY KEY, icon_id INTEGER, image_data BLOB);
             CREATE TABLE icon_mapping (id INTEGER PRIMARY KEY, page_url TEXT, icon_id INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO favicons (id, url) VALUES (1, 'https://bad.com/icon')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO favicon_bitmaps (icon_id, image_data) VALUES (1, X'DEADBEEF')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO icon_mapping (page_url, icon_id) VALUES ('https://bad.com', 1)",
            [],
        )
        .unwrap();

        let entries = parse_chromium_favicons(&dir).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn match_mime_type_detects_formats() {
        assert!(match_mime_type(&[0x89, 0x50, 0x4E, 0x47])); // PNG
        assert!(match_mime_type(&[0x00, 0x00, 0x01, 0x00])); // ICO
        assert!(match_mime_type(&[0xFF, 0xD8, 0xFF, 0xE0])); // JPEG
        assert!(match_mime_type(b"GIF87a")); // GIF87a
        assert!(match_mime_type(b"GIF89a")); // GIF89a
        assert!(!match_mime_type(&[0x01, 0x02, 0x03, 0x04])); // Random
    }

    #[test]
    fn deduplicates_pages_selects_largest_bitmap_and_drops_orphans() {
        let dir = create_test_dir("dedup-and-bitmaps");
        let db_path = dir.join("Favicons");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE favicons (id INTEGER PRIMARY KEY, url TEXT NOT NULL);
             CREATE TABLE favicon_bitmaps (id INTEGER PRIMARY KEY, icon_id INTEGER NOT NULL, image_data BLOB);
             CREATE TABLE icon_mapping (id INTEGER PRIMARY KEY, page_url TEXT NOT NULL, icon_id INTEGER NOT NULL);",
        )
        .unwrap();

        let small_png = minimal_png();
        let mut large_png = minimal_png();
        large_png.extend_from_slice(&[0u8; 256]);

        conn.execute(
            "INSERT INTO favicons (id, url) VALUES (1, 'https://b.test/fav.png'), (2, 'https://a.test/fav.png'), (3, 'https://orphan.test/fav.png')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO favicon_bitmaps (icon_id, image_data) VALUES (1, ?1), (1, ?2), (2, ?1), (3, ?1)",
            rusqlite::params![&small_png, &large_png],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO icon_mapping (page_url, icon_id) VALUES
             ('https://b.test/1', 1),
             ('https://b.test/1', 1),
             ('not-a-url', 1),
             ('https://b.test/2', 1),
             ('https://a.test/', 2)",
            [],
        )
        .unwrap();

        let entries = parse_chromium_favicons(&dir).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].favicon_url, "https://a.test/fav.png");
        assert_eq!(entries[0].page_urls, vec!["https://a.test/".to_string()]);
        assert_eq!(entries[1].favicon_url, "https://b.test/fav.png");
        assert_eq!(
            entries[1].page_urls,
            vec![
                "https://b.test/1".to_string(),
                "https://b.test/2".to_string()
            ]
        );
        assert_eq!(entries[1].image_data.len(), large_png.len());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_chromium_favicons_35k_mappings() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("Favicons");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA synchronous = OFF;
             PRAGMA journal_mode = MEMORY;
             CREATE TABLE favicons (id INTEGER PRIMARY KEY, url TEXT NOT NULL);
             CREATE TABLE favicon_bitmaps (id INTEGER PRIMARY KEY, icon_id INTEGER NOT NULL, image_data BLOB);
             CREATE TABLE icon_mapping (id INTEGER PRIMARY KEY, page_url TEXT NOT NULL, icon_id INTEGER NOT NULL);",
        )
        .unwrap();

        let mut png_8k = minimal_png();
        png_8k.resize(8192, 0);
        let mut png_4k = minimal_png();
        png_4k.resize(4096, 0);

        let icons = 300i64;
        let mappings = 35_000i64;
        conn.execute_batch("BEGIN").unwrap();
        {
            let mut f_stmt = conn
                .prepare("INSERT INTO favicons (id, url) VALUES (?1, ?2)")
                .unwrap();
            let mut b_stmt = conn
                .prepare("INSERT INTO favicon_bitmaps (icon_id, image_data) VALUES (?1, ?2)")
                .unwrap();
            for i in 1..=icons {
                f_stmt
                    .execute(rusqlite::params![
                        i,
                        format!("https://site{i}.example/favicon.png")
                    ])
                    .unwrap();
                b_stmt.execute(rusqlite::params![i, &png_4k]).unwrap();
                b_stmt.execute(rusqlite::params![i, &png_8k]).unwrap();
            }
            let mut m_stmt = conn
                .prepare("INSERT INTO icon_mapping (page_url, icon_id) VALUES (?1, ?2)")
                .unwrap();
            for m in 0..mappings {
                let icon_id = (m % icons) + 1;
                m_stmt
                    .execute(rusqlite::params![
                        format!("https://site{icon_id}.example/page/{m}"),
                        icon_id
                    ])
                    .unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
        drop(conn);

        let start = std::time::Instant::now();
        let entries = parse_chromium_favicons(dir.path()).unwrap();
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let total_pages: usize = entries.iter().map(|e| e.page_urls.len()).sum();
        assert_eq!(entries.len(), icons as usize);
        assert_eq!(total_pages, mappings as usize);
        println!(
            "10WH_BENCH chromium_favicons_35k_mappings icons={} mappings={} elapsed_ms={:.2}",
            entries.len(),
            total_pages,
            elapsed_ms
        );
    }
}
