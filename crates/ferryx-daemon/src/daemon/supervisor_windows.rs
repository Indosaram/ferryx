//! Windows backend of [`crate::daemon::supervisor`]: one per-user scheduled task per daemon runtime
//! generation, each running that generation's watchdog.
//!
//! Every generation is a staged, immutable copy of the daemon runtime
//! ([`crate::daemon::runtime_stage`]) under `%LOCALAPPDATA%\Ferryx\daemon-runtime\<key>`, and gets
//! its own task `Ferryx\<name>-<key>` that runs `<staged ferryx-daemon.exe> --daemon-supervisor`. A task
//! never points at the GUI's executable, so replacing or removing the app leaves every running
//! daemon's binary untouched.
//!
//! Task Scheduler cannot restart the daemon by itself. Todo 21 measured that `RestartOnFailure`
//! relaunches neither after a non-zero exit nor after `taskkill /F`: it only covers a task that
//! fails to *start*. So the watchdog spawns `<its own staged exe> --daemon` outside the task's job,
//! waits on the process handle, and:
//!
//! * respawns after a non-zero exit (1 s backoff, at most [`MAX_CRASHES_PER_WINDOW`] per minute);
//! * after exit 0, stops at once when the daemon left a retirement marker; otherwise looks for a
//!   successor through the runtime dir's `daemon.port` and waits on that process instead;
//! * stops without spawning whenever a daemon of another protocol version serves the endpoint: that
//!   daemon belongs to another generation, which has its own task;
//! * exits once a daemon left with exit 0 and no successor took over.
//!
//! Registration never touches a running instance: an existing task is never recreated, deleted or
//! ended, and it is `/Run` only when no daemon owner exists. Only the newest generation keeps the
//! logon trigger; older tasks lose it through a definition re-import (`/Query /XML`, then
//! `/Create /XML /F`), which Task Scheduler applies to future runs only.
//!
//! The task is per user (`InteractiveToken`, `LeastPrivilege`), never a service and never elevated.
//! Store (MSIX) installs are unsupported: the Store owns their lifecycle.
#![cfg_attr(not(windows), allow(dead_code))]

use super::owner_admission::{Endpoint, LockState, OwnerProbe, OwnerRecord, StartingRecord};
use super::runtime_stage::StagedRuntime;
use super::supervisor::{non_empty, Env, Result, SUPERVISOR_NAME_ENV};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Base task name under the `Ferryx` task folder when no QA override is set. Generation tasks append
/// `-<generation key>`; the bare name is the legacy single task (todo 14 migrates it).
pub const DEFAULT_TASK_NAME: &str = "Daemon";
/// The argument that runs the watchdog instead of the GUI or the daemon.
pub const SUPERVISOR_ARG: &str = "--daemon-supervisor";
/// Carries one isolation variable from the task definition into the watchdog (`--env KEY=VALUE`).
/// A task action has no environment block, so without this a QA task would start a watchdog that
/// manages the user's real runtime directory.
pub const ENV_ARG: &str = "--env";
/// The only variables the task may forward; anything else on the command line is refused.
/// `FERRYX_HUB` keeps a QA run's `off` so its daemon never opens the user's hub.
pub const FORWARDED_ENV: [&str; 5] = [
    "FERRYX_DATA_DIR",
    "FERRYX_RUNTIME_DIR",
    "FERRYX_SESSION_DIR",
    SUPERVISOR_NAME_ENV,
    "FERRYX_HUB",
];

/// QA barrier channel of a `local-split-qa` build (todo 12), forwarded beside [`FORWARDED_ENV`]
/// only into a QA-named task. FERRYX_QA_DISABLE_CONTROL reaches the task's daemon only this way:
/// the GUI never starts the daemon itself (only3 Q09 part 3 got a daemon with control bound).
#[cfg(feature = "local-split-qa")]
pub const QA_FORWARDED_ENV: [&str; 4] = [
    "FERRYX_QA_BARRIER_DIR",
    "FERRYX_QA_RUN_ID",
    crate::ssh::direct::QA_SSH_KNOWN_HOSTS_ENV,
    "FERRYX_QA_DISABLE_CONTROL",
];
#[cfg(not(feature = "local-split-qa"))]
pub const QA_FORWARDED_ENV: [&str; 0] = [];

pub const RESPAWN_BACKOFF: Duration = Duration::from_secs(1);
pub const CRASH_WINDOW: Duration = Duration::from_secs(60);
pub const MAX_CRASHES_PER_WINDOW: usize = 5;
/// How long an exit 0 waits for a successor to publish its endpoint. A successor waits up to 15 s
/// for the predecessor's instance lock (`handover::successor_lock_wait`) before it binds.
pub const SUCCESSOR_WAIT: Duration = Duration::from_secs(20);

const LOGON_TRIGGER_OPEN: &str = "<LogonTrigger";
const LOGON_TRIGGER_CLOSE: &str = "</LogonTrigger>";
const RESTART_ON_FAILURE_OPEN: &str = "<RestartOnFailure";
const RESTART_ON_FAILURE_CLOSE: &str = "</RestartOnFailure>";

/// Store/MSIX installs never get a task: the Store owns their install and update lifecycle.
pub fn supported_for_install(managed_externally: bool) -> bool {
    !managed_externally
}

/// The base task name (`Ferryx\Daemon`, or the QA override). On its own it names the legacy task.
pub fn task_name(env: Env<'_>) -> String {
    let name = non_empty(env, SUPERVISOR_NAME_ENV)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_TASK_NAME.to_string());
    format!("Ferryx\\{name}")
}

/// The task of one runtime generation: `<task_name>-<generation key>`.
pub fn generation_task_name(env: Env<'_>, key: &str) -> String {
    format!("{}-{key}", task_name(env))
}

/// Where this user's task definitions are kept, under the user's own local app data.
fn supervisor_dir(env: Env<'_>) -> Result<PathBuf> {
    let base = non_empty(env, "LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
    Ok(PathBuf::from(base).join("Ferryx").join("supervisor"))
}

/// The definition file of one task: what `/Create /XML` imported, one file per task name.
pub fn task_xml_path(env: Env<'_>, name: &str) -> Result<PathBuf> {
    Ok(supervisor_dir(env)?.join(format!("{}.xml", name.replace('\\', "-"))))
}

pub fn forwarded_env(env: Env<'_>) -> Vec<(String, String)> {
    let qa = if non_empty(env, SUPERVISOR_NAME_ENV).is_some() {
        &QA_FORWARDED_ENV[..]
    } else {
        &[][..]
    };
    FORWARDED_ENV
        .iter()
        .chain(qa.iter())
        .filter_map(|key| {
            non_empty(env, key).map(|value| (key.to_string(), value.to_string_lossy().into_owned()))
        })
        .collect()
}

/// Quotes one argument for `CommandLineToArgvW`: backslashes are literal except before a quote,
/// so a run of them before a quote (or before the closing quote) is doubled.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(other);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

pub fn task_arguments(forwarded: &[(String, String)]) -> String {
    let mut args = SUPERVISOR_ARG.to_string();
    for (key, value) in forwarded {
        args.push(' ');
        args.push_str(ENV_ARG);
        args.push(' ');
        args.push_str(&quote_windows_arg(&format!("{key}={value}")));
    }
    args
}

pub fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The task definition. It starts at logon, never overlaps itself, never times out, ignores battery
/// state, and runs as the logged-on user without elevation. `RestartOnFailure` only covers a
/// watchdog that fails to start; restarting the daemon itself is the watchdog's job.
pub fn render_task_xml(user: &str, executable: &str, arguments: &str) -> String {
    let user = xml_escape(user);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Keeps the Ferryx terminal daemon running for this user and restarts it after a crash.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        command = xml_escape(executable),
        arguments = xml_escape(arguments),
    )
}

/// The executable an existing task definition launches.
pub fn task_command(xml: &str) -> Option<String> {
    let start = xml.find("<Command>")? + "<Command>".len();
    let end = xml[start..].find("</Command>")?;
    Some(xml_unescape(&xml[start..start + end]))
}

/// `schtasks /XML` expects the UTF-16 file its declaration names.
pub fn encode_utf16_with_bom(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

pub fn decode_utf16_with_bom(bytes: &[u8]) -> Option<String> {
    let body = bytes.strip_prefix(&[0xFF, 0xFE])?;
    if body.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = body
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&units).ok()
}

pub fn read_task_xml(path: &Path) -> Option<String> {
    decode_utf16_with_bom(&std::fs::read(path).ok()?)
}

/// The task definition without every `open`..`close` element (and the whitespace that led into
/// it), everything else byte-identical. An unterminated element is left as it is.
fn strip_element(xml: &str, open: &str, close: &str) -> String {
    let mut stripped = xml.to_string();
    while let Some(start) = stripped.find(open) {
        let Some(end_offset) = stripped[start..].find(close) else {
            break;
        };
        let end = start + end_offset + close.len();
        let line_start = stripped[..start].trim_end_matches([' ', '\t']).len();
        let line_start = stripped[..line_start]
            .strip_suffix("\r\n")
            .or_else(|| stripped[..line_start].strip_suffix('\n'))
            .map_or(line_start, str::len);
        stripped.replace_range(line_start..end, "");
    }
    stripped
}

/// The task definition without its `<LogonTrigger>` element (and the whitespace that led into it),
/// everything else byte-identical. Used to demote an older generation: a definition change applies
/// to future runs and never stops a running instance.
pub fn strip_logon_trigger(xml: &str) -> String {
    strip_element(xml, LOGON_TRIGGER_OPEN, LOGON_TRIGGER_CLOSE)
}

/// The task definition without any condition that starts it on its own: the logon trigger and
/// `RestartOnFailure` (which retries a start that failed). Used for the autostart opt-out, so a
/// task starts only on an explicit `/Run`. Like any definition change, it applies to future runs
/// and never stops a running instance.
pub fn strip_login_launch(xml: &str) -> String {
    strip_element(
        &strip_logon_trigger(xml),
        RESTART_ON_FAILURE_OPEN,
        RESTART_ON_FAILURE_CLOSE,
    )
}

pub fn has_logon_trigger(xml: &str) -> bool {
    xml.contains(LOGON_TRIGGER_OPEN)
}

/// Whether the definition still has a condition that starts the task without an explicit `/Run`.
pub fn has_login_launch(xml: &str) -> bool {
    has_logon_trigger(xml) || xml.contains(RESTART_ON_FAILURE_OPEN)
}

/// `schtasks /Query /XML` prints UTF-16 or the console code page depending on how it is piped.
pub fn decode_task_xml(bytes: &[u8]) -> String {
    if let Some(text) = decode_utf16_with_bom(bytes) {
        return text;
    }
    let looks_utf16 = bytes.len() >= 2 && bytes.len().is_multiple_of(2) && bytes[1] == 0;
    if looks_utf16 {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        if let Ok(text) = String::from_utf16(&units) {
            return text;
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn write_task_xml(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create the supervisor task directory: {e}"))?;
    }
    std::fs::write(path, encode_utf16_with_bom(content))
        .map_err(|e| format!("Failed to write the supervisor task XML: {e}"))
}

/// The Task Scheduler operations registration may issue, injected so tests need no real schtasks.
pub trait TaskScheduler {
    /// One `schtasks` invocation: `Ok(true)` when it exited 0, `Ok(false)` when it ran and failed.
    fn run(&mut self, args: &[&str]) -> Result<bool>;
    /// `schtasks /Query /TN <name> /XML`: the registered definition, `Ok(None)` when no such task.
    fn query_xml(&mut self, name: &str) -> Result<Option<String>>;
    /// The task's `MSFT_ScheduledTask` State enum name (`Ready`, `Running`, `Queued`, `Disabled`, ...),
    /// which is the same on every display language; `Err` when it cannot be read.
    fn task_state(&mut self, name: &str) -> Result<String>;
    /// The `<domain>\<name>` account a task of this user runs as. Read from the process token, never
    /// from `USERDOMAIN`: an OpenSSH logon sets that to the workgroup (`WORKGROUP\sook`), which
    /// names no account, so `/Create` fails with 0x80070534.
    fn account(&mut self) -> Result<String>;
}

/// Whether any task of `names` is registered with a logon trigger and is not disabled. A task
/// whose state cannot be read counts as one that will not start.
pub fn login_autostart_of(scheduler: &mut dyn TaskScheduler, names: &[String]) -> bool {
    names.iter().any(|name| {
        matches!(scheduler.query_xml(name), Ok(Some(xml)) if has_logon_trigger(&xml))
            && scheduler
                .task_state(name)
                .is_ok_and(|state| state != "Disabled")
    })
}

/// Registers one task definition from `content` (`/Create /XML /F`), never `/Run`.
pub fn import_definition(
    scheduler: &mut dyn TaskScheduler,
    name: &str,
    xml_path: &Path,
    content: &str,
) -> Result<()> {
    write_task_xml(xml_path, content)?;
    let xml_arg = xml_path.to_string_lossy();
    if !scheduler.run(&["/Create", "/TN", name, "/XML", &xml_arg, "/F"])? {
        // Leave no definition behind that claims to be registered.
        let _ = std::fs::remove_file(xml_path);
        return Err(format!("schtasks /Create failed for task {name}"));
    }
    Ok(())
}

/// The definition of `staged`'s generation task: its own staged executable, never the GUI's.
pub fn generation_definition(env: Env<'_>, account: &str, staged: &StagedRuntime) -> String {
    render_task_xml(
        account,
        &staged.executable.to_string_lossy(),
        &task_arguments(&forwarded_env(env)),
    )
}

/// Ensures the task of `staged`'s generation and starts it only for an Absent owner.
///
/// `/Create` runs only when the task is missing. An existing task is never recreated, deleted or
/// ended, whatever executable or definition it has: the instance it runs may own every terminal.
/// `/Run` is issued only when `owner_absent` (admission's classify_owner said Absent); an
/// Alive or Unknown owner gets zero mutations of any running job. Returns whether a start
/// (`/Run`) was issued.
///
/// `login_autostart` false (the user opted out of autostart) creates a missing task without its
/// logon trigger and `RestartOnFailure`, so the start still goes through the task (never a GUI
/// child) but nothing starts it again at the next logon.
pub fn ensure_with(
    env: Env<'_>,
    staged: &StagedRuntime,
    scheduler: &mut dyn TaskScheduler,
    owner_absent: bool,
    login_autostart: bool,
) -> Result<bool> {
    let name = generation_task_name(env, &staged.key);
    if !scheduler.run(&["/Query", "/TN", &name])? {
        let xml_path = task_xml_path(env, &name)?;
        let definition = generation_definition(env, &scheduler.account()?, staged);
        let definition = if login_autostart {
            definition
        } else {
            strip_login_launch(&definition)
        };
        import_definition(scheduler, &name, &xml_path, &definition)?;
    }
    if !owner_absent {
        return Ok(false);
    }
    if !scheduler.run(&["/Run", "/TN", &name])? {
        return Err(format!("schtasks /Run failed for task {name}"));
    }
    Ok(true)
}

/// Registers `staged` as the newest generation for the next logon without starting anything, and
/// removes the logon trigger from every older generation task. Never `/Run`, `/End` or `/Delete`:
/// both changes are definition re-imports that apply to future runs only. Returns whether any
/// definition changed.
pub fn register_for_login_with(
    env: Env<'_>,
    staged: &StagedRuntime,
    scheduler: &mut dyn TaskScheduler,
) -> Result<bool> {
    let newest = generation_task_name(env, &staged.key);
    let newest_path = task_xml_path(env, &newest)?;
    let content = generation_definition(env, &scheduler.account()?, staged);
    let mut changed = false;
    let unchanged = read_task_xml(&newest_path).as_deref() == Some(content.as_str());
    if !unchanged || !scheduler.run(&["/Query", "/TN", &newest])? {
        import_definition(scheduler, &newest, &newest_path, &content)?;
        changed = true;
    }
    for key in recorded_generation_keys(env)? {
        if key == staged.key {
            continue;
        }
        changed |= remove_logon_trigger(env, scheduler, &generation_task_name(env, &key))?;
    }
    Ok(changed)
}

/// Migrates the legacy single task (`Ferryx\Daemon`, or the QA base name) for the owner admission
/// classified under its lock (todo 14).
///
/// The legacy task is known by its recorded definition (`<task name>.xml`, written before every
/// `/Create` since the task was introduced); with no record there is nothing to migrate and no
/// `schtasks` call is made, so a second run after the migration issues nothing. With an Alive or
/// Unknown owner the task only loses its logon trigger through a definition re-import
/// (`/Query /XML`, then `/Create /XML /F`), which applies to future runs only: the running
/// watchdog and daemon keep going. With an Absent owner the task is deleted (`/Delete /F`, which
/// unregisters it) and its record removed, but only when its State reads `Ready` or `Disabled`: a
/// `Running` or `Queued` task may still host the legacy watchdog, and an unreadable State is not
/// proof of idleness, so such a task is kept and only loses its logon trigger. Never `/End` or
/// `/Run`. Returns whether anything changed.
pub fn migrate_legacy_task_with(
    env: Env<'_>,
    scheduler: &mut dyn TaskScheduler,
    owner_absent: bool,
) -> Result<bool> {
    let name = task_name(env);
    let xml_path = task_xml_path(env, &name)?;
    match std::fs::symlink_metadata(&xml_path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("Failed to inspect {}: {error}", xml_path.display())),
    }
    if !owner_absent {
        return remove_logon_trigger(env, scheduler, &name);
    }
    let mut changed = false;
    if scheduler.run(&["/Query", "/TN", &name])? {
        let state = scheduler.task_state(&name);
        if !matches!(state.as_deref(), Ok("Ready" | "Disabled")) {
            tracing::info!(task = %name, ?state, "The legacy daemon task is not idle; it keeps running and only loses its logon trigger");
            return remove_logon_trigger(env, scheduler, &name);
        }
        if !scheduler.run(&["/Delete", "/TN", &name, "/F"])? {
            return Err(format!(
                "schtasks /Delete failed for the legacy task {name}"
            ));
        }
        changed = true;
    }
    match std::fs::remove_file(&xml_path) {
        Ok(()) => changed = true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Failed to remove {}: {error}", xml_path.display())),
    }
    Ok(changed)
}

/// Re-imports `name` without its logon trigger. The registered definition (`/Query /XML`) is
/// the source, so nothing else about the task changes. A task that is gone only loses its stale
/// definition file; a task already without the trigger is left alone.
pub fn remove_logon_trigger(
    env: Env<'_>,
    scheduler: &mut dyn TaskScheduler,
    name: &str,
) -> Result<bool> {
    let xml_path = task_xml_path(env, name)?;
    if read_task_xml(&xml_path).is_some_and(|recorded| !has_logon_trigger(&recorded)) {
        return Ok(false);
    }
    let Some(registered) = scheduler.query_xml(name)? else {
        let _ = std::fs::remove_file(&xml_path);
        return Ok(false);
    };
    if !has_logon_trigger(&registered) {
        write_task_xml(&xml_path, &registered)?;
        return Ok(false);
    }
    import_definition(
        scheduler,
        name,
        &xml_path,
        &strip_logon_trigger(&registered),
    )?;
    Ok(true)
}

/// Autostart opt-out: every recorded generation task and the legacy task lose their logon trigger
/// and `RestartOnFailure` through a definition re-import (`/Query /XML`, then `/Create /XML /F`).
/// Never `/Run`, `/End` or `/Delete`: a running watchdog and its daemon keep going, and every
/// task stays registered so an opted-out GUI can still start the newest generation with `/Run`.
/// Every task is tried even when one fails; the failures are reported together. Returns whether
/// any definition changed.
pub fn remove_login_autostart_with(
    env: Env<'_>,
    scheduler: &mut dyn TaskScheduler,
) -> Result<bool> {
    let mut names: Vec<String> = recorded_generation_keys(env)?
        .iter()
        .map(|key| generation_task_name(env, key))
        .collect();
    names.push(task_name(env));
    let mut changed = false;
    let mut failures = Vec::new();
    for name in names {
        match remove_login_launch(env, scheduler, &name) {
            Ok(rewritten) => changed |= rewritten,
            Err(error) => failures.push(error),
        }
    }
    if failures.is_empty() {
        Ok(changed)
    } else {
        Err(failures.join("; "))
    }
}

/// Re-imports `name` without any login launch condition ([`strip_login_launch`]). The registered
/// definition is the source, so nothing else about the task changes. A task that is not
/// registered keeps its record (it may still protect a runtime from garbage collection); a task
/// that has no launch condition left is only recorded.
fn remove_login_launch(
    env: Env<'_>,
    scheduler: &mut dyn TaskScheduler,
    name: &str,
) -> Result<bool> {
    let xml_path = task_xml_path(env, name)?;
    if read_task_xml(&xml_path).is_some_and(|recorded| !has_login_launch(&recorded)) {
        return Ok(false);
    }
    let Some(registered) = scheduler.query_xml(name)? else {
        return Ok(false);
    };
    let stripped = strip_login_launch(&registered);
    if stripped == registered {
        write_task_xml(&xml_path, &registered)?;
        return Ok(false);
    }
    import_definition(scheduler, name, &xml_path, &stripped)?;
    Ok(true)
}

/// Generation keys of every task definition this user recorded (`<task name>-<key>.xml`). The
/// legacy single task (`<task name>.xml`) is not a generation and is left to the migration.
fn recorded_generation_keys(env: Env<'_>) -> Result<Vec<String>> {
    let dir = supervisor_dir(env)?;
    let prefix = format!("{}-", task_name(env).replace('\\', "-"));
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("Failed to read {}: {error}", dir.display())),
    };
    let mut keys: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let key = file_name.strip_prefix(&prefix)?.strip_suffix(".xml")?;
            (!key.is_empty()).then(|| key.to_string())
        })
        .collect();
    keys.sort();
    Ok(keys)
}

/// Executables named by every recorded task definition (generations and the legacy task), so
/// runtime garbage collection never removes a runtime a registered task still launches.
pub fn registered_executables(env: Env<'_>) -> Vec<PathBuf> {
    let Ok(dir) = supervisor_dir(env) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "xml"))
        .filter_map(|entry| read_task_xml(&entry.path()))
        .filter_map(|xml| task_command(&xml))
        .map(PathBuf::from)
        .collect()
}

/// Whether task `name` is registered with the Task Scheduler. Only a `/Query` that ran and failed
/// counts as unregistered; a `schtasks` that cannot run counts as registered, so its runtime
/// generation is never pruned.
pub fn task_registered(scheduler: &mut dyn TaskScheduler, name: &str) -> bool {
    !matches!(scheduler.run(&["/Query", "/TN", name]), Ok(false))
}

/// The daemon executable a watchdog spawns: its own staged runtime (`<root>/<key>/ferryx-daemon.exe`),
/// never the GUI's executable. `current_exe` and `runtime_root` are already resolved.
pub fn staged_daemon_executable(current_exe: &Path, runtime_root: &Path) -> Result<PathBuf> {
    let inside = current_exe.strip_prefix(runtime_root).map_err(|_| {
        format!(
            "the watchdog runs from {}, outside the staged daemon runtime {}",
            current_exe.display(),
            runtime_root.display()
        )
    })?;
    if inside.components().count() != 2 {
        return Err(format!(
            "{} is not a generation executable under {}",
            current_exe.display(),
            runtime_root.display()
        ));
    }
    Ok(current_exe.to_path_buf())
}

/// The generation key of a staged executable: the name of its generation directory.
pub fn generation_key_of(staged_executable: &Path) -> Option<String> {
    Some(
        staged_executable
            .parent()?
            .file_name()?
            .to_string_lossy()
            .into_owned(),
    )
}

/// File names a retiring daemon may use for its marker (`control_server::finish_control_retirement`
/// names it by generation key, or by pid while the daemon does not know its key).
pub fn retirement_marker_names(generation_key: Option<&str>, exited_pid: u32) -> Vec<String> {
    let mut names: Vec<String> = generation_key
        .map(|key| format!("retired-{key}.json"))
        .into_iter()
        .collect();
    names.push(format!("retired-{exited_pid}.json"));
    names
}

/// Whether a retirement marker was written by the daemon that just exited. A marker left by an
/// earlier daemon of the same generation names another pid and is ignored.
pub fn marker_names_pid(body: &str, exited_pid: u32) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("pid")?.as_u64())
        == Some(u64::from(exited_pid))
}

/// Delegates to an owner probe but drops a pending-start record this very process wrote: admission
/// records its own start before it asks the backend to issue it, and that record must not make the
/// same start look pending (row 5b) to itself.
pub struct IgnoreOwnPendingStart<'a>(pub &'a dyn OwnerProbe);

impl OwnerProbe for IgnoreOwnPendingStart<'_> {
    fn lock_state(&self) -> LockState {
        self.0.lock_state()
    }
    fn read_record(&self) -> std::result::Result<Option<OwnerRecord>, String> {
        self.0.read_record()
    }
    fn process_start_time(&self, pid: u32) -> Option<u64> {
        self.0.process_start_time(pid)
    }
    fn endpoint(&self) -> std::result::Result<Endpoint, String> {
        self.0.endpoint()
    }
    fn read_starting(&self) -> std::result::Result<Option<StartingRecord>, String> {
        Ok(self
            .0
            .read_starting()?
            .filter(|starting| starting.launcher_pid != std::process::id()))
    }
    fn now_unix_ms(&self) -> u64 {
        self.0.now_unix_ms()
    }
}
/// What the watchdog does after the process it waits on exits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogAction {
    /// Start a new daemon after this delay.
    Respawn { after: Duration },
    /// Another live daemon owns the endpoint (a handover/upgrade successor, or the winner of an
    /// instance-lock race); wait on it instead.
    Follow(u32),
    /// The daemon left deliberately and nothing replaced it: stop supervising.
    Stop,
}

/// The watchdog's decision state: the scheduled restart times that drive the crash cap.
#[derive(Debug, Default)]
pub struct Watchdog {
    restarts: VecDeque<Instant>,
}

impl Watchdog {
    pub fn new() -> Self {
        Self::default()
    }

    /// `exit_code` is `None` when the exit status could not be read, which counts as abnormal.
    /// `live_owner` is the pid of the daemon that answers on the endpoint now, if any.
    pub fn on_exit(
        &mut self,
        exited_pid: u32,
        exit_code: Option<u32>,
        live_owner: Option<u32>,
        now: Instant,
    ) -> WatchdogAction {
        if let Some(owner) = live_owner.filter(|owner| *owner != exited_pid) {
            return WatchdogAction::Follow(owner);
        }
        if exit_code == Some(0) {
            return WatchdogAction::Stop;
        }
        while self
            .restarts
            .front()
            .is_some_and(|restart| now.saturating_duration_since(*restart) >= CRASH_WINDOW)
        {
            self.restarts.pop_front();
        }
        let after = if self.restarts.len() >= MAX_CRASHES_PER_WINDOW {
            let oldest = self.restarts[self.restarts.len() - MAX_CRASHES_PER_WINDOW];
            (oldest + CRASH_WINDOW)
                .saturating_duration_since(now)
                .max(RESPAWN_BACKOFF)
        } else {
            RESPAWN_BACKOFF
        };
        self.restarts.push_back(now + after);
        WatchdogAction::Respawn { after }
    }
}

/// Parses the watchdog's command line (everything after the executable). `None` when the first
/// argument is not [`SUPERVISOR_ARG`].
pub fn parse_supervisor_args<S: AsRef<str>>(args: &[S]) -> Option<Result<Vec<(String, String)>>> {
    let (first, rest) = args.split_first()?;
    if first.as_ref() != SUPERVISOR_ARG {
        return None;
    }
    let mut forwarded = Vec::new();
    let mut rest = rest.iter();
    while let Some(arg) = rest.next() {
        if arg.as_ref() != ENV_ARG {
            return Some(Err(format!(
                "unexpected daemon supervisor argument: {}",
                arg.as_ref()
            )));
        }
        let Some(pair) = rest.next() else {
            return Some(Err(format!("missing value for {ENV_ARG}")));
        };
        let Some((key, value)) = pair.as_ref().split_once('=') else {
            return Some(Err(format!("{ENV_ARG} expects KEY=VALUE")));
        };
        if !FORWARDED_ENV.contains(&key) && !QA_FORWARDED_ENV.contains(&key) {
            return Some(Err(format!(
                "{key} may not be forwarded to the daemon supervisor"
            )));
        }
        forwarded.push((key.to_string(), value.to_string()));
    }
    Some(Ok(forwarded))
}

/// What the endpoint showed the watchdog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// A daemon of this protocol version, with the pid its handshake reported.
    Owner(u32),
    /// A daemon of another protocol version: it belongs to another generation, whose own task
    /// supervises it.
    OtherVersion,
    /// Nothing answered.
    Nothing,
}

/// The side effects of the watchdog loop, injected so the loop's decisions are testable anywhere.
pub trait WatchdogHost {
    fn probe(&mut self) -> Seen;
    /// After an exit 0: probe until a successor other than `exited_pid` answers, another protocol
    /// version answers, or [`SUCCESSOR_WAIT`] passes (`Seen::Nothing`).
    fn wait_for_successor(&mut self, exited_pid: u32) -> Seen;
    /// Spawns this generation's daemon and returns its pid.
    fn spawn(&mut self) -> Result<u32>;
    /// Waits for `pid` to exit; `Ok(None)` when its exit code cannot be read.
    fn wait(&mut self, pid: u32) -> Result<Option<u32>>;
    /// Whether `exited_pid` left a retirement marker before its deliberate exit.
    fn retired(&mut self, exited_pid: u32) -> bool;
    fn sleep(&mut self, duration: Duration);
    fn log(&mut self, message: &str);
}

/// The first process to wait on: a live daemon of this protocol version is followed, nothing
/// answering spawns one, and a daemon of another version means stop (`None`) without spawning.
fn begin(host: &mut dyn WatchdogHost) -> Option<Result<u32>> {
    match host.probe() {
        Seen::Owner(owner) => {
            host.log(&format!("following live daemon {owner}"));
            Some(Ok(owner))
        }
        Seen::OtherVersion => {
            host.log("a daemon of another protocol version serves the endpoint; stopping");
            None
        }
        Seen::Nothing => Some(host.spawn()),
    }
}

/// The `--daemon-supervisor` main loop over `host`. Returns the process exit code.
pub fn run_watchdog_with(host: &mut dyn WatchdogHost) -> i32 {
    let mut watchdog = Watchdog::new();
    let mut pid = match begin(host) {
        Some(Ok(pid)) => pid,
        Some(Err(error)) => {
            host.log(&format!("cannot start: {error}"));
            return 1;
        }
        None => return 0,
    };
    loop {
        let code = match host.wait(pid) {
            Ok(code) => code,
            Err(error) => {
                host.log(&format!("cannot supervise: {error}"));
                return 1;
            }
        };
        let seen = if code == Some(0) {
            if host.retired(pid) {
                host.log(&format!("daemon {pid} retired deliberately; stopping"));
                return 0;
            }
            host.wait_for_successor(pid)
        } else {
            host.probe()
        };
        let owner = match seen {
            Seen::Owner(owner) => Some(owner),
            Seen::Nothing => None,
            Seen::OtherVersion => {
                host.log(&format!(
                    "daemon {pid} exited code={code:?}; another protocol version serves the endpoint; stopping"
                ));
                return 0;
            }
        };
        let action = watchdog.on_exit(pid, code, owner, Instant::now());
        host.log(&format!(
            "daemon {pid} exited code={code:?} owner={owner:?} -> {action:?}"
        ));
        pid = match action {
            WatchdogAction::Stop => return 0,
            WatchdogAction::Follow(owner) => owner,
            WatchdogAction::Respawn { after } => {
                host.sleep(after);
                match begin(host) {
                    Some(Ok(pid)) => pid,
                    Some(Err(error)) => {
                        host.log(&format!("respawn failed: {error}"));
                        return 1;
                    }
                    None => return 0,
                }
            }
        };
    }
}

#[cfg(windows)]
pub use platform::{
    ensure, installed, login_autostart, register_for_login, register_staged_for_login, reload,
    remove_autostart, run_watchdog, uninstall,
};

#[cfg(windows)]
pub mod platform {
    use super::*;
    use crate::daemon::owner_admission::{
        classify_owner, AdmissionPaths, OwnerState, RuntimeProbe, SUPERVISOR_PID_ENV,
        SUPERVISOR_START_ENV,
    };
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
    use crate::daemon::runtime_stage::{self, SystemRuntimeUsage};
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::io::{BufRead as _, BufReader, Write as _};

    type Handle = *mut c_void;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const WAIT_OBJECT_0: u32 = 0;
    const ERROR_INVALID_PARAMETER: i32 = 87;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(handle: Handle, code: *mut u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// The real Task Scheduler.
    pub struct SystemScheduler;

    impl TaskScheduler for SystemScheduler {
        fn run(&mut self, args: &[&str]) -> Result<bool> {
            crate::util::no_window_command("schtasks")
                .args(args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|status| status.success())
                .map_err(|e| format!("Failed to run schtasks: {e}"))
        }

        fn query_xml(&mut self, name: &str) -> Result<Option<String>> {
            let output = crate::util::no_window_command("schtasks")
                .args(["/Query", "/TN", name, "/XML"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run schtasks: {e}"))?;
            if !output.status.success() {
                return Ok(None);
            }
            Ok(Some(decode_task_xml(&output.stdout)))
        }

        fn task_state(&mut self, name: &str) -> Result<String> {
            // schtasks' Status column is localized; the MSFT_ScheduledTask State enum prints the
            // invariant name on every display language.
            let (folder, leaf) = name.rsplit_once('\\').unwrap_or(("", name));
            let task_path = if folder.is_empty() {
                "\\".to_string()
            } else {
                format!("\\{folder}\\")
            };
            let quote = |value: &str| value.replace('\'', "''");
            let output = crate::util::no_window_command("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "(Get-ScheduledTask -TaskPath '{}' -TaskName '{}').State",
                        quote(&task_path),
                        quote(leaf)
                    ),
                ])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run powershell: {e}"))?;
            if !output.status.success() {
                return Err(format!("Get-ScheduledTask failed for task {name}"));
            }
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }

        fn account(&mut self) -> Result<String> {
            process_account()
        }
    }

    /// `<domain>\<name>` of this process's token user (`TokenUser` -> `LookupAccountSidW`). For a
    /// local account the domain is the computer name, which is what Task Scheduler resolves.
    pub fn process_account() -> Result<String> {
        use windows_sys::Win32::Security::{
            GetTokenInformation, LookupAccountSidW, TokenUser, SID_NAME_USE, TOKEN_QUERY,
            TOKEN_USER,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token: Handle = std::ptr::null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo-handle; OpenProcessToken writes one handle to a
        // valid out pointer, which is closed below on every path.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(format!(
                "OpenProcessToken failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut needed = 0u32;
        // SAFETY: a null buffer of length 0 only asks for the required size.
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
        // u64 storage keeps the TOKEN_USER (pointer-aligned) header aligned.
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        // SAFETY: `buffer` is writable for the length passed.
        let read = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut needed,
            )
        };
        let read_error = std::io::Error::last_os_error();
        // SAFETY: `token` was opened above and is closed exactly once.
        unsafe { CloseHandle(token) };
        if read == 0 {
            return Err(format!(
                "GetTokenInformation(TokenUser) failed: {read_error}"
            ));
        }
        // SAFETY: on success the buffer starts with a TOKEN_USER whose SID points into the buffer,
        // which outlives the lookup below.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut name = [0u16; 256];
        let mut domain = [0u16; 256];
        let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: both buffers are writable for the lengths passed; a null system name means the
        // local machine.
        let found = unsafe {
            LookupAccountSidW(
                std::ptr::null(),
                sid,
                name.as_mut_ptr(),
                &mut name_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            )
        };
        if found == 0 {
            return Err(format!(
                "LookupAccountSidW failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let name = String::from_utf16_lossy(&name[..name_len as usize]);
        let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
        Ok(if domain.is_empty() {
            name
        } else {
            format!("{domain}\\{name}")
        })
    }

    /// Stages this executable as an immutable runtime generation; tasks only ever run that copy.
    fn stage(executable: &Path) -> Result<StagedRuntime> {
        let root = crate::daemon::server::daemon_runtime_root()
            .ok_or("Cannot determine the daemon runtime directory")?;
        runtime_stage::stage_runtime(&root, executable).map_err(|e| e.to_string())
    }

    /// Owner admission's verdict right before a `/Run`. Callers reach this only through admission
    /// (which already wrote this process's starting.json), so that record is not a pending start.
    fn owner_absent() -> bool {
        let paths = AdmissionPaths::for_runtime();
        let probe = RuntimeProbe { paths: &paths };
        let state = classify_owner(&IgnoreOwnPendingStart(&probe));
        if state != OwnerState::Absent {
            tracing::info!(
                ?state,
                "A daemon owner exists; the generation task is not run"
            );
        }
        state == OwnerState::Absent
    }

    pub fn ensure(env: Env<'_>, executable: &Path, login_autostart: bool) -> Result<bool> {
        let staged = stage(executable)?;
        ensure_with(
            env,
            &staged,
            &mut SystemScheduler,
            owner_absent(),
            login_autostart,
        )
    }

    /// Autostart opt-out on every generation task and the legacy task; never `/End` or `/Delete`.
    pub fn remove_autostart(env: Env<'_>) -> Result<()> {
        remove_login_autostart_with(env, &mut SystemScheduler).map(|_| ())
    }

    /// Registers this build's generation for the next logon and demotes older generations, then
    /// collects runtime generations that neither a process nor a recorded task uses.
    pub fn register_for_login(env: Env<'_>, executable: &Path) -> Result<bool> {
        let staged = stage(executable)?;
        register_staged_for_login(env, &staged)
    }

    /// Registers a rolled-back generation for the next logon without garbage-collecting or
    /// pruning newer generations so the user can roll forward again later.
    pub fn register_staged_for_rollback(env: Env<'_>, staged: &StagedRuntime) -> Result<bool> {
        register_for_login_with(env, staged, &mut SystemScheduler)
    }

    /// [`register_for_login`] for an already staged generation (the running daemon's own).
    pub fn register_staged_for_login(env: Env<'_>, staged: &StagedRuntime) -> Result<bool> {
        let changed = register_for_login_with(env, staged, &mut SystemScheduler)?;
        if let Some(root) = crate::daemon::server::daemon_runtime_root() {
            let usage = SystemRuntimeUsage {
                registered_job_executables: registered_executables(env),
            };
            match runtime_stage::collect_garbage(&root, &usage) {
                Ok(removed) if !removed.is_empty() => {
                    tracing::info!(?removed, "Removed unused daemon runtime generations")
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "Daemon runtime garbage collection failed"),
            }
            let probe =
                |key: &str| task_registered(&mut SystemScheduler, &generation_task_name(env, key));
            let liveness = crate::daemon::supervisor::SystemGenerationLiveness::new(
                &probe,
                registered_executables(env),
            );
            crate::daemon::supervisor::prune_runtime_generations(&staged.key, &liveness);
        }
        Ok(changed)
    }

    /// [`migrate_legacy_task_with`] against the real Task Scheduler.
    pub fn migrate_legacy_task(env: Env<'_>, owner_absent: bool) -> Result<bool> {
        migrate_legacy_task_with(env, &mut SystemScheduler, owner_absent)
    }

    /// Starts this build's generation only when no owner exists; never restarts a running one.
    pub fn reload(env: Env<'_>) -> Result<()> {
        let executable =
            std::env::current_exe().map_err(|e| format!("Failed to get current exe path: {e}"))?;
        ensure(
            env,
            &executable,
            !crate::daemon::supervisor::user_opted_out(),
        )
        .map(|_| ())
    }

    pub fn installed(env: Env<'_>) -> bool {
        let Ok(keys) = recorded_generation_keys(env) else {
            return false;
        };
        keys.iter().any(|key| {
            SystemScheduler
                .run(&["/Query", "/TN", &generation_task_name(env, key)])
                .unwrap_or(false)
        })
    }

    /// Whether the legacy logon task or a generation task will start a daemon at logon.
    pub fn login_autostart(env: Env<'_>) -> bool {
        let mut names = vec![task_name(env)];
        if let Ok(keys) = recorded_generation_keys(env) {
            names.extend(keys.iter().map(|key| generation_task_name(env, key)));
        }
        login_autostart_of(&mut SystemScheduler, &names)
    }

    /// Deletes every recorded generation task, only while no daemon owner exists: a task whose
    /// owner is Alive or Unknown is never deleted.
    pub fn uninstall(env: Env<'_>) -> Result<()> {
        if !owner_absent() {
            return Err(
                "A daemon is running or cannot be identified; its tasks are left in place"
                    .to_string(),
            );
        }
        for key in recorded_generation_keys(env)? {
            let name = generation_task_name(env, &key);
            if SystemScheduler.run(&["/Query", "/TN", &name])?
                && !SystemScheduler.run(&["/Delete", "/TN", &name, "/F"])?
            {
                return Err(format!("schtasks /Delete failed for task {name}"));
            }
            if let Ok(path) = task_xml_path(env, &name) {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }

    fn probe_endpoint() -> Seen {
        probe_endpoint_once().unwrap_or(Seen::Nothing)
    }

    fn probe_endpoint_once() -> Option<Seen> {
        let port: u16 = std::fs::read_to_string(crate::daemon::server::get_socket_path())
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let token = std::fs::read_to_string(crate::daemon::server::get_transport_token_path())
            .ok()
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty())?;
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let stream = std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1)).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        let mut line = serde_json::to_string(&DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: Some(token),
        })
        .ok()?;
        line.push('\n');
        (&stream).write_all(line.as_bytes()).ok()?;
        let mut reply = String::new();
        BufReader::new(&stream).read_line(&mut reply).ok()?;
        match serde_json::from_str::<DaemonResponse>(&reply) {
            Ok(DaemonResponse::HandshakeOk { pid, .. }) => Some(Seen::Owner(pid)),
            Ok(DaemonResponse::ProtocolMismatch { .. }) => Some(Seen::OtherVersion),
            _ => None,
        }
    }

    /// Waits for `pid` to exit. `Ok(None)` when it is already gone or its code is unreadable.
    fn wait_for_pid(pid: u32) -> Result<Option<u32>> {
        // SAFETY: OpenProcess takes plain integers and returns a handle or null; no pointer is read.
        let handle =
            unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(ERROR_INVALID_PARAMETER) => Ok(None),
                _ => Err(format!("Cannot open daemon process {pid}: {error}")),
            };
        }
        let mut code = 0u32;
        // SAFETY: `handle` is the process handle opened above with SYNCHRONIZE and
        // PROCESS_QUERY_LIMITED_INFORMATION, `code` is a valid out pointer, and the handle is closed
        // exactly once, after its last use.
        let exit = unsafe {
            let waited = WaitForSingleObject(handle, INFINITE);
            let read = waited == WAIT_OBJECT_0 && GetExitCodeProcess(handle, &mut code) != 0;
            CloseHandle(handle);
            read.then_some(code)
        };
        Ok(exit)
    }

    /// This watchdog's own staged executable, which is also the daemon it spawns. Never the GUI's
    /// executable: a watchdog that does not run from the staged runtime refuses to spawn.
    fn daemon_executable() -> Result<PathBuf> {
        let current =
            std::env::current_exe().map_err(|e| format!("Failed to get current exe path: {e}"))?;
        let root = crate::daemon::server::daemon_runtime_root()
            .ok_or("Cannot determine the daemon runtime directory")?;
        let canonical =
            |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        staged_daemon_executable(&canonical(&current), &canonical(&root))
    }

    fn log(message: &str) {
        let line = format!(
            "{} pid={} {message}\n",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis())
                .unwrap_or_default(),
            std::process::id()
        );
        let path = crate::daemon::server::get_runtime_dir().join("supervisor.log");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// The real watchdog side effects. Spawned children are waited on through their own handle.
    struct SystemHost {
        children: HashMap<u32, std::process::Child>,
    }

    impl WatchdogHost for SystemHost {
        fn probe(&mut self) -> Seen {
            probe_endpoint()
        }

        fn wait_for_successor(&mut self, exited_pid: u32) -> Seen {
            let deadline = Instant::now() + SUCCESSOR_WAIT;
            loop {
                match probe_endpoint() {
                    Seen::Owner(owner) if owner != exited_pid => return Seen::Owner(owner),
                    Seen::OtherVersion => return Seen::OtherVersion,
                    _ => {}
                }
                if Instant::now() >= deadline {
                    return Seen::Nothing;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }

        fn spawn(&mut self) -> Result<u32> {
            let exe = daemon_executable()?;
            let mut command = std::process::Command::new(&exe);
            command
                .arg("--daemon")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            // The daemon records its watchdog in owner.json (admission row 5c).
            let own_pid = std::process::id();
            if let Some(start) = crate::daemon::owner_admission::process_start_time(own_pid) {
                command
                    .env(SUPERVISOR_PID_ENV, own_pid.to_string())
                    .env(SUPERVISOR_START_ENV, start.to_string());
            }
            crate::util::detach_launched_child(&mut command);
            let child = command
                .spawn()
                .map_err(|e| format!("Failed to spawn {} --daemon: {e}", exe.display()))?;
            let pid = child.id();
            log(&format!(
                "spawned daemon {pid} from {} (creation flags {:#x})",
                exe.display(),
                crate::util::windows_detach_flags()
            ));
            self.children.insert(pid, child);
            Ok(pid)
        }

        fn wait(&mut self, pid: u32) -> Result<Option<u32>> {
            match self.children.remove(&pid) {
                Some(mut child) => Ok(child
                    .wait()
                    .ok()
                    .and_then(|status| status.code())
                    .map(|code| code as u32)),
                None => wait_for_pid(pid),
            }
        }

        fn retired(&mut self, exited_pid: u32) -> bool {
            let key = daemon_executable()
                .ok()
                .and_then(|exe| generation_key_of(&exe));
            let runtime_dir = crate::daemon::server::get_runtime_dir();
            retirement_marker_names(key.as_deref(), exited_pid)
                .iter()
                .filter_map(|name| std::fs::read_to_string(runtime_dir.join(name)).ok())
                .any(|body| marker_names_pid(&body, exited_pid))
        }

        fn sleep(&mut self, duration: Duration) {
            std::thread::sleep(duration);
        }

        fn log(&mut self, message: &str) {
            log(message);
        }
    }

    /// The `--daemon-supervisor` main loop. Returns the process exit code.
    pub fn run_watchdog() -> i32 {
        log("watchdog started");
        run_watchdog_with(&mut SystemHost {
            children: HashMap::new(),
        })
    }
}
/// Kept apart from the re-export list above so the legacy migration (todo 14) merges cleanly with
/// lanes that edit that list.
#[cfg(windows)]
pub use platform::migrate_legacy_task;
