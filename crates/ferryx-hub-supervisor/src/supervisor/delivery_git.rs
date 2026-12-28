//! Git operations for supervisor goal delivery: target resolution, branch sync, local landing,
//! and pushing to origin without touching the owner's uncommitted work.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::fault::redact;
use super::goal_delivery::Mode;
use crate::child_env::{command as child_command, ProcessTree};
use crate::error::{HubError, Result};
use crate::lanes::worktree::{git, git_raw};

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const WORKTREE_MERGE_TIMEOUT: Duration = Duration::from_secs(300);
const PUSH_TIMEOUT: Duration = Duration::from_secs(300);
/// After this long a command that may not be killed is logged.
const SLOW_COMMAND: Duration = Duration::from_secs(300);
const TERMINATE_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SyncOutcome {
    UpToDate {
        head: String,
    },
    Merged {
        head: String,
    },
    /// `MERGE_HEAD` is present. When `files` is empty, the conflict was resolved in the index
    /// but the merge has not been committed yet.
    Conflict {
        files: Vec<String>,
    },
    Offline {
        head: String,
    },
    ForeignBase {
        commits: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LandOutcome {
    Landed,
    Overlap { files: Vec<String> },
    Moved,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PushOutcome {
    Pushed,
    Moved,
    Rejected { reason: String },
}

fn build_git_cmd(repo: &Path, args: &[&str]) -> tokio::process::Command {
    let mut cmd = child_command("git");
    cmd.arg("-C")
        .arg(repo)
        .args(args)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("LANGUAGE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

async fn read_pipe(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        tokio::io::AsyncReadExt::read_to_end(&mut pipe, &mut buf).await?;
    }
    Ok(buf)
}

async fn git_with_timeout(
    repo: &Path,
    args: &[&str],
    timeout_dur: Duration,
) -> Result<std::process::Output> {
    let mut cmd = build_git_cmd(repo, args);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|err| HubError::message(format!("spawn git {}: {err}", args.join(" "))))?;
    let mut tree = ProcessTree::arm(&child);

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let wait_fut = async {
        let stdout_task = crate::running_bot::spawn(read_pipe(stdout_pipe));
        let stderr_task = crate::running_bot::spawn(read_pipe(stderr_pipe));
        let status = child.wait().await?;
        let stdout = stdout_task.await.map_err(std::io::Error::other)??;
        let stderr = stderr_task.await.map_err(std::io::Error::other)??;
        Ok::<_, std::io::Error>(std::process::Output {
            status,
            stdout,
            stderr,
        })
    };

    match tokio::time::timeout(timeout_dur, wait_fut).await {
        Ok(Ok(output)) => {
            tree.disarm();
            Ok(output)
        }
        Ok(Err(err)) => {
            tree.disarm();
            Err(HubError::message(format!("git {}: {err}", args.join(" "))))
        }
        Err(_) => {
            tree.terminate_gracefully(&mut child, TERMINATE_GRACE).await;
            Err(HubError::message(format!(
                "git {} timed out after {}s",
                args.join(" "),
                timeout_dur.as_secs()
            )))
        }
    }
}

async fn git_unbounded_detached(repo: &Path, args: &[String]) -> Result<std::process::Output> {
    let repo = repo.to_path_buf();
    let args = args.to_vec();
    crate::running_bot::spawn(async move {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut cmd = build_git_cmd(&repo, &arg_refs);
        let output = cmd.output();
        tokio::pin!(output);
        let finished = match tokio::time::timeout(SLOW_COMMAND, &mut output).await {
            Ok(finished) => finished,
            Err(_) => {
                tracing::warn!(
                    repo = %repo.display(),
                    command = %arg_refs.join(" "),
                    "a git command is still running; a hook may be hung"
                );
                output.await
            }
        };
        finished.map_err(|err| HubError::message(format!("git {}: {err}", arg_refs.join(" "))))
    })
    .await
    .map_err(|err| HubError::message(format!("git task join failed: {err}")))?
}

/// Resolves the repository's target branch: the branch `origin/HEAD` names, else local `main`,
/// else local `master`, else `None`.
pub(super) async fn target_branch(repo: &Path) -> Result<Option<String>> {
    let origin_head = git_raw(
        repo,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .await?;
    match origin_head.status.code() {
        Some(0) => {
            let name = String::from_utf8_lossy(&origin_head.stdout);
            if let Some(branch) = name.trim().strip_prefix("origin/") {
                if !branch.is_empty() {
                    return Ok(Some(branch.to_owned()));
                }
            }
        }
        // `--quiet` exits 1 when `origin/HEAD` is not set.
        Some(1) => {}
        _ => {
            return Err(git_failure(
                "symbolic-ref refs/remotes/origin/HEAD",
                &origin_head,
            ))
        }
    }

    for candidate in ["main", "master"] {
        let ref_name = format!("refs/heads/{candidate}");
        if ref_exists(repo, &ref_name).await? {
            return Ok(Some(candidate.to_owned()));
        }
    }

    Ok(None)
}

fn git_failure(command: &str, output: &std::process::Output) -> HubError {
    HubError::message(format!(
        "git {command}: {}",
        redact(String::from_utf8_lossy(&output.stderr).trim())
    ))
}

/// `true` for exit 0, `false` for the one exit that means absent, an error for any other: a
/// git that could not answer never reads as "no".
async fn answers(repo: &Path, args: &[&str], absent: i32) -> Result<bool> {
    let output = git_raw(repo, args).await?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(code) if code == absent => Ok(false),
        _ => Err(git_failure(&args.join(" "), &output)),
    }
}

pub(super) async fn ref_exists(repo: &Path, ref_name: &str) -> Result<bool> {
    answers(repo, &["show-ref", "--verify", "--quiet", ref_name], 1).await
}

pub(super) async fn has_origin_remote(repo: &Path) -> Result<bool> {
    // `config --get` exits 1 for an unset key in every git version; `remote get-url` of a
    // missing remote exits 2 or, before git 2.30, 128 like any failure.
    answers(repo, &["config", "--get", "remote.origin.url"], 1).await
}

pub(super) async fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    answers(
        repo,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        1,
    )
    .await
}

async fn has_merge_head(repo: &Path) -> Result<bool> {
    answers(repo, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"], 1).await
}

fn parse_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect()
}

async fn conflict_files(repo: &Path) -> Result<Vec<String>> {
    let output = git_raw(repo, &["diff", "--name-only", "--diff-filter=U", "-z"]).await?;
    if !output.status.success() {
        return Err(HubError::message(format!(
            "git diff --name-only --diff-filter=U -z: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(parse_nul_paths(&output.stdout))
}

/// In the goal's worktree: fetches `origin/<target>` if `origin` exists, verifies
/// `start_commit` is an ancestor of the target, and merges the target into the goal branch.
///
/// If a previous sync left `MERGE_HEAD` in the worktree, returns `Conflict` immediately with the
/// unmerged file list (empty if already resolved in the index) so a repeated call is well-defined.
pub(super) async fn sync(
    worktree: &Path,
    target: &str,
    start_commit: &str,
    mode: Mode,
) -> Result<SyncOutcome> {
    if has_merge_head(worktree).await? {
        let files = conflict_files(worktree).await?;
        return Ok(SyncOutcome::Conflict { files });
    }

    let has_origin = has_origin_remote(worktree).await?;

    let fetch_ok = if has_origin {
        match git_with_timeout(worktree, &["fetch", "origin", target], FETCH_TIMEOUT).await {
            Ok(output) if output.status.success() => true,
            Ok(output) => {
                if mode == Mode::Pr {
                    return Err(HubError::message(format!(
                        "git fetch origin {target}: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    )));
                }
                false
            }
            Err(err) => {
                if mode == Mode::Pr {
                    return Err(err);
                }
                false
            }
        }
    } else {
        true
    };

    let local_ref = format!("refs/heads/{target}");
    let remote_ref = format!("refs/remotes/origin/{target}");
    let has_local = ref_exists(worktree, &local_ref).await?;
    let has_remote = ref_exists(worktree, &remote_ref).await?;

    let base_ok =
        (mode != Mode::Pr && has_local && is_ancestor(worktree, start_commit, &local_ref).await?)
            || (has_remote && is_ancestor(worktree, start_commit, &remote_ref).await?);

    if !base_ok {
        let compare_ref = if mode == Mode::Pr || !has_local {
            &remote_ref
        } else {
            &local_ref
        };
        let rev_range = format!("{compare_ref}..{start_commit}");
        let commits_out = git(worktree, &["rev-list", "--oneline", &rev_range]).await?;
        let commits = commits_out
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect();
        return Ok(SyncOutcome::ForeignBase { commits });
    }

    let head_before = git(worktree, &["rev-parse", "HEAD"]).await?;

    let mut merge_refs = Vec::new();
    if mode == Mode::Pr {
        if has_remote {
            merge_refs.push(remote_ref);
        }
    } else {
        if has_local {
            merge_refs.push(local_ref);
        }
        if has_remote {
            merge_refs.push(remote_ref);
        }
    }

    for merge_ref in merge_refs {
        if is_ancestor(worktree, &merge_ref, "HEAD").await? {
            continue;
        }
        let output = git_with_timeout(
            worktree,
            &["merge", "--no-edit", "--no-autostash", &merge_ref],
            WORKTREE_MERGE_TIMEOUT,
        )
        .await?;
        if !output.status.success() {
            if has_merge_head(worktree).await? {
                let files = conflict_files(worktree).await?;
                return Ok(SyncOutcome::Conflict { files });
            }
            return Err(HubError::message(format!(
                "git merge --no-edit {merge_ref}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }

    let head_after = git(worktree, &["rev-parse", "HEAD"]).await?;
    if !fetch_ok {
        return Ok(SyncOutcome::Offline { head: head_after });
    }

    if head_after != head_before {
        Ok(SyncOutcome::Merged { head: head_after })
    } else {
        Ok(SyncOutcome::UpToDate { head: head_after })
    }
}

/// The merge commits on HEAD's own line since `from` that brought `target`, local or origin's,
/// into the branch.
pub(super) async fn target_merges(repo: &Path, from: &str, target: &str) -> Result<Vec<String>> {
    let mut targets = Vec::new();
    for name in [
        format!("refs/heads/{target}"),
        format!("refs/remotes/origin/{target}"),
    ] {
        if ref_exists(repo, &name).await? {
            targets.push(name);
        }
    }
    let range = format!("{from}..HEAD");
    let args = [
        "rev-list",
        "--first-parent",
        "--merges",
        "--parents",
        &range,
    ];
    let listed = git(repo, &args).await?;
    let mut merges = Vec::new();
    for line in listed.lines() {
        let mut shas = line.split_whitespace();
        let (Some(merge), Some(_), Some(brought)) = (shas.next(), shas.next(), shas.next()) else {
            continue;
        };
        for name in &targets {
            if is_ancestor(repo, brought, name).await? {
                merges.push(merge.to_owned());
                break;
            }
        }
    }
    Ok(merges)
}

/// Parses `git worktree list --porcelain -z` and returns the path of the worktree that has
/// `refs/heads/<target>` checked out, if any.
fn find_checked_out_worktree(porcelain_z: &[u8], target: &str) -> Option<PathBuf> {
    let want_branch = format!("refs/heads/{target}");
    let mut current_path: Option<PathBuf> = None;
    let mut current_branch: Option<String> = None;

    for token in porcelain_z.split(|&b| b == 0) {
        if token.is_empty() {
            if current_branch.as_deref() == Some(want_branch.as_str()) {
                return current_path;
            }
            current_path = None;
            current_branch = None;
            continue;
        }
        let line = String::from_utf8_lossy(token);
        if let Some(path) = line.strip_prefix("worktree ") {
            current_path = Some(PathBuf::from(path));
        } else if let Some(branch) = line.strip_prefix("branch ") {
            current_branch = Some(branch.to_owned());
        }
    }

    if current_branch.as_deref() == Some(want_branch.as_str()) {
        return current_path;
    }
    None
}

/// Parses `git status --porcelain -z --untracked-files=all`, returning every dirty/untracked path
/// (including both new and original paths for renames and copies).
fn parse_status_z(bytes: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut iter = bytes.split(|&b| b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0] as char;
        let y = entry[1] as char;
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        paths.push(path);
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            if let Some(orig) = iter.next() {
                if !orig.is_empty() {
                    paths.push(String::from_utf8_lossy(orig).into_owned());
                }
            }
        }
    }
    paths
}

fn paths_overlap(dirty: &str, changed: &str) -> bool {
    let dirty = dirty.trim_end_matches('/');
    let changed = changed.trim_end_matches('/');
    dirty == changed
        || changed.starts_with(&format!("{dirty}/"))
        || dirty.starts_with(&format!("{changed}/"))
}

fn is_lock_error(stderr: &str) -> bool {
    stderr.contains("index.lock") || stderr.contains("cannot lock ref")
}

fn is_non_fast_forward_error(stderr: &str) -> bool {
    stderr.contains("non-fast-forward")
        || stderr.contains("Not possible to fast-forward")
        || stderr.contains("fetch first")
}

fn is_overwrite_error(stderr: &str) -> bool {
    stderr.contains("would be overwritten")
}

/// Lands `head` on local `target` without touching uncommitted, untracked, or ignored owner files.
pub(super) async fn land_local(repo: &Path, head: &str, target: &str) -> Result<LandOutcome> {
    let wt_out = git_raw(repo, &["worktree", "list", "--porcelain", "-z"]).await?;
    if !wt_out.status.success() {
        return Err(HubError::message(format!(
            "git worktree list --porcelain -z: {}",
            String::from_utf8_lossy(&wt_out.stderr).trim()
        )));
    }

    if let Some(wt_path) = find_checked_out_worktree(&wt_out.stdout, target) {
        let status_out = git_raw(
            &wt_path,
            &["status", "--porcelain", "-z", "--untracked-files=all"],
        )
        .await?;
        if !status_out.status.success() {
            return Err(HubError::message(format!(
                "git status --porcelain -z: {}",
                String::from_utf8_lossy(&status_out.stderr).trim()
            )));
        }
        let dirty = parse_status_z(&status_out.stdout);

        let ls_out = git_raw(&wt_path, &["ls-files", "-z"]).await?;
        if !ls_out.status.success() {
            return Err(HubError::message(format!(
                "git ls-files -z: {}",
                String::from_utf8_lossy(&ls_out.stderr).trim()
            )));
        }
        let tracked: HashSet<String> = parse_nul_paths(&ls_out.stdout).into_iter().collect();

        let range = format!("{target}..{head}");
        let diff_out = git_raw(
            &wt_path,
            &["diff", "--name-only", "--no-renames", "-z", &range],
        )
        .await?;
        if !diff_out.status.success() {
            return Err(HubError::message(format!(
                "git diff --name-only --no-renames -z {range}: {}",
                String::from_utf8_lossy(&diff_out.stderr).trim()
            )));
        }
        let changed = parse_nul_paths(&diff_out.stdout);

        let mut overlaps = Vec::new();
        for c in &changed {
            let dirty_hit = dirty.iter().any(|d| paths_overlap(d, c));
            let ignored_on_disk = !tracked.contains(c)
                && tokio::fs::try_exists(wt_path.join(c)).await.unwrap_or(true);
            if dirty_hit || ignored_on_disk {
                overlaps.push(c.clone());
            }
        }
        if !overlaps.is_empty() {
            return Ok(LandOutcome::Overlap { files: overlaps });
        }

        let merge_args = [
            "merge".to_owned(),
            "--ff-only".to_owned(),
            "--no-overwrite-ignore".to_owned(),
            // `merge.autoStash` would stash the owner's files and can lose what was staged.
            "--no-autostash".to_owned(),
            head.to_owned(),
        ];
        let merge_out = git_unbounded_detached(&wt_path, &merge_args).await?;
        if merge_out.status.success() {
            return Ok(LandOutcome::Landed);
        }
        let stderr = String::from_utf8_lossy(&merge_out.stderr);
        if is_lock_error(&stderr) {
            return Ok(LandOutcome::Busy);
        }
        if is_overwrite_error(&stderr) {
            return Ok(LandOutcome::Overlap { files: changed });
        }
        if is_non_fast_forward_error(&stderr) {
            return Ok(LandOutcome::Moved);
        }
        return Err(HubError::message(format!(
            "git merge --ff-only --no-overwrite-ignore {head}: {}",
            stderr.trim()
        )));
    }

    let refspec = format!("{head}:refs/heads/{target}");
    let fetch_args = ["fetch".to_owned(), ".".to_owned(), refspec.clone()];
    let fetch_out = git_unbounded_detached(repo, &fetch_args).await?;
    if fetch_out.status.success() {
        return Ok(LandOutcome::Landed);
    }
    let stderr = String::from_utf8_lossy(&fetch_out.stderr);
    if is_lock_error(&stderr) {
        return Ok(LandOutcome::Busy);
    }
    if is_non_fast_forward_error(&stderr) || stderr.contains("[rejected]") {
        return Ok(LandOutcome::Moved);
    }
    Err(HubError::message(format!(
        "git fetch . {refspec}: {}",
        stderr.trim()
    )))
}

/// Pushes `head` to `origin` `refs/heads/<target>` without force.
pub(super) async fn push_target(repo: &Path, head: &str, target: &str) -> Result<PushOutcome> {
    let refspec = format!("{head}:refs/heads/{target}");
    let output = git_with_timeout(repo, &["push", "origin", &refspec], PUSH_TIMEOUT).await?;
    if output.status.success() {
        return Ok(PushOutcome::Pushed);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if is_non_fast_forward_error(&stderr) {
        return Ok(PushOutcome::Moved);
    }
    Ok(PushOutcome::Rejected {
        reason: redact(stderr.trim()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A temporary directory, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("delivery-git-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init_repo(dir: &Path) {
        crate::lanes::worktree::isolate_test_env();
        run_git(dir, &["init", "-b", "main"]);
        run_git(dir, &["config", "user.email", "test@example.com"]);
        run_git(dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("README.md"), "init\n").unwrap();
        run_git(dir, &["add", "README.md"]);
        run_git(dir, &["commit", "-m", "initial"]);
    }

    #[tokio::test]
    async fn sync_merges_local_and_origin_main() {
        let tmp = TempDir::new();
        let origin = tmp.path().join("origin.git");
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&main_repo).unwrap();

        run_git(&origin, &["init", "--bare", "-b", "main"]);
        init_repo(&main_repo);
        run_git(
            &main_repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        run_git(&main_repo, &["push", "-u", "origin", "main"]);
        let start_commit = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let wt = tmp.path().join("wt-goal");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-1", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("goal.txt"), "goal work\n").unwrap();
        run_git(&wt, &["add", "goal.txt"]);
        run_git(&wt, &["commit", "-m", "goal commit"]);

        let other = tmp.path().join("other");
        run_git(
            tmp.path(),
            &["clone", origin.to_str().unwrap(), other.to_str().unwrap()],
        );
        run_git(&other, &["config", "user.email", "other@example.com"]);
        run_git(&other, &["config", "user.name", "Other"]);
        for i in 1..=3 {
            std::fs::write(other.join(format!("up-{i}.txt")), format!("{i}\n")).unwrap();
            run_git(&other, &["add", "."]);
            run_git(&other, &["commit", "-m", &format!("upstream {i}")]);
        }
        run_git(&other, &["push", "origin", "main"]);

        let res = sync(&wt, "main", &start_commit, Mode::Local).await.unwrap();
        let SyncOutcome::Merged { head } = res else {
            panic!("expected Merged, got {res:?}");
        };
        assert!(wt.join("up-3.txt").exists());
        assert!(wt.join("goal.txt").exists());
        assert_eq!(head, run_git(&wt, &["rev-parse", "HEAD"]));
    }

    #[tokio::test]
    async fn sync_conflict_and_repeat_call() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        let start_commit = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let wt = tmp.path().join("wt-conflict");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-c", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("README.md"), "goal edit\n").unwrap();
        run_git(&wt, &["add", "README.md"]);
        run_git(&wt, &["commit", "-m", "goal edit"]);

        std::fs::write(main_repo.join("README.md"), "main edit\n").unwrap();
        run_git(&main_repo, &["add", "README.md"]);
        run_git(&main_repo, &["commit", "-m", "main edit"]);

        let res1 = sync(&wt, "main", &start_commit, Mode::Local).await.unwrap();
        assert_eq!(
            res1,
            SyncOutcome::Conflict {
                files: vec!["README.md".to_owned()]
            }
        );

        let res2 = sync(&wt, "main", &start_commit, Mode::Local).await.unwrap();
        assert_eq!(res2, res1);
    }

    #[tokio::test]
    async fn sync_foreign_base_and_pr_mode_ignores_unpushed_local_main() {
        let tmp = TempDir::new();
        let origin = tmp.path().join("origin.git");
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&main_repo).unwrap();
        run_git(&origin, &["init", "--bare", "-b", "main"]);
        init_repo(&main_repo);
        run_git(
            &main_repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        run_git(&main_repo, &["push", "-u", "origin", "main"]);

        std::fs::write(main_repo.join("local-only.txt"), "local\n").unwrap();
        run_git(&main_repo, &["add", "local-only.txt"]);
        run_git(&main_repo, &["commit", "-m", "local only"]);

        let wt = tmp.path().join("wt-pr");
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "goal-pr",
                wt.to_str().unwrap(),
                "origin/main",
            ],
        );
        let origin_head = run_git(&wt, &["rev-parse", "HEAD"]);
        std::fs::write(wt.join("pr.txt"), "pr\n").unwrap();
        run_git(&wt, &["add", "pr.txt"]);
        run_git(&wt, &["commit", "-m", "pr commit"]);

        let res = sync(&wt, "main", &origin_head, Mode::Pr).await.unwrap();
        assert!(matches!(res, SyncOutcome::UpToDate { .. }));
        assert!(!wt.join("local-only.txt").exists());

        run_git(&main_repo, &["checkout", "-b", "feature-x", "origin/main"]);
        std::fs::write(main_repo.join("fx.txt"), "fx\n").unwrap();
        run_git(&main_repo, &["add", "fx.txt"]);
        run_git(&main_repo, &["commit", "-m", "foreign"]);
        let foreign_start = run_git(&main_repo, &["rev-parse", "HEAD"]);
        let wt_fx = tmp.path().join("wt-fx");
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "goal-fx",
                wt_fx.to_str().unwrap(),
                &foreign_start,
            ],
        );
        let res_fx = sync(&wt_fx, "main", &foreign_start, Mode::Local)
            .await
            .unwrap();
        assert!(matches!(res_fx, SyncOutcome::ForeignBase { commits } if !commits.is_empty()));
    }

    #[tokio::test]
    async fn sync_without_origin_remote_local_and_pr() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        let start_commit = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let wt = tmp.path().join("wt-no-origin");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-no", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("a.txt"), "a\n").unwrap();
        run_git(&wt, &["add", "a.txt"]);
        run_git(&wt, &["commit", "-m", "a"]);

        let res_local = sync(&wt, "main", &start_commit, Mode::Local).await.unwrap();
        assert!(matches!(res_local, SyncOutcome::UpToDate { .. }));
    }

    #[tokio::test]
    async fn sync_offline_origin_returns_head_and_merged() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        run_git(
            &main_repo,
            &["remote", "add", "origin", "/nonexistent/origin.git"],
        );
        let start_commit = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let wt = tmp.path().join("wt-off");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-off", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("g.txt"), "g\n").unwrap();
        run_git(&wt, &["add", "g.txt"]);
        run_git(&wt, &["commit", "-m", "g"]);

        std::fs::write(main_repo.join("m.txt"), "m\n").unwrap();
        run_git(&main_repo, &["add", "m.txt"]);
        run_git(&main_repo, &["commit", "-m", "m"]);

        let res = sync(&wt, "main", &start_commit, Mode::Local).await.unwrap();
        let SyncOutcome::Offline { head } = res else {
            panic!("expected Offline, got {res:?}");
        };
        assert!(wt.join("m.txt").exists());
        assert_eq!(head, run_git(&wt, &["rev-parse", "HEAD"]));
    }

    #[tokio::test]
    async fn land_local_preserves_unrelated_dirty_and_refuses_overlap() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);

        let wt = tmp.path().join("wt-land");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-land", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("changed.txt"), "new\n").unwrap();
        run_git(&wt, &["add", "changed.txt"]);
        run_git(&wt, &["commit", "-m", "add changed"]);
        let head = run_git(&wt, &["rev-parse", "HEAD"]);

        let dirty_path = main_repo.join("my notes.txt");
        std::fs::write(&dirty_path, b"keep me").unwrap();

        let res = land_local(&main_repo, &head, "main").await.unwrap();
        assert_eq!(res, LandOutcome::Landed);
        assert_eq!(std::fs::read(&dirty_path).unwrap(), b"keep me");
        assert_eq!(run_git(&main_repo, &["rev-parse", "main"]), head);

        let wt2 = tmp.path().join("wt-overlap");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-ov", wt2.to_str().unwrap()],
        );
        std::fs::write(wt2.join("overlap.txt"), "from goal\n").unwrap();
        run_git(&wt2, &["add", "overlap.txt"]);
        run_git(&wt2, &["commit", "-m", "overlap"]);
        let head2 = run_git(&wt2, &["rev-parse", "HEAD"]);

        std::fs::write(main_repo.join("overlap.txt"), "owner untracked\n").unwrap();
        let res2 = land_local(&main_repo, &head2, "main").await.unwrap();
        assert_eq!(
            res2,
            LandOutcome::Overlap {
                files: vec!["overlap.txt".to_owned()]
            }
        );
        assert_eq!(run_git(&main_repo, &["rev-parse", "main"]), head);
    }

    #[tokio::test]
    async fn land_local_keeps_ignored_file_and_reports_overlap() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        std::fs::write(main_repo.join(".gitignore"), ".env\n").unwrap();
        run_git(&main_repo, &["add", ".gitignore"]);
        run_git(&main_repo, &["commit", "-m", "gitignore"]);
        let main_head = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let wt = tmp.path().join("wt-ign");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-ign", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join(".env"), "SECRET=goal\n").unwrap();
        run_git(&wt, &["add", "-f", ".env"]);
        run_git(&wt, &["commit", "-m", "add .env"]);
        let head = run_git(&wt, &["rev-parse", "HEAD"]);

        std::fs::write(main_repo.join(".env"), b"SECRET=owner").unwrap();
        let res = land_local(&main_repo, &head, "main").await.unwrap();
        assert_eq!(
            res,
            LandOutcome::Overlap {
                files: vec![".env".to_owned()]
            }
        );
        assert_eq!(
            std::fs::read(main_repo.join(".env")).unwrap(),
            b"SECRET=owner"
        );
        assert_eq!(run_git(&main_repo, &["rev-parse", "main"]), main_head);
    }

    #[tokio::test]
    async fn land_local_detects_renamed_file_edited_by_owner() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        std::fs::write(main_repo.join("old.txt"), "line1\nline2\nline3\n").unwrap();
        run_git(&main_repo, &["add", "old.txt"]);
        run_git(&main_repo, &["commit", "-m", "add old"]);
        let main_head = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let wt = tmp.path().join("wt-ren");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-ren", wt.to_str().unwrap()],
        );
        run_git(&wt, &["mv", "old.txt", "new.txt"]);
        run_git(&wt, &["commit", "-m", "rename"]);
        let head = run_git(&wt, &["rev-parse", "HEAD"]);

        std::fs::write(main_repo.join("old.txt"), "owner edit\n").unwrap();
        let res = land_local(&main_repo, &head, "main").await.unwrap();
        let LandOutcome::Overlap { files } = res else {
            panic!("expected Overlap, got {res:?}");
        };
        assert!(files.contains(&"old.txt".to_owned()));
        assert_eq!(run_git(&main_repo, &["rev-parse", "main"]), main_head);
    }

    #[tokio::test]
    async fn merge_autostash_setting_leaves_staged_owner_changes_staged() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        std::fs::write(main_repo.join("notes.txt"), "one\n").unwrap();
        run_git(&main_repo, &["add", "notes.txt"]);
        run_git(&main_repo, &["commit", "-m", "notes"]);
        run_git(&main_repo, &["config", "merge.autoStash", "true"]);
        let wt = tmp.path().join("wt-stash");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-stash", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("goal.txt"), "goal\n").unwrap();
        run_git(&wt, &["add", "goal.txt"]);
        run_git(&wt, &["commit", "-m", "goal"]);
        let head = run_git(&wt, &["rev-parse", "HEAD"]);
        std::fs::write(main_repo.join("notes.txt"), "two\n").unwrap();
        run_git(&main_repo, &["add", "notes.txt"]);

        let result = land_local(&main_repo, &head, "main").await.unwrap();

        assert_eq!(result, LandOutcome::Landed);
        assert_eq!(
            run_git(&main_repo, &["diff", "--cached", "--name-only"]),
            "notes.txt"
        );
    }

    #[tokio::test]
    async fn land_local_when_target_not_checked_out() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        run_git(&main_repo, &["checkout", "-b", "other"]);

        let wt = tmp.path().join("wt-detached");
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "goal-noco",
                wt.to_str().unwrap(),
                "main",
            ],
        );
        std::fs::write(wt.join("f.txt"), "f\n").unwrap();
        run_git(&wt, &["add", "f.txt"]);
        run_git(&wt, &["commit", "-m", "f"]);
        let head = run_git(&wt, &["rev-parse", "HEAD"]);

        let res = land_local(&main_repo, &head, "main").await.unwrap();
        assert_eq!(res, LandOutcome::Landed);
        assert_eq!(run_git(&main_repo, &["rev-parse", "main"]), head);
    }

    #[tokio::test]
    async fn land_local_untracked_file_inside_changed_directory() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        let main_head = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let wt = tmp.path().join("wt-dir");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-dir", wt.to_str().unwrap()],
        );
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        std::fs::write(wt.join("sub/file.txt"), "goal\n").unwrap();
        run_git(&wt, &["add", "sub/file.txt"]);
        run_git(&wt, &["commit", "-m", "sub/file"]);
        let head = run_git(&wt, &["rev-parse", "HEAD"]);

        std::fs::create_dir_all(main_repo.join("sub")).unwrap();
        std::fs::write(main_repo.join("sub/file.txt"), "owner\n").unwrap();
        let res = land_local(&main_repo, &head, "main").await.unwrap();
        assert_eq!(
            res,
            LandOutcome::Overlap {
                files: vec!["sub/file.txt".to_owned()]
            }
        );
        assert_eq!(run_git(&main_repo, &["rev-parse", "main"]), main_head);
    }

    #[tokio::test]
    async fn land_local_and_sync_paths_with_spaces() {
        let tmp = TempDir::new();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        init_repo(&main_repo);
        let start_commit = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let wt = tmp.path().join("wt-spaces");
        run_git(
            &main_repo,
            &["worktree", "add", "-b", "goal-sp", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("space file.txt"), "goal\n").unwrap();
        run_git(&wt, &["add", "space file.txt"]);
        run_git(&wt, &["commit", "-m", "space file"]);

        let sync_res = sync(&wt, "main", &start_commit, Mode::Local).await.unwrap();
        let SyncOutcome::UpToDate { head } = sync_res else {
            panic!("expected UpToDate, got {sync_res:?}");
        };

        std::fs::write(main_repo.join("space file.txt"), "owner\n").unwrap();
        let land_res = land_local(&main_repo, &head, "main").await.unwrap();
        assert_eq!(
            land_res,
            LandOutcome::Overlap {
                files: vec!["space file.txt".to_owned()]
            }
        );
    }

    #[tokio::test]
    async fn push_target_detects_race_as_moved() {
        let tmp = TempDir::new();
        let origin = tmp.path().join("origin.git");
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&main_repo).unwrap();
        run_git(&origin, &["init", "--bare", "-b", "main"]);
        init_repo(&main_repo);
        run_git(
            &main_repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        run_git(&main_repo, &["push", "-u", "origin", "main"]);

        let other = tmp.path().join("other");
        run_git(
            tmp.path(),
            &["clone", origin.to_str().unwrap(), other.to_str().unwrap()],
        );
        run_git(&other, &["config", "user.email", "other@example.com"]);
        run_git(&other, &["config", "user.name", "Other"]);
        std::fs::write(other.join("race.txt"), "race\n").unwrap();
        run_git(&other, &["add", "race.txt"]);
        run_git(&other, &["commit", "-m", "race"]);
        run_git(&other, &["push", "origin", "main"]);

        std::fs::write(main_repo.join("local.txt"), "local\n").unwrap();
        run_git(&main_repo, &["add", "local.txt"]);
        run_git(&main_repo, &["commit", "-m", "local"]);
        let head = run_git(&main_repo, &["rev-parse", "HEAD"]);

        let res = push_target(&main_repo, &head, "main").await.unwrap();
        assert_eq!(res, PushOutcome::Moved);
    }
}
