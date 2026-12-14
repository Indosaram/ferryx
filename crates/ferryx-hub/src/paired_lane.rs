//! What a supervisor lane on a paired host needs from that host, beyond the agent control every
//! host already answers ([`crate::agent_control::AgentControl`]): whether it is reachable, its
//! resource readings, a worktree it creates for the lane, an agent pane launched in it, and the
//! done checks that read the lane's worktree there (a command without a shell, a file read).
//!
//! Every decision about a paired lane is made from that host's own facts, read through this
//! seam: the admission readings are the host's, the worktree is the one the host reports it
//! created, and a check runs on the host against its checkout, never against a path of the same
//! name on this machine. A host that cannot do a step refuses it with a typed code
//! ([`HostRefusal`]), which the caller holds the goal with, so the owner sees why.
//!
//! The daemon installs the real transport ([`install`]); a hub without one refuses every step
//! with [`PAIRED_HOST_CAPABILITY_UNAVAILABLE`] and reports reachability as unknown, so nothing
//! is held for a host it cannot ask about.
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use async_trait::async_trait;

use crate::agent_control::{LaneLaunch, LaunchedAgent, PAIRED_HOST_CAPABILITY_UNAVAILABLE};
use crate::supervisor::lane_admission::HostReadings;

/// A lane's paired host is offline or not reachable through the relay. Nothing was sent to it.
pub const PAIRED_HOST_UNREACHABLE: &str = "PAIRED_HOST_UNREACHABLE";

/// Longest file a check reads from a paired host.
pub const CHECK_FILE_MAX_BYTES: u64 = 4 << 20;

/// Why a paired host did not do a step: its wire code and its own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRefusal {
    pub code: String,
    pub message: String,
}

impl HostRefusal {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for HostRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Whether a paired host can be asked anything now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostReach {
    Reachable,
    /// The host is known and offline (or its pairing is unusable): the reason.
    Unreachable(String),
    /// The hub cannot tell (no transport, the host list unreadable): never a reason to hold.
    Unknown(String),
}

/// A worktree a paired host created for a lane, as the host reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteWorktree {
    /// The worktree's path on the host.
    pub path: String,
    /// The host-side checkout root it was created from.
    pub repo: String,
    pub branch: Option<String>,
    /// The commit it was created at, when the host reported one.
    pub head: Option<String>,
}

/// A program a check ran on a paired host, without a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRun {
    /// `None` when the program ended by a signal.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// The paired-host side of a supervisor lane. See the module docs.
#[async_trait]
pub trait PairedLaneHost: Send + Sync {
    async fn reach(&self, host_id: &str) -> HostReach;

    /// The paired host `name` names (its host id, machine id or display label), or `None` when
    /// it names this machine. A name no usable paired host answers to is refused.
    async fn resolve_host(&self, name: &str) -> Result<Option<String>, HostRefusal>;

    /// The host's own readings for a launch in `cwd` (a host path). A reading it cannot give is
    /// `None`, which holds the launch; a host that gives none at all refuses.
    async fn readings(&self, host_id: &str, cwd: &str) -> Result<HostReadings, HostRefusal>;

    /// Creates (or finds, after a failed start) the lane's worktree of the host checkout at
    /// `checkout`.
    async fn create_worktree(
        &self,
        host_id: &str,
        checkout: &str,
        lane_key: &str,
    ) -> Result<RemoteWorktree, HostRefusal>;

    /// Opens a coding agent pane in `cwd` on the host, with the same launch guarantees as a
    /// local lane pane: the pinned model, and the trust dialog of a hub-created worktree answered
    /// only under [`crate::supervisor::lane_launch::auto_trust`]. A pane that opened but must not
    /// get its brief comes back with [`LaunchedAgent::hold`].
    async fn launch_agent_pane(
        &self,
        host_id: &str,
        cwd: &str,
        lane: &LaneLaunch,
    ) -> Result<LaunchedAgent, HostRefusal>;

    /// `Ok` when the host can run done checks (programs and file reads) for a lane.
    async fn check_capability(&self, host_id: &str) -> Result<(), HostRefusal>;

    /// Runs `argv` (no shell) in `cwd` on the host, within `timeout`.
    async fn run_command(
        &self,
        host_id: &str,
        cwd: &str,
        argv: &[String],
        timeout: Duration,
    ) -> Result<CommandRun, HostRefusal>;

    /// Reads `path` relative to `cwd` on the host, at most `max_bytes`.
    async fn read_file(
        &self,
        host_id: &str,
        cwd: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, HostRefusal>;
}

/// The seam of a hub with no paired-host transport: every step is refused, reachability unknown.
pub struct Unwired;

fn unwired() -> HostRefusal {
    HostRefusal::new(
        PAIRED_HOST_CAPABILITY_UNAVAILABLE,
        "this hub has no paired-host lane transport",
    )
}

#[async_trait]
impl PairedLaneHost for Unwired {
    async fn reach(&self, _host_id: &str) -> HostReach {
        HostReach::Unknown("this hub has no paired-host lane transport".to_owned())
    }

    async fn resolve_host(&self, name: &str) -> Result<Option<String>, HostRefusal> {
        if name == crate::agent_control::LOCAL_HOST_ID {
            return Ok(None);
        }
        Err(unwired())
    }

    async fn readings(&self, _host_id: &str, _cwd: &str) -> Result<HostReadings, HostRefusal> {
        Err(unwired())
    }

    async fn create_worktree(
        &self,
        _host_id: &str,
        _checkout: &str,
        _lane_key: &str,
    ) -> Result<RemoteWorktree, HostRefusal> {
        Err(unwired())
    }

    async fn launch_agent_pane(
        &self,
        _host_id: &str,
        _cwd: &str,
        _lane: &LaneLaunch,
    ) -> Result<LaunchedAgent, HostRefusal> {
        Err(unwired())
    }

    async fn check_capability(&self, _host_id: &str) -> Result<(), HostRefusal> {
        Err(unwired())
    }

    async fn run_command(
        &self,
        _host_id: &str,
        _cwd: &str,
        _argv: &[String],
        _timeout: Duration,
    ) -> Result<CommandRun, HostRefusal> {
        Err(unwired())
    }

    async fn read_file(
        &self,
        _host_id: &str,
        _cwd: &str,
        _path: &str,
        _max_bytes: u64,
    ) -> Result<Vec<u8>, HostRefusal> {
        Err(unwired())
    }
}

fn installed() -> &'static RwLock<Option<Arc<dyn PairedLaneHost>>> {
    static INSTALLED: OnceLock<RwLock<Option<Arc<dyn PairedLaneHost>>>> = OnceLock::new();
    INSTALLED.get_or_init(|| RwLock::new(None))
}

tokio::task_local! {
    static SCOPED: Arc<dyn PairedLaneHost>;
}

/// Installs this process's paired-host transport (the daemon does, once per hub generation).
pub fn install(host: Arc<dyn PairedLaneHost>) {
    *installed()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(host);
}

/// Removes the installed transport: the generation that installed it ended, and until the next
/// one installs its own the hub reaches no paired host ([`Unwired`]).
pub fn clear() {
    *installed()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// The installed transport, if any.
pub fn installed_host() -> Option<Arc<dyn PairedLaneHost>> {
    installed()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// [`clear`] only while `host` is still the installed transport: the generation that installed
/// it ended, and a later generation's transport is kept.
pub fn clear_if(host: &Arc<dyn PairedLaneHost>) {
    let mut slot = installed()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot
        .as_ref()
        .is_some_and(|current| std::ptr::addr_eq(Arc::as_ptr(current), Arc::as_ptr(host)))
    {
        *slot = None;
    }
}

/// Whether a transport is installed now (a test's scoped one aside).
pub fn is_installed() -> bool {
    installed()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

/// The transport the hub reaches paired hosts through: a test's scoped one, else the installed
/// one, else [`Unwired`].
pub fn current() -> Arc<dyn PairedLaneHost> {
    if let Ok(host) = SCOPED.try_with(Arc::clone) {
        return host;
    }
    installed()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_else(|| Arc::new(Unwired))
}

/// Runs `future` with `host` as [`current`], for tests that must not share a process-wide one.
#[cfg(test)]
pub(crate) async fn scoped<F: std::future::Future>(
    host: Arc<dyn PairedLaneHost>,
    future: F,
) -> F::Output {
    SCOPED.scope(host, future).await
}

/// Whether `host_id` names a paired host rather than this machine.
pub fn is_paired(host_id: Option<&str>) -> bool {
    host_id.is_some_and(|host| !host.is_empty() && host != crate::agent_control::LOCAL_HOST_ID)
}

/// A scripted paired host for tests.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub(crate) struct FakeHost {
        /// Hosts reported unreachable, with the reason.
        pub offline: Mutex<HashMap<String, String>>,
        pub readings: Mutex<HostReadings>,
        /// When set, check capability and every check are refused with it.
        pub no_checks: Mutex<Option<HostRefusal>>,
        /// When set, the agent launch is refused with it.
        pub launch_refusal: Mutex<Option<HostRefusal>>,
        /// The hold reason a launched pane comes back with.
        pub hold: Mutex<Option<String>>,
        /// Command answers by argv joined with spaces; an unscripted command exits 1.
        pub commands: Mutex<HashMap<String, CommandRun>>,
        /// File contents by path.
        pub files: Mutex<HashMap<String, Vec<u8>>>,
        /// Every call, as `<op> <host> <detail>`.
        pub calls: Mutex<Vec<String>>,
        /// The lane context of every agent launch.
        pub lanes: Mutex<Vec<LaneLaunch>>,
    }

    impl FakeHost {
        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("calls").clone()
        }

        pub(crate) fn set_offline(&self, host: &str, reason: Option<&str>) {
            let mut offline = self.offline.lock().expect("offline");
            match reason {
                Some(reason) => {
                    offline.insert(host.to_owned(), reason.to_owned());
                }
                None => {
                    offline.remove(host);
                }
            }
        }

        pub(crate) fn answer(&self, argv: &str, exit_code: i32, stdout: &str) {
            self.commands.lock().expect("commands").insert(
                argv.to_owned(),
                CommandRun {
                    exit_code: Some(exit_code),
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                },
            );
        }

        fn note(&self, call: String) {
            self.calls.lock().expect("calls").push(call);
        }

        fn gate(&self, host_id: &str) -> Result<(), HostRefusal> {
            match self.offline.lock().expect("offline").get(host_id) {
                Some(reason) => Err(HostRefusal::new(PAIRED_HOST_UNREACHABLE, reason.clone())),
                None => Ok(()),
            }
        }
    }

    #[async_trait]
    impl PairedLaneHost for FakeHost {
        async fn reach(&self, host_id: &str) -> HostReach {
            match self.offline.lock().expect("offline").get(host_id) {
                Some(reason) => HostReach::Unreachable(reason.clone()),
                None => HostReach::Reachable,
            }
        }

        /// `local` names this machine; any other name is the host id itself.
        async fn resolve_host(&self, name: &str) -> Result<Option<String>, HostRefusal> {
            if name == crate::agent_control::LOCAL_HOST_ID {
                return Ok(None);
            }
            self.gate(name)?;
            Ok(Some(name.to_owned()))
        }

        async fn readings(&self, host_id: &str, cwd: &str) -> Result<HostReadings, HostRefusal> {
            self.gate(host_id)?;
            self.note(format!("readings {host_id} {cwd}"));
            Ok(*self.readings.lock().expect("readings"))
        }

        async fn create_worktree(
            &self,
            host_id: &str,
            checkout: &str,
            lane_key: &str,
        ) -> Result<RemoteWorktree, HostRefusal> {
            self.gate(host_id)?;
            self.note(format!("worktree {host_id} {checkout} {lane_key}"));
            Ok(RemoteWorktree {
                path: format!("{checkout}/.ferryx-worktrees/ws/lane-{lane_key}"),
                repo: checkout.to_owned(),
                branch: Some(format!("ferryx/ws/lane-{lane_key}")),
                head: Some("abc123".to_owned()),
            })
        }

        async fn launch_agent_pane(
            &self,
            host_id: &str,
            cwd: &str,
            lane: &LaneLaunch,
        ) -> Result<LaunchedAgent, HostRefusal> {
            self.gate(host_id)?;
            if let Some(refusal) = self.launch_refusal.lock().expect("refusal").clone() {
                return Err(refusal);
            }
            self.note(format!("launch {host_id} {cwd}"));
            self.lanes.lock().expect("lanes").push(lane.clone());
            Ok(LaunchedAgent {
                agent: "claude".to_owned(),
                session_id: "remote-pane".to_owned(),
                hold: self.hold.lock().expect("hold").clone(),
            })
        }

        async fn check_capability(&self, host_id: &str) -> Result<(), HostRefusal> {
            self.gate(host_id)?;
            match self.no_checks.lock().expect("no checks").clone() {
                Some(refusal) => Err(refusal),
                None => Ok(()),
            }
        }

        async fn run_command(
            &self,
            host_id: &str,
            cwd: &str,
            argv: &[String],
            timeout: Duration,
        ) -> Result<CommandRun, HostRefusal> {
            self.check_capability(host_id).await?;
            let joined = argv.join(" ");
            self.note(format!(
                "run {host_id} {cwd} {joined} {}s",
                timeout.as_secs()
            ));
            Ok(self
                .commands
                .lock()
                .expect("commands")
                .get(&joined)
                .cloned()
                .unwrap_or(CommandRun {
                    exit_code: Some(1),
                    stdout: String::new(),
                    stderr: String::new(),
                }))
        }

        async fn read_file(
            &self,
            host_id: &str,
            cwd: &str,
            path: &str,
            max_bytes: u64,
        ) -> Result<Vec<u8>, HostRefusal> {
            self.check_capability(host_id).await?;
            self.note(format!("read {host_id} {cwd} {path} {max_bytes}"));
            self.files
                .lock()
                .expect("files")
                .get(path)
                .cloned()
                .ok_or_else(|| HostRefusal::new("NOT_FOUND", format!("{path} does not exist")))
        }
    }
}
