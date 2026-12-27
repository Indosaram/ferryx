//! The owner's autonomy rules for commands an agent runs in its own shell without asking.
//!
//! [`super::fap_host`] puts a directory of shims first on the `PATH` of each run it starts and
//! hands the run a random token ([`GUARD_RUN_ENV`]). A shim runs the daemon's own executable
//! ([`run`]), which execs the real program at once unless [`autonomy_rules::is_governed`] says
//! the command takes a governed action. Then the hub decides over `control.sock` ([`reply`]):
//! the rules, then without one what the run was given ([`within_grant`]: deleting in its own
//! folder, a push the goal was granted), and for a goal's run the owner, asked like any question
//! of a run. A run with no goal has nobody to wait for, so what is left is refused. A harness that asked
//! its own permission for the same command makes the owner answer twice.
//!
//! **What still gets past:**
//! - a command called by an absolute or relative path (`/usr/bin/git`, `./node_modules/.bin/x`);
//! - a shell that reorders `PATH`: a login shell on macOS runs `path_helper`, which moves the
//!   system folders (`git`, `rm`) ahead of the guard, and `npx`/`bun x` prepend their own;
//! - a harness that takes no environment from the hub (a relay or a terminal agent), which runs
//!   unguarded and is reported by `hub status`;
//! - another program or spelling with the same effect (`find -delete`, a git alias, `gh api`);
//! - every command on Windows, where no guard is installed.
//!
//! A process that kept an ended run's token (a shared agent server, or a hub restart) is
//! refused its governed commands.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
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
#[cfg(unix)]
const BLOCKED_EXIT_CODE: i32 = 126;
#[cfg(unix)]
const NOT_FOUND_EXIT_CODE: i32 = 127;
/// How long a command waits for the owner before it is refused.
const OWNER_WAIT: Duration = Duration::from_secs(10 * 60);
/// Longest command shown to the owner.
const SHOWN_CHARS: usize = 2_000;

#[cfg_attr(not(unix), allow(dead_code))]
struct Control {
    socket: PathBuf,
    program: PathBuf,
}

struct Run {
    pool: SqlitePool,
    run_id: String,
    cwd: String,
    /// The bot that started the run, whose queue asks its owner.
    bot: BotScope,
}

static CONTROL: Mutex<Option<Control>> = Mutex::new(None);
static RUNS: LazyLock<Mutex<HashMap<String, Run>>> = LazyLock::new(Mutex::default);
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

/// Why agents currently run without the guard, for `hub status`.
pub fn gap() -> Option<String> {
    lock(&GAP).clone()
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

/// Mints the token of run `run_id` of the bot running now.
pub fn register(pool: SqlitePool, run_id: &str, cwd: &str) -> RunGuard {
    // Unguessable, yet the same when a start is retried: fap refuses a repeated start that hands
    // another value.
    let token = super::sha256_hex(&format!("{}:{run_id}", *SECRET));
    let run = Run {
        pool,
        run_id: run_id.to_owned(),
        cwd: cwd.to_owned(),
        bot: BotScope::current(),
    };
    lock(&RUNS).insert(token.clone(), run);
    RunGuard { token }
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
    #[cfg(unix)]
    {
        let control = lock(&CONTROL)
            .as_ref()
            .map(|control| (control.socket.clone(), control.program.clone()));
        // A process without a hub daemon (or whose path [`set_control`] could not record).
        let Some((socket, program)) = control else {
            tracing::warn!("no hub control socket here; agent commands are not guarded");
            return None;
        };
        let (state_dir, search_path) = (state_dir.to_owned(), search_path.clone());
        let installed = crate::running_bot::spawn_blocking(move || {
            install_guards(&state_dir, &program, &socket, &search_path)
        })
        .await;
        match installed {
            Ok(Ok(_)) => {
                *lock(&GAP) = None;
                Some(register(pool.clone(), run_id, cwd))
            }
            Ok(Err(error)) => {
                record_gap(format!("the guard programs were not installed: {error}"));
                None
            }
            Err(error) => {
                record_gap(format!("the guard programs were not installed: {error}"));
                None
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pool, state_dir, search_path, run_id, cwd);
        record_gap("there is no command guard on this platform");
        None
    }
}

/// Writes a shim for every guarded program that `search_path` holds, so no program seems
/// installed that is not.
#[cfg(unix)]
pub fn install_guards(
    state_dir: &Path,
    program: &Path,
    socket: &Path,
    search_path: &OsString,
) -> std::io::Result<PathBuf> {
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
    for name in autonomy_rules::GUARDED_PROGRAMS {
        let shim = dir.join(name);
        if resolve_real_program(name, search_path).is_none() {
            match std::fs::remove_file(&shim) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => continue,
            }
        }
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
    Ok(dir)
}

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

/// The shim's side: `<socket> <program> [args...]`. Returns only when the real program was not
/// started; otherwise this process becomes it, with its stdio, exit status and signals.
#[cfg(unix)]
pub fn run(mut args: impl Iterator<Item = OsString>) -> i32 {
    use std::os::unix::process::CommandExt;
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
    if autonomy_rules::is_governed(&program, &argv) {
        if let Err(reason) = check(Path::new(&socket), &program, argv) {
            eprintln!("ferryx: {program} was not run: {reason}");
            return BLOCKED_EXIT_CODE;
        }
    }
    let error = std::process::Command::new(&real)
        .arg0(&program)
        .args(&args)
        .exec();
    eprintln!("ferryx: {} did not start: {error}", real.display());
    BLOCKED_EXIT_CODE
}

/// Asks the hub about a governed command. Anything but its allow refuses.
#[cfg(unix)]
fn check(socket: &Path, program: &str, argv: Vec<String>) -> std::result::Result<(), String> {
    use std::io::{BufRead, BufReader, Write};
    let token = std::env::var(GUARD_RUN_ENV)
        .map_err(|_| format!("this shell has no {GUARD_RUN_ENV}, so no run is asking"))?;
    let cwd = std::env::current_dir()
        .ok()
        .map(|dir| dir.to_string_lossy().into_owned());
    let line = crate::control::control_line(crate::control::ControlOp::GuardCheck {
        token,
        program: program.to_owned(),
        argv,
        cwd,
    });
    let unreachable = |error: std::io::Error| {
        format!("the Ferryx hub cannot be reached ({error}), so no governed command runs")
    };
    let mut stream = std::os::unix::net::UnixStream::connect(socket).map_err(unreachable)?;
    stream
        .set_read_timeout(Some(OWNER_WAIT + Duration::from_secs(60)))
        .map_err(unreachable)?;
    stream.write_all(line.as_bytes()).map_err(unreachable)?;
    let mut answer = String::new();
    BufReader::new(stream)
        .read_line(&mut answer)
        .map_err(unreachable)?;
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

/// The hub's side: the control line answering one `guard_check`.
pub async fn reply(token: &str, program: &str, argv: &[String], cwd: Option<&str>) -> String {
    let run = lock(&RUNS).get(token).map(|run| {
        (
            run.pool.clone(),
            run.run_id.clone(),
            run.cwd.clone(),
            run.bot.clone(),
        )
    });
    let refused = match run {
        None => Some("no live run has this token".to_owned()),
        Some((pool, run_id, run_cwd, bot)) => {
            let cwd = cwd.unwrap_or(&run_cwd);
            bot.scope(refusal(&pool, &run_id, &run_cwd, cwd, program, argv))
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "an agent's command was not decided");
                    Some(format!("the hub could not decide it: {error}"))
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

/// Why the command may not run; `None` when it may.
async fn refusal(
    pool: &SqlitePool,
    run_id: &str,
    folder: &str,
    cwd: &str,
    program: &str,
    argv: &[String],
) -> Result<Option<String>> {
    if !autonomy_rules::is_governed(program, argv) {
        return Ok(None);
    }
    let goal: Option<(String, String)> = sqlx::query_as(
        "SELECT g.goal_id, g.project_id FROM supervisor_goal_runs r
           JOIN supervisor_goals g ON g.goal_id = r.goal_id
          WHERE r.run_id = ?",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?;
    let project = match &goal {
        Some((_, project)) => project.clone(),
        None => autonomy_rules::project_for_path(pool, Some(cwd)).await?,
    };
    match autonomy_rules::decide_argv(pool, &project, program, argv).await? {
        Decision::Allow => return Ok(None),
        Decision::Deny => return Ok(Some(autonomy_rules::DENIED_REASON.to_owned())),
        Decision::Ask => {}
    }
    if let Some((action, plain)) = autonomy_rules::unruled(pool, &project, program, argv).await? {
        let grant = match &goal {
            Some((goal_id, _)) => Some(goal_grant(pool, goal_id).await?),
            None => None,
        };
        let grant = grant.as_deref();
        if within_grant(action, plain, grant, folder, cwd, program, argv).await? {
            return Ok(None);
        }
    }
    let (Some((goal_id, _)), Some(queue)) = (goal, super::owner_commands::run_queue()) else {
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
    let asked = queue.ask_command(&goal_id, run_id, &shown);
    Ok(match tokio::time::timeout(OWNER_WAIT, asked).await {
        Ok(Ok(true)) => None,
        Ok(Ok(false)) => Some("the owner did not allow it".to_owned()),
        Ok(Err(error)) => return Err(error.into()),
        Err(_) => Some("the owner did not answer in time".to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::autonomy_rules::{set_rule, Action};

    async fn verdict(token: &str, command: &str) -> String {
        let words: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
        let reply = reply(token, &words[0], &words[1..], None).await;
        let reply: serde_json::Value = serde_json::from_str(reply.trim()).unwrap();
        reply["verdict"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn a_run_deletes_in_its_own_folder_without_asking_unless_a_rule_says_so() {
        let pool = crate::storage::memory().await.unwrap();
        let root = std::env::temp_dir().join(format!("guard-{}", uuid::Uuid::new_v4()));
        let folder = root.join("work");
        std::fs::create_dir_all(folder.join("build")).unwrap();
        // The home stands in for a place outside both the folder and the temporary folder.
        let home = std::env::current_dir().unwrap();
        // The token derives from the run id, so tests running at once need their own.
        let guard = register(pool.clone(), "deleting-run", folder.to_str().unwrap());
        let token = guard.env().1;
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
        let pool = crate::storage::memory().await.unwrap();
        let guard = register(pool.clone(), "run", "/nowhere");
        let token = guard.env().1;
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
