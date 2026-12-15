use super::*;

/// Resolves when the owned engine process exits; `Some(true)` for a clean exit.
pub type ExitFuture = Pin<Box<dyn Future<Output = Option<bool>> + Send>>;

/// A started engine: its stdout and stdin, and the owned process identity when there is one.
/// `exited` resolves once the owned process is reaped; sending on (or dropping) `kill` kills
/// it first.
pub struct Launched {
    pub reader: BoxedReader,
    pub writer: BoxedWriter,
    pub pid: Option<u32>,
    pub exited: Option<ExitFuture>,
    pub kill: Option<oneshot::Sender<()>>,
}

/// Starts the engine. Production spawns the owned child; tests script a stdio peer.
#[async_trait]
pub trait EngineLauncher: Send + Sync {
    async fn launch(&self, profile: &MhcProfile) -> Result<Launched, SupervisorFault>;
}

impl Default for ProcessLauncher {
    fn default() -> Self {
        Self {
            search_path: None,
            pathext: crate::child_env::platform_pathext(),
        }
    }
}

/// What [`ProcessLauncher`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Set on top of the hub child environment.
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

impl ProcessLauncher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves the executable on `path` with `pathext` instead of the hub child PATH.
    pub fn with_search_path(path: OsString, pathext: Option<OsString>) -> Self {
        Self {
            search_path: Some(path),
            pathext,
        }
    }

    pub(super) fn resolve(&self, program: &str) -> Option<PathBuf> {
        let pathext = self.pathext.as_deref();
        match &self.search_path {
            Some(path) => crate::child_env::which_with_pathext(program, path, pathext),
            None => crate::child_env::which_with_pathext(
                program,
                crate::child_env::child_path(),
                pathext,
            ),
        }
    }

    pub fn spec(&self, profile: &MhcProfile) -> Result<LaunchSpec, SupervisorFault> {
        // The live launcher resolves the binary at every launch, so an mhc installed by hub
        // setup after the engine was built is used by the next (re)launch without a restart. A
        // launcher with an explicit search path (tests) resolves the configured name only.
        let binary = match self.search_path {
            None => super::supervisor::current_mhc_bin(&profile.config.binary),
            Some(_) => profile.config.binary.clone(),
        };
        let program = self
            .resolve(&binary)
            .ok_or_else(|| SupervisorFault::missing_executable(&binary))?;
        Ok(LaunchSpec {
            program,
            args: profile.launch_args(),
            env: profile.launch_env(),
            cwd: profile.cwd().to_path_buf(),
        })
    }
}

#[async_trait]
impl EngineLauncher for ProcessLauncher {
    async fn launch(&self, profile: &MhcProfile) -> Result<Launched, SupervisorFault> {
        let spec = self.spec(profile)?;
        profile
            .prepare()
            .map_err(|error| SupervisorFault::launch(&format!("profile directory: {error}")))?;
        let mut command = crate::child_env::command(&spec.program);
        command
            .args(&spec.args)
            .envs(spec.env.iter().map(|(key, value)| (key, value)))
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(target_os = "linux")]
        {
            let parent_pid = unsafe { libc::getpid() };
            // SAFETY: runs after fork() and calls only async-signal-safe syscalls.
            unsafe {
                command.pre_exec(move || {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    if libc::getppid() != parent_pid {
                        libc::raise(libc::SIGKILL);
                    }
                    Ok(())
                });
            }
        }
        match profile.open_log() {
            Some(log) => command.stderr(log),
            None => command.stderr(Stdio::null()),
        };
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                SupervisorFault::missing_executable(&profile.config.binary)
            } else {
                SupervisorFault::launch(&error.to_string())
            }
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| SupervisorFault::launch("engine stdin was not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SupervisorFault::launch("engine stdout was not piped"))?;
        let pid = child.id();
        let tracked = crate::engine_children::track(pid).await;
        if let Some(pid) = pid {
            if let Err(error) = profile.record_pid(pid) {
                tracing::warn!(%error, pid, "mhc supervisor pid was not recorded");
            }
        }
        let (kill, killed) = oneshot::channel::<()>();
        let exited: ExitFuture = Box::pin(async move {
            let _tracked = tracked;
            let waited = tokio::select! {
                status = child.wait() => Some(status),
                _ = killed => None,
            };
            let status = match waited {
                Some(status) => status,
                // Asked to stop, or every handle on the engine is gone: kill the whole
                // process group (created by `process_group(0)`) so grandchild tool processes
                // do not survive as orphans, then kill and reap the direct child.
                None => {
                    #[cfg(unix)]
                    if let Some(pgid) = pid.and_then(|p| i32::try_from(p).ok()).filter(|&p| p > 0) {
                        unsafe {
                            libc::kill(-pgid, libc::SIGKILL);
                        }
                    }
                    let _ = child.kill().await;
                    child.wait().await
                }
            };
            status.ok().map(|status| status.success())
        });
        Ok(Launched {
            reader: Box::new(stdout),
            writer: Box::new(stdin),
            pid,
            exited: Some(exited),
            kill: Some(kill),
        })
    }
}
