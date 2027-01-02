//! GC-safe anchored worktree checkpoints.
//!
//! A checkpoint captures the whole non-ignored working tree (tracked changes, deletions and
//! untracked files) as one git tree written through a **temporary index**
//! ([`TempIndex`]), so the user's real `.git/index`, `HEAD`, branches and stash are never touched.
//! The tree is anchored by a commit object (`git commit-tree`, parented on `HEAD` when the branch
//! is born) and pinned by a ref under [`CHECKPOINT_REF_PREFIX`]. A ref keeps the commit, its tree
//! and every blob reachable, so `git gc --prune=now` can never collect a retained checkpoint.
//!
//! `refs/ferryx/checkpoints/*` is local custody state: no default push refspec matches it and
//! nothing in Ferryx ever pushes it.
//!
//! Every function here is synchronous and spawns git subprocesses; callers on the async runtime
//! must run them inside [`ferryx_foundation::blocking::run_blocking`] (see `ipc::worktree_custody`).

use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::git::{run_git, strip_verbatim_prefix};
use super::model::WorktreeError;
use super::temp_index::{is_tree_oid, TempIndex};

/// Namespace every checkpoint ref lives under.
pub const CHECKPOINT_REF_PREFIX: &str = "refs/ferryx/checkpoints/";
/// Label prefix for automatic turn-boundary checkpoints. Only checkpoints with this prefix are
/// subject to automatic retention pruning.
pub const AUTO_TURN_LABEL_PREFIX: &str = "turn:";
/// Label prefix for automatic safety snapshots captured immediately before a checkpoint restore.
pub const AUTO_PRE_RESTORE_LABEL_PREFIX: &str = "auto-pre-restore:";
/// Default maximum number of automatic turn checkpoints retained per worktree.
pub const DEFAULT_AUTO_CHECKPOINT_MAX_KEEP: usize = 30;
/// Upper bound for a sanitized checkpoint label, in characters.
pub const MAX_LABEL_CHARS: usize = 120;

const SUBJECT_PREFIX: &str = "ferryx checkpoint: ";
const WORKTREE_TRAILER: &str = "Ferryx-Worktree: ";
const CREATED_TRAILER: &str = "Ferryx-Created-Ms: ";
const DEFAULT_LABEL: &str = "checkpoint";
const CHECKPOINT_IDENT_NAME: &str = "Ferryx";
const CHECKPOINT_IDENT_EMAIL: &str = "checkpoint@ferryx.invalid";

/// One anchored checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeCheckpoint {
    /// `<created_ms>-<8 hex>`; the ref is [`CHECKPOINT_REF_PREFIX`] + id.
    pub id: String,
    pub ref_name: String,
    pub commit_oid: String,
    pub tree_oid: String,
    /// `HEAD` at capture time; `None` when the branch was unborn.
    pub parent_oid: Option<String>,
    pub label: String,
    pub created_ms: u64,
    /// Canonical path of the checkout the checkpoint was taken from.
    pub worktree_path: String,
}

/// Result of restoring a worktree checkpoint, paired with the automatic pre-restore safety
/// checkpoint captured before the working tree was modified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreCheckpointResult {
    /// The checkpoint whose tree was restored onto the checkout.
    #[serde(flatten)]
    pub restored: WorktreeCheckpoint,
    /// Automatic pre-restore safety snapshot (`auto-pre-restore:<id>`) allowing the restore itself
    /// to be undone.
    pub safety_checkpoint: WorktreeCheckpoint,
}

/// Returns true when `label` identifies an automatic per-turn checkpoint (`turn:...`).
pub fn is_auto_turn_checkpoint_label(label: &str) -> bool {
    label.starts_with(AUTO_TURN_LABEL_PREFIX)
}

/// Returns true when `label` identifies an automatic pre-restore safety checkpoint.
pub fn is_auto_pre_restore_checkpoint_label(label: &str) -> bool {
    label.starts_with(AUTO_PRE_RESTORE_LABEL_PREFIX)
}

/// Normalizes a turn label under [`AUTO_TURN_LABEL_PREFIX`] while redacting secrets/control chars.
pub fn format_auto_turn_label(turn_label: &str) -> String {
    let trimmed = turn_label.trim();
    let suffix_raw = trimmed
        .strip_prefix(AUTO_TURN_LABEL_PREFIX)
        .unwrap_or(trimmed)
        .trim();
    let sanitized = if suffix_raw.is_empty() {
        "auto".to_string()
    } else {
        sanitize_label(suffix_raw)
    };
    let max_suffix = MAX_LABEL_CHARS.saturating_sub(AUTO_TURN_LABEL_PREFIX.chars().count());
    let bounded: String = sanitized.chars().take(max_suffix).collect();
    let final_suffix = bounded.trim();
    if final_suffix.is_empty() {
        format!("{AUTO_TURN_LABEL_PREFIX}auto")
    } else {
        format!("{AUTO_TURN_LABEL_PREFIX}{final_suffix}")
    }
}

fn system_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn snapshot_working_tree(root: &Path) -> Result<(String, Option<String>), WorktreeError> {
    let index = TempIndex::new().map_err(|error| ipc_to_worktree("temporary index", error))?;
    let parent = head_commit(root)?;
    if index.seed_from_git_index(root) {
        // Warm stat-cache path: `add -A` only hashes files whose stat metadata differs from the
        // copied `.git/index`. Fall back to `read-tree HEAD` if the copied index cannot be used
        // (for example, split-index repositories).
        if index_run(&index, root, &["add", "-A", "--", "."]).is_err() {
            let _ = std::fs::remove_file(&index.path);
            if parent.is_some() {
                index_run(&index, root, &["read-tree", "HEAD"])?;
            }
            index_run(&index, root, &["add", "-A", "--", "."])?;
        }
    } else {
        if parent.is_some() {
            // Tracked files that also match `.gitignore` stay in the snapshot only when the index
            // starts from HEAD; `add -A` then records every modification and deletion.
            index_run(&index, root, &["read-tree", "HEAD"])?;
        }
        index_run(&index, root, &["add", "-A", "--", "."])?;
    }
    let tree_oid = index_run(&index, root, &["write-tree"])?.trim().to_string();
    if !is_tree_oid(&tree_oid) {
        return Err(WorktreeError::ParseError(
            "git write-tree did not return a tree id".into(),
        ));
    }
    Ok((tree_oid, parent))
}

fn commit_and_anchor_tree(
    root: &Path,
    worktree_key: &str,
    tree_oid: String,
    parent: Option<String>,
    label: String,
    now_ms: u64,
) -> Result<WorktreeCheckpoint, WorktreeError> {
    let index = TempIndex::new().map_err(|error| ipc_to_worktree("temporary index", error))?;
    let subject = format!("{SUBJECT_PREFIX}{label}");
    let trailers = format!("{WORKTREE_TRAILER}{worktree_key}\n{CREATED_TRAILER}{now_ms}");
    let identity_name = format!("user.name={CHECKPOINT_IDENT_NAME}");
    let identity_email = format!("user.email={CHECKPOINT_IDENT_EMAIL}");
    let mut args: Vec<&str> = vec![
        "-c",
        identity_name.as_str(),
        "-c",
        identity_email.as_str(),
        "commit-tree",
        "--no-gpg-sign",
        tree_oid.as_str(),
    ];
    if let Some(parent) = parent.as_deref() {
        args.extend(["-p", parent]);
    }
    args.extend(["-m", subject.as_str(), "-m", trailers.as_str()]);
    let commit_oid = index_run(&index, root, &args)?.trim().to_string();
    if !is_tree_oid(&commit_oid) {
        return Err(WorktreeError::ParseError(
            "git commit-tree did not return a commit id".into(),
        ));
    }

    let id = format!("{now_ms}-{:08x}", rand::random::<u32>());
    let ref_name = format!("{CHECKPOINT_REF_PREFIX}{id}");
    validate_checkpoint_ref(&ref_name)?;
    // An all-zero old value makes the update fail instead of overwriting an existing ref.
    let must_not_exist = "0".repeat(commit_oid.len());
    run_git(
        root,
        &[
            "update-ref",
            "-m",
            "ferryx checkpoint",
            ref_name.as_str(),
            commit_oid.as_str(),
            must_not_exist.as_str(),
        ],
    )?;

    Ok(WorktreeCheckpoint {
        id,
        ref_name,
        commit_oid,
        tree_oid,
        parent_oid: parent,
        label,
        created_ms: now_ms,
        worktree_path: worktree_key.to_string(),
    })
}

/// Captures `worktree_path` (which must be the top level of a git checkout) into a new anchored
/// checkpoint. The real index is never written.
pub fn create_checkpoint(
    worktree_path: &Path,
    label: &str,
    now_ms: u64,
) -> Result<WorktreeCheckpoint, WorktreeError> {
    let root = checkout_root(worktree_path)?;
    let worktree_key = worktree_key(&root)?;
    let label = sanitize_label(label);
    let (tree_oid, parent) = snapshot_working_tree(&root)?;
    commit_and_anchor_tree(&root, &worktree_key, tree_oid, parent, label, now_ms)
}

/// Captures an automatic per-turn checkpoint for `worktree_path` using [`AUTO_TURN_LABEL_PREFIX`],
/// pruning older automatic turn checkpoints beyond [`DEFAULT_AUTO_CHECKPOINT_MAX_KEEP`].
///
/// Skips cleanly (`Ok(None)`) when:
/// - `worktree_path` is not an existing git worktree checkout root, or
/// - the current working tree OID already matches the most recent checkpoint for this worktree
///   (deduplicating repeated clean or unchanged turns without creating redundant refs).
///
/// The first turn on a clean checkout (`HEAD`) is still captured once so that the turn can be
/// rewound after the agent edits files; subsequent unchanged turns on `HEAD` deduplicate cleanly.
pub fn create_auto_turn_checkpoint(
    worktree_path: &Path,
    turn_label: &str,
    now_ms: u64,
) -> Result<Option<WorktreeCheckpoint>, WorktreeError> {
    create_auto_turn_checkpoint_with_retention(
        worktree_path,
        turn_label,
        now_ms,
        DEFAULT_AUTO_CHECKPOINT_MAX_KEEP,
    )
}

/// [`create_auto_turn_checkpoint`] with an explicit retention limit `max_keep`.
pub fn create_auto_turn_checkpoint_with_retention(
    worktree_path: &Path,
    turn_label: &str,
    now_ms: u64,
    max_keep: usize,
) -> Result<Option<WorktreeCheckpoint>, WorktreeError> {
    let root = match checkout_root(worktree_path) {
        Ok(root) => root,
        Err(
            WorktreeError::NotAGitRepository { .. }
            | WorktreeError::WorktreeNotFound { .. }
            | WorktreeError::PathOutsideWorkspace { .. }
            | WorktreeError::InvalidPath { .. },
        ) => return Ok(None),
        Err(error) => return Err(error),
    };
    if max_keep == 0 {
        let _ = prune_auto_checkpoints(&root, 0)?;
        return Ok(None);
    }
    let key = worktree_key(&root)?;
    let (tree_oid, parent) = snapshot_working_tree(&root)?;
    let existing = list_checkpoints(&root, Some(&root))?;
    if existing
        .first()
        .is_some_and(|latest| latest.tree_oid == tree_oid)
    {
        return Ok(None);
    }
    let label = format_auto_turn_label(turn_label);
    let created = commit_and_anchor_tree(&root, &key, tree_oid, parent, label, now_ms)?;
    let _ = prune_auto_checkpoints(&root, max_keep)?;
    Ok(Some(created))
}

/// Prunes older automatic turn checkpoints (`turn:...`) for `worktree_path`, keeping the newest
/// `max_keep`. User-created checkpoints and `auto-pre-restore:` safety snapshots are never deleted.
/// Returns the checkpoints that were deleted, or an empty list if `worktree_path` is not a git
/// worktree.
pub fn prune_auto_checkpoints(
    worktree_path: &Path,
    max_keep: usize,
) -> Result<Vec<WorktreeCheckpoint>, WorktreeError> {
    let root = match checkout_root(worktree_path) {
        Ok(root) => root,
        Err(
            WorktreeError::NotAGitRepository { .. }
            | WorktreeError::WorktreeNotFound { .. }
            | WorktreeError::PathOutsideWorkspace { .. }
            | WorktreeError::InvalidPath { .. },
        ) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let checkpoints = list_checkpoints(&root, Some(&root))?;
    let mut kept = 0usize;
    let mut pruned = Vec::new();
    for checkpoint in checkpoints {
        if !is_auto_turn_checkpoint_label(&checkpoint.label) {
            continue;
        }
        if kept < max_keep {
            kept += 1;
            continue;
        }
        delete_checkpoint(&root, &checkpoint.ref_name)?;
        pruned.push(checkpoint);
    }
    Ok(pruned)
}

/// Lists the repository's checkpoints, newest first. With `worktree_path`, only checkpoints taken
/// from that checkout are returned.
pub fn list_checkpoints(
    repo: &Path,
    worktree_path: Option<&Path>,
) -> Result<Vec<WorktreeCheckpoint>, WorktreeError> {
    let filter = match worktree_path {
        Some(path) => Some(worktree_key(&checkout_root(path)?)?),
        None => None,
    };
    let output = run_git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(tree)%00%(parent)%00%(contents)%01",
            CHECKPOINT_REF_PREFIX,
        ],
    )?;
    let mut checkpoints: Vec<WorktreeCheckpoint> = output
        .split('\u{1}')
        .filter_map(parse_checkpoint_record)
        .filter(|checkpoint| {
            filter
                .as_deref()
                .is_none_or(|key| checkpoint.worktree_path == key)
        })
        .collect();
    checkpoints.sort_by(|a, b| {
        b.created_ms
            .cmp(&a.created_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(checkpoints)
}

/// Puts `worktree_path` back to the checkpoint's tree after automatically capturing a pre-restore
/// safety checkpoint (`auto-pre-restore:<id>`) so the restore itself is always reversible.
///
/// Files the checkpoint has are restored byte-for-byte, non-ignored files it does not have are
/// deleted. Ignored files, `.git` and the real index are left exactly as they were. Only refs
/// under [`CHECKPOINT_REF_PREFIX`] that were taken from this same checkout are accepted.
pub fn restore_checkpoint_with_safety(
    worktree_path: &Path,
    ref_name: &str,
    now_ms: u64,
) -> Result<RestoreCheckpointResult, WorktreeError> {
    validate_checkpoint_ref(ref_name)?;
    let root = checkout_root(worktree_path)?;
    let key = worktree_key(&root)?;
    let checkpoint = load_checkpoint_ref(&root, ref_name)?;
    if checkpoint.worktree_path != key {
        return Err(WorktreeError::InvalidNamespace {
            reason: format!("checkpoint '{ref_name}' was taken from a different checkout"),
        });
    }
    let tree_oid = checkpoint.tree_oid.clone();
    if !is_tree_oid(&tree_oid) {
        return Err(WorktreeError::ParseError(format!(
            "checkpoint '{ref_name}' has no valid tree"
        )));
    }

    // Capture a pre-restore safety snapshot before touching any file on disk.
    // `checkpoint.id` was validated by `validate_checkpoint_ref` (digits + `-` + 8 hex),
    // so building the exact label directly avoids PIN redaction mangling 6-digit substrings.
    let (pre_tree_oid, pre_parent) = snapshot_working_tree(&root)?;
    let safety_label = format!("{AUTO_PRE_RESTORE_LABEL_PREFIX}{}", checkpoint.id);
    let safety_checkpoint =
        commit_and_anchor_tree(&root, &key, pre_tree_oid, pre_parent, safety_label, now_ms)?;

    let index = TempIndex::new().map_err(|error| ipc_to_worktree("temporary index", error))?;
    if !try_selective_restore(&index, &root, &tree_oid)? {
        let _ = std::fs::remove_file(&index.path);
        full_restore(&index, &root, &tree_oid)?;
    }
    Ok(RestoreCheckpointResult {
        restored: checkpoint,
        safety_checkpoint,
    })
}

/// Convenience wrapper around [`restore_checkpoint_with_safety`] using the system clock and
/// returning the restored checkpoint metadata.
pub fn restore_checkpoint(
    worktree_path: &Path,
    ref_name: &str,
) -> Result<WorktreeCheckpoint, WorktreeError> {
    restore_checkpoint_with_safety(worktree_path, ref_name, system_now_ms())
        .map(|result| result.restored)
}

fn load_checkpoint_ref(root: &Path, ref_name: &str) -> Result<WorktreeCheckpoint, WorktreeError> {
    let output = run_git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(tree)%00%(parent)%00%(contents)%01",
            ref_name,
        ],
    )?;
    output
        .split('\u{1}')
        .filter_map(parse_checkpoint_record)
        .find(|checkpoint| checkpoint.ref_name == ref_name)
        .ok_or_else(|| WorktreeError::InvalidNamespace {
            reason: format!("checkpoint '{ref_name}' does not exist"),
        })
}

/// Selective restore via a stat-cached copy of `.git/index`: diffs working tree vs index
/// (`diff-files`), index vs target checkpoint tree (`diff-index --cached`), and untracked files
/// (`ls-files -o`), then removes only paths absent from the target tree and checks out only
/// changed/missing paths via `checkout-index -f -z --stdin`.
///
/// Unchanged tracked files are never rewritten, keeping `.git/index`'s stat cache warm.
/// Returns `Ok(false)` when the repo has no usable `.git/index` or contains unmerged/exotic
/// entries so the caller can fall back to [`full_restore`].
fn try_selective_restore(
    index: &TempIndex,
    root: &Path,
    tree_oid: &str,
) -> Result<bool, WorktreeError> {
    if !index.seed_from_git_index(root) {
        return Ok(false);
    }
    let Ok(diff_index_out) = index_run(
        index,
        root,
        &[
            "diff-index",
            "--cached",
            "--no-renames",
            "--name-status",
            "-z",
            tree_oid,
        ],
    ) else {
        return Ok(false);
    };

    let mut added_in_index: HashSet<&str> = HashSet::new();
    let mut deleted_in_index: HashSet<&str> = HashSet::new();
    let mut to_checkout: BTreeSet<&str> = BTreeSet::new();

    let mut tokens = diff_index_out.split('\0').filter(|entry| !entry.is_empty());
    while let Some(status) = tokens.next() {
        let Some(path) = tokens.next() else {
            return Ok(false);
        };
        match status.as_bytes().first().copied() {
            // In index I, absent from checkpoint tree T -> remove from working tree.
            Some(b'A') => {
                added_in_index.insert(path);
            }
            // In checkpoint tree T, absent from index I -> check out from T.
            Some(b'D') => {
                deleted_in_index.insert(path);
                to_checkout.insert(path);
            }
            // Present in both T and I with different content/mode/type -> check out from T.
            Some(b'M' | b'T') => {
                to_checkout.insert(path);
            }
            // Unmerged (`U`) or unexpected status -> fall back to full restore.
            _ => return Ok(false),
        }
    }

    let Ok(diff_files_out) = index_run(index, root, &["diff-files", "--name-only", "-z"]) else {
        return Ok(false);
    };
    for path in diff_files_out.split('\0').filter(|entry| !entry.is_empty()) {
        if !added_in_index.contains(path) {
            to_checkout.insert(path);
        }
    }

    let Ok(untracked_out) = index_run(
        index,
        root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ) else {
        return Ok(false);
    };

    let mut to_remove: Vec<&str> = added_in_index.iter().copied().collect();
    for path in untracked_out.split('\0').filter(|entry| !entry.is_empty()) {
        if !deleted_in_index.contains(path) && !added_in_index.contains(path) {
            to_remove.push(path);
        }
    }
    remove_extra_paths(root, &to_remove)?;

    if !to_checkout.is_empty() {
        index_run(index, root, &["read-tree", tree_oid])?;
        let mut stdin_bytes = Vec::new();
        for path in &to_checkout {
            stdin_bytes.extend_from_slice(path.as_bytes());
            stdin_bytes.push(0);
        }
        index_run_with_stdin(
            index,
            root,
            &["checkout-index", "-f", "-z", "--stdin"],
            &stdin_bytes,
        )?;
    }

    Ok(true)
}

fn full_restore(index: &TempIndex, root: &Path, tree_oid: &str) -> Result<(), WorktreeError> {
    index_run(index, root, &["read-tree", tree_oid])?;
    let in_tree_entries = split_z(&index_run(
        index,
        root,
        &["ls-tree", "-r", "--name-only", "-z", tree_oid],
    )?);
    let in_tree: HashSet<&str> = in_tree_entries.iter().map(String::as_str).collect();
    let present = split_z(&index_run(
        index,
        root,
        &["ls-files", "-co", "--exclude-standard", "-z"],
    )?);

    let to_remove: Vec<&str> = present
        .iter()
        .map(String::as_str)
        .filter(|relative| !in_tree.contains(*relative))
        .collect();
    remove_extra_paths(root, &to_remove)?;
    index_run(index, root, &["checkout-index", "-a", "-f"])?;
    Ok(())
}

fn remove_extra_paths(root: &Path, relatives: &[&str]) -> Result<(), WorktreeError> {
    let mut remove_errors = Vec::new();
    for &relative in relatives {
        if relative.ends_with('/') {
            continue;
        }
        let Some(path) = jailed_join(root, relative) else {
            continue;
        };
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                remove_errors.push(format!("{relative}: {error}"));
            }
            continue;
        }
        prune_empty_parents(root, path.parent());
    }
    if !remove_errors.is_empty() {
        return Err(WorktreeError::Io(std::io::Error::other(format!(
            "checkpoint restore incomplete: could not remove {}",
            remove_errors.join("; ")
        ))));
    }
    Ok(())
}

/// Deletes one checkpoint ref; an already-absent ref is not an error. Objects become
/// unreachable and are collected by the next `git gc` past its prune window.
pub fn delete_checkpoint(repo: &Path, ref_name: &str) -> Result<(), WorktreeError> {
    validate_checkpoint_ref(ref_name)?;
    match run_git(repo, &["rev-parse", "--verify", "--quiet", ref_name]) {
        Ok(_) => run_git(repo, &["update-ref", "-d", ref_name]).map(|_| ()),
        Err(WorktreeError::GitError { code: Some(1), .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Accepts exactly `refs/ferryx/checkpoints/<digits>-<8 lowercase hex>`; anything else, including
/// option-like or traversal values, never reaches a git argv.
pub fn validate_checkpoint_ref(ref_name: &str) -> Result<(), WorktreeError> {
    let invalid = || WorktreeError::InvalidNamespace {
        reason: format!("'{ref_name}' is not a Ferryx checkpoint ref"),
    };
    if ref_name.is_empty() || ref_name.starts_with('-') || ref_name.chars().any(char::is_control) {
        return Err(invalid());
    }
    let id = ref_name
        .strip_prefix(CHECKPOINT_REF_PREFIX)
        .ok_or_else(invalid)?;
    let (stamp, suffix) = id.split_once('-').ok_or_else(invalid)?;
    let stamp_ok =
        !stamp.is_empty() && stamp.len() <= 20 && stamp.bytes().all(|b| b.is_ascii_digit());
    let suffix_ok = suffix.len() == 8
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if stamp_ok && suffix_ok {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Single-line, bounded label with secrets and invisible characters removed.
pub fn sanitize_label(raw: &str) -> String {
    let visible: String = raw
        .chars()
        .map(|ch| if is_hidden_char(ch) { ' ' } else { ch })
        .collect();
    let mut words = Vec::new();
    let mut redact_next = false;
    for word in visible.split_whitespace() {
        if redact_next {
            redact_next = false;
            words.push("[redacted]".to_string());
            continue;
        }
        if word.eq_ignore_ascii_case("bearer") {
            redact_next = true;
            words.push(word.to_string());
            continue;
        }
        words.push(redact_word(word));
    }
    let joined = words.join(" ");
    let bounded: String = joined.chars().take(MAX_LABEL_CHARS).collect();
    let trimmed = bounded.trim();
    if trimmed.is_empty() {
        DEFAULT_LABEL.to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_hidden_char(ch: char) -> bool {
    let code = ch as u32;
    code <= 0x1f
        || (0x7f..=0x9f).contains(&code)
        || matches!(ch, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn redact_word(word: &str) -> String {
    let mut word = word.to_string();
    if let Some(scheme_end) = word.find("://") {
        let rest_start = scheme_end + 3;
        let authority_end = word[rest_start..]
            .find(['/', '?', '#'])
            .map_or(word.len(), |offset| rest_start + offset);
        if let Some(at) = word[rest_start..authority_end].rfind('@') {
            word.replace_range(rest_start..rest_start + at + 1, "");
        }
        if let Some(cut) = word[rest_start..].find(['?', '#']) {
            word.truncate(rest_start + cut);
        }
    }
    redact_pins(&word)
}

/// Replaces every standalone run of exactly six ASCII digits (a pairing PIN shape).
fn redact_pins(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::with_capacity(word.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_ascii_digit() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
            if index - start == 6 {
                out.push_str("[redacted]");
            } else {
                out.extend(&chars[start..index]);
            }
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

fn parse_checkpoint_record(record: &str) -> Option<WorktreeCheckpoint> {
    let record = record.trim_start_matches(['\n', '\r']);
    if record.is_empty() {
        return None;
    }
    let mut fields = record.splitn(5, '\0');
    let ref_name = fields.next()?.to_string();
    let commit_oid = fields.next()?.trim().to_string();
    let tree_oid = fields.next()?.trim().to_string();
    let parent = fields
        .next()?
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string();
    let contents = fields.next().unwrap_or_default();
    validate_checkpoint_ref(&ref_name).ok()?;
    let id = ref_name.strip_prefix(CHECKPOINT_REF_PREFIX)?.to_string();
    let mut lines = contents.lines();
    let subject = lines.next().unwrap_or_default();
    let label = subject
        .strip_prefix(SUBJECT_PREFIX)
        .unwrap_or(subject)
        .to_string();
    let mut worktree_path = String::new();
    let mut created_ms = id.split('-').next().and_then(|stamp| stamp.parse().ok())?;
    for line in lines {
        if let Some(value) = line.strip_prefix(WORKTREE_TRAILER) {
            worktree_path = value.trim_end().to_string();
        } else if let Some(value) = line.strip_prefix(CREATED_TRAILER) {
            if let Ok(parsed) = value.trim().parse() {
                created_ms = parsed;
            }
        }
    }
    Some(WorktreeCheckpoint {
        id,
        ref_name,
        commit_oid,
        tree_oid,
        parent_oid: (!parent.is_empty()).then_some(parent),
        label,
        created_ms,
        worktree_path,
    })
}

/// The canonical top level of the checkout at `path`; a sub-directory, a bare repository or a
/// path git places elsewhere is refused, so a checkpoint never spans more than one checkout.
fn checkout_root(path: &Path) -> Result<PathBuf, WorktreeError> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(WorktreeError::InvalidPath {
            path: path.to_path_buf(),
            reason: "checkpoint path must be absolute without '..'".into(),
        });
    }
    let canonical = std::fs::canonicalize(path).map_err(|_| WorktreeError::WorktreeNotFound {
        path: path.to_path_buf(),
    })?;
    let top = run_git(&canonical, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        WorktreeError::NotAGitRepository {
            path: path.to_path_buf(),
        }
    })?;
    let top = std::fs::canonicalize(top.trim()).map_err(|_| WorktreeError::NotAGitRepository {
        path: path.to_path_buf(),
    })?;
    if top != canonical {
        return Err(WorktreeError::PathOutsideWorkspace {
            path: path.to_path_buf(),
            root: top,
        });
    }
    Ok(canonical)
}

fn worktree_key(root: &Path) -> Result<String, WorktreeError> {
    let text = root.to_str().ok_or_else(|| WorktreeError::InvalidPath {
        path: root.to_path_buf(),
        reason: "checkpoint path is not valid UTF-8".into(),
    })?;
    let key = strip_verbatim_prefix(text);
    if key.chars().any(char::is_control) {
        return Err(WorktreeError::InvalidPath {
            path: root.to_path_buf(),
            reason: "checkpoint path cannot contain control characters".into(),
        });
    }
    Ok(key)
}

fn head_commit(root: &Path) -> Result<Option<String>, WorktreeError> {
    match run_git(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) {
        Ok(oid) => Ok(Some(oid.trim().to_string())),
        // Unborn branch: `--verify --quiet` exits 1 with no output.
        Err(WorktreeError::GitError { code: Some(1), .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

fn index_run(index: &TempIndex, root: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    index
        .run(root, args)
        .map_err(|error| ipc_to_worktree(&args.join(" "), error))
}

fn index_run_with_stdin(
    index: &TempIndex,
    root: &Path,
    args: &[&str],
    stdin_bytes: &[u8],
) -> Result<String, WorktreeError> {
    index
        .run_with_stdin(root, args, stdin_bytes)
        .map_err(|error| ipc_to_worktree(&args.join(" "), error))
}

fn ipc_to_worktree(command: &str, error: ferryx_foundation::ipc_error::IpcError) -> WorktreeError {
    WorktreeError::GitError {
        command: format!("git {command}"),
        stderr: error.message,
        stdout: String::new(),
        code: None,
    }
}

fn split_z(output: &str) -> Vec<String> {
    output
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

fn jailed_join(root: &Path, relative: &str) -> Option<PathBuf> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return None;
    }
    let mut components = candidate.components().peekable();
    components.peek()?;
    if components.any(|component| {
        !matches!(component, Component::Normal(_))
            || component.as_os_str().eq_ignore_ascii_case(".git")
    }) {
        return None;
    }
    Some(root.join(candidate))
}

/// Removes directories left empty by a delete, never `root` itself or anything outside it.
fn prune_empty_parents(root: &Path, mut dir: Option<&Path>) {
    while let Some(current) = dir {
        if current == root || !current.starts_with(root) {
            break;
        }
        if std::fs::remove_dir(current).is_err() {
            break;
        }
        dir = current.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::setup_test_repo;
    use crate::CreateWorktreeOptions;
    use std::fs;

    fn real_index(root: &Path) -> PathBuf {
        let raw = run_git(root, &["rev-parse", "--git-path", "index"]).unwrap();
        let path = PathBuf::from(raw.trim());
        if path.is_absolute() {
            path
        } else {
            root.join(path)
        }
    }

    #[test]
    fn checkpoint_anchors_a_commit_under_the_ref_namespace_without_touching_the_index() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        fs::write(root.join("README.md"), "# staged edit\n").unwrap();
        run_git(&root, &["add", "README.md"]).unwrap();
        fs::write(root.join("README.md"), "# unstaged edit on top\n").unwrap();
        fs::write(root.join("untracked.txt"), "new file\n").unwrap();
        let index_before = fs::read(real_index(&root)).unwrap();
        let head_before = run_git(&root, &["rev-parse", "HEAD"]).unwrap();

        let checkpoint =
            create_checkpoint(&root, "before refactor\nsecond line", 1_765_000_000_000).unwrap();

        assert!(checkpoint.ref_name.starts_with(CHECKPOINT_REF_PREFIX));
        assert_eq!(checkpoint.label, "before refactor second line");
        assert_eq!(checkpoint.parent_oid.as_deref(), Some(head_before.trim()));
        assert_eq!(
            fs::read(real_index(&root)).unwrap(),
            index_before,
            "the live staged index must stay byte-identical"
        );
        assert_eq!(run_git(&root, &["rev-parse", "HEAD"]).unwrap(), head_before);
        let kind = run_git(&root, &["cat-file", "-t", &checkpoint.ref_name]).unwrap();
        assert_eq!(kind.trim(), "commit");
        let untracked = run_git(
            &root,
            &["show", &format!("{}:untracked.txt", checkpoint.commit_oid)],
        )
        .unwrap();
        assert_eq!(untracked, "new file\n");
        let readme = run_git(
            &root,
            &["show", &format!("{}:README.md", checkpoint.commit_oid)],
        )
        .unwrap();
        assert_eq!(readme, "# unstaged edit on top\n");
        // The staged-but-not-committed state is still staged.
        let staged = run_git(&root, &["diff", "--cached", "--name-only"]).unwrap();
        assert_eq!(staged.trim(), "README.md");

        let listed = list_checkpoints(&root, Some(&root)).unwrap();
        assert_eq!(listed, vec![checkpoint]);
    }

    #[test]
    fn checkpoint_survives_gc_and_restores_tracked_and_untracked_state() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        fs::write(root.join("README.md"), "# checkpointed\n").unwrap();
        fs::create_dir_all(root.join("notes/deep")).unwrap();
        fs::write(root.join("notes/deep/only-in-checkpoint.txt"), "keep me\n").unwrap();
        let checkpoint = create_checkpoint(&root, "gc", 1_765_000_000_001).unwrap();

        // Make everything unreachable except through the checkpoint ref, then collect.
        fs::write(root.join("README.md"), "# later edit\n").unwrap();
        fs::remove_dir_all(root.join("notes")).unwrap();
        fs::write(root.join("created-after.txt"), "drop me\n").unwrap();
        run_git(&root, &["reflog", "expire", "--expire=now", "--all"]).unwrap();
        run_git(&root, &["gc", "--prune=now", "--quiet"]).unwrap();
        run_git(
            &root,
            &[
                "cat-file",
                "-e",
                &format!("{}^{{commit}}", checkpoint.commit_oid),
            ],
        )
        .unwrap();

        let index_before = fs::read(real_index(&root)).unwrap();
        let restored = restore_checkpoint(&root, &checkpoint.ref_name).unwrap();
        assert_eq!(restored.commit_oid, checkpoint.commit_oid);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "# checkpointed\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("notes/deep/only-in-checkpoint.txt")).unwrap(),
            "keep me\n"
        );
        assert!(!root.join("created-after.txt").exists());
        assert_eq!(fs::read(real_index(&root)).unwrap(), index_before);
    }

    #[test]
    fn unborn_branch_checkpoint_has_no_parent() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        run_git(&root, &["init"]).unwrap();
        fs::write(root.join("first.txt"), "draft\n").unwrap();
        let checkpoint = create_checkpoint(&root, "", 1_765_000_000_002).unwrap();
        assert_eq!(checkpoint.parent_oid, None);
        assert_eq!(checkpoint.label, "checkpoint");
        let parents = run_git(
            &root,
            &["rev-list", "--parents", "-n", "1", &checkpoint.commit_oid],
        )
        .unwrap();
        assert_eq!(parents.trim(), checkpoint.commit_oid);
        fs::write(root.join("first.txt"), "changed\n").unwrap();
        restore_checkpoint(&root, &checkpoint.ref_name).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("first.txt")).unwrap(),
            "draft\n"
        );
    }

    #[test]
    fn restore_and_delete_refuse_refs_outside_the_checkpoint_namespace() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        for bad in [
            "refs/heads/main",
            "HEAD",
            "--force",
            "refs/ferryx/checkpoints/../heads/main",
            "refs/ferryx/checkpoints/1-ABCDEF12",
            "refs/ferryx/checkpoints/1-abc",
            "refs/ferryx/retired/1-abcdef12",
            "refs/ferryx/checkpoints/1-abcdef12\n",
        ] {
            assert!(
                matches!(
                    restore_checkpoint(&root, bad),
                    Err(WorktreeError::InvalidNamespace { .. })
                ),
                "{bad:?}"
            );
            assert!(delete_checkpoint(&root, bad).is_err(), "{bad:?}");
        }
        // A well-formed but missing ref is refused by restore and a no-op for delete.
        let missing = "refs/ferryx/checkpoints/1-abcdef12";
        assert!(restore_checkpoint(&root, missing).is_err());
        delete_checkpoint(&root, missing).unwrap();
    }

    #[test]
    fn checkpoints_are_scoped_to_their_checkout_and_deletable() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        let path = manager.worktree_path_for("ws-cp", "task").unwrap();
        let worktree = manager
            .create_worktree(CreateWorktreeOptions::new("ws-cp", "task", &path))
            .unwrap();
        let primary = create_checkpoint(&root, "primary", 10).unwrap();
        let linked = create_checkpoint(&worktree.path, "linked", 20).unwrap();

        assert_eq!(
            list_checkpoints(&root, Some(&root)).unwrap(),
            vec![primary.clone()]
        );
        assert_eq!(
            list_checkpoints(&root, Some(&worktree.path)).unwrap(),
            vec![linked.clone()]
        );
        assert_eq!(list_checkpoints(&root, None).unwrap().len(), 2);
        assert!(matches!(
            restore_checkpoint(&worktree.path, &primary.ref_name),
            Err(WorktreeError::InvalidNamespace { .. })
        ));
        // A sub-directory is not a checkout root.
        fs::create_dir_all(root.join("sub")).unwrap();
        assert!(create_checkpoint(&root.join("sub"), "x", 1).is_err());

        delete_checkpoint(&root, &linked.ref_name).unwrap();
        assert!(list_checkpoints(&root, Some(&worktree.path))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn labels_are_single_line_bounded_and_redacted() {
        assert_eq!(sanitize_label("  a\u{202e}b\tc\u{2028}d  "), "a b c d");
        assert_eq!(
            sanitize_label("see https://user:pw@example.com/x?token=abc#frag now"),
            "see https://example.com/x now"
        );
        assert_eq!(
            sanitize_label("Bearer abc.def pin 123456 id 1234567"),
            "Bearer [redacted] pin [redacted] id 1234567"
        );
        assert_eq!(
            sanitize_label(&"x".repeat(500)).chars().count(),
            MAX_LABEL_CHARS
        );
        assert_eq!(sanitize_label("\u{7}\u{85}"), "checkpoint");
    }

    #[test]
    fn selective_restore_preserves_unchanged_files_and_handles_spaces_deletions_and_symlinks() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        fs::write(root.join("untouched.txt"), "stable content\n").unwrap();
        fs::create_dir_all(root.join("dir with spaces")).unwrap();
        fs::write(
            root.join("dir with spaces/file 'one'.txt"),
            "spaced original\n",
        )
        .unwrap();
        fs::write(root.join("to_delete.txt"), "will be deleted later\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("untouched.txt", root.join("link.txt")).unwrap();
        run_git(&root, &["add", "-A"]).unwrap();
        run_git(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "seed files",
            ],
        )
        .unwrap();

        fs::write(root.join("untracked_in_cp.txt"), "kept in cp\n").unwrap();
        let cp = create_checkpoint(&root, "selective-parity", 1_765_000_000_100).unwrap();

        #[cfg(unix)]
        let untouched_ino_before = {
            use std::os::unix::fs::MetadataExt as _;
            fs::symlink_metadata(root.join("untouched.txt"))
                .unwrap()
                .ino()
        };

        // Mutate tracked, spaced, deleted, symlink, newly staged, and newly untracked files.
        fs::write(
            root.join("dir with spaces/file 'one'.txt"),
            "spaced modified\n",
        )
        .unwrap();
        fs::remove_file(root.join("to_delete.txt")).unwrap();
        fs::write(root.join("untracked_in_cp.txt"), "overwritten\n").unwrap();
        fs::create_dir_all(root.join("ephemeral/nested")).unwrap();
        fs::write(root.join("ephemeral/nested/drop.txt"), "remove me\n").unwrap();
        fs::write(root.join("staged_after.txt"), "staged after cp\n").unwrap();
        run_git(&root, &["add", "staged_after.txt"]).unwrap();
        #[cfg(unix)]
        {
            fs::remove_file(root.join("link.txt")).unwrap();
            fs::write(root.join("link.txt"), "regular file now\n").unwrap();
        }

        let index_before = fs::read(real_index(&root)).unwrap();
        restore_checkpoint(&root, &cp.ref_name).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("untouched.txt")).unwrap(),
            "stable content\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let untouched_ino_after = fs::symlink_metadata(root.join("untouched.txt"))
                .unwrap()
                .ino();
            assert_eq!(
                untouched_ino_after, untouched_ino_before,
                "selective restore must not rewrite unchanged tracked files"
            );
            assert!(fs::symlink_metadata(root.join("link.txt"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                fs::read_link(root.join("link.txt")).unwrap(),
                PathBuf::from("untouched.txt")
            );
        }
        assert_eq!(
            fs::read_to_string(root.join("dir with spaces/file 'one'.txt")).unwrap(),
            "spaced original\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("to_delete.txt")).unwrap(),
            "will be deleted later\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("untracked_in_cp.txt")).unwrap(),
            "kept in cp\n"
        );
        assert!(!root.join("ephemeral/nested/drop.txt").exists());
        assert!(!root.join("ephemeral").exists());
        assert!(!root.join("staged_after.txt").exists());
        assert_eq!(
            fs::read(real_index(&root)).unwrap(),
            index_before,
            "real .git/index must remain byte-identical after selective restore"
        );
    }

    #[test]
    fn checkpoint_create_and_restore_succeed_with_concurrent_index_lock_and_missing_index() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        let lock_path = real_index(&root).with_extension("lock");
        fs::write(&lock_path, b"simulated concurrent git lock").unwrap();

        fs::write(root.join("README.md"), "# locked index edit\n").unwrap();
        let cp = create_checkpoint(&root, "under-lock", 1_765_000_000_200).unwrap();
        fs::write(root.join("README.md"), "# mutated\n").unwrap();
        restore_checkpoint(&root, &cp.ref_name).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "# locked index edit\n"
        );
        fs::remove_file(&lock_path).unwrap();

        // Missing real index must fall back cleanly to full restore.
        fs::remove_file(real_index(&root)).unwrap();
        fs::write(root.join("README.md"), "# mutated without index\n").unwrap();
        restore_checkpoint(&root, &cp.ref_name).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "# locked index edit\n"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_checkpoint_create_and_restore() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        for pkg in 0..10 {
            let dir = root.join(format!("pkg-{pkg:02}"));
            fs::create_dir_all(&dir).unwrap();
            for i in 0..200 {
                fs::write(
                    dir.join(format!("file-{i:04}.txt")),
                    format!("package {pkg} file {i}\n"),
                )
                .unwrap();
            }
        }
        run_git(&root, &["add", "-A"]).unwrap();
        run_git(
            &root,
            &[
                "-c",
                "user.name=Bench",
                "-c",
                "user.email=bench@example.com",
                "commit",
                "-m",
                "seed 2000 files",
            ],
        )
        .unwrap();

        fs::write(root.join("pkg-00/file-0001.txt"), "edited 1\n").unwrap();
        fs::write(root.join("pkg-05/file-0010.txt"), "edited 2\n").unwrap();
        fs::write(root.join("untracked-bench.txt"), "untracked\n").unwrap();

        let t0 = std::time::Instant::now();
        let cp = create_checkpoint(&root, "bench", 1_765_000_000_300).unwrap();
        let create_ms = t0.elapsed().as_secs_f64() * 1000.0;

        fs::write(root.join("pkg-00/file-0001.txt"), "after cp\n").unwrap();
        fs::write(root.join("extra-after-cp.txt"), "drop me\n").unwrap();

        let t1 = std::time::Instant::now();
        restore_checkpoint(&root, &cp.ref_name).unwrap();
        let restore_ms = t1.elapsed().as_secs_f64() * 1000.0;

        println!(
            "10WH_BENCH checkpoint_files=2000 create_ms={create_ms:.2} restore_ms={restore_ms:.2}"
        );
    }

    #[test]
    fn restore_captures_reversible_pre_restore_safety_checkpoint() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        fs::write(root.join("README.md"), "# before restore\n").unwrap();
        let target = create_checkpoint(&root, "stable-v1", 100_000).unwrap();

        fs::write(root.join("README.md"), "# dirty uncommitted work\n").unwrap();
        fs::write(root.join("unsaved.txt"), "do not lose me\n").unwrap();

        let outcome =
            restore_checkpoint_with_safety(&root, &target.ref_name, 1_765_000_000_500).unwrap();
        assert_eq!(outcome.restored.ref_name, target.ref_name);
        assert_eq!(
            outcome.safety_checkpoint.label,
            format!("{AUTO_PRE_RESTORE_LABEL_PREFIX}{}", target.id),
            "6-digit timestamp in target id must not be redacted"
        );
        assert!(is_auto_pre_restore_checkpoint_label(
            &outcome.safety_checkpoint.label
        ));
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "# before restore\n"
        );
        assert!(!root.join("unsaved.txt").exists());

        // Restoring the safety snapshot recovers the exact pre-restore checkout state.
        let undone = restore_checkpoint_with_safety(
            &root,
            &outcome.safety_checkpoint.ref_name,
            1_765_000_000_600,
        )
        .unwrap();
        assert_eq!(
            undone.safety_checkpoint.label,
            format!(
                "{AUTO_PRE_RESTORE_LABEL_PREFIX}{}",
                outcome.safety_checkpoint.id
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "# dirty uncommitted work\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("unsaved.txt")).unwrap(),
            "do not lose me\n"
        );
    }

    #[test]
    fn auto_turn_checkpoint_deduplicates_clean_and_dirty_trees_and_skips_non_git() {
        // Non-git directory skips cleanly with Ok(None).
        let plain = tempfile::TempDir::new().unwrap();
        assert_eq!(
            create_auto_turn_checkpoint(plain.path(), "claude", 10).unwrap(),
            None
        );
        assert!(prune_auto_checkpoints(plain.path(), 5).unwrap().is_empty());

        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();

        // First turn on clean checkout (HEAD) captures the baseline tree once so Turn 1 is rewindable.
        let first = create_auto_turn_checkpoint(&root, "claude", 100)
            .unwrap()
            .expect("first turn checkpoint should be created");
        assert_eq!(first.label, "turn:claude");
        assert!(is_auto_turn_checkpoint_label(&first.label));

        // Second turn with working tree still matching HEAD and previous checkpoint skips (dedup).
        assert_eq!(
            create_auto_turn_checkpoint(&root, "claude", 200).unwrap(),
            None
        );

        // Mutating the tree allows the next turn to capture a new checkpoint.
        fs::write(root.join("README.md"), "# turn 2 edit\n").unwrap();
        let second = create_auto_turn_checkpoint(&root, "turn:codex", 300)
            .unwrap()
            .expect("dirty working tree should create a new turn checkpoint");
        assert_eq!(second.label, "turn:codex");
        assert_ne!(second.tree_oid, first.tree_oid);

        // Unchanged dirty tree deduplicates cleanly.
        assert_eq!(
            create_auto_turn_checkpoint(&root, "codex", 400).unwrap(),
            None
        );

        // Only two checkpoints exist in total.
        assert_eq!(list_checkpoints(&root, Some(&root)).unwrap().len(), 2);
    }

    #[test]
    fn prune_auto_checkpoints_cleans_only_old_turn_snapshots_and_preserves_user_and_safety_labels()
    {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();

        // User-created manual checkpoint #1.
        fs::write(root.join("README.md"), "manual-1\n").unwrap();
        let manual_old = create_checkpoint(&root, "milestone-1", 10).unwrap();

        // Create 5 distinct auto-turn checkpoints (using retention larger than 5 first).
        let mut turn_cps = Vec::new();
        for i in 1..=5u64 {
            fs::write(root.join("README.md"), format!("turn-state-{i}\n")).unwrap();
            let cp = create_auto_turn_checkpoint_with_retention(
                &root,
                &format!("agent-{i}"),
                100 + i,
                10,
            )
            .unwrap()
            .expect("each distinct tree creates a turn checkpoint");
            turn_cps.push(cp);
        }

        // User-created manual checkpoint #2.
        fs::write(root.join("README.md"), "manual-2\n").unwrap();
        let manual_new = create_checkpoint(&root, "before-merge", 200).unwrap();

        // Trigger a restore to create an auto-pre-restore safety checkpoint.
        let restore_outcome =
            restore_checkpoint_with_safety(&root, &manual_old.ref_name, 300).unwrap();

        // Prune automatic turn checkpoints keeping only the newest 2.
        let pruned = prune_auto_checkpoints(&root, 2).unwrap();
        assert_eq!(pruned.len(), 3);
        let pruned_refs: HashSet<String> = pruned.iter().map(|cp| cp.ref_name.clone()).collect();
        for old_turn in &turn_cps[..3] {
            assert!(
                pruned_refs.contains(&old_turn.ref_name),
                "expected old turn checkpoint {} to be pruned",
                old_turn.label
            );
        }

        let remaining = list_checkpoints(&root, Some(&root)).unwrap();
        let remaining_refs: HashSet<String> =
            remaining.iter().map(|cp| cp.ref_name.clone()).collect();
        // Both manual checkpoints AND the pre-restore safety checkpoint MUST survive.
        assert!(remaining_refs.contains(&manual_old.ref_name));
        assert!(remaining_refs.contains(&manual_new.ref_name));
        assert!(remaining_refs.contains(&restore_outcome.safety_checkpoint.ref_name));
        // The newest 2 auto-turn checkpoints MUST survive.
        assert!(remaining_refs.contains(&turn_cps[3].ref_name));
        assert!(remaining_refs.contains(&turn_cps[4].ref_name));
        assert_eq!(remaining.len(), 5);
    }
}
