//! Linux side of the daemon supervisor: the systemd user units that own the daemon's lifetime, and
//! the `sd_notify` messages the daemon sends to it.
//!
//! Each daemon generation (`daemon::runtime_stage`) gets its own unit
//! `<base>-<generation key>.service` whose `ExecStart` is that generation's staged executable,
//! never the app install. Starting is idempotent and never disturbs a running unit: an active unit
//! gets zero `systemctl` mutations, an idle one is written, reloaded and `start --no-block`ed.
//! Only the newest generation is enabled for login; older ones are disabled without `--now`, so
//! they keep running until their daemon exits on its own.
//!
//! The unit is `Type=notify`: the daemon reports `READY=1` once it serves its socket. A handover
//! successor is forked by the predecessor, so it lives in the unit's cgroup; it reports
//! `MAINPID=<own pid>` + `READY=1` as soon as the predecessor confirms the commit, before the
//! predecessor exits 0, so systemd supervises the successor from then on (`NotifyAccess=all` lets a
//! non-main process send it). `KillMode=process` is what keeps the successor and every PTY child
//! alive when the predecessor exits: the default `control-group` mode would kill the whole cgroup.
//! `Restart=on-failure` restarts a crash but never a deliberate exit 0.
//!
//! `NOTIFY_SOCKET` is taken out of the daemon's environment at startup, so a program running in a
//! terminal pane cannot retarget the unit's main PID; only the daemon's own successors get it back.
//!
//! Secrets the daemon needs at startup (`FERRYX_MACHINE_TOKEN`) never go into the unit file. They
//! go into a 0600 file in `$XDG_RUNTIME_DIR` (a per-user tmpfs, cleared on logout), which the unit
//! reads through an optional `EnvironmentFile=-`, so a systemd restart still sees them.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::daemon::supervisor::BootStart;

/// Unit name used when no QA override is set.
pub const DEFAULT_UNIT_NAME: &str = "ferryx-daemon";
const NOTIFY_SOCKET_ENV: &str = "NOTIFY_SOCKET";

/// `<name>` from the QA override (a trailing `.service` is accepted), else [`DEFAULT_UNIT_NAME`].
pub fn unit_name(override_name: Option<&OsStr>) -> Result<String, String> {
    let name = match override_name.filter(|name| !name.is_empty()) {
        Some(name) => name
            .to_str()
            .ok_or("The supervisor unit name is not valid UTF-8")?,
        None => DEFAULT_UNIT_NAME,
    };
    let name = name.strip_suffix(".service").unwrap_or(name);
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':' | '@'));
    if !valid {
        return Err(format!("Invalid systemd unit name: {name:?}"));
    }
    Ok(name.to_string())
}

/// The unit of one daemon generation: `<base>-<key>`, validated like any unit name.
pub fn generation_unit_name(base: &str, key: &str) -> Result<String, String> {
    unit_name(Some(OsStr::new(&format!("{base}-{key}"))))
}

/// Whether `text` is a generation key `<version>-<8 lowercase hex>` (`runtime_stage::generation_key`).
/// The version must start with a digit and hold no `-`, so a QA base such as `ferryx-daemon-qa-1`
/// is never mistaken for a generation of `ferryx-daemon`.
pub fn is_generation_key(text: &str) -> bool {
    let Some((version, hash)) = text.rsplit_once('-') else {
        return false;
    };
    let hash_ok = hash.len() == 8
        && hash
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, 'a'..='f'));
    let version_ok = version.starts_with(|ch: char| ch.is_ascii_digit())
        && version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '.');
    hash_ok && version_ok
}

/// The generation units of `base` that have a unit file in `unit_dir`, sorted by name. The legacy
/// single unit `<base>.service` is not a generation and is not listed.
pub fn generation_units_in(unit_dir: &Path, base: &str) -> Vec<(String, PathBuf)> {
    let prefix = format!("{base}-");
    let Ok(entries) = fs::read_dir(unit_dir) else {
        return Vec::new();
    };
    let mut units: Vec<(String, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let file_name = entry.file_name();
            let stem = file_name.to_str()?.strip_suffix(".service")?;
            let key = stem.strip_prefix(&prefix)?;
            is_generation_key(key).then(|| (stem.to_string(), entry.path()))
        })
        .collect();
    units.sort();
    units
}

/// The executable a rendered unit's `ExecStart=` runs, undoing the quoting of [`render_unit`].
pub fn unit_exec_start(content: &str) -> Option<PathBuf> {
    let value = content
        .lines()
        .find_map(|line| line.trim().strip_prefix("ExecStart="))?;
    let mut chars = value.chars().peekable();
    let mut exe = String::new();
    if chars.peek() == Some(&'"') {
        chars.next();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => exe.push(chars.next()?),
                ch @ ('%' | '$') => {
                    if chars.peek() == Some(&ch) {
                        chars.next();
                    }
                    exe.push(ch);
                }
                ch => exe.push(ch),
            }
        }
    } else {
        exe = chars.take_while(|ch| !ch.is_whitespace()).collect();
    }
    (!exe.is_empty()).then(|| PathBuf::from(exe))
}

/// Executables referenced by every unit file in `unit_dir` (any name, so a QA unit and the legacy
/// unit count too). Garbage collection of staged runtimes never removes a generation one of these
/// points into.
pub fn registered_job_executables(unit_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(unit_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension() != Some(OsStr::new("service")) {
                return None;
            }
            unit_exec_start(&fs::read_to_string(path).ok()?)
        })
        .collect()
}

/// `$XDG_CONFIG_HOME/systemd/user/<name>.service`, falling back to `~/.config` when the variable is
/// unset or not absolute (the XDG base directory rule).
pub fn unit_path(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
    name: &str,
) -> Option<PathBuf> {
    let config = xdg_config_home
        .map(Path::new)
        .filter(|dir| dir.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| {
            home.filter(|home| !home.is_empty())
                .map(|home| Path::new(home).join(".config"))
        })?;
    Some(config.join("systemd/user").join(format!("{name}.service")))
}

/// The executable the unit runs: an AppImage's own path when the app runs from one, because the
/// `/tmp/.mount_*` path `current_exe` reports disappears as soon as the GUI exits.
pub fn daemon_executable(appimage: Option<&OsStr>, current_exe: &Path) -> PathBuf {
    appimage
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| current_exe.to_path_buf())
}

/// The `FERRYX_*` configuration the daemon reads at startup and while it runs. Anything else with
/// that prefix stays out: a GUI launched from inside a Ferryx pane carries per-session variables
/// (`FERRYX_SESSION_ID`, `FERRYX_PTY_INCARNATION`) and secrets (`FERRYX_AGENT_STATE_TOKEN`,
/// `FERRYX_MACHINE_TOKEN`) that must never be written into a unit file on disk.
const FORWARDED_FERRYX_KEYS: [&str; 10] = [
    "APPIMAGE_EXTRACT_AND_RUN",
    "FERRYX_ALLOW_INSECURE_DIRECT",
    "FERRYX_ALLOW_INSECURE_LAN",
    "FERRYX_ALLOW_INSECURE_RELAY",
    "FERRYX_DATA_DIR",
    "FERRYX_RUNTIME_DIR",
    "FERRYX_SESSION_DIR",
    "FERRYX_HANDOVER_V5",
    "FERRYX_MAX_MACHINE_SESSIONS",
    "FERRYX_RELAY_URL",
];

/// Secrets the daemon reads at startup. They reach the unit only through the runtime env file
/// ([`secret_env_path`]), never through `Environment=`.
const SECRET_FERRYX_KEYS: [&str; 1] = ["FERRYX_MACHINE_TOKEN"];

/// Subdirectory of `$XDG_RUNTIME_DIR` (systemd's `%t` in a user unit) holding the secret env file.
const SECRET_ENV_SUBDIR: &str = "ferryx";

/// Hub settings the successor must see after RequestUpgrade. `FERRYX_HUB=on` and
/// `FERRYX_HUB_*` paths are configuration. A hub token stays in the runtime env file.
fn hub_config_key(key: &str) -> bool {
    key == "FERRYX_HUB" || key.starts_with("FERRYX_HUB_")
}

fn hub_secret_key(key: &str) -> bool {
    hub_config_key(key)
        && (key.ends_with("_TOKEN") || key.ends_with("_SECRET") || key.ends_with("_PASSWORD"))
}

fn forwarded_key(key: &str) -> bool {
    let locale = key == "LANG" || key == "LANGUAGE" || key.starts_with("LC_");
    let locale = locale
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    locale || FORWARDED_FERRYX_KEYS.contains(&key) || (hub_config_key(key) && !hub_secret_key(key))
}

/// QA barrier channel of a `local-split-qa` build (todo 12): forwarded only into a QA-named unit,
/// so the job's daemon installs the runner's QA channel and pins the private sshd's host key, and
/// sees the runner's FERRYX_QA_FAULT selection (adoption todo 15, kill-adopted).
#[cfg(feature = "local-split-qa")]
const QA_BARRIER_KEYS: [&str; 4] = [
    "FERRYX_QA_BARRIER_DIR",
    "FERRYX_QA_RUN_ID",
    crate::ssh::direct::QA_SSH_KNOWN_HOSTS_ENV,
    "FERRYX_QA_FAULT",
];
#[cfg(not(feature = "local-split-qa"))]
const QA_BARRIER_KEYS: [&str; 0] = [];

/// The QA unit name itself, forwarded into a QA-named unit on every build (launchd.rs QA_JOB_ENV,
/// supervisor_windows.rs FORWARDED_ENV). The job's daemon runs in an isolated runtime
/// (FERRYX_DATA_DIR set), so without its own QA name `supervisor::supported()` is false there and
/// RequestUpgrade refuses to start the successor generation's unit.
const QA_NAME_KEYS: [&str; 1] = [crate::daemon::supervisor::SUPERVISOR_NAME_ENV];

fn qa_named(vars: &[(OsString, OsString)]) -> bool {
    vars.iter().any(|(key, value)| {
        key.to_str() == Some(crate::daemon::supervisor::SUPERVISOR_NAME_ENV) && !value.is_empty()
    })
}

/// The non-empty single-line UTF-8 entries of `vars` whose key `keep` accepts, sorted so an
/// unchanged environment renders byte-identical output and nothing is rewritten.
fn filtered_env(vars: &[(OsString, OsString)], keep: fn(&str) -> bool) -> Vec<(String, String)> {
    let mut forwarded: Vec<(String, String)> = vars
        .iter()
        .filter_map(|(key, value)| {
            let key = key.to_str().filter(|key| keep(key))?;
            let value = value
                .to_str()
                .filter(|value| !value.is_empty() && !value.contains(['\n', '\r']))?;
            Some((key.to_string(), value.to_string()))
        })
        .collect();
    forwarded.sort();
    forwarded
}

/// Only the allowlisted `FERRYX_*` and locale variables reach the unit; `PATH` is rebuilt for every
/// PTY child, and anything else would freeze one GUI session's environment into the user's login
/// service.
pub fn forwarded_env(vars: &[(OsString, OsString)]) -> Vec<(String, String)> {
    forwarded_env_for(
        vars,
        &ferryx_remote_core::ssh_account::Account::current().home,
    )
}

/// [`forwarded_env`] for an account whose home is `account_home`. An isolated (QA-named) unit
/// also carries `HOME` when it differs from it: systemd gives the unit the account's home, so the
/// successor of an isolated daemon ran in the account's real home and reached the user's own hub
/// control socket.
pub fn forwarded_env_for(
    vars: &[(OsString, OsString)],
    account_home: &Path,
) -> Vec<(String, String)> {
    let mut forwarded = filtered_env(vars, forwarded_key);
    if qa_named(vars) {
        forwarded.extend(
            filtered_env(vars, |key| key == "HOME")
                .into_iter()
                .filter(|(_, home)| Path::new(home) != account_home),
        );
        forwarded.extend(filtered_env(vars, |key| {
            QA_NAME_KEYS.contains(&key) || QA_BARRIER_KEYS.contains(&key)
        }));
        forwarded.sort();
    }
    forwarded
}

/// The secrets of `vars` the daemon needs after a supervisor restart.
pub fn secret_env(vars: &[(OsString, OsString)]) -> Vec<(String, String)> {
    filtered_env(vars, |key| {
        SECRET_FERRYX_KEYS.contains(&key) || hub_secret_key(key)
    })
}

/// `$XDG_RUNTIME_DIR/ferryx/<name>.env`, the file the unit's `EnvironmentFile=-%t/ferryx/%N.env`
/// reads. `None` when the runtime dir is unset or not absolute: secrets then stay out of the unit's
/// environment rather than falling back to persistent storage.
pub fn secret_env_path(runtime_dir: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    let runtime_dir = runtime_dir.map(Path::new).filter(|dir| dir.is_absolute())?;
    Some(
        runtime_dir
            .join(SECRET_ENV_SUBDIR)
            .join(format!("{name}.env")),
    )
}

/// A double-quoted `EnvironmentFile=` value: inside double quotes systemd unescapes a backslash,
/// a double quote, `$` and a backtick. Specifiers (`%`) are not expanded in an env file.
fn env_file_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if matches!(ch, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// The secret env file's content, or `None` when `vars` carries no secret (the file is removed).
pub fn render_secret_env(vars: &[(OsString, OsString)]) -> Option<String> {
    let secrets = secret_env(vars);
    if secrets.is_empty() {
        return None;
    }
    let mut content =
        String::from("# Managed by Ferryx: daemon secrets for supervisor restarts.\n");
    for (key, value) in secrets {
        content.push_str(&format!("{key}={}\n", env_file_quoted(&value)));
    }
    Some(content)
}

fn remove_if_present(path: &Path) -> Result<bool, String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "Failed to remove the daemon secret env file {}: {error}",
            path.display()
        )),
    }
}

/// Makes `path` hold `content` with mode 0600, or removes it when `content` is `None`. Returns
/// whether the file changed: an identical 0600 regular file is left alone. A new file is written to
/// a 0600 temp file in the same directory and renamed over `path`, so a reader never sees a partial
/// or wider-permission file. Errors name the path only, never the content.
pub fn write_secret_env(content: Option<&str>, path: &Path) -> Result<bool, String> {
    let Some(content) = content else {
        return remove_if_present(path);
    };
    let unchanged = fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o777 == 0o600)
        && fs::read_to_string(path).is_ok_and(|existing| existing == content);
    if unchanged {
        return Ok(false);
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("Invalid daemon secret env path: {}", path.display()))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("Invalid daemon secret env path: {}", path.display()))?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    let written = (|| -> std::io::Result<()> {
        if let Err(error) = fs::remove_file(&temp) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        // `mode` is filtered by the umask; set it explicitly before any secret byte lands.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "Failed to write the daemon secret env file {}: {error}",
            path.display()
        ));
    }
    Ok(true)
}

/// Writes or removes this process's secret env file for unit `name`. Without `XDG_RUNTIME_DIR` the
/// secrets are skipped (logged once) rather than stored on persistent disk.
#[cfg(target_os = "linux")]
fn sync_secret_env(name: &str, vars: &[(OsString, OsString)]) -> Result<bool, String> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    let content = render_secret_env(vars);
    match secret_env_path(runtime_dir.as_deref(), name) {
        Some(path) => write_secret_env(content.as_deref(), &path),
        None => {
            if content.is_some() {
                static SKIPPED: std::sync::Once = std::sync::Once::new();
                SKIPPED.call_once(|| {
                    tracing::warn!(
                        "XDG_RUNTIME_DIR is unset; daemon secrets will not survive a supervisor restart"
                    );
                });
            }
            Ok(false)
        }
    }
}

/// Removes the secret env file for unit `name`, if any. Used when the unit is disabled or removed.
#[cfg(target_os = "linux")]
pub(crate) fn remove_secret_env(name: &str) -> Result<(), String> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    match secret_env_path(runtime_dir.as_deref(), name) {
        Some(path) => remove_if_present(&path).map(|_| ()),
        None => Ok(()),
    }
}

/// A double-quoted systemd unit value. `%` starts a specifier everywhere; `$` expands a variable
/// only in `ExecStart=`.
fn quoted(value: &str, escape_dollar: bool) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' if escape_dollar => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Renders the user unit for `executable`, forwarding the allowed subset of `vars`. Secrets are
/// never rendered here: the unit always names the optional runtime env file (`%t` is
/// `$XDG_RUNTIME_DIR`, `%N` the unit name without `.service`), so a secret appearing, changing or
/// going away never rewrites the unit.
pub fn render_unit(executable: &Path, vars: &[(OsString, OsString)]) -> Result<String, String> {
    let exe = executable
        .to_str()
        .filter(|exe| !exe.contains(['\n', '\r']))
        .ok_or_else(|| {
            format!(
                "Unsupported daemon executable path: {}",
                executable.display()
            )
        })?;
    let mut unit = format!(
        "# Managed by Ferryx: rewritten when the app or its environment changes.\n\
         [Unit]\n\
         Description=Ferryx terminal daemon\n\
         \n\
         [Service]\n\
         Type=notify\n\
         NotifyAccess=all\n\
         ExecStart={} --daemon\n\
         Restart=on-failure\n\
         RestartSec=1\n\
         KillMode=process\n\
         Delegate=yes\n\
         LimitNOFILE=4096\n\
         EnvironmentFile=-%t/{}/%N.env\n",
        quoted(exe, true),
        SECRET_ENV_SUBDIR
    );
    for (key, value) in forwarded_env(vars) {
        unit.push_str(&format!(
            "Environment={}\n",
            quoted(&format!("{key}={value}"), false)
        ));
    }
    unit.push_str("\n[Install]\nWantedBy=default.target\n");
    Ok(unit)
}

/// Writes the unit only when its content differs, and reports whether it was rewritten (same rule
/// as `launchd::write_launchd_plist`).
pub fn write_unit(content: &str, path: &Path) -> Result<bool, String> {
    if fs::read_to_string(path).is_ok_and(|existing| existing == content) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create the systemd user unit directory: {e}"))?;
    }
    fs::write(path, content).map_err(|e| format!("Failed to write the systemd user unit: {e}"))?;
    Ok(true)
}

/// Why no systemd user manager can supervise the daemon here, or `None` when one can.
pub fn unavailable_reason(
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
    uid: u32,
) -> Option<String> {
    let set = |key: &str| env(key).is_some_and(|value| !value.is_empty());
    if set("WSL_DISTRO_NAME") || set("WSL_INTEROP") {
        return Some("WSL has no dependable systemd user manager".to_string());
    }
    if set("container")
        || exists(Path::new("/.dockerenv"))
        || exists(Path::new("/run/.containerenv"))
    {
        return Some("running inside a container".to_string());
    }
    if !exists(Path::new("/run/systemd/system")) {
        return Some("systemd is not the init system".to_string());
    }
    let on_path = env("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| exists(&dir.join("systemctl"))));
    if !on_path {
        return Some("systemctl is not on PATH".to_string());
    }
    let runtime_dir = env("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    if !exists(&runtime_dir.join("systemd/private")) {
        return Some(format!(
            "no systemd user manager is running ({} is missing)",
            runtime_dir.join("systemd/private").display()
        ));
    }
    None
}

fn current_uid() -> u32 {
    // SAFETY: `libc::getuid` takes no arguments, dereferences no pointers, and has no side effects.
    unsafe { libc::getuid() }
}

/// [`unavailable_reason`] for this process, probed once (a few `stat`s of tmpfs paths).
pub fn availability() -> &'static Option<String> {
    static AVAILABILITY: OnceLock<Option<String>> = OnceLock::new();
    AVAILABILITY.get_or_init(|| {
        unavailable_reason(
            &|key| std::env::var_os(key),
            &|path| path.exists(),
            current_uid(),
        )
    })
}

#[cfg(target_os = "linux")]
fn systemctl(args: &[&str]) -> Result<String, String> {
    let mut command = std::process::Command::new("systemctl");
    command
        .arg("--user")
        .args(args)
        .stdin(std::process::Stdio::null());
    // `systemctl --user` finds the manager through XDG_RUNTIME_DIR, which some sessions (SSH, some
    // desktop launchers) leave unset.
    if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|dir| dir.is_empty()) {
        command.env("XDG_RUNTIME_DIR", format!("/run/user/{}", current_uid()));
    }
    let output = command
        .output()
        .map_err(|e| format!("systemctl --user {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "systemctl --user {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `systemctl --user`, injectable so the start and registration rules are testable without a
/// user manager.
pub trait Systemctl {
    fn run(&self, args: &[&str]) -> Result<String, String>;
}

/// The real `systemctl --user`.
#[cfg(target_os = "linux")]
pub(crate) struct UserSystemctl;

#[cfg(target_os = "linux")]
impl Systemctl for UserSystemctl {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        systemctl(args)
    }
}

/// Returns `Ok(Some("inactive" | "failed"))` when the unit is strictly idle, `Ok(None)` when
/// busy (active, activating, reloading, deactivating, or any state systemd adds later), and `Err`
/// when systemd could not be queried.
fn unit_idle_state(systemctl: &dyn Systemctl, name: &str) -> Result<Option<&'static str>, String> {
    let unit = format!("{name}.service");
    let state = systemctl.run(&["show", "-p", "ActiveState", "--value", &unit])?;
    Ok(match state.trim() {
        "inactive" => Some("inactive"),
        "failed" => Some("failed"),
        _ => None,
    })
}

/// Whether the unit is anything but idle. Only `inactive` and `failed` count as idle: an active,
/// activating, reloading or deactivating unit, or any state systemd adds later, is left alone. A
/// failed query is an error, never "idle".
fn unit_is_busy(systemctl: &dyn Systemctl, name: &str) -> Result<bool, String> {
    Ok(unit_idle_state(systemctl, name)?.is_none())
}

/// Whether systemd has unit `name` loaded. Only `LoadState=not-found` is unloaded; a failed query
/// counts as loaded, so its runtime generation is never pruned.
pub(crate) fn unit_loaded(systemctl: &dyn Systemctl, name: &str) -> bool {
    let unit = format!("{name}.service");
    match systemctl.run(&["show", "-p", "LoadState", "--value", &unit]) {
        Ok(state) => state.trim() != "not-found",
        Err(_) => true,
    }
}

/// Starts generation unit `name` when it is idle: writes `content` to `path`, reloads systemd when
/// the file changed, then `reset-failed` and `start --no-block`. A busy unit gets no `systemctl` mutation and no
/// rewrite. Never `enable --now`, `restart` or `stop`. Returns whether a start was issued.
pub fn ensure_generation_with(
    systemctl: &dyn Systemctl,
    name: &str,
    path: &Path,
    content: &str,
) -> Result<bool, String> {
    if unit_is_busy(systemctl, name)? {
        return Ok(false);
    }
    if write_unit(content, path)? {
        systemctl.run(&["daemon-reload"])?;
    }
    let unit = format!("{name}.service");
    // A unit its start limit stopped stays failed and refuses every start; clear it first.
    // Best effort, exactly as start() does.
    let _ = systemctl.run(&["reset-failed", &unit]);
    systemctl.run(&["start", "--no-block", &unit])?;
    Ok(true)
}

/// Registers generation unit `newest` for the next login and drops login autostart from every
/// older generation of `base` in the same directory. Only `enable` and `disable` without `--now`:
/// no unit is started, stopped or restarted. Returns whether the newest unit file changed.
pub fn register_generation_with(
    systemctl: &dyn Systemctl,
    base: &str,
    newest: &str,
    path: &Path,
    content: &str,
) -> Result<bool, String> {
    let rewritten = write_unit(content, path)?;
    if rewritten {
        systemctl.run(&["daemon-reload"])?;
    }
    systemctl.run(&["enable", &format!("{newest}.service")])?;
    let unit_dir = path.parent().unwrap_or(Path::new(""));
    for (older, _) in generation_units_in(unit_dir, base) {
        if older == newest {
            continue;
        }
        if let Err(error) = systemctl.run(&["disable", &format!("{older}.service")]) {
            tracing::warn!(%error, unit = %older, "Could not drop login autostart from an older daemon generation");
        }
    }
    Ok(rewritten)
}

/// Removes idle (`inactive` or `failed`) older generation unit files of `base` in `unit_dir`
/// other than `newest` and reloads systemd when any file was removed. Active, activating,
/// reloading, deactivating, or unverifiable older units keep their files untouched, and no unit
/// is ever stopped, restarted, or killed. Returns the unit names whose files were removed so
/// callers can also clean up their secret env files and let runtime garbage collection prune
/// their staged `daemon-runtime` directories.
pub fn retire_older_generations_with(
    systemctl: &dyn Systemctl,
    unit_dir: &Path,
    base: &str,
    newest: &str,
) -> Vec<String> {
    let mut removed = Vec::new();
    for (older, older_path) in generation_units_in(unit_dir, base) {
        if older == newest {
            continue;
        }
        match unit_idle_state(systemctl, &older) {
            Ok(Some(idle_state)) => match fs::remove_file(&older_path) {
                Ok(()) => {
                    if idle_state == "failed" {
                        let _ = systemctl.run(&["reset-failed", &format!("{older}.service")]);
                    }
                    removed.push(older);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(
                        %error,
                        unit = %older,
                        path = %older_path.display(),
                        "Could not remove idle older daemon generation unit file"
                    );
                }
            },
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    unit = %older,
                    "Could not verify whether older daemon generation unit is idle; keeping its unit file"
                );
            }
        }
    }
    if !removed.is_empty() {
        if let Err(error) = systemctl.run(&["daemon-reload"]) {
            tracing::warn!(
                %error,
                ?removed,
                "Could not reload systemd after retiring idle older daemon generation units"
            );
        }
    }
    removed
}

/// [`retire_older_generations_with`] for the real user manager; also removes each retired unit's
/// secret env file.
#[cfg(target_os = "linux")]
pub(crate) fn retire_older_generations(base: &str, newest: &str, unit_dir: &Path) {
    for older in retire_older_generations_with(&UserSystemctl, unit_dir, base, newest) {
        if let Err(error) = remove_secret_env(&older) {
            tracing::warn!(
                %error,
                unit = %older,
                "Could not remove retired daemon generation secret env file"
            );
        }
    }
}

/// [`ensure_generation_with`] for the real user manager, keeping the unit's secret env file in sync
/// first.
#[cfg(target_os = "linux")]
pub(crate) fn ensure(name: &str, path: &Path, executable: &Path) -> Result<bool, String> {
    let vars: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let content = render_unit(executable, &vars)?;
    // Before any start below, so a freshly started daemon already sees the secrets. A failure only
    // costs the token after a restart, so it does not stop the unit from supervising the daemon.
    if let Err(error) = sync_secret_env(name, &vars) {
        tracing::warn!(%error, unit = %name, "Could not update the daemon secret env file");
    }
    ensure_generation_with(&UserSystemctl, name, path, &content)
}

/// The units that can carry login autostart: every generation unit of `base` in `unit_dir`, and the
/// legacy base unit `<base>.service` when its file exists.
fn login_units(unit_dir: &Path, base: &str) -> Vec<String> {
    let mut units: Vec<String> = generation_units_in(unit_dir, base)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    if unit_dir.join(format!("{base}.service")).exists() {
        units.push(base.to_string());
    }
    units
}

/// `loginctl`, injectable like [`Systemctl`].
pub trait Loginctl {
    fn run(&self, args: &[&str]) -> Result<String, String>;
}

/// The real `loginctl`.
#[cfg(target_os = "linux")]
pub(crate) struct UserLoginctl;

#[cfg(target_os = "linux")]
impl Loginctl for UserLoginctl {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        let output = std::process::Command::new("loginctl")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("loginctl {}: {e}", args.join(" ")))?;
        if !output.status.success() {
            return Err(format!(
                "loginctl {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

/// The user whose linger setting applies to this process.
#[cfg(target_os = "linux")]
pub(crate) fn login_user() -> Option<String> {
    std::env::var("USER")
        .ok()
        .or_else(|| std::env::var("LOGNAME").ok())
        .filter(|user| !user.is_empty())
}

/// Whether `user`'s systemd user manager starts at boot, without a login.
pub fn linger_enabled(loginctl: &dyn Loginctl, user: &str) -> Result<bool, String> {
    loginctl
        .run(&["show-user", user, "-p", "Linger", "--value"])
        .map(|value| value.trim() == "yes")
}

/// Turns linger on for `user` when it is not on already. Never prompts and never elevates: a user
/// who is not permitted to gets the error, and [`linger_command`] names what an administrator runs.
pub fn enable_linger_with(loginctl: &dyn Loginctl, user: &str) -> Result<(), String> {
    if linger_enabled(loginctl, user) == Ok(true) {
        return Ok(());
    }
    loginctl
        .run(&["--no-ask-password", "enable-linger", user])
        .map(|_| ())
}

/// The command reported (never run by Ferryx) when linger is off.
pub fn linger_command(user: &str) -> String {
    format!("sudo loginctl enable-linger {user}")
}

/// Whether the daemon starts after a reboot: a unit of `base` is enabled for login and `user` has
/// linger on. `is-enabled` exits non-zero for a disabled unit; `enabled-runtime` does not survive a
/// reboot, so only `enabled` counts.
pub fn boot_start_with(
    systemctl: &dyn Systemctl,
    loginctl: &dyn Loginctl,
    unit_dir: &Path,
    base: &str,
    user: Option<&str>,
) -> BootStart {
    let enabled = login_units(unit_dir, base).iter().any(|name| {
        systemctl
            .run(&["is-enabled", &format!("{name}.service")])
            .is_ok_and(|state| state.trim() == "enabled")
    });
    if !enabled {
        return BootStart::never(
            "the systemd user unit is not enabled",
            Some("ferryx-cli service install".to_string()),
        );
    }
    let Some(user) = user else {
        return BootStart::never("cannot determine the login user", None);
    };
    match linger_enabled(loginctl, user) {
        Ok(true) => BootStart::after_reboot(),
        Ok(false) => BootStart::never("linger is off", Some(linger_command(user))),
        Err(error) => BootStart::never(
            format!("linger could not be checked: {error}"),
            Some(linger_command(user)),
        ),
    }
}

/// Autostart opt-out: `disable` (never `--now`) on every generation unit of `base` in `unit_dir`
/// and on the legacy base unit `<base>.service` when its file exists. No unit is stopped, no unit
/// file is removed, and nothing is reloaded, so a running daemon keeps its process, PTYs and
/// definition, and an opted-out GUI can still `start` the newest generation. Every unit is tried
/// even when one fails; the failures are reported together.
pub fn remove_login_autostart_with(
    systemctl: &dyn Systemctl,
    unit_dir: &Path,
    base: &str,
) -> Result<(), String> {
    let failures: Vec<String> = login_units(unit_dir, base)
        .iter()
        .filter_map(|name| {
            systemctl
                .run(&["disable", &format!("{name}.service")])
                .err()
        })
        .collect();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// Starts the unit again; a unit stopped by its start limit is reset first.
#[cfg(target_os = "linux")]
pub(crate) fn start(name: &str) -> Result<(), String> {
    let unit = format!("{name}.service");
    let _ = systemctl(&["reset-failed", &unit]);
    systemctl(&["start", "--no-block", &unit]).map(|_| ())
}

/// [`register_generation_with`] for the real user manager. Never `--now`, `start`, or `restart`:
/// a running daemon keeps its process and PTYs. Syncs the unit's secret env file so rolled-back
/// or newly enabled generations retain `FERRYX_MACHINE_TOKEN` / hub tokens.
#[cfg(target_os = "linux")]
pub(crate) fn register_for_login(
    base: &str,
    name: &str,
    path: &Path,
    executable: &Path,
) -> Result<bool, String> {
    let vars: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let content = render_unit(executable, &vars)?;
    if let Err(error) = sync_secret_env(name, &vars) {
        tracing::warn!(%error, unit = %name, "Could not update the daemon secret env file");
    }
    register_generation_with(&UserSystemctl, base, name, path, &content)
}

/// `disable --now` and delete every generation unit of `base` in `unit_dir` as well as the legacy
/// `<base>.service` unit file; missing units are success. Even on partial failure, still reloads
/// systemd for any removed units and reports both what was removed and any errors encountered.
pub fn uninstall_all_with(
    systemctl: &dyn Systemctl,
    unit_dir: &Path,
    base: &str,
) -> Result<Vec<String>, String> {
    let (removed, errors) = uninstall_all_best_effort(systemctl, unit_dir, base);
    if errors.is_empty() {
        Ok(removed)
    } else {
        Err(errors.join("; "))
    }
}

fn uninstall_all_best_effort(
    systemctl: &dyn Systemctl,
    unit_dir: &Path,
    base: &str,
) -> (Vec<String>, Vec<String>) {
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    let mut units: Vec<(String, PathBuf)> = generation_units_in(unit_dir, base);
    let legacy_path = unit_dir.join(format!("{base}.service"));
    if legacy_path.exists() || units.is_empty() {
        units.push((base.to_string(), legacy_path));
    }
    for (name, path) in units {
        let unit = format!("{name}.service");
        if let Err(error) = systemctl.run(&["disable", "--now", &unit]) {
            if path.exists() {
                errors.push(error);
                continue;
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => removed.push(name),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => removed.push(name),
            Err(error) => {
                errors.push(format!("Failed to remove the systemd user unit: {error}"));
            }
        }
    }
    if !removed.is_empty() || errors.is_empty() {
        if let Err(error) = systemctl.run(&["daemon-reload"]) {
            errors.push(error);
        }
    }
    (removed, errors)
}

/// `disable --now` and delete all generation units of `base` plus the legacy base unit.
#[cfg(target_os = "linux")]
pub(crate) fn uninstall(name: &str, path: &Path) -> Result<(), String> {
    let unit_dir = path
        .parent()
        .ok_or_else(|| format!("Invalid systemd unit path: {}", path.display()))?;
    let (removed, mut errors) = uninstall_all_best_effort(&UserSystemctl, unit_dir, name);
    for unit in removed {
        if let Err(error) = remove_secret_env(&unit) {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Migrates the legacy single unit `name` (`ferryx-daemon`, or the QA base) at `path` for the
/// owner admission classified under its lock (todo 14).
///
/// Enablement is read from the `default.target.wants` link next to the unit file, so a unit that
/// is already disabled costs no `systemctl` call. An enabled legacy unit is `disable`d without
/// `--now`, so the next login starts only the newest generation and a running legacy daemon keeps
/// its process and PTYs. With an Alive or Unknown owner that is all. With an Absent owner the unit
/// file is also removed and systemd reloaded, but only when the unit itself is idle (`inactive` or
/// `failed`); a busy unit, or one whose state cannot be read (an error), keeps its file. Never
/// `stop`, `restart`, `kill` or `--now`. A second run after the migration issues nothing.
/// Returns whether anything changed.
pub fn migrate_legacy_unit_with(
    systemctl: &dyn Systemctl,
    name: &str,
    path: &Path,
    owner_absent: bool,
) -> Result<bool, String> {
    let unit = format!("{name}.service");
    let wants = path
        .parent()
        .unwrap_or(Path::new(""))
        .join("default.target.wants")
        .join(&unit);
    let present = |path: &Path| match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Failed to inspect {}: {error}", path.display())),
    };
    let has_file = present(path)?;
    let enabled = present(&wants)?;
    let mut changed = false;
    if enabled {
        systemctl.run(&["disable", &unit])?;
        changed = true;
    }
    if !owner_absent || !has_file {
        return Ok(changed);
    }
    if unit_is_busy(systemctl, name)? {
        tracing::info!(unit = %name, "The legacy daemon unit is not idle; it keeps running and only lost login autostart");
        return Ok(changed);
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(changed),
        Err(error) => return Err(format!("Failed to remove {}: {error}", path.display())),
    }
    systemctl.run(&["daemon-reload"])?;
    Ok(true)
}

/// [`migrate_legacy_unit_with`] for the real user manager; a removed unit also loses its secret
/// env file.
#[cfg(target_os = "linux")]
pub(crate) fn migrate_legacy_unit(
    name: &str,
    path: &Path,
    owner_absent: bool,
) -> Result<bool, String> {
    let changed = migrate_legacy_unit_with(&UserSystemctl, name, path, owner_absent)?;
    if owner_absent && !path.exists() {
        remove_secret_env(name)?;
    }
    Ok(changed)
}

static NOTIFY_SOCKET: OnceLock<Option<OsString>> = OnceLock::new();

fn notify_socket() -> Option<&'static OsString> {
    NOTIFY_SOCKET
        .get_or_init(|| std::env::var_os(NOTIFY_SOCKET_ENV).filter(|socket| !socket.is_empty()))
        .as_ref()
}

/// Takes `NOTIFY_SOCKET` out of the process environment so PTY children never inherit it. Must run
/// before the daemon starts any thread.
pub fn capture_notify_socket() {
    let _ = notify_socket();
    std::env::remove_var(NOTIFY_SOCKET_ENV);
}

/// Hands `NOTIFY_SOCKET` back to a successor daemon, so it can report itself to systemd.
pub fn forward_notify_socket(command: &mut std::process::Command) {
    if let Some(socket) = notify_socket() {
        command.env(NOTIFY_SOCKET_ENV, socket);
    }
}

pub const READY: &str = "READY=1";

pub fn main_pid_message(pid: u32) -> String {
    format!("MAINPID={pid}\n{READY}")
}

/// One `sd_notify` datagram to `socket` (a path, or a Linux abstract name starting with `@`).
pub fn send_notify(socket: &OsStr, message: &str) -> std::io::Result<()> {
    let sender = UnixDatagram::unbound()?;
    let bytes = socket.as_bytes();
    if let Some(name) = bytes.strip_prefix(b"@") {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt as _;
            let address = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
            sender.send_to_addr(message.as_bytes(), &address)?;
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "abstract notify sockets exist only on Linux",
            ));
        }
    }
    sender.send_to(message.as_bytes(), Path::new(socket))?;
    Ok(())
}

fn notify(message: &str) {
    if let Some(socket) = notify_socket() {
        if let Err(error) = send_notify(socket, message) {
            tracing::warn!(%error, notify_state = message, "Could not notify the systemd supervisor");
        }
    }
}

/// Tells systemd the daemon serves its socket.
pub fn notify_ready() {
    notify(READY);
}

/// Makes this process the unit's main process. A handover successor sends it once the predecessor
/// confirmed the commit and before that predecessor exits 0, so systemd keeps supervising (and
/// restarts) the daemon that now owns the sessions.
pub fn notify_main_pid_ready() {
    notify(&main_pid_message(std::process::id()));
}
