use super::*;

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let ours = self
            .inner
            .run_state
            .compare_exchange(self.token, STOPPED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if !ours {
            return;
        }
        self.inner.cancel.send_modify(|epoch| *epoch += 1);
        let inner = self.inner.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(crate::running_bot::carry(async move { inner.stop_engine().await }));
            }
            Err(_) => tracing::warn!(
                "mhc supervisor stopped outside a runtime; its engine ends when stdin closes with this process"
            ),
        }
    }
}

#[async_trait]
impl ModelTurn for MhcModel {
    async fn complete(&self, prompt: &str) -> crate::error::Result<String> {
        self.supervisor.decide(prompt).await.map_err(HubError::from)
    }

    async fn complete_typed(
        &self,
        prompt: &str,
        context: TurnContext,
    ) -> Result<String, TurnFault> {
        let result = match context {
            TurnContext::Retained => self.supervisor.decide(prompt).await,
            TurnContext::Fresh => self.supervisor.converge(prompt).await,
        };
        result.map_err(TurnFault::Supervisor)
    }

    /// Every supervisor turn is bounded by [`MhcTimeouts::turn`](crate::meta::mhc_profile::MhcTimeouts)
    /// and reports a typed timeout itself.
    fn owns_deadline(&self) -> bool {
        true
    }

    fn is_supervisor_engine(&self) -> bool {
        true
    }
}

/// [`ModelTurn`] that resolves the process-wide supervisor at call time. A judge built before
/// the hub installed the engine, or in a process that never owns it, reports
/// [`SupervisorFault::NotRunning`] rather than reaching for another model.
pub struct InstalledModel;

impl InstalledModel {
    pub(super) fn supervisor() -> Result<MhcSupervisor, SupervisorFault> {
        installed().ok_or_else(|| {
            SupervisorFault::not_running(
                "the mhc supervisor engine is owned by the hub daemon, not this process",
            )
        })
    }
}

#[async_trait]
impl ModelTurn for InstalledModel {
    async fn complete(&self, prompt: &str) -> crate::error::Result<String> {
        let supervisor = Self::supervisor().map_err(HubError::from)?;
        supervisor.model().complete(prompt).await
    }

    async fn complete_typed(
        &self,
        prompt: &str,
        context: TurnContext,
    ) -> Result<String, TurnFault> {
        let supervisor = Self::supervisor().map_err(TurnFault::Supervisor)?;
        supervisor.model().complete_typed(prompt, context).await
    }

    fn owns_deadline(&self) -> bool {
        true
    }

    fn is_supervisor_engine(&self) -> bool {
        true
    }
}

pub(super) static INSTALLED: RwLock<Option<MhcSupervisor>> = RwLock::new(None);

/// The process-wide supervisor, created by `make` on first call. Later hub generations reuse it.
pub fn install_with(make: impl FnOnce() -> MhcSupervisor) -> MhcSupervisor {
    if let Some(existing) = installed() {
        return existing;
    }
    let created = make();
    let mut guard = INSTALLED.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = guard.as_ref() {
        return existing.clone();
    }
    *guard = Some(created.clone());
    created
}

/// Drops the installed process-wide supervisor handle when switching hosted bots so the next
/// bot's generation opens its own engine in the new bot's data directory.
pub fn clear_installed() {
    *INSTALLED.write().unwrap_or_else(PoisonError::into_inner) = None;
}

pub fn installed() -> Option<MhcSupervisor> {
    INSTALLED
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Tells the installed supervisor's lead to look at its outstanding work again, after the hub
/// settled work that was keeping it awake (a lane ended, a question was answered). A no-op in a
/// process that owns no engine; cheap enough for a lane status change.
pub fn poke_installed_lead() {
    if let Some(supervisor) = installed() {
        supervisor.poke_lead();
    }
}

/// The installed supervisor as the request service's native owner memory.
pub fn installed_memory() -> Option<Arc<dyn OwnerMemory>> {
    installed().map(|supervisor| Arc::new(supervisor) as Arc<dyn OwnerMemory>)
}

/// [`MhcSupervisor::engine_snapshot`] of the engine installed in this process, or
/// [`SupervisorFault::NotRunning`] when this process owns none.
pub async fn installed_engine_snapshot() -> Result<Value, SupervisorFault> {
    match installed() {
        Some(supervisor) => Ok(supervisor.engine_snapshot().await),
        None => Err(SupervisorFault::not_running(
            "no mhc supervisor engine is installed in this process",
        )),
    }
}

/// The supervisor judge's model when the mhc supervisor is configured for this hub; `None`
/// otherwise. It is then the only model: it never falls back to the omo app-server. Besides an
/// engine installed in this process, the decision reads only sources every hub process shares
/// (see [`configured_in`]), never one process's environment, so the MCP server and CLI agree
/// with the daemon and report [`SupervisorFault::NotRunning`] instead of using the omo model.
/// The shared sources are files, so they are read on the blocking pool, never on a runtime
/// worker.
pub async fn configured_model() -> Option<Arc<dyn ModelTurn>> {
    // Tests never read the developer's hub env file or data directory. The file is read fresh,
    // so an engine turned on after this process started is seen without a restart.
    configured_model_with(|| {
        let bot = crate::hub_env::active_bot();
        let state_dir = crate::hub_env::home_dir()
            .map(|home| crate::supervisor_home::supervisor_home_in(&home, &bot))
            .or_else(super::supervisor::default_state_dir);
        !cfg!(test) && configured_in(&crate::hub_env::read_file_env(), state_dir.as_deref())
    })
    .await
}

/// [`configured_model`] with the blocking shared-source read given (tests pass their own).
/// A read that cannot finish (its task panicked or was cancelled) counts as not configured.
pub(crate) async fn configured_model_with(
    shared: impl FnOnce() -> bool + Send + 'static,
) -> Option<Arc<dyn ModelTurn>> {
    if installed().is_some() {
        return model_when(true);
    }
    let configured = crate::running_bot::spawn_blocking(shared).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "the hub env file was not read; the supervisor engine counts as not configured");
        false
    });
    model_when(configured)
}

/// Whether this hub's supervisor is mhc, from shared sources only:
/// [`crate::meta::mhc_profile::ENABLE_KEY`] in the hub env file entries (`shared_env`), or a live
/// engine owner holding the profile lock under `state_dir` (covers a daemon that still runs the
/// engine after the file changed).
pub fn configured_in(shared_env: &BTreeMap<String, String>, state_dir: Option<&Path>) -> bool {
    MhcProfileConfig::enabled_in(shared_env) || state_dir.is_some_and(profile_lock_held)
}

/// The judge model for a hub whose supervisor is (or is not) mhc.
pub fn model_when(configured: bool) -> Option<Arc<dyn ModelTurn>> {
    configured.then(|| Arc::new(InstalledModel) as Arc<dyn ModelTurn>)
}
