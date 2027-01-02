use crate::output_hub::TerminalOutputHub;
#[cfg(unix)]
use crate::session::PtySessionExport;
#[cfg(unix)]
use crate::session::PtySessionSnapshot;
use crate::{
    session::{ChildExitWatch, PtySessionConfig},
    ClosePurpose, PtyError, PtySession, PtySessionState, TerminalSignal,
};
use parking_lot::{Mutex, RwLock};
use portable_pty::{native_pty_system, CommandBuilder, PtySize, PtySystem};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use uuid::Uuid;

/// The lifecycle poll for a child whose exit has no OS event (a Linux kernel without `pidfd_open`).
/// Every other exit wakes the watcher by event, so an idle daemon runs no lifecycle timer.
pub const EXIT_FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// The OS can report an exit a moment before the status is collectable (Darwin posts `NOTE_EXIT`
/// while the process is exiting): the reap is retried at this interval for at most the window.
const EXIT_REAP_RETRY_INTERVAL: Duration = Duration::from_millis(5);
const EXIT_REAP_RETRY_WINDOW: Duration = Duration::from_millis(500);
const READER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// The bounded wait a handover export applies for the reader to reach its park. Only a reader that
/// has been woken and scheduled can satisfy it, so the bound is generous enough for a loaded host;
/// the park itself is immediate once the reader runs, because `pause_reader` wakes its `poll` rather
/// than waiting for the child to print something. Missing it means a read is still in flight and the
/// export refuses rather than let that read consume output the successor owns.
const EXPORT_READER_PARK_TIMEOUT: Duration = Duration::from_secs(2);
/// How many bounded reader waits one close can apply: stage 1, which lets the stream end the reader,
/// the stage-2 cancellation fallback, and the bounded join that follows them.
const READER_WAIT_STAGES: u32 = 3;
/// The poll a bounded REAP falls back to when the child's exit has no OS event; `close_fence_for`
/// keeps one per reap it covers as headroom.
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Headroom `close_fence_for` keeps per bounded READER wait it covers.
const READER_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// The bounded wait the close applies to the master release it hands to the blocking pool. The pool
/// is a thread budget rather than a duration bound, so the release needs a bound of its own to be
/// observable at all.
const MASTER_RELEASE_TIMEOUT: Duration = READER_SHUTDOWN_TIMEOUT;
const TERM_GRACE_TIMEOUT: Duration = Duration::from_secs(1);
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(1);
/// Scheduling allowance on top of the close's own bounds. The phase deadlines and poll overshoots
/// summed in [`close_fence_for`] are what a close spends when its wake-ups land on time; on a
/// loaded host each of them can land late, and a fence that stops at the exact sum reports a
/// timeout for a close that does complete. The fence exists only so a waiter never hangs on a close
/// that cannot finish, so the allowance costs nothing on the path where the close completes.
const CLOSE_FENCE_SCHEDULING_SLACK: Duration = Duration::from_secs(5);

/// The worst case ONE close can spend before it leaves the registry, for the TERM grace that close
/// was invoked with: the grace phase itself, the KILL+reap phase, the observed master release, the
/// bounded reader waits, and the poll quantization those waits add to their own deadlines.
///
/// The concurrent-close fence must never be shorter than the close it waits on, or a second close
/// reports a timeout for a close that does happen. The grace phase is a CALLER PARAMETER and not a
/// module property - `close_session` passes `TERM_GRACE_TIMEOUT`, the machine close path passes 5 s -
/// so the bound is a function of the grace rather than a constant derived from the default one: a
/// constant would describe one path and be short by the difference on every other.
///
/// The phase deadlines alone are still not an upper bound: a bounded wait that hits its deadline
/// still has to be scheduled and take one last look before it returns, and one close applies four
/// such waits: the two bounded reaps (`poll_reap_bounded`, the TERM grace phase and the KILL
/// escalation), which wake on the child's exit event and fall back to `REAP_POLL_INTERVAL` only
/// where the exit has no event, and the two bounded reader waits (`await_reader_finished`, the stream
/// stage and the cancellation stage). One `REAP_POLL_INTERVAL` / `READER_WAIT_POLL_INTERVAL` is kept
/// as headroom per wait the sum above covers, because a fence that stops at the deadlines expires
/// before a close that spends its whole bound can leave the registry. The master release and the
/// reader join are `timeout`s over a handle, which wake on their own deadline.
///
/// What this cannot bound is work the CALLER owns: `authorize` runs on the close path but is not
/// one of the close's phases, so a caller whose closure is slow can still outlast the fence. That is
/// a property of the caller, not something this bound can derive.
fn close_fence_for(grace: Duration) -> Duration {
    grace
        + KILL_REAP_TIMEOUT
        + MASTER_RELEASE_TIMEOUT
        + READER_SHUTDOWN_TIMEOUT * READER_WAIT_STAGES
        + REAP_POLL_INTERVAL * 2
        + READER_WAIT_POLL_INTERVAL * 2
        + CLOSE_FENCE_SCHEDULING_SLACK
}

/// Runs one durable admission write without stalling an async worker.
///
/// A reserve, a bind and an abandon each append a frame and `fsync` it, and this spawn path is
/// reached from an async handler, so running one directly would block a Tokio worker for the
/// length of a disk sync. On the multi-thread runtime the executor is told to hand that worker off
/// first; on a current-thread runtime there is no other worker to hand off to, so the write runs
/// inline rather than panicking. The production spawn path already runs inside `run_blocking`, so
/// there it is a plain call either way.
///
/// This bounds the executor stall to one append, not the whole spawn: making the spawn fully async
/// is the caller's shape (`session_service`), not this one.
fn run_admission_io<T>(operation: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        return tokio::task::block_in_place(operation);
    }
    operation()
}

/// Decides a UTF-8 `LANG` override for PTY children whose inherited environment selects
/// no character-type locale at all (e.g. a launchd-spawned GUI daemon without LANG).
/// Returns `None` when the child already receives an explicit locale via `LC_ALL`,
/// `LC_CTYPE`, or a non-empty `LANG`; explicit settings are never overridden.
pub fn utf8_locale_override<E>(get_env: E) -> Option<(&'static str, &'static str)>
where
    E: Fn(&'static str) -> Option<std::ffi::OsString>,
{
    utf8_locale_override_for(get_env, cfg!(target_os = "windows"))
}

/// Windows console encoding is governed by the console code page, not by `LANG`/`LC_*`: ConPTY
/// shells (cmd.exe, PowerShell, pwsh) ignore these variables entirely, so an override written
/// into a Windows pane would be dead logic. The platform decision is a parameter so it stays
/// testable from every host.
fn utf8_locale_override_for<E>(get_env: E, is_windows: bool) -> Option<(&'static str, &'static str)>
where
    E: Fn(&'static str) -> Option<std::ffi::OsString>,
{
    if is_windows {
        return None;
    }
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if get_env(key).map(|v| !v.is_empty()).unwrap_or(false) {
            return None;
        }
    }
    let locale = if cfg!(target_os = "macos") {
        "en_US.UTF-8"
    } else {
        "C.UTF-8"
    };
    Some(("LANG", locale))
}

/// Rendezvous and capability for one pane. The capability is an identity token, not a secret:
/// its theft only impersonates this session, and it grants no vault value by itself.
#[derive(Clone, Debug)]
pub struct VaultSessionEnv {
    pub socket: PathBuf,
    pub token: String,
    pub principal: String,
}

/// Broker-side variables a pane must never learn: the broker's home and the QA presence script.
const BROKER_ONLY_ENV: [&str; 2] = ["FERRYX_VAULT_HOME", "FERRYX_VAULT_QA_PRESENCE_SCRIPT"];

/// `KEYFERRYX_` prefix test; env names are case-insensitive on Windows, so the prefix is too.
fn is_keyferryx_env_name(name: &std::ffi::OsStr) -> bool {
    const PREFIX: &[u8] = b"KEYFERRYX_";
    let bytes = name.as_encoded_bytes();
    bytes.len() >= PREFIX.len()
        && if cfg!(windows) {
            bytes[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
        } else {
            &bytes[..PREFIX.len()] == PREFIX
        }
}

/// Exports only the two broker rendezvous variables. Both are written or neither is: exporting a
/// capability without its socket (or the reverse) would make an agent look configured while it
/// cannot connect. No secret value or lease token is ever placed here.
///
/// Every other `KEYFERRYX_*` variable (e.g. the daemon's `KEYFERRYX_ALLOW_FILE_IDENTITY`) and the
/// broker-only `FERRYX_VAULT_*` variables are removed on both branches, so nothing from the
/// daemon's environment reaches the pane beyond the rendezvous pair.
pub fn apply_vault_env(cmd: &mut CommandBuilder, vault_env: Option<&VaultSessionEnv>) {
    // The builder's own view covers names it inherited at construction plus any set since;
    // the process env covers inherited names `iter_full_env_as_str` skips as non-UTF-8.
    let inherited: Vec<std::ffi::OsString> = cmd
        .iter_full_env_as_str()
        .map(|(key, _)| std::ffi::OsString::from(key))
        .chain(std::env::vars_os().map(|(key, _)| key))
        .filter(|key| is_keyferryx_env_name(key))
        .collect();
    for key in inherited {
        cmd.env_remove(key);
    }
    for key in BROKER_ONLY_ENV {
        cmd.env_remove(key);
    }
    let Some(env) = vault_env else {
        return;
    };
    cmd.env("KEYFERRYX_SOCKET", &env.socket);
    cmd.env("KEYFERRYX_SESSION_TOKEN", &env.token);
}

/// The environment of a pane started with a launch profile: its own variables (for a profile's
/// values, the `<NAME>_FILE` paths of their private files), and without vault access none of
/// the broker variables the daemon's environment may carry. `Err` (a refusal to start the pane,
/// with its reason) when a pane without vault access cannot be given its mark (see
/// [`mark_vault_off`]); `reaper_record` is where a pane reaper records itself (Linux).
pub fn apply_profile_env(
    cmd: &mut CommandBuilder,
    vault: bool,
    env: &std::collections::BTreeMap<String, String>,
    reaper_record: Option<&Path>,
) -> Result<(), String> {
    if !vault {
        let inherited: Vec<std::ffi::OsString> = cmd
            .iter_full_env_as_str()
            .map(|(key, _)| std::ffi::OsString::from(key))
            .chain(std::env::vars_os().map(|(key, _)| key))
            .filter(|key| {
                let upper = key.to_string_lossy().to_ascii_uppercase();
                upper.starts_with("FERRYX_VAULT_") || upper.starts_with("KEYFERRYX_")
            })
            .collect();
        for key in inherited {
            cmd.env_remove(key);
        }
        mark_vault_off(cmd, reaper_record)?;
    }
    for (key, value) in env {
        cmd.env(key, value);
    }
    Ok(())
}

/// The variables of the daemon's own environment a pane that runs for someone other than the owner
/// still gets: where programs and temporary files are, the locale, and on Windows the system's own
/// folders. Everything else of the owner's stays out (his ssh agent, git and GitHub credentials,
/// API keys, cloud and session bus access, display); what the pane needs beyond this the daemon
/// and the hub set on it themselves. `XDG_RUNTIME_DIR` stays out on purpose: it is where the owner's
/// ssh and gpg agents, keyring and session bus listen. Provider API keys stay out too: a pane's
/// login comes from its private agent folder (`hub_runtime::agent_login`).
const NEUTRAL_OWNER_ENV: &[&str] = &[
    "PATH",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "TMP",
    "TEMP",
    "SHELL",
    "USER",
    "LOGNAME",
    "USERNAME",
    // Reach this daemon's own socket (never the host's default daemon when isolated), so vault-off
    // barring applies to the pane here.
    "FERRYX_RUNTIME_DIR",
    // The terminal the pane is: the daemon sets `TERM` itself only when its own is missing or
    // `dumb`, so a kept one must survive, with where its description is found.
    "TERM",
    "TERMINFO",
    "TERMINFO_DIRS",
    // How this computer reaches the network: its proxy and the certificates it trusts. Without
    // them an agent behind a proxy or a TLS-inspecting firewall cannot reach its provider.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    // Windows: the system's folders and what every process expects to find.
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PROGRAMDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "ALLUSERSPROFILE",
    "PUBLIC",
    "COMPUTERNAME",
    "USERDOMAIN",
];

/// Keeps a pane that runs for someone other than the owner (`HubPaneEnv::private_agent` or
/// `isolated`) from inheriting the owner's credentials through the daemon's environment: of the
/// variables the daemon itself was started with, only [`NEUTRAL_OWNER_ENV`] and `LC_*` are passed
/// on. Variables the daemon or the hub set on `cmd` stay.
pub fn keep_only_neutral_owner_env(cmd: &mut CommandBuilder) {
    cmd.retain_base_env(|key| is_neutral_owner_env(&key.to_string_lossy()));
}

/// Whether the daemon's variable `key` is one [`keep_only_neutral_owner_env`] passes on (any
/// case: proxies are often lowercase).
fn is_neutral_owner_env(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key.starts_with("LC_") || NEUTRAL_OWNER_ENV.contains(&key.as_str())
}

/// The name every vault-off pane's cgroup starts with (Linux). A process in such a cgroup, or below
/// one, came from a vault-off pane: the pane child joined it before its program ran, and its
/// descendants stay in it across `setsid`, a new terminal and reparenting.
pub const VAULT_OFF_CGROUP_PREFIX: &str = "ferryx-vault-off-";

/// Gives a vault-off pane a mark its descendants keep after they leave the pane, so the daemon can
/// prove later that a process came from it: Windows already places every pane child in a job of
/// its own (`daemon::supervisor_peer_win`); macOS runs it under the [`vault_off_seatbelt`] profile;
/// Linux places it in a cgroup of its own below the daemon's, or, where the daemon may not create
/// one (no cgroup v2, or a tree it may not write: WSL without systemd, containers, a daemon started
/// in a root-owned login scope), runs it below a pane reaper that lives as long as any of its
/// descendants (`pane_reaper`). The systemd user unit delegates its cgroup (`Delegate=yes`), so a
/// resource drop-in cannot take the cgroup away. Refused only when neither can be had. Blocking
/// (Linux creates a directory).
fn mark_vault_off(cmd: &mut CommandBuilder, reaper_record: Option<&Path>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if !vault_off_seatbelt::available() {
            return Err(VAULT_OFF_UNMARKABLE_REASON.to_string());
        }
        cmd.set_inherited_mark(Some(portable_pty::cmdbuilder::InheritedMark::Seatbelt(
            vault_off_seatbelt::profile(),
        )));
    }
    #[cfg(target_os = "linux")]
    cmd.set_inherited_mark(Some(
        match vault_off_cgroup() {
            Some(dir) => Some(portable_pty::cmdbuilder::InheritedMark::Cgroup(dir)),
            None => reaper_record.and_then(|record| crate::pane_reaper::mark(record.to_path_buf())),
        }
        .ok_or_else(|| VAULT_OFF_UNMARKABLE_REASON.to_string())?,
    ));
    #[cfg(not(target_os = "linux"))]
    let _ = reaper_record;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = cmd;
    Ok(())
}

/// The refusal code of a pane without vault access that cannot be given its mark.
pub const VAULT_OFF_UNMARKABLE: &str = "VAULT_OFF_UNMARKABLE";

/// Why a pane without vault access is not started on a macOS system without the private seatbelt
/// calls its mark needs (`libsandbox` to apply the profile, `sandbox_check` to read it back).
#[cfg(target_os = "macos")]
const VAULT_OFF_UNMARKABLE_REASON: &str = "a pane without vault access runs under a seatbelt profile that marks it, and this macOS has no usable seatbelt interface (libsandbox's sandbox_compile_string/sandbox_apply or sandbox_check is missing)";

/// The macOS mark of a vault-off pane: a seatbelt profile that allows everything except looking
/// up one Mach service name nobody registers ([`MARKER`]). Every process the pane starts inherits
/// it, through `setsid`, a double fork, a new terminal and the end of the pane, and a sandboxed
/// process may not take another profile (`sandbox_apply` answers `EPERM`), so it can neither shed
/// the mark nor hide it. The daemon reads it with `sandbox_check`, from the name alone: no per-pane
/// state, so a successor daemon after a handover reads it the same way, and a reused pid reads as
/// the new process. A process denied [`MARKER`] but allowed [`CONTROL`] carries the mark; a process
/// sandboxed otherwise (deny by default) is denied both and does not.
///
/// Not covered: a process the pane asks launchd (or another service of the user) to start runs
/// outside the profile. A sandboxed process may not apply another profile, so nothing that sandboxes
/// itself runs inside a vault-off pane: agents that sandbox their own commands with `sandbox-exec`
/// (Codex, Claude Code's sandbox mode), Homebrew builds, SwiftPM manifest evaluation, and Chromium's
/// renderer sandbox (Playwright or Puppeteer without `--no-sandbox`).
#[cfg(target_os = "macos")]
pub mod vault_off_seatbelt {
    /// The Mach service name the profile denies.
    pub const MARKER: &str = "dev.ferryx.vault-off-pane";
    /// A name the profile allows, to tell the mark from a profile that denies every lookup.
    pub const CONTROL: &str = "dev.ferryx.vault-off-pane.control";

    type Check =
        unsafe extern "C" fn(libc::pid_t, *const libc::c_char, libc::c_int, ...) -> libc::c_int;

    const FILTER_GLOBAL_NAME: libc::c_int = 2;
    const CHECK_NO_REPORT_FALLBACK: libc::c_int = 0x4000_0000;

    fn check() -> Option<(Check, libc::c_int)> {
        static CHECK: std::sync::OnceLock<Option<(Check, libc::c_int)>> =
            std::sync::OnceLock::new();
        *CHECK.get_or_init(|| {
            // SAFETY: dlsym with NUL-terminated names in the default search scope; libSystem
            // stays loaded, so the function and the constant stay valid.
            unsafe {
                let check = libc::dlsym(libc::RTLD_DEFAULT, c"sandbox_check".as_ptr());
                if check.is_null() {
                    return None;
                }
                let no_report =
                    libc::dlsym(libc::RTLD_DEFAULT, c"SANDBOX_CHECK_NO_REPORT".as_ptr());
                let no_report = if no_report.is_null() {
                    CHECK_NO_REPORT_FALLBACK
                } else {
                    *no_report.cast::<libc::c_int>()
                };
                Some((
                    std::mem::transmute::<*mut libc::c_void, Check>(check),
                    no_report,
                ))
            }
        })
    }

    /// Whether this system can both give the mark and read it back.
    pub fn available() -> bool {
        check().is_some() && portable_pty::unix::seatbelt_available()
    }

    /// The profile a vault-off pane child runs under.
    pub fn profile() -> String {
        format!("(version 1)(allow default)(deny mach-lookup (global-name \"{MARKER}\"))")
    }

    /// Whether the process `pid` carries the mark. `None` when it cannot be told (no
    /// `sandbox_check`, or the check failed); `pid` is not bound to a process here, so the caller
    /// re-reads its start time afterwards. About a microsecond. Blocking.
    pub fn carried_by(pid: u32) -> Option<bool> {
        let (check, no_report) = check()?;
        let pid = libc::pid_t::try_from(pid).ok()?;
        let denied = |name: &str| {
            let name = std::ffi::CString::new(name).ok()?;
            // SAFETY: a query by pid with a NUL-terminated name that outlives the call; the
            // variadic argument is the one string the global-name filter takes.
            match unsafe {
                check(
                    pid,
                    c"mach-lookup".as_ptr(),
                    FILTER_GLOBAL_NAME | no_report,
                    name.as_ptr(),
                )
            } {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            }
        };
        Some(denied(MARKER)? && !denied(CONTROL)?)
    }
}

/// Why a pane without vault access is not started on a Linux host where the daemon cannot give it
/// a cgroup of its own.
#[cfg(target_os = "linux")]
const VAULT_OFF_UNMARKABLE_REASON: &str = "a pane without vault access needs a cgroup of its own or a pane reaper, and this daemon can make neither (no writable cgroup below its own, and no seccomp filter to keep the pane from killing its reapers)";

/// A new, empty cgroup v2 directory below this process's own one, which this process may move a
/// child into, or `None` when it may not (no cgroup v2, a cgroup tree it may not write, as in many
/// containers and under WSL).
#[cfg(target_os = "linux")]
fn vault_off_cgroup() -> Option<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let own = std::fs::read_to_string("/proc/self/cgroup")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("0::").map(str::to_owned))?;
    let own = Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/'));
    let writable = |path: &Path| {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::CString::new(path.as_os_str().as_bytes())
            // SAFETY: a valid NUL-terminated path; access only reads it.
            .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0)
    };
    // Moving a process between cgroups takes write access to both and to their common ancestor,
    // which is this one.
    if !writable(&own.join("cgroup.procs")) {
        return None;
    }
    let dir = own.join(format!(
        "{VAULT_OFF_CGROUP_PREFIX}{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&dir).ok()?;
    if writable(&dir.join("cgroup.procs")) {
        Some(dir)
    } else {
        let _ = std::fs::remove_dir(&dir);
        None
    }
}

/// Removes the empty vault-off cgroups below this process's own cgroup: those of panes whose every
/// process has exited, and of spawns that failed. A cgroup that still holds a process (a pane, or a
/// process that left it) is busy and stays. Blocking.
#[cfg(target_os = "linux")]
pub fn remove_empty_vault_off_cgroups() {
    let Some(own) = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("0::").map(str::to_owned))
        })
    else {
        return;
    };
    let own = Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/'));
    let Ok(entries) = std::fs::read_dir(&own) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(VAULT_OFF_CGROUP_PREFIX)
        {
            // rmdir of a cgroup fails with EBUSY while it holds a process.
            let _ = std::fs::remove_dir(entry.path());
        }
    }
}

/// Strips the Windows verbatim prefix from a path handed to a child or shown as text.
pub fn normalize_process_cwd(path: &Path) -> PathBuf {
    let Some(path_str) = path.to_str() else {
        return path.to_path_buf();
    };

    if let Some(rest) = path_str.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            return PathBuf::from(format!(r"\\{}", &rest[4..]));
        }

        let bytes = rest.as_bytes();
        if bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return PathBuf::from(rest);
        }
    }

    path.to_path_buf()
}

/// Name of the rendezvous record the non-unix ingress publishes beside its socket: the loopback
/// port on the first line, the bearer token a pane must present on the second.
pub const AGENT_STATE_RENDEZVOUS_FILE: &str = "agent-state.rendezvous";

/// Runtime record carrying the non-unix ingress endpoint. `apply_agent_state_tcp_env` reads
/// exactly this path as a pane spawns.
pub fn get_agent_state_rendezvous_path() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join(AGENT_STATE_RENDEZVOUS_FILE)
}

/// The owner of the daemon's agent integration setting; a pane reads it as it spawns.
pub trait AgentIntegrationSetting: std::fmt::Debug + Send + Sync {
    fn enabled(&self) -> bool;
}

/// What a manager uses until the daemon shares its setting: the integration is on by default.
#[derive(Debug)]
struct DefaultAgentIntegration;

impl AgentIntegrationSetting for DefaultAgentIntegration {
    fn enabled(&self) -> bool {
        true
    }
}

/// The worktree authority a spawn consults, implemented by the backend's worktree manager.
pub trait SpawnWorktrees {
    /// The canonical form of `path`, refused when it lies outside the repository's jail.
    fn canonical_allowed_path(&self, path: &Path) -> Result<PathBuf, PtyError>;
    /// The managed workspace id of an already canonical worktree, if it has one.
    fn workspace_id(&self, canonical_worktree: &Path) -> Option<String>;
}

/// Windows only: the daemon places every newly spawned pane child in a job of its own.
#[cfg(windows)]
static PANE_ADOPTER: std::sync::OnceLock<fn(&dyn portable_pty::Child)> = std::sync::OnceLock::new();

#[cfg(windows)]
pub fn install_pane_adopter(adopt: fn(&dyn portable_pty::Child)) {
    // The first installation wins; every caller installs the same daemon function.
    let _ = PANE_ADOPTER.set(adopt);
}

pub fn apply_session_env(
    cmd: &mut CommandBuilder,
    session_id: &str,
    worktree_path: &str,
    workspace_id: Option<&str>,
) {
    cmd.env("FERRYX_SESSION_ID", session_id);
    // Windows canonicalization returns verbatim paths (`\\?\C:\repo\...`), and a consumer of
    // this variable reads it as literal path text rather than handing it back to the OS, so the
    // prefix is stripped here. On unix the normalizer is a no-op for an ordinary path.
    cmd.env(
        "FERRYX_WORKTREE_PATH",
        normalize_process_cwd(Path::new(worktree_path)),
    );
    if let Some(ws) = workspace_id {
        let trimmed = ws.trim();
        if !trimmed.is_empty() {
            cmd.env("FERRYX_WORKSPACE_ID", trimmed);
        }
    }
}

/// Exports the loopback agent-state rendezvous the daemon publishes beside its agent-state
/// socket while it runs. Windows has no unix socket, so the bundled extension's TCP mode is the
/// only path a pane's state report can take. Both variables are written together or not at all:
/// the extension enables TCP only when it has a usable port *and* a token.
#[cfg(not(unix))]
fn apply_agent_state_tcp_env(cmd: &mut CommandBuilder) {
    let Ok(record) = std::fs::read_to_string(get_agent_state_rendezvous_path()) else {
        return;
    };
    let Some((port, token)) = parse_agent_state_rendezvous(&record) else {
        return;
    };
    cmd.env("FERRYX_AGENT_STATE_PORT", port.to_string());
    cmd.env("FERRYX_AGENT_STATE_TOKEN", token);
}

/// Points herdr-aware agents (crush's `internal/herdr` reporter) at the agent-state socket, which
/// answers herdr `pane.report_agent` requests, with the pane id set to the Ferryx session id.
///
/// A pane that already carries `HERDR_ENV` belongs to a user running real herdr: its variables pass
/// through untouched. Unix only: herdr reports over a unix socket, and the Windows ingress is a
/// loopback TCP port that requires a token herdr clients never send.
#[cfg(any(unix, test))]
fn apply_herdr_env(cmd: &mut CommandBuilder, session_id: &str, socket_path: &str) {
    if cmd.get_env("HERDR_ENV").is_some() {
        return;
    }
    cmd.env("HERDR_ENV", "1");
    cmd.env("HERDR_SOCKET_PATH", socket_path);
    cmd.env("HERDR_PANE_ID", session_id);
}

/// Reads the daemon-published rendezvous record: the port on the first line, the token on the
/// second. The daemon renames the whole record into place, so a torn pair cannot be observed;
/// a record missing either half is still read as "not published yet" and never reaches a pane.
#[cfg(any(not(unix), test))]
fn parse_agent_state_rendezvous(record: &str) -> Option<(u16, String)> {
    let mut lines = record.lines();
    let port = lines
        .next()?
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)?;
    let token = lines.next()?.trim();
    if token.is_empty() {
        return None;
    }
    Some((port, token.to_string()))
}

#[cfg(test)]
mod agent_state_rendezvous_tests {
    use super::parse_agent_state_rendezvous;

    #[test]
    fn herdr_env_points_crush_at_the_agent_state_socket_for_this_pane() {
        let mut cmd = super::CommandBuilder::new("/bin/sh");
        cmd.env_remove("HERDR_ENV");
        super::apply_herdr_env(&mut cmd, "session-42", "/tmp/rorca-501/agent-state.sock");
        let get = |key: &str| cmd.get_env(key).and_then(|v| v.to_str()).map(str::to_owned);
        assert_eq!(get("HERDR_ENV").as_deref(), Some("1"));
        assert_eq!(
            get("HERDR_SOCKET_PATH").as_deref(),
            Some("/tmp/rorca-501/agent-state.sock")
        );
        assert_eq!(get("HERDR_PANE_ID").as_deref(), Some("session-42"));
    }

    #[test]
    fn herdr_env_of_a_user_running_real_herdr_passes_through_untouched() {
        let mut cmd = super::CommandBuilder::new("/bin/sh");
        cmd.env("HERDR_ENV", "1");
        cmd.env("HERDR_SOCKET_PATH", "/run/user/herdr.sock");
        cmd.env("HERDR_PANE_ID", "herdr-pane-3");
        super::apply_herdr_env(&mut cmd, "session-42", "/tmp/rorca-501/agent-state.sock");
        let get = |key: &str| cmd.get_env(key).and_then(|v| v.to_str()).map(str::to_owned);
        assert_eq!(
            get("HERDR_SOCKET_PATH").as_deref(),
            Some("/run/user/herdr.sock")
        );
        assert_eq!(get("HERDR_PANE_ID").as_deref(), Some("herdr-pane-3"));
    }

    #[test]
    fn parse_accepts_only_a_complete_pair() {
        assert_eq!(
            parse_agent_state_rendezvous("41234\ntoken-abc\n"),
            Some((41234, "token-abc".to_string()))
        );
        // Surrounding whitespace is tolerated: the record is a plain text file.
        assert_eq!(
            parse_agent_state_rendezvous(" 41234 \n token-abc \n"),
            Some((41234, "token-abc".to_string()))
        );

        // A port without a token is half a pair, whether the token line is absent, empty or
        // whitespace: exporting the port alone would enable nothing while looking configured.
        assert_eq!(parse_agent_state_rendezvous("41234\n"), None);
        assert_eq!(parse_agent_state_rendezvous("41234"), None);
        assert_eq!(parse_agent_state_rendezvous("41234\n\n"), None);
        assert_eq!(parse_agent_state_rendezvous("41234\n   \n"), None);

        // A token without a usable port is the other half.
        assert_eq!(parse_agent_state_rendezvous("\ntoken-abc\n"), None);
        assert_eq!(
            parse_agent_state_rendezvous("not-a-port\ntoken-abc\n"),
            None
        );
        assert_eq!(parse_agent_state_rendezvous("0\ntoken-abc\n"), None);
        assert_eq!(parse_agent_state_rendezvous("70000\ntoken-abc\n"), None);

        // Nothing published at all.
        assert_eq!(parse_agent_state_rendezvous(""), None);
    }
}

/// Authority resolved by the daemon under its worktree fence, not rediscovered here.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone)]
pub struct ResolvedSpawnContext {
    pub root: std::path::PathBuf,
    pub cwd: std::path::PathBuf,
    pub managed_workspace_id: Option<String>,
}

#[cfg(any(test, feature = "test-support"))]
impl ResolvedSpawnContext {
    fn apply(&self, command: &mut CommandBuilder, session_id: &str) {
        command.cwd(normalize_process_cwd(&self.cwd));
        // A plain-root shell must not inherit the daemon's own managed identity.
        command.env_remove("FERRYX_WORKSPACE_ID");
        apply_session_env(
            command,
            session_id,
            &self.root.to_string_lossy(),
            self.managed_workspace_id.as_deref(),
        );
    }
}

#[cfg(test)]
mod vault_env_tests {
    /// The broker variables go whether or not the pane can be marked; the profile's own variables
    /// are on the command of every pane that starts. A Linux host without a writable cgroup marks
    /// the pane with a reaper, which needs a record path; the test used to pass none, so on such a
    /// host (GitHub's Ubuntu runners) the pane was refused before its profile was applied and the
    /// test read the profile of a pane that never starts. The product was right: a refused pane's
    /// command is dropped, and a started reaper pane passes its whole environment on.
    #[test]
    fn a_profile_without_vault_leaves_no_broker_variable() {
        let mut cmd = portable_pty::CommandBuilder::new("agent");
        cmd.env("FERRYX_VAULT_JOIN_TOKEN", "inherited");
        cmd.env("KEYFERRYX_SESSION_TOKEN", "inherited");
        let dir = tempfile::tempdir().expect("a temp dir");

        let started = super::apply_profile_env(
            &mut cmd,
            false,
            &std::collections::BTreeMap::from([("MODE".into(), "worker".into())]),
            Some(&dir.path().join("pane.reaper")),
        );

        assert!(cmd.get_env("FERRYX_VAULT_JOIN_TOKEN").is_none());
        assert!(cmd.get_env("KEYFERRYX_SESSION_TOKEN").is_none());
        match started {
            Ok(()) => assert_eq!(cmd.get_env("MODE"), Some(std::ffi::OsStr::new("worker"))),
            // Only a Linux kernel without seccomp filters and a writable cgroup refuses it.
            Err(reason) => assert!(cfg!(target_os = "linux"), "refused: {reason}"),
        }
    }

    use super::*;
    use tokio::time::timeout;

    #[test]
    fn active_broker_exports_rendezvous_and_capability_only() {
        let env = VaultSessionEnv {
            socket: PathBuf::from("/tmp/ferryx-test/vault-agent.sock"),
            token: "KFX-CANARY-7f3a9-capability".to_owned(),
            principal: "ferryx:ws-test:session".to_owned(),
        };
        let mut cmd = CommandBuilder::new("shell");
        cmd.env("KEYFERRYX_SOCKET", "/inherited/stale.sock");
        cmd.env("KEYFERRYX_SESSION_TOKEN", "inherited-stale-token");
        cmd.env("KEYFERRYX_SECRET", "KFX-CANARY-7f3a9");
        cmd.env("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
        cmd.env("FERRYX_VAULT_HOME", "/inherited/vault-home");
        cmd.env("FERRYX_VAULT_QA_PRESENCE_SCRIPT", "/inherited/presence.sh");
        apply_vault_env(&mut cmd, Some(&env));
        assert_eq!(
            cmd.get_env("KEYFERRYX_SOCKET"),
            Some(env.socket.as_os_str())
        );
        assert_eq!(
            cmd.get_env("KEYFERRYX_SESSION_TOKEN").unwrap(),
            "KFX-CANARY-7f3a9-capability"
        );
        // Only the rendezvous pair survives: every other inherited KEYFERRYX_* variable and the
        // broker-only FERRYX_VAULT_* variables are stripped, and no lease variable is introduced.
        assert!(cmd.get_env("KEYFERRYX_SECRET").is_none());
        assert!(cmd.get_env("KEYFERRYX_ALLOW_FILE_IDENTITY").is_none());
        assert!(cmd.get_env("FERRYX_VAULT_HOME").is_none());
        assert!(cmd.get_env("FERRYX_VAULT_QA_PRESENCE_SCRIPT").is_none());
        assert!(cmd.get_env("KEYFERRYX_LEASE_TOKEN").is_none());
        assert!(cmd
            .iter_full_env_as_str()
            .filter(|(key, _)| is_keyferryx_env_name(std::ffi::OsStr::new(key)))
            .all(|(key, _)| key == "KEYFERRYX_SOCKET" || key == "KEYFERRYX_SESSION_TOKEN"));
    }

    /// A pane child that cannot join the vault-off cgroup it was given is not started: it would run
    /// unmarked (review round 4, M2). On 4f796d862 the child fell back to a subreaper that ended
    /// with the pane and the spawn succeeded.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_vault_off_pane_that_cannot_join_its_cgroup_is_not_started() {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("a pty");
        let mut cmd = CommandBuilder::new("/bin/true");
        let missing = tempfile::tempdir()
            .expect("a temp dir")
            .path()
            .join("not-a-cgroup");
        cmd.set_inherited_mark(Some(portable_pty::cmdbuilder::InheritedMark::Cgroup(
            missing,
        )));
        let spawned = pair.slave.spawn_command(cmd);
        assert!(spawned.is_err(), "the unmarked child must not run");
    }

    /// A pane for someone else keeps only neutral variables of the daemon's environment; what is
    /// set on the pane (the hub's private HOME, set after the filter) stays.
    #[test]
    fn a_pane_for_someone_else_inherits_no_owner_variable() {
        let mut cmd = CommandBuilder::new("shell");
        let inherited: Vec<String> = cmd
            .iter_full_env_as_str()
            .map(|(key, _)| key.to_owned())
            .collect();
        cmd.env("FERRYX_GUARD_RUN", "guard-1");
        keep_only_neutral_owner_env(&mut cmd);
        let mut profile = std::collections::BTreeMap::new();
        profile.insert("HOME".to_owned(), "/private/home".to_owned());
        apply_profile_env(&mut cmd, true, &profile, None)
            .expect("a pane with vault access has no mark");
        for key in inherited
            .iter()
            .filter(|key| !is_neutral_owner_env(key) && *key != "HOME")
        {
            assert!(cmd.get_env(key).is_none(), "{key} reached the pane");
        }
        assert_eq!(cmd.get_env("HOME").unwrap(), "/private/home");
        assert_eq!(cmd.get_env("FERRYX_GUARD_RUN").unwrap(), "guard-1");
        if std::env::var_os("PATH").is_some() {
            assert!(cmd.get_env("PATH").is_some(), "PATH is neutral");
        }
    }

    /// What an agent needs to start and reach its provider passes on; the owner's agents, keys
    /// and settings folders do not.
    #[test]
    fn the_terminal_proxy_and_certificates_pass_and_owner_access_does_not() {
        for key in [
            "TERM",
            "FERRYX_RUNTIME_DIR",
            "https_proxy",
            "NO_PROXY",
            "SSL_CERT_FILE",
            "NODE_EXTRA_CA_CERTS",
            "SystemRoot",
            "ComSpec",
            "PATHEXT",
            "TEMP",
        ] {
            assert!(is_neutral_owner_env(key), "{key}");
        }
        for key in [
            "XDG_RUNTIME_DIR",
            "SSH_AUTH_SOCK",
            "ANTHROPIC_API_KEY",
            "GH_TOKEN",
            "APPDATA",
            "LOCALAPPDATA",
            "HOMEPATH",
            "DBUS_SESSION_BUS_ADDRESS",
        ] {
            assert!(!is_neutral_owner_env(key), "{key}");
        }
    }

    #[test]
    fn inactive_broker_removes_every_keyferryx_variable() {
        let mut cmd = CommandBuilder::new("shell");
        cmd.env("KEYFERRYX_SOCKET", "/inherited/stale.sock");
        cmd.env("KEYFERRYX_SESSION_TOKEN", "inherited-stale-token");
        cmd.env("KEYFERRYX_SECRET", "KFX-CANARY-7f3a9");
        cmd.env("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
        cmd.env("FERRYX_VAULT_HOME", "/inherited/vault-home");
        cmd.env("FERRYX_VAULT_QA_PRESENCE_SCRIPT", "/inherited/presence.sh");
        apply_vault_env(&mut cmd, None);
        assert!(cmd.get_env("KEYFERRYX_SOCKET").is_none());
        assert!(cmd.get_env("KEYFERRYX_SESSION_TOKEN").is_none());
        assert!(cmd.get_env("KEYFERRYX_SECRET").is_none());
        assert!(cmd.get_env("KEYFERRYX_ALLOW_FILE_IDENTITY").is_none());
        assert!(cmd.get_env("FERRYX_VAULT_HOME").is_none());
        assert!(cmd.get_env("FERRYX_VAULT_QA_PRESENCE_SCRIPT").is_none());
        assert!(!cmd
            .iter_full_env_as_str()
            .any(|(key, _)| is_keyferryx_env_name(std::ffi::OsStr::new(key))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn natural_exit_revokes_the_minted_session_capability_once() {
        let manager = PtyManager::new();
        // Subscribed before the spawn: the exit notice is what releases the pane's agent and
        // removes its session, so the capability must be gone by the time it arrives.
        let mut exits = manager.subscribe_exits();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("exit 0");
        let session_id = Uuid::new_v4().to_string();
        let (session_id, mut rx) = manager
            .spawn_in_worktree_resolved(
                session_id.clone(),
                cmd,
                80,
                24,
                std::env::temp_dir(),
                Some("ws-exit".to_owned()),
                Some(VaultSessionEnv {
                    socket: PathBuf::from("/tmp/vault-agent.sock"),
                    token: "capability-on-exit".to_owned(),
                    principal: "ferryx:ws-exit:".to_owned() + &session_id,
                }),
            )
            .expect("spawn a short-lived pane");
        let expected = (
            "ferryx:ws-exit:".to_owned() + &session_id,
            session_id.clone(),
            "capability-on-exit".to_owned(),
        );
        while rx.recv().await.is_some() {}
        let exited = timeout(Duration::from_secs(5), exits.recv())
            .await
            .expect("the exit is announced")
            .expect("exit notice");
        assert_eq!(exited, session_id);
        // Revoked before the exit was announced, and only once.
        assert_eq!(manager.vault_revocations(), vec![expected]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_close_revokes_the_minted_session_capability() {
        let manager = PtyManager::new();
        let cmd = CommandBuilder::new("/bin/sh");
        let session_id = Uuid::new_v4().to_string();
        let (session_id, _rx) = manager
            .spawn_in_worktree_resolved(
                session_id.clone(),
                cmd,
                80,
                24,
                std::env::temp_dir(),
                Some("ws-close".to_owned()),
                Some(VaultSessionEnv {
                    socket: PathBuf::from("/tmp/vault-agent.sock"),
                    token: "capability-on-close".to_owned(),
                    principal: "ferryx:ws-close:".to_owned() + &session_id,
                }),
            )
            .expect("spawn a persistent pane");
        manager
            .close_session(&session_id)
            .await
            .expect("close the pane");
        assert_eq!(
            manager.vault_revocations(),
            vec![(
                "ferryx:ws-close:".to_owned() + &session_id,
                session_id,
                "capability-on-close".to_owned(),
            )]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handover_preserves_the_principal_and_successor_owns_the_revocation() {
        let source = super::PtyManager::new();
        let session_id = uuid::Uuid::new_v4().to_string();
        let principal = format!("ferryx:ws-handover:{session_id}");
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("sleep 30");
        let (_spawned_id, _src_rx) = source
            .spawn_in_worktree_resolved(
                session_id.clone(),
                cmd,
                80,
                24,
                std::env::temp_dir(),
                Some("ws-handover".to_owned()),
                Some(VaultSessionEnv {
                    socket: PathBuf::from("/tmp/vault-agent.sock"),
                    token: "handover-capability-must-not-serialize".to_owned(),
                    principal: principal.clone(),
                }),
            )
            .expect("spawn source pane");

        let export = source
            .export_session(&session_id)
            .expect("export source pane");
        let snapshot = export.snapshot();
        assert_eq!(
            snapshot.vault_principal.as_deref(),
            Some(principal.as_str())
        );
        let wire = serde_json::to_string(&snapshot).expect("serialize handover snapshot");
        assert!(wire.contains(&principal));
        assert!(!wire.contains("handover-capability-must-not-serialize"));
        assert!(!wire.contains("capability"));

        let successor = super::PtyManager::new();
        successor
            .expect_transferred_owner(snapshot)
            .expect("owner record");
        let _successor_rx = successor
            .adopt_transferred_export(export)
            .expect("successor adopts");
        let adopted = successor.get_session(&session_id).expect("adopted session");
        assert_eq!(adopted.vault_principal(), Some(principal.as_str()));
        assert!(
            adopted.claim_vault_revocation(),
            "successor must own the final revocation"
        );
        assert!(!adopted.claim_vault_revocation(), "one revocation only");
        source
            .close_session(&session_id)
            .await
            .expect("close source pane");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_adopted_pane_revokes_its_principal_even_without_the_capability_token() {
        let source = super::PtyManager::new();
        let session_id = uuid::Uuid::new_v4().to_string();
        let principal = format!("ferryx:ws-adopted:{session_id}");
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("sleep 30");
        let _src_rx = source
            .spawn_in_worktree_resolved(
                session_id.clone(),
                cmd,
                80,
                24,
                std::env::temp_dir(),
                Some("ws-adopted".to_owned()),
                Some(VaultSessionEnv {
                    socket: PathBuf::from("/tmp/vault-agent.sock"),
                    token: "capability-not-carried-across-handover".to_owned(),
                    principal: principal.clone(),
                }),
            )
            .expect("spawn source pane");

        let export = source
            .export_session(&session_id)
            .expect("export source pane");
        let snapshot = export.snapshot();
        let successor = super::PtyManager::new();
        successor
            .expect_transferred_owner(snapshot)
            .expect("owner record");
        let _successor_rx = successor
            .adopt_transferred_export(export)
            .expect("successor adopts");

        // The token never crosses the handover, so the successor's revocation must be issued from
        // the principal alone. Requiring the token here consumed the one-shot claim and returned
        // before calling the revoker, leaving the capability live in the broker for good.
        let adopted = successor.get_session(&session_id).expect("adopted session");
        successor.revoke_vault_capability(&adopted);
        assert_eq!(
            successor.vault_revocations(),
            vec![(principal.clone(), session_id.clone(), String::new())],
            "an adopted pane must revoke by principal with no capability token"
        );
        // The claim is still one-shot, so a later exit path cannot revoke the same principal twice.
        successor.revoke_vault_capability(&adopted);
        assert_eq!(successor.vault_revocations().len(), 1);
        source
            .close_session(&session_id)
            .await
            .expect("close source pane");
    }

    #[test]
    fn injected_environment_never_contains_secret_canary_value() {
        let env = VaultSessionEnv {
            socket: PathBuf::from("/tmp/vault-agent.sock"),
            token: "bound-session-capability".to_owned(),
            principal: "ferryx:ws:session".to_owned(),
        };
        let mut cmd = CommandBuilder::new("shell");
        apply_vault_env(&mut cmd, Some(&env));
        let canary_secret = cmd
            .iter_full_env_as_str()
            .any(|(key, value)| key == "KEYFERRYX_SECRET" && value.contains("KFX-CANARY-7f3a9"));
        assert!(!canary_secret);
        assert_eq!(
            cmd.get_env("KEYFERRYX_SESSION_TOKEN").unwrap(),
            "bound-session-capability"
        );
    }
}

#[cfg(test)]
mod preparation_context_tests {
    use super::*;

    #[test]
    fn preparation_resolved_context_keeps_root_cwd_and_managed_identity_distinct() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("subdirectory");
        let context = ResolvedSpawnContext {
            root: root.path().to_owned(),
            cwd: cwd.clone(),
            managed_workspace_id: Some("managed-ws".into()),
        };
        let mut command = CommandBuilder::new("shell");
        command.arg("custom-argument");
        command.env("PATH", "inherited-path");
        context.apply(&mut command, "backend-id");
        assert_eq!(
            command.get_cwd().unwrap().to_str().unwrap(),
            normalize_process_cwd(&cwd).to_str().unwrap()
        );
        assert_eq!(
            command
                .get_env("FERRYX_WORKTREE_PATH")
                .unwrap()
                .to_str()
                .unwrap(),
            normalize_process_cwd(root.path()).to_str().unwrap()
        );
        assert_eq!(
            command.get_env("FERRYX_WORKSPACE_ID").unwrap(),
            "managed-ws"
        );
        assert_eq!(command.get_env("FERRYX_SESSION_ID").unwrap(), "backend-id");
        assert_eq!(command.get_env("PATH").unwrap(), "inherited-path");
        assert_eq!(command.get_argv(), &["shell", "custom-argument"]);
        ResolvedSpawnContext {
            managed_workspace_id: None,
            ..context
        }
        .apply(&mut command, "root-id");
        assert!(command.get_env("FERRYX_WORKSPACE_ID").is_none());
    }
}

#[derive(Clone, Copy)]
enum SpawnPathPolicy {
    LegacyDiscovery,
    #[cfg(any(test, feature = "test-support"))]
    Inherited,
}

/// A session as the lifecycle watcher tracks it: id plus the identity of that `Arc<PtySession>`.
type LifecycleKey = (String, usize);

/// What woke the lifecycle watcher for one session.
enum LifecycleWake {
    OutputEnded,
    ChildExited,
    ExitUnobservable,
}

struct LifecycleWatcherGuard {
    running: Arc<std::sync::atomic::AtomicBool>,
    disarmed: bool,
    #[cfg(test)]
    exit_notify: Arc<tokio::sync::Notify>,
}

impl Drop for LifecycleWatcherGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.running
                .store(false, std::sync::atomic::Ordering::Release);
            #[cfg(test)]
            self.exit_notify.notify_waiters();
        }
    }
}

/// Daemon callback that retires `(principal, session, capability)` when a pane ends.
pub type VaultRevoker = Arc<dyn Fn(String, String, String) + Send + Sync>;

/// Exit notices a slow subscriber may fall behind before it has to look at every pane.
const NATURAL_EXIT_BACKLOG: usize = 256;

#[derive(Clone)]
pub struct PtyManager {
    sessions: Arc<RwLock<HashMap<String, Arc<PtySession>>>>,
    cwd_probe_permits: Arc<parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>>,
    pty_system: Arc<Mutex<Box<dyn PtySystem + Send>>>,
    output_hub: Arc<RwLock<Option<Arc<TerminalOutputHub>>>>,
    /// Whether new panes get the agent-state endpoint in their environment.
    agent_integration: Arc<dyn AgentIntegrationSetting>,
    /// Daemon callback that revokes a pane's broker capability when the pane ends.
    #[cfg(not(test))]
    vault_revoker: Option<VaultRevoker>,
    #[cfg(test)]
    vault_revoker: Option<Option<VaultRevoker>>,
    /// Recorded revocations, so a test can observe the exit seam without a live daemon.
    #[cfg(test)]
    vault_revocations: Arc<parking_lot::Mutex<Vec<(String, String, String)>>>,
    #[cfg(unix)]
    transfer_owners: Arc<Mutex<HashMap<String, PtySessionSnapshot>>>,
    /// Single manager-level lifecycle watcher state (spawned lazily on 0->1, exits when empty).
    lifecycle_watcher_running: Arc<std::sync::atomic::AtomicBool>,
    lifecycle_wake: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    lifecycle_watcher_spawns: Arc<std::sync::atomic::AtomicUsize>,
    /// Watcher passes, so a test can see that it neither ticks nor spins.
    #[cfg(test)]
    lifecycle_watcher_passes: Arc<std::sync::atomic::AtomicUsize>,
    /// Watcher passes started by its fallback timer rather than by an event.
    #[cfg(test)]
    lifecycle_watcher_timer_wakes: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    lifecycle_watcher_exit_notify: Arc<tokio::sync::Notify>,
    /// Signalled on every registry removal; a concurrent close waits on it.
    removal_notify: Arc<tokio::sync::Notify>,
    natural_exits: tokio::sync::broadcast::Sender<String>,
}

impl Default for PtyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PtyManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            cwd_probe_permits: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            pty_system: Arc::new(Mutex::new(native_pty_system())),
            output_hub: Arc::new(RwLock::new(None)),
            agent_integration: Arc::new(DefaultAgentIntegration),
            vault_revoker: None,
            #[cfg(test)]
            vault_revocations: Arc::new(parking_lot::Mutex::new(Vec::new())),
            #[cfg(unix)]
            transfer_owners: Arc::new(Mutex::new(HashMap::new())),
            lifecycle_watcher_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lifecycle_wake: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            lifecycle_watcher_spawns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            lifecycle_watcher_passes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            lifecycle_watcher_timer_wakes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            lifecycle_watcher_exit_notify: Arc::new(tokio::sync::Notify::new()),
            removal_notify: Arc::new(tokio::sync::Notify::new()),
            natural_exits: tokio::sync::broadcast::channel(NATURAL_EXIT_BACKLOG).0,
        }
    }

    /// The ids of panes whose child exits on its own from here on. A closed pane is not listed.
    pub fn subscribe_exits(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.natural_exits.subscribe()
    }

    pub fn with_output_hub(self, hub: Arc<TerminalOutputHub>) -> Self {
        *self.output_hub.write() = Some(hub);
        self
    }

    /// Shares the daemon-held agent integration setting with every pane this manager spawns.
    pub fn with_agent_integration(mut self, setting: Arc<dyn AgentIntegrationSetting>) -> Self {
        self.agent_integration = setting;
        self
    }

    /// Whether the daemon-held agent integration setting is currently on.
    pub fn agent_integration_enabled(&self) -> bool {
        self.agent_integration.enabled()
    }

    /// Installs the callback that retires `(principal, session, capability)` on pane exit.
    pub fn with_vault_revoker(mut self, revoker: VaultRevoker) -> Self {
        #[cfg(not(test))]
        {
            self.vault_revoker = Some(revoker);
        }
        #[cfg(test)]
        {
            self.vault_revoker = Some(Some(revoker));
        }
        self
    }

    #[cfg(test)]
    fn vault_revocations(&self) -> Vec<(String, String, String)> {
        self.vault_revocations.lock().clone()
    }

    fn invoke_vault_revoker(&self, principal: String, session_id: String, capability: String) {
        let revoked = (principal, session_id, capability);
        #[cfg(test)]
        self.vault_revocations.lock().push(revoked.clone());
        #[cfg(not(test))]
        if let Some(revoker) = self.vault_revoker.as_deref() {
            revoker(revoked.0, revoked.1, revoked.2);
        }
        #[cfg(test)]
        if let Some(Some(revoker)) = self.vault_revoker.as_ref() {
            revoker(revoked.0, revoked.1, revoked.2);
        }
    }

    /// Revokes the broker capability of a pane that just ended.
    ///
    /// Only the principal is required, and the claim is consumed only once a revocation will
    /// actually be issued. A handover carries the principal across but never the capability token
    /// (`PtySession::adopt_from_transfer` sets `vault_capability: None`), so requiring both here
    /// burned the successor's one-shot claim and then returned before calling the revoker: the
    /// adopted pane's capability stayed live in the broker for the successor's whole lifetime.
    /// Revocation is keyed by principal, so the empty token revokes exactly that pane's lease and
    /// capability and nothing else.
    fn revoke_vault_capability(&self, session: &PtySession) {
        let Some(principal) = session.vault_principal() else {
            return;
        };
        if !session.claim_vault_revocation() {
            return;
        }
        self.invoke_vault_revoker(
            principal.to_owned(),
            session.id().to_owned(),
            session.vault_capability().unwrap_or_default().to_owned(),
        );
    }

    pub fn set_output_hub(&self, hub: Arc<TerminalOutputHub>) {
        *self.output_hub.write() = Some(hub);
    }

    pub fn output_hub(&self) -> Option<Arc<TerminalOutputHub>> {
        self.output_hub.read().clone()
    }

    pub fn spawn(
        &self,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
    ) -> Result<(String, mpsc::Receiver<Vec<u8>>), PtyError> {
        let session_id = Uuid::new_v4().to_string();
        let rx =
            self.spawn_with_id_and_worktree(session_id.clone(), cmd, cols, rows, None, None)?;
        Ok((session_id, rx))
    }

    pub fn spawn_shell(
        &self,
        cols: u16,
        rows: u16,
    ) -> Result<(String, mpsc::Receiver<Vec<u8>>), PtyError> {
        let cmd = crate::shell::resolve_shell_command(None);
        self.spawn(cmd, cols, rows)
    }

    /// Spawn an interactive terminal owned by `worktree_path`.
    ///
    /// Interactive PTYs are deliberately multi-session.  The worktree writer lease is an
    /// exclusive mutation/agent guard and must not be used to serialize terminal panes:
    /// Orca-style split panes require two or more live PTYs in the same worktree.
    pub fn spawn_in_worktree(
        &self,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        worktree_manager: &(impl SpawnWorktrees + ?Sized),
        worktree_path: &Path,
    ) -> Result<(String, mpsc::Receiver<Vec<u8>>), PtyError> {
        let session_id = Uuid::new_v4().to_string();
        self.spawn_in_worktree_with_id(session_id, cmd, cols, rows, worktree_manager, worktree_path)
    }

    pub fn spawn_in_worktree_with_id(
        &self,
        session_id: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        worktree_manager: &(impl SpawnWorktrees + ?Sized),
        worktree_path: &Path,
    ) -> Result<(String, mpsc::Receiver<Vec<u8>>), PtyError> {
        let canonical_worktree = worktree_manager.canonical_allowed_path(worktree_path)?;
        let workspace_id = worktree_manager.workspace_id(&canonical_worktree);
        self.spawn_in_worktree_resolved(
            session_id,
            cmd,
            cols,
            rows,
            canonical_worktree,
            workspace_id,
            None,
        )
    }

    /// Spawn into a worktree whose canonical path and managed workspace id the caller has already
    /// resolved. Resolving them again here costs an extra `git worktree list` plus two `git
    /// rev-parse`/`symbolic-ref` subprocesses per spawn (measured 110-160 ms on a warm cache).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_in_worktree_resolved(
        &self,
        session_id: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        canonical_worktree: PathBuf,
        workspace_id: Option<String>,
        vault_env: Option<VaultSessionEnv>,
    ) -> Result<(String, mpsc::Receiver<Vec<u8>>), PtyError> {
        self.spawn_in_worktree_resolved_with_pane_env(
            session_id,
            cmd,
            cols,
            rows,
            canonical_worktree,
            workspace_id,
            vault_env,
            super::spawn_env::PaneEnvInputs::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_in_worktree_resolved_with_pane_env(
        &self,
        session_id: String,
        mut cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        canonical_worktree: PathBuf,
        workspace_id: Option<String>,
        vault_env: Option<VaultSessionEnv>,
        pane_env: super::spawn_env::PaneEnvInputs,
    ) -> Result<(String, mpsc::Receiver<Vec<u8>>), PtyError> {
        apply_session_env(
            &mut cmd,
            &session_id,
            &canonical_worktree.to_string_lossy(),
            workspace_id.as_deref(),
        );
        let vault_metadata = vault_env
            .as_ref()
            .map(|env| (env.principal.clone(), env.token.clone()));
        apply_vault_env(&mut cmd, vault_env.as_ref());
        cmd.env("FERRYX_PTY_INCARNATION", Uuid::new_v4().to_string());
        let rx = self.spawn_with_path_policy(
            session_id.clone(),
            cmd,
            cols,
            rows,
            Some(canonical_worktree),
            vault_metadata,
            SpawnPathPolicy::LegacyDiscovery,
            pane_env,
        )?;
        Ok((session_id, rx))
    }

    pub fn spawn_with_id(
        &self,
        session_id: impl Into<String>,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
    ) -> Result<mpsc::Receiver<Vec<u8>>, PtyError> {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::ensure_local_owner_control();
        self.spawn_with_id_and_worktree(session_id.into(), cmd, cols, rows, None, None)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_resolved_with_id(
        &self,
        session_id: String,
        mut cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        context: ResolvedSpawnContext,
    ) -> Result<(String, mpsc::Receiver<Vec<u8>>), PtyError> {
        context.apply(&mut cmd, &session_id);
        let rx = self.spawn_with_path_policy(
            session_id.clone(),
            cmd,
            cols,
            rows,
            Some(context.root),
            None,
            SpawnPathPolicy::Inherited,
            super::spawn_env::PaneEnvInputs::default(),
        )?;
        Ok((session_id, rx))
    }

    fn spawn_with_id_and_worktree(
        &self,
        session_id: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        worktree_path: Option<std::path::PathBuf>,
        vault_metadata: Option<(String, String)>,
    ) -> Result<mpsc::Receiver<Vec<u8>>, PtyError> {
        self.spawn_with_path_policy(
            session_id,
            cmd,
            cols,
            rows,
            worktree_path,
            vault_metadata,
            SpawnPathPolicy::LegacyDiscovery,
            super::spawn_env::PaneEnvInputs::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_path_policy(
        &self,
        session_id: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        worktree_path: Option<std::path::PathBuf>,
        vault_metadata: Option<(String, String)>,
        path_policy: SpawnPathPolicy,
        pane_env: super::spawn_env::PaneEnvInputs,
    ) -> Result<mpsc::Receiver<Vec<u8>>, PtyError> {
        if self.has_session(&session_id) {
            return Err(PtyError::Other(format!(
                "PTY session '{session_id}' already exists"
            )));
        }
        // Admission is decided before a master is opened or a child is spawned: a session the
        // scrollback budget cannot cover is refused outright, never admitted with a silent
        // zero-history allotment. The error is typed (`SESSION_CAPACITY_EXHAUSTED`) and names
        // the limit, so callers branch on the variant instead of matching its message.
        //
        // The logical spawn request id is minted here, once per spawn, and made durable inside the
        // reservation: a retry that names the same session reuses the id the log already holds.
        let hub = self.output_hub.read().clone();
        let request_id = hub
            .as_ref()
            .and_then(|hub| hub.admission_request_id(&session_id))
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        if let Some(hub) = hub.as_ref() {
            // The reserve appends and syncs a frame, so it never runs on an async worker.
            run_admission_io(|| hub.admit_durably_with_request(&session_id, Some(&request_id)))
                .map_err(PtyError::from_admission_refusal)?;
        }
        let result = self.spawn_with_path_policy_inner(
            session_id.clone(),
            cmd,
            cols,
            rows,
            worktree_path,
            vault_metadata,
            path_policy,
            pane_env,
        );
        let Some(hub) = hub else {
            return result;
        };
        match &result {
            Ok(_) => {
                if let Some(ledger) = hub.admission() {
                    // Acknowledged: no unanswered request remains for this key.
                    if let Err(error) = run_admission_io(|| ledger.bind(&session_id)) {
                        tracing::warn!(%session_id, %error, "admission slot could not be bound");
                    }
                }
            }
            Err(_) => {
                // Only this process forks the child, so a failed spawn leaves no delayed duplicate
                // that could still fork: the slot is provably dead.
                if let Some(ledger) = hub.admission() {
                    let _ = run_admission_io(|| {
                        ledger.abandon_before_dispatch(&session_id, "spawn failed before dispatch")
                    });
                }
                // Releasing the budget can also release the durable slot, so it is I/O too.
                run_admission_io(|| hub.release_budget_session(&session_id));
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_path_policy_inner(
        &self,
        session_id: String,
        mut cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        worktree_path: Option<std::path::PathBuf>,
        vault_metadata: Option<(String, String)>,
        path_policy: SpawnPathPolicy,
        mut pane_env: super::spawn_env::PaneEnvInputs,
    ) -> Result<mpsc::Receiver<Vec<u8>>, PtyError> {
        let incarnation = Uuid::new_v4().to_string();
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let create_mutation_id =
            super::qa_liveness::record_local_pty_create_request(&session_id, &incarnation);
        cmd.env("FERRYX_PTY_INCARNATION", &incarnation);

        // The agent extension reports state for the pane it runs in, so it needs the session
        // identity here: this is the first point where the id exists and the child is not yet
        // spawned.
        if let Some(ref path) = worktree_path {
            apply_session_env(&mut cmd, &session_id, &path.to_string_lossy(), None);
        } else {
            cmd.env("FERRYX_SESSION_ID", &session_id);
        }
        // Unix panes report agent state over the daemon's unix socket; every other platform has
        // no such socket and reaches the daemon's loopback TCP ingress instead.
        // With the integration turned off a pane gets no endpoint at all, including one the
        // daemon may have inherited from its own environment.
        if self.agent_integration.enabled() {
            #[cfg(unix)]
            {
                let socket = ferryx_foundation::runtime_paths::agent_state_socket_path();
                cmd.env("FERRYX_AGENT_STATE_SOCKET", &socket);
                apply_herdr_env(&mut cmd, &session_id, &socket);
            }
            #[cfg(not(unix))]
            apply_agent_state_tcp_env(&mut cmd);
        } else {
            for key in [
                "FERRYX_AGENT_STATE_SOCKET",
                "FERRYX_AGENT_STATE_PORT",
                "FERRYX_AGENT_STATE_TOKEN",
            ] {
                cmd.env_remove(key);
            }
        }

        // A GUI-launched daemon inherits TERM=dumb, which agent TUIs read as a non-interactive
        // terminal: they drop to plain mode and stop reporting activity. A PTY is a real
        // terminal, so it must advertise one.
        if std::env::var("TERM").map(|t| t == "dumb").unwrap_or(true) {
            cmd.env("TERM", "xterm-256color");
        }

        // A Dock/launchd-launched daemon inherits no LANG/LC_* at all: PTY children then run
        // in the "C" locale and compute CJK widths per byte, which desyncs line editors
        // (zsh/bash) from the terminal grid while typing CJK text. Any UTF-8 locale fixes it.
        if let Some((key, value)) = utf8_locale_override(std::env::var_os) {
            cmd.env(key, value);
        }

        // GUI-launched daemons inherit minimal PATH (/usr/bin:/bin:/usr/sbin:/sbin) on macOS.
        // Direct child spawns (such as agent resumes) fail to find binaries in Homebrew, bun,
        // cargo, nvm unless PATH is augmented with the user's login shell search paths.
        match path_policy {
            SpawnPathPolicy::LegacyDiscovery => {
                if let Ok(augmented) = std::env::join_paths(super::shell::legacy_search_paths()) {
                    cmd.env("PATH", augmented);
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            SpawnPathPolicy::Inherited => {}
        }

        pane_env.agent_integration_enabled = self.agent_integration.enabled();
        let inherited: Vec<_> = cmd
            .iter_full_env_as_str()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        let composed = super::spawn_env::compose_pane_env(&inherited, &pane_env, cfg!(windows));
        for (key, _) in &inherited {
            if !composed.env.iter().any(|(name, _)| name == key) {
                cmd.env_remove(key);
            }
        }
        for (key, value) in composed.env {
            cmd.env(key, value);
        }
        if composed.shim_rejected_self_referential {
            tracing::warn!(%session_id, "Rejected Git shim pointing to itself");
        }

        // TERM=xterm-256color only claims 256 indexed colors. Truecolor-capable agent TUIs read
        // COLORTERM instead, and degrade to a reduced palette when it is missing.
        cmd.env("COLORTERM", "truecolor");

        // Pi/Senpi otherwise disables images for an unknown TERM_PROGRAM. Headless daemons also
        // serve paired Ferryx desktop clients running libghostty-vt, so do not gate on desktop
        // features.
        if cmd.get_env("PI_IMAGE_PROTOCOL").is_none() {
            cmd.env("PI_IMAGE_PROTOCOL", "kitty");
        }

        // Clients such as Pi and Antigravity CLI check TERM_PROGRAM before enabling Kitty
        // unicode placeholders and inline images. Ferryx's VT engine (and every paired host's
        // screen mirror) is libghostty-vt, and the desktop renderer resolves placeholder
        // placements.
        if cmd.get_env("TERM_PROGRAM").is_none() {
            cmd.env("TERM_PROGRAM", "ghostty");
        }

        let pty_size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };

        // Every pane's master is opened here, in this process: the daemon owns each PTY it spawns,
        // and a rolling handover moves the master to its successor over SCM_RIGHTS.
        let pair = {
            let pty_system = self.pty_system.lock();
            pty_system
                .openpty(pty_size)
                .map_err(|e| PtyError::PtyCreationError(e.to_string()))?
        };

        // Input registration and session tasks require an entered runtime. Reject
        // synchronous callers before creating a child, rather than panicking in
        // AsyncFd and bypassing the fallible spawn API.
        #[cfg(unix)]
        let _runtime = tokio::runtime::Handle::try_current()
            .map_err(|error| PtyError::SpawnError(format!("Failed to spawn command: {error}")))?;

        #[cfg(unix)]
        let input = {
            use std::os::fd::{AsRawFd, FromRawFd};
            let raw = pair
                .master
                .as_raw_fd()
                .ok_or_else(|| PtyError::IoError("PTY descriptor unavailable".into()))?;
            let duplicate = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
            if duplicate < 0 {
                return Err(PtyError::IoError(
                    std::io::Error::last_os_error().to_string(),
                ));
            }
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(duplicate) };
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
            if flags < 0
                || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) }
                    < 0
            {
                return Err(PtyError::IoError(
                    std::io::Error::last_os_error().to_string(),
                ));
            }
            tokio::io::unix::AsyncFd::new(fd).map_err(|e| PtyError::IoError(e.to_string()))?
        };

        #[cfg(windows)]
        let input = super::session::windows_input::WindowsInput(
            pair.master
                .try_clone_input_handle()
                .map_err(|e| PtyError::IoError(e.to_string()))?,
        );
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::IoError(format!("Failed to clone reader: {e}")))?;

        // Unix: Ferryx's own writer, so a relinquish can let the session go without EOF
        // (session.rs PtyInputWriter). Windows keeps portable-pty's ConPTY writer unchanged.
        #[cfg(unix)]
        let (writer, writer_eof): (Box<dyn std::io::Write + Send>, _) = {
            let raw = pair
                .master
                .as_raw_fd()
                .ok_or_else(|| PtyError::IoError("PTY descriptor unavailable".into()))?;
            let (writer, eof) = super::session::PtyInputWriter::from_master_fd(raw)?;
            (Box::new(writer), Some(eof))
        };
        #[cfg(not(unix))]
        let (writer, writer_eof) = (
            pair.master
                .take_writer()
                .map_err(|e| PtyError::IoError(format!("Failed to take writer: {e}")))?,
            None,
        );

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| PtyError::SpawnError(format!("Failed to spawn command: {e}")))?;
        // Every pane child joins the pane job, so the daemon can refuse its descendants
        // supervisor changes (daemon::supervisor_peer_win).
        #[cfg(windows)]
        if let Some(adopt) = PANE_ADOPTER.get() {
            adopt(&*child);
        }

        drop(pair.slave);

        // Kills and reaps the spawned child unless the session takes it over. `PtySession::new`
        // owns the same invariant once the config is handed over; this guard covers the window
        // between the spawn and that hand-over, so no failure below leaves an untracked child.
        struct PaneChildGuard(Option<Box<dyn portable_pty::Child + Send + Sync>>);
        impl PaneChildGuard {
            fn take(&mut self) -> Box<dyn portable_pty::Child + Send + Sync> {
                self.0.take().expect("pane child is handed over once")
            }
        }
        impl Drop for PaneChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let mut child = PaneChildGuard(Some(child));

        let (tx, rx) = mpsc::channel::<Vec<u8>>(crate::session::OUTPUT_QUEUE_CHUNKS);
        // Taken while the master is still in hand: the session keeps it for the whole of its life,
        // so a close can end the reader even after a failed export took the master away.
        let reader_interrupt = pair.master.interrupt_handle();
        let session = Arc::new(PtySession::new(PtySessionConfig {
            input,
            id: session_id.clone(),
            incarnation: Some(incarnation),
            master: pair.master,
            reader_interrupt,
            child: child.take(),
            writer,
            writer_eof,
            reader,
            cols,
            rows,
            tx,
            worktree_path,
            vault_principal: vault_metadata
                .as_ref()
                .map(|(principal, _)| principal.clone()),
            vault_capability: vault_metadata.map(|(_, capability)| capability),
        })?);

        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let created_identity = session.qa_owned_identity().ok();

        if let Some(hub) = self.output_hub.read().clone() {
            session.set_output_hub(hub);
        }

        let spawn_watcher = {
            let mut sessions = self.sessions.write();
            sessions.insert(session_id.clone(), Arc::clone(&session));
            !self
                .lifecycle_watcher_running
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        };
        session.mark_running();
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::record_owned_pty_creation(&session);
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::record_local_pty_event(
            &session,
            "create",
            "delivery",
            serde_json::json!({"created": true, "mutationId":create_mutation_id}),
            created_identity,
            Ok(()),
        );
        self.drive_lifecycle_watcher(spawn_watcher);
        Ok(rx)
    }

    fn drive_lifecycle_watcher(&self, spawn_watcher: bool) {
        if !spawn_watcher {
            self.lifecycle_wake.notify_one();
            return;
        }
        #[cfg(test)]
        self.lifecycle_watcher_spawns
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let manager = self.clone();
        tokio::spawn(async move {
            use futures_util::stream::{FuturesUnordered, StreamExt};
            use std::collections::HashSet;

            let mut guard = LifecycleWatcherGuard {
                running: Arc::clone(&manager.lifecycle_watcher_running),
                disarmed: false,
                #[cfg(test)]
                exit_notify: Arc::clone(&manager.lifecycle_watcher_exit_notify),
            };
            // Each session is armed once, by key, with the events that can end it: its output side and
            // its child's exit. A key stays tracked until it leaves the registry: both signals are
            // monotonic, so re-arming one that fired would resolve at once and spin the teardown.
            let mut tracked: HashSet<LifecycleKey> = HashSet::new();
            let mut tearing_down: HashSet<LifecycleKey> = HashSet::new();
            // Exits the OS reported, with when, so a reap that is not collectable yet is retried.
            let mut exit_signalled: HashMap<LifecycleKey, tokio::time::Instant> = HashMap::new();
            // Children with no exit event; only these keep a periodic poll alive.
            let mut exit_polled: HashSet<LifecycleKey> = HashSet::new();
            let mut wakes: FuturesUnordered<
                futures_util::future::BoxFuture<'static, (LifecycleKey, LifecycleWake)>,
            > = FuturesUnordered::new();

            loop {
                #[cfg(test)]
                manager
                    .lifecycle_watcher_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let snapshot: Vec<(String, Arc<PtySession>)> = {
                    let sessions = manager.sessions.read();
                    if sessions.is_empty() {
                        manager
                            .lifecycle_watcher_running
                            .store(false, std::sync::atomic::Ordering::Release);
                        guard.disarmed = true;
                        drop(sessions);
                        #[cfg(test)]
                        manager.lifecycle_watcher_exit_notify.notify_waiters();
                        break;
                    }
                    sessions
                        .iter()
                        .map(|(id, session)| (id.clone(), Arc::clone(session)))
                        .collect()
                };

                let mut active_keys: HashSet<LifecycleKey> = HashSet::with_capacity(snapshot.len());
                let mut reap_retry = false;
                let mut exit_poll = false;
                for (session_id, session) in snapshot {
                    let key = (session_id.clone(), Arc::as_ptr(&session) as usize);
                    active_keys.insert(key.clone());

                    if tracked.insert(key.clone()) {
                        wakes.push(Self::output_side_ended(&session, key.clone()));
                        match session.child_exit_watch() {
                            ChildExitWatch::Event(watch) => {
                                let fut_key = key.clone();
                                wakes.push(Box::pin(async move {
                                    let wake = match watch.exited().await {
                                        Ok(()) => LifecycleWake::ChildExited,
                                        Err(error) => {
                                            tracing::warn!(session_id = %fut_key.0, %error, "PTY child exit watch failed; polling");
                                            LifecycleWake::ExitUnobservable
                                        }
                                    };
                                    (fut_key, wake)
                                }));
                            }
                            ChildExitWatch::Exited => {
                                exit_signalled.insert(key.clone(), tokio::time::Instant::now());
                            }
                            ChildExitWatch::Poll => {
                                exit_polled.insert(key.clone());
                            }
                        }
                    }

                    if tearing_down.contains(&key) {
                        continue;
                    }

                    match session.state() {
                        PtySessionState::Exited { .. } | PtySessionState::Failed { .. } => {
                            session.close_output();
                            manager.remove_from_registry(&session_id);
                            continue;
                        }
                        PtySessionState::Closing => {
                            continue;
                        }
                        PtySessionState::Starting | PtySessionState::Running => {}
                    }

                    // A held or exported session's reader is parked: finalizing its exit or
                    // receiver drop now would call `close_io` -> `release_paused_reader`, ending
                    // the reader before it can drain the last lines (or on the predecessor, before
                    // knowing whether the handover commits or aborts). `resume_paused_readers`
                    // clears the pause and wakes the watcher so any pending exit is handled once
                    // the reader is free to drain.
                    if session.is_pause_requested() {
                        continue;
                    }

                    match session.poll_exit_code() {
                        Ok(Some(code)) => {
                            tearing_down.insert(key);
                            let m = manager.clone();
                            tokio::spawn(async move {
                                m.finalize_natural_exit(&session_id, Some(code)).await;
                            });
                        }
                        // Gone with no readable status (an adopted child this daemon cannot reap).
                        Ok(None) if session.is_reaped() => {
                            tearing_down.insert(key);
                            let m = manager.clone();
                            tokio::spawn(async move {
                                m.finalize_natural_exit(&session_id, None).await;
                            });
                        }
                        // An exported session belongs to the successor: the predecessor's receiver
                        // going away must not end the child it handed over. A session handed back is
                        // re-checked when `resume_paused_readers` wakes the watcher.
                        Ok(None)
                            if session.output_receiver_closed()
                                && !session.is_pause_requested() =>
                        {
                            // Info, not debug: this branch closes (SIGHUP/SIGTERM) a shell that has not
                            // exited, so the log must say why.
                            tracing::info!(
                                session_id = %session_id,
                                reader_finished = session.is_reader_finished(),
                                "closing a live PTY because its output receiver is gone"
                            );
                            tearing_down.insert(key);
                            let m = manager.clone();
                            tokio::spawn(async move {
                                if let Err(error) = m.close_session(&session_id).await {
                                    tracing::warn!(
                                        "PTY receiver-drop cleanup failed for {}: {}",
                                        session_id,
                                        error
                                    );
                                }
                            });
                        }
                        // The reader's EOF alone ends nothing: a child that closed its terminal and keeps
                        // running is reported when it exits, with its own status.
                        Ok(None) => match exit_signalled.get(&key) {
                            Some(at) if at.elapsed() < EXIT_REAP_RETRY_WINDOW => reap_retry = true,
                            // Signalled but still not collectable (a Windows child whose real exit
                            // code is STILL_ACTIVE): keep looking, slowly.
                            Some(_) => exit_poll = true,
                            None => exit_poll |= exit_polled.contains(&key),
                        },
                        Err(error) => {
                            session.mark_failed(error.to_string());
                            // Tearing the session down: give the master up so the console host can
                            // flush, then end the reader with the cancellation as the bounded fallback.
                            session.close_io();
                            tearing_down.insert(key);
                            let m = manager.clone();
                            let s = Arc::clone(&session);
                            tokio::spawn(async move {
                                let _ = Self::end_reader_after_close(&s).await;
                                s.close_output();
                                m.remove_from_registry(&session_id);
                                m.revoke_vault_capability(&s);
                            });
                        }
                    }
                }

                tearing_down.retain(|key| active_keys.contains(key));
                tracked.retain(|key| active_keys.contains(key));
                exit_signalled.retain(|key, _| active_keys.contains(key));
                exit_polled.retain(|key| active_keys.contains(key));

                {
                    let sessions = manager.sessions.read();
                    if sessions.is_empty() {
                        manager
                            .lifecycle_watcher_running
                            .store(false, std::sync::atomic::Ordering::Release);
                        guard.disarmed = true;
                        drop(sessions);
                        #[cfg(test)]
                        manager.lifecycle_watcher_exit_notify.notify_waiters();
                        break;
                    }
                }

                // Wait for an output side to end, a child exit, or a manager wake. A timer runs only
                // while some exit has no event, or a signalled exit is not collectable yet.
                let fallback = if reap_retry {
                    Some(EXIT_REAP_RETRY_INTERVAL)
                } else if exit_poll {
                    Some(EXIT_FALLBACK_POLL_INTERVAL)
                } else {
                    None
                };
                let wake = manager.lifecycle_wake.notified();
                tokio::pin!(wake);
                wake.as_mut().enable();
                tokio::select! {
                    _ = wake => {}
                    Some(first) = wakes.next(), if !wakes.is_empty() => {
                        // Drain every resolved wake without re-arming its key (see `tracked`).
                        let mut woken = Some(first);
                        while let Some((key, wake)) = woken {
                            match wake {
                                LifecycleWake::OutputEnded => {}
                                LifecycleWake::ChildExited => {
                                    exit_signalled.insert(key, tokio::time::Instant::now());
                                }
                                LifecycleWake::ExitUnobservable => {
                                    exit_polled.insert(key);
                                }
                            }
                            woken = futures_util::FutureExt::now_or_never(wakes.next()).flatten();
                        }
                    }
                    _ = tokio::time::sleep(fallback.unwrap_or_default()), if fallback.is_some() => {
                        #[cfg(test)]
                        manager
                            .lifecycle_watcher_timer_wakes
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        });
    }

    /// Resolves once this session's output side has ended: its reader returned, or its output
    /// receiver went away. The sender held here never delays the channel's end: the reader keeps its
    /// own until it returns.
    fn output_side_ended(
        session: &Arc<PtySession>,
        key: LifecycleKey,
    ) -> futures_util::future::BoxFuture<'static, (LifecycleKey, LifecycleWake)> {
        let notify = session.reader_finished_notify();
        let weak = Arc::downgrade(session);
        let sender = session.output_sender();
        Box::pin(async move {
            let reader_finished = async {
                loop {
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    match weak.upgrade() {
                        Some(s) if s.is_reader_finished() => return,
                        None => return,
                        Some(_) => {}
                    }
                    notified.await;
                }
            };
            match sender {
                Some(sender) => tokio::select! {
                    _ = sender.closed() => {}
                    _ = reader_finished => {}
                },
                None => reader_finished.await,
            }
            (key, LifecycleWake::OutputEnded)
        })
    }

    async fn finalize_natural_exit(&self, session_id: &str, code: Option<i32>) {
        let Some(session) = self.get_session(session_id) else {
            return;
        };
        if !session.begin_closing() {
            return;
        }
        tracing::info!(session_id, ?code, "PTY child exited on its own");

        // The child has exited, so its stream is settling. Giving up the master lets the console
        // host flush whatever it still holds and exit, and the reader delivers that tail and ends on
        // the stream; the cancellation inside is the bounded fallback for a host that never exits,
        // never the first move.
        session.close_io();
        if let Err(error) = Self::end_reader_after_close(&session).await {
            // Reported, not ignored: a reader that outlives its session leaks a thread and holds
            // the output channel open. Wake it once more so it ends as soon as it can.
            tracing::warn!(session_id, %error, "PTY reader did not end after the shell exited");
            session.request_reader_stop();
        }
        session.mark_exited(code);
        session.close_output();
        self.remove_from_registry(session_id);
        self.revoke_vault_capability(&session);
        // No subscriber is the ordinary case for a process that queues nothing.
        let _ = self.natural_exits.send(session_id.to_string());
    }

    async fn join_reader_bounded(session: &Arc<PtySession>) -> Result<(), PtyError> {
        let Some(mut reader_task) = session.take_reader_task() else {
            if session.is_reader_finished() {
                return Ok(());
            }
            return Err(PtyError::Other(
                "PTY reader join handle was consumed before close completed".into(),
            ));
        };

        match tokio::time::timeout(READER_SHUTDOWN_TIMEOUT, &mut reader_task).await {
            Ok(Ok(())) => Ok(()),
            // The reader thread ended without publishing its completion: it panicked, so the work it
            // was doing never finished and the close must not read that as a reader that ended.
            Ok(Err(error)) => Err(PtyError::Other(format!(
                "PTY reader thread failed: {error}"
            ))),
            Err(_) => {
                // The reader has its own thread, so it was running the whole time: it simply has not
                // returned inside the bound, and the stop request the caller applied is what ends it.
                Err(PtyError::Other(
                    "Timed out waiting for PTY reader shutdown".into(),
                ))
            }
        }
    }

    /// End the reader of a session whose I/O has already been closed, keeping the output the console
    /// host may still be holding.
    ///
    /// The order is the contract. `close_io` gives up the master first, and dropping the master is
    /// what runs `ClosePseudoConsole` - the operation that lets the host flush its tail and exit. The
    /// reader stays armed through that, delivers the tail, and ends on the stream, all within the
    /// bound below. The cancellation is only the fallback for the case this seam exists for, a host
    /// that never exits and a read the kernel owns forever; applying it first would disarm the reader
    /// before the one operation that can still produce output, which is how a tail gets truncated.
    /// Progress is read from the READER'S OWN FLAG, never from the join's result. A spawned session
    /// hands its reader handle to the lifecycle watcher at startup, so `join_reader_bounded` has
    /// nothing to take and returns `Ok` at once - reading that as "the reader ended" let a close
    /// report success while the reader was still parked, and a parked reader holds the last output
    /// sender, so the exit record could never be written.
    async fn end_reader_after_close(session: &Arc<PtySession>) -> Result<(), PtyError> {
        // The release `close_io` handed to the blocking pool is observed first, and bounded: it is
        // what runs `ClosePseudoConsole`, the operation that lets the console host flush its tail and
        // exit, so a release the pool never ran is both a failure of its own and the reason a reader
        // would have nothing left to end on. Observing it here is what makes that reported instead of
        // read as a completed teardown.
        let release_error = Self::await_master_release(session).await.err();

        // Stage 1: the stream ends the reader. The master is already given up, so the host can flush
        // its tail and exit, and the reader delivers that tail and finishes.
        let reader_error = if Self::await_reader_finished(session, READER_SHUTDOWN_TIMEOUT).await {
            let _ = Self::join_reader_bounded(session).await;
            None
        } else {
            // Stage 2: the host never exited and the read is one the kernel still owns. Cancel,
            // bounded - never the first move, because it would disarm the reader before the one
            // operation that can still produce output.
            session.request_reader_stop();
            let ended = Self::await_reader_finished(session, READER_SHUTDOWN_TIMEOUT).await;
            let _ = Self::join_reader_bounded(session).await;
            if ended {
                None
            } else {
                Some(PtyError::Other(
                    "Timed out waiting for PTY reader shutdown".into(),
                ))
            }
        };

        match (release_error, reader_error) {
            // The release is the earlier and the more fundamental of the two failures, and a pool
            // that never ran it is also what leaves a reader with nothing to end it, so it is the
            // one reported when both fail.
            (Some(release), _) => Err(release),
            (None, Some(reader)) => Err(reader),
            (None, None) => Ok(()),
        }
    }

    /// Wait, bounded, for the master release this close handed to the blocking pool, and report a
    /// release that never ran.
    ///
    /// `close_io` gives the master up on the runtime's blocking seam. That seam is a thread budget
    /// and not a duration bound: a pool whose blocking threads are all busy leaves the release queued
    /// with the master alive, and a pool that is shutting down never runs it at all. Neither outcome
    /// can be told from a completed release through a discarded handle, which is why the close
    /// observes the handle it kept and reports the failure instead.
    async fn await_master_release(session: &Arc<PtySession>) -> Result<(), PtyError> {
        match session.observe_master_release(MASTER_RELEASE_TIMEOUT).await {
            // Nothing was handed to the pool: no master was left to drop, or there was no runtime to
            // enter and the drop ran inline on the caller. Both are complete.
            None => Ok(()),
            Some(true) => Ok(()),
            Some(false) => Err(PtyError::Other(
                "The PTY master release did not complete: the blocking pool never ran it".into(),
            )),
        }
    }

    /// Observe the reader's finished flag, bounded. The reader sets it as its last act and
    /// signals `reader_finished_notify`, so this awaits that signal directly instead of polling.
    async fn await_reader_finished(session: &Arc<PtySession>, timeout: Duration) -> bool {
        let notify = session.reader_finished_notify();
        let wait = async {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if session.is_reader_finished() {
                    return;
                }
                notified.await;
            }
        };
        if tokio::time::timeout(timeout, wait).await.is_ok() {
            true
        } else {
            session.is_reader_finished()
        }
    }

    async fn poll_reap_bounded(
        session: &Arc<PtySession>,
        timeout: Duration,
    ) -> Result<Option<i32>, PtyError> {
        // The exit event wakes this the moment the child is gone; the short retry covers a status
        // not collectable yet, and the poll is the fallback for a child with no event source.
        let deadline = tokio::time::Instant::now() + timeout;
        let mut watch = session.child_exit_watch();
        loop {
            match session.poll_exit_code()? {
                Some(code) => return Ok(Some(code)),
                None if session.is_reaped() => return Ok(None),
                None => {}
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let event = match &watch {
                ChildExitWatch::Event(event) => Some(Arc::clone(event)),
                ChildExitWatch::Exited | ChildExitWatch::Poll => None,
            };
            if let Some(event) = event {
                match tokio::time::timeout_at(deadline, event.exited()).await {
                    Ok(Ok(())) => watch = ChildExitWatch::Exited,
                    Ok(Err(error)) => {
                        tracing::warn!(session_id = %session.id, %error, "PTY child exit watch failed; polling");
                        watch = ChildExitWatch::Poll;
                    }
                    // The deadline passed: the next look reports it.
                    Err(_) => {}
                }
                continue;
            }
            let pause = if matches!(watch, ChildExitWatch::Exited) {
                EXIT_REAP_RETRY_INTERVAL
            } else {
                REAP_POLL_INTERVAL
            };
            tokio::time::sleep_until(deadline.min(now + pause)).await;
        }
    }

    pub async fn close_session(&self, session_id: &str) -> Result<(), PtyError> {
        self.close_session_for(session_id, ClosePurpose::Pane).await
    }

    /// [`Self::close_session`] for `purpose`: a stop also ends the pane's process tree.
    pub async fn close_session_for(
        &self,
        session_id: &str,
        purpose: ClosePurpose,
    ) -> Result<(), PtyError> {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::ensure_local_owner_control();
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let session = self.get_session(session_id);
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let identity = session
            .as_ref()
            .and_then(|session| session.qa_owned_identity().ok());
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let close_mutation_id = session.as_ref().and_then(|session| {
            super::qa_liveness::record_local_pty_event(
                session,
                "close",
                "request",
                serde_json::json!({"sessionId": session_id}),
                identity.clone(),
                Ok(()),
            )
        });
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        if session.is_none() {
            super::qa_liveness::record_local_pty_missing_session(
                session_id,
                "close",
                Err("session not found".into()),
            );
        }
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let result = self
            .close_authorized(session_id, TERM_GRACE_TIMEOUT, Arc::new(|| Ok(())), purpose)
            .await;
        #[cfg(not(all(feature = "local-split-qa", feature = "native-terminal")))]
        let result = self
            .close_authorized(session_id, TERM_GRACE_TIMEOUT, Arc::new(|| Ok(())), purpose)
            .await;
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        if let Some(session) = session.as_ref() {
            let _ = super::qa_liveness::record_local_pty_event(
                session,
                "close",
                "delivery",
                serde_json::json!({"closed": true, "mutationId": close_mutation_id}),
                identity.clone(),
                result.as_ref().map(|_| ()).map_err(ToString::to_string),
            );
        }
        result
    }

    #[cfg(any(unix, windows))]
    async fn end_tree(tree: &[crate::foreground::tree::Member], grace: Duration) {
        use crate::foreground::tree;
        if tree::alive(tree).is_empty() {
            return;
        }
        tree::end(tree, false);
        let deadline = tokio::time::Instant::now() + grace;
        while tokio::time::Instant::now() < deadline {
            if tree::alive(tree).is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tree::end(tree, true);
    }

    pub async fn close_authorized(
        &self,
        session_id: &str,
        grace: Duration,
        authorize: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
        purpose: ClosePurpose,
    ) -> Result<(), PtyError> {
        authorize().map_err(PtyError::Other)?;
        let Some(session) = self.get_session(session_id) else {
            return Ok(());
        };

        // Recorded BEFORE the session is claimed, so whichever close wins the race has already
        // published the grace it is about to run: the loser's fence reads the winner's grace and not
        // its own, and a loser's shorter grace can never shrink the bound the winner needs.
        session.note_close_grace(grace);

        if !session.begin_closing() {
            if matches!(
                session.state(),
                PtySessionState::Exited { .. } | PtySessionState::Failed { .. }
            ) {
                session.close_output();
                self.remove_from_registry(session_id);
                self.revoke_vault_capability(&session);
                return Ok(());
            }

            // The close this waits on is the one that CLAIMS the session, and the claim can land after
            // this fence is armed - so the bound is re-derived on every poll from the grace the claim
            // recorded, always measured from the same start, which makes it grow or stay and never
            // shrink. A fence sized from the waiting call's own grace, or from the module default, is
            // short whenever the close in flight runs a longer one: a 1 s `close_session` waiting on a
            // 5 s machine close would report a timeout for a close that does happen.
            let started = tokio::time::Instant::now();
            let mut deadline = started + close_fence_for(grace);
            // The wait ends on the registry removal itself, never on a poll.
            loop {
                let removed = self.removal_notify.notified();
                tokio::pin!(removed);
                removed.as_mut().enable();
                if !self.has_session(session_id) {
                    return Ok(());
                }
                let in_flight = session.close_grace().unwrap_or(grace);
                let bound = started + close_fence_for(in_flight);
                if bound > deadline {
                    deadline = bound;
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::select! {
                    _ = removed => {}
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            }
            if !self.has_session(session_id) {
                return Ok(());
            }
            return Err(PtyError::Other(format!(
                "Timed out waiting for concurrent close of session '{session_id}'"
            )));
        }

        let mut first_error: Option<PtyError> = None;
        let mut exit_code = match session.poll_exit_code() {
            Ok(code) => code,
            Err(error) => {
                first_error = Some(error);
                None
            }
        };

        // A stop ends the pane's whole tree. Read before anything is signalled: once the pane's
        // program exits, its children are re-parented and nothing links them to this pane any more.
        #[cfg(any(unix, windows))]
        let tree = match (purpose, exit_code, session.is_reaped(), session.pid()) {
            (ClosePurpose::Stop, None, false, Some(pid)) => {
                crate::foreground::tree::descendants(pid)
            }
            _ => Vec::new(),
        };
        #[cfg(not(any(unix, windows)))]
        let _ = purpose;

        if exit_code.is_none() && !session.is_reaped() {
            if let Err(signal_error) = session.signal(TerminalSignal::Terminate) {
                // TERM is a best-effort graceful phase. A process-group signal can become
                // unavailable after job-control transitions (for example, immediately after
                // VINTR/SIGINT), but Close still has a mandatory KILL+reap fallback below.
                // Do not report the graceful-phase error if escalation succeeds.
                tracing::debug!(
                    "PTY TERM signal failed for {}; escalating: {}",
                    session_id,
                    signal_error
                );
            } else {
                match Self::poll_reap_bounded(&session, grace).await {
                    Ok(Some(code)) => exit_code = Some(code),
                    Ok(None) => {}
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
        }

        if exit_code.is_none() && !session.is_reaped() {
            if let Err(error) = authorize() {
                session.abort_closing();
                // The lifecycle watcher skips closing sessions: it has to look at this one again.
                self.lifecycle_wake.notify_one();
                return Err(PtyError::Other(error));
            }
            if let Err(signal_error) = session
                .signal(TerminalSignal::Kill)
                .or_else(|_| session.kill())
            {
                if first_error.is_none() {
                    first_error = Some(signal_error);
                }
            } else {
                match Self::poll_reap_bounded(&session, KILL_REAP_TIMEOUT).await {
                    Ok(Some(code)) => exit_code = Some(code),
                    Ok(None) if session.is_reaped() => {}
                    Ok(None) => {
                        if first_error.is_none() {
                            first_error = Some(PtyError::Other(format!(
                                "Timed out reaping killed PTY session '{session_id}'"
                            )));
                        }
                    }
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
        }

        // On a stop, what the pane's program started outside its own process group and terminal
        // session (a command an agent moved to the background, a helper that called setsid)
        // outlives the signals above; end exactly that tree, asking first and forcing after a
        // bounded wait.
        #[cfg(any(unix, windows))]
        Self::end_tree(&tree, grace).await;

        // The child has been reaped above (or was already gone). Giving up the master now lets the
        // console host flush what it still holds, and the reader delivers that tail and ends on the
        // stream; the cancellation inside is the bounded fallback, not the first move. Requesting it
        // here instead would disarm the reader before the only operation that can produce more
        // output.
        session.close_io();

        if let Err(reader_error) = Self::end_reader_after_close(&session).await {
            if first_error.is_none() {
                first_error = Some(reader_error);
            }
        }

        if let Some(error) = first_error {
            session.mark_failed(error.to_string());
            session.close_output();
            self.remove_from_registry(session_id);
            self.revoke_vault_capability(&session);
            return Err(error);
        }

        session.mark_exited(exit_code);
        session.close_output();
        self.remove_from_registry(session_id);
        self.revoke_vault_capability(&session);
        Ok(())
    }

    pub fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), PtyError> {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::ensure_local_owner_control();
        let session = self.get_session(session_id).ok_or_else(|| {
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            super::qa_liveness::record_local_pty_missing_session(
                session_id,
                "write",
                Err("session not found".into()),
            );
            PtyError::SessionNotFound(session_id.to_string())
        })?;
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let identity = session.qa_owned_identity().ok();
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let mutation_id = super::qa_liveness::record_local_pty_event(
            &session,
            "write",
            "request",
            serde_json::json!({"bytes": data}),
            identity.clone(),
            Ok(()),
        );
        #[cfg(not(all(feature = "local-split-qa", feature = "native-terminal")))]
        let result = session.write_input(data);
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let result = session.write_input(data);
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::record_local_pty_event(
            &session,
            "write",
            "delivery",
            serde_json::json!({"bytesWritten": data.len(), "mutationId": mutation_id}),
            identity,
            result.as_ref().map(|_| ()).map_err(ToString::to_string),
        );
        result
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), PtyError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.to_string()))?;
        session.resize(cols, rows)
    }

    pub fn kill(&self, session_id: &str) -> Result<(), PtyError> {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::ensure_local_owner_control();
        let session = self.get_session(session_id).ok_or_else(|| {
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            super::qa_liveness::record_local_pty_missing_session(
                session_id,
                "kill",
                Err("session not found".into()),
            );
            PtyError::SessionNotFound(session_id.to_string())
        })?;
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let identity = session.qa_owned_identity().ok();
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let mutation_id = super::qa_liveness::record_local_pty_event(
            &session,
            "kill",
            "request",
            serde_json::json!({}),
            identity.clone(),
            Ok(()),
        );
        let result = session.kill();
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::record_local_pty_event(
            &session,
            "kill",
            "delivery",
            serde_json::json!({"mutationId": mutation_id}),
            identity,
            result.as_ref().map(|_| ()).map_err(ToString::to_string),
        );
        result
    }

    pub fn signal(&self, session_id: &str, signal: TerminalSignal) -> Result<(), PtyError> {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::ensure_local_owner_control();
        let session = self.get_session(session_id).ok_or_else(|| {
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            super::qa_liveness::record_local_pty_missing_session(
                session_id,
                "signal",
                Err("session not found".into()),
            );
            PtyError::SessionNotFound(session_id.to_string())
        })?;
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let identity = session.qa_owned_identity().ok();
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        let mutation_id = super::qa_liveness::record_local_pty_event(
            &session,
            "signal",
            "request",
            serde_json::json!({"signal": format!("{signal:?}")}),
            identity.clone(),
            Ok(()),
        );
        let result = session.signal(signal);
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::record_local_pty_event(
            &session,
            "signal",
            "delivery",
            serde_json::json!({"signal": format!("{signal:?}"), "mutationId": mutation_id}),
            identity,
            result.as_ref().map(|_| ()).map_err(ToString::to_string),
        );
        result
    }

    pub fn get_session(&self, session_id: &str) -> Option<Arc<PtySession>> {
        self.sessions.read().get(session_id).cloned()
    }

    pub fn has_session(&self, session_id: &str) -> bool {
        self.sessions.read().contains_key(session_id)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn try_acquire_cwd_probe(
        &self,
        session_id: &str,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let sessions = self.sessions.read();
        sessions.get(session_id)?;
        let semaphore = self
            .cwd_probe_permits
            .lock()
            .entry(session_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone();
        semaphore.try_acquire_owned().ok()
    }

    fn remove_from_registry(&self, session_id: &str) -> Option<Arc<PtySession>> {
        let mut sessions = self.sessions.write();
        self.cwd_probe_permits.lock().remove(session_id);
        let removed = sessions.remove(session_id);
        let is_empty = sessions.is_empty();
        drop(sessions);
        if removed.is_some() {
            if is_empty {
                self.lifecycle_wake.notify_one();
            }
            self.removal_notify.notify_waiters();
        }
        removed
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn removal_notify(&self) -> Arc<tokio::sync::Notify> {
        self.removal_notify.clone()
    }

    pub fn list_sessions(&self) -> Vec<String> {
        self.sessions.read().keys().cloned().collect()
    }

    pub fn session_count(&self) -> usize {
        self.sessions.read().len()
    }

    pub fn is_alive(&self, session_id: &str) -> Result<bool, PtyError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.to_string()))?;
        Ok(session.is_alive())
    }

    /// Exports the session identified by `session_id` for handover transfer (design doc sections 7.2, 9.2).
    ///
    /// Blocks the calling thread until the reader parks and the pump publishes (each bounded by
    /// `EXPORT_READER_PARK_TIMEOUT`). Async code uses [`Self::export_session_off_runtime`].
    #[cfg(unix)]
    pub fn export_session(&self, session_id: &str) -> Result<PtySessionExport, PtyError> {
        let hub = self.output_hub.read().clone();
        self.export_session_with_hub(session_id, hub.as_deref())
    }

    /// [`Self::export_session`] for async callers. The reader and the output pump the export waits
    /// for run as tasks on the runtime that spawned the session, so a wait on one of its workers
    /// takes that worker from them: with every worker waiting, nothing parks or publishes until the
    /// waits time out and the sessions are left out of the handover. The wait runs on the blocking
    /// pool instead.
    #[cfg(unix)]
    pub async fn export_session_off_runtime(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<PtySessionExport, PtyError> {
        let manager = Arc::clone(self);
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || manager.export_session(&session_id))
            .await
            .map_err(|error| PtyError::Other(format!("handover export task failed: {error}")))?
    }

    /// Exports the session identified by `session_id` with an explicit `TerminalOutputHub` reference.
    #[cfg(unix)]
    pub fn export_session_with_hub(
        &self,
        session_id: &str,
        hub: Option<&TerminalOutputHub>,
    ) -> Result<PtySessionExport, PtyError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.to_string()))?;
        // Pausing stops the predecessor from consuming output WITHOUT setting `reader_finished`, so
        // the lifecycle watcher does not close a session the successor now owns.
        //
        // The ORDER here is the whole point. Pausing used to happen after the export, and a pause
        // that only sets a flag does not stop a read that is already in flight: on unix the master
        // is `O_NONBLOCK` (all duplicates share one open file description), so the reader waits in
        // `poll`, and the flag was observed only after the next output arrived. After a handover the
        // first thing the child prints is the echo of the successor's own first input, so the
        // predecessor's pending read completed with exactly those bytes and forwarded them to its
        // own hub - where no client is subscribed any more - while the successor's read of the same
        // master never saw them. The write returned OK, and its echo was gone.
        //
        // So: pause FIRST, wait (bounded) for the reader to actually park, and only then duplicate
        // the master for transfer. A reader that is parked - or already finished - has no read in
        // flight, which is the property the handover needs. `pause_reader` writes the reader's wake
        // byte so the wait ends at once instead of on the child's next output.
        session.pause_reader();
        // A refused export hands the session back, which may have lost its receiver meanwhile and
        // which no event reports any more: one watcher pass re-checks it.
        let retain = |error: PtyError| {
            session.resume_reader();
            self.lifecycle_wake.notify_one();
            Err(error)
        };
        if !session.await_reader_parked(EXPORT_READER_PARK_TIMEOUT) {
            // A read may still be in flight, so handing the master over would lose the next bytes
            // the child prints. Resume and refuse instead: the predecessor keeps serving the session
            // and the handover reports it as not transferred.
            return retain(PtyError::Other(format!(
                "PTY session '{session_id}' reader did not park for handover; source retained"
            )));
        }
        // The hub snapshot must hold every chunk the reader already sent, or the successor reuses
        // their sequence numbers. The output pump publishes them; a pump that cannot catch up in
        // time leaves the session here rather than exporting a snapshot with a hole.
        if !session.await_output_published(EXPORT_READER_PARK_TIMEOUT) {
            return retain(PtyError::Other(format!(
                "PTY session '{session_id}' output was not published before handover; source retained"
            )));
        }
        match session.export_for_transfer_with_hub(hub) {
            Ok(export) => Ok(export),
            // A failed export leaves the session untouched and the predecessor keeps serving it, so
            // give the reader back rather than leaving it parked for a handover that did not happen.
            Err(error) => retain(error),
        }
    }

    /// The publish ack of `session_id`'s output channel, for the task that pumps it into the hub.
    pub fn take_publish_ack(&self, session_id: &str) -> Option<super::session::OutputPublishAck> {
        self.get_session(session_id)
            .map(|session| session.take_publish_ack())
    }

    /// Resumes the paused reader for a single session, if it was paused.
    pub fn resume_session_reader(&self, session_id: &str) -> bool {
        let Some(session) = self.get_session(session_id) else {
            return false;
        };
        let resumed = session.resume_reader();
        if resumed {
            self.lifecycle_wake.notify_one();
        }
        resumed
    }

    /// Resumes readers for all registered sessions that were paused.
    ///
    /// Returns the number of sessions that had a pending pause and were resumed.
    /// This is how a predecessor takes back sessions it exported to a successor that then failed.
    pub fn resume_paused_readers(&self) -> usize {
        let sessions: Vec<Arc<PtySession>> = self.sessions.read().values().cloned().collect();
        let mut resumed = 0;
        for session in sessions {
            if session.resume_reader() {
                resumed += 1;
            }
        }
        // A session handed back may have lost its receiver while it was exported, which no event
        // reports any more: one watcher pass re-checks it.
        if resumed > 0 {
            self.lifecycle_wake.notify_one();
        }
        resumed
    }

    /// Non-unix stub for `export_session`.
    #[cfg(not(unix))]
    pub fn export_session(&self, _session_id: &str) -> Result<(), PtyError> {
        Err(PtyError::Other(
            "PTY export is only supported on Unix".into(),
        ))
    }

    /// Adopts an exported PTY session into this manager without spawning a command (design doc section 11 'PtyManager adoption').
    ///
    /// Rejects duplicate session IDs, restores output-hub state when an output hub is available,
    /// constructs the adopted session via `PtySession::adopt_from_transfer`, inserts it into the
    /// registry, marks it running, and starts lifecycle observation.
    #[cfg(unix)]
    pub fn adopt_transferred_session(
        &self,
        master: std::os::fd::OwnedFd,
        snapshot: PtySessionSnapshot,
    ) -> Result<mpsc::Receiver<Vec<u8>>, PtyError> {
        self.adopt_transferred(master, snapshot, false)
    }

    /// Like [`Self::adopt_transferred_session`], but reads nothing until
    /// [`Self::resume_paused_readers`]. Until the predecessor commits it may take the session back,
    /// and what was read here by then would be lost to everyone; unread, it waits in the PTY.
    #[cfg(unix)]
    pub fn adopt_transferred_session_held(
        &self,
        master: std::os::fd::OwnedFd,
        snapshot: PtySessionSnapshot,
    ) -> Result<mpsc::Receiver<Vec<u8>>, PtyError> {
        self.adopt_transferred(master, snapshot, true)
    }

    #[cfg(unix)]
    fn adopt_transferred(
        &self,
        master: std::os::fd::OwnedFd,
        snapshot: PtySessionSnapshot,
        reader_held: bool,
    ) -> Result<mpsc::Receiver<Vec<u8>>, PtyError> {
        let output_hub = self.output_hub.read().clone();
        let session_id = snapshot.session_id.clone();
        let mut owners = self.transfer_owners.lock();
        let expected = owners.get(&session_id).ok_or_else(|| {
            PtyError::Other(format!(
                "No authoritative predecessor identity for '{session_id}'; source retained"
            ))
        })?;
        validate_transfer_identity(expected, &snapshot)?;
        let mut registry = self.sessions.write();
        if snapshot
            .incarnation
            .as_deref()
            .map(str::is_empty)
            .unwrap_or(true)
        {
            return Err(PtyError::Other(format!(
                "PTY session '{session_id}' has no verifiable incarnation; source ownership retained"
            )));
        }
        if registry.contains_key(&session_id) {
            return Err(PtyError::Other(format!(
                "PTY session '{session_id}' already exists"
            )));
        }

        if let Some(hub) = &output_hub {
            if let Some(hub_snap) = snapshot.hub_snapshot.as_ref() {
                hub.import_session_state(&session_id, hub_snap.clone())
                    .map_err(|e| PtyError::Other(format!("Failed to import hub state: {e}")))?;
            } else {
                let _ = hub.register_session(&session_id);
                hub.record_initial_size(&session_id, snapshot.cols, snapshot.rows);
            }
        }

        let initial_state = snapshot.state.clone();
        let (session, rx) = PtySession::adopt_from_transfer(master, snapshot, reader_held)?;
        let session = Arc::new(session);

        if let Some(hub) = output_hub {
            session.set_output_hub(hub);
        }

        registry.insert(session_id.clone(), Arc::clone(&session));
        let spawn_watcher = !self
            .lifecycle_watcher_running
            .swap(true, std::sync::atomic::Ordering::AcqRel);
        owners.remove(&session_id);
        drop(registry);
        drop(owners);

        match initial_state {
            PtySessionState::Starting | PtySessionState::Running => {
                session.mark_running();
            }
            _ => {}
        }

        self.drive_lifecycle_watcher(spawn_watcher);
        Ok(rx)
    }

    /// Adopts from a complete `PtySessionExport` struct by splitting it into descriptor and snapshot.
    #[cfg(unix)]
    pub fn adopt_transferred_export(
        &self,
        export: PtySessionExport,
    ) -> Result<mpsc::Receiver<Vec<u8>>, PtyError> {
        let (master, snapshot) = export.into_parts();
        self.adopt_transferred_session(master, snapshot)
    }

    #[cfg(unix)]
    pub fn expect_transferred_owner(&self, expected: PtySessionSnapshot) -> Result<(), PtyError> {
        if expected
            .incarnation
            .as_ref()
            .is_none_or(|value| value.is_empty())
        {
            return Err(PtyError::Other(
                "Predecessor identity lacks an incarnation".into(),
            ));
        }
        self.transfer_owners
            .lock()
            .insert(expected.session_id.clone(), expected);
        Ok(())
    }

    /// Drops the predecessor identity record installed for a session this daemon then failed to
    /// adopt. Only a successful adopt removes the entry, so without this call a failed adopt would
    /// hold the moved snapshot in `transfer_owners` for the daemon's whole lifetime.
    #[cfg(unix)]
    pub fn forget_transferred_owner(&self, session_id: &str) {
        self.transfer_owners.lock().remove(session_id);
    }

    pub async fn relinquish_transferred_session(&self, session_id: &str) -> Result<(), PtyError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| PtyError::SessionNotFound(session_id.into()))?;
        if !session.begin_closing() {
            return Err(PtyError::Other(
                "Successor relinquish conflicts with session teardown".into(),
            ));
        }
        // The child keeps running under the other daemon (the predecessor after an aborted
        // adoption, the successor after a commit); the writer dropped below must not send it EOF,
        // and whoever watches this session end must not take it for an exit.
        session.mark_relinquished();
        session.keep_writer_from_sending_eof();
        session.release_paused_reader();
        session.close_output();
        if let Some(reader) = session.take_reader_task() {
            tokio::time::timeout(READER_SHUTDOWN_TIMEOUT, reader)
                .await
                .map_err(|_| {
                    PtyError::Other("Successor reader relinquish was not acknowledged".into())
                })?
                .map_err(|error| PtyError::Other(error.to_string()))?;
        }
        session.close_io();
        self.remove_from_registry(session_id);
        // A transferred local is relinquished on both aborted and committed handovers; neither
        // side may revoke here. Consume this incarnation's claim so the surviving adopted session
        // (or the resumed predecessor) remains the one that revokes on its final exit.
        let _ = session.claim_vault_revocation();
        Ok(())
    }
}

#[cfg(unix)]
fn validate_transfer_identity(
    expected: &PtySessionSnapshot,
    actual: &PtySessionSnapshot,
) -> Result<(), PtyError> {
    if expected.session_id != actual.session_id
        || expected.incarnation.is_none()
        || expected.incarnation != actual.incarnation
        || expected.pid != actual.pid
        || expected.pgid != actual.pgid
        || expected.worktree_path != actual.worktree_path
    {
        return Err(PtyError::Other(
            "Transferred identity domain differs from authoritative owner; source retained".into(),
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    /// Wall-clock bounds in this module are anti-hang devices, never a grade of how fast a loaded host
    /// is: each one waits on a state that either arrives or never does, so load can stretch the wait
    /// while a regression never arrives at all. Generous enough that a host at load average 100 still
    /// passes, and still finite, so a regression reports instead of hanging the suite.
    const LOAD_TOLERANT_BOUND: Duration = Duration::from_secs(60);

    /// The report a close makes when the KILL reap it runs after a TERM phase the child survives misses
    /// its own 1 s budget. That budget is a production wall-clock bound and no test may widen it, and a
    /// loaded host can miss it without any behaviour changing: the child was still killed and reaped.
    /// Tests that pin a phase of the close accept this report too, and assert the outcome that close
    /// exists to produce - the child gone, the reader ended, the registry clean - themselves, which is
    /// what keeps the tolerance from hiding a regression.
    const REAP_DEADLINE_REPORT: &str = "Timed out reaping killed PTY session";

    /// A close a test expects to complete: `Ok`, or the KILL reap deadline a loaded host can miss. Any
    /// other failure still fails the calling test.
    fn assert_close_completed(result: Result<(), PtyError>, context: &str) {
        if let Err(error) = result {
            let message = error.to_string();
            assert!(
                message.contains(REAP_DEADLINE_REPORT),
                "{context}: {message}"
            );
        }
    }

    /// A close a test expects to report a bounded failure naming `phase`: that report, or the KILL reap
    /// deadline that can legitimately preempt it on a loaded host. Reporting SUCCESS is the regression
    /// this guards, and it still fails here.
    fn assert_close_reported_phase(result: Result<(), PtyError>, phase: &str, context: &str) {
        let error = result.expect_err(context);
        let message = error.to_string();
        assert!(
            message.contains(phase) || message.contains(REAP_DEADLINE_REPORT),
            "{context}: expected a report naming '{phase}', got: {message}"
        );
    }

    /// Await a session's own end, bounded: the KILL escalation a close runs exists to produce it, and a
    /// close that reports the reap deadline still produces it a moment later, so the outcome is awaited
    /// rather than read at the instant the close returned. `is_alive` polls the child, which is what
    /// lets a reap nobody else is watching be observed at all.
    fn wait_until_session_ended(session: &PtySession) -> bool {
        let deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while session.is_alive() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// Whether the process this test spawned is still RUNNING.
    ///
    /// `kill(pid, 0)` answers "does this pid exist", which is a different question: a child the close
    /// killed but whose exit the host has not finished completing - and one nothing has reaped - keeps
    /// answering it for as long as the machine takes, so a wait built on it measures the host rather
    /// than the close. The kernel's own process state answers the question the tests are asking; `ps`
    /// is the portable door to it from here (production reads the same field through `kinfo_proc` and
    /// `procfs`, which are private to the session module).
    fn child_is_running(pid: u32) -> bool {
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            return false;
        }
        let state = match std::process::Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "state="])
            .output()
        {
            Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
            // The probe itself FAILED - `ps` is missing, not executable, or refused to run. That is
            // "cannot tell", and it must NOT be folded into the empty answer below: answering "not
            // running" for a host that cannot answer at all lets every wait built on this helper
            // report a stop it never observed, and the close tests pass with no evidence. Reporting
            // the child as still running sends that wait to its deadline instead, where the test
            // fails and says so.
            Err(_) => return true,
        };
        // A probe that RAN and printed nothing is a different answer from a probe that failed:
        // `ps -p <pid> -o state=` prints nothing when the pid does not exist, so an empty answer from
        // a successful probe means `ps` no longer sees the pid at all. `Z` is a zombie and `E` is a
        // process trying to exit; neither is running.
        !(state.is_empty() || state.starts_with('Z') || state.starts_with('E'))
    }

    /// Wait, bounded, for a child this test spawned to stop RUNNING, reaping it when the kernel has it
    /// ready for reaping - the test is its parent, so nothing else will.
    ///
    /// This is what a test asserts when it says the close left no shell behind. A shell that really
    /// survived the close is running, not a zombie or an exiting process, so that regression still
    /// fails here; what no longer fails is a host that is slow to finish a kill it did deliver.
    fn wait_until_child_stopped(pid: u32) -> bool {
        let deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
        loop {
            let mut status: libc::c_int = 0;
            let reaped = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
            if reaped == pid as libc::pid_t {
                return true;
            }
            if !child_is_running(pid) {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// An adopted session must know its slave tty like a spawned one does: slave-side input
    /// handling (termios, input flush, the full-queue Ctrl+C) depends on it after every handover.
    #[cfg(unix)]
    #[tokio::test]
    async fn adopted_session_keeps_its_slave_tty_name() {
        let source = super::PtyManager::new();
        let successor = super::PtyManager::new();
        let (id, _output) = source
            .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
            .unwrap();
        let spawned = source.get_session(&id).unwrap().slave_tty_name();
        assert!(spawned.is_some(), "a spawned session knows its slave tty");
        let export = source.export_session(&id).unwrap();
        successor
            .expect_transferred_owner(export.snapshot())
            .unwrap();
        let _adopted_output = successor.adopt_transferred_export(export).unwrap();
        let adopted = successor.get_session(&id).unwrap().slave_tty_name();
        let _ = successor.close_session(&id).await;
        assert_eq!(
            adopted, spawned,
            "the adopted session must keep the same slave tty"
        );
    }

    #[tokio::test]
    async fn pane_liveness_reader_rollback_rejected_identity_keeps_source_usable() {
        let source = super::PtyManager::new();
        let successor = super::PtyManager::new();
        let command = if cfg!(windows) {
            let mut command = portable_pty::CommandBuilder::new("cmd.exe");
            command.args(["/D", "/Q", "/K"]);
            command
        } else {
            portable_pty::CommandBuilder::new("/bin/sh")
        };
        let (id, mut output) = source.spawn(command, 80, 24).unwrap();
        #[cfg(unix)]
        {
            let export = source.export_session(&id).unwrap();
            let mut expected = export.snapshot();
            expected.incarnation = Some("wrong-owner".into());
            successor.expect_transferred_owner(expected).unwrap();
            assert!(successor.adopt_transferred_export(export).is_err());
            assert_eq!(source.resume_paused_readers(), 1);
        }
        #[cfg(not(unix))]
        assert!(source.export_session(&id).is_err());
        let observed = async {
            let mut bytes = Vec::new();
            while let Some(chunk) = output.recv().await {
                bytes.extend_from_slice(&chunk);
                if bytes
                    .windows(b"REJECTED_SOURCE_USABLE".len())
                    .any(|window| window == b"REJECTED_SOURCE_USABLE")
                {
                    return;
                }
            }
            panic!("source output ended before marker");
        };
        let trigger = async {
            let input: &[u8] = if cfg!(windows) {
                b"echo REJECTED_SOURCE_USABLE\r\n"
            } else {
                b"printf 'REJECTED_SOURCE_%s\\n' 'USABLE'\n"
            };
            source.write_input(&id, input).unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(observed, trigger);
        })
        .await
        .unwrap();
        source.close_session(&id).await.unwrap();
    }

    #[test]
    fn pane_liveness_identity_rejects_wrong_incarnation_and_domain() {
        let expected = crate::session::PtySessionSnapshot {
            session_id: "session".into(),
            incarnation: Some("owner-a".into()),
            pid: Some(1),
            pgid: Some(1),
            cols: 80,
            rows: 24,
            worktree_path: Some(std::path::PathBuf::from("workspace")),
            state: crate::PtySessionState::Running,
            hub_snapshot: None,
            suspension_receipt: None,
            vault_principal: None,
        };
        let mut export = expected.clone();
        export.incarnation = Some("owner-b".into());
        assert!(super::validate_transfer_identity(&expected, &export).is_err());
        export = expected.clone();
        export.worktree_path = Some(std::path::PathBuf::from("other-workspace"));
        assert!(super::validate_transfer_identity(&expected, &export).is_err());
        assert!(super::validate_transfer_identity(&expected, &expected).is_ok());
    }

    /// run-q08 Q08: two consecutive aborted handovers (MissingFdKind, then GetsocknameMismatch)
    /// left the predecessor with SESSION_NOT_FOUND for its local session. Each abort makes the
    /// candidate relinquish the session it adopted and the predecessor resume it; the candidate's
    /// relinquish must never act on the PTY the predecessor still owns, so after both the shell
    /// still answers and a third export still offers it.
    #[tokio::test]
    async fn two_aborted_handovers_leave_the_predecessor_owning_and_serving_its_session() {
        let source = super::PtyManager::new();
        let (id, mut output) = source
            .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
            .expect("spawn PTY session");
        for round in 1..=2 {
            let candidate = super::PtyManager::new();
            let export = source
                .export_session(&id)
                .expect("predecessor exports its session");
            candidate
                .expect_transferred_owner(export.snapshot())
                .expect("owner record");
            let _adopted = candidate
                .adopt_transferred_export(export)
                .expect("candidate adopts");
            candidate
                .relinquish_transferred_session(&id)
                .await
                .unwrap_or_else(|error| {
                    panic!("round {round}: candidate relinquish failed: {error}")
                });
            assert_eq!(
                source.resume_paused_readers(),
                1,
                "round {round}: predecessor resumes the session"
            );
        }
        let third = source
            .export_session(&id)
            .expect("a third transfer still exports the session");
        drop(third);
        assert_eq!(source.resume_paused_readers(), 1);
        source
            .write_input(&id, b"printf 'AFTER_ABORTS_%s\\n' 'SERVED'\n")
            .expect("predecessor still accepts input");
        let served = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            let mut bytes = Vec::new();
            while let Some(chunk) = output.recv().await {
                bytes.extend_from_slice(&chunk);
                if bytes
                    .windows(b"AFTER_ABORTS_SERVED".len())
                    .any(|w| w == b"AFTER_ABORTS_SERVED")
                {
                    return Ok(());
                }
            }
            Err(String::from_utf8_lossy(&bytes).into_owned())
        })
        .await
        .expect("bounded wait for the marker");
        assert!(
            served.is_ok(),
            "the predecessor's shell ended after the aborts: {served:?}"
        );
        assert!(
            source.get_session(&id).is_some(),
            "the predecessor still owns the session"
        );
        source.close_session(&id).await.ok();
    }

    #[tokio::test]
    async fn pane_liveness_reader_rollback_missing_successor_cannot_acknowledge() {
        let successor = super::PtyManager::new();
        assert!(successor
            .relinquish_transferred_session("not-owned")
            .await
            .is_err());
    }

    /// 2026-10-27: a predecessor letting go of 14 handed-over quiet shells timed out on 11 of them
    /// ("Successor reader relinquish was not acknowledged"), 2 s each and one after another, while
    /// CommitHandoverOk waited behind them, so the GUI got DAEMON_BUSY for about 20 s. A spawned
    /// session's reader sat in `poll` on a silent PTY with nothing to wake it. The relinquish of an
    /// exported, silent session must now return Ok, which it does only after the reader joined.
    #[tokio::test]
    async fn relinquishing_an_exported_silent_session_wakes_its_polling_reader() {
        let manager = super::PtyManager::new();
        let mut cmd = portable_pty::CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "sleep 30"]);
        let (id, _output) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let session = manager.get_session(&id).expect("session registered");
        let pid = session.pid().expect("child pid");
        // `sleep 30` writes nothing, so once the reader issued its read it can only be in `poll`.
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while session.reader_phase() != "before-read" {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the reader never issued its first read"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let export = manager
            .export_session(&id)
            .expect("export pauses the reader");
        manager
            .relinquish_transferred_session(&id)
            .await
            .expect("the polling reader of a silent session acknowledges the relinquish");
        assert!(
            !manager.has_session(&id),
            "the relinquished session leaves the registry"
        );
        assert_eq!(
            unsafe { libc::kill(pid as i32, 0) },
            0,
            "the relinquish must not end the shell"
        );
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
        drop(export);
    }

    /// A handover on 2026-09-26 moved 18 of 20 sessions; the two casualties left no trace.
    /// Part of why a failed export is unrecoverable was this ordering: the reader was stopped
    /// BEFORE the export was attempted, so a session whose export failed stayed registered with a
    /// dead reader - alive to `list_sessions`, silent to the user, and unrecoverable by the
    /// predecessor that was still supposed to be serving it.
    #[tokio::test]
    async fn a_failed_export_leaves_the_session_readable_by_the_predecessor() {
        let manager = PtyManager::new();
        let cmd = CommandBuilder::new("/bin/sh");
        let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");

        let session = manager
            .get_session(&session_id)
            .expect("session registered");
        assert!(
            !session.is_reader_finished(),
            "a freshly spawned session must have a live reader"
        );

        // Force the export to fail the way it fails in the field: the master descriptor is gone,
        // so there is nothing to hand the successor.
        //
        // `close_io` also drops the writer, and the writer's drop sends `\n` + VEOF so a closed
        // pane's shell sees EOF. Here that EOF would make `/bin/sh` exit, the slave would close,
        // and the reader would end on its own - a second, unrelated way for `reader_finished` to
        // flip, racing the assertion below and winning whenever the host is loaded. Switching the
        // EOF off leaves the export as the only thing that could stop the reader: the reader reads
        // through its own duplicates of the master, so the shell stays alive and the reader stays
        // in `poll` for as long as nothing stops it.
        session.keep_writer_from_sending_eof();
        session.close_io();
        let failed = manager.export_session(&session_id);
        assert!(
            failed.is_err(),
            "exporting a session with no master must fail"
        );
        assert!(
            !session.is_reader_finished(),
            "a FAILED export must leave the reader running: this session is staying with the \
             predecessor, and stopping its reader silently strands it"
        );

        // The shell is still alive (see above), so this close runs its TERM/KILL phases.
        let close = tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id))
            .await
            .expect("close must be bounded");
        assert_close_completed(close, "close session after failed export");
    }

    /// The other half of the same lifecycle: a session whose export FAILED is still this daemon's
    /// to close, and that close must end its reader instead of leaving one parked behind.
    ///
    /// On Windows this is the case the retained interrupt handle exists for: the master is already
    /// gone, so nothing left on the session can reach the reader without it.
    #[tokio::test]
    async fn a_session_whose_export_failed_still_closes_and_ends_its_reader() {
        let manager = PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
            .expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        // Force the export to fail the way it fails in the field: the master descriptor is gone.
        // No EOF from the dropped writer, so the shell cannot end the reader by exiting before the
        // assertion below; only the export or the close may (see the test above).
        session.keep_writer_from_sending_eof();
        session.close_io();
        let failed = manager.export_session(&session_id);
        assert!(
            failed.is_err(),
            "exporting a session with no master must fail"
        );
        assert!(
            !session.is_reader_finished(),
            "a failed export must leave the reader running"
        );

        let close = tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id))
            .await
            .expect("close must be bounded");
        assert_close_completed(close, "a session whose export failed must still close");
        assert!(
            !manager.has_session(&session_id),
            "a closed session leaves the registry"
        );

        // The reader holds the last output sender, so this channel closing is the exact moment the
        // reader thread exited - an event to await, not a delay to wait out.
        let ended = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(ended.is_ok(), "close left the reader running");
        assert!(
            session.is_reader_finished(),
            "close must end the session's reader"
        );
    }

    /// Regression: a close must end the reader even when it does not own the reader's join handle.
    ///
    /// The lifecycle watcher takes that handle at startup for every spawned session, so the close
    /// path's join has nothing to take and returns immediately. Reading that as "the reader ended"
    /// let a close report success while the reader was still parked - and a parked reader holds the
    /// last output sender, so the exit record was never written and the machine lifecycle timed out.
    #[tokio::test]
    async fn a_close_ends_the_reader_even_when_the_join_handle_was_taken() {
        let manager = PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
            .expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        // Stand in for the lifecycle watcher: take the handle before the close, exactly as
        // `start_lifecycle_watcher` does, and keep it out of the close path's reach. Dropping a
        // JoinHandle detaches, so the reader keeps running - which is the point.
        let taken = session.take_reader_task();
        assert!(
            taken.is_some(),
            "a spawned session's reader handle is takeable"
        );

        let close = tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id))
            .await
            .expect("close must be bounded");
        assert_close_completed(close, "close must not report a reader that would not stop");
        assert!(
            !manager.has_session(&session_id),
            "a closed session leaves the registry"
        );
        assert!(
            session.is_reader_finished(),
            "close must end the reader even when the join handle was taken from it"
        );
        let ended = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(
            ended.is_ok(),
            "close left the reader holding the output sender"
        );
        drop(taken);
    }

    /// A SUCCESSFUL export pauses the reader so the successor can own the stream, WITHOUT
    /// setting reader_finished so the lifecycle watcher does not kill the child process.
    #[tokio::test]
    async fn a_successful_export_pauses_the_reader_without_finishing_it() {
        let manager = PtyManager::new();
        let cmd = CommandBuilder::new("/bin/sh");
        let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        let export = manager
            .export_session(&session_id)
            .expect("export succeeds");

        // Crucial invariant: reader must NOT be finished, because that is the exact predicate
        // the lifecycle watcher uses to close and kill the child process.
        assert!(
            !session.is_reader_finished(),
            "export must pause the reader without setting reader_finished"
        );

        // Write input to trigger reader activity so it observes pause_requested
        manager
            .write_input(&session_id, b"\n")
            .expect("write input to session");

        // Await the reader's own act - it parks only once the export and the input have reached it -
        // under a bound that reports a regression instead of hanging on one, not one that grades a
        // loaded host.
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        let mut paused = false;
        while tokio::time::Instant::now() < deadline {
            if session.is_reader_paused() {
                paused = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            paused,
            "the reader never parked after the export and the input"
        );

        drop(export);
        let _ = manager.close_session(&session_id).await;
    }

    /// A reader blocked in its output send must not make the export refuse.
    ///
    /// The regression this guards: `export_session` waits for the reader to reach its PARK, and a
    /// reader that the child has filled the output channel under cannot reach it - the pause check is
    /// at the top of the loop and this reader is inside `blocking_send`, holding a chunk it has
    /// ALREADY taken off the master. Keying the refusal on the park alone therefore refused a
    /// handover that was perfectly safe: the predecessor had no read in flight, so nothing it could
    /// do would consume the successor's bytes. Worse, it was a live regression - this exact fixture is
    /// what `a_pause_release_is_not_readable_as_the_readers_end` builds, and that test started failing
    /// with "reader did not park for handover; source retained".
    ///
    /// The distinction the export needs is phase, not park: a reader in `before-send` has already
    /// completed its `read` and is stalled in `blocking_send` on a full channel, so it cannot issue
    /// another one; a reader in `before-read` may be inside the syscall, and one that is `starting`
    /// has not yet run the check that keeps it from issuing one. `after-read` and `after-send` are
    /// left out on purpose - they are microsecond transitions that reach the park on their own, so
    /// waiting for the park is both cheap and a stronger proof than inferring it from a snapshot. So
    /// the assertion is that the export RETURNS, and that it returns for the phase reason rather than
    /// because the reader happened to park: `is_reader_paused` is asserted false, or the park would
    /// have satisfied the wait and this test would pass without exercising the phase check at all.
    #[tokio::test]
    async fn an_export_succeeds_while_the_reader_is_blocked_in_its_send() {
        let manager = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "exec yes"]);
        let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");
        // The reader runs at most the bounded queue (about 1 MiB) ahead of its output pump.
        assert_eq!(rx.max_capacity(), crate::session::OUTPUT_QUEUE_CHUNKS);

        // `yes` fills the output channel and nothing receives from it, so the reader ends up blocked
        // in its send with the next chunk in hand. Only a receive frees a slot, so once the channel is
        // full and the reader is in its send it stays there: it can reach neither its pause point nor
        // its own end, which is what makes the export below a deterministic experiment rather than a
        // race against the reader's scheduling.
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while !(rx.len() == rx.max_capacity() && session.reader_phase() == "before-send") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the reader never blocked in its send on a full output channel"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // The export must complete: a send-blocked reader holds a chunk it already read, and the
        // pause it has not reached is exactly why it cannot issue another read.
        let export = manager
            .export_session(&session_id)
            .expect("export succeeds while the reader is held in its send");
        assert!(
            !session.is_reader_paused(),
            "the fixture did not start from a send-blocked reader, so the park check could have \
             satisfied the export instead of the phase check this test is about"
        );
        assert_eq!(
            session.reader_phase(),
            "before-send",
            "the reader must still be held in its send when the export returns"
        );

        drop(export);
        // The channel has to be drained for the held send to complete, so the close can end the
        // reader; otherwise this test would leave a blocking thread parked on a full channel.
        let drained = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let _ = manager.close_session(&session_id).await;
        let _ = tokio::time::timeout(LOAD_TOLERANT_BOUND, drained).await;
    }

    /// A handover must not consume output the successor owns.
    ///
    /// The regression this guards: after a graceful replacement the successor adopts the session,
    /// attach/history/live output all work, the first input write returns OK - and its echo never
    /// arrives. The predecessor's reader was left with a read in flight (a pause that only set a flag
    /// cannot recall one), so it completed with the next bytes the child printed - the echo of the
    /// successor's own write - and forwarded them to a hub no client is subscribed to. The successor
    /// reads the same master through its own duplicate and never sees them.
    ///
    /// The assertion is on the bytes, not on timing: after the export has returned, the test writes
    /// to the master through a FRESH duplicate and reads the echo from another fresh duplicate. If
    /// the paused predecessor reader still had a read in flight it consumes the echo, and the reads
    /// below find nothing. A predecessor that is parked has no read, so the echo is still there for
    /// the successor's duplicate to read.
    #[tokio::test]
    async fn an_exported_reader_leaves_the_successors_output_on_the_master() {
        let manager = PtyManager::new();
        // `cat` is chosen deliberately: it prints nothing until it is given input, so a predecessor
        // reader that has not been woken is provably sitting in `poll`, and `is_reader_paused()`
        // below is a deterministic witness of the export instead of a race with a shell prompt.
        let (session_id, _rx) = manager
            .spawn(CommandBuilder::new("/bin/cat"), 80, 24)
            .expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        let export = manager
            .export_session(&session_id)
            .expect("export succeeds");
        assert!(
            session.is_reader_paused(),
            "export must return only once the predecessor reader is parked"
        );

        // A duplicate of the master standing in for the successor, taken from the exported fd, and a
        // separate one for writing, so neither end of this probe is the session's own reader.
        use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd};
        let master = export.master_fd.as_raw_fd();
        let dup = |fd: BorrowedFd<'_>| -> std::fs::File {
            let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            assert!(
                dup >= 0,
                "dup the master: {}",
                std::io::Error::last_os_error()
            );
            unsafe { std::fs::File::from_raw_fd(dup) }
        };
        let mut writer = dup(unsafe { BorrowedFd::borrow_raw(master) });
        let mut reader = dup(unsafe { BorrowedFd::borrow_raw(master) });

        // The tty echoes what it is given and `cat` copies it, so this marker can only come back
        // from the child through the master.
        const MARKER: &[u8] = b"PREDECESSOR_LOST_THIS\n";
        std::io::Write::write_all(&mut writer, MARKER).expect("write to the master");

        // The echo is the child's output, so it is awaited on a state that arrives or never does.
        // Reading with a bounded poll on this duplicate is that wait: nothing else consumes these
        // bytes, so an arrival is conclusive and a timeout is a loss, not a slow host.
        let want = &MARKER[..MARKER.len() - 1];
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        let mut seen = Vec::new();
        while tokio::time::Instant::now() < deadline {
            let mut pending = [libc::pollfd {
                fd: reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            let ready = unsafe { libc::poll(pending.as_mut_ptr(), 1, 50) };
            if ready <= 0 {
                continue;
            }
            let mut buf = [0u8; 256];
            match std::io::Read::read(&mut reader, &mut buf) {
                Ok(0) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("read the echo: {error}"),
            }
            if seen.windows(want.len()).any(|window| window == want) {
                break;
            }
        }
        assert!(
            seen.windows(want.len()).any(|window| window == want),
            "the paused predecessor reader consumed the successor's output; \
             the successor's duplicate saw only {:?}",
            String::from_utf8_lossy(&seen)
        );

        drop(export);
        let _ = manager.close_session(&session_id).await;
    }

    #[tokio::test]
    async fn the_predecessor_does_not_close_a_session_it_exported() {
        let manager = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "sleep 30"]);
        let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");
        let pid = session.pid().expect("session pid must exist");

        let export = manager
            .export_session(&session_id)
            .expect("export succeeds");

        // The observation window is legitimate here because the behaviour under test is the absence
        // of a close: no watcher pass, event or fallback poll, may close the exported session.
        let observation_duration = EXIT_FALLBACK_POLL_INTERVAL;
        let start = tokio::time::Instant::now();
        while start.elapsed() < observation_duration {
            assert!(
                manager.has_session(&session_id),
                "predecessor manager must retain exported session during handover"
            );
            assert_eq!(
                unsafe { libc::kill(pid as i32, 0) },
                0,
                "exported child process must remain alive"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Clean up with SIGKILL to the pid and drop(export)
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
        drop(export);
        let _ = manager.close_session(&session_id).await;
    }

    async fn await_reader_eof(session: &Arc<PtySession>) {
        let notify = session.reader_finished_notify();
        tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if session.is_reader_finished() {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("the reader must reach EOF");
    }

    async fn await_removal(manager: &PtyManager, session_id: &str) {
        let removal = manager.removal_notify();
        tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            loop {
                let notified = removal.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !manager.has_session(session_id) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("the session must leave the registry");
    }

    /// The exit is reported by the OS event with the child's own status: no lifecycle tick sits
    /// between the child ending (which is what ends its reader) and the report.
    #[tokio::test]
    async fn a_child_exit_reports_its_status_within_100ms() {
        let manager = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "exit 7"]);
        cmd.cwd(std::env::temp_dir());
        let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");
        await_reader_eof(&session).await;
        let eof_at = tokio::time::Instant::now();
        await_removal(&manager, &session_id).await;
        let reported_after = eof_at.elapsed();
        assert_eq!(session.state(), PtySessionState::Exited { code: Some(7) });
        let watch = match session.child_exit_watch() {
            ChildExitWatch::Event(_) => "event",
            ChildExitWatch::Exited => "exited",
            ChildExitWatch::Poll => "poll",
        };
        assert!(
            reported_after < Duration::from_millis(100),
            "the exit must be reported within 100ms, took {reported_after:?} (watch: {watch})"
        );
    }

    /// A child that closes its terminal and keeps running is reported when the process exits, not
    /// at the reader's EOF, and the watcher neither ticks nor spins meanwhile (the teardown spin
    /// fixed in perf-cpu-mem-20261127 stays fixed).
    #[tokio::test]
    async fn a_child_that_closes_its_terminal_is_reported_on_exit_not_on_eof() {
        let manager = PtyManager::new();
        let release = std::env::temp_dir().join(format!("ferryx-pty-exit-{}", Uuid::new_v4()));
        // On macOS `/bin/sh` is bash, and bash and zsh open `/dev/tty` at startup. On Darwin a
        // session that opened its controlling terminal through `/dev/tty` keeps the slave open
        // after every descriptor is closed, so the master never reads EOF while the child lives.
        // dash never opens `/dev/tty`, so closing 0-2 really closes its terminal.
        #[cfg(target_os = "macos")]
        let shell = "/bin/dash";
        #[cfg(not(target_os = "macos"))]
        let shell = "/bin/sh";
        assert!(
            std::path::Path::new(shell).exists(),
            "{shell} is required to run a child that closes its terminal"
        );
        let mut cmd = CommandBuilder::new(shell);
        cmd.args([
            "-c",
            "exec 0<&- 1>&- 2>&-; while [ ! -e \"$0\" ]; do sleep 0.02; done; exit 7",
            release.to_str().expect("utf-8 temp path"),
        ]);
        cmd.cwd(std::env::temp_dir());
        let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");
        await_reader_eof(&session).await;
        let counters = || {
            (
                manager
                    .lifecycle_watcher_passes
                    .load(std::sync::atomic::Ordering::Relaxed),
                manager
                    .lifecycle_watcher_timer_wakes
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        };
        let (passes_at_eof, timer_wakes_at_eof) = counters();
        // Time is the behaviour under test: a periodic tick (250 ms before, or the 1 s fallback)
        // would wake the watcher by its timer over this window, a spin would add thousands of
        // passes. Only the watcher's first pass and the EOF wake may land after the counts above
        // were read: the child can close its terminal before the new watcher has run at all.
        tokio::time::sleep(EXIT_FALLBACK_POLL_INTERVAL + Duration::from_millis(100)).await;
        let (passes, timer_wakes) = counters();
        let idle_passes = passes - passes_at_eof;
        assert!(
            manager.has_session(&session_id) && session.state() == PtySessionState::Running,
            "EOF must not close a running child, state {:?}",
            session.state()
        );
        assert_eq!(
            timer_wakes - timer_wakes_at_eof,
            0,
            "the watcher woke by timer while the child kept running"
        );
        assert!(
            idle_passes <= 2,
            "the watcher made {idle_passes} passes while the child kept running"
        );
        std::fs::write(&release, b"").expect("release the child");
        await_removal(&manager, &session_id).await;
        let _ = std::fs::remove_file(&release);
        assert_eq!(session.state(), PtySessionState::Exited { code: Some(7) });
    }

    /// Repeated interruptions: fifty spawn/exit cycles, each of which empties the registry and so
    /// retires and restarts the watcher, then fifty sessions exiting at once, all report their own
    /// status.
    #[tokio::test]
    async fn fifty_rapid_spawn_exit_cycles_all_report_their_status() {
        let manager = PtyManager::new();
        for _ in 0..50 {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", "exit 7"]);
            cmd.cwd(std::env::temp_dir());
            let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
            let session = manager
                .get_session(&session_id)
                .expect("session registered");
            await_removal(&manager, &session_id).await;
            assert_eq!(session.state(), PtySessionState::Exited { code: Some(7) });
        }
        let mut sessions = Vec::new();
        for _ in 0..50 {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", "exit 7"]);
            cmd.cwd(std::env::temp_dir());
            let (session_id, rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
            let session = manager
                .get_session(&session_id)
                .expect("session registered");
            sessions.push((session_id, session, rx));
        }
        for (session_id, session, _rx) in &sessions {
            await_removal(&manager, session_id).await;
            assert_eq!(session.state(), PtySessionState::Exited { code: Some(7) });
        }
        assert_eq!(manager.session_count(), 0);
    }

    #[tokio::test]
    async fn resume_paused_readers_hands_an_exported_session_back() {
        let manager = PtyManager::new();
        let cmd = CommandBuilder::new("/bin/sh");
        let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");

        let export = manager
            .export_session(&session_id)
            .expect("export succeeds");

        assert_eq!(
            manager.resume_paused_readers(),
            1,
            "resume_paused_readers must resume the single exported session"
        );

        // Write a command whose OUTPUT marker is split so the echoed input never contains it
        manager
            .write_input(&session_id, b"printf 'RESUMED_%s\\n' 'MARKER'\n")
            .expect("write command");

        let mut accumulated = Vec::new();
        let mut marker_found = false;
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                Ok(Some(chunk)) => {
                    accumulated.extend_from_slice(&chunk);
                    let text = String::from_utf8_lossy(&accumulated);
                    if text.contains("RESUMED_MARKER") {
                        marker_found = true;
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        assert!(
            marker_found,
            "assembled RESUMED_MARKER must appear in output, proving reader resumed: {}",
            String::from_utf8_lossy(&accumulated)
        );

        assert_eq!(
            manager.resume_paused_readers(),
            0,
            "second resume_paused_readers must return 0"
        );

        drop(export);
        let _ = manager.close_session(&session_id).await;
    }

    /// Runs `body` on a private runtime whose shutdown is bounded, so a reader thread that outlives its
    /// session reports instead of hanging the test. The shutdown's own duration is deliberately NOT
    /// asserted: it measures how fast a loaded host is, not whether the reader was released, and the
    /// caller asserts the release itself.
    fn with_bounded_runtime<T, F: std::future::Future<Output = T>>(body: F) -> T {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let outcome = rt.block_on(body);
        rt.shutdown_background();
        outcome
    }

    #[test]
    fn closing_an_exported_session_releases_its_paused_reader() {
        // The event this test exists to observe is the reader's own end: the close releases the park the
        // reader is waiting on, the reader returns from it and finishes, and the output channel - held
        // by the reader alone once the close gives its own sender up - closes. Both are asserted, so a
        // close that leaves the park unreleased fails here instead of merely taking longer.
        let (released, reader_finished) = with_bounded_runtime(async {
            let manager = PtyManager::new();
            let (session_id, mut rx) = manager
                .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
                .expect("spawn PTY session");
            let session = manager
                .get_session(&session_id)
                .expect("session registered");
            let _export = manager
                .export_session(&session_id)
                .expect("export succeeds");
            let close = manager.close_session(&session_id).await;
            assert_close_completed(close, "close exported session");
            let released = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
                while rx.recv().await.is_some() {}
            })
            .await
            .is_ok();
            (released, session.is_reader_finished())
        });
        assert!(reader_finished, "close left the paused reader running");
        assert!(
            released,
            "a paused reader outlived its closed session: its output channel never closed"
        );
    }

    #[test]
    fn dropping_an_exported_session_releases_its_paused_reader() {
        // Once the session is gone the reader holds the last sender, so the output channel
        // closes exactly when the reader thread exits. A reader still parked keeps it open, and
        // the bounded wait turns that into a failure instead of a hang.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let (released, child_pid) = rt.block_on(async {
            let manager = PtyManager::new();
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", "sleep 30"]);
            let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
            let session = manager
                .get_session(&session_id)
                .expect("session registered");
            let child_pid = session.pid();
            let export = manager
                .export_session(&session_id)
                .expect("export succeeds");
            // The tty echo wakes the reader so it reaches the pause point and parks. A parked
            // reader raises no event, so its flag is the only thing to wait on.
            manager
                .write_input(&session_id, b"\n")
                .expect("write input");
            let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
            while !session.is_reader_paused() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "reader never parked after export"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Let go of the session the way the lifecycle watcher's exit arms do: out of the
            // registry with no close_io, so only Drop can release the parked reader.
            manager.remove_from_registry(&session_id);
            drop(session);
            drop(export);
            let released = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
                while rx.recv().await.is_some() {}
            })
            .await
            .is_ok();
            (released, child_pid)
        });
        if let Some(pid) = child_pid {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
        // Never wait on a reader that may still be parked: a failing run must report, not hang.
        rt.shutdown_background();
        assert!(
            released,
            "a paused reader outlived its dropped session: its output channel never closed"
        );
    }

    use super::*;

    #[tokio::test]
    async fn close_escalates_term_ignoring_process_group_and_reaps_bounded_without_touching_sibling(
    ) {
        let manager = PtyManager::new();

        let mut stubborn_cmd = CommandBuilder::new("/bin/sh");
        stubborn_cmd.arg("-c");
        stubborn_cmd.arg("trap '' TERM; sleep 30");
        let (stubborn_id, _stubborn_rx) = manager
            .spawn(stubborn_cmd, 80, 24)
            .expect("spawn TERM-resistant session");
        let stubborn_session = manager
            .get_session(&stubborn_id)
            .expect("stubborn session registered");

        let mut sibling_cmd = CommandBuilder::new("/bin/sh");
        sibling_cmd.arg("-c");
        sibling_cmd.arg("sleep 30");
        let (sibling_id, _sibling_rx) = manager
            .spawn(sibling_cmd, 80, 24)
            .expect("spawn sibling session");

        tokio::time::sleep(Duration::from_millis(100)).await;
        let close_result =
            tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&stubborn_id))
                .await
                .expect("close must be bounded");
        // The escalation this test guards is proven by the child's own state below, not by the
        // close's return: the KILL reap runs on a 1 s production budget a loaded host can miss, and
        // the close reports that deadline rather than `Ok` when it does. The enclosing bound is what
        // keeps the close from hanging, so its duration is not measured again here.
        //
        // Reaping is asserted HERE, on the close's own success and before anything below polls the
        // child: `wait_until_session_ended` reads the child through `is_alive`, which reaps an exited
        // child as a side effect, so an assertion taken after that wait cannot tell a child this
        // close reaped from one nobody did.
        match close_result {
            Ok(()) => assert!(
                stubborn_session.is_reaped(),
                "a close that reports success must have reaped its child"
            ),
            Err(error) => assert_close_completed(
                Err(error),
                "TERM-resistant close should escalate and succeed",
            ),
        }
        assert!(
            wait_until_session_ended(&stubborn_session),
            "closed child must be reaped"
        );
        assert!(!manager.has_session(&stubborn_id));
        assert!(manager.has_session(&sibling_id));
        assert!(manager.is_alive(&sibling_id).expect("sibling state"));

        manager
            .close_session(&sibling_id)
            .await
            .expect("cleanup sibling session");
    }

    #[tokio::test]
    async fn close_after_interrupt_still_succeeds_via_escalation_and_reap() {
        let manager = PtyManager::new();
        let (session_id, _rx) = manager.spawn_shell(80, 24).expect("spawn shell");
        let session = manager
            .get_session(&session_id)
            .expect("shell session registered");

        manager
            .signal(&session_id, TerminalSignal::Interrupt)
            .expect("send interrupt through PTY");
        tokio::time::sleep(Duration::from_millis(100)).await;

        let close = tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id))
            .await
            .expect("close after interrupt must be bounded");
        // As in the TERM-resistant close above: the reap is asserted on the close's own success,
        // before the wait below polls - and therefore reaps - the child itself.
        match close {
            Ok(()) => assert!(
                session.is_reaped(),
                "a close that reports success must have reaped its child"
            ),
            Err(error) => assert_close_completed(
                Err(error),
                "close after interrupt must succeed after escalation",
            ),
        }

        assert!(
            wait_until_session_ended(&session),
            "closed shell must be reaped"
        );
        assert!(!manager.has_session(&session_id));
    }

    #[test]
    fn utf8_locale_override_injected_when_environment_selects_no_locale() {
        let empty: fn(&str) -> Option<std::ffi::OsString> = |_| None;
        let (key, value) = utf8_locale_override(empty).expect("override must be produced");
        assert_eq!(key, "LANG");
        assert!(value.ends_with("UTF-8"), "locale must be UTF-8: {value}");
        if cfg!(target_os = "macos") {
            assert_eq!(value, "en_US.UTF-8");
        }
    }

    #[test]
    fn utf8_locale_override_respects_explicit_locale_variables() {
        let cases: [(&str, &str); 3] = [
            ("LANG", "ko_KR.UTF-8"),
            ("LC_ALL", "en_US.UTF-8"),
            ("LC_CTYPE", "UTF-8"),
        ];
        for (set_key, set_value) in cases {
            let lookup = move |k: &str| {
                if k == set_key {
                    Some(std::ffi::OsString::from(set_value))
                } else {
                    None
                }
            };
            assert!(
                utf8_locale_override(lookup).is_none(),
                "explicit {set_key} must suppress the override"
            );
        }

        let empty_lang = |k: &str| (k == "LANG").then(std::ffi::OsString::new);
        assert!(
            utf8_locale_override(empty_lang).is_some(),
            "empty LANG must not suppress the override"
        );
    }

    #[test]
    fn utf8_locale_override_is_absent_on_windows() {
        // ConPTY shells read the console code page, not LANG, so a Windows pane must receive no
        // override at all. The decision is asserted on every host, not only on Windows.
        let empty: fn(&str) -> Option<std::ffi::OsString> = |_| None;
        assert_eq!(utf8_locale_override_for(empty, true), None);

        let with_lang = |k: &str| (k == "LANG").then(|| std::ffi::OsString::from("ko_KR.UTF-8"));
        assert_eq!(utf8_locale_override_for(with_lang, true), None);

        // The unix branch is untouched: with no locale in the environment the override lands.
        assert!(utf8_locale_override_for(empty, false).is_some());
    }

    #[test]
    fn apply_session_env_sets_worktree_and_session_variables() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        apply_session_env(
            &mut cmd,
            "session-test-42",
            "/path/to/worktree",
            Some("ws-42"),
        );
        assert_eq!(
            cmd.get_env("FERRYX_SESSION_ID").and_then(|s| s.to_str()),
            Some("session-test-42")
        );
        assert_eq!(
            cmd.get_env("FERRYX_WORKTREE_PATH").and_then(|s| s.to_str()),
            Some("/path/to/worktree")
        );
        assert_eq!(
            cmd.get_env("FERRYX_WORKSPACE_ID").and_then(|s| s.to_str()),
            Some("ws-42")
        );

        let mut cmd_no_ws = CommandBuilder::new("/bin/sh");
        apply_session_env(&mut cmd_no_ws, "session-test-42", "/path/to/worktree", None);
        assert_eq!(cmd_no_ws.get_env("FERRYX_WORKSPACE_ID"), None);

        let mut cmd_empty_ws = CommandBuilder::new("/bin/sh");
        apply_session_env(
            &mut cmd_empty_ws,
            "session-test-42",
            "/path/to/worktree",
            Some(""),
        );
        assert_eq!(cmd_empty_ws.get_env("FERRYX_WORKSPACE_ID"), None);
    }

    #[test]
    fn apply_session_env_normalizes_a_verbatim_windows_worktree_path() {
        // Windows canonicalization yields verbatim paths, and a pane's consumer reads this
        // variable as literal path text, so the prefix must never reach the environment.
        let mut cmd = CommandBuilder::new("/bin/sh");
        apply_session_env(
            &mut cmd,
            "session-test-42",
            r"\\?\C:\repo\.ferryx-worktrees\ws\slug",
            None,
        );
        assert_eq!(
            cmd.get_env("FERRYX_WORKTREE_PATH").and_then(|s| s.to_str()),
            Some(r"C:\repo\.ferryx-worktrees\ws\slug")
        );

        // A verbatim UNC path keeps its share and loses the prefix.
        let mut unc = CommandBuilder::new("/bin/sh");
        apply_session_env(
            &mut unc,
            "session-test-42",
            r"\\?\UNC\server\share\wt",
            None,
        );
        assert_eq!(
            unc.get_env("FERRYX_WORKTREE_PATH").and_then(|s| s.to_str()),
            Some(r"\\server\share\wt")
        );

        // A plain path stays byte-identical, so unix panes cannot change.
        let mut plain = CommandBuilder::new("/bin/sh");
        apply_session_env(&mut plain, "session-test-42", "/path/to/worktree", None);
        assert_eq!(
            plain
                .get_env("FERRYX_WORKTREE_PATH")
                .and_then(|s| s.to_str()),
            Some("/path/to/worktree")
        );
    }

    #[tokio::test]
    async fn test_pty_export_adopt_roundtrip_continuity_resize_liveness() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let predecessor_hub = Arc::new(TerminalOutputHub::new(4096));
        let predecessor_manager = PtyManager::new().with_output_hub(Arc::clone(&predecessor_hub));

        // 1. Spawn a real PTY session through the predecessor manager
        let cmd = CommandBuilder::new("/bin/sh");
        let (session_id, mut pred_rx) = predecessor_manager
            .spawn(cmd, 80, 24)
            .expect("spawn PTY session");

        predecessor_hub.register_session(&session_id);
        predecessor_hub.record_initial_size(&session_id, 80, 24);

        // Predecessor output pump to hub
        let p_hub = Arc::clone(&predecessor_hub);
        let p_id = session_id.clone();
        let pred_pump = tokio::spawn(async move {
            while let Some(chunk) = pred_rx.recv().await {
                p_hub.publish(&p_id, chunk);
            }
        });

        // 2. Write input before handover and wait for output to be recorded in hub
        predecessor_manager
            .write_input(&session_id, b"echo pre_handover_marker_12345\n")
            .expect("write input to predecessor");

        let mut pre_handover_found = false;
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while tokio::time::Instant::now() < deadline {
            if let Some(att) = predecessor_hub.subscribe(&session_id) {
                let text = String::from_utf8_lossy(&att.0);
                if text.contains("pre_handover_marker_12345") {
                    pre_handover_found = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            pre_handover_found,
            "predecessor hub must capture pre-handover output"
        );

        // 3. Export session for transfer
        let export = predecessor_manager
            .export_session(&session_id)
            .expect("export session");

        assert_eq!(export.session_id, session_id);
        assert_eq!(export.cols, 80);
        assert_eq!(export.rows, 24);
        assert!(export.pid.is_some(), "exported session must have child PID");
        assert!(
            export.hub_snapshot.is_some(),
            "exported session must have hub snapshot"
        );
        assert!(
            export.master_raw_fd >= 0,
            "duplicated master fd must be valid"
        );

        // Export now pauses the predecessor's reader, so calling stop_reader is no longer needed -
        // and calling it would stop that reader for good (a stop request plus an abort), which is
        // what re-arms the watcher that closes the session and kills the transferred child.
        pred_pump.abort();

        // 4. Setup successor manager with its own TerminalOutputHub
        let successor_hub = Arc::new(TerminalOutputHub::new(4096));
        let successor_manager = PtyManager::new().with_output_hub(Arc::clone(&successor_hub));

        // 5. Test duplicate-id adoption rejection
        // Duplicate the master fd to test duplicate adoption attempt
        let dup_raw =
            unsafe { libc::fcntl(export.master_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        assert!(dup_raw >= 0);
        let dup_fd = unsafe { OwnedFd::from_raw_fd(dup_raw) };

        let (master_fd, snapshot) = export.into_parts();
        let snapshot_clone = snapshot.clone();
        successor_manager
            .expect_transferred_owner(snapshot.clone())
            .expect("predecessor identity");

        // First adoption succeeds
        let mut succ_rx = successor_manager
            .adopt_transferred_session(master_fd, snapshot)
            .expect("adopt transferred session into successor");

        // Second adoption with the same session id MUST be rejected
        let dup_result = successor_manager.adopt_transferred_session(dup_fd, snapshot_clone);
        assert!(
            dup_result.is_err(),
            "adoption with duplicate session_id must be rejected"
        );

        // Successor output pump to successor hub
        let s_hub = Arc::clone(&successor_hub);
        let s_id = session_id.clone();
        let succ_pump = tokio::spawn(async move {
            while let Some(chunk) = succ_rx.recv().await {
                s_hub.publish(&s_id, chunk);
            }
        });

        // 6. Assert input write -> output continuity through the hub
        // Successor hub already imported historical chunks from predecessor!
        let initial_attachment = successor_hub
            .subscribe(&session_id)
            .expect("successor hub must have imported session");
        let initial_text = String::from_utf8_lossy(&initial_attachment.0);
        assert!(
            initial_text.contains("pre_handover_marker_12345"),
            "successor hub must retain pre-handover output continuity"
        );

        // Now write new input through the adopted session
        successor_manager
            .write_input(&session_id, b"echo post_handover_continuity_67890\n")
            .expect("write input to adopted session");

        let mut post_handover_found = false;
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while tokio::time::Instant::now() < deadline {
            if let Some(att) = successor_hub.subscribe(&session_id) {
                let text = String::from_utf8_lossy(&att.0);
                if text.contains("post_handover_continuity_67890") {
                    post_handover_found = true;
                    // Verify continuity: both markers exist in the same continuous hub history
                    assert!(
                        text.contains("pre_handover_marker_12345"),
                        "hub history must contain pre-handover marker alongside post-handover marker"
                    );
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            post_handover_found,
            "successor hub must receive post-handover output from adopted PTY"
        );

        // 7. Assert resize works on adopted session
        successor_manager
            .resize(&session_id, 120, 35)
            .expect("resize adopted session");
        let adopted_session = successor_manager
            .get_session(&session_id)
            .expect("get adopted session");
        assert_eq!(adopted_session.get_size(), (120, 35));

        // 8. Assert adopted session liveness is observable
        assert!(
            successor_manager
                .is_alive(&session_id)
                .expect("liveness check"),
            "adopted session must be reported alive while shell is running"
        );
        assert!(
            adopted_session.is_alive(),
            "adopted session object must report alive"
        );

        // Terminate adopted process and observe liveness transition to false
        successor_manager
            .signal(&session_id, TerminalSignal::Kill)
            .expect("send kill signal to adopted process");

        let mut observed_exit = false;
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while tokio::time::Instant::now() < deadline {
            if !adopted_session.is_alive() {
                observed_exit = true;
                break;
            }
            match successor_manager.is_alive(&session_id) {
                Ok(false) => {
                    observed_exit = true;
                    break;
                }
                Err(PtyError::SessionNotFound(_)) => {
                    observed_exit = true;
                    break;
                }
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        assert!(observed_exit, "adopted session exit must be observable");

        succ_pump.abort();
    }

    async fn poll_master_readable(fd: std::os::unix::io::RawFd, timeout: Duration) -> bool {
        tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                let timeout_ms = remaining
                    .as_millis()
                    .min(libc::c_int::MAX as u128) as libc::c_int;
                let mut pending = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut pending, 1, timeout_ms) };
                if ready > 0 {
                    return (pending.revents & libc::POLLIN) != 0;
                }
                if ready < 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    return false;
                }
            }
        })
        .await
        .expect("poll master readability")
    }

    /// A handover that is not committed leaves the session with the predecessor, and with it all the
    /// session printed while the successor held it.
    #[tokio::test]
    async fn an_adoption_that_is_undone_leaves_the_output_to_the_predecessor() {
        let predecessor = PtyManager::new();
        let (session_id, mut output) = predecessor
            .spawn(CommandBuilder::new("/bin/cat"), 80, 24)
            .expect("spawn cat");
        let (master, snapshot) = predecessor
            .export_session(&session_id)
            .expect("export session")
            .into_parts();
        let successor = PtyManager::new();
        successor
            .expect_transferred_owner(snapshot.clone())
            .expect("predecessor identity");
        let mut taken = successor
            .adopt_transferred_session_held(master, snapshot)
            .expect("adopt session");
        let adopted = successor
            .get_session(&session_id)
            .expect("adopted session");
        // Printed while the successor holds the session: the terminal echoes it at once.
        successor
            .write_input(&session_id, b"held\n")
            .expect("write to cat");
        // Wait until the echo is actually readable on the master and the reader is parked before
        // giving the session back: without the hold, a running reader would consume the echo and
        // never park, instead of passing by timing luck.
        let master_fd = adopted.raw_master_fd().expect("adopted master fd");
        assert!(
            poll_master_readable(master_fd, LOAD_TOLERANT_BOUND).await,
            "echo must become readable on the master during the hold"
        );
        let parked = {
            let adopted = Arc::clone(&adopted);
            tokio::task::spawn_blocking(move || adopted.await_reader_parked(LOAD_TOLERANT_BOUND))
                .await
                .expect("wait for held reader to park")
        };
        assert!(parked, "held reader must park without reading the echo");
        successor
            .relinquish_transferred_session(&session_id)
            .await
            .expect("give the session back");
        assert_eq!(taken.recv().await, None, "nothing was read from it");

        assert_eq!(predecessor.resume_paused_readers(), 1);
        let mut seen = Vec::new();
        tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while !String::from_utf8_lossy(&seen).contains("held") {
                seen.extend(output.recv().await.expect("the predecessor reads on"));
            }
        })
        .await
        .expect("the predecessor shows what was printed meanwhile");
        let _ = predecessor.close_session(&session_id).await;
    }

    /// A shell that prints its last lines and exits while the successor holds the adopted session
    /// must not lose those lines to the lifecycle watcher's exit pass: once the commit resumes
    /// paused readers, the reader drains the buffered tail before natural exit closes the session.
    #[tokio::test]
    async fn a_shell_that_prints_and_exits_during_the_hold_keeps_its_last_lines_after_commit() {
        let predecessor = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("stty -echo; printf 'READY\\n'; read line; printf 'LAST_LINE_1\\nLAST_LINE_2\\n'; exit 0");
        let (session_id, mut pred_output) = predecessor.spawn(cmd, 80, 24).expect("spawn shell");
        let mut pred_seen = Vec::new();
        tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while !String::from_utf8_lossy(&pred_seen).contains("READY") {
                pred_seen.extend(pred_output.recv().await.expect("shell announces READY"));
            }
        })
        .await
        .expect("shell must announce READY before export");

        let (master, snapshot) = predecessor
            .export_session(&session_id)
            .expect("export session")
            .into_parts();
        let successor = PtyManager::new();
        successor
            .expect_transferred_owner(snapshot.clone())
            .expect("predecessor identity");
        let mut succ_output = successor
            .adopt_transferred_session_held(master, snapshot)
            .expect("adopt session held");
        let adopted = successor
            .get_session(&session_id)
            .expect("adopted session");
        let parked = {
            let adopted = Arc::clone(&adopted);
            tokio::task::spawn_blocking(move || adopted.await_reader_parked(LOAD_TOLERANT_BOUND))
                .await
                .expect("wait for held reader to park")
        };
        assert!(parked, "held reader must park before the shell exits");

        #[cfg(not(target_os = "macos"))]
        let pid = adopted.pid().expect("adopted child pid");
        #[cfg(not(target_os = "macos"))]
        let exit_obs = ferryx_foundation::util::process_exit::ExitWatch::observe(pid);
        // Trigger the shell to print its final lines and exit during the hold.
        successor
            .write_input(&session_id, b"go\n")
            .expect("release the shell");
        // On macOS, ttyclose holds back a shell's exit until the master drains its buffered
        // output, so only non-macOS targets wait for the exit before resuming the held reader.
        #[cfg(not(target_os = "macos"))]
        match exit_obs {
            Ok(ferryx_foundation::util::process_exit::ExitObservation::Watch(watch)) => {
                tokio::time::timeout(LOAD_TOLERANT_BOUND, watch.exited())
                    .await
                    .expect("shell exit watch timed out")
                    .expect("shell exit watch failed");
            }
            Ok(ferryx_foundation::util::process_exit::ExitObservation::Exited) => {}
            _ => {
                let exited = tokio::task::spawn_blocking(move || {
                    let deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
                    while child_is_running(pid) {
                        if std::time::Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::yield_now();
                    }
                    true
                })
                .await
                .expect("wait for shell exit");
                assert!(exited, "shell never exited during hold");
            }
        }
        let master_fd = adopted.raw_master_fd().expect("adopted master fd");
        assert!(
            poll_master_readable(master_fd, LOAD_TOLERANT_BOUND).await,
            "last lines must be buffered on the master during the hold"
        );

        // Drive at least one lifecycle watcher pass while the session is still held: without the
        // pause guard in `drive_lifecycle_watcher`, this pass finalizes the exit immediately and
        // releases the paused reader without draining the buffered lines.
        let passes_before = successor
            .lifecycle_watcher_passes
            .load(std::sync::atomic::Ordering::Acquire);
        successor.lifecycle_wake.notify_one();
        let watcher_ran = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while successor
                .lifecycle_watcher_passes
                .load(std::sync::atomic::Ordering::Acquire)
                <= passes_before
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        assert!(watcher_ran, "lifecycle watcher must run during the hold");
        assert!(
            successor.has_session(&session_id),
            "held session must stay registered until commit resumes its reader"
        );
        assert!(
            adopted.is_reader_paused(),
            "held reader must remain parked during the hold even after child exit"
        );

        // Commit: resume paused readers and verify the full tail is delivered before EOF.
        let removal = successor.removal_notify();
        assert_eq!(successor.resume_paused_readers(), 1);
        let mut seen = Vec::new();
        tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while let Some(chunk) = succ_output.recv().await {
                seen.extend_from_slice(&chunk);
            }
        })
        .await
        .expect("resumed reader must drain last lines and close");
        let text = String::from_utf8_lossy(&seen);
        assert_eq!(
            text.matches("LAST_LINE_1").count(),
            1,
            "LAST_LINE_1 printed before exit during the hold must appear once: {text:?}"
        );
        assert_eq!(
            text.matches("LAST_LINE_2").count(),
            1,
            "LAST_LINE_2 printed before exit during the hold must appear once: {text:?}"
        );

        // After draining, the lifecycle watcher finishes removing the exited session.
        tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while successor.has_session(&session_id) {
                let notified = removal.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !successor.has_session(&session_id) {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("exited adopted session must be cleaned up after commit");
        let _ = predecessor.close_session(&session_id).await;
    }

    /// An adopted child is never this daemon's child, so its wait status cannot be read. Its exit
    /// used to be recorded as `Some(0)` - a success the shell may never have had. It must end as
    /// `Exited { code: None }` (unknown), and the hub's Exit-frame source must report no code.
    #[tokio::test]
    async fn adopted_child_exit_is_unknown_not_success() {
        let predecessor = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("read line; exit 3");
        let (session_id, _pred_rx) = predecessor.spawn(cmd, 80, 24).expect("spawn shell");
        let export = predecessor
            .export_session(&session_id)
            .expect("export session");
        let (master_fd, snapshot) = export.into_parts();

        let successor_hub = Arc::new(TerminalOutputHub::new(4096));
        let successor = PtyManager::new().with_output_hub(Arc::clone(&successor_hub));
        successor
            .expect_transferred_owner(snapshot.clone())
            .expect("predecessor identity");
        let _succ_rx = successor
            .adopt_transferred_session(master_fd, snapshot)
            .expect("adopt session");
        let adopted = successor.get_session(&session_id).expect("adopted session");

        let removal = successor.removal_notify();
        successor
            .write_input(&session_id, b"go\n")
            .expect("release the shell");
        tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while successor.has_session(&session_id) {
                let notified = removal.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !successor.has_session(&session_id) {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("the adopted shell's exit must be observed");

        assert_eq!(adopted.state(), PtySessionState::Exited { code: None });
        assert_eq!(successor_hub.exit_code(&session_id), None);
        // The predecessor is the real parent; it alone may reap the shell.
        drop(predecessor);
    }

    /// Regression: closing an adopted session whose shell is running a foreground job.
    ///
    /// Job control puts the foreground job in its own process group. Handover used to record
    /// that job's group (`tcgetpgrp`) as the session's group, so Close sent TERM/KILL to the
    /// job only, the shell survived, and Close failed with "Timed out reaping killed PTY
    /// session". The shell and its job ignore TERM and HUP, so only a KILL that actually
    /// reaches each group lets Close succeed and leaves nothing behind.
    #[tokio::test]
    async fn close_adopted_session_reaps_shell_running_a_foreground_job() {
        let predecessor = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("trap '' TERM HUP; set -m; sleep 300; sleep 300");
        let (session_id, _pred_rx) = predecessor.spawn(cmd, 80, 24).expect("spawn shell");
        let session = predecessor
            .get_session(&session_id)
            .expect("session registered");
        let shell_pid = session.pid().expect("shell pid");

        // Wait until the job owns the terminal from a group other than the shell's.
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        let job_group = loop {
            if let Ok(Some(group)) = session.foreground_process_group() {
                if group != shell_pid {
                    break group;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "foreground job never took the terminal"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        let export = predecessor
            .export_session(&session_id)
            .expect("export session");
        assert_eq!(
            export.pgid,
            Some(shell_pid),
            "handover must record the shell's group, not the foreground job's"
        );

        // Adopt a record as older daemons wrote it: the job's group in place of the shell's.
        let (master_fd, mut snapshot) = export.into_parts();
        snapshot.pgid = Some(job_group);
        let successor = PtyManager::new();
        successor
            .expect_transferred_owner(snapshot.clone())
            .expect("authoritative fixture owner");
        let _succ_rx = successor
            .adopt_transferred_session(master_fd, snapshot)
            .expect("adopt session");

        let close = tokio::time::timeout(LOAD_TOLERANT_BOUND, successor.close_session(&session_id))
            .await
            .expect("close must be bounded");
        assert_close_completed(close, "close must reap the adopted shell");

        assert!(!successor.has_session(&session_id));
        // The shell and its job are proven gone by their own process state, under a bound that reports
        // a regression instead of grading a loaded host: a close that reported the reap deadline still
        // killed them, and a close that signalled only one group leaves the other alive indefinitely.
        let shell = crate::session::AdoptedProcess {
            pid: shell_pid,
            process_group: None,
        };
        let deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while shell.is_alive() {
            if std::time::Instant::now() >= deadline {
                panic!("the adopted shell must be gone after close");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // The job ignores the SIGHUP a dying session leader sends, so it only goes away if
        // Close signalled the foreground group as well.
        let deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
        let job = crate::session::AdoptedProcess {
            pid: job_group,
            process_group: None,
        };
        while unsafe { libc::kill(-(job_group as i32), 0) } == 0 && job.is_alive() {
            if std::time::Instant::now() >= deadline {
                unsafe { libc::kill(-(job_group as i32), libc::SIGKILL) };
                panic!("close left the foreground job running");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = session.kill();
    }

    /// Regression: a successor daemon is never the adopted shell's parent, so it cannot reap
    /// it. An exited-but-unreaped process still answers `kill(pid, 0)`; liveness must report
    /// it dead instead of letting Close wait out its reap timeout.
    #[test]
    fn adopted_process_is_not_alive_once_it_is_a_zombie() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("300")
            .spawn()
            .expect("spawn child");
        let adopted = crate::session::AdoptedProcess {
            pid: child.id(),
            process_group: None,
        };
        assert!(adopted.is_alive(), "running child must be alive");

        child.kill().expect("kill child");
        // Deliberately not reaped: the child stays a zombie of this process.
        let deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while adopted.is_alive() {
            assert!(
                std::time::Instant::now() < deadline,
                "a killed, unreaped child must stop reporting alive"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        child.wait().expect("reap child");
    }

    /// The master release is OBSERVED and BOUNDED, and a release the blocking pool never runs is
    /// REPORTED rather than read as a completed close.
    ///
    /// The pool is a thread budget, not a duration bound: with every blocking thread busy the release
    /// sits in the queue and the master stays alive with its ConPTY handle open. The release seam used
    /// to discard the handle it created, so that condition was indistinguishable from a release that
    /// had run - which is exactly what the observation added here removes.
    #[test]
    fn a_master_release_the_blocking_pool_never_runs_is_reported() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("build the test runtime");
        // Occupy the single blocking thread for the whole test, so every blocking task the close
        // hands to the pool - the master release among them - queues instead of running. The occupier
        // also reports when it lets the thread go, so the test can prove the pool was free before the
        // runtime was dropped: a runtime dropped while the thread is still held shutdown-drops the
        // closures it queued, which is the very path this test exists to exercise.
        let (occupied_tx, occupied_rx) = std::sync::mpsc::channel();
        let (free_tx, free_rx) = std::sync::mpsc::channel();
        let (released_tx, released_rx) = std::sync::mpsc::channel();
        rt.spawn_blocking(move || {
            let _ = occupied_tx.send(());
            let _ = free_rx.recv();
            let _ = released_tx.send(());
        });
        occupied_rx
            .recv()
            .expect("the only blocking thread is occupied");

        let (result, session, child_pid) = rt.block_on(async {
            let manager = PtyManager::new();
            let (session_id, _rx) = manager
                .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
                .expect("spawn PTY session");
            let session = manager
                .get_session(&session_id)
                .expect("session registered");
            let child_pid = session
                .pid()
                .expect("a spawned session records its child pid");
            (manager.close_session(&session_id).await, session, child_pid)
        });
        free_tx.send(()).expect("free the blocking pool");
        released_rx
            .recv_timeout(LOAD_TOLERANT_BOUND)
            .expect("the blocking thread must be released before the runtime is dropped");

        assert_close_reported_phase(
            result,
            "master release",
            "a close whose master release the pool never ran must report it, not report success",
        );

        // The pool runs the closures it was holding as soon as the thread is free, and the session
        // reader is one of them: prove it ended rather than assume it, so the runtime is not dropped
        // under a reader that never ran.
        let reader_deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while !session.is_reader_finished() {
            assert!(
                std::time::Instant::now() < reader_deadline,
                "the reader the pool was holding never ran"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // The close killed and reaped the child itself; prove it is gone, by the pid this test
        // recorded at spawn - never by a pattern.
        assert!(
            wait_until_child_stopped(child_pid),
            "the close left the spawned shell running"
        );
    }

    /// The concurrent-close fence must cover the WHOLE close it waits on, not only the reader stages.
    ///
    /// A second close waits for the first to leave the registry, and that happens only after the TERM
    /// grace phase, the KILL+reap phase, the observed master release and the reader stages. A fence
    /// derived from the reader stages alone is shorter than the close it observes, so a second close
    /// reports a timeout against a close that is still legitimately in progress.
    #[test]
    fn a_close_does_not_queue_behind_the_readers_of_other_sessions() {
        // A reader parks in `read()` for the whole life of its session. On the runtime's blocking pool
        // each such reader holds one of the pool's threads for that whole time, so a pool smaller than
        // the number of live sessions leaves nothing for the close of the next one: its master release
        // and its reader both sit in the queue, and the close spends its release bound and its reader
        // bounds waiting for a thread instead of for the host. This test fills the pool with readers
        // ALONE - no artificial occupier, no delay - and requires the close of one more session to
        // complete inside its own fence.
        //
        // It fails on a pool-run reader: the third session's reader never runs, so the close reports
        // the master release the pool never ran. With the reader on a thread of its own the pool stays
        // free, the release runs, and the close completes.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .expect("build the test runtime");

        let verdict = rt.block_on(async {
            let manager = PtyManager::new();
            // The receivers are HELD, not dropped: a reader whose output receiver is gone ends on the
            // failed send and frees the pool thread it was holding, so letting them go here would
            // empty the pool on its own and the close below would have nothing to queue behind.
            let mut live = Vec::new();
            // Two sessions fill the whole pool with their readers. Each delivers one line, which is
            // the reader's own act and the proof that the thread it holds is the one it parks in.
            for probe in ["READER_ONE", "READER_TWO"] {
                let (session_id, mut rx) = manager
                    .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
                    .expect("spawn a PTY session");
                manager
                    .get_session(&session_id)
                    .expect("session registered")
                    .write_input(format!("echo {probe}\n").as_bytes())
                    .expect("write to the shell");
                let delivered = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
                    let mut seen = String::new();
                    while let Some(chunk) = rx.recv().await {
                        seen.push_str(&String::from_utf8_lossy(&chunk));
                        if seen.contains(probe) {
                            return true;
                        }
                    }
                    false
                })
                .await;
                assert_eq!(
                    delivered,
                    Ok(true),
                    "the pool must be holding this session's reader"
                );
                live.push((session_id, rx));
            }

            // The pool has no free thread now, so this session's reader is the one a saturated pool
            // leaves queued - which is exactly the state a close must not inherit.
            let (session_id, rx) = manager
                .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
                .expect("spawn the session under test");
            let held_under_test = rx;

            // Taken BEFORE the close: this is the state the close inherits. A reader that already
            // ended has freed its pool thread, so the close would have nothing to queue behind and
            // would prove nothing about the pool the readers share with it.
            for (open, _) in live.iter() {
                let session = manager.get_session(open).expect("session still registered");
                assert!(
                    !session.is_reader_finished(),
                    "both pool readers must still be parked when the close starts"
                );
            }

            let verdict = tokio::time::timeout(close_fence_for(TERM_GRACE_TIMEOUT), async {
                manager.close_session(&session_id).await
            })
            .await
            .expect("the close must not outlast its own fence");

            drop(held_under_test);
            for (open, _) in live {
                let _ = manager.close_session(&open).await;
            }
            verdict
        });

        assert_close_completed(
            verdict,
            "a close must not queue behind other sessions' readers",
        );
    }

    #[tokio::test]
    async fn a_concurrent_close_waits_out_the_whole_reap_and_reader_path() {
        let manager = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("trap '' HUP TERM; echo TRAP_READY; while true; do sleep 1; done");
        let (session_id, mut rx) = manager
            .spawn(cmd, 80, 24)
            .expect("spawn TERM-resistant session");
        let child_pid = manager
            .get_session(&session_id)
            .expect("session registered")
            .pid()
            .expect("a spawned session records its child pid");

        // Await the marker the child prints AFTER installing its TERM trap: an event, not a delay.
        // Without the trap the child would die on the first signal and the close would never reach
        // the reap phases this fence has to cover.
        let announced = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            let mut seen = String::new();
            while let Some(chunk) = rx.recv().await {
                seen.push_str(&String::from_utf8_lossy(&chunk));
                if seen.contains("TRAP_READY") {
                    return true;
                }
            }
            false
        })
        .await
        .expect("the child must announce its trap within the bound");
        assert!(
            announced,
            "the child never announced its installed TERM trap"
        );

        // The first close spends a whole grace phase refusing to die; the second arrives while it is
        // still in that phase and must wait for it rather than time out against it.
        let authorize: Arc<dyn Fn() -> Result<(), String> + Send + Sync> = Arc::new(|| Ok(()));
        let started = tokio::time::Instant::now();
        let (first, second) = tokio::join!(
            manager.close_authorized(
                &session_id,
                Duration::from_secs(6),
                authorize,
                ClosePurpose::Pane
            ),
            manager.close_session(&session_id),
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_secs(6),
            "the first close must spend its whole TERM grace phase, not {elapsed:?}"
        );
        // `Ok`, or the KILL reap deadline a loaded host can miss: the child's own state below is what
        // proves the escalation, and the second close below is what proves the fence.
        assert_close_completed(first, "the first close must escalate and succeed");
        second.expect("a second close must not time out against a close still in progress");
        assert!(
            !manager.has_session(&session_id),
            "a closed session leaves the registry"
        );

        // The close killed and reaped the child itself; prove it is gone rather than leave it behind,
        // by the pid this test recorded at spawn - never by a pattern.
        assert!(
            wait_until_child_stopped(child_pid),
            "the close left the spawned shell running"
        );
    }

    /// F-1: a concurrent close is fenced for the close ACTUALLY in flight, not for its own grace and
    /// not for the module default.
    ///
    /// The grace phase is a caller parameter, so a bound derived from the default one is short by the
    /// difference on every path that passes a longer one - here the production machine-close grace of
    /// 5 s, whose close cannot leave the registry before it has spent that whole phase. The waiting
    /// close is a plain `close_session` (1 s grace), so this is also the case a fence sized from the
    /// grace of the caller that arms it gets wrong.
    ///
    /// The bound itself is pinned by `the_close_fence_tracks_the_grace_the_close_runs_with`; this test
    /// drives the concurrent path end to end, and it is not by itself the pre-fix regression, because
    /// a fast reader lets the pre-fix 10 s constant outlast a 5 s grace.
    #[tokio::test]
    async fn a_concurrent_close_covers_the_grace_of_the_close_in_flight() {
        let manager = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("trap '' HUP TERM; echo TRAP_READY; while true; do sleep 1; done");
        let (session_id, mut rx) = manager
            .spawn(cmd, 80, 24)
            .expect("spawn a TERM-resistant session");

        // Await the marker the child prints AFTER installing its TERM trap: an event, not a delay.
        // Without the trap the child would die on the first signal and the close would never reach the
        // grace phase this fence has to cover.
        let announced = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            let mut seen = String::new();
            while let Some(chunk) = rx.recv().await {
                seen.push_str(&String::from_utf8_lossy(&chunk));
                if seen.contains("TRAP_READY") {
                    return true;
                }
            }
            false
        })
        .await
        .expect("the child must announce its trap within the bound");
        assert!(
            announced,
            "the child never announced its installed TERM trap"
        );

        // The production machine-close grace, so this exercises the same phase length the fence has to
        // cover on that path: a bound derived from the DEFAULT grace is 5 s short here.
        let grace = Duration::from_secs(5);

        let authorize: Arc<dyn Fn() -> Result<(), String> + Send + Sync> = Arc::new(|| Ok(()));
        let started = tokio::time::Instant::now();
        let (first, second) = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            tokio::join!(
                manager.close_authorized(&session_id, grace, authorize, ClosePurpose::Pane),
                manager.close_session(&session_id),
            )
        })
        .await
        .expect("both closes must be bounded");
        let elapsed = started.elapsed();

        assert!(
            elapsed >= grace,
            "the first close must spend its whole TERM grace phase, not {elapsed:?}"
        );
        // `Ok`, or the KILL reap deadline a loaded host can miss, exactly as in the whole-reap test:
        // the second close below is what carries this fence.
        assert_close_completed(first, "the first close must escalate and succeed");
        second.expect(
            "a second close must cover the grace of the close in flight, not its own or the default",
        );
        assert!(
            !manager.has_session(&session_id),
            "a closed session leaves the registry"
        );
    }
    /// A concurrent close must cover a close that spends its WHOLE bound, not only the phase deadlines
    /// that bound is nominally made of.
    ///
    /// The second close waits for the first to leave the registry, and the first leaves only after its
    /// TERM grace phase, the observed master release and both bounded reader stages. This test pins
    /// every one of those to its own bound, so the close in flight outlives the pre-v3 fence constant
    /// (10 s) and the second close can only return `Ok` if the fence is derived from the grace that
    /// close actually runs - recorded by the close itself - rather than from the waiting call's own 1 s
    /// or from a constant. On the pre-v3 constant, and on a fence sized from the waiting call's grace,
    /// the second close reports `Timed out waiting for concurrent close` instead.
    ///
    /// This is `#[test]` rather than `#[tokio::test]` because it builds and enters its own runtime:
    /// the close's master release and its reader are handed to the blocking pool, and occupying that
    /// pool's only thread is what pins those phases instead of letting them finish in milliseconds.
    ///
    /// The child cannot announce its installed TERM trap through the pane - the reader that would
    /// deliver the marker is queued on the pool this test occupies - so it announces through a file,
    /// and the wait for that file is a bounded poll of the child's own act, never a fixed delay.
    #[test]
    fn a_concurrent_close_covers_a_close_that_spends_its_whole_fence() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("build the test runtime");
        // Occupy the pool's only blocking thread BEFORE the session exists, so the reader this spawn
        // queues is one the pool never runs: a reader that never reads cannot end, and that is what
        // forces both reader stages of the close to their bound. The occupier reports when it lets the
        // thread go, so the test can prove the pool was free before the runtime was dropped.
        let (occupied_tx, occupied_rx) = std::sync::mpsc::channel();
        let (free_tx, free_rx) = std::sync::mpsc::channel();
        let (released_tx, released_rx) = std::sync::mpsc::channel();
        rt.spawn_blocking(move || {
            let _ = occupied_tx.send(());
            let _ = free_rx.recv();
            let _ = released_tx.send(());
        });
        occupied_rx
            .recv()
            .expect("the only blocking thread is occupied");

        // The readiness marker: the trap is installed before the child creates it, so its appearance
        // is the event that says a TERM will be survived. Removed first so a stale file cannot pass
        // for this child's own act.
        let marker = std::env::temp_dir().join(format!(
            "ferryx-close-fence-{}-{:?}.ready",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&marker);
        let marker_arg = marker.to_string_lossy().into_owned();

        // A 6 s grace, not the 5 s machine one: the close has to outlive the PRE-V3 constant
        // (10 s) on its pinned phases alone, and 6 s of grace plus the 2 s observed master release
        // and the bounded reader stage is what does that.
        let grace = Duration::from_secs(6);
        let (manager, session_id, session, child_pid, first, second, elapsed) =
            rt.block_on(async {
                let manager = PtyManager::new();
                let mut cmd = CommandBuilder::new("/bin/sh");
                cmd.arg("-c");
                cmd.arg("trap '' HUP TERM; touch \"$1\"; while true; do sleep 1; done");
                cmd.arg("ferryx-close-fence");
                cmd.arg(&marker_arg);
                let (session_id, _rx) = manager
                    .spawn(cmd, 80, 24)
                    .expect("spawn a TERM-resistant session");
                let session = manager
                    .get_session(&session_id)
                    .expect("session registered");
                let child_pid = session
                    .pid()
                    .expect("a spawned session records its child pid");

                // Subscribed to BEFORE the closes and bounded: the child's own act, never a delay.
                let ready_deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
                while !marker.exists() {
                    assert!(
                        std::time::Instant::now() < ready_deadline,
                        "the child never announced its installed TERM trap"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }

                let authorize: Arc<dyn Fn() -> Result<(), String> + Send + Sync> =
                    Arc::new(|| Ok(()));
                let started = tokio::time::Instant::now();
                let (first, second) = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
                    tokio::join!(
                        manager.close_authorized(&session_id, grace, authorize, ClosePurpose::Pane),
                        manager.close_session(&session_id),
                    )
                })
                .await
                .expect("both closes must be bounded");
                let elapsed = started.elapsed();
                (
                    manager, session_id, session, child_pid, first, second, elapsed,
                )
            });

        // Free the blocking thread, then prove the pool released it before the runtime is dropped: a
        // runtime dropped while its only blocking thread is held shutdown-drops the closures it
        // queued, which is not the path this test measures.
        free_tx.send(()).expect("free the blocking pool");
        released_rx
            .recv_timeout(LOAD_TOLERANT_BOUND)
            .expect("the blocking thread must be released before the runtime is dropped");

        // The close in flight cannot leave the registry before the phases THIS SETUP forces to run to
        // their bound elapse. This lower bound is what makes the second close's `Ok` a statement
        // about the fence rather than about how fast the host happens to be. Each term has a line of
        // the test above that pins it:
        //
        //   grace                  - the child runs `trap '' HUP TERM` and announces TRAP_READY, and
        //                            the wait for that marker is what proves the trap is installed,
        //                            so TERM cannot end it and the grace phase runs its full length.
        //   MASTER_RELEASE_TIMEOUT - `rt.spawn_blocking` above occupies the pool's ONLY blocking
        //                            thread (`max_blocking_threads(1)`) until `free_tx` is sent,
        //                            which happens after this close returns: the release this close
        //                            hands to that same pool cannot run, so the close waits its
        //                            whole bound for it.
        //
        // The reader stage is deliberately NOT a term. It was one while the reader queued on that
        // occupied pool, which is exactly what this change removes: the reader now has a thread of
        // its own, so once the child is killed its read ends and it finishes within a poll interval.
        // Asserting it here would pin a phase the setup no longer forces, and would fail for the
        // right implementation. Measured on this host: grace 6 s + release 2 s + reader ~0.3 s.
        assert!(
            elapsed >= grace + MASTER_RELEASE_TIMEOUT,
            "the close in flight must spend its whole bound, not {elapsed:?}"
        );
        // The saturated pool also leaves the release this close queued unrun, so that close reports
        // it: asserted rather than discarded, so a change to that report fails here instead of
        // passing silently.
        assert_close_reported_phase(
            first,
            "master release",
            "a close whose master release the pool never ran must report it",
        );
        second.expect(
            "a second close must cover a close that spends its whole bound, not time out against it",
        );
        assert!(
            !manager.has_session(&session_id),
            "a closed session leaves the registry"
        );

        // The pool runs what it was holding as soon as the thread is free, the queued reader among
        // it: prove it ended rather than assume it, so the runtime is not dropped under a reader that
        // never ran.
        let reader_deadline = std::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while !session.is_reader_finished() {
            assert!(
                std::time::Instant::now() < reader_deadline,
                "the reader the pool was holding never ran"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // The close killed and reaped the child itself; prove it is gone by the pid this test
        // recorded at spawn - never by a pattern.
        assert!(
            wait_until_child_stopped(child_pid),
            "the close left the spawned shell running"
        );

        // The readiness marker is this test's own artifact: remove it rather than leave it behind.
        let _ = std::fs::remove_file(&marker);
    }

    /// The fence is a function of the grace the close runs with, not a constant: a constant derived
    /// from the default grace is short by exactly that difference on every other path, which is how a
    /// second close came to report a timeout for a machine close that does happen.
    ///
    /// This is the regression that FAILS on the pre-fix code. There the bound was the module constant
    /// - `TERM_GRACE_TIMEOUT + KILL_REAP_TIMEOUT + MASTER_RELEASE_TIMEOUT + READER_SHUTDOWN_TIMEOUT *
    ///   READER_WAIT_STAGES` = 10 s - with no function of the grace at all, so the second assertion
    ///   below, which requires 19.14 s for the 5 s machine grace, cannot be satisfied by it.
    ///
    /// The poll quantization of the bounded waits is part of that sum: dropping those terms from
    /// `close_fence_for` (19 s here) fails the second assertion too, and so does dropping the
    /// scheduling allowance, which keeps either from being removed without a test noticing.
    #[test]
    fn the_close_fence_tracks_the_grace_the_close_runs_with() {
        let default_fence = close_fence_for(TERM_GRACE_TIMEOUT);
        let machine_fence = close_fence_for(Duration::from_secs(5));
        assert_eq!(
            machine_fence - default_fence,
            Duration::from_secs(5) - TERM_GRACE_TIMEOUT,
            "the fence must move with the grace it is derived from"
        );
        assert_eq!(
            machine_fence,
            Duration::from_secs(5)
                + KILL_REAP_TIMEOUT
                + MASTER_RELEASE_TIMEOUT
                + READER_SHUTDOWN_TIMEOUT * READER_WAIT_STAGES
                + REAP_POLL_INTERVAL * 2
                + READER_WAIT_POLL_INTERVAL * 2
                + CLOSE_FENCE_SCHEDULING_SLACK,
            "the fence must cover every phase the close runs after its grace phase"
        );
    }

    /// F-2: a master release the pool CANCELS is not a release.
    ///
    /// In the pinned tokio, `spawn_blocking` returns its handle unchanged when the pool is already
    /// shutting down, but `spawn_task` has already shutdown()-ed the task: the closure - and with it
    /// the master - is dropped inline on the thread that called it, and the handle resolves with a
    /// cancellation. Reading `is_ok()` off that wait reported a release that never ran as an observed
    /// one, on the very thread the seam exists to keep free.
    #[tokio::test]
    async fn a_master_release_the_pool_cancels_is_not_reported_as_a_release() {
        let manager = PtyManager::new();
        let (session_id, _rx) = manager
            .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
            .expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");
        let child_pid = session
            .pid()
            .expect("a spawned session records its child pid");

        // A pool that is ALREADY shutting down. Entering its handle makes it the current runtime for
        // the release below, so the release is handed to a pool that can only cancel it.
        let cancelled_pool = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("build the shutting-down runtime");
        let handle = cancelled_pool.handle().clone();
        cancelled_pool.shutdown_background();

        {
            let _entered = handle.enter();
            session.close_io();
        }

        // Observed from a live runtime: the cancelled handle resolves at once, and the report must not
        // read that cancellation as the pool having run the release.
        let observed = tokio::time::timeout(
            LOAD_TOLERANT_BOUND,
            session.observe_master_release(MASTER_RELEASE_TIMEOUT),
        )
        .await
        .expect("the observation must be bounded");
        assert_eq!(
            observed,
            Some(false),
            "a master release the pool cancelled must not be reported as a release that happened"
        );

        // The child is this session's own and the master is already gone, so the close is what ends
        // it. The result is ASSERTED rather than discarded, and the child is proven gone by the pid
        // this test recorded at spawn - never by a pattern - so a failing close fails this test
        // instead of being swallowed with a shell left behind.
        let closed = tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id))
            .await
            .expect("the close must be bounded");
        assert_close_completed(
            closed,
            "a session whose master release the pool cancelled must still close",
        );
        assert!(
            !manager.has_session(&session_id),
            "a closed session leaves the registry"
        );

        assert!(
            wait_until_child_stopped(child_pid),
            "the close left the spawned shell running"
        );
    }

    /// F-4: `stop_reader` must wake a reader parked by an export, not leave a thread nothing can wake.
    ///
    /// The park waits on `pause_released` and no longer observes `reader_finished`, so a stop that only
    /// set that flag left the parked reader parked forever while `is_reader_finished()` already
    /// reported true - a close would pass its first stage on the flag without ever ending the thread,
    /// and a parked reader holds the last output sender, which is the chain the pause split exists to
    /// break.
    #[tokio::test]
    async fn stopping_a_paused_reader_wakes_it_instead_of_leaving_it_parked() {
        let manager = PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
            .expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        // A successful export pauses the reader, and the echo of this input is what returns its read so
        // it reaches the pause point and parks there.
        let _export = manager
            .export_session(&session_id)
            .expect("export succeeds");
        session.write_input(b"\n").expect("wake the reader");

        let parked_deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while !session.is_reader_paused() {
            assert!(
                tokio::time::Instant::now() < parked_deadline,
                "the reader never parked at its pause point"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Out of the registry first: the lifecycle watcher closes a session whose reader flag is set,
        // and that close releases the park itself, which would answer the question this test asks
        // instead of letting the stop do it. The output sender this session holds is given up here too,
        // so the channel below closes on the READER sender alone, which is the reader thread.
        manager.remove_from_registry(&session_id);
        session.close_output();
        session.stop_reader();

        // The child is signalled through the session itself, so a failing run cannot leave a shell
        // behind; the parked reader is not reading, so this does not touch the park under test.
        session.kill().expect("kill the child");
        // Deliberately NOT waiting here for the child to be observed as exited. That wait measures the
        // HOST, not this test: the signal has already been sent above, and a child the kernel has not
        // finished tearing down - one parked in an uninterruptible syscall on a host at load average
        // 100 - keeps `poll_exit_code()` at `Ok(None)` for as long as that takes, which is a property of
        // the machine and not of `stop_reader`. The observable this test exists for is the reader's own
        // end, asserted below, and that does not depend on the child: `stop_reader` releases the park,
        // the reader returns from it and finishes, and the last output sender - the session gave up its
        // own above - drops with it.

        // The reader holds the last output sender, so this channel closing is the exact moment its
        // thread exited - an event to await, not a delay to wait out.
        let ended = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(
            ended.is_ok(),
            "stop_reader left a parked reader that nothing will wake"
        );
    }

    /// C1: a pause release must not be readable as the reader's end.
    ///
    /// `close_io` releases a reader parked by an export, and that release used to set
    /// `reader_finished` - the very flag `end_reader_after_close` stage 1 reads as proof the reader
    /// thread ended - so a session closed while paused could pass stage 1 on the release alone, with
    /// the reader still running. The release is now its own signal, and only the reader's own end sets
    /// that flag.
    ///
    /// The reader is held in its output send while the flag is read, because that is the one place
    /// the release cannot reach. A reader waiting in `poll` is woken by the release on purpose (the
    /// relinquish of a silent shell depends on it), meets the release at the top of its loop and
    /// genuinely ends - setting the flag as its own last act, correctly. An earlier version of this
    /// test left the reader in that `poll` and read the flag right after `close_io`, so it raced that
    /// legitimate end and failed whenever the woken reader was scheduled first.
    #[tokio::test]
    async fn a_pause_release_is_not_readable_as_the_readers_end() {
        let manager = PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "exec yes"]);
        let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        // `yes` fills the output channel and nothing receives from it, so the reader ends up blocked
        // in its send with the next chunk in hand. Only a receive frees a slot, so once the channel is
        // full and the reader is in its send it stays there until this test drains the channel: it
        // can reach neither its pause point nor its own end, and the flag asserted below can only have
        // been set by the release.
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        while !(rx.len() == rx.max_capacity() && session.reader_phase() == "before-send") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the reader never blocked in its send on a full output channel"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // A successful export pauses the reader so a successor can own the stream.
        let export = manager
            .export_session(&session_id)
            .expect("export succeeds");

        // The release runs inside `close_io`, exactly where the close path applies it.
        session.close_io();
        assert!(
            !session.is_reader_finished(),
            "the pause release was reported as the reader's end while the reader was still running"
        );
        assert_eq!(
            session.reader_phase(),
            "before-send",
            "the reader must still be held in its send when the flag is read"
        );

        // The session still closes, and the reader really ends there: the release did not strand it.
        // Draining the channel lets the held send complete; the reader then meets the release at the
        // top of its loop and ends, dropping its output sender.
        drop(export);
        let drained = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let close = tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id))
            .await
            .expect("close must be bounded");
        assert_close_completed(close, "a session released while paused must still close");
        assert!(
            !manager.has_session(&session_id),
            "a closed session leaves the registry"
        );
        assert!(
            session.is_reader_finished(),
            "the close must end the reader the release had unblocked"
        );
        let ended = tokio::time::timeout(LOAD_TOLERANT_BOUND, drained).await;
        assert!(
            matches!(ended, Ok(Ok(()))),
            "the reader's output sender outlived the close"
        );
    }

    /// Read a session's output until `tag` is followed by a complete decimal number, bounded, and
    /// return that number. The terminal echoes the typed command (`BG=$!`) before the shell runs it,
    /// so only digits after the tag count, and only once a non-digit ends them.
    async fn read_tagged_number(rx: &mut mpsc::Receiver<Vec<u8>>, tag: &str) -> u32 {
        let mut seen = String::new();
        let found = tokio::time::timeout(LOAD_TOLERANT_BOUND, async {
            loop {
                let chunk = rx.recv().await?;
                seen.push_str(&String::from_utf8_lossy(&chunk));
                for (index, _) in seen.match_indices(tag) {
                    let rest = &seen[index + tag.len()..];
                    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                    if !digits.is_empty() && rest.len() > digits.len() {
                        return Some(digits.parse::<u32>().expect("tagged number"));
                    }
                }
            }
        })
        .await;
        match found {
            Ok(Some(value)) => value,
            _ => panic!("never saw '{tag}<number>' in the output: {seen:?}"),
        }
    }

    /// An interactive bash with no startup files and no history file, so a test neither depends on
    /// nor writes the host user's shell state.
    fn interactive_bash() -> CommandBuilder {
        let mut cmd = CommandBuilder::new("/bin/bash");
        cmd.args(["--noprofile", "--norc", "-i"]);
        cmd.env("HISTFILE", "/dev/null");
        cmd
    }

    #[tokio::test]
    async fn close_preserves_a_background_job_that_ignores_hangup() {
        let manager = PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(interactive_bash(), 80, 24)
            .expect("spawn bash");
        manager
            .write_input(
                &session_id,
                b"sh -c 'trap \"\" HUP; echo READY=$$; exec sleep 300' &\n",
            )
            .expect("start hangup-resistant background job");
        // The child announces its own PID only after installing the HUP disposition.
        let job = read_tagged_number(&mut rx, "READY=").await;
        let close =
            tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id)).await;
        let survived = child_is_running(job);
        // Clean up only the exact fixture PID, even when the close assertion fails.
        let cleanup = std::process::Command::new("/bin/kill")
            .args(["-KILL", &job.to_string()])
            .output()
            .expect("clean up the recorded background job");
        assert!(
            cleanup.status.success() || !survived,
            "fixture cleanup failed"
        );
        assert_close_completed(
            close.expect("close must be bounded"),
            "close with HUP ignored",
        );
        assert!(
            survived,
            "closing a pane must not TERM/KILL its HUP-resistant background job"
        );
    }

    /// GAP-1: a shell that exits while a background job still holds the terminal open.
    ///
    /// The job keeps the slave side open, so the spawned reader never sees EOF and used to wait in
    /// `poll(-1)` with nothing able to wake it: the session's output never ended, and the reader
    /// thread leaked. The exit must be reported and the reader must end within 3 s.
    #[tokio::test]
    async fn shell_exit_with_a_background_job_holding_the_tty_reports_exit_and_ends_the_reader() {
        let manager = PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(CommandBuilder::new("/bin/sh"), 80, 24)
            .expect("spawn sh");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        manager
            .write_input(&session_id, b"sleep 300 & echo BG=$!\n")
            .expect("start background job");
        let job = read_tagged_number(&mut rx, "BG=").await;

        manager
            .write_input(&session_id, b"exit\n")
            .expect("exit the shell");
        let ended = tokio::time::timeout(Duration::from_secs(3), async {
            while rx.recv().await.is_some() {}
        })
        .await
        .is_ok();
        let reader_finished = session.is_reader_finished();
        let state = session.state();

        // The job is this test's to clean up. Killing it also closes the slave end a stuck reader
        // waits on, so a failing run reports instead of hanging the runtime's shutdown.
        unsafe { libc::kill(job as libc::pid_t, libc::SIGKILL) };

        assert!(
            ended,
            "the session's output never ended after the shell exited (reader stuck)"
        );
        assert!(reader_finished, "the reader task must have finished");
        assert!(
            matches!(state, PtySessionState::Exited { .. }),
            "the session must report its exit, got {state:?}"
        );
    }

    /// GAP-1: Close ends the shell's whole terminal session, background jobs included.
    ///
    /// Job control puts `sleep 300 &` in its own process group, which the close's TERM/KILL (shell
    /// group and foreground group only) never reached: the job survived its pane.
    #[tokio::test]
    async fn close_ends_a_background_job_of_the_shell() {
        let manager = PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(interactive_bash(), 80, 24)
            .expect("spawn bash");

        manager
            .write_input(&session_id, b"sleep 300 & echo BG=$!\n")
            .expect("start background job");
        let job = read_tagged_number(&mut rx, "BG=").await;
        assert!(
            child_is_running(job),
            "the background job must be running before the close"
        );

        let close = tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id))
            .await
            .expect("close must be bounded");
        assert_close_completed(close, "close with a background job");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut survived = child_is_running(job);
        while survived && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
            survived = child_is_running(job);
        }
        if survived {
            unsafe { libc::kill(job as libc::pid_t, libc::SIGKILL) };
        }
        assert!(
            !survived,
            "the background job {job} survived the close of its session"
        );
    }

    /// GAP-1: an idle interactive shell closes on SIGHUP, like any terminal emulator's close.
    ///
    /// Interactive bash ignores SIGTERM, so a close that opens with TERM always waits out the whole
    /// 1 s grace before KILL. SIGHUP first ends it at once.
    #[tokio::test]
    async fn close_of_an_idle_bash_session_does_not_wait_out_the_term_grace() {
        let manager = PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(interactive_bash(), 80, 24)
            .expect("spawn bash");
        // The prompt itself is the tag: readline draws it only once it handles SIGHUP. Bash records a
        // hangup that lands between a command's output and that point but does not act on it before
        // the next key, so a command's own output does not prove the shell idle.
        manager
            .write_input(&session_id, b"PS1='READY=$((40+2)) '\n")
            .expect("probe the shell");
        assert_eq!(read_tagged_number(&mut rx, "READY=").await, 42);

        let started = std::time::Instant::now();
        let close = tokio::time::timeout(LOAD_TOLERANT_BOUND, manager.close_session(&session_id))
            .await
            .expect("close must be bounded");
        let elapsed = started.elapsed();
        close.expect("close of an idle shell succeeds");
        assert!(
            elapsed < Duration::from_millis(500),
            "closing an idle bash took {elapsed:?}; it must not wait out the TERM grace"
        );
    }

    /// The budget is a gate, not a report: a create past the configured limit is refused with the
    /// typed error *before* a master is opened or a child is forked, so a refusal can never leave an
    /// unaccounted process behind. The limit here is `budget / floor == 1`, and the one slot is
    /// already held, so the very next spawn must be refused.
    #[test]
    fn a_spawn_past_the_budget_is_refused_before_a_child_exists() {
        let hub = Arc::new(TerminalOutputHub::for_daemon_with_budget(
            1024 * 1024,
            1024 * 1024,
        ));
        let manager = PtyManager::new().with_output_hub(Arc::clone(&hub));
        hub.admit_session("the-only-slot")
            .expect("one session fits");

        let error = match manager.spawn(CommandBuilder::new("/bin/sh"), 80, 24) {
            Ok((session_id, _rx)) => {
                panic!("the spawn must be refused, but it created session {session_id}")
            }
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                PtyError::SessionCapacityExhausted {
                    limit: 1,
                    // A pattern takes the literal pair, not the `1024 * 1024` expression.
                    budget_bytes: 1_048_576,
                    min_session_bytes: 1_048_576,
                }
            ),
            "the refusal must carry the configured pair: {error:?}"
        );
        assert_eq!(
            manager.session_count(),
            0,
            "a refused spawn registers no session"
        );
    }

    #[tokio::test]
    async fn shared_lifecycle_watcher_spawns_lazily_serves_multiple_sessions_and_exits_when_empty()
    {
        use std::sync::atomic::Ordering;

        let manager = PtyManager::new();
        assert!(!manager.lifecycle_watcher_running.load(Ordering::Acquire));
        assert_eq!(manager.lifecycle_watcher_spawns.load(Ordering::Relaxed), 0);

        let (id1, _rx1) = manager.spawn(interactive_bash(), 80, 24).expect("spawn 1");
        let (id2, _rx2) = manager.spawn(interactive_bash(), 80, 24).expect("spawn 2");
        assert!(manager.lifecycle_watcher_running.load(Ordering::Acquire));
        assert_eq!(
            manager.lifecycle_watcher_spawns.load(Ordering::Relaxed),
            1,
            "two live sessions must share a single manager-level lifecycle watcher"
        );

        let exited = manager.lifecycle_watcher_exit_notify.notified();
        tokio::pin!(exited);
        exited.as_mut().enable();
        manager.close_session(&id1).await.expect("close 1");
        manager.close_session(&id2).await.expect("close 2");
        if manager.lifecycle_watcher_running.load(Ordering::Acquire) {
            tokio::time::timeout(LOAD_TOLERANT_BOUND, exited)
                .await
                .expect("shared watcher must exit once registry becomes empty");
        }
        assert!(!manager.lifecycle_watcher_running.load(Ordering::Acquire));

        let (id3, _rx3) = manager.spawn(interactive_bash(), 80, 24).expect("spawn 3");
        assert_eq!(
            manager.lifecycle_watcher_spawns.load(Ordering::Relaxed),
            2,
            "0->1 transition after empty must lazily respawn the shared watcher"
        );
        manager.close_session(&id3).await.expect("close 3");
    }

    #[tokio::test]
    async fn abort_while_export_waits_for_output_pump_refuses_export_and_keeps_publishing() {
        let hub = Arc::new(TerminalOutputHub::new(64 * 1024));
        let manager = Arc::new(PtyManager::new().with_output_hub(Arc::clone(&hub)));
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "exec cat"]);
        let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let mut hub_rx = hub.register_session(&session_id);
        hub.record_initial_size(&session_id, 80, 24);
        let ack = manager
            .take_publish_ack(&session_id)
            .expect("publish ack for spawned session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        let (first_chunk_tx, first_chunk_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_ack_tx, release_ack_rx) = tokio::sync::oneshot::channel::<()>();
        let pump_hub = Arc::clone(&hub);
        let pump_id = session_id.clone();
        let pump = tokio::spawn(async move {
            let mut first_chunk_tx = Some(first_chunk_tx);
            let mut release_ack_rx = Some(release_ack_rx);
            while let Some(chunk) = rx.recv().await {
                let _ = pump_hub.publish(&pump_id, chunk);
                if let Some(tx) = first_chunk_tx.take() {
                    let _ = tx.send(());
                    if let Some(rx_gate) = release_ack_rx.take() {
                        let _ = rx_gate.await;
                    }
                }
                ack.published();
            }
        });

        manager
            .write_input(&session_id, b"BEFORE_EXPORT\n")
            .expect("write pre-export input");
        tokio::time::timeout(LOAD_TOLERANT_BOUND, first_chunk_rx)
            .await
            .expect("pump receives pre-export chunk")
            .expect("pump signals first chunk");

        let (waiting_tx, waiting_rx) = tokio::sync::oneshot::channel::<()>();
        session.set_on_await_output_published_wait(move || {
            let _ = waiting_tx.send(());
        });

        let export_manager = Arc::clone(&manager);
        let export_id = session_id.clone();
        let export_task =
            tokio::task::spawn_blocking(move || export_manager.export_session(&export_id));

        tokio::time::timeout(LOAD_TOLERANT_BOUND, waiting_rx)
            .await
            .expect("export reaches await_output_published")
            .expect("export signals await_output_published");

        // Abort overlaps while export waits for the output pump to finish publishing.
        assert_eq!(
            manager.resume_paused_readers(),
            1,
            "abort must resume the paused session"
        );
        let _ = release_ack_tx.send(());

        let export_result = tokio::time::timeout(LOAD_TOLERANT_BOUND, export_task)
            .await
            .expect("export task completes")
            .expect("export task does not panic");
        assert!(
            export_result.is_err(),
            "export must be refused once the pause was cleared by abort"
        );

        assert!(
            hub.publish(&session_id, b"DIRECT_AFTER_ABORT".to_vec())
                .is_some(),
            "hub must stay unfrozen and accept publishes after overlapped abort"
        );

        manager
            .write_input(&session_id, b"LIVE_AFTER_ABORT\n")
            .expect("write post-abort input");
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + LOAD_TOLERANT_BOUND;
        let mut found = false;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, hub_rx.recv()).await {
                Ok(Ok(chunk)) => {
                    seen.extend_from_slice(&chunk.bytes);
                    if String::from_utf8_lossy(&seen).contains("LIVE_AFTER_ABORT") {
                        found = true;
                        break;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_) => break,
            }
        }
        assert!(
            found,
            "session must continue publishing live PTY output after overlapped abort: {}",
            String::from_utf8_lossy(&seen)
        );

        let _ = manager.close_session(&session_id).await;
        let _ = pump.await;
    }

    #[tokio::test]
    async fn resume_unfreezes_and_records_resize_during_freeze_before_reader_wakes() {
        let hub = Arc::new(TerminalOutputHub::new(64 * 1024));
        let manager = PtyManager::new().with_output_hub(Arc::clone(&hub));
        let cmd = CommandBuilder::new("/bin/sh");
        let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn PTY session");
        let _hub_rx = hub.register_session(&session_id);
        hub.record_initial_size(&session_id, 80, 24);
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        let export = manager
            .export_session(&session_id)
            .expect("export succeeds and freezes hub");
        assert!(
            hub.begin_resize(&session_id, 120, 40).is_none(),
            "frozen hub must reject new resize fences during handover"
        );
        // Simulate a resize request that still resized the underlying PTY while the hub was frozen.
        manager
            .resize(&session_id, 120, 40)
            .expect("PTY resize during freeze succeeds");
        assert_eq!(
            hub.current_geometry(&session_id),
            Some((80, 24)),
            "frozen hub must keep pre-export geometry until resume"
        );

        let (hook_tx, mut hook_rx) = tokio::sync::oneshot::channel::<()>();
        let hook_session = Arc::clone(&session);
        let hook_hub = Arc::clone(&hub);
        let hook_id = session_id.clone();
        session.set_on_resume_before_wake(move || {
            assert!(
                hook_session.is_pause_requested(),
                "reader must still be paused when unfreeze and resize sync complete"
            );
            assert_eq!(
                hook_hub.current_geometry(&hook_id),
                Some((120, 40)),
                "PTY resize during freeze must be recorded before the reader wakes"
            );
            assert!(
                hook_hub
                    .publish(&hook_id, b"BEFORE_WAKE".to_vec())
                    .is_some(),
                "hub must be unfrozen before the reader wakes"
            );
            let _ = hook_tx.send(());
        });

        assert_eq!(
            manager.resume_paused_readers(),
            1,
            "abort must resume the frozen session"
        );
        assert!(
            hook_rx.try_recv().is_ok(),
            "resume hook must run before the reader wakes"
        );
        assert!(!session.is_pause_requested());
        assert_eq!(hub.current_geometry(&session_id), Some((120, 40)));

        drop(export);
        let _ = manager.close_session(&session_id).await;
    }
}
