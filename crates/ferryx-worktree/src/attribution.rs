//! Commit-to-session attribution: the opaque per-session token the git hooks stamp, the commit
//! data `ferryx why` reads from git, and the deterministic scorer that ranks sessions for a commit.
//!
//! A commit names its session only through an opaque 32-hex token (`Ferryx-Attribution:` trailer
//! and the local, never-pushed `refs/notes/ferryx` note). The token maps to the private backend
//! session id only inside the companion state (`<data>/team-machine-state.v1.json`), whose
//! `attribution_tokens` and `session_file_edits` outlive the PTY, so `why` works after a session
//! exited. Without a token, sessions are ranked by how many of the commit's files they edited
//! inside the time window. No model is ever asked.
//!
//! Every function that touches git or the companion state blocks; async callers go through
//! `ferryx_foundation::blocking::run_blocking`.
use ferryx_remote_core::companion_state::{
    AttributionRecord, CompanionState, CompanionStateStore, FileEditStamp,
};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// How far before a commit a file edit still counts as evidence (one hour).
pub const DEFAULT_WINDOW_MS: u64 = 3_600_000;
/// Clock slack after the commit time: an edit stamped up to a minute later still counts.
pub const FUTURE_SLACK_MS: u64 = 60_000;
pub const ATTRIBUTION_TRAILER: &str = "Ferryx-Attribution";
pub const NOTES_REF: &str = "refs/notes/ferryx";
pub const COMPANION_STATE_FILE: &str = "team-machine-state.v1.json";
const TOKEN_LEN: usize = 32;
const MAX_LABEL_CHARS: usize = 64;

/// What `ferryx why` knows about one commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitInfo {
    pub sha: String,
    pub committed_at_ms: u64,
    /// Repository-relative paths the commit changed (against every parent for a merge).
    pub files: Vec<String>,
    pub trailer_tokens: Vec<String>,
    pub note_tokens: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionSource {
    Trailer,
    Note,
    FileOverlap,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AttributionEvidence {
    pub matched_files: Vec<String>,
    /// Commit time minus the newest matching edit; negative when the edit was stamped later.
    pub delta_ms: Option<i64>,
    /// Unknown to the pure scorer; a caller that can ask the daemon fills it in.
    pub session_alive: Option<bool>,
    pub public_model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AttributionCandidate {
    /// The local backend session id, `None` for a token this machine never issued.
    pub session_id: Option<String>,
    pub token: Option<String>,
    pub agent: Option<String>,
    pub confidence: f64,
    pub source: AttributionSource,
    pub evidence: AttributionEvidence,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WhyReport {
    pub sha: String,
    pub committed_at_ms: u64,
    pub files: Vec<String>,
    pub candidates: Vec<AttributionCandidate>,
}

#[derive(Debug, thiserror::Error)]
pub enum WhyError {
    #[error("unknown commit {0}")]
    NotFound(String),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0} is not a git repository")]
    NotAGitRepository(String),
    #[error("git failed: {0}")]
    Git(String),
    #[error("companion state unavailable: {0}")]
    State(String),
}

impl WhyError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "NOT_FOUND",
            Self::InvalidRequest(_) => "INVALID_REQUEST",
            Self::NotAGitRepository(_) => "NOT_A_GIT_REPOSITORY",
            Self::Git(_) => "GIT_ERROR",
            Self::State(_) => "INTERNAL",
        }
    }
}

/// Ranks the sessions that may have produced `commit`, most confident first.
///
/// A token carried by the commit (trailer first, then note) is an exact match: `1.0`. Every other
/// session scores by the share of the commit's files it edited between `window_ms` before and
/// [`FUTURE_SLACK_MS`] after the commit: `min(0.95, 0.8 * overlap + 0.15)`, and only when at
/// least one file matched.
pub fn score_commit(
    commit: &CommitInfo,
    tokens: &BTreeMap<String, AttributionRecord>,
    edits: &BTreeMap<String, Vec<FileEditStamp>>,
    window_ms: u64,
) -> Vec<AttributionCandidate> {
    let mut candidates = Vec::new();
    let mut attributed_sessions = BTreeSet::new();
    let mut seen_tokens = BTreeSet::new();
    let exact = [
        (AttributionSource::Trailer, &commit.trailer_tokens),
        (AttributionSource::Note, &commit.note_tokens),
    ];
    for (source, list) in exact {
        for token in list {
            if !seen_tokens.insert(token.as_str()) {
                continue;
            }
            let record = tokens.get(token);
            let session_id = record
                .map(|record| record.session_id.clone())
                .filter(|id| !id.is_empty());
            if let Some(session) = &session_id {
                if !attributed_sessions.insert(session.clone()) {
                    continue;
                }
            }
            candidates.push(AttributionCandidate {
                session_id,
                token: Some(token.clone()),
                agent: record.and_then(|record| public_label(&record.actor_id, is_agent_char)),
                confidence: 1.0,
                source,
                evidence: AttributionEvidence {
                    matched_files: Vec::new(),
                    delta_ms: None,
                    session_alive: None,
                    public_model: None,
                },
            });
        }
    }

    let unique_files: BTreeSet<&str> = commit.files.iter().map(String::as_str).collect();
    if !unique_files.is_empty() {
        let files: Vec<&str> = unique_files.into_iter().collect();
        let mut by_basename: HashMap<&str, Vec<(usize, &str)>> =
            HashMap::with_capacity(files.len());
        for (file_idx, &file) in files.iter().enumerate() {
            let norm_file = file.strip_prefix("./").unwrap_or(file);
            let basename = path_basename(norm_file);
            by_basename
                .entry(basename)
                .or_default()
                .push((file_idx, norm_file));
        }

        let mut session_to_token: HashMap<&str, &str> = HashMap::with_capacity(tokens.len());
        for (token, record) in tokens {
            session_to_token
                .entry(record.session_id.as_str())
                .or_insert(token.as_str());
        }

        let earliest = commit.committed_at_ms.saturating_sub(window_ms);
        let latest = commit.committed_at_ms.saturating_add(FUTURE_SLACK_MS);
        for (session, stamps) in edits {
            if attributed_sessions.contains(session) {
                continue;
            }
            let mut best_by_file: BTreeMap<usize, &FileEditStamp> = BTreeMap::new();
            for stamp in stamps {
                if !(earliest..=latest).contains(&stamp.edited_at_ms) {
                    continue;
                }
                let normalized: Cow<'_, str> = if stamp.path.contains('\\') {
                    Cow::Owned(stamp.path.replace('\\', "/"))
                } else {
                    Cow::Borrowed(stamp.path.as_str())
                };
                let norm_stamp = normalized.strip_prefix("./").unwrap_or(normalized.as_ref());
                let basename = path_basename(norm_stamp);
                let Some(bucket) = by_basename.get(basename) else {
                    continue;
                };
                for &(file_idx, norm_file) in bucket {
                    if normalized_path_matches(norm_stamp, norm_file) {
                        best_by_file
                            .entry(file_idx)
                            .and_modify(|current| {
                                if stamp.edited_at_ms >= current.edited_at_ms {
                                    *current = stamp;
                                }
                            })
                            .or_insert(stamp);
                    }
                }
            }
            if best_by_file.is_empty() {
                continue;
            }
            let mut matched_files = Vec::with_capacity(best_by_file.len());
            let mut newest: Option<&FileEditStamp> = None;
            for (file_idx, stamp) in best_by_file {
                matched_files.push(files[file_idx].to_string());
                if newest.is_none_or(|current| stamp.edited_at_ms > current.edited_at_ms) {
                    newest = Some(stamp);
                }
            }
            let Some(newest) = newest else { continue };
            let overlap = matched_files.len() as f64 / files.len() as f64;
            let token = Some(newest.attribution_token.clone())
                .filter(|token| !token.is_empty())
                .or_else(|| {
                    session_to_token
                        .get(session.as_str())
                        .map(|token| (*token).to_string())
                });
            let agent = token
                .as_ref()
                .and_then(|token| tokens.get(token))
                .and_then(|record| public_label(&record.actor_id, is_agent_char));
            candidates.push(AttributionCandidate {
                session_id: Some(session.clone()),
                token,
                agent,
                confidence: (0.8 * overlap + 0.15).min(0.95),
                source: AttributionSource::FileOverlap,
                evidence: AttributionEvidence {
                    matched_files,
                    delta_ms: Some(commit.committed_at_ms as i64 - newest.edited_at_ms as i64),
                    session_alive: None,
                    public_model: None,
                },
            });
        }
    }

    candidates.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| a.session_id.cmp(&b.session_id))
            .then_with(|| a.token.cmp(&b.token))
    });
    candidates
}

fn path_basename(normalized: &str) -> &str {
    normalized.rsplit('/').next().unwrap_or(normalized)
}

/// Zero-allocation equivalent of `norm_stamp == norm_file || norm_stamp.ends_with(&format!("/{norm_file}"))`.
fn normalized_path_matches(norm_stamp: &str, norm_file: &str) -> bool {
    if norm_stamp == norm_file {
        return true;
    }
    norm_stamp
        .strip_suffix(norm_file)
        .is_some_and(|prefix| prefix.ends_with('/'))
}

pub fn is_attribution_token(text: &str) -> bool {
    text.len() == TOKEN_LEN
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_agent_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// `text` when it is short and made only of characters that are safe in a commit trailer, a note
/// and the hook's line parser; anything else is withheld rather than guessed at.
fn public_label(text: &str, allowed: fn(char) -> bool) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.chars().count() <= MAX_LABEL_CHARS && text.chars().all(allowed))
        .then(|| text.to_string())
}

/// The session's attribution token, issuing an opaque random one the first time. The same session
/// always gets the same token back, and the token reveals nothing about the session id.
pub fn attribution_token_for(state: &mut CompanionState, session_id: &str, now_ms: u64) -> String {
    let existing = state.attribution_tokens.iter().find(|(token, record)| {
        record.session_id == session_id
            && is_attribution_token(token)
            && record.expires_at_ms.is_none_or(|at| at > now_ms)
    });
    if let Some((token, _)) = existing {
        return token.clone();
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    state.attribution_tokens.insert(
        token.clone(),
        AttributionRecord {
            session_id: session_id.to_string(),
            actor_id: String::new(),
            issued_at_ms: now_ms,
            expires_at_ms: None,
        },
    );
    token
}

/// What a pane's hooks may publish about the session that owns a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitOwner {
    pub token: String,
    /// Only a model the provider session reported unambiguously; never a guess.
    pub public_model: Option<String>,
    pub agent: Option<String>,
}

/// Resolves the commit owner for a pane's backend session id.
pub trait CommitOwnerLookup {
    fn commit_owner(&self, session_id: &str, now_ms: u64) -> Result<CommitOwner, String>;
}

/// Reads and issues tokens in the companion state directly. The daemon RPC
/// (`DaemonRequest::CommitOwnerResolve`) replaces this behind the same trait.
pub struct CompanionCommitOwnerLookup {
    store: CompanionStateStore,
}

impl CompanionCommitOwnerLookup {
    pub fn open(path: PathBuf) -> Result<Self, String> {
        CompanionStateStore::open(path)
            .map(|store| Self { store })
            .map_err(|error| error.to_string())
    }
}

impl CommitOwnerLookup for CompanionCommitOwnerLookup {
    fn commit_owner(&self, session_id: &str, now_ms: u64) -> Result<CommitOwner, String> {
        if session_id.trim().is_empty() {
            return Err("no session id".into());
        }
        self.store
            .update(now_ms, |state| {
                let token = attribution_token_for(state, session_id, now_ms);
                let agent = state
                    .attribution_tokens
                    .get(&token)
                    .and_then(|record| public_label(&record.actor_id, is_agent_char));
                // The companion record carries no provider-reported model, so none is published.
                Ok(CommitOwner {
                    token,
                    public_model: None,
                    agent,
                })
            })
            .map_err(|error| error.to_string())
    }
}

pub fn companion_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(COMPANION_STATE_FILE)
}

/// The companion state at `path`, or an empty one when it was never written. Reading never
/// creates the file.
pub fn read_companion_state(path: &Path) -> Result<CompanionState, WhyError> {
    if !path.exists() {
        return Ok(CompanionState::default());
    }
    CompanionStateStore::open(path.to_path_buf())
        .and_then(|store| store.snapshot())
        .map_err(|error| WhyError::State(error.to_string()))
}

fn run_git(git: &OsStr, repo: &Path, args: &[&str]) -> Result<std::process::Output, WhyError> {
    Command::new(git)
        .arg("-C")
        .arg(repo)
        .args(["-c", "log.showSignature=false"])
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| WhyError::Git(error.to_string()))
}

fn stdout_of(output: std::process::Output) -> Result<String, WhyError> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(WhyError::Git(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

/// The `Ferryx-Attribution` tokens in the message's final paragraph, where git keeps trailers.
fn trailer_tokens(message: &str) -> Vec<String> {
    let trimmed = message.trim_end();
    let last_paragraph = trimmed.rsplit("\n\n").next().unwrap_or(trimmed);
    last_paragraph
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(ATTRIBUTION_TRAILER)
                .then(|| value.trim().to_string())
        })
        .filter(|token| is_attribution_token(token))
        .collect()
}

/// Tokens from a `refs/notes/ferryx` note. Rewritten notes are concatenated, so every line that is
/// a JSON object is read.
fn note_tokens(note: &str) -> Vec<String> {
    note.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .filter_map(|value| value.get("token")?.as_str().map(str::to_string))
        .filter(|token| is_attribution_token(token))
        .collect()
}

/// Reads `sha` from the repository at `repo`. Blocking: runs git.
pub fn read_commit(git: &OsStr, repo: &Path, sha: &str) -> Result<CommitInfo, WhyError> {
    let sha = sha.trim();
    if sha.is_empty()
        || sha.starts_with('-')
        || sha.len() > 256
        || sha.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(WhyError::InvalidRequest(format!(
            "invalid commit name {sha:?}"
        )));
    }
    if !run_git(git, repo, &["rev-parse", "--git-dir"])?
        .status
        .success()
    {
        return Err(WhyError::NotAGitRepository(repo.display().to_string()));
    }
    let resolved = run_git(
        git,
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{sha}^{{commit}}"),
        ],
    )?;
    if !resolved.status.success() {
        return Err(WhyError::NotFound(sha.to_string()));
    }
    let full = String::from_utf8_lossy(&resolved.stdout).trim().to_string();
    let header = stdout_of(run_git(
        git,
        repo,
        &["show", "-s", "--format=%ct%x00%B", &full],
    )?)?;
    let (seconds, message) = header.split_once('\0').unwrap_or((header.as_str(), ""));
    let seconds: u64 = seconds
        .trim()
        .parse()
        .map_err(|_| WhyError::Git(format!("unreadable commit time {seconds:?}")))?;
    let listed = stdout_of(run_git(
        git,
        repo,
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            "-m",
            "--root",
            "-z",
            &full,
        ],
    )?)?;
    let files: BTreeSet<String> = listed
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect();
    let note = run_git(
        git,
        repo,
        &["notes", &format!("--ref={NOTES_REF}"), "show", &full],
    )?;
    let note_tokens = if note.status.success() {
        note_tokens(&String::from_utf8_lossy(&note.stdout))
    } else {
        Vec::new()
    };
    Ok(CommitInfo {
        sha: full,
        committed_at_ms: seconds.saturating_mul(1000),
        files: files.into_iter().collect(),
        trailer_tokens: trailer_tokens(message),
        note_tokens,
    })
}

/// `ferryx why`: reads the commit and the companion state at `state_path`, then scores. Blocking.
pub fn why(
    git: &OsStr,
    repo: &Path,
    sha: &str,
    state_path: &Path,
    window_ms: u64,
) -> Result<WhyReport, WhyError> {
    let commit = read_commit(git, repo, sha)?;
    let state = read_companion_state(state_path)?;
    let candidates = score_commit(
        &commit,
        &state.attribution_tokens,
        &state.session_file_edits,
        window_ms,
    );
    Ok(WhyReport {
        sha: commit.sha,
        committed_at_ms: commit.committed_at_ms,
        files: commit.files,
        candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_A: &str = "0123456789abcdef0123456789abcdef";
    const TOKEN_B: &str = "fedcba9876543210fedcba9876543210";
    const COMMIT_MS: u64 = 10_000_000;

    fn commit(files: &[&str]) -> CommitInfo {
        CommitInfo {
            sha: "c0ffee".into(),
            committed_at_ms: COMMIT_MS,
            files: files.iter().map(|file| (*file).to_string()).collect(),
            ..Default::default()
        }
    }

    fn tokens() -> BTreeMap<String, AttributionRecord> {
        BTreeMap::from([
            (
                TOKEN_A.to_string(),
                AttributionRecord {
                    session_id: "session-a".into(),
                    actor_id: "claude".into(),
                    issued_at_ms: 1,
                    expires_at_ms: None,
                },
            ),
            (
                TOKEN_B.to_string(),
                AttributionRecord {
                    session_id: "session-b".into(),
                    actor_id: String::new(),
                    issued_at_ms: 1,
                    expires_at_ms: None,
                },
            ),
        ])
    }

    fn stamp(path: &str, token: &str, edited_at_ms: u64) -> FileEditStamp {
        FileEditStamp {
            path: path.into(),
            attribution_token: token.into(),
            edited_at_ms,
        }
    }

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 1e-9
    }

    #[test]
    fn trailer_token_is_an_exact_match_even_after_the_session_exited() {
        // Given a commit carrying session A's token and no live session information at all.
        let mut info = commit(&["src/lib.rs"]);
        info.trailer_tokens = vec![TOKEN_A.into()];
        // When it is scored.
        let ranked = score_commit(&info, &tokens(), &BTreeMap::new(), DEFAULT_WINDOW_MS);
        // Then session A is certain.
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].session_id.as_deref(), Some("session-a"));
        assert_eq!(ranked[0].confidence, 1.0);
        assert_eq!(ranked[0].source, AttributionSource::Trailer);
        assert_eq!(ranked[0].agent.as_deref(), Some("claude"));
    }

    #[test]
    fn note_token_is_exact_and_the_trailer_session_is_not_scored_twice() {
        let mut info = commit(&["a.rs"]);
        info.trailer_tokens = vec![TOKEN_A.into()];
        info.note_tokens = vec![TOKEN_A.into(), TOKEN_B.into()];
        let edits = BTreeMap::from([(
            "session-a".to_string(),
            vec![stamp("a.rs", TOKEN_A, COMMIT_MS)],
        )]);
        let ranked = score_commit(&info, &tokens(), &edits, DEFAULT_WINDOW_MS);
        assert_eq!(ranked.len(), 2);
        assert_eq!(
            (ranked[0].session_id.as_deref(), ranked[0].source),
            (Some("session-a"), AttributionSource::Trailer)
        );
        assert_eq!(
            (ranked[1].session_id.as_deref(), ranked[1].source),
            (Some("session-b"), AttributionSource::Note)
        );
        assert!(ranked.iter().all(|candidate| candidate.confidence == 1.0));
    }

    #[test]
    fn partial_overlap_scores_eighty_percent_of_the_share_plus_fifteen() {
        // Given a session that edited one of a commit's two files, by absolute path, 10 s earlier.
        let edits = BTreeMap::from([(
            "session-b".to_string(),
            vec![stamp(
                "/home/dev/repo/src/a.rs",
                TOKEN_B,
                COMMIT_MS - 10_000,
            )],
        )]);
        // When the commit is scored.
        let ranked = score_commit(
            &commit(&["src/a.rs", "src/b.rs"]),
            &tokens(),
            &edits,
            DEFAULT_WINDOW_MS,
        );
        // Then the score is 0.8 * 0.5 + 0.15 with the evidence attached.
        assert_eq!(ranked.len(), 1);
        assert!(
            close(ranked[0].confidence, 0.55),
            "{}",
            ranked[0].confidence
        );
        assert_eq!(ranked[0].source, AttributionSource::FileOverlap);
        assert_eq!(ranked[0].token.as_deref(), Some(TOKEN_B));
        assert_eq!(
            ranked[0].evidence.matched_files,
            vec!["src/a.rs".to_string()]
        );
        assert_eq!(ranked[0].evidence.delta_ms, Some(10_000));
        assert_eq!(ranked[0].evidence.session_alive, None);
    }

    #[test]
    fn full_overlap_is_capped_below_an_exact_match_and_ranked_first() {
        let edits = BTreeMap::from([
            (
                "session-a".to_string(),
                vec![
                    stamp("a.rs", TOKEN_A, COMMIT_MS),
                    stamp("b.rs", TOKEN_A, COMMIT_MS + 60_000),
                ],
            ),
            (
                "session-b".to_string(),
                vec![stamp("b.rs", TOKEN_B, COMMIT_MS - 1)],
            ),
        ]);
        let ranked = score_commit(
            &commit(&["a.rs", "b.rs"]),
            &tokens(),
            &edits,
            DEFAULT_WINDOW_MS,
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].session_id.as_deref(), Some("session-a"));
        assert_eq!(ranked[0].confidence, 0.95);
        assert_eq!(ranked[0].evidence.delta_ms, Some(-60_000));
        assert!(close(ranked[1].confidence, 0.55));
    }

    #[test]
    fn edits_outside_the_window_score_nothing() {
        let edits = BTreeMap::from([(
            "session-a".to_string(),
            vec![
                stamp("a.rs", TOKEN_A, COMMIT_MS - DEFAULT_WINDOW_MS - 1),
                stamp("a.rs", TOKEN_A, COMMIT_MS + FUTURE_SLACK_MS + 1),
            ],
        )]);
        assert!(score_commit(&commit(&["a.rs"]), &tokens(), &edits, DEFAULT_WINDOW_MS).is_empty());
        // The window edges themselves are inside.
        let edges = BTreeMap::from([(
            "session-a".to_string(),
            vec![stamp("a.rs", TOKEN_A, COMMIT_MS - DEFAULT_WINDOW_MS)],
        )]);
        assert_eq!(
            score_commit(&commit(&["a.rs"]), &tokens(), &edges, DEFAULT_WINDOW_MS).len(),
            1
        );
    }

    #[test]
    fn unrelated_files_and_suffix_lookalikes_do_not_match() {
        let edits = BTreeMap::from([(
            "session-a".to_string(),
            vec![stamp("/repo/notlib.rs", TOKEN_A, COMMIT_MS)],
        )]);
        assert!(
            score_commit(&commit(&["lib.rs"]), &tokens(), &edits, DEFAULT_WINDOW_MS).is_empty()
        );
        let windows = BTreeMap::from([(
            "session-a".to_string(),
            vec![stamp(r"C:\repo\src\lib.rs", TOKEN_A, COMMIT_MS)],
        )]);
        assert_eq!(
            score_commit(
                &commit(&["src/lib.rs"]),
                &tokens(),
                &windows,
                DEFAULT_WINDOW_MS
            )
            .len(),
            1
        );
    }

    #[test]
    fn trailers_are_read_from_the_last_paragraph_only() {
        let message = format!("fix: thing\n\nFerryx-Attribution: {TOKEN_B} quoted in the body\n\nSigned-off-by: A <a@b>\nFerryx-Attribution: {TOKEN_A}\nFerryx-Attribution: not-a-token\n");
        assert_eq!(trailer_tokens(&message), vec![TOKEN_A.to_string()]);
        let note =
            format!("{{\"v\":1,\"token\":\"{TOKEN_A}\"}}\n\n{{\"v\":1,\"token\":\"{TOKEN_B}\"}}\n");
        assert_eq!(
            note_tokens(&note),
            vec![TOKEN_A.to_string(), TOKEN_B.to_string()]
        );
    }

    #[test]
    fn tokens_are_opaque_stable_per_session_and_distinct_across_sessions() {
        // Given a companion store and two pane sessions.
        let dir = tempfile::tempdir().unwrap();
        let lookup = CompanionCommitOwnerLookup::open(companion_state_path(dir.path())).unwrap();
        // When each asks for its commit owner, the first one twice.
        let first = lookup.commit_owner("backend-secret-session-1", 5).unwrap();
        let again = lookup.commit_owner("backend-secret-session-1", 6).unwrap();
        let other = lookup.commit_owner("backend-secret-session-2", 7).unwrap();
        // Then tokens are 32 hex, stable, distinct, and never contain the session id.
        assert!(is_attribution_token(&first.token), "{}", first.token);
        assert_eq!(first.token, again.token);
        assert_ne!(first.token, other.token);
        assert!(!first.token.contains("secret"));
        assert_eq!(first.public_model, None);
        let state = read_companion_state(&companion_state_path(dir.path())).unwrap();
        assert_eq!(
            state.attribution_tokens[&first.token].session_id,
            "backend-secret-session-1"
        );
        assert!(lookup.commit_owner("  ", 8).is_err());
    }

    #[test]
    fn reading_a_missing_state_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = companion_state_path(dir.path());
        assert_eq!(
            read_companion_state(&path).unwrap(),
            CompanionState::default()
        );
        assert!(!path.exists());
    }

    /// Reference O(S * F * E) scorer mirroring the pre-optimization algorithm for exact parity tests.
    fn score_commit_reference(
        commit: &CommitInfo,
        tokens: &BTreeMap<String, AttributionRecord>,
        edits: &BTreeMap<String, Vec<FileEditStamp>>,
        window_ms: u64,
    ) -> Vec<AttributionCandidate> {
        fn ref_path_matches(stamp: &str, file: &str) -> bool {
            let stamp = stamp.replace('\\', "/");
            let stamp = stamp.strip_prefix("./").unwrap_or(&stamp);
            let file = file.strip_prefix("./").unwrap_or(file);
            stamp == file || stamp.ends_with(&format!("/{file}"))
        }

        let mut candidates = Vec::new();
        let mut attributed_sessions = BTreeSet::new();
        let mut seen_tokens = BTreeSet::new();
        let exact = [
            (AttributionSource::Trailer, &commit.trailer_tokens),
            (AttributionSource::Note, &commit.note_tokens),
        ];
        for (source, list) in exact {
            for token in list {
                if !seen_tokens.insert(token.as_str()) {
                    continue;
                }
                let record = tokens.get(token);
                let session_id = record
                    .map(|record| record.session_id.clone())
                    .filter(|id| !id.is_empty());
                if let Some(session) = &session_id {
                    if !attributed_sessions.insert(session.clone()) {
                        continue;
                    }
                }
                candidates.push(AttributionCandidate {
                    session_id,
                    token: Some(token.clone()),
                    agent: record.and_then(|record| public_label(&record.actor_id, is_agent_char)),
                    confidence: 1.0,
                    source,
                    evidence: AttributionEvidence {
                        matched_files: Vec::new(),
                        delta_ms: None,
                        session_alive: None,
                        public_model: None,
                    },
                });
            }
        }
        let files: BTreeSet<&str> = commit.files.iter().map(String::as_str).collect();
        if !files.is_empty() {
            let earliest = commit.committed_at_ms.saturating_sub(window_ms);
            let latest = commit.committed_at_ms.saturating_add(FUTURE_SLACK_MS);
            for (session, stamps) in edits {
                if attributed_sessions.contains(session) {
                    continue;
                }
                let in_window: Vec<&FileEditStamp> = stamps
                    .iter()
                    .filter(|stamp| (earliest..=latest).contains(&stamp.edited_at_ms))
                    .collect();
                let mut matched_files = Vec::new();
                let mut newest: Option<&FileEditStamp> = None;
                for file in &files {
                    let Some(stamp) = in_window
                        .iter()
                        .copied()
                        .filter(|stamp| ref_path_matches(&stamp.path, file))
                        .max_by_key(|stamp| stamp.edited_at_ms)
                    else {
                        continue;
                    };
                    matched_files.push((*file).to_string());
                    if newest.is_none_or(|current| stamp.edited_at_ms > current.edited_at_ms) {
                        newest = Some(stamp);
                    }
                }
                let Some(newest) = newest else { continue };
                let overlap = matched_files.len() as f64 / files.len() as f64;
                let token = Some(newest.attribution_token.clone())
                    .filter(|token| !token.is_empty())
                    .or_else(|| {
                        tokens
                            .iter()
                            .find(|(_, record)| record.session_id == *session)
                            .map(|(token, _)| token.clone())
                    });
                let agent = token
                    .as_ref()
                    .and_then(|token| tokens.get(token))
                    .and_then(|record| public_label(&record.actor_id, is_agent_char));
                candidates.push(AttributionCandidate {
                    session_id: Some(session.clone()),
                    token,
                    agent,
                    confidence: (0.8 * overlap + 0.15).min(0.95),
                    source: AttributionSource::FileOverlap,
                    evidence: AttributionEvidence {
                        matched_files,
                        delta_ms: Some(commit.committed_at_ms as i64 - newest.edited_at_ms as i64),
                        session_alive: None,
                        public_model: None,
                    },
                });
            }
        }
        candidates.sort_by(|a, b| {
            b.confidence
                .total_cmp(&a.confidence)
                .then_with(|| a.session_id.cmp(&b.session_id))
                .then_with(|| a.token.cmp(&b.token))
        });
        candidates
    }

    #[test]
    fn score_commit_matches_reference_across_basenames_ties_and_windows_paths() {
        let info = commit(&[
            "packages/a/index.ts",
            "packages/b/index.ts",
            "./src/lib.rs",
            "lib.rs",
        ]);
        let edits = BTreeMap::from([
            (
                "session-a".to_string(),
                vec![
                    stamp(r"C:\work\packages\a\index.ts", TOKEN_A, COMMIT_MS - 500),
                    // Same timestamp tie on same file: last stamp must win.
                    stamp("/work/packages/a/index.ts", TOKEN_B, COMMIT_MS - 500),
                    // Same basename, wrong directory: must NOT match packages/b/index.ts.
                    stamp("/work/packages/c/index.ts", TOKEN_A, COMMIT_MS - 100),
                    // Suffix lookalike: must NOT match lib.rs.
                    stamp("/work/notlib.rs", TOKEN_A, COMMIT_MS - 10),
                ],
            ),
            (
                "session-b".to_string(),
                vec![
                    // Empty stamp token falls back to tokens map.
                    stamp("./src/lib.rs", "", COMMIT_MS - 200),
                    // Ties on timestamp across two files: earlier BTreeSet file wins.
                    stamp("/repo/packages/b/index.ts", TOKEN_B, COMMIT_MS - 200),
                    // Out of window: ignored.
                    stamp("lib.rs", TOKEN_B, COMMIT_MS + FUTURE_SLACK_MS + 1),
                ],
            ),
        ]);
        let actual = score_commit(&info, &tokens(), &edits, DEFAULT_WINDOW_MS);
        let expected = score_commit_reference(&info, &tokens(), &edits, DEFAULT_WINDOW_MS);
        assert_eq!(actual, expected);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_attribution_score_commit() {
        let files: Vec<String> = (0..100)
            .map(|i| format!("crates/pkg-{:02}/src/file_{:03}.rs", i % 10, i))
            .collect();
        let info = CommitInfo {
            sha: "bench".into(),
            committed_at_ms: COMMIT_MS,
            files,
            ..Default::default()
        };
        let mut edits = BTreeMap::new();
        for s in 0..50 {
            let mut stamps = Vec::with_capacity(200);
            for e in 0..200 {
                let path = if e % 20 == 0 {
                    format!(
                        "/Users/dev/repo/crates/pkg-{:02}/src/file_{:03}.rs",
                        (s + e) % 10,
                        (s + e) % 100
                    )
                } else {
                    format!("/Users/dev/repo/other/mod_{s}/unrelated_{e}.rs")
                };
                stamps.push(stamp(&path, TOKEN_A, COMMIT_MS - (e as u64) * 100));
            }
            edits.insert(format!("session-{s:03}"), stamps);
        }

        let t0 = std::time::Instant::now();
        let actual = score_commit(&info, &tokens(), &edits, DEFAULT_WINDOW_MS);
        let fast_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = std::time::Instant::now();
        let expected = score_commit_reference(&info, &tokens(), &edits, DEFAULT_WINDOW_MS);
        let ref_ms = t1.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(actual, expected);
        println!(
            "10WH_BENCH attribution_pairs=1000000 fast_ms={fast_ms:.2} ref_ms={ref_ms:.2} speedup={:.2}x",
            ref_ms / fast_ms.max(0.001)
        );
    }
}
