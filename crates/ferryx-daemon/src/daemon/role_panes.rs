//! Role panes (supervisor, channel and job panes the hub launches) across a daemon crash or a
//! reboot.
//!
//! Each running role pane has a record under `<data>/role-panes`: its session id, role, agent,
//! conversation and process. A clean exit removes it; a crash leaves it. The hub resumes the
//! conversation of a pane that is gone (`PaneSessions::ensure`), and the daemon admits that
//! resume only:
//! - from this daemon's own process, where the hub and the job scheduler run
//!   ([`from_this_daemon`], set by the dispatcher from the connection's kernel-verified peer, never
//!   from the request): any other caller (the UI, a pane, a script) is refused every role pane, new
//!   or resumed;
//! - while this computer may run the supervisor, checked before the spawn and again once the
//!   process exists (a lease lost in between ends the new pane);
//! - once per conversation at a time;
//! - when no process of an earlier pane of that conversation may still run: an unreadable
//!   process list refuses with a transient code, and the hub's backoff retries.
//!
//! A resume takes the session id of the pane it replaces, so what was queued for that pane is
//! delivered into it. Until then the pane is held ([`ferryx_agent_control::resume_hold`]): its
//! queued sends wait instead of failing, for at most [`RESUME_WAIT`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ferryx_agent_control_proto::LaunchRole;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use sha2::{Digest as _, Sha256};

use crate::daemon::launch_profiles::{conversation_file, conversation_of, startup_agent_id};
use crate::daemon::protocol::TerminalStartup;
use crate::daemon::proxy::legacy_peer_liveness::{probe_process, Liveness};

pub use ferryx_foundation::role_pane_codes::{
    ROLE_PANE_BACKOFF, ROLE_PANE_CLAIMED, ROLE_PANE_HUB_ONLY, ROLE_PANE_STANDBY,
    ROLE_PANE_SURVIVOR, ROLE_PANE_UNKNOWN_EXIT,
};

/// How long after the n-th consecutive exit by the agent itself its conversation may resume.
pub const SELF_EXIT_BACKOFF: [Duration; 4] = [
    Duration::from_secs(10),
    Duration::from_secs(60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(30 * 60),
];

/// How a role pane's process ended, as the daemon read it when it reaped the child. A close this
/// daemon ordered removes the record before the process ends, so it never appears here.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum PaneExit {
    /// Killed by a signal nobody here ordered (Unix), or ended by an NTSTATUS failure such as an
    /// access violation or a console close (Windows): resumed.
    Killed { reason: String },
    /// The agent exited with this code by itself: resumed after the backoff.
    Exited { code: i32 },
    /// No status could be read (a process this daemon adopted and never parented): resumed at
    /// most once until a turn completes.
    Unknown,
}

impl PaneExit {
    /// The cause from a reaped status. Windows has no signals: a process another one ended with
    /// `TerminateProcess` exits with the code that one chose (often 1), which reads as an exit
    /// by the agent itself; only codes in the NTSTATUS failure range (0xC0000000 and above)
    /// tell a crash or a console close apart.
    pub fn from_status(code: Option<i32>, signal: Option<&str>) -> Self {
        if let Some(signal) = signal {
            return Self::Killed {
                reason: signal.to_owned(),
            };
        }
        match code {
            None => Self::Unknown,
            Some(code) if cfg!(windows) && (code as u32) >= 0xC000_0000 => Self::Killed {
                reason: format!("NTSTATUS {:#010x}", code as u32),
            },
            Some(code) => Self::Exited { code },
        }
    }
}

/// How a recorded pane ended, and when.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneEnded {
    pub exit: PaneExit,
    pub at_ms: u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// How long the queued sends of a pane the daemon expects to be resumed wait for it.
pub const RESUME_WAIT: Duration = Duration::from_secs(10 * 60);

/// How long a closed role pane's process may take to end before a move counts it as running.
pub const STOP_WAIT: Duration = Duration::from_secs(5);

/// Whether the process `pid` (started at `started`) is gone within `wait`. An unreadable process
/// list counts as still running.
pub async fn process_ends_within(pid: u32, started: Option<u64>, wait: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + wait;
    let mut ticks = tokio::time::interval(Duration::from_millis(100));
    loop {
        ticks.tick().await;
        if survival(pid, started).await == Survival::Gone {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
    }
}

/// The agent and conversation `startup` resumes: a resume startup, or a launch whose arguments
/// begin with the agent's own resume arguments and the conversation (`DaemonBridge::launch`).
pub fn resumed_conversation(startup: Option<&TerminalStartup>) -> Option<(String, String)> {
    let startup = startup?;
    if let Some((agent, id)) = conversation_of(startup) {
        return Some((agent.to_owned(), id.to_owned()));
    }
    let TerminalStartup::AgentLaunch { args, .. } = startup else {
        return None;
    };
    let agent = startup_agent_id(Some(startup))?;
    let spec = crate::agent_detect::registry::by_id(agent)?;
    let flags = spec.resume_args.len();
    let resumes = args.len() > flags
        && args
            .iter()
            .zip(spec.resume_args)
            .all(|(arg, flag)| arg == flag);
    resumes.then(|| (agent.to_owned(), args[flags].clone()))
}

tokio::task_local! {
    static THIS_DAEMON: ();
}

/// Runs `serve` as a request this daemon's own process sent: its scheduler, which opens the panes
/// of the agent jobs assigned to this computer. The dispatcher sets it from the connection's peer
/// ([`is_this_daemon`]), never from anything the request names.
pub async fn from_this_daemon<F: std::future::Future>(serve: F) -> F::Output {
    THIS_DAEMON.scope((), serve).await
}

/// Whether the connection's peer is this daemon's own process.
pub fn is_this_daemon(origin: crate::daemon::supervisor_peer::PeerOrigin) -> bool {
    matches!(
        origin,
        crate::daemon::supervisor_peer::PeerOrigin::Process(peer) if peer.pid == std::process::id()
    )
}

/// Whether the running request came from this daemon's own process ([`from_this_daemon`]).
pub(crate) fn is_this_daemon_caller() -> bool {
    THIS_DAEMON.try_with(|()| ()).is_ok()
}

/// Whether panes of `role` are role panes this module keeps.
pub fn is_role(role: LaunchRole) -> bool {
    matches!(
        role,
        LaunchRole::Supervisor | LaunchRole::Channel | LaunchRole::Job
    )
}

/// Whether this computer may run the supervisor's panes now. An install without an account
/// lease (no source, or one without an account) runs them unfenced, as it runs every send.
fn may_run_supervisor() -> bool {
    !SPAWNS_PAUSED.load(std::sync::atomic::Ordering::Acquire)
        && ferryx_agent_control::fence::hosted_source()
            .is_none_or(|source| source.account().is_none() || source.may_act_now())
}

/// Set while the hub hands the supervisor on, or after it lost the lease: no role pane starts.
static SPAWNS_PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// No role pane starts until [`resume_role_spawns`].
pub fn pause_role_spawns() {
    SPAWNS_PAUSED.store(true, std::sync::atomic::Ordering::Release);
}

/// Role panes may start again (as far as the lease allows).
pub fn resume_role_spawns() {
    SPAWNS_PAUSED.store(false, std::sync::atomic::Ordering::Release);
}

fn refused(code: &str, message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::Custom(code.into()), message.into())
}

/// One running role pane.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RolePaneRecord {
    pub session_id: String,
    pub role: LaunchRole,
    pub agent: String,
    /// The provider conversation, once known.
    #[serde(default)]
    pub conversation: Option<String>,
    pub pid: u32,
    /// `None`: the process had ended when it was recorded.
    pub started: Option<u64>,
    /// How its process ended, once the daemon reaped it. `None` with the process gone: the
    /// daemon that ran it ended first (a crash or a reboot), which is resumed.
    #[serde(default)]
    pub ended: Option<PaneEnded>,
    /// Exits by the agent itself in a row, since the conversation's last completed turn.
    #[serde(default)]
    pub self_exits: u32,
    /// The conversation was resumed once after an exit whose cause was unknown, since its last
    /// completed turn.
    #[serde(default)]
    pub unknown_resumed: bool,
}

impl RolePaneRecord {
    fn conversation_key(&self) -> Option<String> {
        self.conversation
            .as_deref()
            .map(|id| conversation_file(&self.agent, id))
    }
}

/// Whether the process a record names may still run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Survival {
    Gone,
    Alive,
    /// The process list could not tell: treated as alive until it can.
    Unknown,
}

async fn survival(pid: u32, started: Option<u64>) -> Survival {
    let Some(started) = started else {
        return Survival::Gone;
    };
    let current = ferryx_foundation::blocking::run_blocking(move || {
        Ok(ferryx_foundation::util::process_start_time(pid))
    })
    .await;
    match current {
        Ok(Some(now)) if now == started => Survival::Alive,
        // Another process took the pid.
        Ok(Some(_)) => Survival::Gone,
        Ok(None) => match probe_process(pid).await {
            Liveness::Absent => Survival::Gone,
            Liveness::Present | Liveness::Unknown => Survival::Unknown,
        },
        Err(error) => {
            tracing::warn!(%error, pid, "a role pane's process was not read");
            Survival::Unknown
        }
    }
}

/// What a daemon start found of the role panes an earlier run left.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BootReport {
    /// Panes whose process is gone: the hub resumes them.
    pub resumable: Vec<String>,
    /// Panes a process of which may still run, outside this daemon: not resumed until it ends.
    pub surviving: Vec<String>,
    /// Records that could not be read, moved aside as `*.damaged`.
    pub damaged: Vec<PathBuf>,
}

/// The role pane records of one daemon data dir.
#[derive(Debug, Clone)]
pub struct RolePanes {
    root: PathBuf,
}

/// Conversations being resumed now, by records root and conversation.
fn claims() -> &'static parking_lot::Mutex<HashSet<(PathBuf, String)>> {
    static CLAIMS: std::sync::OnceLock<parking_lot::Mutex<HashSet<(PathBuf, String)>>> =
        std::sync::OnceLock::new();
    CLAIMS.get_or_init(Default::default)
}

impl RolePanes {
    /// The records beside the daemon's other durable records.
    pub fn beside(remote_sessions_path: &Path) -> Self {
        Self {
            root: remote_sessions_path.with_file_name("role-panes"),
        }
    }

    fn file(&self, session_id: &str) -> PathBuf {
        self.root
            .join(format!("{:x}.json", Sha256::digest(session_id.as_bytes())))
    }

    /// Every record, and the files that could not be read. Blocking.
    fn read_all(&self) -> Result<(Vec<RolePaneRecord>, Vec<PathBuf>), String> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), Vec::new()))
            }
            Err(error) => return Err(format!("{}: {error}", self.root.display())),
        };
        let mut records = Vec::new();
        let mut damaged = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|error| format!("{}: {error}", self.root.display()))?
                .path();
            if path.extension() != Some("json".as_ref()) {
                continue;
            }
            match std::fs::read(&path) {
                Ok(bytes) => match serde_json::from_slice::<RolePaneRecord>(&bytes) {
                    Ok(record) => records.push(record),
                    Err(_) => damaged.push(path),
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("{}: {error}", path.display())),
            }
        }
        Ok((records, damaged))
    }

    fn read(&self, session_id: &str) -> Result<Option<RolePaneRecord>, String> {
        let path = self.file(session_id);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| format!("ROLE_PANE_PARSE: {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    /// Whether pane `session_id` is a role pane this store keeps: the hub's resume owns it across
    /// a crash, a restart and a handover, so the daemon's own pane recovery never records, plans,
    /// restores or offers it. An unreadable directory reads as no record. Blocking.
    pub fn holds(&self, session_id: &str) -> bool {
        self.file(session_id).try_exists().unwrap_or_else(|error| {
            tracing::warn!(%error, session_id, "a role pane record was not looked up");
            false
        })
    }

    /// The session ids of every readable record: [`Self::holds`] for all of them. Blocking.
    pub fn session_ids(&self) -> HashSet<String> {
        match self.read_all() {
            Ok((records, _)) => records
                .into_iter()
                .map(|record| record.session_id)
                .collect(),
            Err(error) => {
                tracing::warn!(%error, "the role pane records were not read");
                HashSet::new()
            }
        }
    }

    /// Writes `record` in place of any earlier one, whole or not at all. Blocking.
    pub fn write(&self, record: &RolePaneRecord) -> Result<(), String> {
        let failed = |error: std::io::Error| format!("{}: {error}", self.root.display());
        std::fs::create_dir_all(&self.root).map_err(failed)?;
        let path = self.file(&record.session_id);
        let staged = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
        let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
        let written = std::fs::write(&staged, &bytes)
            .and_then(|()| std::fs::File::open(&staged)?.sync_all())
            .and_then(|()| std::fs::rename(&staged, &path));
        if let Err(error) = written {
            if let Err(cleanup) = std::fs::remove_file(&staged) {
                if cleanup.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%cleanup, path = %staged.display(), "a staged role pane record was not removed");
                }
            }
            return Err(failed(error));
        }
        Ok(())
    }

    /// The pane `session_id` ended for good: its record goes. Blocking.
    pub fn ended(&self, session_id: &str) {
        match std::fs::remove_file(self.file(session_id)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, session_id, "a role pane record was not removed")
            }
        }
        ferryx_agent_control::resume_hold::holds().release(session_id);
    }

    /// The process of pane `session_id` was reaped with `exit`: the record keeps it for the
    /// resume to judge, and the pane's held sends are released. Blocking.
    pub fn exited(&self, session_id: &str, exit: PaneExit) -> Result<(), String> {
        let written = match self.read(session_id)? {
            Some(mut record) => {
                if matches!(exit, PaneExit::Exited { .. }) {
                    record.self_exits = record.self_exits.saturating_add(1);
                }
                record.ended = Some(PaneEnded {
                    exit,
                    at_ms: now_ms(),
                });
                self.write(&record)
            }
            None => Ok(()),
        };
        ferryx_agent_control::resume_hold::holds().release(session_id);
        written
    }

    /// A turn of pane `session_id` completed: its conversation's exit count and unknown-exit
    /// resume start over. Blocking.
    pub fn turn_completed(&self, session_id: &str) -> Result<(), String> {
        let Some(mut record) = self.read(session_id)? else {
            return Ok(());
        };
        if record.self_exits == 0 && !record.unknown_resumed {
            return Ok(());
        }
        record.self_exits = 0;
        record.unknown_resumed = false;
        self.write(&record)
    }

    /// The agent of `session_id` reported conversation `id`. Blocking.
    pub fn bind(&self, session_id: &str, agent: &str, id: &str) -> Result<(), String> {
        let Some(mut record) = self.read(session_id)? else {
            return Ok(());
        };
        if record.conversation.as_deref() == Some(id) && record.agent == agent {
            return Ok(());
        }
        record.agent = agent.to_owned();
        record.conversation = Some(id.to_owned());
        self.write(&record)
    }

    /// The session id a resume of `startup`'s conversation takes: that of the recorded pane it
    /// replaces, so what was queued for that pane reaches it.
    pub async fn resume_session_id(&self, startup: Option<&TerminalStartup>) -> Option<String> {
        if !is_this_daemon_caller() {
            return None;
        }
        let key =
            resumed_conversation(startup).map(|(agent, id)| conversation_file(&agent, &id))?;
        let panes = self.clone();
        let records = ferryx_foundation::blocking::run_blocking(move || {
            panes
                .read_all()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await;
        match records {
            Ok((records, _)) => records
                .into_iter()
                .find(|record| record.conversation_key().as_deref() == Some(key.as_str()))
                .map(|record| record.session_id),
            Err(error) => {
                tracing::warn!(%error, "the role pane records were not read");
                None
            }
        }
    }

    /// Admits the spawn of a pane of `role` with `startup`. See the module notes.
    pub async fn admit(
        &self,
        startup: Option<&TerminalStartup>,
        role: Option<LaunchRole>,
    ) -> Result<Option<RoleSpawn>, IpcError> {
        let Some(role) = role.filter(|role| is_role(*role)) else {
            return Ok(None);
        };
        // Who asks is the connection's peer, never the role the request names: a pane, the UI or
        // a script that names a role would otherwise start or resume a supervisor pane.
        if !is_this_daemon_caller() {
            return Err(refused(
                ROLE_PANE_HUB_ONLY,
                "only the supervisor on this computer starts or resumes its panes",
            ));
        }
        let resumed = resumed_conversation(startup);
        // An agent job assigned to this computer runs here whether or not it holds the lease;
        // every other role pane is the supervisor's.
        let off_lease = role == LaunchRole::Job;
        if !off_lease && !may_run_supervisor() {
            return Err(refused(
                ROLE_PANE_STANDBY,
                "this computer does not run the supervisor now",
            ));
        }
        let agent = startup_agent_id(startup)
            .ok_or_else(|| refused(ROLE_PANE_HUB_ONLY, "this startup names no known agent"))?
            .to_owned();
        let Some((_, id)) = resumed else {
            return Ok(Some(RoleSpawn {
                panes: self.clone(),
                role,
                agent,
                conversation: None,
                claim: None,
                off_lease,
                self_exits: 0,
                unknown_resumed: false,
            }));
        };
        let key = conversation_file(&agent, &id);
        let claim = (self.root.clone(), key.clone());
        if !claims().lock().insert(claim.clone()) {
            return Err(refused(
                ROLE_PANE_CLAIMED,
                "this conversation is being resumed already",
            ));
        }
        let mut spawn = RoleSpawn {
            panes: self.clone(),
            role,
            agent,
            conversation: Some(id),
            claim: Some(claim),
            off_lease,
            self_exits: 0,
            unknown_resumed: false,
        };
        let panes = self.clone();
        let (records, _) = ferryx_foundation::blocking::run_blocking(move || {
            panes
                .read_all()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await?;
        for record in records
            .iter()
            .filter(|record| record.conversation_key().as_deref() == Some(key.as_str()))
        {
            match survival(record.pid, record.started).await {
                Survival::Gone => match resume_verdict(record, now_ms()) {
                    Ok((self_exits, unknown_resumed)) => {
                        spawn.self_exits = spawn.self_exits.max(self_exits);
                        spawn.unknown_resumed |= unknown_resumed;
                    }
                    Err(refusal) => {
                        if matches!(&refusal.code, IpcErrorCode::Custom(code) if code == ROLE_PANE_UNKNOWN_EXIT)
                        {
                            // The conversation is not resumed again: its record would only hold
                            // a pane nobody resumes.
                            let panes = self.clone();
                            let session_id = record.session_id.clone();
                            ferryx_foundation::blocking::run_blocking(move || {
                                panes.ended(&session_id);
                                Ok(())
                            })
                            .await?;
                        }
                        return Err(refusal);
                    }
                },
                Survival::Alive => {
                    return Err(refused(
                        ROLE_PANE_SURVIVOR,
                        "a process of this conversation's earlier pane still runs",
                    ))
                }
                Survival::Unknown => {
                    return Err(refused(
                        ROLE_PANE_SURVIVOR,
                        "whether this conversation's earlier pane still runs cannot be read yet",
                    ))
                }
            }
        }
        Ok(Some(spawn))
    }

    /// The daemon start: reads what an earlier run left and holds, until the hub resumes them,
    /// the panes that are not running in this daemon. `running` answers for a session this
    /// daemon already runs (one a handover passed on).
    pub async fn boot(&self, running: impl Fn(&str) -> bool) -> BootReport {
        let panes = self.clone();
        let read = ferryx_foundation::blocking::run_blocking(move || {
            let (records, damaged) = panes
                .read_all()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            let damaged = damaged
                .into_iter()
                .map(|path| {
                    let aside = path.with_extension("damaged");
                    match std::fs::rename(&path, &aside) {
                        Ok(()) => {
                            tracing::error!(path = %aside.display(), "a role pane record could not be read; its pane is not resumed by the daemon");
                            aside
                        }
                        Err(error) => {
                            tracing::error!(%error, path = %path.display(), "a damaged role pane record was not moved aside");
                            path
                        }
                    }
                })
                .collect();
            Ok((records, damaged))
        })
        .await;
        let (records, damaged) = match read {
            Ok(read) => read,
            Err(error) => {
                tracing::error!(%error, "the role pane records were not read; no role pane is held for its resume");
                (Vec::new(), Vec::new())
            }
        };
        let mut report = BootReport {
            damaged,
            ..BootReport::default()
        };
        for record in records {
            if running(&record.session_id) {
                continue;
            }
            match survival(record.pid, record.started).await {
                Survival::Gone => report.resumable.push(record.session_id),
                Survival::Alive | Survival::Unknown => report.surviving.push(record.session_id),
            }
        }
        report
    }
}

/// Whether the conversation of `record`, whose process is gone, may resume now, and what the new
/// pane carries on: the exits in a row and whether an unknown exit was resumed already. A message
/// typed into the ended pane is never typed again: the hub closes its turn as unknown.
pub fn resume_verdict(record: &RolePaneRecord, now_ms: u64) -> Result<(u32, bool), IpcError> {
    let Some(ended) = &record.ended else {
        return Ok((record.self_exits, record.unknown_resumed));
    };
    match &ended.exit {
        PaneExit::Killed { .. } => Ok((record.self_exits, record.unknown_resumed)),
        PaneExit::Exited { code } => {
            let step = usize::try_from(record.self_exits.saturating_sub(1)).unwrap_or(usize::MAX);
            let wait = SELF_EXIT_BACKOFF[step.min(SELF_EXIT_BACKOFF.len() - 1)];
            let due = ended
                .at_ms
                .saturating_add(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX));
            if now_ms < due {
                return Err(refused(
                    ROLE_PANE_BACKOFF,
                    format!(
                        "the agent exited by itself (code {code}); it resumes in {} s",
                        (due - now_ms).div_ceil(1000)
                    ),
                ));
            }
            Ok((record.self_exits, record.unknown_resumed))
        }
        PaneExit::Unknown if record.unknown_resumed => Err(refused(
            ROLE_PANE_UNKNOWN_EXIT,
            "the pane ended for a reason that could not be read, and was resumed once already since its last completed turn",
        )),
        PaneExit::Unknown => Ok((record.self_exits, true)),
    }
}

/// A role pane spawn admitted by [`RolePanes::admit`]. Dropped without [`Self::commit`], its
/// claim on the conversation ends.
pub struct RoleSpawn {
    panes: RolePanes,
    role: LaunchRole,
    agent: String,
    conversation: Option<String>,
    claim: Option<(PathBuf, String)>,
    /// A job pane this daemon's scheduler starts, which does not depend on the lease.
    off_lease: bool,
    /// Carried from the pane it replaces: see [`RolePaneRecord::self_exits`].
    self_exits: u32,
    unknown_resumed: bool,
}

impl RoleSpawn {
    /// The spawn's process exists: refuses it when this computer may no longer run the
    /// supervisor, and the caller ends the pane.
    pub fn check_lease(&self) -> Result<(), IpcError> {
        if self.off_lease || may_run_supervisor() {
            Ok(())
        } else {
            Err(refused(
                ROLE_PANE_STANDBY,
                "this computer stopped running the supervisor while the pane started",
            ))
        }
    }

    /// Records the running pane and ends its hold. A record that cannot be written refuses:
    /// the caller ends the pane, which no later start could tell from a survivor. Blocking.
    pub fn commit(self, session_id: &str, pid: Option<u32>) -> Result<(), IpcError> {
        let pid = pid.ok_or_else(|| {
            refused(
                ROLE_PANE_SURVIVOR,
                "the pane's process could not be named, so a later start could not tell it ended",
            )
        })?;
        let record = RolePaneRecord {
            session_id: session_id.to_owned(),
            role: self.role,
            agent: self.agent.clone(),
            conversation: self.conversation.clone(),
            pid,
            started: ferryx_foundation::util::process_start_time(pid),
            ended: None,
            self_exits: self.self_exits,
            unknown_resumed: self.unknown_resumed,
        };
        self.panes
            .write(&record)
            .map_err(|error| IpcError::internal(format!("ROLE_PANE_WRITE: {error}")))?;
        // The earlier panes of this conversation were found gone at admission: their records
        // would only name a conversation that runs here now.
        if let Some(key) = record.conversation_key() {
            let (earlier, _) = self
                .panes
                .read_all()
                .map_err(|error| IpcError::internal(format!("ROLE_PANE_READ: {error}")))?;
            for other in earlier.iter().filter(|other| {
                other.session_id != session_id
                    && other.conversation_key().as_deref() == Some(key.as_str())
            }) {
                self.panes.ended(&other.session_id);
            }
        }
        ferryx_agent_control::resume_hold::holds().release(session_id);
        Ok(())
    }
}

impl Drop for RoleSpawn {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            claims().lock().remove(&claim);
        }
    }
}

impl RolePanes {
    /// Holds the panes [`RolePanes::boot`] found until the hub resumes them, at most for
    /// [`RESUME_WAIT`]. A pane still not running then releases its queued sends to fail, and the
    /// record of one whose process was gone goes: it is not resumed into that session any more.
    /// Call it after `ResumeHolds::begin_loading`.
    pub fn hold_until_resumed(
        &self,
        report: &BootReport,
        running: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) {
        let held: Vec<String> = report
            .resumable
            .iter()
            .chain(&report.surviving)
            .cloned()
            .collect();
        let holds = ferryx_agent_control::resume_hold::holds();
        holds.loaded(held.clone());
        if held.is_empty() {
            return;
        }
        tracing::info!(
            resumable = report.resumable.len(),
            surviving = report.surviving.len(),
            "role panes wait for the supervisor to resume them"
        );
        let panes = self.clone();
        let gone: HashSet<String> = report.resumable.iter().cloned().collect();
        ferryx_foundation::task::spawn(async move {
            tokio::time::sleep(RESUME_WAIT).await;
            for session_id in held {
                if running(&session_id) || !holds.is_held(&session_id) {
                    continue;
                }
                tracing::warn!(%session_id, "a role pane was not resumed in time; its queued sends are released");
                if gone.contains(&session_id) {
                    let panes = panes.clone();
                    let id = session_id.clone();
                    if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                        panes.ended(&id);
                        Ok(())
                    })
                    .await
                    {
                        tracing::warn!(%error, %session_id, "a role pane record was not removed");
                    }
                }
                holds.release(&session_id);
            }
        });
    }
}

#[cfg(test)]
#[path = "role_panes_tests.rs"]
mod tests;
