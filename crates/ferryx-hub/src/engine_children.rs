//! Engine processes left behind by a previous hub process.
//!
//! Every mhc engine the hub spawns (the supervisor engine, each per-turn RPC engine) is
//! recorded in `engine_children` with its OS start-time token and a hash of its command line.
//! When a hub starts it terminates the process groups of rows whose owning hub process is gone,
//! but only while the recorded pid still has the recorded start time and command line, so a
//! reused pid, a process the hub never recorded and the daemon's PTY sessions are never
//! signalled (audit 2026-12: 728 mhc processes on the hub host, 318 of them orphans).
//!
//! Unix only: other platforms record nothing and the reaper logs that it is skipped.

use std::sync::Mutex;

use sqlx::SqlitePool;

use crate::error::Result;

/// How long a terminated group gets to exit on SIGTERM before it is sent SIGKILL.
#[cfg(unix)]
const TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// What the OS reports about a running process: enough to tell it from a later process that
/// reused its pid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Start time as the OS prints it (Linux: `<boot_id>:<clock ticks since boot>`; macOS/BSD:
    /// `lstart` in the C locale).
    pub started: String,
    /// SHA-256 of the whitespace-normalized command line.
    pub command_sha256: String,
    /// Executable base name, for log lines only.
    pub program: String,
}

#[derive(Clone, Debug)]
struct Row {
    pid: i64,
    pgid: i64,
    identity: Identity,
}

struct Recorder {
    pool: SqlitePool,
    generation: String,
    owner_pid: i64,
    owner_started: String,
}

struct State {
    recorder: Option<Recorder>,
    /// Children spawned before the hub opened its database; written when it does.
    pending: Vec<Row>,
}

static STATE: Mutex<State> = Mutex::new(State {
    recorder: None,
    pending: Vec::new(),
});

/// A recorded engine child. Dropping it (the child exited or was killed with its owner
/// handle) forgets the row; a row that outlives its child is harmless because the reaper
/// re-checks the process identity first.
#[must_use = "dropping the handle forgets the recorded child at once"]
#[derive(Debug, Default)]
pub struct Tracked {
    key: Option<(i64, String)>,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let Some((pid, started)) = self.key.take() else {
            return;
        };
        let mut state = STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(recorder) = state.recorder.as_ref() else {
            state
                .pending
                .retain(|row| !(row.pid == pid && row.identity.started == started));
            return;
        };
        let pool = recorder.pool.clone();
        let owner_pid = recorder.owner_pid;
        drop(state);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(crate::running_bot::carry(async move {
                if let Err(error) = sqlx::query(
                    "DELETE FROM engine_children WHERE owner_pid = ? AND pid = ? AND started = ?",
                )
                .bind(owner_pid)
                .bind(pid)
                .bind(&started)
                .execute(&pool)
                .await
                {
                    tracing::debug!(%error, pid, "exited engine child row was not removed");
                }
            }));
        }
    }
}

/// Records a freshly spawned engine child that leads its own process group
/// (`process_group(0)`). Before the hub database is open the child is kept in memory and
/// written by [`start`].
pub async fn track(pid: Option<u32>) -> Tracked {
    let Some(pid) = pid else {
        return Tracked::default();
    };
    // Nothing is recorded where the reaper cannot run; `start` logs that once.
    if cfg!(not(unix)) {
        return Tracked::default();
    }
    let identity = match crate::running_bot::spawn_blocking(move || probe(pid)).await {
        Ok(Some(identity)) => identity,
        Ok(None) => {
            tracing::warn!(pid, "engine child exited before it could be recorded");
            return Tracked::default();
        }
        Err(error) => {
            tracing::warn!(%error, pid, "engine child was not recorded");
            return Tracked::default();
        }
    };
    let row = Row {
        pid: i64::from(pid),
        pgid: i64::from(pid),
        identity,
    };
    let key = Some((row.pid, row.identity.started.clone()));
    let target = {
        let mut state = STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match state.recorder.as_ref() {
            Some(recorder) => Some((
                recorder.pool.clone(),
                recorder.generation.clone(),
                recorder.owner_pid,
                recorder.owner_started.clone(),
            )),
            None => {
                state.pending.push(row.clone());
                None
            }
        }
    };
    if let Some((pool, generation, owner_pid, owner_started)) = target {
        if let Err(error) = insert(&pool, &generation, owner_pid, &owner_started, &row).await {
            tracing::warn!(%error, pid, "engine child was not recorded");
        }
    }
    Tracked { key }
}

/// Hub start: records children of this process from now on under a fresh generation, writes
/// the ones spawned before the database opened, and reaps the previous generations' orphans in
/// the background.
pub async fn start(pool: &SqlitePool) {
    let generation = uuid::Uuid::new_v4().to_string();
    let owner_pid = std::process::id();
    #[cfg(target_os = "linux")]
    if boot_id().is_none() {
        tracing::warn!("boot_id unreadable; skipping reap");
        return;
    }
    let Some(owner) = crate::running_bot::spawn_blocking(move || probe(owner_pid))
        .await
        .ok()
        .flatten()
    else {
        tracing::info!(
            "engine child reaping is not supported on this platform; previous engines are left running"
        );
        return;
    };
    let pending = {
        let mut state = STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.recorder = Some(Recorder {
            pool: pool.clone(),
            generation: generation.clone(),
            owner_pid: i64::from(owner_pid),
            owner_started: owner.started.clone(),
        });
        std::mem::take(&mut state.pending)
    };
    for row in &pending {
        if let Err(error) =
            insert(pool, &generation, i64::from(owner_pid), &owner.started, row).await
        {
            tracing::warn!(%error, pid = row.pid, "engine child was not recorded");
        }
    }
    let pool = pool.clone();
    crate::running_bot::spawn(async move {
        match reap_previous(&pool, &generation).await {
            Ok(report) if report.signalled > 0 || report.stale > 0 => tracing::warn!(
                signalled = report.signalled,
                killed = report.killed,
                stale = report.stale,
                "engine processes left by a previous hub were reaped"
            ),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "orphaned engine processes were not reaped"),
        }
    });
}

async fn insert(
    pool: &SqlitePool,
    generation: &str,
    owner_pid: i64,
    owner_started: &str,
    row: &Row,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO engine_children \
         (generation, owner_pid, owner_started, pid, pgid, started, command_sha256, program, recorded_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(generation)
    .bind(owner_pid)
    .bind(owner_started)
    .bind(row.pid)
    .bind(row.pgid)
    .bind(&row.identity.started)
    .bind(&row.identity.command_sha256)
    .bind(&row.identity.program)
    .bind(crate::storage::now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Outcome of one reaper pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReapReport {
    /// Orphaned engine groups sent SIGTERM.
    pub signalled: usize,
    /// Of those, groups that were still running after the grace period and got SIGKILL.
    pub killed: usize,
    /// Rows whose process had already exited or whose pid now belongs to another process.
    pub stale: usize,
    /// Rows left in place because the hub process that recorded them is still running.
    pub live_owner: usize,
}

/// One `engine_children` row as `reap_previous` selects it: id, owner_pid, owner_started, pid,
/// pgid, started, command_sha256, program.
type ReapRow = (i64, i64, String, i64, i64, String, String, String);

/// Terminates the engine groups recorded by other, no longer running hub processes and deletes
/// their rows. Rows of `generation` and of any live hub process are left alone.
pub async fn reap_previous(pool: &SqlitePool, generation: &str) -> Result<ReapReport> {
    let rows: Vec<ReapRow> = sqlx::query_as(
        "SELECT id, owner_pid, owner_started, pid, pgid, started, command_sha256, program \
         FROM engine_children WHERE generation <> ?",
    )
    .bind(generation)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(ReapReport::default());
    }
    let candidates = rows
        .into_iter()
        .map(
            |(id, owner_pid, owner_started, pid, pgid, started, command_sha256, program)| {
                Candidate {
                    id,
                    owner_pid,
                    owner_started,
                    row: Row {
                        pid,
                        pgid,
                        identity: Identity {
                            started,
                            command_sha256,
                            program,
                        },
                    },
                }
            },
        )
        .collect();
    let (report, handled) = crate::running_bot::spawn_blocking(move || reap_rows(candidates))
        .await
        .map_err(|error| crate::error::HubError::message(error.to_string()))?;
    for id in handled {
        sqlx::query("DELETE FROM engine_children WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await?;
    }
    Ok(report)
}

#[cfg_attr(not(unix), allow(dead_code))]
struct Candidate {
    id: i64,
    owner_pid: i64,
    owner_started: String,
    row: Row,
}

/// Blocking: probes, signals and waits. Returns the report and the ids whose rows are done.
#[cfg(unix)]
fn reap_rows(candidates: Vec<Candidate>) -> (ReapReport, Vec<i64>) {
    let mut report = ReapReport::default();
    let mut handled = Vec::new();
    let mut doomed = Vec::new();
    let own_pid = i64::from(std::process::id());
    // SAFETY: getpgrp has no preconditions.
    let own_pgid = i64::from(unsafe { libc::getpgrp() });
    for candidate in candidates {
        let owner_alive = u32::try_from(candidate.owner_pid)
            .ok()
            .and_then(probe)
            .is_some_and(|owner| owner.started == candidate.owner_started);
        if owner_alive {
            report.live_owner += 1;
            continue;
        }
        handled.push(candidate.id);
        let row = candidate.row;
        let is_recorded = matches_row(&row);
        if !is_recorded || row.pid <= 1 || row.pid == own_pid || row.pgid == own_pgid {
            report.stale += 1;
            continue;
        }
        let Ok(pid) = i32::try_from(row.pid) else {
            report.stale += 1;
            continue;
        };
        // SAFETY: getpgid only reads the process table.
        let leads_group =
            i32::try_from(row.pgid).is_ok_and(|pgid| unsafe { libc::getpgid(pid) } == pgid);
        tracing::warn!(
            pid = row.pid,
            program = %row.identity.program,
            "terminating an engine process left by a previous hub"
        );
        signal(pid, leads_group, libc::SIGTERM);
        report.signalled += 1;
        doomed.push((row, pid, leads_group));
    }
    let deadline = std::time::Instant::now() + TERM_GRACE;
    while doomed.iter().any(|(row, _, _)| matches_row(row)) && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for (row, pid, leads_group) in doomed {
        // Re-probed right before SIGKILL. A pid that now runs another program (exec, reuse)
        // proves nothing about the group any more, so nothing is killed. A leader that is gone
        // leaves its group id reserved while any member lives, so the group is still killed.
        match u32::try_from(row.pid).ok().and_then(probe) {
            Some(now) if !same_identity(&now, &row.identity) => {}
            Some(_) => {
                report.killed += 1;
                signal(pid, leads_group, libc::SIGKILL);
            }
            None if leads_group => signal(pid, true, libc::SIGKILL),
            None => {}
        }
    }
    (report, handled)
}

#[cfg(not(unix))]
fn reap_rows(candidates: Vec<Candidate>) -> (ReapReport, Vec<i64>) {
    (
        ReapReport::default(),
        candidates.into_iter().map(|c| c.id).collect(),
    )
}

#[cfg(unix)]
fn signal(pid: i32, whole_group: bool, signal: i32) {
    // SAFETY: a positive pid (or its negation for the group it leads) targets only that process
    // or group; the caller verified its recorded identity.
    unsafe {
        if whole_group {
            libc::kill(-pid, signal);
        } else {
            libc::kill(pid, signal);
        }
    }
}

#[cfg(unix)]
fn matches_row(row: &Row) -> bool {
    u32::try_from(row.pid)
        .ok()
        .and_then(probe)
        .is_some_and(|now| same_identity(&now, &row.identity))
}

#[cfg(unix)]
fn same_identity(now: &Identity, recorded: &Identity) -> bool {
    now.started == recorded.started && now.command_sha256 == recorded.command_sha256
}

#[cfg(unix)]
fn identity(started: String, argv: &[String]) -> Option<Identity> {
    let command = argv
        .iter()
        .flat_map(|arg| arg.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    if command.is_empty() {
        return None;
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(command.as_bytes());
    let command_sha256 = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let program = command
        .split(' ')
        .next()
        .map(|first| first.rsplit('/').next().unwrap_or(first).to_owned())
        .unwrap_or_default();
    Some(Identity {
        started,
        command_sha256,
        program,
    })
}

#[cfg(target_os = "linux")]
fn boot_id() -> Option<&'static str> {
    static BOOT_ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BOOT_ID
        .get_or_init(|| {
            std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .ok()
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty())
        })
        .as_deref()
}

/// The identity of a running, non-zombie process; `None` once it has exited.
#[cfg(target_os = "linux")]
pub fn probe(pid: u32) -> Option<Identity> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the parenthesized comm (which may itself contain spaces or parens) start at
    // field 3 (state); starttime is field 22.
    let fields: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    if matches!(fields.first(), Some(&"Z") | Some(&"X") | None) {
        return None;
    }
    // starttime counts ticks since boot and repeats after a reboot; the boot id makes the token
    // unique across boots, so a row from before a reboot never matches a live process.
    let started = format!("{}:{}", boot_id()?, fields.get(19)?);
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv: Vec<String> = raw
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    identity(started, &argv)
}

/// The identity of a running, non-zombie process; `None` once it has exited.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn probe(pid: u32) -> Option<Identity> {
    // lstart is printed in the locale's date format; C keeps it the five-token form parsed below.
    let output = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .args([
            "-ww",
            "-p",
            &pid.to_string(),
            "-o",
            "stat=",
            "-o",
            "lstart=",
            "-o",
            "command=",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut tokens = text.split_whitespace();
    if tokens.next()?.starts_with('Z') {
        return None;
    }
    // lstart is always five tokens: "Mon Dec 15 07:28:27 2026".
    let started = tokens.by_ref().take(5).collect::<Vec<_>>().join(" ");
    let argv: Vec<String> = tokens.map(str::to_owned).collect();
    identity(started, &argv)
}

#[cfg(not(unix))]
pub fn probe(_pid: u32) -> Option<Identity> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::Duration;

    use super::*;

    /// Spawns `sleep 300` in its own group and returns once `probe` sees the exec'd `sleep`:
    /// right after fork the child still carries the parent's identity (or none is readable).
    fn spawn_sleep() -> Child {
        let mut child = Command::new("sh")
            .args(["-c", "echo READY; exec sleep 300"])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("sh spawns");
        let stdout = child.stdout.take().unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(stdout), &mut line).unwrap();
        assert_eq!(line.trim(), "READY", "the shell started");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while probe(child.id()).is_none_or(|identity| identity.program != "sleep") {
            assert!(
                std::time::Instant::now() < deadline,
                "the child exec'd sleep within 10s"
            );
            std::thread::yield_now();
        }
        child
    }

    /// Waits for our own child to exit; `None` if it is still running at the deadline.
    async fn wait_exit(mut child: Child, within: Duration) -> Option<std::process::ExitStatus> {
        let waited = tokio::task::spawn_blocking(move || child.wait().expect("wait"));
        tokio::time::timeout(within, waited)
            .await
            .ok()
            .map(|joined| joined.unwrap())
    }

    async fn record_under(pool: &SqlitePool, generation: &str, owner_started: &str, child: &Child) {
        let pid = child.id();
        let identity = probe(pid).expect("the child is running");
        let row = Row {
            pid: i64::from(pid),
            pgid: i64::from(pid),
            identity,
        };
        insert(
            pool,
            generation,
            i64::from(std::process::id()),
            owner_started,
            &row,
        )
        .await
        .unwrap();
    }

    async fn rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM engine_children")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// An engine recorded by a hub process that is gone (here: its owner pid now has another
    /// start time, as after a restart that reused the pid) is terminated, its row deleted; an
    /// unrecorded process with the same command line keeps running.
    #[tokio::test]
    async fn engine_children_orphan_is_reaped_and_unrecorded_process_survives() {
        let pool = crate::storage::memory().await.unwrap();
        let orphan = spawn_sleep();
        let mut bystander = spawn_sleep();
        record_under(&pool, "old-generation", "a hub that has exited", &orphan).await;

        let report = reap_previous(&pool, "current-generation").await.unwrap();

        let status = wait_exit(orphan, Duration::from_secs(10))
            .await
            .expect("the orphan was terminated");
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        assert_eq!(report.signalled, 1, "{report:?}");
        assert_eq!(report.killed, 0, "{report:?}");
        assert_eq!(rows(&pool).await, 0);
        assert!(
            bystander.try_wait().unwrap().is_none(),
            "an unrecorded process is never signalled"
        );
        bystander.kill().unwrap();
        bystander.wait().unwrap();
    }

    /// A row whose hub process is still running (another hub opening the same database, or
    /// this one) is neither signalled nor deleted.
    #[tokio::test]
    async fn engine_children_of_a_live_hub_are_left_alone() {
        let pool = crate::storage::memory().await.unwrap();
        let mut child = spawn_sleep();
        let owner = probe(std::process::id()).expect("this process is running");
        record_under(&pool, "other-live-hub", &owner.started, &child).await;

        let report = reap_previous(&pool, "current-generation").await.unwrap();

        assert_eq!(report.live_owner, 1, "{report:?}");
        assert_eq!(report.signalled, 0, "{report:?}");
        assert_eq!(rows(&pool).await, 1);
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// A recorded pid that now runs a different command (pid reuse) or has exited is not
    /// signalled; its stale row is deleted.
    #[tokio::test]
    async fn engine_children_reused_or_exited_pid_is_not_signalled() {
        let pool = crate::storage::memory().await.unwrap();
        let mut reused = spawn_sleep();
        let mut identity = probe(reused.id()).unwrap();
        identity.command_sha256 = "0".repeat(64);
        let row = Row {
            pid: i64::from(reused.id()),
            pgid: i64::from(reused.id()),
            identity,
        };
        insert(&pool, "old-generation", 1, "gone", &row)
            .await
            .unwrap();
        let mut exited = Command::new("true").spawn().unwrap();
        let exited_pid = exited.id();
        exited.wait().unwrap();
        let gone = Row {
            pid: i64::from(exited_pid),
            pgid: i64::from(exited_pid),
            identity: Identity {
                started: "1".into(),
                command_sha256: "0".repeat(64),
                program: "true".into(),
            },
        };
        insert(&pool, "old-generation", 1, "gone", &gone)
            .await
            .unwrap();

        let report = reap_previous(&pool, "current-generation").await.unwrap();

        assert_eq!(report.stale, 2, "{report:?}");
        assert_eq!(report.signalled, 0, "{report:?}");
        assert_eq!(rows(&pool).await, 0);
        assert!(reused.try_wait().unwrap().is_none());
        reused.kill().unwrap();
        reused.wait().unwrap();
    }

    /// A row recorded during another boot (same pid and tick count, different boot id) is stale:
    /// deleted and never signalled, even though a live process with that pid and command exists.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn engine_children_other_boot_row_is_never_signalled() {
        let pool = crate::storage::memory().await.unwrap();
        let mut child = spawn_sleep();
        let mut identity = probe(child.id()).unwrap();
        let (_, ticks) = identity.started.split_once(':').expect("boot id prefix");
        identity.started = format!("00000000-0000-0000-0000-000000000000:{ticks}");
        let row = Row {
            pid: i64::from(child.id()),
            pgid: i64::from(child.id()),
            identity,
        };
        let owner = probe(std::process::id()).unwrap();
        let (_, owner_ticks) = owner.started.split_once(':').unwrap();
        let owner_started = format!("00000000-0000-0000-0000-000000000000:{owner_ticks}");
        insert(
            &pool,
            "before-reboot",
            i64::from(std::process::id()),
            &owner_started,
            &row,
        )
        .await
        .unwrap();

        let report = reap_previous(&pool, "current-generation").await.unwrap();

        assert_eq!(report.stale, 1, "{report:?}");
        assert_eq!(report.signalled, 0, "{report:?}");
        assert_eq!(rows(&pool).await, 0);
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// A leader that answers SIGTERM by exec'ing another program keeps its pid but loses its
    /// recorded identity; the reaper re-probes before SIGKILL and never kills that group.
    #[tokio::test]
    async fn engine_children_identity_change_after_term_is_not_group_killed() {
        let pool = crate::storage::memory().await.unwrap();
        let mut child = Command::new("sh")
            .args([
                "-c",
                "trap 'exec sleep 301' TERM; echo READY; while :; do sleep 0.1; done",
            ])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("sh spawns");
        let stdout = child.stdout.take().unwrap();
        let ready = tokio::task::spawn_blocking(move || {
            use std::io::BufRead;
            let mut line = String::new();
            std::io::BufReader::new(stdout)
                .read_line(&mut line)
                .unwrap();
            line
        })
        .await
        .unwrap();
        assert_eq!(ready.trim(), "READY", "the TERM trap is installed");
        record_under(&pool, "old-generation", "a hub that has exited", &child).await;

        let report = reap_previous(&pool, "current-generation").await.unwrap();

        assert_eq!(report.signalled, 1, "{report:?}");
        assert_eq!(report.killed, 0, "{report:?}");
        assert!(
            child.try_wait().unwrap().is_none(),
            "the re-exec'd leader was not SIGKILLed"
        );
        let now = probe(child.id()).expect("still running");
        assert_eq!(now.program, "sleep");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// The command line hash and start token are stable for one process and distinguish argv.
    #[test]
    fn engine_children_identity_normalizes_whitespace() {
        let a = identity("7".into(), &["/usr/bin/mhc".into(), "--mode  rpc".into()]).unwrap();
        let b = identity(
            "7".into(),
            &["/usr/bin/mhc".into(), "--mode".into(), "rpc".into()],
        )
        .unwrap();
        let c = identity(
            "7".into(),
            &["/usr/bin/mhc".into(), "--mode".into(), "json".into()],
        )
        .unwrap();
        assert_eq!(a, b);
        assert_ne!(a.command_sha256, c.command_sha256);
        assert_eq!(a.program, "mhc");
        assert!(identity("7".into(), &[]).is_none());
    }
}
