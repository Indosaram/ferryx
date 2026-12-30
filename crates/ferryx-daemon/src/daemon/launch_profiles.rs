//! Launch profiles of agent panes: translation into argv, the secret files a pane reads, and the
//! per-conversation record that reapplies a profile on every resume.
//!
//! Layout under `<data>/launch-profiles` (directories 0700, files 0600, current-user ACL on
//! Windows):
//! - `sessions/<record>/`: the pane's process marker, profile and MCP config, removed when its
//!   session ends;
//! - `conversations/<sha256>.json`: the profile of one provider conversation, kept so a later
//!   resume starts with it. After [`RECORD_TTL`] unused it keeps only a redacted tombstone, and
//!   resuming it is refused;
//! - `barred/<sha256>.json`: the process of one vault-off pane, read by the vault's peer gate.
//!   On disk so that it holds across daemon restarts and handovers.
//!
//! Stored metadata only ever holds [`LaunchProfile::redacted`].

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferryx_agent_control_proto::{LaunchPermission, LaunchProfile, LaunchRole};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use parking_lot::RwLock;
use sha2::{Digest as _, Sha256};
use tokio::sync::broadcast::error::RecvError;

use super::session_service::SessionMetaTable;
use crate::daemon::agent_state::{AgentState, AgentStateHub};
use crate::daemon::protocol::{AgentLauncher, TerminalStartup};
use crate::terminal::launch_startup::{
    translate_launch_profile, AgentLaunchCapabilityRecord, AGENT_LAUNCH_UNSUPPORTED,
    LAUNCH_PROFILE_EXPIRED, LAUNCH_PROFILE_HUB_ONLY,
};

/// How long a conversation's profile keeps its secret values without being used.
const RECORD_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A temporary file older than this belongs to a writer that died.
const STALE_TEMP: Duration = Duration::from_secs(5 * 60);

/// Milliseconds since the Unix epoch.
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversationRecord {
    last_used_ms: u64,
    /// The profile is redacted and may no longer start a pane.
    tombstone: bool,
    /// True when the conversation was launched under a hub command guard (`hub_env.guard_run`),
    /// so it may never be resumed without a fresh hub guard (including `LaunchRole::Worker`).
    #[serde(default)]
    guarded: bool,
    profile: LaunchProfile,
}

/// What a session's stored metadata keeps of its profile.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StoredLaunchProfile {
    /// Names the session's secret directory.
    pub record: String,
    /// Redacted: no argument or environment value.
    pub profile: LaunchProfile,
}

/// The profile of a pane that is only barred from the vault, as a child of a barred pane is.
pub fn vault_off() -> LaunchProfile {
    LaunchProfile {
        role: LaunchRole::Worker,
        instructions_file: None,
        mcp_servers: Vec::new(),
        permission: None,
        env: Default::default(),
        hub_env: Default::default(),
        vault: false,
    }
}

/// Whether `profile` asks nothing of the agent itself, so that no capability record is needed.
/// The hub's isolation and folder trust are asks of the agent's own launch flags.
fn only_bars_the_vault(profile: &LaunchProfile) -> bool {
    !profile.vault
        && profile.instructions_file.is_none()
        && profile.mcp_servers.is_empty()
        && profile.permission.is_none()
        && profile.env.is_empty()
        && !profile.hub_env.isolated
        && !profile.hub_env.trust_folder
}

/// The profile a client put on the startup.
pub fn requested_profile(startup: Option<&TerminalStartup>) -> Option<&LaunchProfile> {
    match startup? {
        TerminalStartup::AgentLaunch { profile, .. }
        | TerminalStartup::AgentResume { profile, .. } => profile.as_ref(),
        _ => None,
    }
}

/// The startup as it may be stored and compared: without any secret value.
pub fn redacted_startup(mut startup: Option<TerminalStartup>) -> Option<TerminalStartup> {
    if let Some(
        TerminalStartup::AgentLaunch { profile, .. } | TerminalStartup::AgentResume { profile, .. },
    ) = &mut startup
    {
        if let Some(profile) = profile {
            *profile = profile.redacted();
        }
    }
    startup
}

/// The registry agent a startup runs, which selects its capability record.
pub fn startup_agent_id(startup: Option<&TerminalStartup>) -> Option<&'static str> {
    let (name, launcher) = match startup? {
        TerminalStartup::AgentLaunch { command, .. } => {
            (Path::new(command).file_stem()?.to_str()?, None)
        }
        TerminalStartup::AgentResume {
            agent_type,
            provider_session,
            ..
        }
        | TerminalStartup::AgentContinue {
            agent_type,
            provider_session,
            ..
        } => (agent_type.as_str(), provider_session.launcher),
        _ => return None,
    };
    let id = crate::agent_detect::registry::resolve(name)?.id;
    if id == "omo" && launcher == Some(AgentLauncher::Mhc) {
        return Some("maho");
    }
    Some(id)
}

pub(crate) fn conversation_of(startup: &TerminalStartup) -> Option<(&str, &str)> {
    match startup {
        TerminalStartup::AgentResume {
            agent_type,
            provider_session,
            ..
        }
        | TerminalStartup::AgentContinue {
            agent_type,
            provider_session,
            ..
        } => Some((agent_type, &provider_session.id)),
        _ => None,
    }
}

#[derive(Clone)]
pub struct LaunchProfileStore {
    root: PathBuf,
    clock: Clock,
}

/// A translated profile whose files exist. Dropped without [`Self::commit`] (the spawn failed),
/// it removes them again.
pub struct PreparedLaunch {
    store: LaunchProfileStore,
    record: String,
    committed: bool,
    pub args: Vec<String>,
    pub profile: LaunchProfile,
    /// What the pane's process gets for the profile's variables: `<NAME>_FILE`, the path of a
    /// file only this user can read that holds the value. Values never enter the process
    /// environment, which other processes of the same user can read. The hub's own variables
    /// ([`HubPaneEnv::variables`]) are here as they are; its `PATH` folder and account home
    /// are [`Self::path_prefix`] and [`Self::account_home`].
    ///
    /// [`HubPaneEnv::variables`]: ferryx_agent_control_proto::HubPaneEnv::variables
    pub env: std::collections::BTreeMap<String, String>,
}

impl PreparedLaunch {
    /// The folder put first on the pane's `PATH`, after every other change to it.
    pub fn path_prefix(&self) -> Option<PathBuf> {
        self.profile.hub_env.path_prefix.as_ref().map(PathBuf::from)
    }

    /// The account home the hub chose for the pane's agent.
    pub fn account_home(&self) -> Option<crate::terminal::spawn_env::AccountHomeEnv> {
        use crate::terminal::spawn_env::AccountHomeEnv;
        use ferryx_agent_control_proto::PaneAccountHome;
        Some(match self.profile.hub_env.account_home.as_ref()? {
            PaneAccountHome::Claude(path) => AccountHomeEnv::Claude(PathBuf::from(path)),
            PaneAccountHome::Codex(path) => AccountHomeEnv::Codex(PathBuf::from(path)),
        })
    }

    /// Whether the daemon may mint a vault capability for this pane. Channel and job panes act
    /// for people other than the owner and never get one.
    pub fn vault_allowed(&self) -> bool {
        self.profile.vault && !matches!(self.profile.role, LaunchRole::Channel | LaunchRole::Job)
    }

    /// Keeps the files for the running pane, now marked with its process instead of this
    /// daemon's. A marker that cannot be written fails the launch and removes the files: the
    /// caller must end the pane.
    pub fn commit(mut self, pid: Option<u32>) -> Result<StoredLaunchProfile, IpcError> {
        if let Some(pid) = pid {
            self.store
                .write_marker(&self.record, pid)
                .map_err(refused)?;
        }
        self.committed = true;
        Ok(StoredLaunchProfile {
            record: self.record.clone(),
            profile: self.profile.redacted(),
        })
    }
}

impl Drop for PreparedLaunch {
    fn drop(&mut self) {
        if !self.committed {
            self.store.remove_session(&self.record);
        }
    }
}

fn system_clock() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// One name per conversation store: an alias or command name (`mhc`, `senpi`) reads and writes
/// the record of its registry agent, and omo and maho share one.
pub(crate) fn conversation_file(agent: &str, id: &str) -> String {
    let agent = crate::agent_detect::registry::resolve(agent).map_or_else(
        || agent.trim().to_ascii_lowercase(),
        |spec| spec.id.to_string(),
    );
    // pi, omo and maho write one session store.
    let family = match agent.as_str() {
        "maho" | "pi" => "omo",
        other => other,
    };
    let digest = Sha256::digest(format!("{family}\0{}", id.trim()).as_bytes());
    format!("{digest:x}.json")
}

fn entries(dir: &Path) -> Vec<std::fs::DirEntry> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.flatten().collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            tracing::warn!(%error, path = %dir.display(), "Failed to list launch profile files");
            Vec::new()
        }
    }
}

impl LaunchProfileStore {
    /// The store beside the daemon's other durable records.
    pub fn beside(remote_sessions_path: &Path) -> Self {
        Self {
            root: remote_sessions_path.with_file_name("launch-profiles"),
            clock: Arc::new(system_clock),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    fn session_dir(&self, record: &str) -> PathBuf {
        self.root.join("sessions").join(record)
    }

    fn conversations(&self) -> PathBuf {
        self.root.join("conversations")
    }

    fn barred(&self) -> PathBuf {
        self.root.join("barred")
    }

    fn barred_file(&self, session_id: &str) -> PathBuf {
        self.barred()
            .join(format!("{:x}.json", Sha256::digest(session_id.as_bytes())))
    }

    /// Records that the pane of `session_id`, running as `pid`, may not use the vault. Windows also
    /// keeps the name of the pane's job beside it (`<record>.job`, written first), so a daemon that
    /// takes over can open that job. Blocking.
    pub fn bar(&self, session_id: &str, pid: u32) -> Result<(), String> {
        let started = ferryx_foundation::util::process_start_time(pid);
        let record = self.barred_file(session_id);
        #[cfg(windows)]
        if let Some(name) = super::supervisor_peer_win::sys::pane_job_name(pid) {
            self.write_bytes(&record.with_extension("job"), name.as_bytes())?;
        }
        self.write(&record, &(pid, started))
    }

    /// The pane jobs named beside the vault-off records, as the pane child's pid and start time
    /// and the job's name. Blocking.
    #[cfg(windows)]
    pub fn barred_job_names(&self) -> Vec<(u32, Option<u64>, String)> {
        entries(&self.barred())
            .into_iter()
            .filter(|entry| entry.path().extension() == Some("json".as_ref()))
            .filter_map(|entry| {
                let (pid, started) = read_json::<(u32, Option<u64>)>(&entry.path()).ok()??;
                let name = std::fs::read_to_string(entry.path().with_extension("job")).ok()?;
                Some((pid, started, name))
            })
            .collect()
    }

    /// A new file a pane reaper records itself in (Linux), in the private vault-off directory: the
    /// stand-in of a pane without a cgroup writes its reapers there before the pane's program
    /// runs. Blocking.
    #[cfg(target_os = "linux")]
    pub fn new_reaper_record(&self) -> Result<PathBuf, String> {
        let path = self
            .barred()
            .join(format!("{}.reaper", uuid::Uuid::new_v4().simple()));
        self.write_bytes(&path, b"")?;
        Ok(path)
    }

    pub fn is_barred(&self, session_id: &str) -> bool {
        self.barred_file(session_id).exists()
    }

    /// The running vault-off panes of every daemon. An unreadable marker is an error, never
    /// "not barred". Blocking.
    pub fn barred_pids(&self) -> Result<Vec<u32>, String> {
        Ok(self
            .barred_records()?
            .into_iter()
            .filter(|(pid, started)| {
                started.is_some() && ferryx_foundation::util::process_start_time(*pid) == *started
            })
            .map(|(pid, _)| pid)
            .collect())
    }

    /// Every vault-off pane child on record, as its pid and start time: the running ones, and the
    /// exited ones whose mark a process that left the pane still carries (see [`Self::sweep`]);
    /// on Linux also the pane reapers a pane without a cgroup runs below, for as long as they
    /// live. Blocking.
    pub fn barred_records(&self) -> Result<Vec<(u32, Option<u64>)>, String> {
        let mut records = Vec::new();
        for entry in entries(&self.barred()) {
            #[cfg(target_os = "linux")]
            if entry.path().extension() == Some("reaper".as_ref()) {
                records.extend(ferryx_terminal::pane_reaper::read_record(&entry.path()));
                continue;
            }
            if entry.path().extension() != Some("json".as_ref()) {
                continue;
            }
            if let Some(record) = read_json::<(u32, Option<u64>)>(&entry.path())? {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Writes a file only the current user can read, in directories only they can enter.
    fn write<T: serde::Serialize>(&self, path: &Path, value: &T) -> Result<(), String> {
        let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        self.write_bytes(path, &bytes)
    }

    /// [`Self::write`] of raw bytes.
    fn write_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| "LAUNCH_PROFILE_WRITE: no parent directory".to_string())?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("LAUNCH_PROFILE_WRITE: {}: {error}", parent.display()))?;
        for dir in parent
            .ancestors()
            .take_while(|dir| dir.starts_with(&self.root))
        {
            ferryx_foundation::private_file::private_file(dir)?;
        }
        write_secret(path, bytes)
    }

    /// Names the process whose life the session files follow.
    fn write_marker(&self, record: &str, pid: u32) -> Result<(), String> {
        let started = ferryx_foundation::util::process_start_time(pid);
        self.write(
            &self.session_dir(record).join("process.json"),
            &(pid, started),
        )
    }

    /// The profile a spawn runs with. A conversation started with a profile resumes with that
    /// one only: a request naming another is refused, so no caller can turn the vault (or any
    /// other limit) back on, and a read-only one is not resumed at all. A new conversation, or
    /// one started without a profile, runs with the requested profile. An unreadable or expired
    /// record refuses; it is never "no profile". Blocking.
    pub fn effective(
        &self,
        startup: Option<&TerminalStartup>,
    ) -> Result<Option<LaunchProfile>, IpcError> {
        let requested = requested_profile(startup);
        let Some((agent, id)) = startup.and_then(conversation_of) else {
            return Ok(requested.cloned());
        };
        let path = self.conversations().join(conversation_file(agent, id));
        let (stored, guarded) = match read_json::<ConversationRecord>(&path).map_err(refused)? {
            Some(record) if record.tombstone => {
                return Err(IpcError::new(
                    IpcErrorCode::Custom(LAUNCH_PROFILE_EXPIRED.into()),
                    format!(
                        "the launch profile of this conversation expired after {} days unused",
                        RECORD_TTL.as_secs() / 86_400
                    ),
                ))
            }
            Some(record) => (record.profile, record.guarded),
            None => return Ok(requested.cloned()),
        };
        // The hub's own variables are its pane's of the moment (a new guard, its account's home),
        // never stored with the conversation: the hub's resume brings them anew.
        let hub_env = requested
            .map(|requested| requested.hub_env.clone())
            .unwrap_or_default();
        if requested.is_some_and(|requested| {
            LaunchProfile {
                hub_env: Default::default(),
                ..requested.clone()
            } != stored
        }) {
            return Err(refused(
                "this conversation resumes only with the launch profile it was started with".into(),
            ));
        }
        // A role conversation (supervisor, channel, job) or any hub-guarded worker runs only
        // inside the hub's guard with its own memory, which the hub's resume brings. Resumed by
        // anyone else (the owner's app, a phone, a restored layout, or continuity restore) it
        // would run unguarded with the owner's normal memory.
        if (crate::daemon::role_panes::is_role(stored.role) || guarded)
            && hub_env.guard_run.is_none()
        {
            return Err(IpcError::new(
                IpcErrorCode::Custom(LAUNCH_PROFILE_HUB_ONLY.into()),
                "this conversation belongs to the supervisor's hub; only the hub resumes it",
            ));
        }
        let stored = LaunchProfile { hub_env, ..stored };
        if stored.permission == Some(LaunchPermission::ReadOnly) {
            return Err(refused(
                "a conversation started read-only cannot be resumed; start a new one".into(),
            ));
        }
        Ok(Some(stored))
    }

    /// Translates `profile` for `agent_id` and writes the pane's files. Refused before anything
    /// is written when the agent cannot honour it. Blocking.
    pub fn prepare(
        &self,
        agent_id: &str,
        profile: LaunchProfile,
        capability: Option<&AgentLaunchCapabilityRecord>,
    ) -> Result<PreparedLaunch, IpcError> {
        if profile.permission == Some(LaunchPermission::ReadOnly) && !profile.mcp_servers.is_empty()
        {
            // An MCP tool can write whatever the agent itself may not.
            return Err(refused(
                "a read-only launch profile cannot add MCP tools".into(),
            ));
        }
        let record = uuid::Uuid::new_v4().to_string();
        let dir = self.session_dir(&record);
        let mcp = dir.join("mcp.json");
        let args = if only_bars_the_vault(&profile) {
            Vec::new()
        } else {
            translate_launch_profile(agent_id, &profile, capability, Some(&mcp))
                .map_err(|_| refused(format!("{agent_id} cannot start with this launch profile")))?
        };
        crate::terminal::launch_startup::validate_hub_env(&profile.hub_env).map_err(|_| {
            refused("the hub's pane variables are not in the form they must have".into())
        })?;
        // Values that may be secrets reach the pane only as the paths of their private files; the
        // hub's own variables (no secret) are set as they are.
        let env = profile
            .env
            .keys()
            .enumerate()
            .map(|(index, key)| {
                let path = dir.join("env").join(format!("value-{index}"));
                (format!("{key}_FILE"), path.to_string_lossy().into_owned())
            })
            .chain(profile.hub_env.variables())
            .collect();
        let prepared = PreparedLaunch {
            store: self.clone(),
            record,
            committed: false,
            args,
            profile,
            env,
        };
        // Before any secret: a crash from here on leaves files a later boot can attribute.
        self.write_marker(&prepared.record, std::process::id())
            .map_err(refused)?;
        let profile = &prepared.profile;
        self.write(&dir.join("profile.json"), profile)
            .map_err(refused)?;
        for (index, value) in profile.env.values().enumerate() {
            self.write_bytes(
                &dir.join("env").join(format!("value-{index}")),
                value.as_bytes(),
            )
            .map_err(refused)?;
        }
        if !profile.mcp_servers.is_empty() {
            let servers: serde_json::Map<String, serde_json::Value> = profile
                .mcp_servers
                .iter()
                .map(|server| {
                    (
                        server.name.clone(),
                        serde_json::json!({
                            "command": server.command,
                            "args": server.args,
                            "env": server.env,
                        }),
                    )
                })
                .collect();
            self.write(&mcp, &serde_json::json!({ "mcpServers": servers }))
                .map_err(refused)?;
        }
        Ok(prepared)
    }

    /// Remembers that conversation `(agent, id)` runs with the profile of session `record`, and
    /// keeps that conversation's record alive for as long as the session's files exist.
    pub fn bind(&self, record: &str, agent: &str, id: &str) -> Result<(), String> {
        let dir = self.session_dir(record);
        let Some(mut profile) = read_json::<LaunchProfile>(&dir.join("profile.json"))? else {
            return Ok(());
        };
        let guarded = profile.hub_env.guard_run.is_some();
        // A later pane of the conversation gets the hub's variables of its own launch.
        profile.hub_env = Default::default();
        let file = conversation_file(agent, id);
        self.write(&dir.join("bound").join(&file), &())?;
        self.write(
            &self.conversations().join(file),
            &ConversationRecord {
                last_used_ms: (self.clock)(),
                tombstone: false,
                guarded,
                profile,
            },
        )
    }

    fn bind_state(&self, record: &str, state: &AgentState) -> Result<(), String> {
        match (&state.agent, &state.provider_session) {
            (Some(agent), Some(provider)) => self.bind(record, agent, &provider.id),
            _ => Ok(()),
        }
    }

    /// The conversation files that running panes, of any daemon, are bound to.
    fn bound_by(session: &Path) -> Vec<std::ffi::OsString> {
        entries(&session.join("bound"))
            .into_iter()
            .map(|entry| entry.file_name())
            .collect()
    }

    fn rewrite_record(
        &self,
        path: &Path,
        change: impl FnOnce(&mut ConversationRecord) -> bool,
    ) -> Result<(), String> {
        let Some(mut record) = read_json::<ConversationRecord>(path)? else {
            return Ok(());
        };
        if record.tombstone || !change(&mut record) {
            return Ok(());
        }
        self.write(path, &record)
    }

    /// A pane's session ended: [`Self::end`]. A role pane's record goes with it when this daemon
    /// closed it (`exit` is `None`), and otherwise keeps how its process ended for the resume.
    pub fn end_pane(
        &self,
        session_id: &str,
        stored: &StoredLaunchProfile,
        last_state: Option<&AgentState>,
        exit: Option<crate::daemon::role_panes::PaneExit>,
    ) {
        self.end(&stored.record, last_state);
        if !crate::daemon::role_panes::is_role(stored.profile.role) {
            return;
        }
        match exit {
            None => self.role_panes().ended(session_id),
            Some(exit) => {
                if let Err(error) = self.role_panes().exited(session_id, exit) {
                    tracing::warn!(%error, session_id, "how a role pane ended was not recorded");
                }
            }
        }
    }

    /// The role pane records beside this store.
    pub fn role_panes(&self) -> crate::daemon::role_panes::RolePanes {
        crate::daemon::role_panes::RolePanes::beside(&self.root)
    }

    /// A pane's session ended: its conversations count as used now, and its secret files go.
    pub fn end(&self, record: &str, last_state: Option<&AgentState>) {
        if let Some(state) = last_state {
            if let Err(error) = self.bind_state(record, state) {
                tracing::warn!(%error, "Failed to keep the launch profile of an ended session");
            }
        }
        let now = (self.clock)();
        for file in Self::bound_by(&self.session_dir(record)) {
            let touched = self.rewrite_record(&self.conversations().join(file), |conversation| {
                conversation.last_used_ms = now;
                true
            });
            if let Err(error) = touched {
                tracing::warn!(%error, "Failed to refresh a launch profile record");
            }
        }
        self.remove_session(record);
    }

    fn remove_session(&self, record: &str) {
        match std::fs::remove_dir_all(self.session_dir(record)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, record, "Failed to remove launch profile secret files")
            }
        }
    }

    /// Ends the sessions whose marked process is gone: a pane that exited, or a spawn whose
    /// daemon died, while nobody was there to remove the files. A vault-off pane's record stays
    /// while a process that left the pane still carries its mark and the record is what names it:
    /// on Windows the pane's job, which still holds a process. Linux and macOS need no record for
    /// it (the pane's cgroup, or its seatbelt profile, says vault-off by itself); Linux removes the
    /// empty cgroups. Blocking.
    pub fn sweep(&self) {
        #[cfg(target_os = "linux")]
        crate::terminal::pty::remove_empty_vault_off_cgroups();
        // A reaper record stays while one of its reapers lives: they live while a process of the
        // pane does, and they are what names it.
        #[cfg(target_os = "linux")]
        for entry in entries(&self.barred()) {
            if entry.path().extension() != Some("reaper".as_ref()) {
                continue;
            }
            let alive = ferryx_terminal::pane_reaper::read_record(&entry.path())
                .into_iter()
                .any(|(pid, started)| {
                    started.is_some() && ferryx_foundation::util::process_start_time(pid) == started
                });
            if !alive {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        // Before judging any record: the jobs an earlier daemon made are opened while their names
        // still resolve (the first sweep runs at boot).
        #[cfg(windows)]
        super::supervisor_peer_win::sys::open_recorded_jobs(&self.barred_job_names());
        for entry in entries(&self.barred()) {
            let Ok(Some((pid, started))) = read_json::<(u32, Option<u64>)>(&entry.path()) else {
                continue;
            };
            let now = ferryx_foundation::util::process_start_time(pid);
            #[cfg(windows)]
            let left_behind = super::supervisor_peer_win::sys::pane_job_holds_processes(pid);
            #[cfg(not(windows))]
            let left_behind = false;
            if (started.is_none() || now != started) && !left_behind {
                if let Err(error) = std::fs::remove_file(entry.path()) {
                    tracing::warn!(%error, "Failed to remove a vault-off marker");
                }
                #[cfg(windows)]
                let _ = std::fs::remove_file(entry.path().with_extension("job"));
            }
        }
        for entry in entries(&self.root.join("sessions")) {
            // A directory without a marker holds no secret: the marker is written first.
            let Ok(Some((pid, started))) =
                read_json::<(u32, Option<u64>)>(&entry.path().join("process.json"))
            else {
                continue;
            };
            // No start time: the process had already ended when it was marked.
            if started.is_none() || ferryx_foundation::util::process_start_time(pid) != started {
                self.end(&entry.file_name().to_string_lossy(), None);
            }
        }
    }

    /// Replaces every record unused for [`RECORD_TTL`] by its redacted tombstone, except those a
    /// session still on disk is bound to. Blocking.
    pub fn retire_unused(&self) {
        let live: std::collections::HashSet<std::ffi::OsString> =
            entries(&self.root.join("sessions"))
                .iter()
                .flat_map(|entry| Self::bound_by(&entry.path()))
                .collect();
        let now = (self.clock)();
        let ttl = u64::try_from(RECORD_TTL.as_millis()).unwrap_or(u64::MAX);
        for entry in entries(&self.conversations()) {
            let path = entry.path();
            self.remove_stale_temp(&path, now);
            if live.contains(&entry.file_name()) || path.extension() != Some("json".as_ref()) {
                continue;
            }
            let retired = self.rewrite_record(&path, |record| {
                let expired = now.saturating_sub(record.last_used_ms) >= ttl;
                if expired {
                    record.tombstone = true;
                    record.profile = record.profile.redacted();
                }
                expired
            });
            if let Err(error) = retired {
                tracing::warn!(%error, "Failed to retire a launch profile record");
            }
        }
    }

    /// A crash between writing and renaming leaves a `*.tmp.*` file that still holds secrets.
    fn remove_stale_temp(&self, path: &Path, now: u64) {
        let temp = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains(".tmp."));
        if !temp {
            return;
        }
        let modified = std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|age| u64::try_from(age.as_millis()).ok());
        let stale = u64::try_from(STALE_TEMP.as_millis()).unwrap_or(u64::MAX);
        if modified.is_some_and(|modified| now.saturating_sub(modified) >= stale) {
            if let Err(error) = std::fs::remove_file(path) {
                tracing::warn!(%error, "Failed to remove a leftover launch profile file");
            }
        }
    }

    /// Binds each conversation a profiled pane reports, for as long as the daemon runs. Starts
    /// once per `started` flag, after ending what an earlier run left behind.
    pub fn watch_conversations(
        &self,
        started: &AtomicBool,
        states: Arc<AgentStateHub>,
        metadata: Arc<RwLock<SessionMetaTable>>,
    ) {
        if started.swap(true, Ordering::AcqRel) {
            return;
        }
        let store = self.clone();
        let mut updates = states.subscribe_all();
        ferryx_foundation::task::spawn(async move {
            let cleaner = store.clone();
            let cleaned = ferryx_foundation::task::spawn_blocking(move || {
                cleaner.sweep();
                cleaner.retire_unused();
            })
            .await;
            if let Err(error) = cleaned {
                tracing::warn!(%error, "Launch profile cleanup at start failed");
            }
            loop {
                let reported: Vec<AgentState> = match updates.recv().await {
                    Ok(update) => vec![update.state],
                    Err(RecvError::Lagged(_)) => {
                        let ids: Vec<String> = metadata.read().keys().cloned().collect();
                        ids.iter()
                            .filter_map(|id| states.retained_state(id))
                            .collect()
                    }
                    Err(RecvError::Closed) => break,
                };
                for state in reported {
                    if state.outcome.is_some() {
                        let role_pane = metadata
                            .read()
                            .get(&state.session_id)
                            .and_then(|meta| meta.launch_profile.as_ref())
                            .is_some_and(|stored| {
                                crate::daemon::role_panes::is_role(stored.profile.role)
                            });
                        if role_pane {
                            let panes = store.role_panes();
                            let session_id = state.session_id.clone();
                            let reset = ferryx_foundation::task::spawn_blocking(move || {
                                panes.turn_completed(&session_id)
                            })
                            .await;
                            match reset {
                                Ok(Ok(())) => {}
                                Ok(Err(error)) => {
                                    tracing::warn!(%error, "a role pane's completed turn was not recorded")
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "a role pane's completed turn was not recorded")
                                }
                            }
                        }
                    }
                    if state.provider_session.is_none() {
                        continue;
                    }
                    let stored = metadata
                        .read()
                        .get(&state.session_id)
                        .and_then(|meta| meta.launch_profile.as_ref())
                        .map(|stored| (stored.record.clone(), stored.profile.role));
                    let Some((record, role)) = stored else {
                        continue;
                    };
                    let store = store.clone();
                    let bound = ferryx_foundation::task::spawn_blocking(move || {
                        store.bind_state(&record, &state)?;
                        match (&state.agent, &state.provider_session) {
                            (Some(agent), Some(provider))
                                if crate::daemon::role_panes::is_role(role) =>
                            {
                                store
                                    .role_panes()
                                    .bind(&state.session_id, agent, &provider.id)
                            }
                            _ => Ok(()),
                        }
                    })
                    .await;
                    match bound {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "Failed to keep a launch profile")
                        }
                        Err(error) => tracing::warn!(%error, "Launch profile task failed"),
                    }
                }
            }
        });
    }
}

/// The refusal of a spawn whose profile cannot be honoured.
pub fn refused(message: String) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(AGENT_LAUNCH_UNSUPPORTED.into()),
        message,
    )
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match std::fs::read(path) {
        // The parse error is left out: it can quote a value from the file.
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| format!("LAUNCH_PROFILE_PARSE: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("LAUNCH_PROFILE_READ: {}: {error}", path.display())),
    }
}

/// Writes a file only the current user can read. It is restricted while still empty, then moved
/// into place.
fn write_secret(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let failed =
        |error: std::io::Error| format!("LAUNCH_PROFILE_WRITE: {}: {error}", path.display());
    let temp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let written = options.open(&temp).map_err(failed).and_then(|mut file| {
        ferryx_foundation::private_file::private_file(&temp)?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(failed)?;
        drop(file);
        std::fs::rename(&temp, path).map_err(failed)
    });
    if written.is_err() {
        if let Err(error) = std::fs::remove_file(&temp) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "Failed to remove a partial launch profile file");
            }
        }
    }
    written
}

#[cfg(test)]
#[path = "launch_profiles_tests.rs"]
mod tests;
