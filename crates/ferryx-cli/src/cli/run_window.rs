//! `ferryx run --window <heavy|quiet> [--timeout <secs>] -- <cmd...>`: runs one command inside
//! a daemon workload window. A heavy window serializes machine-saturating work (one at a time
//! per host by default) and is reported to lane placement as held cores; a quiet window is
//! low-priority work that waits while a heavy one runs.
//!
//! The command inherits this process's stdio and terminal, so Ctrl-C reaches it directly; this
//! process outlives it to release the window and then exits with the command's own code. The
//! lease is renewed while the command runs, so a holder that dies without releasing frees the
//! window when its TTL lapses.
//!
//! The lease is taken through [`WorkloadWindowLeaseClient`]; the in-process
//! [`WorkloadWindowManager`] implements it, and the daemon client binds it to
//! `DaemonRequest::WorkloadWindowAcquire` / `Release`.

use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::daemon::protocol::{
    WorkloadWindowAcquireReq, WorkloadWindowReleaseReq, WorkloadWindowResp,
};
use crate::daemon::workload_window::{WindowKind, WorkloadWindowManager, DEFAULT_TTL_MS};

pub const RUN_SUBCOMMAND: &str = "run";
pub const RUN_USAGE: &str =
    "usage: ferryx run --window <heavy|quiet> [--timeout <secs>] -- <cmd...>";

/// The command never started: bad arguments.
pub const EXIT_USAGE: i32 = 2;
/// No window was granted before the timeout (`EX_TEMPFAIL`).
pub const EXIT_WINDOW_BUSY: i32 = 75;
/// The window service refused or could not be reached.
pub const EXIT_WINDOW_UNAVAILABLE: i32 = 69;
pub const EXIT_NOT_EXECUTABLE: i32 = 126;
pub const EXIT_NOT_FOUND: i32 = 127;
/// How long `run` waits for a window when `--timeout` is not given.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunWindowArgs {
    pub window: WindowKind,
    pub timeout: Duration,
    pub command: Vec<String>,
}

/// Parses the full argv (`<program> run ...`). Everything after `--` is the command, verbatim.
pub fn parse_run_window(args: &[String]) -> Result<RunWindowArgs, String> {
    if args.get(1).map(String::as_str) != Some(RUN_SUBCOMMAND) {
        return Err(RUN_USAGE.into());
    }
    let mut window = None;
    let mut timeout = DEFAULT_WAIT;
    let mut rest = args.iter().skip(2);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--" => break,
            "--window" => {
                let value = rest.next().ok_or(RUN_USAGE)?;
                window = Some(
                    WindowKind::parse(value)
                        .ok_or_else(|| format!("--window must be heavy or quiet\n{RUN_USAGE}"))?,
                );
            }
            "--timeout" => {
                let value = rest.next().ok_or(RUN_USAGE)?;
                let secs = value
                    .parse::<u64>()
                    .map_err(|_| format!("--timeout must be a number of seconds\n{RUN_USAGE}"))?;
                timeout = Duration::from_secs(secs);
            }
            other => return Err(format!("unknown argument {other}\n{RUN_USAGE}")),
        }
    }
    let command: Vec<String> = rest.cloned().collect();
    if command.first().is_none_or(|program| program.is_empty()) {
        return Err(format!("no command after --\n{RUN_USAGE}"));
    }
    Ok(RunWindowArgs {
        window: window.ok_or_else(|| format!("--window is required\n{RUN_USAGE}"))?,
        timeout,
        command,
    })
}

/// Where a window lease is taken and given back. Re-sending an acquire with the same request
/// id renews that lease.
#[async_trait]
pub trait WorkloadWindowLeaseClient: Send + Sync {
    async fn acquire(
        &self,
        request: WorkloadWindowAcquireReq,
    ) -> Result<WorkloadWindowResp, String>;
    async fn release(
        &self,
        request: WorkloadWindowReleaseReq,
    ) -> Result<WorkloadWindowResp, String>;
}

#[async_trait]
impl WorkloadWindowLeaseClient for WorkloadWindowManager {
    async fn acquire(
        &self,
        request: WorkloadWindowAcquireReq,
    ) -> Result<WorkloadWindowResp, String> {
        Ok(self.handle_acquire(&request))
    }

    async fn release(
        &self,
        request: WorkloadWindowReleaseReq,
    ) -> Result<WorkloadWindowResp, String> {
        Ok(self.handle_release(&request))
    }
}

/// The daemon's own window manager, reached over `DaemonRequest::WorkloadWindowAcquire` /
/// `Release`, so every `ferryx run` on this host shares one set of windows.
#[async_trait]
impl WorkloadWindowLeaseClient for crate::daemon::DaemonClient {
    async fn acquire(
        &self,
        request: WorkloadWindowAcquireReq,
    ) -> Result<WorkloadWindowResp, String> {
        self.workload_window_acquire(request)
            .await
            .map_err(|error| format!("{}: {}", error.code, error.message))
    }

    async fn release(
        &self,
        request: WorkloadWindowReleaseReq,
    ) -> Result<WorkloadWindowResp, String> {
        self.workload_window_release(request)
            .await
            .map_err(|error| format!("{}: {}", error.code, error.message))
    }
}

/// How long `ferryx run` waits for an already running daemon; it never starts one.
const DAEMON_WAIT: Duration = Duration::from_secs(2);

/// `ferryx run`: [`run_with_client`] against this host's daemon. Returns the process exit code.
pub fn run_window_cli(args: &[String]) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("ferryx run: cannot start the async runtime: {error}");
            return EXIT_WINDOW_UNAVAILABLE;
        }
    };
    let client = crate::daemon::DaemonClient::existing_only(DAEMON_WAIT);
    runtime.block_on(run_with_client(args, &client))
}

/// Why no window was held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseFailure {
    Busy(String),
    Unavailable(String),
}

/// Asks for the window until it is granted or `wait` runs out, retrying when the service says
/// capacity may have freed up.
pub async fn acquire_window(
    client: &dyn WorkloadWindowLeaseClient,
    request: &WorkloadWindowAcquireReq,
    wait: Duration,
) -> Result<String, LeaseFailure> {
    let deadline = Instant::now() + wait;
    loop {
        let response = client
            .acquire(request.clone())
            .await
            .map_err(LeaseFailure::Unavailable)?;
        let reason = response
            .reason
            .clone()
            .unwrap_or_else(|| "the window was not granted".into());
        match (
            response.granted,
            response.window_id,
            response.retry_after_ms,
        ) {
            (true, Some(window_id), _) => return Ok(window_id),
            (true, None, _) => {
                return Err(LeaseFailure::Unavailable(
                    "the grant named no window".into(),
                ))
            }
            (false, _, None) => return Err(LeaseFailure::Unavailable(reason)),
            (false, _, Some(retry_after_ms)) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(LeaseFailure::Busy(reason));
                }
                // The service names when capacity can change at the latest; asking again then
                // is the only way a separate process learns of it.
                tokio::time::sleep(Duration::from_millis(retry_after_ms.max(100)).min(remaining))
                    .await;
            }
        }
    }
}

#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

#[cfg(not(unix))]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// Runs `args` (the full argv) inside its window through `client`, returning the exit code.
pub async fn run_with_client(args: &[String], client: &dyn WorkloadWindowLeaseClient) -> i32 {
    let parsed = match parse_run_window(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_USAGE;
        }
    };
    let request = WorkloadWindowAcquireReq {
        request_id: uuid::Uuid::new_v4().to_string(),
        workload: parsed.window.as_str().into(),
        weight: 1,
        ttl_ms: DEFAULT_TTL_MS,
    };
    let mut window_id = match acquire_window(client, &request, parsed.timeout).await {
        Ok(window_id) => window_id,
        Err(LeaseFailure::Busy(reason)) => {
            eprintln!(
                "ferryx run: no {} window within the timeout: {reason}",
                parsed.window.as_str()
            );
            return EXIT_WINDOW_BUSY;
        }
        Err(LeaseFailure::Unavailable(reason)) => {
            eprintln!(
                "ferryx run: the {} window is unavailable: {reason}",
                parsed.window.as_str()
            );
            return EXIT_WINDOW_UNAVAILABLE;
        }
    };
    let code = run_child(&parsed.command, client, &request, &mut window_id).await;
    let release = WorkloadWindowReleaseReq {
        request_id: request.request_id.clone(),
        window_id,
    };
    if let Err(error) = client.release(release).await {
        // The lease still lapses after its TTL; the command's own exit code stands.
        eprintln!("ferryx run: could not release the window: {error}");
    }
    code
}

/// Renews the lease while the command runs; `window_id` always ends as the lease last granted,
/// so the caller releases the one it holds rather than an expired one.
async fn run_child(
    command: &[String],
    client: &dyn WorkloadWindowLeaseClient,
    lease: &WorkloadWindowAcquireReq,
    window_id: &mut String,
) -> i32 {
    let mut child = match tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("ferryx run: could not start {}: {error}", command[0]);
            return if error.kind() == std::io::ErrorKind::NotFound {
                EXIT_NOT_FOUND
            } else {
                EXIT_NOT_EXECUTABLE
            };
        }
    };
    let mut renew = tokio::time::interval(Duration::from_millis(DEFAULT_TTL_MS / 3));
    renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    renew.tick().await;
    loop {
        tokio::select! {
            status = child.wait() => {
                return match status {
                    Ok(status) => exit_code(status),
                    Err(error) => {
                        eprintln!("ferryx run: lost the command: {error}");
                        1
                    }
                };
            }
            _ = renew.tick() => {
                match client.acquire(lease.clone()).await {
                    Ok(WorkloadWindowResp { granted: true, window_id: Some(renewed), .. }) => *window_id = renewed,
                    Ok(response) if response.granted => {}
                    Ok(response) => eprintln!(
                        "ferryx run: lost the window lease {window_id}; the command keeps running without it: {}",
                        response.reason.unwrap_or_else(|| "the window is busy".into())
                    ),
                    Err(error) => eprintln!("ferryx run: the window lease was not renewed: {error}"),
                }
            }
            // The terminal delivers Ctrl-C to the command too; this process keeps waiting for
            // it so the window is released after it exits.
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    fn manager() -> Arc<WorkloadWindowManager> {
        Arc::new(WorkloadWindowManager::default())
    }

    #[test]
    fn the_command_line_names_a_window_an_optional_timeout_and_the_command() {
        let parsed = parse_run_window(&argv(&[
            "ferryx",
            "run",
            "--window",
            "heavy",
            "--",
            "cargo",
            "build",
            "--release",
        ]))
        .unwrap();
        assert_eq!(parsed.window, WindowKind::Heavy);
        assert_eq!(parsed.timeout, DEFAULT_WAIT);
        assert_eq!(parsed.command, argv(&["cargo", "build", "--release"]));

        let parsed = parse_run_window(&argv(&[
            "ferryx",
            "run",
            "--timeout",
            "30",
            "--window",
            "quiet",
            "--",
            "--weird",
        ]))
        .unwrap();
        assert_eq!(parsed.window, WindowKind::Quiet);
        assert_eq!(parsed.timeout, Duration::from_secs(30));
        assert_eq!(
            parsed.command,
            argv(&["--weird"]),
            "everything after -- is the command"
        );

        for bad in [
            argv(&["ferryx", "run", "--", "make"]),
            argv(&["ferryx", "run", "--window", "loud", "--", "make"]),
            argv(&["ferryx", "run", "--window", "heavy"]),
            argv(&["ferryx", "run", "--window", "heavy", "--"]),
            argv(&[
                "ferryx",
                "run",
                "--window",
                "heavy",
                "--timeout",
                "soon",
                "--",
                "make",
            ]),
            argv(&["ferryx", "run", "--window", "heavy", "make"]),
            argv(&["ferryx", "ask"]),
        ] {
            assert!(parse_run_window(&bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_busy_heavy_window_refuses_after_the_timeout_without_running_the_command() {
        let windows = manager();
        let held = windows
            .try_acquire(WindowKind::Heavy, "other-build", 1, DEFAULT_TTL_MS)
            .unwrap();
        let marker = tempfile::tempdir().unwrap();
        let path = marker.path().join("ran");
        let args = vec![
            "ferryx".into(),
            "run".into(),
            "--window".into(),
            "heavy".into(),
            "--timeout".into(),
            "0".into(),
            "--".into(),
            "definitely-not-run".into(),
            path.to_string_lossy().into_owned(),
        ];
        assert_eq!(
            run_with_client(&args, windows.as_ref()).await,
            EXIT_WINDOW_BUSY
        );
        assert!(!path.exists());
        assert_eq!(
            windows.active(WindowKind::Heavy),
            1,
            "the other build keeps its window"
        );
        assert!(windows.release(&held.window_id));
    }

    #[tokio::test]
    async fn the_command_runs_in_its_window_and_the_window_is_released_after() {
        let windows = manager();
        let (program, script): (&str, Vec<&str>) = if cfg!(windows) {
            ("cmd", vec!["/C", "exit 3"])
        } else {
            ("sh", vec!["-c", "exit 3"])
        };
        let mut args = argv(&[
            "ferryx",
            "run",
            "--window",
            "heavy",
            "--timeout",
            "0",
            "--",
            program,
        ]);
        args.extend(script.iter().map(|word| (*word).to_owned()));
        assert_eq!(
            run_with_client(&args, windows.as_ref()).await,
            3,
            "the command's own exit code"
        );
        assert_eq!(
            windows.active(WindowKind::Heavy),
            0,
            "released after the command exited"
        );
    }

    #[tokio::test]
    async fn a_command_that_cannot_start_still_releases_its_window() {
        let windows = manager();
        let args = argv(&[
            "ferryx",
            "run",
            "--window",
            "quiet",
            "--timeout",
            "0",
            "--",
            "ferryx-no-such-program-19",
        ]);
        assert_eq!(
            run_with_client(&args, windows.as_ref()).await,
            EXIT_NOT_FOUND
        );
        assert_eq!(windows.active(WindowKind::Quiet), 0);
    }

    #[tokio::test]
    async fn an_unknown_workload_is_unavailable_not_busy() {
        let windows = manager();
        let request = WorkloadWindowAcquireReq {
            request_id: "r-1".into(),
            workload: "build".into(),
            weight: 1,
            ttl_ms: DEFAULT_TTL_MS,
        };
        let refused = acquire_window(windows.as_ref(), &request, Duration::from_secs(60))
            .await
            .unwrap_err();
        assert!(
            matches!(refused, LeaseFailure::Unavailable(_)),
            "{refused:?}"
        );
    }
}
