pub use ferryx_daemon_client::agent_transcript::is_valid_session_id;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMessage {
    pub ordinal: usize,
    pub role: String,
    pub text: String,
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Reasoning text from `thinking` parts of an assistant record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Tool calls made by an assistant record, in order. Kept out of `text` so a client can
    /// render them as tool blocks and pair each one with its result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallSummary>,
    /// On a `toolResult` record: the id of the call it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// On a `toolResult` record: the tool that produced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// On a `toolResult` record: whether the tool reported an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    /// The call's own one-line description (`summary` / `description` argument), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The main argument to show: code for `eval`, the command for `bash`, else the path/query or
    /// the compact JSON of all arguments. Bounded by [`TOOL_INPUT_LIMIT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

/// Characters of a tool call's input sent to the client. The client polls every few seconds, so a
/// multi-kilobyte prompt or file body must not ride along in full on every call.
const TOOL_INPUT_LIMIT: usize = 4000;
const TOOL_SUMMARY_LIMIT: usize = 200;

fn truncate_chars(value: &str, limit: usize) -> String {
    match value.char_indices().nth(limit) {
        Some((cut, _)) => format!("{}\n…", &value[..cut]),
        None => value.to_string(),
    }
}

fn tool_call_summary(arguments: &serde_json::Value) -> Option<String> {
    ["summary", "description"]
        .iter()
        .find_map(|key| arguments.get(*key).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, TOOL_SUMMARY_LIMIT))
}

fn tool_call_input(arguments: &serde_json::Value) -> Option<String> {
    let direct = [
        "code",
        "command",
        "cmd",
        "pattern",
        "query",
        "url",
        "path",
        "file_path",
        "prompt",
    ]
    .iter()
    .find_map(|key| arguments.get(*key).and_then(|v| v.as_str()))
    .map(str::to_string);
    let raw = match direct {
        Some(value) => value,
        None => {
            if arguments.as_object().is_none_or(|object| object.is_empty()) {
                return None;
            }
            serde_json::to_string(arguments).ok()?
        }
    };
    if raw.trim().is_empty() {
        return None;
    }
    Some(truncate_chars(&raw, TOOL_INPUT_LIMIT))
}

const TRANSCRIPT_PATH_INDEX_CAPACITY: usize = 2048;
const TRANSCRIPT_PATH_NEGATIVE_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
enum CachedTranscriptPath {
    Found(PathBuf),
    Missing {
        cached_at: Instant,
        root_mtime: Option<SystemTime>,
        cwd_dir_mtime: Option<Option<SystemTime>>,
    },
}

struct TranscriptPathIndexEntry {
    value: CachedTranscriptPath,
    last_used: u64,
}

#[derive(Default)]
struct TranscriptPathIndexInner {
    entries: HashMap<(PathBuf, String), TranscriptPathIndexEntry>,
    clock: u64,
}

#[derive(Default)]
struct TranscriptPathIndex {
    inner: Mutex<TranscriptPathIndexInner>,
}

static TRANSCRIPT_PATH_INDEX: OnceLock<TranscriptPathIndex> = OnceLock::new();

fn global_transcript_path_index() -> &'static TranscriptPathIndex {
    TRANSCRIPT_PATH_INDEX.get_or_init(TranscriptPathIndex::default)
}

fn dir_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn find_transcript_in_dir(dir: &Path, exact: &str, suffix1: &str) -> Option<PathBuf> {
    let sub_entries = std::fs::read_dir(dir).ok()?;
    for sub in sub_entries.flatten() {
        let file_name = sub.file_name();
        if let Some(name) = file_name.to_str() {
            if name == exact || name.ends_with(suffix1) {
                return Some(sub.path());
            }
        }
    }
    None
}

fn scan_transcript_path_in(
    sessions_root: &Path,
    session_id: &str,
    preferred_cwd_dir: Option<&Path>,
) -> Option<PathBuf> {
    let suffix1 = format!("_{session_id}.jsonl");
    let exact = format!("{session_id}.jsonl");

    if let Some(cwd_dir) = preferred_cwd_dir {
        if let Some(found) = find_transcript_in_dir(cwd_dir, &exact, &suffix1) {
            return Some(found);
        }
    }

    let entries = std::fs::read_dir(sessions_root).ok()?;
    for entry in entries.flatten() {
        let is_dir = match entry.file_type() {
            Ok(ft) if ft.is_dir() => true,
            Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
            Ok(_) => false,
            Err(_) => entry.path().is_dir(),
        };
        if !is_dir {
            continue;
        }
        let path = entry.path();
        if preferred_cwd_dir.is_some_and(|cwd_dir| cwd_dir == path.as_path()) {
            continue;
        }
        if let Some(found) = find_transcript_in_dir(&path, &exact, &suffix1) {
            return Some(found);
        }
    }
    None
}

impl TranscriptPathIndex {
    fn lookup_at(
        &self,
        sessions_root: &Path,
        session_id: &str,
        cwd: Option<&str>,
        now: Instant,
    ) -> Option<PathBuf> {
        if !is_valid_session_id(session_id) {
            return None;
        }
        let cwd_dir = cwd
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| sessions_root.join(slug_for_cwd(c)));
        let key = (sessions_root.to_path_buf(), session_id.to_owned());

        let cached = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.clock = inner.clock.wrapping_add(1);
            let tick = inner.clock;
            inner.entries.get_mut(&key).map(|entry| {
                entry.last_used = tick;
                entry.value.clone()
            })
        };

        if let Some(entry) = cached {
            match entry {
                CachedTranscriptPath::Found(path) => {
                    if path.is_file() {
                        return Some(path);
                    }
                    let mut inner = self
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    inner.entries.remove(&key);
                }
                CachedTranscriptPath::Missing {
                    cached_at,
                    root_mtime,
                    cwd_dir_mtime,
                } => {
                    if now.saturating_duration_since(cached_at) < TRANSCRIPT_PATH_NEGATIVE_TTL
                        && dir_mtime(sessions_root) == root_mtime
                        && cwd_dir.as_deref().map(dir_mtime) == cwd_dir_mtime
                    {
                        return None;
                    }
                }
            }
        }

        let root_mtime = dir_mtime(sessions_root);
        let cwd_dir_mtime = cwd_dir.as_deref().map(dir_mtime);

        let found = scan_transcript_path_in(sessions_root, session_id, cwd_dir.as_deref());
        let entry_value = match &found {
            Some(path) => CachedTranscriptPath::Found(path.clone()),
            None => CachedTranscriptPath::Missing {
                cached_at: now,
                root_mtime,
                cwd_dir_mtime,
            },
        };
        self.insert(key, entry_value);
        found
    }

    fn insert(&self, key: (PathBuf, String), value: CachedTranscriptPath) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.clock = inner.clock.wrapping_add(1);
        let tick = inner.clock;
        if !inner.entries.contains_key(&key)
            && inner.entries.len() >= TRANSCRIPT_PATH_INDEX_CAPACITY
        {
            if let Some(lru_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            {
                inner.entries.remove(&lru_key);
            }
        }
        inner.entries.insert(
            key,
            TranscriptPathIndexEntry {
                value,
                last_used: tick,
            },
        );
    }
}

pub fn transcript_path_for_session(home: &Path, session_id: &str) -> Option<PathBuf> {
    transcript_path_for_session_with_cwd(home, session_id, None)
}

/// [`transcript_path_for_session`] with an optional pane `cwd` hint so the matching slug
/// directory is probed first before walking sibling workspace folders.
pub fn transcript_path_for_session_with_cwd(
    home: &Path,
    session_id: &str,
    cwd: Option<&str>,
) -> Option<PathBuf> {
    transcript_path_in_with_cwd(
        &home.join(".omo").join("agent").join("sessions"),
        session_id,
        cwd,
    )
}

/// The `<ts>_<id>.jsonl` file one session store root holds for `session_id`, if any.
///
/// Split out from `transcript_path_for_session` so a caller that must search more than omo's own
/// root (a `maho` pane launched from `mhc`, which may write to either root) can name the roots
/// itself instead of re-deriving the layout.
pub fn transcript_path_in(sessions_root: &Path, session_id: &str) -> Option<PathBuf> {
    transcript_path_in_with_cwd(sessions_root, session_id, None)
}

/// [`transcript_path_in`] with an optional `cwd` hint that probes `slug_for_cwd(cwd)` first.
pub fn transcript_path_in_with_cwd(
    sessions_root: &Path,
    session_id: &str,
    cwd: Option<&str>,
) -> Option<PathBuf> {
    global_transcript_path_index().lookup_at(sessions_root, session_id, cwd, Instant::now())
}

pub fn slug_for_cwd(cwd: &str) -> String {
    let mut slug = String::new();
    slug.push_str("--");
    let mut first = true;
    for part in cwd.split('/') {
        if part.is_empty() {
            continue;
        }
        if !first {
            slug.push('-');
        }
        first = false;
        slug.push_str(part);
    }
    slug.push_str("--");
    slug
}

pub fn latest_transcript_for_cwd(
    home: &Path,
    cwd: &str,
    session_id_hint: Option<&str>,
) -> Option<PathBuf> {
    let candidate_dir = home
        .join(".omo")
        .join("agent")
        .join("sessions")
        .join(slug_for_cwd(cwd));
    let Ok(entries) = std::fs::read_dir(&candidate_dir) else {
        return None;
    };
    let mut newest_modified: Option<std::time::SystemTime> = None;
    let mut newest_path: Option<PathBuf> = None;
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if let Some(hint) = session_id_hint {
            if file_name.contains(hint) {
                return Some(path);
            }
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        let is_newer = match newest_modified {
            None => true,
            Some(previous) => modified > previous,
        };
        if is_newer {
            newest_modified = Some(modified);
            newest_path = Some(path);
        }
    }
    newest_path
}

#[derive(Deserialize)]
struct RecordEnvelope {
    #[serde(rename = "type")]
    record_type: Option<String>,
    id: Option<String>,
    display: Option<bool>,
    message: Option<MessageBody>,
    #[serde(default)]
    timestamp: Option<String>,
}

#[derive(Deserialize)]
struct MessageBody {
    role: Option<String>,
    content: Option<serde_json::Value>,
    #[serde(rename = "toolName")]
    tool_name: Option<String>,
    #[serde(rename = "toolCallId")]
    tool_call_id: Option<String>,
    #[serde(rename = "isError")]
    is_error: Option<bool>,
}

#[derive(Deserialize)]
struct ContentPart {
    #[serde(rename = "type")]
    part_type: Option<String>,
    text: Option<String>,
    thinking: Option<String>,
    id: Option<String>,
    name: Option<String>,
    arguments: Option<serde_json::Value>,
}

pub fn read_conversation(
    path: &Path,
    limit: usize,
    before: Option<usize>,
) -> Result<(Vec<ConversationMessage>, usize), String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    Ok(parse_conversation(BufReader::new(file), limit, before))
}

/// Same filtering and windowing as [`read_conversation`], over bytes already in memory.
/// A remote transcript arrives as command output rather than a local file, so the reader
/// path and the parser are separate.
pub fn read_conversation_from_bytes(
    bytes: &[u8],
    limit: usize,
    before: Option<usize>,
) -> (Vec<ConversationMessage>, usize) {
    parse_conversation(std::io::Cursor::new(bytes), limit, before)
}

fn parse_conversation<R: BufRead>(
    mut reader: R,
    limit: usize,
    before: Option<usize>,
) -> (Vec<ConversationMessage>, usize) {
    let mut window: VecDeque<ConversationMessage> = VecDeque::with_capacity(limit.min(1024));
    let mut malformed_lines = 0;
    let mut current_ordinal = 0;
    let mut line = String::new();

    loop {
        if before.is_some_and(|cursor| current_ordinal >= cursor) {
            break;
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => {
                malformed_lines += 1;
                break;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let record: RecordEnvelope = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(_) => {
                malformed_lines += 1;
                continue;
            }
        };

        if record.display == Some(false) {
            continue;
        }

        if record.record_type.as_deref() != Some("message") {
            continue;
        }

        let Some(body) = record.message else {
            continue;
        };

        let ordinal = current_ordinal;
        current_ordinal += 1;

        if limit == 0 {
            continue;
        }

        let role = body.role.unwrap_or_else(|| "user".to_string());
        let mut text = String::new();
        let mut thinking = String::new();
        let mut tool_calls: Vec<ToolCallSummary> = Vec::new();

        if let Some(content) = body.content {
            match content {
                serde_json::Value::String(s) => text.push_str(&s),
                serde_json::Value::Array(arr) => {
                    for item in arr {
                        if let Ok(part) = serde_json::from_value::<ContentPart>(item) {
                            match part.part_type.as_deref() {
                                Some("text") => {
                                    if let Some(t) = part.text {
                                        text.push_str(&t);
                                    }
                                }
                                Some("thinking") => {
                                    if let Some(t) = part.thinking.or(part.text) {
                                        if !t.trim().is_empty() {
                                            if !thinking.is_empty() {
                                                thinking.push_str("\n\n");
                                            }
                                            thinking.push_str(&t);
                                        }
                                    }
                                }
                                Some("toolCall") => {
                                    let arguments =
                                        part.arguments.unwrap_or(serde_json::Value::Null);
                                    tool_calls.push(ToolCallSummary {
                                        id: part.id,
                                        name: part.name.unwrap_or_else(|| "tool".to_string()),
                                        summary: tool_call_summary(&arguments),
                                        input: tool_call_input(&arguments),
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let is_tool_result = role == "toolResult";
        if is_tool_result && text.is_empty() {
            let tool = body.tool_name.as_deref().unwrap_or("tool");
            text = format!("← {tool} result");
        }
        let tool_name = if is_tool_result { body.tool_name } else { None };

        if window.len() == limit {
            window.pop_front();
        }
        window.push_back(ConversationMessage {
            ordinal,
            role,
            text,
            id: record.id,
            timestamp: record.timestamp,
            thinking: (!thinking.is_empty()).then_some(thinking),
            tool_calls,
            tool_call_id: if is_tool_result {
                body.tool_call_id
            } else {
                None
            },
            tool_name,
            is_error: if is_tool_result { body.is_error } else { None },
        });
    }

    (Vec::from(window), malformed_lines)
}

/// Where a paired host keeps a session's transcript, resolved from the daemon's durable store.
pub struct RemoteTranscriptTarget {
    /// The stored `config.host`, left as JSON so this module stays independent of the SSH types.
    pub host: serde_json::Value,
    pub dir: String,
}

/// Whether the paired-host store holds a session with this id at all.
///
/// This is the "does the session run on another host" question, and it must not depend on whether
/// a transcript location can be derived from the record: a record whose project path is not a
/// POSIX path (a Windows host) still names a session on another machine.
pub fn store_holds_remote_session(store_json: &str, session_id: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(store_json)
        .ok()
        .and_then(|parsed| {
            parsed.get("remoteSessions")?.as_array().map(|rows| {
                rows.iter().any(|row| {
                    row.pointer("/descriptor/backendSessionId")
                        .and_then(|v| v.as_str())
                        == Some(session_id)
                })
            })
        })
        .unwrap_or(false)
}

/// Finds the stored descriptor for `session_id` and derives the remote transcript directory.
///
/// The store is keyed by `descriptor.backendSessionId`, which is the id the session service and the
/// gateway both route by. Every value used here comes from that record and never from the caller, so
/// no client-supplied string can reach a remote command. A record missing any required field yields
/// `None` rather than a command built from empty parts.
pub fn remote_target_from_store(
    store_json: &str,
    session_id: &str,
) -> Option<RemoteTranscriptTarget> {
    let parsed: serde_json::Value = serde_json::from_str(store_json).ok()?;
    let descriptor = parsed
        .get("remoteSessions")?
        .as_array()?
        .iter()
        .find(|row| {
            row.pointer("/descriptor/backendSessionId")
                .and_then(|v| v.as_str())
                == Some(session_id)
        })?
        .get("descriptor")?
        .clone();
    let host = descriptor.pointer("/config/host")?.clone();
    let home = descriptor.pointer("/config/environment/home")?.as_str()?;
    let project_path = descriptor.pointer("/config/projectPath")?.as_str()?;
    Some(RemoteTranscriptTarget {
        host,
        dir: remote_transcript_dir(home, project_path)?,
    })
}

/// Splits the remote read's leading size line from its body.
///
/// The remote script prints the transcript's true byte size on the first line so the route can tell
/// whether the host sent the whole file or only a bounded tail. Returns `None` when the payload does
/// not carry a parseable size line, which callers treat as "no transcript" - failing closed rather
/// than guessing a size from a partial or garbled response.
pub fn split_remote_size_line(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let idx = bytes.iter().position(|b| *b == b'\n')?;
    let size = std::str::from_utf8(&bytes[..idx])
        .ok()?
        .trim()
        .parse::<usize>()
        .ok()?;
    Some((size, &bytes[idx + 1..]))
}

/// Directory a paired POSIX host keeps this project's omo transcripts in.
///
/// The slug comes from the same [`slug_for_cwd`] the local path uses, which is correct because the
/// remote directory name was observed to match it exactly (`--home-indo-piratetalk--` for
/// `/home/indo/piratetalk`). Windows hosts return `None`: the slug separator there is unverified,
/// and guessing it would silently resolve the wrong directory.
pub fn remote_transcript_dir(home: &str, project_path: &str) -> Option<String> {
    if project_path.contains('\\') || project_path.contains(':') {
        return None;
    }
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return None;
    }
    Some(format!(
        "{home}/.omo/agent/sessions/{}",
        slug_for_cwd(project_path)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;

    #[test]
    fn test_valid_session_id_security() {
        assert!(is_valid_session_id("01a0d650-db7a-7817-a21b-7be552a81e89"));
        assert!(is_valid_session_id("sess_1234"));
        assert!(!is_valid_session_id("../etc/passwd"));
        assert!(!is_valid_session_id("foo/bar"));
        assert!(!is_valid_session_id("foo\\bar"));
        assert!(!is_valid_session_id(""));
    }

    #[test]
    fn test_synthetic_transcript_and_filtering() {
        let temp_dir =
            std::env::temp_dir().join(format!("test_omo_session_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("2026-09-25_test-session.jsonl");

        let content = r#"{"type":"session","id":"test-session","cwd":"/path","timestamp":"2026-09-25T00:00:00Z"}
{"type":"message","id":"msg-1","timestamp":"2026-09-25T00:00:01Z","message":{"role":"user","content":[{"type":"text","text":"hello "},{"type":"text","text":"world"}]}}
{"type":"custom_message","customType":"info","content":"skip me","display":false}
{"type":"custom_message","customType":"visible_custom","content":"skip me too"}
{MALFORMED JSON LINE
{"type":"message","id":"msg-2","timestamp":"2026-09-25T00:00:02Z","display":false,"message":{"role":"assistant","content":[{"type":"text","text":"hidden"}]}}
{"type":"message","id":"msg-3","timestamp":"2026-09-25T00:00:03Z","message":{"role":"assistant","content":[{"type":"thinking","text":"think"},{"type":"text","text":"response"}]}}
"#;

        {
            let mut f = File::create(&file_path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        let (messages, malformed) = read_conversation(&file_path, 100, None).unwrap();
        assert_eq!(malformed, 1);
        assert_eq!(messages.len(), 2);

        assert_eq!(messages[0].ordinal, 0);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text, "hello world");
        assert_eq!(messages[0].id.as_deref(), Some("msg-1"));

        assert_eq!(messages[1].ordinal, 1);
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].text, "response");
        assert_eq!(messages[1].id.as_deref(), Some("msg-3"));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_display_false_excluded() {
        let temp_dir =
            std::env::temp_dir().join(format!("test_omo_display_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("transcript.jsonl");

        let content = r#"{"type":"message","id":"1","display":false,"message":{"role":"user","content":[{"type":"text","text":"secret"}]}}
{"type":"message","id":"2","message":{"role":"user","content":[{"type":"text","text":"visible"}]}}
"#;
        {
            let mut f = File::create(&file_path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        let (messages, malformed) = read_conversation(&file_path, 10, None).unwrap();
        assert_eq!(malformed, 0);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "visible");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_path_traversal_rejection() {
        let temp_dir = std::env::temp_dir().join(format!("test_omo_trav_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();

        assert_eq!(transcript_path_for_session(&temp_dir, "../foo"), None);
        assert_eq!(transcript_path_for_session(&temp_dir, "/etc/passwd"), None);
        assert_eq!(transcript_path_for_session(&temp_dir, "foo/bar"), None);
        assert_eq!(transcript_path_for_session(&temp_dir, "foo\\bar"), None);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_limit_tail_and_paging() {
        let temp_dir =
            std::env::temp_dir().join(format!("test_omo_paging_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("transcript.jsonl");

        let mut lines = Vec::new();
        for i in 0..10 {
            lines.push(format!(
                r#"{{"type":"message","id":"msg-{}","message":{{"role":"user","content":[{{"type":"text","text":"item-{}"}}]}}}}"#,
                i, i
            ));
        }
        {
            let mut f = File::create(&file_path).unwrap();
            f.write_all(lines.join("\n").as_bytes()).unwrap();
        }

        let (tail, malformed) = read_conversation(&file_path, 3, None).unwrap();
        assert_eq!(malformed, 0);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[0].ordinal, 7);
        assert_eq!(tail[1].ordinal, 8);
        assert_eq!(tail[2].ordinal, 9);

        let (prev_page, _) = read_conversation(&file_path, 3, Some(7)).unwrap();
        assert_eq!(prev_page.len(), 3);
        assert_eq!(prev_page[0].ordinal, 4);
        assert_eq!(prev_page[1].ordinal, 5);
        assert_eq!(prev_page[2].ordinal, 6);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_multi_part_content_concatenation() {
        let temp_dir =
            std::env::temp_dir().join(format!("test_omo_multipart_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("transcript.jsonl");

        let content = r#"{"type":"message","id":"1","message":{"role":"assistant","content":[{"type":"text","text":"part1 "},{"type":"tool_call","data":"foo"},{"type":"text","text":"part2"}]}}
"#;
        {
            let mut f = File::create(&file_path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        let (messages, _) = read_conversation(&file_path, 10, None).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "part1 part2");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_transcript_path_discovery() {
        let temp_dir = std::env::temp_dir().join(format!("test_omo_disc_{}", uuid::Uuid::new_v4()));
        let session_dir = temp_dir
            .join(".omo")
            .join("agent")
            .join("sessions")
            .join("--some-project--");
        fs::create_dir_all(&session_dir).unwrap();

        let session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
        let target_file = session_dir.join(format!("2026-09-25T02-06-58-426Z_{session_id}.jsonl"));
        File::create(&target_file).unwrap();

        let found = transcript_path_for_session(&temp_dir, session_id);
        assert_eq!(found, Some(target_file));

        let not_found = transcript_path_for_session(&temp_dir, "non-existent-id");
        assert_eq!(not_found, None);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_slug_for_cwd() {
        assert_eq!(
            slug_for_cwd("/Volumes/T9-Mac/project/ferryx"),
            "--Volumes-T9-Mac-project-ferryx--"
        );
        assert_eq!(slug_for_cwd("/private/tmp"), "--private-tmp--");
        assert_eq!(
            slug_for_cwd("/private/tmp/cmuxhooktest"),
            "--private-tmp-cmuxhooktest--"
        );
    }

    #[test]
    fn test_latest_transcript_for_cwd() {
        let temp_home =
            std::env::temp_dir().join(format!("test_omo_home_{}", uuid::Uuid::new_v4()));
        let session_dir = temp_home
            .join(".omo")
            .join("agent")
            .join("sessions")
            .join("--private-tmp--");
        fs::create_dir_all(&session_dir).unwrap();

        let missing = latest_transcript_for_cwd(&temp_home, "/no/such/path", None);
        assert_eq!(missing, None);

        let older_file = session_dir.join("2026-09-25T00-00-00-000Z_agent-old.jsonl");
        let newer_file = session_dir.join("2026-09-25T00-00-00-001Z_agent-new.jsonl");
        File::create(&older_file).unwrap();
        File::create(&newer_file).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&older_file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();

        let newest = latest_transcript_for_cwd(&temp_home, "/private/tmp", None);
        assert_eq!(newest, Some(newer_file));

        let hint = "08c4edec-26e9-4f0a-8365-47bb6f23166c".to_string();
        let hinted_file = session_dir.join(format!("2026-09-25T00-00-00-000Z_agent-{hint}.jsonl"));
        File::create(&hinted_file).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&hinted_file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();

        let hinted = latest_transcript_for_cwd(&temp_home, "/private/tmp", Some(&hint));
        assert_eq!(hinted, Some(hinted_file));

        let _ = fs::remove_dir_all(&temp_home);
    }

    #[test]
    fn test_remote_transcript_dir_matches_the_paired_host_layout() {
        let dir = remote_transcript_dir("/home/indo", "/home/indo/piratetalk");
        assert_eq!(
            dir.as_deref(),
            Some("/home/indo/.omo/agent/sessions/--home-indo-piratetalk--")
        );

        let trailing = remote_transcript_dir("/home/indo/", "/home/indo/piratetalk");
        assert_eq!(trailing, dir);
    }

    #[test]
    fn test_remote_transcript_dir_refuses_hosts_whose_layout_is_unverified() {
        assert_eq!(
            remote_transcript_dir("C:\\Users\\sook", "C:\\Users\\sook\\work\\x"),
            None
        );
        assert_eq!(remote_transcript_dir("", "/home/indo/x"), None);
    }

    #[test]
    fn test_remote_target_resolves_from_a_real_store_record() {
        let store = r#"{
          "version": 3,
          "remoteSessions": [
            {
              "descriptor": {
                "backendSessionId": "08c4edec-26e9-4f0a-8365-47bb6f23166c",
                "clientRequestId": "14ea46ba-b849-4d24-86df-72628f96dd91",
                "cols": 59,
                "rows": 67,
                "config": {
                  "host": {
                    "authMethod": "agent",
                    "hostname": "100.91.254.71",
                    "id": "ssh-omarchy",
                    "label": "omarchy",
                    "source": "config",
                    "username": "indo"
                  },
                  "environment": { "home": "/home/indo", "platform": "posix" },
                  "projectPath": "/home/indo/piratetalk"
                }
              },
              "metadata": { "cwd": "/home/indo/piratetalk" }
            }
          ]
        }"#;

        let target = remote_target_from_store(store, "08c4edec-26e9-4f0a-8365-47bb6f23166c")
            .expect("the stored session resolves");
        assert_eq!(
            target.dir,
            "/home/indo/.omo/agent/sessions/--home-indo-piratetalk--"
        );
        assert_eq!(
            target.host.pointer("/hostname").and_then(|v| v.as_str()),
            Some("100.91.254.71")
        );

        assert!(
            remote_target_from_store(store, "not-a-stored-session").is_none(),
            "an unknown id must not resolve to whichever session happens to be first"
        );
        assert!(remote_target_from_store("not json", "x").is_none());
        assert!(remote_target_from_store("{}", "x").is_none());
        assert!(remote_target_from_store("{\"remoteSessions\":[]}", "x").is_none());
    }

    #[test]
    fn test_remote_target_refuses_a_record_missing_its_host_or_path() {
        let no_home = r#"{"remoteSessions":[{"descriptor":{"backendSessionId":"s1",
            "config":{"host":{"hostname":"h"},"environment":{},"projectPath":"/x"}}}]}"#;
        assert!(
            remote_target_from_store(no_home, "s1").is_none(),
            "an empty home must not build a command"
        );

        let no_host = r#"{"remoteSessions":[{"descriptor":{"backendSessionId":"s2",
            "config":{"environment":{"home":"/home/x"},"projectPath":"/x"}}}]}"#;
        assert!(remote_target_from_store(no_host, "s2").is_none());

        let windows = r#"{"remoteSessions":[{"descriptor":{"backendSessionId":"s3",
            "config":{"host":{"hostname":"h"},"environment":{"home":"C:\\Users\\sook"},
            "projectPath":"C:\\Users\\sook\\w"}}}]}"#;
        assert!(
            remote_target_from_store(windows, "s3").is_none(),
            "a Windows host must not produce a guessed slug"
        );
    }

    /// Exercises the remote path through the real functions, against the real paired host.
    ///
    /// Ignored by default: it needs this machine's SSH credentials and a reachable paired host, so it
    /// cannot run in CI. Run it deliberately with
    /// `cargo test --lib -- --ignored remote_transcript_over_ssh`.
    #[tokio::test]
    #[ignore = "requires a live paired host"]
    async fn remote_transcript_over_ssh() {
        let store_path = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME"))
            .join(".ferryx")
            .join("remote")
            .join("remote_sessions.json");
        let store = std::fs::read_to_string(&store_path).expect("paired-host store readable");
        let session_id = serde_json::from_str::<serde_json::Value>(&store)
            .expect("store parses")
            .get("remoteSessions")
            .and_then(|v| v.as_array())
            .and_then(|rows| rows.first())
            .and_then(|row| row.pointer("/descriptor/backendSessionId"))
            .and_then(|v| v.as_str())
            .expect("a stored remote session")
            .to_string();

        let target = remote_target_from_store(&store, &session_id)
            .expect("the stored session resolves to a remote target");
        assert!(
            target.dir.contains("/.omo/agent/sessions/"),
            "resolved dir looks like a transcript root: {}",
            target.dir
        );

        let host: ferryx_ssh::SshHost =
            serde_json::from_value(target.host).expect("stored host deserializes");
        let budget = 200usize
            .saturating_mul(4096)
            .clamp(64 * 1024, 4 * 1024 * 1024);
        let script = format!(
            "d={dir}; f=$(ls -t \"$d\"/*.jsonl 2>/dev/null | head -n 1); \
             if [ -n \"$f\" ]; then \
               n=$(wc -c < \"$f\"); printf '%s\\n' \"$n\"; \
               if [ \"$n\" -gt {budget} ]; then tail -c {budget} \"$f\" | tail -n +2; else cat -- \"$f\"; fi; \
             fi",
            dir = ferryx_ssh::direct::quote_posix(&target.dir),
            budget = budget,
        );
        let command = format!("sh -c {}", ferryx_ssh::direct::quote_posix(&script));
        let plan = ferryx_ssh::direct::ssh_plan(&host, command, false).expect("ssh plan builds");
        let bytes = ferryx_ssh::direct::bounded_output_with_limit(
            &plan,
            std::time::Duration::from_secs(20),
            budget + 4096,
        )
        .await
        .expect("remote read succeeds");

        // The production script leads with the file's true size; the route splits that line off and
        // uses it to decide whether history was cut. This test mirrors the script exactly, so a drift
        // between the two shows up here rather than only in production.
        let split = bytes
            .iter()
            .position(|b| *b == b'\n')
            .expect("the size line is present");
        let reported_bytes: usize = std::str::from_utf8(&bytes[..split])
            .expect("size line is utf-8")
            .trim()
            .parse()
            .expect("size line is a number");
        assert!(reported_bytes > 0, "the host must report a real file size");
        let truncated = reported_bytes > budget;
        assert!(
            truncated,
            "a real transcript ({reported_bytes} bytes) must exceed the {budget}-byte budget"
        );

        let body = &bytes[split + 1..];
        assert!(
            !body.is_empty(),
            "the paired host returned an empty transcript"
        );
        let (items, malformed) = read_conversation_from_bytes(body, 200, None);
        assert!(
            items.len() > 10,
            "expected a real conversation, got {} messages",
            items.len()
        );
        assert_eq!(
            malformed, 0,
            "the remote side drops the partial first line, so nothing should be malformed"
        );
        assert!(
            items
                .iter()
                .any(|m| m.role == "user" && !m.text.trim().is_empty()),
            "a real conversation contains a non-empty user turn"
        );
    }

    #[test]
    fn test_split_remote_size_line_parses_and_fails_closed() {
        let (size, body) = split_remote_size_line(b"11125993\n{\"type\":\"message\"}\n")
            .expect("a numeric first line parses");
        assert_eq!(size, 11_125_993);
        assert_eq!(body, b"{\"type\":\"message\"}\n");

        // Trailing whitespace from the remote printf must not break the parse.
        let (padded, _) = split_remote_size_line(b"42  \nbody").expect("padding tolerated");
        assert_eq!(padded, 42);

        // Each of these means "the host did not give us a usable transcript".
        assert!(split_remote_size_line(b"").is_none(), "empty payload");
        assert!(
            split_remote_size_line(b"no newline at all").is_none(),
            "a body with no size line"
        );
        assert!(
            split_remote_size_line(b"sh: 1: ls: not found\nbody").is_none(),
            "a shell error on stdout must not be read as a size"
        );
        assert!(
            split_remote_size_line(b"-5\nbody").is_none(),
            "a negative size is not a size"
        );
        assert!(
            split_remote_size_line(b"999999999999999999999999\nbody").is_none(),
            "overflow is not a size"
        );

        // A real zero-byte transcript still parses; the caller decides it has no body.
        let (zero, empty_body) = split_remote_size_line(b"0\n").expect("zero parses");
        assert_eq!(zero, 0);
        assert!(empty_body.is_empty());
    }

    #[test]
    fn test_read_conversation_from_bytes_parses_remote_output() {
        let transcript = concat!(
            r#"{"type":"message","id":"u1","message":{"role":"user","content":[{"type":"text","text":"first prompt"}]}}"#,
            "\n",
            r#"{"type":"tool_use","id":"t1","message":{"role":"assistant"}}"#,
            "\n",
            r#"{"type":"message","id":"a1","display":false,"message":{"role":"assistant","content":[{"type":"text","text":"hidden"}]}}"#,
            "\n",
            r#"{"type":"message","id":"a2","message":{"role":"assistant","content":[{"type":"text","text":"the answer"}]}}"#,
            "\n",
            "not json at all\n",
        );

        let (items, malformed) = read_conversation_from_bytes(transcript.as_bytes(), 200, None);
        assert_eq!(items.len(), 2, "only message records with text are kept");
        assert_eq!(items[0].role, "user");
        assert_eq!(items[0].text, "first prompt");
        assert_eq!(items[1].text, "the answer");
        assert_eq!(malformed, 1, "the non-JSON line is counted, not fatal");

        let (tail, _) = read_conversation_from_bytes(transcript.as_bytes(), 1, None);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].text, "the answer");

        let (older, _) = read_conversation_from_bytes(transcript.as_bytes(), 200, Some(1));
        assert_eq!(older.len(), 1);
        assert_eq!(older[0].text, "first prompt");
    }

    #[test]
    fn test_conversation_message_timestamp_passthrough_and_tolerance() {
        let transcript = concat!(
            r#"{"type":"message","id":"msg-1","timestamp":"2026-09-25T02:06:58.426Z","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#,
            "\n",
            r#"{"type":"message","id":"msg-2","timestamp":"2026-09-25T02:07:05.100Z","message":{"role":"assistant","content":[{"type":"text","text":"world"}]}}"#,
            "\n",
            r#"{"type":"message","id":"msg-3","message":{"role":"user","content":[{"type":"text","text":"no timestamp"}]}}"#,
            "\n",
        );

        let (messages, malformed) = read_conversation_from_bytes(transcript.as_bytes(), 10, None);
        assert_eq!(malformed, 0);
        assert_eq!(messages.len(), 3);

        assert_eq!(
            messages[0].timestamp.as_deref(),
            Some("2026-09-25T02:06:58.426Z")
        );
        assert_eq!(
            messages[1].timestamp.as_deref(),
            Some("2026-09-25T02:07:05.100Z")
        );
        assert_eq!(messages[2].timestamp, None);
    }

    #[test]
    fn test_tool_call_and_tool_result_formatting() {
        let transcript = concat!(
            r#"{"type":"message","id":"msg-1","message":{"role":"assistant","content":[{"type":"text","text":"checking"},{"type":"toolCall","id":"c1","name":"bash","arguments":{}}]}}"#,
            "\n",
            r#"{"type":"message","id":"msg-2","message":{"role":"toolResult","toolName":"bash","content":[{"type":"text","text":"ok"}]}}"#,
            "\n",
            r#"{"type":"message","id":"msg-3","message":{"role":"toolResult","toolName":"bash"}}"#,
            "\n",
        );

        let (messages, malformed) = read_conversation_from_bytes(transcript.as_bytes(), 10, None);
        assert_eq!(malformed, 0);
        assert_eq!(messages.len(), 3);

        // The call is structured, not flattened into the prose.
        assert_eq!(messages[0].text, "checking");
        assert_eq!(messages[0].tool_calls.len(), 1);
        assert_eq!(messages[0].tool_calls[0].name, "bash");
        assert_eq!(messages[0].tool_calls[0].id.as_deref(), Some("c1"));
        assert_eq!(messages[1].text, "ok");
        assert_eq!(messages[1].tool_name.as_deref(), Some("bash"));
        assert_eq!(messages[2].text, "← bash result");
    }

    #[test]
    fn test_thinking_and_tool_call_arguments_are_structured() {
        let transcript = concat!(
            r#"{"type":"message","id":"a1","message":{"role":"assistant","content":[{"type":"thinking","thinking":"plan the probe","thinkingSignature":"x"},{"type":"text","text":"Checking now."},{"type":"toolCall","id":"call_1","name":"eval","arguments":{"code":"print(1)","language":"js","summary":"Probe the daemon"}},{"type":"toolCall","id":"call_2","name":"read","arguments":{"path":"/tmp/a.txt","offset":1}}]}}"#,
            "\n",
            r#"{"type":"message","id":"r1","message":{"role":"toolResult","toolCallId":"call_1","toolName":"eval","isError":true,"content":[{"type":"text","text":"boom"}]}}"#,
            "\n",
        );

        let (messages, malformed) = read_conversation_from_bytes(transcript.as_bytes(), 10, None);
        assert_eq!(malformed, 0);
        assert_eq!(messages.len(), 2);

        let assistant = &messages[0];
        assert_eq!(assistant.text, "Checking now.");
        assert_eq!(assistant.thinking.as_deref(), Some("plan the probe"));
        assert_eq!(
            assistant.tool_calls,
            vec![
                ToolCallSummary {
                    id: Some("call_1".into()),
                    name: "eval".into(),
                    summary: Some("Probe the daemon".into()),
                    input: Some("print(1)".into()),
                },
                ToolCallSummary {
                    id: Some("call_2".into()),
                    name: "read".into(),
                    summary: None,
                    input: Some("/tmp/a.txt".into()),
                },
            ]
        );
        assert_eq!(assistant.tool_call_id, None);

        let result = &messages[1];
        assert_eq!(result.tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(result.tool_name.as_deref(), Some("eval"));
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.text, "boom");

        let json = serde_json::to_value(assistant).unwrap();
        assert_eq!(json["toolCalls"][0]["input"], "print(1)");
        assert!(
            json.get("toolCallId").is_none(),
            "absent fields must not be serialized"
        );
    }

    #[test]
    fn test_tool_input_is_bounded() {
        let long = "x".repeat(TOOL_INPUT_LIMIT + 50);
        let args = serde_json::json!({ "code": long });
        let input = tool_call_input(&args).unwrap();
        assert_eq!(input.chars().count(), TOOL_INPUT_LIMIT + 2);
        assert!(input.ends_with("\n…"));
    }

    #[test]
    fn test_transcript_path_index_positive_hit_deletion_invalidation_and_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let slug_dir = tmp.path().join("--work-repo--");
        fs::create_dir_all(&slug_dir).unwrap();
        let session_id = "11111111-2222-4333-8444-555555555555";
        let file = slug_dir.join(format!("2026-12-30T00-00-00-000Z_{session_id}.jsonl"));
        fs::write(&file, b"{}\n").unwrap();

        let index = TranscriptPathIndex::default();
        let t0 = Instant::now();

        // 1. Positive hit populates cache.
        assert_eq!(
            index.lookup_at(tmp.path(), session_id, None, t0),
            Some(file.clone())
        );
        {
            let inner = index.inner.lock().unwrap();
            assert!(matches!(
                inner.entries.get(&(tmp.path().to_path_buf(), session_id.to_owned())),
                Some(entry) if matches!(&entry.value, CachedTranscriptPath::Found(p) if p == &file)
            ));
        }

        // 2. Second lookup hits cached positive path (verified via stat).
        assert_eq!(
            index.lookup_at(tmp.path(), session_id, None, t0),
            Some(file.clone())
        );

        // 3. Deleting the file invalidates the stale positive entry immediately.
        fs::remove_file(&file).unwrap();
        assert_eq!(index.lookup_at(tmp.path(), session_id, None, t0), None);
        {
            let inner = index.inner.lock().unwrap();
            assert!(matches!(
                inner.entries.get(&(tmp.path().to_path_buf(), session_id.to_owned())),
                Some(entry) if matches!(entry.value, CachedTranscriptPath::Missing { .. })
            ));
        }

        // 4. Recreating the file inside the same existing slug_dir:
        //    - Without cwd hint and within TTL (and unchanged root_mtime), negative cache stays hit.
        //    - Once TTL expires, lookup re-scans and recovers the newly created transcript.
        fs::write(&file, b"{}\n").unwrap();
        assert_eq!(
            index.lookup_at(
                tmp.path(),
                session_id,
                None,
                t0 + TRANSCRIPT_PATH_NEGATIVE_TTL + Duration::from_secs(1)
            ),
            Some(file.clone())
        );

        // 5. Creating a brand-new slug dir updates sessions_root mtime -> immediate recovery even within TTL.
        let other_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        assert_eq!(index.lookup_at(tmp.path(), other_id, None, t0), None);
        let new_slug_dir = tmp.path().join("--brand-new-project--");
        fs::create_dir_all(&new_slug_dir).unwrap();
        let other_file = new_slug_dir.join(format!("2026-12-30T00-00-01-000Z_{other_id}.jsonl"));
        fs::write(&other_file, b"{}\n").unwrap();
        // Force a strictly newer mtime on sessions_root for filesystems with coarse mtime granularity.
        let later = SystemTime::now() + Duration::from_secs(10);
        let mtime_bumped = fs::File::open(tmp.path())
            .and_then(|f| f.set_times(fs::FileTimes::new().set_modified(later)))
            .is_ok();
        if mtime_bumped {
            assert_eq!(
                index.lookup_at(tmp.path(), other_id, None, t0),
                Some(other_file)
            );
        } else {
            assert_eq!(
                index.lookup_at(
                    tmp.path(),
                    other_id,
                    None,
                    t0 + TRANSCRIPT_PATH_NEGATIVE_TTL + Duration::from_secs(1)
                ),
                Some(other_file)
            );
        }
    }

    #[test]
    fn test_transcript_path_index_cwd_first_fast_path_and_bounded_eviction() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = "/Volumes/Work/my-app";
        let cwd_dir = tmp.path().join(slug_for_cwd(cwd));
        let other_dir = tmp.path().join("--other-workspace--");
        fs::create_dir_all(&cwd_dir).unwrap();
        fs::create_dir_all(&other_dir).unwrap();

        let session_id = "22222222-3333-4444-8555-666666666666";
        let in_cwd = cwd_dir.join(format!("2026-12-30T00-00-00-000Z_{session_id}.jsonl"));
        let in_other = other_dir.join(format!("2026-12-30T00-00-00-000Z_{session_id}.jsonl"));
        fs::write(&in_cwd, b"{}\n").unwrap();
        fs::write(&in_other, b"{}\n").unwrap();

        // With cwd hint, the cwd slug directory is probed first and returned deterministically.
        let index = TranscriptPathIndex::default();
        let t0 = Instant::now();
        assert_eq!(
            index.lookup_at(tmp.path(), session_id, Some(cwd), t0),
            Some(in_cwd.clone())
        );

        // If the file is absent in cwd_dir but exists in a sibling dir, fallback scan still finds it.
        fs::remove_file(&in_cwd).unwrap();
        assert_eq!(
            index.lookup_at(tmp.path(), session_id, Some(cwd), t0),
            Some(in_other)
        );

        // Bounded LRU eviction under bad condition (>2048 distinct sessions).
        let bounded = TranscriptPathIndex::default();
        for i in 0..(TRANSCRIPT_PATH_INDEX_CAPACITY + 64) {
            bounded.insert(
                (tmp.path().to_path_buf(), format!("sess-{i:06}")),
                CachedTranscriptPath::Missing {
                    cached_at: t0,
                    root_mtime: None,
                    cwd_dir_mtime: None,
                },
            );
        }
        assert_eq!(
            bounded.inner.lock().unwrap().entries.len(),
            TRANSCRIPT_PATH_INDEX_CAPACITY
        );
        assert!(
            !bounded
                .inner
                .lock()
                .unwrap()
                .entries
                .contains_key(&(tmp.path().to_path_buf(), "sess-000000".to_owned())),
            "oldest LRU entry must be evicted when capacity is exceeded"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_transcript_path_in_50_dirs_2500_files() {
        let tmp = tempfile::tempdir().unwrap();
        for d in 0..50 {
            let sub = tmp.path().join(format!("--workspace-{d}--"));
            fs::create_dir(&sub).unwrap();
            for f in 0..50 {
                fs::write(
                    sub.join(format!(
                        "2026-12-30T00-00-00-000Z_00000000-0000-0000-0000-{d:04}{f:08}.jsonl"
                    )),
                    b"{}\n",
                )
                .unwrap();
            }
        }
        let miss_ids: Vec<String> = (0..33)
            .map(|i| format!("ffffffff-ffff-ffff-ffff-{i:012}"))
            .collect();
        let hit_ids: Vec<String> = (0..33)
            .map(|i| format!("00000000-0000-0000-0000-{:04}{:08}", i % 50, i))
            .collect();

        let t0 = Instant::now();
        for id in &miss_ids {
            assert!(transcript_path_in(tmp.path(), id).is_none());
        }
        let cold_miss = t0.elapsed();

        let t1 = Instant::now();
        for _ in 0..3 {
            for id in &miss_ids {
                assert!(transcript_path_in(tmp.path(), id).is_none());
            }
        }
        let warm_miss_3x = t1.elapsed();

        let t2 = Instant::now();
        for id in &hit_ids {
            assert!(transcript_path_in(tmp.path(), id).is_some());
        }
        let cold_hit = t2.elapsed();

        let t3 = Instant::now();
        for _ in 0..3 {
            for id in &hit_ids {
                assert!(transcript_path_in(tmp.path(), id).is_some());
            }
        }
        let warm_hit_3x = t3.elapsed();

        eprintln!(
            "10WH_BENCH transcript_path_in_50x50 cold_miss_33={:?} warm_miss_3x33={:?} cold_hit_33={:?} warm_hit_3x33={:?}",
            cold_miss, warm_miss_3x, cold_hit, warm_hit_3x
        );
    }
}
