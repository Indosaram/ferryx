//! omo-gateway's lane auto worktrees and close (lanes/runner.rs create_auto_worktree,
//! close_intent, remove_owned, unmerged_lane_branch, restore_cwd).
//!
//! A lane whose cwd is the root of a git repository (not already a linked worktree, with at
//! least one commit) runs in `<repo>-lanes/<key>` on branch `lane/<key>`, so parallel lanes
//! never share a checkout. `OMON_LANE_AUTO_WORKTREE=0|false|no|off` turns this off.
//! Closing the lane removes the worktree without force (a dirty tree refuses and the lead is
//! told), keeps the branch, and reports a branch that holds unmerged work. Reopening the lane
//! restores the worktree from its branch. Each step re-checks the tree's state, so a close
//! interrupted halfway resumes where it stopped.
//!
//! Git runs with `LC_ALL=C`, so the probe's "not a git repository" match does not depend on
//! the host's language. Stored and launched paths carry the Windows verbatim prefix only when
//! they have no plain form ([`without_verbatim_prefix`]).
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::state::{transition, LaneStatus};
use crate::error::{HubError, Result};
use crate::storage::{now_rfc3339, WriteTx};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustodyDisposition {
    HubLaneManaged,
}

pub const WORKTREE_LOCK_REASON_PREFIX: &str = "ferryx:";

pub async fn lock_custody(repo: &Path, path: &str, session_id: &str) -> Result<CustodyDisposition> {
    let reason = format!("{WORKTREE_LOCK_REASON_PREFIX}{session_id}");
    git(repo, &["worktree", "lock", "--reason", &reason, "--", path]).await?;
    Ok(CustodyDisposition::HubLaneManaged)
}

pub async fn unlock_custody(repo: &Path, path: &str) -> Result<()> {
    git(repo, &["worktree", "unlock", "--", path]).await?;
    Ok(())
}

pub fn auto_enabled() -> bool {
    crate::hub_env::var("OMON_LANE_AUTO_WORKTREE").map_or(true, |value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

pub async fn git_raw(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        crate::child_env::command("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            // Messages in English whatever the host's locale: the probe matches them.
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env_remove("LANGUAGE")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| HubError::message(format!("git {} timed out", args.join(" "))))?
    .map_err(|error| HubError::message(error.to_string()))
}

pub async fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = git_raw(repo, args).await?;
    if !output.status.success() {
        return Err(HubError::message(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn canonical(path: &str) -> Result<PathBuf> {
    tokio::fs::canonicalize(path)
        .await
        .map(without_verbatim_prefix)
        .map_err(|error| HubError::message(format!("{path}: {error}")))
}

/// `canonicalize` returns a verbatim path on Windows (`\\?\C:\...`, `\\?\UNC\host\share\...`),
/// which git and many shells reject as a working directory. A drive or UNC verbatim path is
/// returned in its plain form (`C:\...`, `\\host\share\...`) when that form is shorter than
/// `MAX_PATH`. A longer one, and every verbatim form without a plain equivalent
/// (`\\?\Volume{GUID}\...`, `\\?\GLOBALROOT\...`), keeps its prefix, which it needs to stay
/// valid. Any other path is returned unchanged.
pub fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    /// Longest path Windows accepts without the verbatim prefix: `MAX_PATH` less its NUL.
    const MAX_PLAIN_UTF16: usize = 259;
    let Some(text) = path.to_str() else {
        return path;
    };
    let plain = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        let mut parts = rest.split('\\');
        let (Some(host), Some(share)) = (parts.next(), parts.next()) else {
            return path;
        };
        if host.is_empty() || share.is_empty() {
            return path;
        }
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        let drive = rest.as_bytes();
        if !(drive.len() >= 3
            && drive[0].is_ascii_alphabetic()
            && drive[1] == b':'
            && drive[2] == b'\\')
        {
            return path;
        }
        rest.to_owned()
    } else {
        return path;
    };
    if plain.encode_utf16().count() > MAX_PLAIN_UTF16 {
        return path;
    }
    PathBuf::from(plain)
}

/// Pins the process environment the worktree tests depend on, once per test binary: an empty
/// hub env file, auto worktrees on (set in the process environment, which wins over an env
/// file another test may already have loaded), and no global or system git config, so a
/// host's signing, hooks or templates cannot change the result.
#[cfg(any(test, feature = "test-support"))]
pub fn isolate_test_env() {
    static ISOLATED: std::sync::Once = std::sync::Once::new();
    ISOLATED.call_once(|| {
        let dir = std::env::temp_dir().join(format!("ferryx-test-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty");
        std::fs::write(&empty, "").unwrap();
        std::env::set_var("FERRYX_HUB_ENV_FILE", &empty);
        std::env::set_var("OMON_LANE_AUTO_WORKTREE", "1");
        std::env::set_var("GIT_CONFIG_GLOBAL", &empty);
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    });
}

/// Deletes a lane branch this attempt created, if it exists. Best effort: a failure is logged.
async fn discard_branch(repo: &Path, branch: &str) {
    let reference = format!("refs/heads/{branch}");
    let exists = git_raw(repo, &["rev-parse", "--verify", "--quiet", &reference])
        .await
        .is_ok_and(|output| output.status.success());
    if exists {
        if let Err(error) = git(repo, &["branch", "-D", branch]).await {
            tracing::warn!(%error, branch, "an unrecorded lane branch was not deleted");
        }
    }
}

/// Records a created worktree and points the lane at it, in one transaction.
async fn record(
    pool: &SqlitePool,
    key: &str,
    target: &str,
    top: &Path,
    branch: &str,
    start: &str,
    origin_cwd: &str,
) -> Result<String> {
    let path = canonical(target).await?.to_string_lossy().into_owned();
    let repo = top.to_string_lossy().into_owned();
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO lane_owned_worktrees(lane_key, path, state, repo, branch, start_commit, origin_cwd)
         VALUES (?, ?, 'registered', ?, ?, ?, ?)",
    )
    .bind(key)
    .bind(&path)
    .bind(&repo)
    .bind(branch)
    .bind(start)
    .bind(origin_cwd)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE lanes SET cwd = ?, updated_at = ? WHERE key = ?")
        .bind(&path)
        .bind(now_rfc3339())
        .bind(key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(path)
}

/// Creates the lane's worktree when its cwd qualifies and points the lane at it.
/// Returns the new cwd, or None when the lane keeps its own cwd.
///
/// A tree and branch that were created but could not be recorded are removed again, so a
/// later attempt does not fail on an existing `lane/<key>` branch.
pub async fn create(pool: &SqlitePool, key: &str, cwd: &str) -> Result<Option<String>> {
    if !auto_enabled() {
        return Ok(None);
    }
    let owned: Option<String> = sqlx::query_scalar(
        "SELECT path FROM lane_owned_worktrees WHERE lane_key = ? AND branch IS NOT NULL LIMIT 1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    if owned.is_some() {
        return Ok(None);
    }
    let dir = Path::new(cwd);
    // A missing directory (or a file) keeps its cwd, as git's "cannot change to" did.
    if !tokio::fs::metadata(dir)
        .await
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return Ok(None);
    }
    let probe = git_raw(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--absolute-git-dir",
            "--git-common-dir",
        ],
    )
    .await?;
    if !probe.status.success() {
        let stderr = String::from_utf8_lossy(&probe.stderr);
        if stderr.contains("not a git repository") || stderr.contains("cannot change to") {
            return Ok(None);
        }
        return Err(HubError::message(format!(
            "auto worktree probe {cwd}: {}",
            stderr.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&probe.stdout).into_owned();
    let mut lines = stdout.lines();
    let (Some(top), Some(git_dir), Some(common)) = (lines.next(), lines.next(), lines.next())
    else {
        return Err(HubError::message("auto worktree probe: unexpected output"));
    };
    let top = canonical(top).await?;
    if canonical(git_dir).await? != canonical(common).await? {
        tracing::info!(
            key,
            cwd,
            "auto worktree skipped: cwd is already a linked worktree"
        );
        return Ok(None);
    }
    if top != canonical(cwd).await? {
        tracing::info!(
            key,
            cwd,
            "auto worktree skipped: cwd is not the repository root"
        );
        return Ok(None);
    }
    let Ok(start) = git(&top, &["rev-parse", "--verify", "--quiet", "HEAD"]).await else {
        tracing::info!(key, cwd, "auto worktree skipped: repository has no commits");
        return Ok(None);
    };
    let (Some(name), Some(parent)) = (top.file_name(), top.parent()) else {
        return Err(HubError::message(
            "auto worktree: repository root has no parent",
        ));
    };
    let lanes_dir = parent.join(format!("{}-lanes", name.to_string_lossy()));
    tokio::fs::create_dir_all(&lanes_dir)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let path = lanes_dir.join(key);
    let branch = format!("lane/{key}");
    let target = path.to_string_lossy().into_owned();
    let reference = format!("refs/heads/{branch}");
    let branch_existed = git_raw(&top, &["rev-parse", "--verify", "--quiet", &reference])
        .await?
        .status
        .success();
    if let Err(error) = git(&top, &["worktree", "add", "-b", &branch, &target, "HEAD"]).await {
        // `worktree add -b` creates the branch before it checks the tree out; one it made and
        // left behind would make every later attempt fail with "already exists".
        if !branch_existed {
            discard_branch(&top, &branch).await;
        }
        return Err(error);
    }
    match record(pool, key, &target, &top, &branch, &start, cwd).await {
        Ok(path) => {
            tracing::info!(key, path = %path, "auto worktree created");
            Ok(Some(path))
        }
        Err(error) => {
            // Unrecorded, the tree and its branch would block every later attempt. Nothing
            // has run in them yet, so both are removed.
            if let Err(remove) = git(&top, &["worktree", "remove", "--force", &target]).await {
                tracing::warn!(
                    error = %remove,
                    key,
                    target = %target,
                    "an unrecorded lane worktree was not removed"
                );
            }
            discard_branch(&top, &branch).await;
            Err(error)
        }
    }
}

/// The worktree a paired host already created for this lane, when it has one: a relaunch after a
/// failed start reuses it instead of asking the host for another.
pub async fn remote_tree(pool: &SqlitePool, key: &str, host_id: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT path FROM lane_owned_worktrees
          WHERE lane_key = ? AND host_id = ? AND state = 'registered' ORDER BY rowid LIMIT 1",
    )
    .bind(key)
    .bind(host_id)
    .fetch_optional(pool)
    .await?)
}

/// Records the worktree paired host `host_id` reported creating for lane `key` and points the
/// lane at it and at that host, in one transaction. The tree lives on the host: this machine
/// never restores or removes it ([`owned`] lists only this machine's trees).
pub async fn record_remote(
    pool: &SqlitePool,
    key: &str,
    host_id: &str,
    tree: &crate::paired_lane::RemoteWorktree,
    origin_cwd: &str,
) -> Result<String> {
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO lane_owned_worktrees(lane_key, path, state, repo, branch, start_commit, origin_cwd, host_id)
         VALUES (?, ?, 'registered', ?, ?, ?, ?, ?)
         ON CONFLICT(lane_key, path) DO UPDATE SET state = 'registered', host_id = excluded.host_id",
    )
    .bind(key)
    .bind(&tree.path)
    .bind(&tree.repo)
    .bind(&tree.branch)
    .bind(&tree.head)
    .bind(origin_cwd)
    .bind(host_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE lanes SET cwd = ?, host_id = ?, updated_at = ? WHERE key = ?")
        .bind(&tree.path)
        .bind(host_id)
        .bind(now_rfc3339())
        .bind(key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(tree.path.clone())
}

type OwnedTree = (String, String, String, String, Option<String>);

async fn owned(pool: &SqlitePool, key: &str) -> Result<Vec<OwnedTree>> {
    Ok(sqlx::query_as(
        "SELECT path, state, repo, branch, start_commit FROM lane_owned_worktrees
         WHERE lane_key = ? AND repo IS NOT NULL AND branch IS NOT NULL AND host_id IS NULL
         ORDER BY rowid",
    )
    .bind(key)
    .fetch_all(pool)
    .await?)
}

async fn set_state(pool: &SqlitePool, key: &str, path: &str, state: &str) -> Result<()> {
    sqlx::query("UPDATE lane_owned_worktrees SET state = ? WHERE lane_key = ? AND path = ?")
        .bind(state)
        .bind(key)
        .bind(path)
        .execute(pool)
        .await?;
    Ok(())
}

/// Marks the tree `removing` before a close removes it, in one statement that refuses a lane
/// the supervisor owns ([`crate::supervisor::supervisor_owns_lane`]) and a tree a supervisor
/// goal's lane runs in: false when it was refused and nothing changed. An adoption refuses,
/// under its write lock, a lane with a tree `removing`, so of a racing adoption and close
/// exactly one goes ahead and an adopted lane's working directory is never removed.
async fn claim_removal(pool: &SqlitePool, key: &str, path: &str) -> Result<bool> {
    let claimed = sqlx::query(
        "UPDATE lane_owned_worktrees SET state = 'removing' WHERE lane_key = ? AND path = ?
           AND NOT EXISTS(SELECT 1 FROM supervisor_goals WHERE lane_key = ?)
           AND NOT EXISTS(SELECT 1 FROM supervisor_requests WHERE source_message_id = ?)
           AND NOT EXISTS(SELECT 1 FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
                          WHERE l.cwd = ?)",
    )
    .bind(key)
    .bind(path)
    .bind(key)
    .bind(format!("{}{key}", crate::supervisor::ADOPT_MESSAGE_PREFIX))
    .bind(path)
    .execute(pool)
    .await?;
    Ok(claimed.rows_affected() == 1)
}

async fn registered(repo: &Path, path: &str) -> Result<bool> {
    let list = git(repo, &["worktree", "list", "--porcelain"]).await?;
    Ok(list
        .lines()
        .any(|line| line.strip_prefix("worktree ") == Some(path)))
}

/// The agent program's own caches in its working folder (mhc clones repositories and installs
/// packages there). Each has a `.gitignore` that excludes everything but itself, so it is always
/// untracked and never the work. Anything else under `.omo/` is the owner's.
const AGENT_CACHES: [&str; 2] = [".omo/git/", ".omo/npm/"];

/// The path of a `git status --porcelain` entry that is untracked or ignored and in such a cache.
/// Git writes forward slashes on every system and may quote the path.
fn agent_cache_path(entry: &str) -> Option<&str> {
    entry
        .strip_prefix("?? ")
        .or_else(|| entry.strip_prefix("!! "))
        .filter(|path| {
            let path = path.trim_start_matches('"');
            AGENT_CACHES.iter().any(|cache| path.starts_with(cache))
        })
}

/// Whether a `git status --porcelain` line only names such a cache, so it leaves the tree clean.
pub(crate) fn is_agent_cache(line: &str) -> bool {
    agent_cache_path(line).is_some()
}

/// `git worktree remove` without `--force`: a dirty tree refuses, and the owner's work stays
/// put. The agent caches go first, because their untracked files would refuse too. All of them go,
/// not only those files: without their `.gitignore` the rest would count as untracked. A link is
/// removed, never followed.
async fn remove_worktree(repo: &Path, path: &str) -> Result<()> {
    let tree = Path::new(path);
    if tokio::fs::try_exists(tree).await.unwrap_or(false) {
        // `-z` gives the names unquoted.
        let status = git(
            tree,
            &[
                "status",
                "--porcelain",
                "-z",
                "--untracked-files=all",
                "--ignored=matching",
            ],
        )
        .await?;
        for name in status.split('\0').filter_map(agent_cache_path) {
            let entry = tree.join(name);
            let failed =
                |error: std::io::Error| HubError::message(format!("{}: {error}", entry.display()));
            if tokio::fs::symlink_metadata(&entry)
                .await
                .map_err(failed)?
                .is_dir()
            {
                tokio::fs::remove_dir_all(&entry).await.map_err(failed)?;
            } else {
                tokio::fs::remove_file(&entry).await.map_err(failed)?;
            }
        }
    }
    git(repo, &["worktree", "remove", path]).await.map(drop)
}

/// Removes a delivered goal's worktree without `--force`, never touching the main checkout.
/// Returns the uncommitted, untracked and ignored files of a tree it kept for them; empty when
/// the tree is gone, including one already removed. Wholly ignored folders are build output and
/// go with the tree.
pub(crate) async fn remove_delivered_tree(tree: &Path) -> Result<Vec<String>> {
    if !tokio::fs::try_exists(tree)
        .await
        .map_err(|error| HubError::message(format!("{}: {error}", tree.display())))?
    {
        return Ok(Vec::new());
    }
    let common = git(tree, &["rev-parse", "--git-common-dir"]).await?;
    let common_path = if Path::new(&common).is_absolute() {
        PathBuf::from(&common)
    } else {
        tree.join(&common)
    };
    let main_root = common_path.parent().unwrap_or(&common_path);
    let canon_tree = tokio::fs::canonicalize(tree)
        .await
        .unwrap_or_else(|_| tree.to_path_buf());
    let canon_main = tokio::fs::canonicalize(main_root)
        .await
        .unwrap_or_else(|_| main_root.to_path_buf());
    if canon_tree == canon_main {
        return Ok(Vec::new());
    }
    // `matching` lists an ignored folder as one `dir/` entry and ignored files by name.
    let status = git(
        tree,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored=matching",
        ],
    )
    .await?;
    let kept: Vec<String> = status
        .lines()
        .filter(|line| !(line.starts_with("!!") && line.trim_end_matches('"').ends_with('/')))
        .filter(|line| !is_agent_cache(line))
        .map(|line| line.trim().to_owned())
        .collect();
    if !kept.is_empty() {
        return Ok(kept);
    }
    remove_worktree(main_root, &tree.to_string_lossy()).await?;
    Ok(Vec::new())
}

/// Re-adds a removed lane worktree from its branch (omo's restore_cwd on reopen).
pub async fn restore(pool: &SqlitePool, key: &str) -> Result<()> {
    for (path, state, repo, branch, _) in owned(pool, key).await? {
        if state == "registered" && tokio::fs::try_exists(&path).await.unwrap_or(false) {
            continue;
        }
        let repo = PathBuf::from(repo);
        if !registered(&repo, &path).await? {
            let _ = git(&repo, &["worktree", "prune"]).await;
            git(&repo, &["worktree", "add", &path, &branch]).await?;
        }
        set_state(pool, key, &path, "registered").await?;
        tracing::info!(key, path = %path, "lane worktree restored");
    }
    Ok(())
}

/// The lane branch holds commits its start commit lacks: the work is not merged anywhere.
async fn unmerged(repo: &Path, branch: &str, start: Option<&str>) -> Result<Option<String>> {
    let base = match start {
        Some(commit)
            if git(repo, &["merge-base", "--is-ancestor", commit, branch])
                .await
                .is_ok() =>
        {
            commit.to_owned()
        }
        _ => "HEAD".to_owned(),
    };
    let ahead: u64 = git(repo, &["rev-list", "--count", &format!("{base}..{branch}")])
        .await?
        .parse()
        .unwrap_or(0);
    Ok((ahead > 0).then(|| format!("{branch} ({ahead} commit(s) ahead)")))
}

async fn lane_event(pool: &SqlitePool, key: &str, kind: &str, body: &str) -> Result<()> {
    let lead: String = sqlx::query_scalar("SELECT lead_session_key FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_one(pool)
        .await?;
    let body: String = body.chars().take(2000).collect();
    let reported: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lane_events WHERE lane_key = ? AND kind = ? AND body = ?)",
    )
    .bind(key)
    .bind(kind)
    .bind(&body)
    .fetch_one(pool)
    .await?;
    if reported && kind == "unmerged_branch" {
        return Ok(());
    }
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at) VALUES(?,?,?,?,?,?)",
    )
    .bind(key)
    .bind(lead)
    .bind(kind)
    .bind(body)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Removes a settled lane's worktrees without forcing and without changing its status: the
/// settlement gate has already moved it to `verified_done`, and a tree that refuses (dirty, or a
/// lane the supervisor owns) stays in place with the refusal logged. Returns the trees it kept.
pub async fn remove_settled(pool: &SqlitePool, key: &str) -> Result<Vec<String>> {
    let mut kept = Vec::new();
    for (path, state, repo, branch, start) in owned(pool, key).await? {
        let repo = PathBuf::from(repo);
        if state == "removed" {
            continue;
        }
        if !claim_removal(pool, key, &path).await? {
            kept.push(path);
            continue;
        }
        let exists = tokio::fs::try_exists(&path).await.unwrap_or(false);
        let removed = if exists || registered(&repo, &path).await? {
            remove_worktree(&repo, &path).await
        } else {
            Ok(())
        };
        match removed {
            Ok(()) => {
                set_state(pool, key, &path, "removed").await?;
                if let Some(note) = unmerged(&repo, &branch, start.as_deref()).await? {
                    lane_event(
                        pool,
                        key,
                        "unmerged_branch",
                        &format!(
                            "lane work is on unmerged branch {note}; nothing was merged into the repository HEAD"
                        ),
                    )
                    .await?;
                }
            }
            Err(error) => {
                tracing::warn!(key, path = %path, %error, "a settled lane's worktree was not removed");
                set_state(pool, key, &path, "registered").await?;
                kept.push(path);
            }
        }
    }
    Ok(kept)
}

/// Closes a lane as omo's close intent does: remove its worktrees, report unmerged work,
/// then move it to closed. `reason` is the transition reason (`forced: …` for a lane that
/// is not verified). A failure leaves the lane in its status and tells the lead.
///
/// A tree is removed only after [`claim_removal`], so a lane the supervisor owns (adopted
/// after the caller's own check, say) keeps its worktree and the close fails with
/// `SUPERVISOR_OWNED`. A removal that fails (a dirty tree) releases the claim.
pub async fn close(pool: &SqlitePool, key: &str, reason: Option<&str>) -> Result<()> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    let Some(status) = status else {
        return Err(HubError::message(format!("lane {key} not found")));
    };
    let forced = reason.is_some_and(|reason| reason.starts_with("forced:"));
    let allowed = LaneStatus::Closed
        .allowed_from(reason)
        .iter()
        .any(|from| from.as_str() == status);
    if !allowed || (!forced && status != "verified_done") {
        return Err(HubError::message(format!(
            "IllegalTransition: {status} -> closed"
        )));
    }
    let result: Result<()> = async {
        for (path, state, repo, branch, start) in owned(pool, key).await? {
            let repo = PathBuf::from(repo);
            if state != "removed" {
                if !claim_removal(pool, key, &path).await? {
                    return Err(HubError::message(format!(
                        "{}: lane {key} belongs to a supervisor goal; its worktree {path} was not removed",
                        crate::supervisor::SUPERVISOR_OWNED
                    )));
                }
                let removed: Result<()> = async {
                    let exists = tokio::fs::try_exists(&path).await.unwrap_or(false);
                    if exists || registered(&repo, &path).await? {
                        remove_worktree(&repo, &path).await?;
                    }
                    Ok(())
                }
                .await;
                if let Err(error) = removed {
                    // The tree is still in place: release the claim, so it does not block an
                    // adoption that would continue the work in it.
                    set_state(pool, key, &path, "registered").await?;
                    return Err(error);
                }
                set_state(pool, key, &path, "removed").await?;
            }
            if let Some(note) = unmerged(&repo, &branch, start.as_deref()).await? {
                lane_event(
                    pool,
                    key,
                    "unmerged_branch",
                    &format!(
                        "lane work is on unmerged branch {note}; nothing was merged into the repository HEAD"
                    ),
                )
                .await?;
            }
        }
        transition(pool, key, LaneStatus::Closed, reason)
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        Ok(())
    }
    .await;
    if let Err(error) = &result {
        tracing::warn!(key, %error, "lane close failed");
        lane_event(pool, key, "close_failed", &format!("close {key}: {error}")).await?;
    }
    result
}

/// Merges each of `branches` into the checkout `tree` and returns those git could not merge; a
/// failed merge leaves the checkout as it was before it.
pub async fn merge_branches(tree: &Path, branches: &[String]) -> Result<Vec<String>> {
    let mut refused = Vec::new();
    for branch in branches {
        let merged = git_raw(tree, &["merge", "--no-edit", branch]).await?;
        if merged.status.success() {
            continue;
        }
        // Fails when the merge never began, which leaves nothing to undo.
        git_raw(tree, &["merge", "--abort"]).await?;
        refused.push(branch.clone());
    }
    Ok(refused)
}

#[cfg(test)]
mod merge_tests {
    use super::{git, merge_branches};

    #[tokio::test]
    async fn branches_are_merged_and_a_conflict_is_returned_without_a_trace() {
        let dir = std::env::temp_dir().join(format!("ferryx-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        git(repo, &["init", "-q", "-b", "main"]).await.unwrap();
        for (name, value) in [("user.name", "t"), ("user.email", "t@t")] {
            git(repo, &["config", name, value]).await.unwrap();
        }
        git(repo, &["commit", "-q", "--allow-empty", "-m", "init"])
            .await
            .unwrap();
        for (branch, file, text) in [
            ("a", "a.txt", "a"),
            ("b", "b.txt", "b"),
            ("c", "a.txt", "c"),
        ] {
            git(repo, &["checkout", "-q", "-b", branch, "main"])
                .await
                .unwrap();
            std::fs::write(repo.join(file), text).unwrap();
            git(repo, &["add", file]).await.unwrap();
            git(repo, &["commit", "-q", "-m", branch]).await.unwrap();
        }
        git(repo, &["checkout", "-q", "main"]).await.unwrap();
        let refused = merge_branches(repo, &["a".into(), "b".into(), "c".into()])
            .await
            .unwrap();
        assert_eq!(refused, ["c"]);
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "a");
        assert!(repo.join("b.txt").exists());
        assert_eq!(git(repo, &["status", "--porcelain"]).await.unwrap(), "");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod tests;
