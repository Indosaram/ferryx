//! Read-only Memory & History MCP stdio server (`ferryx-cli browser mcp --memory`).
//!
//! Speaks JSON-RPC 2.0 (one message per line) using the same bounded framing as `browser_mcp::mcp`,
//! and exposes **exactly 4 read-only tools** (zero browser mutation tools):
//! - `memory_search` (`query`, `limit`)
//! - `memory_read` (`path`)
//! - `history_search` (`query`, `limit`, `since`, `source`)
//! - `history_read` (`ids`)
//!
//! Also provides [`memory_fs`], the shared read-only Markdown memory inspector reused by
//! `cli::browser_memory`.

use std::path::PathBuf;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncWrite};

use ferryx_browser::browser::library::context_awareness::{
    current_time_ms, merged_history_search, parse_since_duration_ms, read_unified_entries,
    CaptureSource,
};

use crate::browser::agent::pipe::{self, FrameError, MAX_FRAME_BYTES};

/// Protocol revisions this server speaks; the first is offered when the client asks for another.
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Exact set of read-only tool names exposed by `ferryx-cli browser mcp --memory`.
pub const MEMORY_MCP_TOOLS: [&str; 4] = [
    "memory_search",
    "memory_read",
    "history_search",
    "history_read",
];

/// Maximum number of IDs accepted in a single `history_read` call.
pub const MAX_HISTORY_READ_IDS: usize = 200;

/// Read-only Markdown memory filesystem scanner, path validator, and BM25 search engine.
pub mod memory_fs {
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::path::{Component, Path, PathBuf};

    use serde::{Deserialize, Serialize};

    /// Environment variable overriding memory root directories (OS path-list syntax).
    pub const FERRYX_MEMORY_DIR_ENV: &str = "FERRYX_MEMORY_DIR";
    /// Maximum Markdown file size read into memory (2 MiB).
    pub const MAX_MEMORY_FILE_BYTES: u64 = 2 * 1024 * 1024;
    /// Maximum prefix bytes read per file during `list_memory_files` title extraction.
    pub const MAX_MEMORY_TITLE_READ_BYTES: u64 = 4096;
    /// Maximum cumulative bytes read across all files during one `search_memory_files` call (64 MiB).
    pub const MAX_MEMORY_SEARCH_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_WALK_DEPTH: usize = 16;
    const MAX_INDEXED_FILES: usize = 5_000;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct MemoryRootsInfo {
        pub primary: PathBuf,
        pub roots: Vec<PathBuf>,
        pub existing_roots: Vec<PathBuf>,
        pub from_env: bool,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct MemoryFileEntry {
        /// Forward-slash normalized relative path within the memory root.
        pub path: String,
        pub title: String,
        pub bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub modified_ms: Option<i64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct MemoryFileContent {
        pub path: String,
        pub title: String,
        pub bytes: u64,
        pub content: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct MemorySearchHit {
        pub path: String,
        pub title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub heading: Option<String>,
        pub snippet: String,
        pub score: f64,
    }

    /// Resolves Ferryx's memory directories: `FERRYX_MEMORY_DIR` when set, otherwise
    /// `<data>/memory` plus Hub agent memory directories if present.
    pub fn resolve_memory_roots() -> MemoryRootsInfo {
        if let Some(raw) = std::env::var_os(FERRYX_MEMORY_DIR_ENV).filter(|v| !v.is_empty()) {
            let mut roots = Vec::new();
            for candidate in std::env::split_paths(&raw) {
                if !candidate.as_os_str().is_empty() && !roots.contains(&candidate) {
                    roots.push(candidate);
                }
            }
            let primary = roots
                .first()
                .cloned()
                .unwrap_or_else(|| PathBuf::from(&raw));
            let existing_roots = roots.iter().filter(|p| p.is_dir()).cloned().collect();
            return MemoryRootsInfo {
                primary,
                roots,
                existing_roots,
                from_env: true,
            };
        }

        let mut roots: Vec<PathBuf> = Vec::new();
        let mut push_unique = |p: PathBuf| {
            if !roots.contains(&p) {
                roots.push(p);
            }
        };

        if let Some(data_root) = crate::browser::data_paths::process_data_root() {
            push_unique(data_root.join("memory"));
            push_unique(data_root.join("hub").join("memory"));
        }
        if let Some(home) = ferryx_foundation::runtime_paths::home_dir() {
            push_unique(home.join(".ferryx").join("memory"));
            let omo_memory = home.join(".omo").join("memory");
            if omo_memory.is_dir() {
                push_unique(omo_memory);
            }
        }
        if roots.is_empty() {
            roots.push(PathBuf::from("memory"));
        }
        let primary = roots[0].clone();
        let existing_roots = roots.iter().filter(|p| p.is_dir()).cloned().collect();
        MemoryRootsInfo {
            primary,
            roots,
            existing_roots,
            from_env: false,
        }
    }

    /// Strictly validates a caller-provided relative Markdown path, rejecting `..`, absolute
    /// paths, drive prefixes, NUL bytes, non-`.md` files, and empty segments.
    pub fn validate_rel_memory_path(raw: &str) -> Result<Vec<String>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("memory path cannot be empty".to_owned());
        }
        if trimmed.contains('\0') {
            return Err("memory path contains NUL byte".to_owned());
        }
        if trimmed.starts_with('/') || trimmed.starts_with('\\') {
            return Err(format!(
                "refused absolute memory path `{raw}`: path must be relative to the memory root"
            ));
        }

        // Reject OS-native prefixes, root dirs, `.` and `..` components.
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(_) => {}
                Component::ParentDir => {
                    return Err(format!(
                        "refused path traversal in memory path `{raw}`"
                    ));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(format!(
                        "refused absolute or prefixed memory path `{raw}`"
                    ));
                }
                Component::CurDir => {
                    return Err(format!(
                        "refused relative `.` segment in memory path `{raw}`"
                    ));
                }
            }
        }

        // Also validate slash/backslash-split segments identically across Unix & Windows.
        let mut segments = Vec::new();
        for seg in trimmed.split(['/', '\\']) {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
                return Err(format!(
                    "refused unsafe segment in memory path `{raw}`"
                ));
            }
            segments.push(seg.to_owned());
        }
        let last = segments
            .last()
            .ok_or_else(|| "memory path cannot be empty".to_owned())?;
        if !last.to_ascii_lowercase().ends_with(".md") {
            return Err(format!(
                "refused non-Markdown memory path `{raw}`: only `.md` files may be read"
            ));
        }
        Ok(segments)
    }

    fn is_markdown_file_name(name: &str) -> bool {
        name.to_ascii_lowercase().ends_with(".md")
    }

    fn extract_title_from_markdown(content: &str, rel_path: &str) -> String {
        for line in content.lines().take(30) {
            let trimmed = line.trim();
            if let Some(heading) = trimmed.strip_prefix("# ") {
                let title = heading.trim();
                if !title.is_empty() {
                    return title.to_owned();
                }
            }
        }
        Path::new(rel_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(rel_path)
            .to_owned()
    }

    fn file_modified_ms(meta: &fs::Metadata) -> Option<i64> {
        let modified = meta.modified().ok()?;
        let dur = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
        i64::try_from(dur.as_millis()).ok()
    }

    /// Opens `path` without following symlinks (`O_NOFOLLOW` on Unix) and verifies the opened
    /// descriptor is a regular file with matching `(dev, ino)` on Unix.
    fn open_verified_regular_file(
        path: &Path,
        expected_meta: &fs::Metadata,
        label: &str,
    ) -> Result<(fs::File, fs::Metadata), String> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(path).map_err(|err| {
            #[cfg(unix)]
            if err.raw_os_error() == Some(libc::ELOOP) {
                return format!("refused symlink in memory path `{label}`");
            }
            format!("failed to open memory file `{label}`: {err}")
        })?;

        let opened_meta = file
            .metadata()
            .map_err(|err| format!("cannot stat opened memory file `{label}`: {err}"))?;
        if !opened_meta.is_file() {
            return Err(format!("memory path `{label}` is not a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if opened_meta.dev() != expected_meta.dev() || opened_meta.ino() != expected_meta.ino()
            {
                return Err(format!(
                    "refused memory file `{label}`: file identity changed during open"
                ));
            }
        }
        #[cfg(not(unix))]
        let _ = expected_meta;
        Ok((file, opened_meta))
    }

    /// Opens `path` without following symlinks (`O_NOFOLLOW` on Unix), verifies the opened
    /// descriptor is a regular file with matching `(dev, ino)` on Unix, and reads at most
    /// `max_bytes` bytes using a bounded `Read::take(max_bytes + 1)`.
    fn open_regular_file_bounded(
        path: &Path,
        expected_meta: &fs::Metadata,
        max_bytes: u64,
        label: &str,
    ) -> Result<(String, u64), String> {
        use std::io::Read;

        let (file, _opened_meta) = open_verified_regular_file(path, expected_meta, label)?;
        let mut raw = Vec::new();
        file.take(max_bytes + 1)
            .read_to_end(&mut raw)
            .map_err(|err| format!("failed to read memory file `{label}`: {err}"))?;
        if raw.len() as u64 > max_bytes {
            return Err(format!(
                "memory file `{label}` exceeds maximum readable size ({max_bytes} bytes)"
            ));
        }
        let byte_len = raw.len() as u64;
        let content = String::from_utf8(raw)
            .map_err(|err| format!("memory file `{label}` is not valid UTF-8: {err}"))?;
        Ok((content, byte_len))
    }

    /// Opens `path` with the same `O_NOFOLLOW` + `(dev, ino)` regular-file verification as
    /// [`open_regular_file_bounded`] and reads at most `prefix_bytes` bytes for lightweight title
    /// extraction, returning `(utf8_prefix, full_file_len)`.
    fn open_regular_file_prefix_bounded(
        path: &Path,
        expected_meta: &fs::Metadata,
        prefix_bytes: u64,
        label: &str,
    ) -> Result<(String, u64), String> {
        use std::io::Read;

        let (file, opened_meta) = open_verified_regular_file(path, expected_meta, label)?;
        let mut raw = Vec::new();
        file.take(prefix_bytes)
            .read_to_end(&mut raw)
            .map_err(|err| format!("failed to read memory file `{label}`: {err}"))?;
        let prefix = match String::from_utf8(raw) {
            Ok(s) => s,
            Err(err) => {
                let valid_len = err.utf8_error().valid_up_to();
                let bytes = err.into_bytes();
                if bytes.len() as u64 == prefix_bytes && bytes.len() - valid_len < 4 {
                    String::from_utf8_lossy(&bytes[..valid_len]).into_owned()
                } else {
                    return Err(format!("memory file `{label}` is not valid UTF-8"));
                }
            }
        };
        Ok((prefix, opened_meta.len()))
    }

    /// Lists all regular `.md` files under `roots` without following any symlinks.
    pub fn list_memory_files(roots: &[PathBuf]) -> Result<Vec<MemoryFileEntry>, String> {
        let mut entries: Vec<MemoryFileEntry> = Vec::new();
        let mut seen_rel: HashSet<String> = HashSet::new();

        for root in roots {
            let Ok(root_meta) = fs::symlink_metadata(root) else {
                continue;
            };
            if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
                continue;
            }
            let Ok(canon_root) = fs::canonicalize(root) else {
                continue;
            };

            let mut stack: Vec<(PathBuf, String, usize)> = vec![(canon_root.clone(), String::new(), 0)];
            while let Some((dir_path, rel_prefix, depth)) = stack.pop() {
                if depth > MAX_WALK_DEPTH || entries.len() >= MAX_INDEXED_FILES {
                    continue;
                }
                let Ok(read_dir) = fs::read_dir(&dir_path) else {
                    continue;
                };
                let mut children: Vec<(String, PathBuf)> = Vec::new();
                for item in read_dir.flatten() {
                    let name = item.file_name().to_string_lossy().into_owned();
                    children.push((name, item.path()));
                }
                children.sort_by(|a, b| a.0.cmp(&b.0));

                for (name, child_path) in children {
                    if entries.len() >= MAX_INDEXED_FILES {
                        break;
                    }
                    let Ok(meta) = fs::symlink_metadata(&child_path) else {
                        continue;
                    };
                    // Never follow symlinks (neither symlinked directories nor symlinked files).
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    let rel = if rel_prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{rel_prefix}/{name}")
                    };
                    if meta.is_dir() {
                        if name.starts_with('.') {
                            continue;
                        }
                        stack.push((child_path, rel, depth + 1));
                    } else if meta.is_file() && is_markdown_file_name(&name) {
                        if !seen_rel.insert(rel.clone()) {
                            continue;
                        }
                        let (title, bytes) = if meta.len() <= MAX_MEMORY_FILE_BYTES {
                            match open_regular_file_prefix_bounded(
                                &child_path,
                                &meta,
                                MAX_MEMORY_TITLE_READ_BYTES,
                                &rel,
                            ) {
                                Ok((head, byte_len)) => {
                                    (extract_title_from_markdown(&head, &rel), byte_len)
                                }
                                Err(err)
                                    if err.contains("symlink")
                                        || err.contains("identity changed")
                                        || err.contains("not a regular file") =>
                                {
                                    continue;
                                }
                                Err(_) => (extract_title_from_markdown("", &rel), meta.len()),
                            }
                        } else {
                            (extract_title_from_markdown("", &rel), meta.len())
                        };
                        entries.push(MemoryFileEntry {
                            path: rel,
                            title,
                            bytes,
                            modified_ms: file_modified_ms(&meta),
                        });
                    }
                }
            }
        }

        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    /// Reads one Markdown file by relative path, strictly jailed inside `roots` without
    /// following any symlinks at any path component.
    pub fn read_memory_file(
        roots: &[PathBuf],
        rel_path: &str,
    ) -> Result<MemoryFileContent, String> {
        let segments = validate_rel_memory_path(rel_path)?;
        let normalized_rel = segments.join("/");

        for root in roots {
            let Ok(root_meta) = fs::symlink_metadata(root) else {
                continue;
            };
            if root_meta.file_type().is_symlink() {
                return Err(format!(
                    "refused symlinked memory root `{}`",
                    root.display()
                ));
            }
            if !root_meta.is_dir() {
                continue;
            }
            let canon_root = fs::canonicalize(root)
                .map_err(|e| format!("failed to canonicalize memory root: {e}"))?;

            let mut cur = canon_root.clone();
            let mut missing_here = false;
            for seg in &segments {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(format!(
                                "refused symlink in memory path `{normalized_rel}`"
                            ));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        missing_here = true;
                        break;
                    }
                    Err(err) => {
                        return Err(format!("cannot inspect memory path `{normalized_rel}`: {err}"));
                    }
                }
            }
            if missing_here {
                continue;
            }

            let meta = fs::symlink_metadata(&cur)
                .map_err(|e| format!("cannot stat memory file `{normalized_rel}`: {e}"))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refused symlink in memory path `{normalized_rel}`"
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "memory path `{normalized_rel}` is not a regular file"
                ));
            }
            let canon_target = fs::canonicalize(&cur)
                .map_err(|e| format!("failed to canonicalize `{normalized_rel}`: {e}"))?;
            if !canon_target.starts_with(&canon_root) {
                return Err(format!(
                    "refused path escape outside memory root for `{normalized_rel}`"
                ));
            }
            if meta.len() > MAX_MEMORY_FILE_BYTES {
                return Err(format!(
                    "memory file `{normalized_rel}` exceeds maximum readable size ({MAX_MEMORY_FILE_BYTES} bytes)"
                ));
            }
            let (content, bytes) =
                open_regular_file_bounded(&cur, &meta, MAX_MEMORY_FILE_BYTES, &normalized_rel)?;
            let title = extract_title_from_markdown(&content, &normalized_rel);
            return Ok(MemoryFileContent {
                path: normalized_rel,
                title,
                bytes,
                content,
            });
        }

        Err(format!("memory file not found: `{normalized_rel}`"))
    }

    fn tokenize(text: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut current = String::new();
        for ch in text.chars() {
            if ch.is_alphanumeric() {
                for lower in ch.to_lowercase() {
                    current.push(lower);
                }
            } else if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            tokens.push(current);
        }
        tokens
    }

    fn count_tokens_for_query(
        text: &str,
        query_set: &HashSet<&str>,
    ) -> (usize, HashMap<String, usize>) {
        let mut doc_len = 0usize;
        let mut tf: HashMap<String, usize> = HashMap::new();
        let mut current = String::new();
        for ch in text.chars() {
            if ch.is_alphanumeric() {
                for lower in ch.to_lowercase() {
                    current.push(lower);
                }
            } else if !current.is_empty() {
                doc_len += 1;
                if query_set.contains(current.as_str()) {
                    *tf.entry(std::mem::take(&mut current)).or_insert(0) += 1;
                } else {
                    current.clear();
                }
            }
        }
        if !current.is_empty() {
            doc_len += 1;
            if query_set.contains(current.as_str()) {
                *tf.entry(current).or_insert(0) += 1;
            }
        }
        (doc_len, tf)
    }

    struct IndexedMemoryDoc {
        path: String,
        title: String,
        body_tf: HashMap<String, usize>,
        heading_terms: HashSet<String>,
        path_terms: HashSet<String>,
        doc_len: usize,
        phrase_match: bool,
        heading: Option<String>,
        snippet: String,
    }

    fn best_snippet_and_heading(
        content: &str,
        query_terms: &[String],
    ) -> (Option<String>, String) {
        let mut current_heading: Option<String> = None;
        let mut best_heading: Option<String> = None;
        let mut best_line: Option<&str> = None;
        let mut best_hits = 0usize;

        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with('#') {
                let heading_text = trimmed.trim_start_matches('#').trim();
                if !heading_text.is_empty() {
                    current_heading = Some(heading_text.to_owned());
                }
            }
            let lower = trimmed.to_lowercase();
            let hits = query_terms
                .iter()
                .filter(|term| lower.contains(term.as_str()))
                .count();
            if hits > best_hits {
                best_hits = hits;
                best_line = Some(trimmed);
                best_heading = current_heading.clone();
            }
        }

        let raw_snippet = best_line.unwrap_or_else(|| {
            content
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
        });
        let snippet = if raw_snippet.chars().count() <= 240 {
            raw_snippet.to_owned()
        } else {
            let mut s: String = raw_snippet.chars().take(237).collect();
            s.push_str("...");
            s
        };
        (best_heading, snippet)
    }

    /// Searches all `.md` files in `roots` using Okapi BM25 lexical scoring boosted by heading
    /// and filename matches, returning ranked snippets under [`MAX_MEMORY_SEARCH_TOTAL_BYTES`].
    pub fn search_memory_files(
        roots: &[PathBuf],
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemorySearchHit>, String> {
        search_memory_files_with_budget(roots, query, limit, MAX_MEMORY_SEARCH_TOTAL_BYTES)
    }

    pub(crate) fn search_memory_files_with_budget(
        roots: &[PathBuf],
        query: &str,
        limit: usize,
        max_total_bytes: u64,
    ) -> Result<Vec<MemorySearchHit>, String> {
        if limit == 0 || max_total_bytes == 0 {
            return Ok(Vec::new());
        }
        let limit = limit.min(100);
        let query_tokens = tokenize(query);
        if query_tokens.is_empty() {
            return Ok(Vec::new());
        }
        let unique_query: Vec<String> = {
            let mut seen = HashSet::new();
            query_tokens
                .iter()
                .filter(|t| seen.insert((*t).clone()))
                .cloned()
                .collect()
        };
        let query_set: HashSet<&str> = unique_query.iter().map(String::as_str).collect();
        let query_lower = query.trim().to_lowercase();

        let listed = list_memory_files(roots)?;
        let mut docs: Vec<IndexedMemoryDoc> = Vec::with_capacity(listed.len());
        let mut total_bytes_read: u64 = 0;
        for entry in &listed {
            if total_bytes_read >= max_total_bytes {
                break;
            }
            if entry.bytes > MAX_MEMORY_FILE_BYTES
                || total_bytes_read.saturating_add(entry.bytes) > max_total_bytes
            {
                continue;
            }
            let Ok(file) = read_memory_file(roots, &entry.path) else {
                continue;
            };
            total_bytes_read = total_bytes_read.saturating_add(file.bytes);
            if total_bytes_read > max_total_bytes {
                break;
            }

            // Compute term frequencies (query terms only), phrase match, and bounded snippet now
            // so `file.content` is dropped immediately rather than kept resident across all files.
            let (doc_len, body_tf) = count_tokens_for_query(&file.content, &query_set);
            let mut heading_terms: HashSet<String> = HashSet::new();
            for line in file.content.lines() {
                if line.trim_start().starts_with('#') {
                    for tok in tokenize(line) {
                        if query_set.contains(tok.as_str()) {
                            heading_terms.insert(tok);
                        }
                    }
                }
            }
            let path_terms: HashSet<String> = tokenize(&file.path)
                .into_iter()
                .filter(|tok| query_set.contains(tok.as_str()))
                .collect();
            let has_any_hit =
                !body_tf.is_empty() || !heading_terms.is_empty() || !path_terms.is_empty();
            let (phrase_match, heading, snippet) = if has_any_hit {
                let pm =
                    unique_query.len() > 1 && file.content.to_lowercase().contains(&query_lower);
                let (h, s) = best_snippet_and_heading(&file.content, &unique_query);
                (pm, h, s)
            } else {
                (false, None, String::new())
            };

            docs.push(IndexedMemoryDoc {
                path: file.path,
                title: file.title,
                body_tf,
                heading_terms,
                path_terms,
                doc_len,
                phrase_match,
                heading,
                snippet,
            });
        }

        if docs.is_empty() {
            return Ok(Vec::new());
        }

        let n_docs = docs.len() as f64;
        let avgdl = (docs.iter().map(|d| d.doc_len).sum::<usize>() as f64 / n_docs).max(1.0);

        let mut df: HashMap<&str, usize> = HashMap::new();
        for term in &unique_query {
            let count = docs
                .iter()
                .filter(|d| {
                    d.body_tf.contains_key(term.as_str())
                        || d.heading_terms.contains(term.as_str())
                        || d.path_terms.contains(term.as_str())
                })
                .count();
            df.insert(term.as_str(), count);
        }

        let k1 = 1.2_f64;
        let b = 0.75_f64;
        let mut hits: Vec<MemorySearchHit> = Vec::new();
        for doc in &docs {
            let mut score = 0.0_f64;
            for term in &unique_query {
                let doc_freq = *df.get(term.as_str()).unwrap_or(&0) as f64;
                if doc_freq == 0.0 {
                    continue;
                }
                let idf = ((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
                if let Some(&tf_raw) = doc.body_tf.get(term.as_str()) {
                    let tf = tf_raw as f64;
                    let denom = tf + k1 * (1.0 - b + b * (doc.doc_len as f64 / avgdl));
                    score += idf * (tf * (k1 + 1.0)) / denom;
                }
                if doc.heading_terms.contains(term.as_str()) {
                    score += idf * 2.5;
                }
                if doc.path_terms.contains(term.as_str()) {
                    score += idf * 1.8;
                }
            }

            if score <= 0.0 {
                continue;
            }
            if unique_query.len() > 1 && doc.phrase_match {
                score += 1.5;
            }

            hits.push(MemorySearchHit {
                path: doc.path.clone(),
                title: doc.title.clone(),
                heading: doc.heading.clone(),
                snippet: doc.snippet.clone(),
                score: (score * 1000.0).round() / 1000.0,
            });
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.path.cmp(&b.path))
        });
        hits.truncate(limit);
        Ok(hits)
    }
}

/// Configuration for the read-only memory/history MCP server.
#[derive(Debug, Clone)]
pub struct MemoryMcpConfig {
    pub memory_roots: Vec<PathBuf>,
    pub data_dir: Option<PathBuf>,
}

impl MemoryMcpConfig {
    pub fn from_env() -> Self {
        let roots_info = memory_fs::resolve_memory_roots();
        Self {
            memory_roots: roots_info.roots,
            data_dir: crate::browser::data_paths::process_data_root(),
        }
    }
}

fn result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

fn tool_ok(value: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": value.to_string() }],
        "structuredContent": value,
        "isError": false,
    })
}

fn tool_err(code: &str, message: impl AsRef<str>) -> Value {
    let msg = message.as_ref();
    json!({
        "content": [{ "type": "text", "text": format!("{code}: {msg}") }],
        "structuredContent": { "code": code, "message": msg },
        "isError": true,
    })
}

fn initialize(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = requested
        .filter(|version| PROTOCOL_VERSIONS.contains(version))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "ferryx-memory", "version": env!("FERRYX_APP_VERSION") },
    })
}

fn read_only_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false,
    })
}

fn list_tools() -> Value {
    json!({
        "tools": [
            {
                "name": "memory_search",
                "description": "Search local Ferryx Markdown memory files using BM25 lexical + heading ranking (read-only).",
                "annotations": read_only_annotations(),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Search keywords or phrase."
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 100,
                            "description": "Maximum number of hits to return (default 10)."
                        }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "memory_read",
                "description": "Read one Markdown memory file by relative path inside the memory root (read-only; rejects traversal and symlinks).",
                "annotations": read_only_annotations(),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative `.md` path returned by `memory_search`."
                        }
                    },
                    "required": ["path"]
                }
            },
            {
                "name": "history_search",
                "description": "Search or browse local context-awareness captures and browser URL history (read-only).",
                "annotations": read_only_annotations(),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Optional FTS5 search query; omit for reverse-chronological timeline."
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 200,
                            "description": "Maximum number of results (default 20)."
                        },
                        "since": {
                            "type": "string",
                            "description": "Optional time cutoff (e.g. `2h`, `7d`, `today`, `YYYY-MM-DD`, or Unix ms)."
                        },
                        "source": {
                            "type": "string",
                            "enum": ["browser", "app"],
                            "description": "Optional capture source filter."
                        }
                    },
                    "required": []
                }
            },
            {
                "name": "history_read",
                "description": "Read full capture or history visit details by IDs returned from `history_search` (read-only).",
                "annotations": read_only_annotations(),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "maxItems": MAX_HISTORY_READ_IDS,
                            "description": "Capture IDs (`cap_*`) or history visit IDs (`hist_*`), up to 200 per call."
                        }
                    },
                    "required": ["ids"]
                }
            }
        ]
    })
}

fn parse_optional_limit(
    arguments: &Map<String, Value>,
    default: usize,
    max: usize,
) -> Result<usize, String> {
    match arguments.get("limit") {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => {
            let Some(v) = n.as_u64() else {
                return Err("`limit` must be a positive integer".to_owned());
            };
            if v == 0 {
                return Err("`limit` must be at least 1".to_owned());
            }
            Ok(usize::try_from(v).unwrap_or(max).min(max))
        }
        Some(_) => Err("`limit` must be an integer".to_owned()),
    }
}

async fn call_tool(config: &MemoryMcpConfig, id: Value, params: Option<&Value>) -> Value {
    let Some(name) = params
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
    else {
        return rpc_error(id, INVALID_PARAMS, "tools/call needs a tool name", None);
    };
    if !MEMORY_MCP_TOOLS.contains(&name) {
        return rpc_error(
            id,
            INVALID_PARAMS,
            "unknown tool",
            Some(json!({ "name": name })),
        );
    }
    let arguments = match params.and_then(|params| params.get("arguments")) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(obj)) => obj.clone(),
        Some(_) => {
            return rpc_error(id, INVALID_PARAMS, "tool arguments must be an object", None);
        }
    };

    match name {
        "memory_search" => {
            let Some(query) = arguments.get("query").and_then(Value::as_str) else {
                return result(id, tool_err("INVALID_ARGUMENT", "`query` string is required"));
            };
            if query.trim().is_empty() {
                return result(
                    id,
                    tool_err("INVALID_ARGUMENT", "`query` cannot be empty"),
                );
            }
            let limit = match parse_optional_limit(&arguments, 10, 100) {
                Ok(l) => l,
                Err(msg) => return result(id, tool_err("INVALID_ARGUMENT", msg)),
            };
            let roots = config.memory_roots.clone();
            let query_owned = query.to_owned();
            let outcome = ferryx_foundation::task::spawn_blocking(move || {
                memory_fs::search_memory_files(&roots, &query_owned, limit)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            match outcome {
                Ok(hits) => result(
                    id,
                    tool_ok(json!({
                        "count": hits.len(),
                        "hits": hits,
                    })),
                ),
                Err(msg) => result(id, tool_err("MEMORY_SEARCH_FAILED", msg)),
            }
        }
        "memory_read" => {
            let Some(path) = arguments.get("path").and_then(Value::as_str) else {
                return result(id, tool_err("INVALID_ARGUMENT", "`path` string is required"));
            };
            let roots = config.memory_roots.clone();
            let path_owned = path.to_owned();
            let outcome = ferryx_foundation::task::spawn_blocking(move || {
                memory_fs::read_memory_file(&roots, &path_owned)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            match outcome {
                Ok(file) => result(id, tool_ok(serde_json::to_value(file).unwrap_or(Value::Null))),
                Err(msg) => result(id, tool_err("MEMORY_READ_REFUSED", msg)),
            }
        }
        "history_search" => {
            let query = match arguments.get("query") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    return result(
                        id,
                        tool_err("INVALID_ARGUMENT", "`query` must be a string"),
                    );
                }
            };
            let limit = match parse_optional_limit(&arguments, 20, 200) {
                Ok(l) => l,
                Err(msg) => return result(id, tool_err("INVALID_ARGUMENT", msg)),
            };
            let since_ms = match arguments.get("since") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => match parse_since_duration_ms(raw, current_time_ms()) {
                    Ok(ms) => Some(ms),
                    Err(msg) => return result(id, tool_err("INVALID_ARGUMENT", msg)),
                },
                Some(Value::Number(n)) => match n.as_i64() {
                    Some(ms) => Some(ms),
                    None => {
                        return result(
                            id,
                            tool_err("INVALID_ARGUMENT", "`since` must be a string or epoch ms"),
                        );
                    }
                },
                Some(_) => {
                    return result(
                        id,
                        tool_err("INVALID_ARGUMENT", "`since` must be a string or epoch ms"),
                    );
                }
            };
            let source = match arguments.get("source") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => match CaptureSource::from_str_opt(s) {
                    Some(src) => Some(src),
                    None => {
                        return result(
                            id,
                            tool_err(
                                "INVALID_ARGUMENT",
                                format!("invalid `source` `{s}`: expected `browser` or `app`"),
                            ),
                        );
                    }
                },
                Some(_) => {
                    return result(
                        id,
                        tool_err("INVALID_ARGUMENT", "`source` must be `browser` or `app`"),
                    );
                }
            };
            let Some(data_dir) = config.data_dir.clone() else {
                return result(
                    id,
                    tool_err(
                        "HISTORY_UNAVAILABLE",
                        "cannot determine Ferryx data directory",
                    ),
                );
            };
            let outcome = ferryx_foundation::task::spawn_blocking(move || {
                merged_history_search(&data_dir, query.as_deref(), limit, since_ms, source)
                    .map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            match outcome {
                Ok(entries) => result(
                    id,
                    tool_ok(json!({
                        "count": entries.len(),
                        "entries": entries,
                    })),
                ),
                Err(msg) => result(id, tool_err("HISTORY_SEARCH_FAILED", msg)),
            }
        }
        "history_read" => {
            let Some(raw_ids) = arguments.get("ids").and_then(Value::as_array) else {
                return result(
                    id,
                    tool_err("INVALID_ARGUMENT", "`ids` must be a non-empty array of strings"),
                );
            };
            if raw_ids.len() > MAX_HISTORY_READ_IDS {
                return rpc_error(
                    id,
                    INVALID_PARAMS,
                    &format!("`ids` exceeds maximum of {MAX_HISTORY_READ_IDS} entries"),
                    Some(json!({
                        "maxIds": MAX_HISTORY_READ_IDS,
                        "received": raw_ids.len(),
                    })),
                );
            }
            let mut ids = Vec::with_capacity(raw_ids.len());
            for item in raw_ids {
                let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return result(
                        id,
                        tool_err("INVALID_ARGUMENT", "every entry in `ids` must be a non-empty string"),
                    );
                };
                ids.push(s.to_owned());
            }
            if ids.is_empty() {
                return result(
                    id,
                    tool_err("INVALID_ARGUMENT", "`ids` must contain at least one id"),
                );
            }
            let Some(data_dir) = config.data_dir.clone() else {
                return result(
                    id,
                    tool_err(
                        "HISTORY_UNAVAILABLE",
                        "cannot determine Ferryx data directory",
                    ),
                );
            };
            let outcome = ferryx_foundation::task::spawn_blocking(move || {
                read_unified_entries(&data_dir, &ids).map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            match outcome {
                Ok(entries) => result(
                    id,
                    tool_ok(json!({
                        "count": entries.len(),
                        "entries": entries,
                    })),
                ),
                Err(msg) => result(id, tool_err("HISTORY_READ_FAILED", msg)),
            }
        }
        _ => rpc_error(
            id,
            INVALID_PARAMS,
            "unknown tool",
            Some(json!({ "name": name })),
        ),
    }
}

/// Answers one JSON-RPC 2.0 frame; notifications (messages without `id`) return `None`.
pub async fn handle(
    config: &MemoryMcpConfig,
    frame: Result<Value, FrameError>,
) -> Option<Value> {
    let message = match frame {
        Ok(message) => message,
        Err(error) => {
            let code = match error {
                FrameError::Malformed(_) => PARSE_ERROR,
                FrameError::TooLarge { .. } => INVALID_REQUEST,
            };
            let msg = match error {
                FrameError::Malformed(_) => "Parse error",
                FrameError::TooLarge { .. } => "Invalid Request: message too large",
            };
            return Some(rpc_error(
                Value::Null,
                code,
                msg,
                Some(json!({ "code": error.code() })),
            ));
        }
    };
    let Value::Object(message) = message else {
        return Some(rpc_error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request",
            None,
        ));
    };
    let id = message.get("id").cloned();
    let method = message.get("method").and_then(Value::as_str);
    let (Some(method), true) = (
        method,
        message.get("jsonrpc").and_then(Value::as_str) == Some("2.0"),
    ) else {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "Invalid Request",
            None,
        ));
    };
    let id = id?;
    let params = message.get("params");
    Some(match method {
        "initialize" => result(id, initialize(params)),
        "ping" => result(id, json!({})),
        "tools/list" => result(id, list_tools()),
        "tools/call" => call_tool(config, id, params).await,
        _ => rpc_error(id, METHOD_NOT_FOUND, "Method not found", None),
    })
}

/// Serves JSON-RPC 2.0 messages over any reader/writer pair until EOF.
pub async fn run<R, W>(
    config: &MemoryMcpConfig,
    reader: R,
    writer: W,
    max: usize,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    pipe::serve(reader, writer, max, |frame| handle(config, frame)).await
}

/// Entry point for `ferryx-cli browser mcp --memory`.
pub async fn run_stdio() -> Result<(), String> {
    run_stdio_with_config(MemoryMcpConfig::from_env()).await
}

/// Serves stdin/stdout with an explicit [`MemoryMcpConfig`].
pub async fn run_stdio_with_config(config: MemoryMcpConfig) -> Result<(), String> {
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    run(&config, stdin, tokio::io::stdout(), MAX_FRAME_BYTES)
        .await
        .map_err(|error| format!("memory MCP server I/O failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_browser::browser::library::context_awareness::{
        ContextAwarenessSettings, ContextAwarenessStore, ContextCaptureInput,
    };
    use ferryx_browser::browser::library::history::HistoryStore;

    fn test_config(root: &std::path::Path) -> MemoryMcpConfig {
        let mem_dir = root.join("memory");
        std::fs::create_dir_all(mem_dir.join("notes")).unwrap();
        std::fs::write(
            mem_dir.join("notes/architecture.md"),
            "# Ferryx Architecture\n\n## Daemon\nThe headless daemon speaks UDS v6.\n",
        )
        .unwrap();
        std::fs::write(
            mem_dir.join("preferences.md"),
            "# Preferences\n\nAlways prefer Rust over ad-hoc scripts.\n",
        )
        .unwrap();

        let data_dir = root.join("data");
        let settings = ContextAwarenessSettings {
            enabled: true,
            excluded_domains: Vec::new(),
            excluded_apps: Vec::new(),
            retention_days: 30,
        };
        let mut ctx =
            ContextAwarenessStore::open(&ContextAwarenessStore::default_path(&data_dir)).unwrap();
        ctx.record_capture(
            &settings,
            ContextCaptureInput {
                source: CaptureSource::Browser,
                url: Some("https://docs.example.com/mcp".into()),
                app_name: None,
                title: "MCP Protocol Spec".into(),
                summary: "JSON-RPC stdio tool servers".into(),
                content_text: "Model Context Protocol defines tools/list and tools/call.".into(),
                captured_at_ms: 50_000,
                profile_id: "default".into(),
            },
        )
        .unwrap();
        let mut hist = HistoryStore::open(&HistoryStore::default_path(&data_dir)).unwrap();
        hist.record_visit(
            "https://rust-lang.org/",
            Some("Rust Programming Language"),
            60_000,
            false,
        )
        .unwrap();

        MemoryMcpConfig {
            memory_roots: vec![mem_dir],
            data_dir: Some(data_dir),
        }
    }

    #[tokio::test]
    async fn initialize_and_tools_list_expose_exactly_four_readonly_tools() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path());

        let init = handle(
            &cfg,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" }
            })),
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "ferryx-memory");

        // Notifications produce no response.
        assert!(handle(
            &cfg,
            Ok(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        )
        .await
        .is_none());

        let listed = handle(
            &cfg,
            Ok(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })),
        )
        .await
        .unwrap();
        let tools = listed["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["memory_search", "memory_read", "history_search", "history_read"]
        );
        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["annotations"]["destructiveHint"], false);
        }
    }

    #[tokio::test]
    async fn refuses_browser_mutation_tools_and_path_traversal_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path());

        // Browser mutation tools must NEVER be callable on --memory server.
        for forbidden in [
            "browser_act",
            "browser_navigate",
            "browser_eval",
            "browser_cookies_write",
            "browser_open",
        ] {
            let resp = handle(
                &cfg,
                Ok(json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "tools/call",
                    "params": { "name": forbidden, "arguments": {} }
                })),
            )
            .await
            .unwrap();
            assert_eq!(resp["error"]["code"], INVALID_PARAMS, "{forbidden}");
        }

        // Path traversal & absolute path attempts must be rejected.
        for bad_path in [
            "../secret.md",
            "notes/../../secret.md",
            "/etc/passwd",
            "notes/not-markdown.txt",
        ] {
            let resp = handle(
                &cfg,
                Ok(json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "tools/call",
                    "params": { "name": "memory_read", "arguments": { "path": bad_path } }
                })),
            )
            .await
            .unwrap();
            assert_eq!(resp["result"]["isError"], true, "{bad_path}");
        }

        // Symlink escape must be refused on Unix.
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.md");
            std::fs::write(&outside, "# Secret\nTop secret").unwrap();
            let link = cfg.memory_roots[0].join("escape.md");
            std::os::unix::fs::symlink(&outside, &link).unwrap();

            let resp = handle(
                &cfg,
                Ok(json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "tools/call",
                    "params": { "name": "memory_read", "arguments": { "path": "escape.md" } }
                })),
            )
            .await
            .unwrap();
            assert_eq!(resp["result"]["isError"], true);
            assert!(resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("symlink"));
        }
    }

    #[tokio::test]
    async fn tools_call_executes_memory_and_history_reads_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path());

        let search_resp = handle(
            &cfg,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": { "name": "memory_search", "arguments": { "query": "daemon UDS", "limit": 5 } }
            })),
        )
        .await
        .unwrap();
        assert_eq!(search_resp["result"]["isError"], false);
        assert_eq!(
            search_resp["result"]["structuredContent"]["hits"][0]["path"],
            "notes/architecture.md"
        );

        let read_resp = handle(
            &cfg,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": { "name": "memory_read", "arguments": { "path": "notes/architecture.md" } }
            })),
        )
        .await
        .unwrap();
        assert_eq!(read_resp["result"]["isError"], false);
        assert!(read_resp["result"]["structuredContent"]["content"]
            .as_str()
            .unwrap()
            .contains("UDS v6"));

        let hist_search = handle(
            &cfg,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "tools/call",
                "params": { "name": "history_search", "arguments": { "query": "MCP", "limit": 5 } }
            })),
        )
        .await
        .unwrap();
        assert_eq!(hist_search["result"]["isError"], false);
        let cap_id = hist_search["result"]["structuredContent"]["entries"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(cap_id.starts_with("cap_"));

        let hist_read = handle(
            &cfg,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 23,
                "method": "tools/call",
                "params": { "name": "history_read", "arguments": { "ids": [cap_id] } }
            })),
        )
        .await
        .unwrap();
        assert_eq!(hist_read["result"]["isError"], false);
        assert!(hist_read["result"]["structuredContent"]["entries"][0]["contentText"]
            .as_str()
            .unwrap()
            .contains("tools/list"));
    }

    #[tokio::test]
    async fn stdio_framing_serves_multiple_messages_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path());
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
        );
        let mut out = Vec::new();
        run(&cfg, input.as_bytes(), &mut out, MAX_FRAME_BYTES)
            .await
            .unwrap();
        let lines: Vec<&str> = std::str::from_utf8(&out).unwrap().lines().collect();
        assert_eq!(lines.len(), 2);
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        let second: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(first["id"], 1);
        assert_eq!(second["id"], 2);
        assert_eq!(second["result"]["tools"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn memory_fs_rejects_oversized_files_and_symlinks_with_bounded_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("mem");
        std::fs::create_dir_all(&root).unwrap();

        let big = root.join("huge.md");
        std::fs::write(&big, vec![b'a'; (memory_fs::MAX_MEMORY_FILE_BYTES as usize) + 16])
            .unwrap();
        let err = memory_fs::read_memory_file(&[root.clone()], "huge.md")
            .expect_err("oversized memory file must be refused");
        assert!(err.contains("exceeds maximum readable size"), "{err}");

        // list_memory_files still skips reading body of oversized files without crashing.
        let listed = memory_fs::list_memory_files(&[root.clone()]).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "huge.md");
        assert_eq!(listed[0].title, "huge");
    }

    #[test]
    fn list_memory_files_reads_only_title_prefix_and_search_enforces_cumulative_byte_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("mem");
        std::fs::create_dir_all(&root).unwrap();

        // A file with a heading near the start and > 4096 bytes of body extracts the title
        // cleanly and reports its true file length.
        let mut long_body = String::from("# Long Document Title\n\n");
        long_body.push_str(&"padding ".repeat(1_000)); // > 8 KiB
        std::fs::write(root.join("a-long.md"), &long_body).unwrap();

        // A file whose only heading sits past the 4096-byte title prefix falls back to its stem,
        // proving list_memory_files does not read past MAX_MEMORY_TITLE_READ_BYTES.
        let mut late_heading = "x".repeat((memory_fs::MAX_MEMORY_TITLE_READ_BYTES as usize) + 64);
        late_heading.push_str("\n# Late Heading Beyond Prefix\n");
        std::fs::write(root.join("b-late.md"), &late_heading).unwrap();

        let listed = memory_fs::list_memory_files(&[root.clone()]).unwrap();
        let a = listed.iter().find(|e| e.path == "a-long.md").unwrap();
        assert_eq!(a.title, "Long Document Title");
        assert_eq!(a.bytes, long_body.len() as u64);
        let b = listed.iter().find(|e| e.path == "b-late.md").unwrap();
        assert_eq!(b.title, "b-late");
        assert_eq!(b.bytes, late_heading.len() as u64);

        // Cumulative byte budget stops scanning once the budget is reached.
        let budget_root = dir.path().join("budget");
        std::fs::create_dir_all(&budget_root).unwrap();
        let chunk_a = format!("# Doc A\nneedle {}\n", "a".repeat(600));
        let chunk_b = format!("# Doc B\nneedle {}\n", "b".repeat(600));
        std::fs::write(budget_root.join("01-first.md"), &chunk_a).unwrap();
        std::fs::write(budget_root.join("02-second.md"), &chunk_b).unwrap();

        let limited = memory_fs::search_memory_files_with_budget(
            &[budget_root.clone()],
            "needle",
            10,
            (chunk_a.len() as u64) + 10,
        )
        .unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].path, "01-first.md");

        let full = memory_fs::search_memory_files_with_budget(
            &[budget_root],
            "needle",
            10,
            memory_fs::MAX_MEMORY_SEARCH_TOTAL_BYTES,
        )
        .unwrap();
        assert_eq!(full.len(), 2);
    }

    #[tokio::test]
    async fn history_read_rejects_ids_exceeding_max_cap_with_invalid_params() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path());
        let too_many: Vec<String> = (0..=MAX_HISTORY_READ_IDS)
            .map(|i| format!("cap_{i}"))
            .collect();

        let resp = handle(
            &cfg,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": {
                    "name": "history_read",
                    "arguments": { "ids": too_many }
                }
            })),
        )
        .await
        .unwrap();
        assert_eq!(resp["error"]["code"], INVALID_PARAMS);
        assert_eq!(resp["error"]["data"]["maxIds"], MAX_HISTORY_READ_IDS);
        assert_eq!(resp["error"]["data"]["received"], MAX_HISTORY_READ_IDS + 1);
    }
}
