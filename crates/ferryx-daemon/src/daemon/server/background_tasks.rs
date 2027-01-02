//! Boot-time and periodic background work owned by the daemon.

use super::*;

/// First wait between process-discovery probes of one machine-pane agent (re-explore-4 G2). It
/// matches the UI's `PROVIDER_SESSION_PROBE_INTERVAL_MS` floor for local panes.
/// How often the daemon re-pairs account machines on its own (see `spawn_account_reconcile`).
/// An already-usable host costs one inventory read per pass, so this stays cheap.
pub(super) const ACCOUNT_RECONCILE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Shortest gap between two reconcile passes woken by attach-key refusals.
pub(super) const ACCOUNT_RECONCILE_WAKE_FLOOR: Duration = Duration::from_secs(30);

/// How often managed worktrees whose trash retention ran out are purged.
pub(super) const TRASH_SWEEP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Rewrite `~/.ferryx/ssh_config` from the saved paired hosts so OpenSSH clients reach every
/// machine-scope host by alias. A failed read or write leaves the previous file in place. Unit
/// tests run daemons under the developer's real HOME, so they never write it.
pub(super) async fn refresh_ssh_config(
    paired_hosts: crate::paired_host::service::PairedHostService,
) {
    if cfg!(feature = "test-support") {
        return;
    }
    let (Ok(hosts), Some(home)) = (paired_hosts.list().await, dirs::home_dir()) else {
        return;
    };
    let written = ferryx_foundation::blocking::run_blocking(move || {
        crate::paired_host::ssh_config::sync(&home, &hosts, None)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await;
    if let Err(error) = written {
        tracing::warn!("ssh_config refresh failed: {error}");
    }
}

/// When the constructor probes the catalog workspaces' roots.
#[derive(Clone, Copy)]
pub(super) enum WorkspaceBootScan {
    /// Before the constructor returns (tests, in-process servers).
    AtConstruction,
    /// On a blocking worker once the daemon listener is bound (`ferryx --daemon`).
    AfterBind,
}

/// Counts one remote-event subscriber as a paired-host inventory watcher for its lifetime, and
/// wakes the probe loop so the new watcher sees fresh reachability.
pub(super) struct PairedInventoryWatch(pub(super) Arc<std::sync::atomic::AtomicUsize>);

impl PairedInventoryWatch {
    pub(super) fn begin(watchers: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        watchers.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        crate::paired_host::client::request_probe();
        Self(Arc::clone(watchers))
    }
}

impl Drop for PairedInventoryWatch {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl DaemonServer {
    /// Pairs the signed-in account's machines, then opens agent control. Signing in is the whole
    /// consent: an account whose machines are all paired should not also require a switch.
    pub async fn reconcile_and_open_account_machines<F>(
        &self,
        reconcile: F,
    ) -> crate::paired_host::account_reconcile::ReconcileReport
    where
        F: std::future::Future<Output = crate::paired_host::account_reconcile::ReconcileReport>,
    {
        let report = reconcile.await;
        if report.paired.is_empty() && report.already_usable.is_empty() {
            return report;
        }
        self.open_agent_control_for_account().await;
        report
    }

    /// [`RemoteGatewayState::open_agent_control_for_account`] off the runtime. True when this call
    /// opened agent control.
    pub async fn open_agent_control_for_account(&self) -> bool {
        let state = std::sync::Arc::clone(self.remote_state());
        let opened = ferryx_foundation::blocking::run_blocking(move || {
            state.open_agent_control_for_account().map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "agent control could not be opened: {error}"
                ))
            })
        })
        .await;
        opened.unwrap_or_else(|error| {
            tracing::warn!(%error, "agent control could not be opened for the paired account");
            false
        })
    }

    /// Installs this build's agent integrations once no pane runs an agent
    /// ([`crate::daemon::agent_extension::install_once_no_agent_runs`]), woken by every pane
    /// removal and agent reading.
    pub(super) fn spawn_install_once_no_agent_runs(&self) {
        use tokio::sync::broadcast::error::RecvError;
        let setting = Arc::clone(&self.agent_integration);
        let state = Arc::clone(&self.remote_state);
        let (changes, changed) = tokio::sync::mpsc::channel(1);
        let mut removals = state.agent_events.subscribe_removals();
        let mut readings = state.agent_events.subscribe();
        drop(ferryx_foundation::task::spawn(async move {
            loop {
                let open = tokio::select! {
                    removal = removals.recv() => !matches!(removal, Err(RecvError::Closed)),
                    reading = readings.recv() => !matches!(reading, Err(RecvError::Closed)),
                };
                // A full channel already holds a wake; a closed one has installed.
                if !open
                    || matches!(
                        changes.try_send(()),
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(()))
                    )
                {
                    return;
                }
            }
        }));
        let terminals = Arc::clone(&self.terminal_service);
        let sessions = Arc::clone(&self.session_service);
        let agent_runs = move || {
            terminals
                .list_sessions()
                .iter()
                .any(|session_id| sessions.session_agent_type(session_id).is_some())
        };
        tracing::info!(
            "Handover successor: the agent integrations are installed once no agent runs"
        );
        drop(ferryx_foundation::task::spawn(
            crate::daemon::agent_extension::install_once_no_agent_runs(
                agent_runs,
                changed,
                move || {
                    drop(ferryx_foundation::task::spawn_blocking(move || {
                        crate::daemon::agent_extension::install_agent_state_extension_if_enabled(
                            &setting,
                        );
                    }));
                },
            ),
        ));
    }

    /// Stages the git hook wrappers, the `git` shim and the initial guard snapshot in the
    /// background, so readiness never waits on disk or the login-shell self-check.
    pub(super) fn spawn_git_guard_staging(&self) {
        let Some(data_dir) =
            crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        else {
            tracing::warn!("Ferryx data directory unavailable; skipping the git guard staging");
            return;
        };
        let setting = Arc::clone(&self.agent_integration);
        let runtime_dir = get_runtime_dir();
        drop(ferryx_foundation::task::spawn(async move {
            let staged =
                crate::daemon::agent_extension::stage_git_guard(&setting, data_dir, runtime_dir)
                    .await;
            tracing::info!(
                hooks = staged.git_hooks_dir.is_some(),
                shim = staged.git_shim_dir.is_some(),
                snapshot = staged.guard_snapshot_path.is_some(),
                "Git guard staged"
            );
        }));
    }

    /// Purges managed worktrees whose trash retention ran out: once at boot, then every
    /// `interval`, each workspace on a blocking worker.
    pub(super) fn spawn_trash_sweeper(&self, interval: Duration) {
        let registry = self.workspace_registry.clone();
        let launch_profiles = self.session_service.launch_profile_store();
        drop(ferryx_foundation::task::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let profiles = launch_profiles.clone();
                let retired = ferryx_foundation::task::spawn_blocking(move || {
                    profiles.sweep();
                    profiles.retire_unused();
                });
                if let Err(error) = retired.await {
                    tracing::warn!(%error, "Launch profile maintenance failed");
                }
                for (workspace_id, manager) in registry.list() {
                    let now_ms = crate::agent_accounts::now_ms();
                    if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                        manager
                            .sweep_expired_trash(now_ms)
                            .map_err(ferryx_foundation::ipc_error::IpcError::from)
                    })
                    .await
                    {
                        tracing::warn!(workspace_id, error = %error.message, "Expired worktree trash sweep failed");
                    }
                }
            }
        }));
    }

    /// Probes machine-granted paired hosts on demand (`run_probe_loop`): at the watched cadence
    /// while a client is subscribed to remote events or a paired session is live, otherwise at
    /// the idle cadence, and at once on `request_probe` or a direct route change. It holds only a
    /// weak server reference and stops with the daemon, or as soon as a committed handover leaves
    /// this daemon Draining or Retired: the successor owns paired-hosts.v1.json from then on, and
    /// a probe here could revoke a host and rewrite that file under the successor (which then
    /// adopts that write as an external change).
    pub fn spawn_paired_host_probe(
        self: &Arc<Self>,
        cadence: crate::paired_host::client::ProbeCadence,
    ) -> tokio::task::JoinHandle<()> {
        let server = Arc::downgrade(self);
        let watching = Arc::downgrade(self);
        let service = self.paired_hosts.clone();
        // Subscribed here, before the accept loop runs, so no route change is missed.
        let routes = crate::paired_host::direct_route::GLOBAL_DIRECT_ROUTES.subscribe();
        ferryx_foundation::task::spawn(crate::paired_host::client::run_probe_loop(
            service,
            cadence,
            Arc::clone(&crate::paired_host::client::PROBE_WAKE),
            routes,
            move || {
                watching.upgrade().is_some_and(|server| {
                    server
                        .paired_inventory_watchers
                        .load(std::sync::atomic::Ordering::Acquire)
                        > 0
                        || !server.terminal_service.paired().list().is_empty()
                })
            },
            move || Self::owns_paired_host_inventory(&server),
        ))
    }

    /// Resolves the catalog workspaces a deferred boot loaded unprobed
    /// (`DaemonWorkspaceService::load`), on a blocking worker, updating the registry per
    /// workspace as each root is checked. A no-op when the constructor already resolved them.
    pub(super) fn spawn_workspace_boot_scan(&self) {
        let workspaces = Arc::clone(&self.session_service.workspace_service);
        if !workspaces.boot_scan_pending() {
            return;
        }
        ferryx_foundation::task::spawn(async move {
            if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                workspaces.resolve_boot_availability();
                Ok(())
            })
            .await
            {
                tracing::warn!(%error, "The boot workspace scan did not run");
            }
        });
    }

    /// Reconciles the account's machines at start and then every `interval`. Pairing used to
    /// happen only when the GUI asked (sign-in, or the settings page), so a machine whose peer
    /// re-enrolled kept a stale attach binding forever: every relay attach was refused, and
    /// neither a daemon restart nor `ferryx-cli up` repaired it. A host already usable at its
    /// current enrollment epoch costs one inventory read; a parked (terminally refused) machine
    /// is skipped. The first device the account admits here opens agent control at once and starts
    /// a pass: the machine that enrolled first had nothing to pair at its own start. Stops with
    /// the daemon and once a handover leaves it Draining or Retired.
    pub fn spawn_account_reconcile(
        self: &Arc<Self>,
        interval: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let server = Arc::downgrade(self);
        let peer_admitted = self.remote_state.auth_manager.account_peer_admitted();
        ferryx_foundation::task::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_blocked: Option<String> = None;
            let mut last_woken: Option<tokio::time::Instant> = None;
            loop {
                // Reconcile on the interval, and at once when a host refuses this client's
                // attach key: that refusal is exactly the stale binding a pass repairs.
                tokio::select! {
                    _ = ticks.tick() => {}
                    _ = crate::paired_host::attach::ATTACH_KEY_REFUSED_WAKE.notified() => {
                        // Attaches retry on their own cadence; a refusal on each must not turn
                        // into an account request each, so woken passes are spaced out.
                        if let Some(last) = last_woken {
                            let since = tokio::time::Instant::now().duration_since(last);
                            if since < ACCOUNT_RECONCILE_WAKE_FLOOR {
                                tokio::time::sleep(ACCOUNT_RECONCILE_WAKE_FLOOR - since).await;
                            }
                        }
                        last_woken = Some(tokio::time::Instant::now());
                    }
                    _ = peer_admitted.notified() => {
                        let Some(daemon) = server.upgrade() else {
                            break;
                        };
                        if !Self::owns_paired_host_inventory(&server) {
                            break;
                        }
                        // Only the peer that opens agent control starts a pass: two machines
                        // admitting each other must not wake each other in turn.
                        if !daemon.open_agent_control_for_account().await {
                            continue;
                        }
                    }
                }
                let Some(daemon) = server.upgrade() else {
                    break;
                };
                if !Self::owns_paired_host_inventory(&server) {
                    break;
                }
                let report = daemon
                    .reconcile_and_open_account_machines(
                        daemon.paired_hosts.reconcile_account_machines(),
                    )
                    .await;
                drop(daemon);
                if !report.paired.is_empty()
                    || !report.skipped.is_empty()
                    || !report.forgotten.is_empty()
                {
                    tracing::info!(
                        paired = ?report.paired,
                        skipped = ?report.skipped.iter().map(|skip| (&skip.machine_id, &skip.code)).collect::<Vec<_>>(),
                        forgotten = ?report.forgotten,
                        "account machine reconcile"
                    );
                }
                // Not signed in is the normal state of a machine that never used an account:
                // say it once at debug, not every pass. Any other blocked reason (such as
                // UNAUTHORIZED from an expired session) surfaces at warn so daemon logs
                // explain why new account machines stopped syncing.
                if report.blocked != last_blocked {
                    if let Some(blocked) = &report.blocked {
                        if blocked == "NOT_SIGNED_IN" {
                            tracing::debug!(blocked, "account machine reconcile did not run");
                        } else if blocked == "UNAUTHORIZED" || blocked == "SESSION_EXPIRED" {
                            tracing::warn!(
                                blocked,
                                "account machine reconcile blocked by expired session; sign in again to sync account machines"
                            );
                        } else {
                            tracing::warn!(blocked, "account machine reconcile blocked");
                        }
                    }
                    last_blocked = report.blocked.clone();
                }
            }
        })
    }

    /// Releases the managed-worktree custody that panes of an earlier run of this daemon runtime
    /// recorded and never released (the daemon died before their exit hooks ran). The ledger is
    /// read first, so a pane spawned meanwhile (the legacy socket already accepts) is never a
    /// candidate. A recorded pane counts as live while this daemon, its keeper or a remote
    /// controller serves it, or a predecessor that kept sessions across a handover lists it; when
    /// a predecessor cannot list its sessions nothing is released this start.
    pub(super) async fn reconcile_pane_custody(&self) {
        let ledger = self.session_service.pane_custody_ledger();
        let owner = pane_custody_owner();
        let read_ledger = ledger.clone();
        let candidates = match ferryx_foundation::blocking::run_blocking(move || {
            crate::worktree::custody::pane_holders(&read_ledger, &owner)
                .map_err(ferryx_foundation::ipc_error::IpcError::from)
        })
        .await
        {
            Ok(candidates) if candidates.is_empty() => return,
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::warn!(error = %error.message, "Worktree custody ledger unreadable; custody not reconciled");
                return;
            }
        };
        let mut live: std::collections::BTreeSet<String> =
            self.terminal_service.list_sessions().into_iter().collect();
        for peer in self.session_router.legacy_peers() {
            match peer.list_sessions().await {
                Ok(sessions) => live.extend(sessions),
                Err(error) => {
                    tracing::warn!(%error, "A predecessor did not list its sessions; worktree custody not reconciled");
                    return;
                }
            }
        }
        let router = Arc::clone(&self.session_router);
        let now_ms = crate::agent_accounts::now_ms();
        match ferryx_foundation::blocking::run_blocking(move || {
            live.extend(
                candidates
                    .iter()
                    .filter(|id| router.is_local_session(id.as_str()))
                    .cloned(),
            );
            crate::worktree::custody::reconcile_pane_holders(&ledger, &candidates, &live, now_ms)
                .map_err(ferryx_foundation::ipc_error::IpcError::from)
        })
        .await
        {
            Ok(released) if !released.is_empty() => {
                tracing::info!(
                    count = released.len(),
                    "Released worktree custody of panes that did not survive a restart"
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error = %error.message, "Worktree custody reconcile failed")
            }
        }
    }

    /// Keeps the agent-account quota readings current without the GUI: Codex profiles every
    /// `CODEX_PROBE_CADENCE_MS`, opted-in Claude profiles every `CLAUDE_PROBE_CADENCE_MS`
    /// (`agent_accounts::due_probe_ids`). Stops with the daemon and once a handover leaves it
    /// Draining or Retired, so two generations never probe the same profile. No data directory
    /// means no store, and nothing to probe.
    pub(super) fn spawn_account_probe_scheduler(
        self: &Arc<Self>,
        tick: Duration,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let store = match crate::agent_accounts::AgentAccountStore::from_env() {
            Ok(store) => store,
            Err(error) => {
                tracing::debug!(
                    code = error.code(),
                    "Agent account probe scheduler not started"
                );
                return None;
            }
        };
        let server = Arc::downgrade(self);
        Some(crate::agent_accounts::spawn_account_probe_scheduler(
            store,
            tick,
            move || Self::owns_paired_host_inventory(&server),
        ))
    }

    /// This daemon's paired-host fleet watcher, once the daemon has booted.
    pub fn paired_fleet(
        &self,
    ) -> Option<&Arc<crate::paired_host::fleet_watcher::PairedFleetWatcher>> {
        self.paired_fleet.get()
    }

    /// Starts this daemon's watcher over its paired hosts' agent sessions and the forwarder of
    /// its changes to the desktop, whatever the hub or the supervisor lease does.
    pub fn start_paired_fleet(self: &Arc<Self>) {
        let fleet_owner = Arc::downgrade(self);
        let watcher =
            crate::paired_host::fleet_watcher::start(self.paired_hosts.clone(), move || {
                Self::owns_paired_host_inventory(&fleet_owner)
            });
        match self.paired_fleet.set(watcher) {
            Ok(()) => {
                if let Some(watcher) = self.paired_fleet.get() {
                    let approvals = self.remote_state.remote_approvals();
                    watcher.set_remote_approval_sink(Arc::new(
                        move |host_id, event_type, payload| {
                            approvals.handle_peer_event(host_id, event_type, payload);
                        },
                    ));
                    let desktop = self.remote_event_tx.clone();
                    let held_lists = Arc::clone(&self.session_service.held_ssh_lists);
                    watcher.set_inventory_sink(Arc::new(move |host_id| {
                        // Before the desktop hears of it and asks again.
                        held_lists.forget(host_id);
                        let _ = desktop.send(DaemonRemoteEvent {
                            event:
                                crate::paired_host::fleet_watcher::PAIRED_HOST_PANES_CHANGED_EVENT
                                    .to_owned(),
                            payload: serde_json::json!({ "hostId": host_id }),
                        });
                    }));
                    let desktop = self.remote_event_tx.clone();
                    let session_service = Arc::clone(&self.session_service);
                    watcher.set_layout_sink(Arc::new(move |host_id, change| {
                        session_service.announce_ssh_layout_change(host_id, change.as_ref());
                        let payload = match change {
                            Some(change) => serde_json::json!({
                                "hostId": host_id,
                                "workspaceId": change.workspace_id,
                                "worktreeKey": change.worktree_key,
                                "revision": change.revision.to_string(),
                            }),
                            None => serde_json::json!({ "hostId": host_id, "workspaceId": null }),
                        };
                        let _ = desktop.send(DaemonRemoteEvent {
                            event: crate::paired_host::fleet_watcher::PAIRED_WORKSPACE_LAYOUT_CHANGED_EVENT
                                .to_owned(),
                            payload,
                        });
                    }));
                    self.remote_state.set_paired_fleet(watcher);
                    self.session_service
                        .spawn_close_intent_sender(watcher.subscribe_contacts());
                }
                self.spawn_paired_fleet_forwarder();
            }
            Err(watcher) => watcher.stop(),
        }
    }

    /// True while the server is alive and has not handed its authority to a successor.
    pub fn owns_paired_host_inventory(server: &std::sync::Weak<Self>) -> bool {
        server.upgrade().is_some_and(|server| {
            !matches!(
                server.handover_manager.status(),
                crate::daemon::handover::HandoverStatus::Draining
                    | crate::daemon::handover::HandoverStatus::Retired
            )
        })
    }

    /// Forwards direct/relay route transitions to the GUI under `paired_host_route_changed`.
    /// The subscription is taken here, synchronously, before the accept loop can serve a
    /// `PairedHostRouteList`, so a transition never falls between a list and its events.
    pub fn spawn_paired_host_route_forwarder(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let routes = crate::paired_host::direct_route::GLOBAL_DIRECT_ROUTES.clone();
        let events = routes.subscribe();
        let server = Arc::downgrade(self);
        let service = self.paired_hosts.clone();
        ferryx_foundation::task::spawn(crate::paired_host::route_view::forward_route_events(
            routes,
            events,
            self.remote_event_tx.clone(),
            move || {
                let service = service.clone();
                async move {
                    service.list().await.map(|hosts| {
                        hosts
                            .into_iter()
                            .map(|host| host.host_id)
                            .collect::<Vec<_>>()
                    })
                }
            },
            move || server.strong_count() > 0,
        ))
    }
}
