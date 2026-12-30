//! macOS `launchd` LaunchAgent ownership for the headless daemon.
//!
//! The daemon owns every PTY master descriptor. While it is spawned as a child of the GUI it shares
//! that process's lifetime and process group, so any teardown that reaches the app - a force quit, a
//! crash, a logout, an app swap - takes the daemon with it and every terminal dies at the same
//! instant. That is the 2026-10-07 incident: 54 of 74 panes were lost with no lifecycle record at
//! all in `~/.ferryx/logs/daemon.log`, because no exit path ever ran.
//!
//! On macOS the fix is to stop treating the daemon as a GUI child and hand its lifetime to
//! `launchd`: the agent starts the daemon at login, restarts it when it dies unexpectedly, and -
//! critically - does **not** kill it when the GUI quits. Callers never use this module directly:
//! the GUI and the daemon client go through the portable facade in `daemon::supervisor`, whose
//! macOS backend is this module.
//!
//! `KeepAlive` is deliberately `{ SuccessfulExit = false }` rather than `true`. The daemon exits 0
//! on purpose in three legitimate cases - a committed handover, an idle binary swap, and a
//! duplicate-endpoint startup - and an unconditional `KeepAlive` would fight all three by
//! relaunching instantly into the instance lock.
//!
//! Each daemon runtime generation (`daemon::runtime_stage`) gets its own job, labelled
//! `com.ferryx.daemon.<generation key>` (QA: `<FERRYX_DAEMON_SUPERVISOR_NAME>.<key>`), whose
//! `ProgramArguments` name the immutable staged copy of that generation, never the GUI's executable
//! inside the app bundle. Only the newest generation has `RunAtLoad` true. The [`generation`]
//! module holds the job-state rules: a running or unverifiable job is never touched, an Absent
//! owner is started only by `bootstrap` (job not registered) or a plain `kickstart` (registered and
//! idle; never `-k`), and older generations only lose their load-time launch by a plist rewrite
//! (`RunAtLoad` false and `KeepAlive` false, since `KeepAlive { SuccessfulExit }` implies
//! `RunAtLoad`). Nothing here unloads or boots out a job; only the explicit user uninstall in
//! [`uninstall_launchd_agent_from_path`] does.
//!
//! Other targets plug their own backend into `daemon::supervisor`; where none is supported the
//! client keeps the detached-spawn path in `daemon::client`, which already survives a GUI exit.
//!
//! Every path that spawns the `launchctl` binary is gated to `#[cfg(target_os = "macos")]`, so a
//! caller cannot shell out to a macOS-only tool on Windows or Linux.

#[cfg(target_os = "macos")]
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

pub const PLIST_LABEL: &str = "com.ferryx.daemon";

/// Label of the pre-rebrand single job. Installs that predate the Ferryx name may still carry
/// `~/Library/LaunchAgents/com.rorca.daemon.plist`; the legacy migration treats it like
/// [`PLIST_LABEL`]'s single job.
pub const RORCA_PLIST_LABEL: &str = "com.rorca.daemon";

/// Overrides the managed plist path so QA/fixture runs never touch the real LaunchAgent.
pub const PLIST_PATH_ENV: &str = "FERRYX_DAEMON_PLIST_PATH";

#[cfg(target_os = "macos")]
pub fn get_launchd_plist_path() -> Option<PathBuf> {
    launchd_plist_path_for(
        std::env::var_os(PLIST_PATH_ENV).as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Pure plist-path resolution, so the override and `$HOME` rules are testable without mutating the
/// process environment.
pub fn launchd_plist_path_for(
    override_path: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(override_path) = override_path {
        let override_path = PathBuf::from(override_path);
        return (!override_path.as_os_str().is_empty()).then_some(override_path);
    }
    home.map(|h| {
        PathBuf::from(h)
            .join("Library/LaunchAgents")
            .join(format!("{PLIST_LABEL}.plist"))
    })
}

#[cfg(not(target_os = "macos"))]
pub fn get_launchd_plist_path() -> Option<PathBuf> {
    None
}

/// Private directory for the agent's raw stdout/stderr. Never `/tmp`: this daemon now always runs,
/// and a world-writable path lets another user pre-create the file as a symlink and redirect the
/// daemon's output. The daemon's own durable log lives in `~/.ferryx/logs`; this only captures what
/// it writes before that sink is installed, plus the readiness token.
pub fn launchd_log_dir_for(home: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    home.map(|home| PathBuf::from(home).join("Library/Logs/Ferryx"))
}

/// Whether this process may manage the developer's real LaunchAgent.
///
/// `false` for the dev runtime (`/tmp/ferryx-<uid>-dev`, i.e. debug builds) and for any
/// `FERRYX_DATA_DIR`/`FERRYX_RUNTIME_DIR`/`FERRYX_SESSION_DIR` override, because those mark an
/// isolated fixture: installing an agent there would point the user's login-time autostart at a
/// throwaway test build. Also `false` on every non-macOS target, where no agent exists.
pub fn agent_management_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        agent_management_supported_for(
            crate::daemon::server::is_dev_runtime(),
            [
                "FERRYX_DATA_DIR",
                "FERRYX_RUNTIME_DIR",
                "FERRYX_SESSION_DIR",
            ]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty())),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Pure form of the policy above: an isolated runtime must never install the user's real agent.
pub fn agent_management_supported_for(dev_runtime: bool, isolated_runtime: bool) -> bool {
    !dev_runtime && !isolated_runtime
}

/// Renders the LaunchAgent that owns one daemon generation's lifetime.
///
/// `ProgramArguments` name the crash supervisor ([`crate::daemon::crash_supervisor`]), never
/// `--daemon` directly: supervision belongs to the job, so replacing or relaunching the app can
/// only re-issue a start of the same job and never create a second supervisor. The argument comes
/// from [`crate::daemon::crash_supervisor::SUPERVISOR_ARG`] rather than a literal, so the plist and
/// the mode `cli` parses cannot drift apart.
///
/// `RunAtLoad` (true only for the newest generation) starts it at login;
/// `KeepAlive { SuccessfulExit = false }` restarts only abnormal deaths, leaving the daemon's
/// deliberate `exit(0)` paths (handover commit, idle binary swap, duplicate endpoint) alone.
/// `AbandonProcessGroup` keeps launchd from killing the daemon's PTY children when the job's main
/// process exits, and `ProcessType Interactive` keeps a terminal host from being throttled like a
/// background job. The soft descriptor limit is raised well above the 256 that launchd
/// hands out by default, because a terminal daemon spends roughly three descriptors per session and
/// a daemon that runs out mid-write dies with every session it owns; the daemon raises the soft
/// limit again at startup, which is what lifts it to the hard ceiling.
pub fn generate_launchd_plist(
    label: &str,
    executable_path: &str,
    log_dir: &Path,
    run_at_load: bool,
) -> String {
    let stdout_path = log_dir.join("daemon.stdout.log");
    let stderr_path = log_dir.join("daemon.stderr.log");
    let run_at_load = if run_at_load { "<true/>" } else { "<false/>" };
    let supervisor_arg = crate::daemon::crash_supervisor::SUPERVISOR_ARG;
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>com.ferryx.app</string>
    </array>
    <key>ProgramArguments</key>
    <array>
        <string>{executable_path}</string>
        <string>{supervisor_arg}</string>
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

/// The `Label` of a rendered job plist, or `None` when it has none.
pub fn plist_label(content: &str) -> Option<String> {
    let after = &content[content.find("<key>Label</key>")?..];
    let start = after.find("<string>")? + "<string>".len();
    let len = after[start..].find("</string>")?;
    Some(after[start..start + len].to_string())
}

/// Every `ProgramArguments` entry of a rendered job plist, in order, or `None` when the plist has
/// no such array.
///
/// Public and pure so a test - including one in `tests/` - can read the chain a job really carries
/// instead of asserting on a substring of the whole document. The chain is what makes the job the
/// owner of supervision: its first entry is the executable launchd runs, and the second must be
/// [`crate::daemon::crash_supervisor::SUPERVISOR_ARG`], never `--daemon`.
pub fn plist_program_arguments(content: &str) -> Option<Vec<String>> {
    let after_key = &content[content.find("<key>ProgramArguments</key>")?..];
    let array_start = after_key.find("<array>")? + "<array>".len();
    let array_end = after_key[array_start..].find("</array>")? + array_start;
    let mut arguments = Vec::new();
    let mut rest = &after_key[array_start..array_end];
    while let Some(open) = rest.find("<string>") {
        let start = open + "<string>".len();
        let len = rest[start..].find("</string>")?;
        arguments.push(rest[start..start + len].to_string());
        rest = &rest[start + len + "</string>".len()..];
    }
    Some(arguments)
}

/// The chain one job plist would run, starting at its executable: the arguments after the program.
///
/// A rollback rewrites the plist through the same [`generate_launchd_plist`], so a rolled-back
/// generation inherits the supervisor chain automatically; this function is what lets a test pin
/// that instead of trusting the call graph.
pub fn supervisor_chain_from_plist(content: &str) -> Option<Vec<String>> {
    let arguments = plist_program_arguments(content)?;
    Some(arguments.into_iter().skip(1).collect())
}

/// Every argument launchd reports for a running job, from `launchctl print` output: the program
/// first, then its arguments, or `None` when the output carries no `arguments = {` block.
pub fn launchctl_print_arguments(print: &str) -> Option<Vec<String>> {
    let after = &print[print.find("arguments = {")? + "arguments = {".len()..];
    let end = after.find('}')?;
    let mut arguments = Vec::new();
    for line in after[..end].lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // `launchctl print` writes one argument per line without quotes; some versions quote an
        // argument that contains a space. Both shapes are accepted, and only a quoted argument
        // needs unescaping.
        let argument = match line
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
        {
            Some(quoted) => quoted.replace("\\\"", "\""),
            None => line.to_string(),
        };
        arguments.push(argument);
    }
    Some(arguments)
}

/// The chain launchd is really running for a job: every argument after the program, so the shape
/// matches [`supervisor_chain_from_plist`] and the two are directly comparable.
///
/// This is the only reading that proves what launchd registered, as opposed to what a plist on disk
/// asks for: a job bootstrapped from an older plist keeps that plist's arguments in memory until it
/// is booted out, so a passing plist check alone says nothing about the running chain.
pub fn supervisor_chain_from_print(print: &str) -> Option<Vec<String>> {
    let arguments = launchctl_print_arguments(print)?;
    Some(arguments.into_iter().skip(1).collect())
}

/// The program launchd is really running for a job, from `launchctl print` output.
pub fn launchctl_print_program(print: &str) -> Option<String> {
    launchctl_print_arguments(print)?.into_iter().next()
}

/// The pid launchd reports for a running job, from `launchctl print` output.
pub fn launchctl_job_pid(print: &str) -> Option<u32> {
    print
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("pid = "))
        .and_then(|pid| pid.trim().parse().ok())
}

/// The isolation variables a job must carry so the process it starts serves the *runtime the plist
/// was written for* rather than the user's. Same keys, same order as
/// [`generation::QA_JOB_ENV`], which both job generators already use.
pub const JOB_ENV_KEYS: [&str; 5] = generation::QA_JOB_ENV;

/// Inserts an `EnvironmentVariables` dict into a rendered plist; an empty list returns the plist
/// unchanged, so a production job still carries no `EnvironmentVariables` key at all.
///
/// Public because a plist that names an isolated runtime must also *forward* it: a launchd job
/// inherits no shell environment, so a job without these entries would start a daemon on the user's
/// real runtime whatever the harness set in its own process.
pub fn with_job_environment(plist: String, environment: &[(String, String)]) -> String {
    generation::with_environment(plist, environment)
}

/// Writes the legacy single-job plist only when its content differs, and reports whether it was
/// rewritten. Nothing loads it: launchd reads it at the next login.
pub fn write_launchd_plist(
    executable_path: &Path,
    log_dir: &Path,
    plist_path: &Path,
) -> Result<bool, String> {
    let content = generate_launchd_plist(
        PLIST_LABEL,
        &executable_path.to_string_lossy(),
        log_dir,
        true,
    );
    generation::write_plist_if_changed(&content, log_dir, plist_path)
}

/// Per-generation launchd jobs, one per staged daemon runtime generation.
///
/// Every start decision here is made for a caller that holds owner admission
/// (`daemon::owner_admission`): only an Absent owner may start a job, and then only through
/// `bootstrap` (job not registered) or a plain `kickstart` (registered and idle). A running or
/// unverifiable job is never touched, and nothing here unloads, boots out or `kickstart -k`s a
/// job. Older generations only lose their load-time launch (`RunAtLoad` and `KeepAlive`) by a
/// plist rewrite, which launchd reads at the next login; their running process keeps going.
/// `launchctl` is injected through [`Launchctl`],
/// so these rules are testable on every target without the real launchd.
pub mod generation {
    #![cfg_attr(not(target_os = "macos"), allow(dead_code))]

    use super::generate_launchd_plist;
    use crate::daemon::owner_admission::OwnerState;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    const RUN_AT_LOAD_TRUE: &str = "<key>RunAtLoad</key>\n    <true/>";
    const RUN_AT_LOAD_FALSE: &str = "<key>RunAtLoad</key>\n    <false/>";
    /// The `KeepAlive` dict [`generate_launchd_plist`] renders. launchd.plist(5): `SuccessfulExit`
    /// implies `RunAtLoad`, so a plist keeping it is still launched when launchd loads it at login.
    const KEEP_ALIVE_ABNORMAL_EXIT: &str = "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>";
    /// The unconditional `KeepAlive` of the pre-rebrand `com.rorca.daemon` plist.
    const KEEP_ALIVE_TRUE: &str = "<key>KeepAlive</key>\n    <true/>";
    const KEEP_ALIVE_FALSE: &str = "<key>KeepAlive</key>\n    <false/>";

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct LaunchctlOutput {
        pub success: bool,
        pub stdout: String,
        pub stderr: String,
    }

    /// Runs `launchctl <args>`.
    pub trait Launchctl {
        fn run(&self, args: &[&str]) -> io::Result<LaunchctlOutput>;
    }

    /// The real `launchctl` binary.
    #[cfg(target_os = "macos")]
    pub(crate) struct SystemLaunchctl;

    #[cfg(target_os = "macos")]
    impl Launchctl for SystemLaunchctl {
        fn run(&self, args: &[&str]) -> io::Result<LaunchctlOutput> {
            let output = std::process::Command::new("launchctl")
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()?;
            Ok(LaunchctlOutput {
                success: output.status.success(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        }
    }

    /// What `launchctl print gui/<uid>/<label>` says about a job.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum JobState {
        /// Exit non-zero with "Could not find service".
        NotRegistered,
        /// Registered with a `pid = N` line.
        Running { pid: u32 },
        /// Registered, no pid line.
        RegisteredIdle,
        /// Anything else, including a non-zero exit with other text.
        Unverifiable { detail: String },
    }

    pub fn job_state_from_print(result: io::Result<LaunchctlOutput>) -> JobState {
        let output = match result {
            Ok(output) => output,
            Err(error) => {
                return JobState::Unverifiable {
                    detail: format!("launchctl print could not run: {error}"),
                }
            }
        };
        if !output.success {
            if output.stderr.contains("Could not find service")
                || output.stdout.contains("Could not find service")
            {
                return JobState::NotRegistered;
            }
            return JobState::Unverifiable {
                detail: format!("launchctl print failed: {}", output.stderr.trim()),
            };
        }
        let pid_line = output
            .stdout
            .lines()
            .map(str::trim)
            .find_map(|line| line.strip_prefix("pid = "));
        match pid_line {
            None => JobState::RegisteredIdle,
            Some(pid) => match pid.trim().parse() {
                Ok(pid) => JobState::Running { pid },
                Err(_) => JobState::Unverifiable {
                    detail: format!("launchctl print reported an unreadable pid: {pid}"),
                },
            },
        }
    }

    /// Read-only; the domain comes from the calling uid, not `$HOME`.
    pub(crate) fn print_job(launchctl: &dyn Launchctl, uid: u32, label: &str) -> JobState {
        let target = format!("gui/{uid}/{label}");
        job_state_from_print(launchctl.run(&["print", target.as_str()]))
    }

    /// `<base>.<generation key>`, e.g. `com.ferryx.daemon.2026.1013.2-0a1b2c3d`.
    pub fn generation_label(base: &str, key: &str) -> String {
        format!("{base}.{key}")
    }

    /// Whether launchd has a job for `label`. Only `NotRegistered` is unloaded; an idle, running or
    /// unverifiable job counts as loaded, so its runtime generation is never pruned.
    pub(crate) fn job_loaded(launchctl: &dyn Launchctl, uid: u32, label: &str) -> bool {
        !matches!(print_job(launchctl, uid, label), JobState::NotRegistered)
    }

    /// Directory of the generation plists: `~/Library/LaunchAgents`, or for QA the directory named
    /// by `FERRYX_DAEMON_PLIST_PATH` (a directory, or the directory of a `.plist` path). An empty
    /// override resolves to nothing, like [`super::launchd_plist_path_for`].
    pub fn launch_agents_dir(
        override_path: Option<&OsStr>,
        home: Option<&OsStr>,
    ) -> Option<PathBuf> {
        if let Some(override_path) = override_path {
            if override_path.is_empty() {
                return None;
            }
            let path = PathBuf::from(override_path);
            if path
                .extension()
                .is_some_and(|extension| extension == "plist")
            {
                return path.parent().map(Path::to_path_buf);
            }
            return Some(path);
        }
        home.map(|home| PathBuf::from(home).join("Library/LaunchAgents"))
    }

    /// One generation's job: its label, its staged executable and where its plist lives.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct GenerationJob {
        pub label: String,
        pub executable: PathBuf,
        pub plist_path: PathBuf,
        pub log_dir: PathBuf,
        /// `EnvironmentVariables` of the job: empty except for a QA-named job
        /// ([`qa_job_environment`]).
        pub environment: Vec<(String, String)>,
    }

    impl GenerationJob {
        pub fn render(&self, run_at_load: bool) -> String {
            with_environment(
                generate_launchd_plist(
                    &self.label,
                    &self.executable.to_string_lossy(),
                    &self.log_dir,
                    run_at_load,
                ),
                &self.environment,
            )
        }
    }
    /// Isolation variables a QA generation job carries into its daemon (todo 12): the private
    /// runtime the QA GUI uses, so the job's daemon serves that runtime and not the user's. Only a
    /// QA-named job (`FERRYX_DAEMON_SUPERVISOR_NAME` set) forwards anything; every other job keeps
    /// a plist with no `EnvironmentVariables` at all. Same keys as the Windows watchdog's
    /// `FORWARDED_ENV`. `FERRYX_HUB` travels too: a QA run sets it to `off`, and without it the
    /// job's daemon opened the user's hub in their default bot home.
    pub(crate) const QA_JOB_ENV: [&str; 5] = [
        "FERRYX_DATA_DIR",
        "FERRYX_RUNTIME_DIR",
        "FERRYX_SESSION_DIR",
        crate::daemon::supervisor::SUPERVISOR_NAME_ENV,
        "FERRYX_HUB",
    ];

    /// QA barrier channel of a `local-split-qa` build, forwarded with the isolation variables so
    /// the job's daemon installs the runner's QA channel (listener stall, write-ack hold), and the
    /// runner's FERRYX_QA_FAULT selection (adoption todo 15, kill-adopted).
    #[cfg(feature = "local-split-qa")]
    pub(crate) const QA_JOB_BARRIER_ENV: [&str; 4] = [
        "FERRYX_QA_BARRIER_DIR",
        "FERRYX_QA_RUN_ID",
        crate::ssh::direct::QA_SSH_KNOWN_HOSTS_ENV,
        "FERRYX_QA_FAULT",
    ];
    #[cfg(not(feature = "local-split-qa"))]
    pub(crate) const QA_JOB_BARRIER_ENV: [&str; 0] = [];

    /// The `EnvironmentVariables` of this generation's job, from `env`: empty unless the job is
    /// QA-named; then `HOME` when it differs from the account's own (launchd gives the job the
    /// account's home, so an isolated daemon's successor reached the user's hub control socket)
    /// and the non-empty, single-line UTF-8 values of [`QA_JOB_ENV`] and [`QA_JOB_BARRIER_ENV`],
    /// in that fixed order so an unchanged env renders identical bytes.
    pub fn qa_job_environment(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<(String, String)> {
        job_environment_for(
            env,
            &ferryx_remote_core::ssh_account::Account::current().home,
        )
    }

    /// [`qa_job_environment`] for an account whose home is `account_home`.
    pub fn job_environment_for(
        env: &dyn Fn(&str) -> Option<OsString>,
        account_home: &Path,
    ) -> Vec<(String, String)> {
        let value = |key: &str| {
            env(key)
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.is_empty() && !value.contains(['\n', '\r']))
        };
        if value(crate::daemon::supervisor::SUPERVISOR_NAME_ENV).is_none() {
            return Vec::new();
        }
        let home = value("HOME")
            .filter(|home| Path::new(home) != account_home)
            .map(|home| ("HOME".to_owned(), home));
        home.into_iter()
            .chain(
                QA_JOB_ENV
                    .iter()
                    .chain(QA_JOB_BARRIER_ENV.iter())
                    .filter_map(|key| value(key).map(|value| (key.to_string(), value))),
            )
            .collect()
    }

    fn plist_escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    /// Inserts an `EnvironmentVariables` dict before `RunAtLoad`; an empty list leaves the plist
    /// unchanged, so a non-QA job never carries the key.
    pub(crate) fn with_environment(plist: String, environment: &[(String, String)]) -> String {
        if environment.is_empty() {
            return plist;
        }
        let mut dict = String::from("<key>EnvironmentVariables</key>\n    <dict>\n");
        for (key, value) in environment {
            dict.push_str(&format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                plist_escape(key),
                plist_escape(value)
            ));
        }
        dict.push_str("    </dict>\n    <key>RunAtLoad</key>");
        plist.replacen("<key>RunAtLoad</key>", &dict, 1)
    }

    /// Writes `content` only when it differs and reports whether it did. Creates the log dir,
    /// because launchd does not create a missing `StandardOutPath` parent and a job whose output
    /// cannot be opened does not run.
    pub(crate) fn write_plist_if_changed(
        content: &str,
        log_dir: &Path,
        plist_path: &Path,
    ) -> Result<bool, String> {
        if fs::read_to_string(plist_path).is_ok_and(|existing| existing == content) {
            return Ok(false);
        }
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create launch agent directory: {e}"))?;
        }
        fs::create_dir_all(log_dir)
            .map_err(|e| format!("Failed to create agent log directory: {e}"))?;
        fs::write(plist_path, content).map_err(|e| format!("Failed to write plist: {e}"))?;
        Ok(true)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum EnsureOutcome {
        /// The job was not registered: its plist was written and bootstrapped.
        Bootstrapped,
        /// The job was registered and idle: one plain kickstart.
        Kickstarted,
        /// An owner exists; launchd was not asked anything.
        OwnerPresent,
        /// The job is running or its state is unverifiable; it was left alone.
        Untouched(JobState),
    }

    /// The job-state switch for the current generation, evaluated under owner admission.
    ///
    /// Owner Absent + NotRegistered -> write plist, `launchctl bootstrap gui/<uid> <plist>`;
    /// owner Absent + RegisteredIdle -> `launchctl kickstart gui/<uid>/<label>` (never `-k`, no
    /// plist rewrite); owner Alive or Unknown, or job Running or Unverifiable -> zero mutations.
    ///
    /// With `login_autostart` false (autostart opt-out) a NotRegistered job gets a plist with no load-time launch
    /// condition (`RunAtLoad` and `KeepAlive` false), so launchd never starts it at login; because
    /// such a plist is not started by `bootstrap` either, the bootstrap is followed by one plain
    /// `kickstart` (never `-k`). The start still goes through the job, never as a GUI child. A
    /// RegisteredIdle job gets the same single kickstart and no plist rewrite either way.
    pub fn ensure_generation_job(
        launchctl: &dyn Launchctl,
        uid: u32,
        job: &GenerationJob,
        owner: &OwnerState,
        login_autostart: bool,
    ) -> Result<EnsureOutcome, String> {
        if *owner != OwnerState::Absent {
            return Ok(EnsureOutcome::OwnerPresent);
        }
        match print_job(launchctl, uid, &job.label) {
            JobState::NotRegistered => {
                let content = if login_autostart {
                    job.render(true)
                } else {
                    without_load_time_launch(&job.render(false))
                };
                write_plist_if_changed(&content, &job.log_dir, &job.plist_path)?;
                let domain = format!("gui/{uid}");
                let plist = job.plist_path.to_string_lossy().into_owned();
                mutate(launchctl, &["bootstrap", domain.as_str(), plist.as_str()])?;
                if !login_autostart {
                    let target = format!("gui/{uid}/{}", job.label);
                    mutate(launchctl, &["kickstart", target.as_str()])?;
                }
                Ok(EnsureOutcome::Bootstrapped)
            }
            JobState::RegisteredIdle => {
                let target = format!("gui/{uid}/{}", job.label);
                mutate(launchctl, &["kickstart", target.as_str()])?;
                Ok(EnsureOutcome::Kickstarted)
            }
            state => Ok(EnsureOutcome::Untouched(state)),
        }
    }

    fn mutate(launchctl: &dyn Launchctl, args: &[&str]) -> Result<(), String> {
        let output = launchctl
            .run(args)
            .map_err(|e| format!("Failed to run launchctl {}: {e}", args[0]))?;
        if output.success {
            return Ok(());
        }
        let detail = if output.stderr.trim().is_empty() {
            output.stdout.trim()
        } else {
            output.stderr.trim()
        };
        Err(format!("launchctl {} failed: {detail}", args[0]))
    }

    /// Registers the newest generation for the next login: writes its plist with `RunAtLoad` true
    /// and calls no `launchctl` at all, so launchd loads it only at the next login.
    pub fn register_newest_for_login(job: &GenerationJob) -> Result<bool, String> {
        write_plist_if_changed(&job.render(true), &job.log_dir, &job.plist_path)
    }

    /// Generation plists `<base>.<key>.plist` in `dir`, sorted by label. The legacy single-job
    /// `<base>.plist` is not a generation.
    pub fn generation_plists(dir: &Path, base: &str) -> Result<Vec<(String, PathBuf)>, String> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("Failed to read {}: {e}", dir.display())),
        };
        let prefix = format!("{base}.");
        let mut plists = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to read {}: {e}", dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(label) = name.strip_suffix(".plist") else {
                continue;
            };
            if label.len() > prefix.len() && label.starts_with(&prefix) {
                plists.push((label.to_string(), entry.path()));
            }
        }
        plists.sort();
        Ok(plists)
    }

    /// The plist without any load-time launch condition: `RunAtLoad` false and `KeepAlive` false
    /// (`KeepAlive { SuccessfulExit }` implies `RunAtLoad`). Everything else is unchanged.
    fn without_load_time_launch(content: &str) -> String {
        content
            .replacen(RUN_AT_LOAD_TRUE, RUN_AT_LOAD_FALSE, 1)
            .replacen(KEEP_ALIVE_ABNORMAL_EXIT, KEEP_ALIVE_FALSE, 1)
    }

    /// Removes every load-time launch condition ([`without_load_time_launch`]) by rewriting the
    /// plist file only. launchd reads the file at the next login and a running job keeps its current
    /// definition. A missing or already-disabled plist is left unchanged. Returns whether the file
    /// changed.
    pub fn disable_login_autostart(plist_path: &Path) -> Result<bool, String> {
        let content = match fs::read_to_string(plist_path) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("Failed to read {}: {e}", plist_path.display())),
        };
        let disabled = without_load_time_launch(&content);
        if disabled == content {
            return Ok(false);
        }
        fs::write(plist_path, disabled)
            .map_err(|e| format!("Failed to rewrite {}: {e}", plist_path.display()))?;
        Ok(true)
    }

    /// Whether launchd starts this plist's job when the user logs in.
    pub fn has_login_autostart(plist_path: &Path) -> bool {
        fs::read_to_string(plist_path).is_ok_and(|content| content.contains(RUN_AT_LOAD_TRUE))
    }

    /// Every generation except `newest_label` loses login autostart by plist rewrite; its plist is
    /// deleted only when launchd reports no process for it (not registered, or registered and
    /// idle). Only `launchctl print` runs: an older generation is never booted out, unloaded or
    /// kickstarted. Returns whether any file changed.
    pub fn retire_older_generations(
        launchctl: &dyn Launchctl,
        uid: u32,
        dir: &Path,
        base: &str,
        newest_label: &str,
    ) -> Result<bool, String> {
        let mut changed = false;
        for (label, path) in generation_plists(dir, base)? {
            if label == newest_label {
                continue;
            }
            changed |= disable_login_autostart(&path)?;
            match print_job(launchctl, uid, &label) {
                JobState::NotRegistered | JobState::RegisteredIdle => {
                    match fs::remove_file(&path) {
                        Ok(()) => changed = true,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("Failed to remove {}: {e}", path.display())),
                    }
                }
                JobState::Running { .. } | JobState::Unverifiable { .. } => {}
            }
        }
        Ok(changed)
    }

    /// Migrates one legacy single job (`com.ferryx.daemon`, `com.rorca.daemon`, or the QA
    /// `<base>`) for the owner that admission classified under its lock.
    ///
    /// A legacy job never gets a `launchctl` mutation. Its plist always loses its load-time launch
    /// by file rewrite, so the next login starts only the newest generation. With an Alive or
    /// Unknown owner that is all: the job stays loaded and its daemon keeps running. With an
    /// Absent owner the plist is also deleted, but only when `launchctl print` reports no process
    /// for the label (not registered, or registered and idle); a running or unverifiable legacy
    /// job keeps its (disabled) plist. A missing plist is a no-op with no `launchctl` call, so a
    /// second run after the migration issues nothing. Returns whether any file changed.
    pub fn migrate_legacy_job(
        launchctl: &dyn Launchctl,
        uid: u32,
        label: &str,
        plist_path: &Path,
        owner: &OwnerState,
    ) -> Result<bool, String> {
        match fs::symlink_metadata(plist_path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("Failed to inspect {}: {e}", plist_path.display())),
        }
        let mut changed = disable_login_autostart(plist_path)?;
        changed |= drop_unconditional_keep_alive(plist_path)?;
        if *owner != OwnerState::Absent {
            return Ok(changed);
        }
        match print_job(launchctl, uid, label) {
            JobState::NotRegistered | JobState::RegisteredIdle => match fs::remove_file(plist_path)
            {
                Ok(()) => changed = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Failed to remove {}: {e}", plist_path.display())),
            },
            state @ (JobState::Running { .. } | JobState::Unverifiable { .. }) => {
                tracing::info!(%label, ?state, "Legacy daemon job still has a process; it keeps running and only lost login autostart");
            }
        }
        Ok(changed)
    }

    /// The pre-rebrand `com.rorca.daemon` plist kept an unconditional `KeepAlive`, which launchd
    /// also treats as a load-time launch; it becomes `false` by file rewrite only. Kept out of
    /// [`disable_login_autostart`] because only legacy plists were ever rendered that way.
    fn drop_unconditional_keep_alive(plist_path: &Path) -> Result<bool, String> {
        let content = match fs::read_to_string(plist_path) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("Failed to read {}: {e}", plist_path.display())),
        };
        let disabled = content.replacen(KEEP_ALIVE_TRUE, KEEP_ALIVE_FALSE, 1);
        if disabled == content {
            return Ok(false);
        }
        fs::write(plist_path, disabled)
            .map_err(|e| format!("Failed to rewrite {}: {e}", plist_path.display()))?;
        Ok(true)
    }

    /// First `ProgramArguments` entry of a plist: the executable launchd runs.
    pub fn plist_program(content: &str) -> Option<&str> {
        let after_key = &content[content.find("<key>ProgramArguments</key>")?..];
        let start = after_key.find("<string>")? + "<string>".len();
        let end = after_key[start..].find("</string>")?;
        Some(&after_key[start..start + end])
    }

    /// Executables referenced by the generation plists in `dir`, for the runtime garbage collector
    /// (`runtime_stage::RuntimeUsage::registered_job_executables`). An unreadable plist is an
    /// error, so the collector never removes a runtime a job may still reference.
    pub fn job_executables(dir: &Path, base: &str) -> Result<Vec<PathBuf>, String> {
        let mut executables = Vec::new();
        for (_, path) in generation_plists(dir, base)? {
            let content = match fs::read_to_string(&path) {
                Ok(content) => content,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("Failed to read {}: {e}", path.display())),
            };
            let program = plist_program(&content)
                .ok_or_else(|| format!("{} names no program", path.display()))?;
            executables.push(PathBuf::from(program));
        }
        Ok(executables)
    }
}

/// Unloads the LaunchAgent with `launchctl unload -w` and removes the plist; macOS-only. Reachable
/// only from an explicit user uninstall.
#[cfg(target_os = "macos")]
pub fn uninstall_launchd_agent_from_path(plist_path: &Path) -> Result<(), String> {
    if plist_path.exists() {
        let output = Command::new("launchctl")
            .args(["unload", "-w", &plist_path.to_string_lossy()])
            .output()
            .map_err(|e| format!("Failed to execute launchctl unload: {e}"))?;

        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let has_error = !output.status.success()
            || stderr.contains("failed")
            || stderr.contains("Failed")
            || stderr.contains("error")
            || stderr.contains("Error");

        if has_error {
            let msg = if !stderr.trim().is_empty() {
                stderr.trim()
            } else if !stdout.trim().is_empty() {
                stdout.trim()
            } else {
                "launchctl unload failed with unknown error"
            };
            return Err(format!("launchctl unload failed: {msg}"));
        }

        fs::remove_file(plist_path).map_err(|e| format!("Failed to remove plist file: {e}"))?;
    }
    Ok(())
}

/// Non-macOS no-op, matching the idempotent success the macOS path returns for an absent plist.
#[cfg(not(target_os = "macos"))]
pub fn uninstall_launchd_agent_from_path(_plist_path: &Path) -> Result<(), String> {
    Ok(())
}

pub fn uninstall_launchd_agent() -> Result<(), String> {
    let plist_path = get_launchd_plist_path().ok_or("Cannot determine HOME directory")?;
    uninstall_launchd_agent_from_path(&plist_path)
}
