//! Non-destructive daemon owner admission.
//!
//! Every start site asks classify_owner before it starts a daemon. Only an
//! Absent owner may be started; an Alive or Unknown owner is never reloaded,
//! replaced, or killed.

#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::client::DAEMON_READY_TIMEOUT;
use super::pane_continuity::generation::PreviousOwner;

/// Classification of the current daemon owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerState {
    Alive { pid: u32, start_time: u64 },
    Unknown { reason: String },
    Absent,
}

/// Combined state of the persistent and the legacy daemon lock.
/// Held if either lock is held, Free if both are free, Error otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Held,
    Free,
    Error,
}

/// What the daemon endpoint does when a client connects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    /// Any frame came back, including a protocol mismatch or DAEMON_RETIRED.
    Answers,
    /// Nothing answered within the probe window: the connection succeeded but no frame arrived,
    /// or the connect itself did not complete (a Windows loopback connect to a closed port is
    /// refused only after about 2 s, run-r6d rootcause-a-loopback-refusal.txt, so a 500 ms
    /// connect times out). Never proof of an owner: see row 4.
    Silent,
    /// Connection refused, or no socket / port file exists.
    Missing,
}

/// <runtime_dir>/owner.json, written by the daemon after it holds its locks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerRecord {
    pub pid: u32,
    pub start_time: u64,
    pub generation_key: String,
    pub epoch: u64,
    /// The Windows watchdog that spawned this daemon (FERRYX_SUPERVISOR_PID / _START), if any.
    /// Absent in records written by older daemons and by daemons with no watchdog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_start_time: Option<u64>,
    /// macOS Mach audit session ID (`au_asid_t` from `getaudit_addr`) of the Aqua session
    /// this daemon started in. Absent on non-macOS and records written by older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_session_id: Option<i32>,
    /// Set by builds that keep pane continuity records; a record without it was left by an
    /// older one.
    #[serde(default)]
    pub continuity: bool,
}

/// owner.json as written: the record, and what a later start still needs from the one it replaced.
/// Readers of [`OwnerRecord`] alone ignore the addition.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PublishedOwner {
    #[serde(flatten)]
    pub owner: OwnerRecord,
    /// The record an older release left, until the pane records are stamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmarked: Option<PreviousOwner>,
}

/// Current process's macOS Mach audit session ID (`au_asid_t`), or `None` on
/// non-macOS targets or when `getaudit_addr` is unavailable.
#[cfg(target_os = "macos")]
pub fn current_audit_session_id() -> Option<i32> {
    /// ABI-exact macOS `struct auditinfo_addr` (`<bsm/audit.h>`, 48 bytes on arm64/x86_64).
    #[repr(C)]
    struct AuditInfoAddr {
        ai_auid: u32,
        ai_mask: [u32; 2],
        ai_termid: [u32; 6],
        ai_asid: i32,
        ai_flags: u64,
    }

    const _: () = {
        assert!(std::mem::size_of::<AuditInfoAddr>() == 48);
        assert!(std::mem::offset_of!(AuditInfoAddr, ai_asid) == 36);
    };

    extern "C" {
        fn getaudit_addr(auditinfo_addr: *mut AuditInfoAddr, length: libc::c_int) -> libc::c_int;
    }

    let mut info = AuditInfoAddr {
        ai_auid: 0,
        ai_mask: [0; 2],
        ai_termid: [0; 6],
        ai_asid: 0,
        ai_flags: 0,
    };
    // SAFETY: `info` matches `<bsm/audit.h>` `auditinfo_addr_t` (48 bytes) and is
    // uniquely borrowed for the syscall duration.
    let rc = unsafe {
        getaudit_addr(
            &mut info,
            std::mem::size_of::<AuditInfoAddr>() as libc::c_int,
        )
    };
    (rc == 0 && info.ai_asid > 0).then_some(info.ai_asid)
}

#[cfg(not(target_os = "macos"))]
pub fn current_audit_session_id() -> Option<i32> {
    None
}

/// Whether this process is attached to a live macOS Aqua GUI session.
///
/// `CGSessionCopyCurrentDictionary()` returns `NULL` for background/SSH/daemon
/// contexts and for processes stranded in a dead pre-WindowServer-restart Aqua
/// bootstrap namespace, and non-null in a live Aqua session (even when locked
/// or in clamshell mode).
#[cfg(target_os = "macos")]
pub fn current_process_has_live_gui_session() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *const std::ffi::c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const std::ffi::c_void);
    }

    // SAFETY: `CGSessionCopyCurrentDictionary` takes no arguments and returns a
    // +1 `CFDictionaryRef` or `NULL`. Non-null values are released once below.
    let dict = unsafe { CGSessionCopyCurrentDictionary() };
    if dict.is_null() {
        return false;
    }
    // SAFETY: `dict` is a valid non-null `CFTypeRef` returned above.
    unsafe { CFRelease(dict) };
    true
}

#[cfg(not(target_os = "macos"))]
pub fn current_process_has_live_gui_session() -> bool {
    false
}

/// Decides whether a newly started daemon in a live GUI session should take over
/// from a live predecessor via rolling `SCM_RIGHTS` handover because the
/// predecessor belongs to an older GUI audit session (e.g. after a macOS
/// WindowServer restart or console re-login).
///
/// Strict guards prevent non-GUI callers (SSH/cron), same-session duplicate
/// launches, or older records lacking `audit_session_id` from triggering handover.
pub fn should_take_over_stale_gui_session(
    owner: &OwnerRecord,
    candidate_pid: u32,
    candidate_audit_session_id: Option<i32>,
    candidate_has_live_gui_session: bool,
) -> bool {
    if !candidate_has_live_gui_session || owner.pid == candidate_pid {
        return false;
    }
    match (owner.audit_session_id, candidate_audit_session_id) {
        (Some(owner_asid), Some(candidate_asid)) => owner_asid != candidate_asid,
        _ => false,
    }
}

/// The watchdog passes its own pid to the daemon it spawns through this variable.
pub const SUPERVISOR_PID_ENV: &str = "FERRYX_SUPERVISOR_PID";
/// The watchdog passes its own process start time to the daemon it spawns through this variable.
pub const SUPERVISOR_START_ENV: &str = "FERRYX_SUPERVISOR_START";

/// The spawning watchdog's identity from the daemon's environment. Both values must parse;
/// a half-set pair is ignored rather than recorded as a partial identity.
pub fn supervisor_identity_from(env: &dyn Fn(&str) -> Option<String>) -> Option<(u32, u64)> {
    let pid = env(SUPERVISOR_PID_ENV)?.trim().parse().ok()?;
    let start_time = env(SUPERVISOR_START_ENV)?.trim().parse().ok()?;
    Some((pid, start_time))
}

/// <runtime_dir>/starting.json, written by a launcher before it issues a start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartingRecord {
    pub launcher_pid: u32,
    pub launcher_start_time: u64,
    pub generation_key: String,
    pub started_at_unix_ms: u64,
}

/// Signals used by classify_owner. Injected so tests need no real daemon.
pub trait OwnerProbe {
    fn lock_state(&self) -> LockState;
    /// Ok(None) when owner.json does not exist; Err when it cannot be read or parsed.
    fn read_record(&self) -> Result<Option<OwnerRecord>, String>;
    /// Start time of a live process, or None when the process is dead or its
    /// start time cannot be read.
    fn process_start_time(&self, pid: u32) -> Option<u64>;
    fn endpoint(&self) -> Result<Endpoint, String>;
    /// Ok(None) when starting.json does not exist; Err when it cannot be read or parsed.
    fn read_starting(&self) -> Result<Option<StartingRecord>, String>;
    fn now_unix_ms(&self) -> u64;
}

/// A starting.json younger than this means a start is still pending.
pub fn starting_window_ms() -> u64 {
    (DAEMON_READY_TIMEOUT.as_millis() as u64).saturating_mul(2)
}

fn record_owner_alive(probe: &dyn OwnerProbe, record: &OwnerRecord) -> bool {
    probe.process_start_time(record.pid) == Some(record.start_time)
}

/// Classify the daemon owner. First matching row wins:
///
/// 1. lock Error or any probe error -> Unknown
/// 2. Held + record pid alive with equal start time -> Alive
/// 3. Held otherwise -> Unknown
/// 4. Free + endpoint Answers -> Unknown. Free + Silent continues as Missing: the lock is the
///    primary signal (plan todo 1, "primary = the persistent daemon lock ... and the legacy
///    lock"), a live owner always holds it (rows 2/3, evaluated first), and an endpoint that
///    answers nothing is a stale path a retired or killed owner left behind (run-int1 Q08b,
///    run-r6d Q06). Rows 5-5c still refuse a start while a recorded owner, a pending start or
///    a watchdog is alive.
/// 5. Free + Missing + record pid alive with equal start time -> Unknown
///    5b. Free + Missing + starting.json younger than 2 x DAEMON_READY_TIMEOUT -> Unknown
///    5c. (Windows only) Free + Missing + the record's watchdog alive with equal start time ->
///    Unknown: that watchdog may still respawn its daemon, so starting another would race it.
/// 6. Free + Missing otherwise (no record, dead pid, different start time) -> Absent
pub fn classify_owner(probe: &dyn OwnerProbe) -> OwnerState {
    let state = classify_owner_with(probe, cfg!(windows));
    #[cfg(feature = "local-split-qa")]
    let state = qa_probe_fault::annotate(state);
    state
}

/// [classify_owner] with row 5c switched explicitly, so every target can test both forms.
pub fn classify_owner_with(probe: &dyn OwnerProbe, watchdog_row: bool) -> OwnerState {
    // Row 1.
    let lock = probe.lock_state();
    if lock == LockState::Error {
        return OwnerState::Unknown {
            reason: "daemon lock state could not be determined".to_string(),
        };
    }
    let record = match probe.read_record() {
        Ok(record) => record,
        Err(error) => {
            return OwnerState::Unknown {
                reason: format!("owner record unreadable: {error}"),
            }
        }
    };
    let endpoint = match probe.endpoint() {
        Ok(endpoint) => endpoint,
        Err(error) => {
            return OwnerState::Unknown {
                reason: format!("endpoint probe failed: {error}"),
            }
        }
    };
    let starting = match probe.read_starting() {
        Ok(starting) => starting,
        Err(error) => {
            return OwnerState::Unknown {
                reason: format!("starting record unreadable: {error}"),
            }
        }
    };

    let alive_record = record
        .as_ref()
        .filter(|record| record_owner_alive(probe, record));

    if lock == LockState::Held {
        // Row 2.
        if let Some(record) = alive_record {
            return OwnerState::Alive {
                pid: record.pid,
                start_time: record.start_time,
            };
        }
        // Row 3.
        return OwnerState::Unknown {
            reason: "daemon lock is held but its holder cannot be identified".to_string(),
        };
    }

    // Row 4.
    if endpoint == Endpoint::Answers {
        return OwnerState::Unknown {
            reason: format!("daemon lock is free but the endpoint is {endpoint:?}"),
        };
    }
    // Row 5.
    if let Some(record) = alive_record {
        return OwnerState::Unknown {
            reason: format!(
                "recorded owner pid {} is alive without lock or endpoint",
                record.pid
            ),
        };
    }
    // Row 5b.
    if let Some(starting) = starting {
        let age_ms = probe
            .now_unix_ms()
            .saturating_sub(starting.started_at_unix_ms);
        if age_ms < starting_window_ms() {
            return OwnerState::Unknown {
                reason: format!(
                    "a start by launcher pid {} is pending ({age_ms} ms old)",
                    starting.launcher_pid
                ),
            };
        }
    }
    // Row 5c.
    if watchdog_row {
        let watchdog = record.as_ref().and_then(|record| {
            let pid = record.supervisor_pid?;
            let start_time = record.supervisor_start_time?;
            (probe.process_start_time(pid) == Some(start_time)).then_some(pid)
        });
        if let Some(pid) = watchdog {
            return OwnerState::Unknown {
                reason: format!("the daemon's watchdog pid {pid} is alive and may respawn it"),
            };
        }
    }
    // Row 6.
    OwnerState::Absent
}

/// Files that admission reads and writes, all under the daemon runtime directory except the
/// persistent lock. Kept as a value so tests can point it at a temporary directory.
#[derive(Debug, Clone)]
pub struct AdmissionPaths {
    pub persistent_lock: Option<PathBuf>,
    pub legacy_lock: PathBuf,
    pub endpoint: PathBuf,
    pub owner: PathBuf,
    pub starting: PathBuf,
    pub admission_lock: PathBuf,
}

impl AdmissionPaths {
    pub fn for_runtime() -> Self {
        let runtime_dir = crate::daemon::server::get_runtime_dir();
        Self {
            persistent_lock: crate::daemon::server::get_persistent_lock_path(),
            legacy_lock: crate::daemon::server::get_lock_path(),
            endpoint: crate::daemon::server::get_socket_path(),
            owner: runtime_dir.join(OWNER_FILE),
            starting: runtime_dir.join(STARTING_FILE),
            admission_lock: runtime_dir.join(ADMISSION_LOCK_FILE),
        }
    }

    /// Paths for a client bound to `endpoint`. The canonical endpoint uses the runtime paths;
    /// any other endpoint (a test fixture) keeps every file beside it and has no persistent lock.
    pub fn for_endpoint(endpoint: &Path) -> Self {
        if endpoint == crate::daemon::server::get_socket_path() {
            return Self::for_runtime();
        }
        let dir = endpoint.parent().unwrap_or_else(|| Path::new("."));
        Self {
            persistent_lock: None,
            legacy_lock: dir.join("daemon.lock"),
            endpoint: endpoint.to_path_buf(),
            owner: dir.join(OWNER_FILE),
            starting: dir.join(STARTING_FILE),
            admission_lock: dir.join(ADMISSION_LOCK_FILE),
        }
    }
}

pub const OWNER_FILE: &str = "owner.json";
pub const STARTING_FILE: &str = "starting.json";
pub const ADMISSION_LOCK_FILE: &str = "admission.lock";

/// How long a caller waits for admission.lock before reporting the daemon as busy.
pub(crate) const ADMISSION_LOCK_DEADLINE: Duration = Duration::from_secs(10);
/// How long the endpoint probe waits for a frame after a successful connect.
const ENDPOINT_FRAME_WAIT: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// The generation key (todo 3, `<version>-<first 8 hex>`) of this process's build, as owner.json,
/// starting.json and control Hello carry it. Resolved once per process; blocking on first use
/// (current_exe, canonicalize, possibly a hash), so async callers resolve it via run_blocking.
pub fn current_generation_key() -> String {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else {
            return env!("FERRYX_APP_VERSION").to_string();
        };
        #[cfg(unix)]
        let exe = crate::daemon::supervisor_linux::daemon_executable(
            std::env::var_os("APPIMAGE").as_deref(),
            &exe,
        );
        generation_key_for(
            crate::daemon::server::daemon_runtime_root().as_deref(),
            &exe,
        )
    })
    .clone()
}

/// The generation key of `exe`: a daemon running a staged copy under `runtime_root` is keyed by
/// its generation dir; an unstaged build (a GUI, the detached-fallback daemon) by the key staging
/// it would produce, so starting.json names the generation it starts. Fallback: the package
/// version, when there is no stage source to hash (a macOS app bundle without its helper bundle,
/// or an unreadable executable); such a daemon is never a staged generation.
pub fn generation_key_for(runtime_root: Option<&Path>, exe: &Path) -> String {
    use crate::daemon::handover_request::generation_key_under;
    let staged = runtime_root.and_then(|root| {
        generation_key_under(root, exe).or_else(|| {
            generation_key_under(&fs::canonicalize(root).ok()?, &fs::canonicalize(exe).ok()?)
        })
    });
    staged
        .or_else(|| crate::daemon::runtime_stage::source_generation_key(exe).ok())
        .unwrap_or_else(|| env!("FERRYX_APP_VERSION").to_string())
}

/// Writes a JSON record atomically: temp file, fsync, rename, then fsync of the directory on
/// Unix. The file is created with mode 0600 on Unix.
pub fn write_record_atomic<T: Serialize>(path: &Path, record: &T) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Record path has no parent: {}", path.display()))?;
    let bytes = serde_json::to_vec(record)
        .map_err(|error| format!("Failed to encode {}: {error}", path.display()))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "record".to_string());
    let temp = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));

    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&temp).and_then(|mut file| {
        file.write_all(&bytes)?;
        file.sync_all()
    });
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(format!("Failed to write {}: {error}", temp.display()));
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("Failed to publish {}: {error}", path.display()));
    }
    #[cfg(unix)]
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// Reads a JSON record. A missing file is Ok(None); an unreadable or malformed file is Err.
pub fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("Failed to parse {}: {error}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Failed to read {}: {error}", path.display())),
    }
}

/// Called by the daemon right after it holds its locks: publishes owner.json and clears the
/// launcher's starting.json. owner.json is never deleted; a stale one is judged by identity.
pub fn publish_owner(
    paths: &AdmissionPaths,
    generation_key: &str,
    epoch: u64,
    unmarked: Option<PreviousOwner>,
) -> Result<(), String> {
    let pid = std::process::id();
    let start_time = process_start_time(pid)
        .ok_or_else(|| format!("Cannot read the start time of daemon pid {pid}"))?;
    let supervisor = supervisor_identity_from(&|key| std::env::var(key).ok());
    write_record_atomic(
        &paths.owner,
        &PublishedOwner {
            unmarked,
            owner: OwnerRecord {
                pid,
                start_time,
                generation_key: generation_key.to_string(),
                epoch,
                supervisor_pid: supervisor.map(|(pid, _)| pid),
                supervisor_start_time: supervisor.map(|(_, start_time)| start_time),
                audit_session_id: current_audit_session_id(),
                continuity: true,
            },
        },
    )?;
    withdraw_pending_start(paths)
}

/// Interval between owner.json publication attempts after a failure (todo 8).
pub(crate) const OWNER_PUBLISH_RETRY: Duration = Duration::from_secs(1);

/// Publishes owner.json, retrying every OWNER_PUBLISH_RETRY until one attempt succeeds. Serving
/// never waits on it: until the record names this daemon, locks held + a record naming a dead
/// predecessor classify as row 3 Unknown, so no start is admitted in the meantime. tick is the
/// wait between attempts (a fixed 1 s in production; a test drives it with an event). Returns
/// the number of attempts made.
pub async fn publish_owner_until_published<P, T, F>(mut publish: P, mut tick: T) -> u32
where
    P: FnMut() -> F,
    F: std::future::Future<Output = Result<(), String>>,
    T: FnMut() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
{
    let mut attempts = 0u32;
    let mut last_error: Option<String> = None;
    loop {
        attempts += 1;
        match publish().await {
            Ok(()) => return attempts,
            Err(error) => {
                // The retry stays fast because starts wait on it, but an unchanged failure is
                // logged once at warn instead of once a second for as long as it lasts.
                if last_error.as_deref() == Some(error.as_str()) {
                    tracing::debug!(attempts, %error, "Could not publish the daemon owner record; retrying");
                } else {
                    tracing::warn!(attempts, %error, "Could not publish the daemon owner record; retrying");
                    last_error = Some(error);
                }
            }
        }
        tick().await;
    }
}

pub use ferryx_foundation::util::process_start_time;

/// Deterministic owner-probe faults for QA (todo 12 Q05, feature local-split-qa only).
/// `FERRYX_QA_PROBE_FAULT=inspect-denied|start-time-mismatch|record-unreadable` is read once per
/// process, applied by [RuntimeProbe] to the next classification only, and then cleared. The
/// classification it produced carries the fault name in its Unknown reason, so the GUI's
/// admission log line names both.
#[cfg(feature = "local-split-qa")]
pub mod qa_probe_fault {
    use super::OwnerState;
    use std::cell::Cell;
    use std::sync::{Mutex, OnceLock};

    pub const PROBE_FAULT_ENV: &str = "FERRYX_QA_PROBE_FAULT";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ProbeFault {
        /// The lock state cannot be inspected (row 1).
        InspectDenied,
        /// The recorded owner pid's start time differs from owner.json.
        StartTimeMismatch,
        /// owner.json cannot be read.
        RecordUnreadable,
    }

    impl ProbeFault {
        pub fn parse(raw: &str) -> Option<Self> {
            match raw.trim() {
                "inspect-denied" => Some(Self::InspectDenied),
                "start-time-mismatch" => Some(Self::StartTimeMismatch),
                "record-unreadable" => Some(Self::RecordUnreadable),
                _ => None,
            }
        }

        pub fn as_str(self) -> &'static str {
            match self {
                Self::InspectDenied => "inspect-denied",
                Self::StartTimeMismatch => "start-time-mismatch",
                Self::RecordUnreadable => "record-unreadable",
            }
        }
    }

    /// The process's one fault, taken by the first classification that reads it.
    fn pending() -> &'static Mutex<Option<ProbeFault>> {
        static PENDING: OnceLock<Mutex<Option<ProbeFault>>> = OnceLock::new();
        PENDING.get_or_init(|| {
            let raw = std::env::var(PROBE_FAULT_ENV).ok();
            let fault = raw.as_deref().and_then(ProbeFault::parse);
            if let (Some(raw), None) = (raw.as_deref(), fault) {
                tracing::warn!("{PROBE_FAULT_ENV}={raw} is not a known probe fault; ignored");
            }
            Mutex::new(fault)
        })
    }

    thread_local! {
        /// The fault applied to the classification running on this thread.
        static ACTIVE: Cell<Option<ProbeFault>> = const { Cell::new(None) };
    }

    /// Called at the start of a classification (the lock read): takes the pending fault, once.
    pub(crate) fn begin_classification() -> Option<ProbeFault> {
        if let Some(fault) = pending().lock().ok().and_then(|mut pending| pending.take()) {
            ACTIVE.with(|active| active.set(Some(fault)));
        }
        active()
    }

    pub(crate) fn active() -> Option<ProbeFault> {
        ACTIVE.with(Cell::get)
    }

    /// Ends the classification: clears the fault and names it in the Unknown it produced.
    pub(crate) fn annotate(state: OwnerState) -> OwnerState {
        let Some(fault) = ACTIVE.with(|active| active.replace(None)) else {
            return state;
        };
        match state {
            OwnerState::Unknown { reason } => OwnerState::Unknown {
                reason: format!("{reason} ({PROBE_FAULT_ENV}={})", fault.as_str()),
            },
            other => other,
        }
    }

    /// Test seam: applies `fault` to the next classification on this thread without the env.
    #[cfg(feature = "test-support")]
    pub fn arm_on_this_thread(fault: ProbeFault) {
        ACTIVE.with(|active| active.set(Some(fault)));
    }
    /// QA-only forced fallback (todo 12 Q06). `FERRYX_QA_FORCE_FALLBACK=1` on a QA GUI makes
    /// both of its start paths skip the OS job: GUI setup issues no supervised start, and
    /// `DaemonClient::connect_or_spawn` goes straight to the detached fallback spawn. Admission
    /// is unchanged, so the forced launcher still starts only on Absent, under admission.lock.
    pub(crate) const FORCE_FALLBACK_ENV: &str = "FERRYX_QA_FORCE_FALLBACK";

    pub fn force_fallback_from(value: Option<&str>) -> bool {
        value.is_some_and(|value| value.trim() == "1")
    }

    pub(crate) fn force_fallback() -> bool {
        force_fallback_from(std::env::var(FORCE_FALLBACK_ENV).ok().as_deref())
    }
}

/// Probes one daemon lock without creating it. Free locks are released immediately.
fn probe_lock(path: &Path) -> Result<bool, String> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("Failed to open {}: {error}", path.display())),
    };
    // DaemonLockFile::try_lock only fails when another handle holds the lock.
    Ok(crate::daemon::server::DaemonLockFile::try_lock(file).is_err())
}

/// The real probe over the runtime files.
pub struct RuntimeProbe<'a> {
    pub paths: &'a AdmissionPaths,
}

impl OwnerProbe for RuntimeProbe<'_> {
    fn lock_state(&self) -> LockState {
        // Every classification reads the lock first, so this is where the one-shot QA fault
        // (if any) is taken for the classification that follows.
        #[cfg(feature = "local-split-qa")]
        if qa_probe_fault::begin_classification() == Some(qa_probe_fault::ProbeFault::InspectDenied)
        {
            return LockState::Error;
        }
        let persistent = match &self.paths.persistent_lock {
            Some(path) => probe_lock(path),
            None => Ok(false),
        };
        let legacy = probe_lock(&self.paths.legacy_lock);
        match (persistent, legacy) {
            (Ok(true), _) | (_, Ok(true)) => LockState::Held,
            (Ok(false), Ok(false)) => LockState::Free,
            _ => LockState::Error,
        }
    }

    fn read_record(&self) -> Result<Option<OwnerRecord>, String> {
        #[cfg(feature = "local-split-qa")]
        if qa_probe_fault::active() == Some(qa_probe_fault::ProbeFault::RecordUnreadable) {
            return Err(format!(
                "{}=record-unreadable",
                qa_probe_fault::PROBE_FAULT_ENV
            ));
        }
        read_record(&self.paths.owner)
    }

    fn process_start_time(&self, pid: u32) -> Option<u64> {
        let start_time = process_start_time(pid);
        #[cfg(feature = "local-split-qa")]
        if qa_probe_fault::active() == Some(qa_probe_fault::ProbeFault::StartTimeMismatch) {
            return start_time.map(|start| start.wrapping_add(1));
        }
        start_time
    }

    fn endpoint(&self) -> Result<Endpoint, String> {
        probe_endpoint(&self.paths.endpoint)
    }

    fn read_starting(&self) -> Result<Option<StartingRecord>, String> {
        read_record(&self.paths.starting)
    }

    fn now_unix_ms(&self) -> u64 {
        unix_now_ms()
    }
}

fn frame_or_silence(read: std::io::Result<usize>) -> Endpoint {
    match read {
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            Endpoint::Silent
        }
        // Data, EOF, or a reset all mean a live process answered the connection.
        _ => Endpoint::Answers,
    }
}

/// Endpoint for a connect that failed: refused or absent is Missing, a connect that did not
/// complete within the probe window is Silent (nothing answered). Anything else is a probe error.
pub fn unanswered_connect(kind: ErrorKind) -> Option<Endpoint> {
    match kind {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => Some(Endpoint::Missing),
        ErrorKind::TimedOut | ErrorKind::WouldBlock => Some(Endpoint::Silent),
        _ => None,
    }
}

#[cfg(unix)]
fn probe_endpoint(socket: &Path) -> Result<Endpoint, String> {
    use std::io::Read as _;
    use std::os::unix::net::UnixStream;

    let mut stream = match UnixStream::connect(socket) {
        Ok(stream) => stream,
        Err(error) => {
            return unanswered_connect(error.kind())
                .ok_or_else(|| format!("Failed to probe {}: {error}", socket.display()))
        }
    };
    // A daemon that exits between the connect and this call leaves a hung-up peer, on which Darwin
    // refuses the timeout with `EINVAL` (Linux accepts it). Skipping the moot bound there lets the
    // read below report the hang-up as `Answers` - the owner did answer - instead of turning it into
    // an arming error that would read as an unclassifiable owner.
    if let Err(error) = stream.set_read_timeout(Some(ENDPOINT_FRAME_WAIT)) {
        if !super::refused_timeout_on_hung_up_peer(&stream, &error) {
            return Err(format!("Failed to arm endpoint probe: {error}"));
        }
    }
    let mut byte = [0u8; 1];
    Ok(frame_or_silence(stream.read(&mut byte)))
}

#[cfg(not(unix))]
fn probe_endpoint(port_file: &Path) -> Result<Endpoint, String> {
    use std::io::Read as _;
    use std::net::{SocketAddr, TcpStream};

    let port = match fs::read_to_string(port_file) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Endpoint::Missing),
        Err(error) => return Err(format!("Failed to read {}: {error}", port_file.display())),
    };
    let Ok(port) = port.trim().parse::<u16>() else {
        return Ok(Endpoint::Missing);
    };
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = match TcpStream::connect_timeout(&address, ENDPOINT_FRAME_WAIT) {
        Ok(stream) => stream,
        Err(error) => {
            return unanswered_connect(error.kind())
                .ok_or_else(|| format!("Failed to probe daemon port {port}: {error}"))
        }
    };
    stream
        .set_read_timeout(Some(ENDPOINT_FRAME_WAIT))
        .map_err(|error| format!("Failed to arm endpoint probe: {error}"))?;
    let mut byte = [0u8; 1];
    Ok(frame_or_silence(stream.read(&mut byte)))
}

/// A held admission.lock. Released on drop.
pub struct AdmissionGuard {
    _lock: crate::daemon::server::DaemonLockFile,
}

/// Takes admission.lock, retrying until `deadline` passes. Every call opens its own handle, so
/// threads of one process contend exactly like separate processes.
pub fn acquire_admission_lock(
    path: &Path,
    deadline: Duration,
) -> Result<AdmissionGuard, AdmissionError> {
    if let Some(parent) = path.parent() {
        crate::daemon::server::ensure_runtime_directory(parent).map_err(AdmissionError::Io)?;
    }
    let until = Instant::now() + deadline;
    loop {
        let file =
            crate::daemon::server::open_secure_lock_file(path).map_err(AdmissionError::Io)?;
        if let Ok(lock) = crate::daemon::server::DaemonLockFile::try_lock(file) {
            return Ok(AdmissionGuard { _lock: lock });
        }
        if Instant::now() >= until {
            return Err(AdmissionError::Busy(format!(
                "Another launcher held {} for {deadline:?}",
                path.display()
            )));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionError {
    /// admission.lock stayed held past its deadline; nothing was started.
    Busy(String),
    Io(String),
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(message) | Self::Io(message) => f.write_str(message),
        }
    }
}

/// The one start operation admission may issue (job ensure/start/run or a detached spawn).
/// Test seam only: production start sites take [`admit`] and issue their own start.
#[cfg(feature = "test-support")]
pub trait StartRunner {
    fn start(&self) -> Result<(), String>;
}

/// Result of taking admission for one start.
pub enum Admit {
    /// The owner was Absent: starting.json is written and the caller may issue exactly one
    /// start while it keeps the guard, until the new daemon is Alive or the ready timeout passes.
    Start(AdmissionGuard),
    /// The owner was Alive or Unknown; the caller must not start, reload, or replace anything.
    Refuse(OwnerState),
}

/// Takes admission.lock and classifies the owner under it. For an Absent owner it also records
/// the pending start in starting.json before returning, so the caller only has to start.
pub fn admit(
    paths: &AdmissionPaths,
    probe: &dyn OwnerProbe,
    generation_key: &str,
    lock_deadline: Duration,
) -> Result<Admit, AdmissionError> {
    let guard = acquire_admission_lock(&paths.admission_lock, lock_deadline)?;
    let state = classify_owner(probe);
    if state != OwnerState::Absent {
        return Ok(Admit::Refuse(state));
    }
    record_pending_start(paths, generation_key, probe.now_unix_ms()).map_err(AdmissionError::Io)?;
    Ok(Admit::Start(guard))
}

/// Writes starting.json for a start this process is about to issue.
pub(crate) fn record_pending_start(
    paths: &AdmissionPaths,
    generation_key: &str,
    now_unix_ms: u64,
) -> Result<(), String> {
    let launcher_pid = std::process::id();
    write_record_atomic(
        &paths.starting,
        &StartingRecord {
            launcher_pid,
            launcher_start_time: process_start_time(launcher_pid).unwrap_or(0),
            generation_key: generation_key.to_string(),
            started_at_unix_ms: now_unix_ms,
        },
    )
}

#[cfg(feature = "test-support")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// The owner was Absent and exactly one start was issued. `ready` is true when the new
    /// daemon became Alive before the ready timeout.
    Started { ready: bool },
    /// The owner was Alive or Unknown; nothing was started.
    NotStarted(OwnerState),
}

/// Classifies the owner under admission.lock and issues at most one start, only for Absent.
/// The lock stays held after the start until the daemon is Alive or `ready_timeout` passes.
#[cfg(feature = "test-support")]
pub fn admit_and_start(
    paths: &AdmissionPaths,
    probe: &dyn OwnerProbe,
    runner: &dyn StartRunner,
    generation_key: &str,
    lock_deadline: Duration,
    ready_timeout: Duration,
) -> Result<Admission, AdmissionError> {
    let _guard = match admit(paths, probe, generation_key, lock_deadline)? {
        Admit::Start(guard) => guard,
        Admit::Refuse(state) => return Ok(Admission::NotStarted(state)),
    };
    runner.start().map_err(AdmissionError::Io)?;
    Ok(Admission::Started {
        ready: wait_until_alive(probe, ready_timeout),
    })
}

/// Waits for the started daemon to become Alive (truth-table row 2). A timeout leaves
/// starting.json in place so later callers see a pending start (row 5b).
pub(crate) fn wait_until_alive(probe: &dyn OwnerProbe, ready_timeout: Duration) -> bool {
    let until = Instant::now() + ready_timeout;
    loop {
        // Probing a free daemon lock briefly takes it, which could make the starting daemon's
        // fail-fast lock attempt lose. The daemon publishes owner.json only after it holds its
        // locks, so the full classification runs only once that record names a live process.
        if owner_record_is_live(probe) && matches!(classify_owner(probe), OwnerState::Alive { .. })
        {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// The supervisor operations GUI setup may issue, injected so tests need no real
/// launchctl/systemctl/schtasks.
pub trait SupervisorOps {
    /// Ensures and starts the supervised job. Only called for an Absent owner under admission.
    /// Returns whether a start was actually issued.
    fn start_absent_owner(&self) -> Result<bool, String>;
    /// Migrates the legacy single job (todo 14) for the owner admission just classified, while
    /// admission.lock is held. Alive or Unknown: the legacy job keeps running and only loses its
    /// login autostart. Absent: the legacy job is removed. Never stops a running daemon.
    fn migrate_legacy_job(&self, owner: &OwnerState) -> Result<(), String>;
    /// Registers this build for the next login without touching any running job.
    fn reconcile_login_registration(&self) -> Result<(), String>;
}

/// GUI setup: under admission.lock it classifies the owner once, migrates the legacy single job
/// for that classification, and starts the supervised daemon only when the owner is Absent; then
/// it reconciles login registration. Returns whether a start was issued. An Alive or Unknown
/// owner is never reloaded, restarted, or stopped. A failed legacy migration is logged and never
/// blocks the start.
pub fn ensure_if_absent_with(
    paths: &AdmissionPaths,
    probe: &dyn OwnerProbe,
    ops: &dyn SupervisorOps,
    lock_deadline: Duration,
    ready_timeout: Duration,
) -> Result<bool, String> {
    let guard = acquire_admission_lock(&paths.admission_lock, lock_deadline)
        .map_err(|error| error.to_string())?;
    let state = classify_owner(probe);
    // A legacy daemon shares the runtime dir, locks and endpoint, so this classification is the
    // legacy owner's too; migrating under the same lock keeps it consistent with the start below.
    if let Err(error) = ops.migrate_legacy_job(&state) {
        tracing::warn!(%error, ?state, "Could not migrate the legacy daemon job; nothing was stopped");
    }
    let started = if state == OwnerState::Absent {
        record_pending_start(paths, &current_generation_key(), probe.now_unix_ms())?;
        match ops.start_absent_owner() {
            Ok(true) => {
                if !wait_until_alive(probe, ready_timeout) {
                    tracing::warn!("The supervised daemon did not become ready in time");
                }
                true
            }
            Ok(false) => {
                withdraw_pending_start(paths)?;
                false
            }
            Err(error) => {
                withdraw_pending_start(paths)?;
                return Err(error);
            }
        }
    } else {
        tracing::info!(?state, "A daemon owner exists; GUI setup starts nothing");
        false
    };
    drop(guard);
    // Registration runs after any start so it cannot make the start look like a no-op change.
    ops.reconcile_login_registration()?;
    Ok(started)
}

/// Removes this caller's starting.json after it issued no start, so its own marker never makes
/// the next classification report a pending start (row 5b).
pub(crate) fn withdraw_pending_start(paths: &AdmissionPaths) -> Result<(), String> {
    match fs::remove_file(&paths.starting) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Failed to remove {}: {error}",
            paths.starting.display()
        )),
    }
}

fn owner_record_is_live(probe: &dyn OwnerProbe) -> bool {
    matches!(probe.read_record(), Ok(Some(record)) if record_owner_alive(probe, &record))
}
