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
    pub label: String,
    pub plist: PathBuf,
    pub root: PathBuf,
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

    pub fn with_launchctl(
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
