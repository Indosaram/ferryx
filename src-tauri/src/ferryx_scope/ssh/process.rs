//! Blocking portable stdio adapter. Call via spawn_blocking from async application code.
#[cfg(test)]
use super::helper::Request;
use super::helper::{read_frame, write_frame, HeldRoot, Runtime, IDLE_EXIT_AFTER};
use serde_json::{json, Value};
#[cfg(any(target_os = "linux", test))]
use std::ffi::OsString;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

pub const HELPER_VERSION: &str = "2026.1216.1";

/// Capability tokens this helper can advertise, in handshake order. The last one
/// is bound at runtime, so the handshake omits it when the listener is unavailable.
pub const HELPER_CAPABILITIES: [&str; 6] = [
    "sshHelperV1",
    "dagStreamingV1",
    "dagSubscribeV1",
    AGENT_HOOK_CAPABILITY,
    MUX_CAPABILITY,
    "agentStateV1",
];

/// Advertised by helpers that run `bridge --mux`.
pub const MUX_CAPABILITY: &str = "bridgeMuxV1";

/// Advertised by helpers that answer `agent-hook <agent> <event>`. A host whose staged helper
/// predates it (same version string, older build) never gets remote hooks that would fail.
pub const AGENT_HOOK_CAPABILITY: &str = "agentHookV1";

/// The single capability that depends on a runtime binding rather than the build.
pub const CONDITIONAL_AGENT_STATE: &str = "agentStateV1";

/// The version this helper reports over the wire. Tests run a helper process as an older
/// generation by overriding it.
pub(crate) fn reported_version() -> std::borrow::Cow<'static, str> {
    #[cfg(test)]
    if let Ok(version) = std::env::var("FERRYX_SSH_HELPER_TEST_VERSION") {
        return version.into();
    }
    HELPER_VERSION.into()
}

/// Machine-readable capability advertisement shared by both stdio adapters.
pub fn capabilities_report() -> String {
    json!({
        "protocol": 1,
        "helperVersion": HELPER_VERSION,
        "capabilities": HELPER_CAPABILITIES,
        "runtimeConditional": [CONDITIONAL_AGENT_STATE],
    })
    .to_string()
}

pub fn run_with_io(
    args: impl IntoIterator<Item = String>,
    mut out: impl Write,
) -> Result<(), String> {
    let args: Vec<_> = args.into_iter().collect();
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        writeln!(out, "{HELPER_VERSION}").map_err(|e| e.to_string())?;
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--capabilities") {
        writeln!(out, "{}", capabilities_report()).map_err(|e| e.to_string())?;
        return Ok(());
    }
    run(args)
}

pub(crate) mod mux;
#[cfg(windows)]
mod process_windows;
pub use mux::{
    read_mux_frame, write_mux_frame, Kind as MuxKind, MuxFrame, MUX_HELLO_MAGIC, MUX_IDLE_TIMEOUT,
    MUX_PROTOCOL, MUX_SEGMENT,
};

#[derive(serde::Serialize, serde::Deserialize)]
struct Endpoint {
    address: String,
    token: String,
    #[serde(default)]
    pid: Option<u32>,
}

/// Serves one accepted connection on the runtime's event loop and returns once the loop has
/// let it go, for tests that drive a single connection.
#[cfg(test)]
fn serve(stream: HelperIpc, runtime: Arc<Runtime>) -> Result<(), String> {
    let (closed, done) = std::sync::mpsc::channel();
    runtime.adopt(stream, Some(closed));
    let _ = done.recv();
    Ok(())
}
fn validate_private(path: &Path) -> Result<std::fs::Metadata, String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if metadata.file_type().is_symlink() {
        return Err("FORBIDDEN: helper IPC cannot be a symlink".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments, pointers, or caller preconditions.
        let uid = unsafe { libc::geteuid() };
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(
                "FORBIDDEN: helper IPC must be owned by the current user and private".into(),
            );
        }
        if metadata.is_file() && metadata.nlink() != 1 {
            return Err("FORBIDDEN: helper IPC cannot have hard links".into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err("FORBIDDEN: helper IPC cannot be a reparse point".into());
        }
        validate_windows_acl(path)?;
    }
    Ok(metadata)
}

#[cfg(windows)]
fn validate_windows_acl(path: &Path) -> Result<(), String> {
    use base64::Engine as _;
    use std::os::windows::process::CommandExt as _;
    let path_str = path
        .to_str()
        .ok_or_else(|| "FORBIDDEN: helper IPC path is invalid UTF-8".to_string())?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(path_str.as_bytes());
    let script = format!(
        r#"$ProgressPreference='SilentlyContinue';$ErrorActionPreference='Stop';$raw=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'));if($raw.StartsWith('\\?\UNC\')){{$raw='\\'+$raw.Substring(8)}}elseif($raw.StartsWith('\\?\')){{$raw=$raw.Substring(4)}};$p=[System.IO.Path]::GetFullPath($raw);$item=Get-Item -LiteralPath $p -Force;$acl=$item.GetAccessControl();$u=[System.Security.Principal.WindowsIdentity]::GetCurrent();$allowed=@($u.User.Value,'S-1-5-18','S-1-5-32-544');$owner=try{{$acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value}}catch{{$null}};if(-not $owner){{try{{$owner=(New-Object System.Security.Principal.NTAccount($acl.Owner)).Translate([System.Security.Principal.SecurityIdentifier]).Value}}catch{{$owner=$acl.Owner}}}};if($allowed -notcontains $owner){{exit 1}};$rules=$acl.Access;if($null -eq $rules -or $rules.Count -eq 0){{exit 2}};$hasAllowed=$false;foreach($r in $rules){{if($r.AccessControlType.ToString() -eq 'Allow'){{$sid=try{{$r.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value}}catch{{$r.IdentityReference.Value}};if($allowed -notcontains $sid){{exit 3}};$hasAllowed=$true}}}};if(-not $hasAllowed){{exit 4}};exit 0;"#
    );
    let output = std::process::Command::new("powershell.exe")
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output();
    let output =
        output.map_err(|e| format!("FORBIDDEN: cannot execute PowerShell ACL validation: {e}"))?;

    if !output.status.success() {
        return Err("FORBIDDEN: helper IPC must be owned by the current user and private".into());
    }
    Ok(())
}

fn endpoint(root: &Path) -> Result<Endpoint, String> {
    if !validate_private(root)?.is_dir() {
        return Err("FORBIDDEN: helper root must be a private directory".into());
    }
    let path = root.join("endpoint.json");
    if !validate_private(&path)?.is_file() {
        return Err("FORBIDDEN: helper endpoint must be a regular file".into());
    }
    let value: Endpoint = serde_json::from_slice(
        &std::fs::read(&path).map_err(|e| format!("REMOTE_RUNTIME_MISSING: {e}"))?,
    )
    .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    if Path::new(&value.address)
        != root
            .canonicalize()
            .map_err(|e| e.to_string())?
            .join("helper.sock")
    {
        return Err("FORBIDDEN: helper socket outside private runtime".into());
    }
    Ok(value)
}

type Listener = super::helper::reactor::IpcListener;

struct BoundRuntime {
    listener: Listener,
    runtime: Arc<Runtime>,
    _lock: std::fs::File,
}

/// A runtime root this process now owns: its lock is held and its endpoint published.
struct BoundRoot {
    root: PathBuf,
    listener: Listener,
    lock: std::fs::File,
}

fn bind_runtime(root: &Path, host: String) -> Result<BoundRuntime, String> {
    let token = format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let bound = bind_root(root, &token)?;
    let runtime = Arc::new(Runtime::new(bound.root, host, token)?);
    Ok(BoundRuntime {
        listener: bound.listener,
        runtime,
        _lock: bound.lock,
    })
}

fn bind_root(root: &Path, token: &str) -> Result<BoundRoot, String> {
    if !root.try_exists().map_err(|e| e.to_string())? {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(root).map_err(|e| e.to_string())?;
        super::private_file(root)?;
    }
    if !validate_private(root)?.is_dir() {
        return Err("FORBIDDEN: helper root must be a private directory".into());
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let lock_path = root.join("runtime.lock");
    if lock_path.symlink_metadata().is_ok() && !validate_private(&lock_path)?.is_file() {
        return Err("FORBIDDEN: helper lock must be a regular file".into());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options.open(&lock_path).map_err(|e| e.to_string())?;
    super::private_file(&lock_path)?;
    lock.try_lock()
        .map_err(|e| format!("REMOTE_RUNTIME_CONFLICT: {e}"))?;
    // The OS lock, not a failed connection probe, authorizes stale-file removal.
    let path = root.join("endpoint.json");
    if path.symlink_metadata().is_ok() {
        let previous = endpoint(&root)?;
        #[cfg(unix)]
        let live = std::os::unix::net::UnixStream::connect(&previous.address).is_ok();
        #[cfg(not(unix))]
        let live = {
            let address: std::net::SocketAddr = previous
                .address
                .parse()
                .map_err(|e: std::net::AddrParseError| e.to_string())?;
            if !address.ip().is_loopback() {
                return Err("FORBIDDEN: helper IPC must be loopback".into());
            }
            std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(1))
                .is_ok()
        };
        if live {
            return Err("REMOTE_RUNTIME_CONFLICT: existing helper is still listening".into());
        }
    }
    #[cfg(unix)]
    let (listener, address) = {
        let socket = root.join("helper.sock");
        if socket.symlink_metadata().is_ok() {
            use std::os::unix::fs::FileTypeExt;
            if !validate_private(&socket)?.file_type().is_socket() {
                return Err("FORBIDDEN: helper socket path is not a socket".into());
            }
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                return Err("REMOTE_RUNTIME_CONFLICT: existing helper is still listening".into());
            }
            std::fs::remove_file(&socket).map_err(|e| e.to_string())?;
        }
        let listener =
            std::os::unix::net::UnixListener::bind(&socket).map_err(|e| e.to_string())?;
        super::private_file(&socket)?;
        (listener, socket.to_string_lossy().into_owned())
    };
    #[cfg(not(unix))]
    let (listener, address) = {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| e.to_string())?;
        let address = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();
        (listener, address)
    };
    let staged = root.join(format!("endpoint-{}.tmp", uuid::Uuid::new_v4()));
    let mut publish = std::fs::OpenOptions::new();
    publish.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        publish.mode(0o600);
    }
    let publication = (|| {
        let mut file = publish.open(&staged).map_err(|e| e.to_string())?;
        super::private_file(&staged)?;
        file.write_all(
            &serde_json::to_vec(&Endpoint {
                address,
                token: token.to_string(),
                pid: Some(std::process::id()),
            })
            .map_err(|e| e.to_string())?,
        )
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())?;
        drop(file);
        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&staged, &path).map_err(|e| e.to_string())
    })();
    if publication.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    publication?;
    Ok(BoundRoot {
        root,
        listener,
        lock,
    })
}

/// The socket a client uses to reach the helper at `address`, with `timeout` on every read
/// and write.
fn connect_endpoint(address: &str, timeout: Duration) -> Result<HelperIpc, String> {
    let stream = connect_helper_ipc(address)?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|_| stream.set_write_timeout(Some(timeout)))
        .map_err(|e| e.to_string())?;
    Ok(stream)
}

/// Sends one authenticated request to the helper serving `root` and returns its `data`.
fn call(root: &Path, op: &str, params: Value, timeout: Duration) -> Result<Value, String> {
    let ep = endpoint(root)?;
    let mut stream = connect_endpoint(&ep.address, timeout)?;
    write_frame(
        &mut stream,
        &json!({ "protocol": 1, "token": ep.token, "op": op, "params": params }),
    )?;
    let response =
        read_frame(&mut stream)?.ok_or("REMOTE_UNAVAILABLE: helper closed the connection")?;
    if response.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(response.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("PROTOCOL_ERROR: malformed helper response")
            .to_string())
    }
}

pub fn is_live(root: &Path, expected_host: &str) -> bool {
    call(root, "handshake", json!({}), Duration::from_millis(500)).is_ok_and(|data| {
        data.get("protocol").and_then(Value::as_u64) == Some(1)
            && data.get("hostId").and_then(Value::as_str) == Some(expected_host)
    })
}

/// How long a helper with no PTY and no connection stays up: [`IDLE_EXIT_AFTER`], or
/// `FERRYX_HELPER_IDLE_EXIT_SECS` seconds (`0` never exits).
fn idle_exit_after() -> Option<Duration> {
    match std::env::var("FERRYX_HELPER_IDLE_EXIT_SECS")
        .ok()
        .and_then(|secs| secs.trim().parse::<u64>().ok())
    {
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
        None => Some(IDLE_EXIT_AFTER),
    }
}

fn journal_panics(journal: &LifecycleJournal) {
    let panic_journal = journal.clone();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        panic_journal.record(&format!("panic: {info}"));
        default_hook(info);
    }));
}

fn listen_journaled(runtime: &Arc<Runtime>, listener: Listener, journal: &LifecycleJournal) {
    let journal = journal.clone();
    runtime.listen(listener, Box::new(move |event: &str| journal.record(event)));
}

/// Removes the socket and `endpoint.json` of every root this process published, so the next
/// `start` spawns a fresh helper instead of probing one that is gone.
fn unpublish(runtime: &Runtime) {
    for root in runtime.held_roots() {
        if endpoint(&root).ok().and_then(|ep| ep.pid) != Some(std::process::id()) {
            continue;
        }
        #[cfg(unix)]
        let _ = std::fs::remove_file(root.join("helper.sock"));
        let _ = std::fs::remove_file(root.join("endpoint.json"));
    }
}

/// Serves until the event loop asks the helper to exit (idle, or retired with no PTY left),
/// then leaves no endpoint behind and exits.
fn serve_until_stopped(runtime: Arc<Runtime>, journal: LifecycleJournal) -> Result<(), String> {
    super::hygiene::start();
    let reason = runtime
        .wait_for_stop(None)
        .ok_or("REMOTE_RUNTIME_INVALID: helper lifecycle lock poisoned")?;
    unpublish(&runtime);
    journal.record(&format!("exit: {reason} pid={}", std::process::id()));
    std::process::exit(0);
}

pub fn daemon(root: PathBuf, host: String, resume: Option<PathBuf>) -> Result<(), String> {
    let descriptor_limit = crate::fd_limit::raise_file_descriptor_limit()
        .map_or_else(|| "unknown".to_string(), |limit| limit.to_string());
    if let Some(state) = resume {
        #[cfg(unix)]
        return resume_daemon(root, &state, &descriptor_limit);
        #[cfg(not(unix))]
        return Err(format!(
            "UNSUPPORTED: {} cannot be resumed: in-place upgrade needs exec",
            state.display()
        ));
    }
    let previous_pid = endpoint(&root).ok().and_then(|previous| previous.pid);
    let bound = bind_runtime(&root, host)?;
    remove_stale_resume_states(bound.runtime.root());
    let journal = LifecycleJournal::open(&root);
    if let Some(pid) = previous_pid.filter(|pid| *pid != std::process::id()) {
        // Anything the previous helper could report (accept failures, a panic) is already above
        // this line; a signal, crash or OOM kill leaves only this gap.
        journal.record(&format!("previous helper pid={pid} is gone"));
    }
    journal.record(&format!(
        "start pid={} nofile={descriptor_limit}",
        std::process::id()
    ));
    journal_panics(&journal);
    println!("{}", json!({"event":"ready","protocol":1}));
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let BoundRuntime {
        listener,
        runtime,
        _lock: lock,
    } = bound;
    runtime.set_idle_exit(idle_exit_after());
    runtime.hold_root(HeldRoot {
        root: runtime.root().to_path_buf(),
        lock,
        #[cfg(unix)]
        listener_fd: std::os::fd::AsRawFd::as_raw_fd(&listener),
    });
    listen_journaled(&runtime, listener, &journal);
    serve_until_stopped(runtime, journal)
}

/// `daemon --resume-state`: this process just re-executed itself in place. Re-adopts every
/// session and root from the state file, also serves `root` (the current version's root) when
/// it can, and answers the connection that asked for the upgrade.
#[cfg(unix)]
fn resume_daemon(root: PathBuf, state: &Path, descriptor_limit: &str) -> Result<(), String> {
    let bytes = validate_private(state)
        .and_then(|meta| {
            if meta.is_file() {
                std::fs::read(state).map_err(|e| e.to_string())
            } else {
                Err("FORBIDDEN: resume state must be a regular file".into())
            }
        })
        .map_err(|e| format!("REMOTE_RUNTIME_INVALID: resume state: {e}"))?;
    let handed_back = super::helper::upgrade::take_fallback_reason();
    // Every inherited descriptor stays open without FD_CLOEXEC until `commit` adopts it; no
    // child may be forked meanwhile.
    let fork = super::hygiene::FORK_GUARD.lock();
    let resumed = match super::helper::upgrade::resume(&bytes) {
        Ok(resumed) => resumed,
        Err(error) => {
            let fallback =
                super::helper::upgrade::fall_back(&bytes, state, &error, handed_back.is_some());
            let _ = std::fs::remove_file(state);
            return Err(format!("{error}; falling back failed: {fallback}"));
        }
    };
    let _ = std::fs::remove_file(state);
    // From here on nothing makes this process exit before it serves: a failure is journaled.
    let resumed = resumed.commit();
    drop(fork);
    let runtime = resumed.runtime;
    let primary = runtime.root().to_path_buf();
    let journal = LifecycleJournal::open(&primary);
    journal.record(&format!(
        "resumed in place pid={} version={HELPER_VERSION} generation={} nofile={descriptor_limit}{}",
        std::process::id(),
        runtime.generation_count(),
        handed_back
            .as_deref()
            .map(|reason| format!(" after a failed upgrade: {reason}"))
            .unwrap_or_default(),
    ));
    journal_panics(&journal);
    for listener in resumed.listeners {
        listen_journaled(&runtime, listener, &journal);
    }
    let current = root.canonicalize().unwrap_or_else(|_| root.clone());
    if handed_back.is_none() && !runtime.held_roots().contains(&current) {
        match bind_root(&root, runtime.token()) {
            Ok(bound) => {
                runtime.hold_root(HeldRoot {
                    root: bound.root.clone(),
                    lock: bound.lock,
                    listener_fd: std::os::fd::AsRawFd::as_raw_fd(&bound.listener),
                });
                journal.record(&format!("also serving {}", bound.root.display()));
                listen_journaled(&runtime, bound.listener, &journal);
            }
            Err(error) => journal.record(&format!(
                "current root {} not served: {error}",
                root.display()
            )),
        }
    }
    runtime.set_idle_exit(idle_exit_after());
    remove_stale_resume_states(&primary);
    for (stream, mux) in resumed.clients {
        runtime.adopt_carried(stream, mux);
    }
    if let Err(error) = runtime.answer_upgrade(resumed.requester, handed_back) {
        journal.record(&format!("upgrade requester not answered: {error}"));
    }
    serve_until_stopped(runtime, journal)
}

/// Deletes resume state an earlier upgrade left behind (it crashed between writing and reading
/// it). Only the holder of `runtime.lock` calls this, so no live upgrade owns these files.
fn remove_stale_resume_states(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("resume-") && name.ends_with(".json") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Append-only record of why this runtime's helper started and stopped, kept next to
/// `endpoint.json`. The helper's stderr goes to a startup file that `start` deletes once the
/// handshake succeeds, so without this a helper death leaves no trace on the host. The file stays
/// open for the helper's lifetime: the event that most needs recording is descriptor exhaustion,
/// when opening it again would fail.
#[derive(Clone)]
struct LifecycleJournal {
    file: Option<Arc<Mutex<std::fs::File>>>,
}

const LIFECYCLE_JOURNAL: &str = "helper-lifecycle.log";
const LIFECYCLE_JOURNAL_MAX_BYTES: u64 = 256 * 1024;

impl LifecycleJournal {
    fn open(root: &Path) -> Self {
        let path = root
            .canonicalize()
            .unwrap_or_else(|_| root.to_path_buf())
            .join(LIFECYCLE_JOURNAL);
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > LIFECYCLE_JOURNAL_MAX_BYTES) {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = match options.open(&path) {
            Ok(file) => Some(Arc::new(Mutex::new(file))),
            Err(error) => {
                eprintln!("SSH_HELPER_JOURNAL: {error}");
                None
            }
        };
        Self { file }
    }

    fn record(&self, event: &str) {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis());
        let line = format!("{millis} {}\n", event.replace('\n', " "));
        let written = match &self.file {
            Some(file) => file
                .lock()
                .map_err(|_| std::io::Error::other("journal lock poisoned"))
                .and_then(|mut file| file.write_all(line.as_bytes())),
            None => Err(std::io::Error::other("journal unavailable")),
        };
        if let Err(error) = written {
            eprintln!("SSH_HELPER_JOURNAL: {error}: {line}");
        }
    }
}

pub fn start(root: PathBuf, host: String, upgrade_older: bool) -> Result<(), String> {
    if root.symlink_metadata().is_ok() {
        if !validate_private(&root)?.is_dir() {
            return Err("FORBIDDEN: helper root must be a private directory".into());
        }
    } else {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&root).map_err(|e| e.to_string())?;
        super::private_file(&root)?;
    }

    let root = root.canonicalize().map_err(|e| e.to_string())?;

    if is_live(&root, &host) {
        println!("{}", json!({"event":"ready","protocol":1}));
        std::io::stdout().flush().map_err(|e| e.to_string())?;
        return Ok(());
    }

    if upgrade_older && replace_older_helpers(&root, &host) {
        println!("{}", json!({"event":"ready","protocol":1}));
        std::io::stdout().flush().map_err(|e| e.to_string())?;
        return Ok(());
    }

    #[cfg(windows)]
    {
        process_windows::start(&root, &host)
    }

    #[cfg(not(windows))]
    {
        let current_exe =
            std::env::current_exe().map_err(|e| format!("REMOTE_RUNTIME_INVALID: {e}"))?;
        #[cfg(target_os = "linux")]
        {
            match try_systemd_unit(&current_exe, &root, &host) {
                Ok(()) => {
                    println!("{}", json!({"event":"ready","protocol":1}));
                    std::io::stdout().flush().map_err(|e| e.to_string())?;
                    return Ok(());
                }
                Err(UnitLaunchError::Unavailable(reason)) => {
                    eprintln!("SSH_HELPER_UNIT_FALLBACK: {reason}");
                }
                Err(UnitLaunchError::Failed(message)) => return Err(message),
            }
        }
        let mut command = std::process::Command::new(&current_exe);
        let root_str = root
            .to_str()
            .ok_or("REMOTE_RUNTIME_INVALID: root is not valid UTF-8")?;
        command.args(["daemon", "--root", root_str, "--host-id", &host]);
        command.stdin(std::process::Stdio::null());
        command.stdout(std::process::Stdio::null());

        let log_path = root.join(format!("startup-{}.tmp", uuid::Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let log_file = options.open(&log_path).map_err(|e| e.to_string())?;
        super::private_file(&log_path)?;
        command.stderr(log_file);

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: libc::setsid is an async-signal-safe POSIX syscall with no pointers,
            // allocations, or preconditions. Calling it between fork and exec creates a new
            // session leader without a controlling terminal, cleanly decoupling the daemon from
            // the caller's SSH session while allowing PTY shells to manage their own signals.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let mut child = command.spawn().map_err(|e| {
            let _ = std::fs::remove_file(&log_path);
            format!("REMOTE_RUNTIME_SPAWN_FAILED: {e}")
        })?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let outcome = wait_for_spawned_helper(&root, &host, deadline, || {
            let Ok(Some(status)) = child.try_wait() else {
                return None;
            };
            let detail = std::fs::read_to_string(&log_path).unwrap_or_default();
            let detail = detail.trim();
            Some(if detail.is_empty() {
                format!(
                    "REMOTE_RUNTIME_EXITED: helper daemon exited prematurely with status {status}"
                )
            } else {
                format!("REMOTE_RUNTIME_EXITED: helper daemon exited ({status}): {detail}")
            })
        });
        let _ = std::fs::remove_file(&log_path);
        match outcome {
            SpawnWait::Ready => {
                println!("{}", json!({"event":"ready","protocol":1}));
                std::io::stdout().flush().map_err(|e| e.to_string())?;
                Ok(())
            }
            SpawnWait::Exited(message) => Err(message),
            SpawnWait::Timeout => {
                let _ = child.kill();
                let _ = child.wait();
                Err(
                    "REMOTE_RUNTIME_TIMEOUT: helper daemon failed to become ready within deadline"
                        .into(),
                )
            }
        }
    }
}

/// Numeric `year.build.patch` of a helper version, for ordering helper generations.
fn calver(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// How long `start` waits for an older helper to finish an in-place upgrade: the helper's own
/// wait for idle connections plus the re-exec.
#[cfg(unix)]
const UPGRADE_CALL_TIMEOUT: Duration = Duration::from_secs(45);

/// Live helpers of older versions for this host. Every version keeps its runtime roots side by
/// side (`<versions>/<tag>/<name>`), so they are this root's namesakes one level up; the newest
/// comes first.
fn older_live_helpers(root: &Path, host: &str) -> Vec<PathBuf> {
    let (Some(name), Some(versions), Some(current)) = (
        root.file_name(),
        root.parent().and_then(Path::parent),
        calver(HELPER_VERSION),
    ) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(versions) else {
        return Vec::new();
    };
    let mut older: Vec<((u64, u64, u64), PathBuf)> = entries
        .flatten()
        .map(|entry| entry.path().join(name))
        .filter(|candidate| candidate != root && candidate.join("endpoint.json").is_file())
        .filter_map(|candidate| {
            let handshake = call(
                &candidate,
                "handshake",
                json!({}),
                Duration::from_millis(500),
            )
            .ok()?;
            if handshake.get("hostId").and_then(Value::as_str) != Some(host) {
                return None;
            }
            let version = calver(handshake.get("helperVersion")?.as_str()?)?;
            (version < current).then_some((version, candidate))
        })
        .collect();
    older.sort_by(|a, b| b.0.cmp(&a.0));
    older.into_iter().map(|(_, candidate)| candidate).collect()
}

/// Retires every older live helper of this host instead of leaving it running beside the new
/// one. On Unix each re-executes itself in place as this binary (sessions, PIDs and sockets
/// intact) and the first one also takes over `root`; on Windows, which has no exec, each gets
/// `retire` and exits once its sessions end. True when `root` is now served.
fn replace_older_helpers(root: &Path, host: &str) -> bool {
    let older = older_live_helpers(root, host);
    if older.is_empty() {
        return false;
    }
    #[cfg(unix)]
    let binary = match std::env::current_exe() {
        Ok(binary) => binary,
        Err(error) => {
            eprintln!("SSH_HELPER_UPGRADE_FAILED: {error}");
            return false;
        }
    };
    for candidate in older {
        #[cfg(unix)]
        let outcome = call(
            &candidate,
            "upgrade",
            json!({ "binary": binary, "root": root }),
            UPGRADE_CALL_TIMEOUT,
        );
        #[cfg(windows)]
        let outcome = call(&candidate, "retire", json!({}), Duration::from_secs(5));
        match outcome {
            Ok(data) => eprintln!("SSH_HELPER_REPLACED: {}: {data}", candidate.display()),
            Err(error) => {
                eprintln!(
                    "SSH_HELPER_REPLACE_FAILED: {}: {error}",
                    candidate.display()
                )
            }
        }
    }
    is_live(root, host)
}

#[cfg(any(not(windows), test))]
pub(crate) enum SpawnWait {
    Ready,
    Exited(String),
    Timeout,
}

#[cfg(any(not(windows), test))]
/// Waits for the helper this start spawned to answer the handshake. A spawned helper that exits
/// because it lost `runtime.lock` lost a race to a concurrent start for the same root (two
/// sessions on one host reconnecting together): the winner is the helper we wanted, so keep
/// waiting for it to come up instead of failing the reconnect.
pub(crate) fn wait_for_spawned_helper(
    root: &Path,
    host: &str,
    deadline: std::time::Instant,
    mut exited: impl FnMut() -> Option<String>,
) -> SpawnWait {
    let mut lost_lock_race = false;
    while std::time::Instant::now() < deadline {
        if is_live(root, host) {
            return SpawnWait::Ready;
        }
        if !lost_lock_race {
            if let Some(message) = exited() {
                if !message.contains("REMOTE_RUNTIME_CONFLICT") {
                    return SpawnWait::Exited(message);
                }
                lost_lock_race = true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    SpawnWait::Timeout
}

#[cfg(any(target_os = "linux", test))]
/// Unit identity is (host, runtime root): one host with two qualified roots must never
/// share a unit - an active unit for another root would otherwise satisfy the
/// "already running" check while the requested root stays dead - and a repeated
/// start for the same root stays idempotent. Units from older roots keep serving
/// their own roots untouched.
///
/// [`root_unit_digest`] only disambiguates names (it is not a security boundary), so
/// no hashing dependency is added here.
fn helper_unit_name(host: &str, root: &Path) -> String {
    let mut sanitized: String = host
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized.push_str("default");
    }
    sanitized.truncate(64);
    format!("ferryx-helper-{sanitized}-{}", root_unit_digest(root))
}

/// Standard-library hash of the runtime root path, rendered as 16 lowercase hex
/// characters. Only a name disambiguator: an algorithm change across Rust releases
/// would merely mint a new unit name for the same root, and a same-root conflict is
/// still caught by the socket/endpoint liveness check.
#[cfg(any(target_os = "linux", test))]
fn root_unit_digest(root: &Path) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.to_string_lossy().as_ref().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(any(target_os = "linux", test))]
fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

#[cfg(any(target_os = "linux", test))]
fn forwarded_env(env: &[(OsString, OsString)]) -> Vec<(String, String)> {
    const DENY: [&str; 5] = [
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
        "SSH_SESSION_ID",
        "SSH_ASKPASS",
    ];
    env.iter()
        .filter_map(|(key, value)| {
            let key = key.to_str()?;
            if DENY.contains(&key) || !valid_env_name(key) {
                return None;
            }
            let value = value.to_str()?;
            if value.is_empty() {
                return None;
            }
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

/// Slice the remote helper runs in.
///
/// Deliberately outside `app.slice`. Distributions and host configs routinely
/// mark `app.slice` as the only pool systemd-oomd may kill (omarchy ships
/// `/usr/lib/systemd/user/app.slice.d/10-oomd.conf` doing exactly that), and a
/// transient unit's slice is inherited by every process it spawns. Since all
/// PTY children of a host live under the helper's cgroup, being inside that
/// pool means a single memory-heavy build or test run makes oomd kill the whole
/// unit and every terminal session on the host with it. A slice under `-.slice`
/// inherits `ManagedOOMSwap=auto`/`ManagedOOMMemoryPressure=auto` instead, which
/// keeps oomd from ever electing the helper as a kill target.
#[cfg(any(target_os = "linux", test))]
const HELPER_SLICE: &str = "ferryx-helper.slice";

#[cfg(any(target_os = "linux", test))]
pub(crate) fn unit_launch_args(
    exe: &Path,
    root: &Path,
    host: &str,
    env: &[(OsString, OsString)],
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--user".into(),
        format!("--unit={}", helper_unit_name(host, root)).into(),
        // Keep the helper out of app.slice: host oomd configs commonly mark
        // app.slice as the sole kill pool (omarchy does), and every PTY child
        // inherits this cgroup, so one heavy build would take every pane down.
        format!("--slice={}", HELPER_SLICE).into(),
        "--collect".into(),
        "--quiet".into(),
    ];
    for (key, value) in forwarded_env(env) {
        args.push(format!("--setenv={key}={value}").into());
    }
    args.push("--".into());
    args.push(exe.as_os_str().to_os_string());
    args.push("daemon".into());
    args.push("--root".into());
    args.push(root.as_os_str().to_os_string());
    args.push("--host-id".into());
    args.push(host.into());
    args
}

#[cfg(target_os = "linux")]
enum UnitLaunchError {
    Unavailable(String),
    Failed(String),
}

#[cfg(target_os = "linux")]
fn unit_active_state(unit: &str) -> Result<String, UnitLaunchError> {
    let output = std::process::Command::new("systemctl")
        .args(["--user", "show", unit, "-p", "ActiveState", "--value"])
        .output()
        .map_err(|e| UnitLaunchError::Unavailable(format!("SYSTEMD_UNAVAILABLE: {e}")))?;
    if !output.status.success() {
        return Err(UnitLaunchError::Unavailable(format!(
            "SYSTEMD_UNAVAILABLE: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(target_os = "linux")]
fn try_systemd_unit(exe: &Path, root: &Path, host: &str) -> Result<(), UnitLaunchError> {
    let unit = helper_unit_name(host, root);
    let active = matches!(
        unit_active_state(&unit)?.as_str(),
        "active" | "activating" | "reloading"
    );
    if !active {
        let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let args = unit_launch_args(exe, root, host, &env);
        let output = std::process::Command::new("systemd-run")
            .args(&args)
            .output()
            .map_err(|e| {
                UnitLaunchError::Unavailable(format!(
                    "REMOTE_RUNTIME_SPAWN_FAILED: systemd-run: {e}"
                ))
            })?;
        if !output.status.success() {
            let recheck = matches!(
                unit_active_state(&unit).unwrap_or_default().as_str(),
                "active" | "activating" | "reloading"
            );
            if !recheck {
                return Err(UnitLaunchError::Unavailable(format!(
                    "REMOTE_RUNTIME_SPAWN_FAILED: systemd-run: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if is_live(root, host) {
            return Ok(());
        }
        match unit_active_state(&unit)?.as_str() {
            "failed" | "inactive" => {
                return Err(UnitLaunchError::Failed(format!(
                    "REMOTE_RUNTIME_EXITED: systemd unit {unit} is not running"
                )))
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    Err(UnitLaunchError::Failed(format!(
        "REMOTE_RUNTIME_TIMEOUT: helper daemon did not become ready via systemd unit {unit}"
    )))
}

/// How long `bridge --stdio` waits for the next client request before it exits.
///
/// An SSH server cannot be relied on to end a session whose client vanished: Tailscale SSH and
/// OpenSSH with the default `ClientAliveInterval 0` keep an idle channel open indefinitely, so
/// a bridge blocked on stdin would outlive its client for as long as the host stays up. Desktop
/// clients send a request on every bridge connection at least once per
/// `ssh::bridge::KEEPALIVE_INTERVAL`, well inside this bound.
pub const BRIDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

pub(crate) const BRIDGE_OPS: [&str; 16] = [
    "handshake",
    "project.register",
    "project.list",
    "worktree.create",
    "pty.spawn",
    "pty.list",
    "pty.describe",
    "pty.read",
    "pty.write",
    "pty.resize",
    "pty.stop",
    "dag.inventory",
    "dag.poll",
    "dag.subscribe",
    "dag.next",
    "dag.unsubscribe",
];

type HelperIpc = super::helper::reactor::IpcStream;

fn connect_helper_ipc(address: &str) -> Result<HelperIpc, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !validate_private(Path::new(address))?
            .file_type()
            .is_socket()
        {
            return Err("FORBIDDEN: helper IPC must be a socket".into());
        }
        std::os::unix::net::UnixStream::connect(address).map_err(|e| e.to_string())
    }
    #[cfg(not(unix))]
    {
        let address: std::net::SocketAddr = address
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;
        if !address.ip().is_loopback() {
            return Err("FORBIDDEN: helper IPC must be loopback".into());
        }
        std::net::TcpStream::connect(address).map_err(|e| e.to_string())
    }
}

struct BridgeState {
    /// Requests forwarded to the daemon whose response has not been written back yet.
    pending: usize,
    last_request: Instant,
    end: Option<Result<(), String>>,
}

/// `output` has its own lock so a client that stops reading can stall only the writer,
/// never the thread that enforces the idle bound.
struct BridgeShared<O> {
    state: Mutex<BridgeState>,
    output: Mutex<O>,
    changed: Condvar,
}

impl<O> BridgeShared<O> {
    fn lock(&self) -> MutexGuard<'_, BridgeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn output(&self) -> MutexGuard<'_, O> {
        self.output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits until every forwarded request has been answered or the bridge has ended.
    fn settled<'a>(&'a self, state: MutexGuard<'a, BridgeState>) -> MutexGuard<'a, BridgeState> {
        self.changed
            .wait_while(state, |s| s.pending != 0 && s.end.is_none())
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Records the first reason the bridge ends; later reasons are consequences of it.
    fn finish(&self, result: Result<(), String>) {
        let mut state = self.lock();
        if state.end.is_none() {
            state.end = Some(result);
        }
        self.changed.notify_all();
    }
}

fn forward_requests<O: Write>(
    input: &mut impl Read,
    daemon: &mut impl Write,
    token: &str,
    shared: &BridgeShared<O>,
) -> Result<(), String> {
    while let Some(mut request) = read_frame(input)? {
        let op = request.get("op").and_then(Value::as_str).unwrap_or("");
        let allowed = BRIDGE_OPS.contains(&op);
        let mut state = shared.lock();
        state.last_request = Instant::now();
        if !allowed {
            // Responses must stay in request order, so earlier forwarded requests go first.
            if shared.settled(state).end.is_some() {
                return Ok(());
            }
            write_frame(
                &mut *shared.output(),
                &json!({"ok":false,"error":"UNSUPPORTED: operation not allowlisted"}),
            )?;
            continue;
        }
        state.pending += 1;
        drop(state);
        request["token"] = json!(token);
        write_frame(daemon, &request).map_err(|e| format!("REMOTE_UNAVAILABLE: {e}"))?;
    }
    // Client EOF: every forwarded request still receives its response before the bridge ends.
    drop(shared.settled(shared.lock()));
    Ok(())
}

fn forward_responses<O: Write>(
    daemon: &mut impl Read,
    shared: &BridgeShared<O>,
) -> Result<(), String> {
    loop {
        let response = read_frame(daemon)
            .map_err(|e| format!("REMOTE_UNAVAILABLE: {e}"))?
            .ok_or_else(|| "REMOTE_UNAVAILABLE: daemon EOF".to_string())?;
        if shared.lock().pending == 0 {
            return Err("PROTOCOL_ERROR: helper daemon sent an unsolicited frame".into());
        }
        // Only this thread decrements `pending`, so the check above still holds here.
        write_frame(&mut *shared.output(), &response)?;
        let mut state = shared.lock();
        state.pending -= 1;
        shared.changed.notify_all();
    }
}

/// Relays framed requests from `input` to the helper daemon and responses back to `output`.
///
/// The bridge ends on whichever comes first: client EOF (after every forwarded request is
/// answered), the daemon side closing or failing, or `BRIDGE_IDLE_TIMEOUT` without a client
/// request while nothing is in flight. The daemon side is read continuously, so a daemon that
/// dies or is replaced ends its bridges immediately instead of when the next request arrives.
///
/// A blocking stdin read cannot be interrupted portably, so the request thread is never joined:
/// the binary exits when this returns, which ends the thread and closes the SSH channel.
pub fn bridge<I, O>(root: &Path, input: I, output: O) -> Result<(), String>
where
    I: Read + Send + 'static,
    O: Write + Send + 'static,
{
    bridge_with_idle_timeout(root, input, output, BRIDGE_IDLE_TIMEOUT)
}

fn bridge_with_idle_timeout<I, O>(
    root: &Path,
    mut input: I,
    output: O,
    idle_timeout: Duration,
) -> Result<(), String>
where
    I: Read + Send + 'static,
    O: Write + Send + 'static,
{
    let endpoint = endpoint(root)?;
    let stream = connect_helper_ipc(&endpoint.address)?;
    let mut to_daemon = stream.try_clone().map_err(|e| e.to_string())?;
    let mut from_daemon = stream.try_clone().map_err(|e| e.to_string())?;
    let shared = Arc::new(BridgeShared {
        state: Mutex::new(BridgeState {
            pending: 0,
            last_request: Instant::now(),
            end: None,
        }),
        output: Mutex::new(output),
        changed: Condvar::new(),
    });

    let requests = Arc::clone(&shared);
    let token = endpoint.token;
    std::thread::spawn(move || {
        let result = forward_requests(&mut input, &mut to_daemon, &token, &requests);
        requests.finish(result);
        // Lets the daemon release this connection's subscriptions.
        let _ = to_daemon.shutdown(std::net::Shutdown::Write);
    });
    let responses = Arc::clone(&shared);
    std::thread::spawn(move || {
        let result = forward_responses(&mut from_daemon, &responses);
        responses.finish(result);
    });

    let mut state = shared.lock();
    let result = loop {
        if let Some(result) = state.end.take() {
            break result;
        }
        let idle_for = state.last_request.elapsed();
        if state.pending == 0 && idle_for >= idle_timeout {
            break Err(format!(
                "REMOTE_IDLE_TIMEOUT: no client request for {}s",
                idle_timeout.as_secs()
            ));
        }
        let wait = if state.pending == 0 {
            idle_timeout - idle_for
        } else {
            idle_timeout
        };
        state = shared
            .changed
            .wait_timeout(state, wait)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0;
    };
    drop(state);
    let _ = stream.shutdown(std::net::Shutdown::Write);
    result
}

/// Binary entry: integrator calls this instead of any Tauri initialization.
pub fn run(args: impl IntoIterator<Item = String>) -> Result<(), String> {
    let args: Vec<_> = args.into_iter().collect();
    // `agent-hook <agent> <event>` is run by an agent's hook on an SSH host, inside a pane that has
    // no helper root. It is the desktop's own reporter (`agent_hook_core.rs`), always exits 0 and
    // never blocks the agent, so it is answered before the root requirement below.
    if args.first().map(String::as_str) == Some(super::agent_hook_core::AGENT_HOOK_SUBCOMMAND) {
        super::agent_hook_core::run(args[1..].iter().map(std::ffi::OsString::from));
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("{HELPER_VERSION}");
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--capabilities") {
        println!("{}", capabilities_report());
        return Ok(());
    }
    // The preflight an older helper runs before it re-executes itself as this binary.
    #[cfg(unix)]
    if args.iter().any(|arg| arg == "--resume-state-format") {
        println!("{}", super::helper::upgrade::STATE_FORMAT);
        return Ok(());
    }
    let flag = |name: &str| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    let root = flag("--root")
        .or_else(|| std::env::var("FERRYX_REMOTE_ROOT").ok())
        .map(PathBuf::from)
        .ok_or("REMOTE_RUNTIME_MISSING: configure FERRYX_REMOTE_ROOT or --root")?;
    match args.first().map(String::as_str) {
        Some("start") => start(
            root,
            flag("--host-id").ok_or("INVALID_REQUEST: --host-id required")?,
            args.iter().any(|arg| arg == "--upgrade-older"),
        ),
        Some("daemon") => daemon(
            root,
            flag("--host-id").ok_or("INVALID_REQUEST: --host-id required")?,
            flag("--resume-state").map(PathBuf::from),
        ),
        Some("bridge") if args.iter().any(|arg|arg=="--mux") => mux::bridge_mux(&root,std::io::stdin(),std::io::stdout()),
        Some("bridge") if args.iter().any(|arg|arg=="--stdio") => bridge(&root,std::io::stdin(),std::io::stdout()),
        _ => Err("Usage: ferryx-remote-helper start|daemon --root <private-root> --host-id <id> | bridge --stdio|--mux [--root <private-root>]".into()),
    }
}

/// Starts a helper daemon on `root` serving every connection, for tests outside this module
/// that need a real helper on the far side of a mux.
#[cfg(test)]
pub(crate) fn serve_test_daemon(root: &Path, host: &str) -> Arc<Runtime> {
    let bound = bind_runtime(root, host.to_string()).unwrap();
    bound.runtime.listen(
        bound.listener,
        Box::new(|event: &str| eprintln!("SSH_HELPER_TEST: {event}")),
    );
    // The runtime lock must outlive the test, like the daemon's process-long hold.
    std::mem::forget(bound._lock);
    bound.runtime
}

#[cfg(test)]
use super::helper::reactor::accept_retry_delay;
#[cfg(all(test, unix))]
use super::helper::reactor::AcceptBackoff;

#[cfg(test)]
#[path = "helper_service_tests.rs"]
mod helper_service_tests;

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod lifecycle_tests;
