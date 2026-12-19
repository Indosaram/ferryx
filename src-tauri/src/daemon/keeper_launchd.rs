//! macOS `launchd` LaunchAgent for the PTY keeper: a job independent of the daemon's own.
//!
//! The keeper owns every PTY master descriptor, so its lifetime must be independent of both the GUI
//! and the daemon. The daemon's agent ([`crate::daemon::launchd`]) cannot own it: that job's
//! `ProgramArguments` name the crash supervisor, and its `KeepAlive { SuccessfulExit = false }`
//! exists for the daemon's own deliberate `exit(0)` paths. A keeper parented by the daemon would be
//! torn down by exactly the crash it is meant to survive, so this module writes a second, separate
//! job that runs the keeper binary directly and keeps only *it* alive.
//!
//! `KeepAlive { SuccessfulExit = false }` is the right condition here too, for a different reason:
//! the keeper exits **0** on purpose when a second keeper already holds this runtime's instance
//! lock (`crates/ferryx-ptykeeper/src/main.rs`), and an unconditional `KeepAlive` would relaunch it
//! into that lock forever. An abnormal death (SIGSEGV, OOM kill, a failed bind) is the case that
//! must restart, but a restart does **not** recover what died with it: the keeper holds the PTY
//! masters, so its death (or a host reboot) ends those children and a relaunched keeper cannot
//! re-adopt them (plan, "Explicit exclusions"). The restart restores the *service* for sessions
//! created afterwards; it never restores the sessions the previous keeper owned.
//!
//! The job's `ProgramArguments` hold the keeper binary and nothing else. In particular they never
//! pass `--socket`: the keeper derives its endpoint from the runtime directory
//! (`crates/ferryx-ptykeeper/src/endpoint.rs::runtime_dir`, `$FERRYX_RUNTIME_DIR` else
//! `/tmp/ferryx-{uid}`), and the daemon's presence probe looks for
//! [`crate::daemon::crash_supervisor::KEEPER_SOCKET_NAME`] in that same directory. Freezing a path
//! into the plist would let the two disagree, and would point an isolated runtime's keeper at the
//! user's socket.
//!
//! The keeper binary lived in immutable `~/.ferryx/keeper/<version>/` generations outside the app
//! bundle. This build no longer installs one: the daemon adopts a running keeper's PTYs at startup
//! (`daemon::keeper_adopt`), and [`LaunchdKeeperJob`] then stops that keeper's job for good: it
//! deletes the plist, runs `launchctl bootout`, waits for the keeper pid to exit, and only then
//! deletes the generations. Nothing here bootstraps or kicks a job. The job rendering stays for the
//! acceptance harness that still drives a real keeper under launchd.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::daemon::launchd::{self, generation};

/// Label of the production keeper job. Distinct from [`launchd::PLIST_LABEL`]
/// (`com.ferryx.daemon`): one launchd job, one lifecycle.
pub const PLIST_LABEL: &str = "com.ferryx.ptykeeper";

/// Label of the keeper job that isolated runtimes and QA builds install. It can never collide with
/// the production label, so a fixture run cannot repoint the user's login-time keeper.
pub const QA_PLIST_LABEL: &str = "com.ferryx.qa.ptykeeper";

/// Overrides the keeper plist path, so QA/fixture runs never touch the real LaunchAgent. The
/// daemon's own override (a different variable) never redirects this job.
pub const PLIST_PATH_ENV: &str = "FERRYX_PTY_KEEPER_PLIST_PATH";

/// Overrides the keeper install root, else `$HOME/.ferryx/keeper`
/// (`crates/ferryx-ptykeeper/src/install.rs::default_install_root`).
pub const INSTALL_ROOT_ENV: &str = "FERRYX_KEEPER_DIR";

/// Why the keeper's service paths could not be resolved, or its files could not be removed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeeperServiceError {
    /// The job's plist path or log directory could not be resolved: no override and no `$HOME`.
    #[error(
        "cannot resolve the keeper service paths: neither the plist override nor HOME names a location"
    )]
    NoServicePaths,
    /// The production label was requested from a dev or isolated runtime.
    #[error(
        "refusing to name the production keeper label {label}: this is a dev or isolated runtime, \
         so the job uses the QA label instead"
    )]
    ProductionLabelRefused { label: String },
    /// The install tree exists but cannot be read.
    #[error("cannot read the keeper install tree {root}: {detail}")]
    UnreadableInstallTree { root: String, detail: String },
    /// Removing a retired keeper's plist or generation failed.
    #[error("cannot remove the retired keeper's files: {detail}")]
    Remove { detail: String },
}

/// One generation directory on disk: `<root>/<version>/ferryx-ptykeeper`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeeperGeneration {
    version: String,
    dir: PathBuf,
}

impl KeeperGeneration {
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// Everything the keeper's job needs that is not a side effect: its label, where its plist lives,
/// where its raw stdout/stderr go, and the isolation variables a QA job forwards.
///
/// Shaped like [`generation::GenerationJob`] on purpose, so a reader moving between the daemon's job
/// and the keeper's sees the same fields and the same `render` step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeeperService {
    pub label: String,
    pub plist_path: PathBuf,
    pub log_dir: PathBuf,
    /// `EnvironmentVariables` of the job: empty for the production label, the isolation variables
    /// for the QA label, so a QA keeper binds the QA runtime's socket and never the user's.
    pub environment: Vec<(String, String)>,
}

impl KeeperService {
    /// Renders this job's plist for `executable_path`, the immutable generation's binary.
    pub fn render(&self, executable_path: &Path, run_at_load: bool) -> String {
        generation::with_environment(
            generate_keeper_launchd_plist(
                &self.label,
                &executable_path.to_string_lossy(),
                &self.log_dir,
                run_at_load,
            ),
            &self.environment,
        )
    }
}

/// Which label this runtime must use: the production one, or the QA one that cannot collide with it.
///
/// Same three-signal policy as the daemon's (`launchd::agent_management_supported_for`): a debug
/// build and any `FERRYX_DATA_DIR`/`FERRYX_RUNTIME_DIR`/`FERRYX_SESSION_DIR` override mark a
/// throwaway fixture, so they get the QA label instead of the user's login-time job.
pub fn label_for(dev_runtime: bool, isolated_runtime: bool) -> &'static str {
    if launchd::agent_management_supported_for(dev_runtime, isolated_runtime) {
        PLIST_LABEL
    } else {
        QA_PLIST_LABEL
    }
}

/// Pure plist-path resolution, the same shape as [`launchd::launchd_plist_path_for`]: the override
/// is the plist path itself, otherwise `$HOME/Library/LaunchAgents/<label>.plist`. Different labels
/// therefore produce different files, so a QA install never rewrites the production one.
pub fn keeper_plist_path_for(
    label: &str,
    override_path: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(override_path) = override_path {
        let override_path = PathBuf::from(override_path);
        return (!override_path.as_os_str().is_empty()).then_some(override_path);
    }
    home.map(|home| {
        PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"))
    })
}

/// The keeper's raw stdout/stderr directory. The same private directory as the daemon's (never
/// `/tmp`, which another user can pre-create as a symlink) but with its own file names: two
/// processes must not interleave into one launchd capture file.
pub fn keeper_log_dir_for(home: Option<&OsStr>) -> Option<PathBuf> {
    launchd::launchd_log_dir_for(home)
}

/// Builds the job for `label` in this runtime, and refuses the production label where it would
/// repoint the user's own keeper.
///
/// `env` is injected rather than read so the policy is testable without mutating the process
/// environment, exactly as the daemon's supervisor facade does it.
pub fn keeper_service_with_label(
    label: &str,
    dev_runtime: bool,
    isolated_runtime: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<KeeperService, KeeperServiceError> {
    let supported = launchd::agent_management_supported_for(dev_runtime, isolated_runtime);
    if label == PLIST_LABEL && !supported {
        return Err(KeeperServiceError::ProductionLabelRefused {
            label: label.to_string(),
        });
    }
    let plist_path = keeper_plist_path_for(
        label,
        env(PLIST_PATH_ENV).as_deref(),
        env("HOME").as_deref(),
    )
    .ok_or(KeeperServiceError::NoServicePaths)?;
    let log_dir =
        keeper_log_dir_for(env("HOME").as_deref()).ok_or(KeeperServiceError::NoServicePaths)?;
    Ok(KeeperService {
        label: label.to_string(),
        plist_path,
        log_dir,
        environment: keeper_job_environment(label, env),
    })
}

/// The `EnvironmentVariables` of a keeper job.
///
/// A LaunchAgent inherits no shell environment, and the keeper finds its socket through
/// `$FERRYX_RUNTIME_DIR`; without it an isolated keeper would bind `/tmp/ferryx-<uid>/keeper.sock`
/// and fight the user's own keeper for the very socket the isolated daemon probes. So **every**
/// label but the production one forwards the isolation variables, not only [`QA_PLIST_LABEL`]: an
/// acceptance run that mints its own per-run private label must get the same protection as the QA
/// label, and a label this module does not recognise is still not the user's. The production label
/// carries no `EnvironmentVariables` at all and lets the keeper derive the endpoint.
///
/// The key list is the daemon's [`generation::QA_JOB_ENV`], so the two jobs can never forward
/// different sets.
fn keeper_job_environment(
    label: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<(String, String)> {
    if label == PLIST_LABEL {
        return Vec::new();
    }
    generation::QA_JOB_ENV
        .iter()
        .copied()
        .filter_map(|key| {
            env(key)
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.is_empty() && !value.contains(['\n', '\r']))
                .map(|value| (key.to_string(), value))
        })
        .collect()
}

/// Whether `label` names one of the shipped jobs, which no private run may take over.
///
/// The production labels are the user's own login-time jobs: `com.ferryx.daemon`
/// ([`launchd::PLIST_LABEL`]), the pre-rebrand `com.rorca.daemon`
/// ([`launchd::RORCA_PLIST_LABEL`]), and this module's [`PLIST_LABEL`]. Nothing outside a user's
/// explicit install may write, bootstrap or kick one of them; an acceptance run must mint its own
/// label instead, and this function is how it proves that before touching `launchctl`.
pub fn is_private_label(label: &str) -> bool {
    !matches!(
        label,
        PLIST_LABEL | QA_PLIST_LABEL | launchd::PLIST_LABEL | launchd::RORCA_PLIST_LABEL
    )
}

/// Which one of this runtime's labels a job may be installed under.
pub fn keeper_service_for(
    dev_runtime: bool,
    isolated_runtime: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<KeeperService, KeeperServiceError> {
    keeper_service_with_label(
        label_for(dev_runtime, isolated_runtime),
        dev_runtime,
        isolated_runtime,
        env,
    )
}

/// Renders the keeper's LaunchAgent.
///
/// `ProgramArguments` name the keeper binary of an immutable generation and nothing else: no
/// `--daemon`, no `--daemon-crash-supervisor`, and no `--socket`, because the endpoint must stay
/// derived from the runtime (`crash_supervisor::KEEPER_SOCKET_NAME`).
///
/// `RunAtLoad` starts the keeper at login. `KeepAlive { SuccessfulExit = false }` restarts it after
/// an abnormal death - the case that loses sessions - and leaves its deliberate `exit(0)` (a second
/// keeper that found the instance lock held) alone. `AbandonProcessGroup` stops launchd from
/// signalling the PTY children when the job's main process exits, and `ProcessType Interactive`
/// keeps a terminal host from being throttled like a background job. The soft descriptor limit is
/// raised because a keeper holds several descriptors per session and dying of EMFILE would strand
/// them; the process raises it again at startup against the hard ceiling.
pub fn generate_keeper_launchd_plist(
    label: &str,
    executable_path: &str,
    log_dir: &Path,
    run_at_load: bool,
) -> String {
    let stdout_path = log_dir.join("keeper.stdout.log");
    let stderr_path = log_dir.join("keeper.stderr.log");
    let run_at_load = if run_at_load { "<true/>" } else { "<false/>" };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{executable_path}</string>
    </array>
    <key>RunAtLoad</key>
    {run_at_load}
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>AbandonProcessGroup</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>4096</integer>
    </dict>
    <key>StandardOutPath</key>
    <string>{}</string>
    <key>StandardErrorPath</key>
    <string>{}</string>
</dict>
</plist>
"#,
        stdout_path.display(),
        stderr_path.display()
    )
}

/// `$FERRYX_KEEPER_DIR`, else `$HOME/.ferryx/keeper`: the rule the released keeper installer used,
/// so the daemon finds the generations an older release left behind.
pub fn default_keeper_install_root_for(
    keeper_dir: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = keeper_dir {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    let home = home.filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(".ferryx").join("keeper"))
}

/// A version directory is `<major>.<minor>.<patch>` with optional `-pre`/`+build` suffixes;
/// anything else in the install root (logs, `.partial` leftovers) is not a generation, the same
/// rule the released keeper installer used.
fn looks_like_version(name: &str) -> bool {
    let core = name.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Orders two versions by numeric components, then lexically for stability across pre-release
/// suffixes, so retired generations are listed newest first.
fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let split = |text: &str| -> (Vec<u64>, String) {
        let mut suffix = String::new();
        let mut numbers = Vec::new();
        for (index, part) in text.split(['-', '+']).enumerate() {
            if index == 0 {
                for component in part.split('.') {
                    numbers.push(component.parse::<u64>().unwrap_or(0));
                }
            } else {
                suffix.push('-');
                suffix.push_str(part);
            }
        }
        (numbers, suffix)
    };
    let (left_numbers, left_suffix) = split(left);
    let (right_numbers, right_suffix) = split(right);
    left_numbers
        .cmp(&right_numbers)
        .then_with(|| left_suffix.cmp(&right_suffix))
}

/// Every generation under `root`, newest first, as the released keeper installer listed them: directories (and symlinks to them) whose name is a version. A missing root is an
/// empty tree, not an error - a user who has never installed a keeper has no keeper job yet.
fn generations_in(root: &Path) -> Result<Vec<KeeperGeneration>, KeeperServiceError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(KeeperServiceError::UnreadableInstallTree {
                root: root.display().to_string(),
                detail: error.to_string(),
            })
        }
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| KeeperServiceError::UnreadableInstallTree {
            root: root.display().to_string(),
            detail: error.to_string(),
        })?;
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if !file_type.is_dir() && !file_type.is_symlink() {
            continue;
        }
        let version = entry.file_name().to_string_lossy().into_owned();
        if !looks_like_version(&version) {
            continue;
        }
        found.push(KeeperGeneration {
            version,
            dir: entry.path(),
        });
    }
    found.sort_by(|left, right| compare_versions(&right.version, &left.version));
    Ok(found)
}

/// Deletes every keeper generation under `root`, newest first, and returns their versions.
///
/// Call only once the keeper process is gone, so no generation here can still be running. Entries
/// that are not generations (logs, lock files) are left alone.
pub fn remove_generations(root: &Path) -> Result<Vec<String>, KeeperServiceError> {
    let mut removed = Vec::new();
    for generation in generations_in(root)? {
        let path = generation.dir();
        let gone = if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            fs::remove_file(path)
        } else {
            fs::remove_dir_all(path)
        };
        gone.map_err(|error| KeeperServiceError::Remove {
            detail: format!("cannot remove generation {}: {error}", path.display()),
        })?;
        removed.push(generation.version);
    }
    Ok(removed)
}

/// How long a booted-out keeper may take to exit. It has no SIGTERM handler, so it dies on the
/// signal itself; this only bounds a process the kernel is slow to tear down.
const KEEPER_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The keeper's launchd job, as [`crate::daemon::keeper_adopt::adopt_and_retire`] stops it: the
/// plist is deleted first so nothing loads it at the next login, then `launchctl bootout` stops the
/// job so `KeepAlive` cannot relaunch it. A bootout that fails puts the plist back.
pub struct LaunchdKeeperJob {
    label: String,
    plist: PathBuf,
    root: PathBuf,
    uid: u32,
    launchctl: Box<dyn generation::Launchctl + Send + Sync>,
    saved_plist: std::sync::Mutex<Option<Vec<u8>>>,
}

impl LaunchdKeeperJob {
    /// The production keeper job, or `None` for a dev or isolated runtime: only a production daemon
    /// may stop a keeper, and it only ever addresses [`PLIST_LABEL`]. A QA or private label is never
    /// stopped here, so a fixture's keeper keeps its sessions and is attached as before.
    pub fn for_runtime(
        dev_runtime: bool,
        isolated_runtime: bool,
        env: &dyn Fn(&str) -> Option<OsString>,
    ) -> Option<Self> {
        if dev_runtime || isolated_runtime {
            return None;
        }
        let service = keeper_service_for(false, false, env).ok()?;
        let root = default_keeper_install_root_for(
            env(INSTALL_ROOT_ENV).as_deref(),
            env("HOME").as_deref(),
        )?;
        Some(Self::new(PLIST_LABEL.to_string(), service.plist_path, root))
    }

    /// The job `label`, defined by `plist`, with generations under `root`.
    pub fn new(label: String, plist: PathBuf, root: PathBuf) -> Self {
        Self::with_launchctl(label, plist, root, Box::new(generation::SystemLaunchctl))
    }

    pub(crate) fn with_launchctl(
        label: String,
        plist: PathBuf,
        root: PathBuf,
        launchctl: Box<dyn generation::Launchctl + Send + Sync>,
    ) -> Self {
        Self {
            label,
            plist,
            root,
            // SAFETY: `getuid` takes no arguments and cannot fail.
            uid: unsafe { libc::getuid() },
            launchctl,
            saved_plist: std::sync::Mutex::new(None),
        }
    }

    fn put_plist_back(&self) -> Result<(), String> {
        let saved = self
            .saved_plist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match saved {
            Some(bytes) => fs::write(&self.plist, bytes)
                .map_err(|error| format!("cannot restore {}: {error}", self.plist.display())),
            None => Ok(()),
        }
    }
}

impl crate::daemon::keeper_adopt::KeeperRetirement for LaunchdKeeperJob {
    fn job_pid(&self) -> Result<Option<u32>, String> {
        match generation::print_job(self.launchctl.as_ref(), self.uid, &self.label) {
            generation::JobState::Running { pid } => Ok(Some(pid)),
            generation::JobState::NotRegistered | generation::JobState::RegisteredIdle => Ok(None),
            generation::JobState::Unverifiable { detail } => Err(detail),
        }
    }

    fn stop(&self) -> Result<(), String> {
        match fs::read(&self.plist) {
            Ok(bytes) => {
                *self
                    .saved_plist
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bytes);
                fs::remove_file(&self.plist)
                    .map_err(|error| format!("cannot remove {}: {error}", self.plist.display()))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot read {}: {error}", self.plist.display())),
        }
        let target = format!("gui/{}/{}", self.uid, self.label);
        let refusal = match self.launchctl.run(&["bootout", target.as_str()]) {
            Ok(output) if output.success => return Ok(()),
            Ok(output) => format!("launchctl bootout {target}: {}", output.stderr.trim()),
            Err(error) => format!("launchctl bootout {target} could not run: {error}"),
        };
        // A bootout can report an error for a job it did remove; only a job that is still loaded
        // counts as a failure.
        if generation::print_job(self.launchctl.as_ref(), self.uid, &self.label)
            == generation::JobState::NotRegistered
        {
            return Ok(());
        }
        match self.put_plist_back() {
            Ok(()) => Err(refusal),
            Err(restore) => Err(format!("{refusal}; {restore}")),
        }
    }

    fn wait_gone(&self, pid: u32) -> io::Result<bool> {
        wait_for_exit(pid, KEEPER_EXIT_WAIT)
    }

    fn remove_generations(&self) -> Result<Vec<String>, String> {
        remove_generations(&self.root).map_err(|error| error.to_string())
    }
}

/// Waits for `pid` to exit, on the kernel's `EVFILT_PROC`/`NOTE_EXIT` event, for at most
/// `budget`. `Ok(true)` once the process is gone, including when it was gone before the call;
/// `Ok(false)` when `budget` ran out; `Err` when the exit cannot be awaited (a pid outside
/// `pid_t`, no kqueue, a registration or wait failure other than ESRCH or EINTR).
pub fn wait_for_exit(pid: u32, budget: std::time::Duration) -> io::Result<bool> {
    let ident = libc::pid_t::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pid does not fit pid_t"))?;
    // SAFETY: `kqueue` takes no arguments; the descriptor is owned and closed below.
    let queue = unsafe { libc::kqueue() };
    if queue < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `queue` was just returned by `kqueue` and nothing else owns it.
    let queue = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(queue) };
    let raw = std::os::fd::AsRawFd::as_raw_fd(&queue);
    // SAFETY: an all-zero `kevent` is a valid value; the fields that matter are set below.
    let mut change: libc::kevent = unsafe { std::mem::zeroed() };
    change.ident = ident as libc::uintptr_t;
    change.filter = libc::EVFILT_PROC;
    change.flags = libc::EV_ADD | libc::EV_ONESHOT;
    change.fflags = libc::NOTE_EXIT;
    // SAFETY: one valid change, no events requested, a valid queue descriptor.
    let registered =
        unsafe { libc::kevent(raw, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    if registered < 0 {
        // ESRCH: the pid no longer names a process, which is the state being waited for.
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(true),
            _ => Err(error),
        };
    }
    let timeout = libc::timespec {
        tv_sec: budget.as_secs() as libc::time_t,
        tv_nsec: budget.subsec_nanos() as libc::c_long,
    };
    // SAFETY: an all-zero `kevent` is a valid output buffer.
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: room for one event, a valid timeout and a valid queue descriptor.
        let ready = unsafe { libc::kevent(raw, std::ptr::null(), 0, &mut event, 1, &timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready > 0 && event.flags & libc::EV_ERROR != 0 {
            return Err(io::Error::from_raw_os_error(event.data as i32));
        }
        return Ok(ready > 0 && event.fflags & libc::NOTE_EXIT != 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let owned: Vec<(String, OsString)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), OsString::from(*value)))
            .collect();
        move |key| {
            owned
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        }
    }

    /// The strings launchd would hand the job as argv[0..], read out of the rendered plist.
    fn program_arguments(plist: &str) -> Vec<String> {
        let start = plist
            .find("<key>ProgramArguments</key>")
            .expect("a plist always has ProgramArguments");
        let rest = &plist[start..];
        let open = rest.find("<array>").expect("an array") + "<array>".len();
        let close = rest.find("</array>").expect("a closed array");
        rest[open..close]
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("<string>")
                    .and_then(|line| line.strip_suffix("</string>"))
                    .map(str::to_owned)
            })
            .collect()
    }

    /// The `StandardOutPath`/`StandardErrorPath` values of a plist.
    fn standard_paths(plist: &str) -> Vec<String> {
        ["StandardOutPath", "StandardErrorPath"]
            .iter()
            .map(|key| {
                let marker = format!("<key>{key}</key>\n    <string>");
                let start = plist.find(&marker).unwrap_or_else(|| panic!("{key}")) + marker.len();
                let end = start + plist[start..].find("</string>").expect("a closed string");
                plist[start..end].to_string()
            })
            .collect()
    }

    fn plant(root: &Path, version: &str, body: &[u8]) -> PathBuf {
        let dir = root.join(version);
        fs::create_dir_all(&dir).expect("create generation");
        let binary = dir.join("ferryx-ptykeeper");
        fs::write(&binary, body).expect("write binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("executable");
        }
        binary
    }

    #[test]
    fn the_keeper_job_runs_the_keeper_binary_and_never_the_supervisor() {
        let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
        let executable = "/Users/someone/.ferryx/keeper/0.4.0/ferryx-ptykeeper";
        let plist = generate_keeper_launchd_plist(PLIST_LABEL, executable, log_dir, true);

        assert_eq!(program_arguments(&plist), vec![executable.to_string()]);
        assert!(
            plist.contains(executable),
            "the generation's binary is the program"
        );
        assert!(!plist.contains("--daemon-crash-supervisor"));
        assert!(
            !plist.contains("--daemon"),
            "the daemon is never the keeper's program"
        );
        assert!(
            !plist.contains("--socket"),
            "the endpoint stays derived from the runtime, never frozen into argv"
        );
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains(
            "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>"
        ));
        assert!(plist.contains("<key>AbandonProcessGroup</key>\n    <true/>"));
        assert!(plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
        assert!(plist.contains("<key>NumberOfFiles</key>\n        <integer>4096</integer>"));
        assert!(plist.contains(&format!("<string>{PLIST_LABEL}</string>")));

        let disabled = generate_keeper_launchd_plist(PLIST_LABEL, executable, log_dir, false);
        assert!(disabled.contains("<key>RunAtLoad</key>\n    <false/>"));
        assert_eq!(program_arguments(&disabled), program_arguments(&plist));
    }

    #[test]
    fn the_qa_label_and_plist_path_differ_from_the_production_ones() {
        assert_eq!(label_for(false, false), PLIST_LABEL);
        assert_eq!(label_for(true, false), QA_PLIST_LABEL);
        assert_eq!(label_for(false, true), QA_PLIST_LABEL);
        assert_ne!(QA_PLIST_LABEL, PLIST_LABEL);
        assert_ne!(QA_PLIST_LABEL, launchd::PLIST_LABEL);
        assert_ne!(PLIST_LABEL, launchd::PLIST_LABEL, "one job, one label");
        assert_ne!(
            PLIST_PATH_ENV,
            launchd::PLIST_PATH_ENV,
            "one override, one plist"
        );

        let home = OsStr::new("/Users/someone");
        let production = keeper_plist_path_for(PLIST_LABEL, None, Some(home)).expect("production");
        let qa = keeper_plist_path_for(QA_PLIST_LABEL, None, Some(home)).expect("qa");
        assert_eq!(
            production,
            PathBuf::from("/Users/someone/Library/LaunchAgents/com.ferryx.ptykeeper.plist")
        );
        assert_eq!(
            qa,
            PathBuf::from("/Users/someone/Library/LaunchAgents/com.ferryx.qa.ptykeeper.plist")
        );
        assert_ne!(production, qa);
        assert_eq!(
            keeper_plist_path_for(
                PLIST_LABEL,
                Some(OsStr::new("/tmp/fixture/keeper.plist")),
                Some(home)
            ),
            Some(PathBuf::from("/tmp/fixture/keeper.plist"))
        );
        assert_eq!(keeper_plist_path_for(PLIST_LABEL, None, None), None);
    }

    #[test]
    fn the_keeper_logs_are_distinct_from_the_daemons() {
        let log_dir = Path::new("/Users/someone/Library/Logs/Ferryx");
        let daemon = launchd::generate_launchd_plist(
            launchd::PLIST_LABEL,
            "/Applications/Ferryx.app/Contents/MacOS/ferryx",
            log_dir,
            true,
        );
        let keeper = generate_keeper_launchd_plist(
            PLIST_LABEL,
            "/Users/someone/.ferryx/keeper/0.4.0/ferryx-ptykeeper",
            log_dir,
            true,
        );
        let daemon_paths = standard_paths(&daemon);
        let keeper_paths = standard_paths(&keeper);

        assert!(
            keeper_paths.iter().all(|path| path.contains("keeper.")),
            "{keeper_paths:?}"
        );
        assert!(
            keeper_paths.iter().all(|path| !path.contains("daemon.")),
            "a keeper must never write into the daemon's capture file: {keeper_paths:?}"
        );
        for path in &keeper_paths {
            assert!(
                !daemon_paths.contains(path),
                "{path} is shared with the daemon"
            );
        }
        assert_ne!(keeper_paths, daemon_paths);
    }

    #[test]
    fn an_isolated_runtime_refuses_to_install_the_production_label() {
        let env = env_of(&[("HOME", "/Users/someone")]);

        for (dev, isolated) in [(true, false), (false, true), (true, true)] {
            let refused = keeper_service_with_label(PLIST_LABEL, dev, isolated, &env)
                .expect_err("an isolated runtime must not install the production label");
            assert_eq!(
                refused,
                KeeperServiceError::ProductionLabelRefused {
                    label: PLIST_LABEL.to_string()
                }
            );

            let service =
                keeper_service_for(dev, isolated, &env).expect("the QA job is installable");
            assert_eq!(service.label, QA_PLIST_LABEL);
            assert_eq!(
                service.plist_path.file_name().unwrap().to_str().unwrap(),
                format!("{QA_PLIST_LABEL}.plist")
            );
        }

        let production = keeper_service_with_label(PLIST_LABEL, false, false, &env)
            .expect("a real runtime installs the production label");
        assert_eq!(production.label, PLIST_LABEL);
        assert!(
            production.environment.is_empty(),
            "a production job forwards no environment"
        );
    }

    #[test]
    fn a_qa_job_forwards_the_isolation_environment_and_a_production_job_does_not() {
        let env = env_of(&[
            ("HOME", "/Users/someone"),
            ("FERRYX_RUNTIME_DIR", "/tmp/ferryx-qa"),
            ("FERRYX_DAEMON_SUPERVISOR_NAME", "com.ferryx.qa"),
        ]);
        let qa = keeper_service_for(false, true, &env).expect("qa job");
        assert_eq!(
            qa.environment,
            vec![
                (
                    "FERRYX_RUNTIME_DIR".to_string(),
                    "/tmp/ferryx-qa".to_string()
                ),
                (
                    crate::daemon::supervisor::SUPERVISOR_NAME_ENV.to_string(),
                    "com.ferryx.qa".to_string()
                ),
            ],
            "a QA job forwards its isolation variables in fixed order"
        );
        let plist = qa.render(
            Path::new("/Users/someone/.ferryx/keeper/0.4.0/ferryx-ptykeeper"),
            true,
        );
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("<string>/tmp/ferryx-qa</string>"));
        assert_eq!(
            program_arguments(&plist),
            vec!["/Users/someone/.ferryx/keeper/0.4.0/ferryx-ptykeeper".to_string()],
            "the environment never becomes an argument"
        );
        assert!(!plist.contains("--daemon-crash-supervisor"));
    }

    /// A label this module has never seen - an acceptance run's own `com.ferryx.qa.<run>` - must
    /// forward the isolation environment exactly as the QA label does. Without it the job's keeper
    /// binds the user's `/tmp/ferryx-<uid>/keeper.sock`, which is the real incident this rule
    /// prevents; a per-run label must therefore not fall into the production branch.
    #[test]
    fn a_private_label_forwards_the_isolation_environment_like_the_qa_label() {
        let env = env_of(&[
            ("HOME", "/Users/someone"),
            ("FERRYX_RUNTIME_DIR", "/tmp/fx-run/runtime"),
            ("FERRYX_DATA_DIR", "/tmp/fx-run/data"),
        ]);
        let private =
            keeper_service_with_label("com.ferryx.qa.supervisor-abc123", true, true, &env)
                .expect("a private label is usable in an isolated runtime");
        assert!(
            is_private_label(&private.label),
            "{} must be private",
            private.label
        );
        assert_eq!(
            private.environment,
            vec![
                (
                    "FERRYX_DATA_DIR".to_string(),
                    "/tmp/fx-run/data".to_string()
                ),
                (
                    "FERRYX_RUNTIME_DIR".to_string(),
                    "/tmp/fx-run/runtime".to_string()
                ),
            ],
            "a private label forwards the same keys, in the same fixed order"
        );

        for shipped in [
            PLIST_LABEL,
            QA_PLIST_LABEL,
            launchd::PLIST_LABEL,
            launchd::RORCA_PLIST_LABEL,
        ] {
            assert!(
                !is_private_label(shipped),
                "{shipped} is a shipped job, never a private run's"
            );
        }
    }

    #[test]
    fn the_install_root_matches_the_installers_rule() {
        assert_eq!(
            default_keeper_install_root_for(None, Some(OsStr::new("/Users/someone"))),
            Some(PathBuf::from("/Users/someone/.ferryx/keeper"))
        );
        assert_eq!(
            default_keeper_install_root_for(
                Some(OsStr::new("/qa/keeper")),
                Some(OsStr::new("/Users/someone"))
            ),
            Some(PathBuf::from("/qa/keeper")),
            "the explicit root wins"
        );
        assert_eq!(
            default_keeper_install_root_for(Some(OsStr::new("")), None),
            None,
            "an empty root is unset, never the filesystem root"
        );
    }

    #[test]
    fn a_retired_keepers_generations_are_deleted_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper");
        plant(&root, "2026.1101.1", b"old");
        plant(&root, "2026.1201.1", b"new");
        fs::write(root.join(".keeper-install.lock"), "").unwrap();
        fs::create_dir_all(root.join("logs")).unwrap();

        let removed = remove_generations(&root).expect("remove the retired keeper");

        assert_eq!(removed, vec!["2026.1201.1", "2026.1101.1"]);
        assert!(!root.join("2026.1101.1").exists() && !root.join("2026.1201.1").exists());
        assert!(
            root.join(".keeper-install.lock").exists() && root.join("logs").is_dir(),
            "entries that are not generations are left alone"
        );
        assert!(
            remove_generations(&root).unwrap().is_empty(),
            "a second pass is a no-op"
        );
    }

    /// A scripted `launchctl`: `print` answers from `prints` in order, `bootout` answers `bootout`.
    struct ScriptedLaunchctl {
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        prints: std::sync::Mutex<Vec<generation::LaunchctlOutput>>,
        bootout: bool,
    }

    impl generation::Launchctl for ScriptedLaunchctl {
        fn run(&self, args: &[&str]) -> io::Result<generation::LaunchctlOutput> {
            self.calls.lock().unwrap().push(args.join(" "));
            if args[0] == "print" {
                let mut prints = self.prints.lock().unwrap();
                return Ok(if prints.is_empty() {
                    generation::LaunchctlOutput {
                        success: false,
                        stdout: String::new(),
                        stderr: "Could not find service".into(),
                    }
                } else {
                    prints.remove(0)
                });
            }
            Ok(generation::LaunchctlOutput {
                success: self.bootout,
                stdout: String::new(),
                stderr: if self.bootout {
                    String::new()
                } else {
                    "Operation not permitted".into()
                },
            })
        }
    }

    fn running(pid: u32) -> generation::LaunchctlOutput {
        generation::LaunchctlOutput {
            success: true,
            stdout: format!("state = running\n\tpid = {pid}\n"),
            stderr: String::new(),
        }
    }

    fn scripted_job(
        dir: &Path,
        prints: Vec<generation::LaunchctlOutput>,
        bootout: bool,
    ) -> (
        LaunchdKeeperJob,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        PathBuf,
    ) {
        let plist = dir.join(format!("{PLIST_LABEL}.plist"));
        fs::write(&plist, "<plist/>").unwrap();
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let job = LaunchdKeeperJob::with_launchctl(
            PLIST_LABEL.into(),
            plist.clone(),
            dir.join("keeper"),
            Box::new(ScriptedLaunchctl {
                calls: std::sync::Arc::clone(&calls),
                prints: std::sync::Mutex::new(prints),
                bootout,
            }),
        );
        (job, calls, plist)
    }

    #[test]
    fn stopping_the_job_deletes_the_plist_before_the_bootout() {
        use crate::daemon::keeper_adopt::KeeperRetirement as _;
        let dir = tempfile::tempdir().unwrap();
        let (job, calls, plist) = scripted_job(dir.path(), vec![running(4321)], true);
        assert_eq!(job.job_pid(), Ok(Some(4321)));
        job.stop().expect("the bootout succeeds");
        assert!(!plist.exists(), "the plist is gone");
        let uid = unsafe { libc::getuid() };
        assert_eq!(
            calls.lock().unwrap().last().map(String::as_str),
            Some(format!("bootout gui/{uid}/{PLIST_LABEL}").as_str())
        );
    }

    #[test]
    fn a_refused_bootout_of_a_loaded_job_puts_the_plist_back() {
        use crate::daemon::keeper_adopt::KeeperRetirement as _;
        let dir = tempfile::tempdir().unwrap();
        let (job, _calls, plist) = scripted_job(dir.path(), vec![running(4321)], false);
        let error = job.stop().expect_err("the job is still loaded");
        assert!(error.contains("Operation not permitted"), "{error}");
        assert_eq!(fs::read_to_string(&plist).unwrap(), "<plist/>");
    }

    #[test]
    fn only_a_production_runtime_stops_a_keeper_and_only_the_production_label() {
        let env = env_of(&[
            ("HOME", "/Users/someone"),
            (PLIST_PATH_ENV, "/qa/k.plist"),
            (INSTALL_ROOT_ENV, "/qa/keeper"),
        ]);
        for (dev, isolated) in [(true, false), (false, true), (true, true)] {
            assert!(LaunchdKeeperJob::for_runtime(dev, isolated, &env).is_none());
        }
        let job =
            LaunchdKeeperJob::for_runtime(false, false, &env_of(&[("HOME", "/Users/someone")]))
                .expect("a production runtime");
        assert_eq!(job.label, PLIST_LABEL);
        assert_eq!(
            job.plist,
            PathBuf::from(format!(
                "/Users/someone/Library/LaunchAgents/{PLIST_LABEL}.plist"
            ))
        );
        assert_eq!(job.root, PathBuf::from("/Users/someone/.ferryx/keeper"));
    }

    #[test]
    fn an_exited_pid_is_reported_gone_by_its_exit_event() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(
            !wait_for_exit(pid, std::time::Duration::from_millis(50)).unwrap(),
            "still running"
        );
        child.kill().unwrap();
        assert!(
            wait_for_exit(pid, std::time::Duration::from_secs(10)).unwrap(),
            "the exit is an event"
        );
        child.wait().unwrap();
        assert!(
            wait_for_exit(pid, std::time::Duration::from_millis(1)).unwrap(),
            "a reaped pid is gone"
        );
    }

    #[test]
    fn a_pid_outside_pid_t_cannot_be_awaited() {
        let error = wait_for_exit(u32::MAX, std::time::Duration::from_millis(1)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
