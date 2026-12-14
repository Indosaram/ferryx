//! Isolated Land: replays an agent worktree's branch onto a fresh `origin/<base>` inside a
//! temporary clone and pushes the result, without ever reading or writing the primary checkout's
//! working tree or `.git/index`.
//!
//! The temporary clone lives in `<managed-root>/.land-tmp/<id>` (same volume as the repository),
//! is created with `git clone --reference <common-git-dir> --dissociate --no-checkout`, so a
//! `git gc` in the source repository mid-land cannot break its alternates, and is removed by an
//! RAII guard on every exit path, panics included.
//!
//! Every git child runs with the inherited `GIT_*` relocation variables cleared,
//! `GIT_TERMINAL_PROMPT=0`, `GIT_OPTIONAL_LOCKS=0`, `LC_ALL=C`, a wall-clock deadline and bounded
//! output. The push is `git push --atomic origin HEAD:refs/heads/<base>` with
//! `credential.interactive=never`: never `--force`, never a `+` refspec, never notes or
//! checkpoint refs. A clean non-fast-forward rejection (upstream moved between fetch and push) is
//! re-fetched and replayed at most [`LAND_MAX_PUSH_RACE_RETRIES`] times; a push whose outcome is
//! indeterminate is a terminal `OPERATION_OUTCOME_UNKNOWN` and is never retried.

use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::ipc::github_pr_write::{
    authorize_write, check_head_fence, claim_write, outcome_unknown, record_write, release_write,
    sha256_hex, ApprovalLedger, CallerOrigin, WriteAction, WriteConfirmation, WriteLedger,
};
use crate::ipc::worktree::GIT_HEAD_MOVED;
use crate::remote::machine_protocol::{GitWriteOp, GitWriteReceipt, GitWriteStatus};
use crate::worktree::git::normalize_path_for_git;
use crate::worktree::naming::validate_setup_command;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Tauri event carrying [`LandProgress`].
pub const WORKTREE_LAND_PROGRESS_EVENT: &str = "worktree_land_progress";
/// Fresh re-fetch + replay cycles after a clean non-fast-forward rejection.
pub const LAND_MAX_PUSH_RACE_RETRIES: u32 = 2;
/// Directory under the managed worktree root that holds temporary Land clones.
pub const LAND_TMP_DIR: &str = ".land-tmp";

/// Local-only ref in the temporary clone holding the fetched agent branch.
const LAND_HEAD_REF: &str = "refs/ferryx-land/head";
const LAND_GIT_TIMEOUT: Duration = Duration::from_secs(300);
const LAND_PUSH_TIMEOUT: Duration = Duration::from_secs(120);
const LAND_CHECK_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const LAND_MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const LAND_MAX_STDERR_BYTES: usize = 64 * 1024;
const LAND_CHECK_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const CHECK_TAIL_CHARS: usize = 4000;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const DRAIN_GRACE: Duration = Duration::from_secs(5);
/// Inherited `GIT_*` variables that select the SSH transport rather than relocate the repository.
const KEPT_GIT_ENV: [&str; 2] = ["GIT_SSH", "GIT_SSH_COMMAND"];

/// One finished child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRun {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl GitRun {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// A child that did not finish with an exit status Land can read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRunError {
    Spawn(String),
    Timeout,
    OutputLimit,
}

/// Where a Land is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LandStage {
    Cloning,
    Replaying,
    Checking,
    Pushing,
    RaceRetry,
    Landed,
    Conflict,
    Failed,
}

/// One progress step, modeled on the disk-scan progress event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandProgress {
    pub request_id: String,
    pub stage: LandStage,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
}

/// How a Land ended without an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LandResult {
    /// The replayed commits are on `origin/<base>`.
    #[serde(rename_all = "camelCase")]
    Landed {
        receipt: GitWriteReceipt,
        replayed_shas: Vec<String>,
        skipped_duplicate_shas: Vec<String>,
        skipped_merge_shas: Vec<String>,
        push_attempts: u32,
    },
    /// Every commit of the branch is already upstream; nothing was pushed.
    #[serde(rename_all = "camelCase")]
    UpToDate { upstream_head: String },
    /// A commit did not apply on the fresh upstream; nothing was pushed.
    #[serde(rename_all = "camelCase")]
    Conflict {
        offending_sha: String,
        conflicting_paths: Vec<String>,
        remaining_shas: Vec<String>,
        upstream_head: String,
    },
    /// The configured landing check failed inside the temporary clone; nothing was pushed.
    #[serde(rename_all = "camelCase")]
    CheckFailed {
        exit_code: Option<i32>,
        output_tail: String,
    },
    /// Upstream kept moving through every retry; nothing was pushed.
    #[serde(rename_all = "camelCase")]
    PushRaceExhausted {
        push_attempts: u32,
        upstream_head: String,
    },
}

/// The side effects a Land reports or performs outside its temporary clone.
pub trait LandIo {
    fn progress(&self, _progress: &LandProgress) {}

    /// Sees every argv handed to git, the push included.
    fn observe(&self, _argv: &[String]) {}

    /// Runs the one push argv inside the temporary clone.
    fn push(&self, clone: &Path, argv: &[String]) -> Result<GitRun, GitRunError> {
        run_land_git(clone, argv, None, LAND_PUSH_TIMEOUT)
    }

    /// The lane settle compatibility hook: called once, after the landed receipt is recorded.
    fn landed(&self, _receipt: &GitWriteReceipt) {}
}

/// A Land nobody watches.
pub struct SilentLandIo;

impl LandIo for SilentLandIo {}

/// What to land and on whose behalf. `worktree` is the jailed agent worktree the caller resolved
/// from `(workspace_id, slug)`; `managed_root` is its repository's managed worktree directory.
pub struct LandRequest<'a> {
    pub worktree: &'a Path,
    pub managed_root: &'a Path,
    pub confirmation: &'a WriteConfirmation,
    pub origin: &'a CallerOrigin,
    pub approvals: Option<&'a dyn ApprovalLedger>,
    pub check_command: Option<&'a str>,
}

/// Runs `git <args>` in `cwd` with a cleared `GIT_*` environment, a deadline and bounded output.
pub fn run_land_git(
    cwd: &Path,
    args: &[String],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitRun, GitRunError> {
    let mut command = crate::util::no_window_command("git");
    command.args(args);
    run_bounded(command, cwd, stdin, timeout, LAND_MAX_OUTPUT_BYTES)
}

fn run_bounded(
    mut command: Command,
    cwd: &Path,
    stdin: Option<&[u8]>,
    timeout: Duration,
    max_stdout: usize,
) -> Result<GitRun, GitRunError> {
    for (name, _) in std::env::vars_os() {
        let relocating = name
            .to_str()
            .is_some_and(|name| name.starts_with("GIT_") && !KEPT_GIT_ENV.contains(&name));
        if relocating {
            command.env_remove(&name);
        }
    }
    command
        .current_dir(normalize_path_for_git(cwd))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .env_remove("LANGUAGE")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| GitRunError::Spawn(error.kind().to_string()))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let (sender, receiver) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, max_stdout, true, sender.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, LAND_MAX_STDERR_BYTES, false, sender.clone());
    }
    drop(sender);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(GitRunError::Timeout);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(GitRunError::Spawn(error.kind().to_string()));
            }
        }
    };

    // The readers own the pipes; a grandchild holding one open gets a grace period, not forever.
    let mut stdout = None;
    let mut stderr = None;
    let drain_deadline = Instant::now() + DRAIN_GRACE;
    while stdout.is_none() || stderr.is_none() {
        match receiver.recv_timeout(drain_deadline.saturating_duration_since(Instant::now())) {
            Ok((true, captured)) => stdout = Some(captured),
            Ok((false, captured)) => stderr = Some(captured),
            Err(_) => break,
        }
    }
    let stdout = match stdout {
        Some(Some(bytes)) => bytes,
        Some(None) => return Err(GitRunError::OutputLimit),
        None => return Err(GitRunError::Timeout),
    };
    Ok(GitRun {
        success: status.success(),
        code: status.code(),
        stdout,
        stderr: stderr.flatten().unwrap_or_default(),
    })
}

/// Reads one pipe to its end. Past `cap` it keeps draining so the child can exit, and reports
/// `None` instead of a silently cut payload.
fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
    cap: usize,
    is_stdout: bool,
    sender: mpsc::Sender<(bool, Option<Vec<u8>>)>,
) {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut exceeded = false;
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if exceeded || bytes.len() + read > cap {
                        exceeded = true;
                        continue;
                    }
                    bytes.extend_from_slice(&chunk[..read]);
                }
            }
        }
        let _ = sender.send((is_stdout, (!exceeded).then_some(bytes)));
    });
}

/// The git subcommand of an argv, past any leading `-c key=value` pairs.
fn git_verb<S: AsRef<str>>(args: &[S]) -> String {
    let mut skip = false;
    for arg in args {
        let arg = arg.as_ref();
        if skip {
            skip = false;
        } else if arg == "-c" {
            skip = true;
        } else {
            return arg.to_string();
        }
    }
    String::new()
}

fn run_error<S: AsRef<str>>(args: &[S], error: GitRunError) -> IpcError {
    let verb = git_verb(args);
    match error {
        GitRunError::Timeout => IpcError::new(
            IpcErrorCode::Timeout,
            format!("git {verb} timed out during Land."),
        ),
        GitRunError::OutputLimit => IpcError::new(
            IpcErrorCode::OutputLimitExceeded,
            format!("git {verb} printed more output than Land reads."),
        ),
        GitRunError::Spawn(kind) => IpcError::new(
            IpcErrorCode::IoError,
            format!("could not run git {verb}: {kind}"),
        ),
    }
}

fn failed<S: AsRef<str>>(args: &[S], run: &GitRun) -> IpcError {
    IpcError::new(
        IpcErrorCode::InternalError,
        format!("git {} failed during Land.", git_verb(args)),
    )
    .with_details(serde_json::json!({ "exitCode": run.code }))
}

struct Runner<'a> {
    io: &'a dyn LandIo,
}

impl Runner<'_> {
    fn run_with_input(
        &self,
        cwd: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<GitRun, IpcError> {
        let argv: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        self.io.observe(&argv);
        run_land_git(cwd, &argv, stdin, LAND_GIT_TIMEOUT)
            .map_err(|error| run_error(argv.as_slice(), error))
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> Result<GitRun, IpcError> {
        self.run_with_input(cwd, args, None)
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> Result<GitRun, IpcError> {
        let run = self.git(cwd, args)?;
        if run.success {
            Ok(run)
        } else {
            Err(failed(args, &run))
        }
    }

    fn text(&self, cwd: &Path, args: &[&str]) -> Result<String, IpcError> {
        Ok(self.ok(cwd, args)?.stdout_text())
    }
}

/// The temporary clone directory; removed on drop, so every return and panic cleans it up.
struct LandTempDir {
    root: PathBuf,
    name: String,
    path: PathBuf,
}

impl LandTempDir {
    fn create(managed_root: &Path, request_id: &str) -> Result<Self, IpcError> {
        let io_error = |error: std::io::Error| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!(
                    "could not prepare the temporary Land directory: {}",
                    error.kind()
                ),
            )
        };
        let root = managed_root.join(LAND_TMP_DIR);
        std::fs::create_dir_all(&root).map_err(io_error)?;
        if !std::fs::symlink_metadata(&root).map_err(io_error)?.is_dir() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "The temporary Land directory is not a plain directory.",
            ));
        }
        // A digest names the directory, so no request id text reaches the filesystem.
        let name = sha256_hex(request_id.as_bytes())[..16].to_string();
        let path = root.join(&name);
        if std::fs::symlink_metadata(&path).is_ok() {
            remove_tree(&path);
        }
        Ok(Self { root, name, path })
    }
}

impl Drop for LandTempDir {
    fn drop(&mut self) {
        remove_tree(&self.path);
        let _ = std::fs::remove_dir(&self.root);
    }
}

fn remove_tree(path: &Path) {
    let result = std::fs::remove_dir_all(path);
    #[cfg(windows)]
    let result = result.or_else(|_| {
        clear_readonly(path);
        std::fs::remove_dir_all(path)
    });
    match result {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, "the temporary Land clone could not be removed"),
    }
}

/// Git writes its pack files read-only, which Windows refuses to delete.
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(path: &Path) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        if metadata.is_dir() {
            clear_readonly(&child);
        } else if metadata.permissions().readonly() {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(&child, permissions);
        }
    }
}

/// How a Land run ended before the receipt is settled.
enum Settled {
    Written(LandResult),
    NotWritten(LandResult),
}

enum Failure {
    NotWritten(IpcError),
    /// The push may have reached the remote.
    Unknown,
}

impl From<IpcError> for Failure {
    fn from(error: IpcError) -> Self {
        Self::NotWritten(error)
    }
}

fn report(
    io: &dyn LandIo,
    request_id: &str,
    stage: LandStage,
    attempt: u32,
    step: Option<(usize, usize)>,
) {
    io.progress(&LandProgress {
        request_id: request_id.to_string(),
        stage,
        attempt,
        completed: step.map(|(completed, _)| completed),
        total: step.map(|(_, total)| total),
    });
}

/// Lands the confirmed agent branch onto `origin/<base>`. See the module documentation.
pub fn land(
    request: &LandRequest<'_>,
    ledger: &WriteLedger<'_>,
    io: &dyn LandIo,
) -> Result<LandResult, IpcError> {
    let confirmation = request.confirmation;
    authorize_write(
        request.origin,
        request.approvals,
        confirmation,
        WriteAction::Land,
        &ledger.repo_id,
    )?;
    let check_command = match request.check_command {
        Some(command) => {
            validate_setup_command(command).map_err(|error| {
                IpcError::new(IpcErrorCode::InvalidArgument, error.reason)
                    .with_details(serde_json::json!({ "reason": "invalid_check_command" }))
            })?;
            Some(command.trim())
        }
        None => None,
    };
    let request_id = confirmation.request_id.as_str();
    let digest = sha256_hex(
        serde_json::json!([confirmation.confirmation_digest, check_command])
            .to_string()
            .as_bytes(),
    );
    if let Some(stored) = claim_write(ledger, WriteAction::Land, request_id, &digest)? {
        return serde_json::from_value(stored).map_err(|_| outcome_unknown(request_id));
    }
    match run_land(request, check_command, ledger, io) {
        Ok(Settled::Written(result)) => {
            record_write(ledger, WriteAction::Land, request_id, &result, false)?;
            if let LandResult::Landed { receipt, .. } = &result {
                io.landed(receipt);
            }
            report(io, request_id, LandStage::Landed, 0, None);
            Ok(result)
        }
        Ok(Settled::NotWritten(result)) => {
            release_write(ledger, WriteAction::Land, request_id);
            let stage = match result {
                LandResult::UpToDate { .. } => LandStage::Landed,
                LandResult::Conflict { .. } => LandStage::Conflict,
                _ => LandStage::Failed,
            };
            report(io, request_id, stage, 0, None);
            Ok(result)
        }
        Err(Failure::NotWritten(error)) => {
            release_write(ledger, WriteAction::Land, request_id);
            report(io, request_id, LandStage::Failed, 0, None);
            Err(error)
        }
        Err(Failure::Unknown) => {
            report(io, request_id, LandStage::Failed, 0, None);
            let receipt = GitWriteReceipt {
                request_id: request_id.to_string(),
                op: GitWriteOp::Land,
                repo_id: ledger.repo_id.clone(),
                branch: confirmation.base_branch.clone(),
                expected_head: Some(confirmation.expected_head_sha.clone()),
                resulting_head: None,
                remote_ref: Some(format!("origin:refs/heads/{}", confirmation.base_branch)),
                status: GitWriteStatus::Unknown,
                recorded_at_ms: ledger.now_ms,
            };
            record_write(ledger, WriteAction::Land, request_id, &receipt, true)?;
            Err(outcome_unknown(request_id))
        }
    }
}

fn run_land(
    request: &LandRequest<'_>,
    check_command: Option<&str>,
    ledger: &WriteLedger<'_>,
    io: &dyn LandIo,
) -> Result<Settled, Failure> {
    let confirmation = request.confirmation;
    let request_id = confirmation.request_id.as_str();
    let base = confirmation.base_branch.as_str();
    let expected = confirmation.expected_head_sha.as_str();
    let worktree = request.worktree;
    let runner = Runner { io };

    // Read-only probes of the agent worktree; the primary checkout is never a cwd.
    check_head_fence(confirmation, |args| runner.text(worktree, args))?;
    let identity = committer_overrides(&runner, worktree)?;
    let common_dir = common_git_dir(&runner, worktree)?;
    let origin_url = origin_url(&runner, worktree)?;

    let scratch = LandTempDir::create(request.managed_root, request_id)?;
    report(io, request_id, LandStage::Cloning, 0, None);
    runner.ok(
        &scratch.root,
        &[
            "-c",
            "credential.interactive=never",
            "clone",
            "--quiet",
            "--no-tags",
            "--no-checkout",
            "--reference",
            common_dir.as_str(),
            "--dissociate",
            "--",
            origin_url.as_str(),
            scratch.name.as_str(),
        ],
    )?;
    let clone = scratch.path.as_path();
    let head_refspec = format!("refs/heads/{}:{LAND_HEAD_REF}", confirmation.head_branch);
    runner.ok(
        clone,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            common_dir.as_str(),
            head_refspec.as_str(),
        ],
    )?;
    if !runner
        .git(
            clone,
            &["merge-base", "--is-ancestor", expected, LAND_HEAD_REF],
        )?
        .success
    {
        return Err(Failure::NotWritten(
            IpcError::new(
                IpcErrorCode::Custom(GIT_HEAD_MOVED.to_string()),
                "The branch no longer contains the confirmed head.",
            )
            .with_details(serde_json::json!({ "expected": expected })),
        ));
    }

    let upstream_ref = format!("refs/remotes/origin/{base}");
    let push_refspec = format!("HEAD:refs/heads/{base}");
    let mut upstream_head = String::new();
    for attempt in 0..=LAND_MAX_PUSH_RACE_RETRIES {
        if attempt > 0 {
            report(io, request_id, LandStage::RaceRetry, attempt, None);
            runner.ok(
                clone,
                &[
                    "-c",
                    "credential.interactive=never",
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "origin",
                ],
            )?;
        }
        upstream_head = resolve_upstream(&runner, clone, &upstream_ref, base)?;
        let plan = plan_replay(&runner, clone, &upstream_ref, expected)?;
        if plan.replay.is_empty() {
            return Ok(Settled::NotWritten(LandResult::UpToDate { upstream_head }));
        }
        runner.ok(
            clone,
            &["checkout", "--quiet", "--detach", upstream_head.as_str()],
        )?;
        let mut duplicates = plan.duplicates;
        let mut replayed = Vec::new();
        for (index, commit) in plan.replay.iter().enumerate() {
            report(
                io,
                request_id,
                LandStage::Replaying,
                attempt,
                Some((index, plan.replay.len())),
            );
            let mut args: Vec<&str> = identity.iter().map(String::as_str).collect();
            args.extend(["cherry-pick", "--allow-empty", commit.as_str()]);
            if runner.git(clone, &args)?.success {
                replayed.push(commit.clone());
                continue;
            }
            let unmerged = runner.text(clone, &["diff", "--name-only", "--diff-filter=U", "-z"])?;
            let conflicting_paths: Vec<String> = unmerged
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect();
            if !conflicting_paths.is_empty() {
                let _ = runner.git(clone, &["cherry-pick", "--abort"]);
                return Ok(Settled::NotWritten(LandResult::Conflict {
                    offending_sha: commit.clone(),
                    conflicting_paths,
                    remaining_shas: plan.replay[index + 1..].to_vec(),
                    upstream_head,
                }));
            }
            // Applied cleanly to nothing: an equivalent change is already upstream.
            if runner.git(clone, &["diff", "--cached", "--quiet"])?.success {
                runner.ok(clone, &["cherry-pick", "--skip"])?;
                duplicates.push(commit.clone());
                continue;
            }
            let _ = runner.git(clone, &["cherry-pick", "--abort"]);
            return Err(Failure::NotWritten(IpcError::new(
                IpcErrorCode::InternalError,
                "git cherry-pick failed during Land.",
            )));
        }
        if replayed.is_empty() {
            return Ok(Settled::NotWritten(LandResult::UpToDate { upstream_head }));
        }
        if let Some(command) = check_command {
            report(io, request_id, LandStage::Checking, attempt, None);
            if let Some(failed) = run_check(clone, command)? {
                return Ok(Settled::NotWritten(failed));
            }
        }
        let landed_head = runner
            .text(clone, &["rev-parse", "--verify", "HEAD"])?
            .trim()
            .to_string();

        report(io, request_id, LandStage::Pushing, attempt, None);
        let argv: Vec<String> = [
            "-c",
            "credential.interactive=never",
            "push",
            "--atomic",
            "--porcelain",
            "origin",
            push_refspec.as_str(),
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        io.observe(&argv);
        let Ok(pushed) = io.push(clone, &argv) else {
            return Err(Failure::Unknown);
        };
        if pushed.success {
            return Ok(Settled::Written(LandResult::Landed {
                receipt: GitWriteReceipt {
                    request_id: request_id.to_string(),
                    op: GitWriteOp::Land,
                    repo_id: ledger.repo_id.clone(),
                    branch: base.to_string(),
                    expected_head: Some(expected.to_string()),
                    resulting_head: Some(landed_head),
                    remote_ref: Some(format!("origin:refs/heads/{base}")),
                    status: GitWriteStatus::Applied,
                    recorded_at_ms: ledger.now_ms,
                },
                replayed_shas: replayed,
                skipped_duplicate_shas: duplicates,
                skipped_merge_shas: plan.merges,
                push_attempts: attempt + 1,
            }));
        }
        // `--porcelain` flags every rejected ref with `!`; the flag is never translated.
        let stdout = pushed.stdout_text();
        let rejected: Vec<&str> = stdout
            .lines()
            .filter(|line| line.starts_with('!'))
            .collect();
        if rejected.is_empty() {
            return Err(Failure::Unknown);
        }
        if !rejected.iter().all(|line| is_push_race(line)) {
            let reasons: Vec<&str> = rejected
                .iter()
                .filter_map(|line| line.split('\t').nth(2))
                .collect();
            return Err(Failure::NotWritten(
                IpcError::new(
                    IpcErrorCode::GitPushRejected,
                    "The remote rejected the landing push.",
                )
                .with_details(serde_json::json!({ "rejected": reasons })),
            ));
        }
    }
    Ok(Settled::NotWritten(LandResult::PushRaceExhausted {
        push_attempts: LAND_MAX_PUSH_RACE_RETRIES + 1,
        upstream_head,
    }))
}

/// A rejection that only means upstream moved after the fetch.
fn is_push_race(porcelain_line: &str) -> bool {
    porcelain_line.contains("(fetch first)") || porcelain_line.contains("(non-fast-forward)")
}

/// `-c` overrides carrying the repository's committer identity and signing setup (whether to
/// sign, which key, and which signing backend) into the temporary clone, which has no repository
/// config of its own.
fn committer_overrides(runner: &Runner<'_>, worktree: &Path) -> Result<Vec<String>, Failure> {
    let mut overrides = Vec::new();
    for key in [
        "user.name",
        "user.email",
        "commit.gpgsign",
        "user.signingkey",
        "gpg.format",
    ] {
        let read = runner.git(worktree, &["config", "--get", key])?;
        let value = read.stdout_text().trim().to_string();
        if read.success && !value.is_empty() && !value.chars().any(char::is_control) {
            overrides.push("-c".to_string());
            overrides.push(format!("{key}={value}"));
        }
    }
    Ok(overrides)
}

/// The repository's common git directory, canonical and without a Windows verbatim prefix so it
/// is safe as a `--reference` alternate.
fn common_git_dir(runner: &Runner<'_>, worktree: &Path) -> Result<String, Failure> {
    let raw = runner.text(worktree, &["rev-parse", "--git-common-dir"])?;
    let canonical = std::fs::canonicalize(worktree.join(raw.trim_end_matches(['\r', '\n'])))
        .map_err(|error| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!(
                    "could not resolve the repository object store: {}",
                    error.kind()
                ),
            )
        })?;
    let normalized = normalize_path_for_git(&canonical);
    match normalized.to_str() {
        Some(text) if !text.starts_with('-') && !text.chars().any(char::is_control) => {
            Ok(text.to_string())
        }
        _ => Err(Failure::NotWritten(IpcError::new(
            IpcErrorCode::Unsupported,
            "The repository's object store path cannot be handed to git.",
        ))),
    }
}

fn origin_url(runner: &Runner<'_>, worktree: &Path) -> Result<String, Failure> {
    let no_remote = || {
        Failure::NotWritten(IpcError::new(
            IpcErrorCode::GitNoRemote,
            "This project has no usable 'origin' remote to land on.",
        ))
    };
    let read = runner.git(worktree, &["remote", "get-url", "origin"])?;
    let url = read.stdout_text().trim().to_string();
    if !read.success || url.is_empty() || url.starts_with('-') || url.chars().any(char::is_control)
    {
        return Err(no_remote());
    }
    Ok(url)
}

fn resolve_upstream(
    runner: &Runner<'_>,
    clone: &Path,
    upstream_ref: &str,
    base: &str,
) -> Result<String, Failure> {
    let spec = format!("{upstream_ref}^{{commit}}");
    let read = runner.git(clone, &["rev-parse", "--verify", "--quiet", spec.as_str()])?;
    if !read.success {
        return Err(Failure::NotWritten(IpcError::new(
            IpcErrorCode::NotFound,
            format!("The remote has no branch '{base}' to land on."),
        )));
    }
    Ok(read.stdout_text().trim().to_string())
}

struct ReplayPlan {
    replay: Vec<String>,
    duplicates: Vec<String>,
    merges: Vec<String>,
}

/// The branch's first-parent commits not yet on `upstream_ref`, in order, minus those whose stable
/// patch id already landed upstream since the merge base. A merge commit is skipped when it only
/// brings upstream history in and refused otherwise, because replaying it would drop that history.
fn plan_replay(
    runner: &Runner<'_>,
    clone: &Path,
    upstream_ref: &str,
    expected: &str,
) -> Result<ReplayPlan, Failure> {
    let range = format!("{upstream_ref}..{expected}");
    let listed = runner.text(
        clone,
        &[
            "log",
            "--reverse",
            "--first-parent",
            "--format=%H %P",
            range.as_str(),
        ],
    )?;
    let mut candidates = Vec::new();
    let mut merges = Vec::new();
    for line in listed.lines() {
        let mut fields = line.split_whitespace();
        let Some(commit) = fields.next() else {
            continue;
        };
        let parents: Vec<&str> = fields.collect();
        if parents.len() > 1 {
            for parent in &parents[1..] {
                if !runner
                    .git(
                        clone,
                        &["merge-base", "--is-ancestor", *parent, upstream_ref],
                    )?
                    .success
                {
                    return Err(Failure::NotWritten(
                        IpcError::new(
                            IpcErrorCode::Unsupported,
                            "Land replays a branch's own commits, and this branch merges history that is not on the base branch.",
                        )
                        .with_details(serde_json::json!({ "mergeSha": commit })),
                    ));
                }
            }
            merges.push(commit.to_string());
            continue;
        }
        candidates.push(commit.to_string());
    }
    if candidates.is_empty() {
        return Ok(ReplayPlan {
            replay: candidates,
            duplicates: Vec::new(),
            merges,
        });
    }
    let merge_base = runner
        .text(clone, &["merge-base", upstream_ref, expected])?
        .trim()
        .to_string();
    let landed: HashSet<String> =
        patch_ids(runner, clone, &format!("{merge_base}..{upstream_ref}"))?
            .into_values()
            .collect();
    let candidate_ids = patch_ids(runner, clone, &range)?;
    let (duplicates, replay): (Vec<String>, Vec<String>) =
        candidates.into_iter().partition(|commit| {
            candidate_ids
                .get(commit)
                .is_some_and(|id| landed.contains(id))
        });
    Ok(ReplayPlan {
        replay,
        duplicates,
        merges,
    })
}

/// `commit -> git patch-id --stable` for every non-merge commit in `range`.
fn patch_ids(
    runner: &Runner<'_>,
    clone: &Path,
    range: &str,
) -> Result<HashMap<String, String>, Failure> {
    let log = runner.ok(
        clone,
        &[
            "log",
            "-p",
            "--pretty=medium",
            "--no-decorate",
            "--no-show-signature",
            "--no-merges",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            range,
        ],
    )?;
    if log.stdout.is_empty() {
        return Ok(HashMap::new());
    }
    let args = ["patch-id", "--stable"];
    let ids = runner.run_with_input(clone, &args, Some(&log.stdout))?;
    if !ids.success {
        return Err(Failure::NotWritten(failed(&args, &ids)));
    }
    Ok(ids
        .stdout_text()
        .lines()
        .filter_map(|line| {
            let (id, commit) = line.split_once(' ')?;
            Some((commit.trim().to_string(), id.to_string()))
        })
        .collect())
}

#[cfg(not(windows))]
fn check_shell(command: &str) -> Command {
    let mut shell = crate::util::no_window_command("/bin/sh");
    shell.args(["-c", command]);
    shell
}

#[cfg(windows)]
fn check_shell(command: &str) -> Command {
    let encoded = crate::terminal::shell::powershell_encoded_command(command);
    let mut shell = crate::util::no_window_command("powershell.exe");
    shell.args([
        "-NoProfile",
        "-NonInteractive",
        "-EncodedCommand",
        encoded.as_str(),
    ]);
    shell
}

/// Runs the landing check inside the temporary clone. `Some` is the failure to report.
fn run_check(clone: &Path, command: &str) -> Result<Option<LandResult>, Failure> {
    let (exit_code, output) = match run_bounded(
        check_shell(command),
        clone,
        None,
        LAND_CHECK_TIMEOUT,
        LAND_CHECK_MAX_OUTPUT_BYTES,
    ) {
        Ok(run) if run.success => return Ok(None),
        Ok(run) => (run.code, [run.stdout, run.stderr].concat()),
        Err(GitRunError::Timeout) => (None, b"The landing check timed out.".to_vec()),
        Err(GitRunError::OutputLimit) => (
            None,
            b"The landing check printed more output than Land keeps.".to_vec(),
        ),
        Err(GitRunError::Spawn(kind)) => {
            return Err(Failure::NotWritten(IpcError::new(
                IpcErrorCode::IoError,
                format!("could not start the landing check: {kind}"),
            )))
        }
    };
    Ok(Some(LandResult::CheckFailed {
        exit_code,
        output_tail: output_tail(&output, clone),
    }))
}

/// The last [`CHECK_TAIL_CHARS`] characters of the check's output, with the temporary clone's
/// path, ANSI sequences, control and bidi characters removed.
fn output_tail(output: &[u8], clone: &Path) -> String {
    let text = String::from_utf8_lossy(output).replace(clone.to_string_lossy().as_ref(), ".");
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                for next in chars.by_ref().skip(1) {
                    if next.is_ascii_alphabetic() || next == '~' {
                        break;
                    }
                }
            }
            continue;
        }
        if matches!(ch, '\n' | '\t') || !(ch.is_control() || is_bidi_control(ch)) {
            clean.push(ch);
        }
    }
    let count = clean.chars().count();
    clean
        .chars()
        .skip(count.saturating_sub(CHECK_TAIL_CHARS))
        .collect()
}

fn is_bidi_control(ch: char) -> bool {
    matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::github_pr_write::{AUTONOMOUS_MERGE_FORBIDDEN, CONFIRMATION_DIGEST_MISMATCH};
    use crate::remote::companion_state::CompanionStateStore;
    use crate::worktree::git::run_git;
    use std::cell::{Cell, RefCell};
    use std::fs;

    const REPO_ID: &str = "ws1/ws1/feat";
    const BRANCH: &str = "ferryx/ws1/feat";
    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn git(cwd: &Path, args: &[&str]) -> String {
        let mut full = vec![
            "-c",
            "user.name=Ferryx",
            "-c",
            "user.email=test@ferryx.invalid",
            "-c",
            "commit.gpgsign=false",
        ];
        full.extend_from_slice(args);
        run_git(cwd, &full).unwrap()
    }

    fn commit(cwd: &Path, file: &str, text: &str, message: &str) -> String {
        fs::write(cwd.join(file), text).unwrap();
        git(cwd, &["add", "--", file]);
        git(cwd, &["commit", "-q", "--no-gpg-sign", "-m", message]);
        git(cwd, &["rev-parse", "HEAD"]).trim().to_string()
    }

    struct Fixture {
        dir: tempfile::TempDir,
        bare: PathBuf,
        primary: PathBuf,
        worktree: PathBuf,
        managed: PathBuf,
        store: CompanionStateStore,
    }

    /// A bare origin, a primary checkout with tracked, staged and untracked edits plus local notes
    /// and checkpoint refs, and a managed agent worktree on its own branch.
    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        let primary = dir.path().join("primary");
        fs::create_dir(&primary).unwrap();
        git(&primary, &["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.name", "Ferryx"),
            ("user.email", "test@ferryx.invalid"),
            ("commit.gpgsign", "false"),
        ] {
            git(&primary, &["config", key, value]);
        }
        git(
            &primary,
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        fs::create_dir_all(primary.join(".git").join("info")).unwrap();
        fs::write(
            primary.join(".git").join("info").join("exclude"),
            ".ferryx-worktrees/\n",
        )
        .unwrap();
        commit(&primary, "shared.txt", "one\ntwo\nthree\n", "base");
        git(&primary, &["push", "-q", "origin", "main"]);
        let managed = primary.join(".ferryx-worktrees");
        let worktree = managed.join("ws1").join("feat");
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                BRANCH,
                worktree.to_str().unwrap(),
            ],
        );

        fs::write(primary.join("shared.txt"), "one\ntwo\nthree\nlocal edit\n").unwrap();
        fs::write(primary.join("staged.txt"), "staged\n").unwrap();
        git(&primary, &["add", "staged.txt"]);
        fs::write(primary.join("untracked.txt"), "untracked\n").unwrap();
        git(
            &primary,
            &[
                "notes",
                "--ref",
                "ferryx",
                "add",
                "-m",
                "private note",
                "HEAD",
            ],
        );
        git(
            &primary,
            &["update-ref", "refs/ferryx/checkpoints/one", "HEAD"],
        );

        let store =
            CompanionStateStore::open(dir.path().join("state").join("team-machine-state.v1.json"))
                .unwrap();
        Fixture {
            dir,
            bare,
            primary,
            worktree,
            managed,
            store,
        }
    }

    /// Byte fingerprints of the primary checkout's dirty files, index, HEAD and branch.
    fn fingerprint(fx: &Fixture) -> Vec<(String, String)> {
        let mut prints: Vec<(String, String)> = [
            "shared.txt",
            "staged.txt",
            "untracked.txt",
            ".git/index",
            ".git/HEAD",
        ]
        .iter()
        .map(|name| {
            (
                name.to_string(),
                sha256_hex(&fs::read(fx.primary.join(name)).unwrap()),
            )
        })
        .collect();
        prints.push((
            "main".into(),
            git(&fx.primary, &["rev-parse", "refs/heads/main"]),
        ));
        prints
    }

    /// Pushes one commit to the bare remote's `main` from a fresh clone.
    fn advance_remote(fx: &Fixture, label: &str, file: &str, text: &str) -> String {
        let clone = fx.dir.path().join(format!("upstream-{label}"));
        git(
            fx.dir.path(),
            &[
                "clone",
                "-q",
                fx.bare.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let sha = commit(&clone, file, text, label);
        git(&clone, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        sha
    }

    fn remote_main(fx: &Fixture) -> String {
        git(&fx.bare, &["rev-parse", "refs/heads/main"])
            .trim()
            .to_string()
    }

    fn confirm(fx: &Fixture, request_id: &str) -> WriteConfirmation {
        let mut confirmation = WriteConfirmation {
            repo_id: REPO_ID.into(),
            head_branch: BRANCH.into(),
            base_branch: "main".into(),
            expected_head_sha: git(&fx.worktree, &["rev-parse", "HEAD"]).trim().to_string(),
            action: WriteAction::Land,
            request_id: request_id.into(),
            pr_number: None,
            confirmation_digest: String::new(),
        };
        confirmation.confirmation_digest = confirmation.canonical_digest();
        confirmation
    }

    #[derive(Default)]
    struct TestIo<'a> {
        argv: RefCell<Vec<Vec<String>>>,
        stages: RefCell<Vec<LandStage>>,
        pushes: Cell<usize>,
        landed: Cell<usize>,
        before_push: Option<Box<dyn Fn(usize) + 'a>>,
        indeterminate: bool,
    }

    impl LandIo for TestIo<'_> {
        fn progress(&self, progress: &LandProgress) {
            self.stages.borrow_mut().push(progress.stage);
        }

        fn observe(&self, argv: &[String]) {
            self.argv.borrow_mut().push(argv.to_vec());
        }

        fn push(&self, clone: &Path, argv: &[String]) -> Result<GitRun, GitRunError> {
            let attempt = self.pushes.get();
            self.pushes.set(attempt + 1);
            if let Some(hook) = &self.before_push {
                hook(attempt);
            }
            if self.indeterminate {
                return Err(GitRunError::Timeout);
            }
            run_land_git(clone, argv, None, LAND_PUSH_TIMEOUT)
        }

        fn landed(&self, _receipt: &GitWriteReceipt) {
            self.landed.set(self.landed.get() + 1);
        }
    }

    fn run(
        fx: &Fixture,
        confirmation: &WriteConfirmation,
        origin: &CallerOrigin,
        io: &TestIo<'_>,
        check_command: Option<&str>,
    ) -> Result<LandResult, IpcError> {
        let ledger = WriteLedger {
            store: &fx.store,
            repo_id: REPO_ID.into(),
            now_ms: 1_000,
        };
        land(
            &LandRequest {
                worktree: &fx.worktree,
                managed_root: &fx.managed,
                confirmation,
                origin,
                approvals: None,
                check_command,
            },
            &ledger,
            io,
        )
    }

    fn code(error: &IpcError) -> serde_json::Value {
        serde_json::to_value(&error.code).unwrap()
    }

    /// No forcing argv, no private refs on the remote, no temporary clone left behind.
    fn assert_clean_land(fx: &Fixture, io: &TestIo<'_>) {
        for argv in io.argv.borrow().iter() {
            for arg in argv {
                assert!(
                    !arg.starts_with("--force") && arg != "-f" && !arg.starts_with('+'),
                    "{argv:?}"
                );
            }
        }
        let refs = git(&fx.bare, &["for-each-ref", "--format=%(refname)"]);
        assert!(
            !refs.contains("refs/notes") && !refs.contains("refs/ferryx"),
            "{refs}"
        );
        assert!(
            !fx.managed.join(LAND_TMP_DIR).exists(),
            "the temporary clone must be removed"
        );
    }

    fn claimed(fx: &Fixture, request_id: &str) -> bool {
        fx.store
            .snapshot()
            .unwrap()
            .git_write_receipts
            .contains_key(&format!("land:{request_id}"))
    }

    #[test]
    fn lands_onto_fresh_upstream_without_touching_the_dirty_primary() {
        let fx = fixture();
        let first = commit(
            &fx.worktree,
            "a.txt",
            "a\n",
            &format!("feature a\n\nFerryx-Attribution: {TOKEN}"),
        );
        let second = commit(&fx.worktree, "b.txt", "b\n", "feature b");
        advance_remote(&fx, "upstream", "upstream.txt", "upstream\n");
        let before = fingerprint(&fx);
        let confirmation = confirm(&fx, "land-ok");
        let io = TestIo::default();

        let result = run(&fx, &confirmation, &CallerOrigin::Desktop, &io, None).unwrap();
        let LandResult::Landed {
            receipt,
            replayed_shas,
            push_attempts,
            ..
        } = &result
        else {
            panic!("{result:?}");
        };
        assert_eq!(replayed_shas, &vec![first, second]);
        assert_eq!(*push_attempts, 1);
        assert_eq!(receipt.op, GitWriteOp::Land);
        assert_eq!(receipt.status, GitWriteStatus::Applied);
        assert_eq!(
            receipt.resulting_head.as_deref(),
            Some(remote_main(&fx).as_str())
        );
        assert_eq!(
            git(&fx.bare, &["log", "--format=%s", "main"])
                .lines()
                .collect::<Vec<_>>(),
            vec!["feature b", "feature a", "upstream", "base"]
        );
        let bodies = git(&fx.bare, &["log", "--format=%B", "main"]);
        assert!(
            bodies.contains(&format!("Ferryx-Attribution: {TOKEN}")),
            "{bodies}"
        );
        assert_eq!(
            fingerprint(&fx),
            before,
            "the primary checkout must be byte-identical"
        );
        assert_clean_land(&fx, &io);
        assert_eq!(io.landed.get(), 1);
        assert_eq!(io.stages.borrow().last(), Some(&LandStage::Landed));

        // A replay returns the stored receipt without running git at all.
        let replay_io = TestIo::default();
        assert_eq!(
            run(&fx, &confirmation, &CallerOrigin::Desktop, &replay_io, None).unwrap(),
            result
        );
        assert!(replay_io.argv.borrow().is_empty());
        assert_eq!(replay_io.pushes.get(), 0);
    }

    #[test]
    fn a_patch_already_upstream_is_skipped() {
        let fx = fixture();
        let duplicate = commit(&fx.worktree, "dup.txt", "same change\n", "feature dup");
        let own = commit(&fx.worktree, "own.txt", "own\n", "feature own");
        advance_remote(&fx, "upstream copy", "dup.txt", "same change\n");
        let io = TestIo::default();

        let result = run(
            &fx,
            &confirm(&fx, "land-dup"),
            &CallerOrigin::Desktop,
            &io,
            None,
        )
        .unwrap();
        let LandResult::Landed {
            replayed_shas,
            skipped_duplicate_shas,
            ..
        } = &result
        else {
            panic!("{result:?}");
        };
        assert_eq!(skipped_duplicate_shas, &vec![duplicate]);
        assert_eq!(replayed_shas, &vec![own]);
        assert_eq!(
            git(&fx.bare, &["log", "--format=%s", "main"])
                .lines()
                .collect::<Vec<_>>(),
            vec!["feature own", "upstream copy", "base"]
        );
        assert_clean_land(&fx, &io);
    }

    #[test]
    fn a_conflict_reports_evidence_and_changes_nothing() {
        let fx = fixture();
        let offending = commit(
            &fx.worktree,
            "shared.txt",
            "one\ntwo feature\nthree\n",
            "feature edit",
        );
        let later = commit(&fx.worktree, "later.txt", "later\n", "feature later");
        advance_remote(
            &fx,
            "upstream edit",
            "shared.txt",
            "one\ntwo upstream\nthree\n",
        );
        let upstream = remote_main(&fx);
        let before = fingerprint(&fx);
        let io = TestIo::default();

        let result = run(
            &fx,
            &confirm(&fx, "land-conflict"),
            &CallerOrigin::Desktop,
            &io,
            None,
        )
        .unwrap();
        assert_eq!(
            result,
            LandResult::Conflict {
                offending_sha: offending,
                conflicting_paths: vec!["shared.txt".into()],
                remaining_shas: vec![later],
                upstream_head: upstream.clone(),
            }
        );
        assert_eq!(remote_main(&fx), upstream);
        assert_eq!(io.pushes.get(), 0);
        assert_eq!(
            fingerprint(&fx),
            before,
            "the primary checkout must be byte-identical"
        );
        assert_clean_land(&fx, &io);
        assert!(
            !claimed(&fx, "land-conflict"),
            "nothing was written, so the claim is released"
        );
        assert_eq!(io.stages.borrow().last(), Some(&LandStage::Conflict));
    }

    #[test]
    fn a_push_race_is_replayed_and_lands_on_retry() {
        let fx = fixture();
        commit(&fx.worktree, "feature.txt", "feature\n", "feature");
        let before = fingerprint(&fx);
        let io = TestIo {
            before_push: Some(Box::new(|attempt: usize| {
                if attempt == 0 {
                    advance_remote(&fx, "race", "race.txt", "race\n");
                }
            })),
            ..TestIo::default()
        };

        let result = run(
            &fx,
            &confirm(&fx, "land-race"),
            &CallerOrigin::Desktop,
            &io,
            None,
        )
        .unwrap();
        let LandResult::Landed { push_attempts, .. } = &result else {
            panic!("{result:?}");
        };
        assert_eq!(*push_attempts, 2);
        assert_eq!(io.pushes.get(), 2);
        assert_eq!(
            git(&fx.bare, &["log", "--format=%s", "main"])
                .lines()
                .collect::<Vec<_>>(),
            vec!["feature", "race", "base"]
        );
        assert!(io.stages.borrow().contains(&LandStage::RaceRetry));
        assert_eq!(
            fingerprint(&fx),
            before,
            "the primary checkout must be byte-identical"
        );
        assert_clean_land(&fx, &io);
    }

    #[test]
    fn a_push_race_that_never_settles_stops_after_two_retries() {
        let fx = fixture();
        commit(&fx.worktree, "feature.txt", "feature\n", "feature");
        let before = fingerprint(&fx);
        let io = TestIo {
            before_push: Some(Box::new(|attempt: usize| {
                advance_remote(
                    &fx,
                    &format!("race-{attempt}"),
                    &format!("race-{attempt}.txt"),
                    "race\n",
                );
            })),
            ..TestIo::default()
        };

        let result = run(
            &fx,
            &confirm(&fx, "land-exhausted"),
            &CallerOrigin::Desktop,
            &io,
            None,
        )
        .unwrap();
        assert_eq!(
            result,
            LandResult::PushRaceExhausted {
                push_attempts: LAND_MAX_PUSH_RACE_RETRIES + 1,
                upstream_head: git(&fx.bare, &["rev-parse", "refs/heads/main~1"])
                    .trim()
                    .to_string(),
            }
        );
        assert_eq!(io.pushes.get(), 3);
        let subjects = git(&fx.bare, &["log", "--format=%s", "main"]);
        assert!(
            !subjects.lines().any(|subject| subject == "feature"),
            "{subjects}"
        );
        assert_eq!(
            fingerprint(&fx),
            before,
            "the primary checkout must be byte-identical"
        );
        assert_clean_land(&fx, &io);
        assert!(!claimed(&fx, "land-exhausted"));
    }

    #[test]
    fn an_indeterminate_push_is_unknown_and_never_retried() {
        let fx = fixture();
        commit(&fx.worktree, "feature.txt", "feature\n", "feature");
        let upstream = remote_main(&fx);
        let confirmation = confirm(&fx, "land-unknown");
        let io = TestIo {
            indeterminate: true,
            ..TestIo::default()
        };

        let error = run(&fx, &confirmation, &CallerOrigin::Desktop, &io, None).unwrap_err();
        assert_eq!(error.code, IpcErrorCode::OperationOutcomeUnknown);
        assert_eq!(io.pushes.get(), 1, "an indeterminate push is never retried");
        assert_eq!(remote_main(&fx), upstream);
        assert!(
            fx.store.snapshot().unwrap().git_write_receipts["land:land-unknown"].outcome_unknown
        );
        assert_clean_land(&fx, &io);

        let retry = TestIo::default();
        let error = run(&fx, &confirmation, &CallerOrigin::Desktop, &retry, None).unwrap_err();
        assert_eq!(error.code, IpcErrorCode::OperationOutcomeUnknown);
        assert_eq!(retry.pushes.get(), 0);
        assert!(
            retry.argv.borrow().is_empty(),
            "a terminal unknown runs no git"
        );
    }

    #[test]
    fn hub_autonomy_and_a_tampered_confirmation_run_no_git() {
        let fx = fixture();
        commit(&fx.worktree, "feature.txt", "feature\n", "feature");
        let confirmation = confirm(&fx, "land-refused");
        let io = TestIo::default();
        let error = run(&fx, &confirmation, &CallerOrigin::HubAutonomous, &io, None).unwrap_err();
        assert_eq!(code(&error), AUTONOMOUS_MERGE_FORBIDDEN);

        let mut tampered = confirmation.clone();
        tampered.base_branch = "release".into();
        let error = run(&fx, &tampered, &CallerOrigin::Desktop, &io, None).unwrap_err();
        assert_eq!(code(&error), CONFIRMATION_DIGEST_MISMATCH);
        assert!(io.argv.borrow().is_empty());
        assert!(!claimed(&fx, "land-refused"));
    }

    #[test]
    fn a_moved_head_is_refused_and_the_claim_released() {
        let fx = fixture();
        commit(&fx.worktree, "feature.txt", "feature\n", "feature");
        let confirmation = confirm(&fx, "land-moved");
        commit(&fx.worktree, "later.txt", "later\n", "later");
        let io = TestIo::default();

        let error = run(&fx, &confirmation, &CallerOrigin::Desktop, &io, None).unwrap_err();
        assert_eq!(code(&error), GIT_HEAD_MOVED);
        assert_eq!(io.pushes.get(), 0);
        assert!(!claimed(&fx, "land-moved"));
        assert_clean_land(&fx, &io);
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_landing_check_aborts_before_the_push() {
        let fx = fixture();
        commit(&fx.worktree, "feature.txt", "feature\n", "feature");
        let upstream = remote_main(&fx);
        let io = TestIo::default();

        let result = run(
            &fx,
            &confirm(&fx, "land-check"),
            &CallerOrigin::Desktop,
            &io,
            Some("test -f feature.txt && printf 'checking\\033[31m red\\n' && exit 3"),
        )
        .unwrap();
        assert_eq!(
            result,
            LandResult::CheckFailed {
                exit_code: Some(3),
                output_tail: "checking red\n".into()
            }
        );
        assert_eq!(io.pushes.get(), 0);
        assert_eq!(remote_main(&fx), upstream);
        assert_clean_land(&fx, &io);

        let multi_line = run(
            &fx,
            &confirm(&fx, "land-check-2"),
            &CallerOrigin::Desktop,
            &io,
            Some("true\nfalse"),
        );
        assert_eq!(multi_line.unwrap_err().code, IpcErrorCode::InvalidArgument);
    }

    #[test]
    fn output_tails_drop_escapes_and_bidi_controls() {
        let clone = Path::new("/scratch/land");
        assert_eq!(
            output_tail(
                "ok \u{1b}[1;31mfail\u{1b}[0m in /scratch/land/x \u{202e}evil\r\n".as_bytes(),
                clone
            ),
            "ok fail in ./x evil\n"
        );
        assert_eq!(git_verb(&["-c", "a=b", "push", "origin"]), "push");
        assert!(is_push_race(
            "!\tHEAD:refs/heads/main\t[rejected] (fetch first)"
        ));
        assert!(!is_push_race(
            "!\tHEAD:refs/heads/main\t[remote rejected] (pre-receive hook declined)"
        ));
    }
}
