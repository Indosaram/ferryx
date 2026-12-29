//! The registration of a pane the hub launches. It lasts as long as the pane: the launcher
//! [`create`]s it, puts what it returns in the pane's launch profile, [`renew`]s it after a
//! daemon handover or a hub restart, and [`drop_pane`]s it when the pane exits. It is held in
//! memory, so until it is renewed the pane's governed commands are refused.
//!
//! The pane's id is no secret. It lets a process of this user ask what the hub would rule, over
//! a control socket that only this user can open; it runs nothing.

use std::ffi::OsString;
use std::path::PathBuf;

use sqlx::SqlitePool;

use super::{
    answers, installed_shims, lock, BotScope, GuardUnavailable, Installed, LiveRequest, Run,
    EXITED, GOAL_TOKEN_PREFIX, GUARD_RUN_ENV, RUNS,
};

/// What the hub knows about a pane it guards.
#[derive(Clone)]
pub struct PaneSpec {
    pub pool: SqlitePool,
    pub state_dir: PathBuf,
    /// The `PATH` the pane's agent gets, without the guard.
    pub search_path: OsString,
    /// The folder the pane works in.
    pub cwd: String,
    /// The goal a worker pane works for: its branch rules hold between its turns too.
    pub goal_id: Option<String>,
    /// Which message's turn is live in the pane, read from the hub's turn registry.
    pub live_request: LiveRequest,
}

/// What the pane's launch adds to run guarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardLaunch {
    /// Names the registration in [`renew`] and [`drop_pane`].
    pub pane_id: String,
    /// Goes in front of the pane's `PATH`.
    pub path_prefix: PathBuf,
    /// Set in the pane's environment.
    pub env: Vec<(String, String)>,
    /// The programs written into `path_prefix`.
    pub files: Vec<PathBuf>,
}

/// The id prefix of a pane that works for a goal: its shims ask the hub about branch writes.
fn pane_prefix() -> String {
    format!("{GOAL_TOKEN_PREFIX}pane-")
}

/// The id prefix of a pane without a goal: its shims ask only about governed commands, so its
/// ordinary commits never wait on (or are refused for) a hub that is down.
const FREE_PANE_PREFIX: &str = "pane-";

fn is_pane_id(pane_id: &str) -> bool {
    pane_id.starts_with(&pane_prefix()) || is_free_pane_id(pane_id)
}

/// A pane guarded without a goal: its commits are ruled by the ordinary rules alone.
pub(super) fn is_free_pane_id(pane_id: &str) -> bool {
    pane_id.starts_with(FREE_PANE_PREFIX)
}

/// Guards a pane that is about to start. An error means it must not start.
pub async fn create(spec: PaneSpec) -> Result<GuardLaunch, GuardUnavailable> {
    let unique = uuid::Uuid::new_v4().simple();
    let pane_id = match spec.goal_id {
        Some(_) => format!("{}{unique}", pane_prefix()),
        None => format!("{FREE_PANE_PREFIX}{unique}"),
    };
    arm_pane(pane_id, spec).await
}

/// Guards again the running pane `pane_id`, which [`create`] named: the shims are written for
/// this daemon and the registration reads this hub. `None` for an id that names no pane, or one
/// that exited.
pub async fn renew(pane_id: &str, spec: PaneSpec) -> Option<Result<GuardLaunch, GuardUnavailable>> {
    if !is_pane_id(pane_id) {
        return None;
    }
    let armed = arm_pane(pane_id.to_owned(), spec).await;
    // It may have exited while the shims were written.
    let runs = lock(&RUNS);
    let exited = lock(&EXITED).contains(pane_id);
    drop(runs);
    (!exited).then_some(armed)
}

/// Ends the registration of a pane that exited, for good: the pane must be gone, not merely its
/// agent. Returns whether there was one.
pub fn drop_pane(pane_id: &str) -> bool {
    if !is_pane_id(pane_id) {
        return false;
    }
    let mut runs = lock(&RUNS);
    lock(&EXITED).insert(pane_id.to_owned());
    runs.remove(pane_id).is_some()
}

async fn arm_pane(pane_id: String, spec: PaneSpec) -> Result<GuardLaunch, GuardUnavailable> {
    let (socket, installed) = installed_shims(&spec.state_dir, &spec.search_path).await?;
    let served = socket.clone();
    crate::running_bot::spawn_blocking(move || answers(&served))
        .await
        .map_err(std::io::Error::other)?
        .map_err(|error| {
            GuardUnavailable::NoControlSocket(format!("{} : {error}", socket.display()))
        })?;
    let launch = launch(pane_id, installed);
    enroll(&launch.pane_id, spec);
    Ok(launch)
}

pub(super) fn enroll(pane_id: &str, spec: PaneSpec) {
    let run = Run {
        pool: spec.pool,
        cwd: spec.cwd,
        bot: BotScope::current(),
        live: spec.live_request,
        goal_id: spec.goal_id,
    };
    let mut runs = lock(&RUNS);
    if !lock(&EXITED).contains(pane_id) {
        runs.insert(pane_id.to_owned(), run);
    }
}

fn launch(pane_id: String, installed: Installed) -> GuardLaunch {
    let env = vec![(GUARD_RUN_ENV.to_owned(), pane_id.clone())];
    #[cfg(windows)]
    let env = [env, super::windows::shell_env(&installed)].concat();
    let files = installed
        .programs
        .iter()
        .map(|name| {
            let file = installed.dir.join(name);
            if cfg!(windows) {
                file.with_extension("exe")
            } else {
                file
            }
        })
        .collect();
    GuardLaunch {
        pane_id,
        path_prefix: installed.dir,
        env,
        files,
    }
}
