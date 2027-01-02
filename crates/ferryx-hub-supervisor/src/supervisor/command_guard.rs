//! The owner's autonomy rules for commands an agent runs in its own shell without asking.
//!
//! Each agent pane ([`super::pane_host`]) gets a directory of shims first on its `PATH` and
//! hands the run a random token ([`GUARD_RUN_ENV`]). A shim runs the daemon's own executable
//! ([`run`]), which execs the real program at once unless [`autonomy_rules::is_governed`] says
//! the command takes a governed action. Then the hub decides over `control.sock` ([`reply`]):
//! the rules, then without one what the run was given ([`within_grant`]: deleting in its own
//! folder, a push the goal was granted), and for a goal's run the owner, asked like any question
//! of a run. A run with no goal has nobody to wait for, so what is left is refused. A harness
//! that asked its own permission for the same command makes the owner answer twice.
//!
//! A run of a goal that works in its own worktree is also refused, without asking, a command
//! that writes what is not its own in that repository ([`branch_write`]): `commit`,
//! `cherry-pick`, `revert`, `am` and a moving `reset` in the owner's main checkout on any branch,
//! or anywhere `HEAD` is the target branch; `merge`, `pull` and `rebase` in that checkout too,
//! except to `--abort` or `--quit`; `update-ref`, `branch -f/-M/-C`, `checkout -B` and
//! `switch -C` naming the target; and `update-ref --stdin`, whose refs cannot be read. The
//! shim of a goal's run, known by its token ([`GOAL_TOKEN_PREFIX`]), asks the hub about these
//! unless a commit would go to a `lane/` branch of a linked worktree; other runs do not ask.
//!
//! For a run that belongs to a goal, merges into the target branch (`gh pr merge`, pushes to the
//! target branch, and `git merge`/`git pull`/`git rebase` when `HEAD` is the target branch,
//! wherever the folder is) are always refused without asking, because Ferryx delivers the change
//! itself after review.
//!
//! **What still gets past:**
//! - a command called by an absolute or relative path (`/usr/bin/git`, `./node_modules/.bin/x`);
//! - a shell that reorders `PATH`: a login shell on macOS runs `path_helper`, which moves the
//!   system folders (`git`, `rm`) ahead of the guard, and `npx`/`bun x` prepend their own;
//! - a harness that takes no environment from the hub (a relay or a terminal agent), which runs
//!   unguarded and is reported by `hub status`;
//! - another program or spelling with the same effect (`find -delete`, a git alias, a `gh api`
//!   call other than a merge or a write to a branch ref);
//! - a commit to the target branch made with `GIT_DIR` set instead of `--git-dir`, through
//!   `git commit-tree`, `git fetch <src>:<target>`, `git symbolic-ref` or `git stash`
//!   plumbing, or by a run whose goal works in no worktree of its own;
//! - on Windows, what a shell runs itself instead of a program on `PATH`: `rmdir` in cmd.exe,
//!   the `rm` and `rmdir` aliases of PowerShell.
//!
//! A pane the hub launches keeps one registration for as long as it lives ([`pane`]), and each of
//! its commands is ruled for the message whose turn is live in it. On Windows the shims are
//! copies of the daemon's executable ([`windows`]) and the control socket is a named pipe.
//!
//! A process that kept an ended run's token (a shared agent server, or a hub restart) is
//! refused its governed commands, and a goal's run also the commits its shim asks about.

pub mod pane;
#[cfg(windows)]
pub mod windows;
mod windows_helpers;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use serde_json::json;
use sqlx::SqlitePool;

use super::admission::{goal_grant, OperationClass};
use super::autonomy_rules::{self, Action, Decision};
use crate::error::{HubError, Result};
use crate::running_bot::BotScope;

/// Every guard folder has this name, so a shim can leave all of them out of its search.
pub const GUARD_DIR_NAME: &str = "command-guards";
/// The run's token. No `TOKEN`, `KEY` or `SECRET` in the name: some harnesses keep such
/// variables out of the agent's shell.
pub const GUARD_RUN_ENV: &str = "FERRYX_GUARD_RUN";
/// The executable mode the shims call.
pub const GUARD_SUBCOMMAND: &str = "command-guard";
const BLOCKED_EXIT_CODE: i32 = 126;
const NOT_FOUND_EXIT_CODE: i32 = 127;
/// How long a command waits for the owner before it is refused.
const OWNER_WAIT: Duration = Duration::from_secs(10 * 60);
/// Longest command shown to the owner.
const SHOWN_CHARS: usize = 2_000;
const FERRYX_DELIVERS_REASON: &str =
    "Ferryx delivers the change itself after review; do not merge into the target branch";

/// Which branch a git command writes to.
#[derive(Debug, PartialEq, Eq)]
enum BranchWrite {
    /// The one checked out in the folder the command acts on.
    Head,
    Named(String),
    /// Refs the arguments do not name.
    Unlisted,
}

/// The commit or branch move `program` run with `argv` makes; merges and pushes are ruled apart.
fn branch_write(program: &str, argv: &[String]) -> Option<BranchWrite> {
    if program != "git" {
        return None;
    }
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let at = autonomy_rules::git_subcommand(&words)?;
    let rest = &words[at + 1..];
    let has = |flags: &[&str]| rest.iter().any(|arg| flags.contains(arg));
    let names: Vec<&str> = rest
        .iter()
        .copied()
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let named = |name: &str| {
        let name = name.strip_prefix("refs/heads/").unwrap_or(name);
        BranchWrite::Named(name.to_owned())
    };
    // The value of `-B <name>` or `-B<name>`.
    let value = |flags: &[&str]| {
        rest.iter().enumerate().find_map(|(index, arg)| {
            flags.iter().find_map(|flag| match arg.strip_prefix(flag)? {
                "" => rest.get(index + 1).copied(),
                joined => Some(joined.trim_start_matches('=')),
            })
        })
    };
    match words[at] {
        "commit" => (!has(&["--dry-run"])).then_some(BranchWrite::Head),
        "cherry-pick" | "revert" | "am" => {
            (!has(&["--abort", "--quit", "--show-current-patch"])).then_some(BranchWrite::Head)
        }
        "reset" => {
            let paths = rest
                .iter()
                .position(|arg| *arg == "--")
                .is_some_and(|dashes| dashes + 1 < rest.len());
            let stays = names.first().is_none_or(|first| *first == "HEAD");
            (has(&["--hard", "--merge", "--keep"]) || !(paths || stays))
                .then_some(BranchWrite::Head)
        }
        "update-ref" if has(&["--stdin"]) => Some(BranchWrite::Unlisted),
        "update-ref" => {
            let mut args = rest.iter();
            while let Some(&arg) = args.next() {
                if arg == "-m" {
                    args.next();
                } else if arg == "HEAD" {
                    return Some(BranchWrite::Head);
                } else if !arg.starts_with('-') {
                    return Some(named(arg));
                }
            }
            None
        }
        "branch" if has(&["-f", "--force"]) => names.first().map(|name| named(name)),
        "branch" if has(&["-M", "-C"]) => names.last().map(|name| named(name)),
        "checkout" => value(&["-B"]).map(named),
        "switch" => value(&["-C", "--force-create"]).map(named),
        _ => None,
    }
}

/// The repository's common folder as seen from `cwd`; `None` outside a repository, where git
/// itself writes nothing.
async fn common_dir(cwd: &str, scope: &[String]) -> Result<Option<PathBuf>> {
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let output = git_in(cwd, scope, &args).await?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    Ok(path.canonicalize().ok())
}

/// Whether `cwd` is in a repository's main checkout: a linked worktree has a git folder of its own.
async fn in_main_checkout(cwd: &str, scope: &[String], common: &Path) -> Result<bool> {
    let args = ["rev-parse", "--path-format=absolute", "--git-dir"];
    let output = git_in(cwd, scope, &args).await?;
    if !output.status.success() {
        return Err(HubError::message(format!(
            "git rev-parse --git-dir failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let path = path
        .canonicalize()
        .map_err(|error| HubError::message(format!("the git folder was not read: {error}")))?;
    Ok(path == common)
}

/// The worktree of the goal `goal_id` and the common git folder of the repository it was made
/// from, when the command in `cwd` acts on that repository. `None` for a goal without a local
/// worktree of its own, and for another repository, such as one a test creates.
async fn own_tree(
    pool: &SqlitePool,
    goal_id: &str,
    cwd: &str,
    scope: &[String],
) -> Result<Option<(String, PathBuf)>> {
    let lane: String =
        sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
            .bind(goal_id)
            .fetch_one(pool)
            .await?;
    let Some((tree, checkout, false)) = super::delivery_driver::run_tree(pool, &lane).await? else {
        return Ok(None);
    };
    let Some(acted) = common_dir(cwd, scope).await? else {
        return Ok(None);
    };
    if common_dir(&checkout, &[]).await? != Some(acted.clone()) {
        return Ok(None);
    }
    Ok(Some((tree, acted)))
}

fn owners_checkout_reason(tree: &str) -> String {
    format!(
        "this is the owner's checkout; do not commit, merge or reset in it, whatever branch it \
         is on. Edit and commit in your own worktree {tree}"
    )
}

/// The refusal of a write by the run of `goal_id` to the owner's checkout, or to the target branch
/// of the repository its worktree was made from. A goal without a worktree of its own works in
/// the checkout and keeps committing there.
async fn target_write_refusal(
    pool: &SqlitePool,
    goal_id: &str,
    cwd: &str,
    argv: &[String],
    write: BranchWrite,
) -> Result<Option<String>> {
    let scope = git_scope_args(argv);
    let Some((tree, acted)) = own_tree(pool, goal_id, cwd, &scope).await? else {
        return Ok(None);
    };
    if write == BranchWrite::Unlisted {
        return Ok(Some(format!(
            "Ferryx must see which refs a command moves: pass them to `git update-ref` as \
             arguments instead of --stdin, in your own worktree {tree}"
        )));
    }
    if write == BranchWrite::Head && in_main_checkout(cwd, &scope, &acted).await? {
        return Ok(Some(owners_checkout_reason(&tree)));
    }
    let Some(target) = super::delivery_git::target_branch(&acted).await? else {
        return Ok(None);
    };
    let writes = match write {
        BranchWrite::Named(name) => name == target,
        _ => head_branch(cwd, &scope).await?.as_deref() == Some(target.as_str()),
    };
    Ok(writes.then(|| {
        format!(
            "Ferryx delivers the change itself after review; do not commit to {target} or move \
             it. Edit and commit in your own worktree {tree}"
        )
    }))
}

struct Control {
    socket: PathBuf,
    program: PathBuf,
}

/// The message request id whose turn is live, or `None` between turns. A run is its own request
/// for as long as it lives; a pane asks the hub's turn registry each time.
pub type LiveRequest = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// What one token may be ruled for: a run of the hub, or a pane it launched.
#[derive(Clone)]
struct Run {
    pool: SqlitePool,
    cwd: String,
    /// The bot that started it, whose queue asks its owner.
    bot: BotScope,
    live: LiveRequest,
    /// The goal a pane works for, which holds between its turns too.
    goal_id: Option<String>,
}

/// Why the guard cannot be armed. Whoever starts an agent that must be guarded refuses to.
#[derive(Debug, thiserror::Error)]
pub enum GuardUnavailable {
    #[error("there is no hub control socket to rule its commands: {0}")]
    NoControlSocket(String),
    #[error("the guard programs were not installed: {0}")]
    Install(#[from] std::io::Error),
}

impl GuardUnavailable {
    /// The stable wire code of the refusal.
    pub fn code(&self) -> &'static str {
        "GUARD_UNAVAILABLE"
    }
}

static CONTROL: Mutex<Option<Control>> = Mutex::new(None);
static RUNS: LazyLock<Mutex<HashMap<String, Run>>> = LazyLock::new(Mutex::default);
/// Panes that exited, so that a renewal still under way cannot guard one of them again. Locked
/// only while [`RUNS`] is.
static EXITED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
static GAP: Mutex<Option<String>> = Mutex::new(None);
static SECRET: LazyLock<uuid::Uuid> = LazyLock::new(uuid::Uuid::new_v4);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The daemon serves `control.sock` at `socket`, and `program` (itself) answers the shims.
pub fn set_control(socket: PathBuf, program: std::io::Result<PathBuf>) {
    match program {
        Ok(program) => *lock(&CONTROL) = Some(Control { socket, program }),
        Err(error) => record_gap(format!("this program's path is unknown: {error}")),
    }
}

/// The daemon cannot serve its control socket at all (`reason`): no pane guard can be armed, and
/// every launch that needs one is refused with that reason, which `hub status` shows too.
pub fn control_unservable(reason: impl std::fmt::Display) {
    *lock(&CONTROL) = None;
    record_gap(reason);
}

/// Why agents currently run without the guard, for `hub status`.
pub fn gap() -> Option<String> {
    lock(&GAP).clone()
}

/// Clears the gap recorded for `code` once its cause is gone; any other gap stays.
pub fn clear_gap(code: &str) {
    let mut gap = lock(&GAP);
    if gap.as_deref().is_some_and(|line| line.contains(code)) {
        *gap = None;
    }
}

pub(super) fn record_gap(reason: impl std::fmt::Display) {
    let line = format!("agent commands are not checked against the autonomy rules: {reason}");
    tracing::warn!("{line}");
    *lock(&GAP) = Some(line);
}

/// A live run's token; dropping it ends the run's right to ask.
pub struct RunGuard {
    token: String,
}

impl RunGuard {
    /// The environment entry handed to the run.
    pub fn env(&self) -> (String, String) {
        (GUARD_RUN_ENV.to_owned(), self.token.clone())
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        lock(&RUNS).remove(&self.token);
    }
}

/// How the token of a goal's run, and of every pane, starts, so its shim knows without the hub
/// to ask about a [`BranchWrite`]. The hub goes by its own records, so writing it gains nothing.
const GOAL_TOKEN_PREFIX: &str = "goal-";

/// Mints the token of run `run_id`, which has no goal, of the bot running now.
pub fn register(pool: SqlitePool, run_id: &str, cwd: &str) -> RunGuard {
    mint(pool, run_id, cwd, "")
}

fn mint(pool: SqlitePool, run_id: &str, cwd: &str, prefix: &str) -> RunGuard {
    // Unguessable, yet the same when a start is retried, so a retried launch hands the same value.
    let digest = super::sha256_hex(format!("{}:{run_id}", *SECRET));
    let token = format!("{prefix}{digest}");
    let run_id = run_id.to_owned();
    let run = Run {
        pool,
        cwd: cwd.to_owned(),
        bot: BotScope::current(),
        live: Arc::new(move || Some(run_id.clone())),
        goal_id: None,
    };
    lock(&RUNS).insert(token.clone(), run);
    RunGuard { token }
}

/// Installs the shims for the daemon that serves the control socket, and returns that socket
/// with the shim folder and the programs shimmed.
async fn installed_shims(
    state_dir: &Path,
    search_path: &OsString,
) -> std::result::Result<(PathBuf, Installed), GuardUnavailable> {
    let control = lock(&CONTROL)
        .as_ref()
        .map(|control| (control.socket.clone(), control.program.clone()));
    // A process without a hub daemon (or whose path [`set_control`] could not record).
    let Some((socket, program)) = control else {
        let reason = gap().unwrap_or_else(|| "this process serves no hub".to_owned());
        return Err(GuardUnavailable::NoControlSocket(reason));
    };
    let (state_dir, search_path) = (state_dir.to_owned(), search_path.clone());
    let served = socket.clone();
    let installed = crate::running_bot::spawn_blocking(move || {
        install_guards(&state_dir, &program, &served, &search_path)
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok((socket, installed))
}

/// Installs the shims under `state_dir` and mints the run's token. `None`, with the reason
/// recorded, when the run has to go unguarded.
pub(super) async fn arm(
    pool: &SqlitePool,
    state_dir: &Path,
    search_path: &OsString,
    run_id: &str,
    cwd: &str,
) -> Option<RunGuard> {
    match installed_shims(state_dir, search_path).await {
        Ok(_) => {}
        Err(GuardUnavailable::NoControlSocket(reason)) => {
            tracing::warn!(reason, "agent commands are not guarded");
            return None;
        }
        Err(error) => {
            record_gap(error);
            return None;
        }
    }
    *lock(&GAP) = None;
    // Unread counts as a goal's run, whose commits are then never unchecked.
    let goal = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM supervisor_goal_runs WHERE run_id = ?)",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "whether a run has a goal was not read");
        true
    });
    let prefix = if goal { GOAL_TOKEN_PREFIX } else { "" };
    Some(mint(pool.clone(), run_id, cwd, prefix))
}

/// The shim folder of a state folder and the programs shimmed in it.
pub struct Installed {
    pub dir: PathBuf,
    pub programs: Vec<&'static str>,
}

/// Writes a shim for every guarded program that `search_path` holds, so no program seems
/// installed that is not.
#[cfg(unix)]
pub fn install_guards(
    state_dir: &Path,
    program: &Path,
    socket: &Path,
    search_path: &OsString,
) -> std::io::Result<Installed> {
    use std::os::unix::fs::PermissionsExt;
    if !program.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} does not exist", program.display()),
        ));
    }
    let quote = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
    let dir = state_dir.join(GUARD_DIR_NAME);
    std::fs::create_dir_all(&dir)?;
    let mut programs = Vec::new();
    for &name in autonomy_rules::GUARDED_PROGRAMS {
        let shim = dir.join(name);
        if resolve_real_program(name, search_path).is_none() {
            match std::fs::remove_file(&shim) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => continue,
            }
        }
        programs.push(name);
        let script = format!(
            "#!/bin/sh\nexec {} {GUARD_SUBCOMMAND} {} {name} \"$@\"\n",
            quote(&program.to_string_lossy()),
            quote(&socket.to_string_lossy()),
        );
        if std::fs::read_to_string(&shim).is_ok_and(|existing| existing == script) {
            continue;
        }
        // Renamed into place: a running agent never sees half a shim.
        let staged = dir.join(format!(".{}", uuid::Uuid::new_v4()));
        std::fs::write(&staged, script)?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&staged, &shim)?;
    }
    Ok(Installed { dir, programs })
}

#[cfg(windows)]
pub use windows::install_guards;
#[cfg(windows)]
use windows::resolve_real_program;

/// `path` behind the guard folder of `state_dir`.
pub(super) fn guarded_path(
    state_dir: &Path,
    path: &OsString,
) -> std::result::Result<OsString, std::env::JoinPathsError> {
    std::env::join_paths(
        std::iter::once(state_dir.join(GUARD_DIR_NAME)).chain(std::env::split_paths(path)),
    )
}

/// The first executable `program` on `path` outside every guard folder.
#[cfg(unix)]
fn resolve_real_program(program: &str, path: &OsString) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path)
        // An empty entry is the current folder; joined as is it would be searched on PATH again.
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                dir
            }
        })
        .filter(|dir| dir.file_name().is_none_or(|name| name != GUARD_DIR_NAME))
        .map(|dir| dir.join(program))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// The shim's side: `<socket> <program> [args...]`. On Unix it returns only when the real
/// program was not started, and otherwise becomes it, with its stdio, exit status and signals.
/// Windows has no such call: there it waits for the program and returns its exit status.
pub fn run(mut args: impl Iterator<Item = OsString>) -> i32 {
    let (Some(socket), Some(program)) = (args.next(), args.next()) else {
        eprintln!("usage: {GUARD_SUBCOMMAND} <control socket> <program> [args...]");
        return 2;
    };
    let program = program.to_string_lossy().into_owned();
    let args: Vec<OsString> = args.collect();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let Some(real) = resolve_real_program(&program, &path) else {
        eprintln!("{program}: command not found");
        return NOT_FOUND_EXIT_CODE;
    };
    let argv: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let token = std::env::var(GUARD_RUN_ENV).ok();
    let on_lane = |write: &BranchWrite| on_lane_branch(&real, &argv, write);
    if asks_hub(token.as_deref(), &program, &argv, on_lane) {
        if let Err(reason) = check(Path::new(&socket), &program, argv) {
            eprintln!("ferryx: {program} was not run: {reason}");
            return BLOCKED_EXIT_CODE;
        }
    }
    #[cfg(unix)]
    let error = {
        use std::os::unix::process::CommandExt;
        std::process::Command::new(&real)
            .arg0(&program)
            .args(&args)
            .exec()
    };
    #[cfg(windows)]
    let error = match windows::wait_for(&real, &args) {
        Ok(code) => return code,
        Err(error) => error,
    };
    eprintln!("ferryx: {} did not start: {error}", real.display());
    BLOCKED_EXIT_CODE
}

/// Whether the shim holding `token` asks the hub before it runs the command: a governed one
/// always, a [`BranchWrite`] only for a goal's run and unless `on_lane` says it stays on a lane
/// branch.
fn asks_hub(
    token: Option<&str>,
    program: &str,
    argv: &[String],
    on_lane: impl FnOnce(&BranchWrite) -> bool,
) -> bool {
    autonomy_rules::is_governed(program, argv)
        || (token.is_some_and(|token| token.starts_with(GOAL_TOKEN_PREFIX))
            && branch_write(program, argv).is_some_and(|write| !on_lane(&write)))
}

/// Whether `write` goes to a lane branch checked out in a linked worktree: such a commit, the
/// common case, is neither on the target nor in the owner's checkout and runs without asking.
fn on_lane_branch(git: &Path, argv: &[String], write: &BranchWrite) -> bool {
    *write == BranchWrite::Head
        && std::process::Command::new(git)
            .args(git_scope_args(argv))
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
                "--symbolic-full-name",
                "HEAD",
            ])
            .output()
            .is_ok_and(|output| {
                let text = String::from_utf8_lossy(&output.stdout);
                let mut lines = text.lines();
                output.status.success()
                    && lines.next() != lines.next()
                    && lines
                        .next()
                        .is_some_and(|head| head.starts_with("refs/heads/lane/"))
            })
}

/// Asks the hub about a governed command. Anything but its allow refuses.
fn check(socket: &Path, program: &str, argv: Vec<String>) -> std::result::Result<(), String> {
    let token = std::env::var(GUARD_RUN_ENV)
        .map_err(|_| format!("this shell has no {GUARD_RUN_ENV}, so no run is asking"))?;
    // The hub would judge a folder it was not told as the run's own.
    let cwd = std::env::current_dir()
        .map_err(|error| format!("the folder it would run in was not read ({error})"))?
        .to_string_lossy()
        .into_owned();
    let line = crate::control_state::guard_check_control_line(&token, program, &argv, Some(&cwd));
    let unreachable = |error: std::io::Error| {
        format!("the Ferryx hub cannot be reached ({error}), so no governed command runs")
    };
    let answer =
        exchange(socket, &line, OWNER_WAIT + Duration::from_secs(60)).map_err(unreachable)?;
    let answer: serde_json::Value = serde_json::from_str(answer.trim())
        .map_err(|error| format!("the Ferryx hub gave no verdict ({error})"))?;
    if answer["verdict"] == "allow" {
        return Ok(());
    }
    Err(answer["reason"]
        .as_str()
        .or_else(|| answer["error"].as_str())
        .unwrap_or("the Ferryx hub gave no verdict")
        .to_owned())
}

/// Sends one control line and reads the line that answers it, within `wait`.
#[cfg(unix)]
fn exchange(socket: &Path, line: &str, wait: Duration) -> std::io::Result<String> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(wait))?;
    stream.write_all(line.as_bytes())?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer)?;
    Ok(answer)
}

/// Whether the hub's control socket takes a connection.
#[cfg(unix)]
fn answers(socket: &Path) -> std::io::Result<()> {
    std::os::unix::net::UnixStream::connect(socket).map(drop)
}

#[cfg(windows)]
use windows::{answers, exchange};

/// The hub's side: the control line answering one `guard_check`.
pub async fn reply(token: &str, program: &str, argv: &[String], cwd: Option<&str>) -> String {
    let run = lock(&RUNS).get(token).cloned();
    let refused = match run {
        None => Some("no live run has this token".to_owned()),
        Some(run) => {
            let cwd = cwd.unwrap_or(&run.cwd);
            let request = (run.live)();
            let refused = run
                .bot
                .clone()
                .scope(refusal(&run, request.as_deref(), cwd, program, argv))
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "an agent's command was not decided");
                    Some(format!("the hub could not decide it: {error}"))
                });
            // Closing a turn, or ending the run or pane, takes its permissions with it, also
            // while a command is being decided or the owner asked.
            refused.or_else(|| {
                (!lock(&RUNS).contains_key(token) || (run.live)() != request)
                    .then(|| "its turn or run ended while the command was being decided".to_owned())
            })
        }
    };
    let reply = match refused {
        None => json!({"status": "ok", "op": "guard_check", "verdict": "allow"}),
        Some(reason) => {
            json!({"status": "ok", "op": "guard_check", "verdict": "deny", "reason": reason})
        }
    };
    format!("{reply}\n")
}

/// Whether `folder` is the user's home folder or one of its parents.
fn folder_holds_home(folder: &str) -> bool {
    ["HOME", "USERPROFILE"]
        .iter()
        .filter_map(std::env::var_os)
        .filter(|home| !home.is_empty())
        .any(|home| Path::new(&home).starts_with(Path::new(folder)))
}

/// Whether the run already has what the command does, where the owner set no rule for it. A run
/// without a goal has no `grant` and works in the folder it was started in.
async fn within_grant(
    action: Action,
    plain: bool,
    grant: Option<&[OperationClass]>,
    folder: &str,
    cwd: &str,
    program: &str,
    argv: &[String],
) -> Result<bool> {
    let granted = |operation| grant.is_none_or(|grant| grant.contains(&operation));
    match action {
        Action::PushBranch => Ok(plain && grant.is_some() && granted(OperationClass::Push)),
        // Deleting a branch reaches past the run's folder.
        Action::Delete
            if granted(OperationClass::Edit)
                && (program != "git" || argv.first().is_some_and(|arg| arg == "clean")) =>
        {
            let targets: Vec<PathBuf> = if program == "git" {
                Vec::new()
            } else {
                argv.iter()
                    .filter(|arg| !arg.starts_with('-'))
                    .map(PathBuf::from)
                    .collect()
            };
            let (folder, cwd) = (PathBuf::from(folder), PathBuf::from(cwd));
            crate::running_bot::spawn_blocking(move || deletes_inside(&folder, &cwd, &targets))
                .await
                .map_err(|error| HubError::message(format!("the paths were not read: {error}")))
        }
        _ => Ok(false),
    }
}

/// Whether `cwd` is in `folder` and every target is under it or the temporary folder, by where
/// the paths really lead.
fn deletes_inside(folder: &Path, cwd: &Path, targets: &[PathBuf]) -> bool {
    let (Ok(folder), Ok(cwd)) = (folder.canonicalize(), cwd.canonicalize()) else {
        return false;
    };
    let temporary = std::env::temp_dir().canonicalize().ok();
    cwd.starts_with(&folder)
        && targets.iter().all(|target| {
            // Windows resolves a trailing `..` while joining onto the canonical `cwd`.
            if target.components().next_back() == Some(std::path::Component::ParentDir) {
                return false;
            }
            let target = cwd.join(target);
            // Without a last name it is a folder itself (`..`), possibly this one or above.
            let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
                return false;
            };
            match parent.canonicalize() {
                Ok(parent) => {
                    let target = parent.join(name);
                    let under = |root: &Path| target != root && target.starts_with(root);
                    under(&folder) || temporary.as_deref().is_some_and(under)
                }
                // There is nothing there to delete.
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            }
        })
}

fn is_local_git_merge(program: &str, argv: &[String]) -> bool {
    if program != "git" {
        return false;
    }
    let rest: Vec<&str> = argv.iter().map(String::as_str).collect();
    autonomy_rules::git_subcommand(&rest)
        .is_some_and(|at| matches!(rest[at], "merge" | "pull" | "rebase"))
}

fn is_git_push(program: &str, argv: &[String]) -> bool {
    if program != "git" {
        return false;
    }
    let rest: Vec<&str> = argv.iter().map(String::as_str).collect();
    autonomy_rules::git_subcommand(&rest).is_some_and(|at| rest[at] == "push")
}

/// Leading `-C`, `--git-dir` and `--work-tree` options (joined and separate, in order).
fn git_scope_args(argv: &[String]) -> Vec<String> {
    let mut scope = Vec::new();
    let mut at = 0;
    while let Some(arg) = argv.get(at).map(String::as_str) {
        match arg {
            "-C" | "--git-dir" | "--work-tree" => {
                if let Some(val) = argv.get(at + 1) {
                    scope.push(arg.to_owned());
                    scope.push(val.clone());
                    at += 2;
                    continue;
                }
                break;
            }
            arg if arg.starts_with("-C") && arg.len() > 2
                || arg.starts_with("--git-dir=")
                || arg.starts_with("--work-tree=") =>
            {
                scope.push(arg.to_owned());
                at += 1;
            }
            "-c" | "--namespace" => at += 2,
            option if option.starts_with('-') => at += 1,
            _ => break,
        }
    }
    scope
}

async fn git_in(cwd: &str, scope: &[String], args: &[&str]) -> Result<std::process::Output> {
    let all: Vec<&str> = scope
        .iter()
        .map(String::as_str)
        .chain(args.iter().copied())
        .collect();
    crate::lanes::worktree::git_raw(Path::new(cwd), &all).await
}

async fn repo_git_dir(cwd: &str, scope: &[String]) -> Result<PathBuf> {
    let output = git_in(cwd, scope, &["rev-parse", "--absolute-git-dir"]).await?;
    if !output.status.success() {
        return Err(HubError::message(format!(
            "git rev-parse --absolute-git-dir failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if path.is_empty() {
        return Err(HubError::message(
            "git rev-parse --absolute-git-dir was empty",
        ));
    }
    Ok(PathBuf::from(path))
}

/// Current branch name, or `None` on detached HEAD (exit code 1). Other failures error.
async fn head_branch(cwd: &str, scope: &[String]) -> Result<Option<String>> {
    let output = git_in(cwd, scope, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await?;
    if output.status.success() {
        let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !name.is_empty() {
            return Ok(Some(name));
        }
    }
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    Err(HubError::message(format!(
        "git symbolic-ref HEAD failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

async fn local_merge_targets_main(cwd: &str, argv: &[String]) -> Result<bool> {
    let scope = git_scope_args(argv);
    let Some(head) = head_branch(cwd, &scope).await? else {
        return Ok(false);
    };
    let repo = repo_git_dir(cwd, &scope).await?;
    let target = super::delivery_git::target_branch(&repo).await?;
    Ok(target.as_deref() == Some(head.as_str()))
}

async fn push_targets_target_branch(cwd: &str, argv: &[String]) -> Result<bool> {
    let scope = git_scope_args(argv);
    let rest: Vec<&str> = argv.iter().map(String::as_str).collect();
    let Some(at) = autonomy_rules::git_subcommand(&rest) else {
        return Ok(false);
    };
    let push_args = &rest[at + 1..];
    let mut named: Vec<&str> = Vec::new();
    let mut i = 0;
    while let Some(&arg) = push_args.get(i) {
        if arg == "--" {
            named.extend_from_slice(&push_args[i + 1..]);
            break;
        }
        if matches!(arg, "--all" | "--mirror" | "--branches") {
            return Ok(true);
        }
        if matches!(
            arg,
            "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        named.push(arg);
        i += 1;
    }
    let repo = repo_git_dir(cwd, &scope).await?;
    let Some(target) = super::delivery_git::target_branch(&repo).await? else {
        return Ok(false);
    };
    if named.len() <= 1 {
        let head = head_branch(cwd, &scope).await?;
        return Ok(head.as_deref() == Some(target.as_str()));
    }
    for refspec in &named[1..] {
        let dest = refspec.rsplit(':').next().unwrap_or(refspec);
        let dest = dest.strip_prefix('+').unwrap_or(dest);
        if dest.is_empty() || dest.contains('*') {
            return Ok(true);
        }
        let dest = dest
            .strip_prefix("refs/heads/")
            .or_else(|| dest.strip_prefix("heads/"))
            .unwrap_or(dest);
        if dest == target {
            return Ok(true);
        }
        if dest == "HEAD" {
            let head = head_branch(cwd, &scope).await?;
            if head.as_deref() == Some(target.as_str()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Why the command may not run; `None` when it may. `request` is the message whose turn is
/// live: without one the command has only what the owner's rules allow, no grant of a run and
/// nobody to ask.
async fn refusal(
    run: &Run,
    request: Option<&str>,
    cwd: &str,
    program: &str,
    argv: &[String],
) -> Result<Option<String>> {
    let write = branch_write(program, argv);
    let governed = autonomy_rules::is_governed(program, argv);
    if write.is_none() && !governed {
        return Ok(None);
    }
    let (pool, folder) = (&run.pool, run.cwd.as_str());
    let goal: Option<(String, String)> = match (&run.goal_id, request) {
        (Some(goal_id), _) => Some(
            sqlx::query_as("SELECT goal_id, project_id FROM supervisor_goals WHERE goal_id = ?")
                .bind(goal_id)
                .fetch_one(pool)
                .await?,
        ),
        (None, Some(request)) => {
            sqlx::query_as(
                "SELECT g.goal_id, g.project_id FROM supervisor_goal_runs r
                   JOIN supervisor_goals g ON g.goal_id = r.goal_id
                  WHERE r.run_id = ?",
            )
            .bind(request)
            .fetch_optional(pool)
            .await?
        }
        (None, None) => None,
    };
    if let (Some(write), Some((goal_id, _))) = (write, &goal) {
        if let Some(reason) = target_write_refusal(pool, goal_id, cwd, argv, write).await? {
            return Ok(Some(reason));
        }
    }
    if !governed {
        return Ok(None);
    }
    if is_local_git_merge(program, argv) {
        let Some((goal_id, _)) = &goal else {
            return Ok(None);
        };
        if local_merge_targets_main(cwd, argv).await? {
            return Ok(Some(FERRYX_DELIVERS_REASON.to_owned()));
        }
        // Undoing an unfinished merge or rebase writes nothing new.
        if argv.iter().any(|arg| arg == "--abort" || arg == "--quit") {
            return Ok(None);
        }
        let scope = git_scope_args(argv);
        let Some((tree, acted)) = own_tree(pool, goal_id, cwd, &scope).await? else {
            return Ok(None);
        };
        return Ok(in_main_checkout(cwd, &scope, &acted)
            .await?
            .then(|| owners_checkout_reason(&tree)));
    }
    let project = match &goal {
        Some((_, project)) => project.clone(),
        None => autonomy_rules::project_for_path(pool, Some(cwd)).await?,
    };
    let decision = autonomy_rules::decide_argv(pool, &project, program, argv).await?;
    if decision == Decision::Deny {
        return Ok(Some(autonomy_rules::DENIED_REASON.to_owned()));
    }
    if goal.is_some()
        && (autonomy_rules::is_merge_action(program, argv)
            || (is_git_push(program, argv) && push_targets_target_branch(cwd, argv).await?))
    {
        return Ok(Some(FERRYX_DELIVERS_REASON.to_owned()));
    }
    if decision == Decision::Allow {
        return Ok(None);
    }
    if let Some((action, plain)) = autonomy_rules::unruled(pool, &project, program, argv).await? {
        let grant = match (&goal, request) {
            (_, None) => Some(Vec::new()),
            (Some((goal_id, _)), Some(_)) => Some(goal_grant(pool, goal_id).await?),
            // A pane started in the home folder (or above it) has no folder of its own to work
            // in: in its turn it deletes nothing without a rule (C1-12).
            (None, Some(_)) if folder_holds_home(folder) => Some(Vec::new()),
            (None, Some(_)) => None,
        };
        let grant = grant.as_deref();
        if within_grant(action, plain, grant, folder, cwd, program, argv).await? {
            return Ok(None);
        }
    }
    let (Some((goal_id, _)), Some(queue), Some(request)) =
        (goal, super::owner_commands::run_queue(), request)
    else {
        return Ok(Some(
            "it needs the owner's approval, which this run cannot wait for; tell the owner, who \
             can allow this kind of action with an autonomy rule"
                .to_owned(),
        ));
    };
    let command: String = std::iter::once(program)
        .chain(argv.iter().map(String::as_str))
        .map(|word| {
            if word.is_empty() || word.contains(char::is_whitespace) {
                format!("'{word}'")
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let command: String = super::fault::redact(&command)
        .chars()
        .take(SHOWN_CHARS)
        .collect();
    let shown = format!("{command}\n({cwd})");
    let mut ended = OWNER_WAITS.subscribe();
    ended.mark_unchanged();
    let asked = queue.ask_command(&goal_id, request, &shown);
    // The question lasts as long as the turn that asked it: once that turn closes (its result,
    // a Stop, an exit, the lease), the wait ends and dropping it closes the owner's question.
    let turn_closed = turn_closed(Arc::clone(&run.live), request.to_owned());
    Ok(tokio::select! {
        answer = tokio::time::timeout(OWNER_WAIT, asked) => match answer {
            Ok(Ok(true)) => None,
            Ok(Ok(false)) => Some("the owner did not allow it".to_owned()),
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => Some("the owner did not answer in time".to_owned()),
        },
        () = turn_closed => Some(TURN_CLOSED_REASON.to_owned()),
        () = owner_waits_end(&mut ended) => Some(OWNER_WAITS_ENDED_REASON.to_owned()),
    })
}

/// Counts the times the hub ended every command's wait for the owner ([`end_owner_waits`]).
static OWNER_WAITS: LazyLock<tokio::sync::watch::Sender<u64>> =
    LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// Why a command did not run because the hub stopped or handed over while it waited.
const OWNER_WAITS_ENDED_REASON: &str =
    "the Ferryx hub stopped or handed over before the owner answered";

/// The hub stops or hands over: every command waiting for the owner now is refused at once and
/// does not run. The question each wait put to the owner closes with it, so a late answer finds
/// nothing to approve. On Windows a wait would otherwise hold the control pipe, whose name the
/// successor takes. A command that asks afterwards waits as usual.
pub fn end_owner_waits() {
    OWNER_WAITS.send_modify(|ended| *ended = ended.wrapping_add(1));
}

/// Resolves once [`end_owner_waits`] ran after `ended` was last marked seen.
async fn owner_waits_end(ended: &mut tokio::sync::watch::Receiver<u64>) {
    if ended.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Why a command whose turn closed while the owner was asked does not run.
const TURN_CLOSED_REASON: &str = "the turn that asked for it ended before the owner answered";

/// How often a pending command question looks whether its turn is still live.
const TURN_WATCH: Duration = Duration::from_millis(500);

/// Resolves once `live` no longer names `request` as the live turn.
async fn turn_closed(live: LiveRequest, request: String) {
    let mut ticks = tokio::time::interval(TURN_WATCH);
    loop {
        ticks.tick().await;
        if live().as_deref() != Some(request.as_str()) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_hub_stop_ends_a_waiting_command_at_once_and_a_later_ask_waits_again() {
        let mut waiting = OWNER_WAITS.subscribe();
        waiting.mark_unchanged();
        let ended = tokio::spawn(async move { owner_waits_end(&mut waiting).await });
        end_owner_waits();
        tokio::time::timeout(Duration::from_secs(5), ended)
            .await
            .expect("the wait ends without waiting out OWNER_WAIT")
            .expect("join");
        let mut later = OWNER_WAITS.subscribe();
        later.mark_unchanged();
        assert!(
            !later.has_changed().expect("open"),
            "an ask after the stop is not ended by it"
        );
    }
    use crate::supervisor::autonomy_rules::{set_rule, Action};

    async fn verdict_in(token: &str, command: &str, cwd: Option<&str>) -> (String, Option<String>) {
        let words: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
        let reply = reply(token, &words[0], &words[1..], cwd).await;
        let reply: serde_json::Value = serde_json::from_str(reply.trim()).unwrap();
        (
            reply["verdict"].as_str().unwrap().to_owned(),
            reply["reason"].as_str().map(str::to_owned),
        )
    }

    async fn verdict(token: &str, command: &str) -> String {
        verdict_in(token, command, None).await.0
    }

    /// The two ways into the guard: a run's own token, and a pane whose live turn is the run.
    #[derive(Debug, Clone, Copy)]
    enum Door {
        Run,
        Pane,
    }

    const DOORS: [Door; 2] = [Door::Run, Door::Pane];

    struct Guarded {
        token: String,
        _run: Option<RunGuard>,
    }

    impl Drop for Guarded {
        fn drop(&mut self) {
            pane::drop_pane(&self.token);
        }
    }

    fn pane_spec(
        pool: &SqlitePool,
        cwd: &str,
        goal_id: Option<&str>,
        turn: &Arc<Mutex<Option<String>>>,
    ) -> pane::PaneSpec {
        let turn = Arc::clone(turn);
        pane::PaneSpec {
            pool: pool.clone(),
            state_dir: PathBuf::new(),
            search_path: OsString::new(),
            cwd: cwd.to_owned(),
            goal_id: goal_id.map(str::to_owned),
            live_request: Arc::new(move || lock(&turn).clone()),
        }
    }

    fn enrolled(spec: pane::PaneSpec) -> Guarded {
        let token = format!("{GOAL_TOKEN_PREFIX}pane-{}", uuid::Uuid::new_v4().simple());
        pane::enroll(&token, spec);
        Guarded { token, _run: None }
    }

    fn guarded(door: Door, pool: &SqlitePool, run_id: &str, cwd: &str) -> Guarded {
        match door {
            Door::Run => {
                // The token derives from the run id, so tests running at once need their own.
                let run = register(pool.clone(), run_id, cwd);
                Guarded {
                    token: run.env().1,
                    _run: Some(run),
                }
            }
            Door::Pane => {
                let turn = Arc::new(Mutex::new(Some(run_id.to_owned())));
                enrolled(pane_spec(pool, cwd, None, &turn))
            }
        }
    }

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn a_run_deletes_in_its_own_folder_without_asking_unless_a_rule_says_so() {
        for door in DOORS {
            let pool = crate::storage::memory().await.unwrap();
            let root = std::env::temp_dir().join(format!("guard-{}", uuid::Uuid::new_v4()));
            let folder = root.join("work");
            std::fs::create_dir_all(folder.join("build")).unwrap();
            // The home stands in for a place outside both the folder and the temporary folder.
            let home = std::env::current_dir().unwrap();
            let guard = guarded(door, &pool, "deleting-run", folder.to_str().unwrap());
            let token = guard.token.clone();
            assert_eq!(verdict(&token, "rm -rf build gone/x").await, "allow");
            assert_eq!(verdict(&token, "git clean -fd").await, "allow");
            let inside = format!("rm -rf {}/build", folder.display());
            assert_eq!(verdict(&token, &inside).await, "allow");
            let outside = format!("rm -rf {}/src", home.display());
            for command in [outside.as_str(), "rm -rf ..", "rm -rf /", "git branch -D x"] {
                assert_eq!(verdict(&token, command).await, "deny", "{command}");
            }
            set_rule(&pool, "", Action::Delete, Decision::Ask)
                .await
                .unwrap();
            assert_eq!(verdict(&token, "rm -rf build").await, "deny");
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[tokio::test]
    async fn a_granted_push_is_not_asked_again() {
        let argv = ["push", "origin", "feat/x"].map(str::to_owned);
        for (grant, allowed) in [
            (Some(vec![OperationClass::Edit]), false),
            (Some(vec![OperationClass::Push]), true),
            (None, false),
        ] {
            let push = Action::PushBranch;
            let within = within_grant(push, true, grant.as_deref(), "/", "/", "git", &argv);
            assert_eq!(within.await.unwrap(), allowed, "{grant:?}");
        }
    }

    #[tokio::test]
    async fn a_live_run_is_ruled_and_an_ended_or_unknown_one_is_refused() {
        for door in DOORS {
            let pool = crate::storage::memory().await.unwrap();
            let guard = guarded(door, &pool, "run", "/nowhere");
            let token = guard.token.clone();
            assert_eq!(verdict("forged", "git status").await, "deny");
            assert_eq!(verdict(&token, "git status").await, "allow");
            // No rule and no goal to ask about.
            assert_eq!(verdict(&token, "git push origin feat/x").await, "deny");
            set_rule(&pool, "", Action::PushBranch, Decision::Allow)
                .await
                .unwrap();
            assert_eq!(verdict(&token, "git push origin feat/x").await, "allow");
            set_rule(&pool, "", Action::Delete, Decision::Deny)
                .await
                .unwrap();
            assert_eq!(verdict(&token, "rm -rf build").await, "deny");
            drop(guard);
            assert_eq!(verdict(&token, "git push origin feat/x").await, "deny");
        }
    }

    fn git_sync(repo: &Path, args: &[&str]) {
        crate::lanes::worktree::isolate_test_env();
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A goal whose run `run_id` is live, admitted and started through the store. Returns its
    /// lane key.
    async fn insert_goal_run(pool: &SqlitePool, goal_id: &str, run_id: &str) -> String {
        use ferryx_hub_work::{store, Attempt, Command};

        let identity = crate::supervisor::ensure_identity(pool, "owner-1")
            .await
            .unwrap();
        let project = crate::supervisor::create_project(
            pool,
            &identity.supervisor_id,
            "proj",
            "github.com/example/proj",
        )
        .await
        .unwrap();
        crate::supervisor::bind_project_host(pool, &project.project_id, "local", "/tmp/wt/.git")
            .await
            .unwrap();
        let request = crate::supervisor::AdmitRequest {
            supervisor_id: identity.supervisor_id,
            owner_principal: "owner-1".into(),
            source_adapter: crate::supervisor::ChannelProvider::CLI,
            source_message_id: goal_id.to_owned(),
            body: "seed".into(),
            project_id: project.project_id,
            channel_binding_id: None,
            target: crate::supervisor::ExecutionTarget {
                kind: crate::supervisor::ExecutionKind::Pty,
                host_id: "local".into(),
            },
            title: "title".into(),
            cwd: "/tmp/wt".into(),
            instruction: "do it".into(),
            requirements: vec![crate::goals::contract::RequirementSpec {
                id: "r1".into(),
                text: "it works".into(),
                verifier: "owner".into(),
            }],
            mode: crate::goals::types::GoalMode::Full,
            turn_limit: 2,
            operation_grant: Vec::new(),
        };
        crate::supervisor::admit_request_with(
            pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            &request,
            &crate::supervisor::AdmitTerms {
                goal_id: Some(goal_id.parse().unwrap()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .receipt;
        let revocations = Default::default();
        let context = store::Context {
            revocations: &revocations,
            now_ms: chrono::Utc::now().timestamp_millis(),
            delivery: None,
        };
        let claim = Command::Claim {
            run_id: run_id.to_owned(),
            harness_id: "author".to_owned(),
            account_id: String::new(),
        };
        let applied = store::apply(pool, &context, goal_id, claim).await.unwrap();
        let dispatch = applied.goals[0].attempt().unwrap();
        let started = Command::Started {
            attempt: Attempt {
                request: dispatch.request,
                generation: dispatch.generation,
                run_id: run_id.to_owned(),
            },
            session: "seed-pane".to_owned(),
        };
        store::apply(pool, &context, goal_id, started)
            .await
            .unwrap();
        sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
            .bind(goal_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_command_question_ends_when_its_turn_closes() {
        let turn = Arc::new(Mutex::new(Some("r1".to_owned())));
        let seen = Arc::clone(&turn);
        let live: LiveRequest = Arc::new(move || lock(&seen).clone());
        let mut waiting = tokio::spawn(turn_closed(live, "r1".to_owned()));

        tokio::time::advance(TURN_WATCH * 3).await;
        tokio::task::yield_now().await;
        assert!(
            !waiting.is_finished(),
            "the question stays while its turn runs"
        );

        *lock(&turn) = Some("r2".to_owned());
        tokio::time::timeout(TURN_WATCH * 4, &mut waiting)
            .await
            .expect("the question ends with its turn")
            .unwrap();
    }

    #[test]
    fn a_pane_without_a_goal_is_told_apart_from_a_goals_pane() {
        assert!(pane::is_free_pane_id("pane-0123"));
        assert!(!pane::is_free_pane_id(&format!(
            "{GOAL_TOKEN_PREFIX}pane-0123"
        )));
    }

    #[cfg(unix)]
    #[test]
    fn only_a_goals_shim_asks_about_a_commit_off_a_lane_branch() {
        let commit = ["commit", "-m", "x"].map(str::to_owned);
        let push = ["push", "origin", "feat/x"].map(str::to_owned);
        let goal = Some("goal-abc");
        assert!(asks_hub(goal, "git", &commit, |_| false));
        assert!(!asks_hub(goal, "git", &commit, |_| true));
        for token in [Some("abc"), None] {
            assert!(!asks_hub(token, "git", &commit, |_| false), "{token:?}");
            assert!(asks_hub(token, "git", &push, |_| false), "{token:?}");
        }
    }

    #[tokio::test]
    async fn goal_run_with_its_own_worktree_does_not_commit_on_the_target_branch() {
        for door in DOORS {
            let pool = crate::storage::memory().await.unwrap();
            let dir =
                TempDir(std::env::temp_dir().join(format!("guard-own-{}", uuid::Uuid::new_v4())));
            let main_repo = dir.0.join("main");
            std::fs::create_dir_all(&main_repo).unwrap();
            git_sync(&main_repo, &["init", "-b", "main"]);
            git_sync(&main_repo, &["commit", "--allow-empty", "-m", "base"]);
            let tree = dir.0.join("wt");
            let (main, wt) = (main_repo.to_str().unwrap(), tree.to_str().unwrap());
            git_sync(&main_repo, &["worktree", "add", "-b", "lane/own", wt]);
            let goal_id = uuid::Uuid::new_v4().to_string();
            let own_lane = insert_goal_run(&pool, &goal_id, "own-run").await;
            let guard = guarded(door, &pool, "own-run", wt);
            let token = guard.token.clone();
            // Without a worktree of its own the goal works in the checkout.
            let commit = "git commit -m x";
            assert_eq!(verdict_in(&token, commit, Some(main)).await.0, "allow");

            sqlx::query(
                "INSERT INTO lane_owned_worktrees(lane_key, path, state, repo, branch, origin_cwd)
                 VALUES(?, ?, 'registered', ?, 'lane/own', ?)",
            )
            .bind(&own_lane)
            .bind(wt)
            .bind(main)
            .bind(main)
            .execute(&pool)
            .await
            .unwrap();
            let via = format!("git -C {main} commit -m x");
            for (command, cwd) in [
                (commit, main),
                (via.as_str(), wt),
                ("git cherry-pick abc", main),
                ("git reset --hard HEAD", main),
                ("git update-ref refs/heads/main HEAD", wt),
                ("git branch -f main HEAD", wt),
                ("git switch -C main", wt),
            ] {
                let (verdict, reason) = verdict_in(&token, command, Some(cwd)).await;
                assert_eq!(verdict, "deny", "{command}");
                assert!(reason.unwrap().contains(wt), "{command}");
            }
            for (command, cwd) in [
                (commit, wt),
                ("git commit --dry-run", main),
                ("git cherry-pick --abort", main),
                ("git reset HEAD file", main),
                ("git reset -- file", main),
                ("git branch -f other HEAD", wt),
            ] {
                let verdict = verdict_in(&token, command, Some(cwd)).await.0;
                assert_eq!(verdict, "allow", "{command}");
            }
            // Nor may it merge there; in its own worktree that stays allowed.
            git_sync(&main_repo, &["switch", "-c", "side"]);
            for command in ["git merge x", "git pull origin x", "git rebase x"] {
                let (verdict, reason) = verdict_in(&token, command, Some(main)).await;
                assert_eq!(verdict, "deny", "{command}");
                assert!(reason.unwrap().contains("owner's checkout"), "{command}");
                assert_eq!(verdict_in(&token, command, Some(wt)).await.0, "allow");
            }
            for command in ["git merge --abort", "git rebase --quit"] {
                assert_eq!(verdict_in(&token, command, Some(main)).await.0, "allow");
            }
            git_sync(&main_repo, &["switch", "main"]);
            let stdin = verdict_in(&token, "git update-ref --stdin", Some(wt)).await;
            let why = stdin.1.unwrap();
            assert!(why.contains("instead of --stdin"), "{why}");
            assert!(!why.contains("do not commit"), "{why}");
            // The owner's checkout is not the worker's, whatever it has checked out.
            for switch in [
                ["switch", "-c", "feature-x"],
                ["switch", "--detach", "HEAD"],
            ] {
                git_sync(&main_repo, &switch);
                for command in [commit, "git reset --hard HEAD"] {
                    let (verdict, reason) = verdict_in(&token, command, Some(main)).await;
                    assert_eq!(verdict, "deny", "{switch:?} {command}");
                    let reason = reason.unwrap();
                    assert!(reason.contains("owner's checkout"), "{reason}");
                    assert!(reason.contains(wt), "{reason}");
                }
                assert_eq!(verdict_in(&token, commit, Some(wt)).await.0, "allow");
            }
            #[cfg(unix)]
            {
                git_sync(&main_repo, &["switch", "-c", "lane/owners"]);
                let fast = |folder: &str| {
                    let argv = ["-C", folder, "commit"].map(str::to_owned);
                    on_lane_branch(Path::new("git"), &argv, &BranchWrite::Head)
                };
                assert!(fast(wt));
                assert!(!fast(main));
            }

            let stored = crate::supervisor::admission::worker_instruction(
                "Do it",
                &[],
                "Do it",
                None,
                main,
                "local",
                &[],
            );
            let sent = crate::supervisor::admission::for_send(&pool, &own_lane, &stored)
                .await
                .unwrap();
            assert!(sent.contains(&format!("Work folder: {wt}.")), "{sent}");
            assert!(!sent.contains(&format!("Scope: {main}")), "{sent}");
            let owners = "Scope: the login page.\nThen work only inside your starting directory. \
                          Allowed operations: edit.";
            let sent = crate::supervisor::admission::for_send(&pool, "own", owners)
                .await
                .unwrap();
            assert_eq!(sent, owners);
        }
    }

    #[tokio::test]
    async fn goal_run_refuses_merge_even_when_merge_rule_allows() {
        for door in DOORS {
            let pool = crate::storage::memory().await.unwrap();
            set_rule(&pool, "", Action::Merge, Decision::Allow)
                .await
                .unwrap();

            let plain_guard = guarded(door, &pool, "plain-run", "/tmp");
            let plain_token = plain_guard.token.clone();
            assert_eq!(verdict(&plain_token, "gh pr merge 5").await, "allow");

            let goal_id = uuid::Uuid::new_v4().to_string();
            insert_goal_run(&pool, &goal_id, "goal-run").await;
            let goal_guard = guarded(door, &pool, "goal-run", "/tmp/wt");
            let goal_token = goal_guard.token.clone();
            for cmd in ["gh pr merge 5", "git push origin main"] {
                let (v, reason) = verdict_in(&goal_token, cmd, None).await;
                assert_eq!(v, "deny", "{cmd}");
                assert!(
                    reason
                        .as_deref()
                        .unwrap_or("")
                        .contains("Ferryx delivers the change itself"),
                    "{cmd}: {reason:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn goal_run_allows_local_merge_on_feature_and_refuses_on_target_branch() {
        for door in DOORS {
            let pool = crate::storage::memory().await.unwrap();
            set_rule(&pool, "", Action::Merge, Decision::Allow)
                .await
                .unwrap();
            set_rule(&pool, "", Action::PushBranch, Decision::Allow)
                .await
                .unwrap();

            let dir =
                TempDir(std::env::temp_dir().join(format!("guard-git-{}", uuid::Uuid::new_v4())));
            let main_repo = dir.0.join("main");
            let wt_repo = dir.0.join("wt");
            std::fs::create_dir_all(&main_repo).unwrap();
            git_sync(&main_repo, &["init", "-b", "main"]);
            std::fs::write(main_repo.join("a.txt"), "init\n").unwrap();
            git_sync(&main_repo, &["add", "a.txt"]);
            git_sync(&main_repo, &["commit", "-m", "init"]);
            git_sync(
                &main_repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "feature",
                    wt_repo.to_str().unwrap(),
                ],
            );

            let goal_id = uuid::Uuid::new_v4().to_string();
            insert_goal_run(&pool, &goal_id, "goal-run-2").await;
            let guard = guarded(door, &pool, "goal-run-2", wt_repo.to_str().unwrap());
            let token = guard.token.clone();
            let wt_cwd = wt_repo.to_str().unwrap();
            let main_cwd = main_repo.to_str().unwrap();

            for cmd in ["git merge main", "git pull", "git rebase main"] {
                assert_eq!(
                    verdict_in(&token, cmd, Some(wt_cwd)).await.0,
                    "allow",
                    "{cmd}"
                );
            }

            for cmd in ["git merge feature", "git pull", "git rebase feature"] {
                let (verdict, reason) = verdict_in(&token, cmd, Some(main_cwd)).await;
                assert_eq!(verdict, "deny", "{cmd}");
                assert_eq!(reason.as_deref(), Some(FERRYX_DELIVERS_REASON), "{cmd}");
            }

            let cross = format!("git -C {main_cwd} merge feature");
            assert_eq!(verdict_in(&token, &cross, Some(wt_cwd)).await.0, "deny");

            // --git-dir=<main>/.git --work-tree=<wt> still targets main and must be refused.
            let split_opts =
                format!("git --git-dir={main_cwd}/.git --work-tree={wt_cwd} merge feature");
            assert_eq!(
                verdict_in(&token, &split_opts, Some(wt_cwd)).await.0,
                "deny"
            );

            let missing = "git -C /nonexistent-guard-dir merge feature";
            assert_eq!(verdict_in(&token, missing, Some(wt_cwd)).await.0, "deny");

            // Checking out main in own worktree and merging is also refused.
            git_sync(&main_repo, &["checkout", "--detach"]);
            git_sync(&wt_repo, &["checkout", "main"]);
            assert_eq!(
                verdict_in(&token, "git merge feature", Some(wt_cwd))
                    .await
                    .0,
                "deny"
            );

            // origin/HEAD = develop refuses push to develop (explicit, HEAD, or omitted).
            git_sync(&wt_repo, &["checkout", "-b", "develop"]);
            git_sync(
                &wt_repo,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/develop",
                ],
            );
            for cmd in [
                "git push origin HEAD:develop",
                "git push origin +develop",
                "git push -o ci.skip origin +develop",
                "git push origin refs/heads/*:refs/heads/*",
                "git push origin :",
                "git push origin +:",
                "git push origin HEAD:heads/develop",
                "git push --all origin",
                "git push --mirror origin",
                "git push --branches origin",
                "git push -o ci.skip origin",
                "git push origin",
                "git push",
            ] {
                let (verdict, reason) = verdict_in(&token, cmd, Some(wt_cwd)).await;
                assert_eq!(verdict, "deny", "{cmd}");
                assert_eq!(reason.as_deref(), Some(FERRYX_DELIVERS_REASON), "{cmd}");
            }
            assert_eq!(
                verdict_in(&token, "git push origin HEAD:feature", Some(wt_cwd))
                    .await
                    .0,
                "allow"
            );

            let plain_guard = guarded(door, &pool, "plain-run-2", main_cwd);
            let plain_token = plain_guard.token.clone();
            assert_eq!(
                verdict_in(&plain_token, "git merge feature", Some(main_cwd))
                    .await
                    .0,
                "allow"
            );
        }
    }

    #[tokio::test]
    async fn a_pane_between_turns_has_only_what_the_owners_rules_allow() {
        let pool = crate::storage::memory().await.unwrap();
        let folder = TempDir(std::env::temp_dir().join(format!("pane-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir_all(folder.0.join("build")).unwrap();
        let turn = Arc::new(Mutex::new(None));
        let pane = enrolled(pane_spec(&pool, folder.0.to_str().unwrap(), None, &turn));
        // In a turn a pane deletes in its folder as a run does; between turns it may not.
        assert_eq!(verdict(&pane.token, "rm -rf build").await, "deny");
        *lock(&turn) = Some("message-1".to_owned());
        assert_eq!(verdict(&pane.token, "rm -rf build").await, "allow");
        *lock(&turn) = None;
        assert_eq!(verdict(&pane.token, "rm -rf build").await, "deny");
        assert_eq!(verdict(&pane.token, "git status").await, "allow");
        set_rule(&pool, "", Action::PushBranch, Decision::Allow)
            .await
            .unwrap();
        assert_eq!(
            verdict(&pane.token, "git push origin feat/x").await,
            "allow"
        );
    }

    #[tokio::test]
    async fn a_pane_started_in_the_home_folder_deletes_nothing_there_without_a_rule() {
        let pool = crate::storage::memory().await.unwrap();
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .expect("a home folder");
        let turn = Arc::new(Mutex::new(Some("message-1".to_owned())));
        let pane = enrolled(pane_spec(&pool, &home, None, &turn));
        let documents = format!("rm -rf {}", Path::new(&home).join("Documents").display());
        for command in ["rm -rf build", documents.as_str()] {
            assert_eq!(verdict(&pane.token, command).await, "deny", "{command}");
        }
        set_rule(&pool, "", Action::Delete, Decision::Allow)
            .await
            .unwrap();
        assert_eq!(verdict(&pane.token, "rm -rf build").await, "allow");
    }

    #[tokio::test]
    async fn a_worker_panes_goal_is_ruled_between_turns_and_a_turns_goal_by_its_request() {
        let pool = crate::storage::memory().await.unwrap();
        set_rule(&pool, "", Action::Merge, Decision::Allow)
            .await
            .unwrap();
        let goal_id = uuid::Uuid::new_v4().to_string();
        insert_goal_run(&pool, &goal_id, "message-2").await;
        let turn = Arc::new(Mutex::new(None));
        let worker = enrolled(pane_spec(&pool, "/tmp", Some(&goal_id), &turn));
        let other = enrolled(pane_spec(&pool, "/tmp", None, &turn));
        assert_eq!(verdict(&worker.token, "gh pr merge 5").await, "deny");
        assert_eq!(verdict(&other.token, "gh pr merge 5").await, "allow");
        *lock(&turn) = Some("message-2".to_owned());
        assert_eq!(verdict(&other.token, "gh pr merge 5").await, "deny");
    }

    #[tokio::test]
    async fn a_turn_or_pane_that_ends_while_a_command_is_decided_takes_the_permission_with_it() {
        let pool = crate::storage::memory().await.unwrap();
        set_rule(&pool, "", Action::PushBranch, Decision::Allow)
            .await
            .unwrap();
        let push = "git push origin feat/x";
        // The turn closes right after the check read it.
        let read = Arc::new(Mutex::new(false));
        let mut spec = pane_spec(&pool, "/tmp", None, &Arc::default());
        spec.live_request = Arc::new(move || {
            let closed = std::mem::replace(&mut *lock(&read), true);
            (!closed).then(|| "message-1".to_owned())
        });
        let closing = enrolled(spec);
        assert_eq!(verdict(&closing.token, push).await, "deny");
        // The pane exits during the check.
        let id = Arc::new(Mutex::new(String::new()));
        let mut spec = pane_spec(&pool, "/tmp", None, &Arc::default());
        let exiting_id = Arc::clone(&id);
        spec.live_request = Arc::new(move || {
            pane::drop_pane(&lock(&exiting_id));
            Some("message-1".to_owned())
        });
        let exiting = enrolled(spec);
        *lock(&id) = exiting.token.clone();
        assert_eq!(verdict(&exiting.token, push).await, "deny");
    }

    #[tokio::test]
    async fn an_exited_pane_is_not_guarded_again_by_a_late_renewal() {
        let pool = crate::storage::memory().await.unwrap();
        let turn = Arc::new(Mutex::new(None));
        let pane = enrolled(pane_spec(&pool, "/tmp", None, &turn));
        assert!(pane::drop_pane(&pane.token));
        let spec = pane_spec(&pool, "/tmp", None, &turn);
        assert!(pane::renew(&pane.token, spec.clone()).await.is_none());
        pane::enroll(&pane.token, spec);
        assert_eq!(verdict(&pane.token, "git status").await, "deny");
    }

    #[tokio::test]
    async fn rules_that_cannot_be_read_allow_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        set_rule(&pool, "", Action::PushBranch, Decision::Allow)
            .await
            .unwrap();
        let turn = Arc::new(Mutex::new(Some("message-1".to_owned())));
        let pane = enrolled(pane_spec(&pool, "/tmp", None, &turn));
        pool.close().await;
        let (verdict, reason) = verdict_in(&pane.token, "git push origin feat/x", None).await;
        assert_eq!(verdict, "deny");
        assert!(reason.unwrap().contains("could not decide"));
    }

    #[tokio::test]
    async fn only_a_panes_id_is_renewed_or_dropped() {
        let pool = crate::storage::memory().await.unwrap();
        let run = register(pool.clone(), "not-a-pane", "/nowhere");
        let token = run.env().1;
        let turn = Arc::new(Mutex::new(None));
        let spec = pane_spec(&pool, "/nowhere", None, &turn);
        assert!(pane::renew(&token, spec).await.is_none());
        assert!(!pane::drop_pane(&token));
        assert_eq!(verdict(&token, "git status").await, "allow");
    }
}
