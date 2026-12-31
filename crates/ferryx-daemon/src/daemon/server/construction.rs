//! Constructors and accessors of DaemonServer.

use super::*;

impl DaemonServer {
    pub fn new() -> Self {
        Self::off_executor(|| Self::new_with_paths(None, None))
    }

    /// The `ferryx --daemon` boot. Like [`Self::new`], except that catalog workspaces are only
    /// loaded here: their roots are probed (stat, `git rev-parse`) on a blocking worker after
    /// the listener binds, so readiness never waits on a scan of every workspace.
    pub fn new_for_daemon_boot() -> Self {
        Self::off_executor(|| {
            Self::construct(None, None, None, WorkspaceBootScan::AfterBind, false)
        })
    }

    /// Headless CLI constructs synchronously inside its multi-thread runtime.
    /// Yield that executor worker while startup waits for catalog restoration.
    pub(super) fn off_executor(build: impl FnOnce() -> Self) -> Self {
        if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        }) {
            return tokio::task::block_in_place(build);
        }
        build()
    }

    pub fn new_with_paths(config_path: Option<PathBuf>, auth_path: Option<PathBuf>) -> Self {
        Self::new_with_terminal_service(config_path, auth_path, None)
    }

    pub fn new_with_terminal_service(
        config_path: Option<PathBuf>,
        auth_path: Option<PathBuf>,
        terminal_service: Option<Arc<TerminalService>>,
    ) -> Self {
        Self::construct(
            config_path,
            auth_path,
            terminal_service,
            WorkspaceBootScan::AtConstruction,
            cfg!(feature = "test-support"),
        )
    }

    pub(super) fn construct(
        config_path: Option<PathBuf>,
        auth_path: Option<PathBuf>,
        terminal_service: Option<Arc<TerminalService>>,
        workspace_scan: WorkspaceBootScan,
        isolate_for_unit_test: bool,
    ) -> Self {
        // No-path unit constructors must never share or inspect owner state.
        // Real daemon boots (`new_for_daemon_boot`) and explicit paths keep their persistent
        // semantics even when `feature = "test-support"` is unified into a test binary.
        #[cfg(feature = "test-support")]
        let catalog_fixture = (isolate_for_unit_test && config_path.is_none())
            .then(|| tempfile::tempdir().expect("private test catalog"));
        let isolated_dir = config_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf);
        #[cfg(feature = "test-support")]
        let isolated_dir =
            isolated_dir.or_else(|| catalog_fixture.as_ref().map(|dir| dir.path().to_owned()));
        let paired_hosts = crate::paired_host::service::PairedHostService::open(
            isolated_dir.clone().unwrap_or_else(|| {
                crate::remote::auth::canonical_identity_dir()
                    .expect("daemon requires a private data directory")
            }),
        );
        let agent_integration = Arc::new(crate::daemon::agent_extension::AgentIntegration::load(
            isolated_dir
                .as_ref()
                .map(|dir| dir.join(crate::daemon::agent_extension::AGENT_INTEGRATION_FILE_NAME))
                .or_else(crate::daemon::agent_extension::agent_integration_path),
        ));
        let vault = Arc::new(crate::vault::VaultBrokerSlot::new());
        let pty_manager = Arc::new(
            PtyManager::new()
                .with_agent_integration(agent_integration.clone())
                .with_vault_revoker({
                    let vault = Arc::clone(&vault);
                    Arc::new(move |principal, session_id, capability| {
                        // A direct-owned pane has no ownership record to fall back on, so an
                        // unrecorded revocation is reported rather than passing as delivered.
                        if !vault.spawn_revocation(principal, capability, session_id.clone()) {
                            tracing::warn!(
                                %session_id,
                                "a closed pane's vault revocation was not recorded durably"
                            );
                        }
                    })
                }),
        );
        // One hub for every PTY this daemon owns: the sessions share a single retained-scrollback
        // budget, so the per-session ceiling is `SCROLLBACK_BUDGET_BYTES / live sessions` and
        // session 193 is refused with `SESSION_CAPACITY_EXHAUSTED` instead of over-committing.
        let output_hub = Arc::new(TerminalOutputHub::for_daemon());
        let terminal_service = terminal_service.unwrap_or_else(|| {
            Arc::new(TerminalService::new(
                Arc::clone(&pty_manager),
                Arc::clone(&output_hub),
            ))
        });
        #[cfg(windows)]
        {
            // Windows has no supported way to observe a stop, so the suspension backend
            // proves ownership against this daemon's own PTY registry rather than
            // trusting a caller-supplied PID.
            let ownership = Arc::clone(&terminal_service);
            crate::terminal::install_ownership_verifier(move |pid, incarnation| {
                ownership.list_sessions().into_iter().any(|session_id| {
                    ownership.get_session(&session_id).is_some_and(|session| {
                        session.pid() == Some(pid) && session.incarnation() == Some(incarnation)
                    })
                })
            });
        }
        let session_router = Arc::new(crate::daemon::proxy::SessionRouter::new(Arc::clone(
            &terminal_service,
        )));
        let workspace_registry = WorkspaceRegistry::new();
        let handover_manager = Arc::new(crate::daemon::handover::HandoverManager::new(
            get_socket_path(),
        ));
        let remote_event_tx = broadcast::channel::<DaemonRemoteEvent>(64).0;
        let catalog_path = isolated_dir
            .clone()
            .unwrap_or_else(|| {
                crate::remote::auth::canonical_identity_dir()
                    .expect("daemon requires a private data directory")
            })
            .join("machine-workspaces.v1.json");
        // Keep restore filesystem/Git work off executor threads, and join before
        // building the gateway or advertising readiness. A deferred boot only loads the catalog
        // here; `spawn_workspace_boot_scan` resolves the rows once the listener is bound.
        let workspace_service = std::thread::scope(|scope| {
            let registry = workspace_registry.clone();
            scope
                .spawn(move || {
                    let open = match workspace_scan {
                        WorkspaceBootScan::AtConstruction => {
                            crate::daemon::workspace_service::DaemonWorkspaceService::new
                        }
                        WorkspaceBootScan::AfterBind => {
                            crate::daemon::workspace_service::DaemonWorkspaceService::load
                        }
                    };
                    Arc::new(open(registry, catalog_path))
                })
                .join()
                .expect("workspace catalog initialization panicked")
        });
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);
        // The runtime dir (/tmp/ferryx-{uid}) is wiped on reboot, which erased every
        // persisted remote descriptor even though the host-side helper daemons survived.
        // Durable remote identity belongs next to the machine identity, and so does pane
        // continuity.
        let durable_dir = isolated_dir
            .clone()
            .or_else(session_dir_override)
            .unwrap_or_else(|| {
                crate::remote::auth::canonical_identity_dir()
                    .expect("daemon requires a private data directory")
            });
        let pane_continuity = Arc::new(
            crate::daemon::pane_continuity::store::PaneContinuityStore::load(&durable_dir),
        );
        let scrollback_data_dir = isolated_dir
            .clone()
            .or_else(|| {
                ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
            })
            .unwrap_or_else(|| durable_dir.clone());
        let scrollback_persistence = Arc::new(
            crate::daemon::scrollback_persistence::ScrollbackPersistence::under_data_dir(
                &scrollback_data_dir,
            ),
        );
        handover_manager.guard_pane_writes(Arc::clone(&pane_continuity));
        handover_manager.guard_scrollback(Arc::clone(terminal_service.output_hub()));
        let workspace_views = Arc::new(
            crate::daemon::pane_continuity::view::WorkspaceViewService::new(Arc::clone(
                &pane_continuity,
            )),
        );
        // A phone reads order and marks with its sidebar, so it is told to read again.
        let view_events = Arc::clone(&workspace_service.machine_events);
        workspace_views.set_change_listener(Arc::new(move |workspace_id| {
            view_events.publish(
                "inventoryInvalidated",
                Some(workspace_id),
                None,
                serde_json::json!({ "workspaceId": workspace_id }),
            );
        }));
        let session_service = Arc::new_cyclic(|this| DaemonSessionService {
            this: this.clone(),
            epoch,
            machine_identity_dir: auth_path
                .as_deref()
                .and_then(std::path::Path::parent)
                .map(std::path::Path::to_path_buf)
                .or_else(crate::remote::auth::canonical_remote_dir),
            workspace_service,
            terminal_service: Arc::clone(&terminal_service),
            vault: Arc::clone(&vault),
            session_router: Arc::clone(&session_router),
            handover_manager: Arc::downgrade(&handover_manager),
            remote_event_tx: remote_event_tx.clone(),
            agent_states: Arc::new(AgentStateHub::default()),
            agent_watch: parking_lot::Mutex::new(None),
            session_removed_sink: parking_lot::Mutex::new(None),
            desktop_presence: Default::default(),
            spawn_idempotency_cache: Arc::new(Mutex::new(HashMap::new())),
            spawn_lock: Arc::new(tokio::sync::Mutex::new(())),
            spawn_claims: SpawnClaims::new(),
            spawn_prune_pending: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            split_admission: Default::default(),
            machine_controllers: tokio::sync::Mutex::new(HashMap::new()),
            machine_lifecycles: Arc::new(Mutex::new(HashMap::new())),
            remote_persistence_lock: Arc::new(tokio::sync::Mutex::new(())),
            remote_sessions_path: durable_dir.join("remote_sessions.json"),
            pane_records: Arc::new(crate::daemon::pane_continuity::records::PaneRecorder::new(
                Arc::clone(&pane_continuity),
                crate::daemon::role_panes::RolePanes::beside(
                    &durable_dir.join("remote_sessions.json"),
                ),
            )),
            scrollback_persistence,
            pane_continuity,
            recovery: Default::default(),
            launch_profiles_watched: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "test-support")]
            launch_capability_override: Mutex::new(None),
            ssh_store_path: isolated_dir
                .clone()
                .map(|p| p.join("ssh_hosts.json"))
                .unwrap_or_else(daemon_ssh_store_path),
            paired_hosts: Mutex::new(None),
            ssh_pane_moves: Default::default(),
            held_ssh_lists: Default::default(),
            ssh_documents: Default::default(),
            session_metadata: Arc::new(RwLock::new(SessionMetaTable::default())),
            provider_session_claims: Arc::new(Mutex::new(HashMap::new())),
            desktop_geometries: Arc::new(Mutex::new(HashMap::new())),
            size_drivers: Arc::new(Mutex::new(HashMap::new())),
            layout_recency: Arc::new(Mutex::new(HashMap::new())),
            removed_panes: Default::default(),
            close_pending: Default::default(),
            close_gates: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            machine_close_hook: Default::default(),
            layout_generation: tokio::sync::watch::channel(0).0,
            workspace_views,
            lineage_generation: tokio::sync::watch::channel(0).0,
            #[cfg(feature = "test-support")]
            test_shell_command: parking_lot::Mutex::new(None),
            #[cfg(feature = "test-support")]
            local_spawn_hook: parking_lot::Mutex::new(None),
        });
        handover_manager.set_agent_states(session_service.agent_state_hub());
        // Tunnel state belongs to the daemon: definitions in their own file beside
        // the host store, runtimes reclaimed by this module on the next boot.
        let tunnel_dispatch = Arc::new(crate::daemon::tunnel_dispatch::TunnelDispatch::new(
            crate::daemon::tunnel_dispatch::TunnelPaths::new(
                isolated_dir
                    .clone()
                    .map(|p| p.join("ssh_tunnels.json"))
                    .unwrap_or_else(daemon_ssh_tunnels_store_path),
                isolated_dir
                    .clone()
                    .map(|p| p.join("ssh_hosts.json"))
                    .unwrap_or_else(daemon_ssh_store_path),
            ),
        ));
        // The boot sweep and the host observer are armed once, here, so a
        // successor reclaims its predecessor's orphans before it serves a request.
        tunnel_dispatch.start_background_tasks();
        // OSC 7501 summaries from every mirror this daemon answers for become Protocol states.
        let protocol_reporters =
            Arc::new(crate::terminal::foreground::ProtocolReporters::default());
        let program_status_publisher: Arc<
            dyn crate::terminal::program_status_ingest::ProgramStatusPublisher,
        > = Arc::new(ProgramStatusRelay {
            states: session_service.agent_state_hub(),
            reporters: Arc::clone(&protocol_reporters),
            terminal_service: Arc::downgrade(&terminal_service),
        });
        terminal_service
            .output_hub()
            .set_program_status_publisher(program_status_publisher);
        let alert_tx = remote_event_tx.clone();
        let alert_sessions = Arc::downgrade(&session_service);
        terminal_service
            .output_hub()
            .set_terminal_alert_publisher(Arc::new(move |session_id, alerts| {
                // Hidden supervisor/worker/job panes never raise bells or OS notifications.
                if alert_sessions
                    .upgrade()
                    .is_some_and(|sessions| !sessions.shown_to_people(&session_id))
                {
                    return;
                }
                if alerts.bell_count > 0 {
                    let _ = alert_tx.send(DaemonRemoteEvent {
                        event: crate::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL.to_owned(),
                        payload: serde_json::json!({
                            "sessionId": session_id,
                            "count": alerts.bell_count,
                        }),
                    });
                }
                for notification in alerts.notifications {
                    let _ = alert_tx.send(DaemonRemoteEvent {
                        event: crate::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION
                            .to_owned(),
                        payload: serde_json::json!({
                            "sessionId": session_id,
                            "title": notification.title,
                            "body": notification.body,
                        }),
                    });
                }
                if let Some(finished) = alerts.finished_command {
                    let _ = alert_tx.send(DaemonRemoteEvent {
                        event: crate::daemon::protocol::DAEMON_EVENT_COMMAND_FINISHED.to_owned(),
                        payload: serde_json::json!({
                            "sessionId": session_id,
                            "command": finished.command,
                            "exitCode": finished.exit_code,
                            "durationMs": finished.duration_ms,
                        }),
                    });
                }
            }));
        crate::remote::ensure_gateway_bridges_installed();
        let remote_state = if isolate_for_unit_test || config_path.is_some() || auth_path.is_some()
        {
            Arc::new(RemoteGatewayState::new_with_paths_and_service(
                Arc::clone(&session_router)
                    as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
                Arc::clone(&terminal_service),
                workspace_registry.clone(),
                config_path,
                auth_path,
            ))
        } else {
            Arc::new(RemoteGatewayState::new_persistent_with_service(
                Arc::clone(&session_router)
                    as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
                Arc::clone(&terminal_service),
                workspace_registry.clone(),
            ))
        };

        let remote_state = Arc::try_unwrap(remote_state)
            .unwrap_or_else(|_| unreachable!("gateway not published yet"))
            .with_machine_services(Arc::clone(&session_service))
            .with_vault(Arc::clone(&vault));
        // Remote clients get the daemon's own off-screen browser while no desktop app serves one.
        #[cfg(all(
            not(feature = "test-support"),
            feature = "desktop-host",
            any(target_os = "windows", target_os = "macos", target_os = "linux")
        ))]
        let remote_state = match crate::browser::data_paths::process_data_root() {
            Some(data_root) => remote_state.with_headless_browser(
                crate::remote::headless_browser_backend::HeadlessBrowserBackend::with_cef(
                    data_root,
                ),
            ),
            None => {
                tracing::warn!("no app data directory: the daemon serves no headless browser");
                remote_state
            }
        };
        let remote_state = Arc::new(remote_state);
        remote_state.agent_observers.attach(
            session_service.agent_state_hub(),
            Arc::clone(&session_service.workspace_service.machine_events),
        );
        session_service.install_agent_watch(Arc::clone(&remote_state.agent_observers));
        remote_state.start_panel_push_dispatch();
        // One-time grant seed for pre-grant paired devices (todo 9). Async and
        // idempotent: the persisted `seeded` marker makes it run once per device.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let seed_state = Arc::clone(&remote_state);
            handle.spawn(async move {
                seed_state.seed_pre_grant_devices().await;
            });
        }
        // Reports written through no generation's runtime (between generations) are pushed
        // for the daemon's whole life; each generation forwards its own. Built outside a Tokio
        // runtime (sync tests), nothing is started.
        #[cfg(feature = "hub")]
        if tokio::runtime::Handle::try_current().is_ok() {
            let fallback = ferryx_hub::supervisor::SupervisorRuntime::fallback();
            drop(crate::hub_runtime::spawn_goal_report_push(
                &remote_state,
                &fallback,
            ));
        } else {
            tracing::warn!("goal report push not started: no async runtime");
        }

        let (binary_path, binary_mtime_ms) = resolve_binary_identity();
        remote_state
            .daemon_epoch
            .store(epoch, std::sync::atomic::Ordering::Release);

        // The gateway runs inside this process, so desktop-directed events must
        // be relayed to the GUI over the socket; without this sink they are
        // dropped and remote-issued selections never reach the desktop.
        let sink_tx = remote_event_tx.clone();
        remote_state.set_desktop_event_sink(Arc::new(move |event, payload| {
            let _ = sink_tx.send(DaemonRemoteEvent {
                event: event.to_string(),
                payload,
            });
        }));
        // Pending vault approvals reach the desktop approval card the same way; the GUI bridge
        // re-emits them as `vault-approvals-changed`.
        let approvals_tx = remote_event_tx.clone();
        let approval_push = crate::remote::vault_approval_push::start(&remote_state);
        vault.set_approvals_sink(Arc::new(move |event, payload| {
            if event == crate::vault::broker_host::VAULT_APPROVALS_EVENT {
                if let Some(push) = &approval_push {
                    let _ = push.send(payload.clone());
                }
            }
            let _ = approvals_tx.send(DaemonRemoteEvent {
                event: event.to_string(),
                payload,
            });
        }));
        // Remote-attested approvals (plan todo 13): wire vault slot, machine events broadcast,
        // desktop event bridge, and the headless browser approval hook.
        {
            let remote_approvals = remote_state.remote_approvals();
            remote_approvals.set_machine_events(Arc::clone(
                &session_service.workspace_service.machine_events,
            ));
            let remote_approval_tx = remote_event_tx.clone();
            remote_approvals.set_desktop_event_sink(Arc::new(move |event, payload| {
                let _ = remote_approval_tx.send(DaemonRemoteEvent {
                    event: event.to_string(),
                    payload,
                });
            }));
            vault.set_remote_approvals(Arc::clone(&remote_approvals)
                as Arc<dyn ferryx_vault::broker_host::RemoteApprovalBrokerHook>);
            remote_state.set_remote_browser_approval_hook(remote_approvals);
        }
        // Remote desktop consent prompts and session changes reach the GUI the same way; the
        // GUI re-emits `rd-host-consent`, `rd-host-state-changed` and `rd-host-mic` as Tauri events.
        #[cfg(feature = "remote-desktop")]
        {
            let rd_tx = remote_event_tx.clone();
            remote_state
                .remote_desktop
                .set_event_sink(Arc::new(move |event, payload| {
                    let _ = rd_tx.send(DaemonRemoteEvent {
                        event: event.to_string(),
                        payload,
                    });
                }));
        }

        // A prompt card that appears, moves or goes away (answered on the phone, say) reaches the
        // desktop Inbox as `agentPromptChanged`, so its rows re-read the prompt without waiting
        // for the pane's activity to flip.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(ferryx_foundation::task::boxed(
                Arc::clone(&session_service.workspace_views).follow(
                    Arc::clone(&remote_state.agent_events),
                    Arc::clone(&session_service.pane_records),
                    session_service.layout_generation.subscribe(),
                ),
            ));
            let mut observations = remote_state.agent_events.subscribe();
            let prompt_tx = remote_event_tx.clone();
            // The owner panel channel also reaches the desktop UI, which listens for
            // `supervisor_panel_event` (see `onSupervisorPanelEvent`).
            let mut panel_frames = crate::hub_runtime::subscribe_panel_events();
            let panel_tx = remote_event_tx.clone();
            runtime.spawn(ferryx_foundation::task::boxed(async move {
                loop {
                    match panel_frames.recv().await {
                        Ok(payload) => {
                            let _ = panel_tx.send(DaemonRemoteEvent {
                                event: SUPERVISOR_PANEL_EVENT.to_string(),
                                payload,
                            });
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            emit_panel_resync(&panel_tx, "panelLagged")
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }));
            // On a standby, the lease holder's panel frames reach the desktop the same way.
            let holder_tx = remote_event_tx.clone();
            runtime.spawn(ferryx_foundation::task::boxed(
                crate::hub_runtime::relay_holder_events(
                    paired_hosts.clone(),
                    Arc::new(move |event: &'static str, payload: serde_json::Value| {
                        let _ = holder_tx.send(DaemonRemoteEvent {
                            event: event.to_owned(),
                            payload,
                        });
                    }),
                ),
            ));
            // Supervisor chat on every lease role: the memory store, the chat outbox driver and
            // the memory exchange driver.
            crate::hub_runtime::spawn_chat_runtime(&remote_state);
            // A session's state transition (a new session included) reaches the desktop panel as
            // `panel.session` with its fresh fleet entry, as owner machine sockets get it. It goes
            // straight to the desktop, not the owner channel, which machine sockets also forward.
            // The gateway is held weakly so this relay never keeps it alive.
            let panel_state = Arc::downgrade(&remote_state);
            let prune_sessions = Arc::downgrade(&session_service);
            let session_tx = remote_event_tx.clone();
            let transitions = Arc::new(parking_lot::Mutex::new(
                crate::remote::machine_events::PanelTransitions::default(),
            ));
            let removed_panel = transitions.clone();
            let removed_tx = session_tx.clone();
            let removed_state = Arc::downgrade(&remote_state);
            let removed_bus = remote_state.agent_events.clone();
            let removed_runtime = runtime.clone();
            session_service.set_session_removed_sink(Arc::new(move |id| {
                removed_bus.remove_session(id);
                removed_panel.lock().remove(id);
                let _ = removed_tx.send(DaemonRemoteEvent {
                    event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED.to_owned(),
                    payload: serde_json::json!({ "sessionId": id }),
                });
                let payload = serde_json::json!({
                    "type": "panel.sessionRemoved",
                    "sessionRef": ferryx_hub_proto::supervisor::panel_contract::SessionRef::new(
                        &crate::remote::reference_chat::files::reference_host_id(), id),
                });
                let _ = removed_tx.send(DaemonRemoteEvent {
                    event: SUPERVISOR_PANEL_EVENT.to_owned(),
                    payload: payload.clone(),
                });
                if let Some(state) = removed_state.upgrade() {
                    removed_runtime.spawn(ferryx_foundation::task::boxed(async move {
                        let _ = state.handle_panel_frame(&payload).await;
                    }));
                }
            }));
            runtime.spawn(ferryx_foundation::task::boxed(async move {
                let mut filter = crate::agent_control::events::PromptChangeFilter::default();
                let mut shown = std::collections::HashMap::<String, Option<String>>::new();
                let mut last_deltas = std::collections::HashMap::<
                    String,
                    (
                        crate::daemon::protocol::AgentAttentionDeltaPayload,
                        Option<u64>,
                        bool,
                    ),
                >::new();
                let panel = transitions;
                let mut observations_seen: u64 = 0;
                loop {
                    match observations.recv().await {
                        Ok(observation) => {
                            observations_seen = observations_seen.wrapping_add(1);
                            if observations_seen.is_multiple_of(64)
                                && (!shown.is_empty() || !last_deltas.is_empty())
                            {
                                if let Some(sessions) = prune_sessions.upgrade() {
                                    let current = observation.session_id.as_str();
                                    shown.retain(|session_id, _| {
                                        session_id.as_str() == current
                                            || sessions.session_is_live(session_id)
                                    });
                                    last_deltas.retain(|session_id, _| {
                                        session_id.as_str() == current
                                            || sessions.session_is_live(session_id)
                                    });
                                } else {
                                    break;
                                }
                            }
                            let visible = prune_sessions
                                .upgrade()
                                .is_none_or(|sessions| sessions.shown_to_people(&observation.session_id));
                            if visible {
                                if let Some(state) = panel_state.upgrade() {
                                    let record = state
                                        .agent_events
                                        .attention_record(&observation.session_id);
                                    let triage = state.agent_events.triage(&observation.session_id);
                                    let bus_outcome =
                                        state.agent_events.outcome(&observation.session_id);
                                    let turn_duration_ms = state
                                        .agent_events
                                        .turn_duration_ms(&observation.session_id);
                                    let prompt_action = state
                                        .agent_events
                                        .prompt_action(&observation.session_id)
                                        .map(|(_, action)| action);
                                    let report =
                                        state.machine_services.as_ref().and_then(|services| {
                                            services
                                                .sessions
                                                .agent_control_report(&observation.session_id)
                                        });
                                    let delta =
                                        crate::daemon::protocol::AgentAttentionDeltaPayload {
                                            sequence: observation.sequence,
                                            session_id: observation.session_id.clone(),
                                            state: observation.state,
                                            state_source: observation.state_source,
                                            agent: report.as_ref().and_then(|r| r.agent.clone()),
                                            episode_id: record.episode_id,
                                            prompt_id: observation.prompt_id.clone(),
                                            kind: observation.kind.clone(),
                                            outcome: bus_outcome
                                                .or_else(|| report.and_then(|r| r.outcome)),
                                            read: observation.read,
                                            completed_at_ms: observation.completed_at_ms,
                                            state_since_ms: observation.state_since_ms,
                                            settled_at_ms: triage.settled_at_ms,
                                            snooze_until_ms: triage.snooze_until_ms,
                                            triage_revision: triage.triage_revision,
                                            prompt_action,
                                        };
                                    let previous = last_deltas.get(&observation.session_id);
                                    let moved = previous.is_none_or(|(prev, prev_turn, _)| {
                                        prev.state != delta.state
                                            || prev.state_source != delta.state_source
                                            || prev.agent != delta.agent
                                            || prev.episode_id != delta.episode_id
                                            || prev.prompt_id != delta.prompt_id
                                            || prev.kind != delta.kind
                                            || prev.outcome != delta.outcome
                                            || prev.read != delta.read
                                            || prev.settled_at_ms != delta.settled_at_ms
                                            || prev.snooze_until_ms != delta.snooze_until_ms
                                            || prev.triage_revision != delta.triage_revision
                                            || prev.prompt_action != delta.prompt_action
                                            || *prev_turn != turn_duration_ms
                                    });
                                    // Repaints of a working pane arrive constantly; the ownership
                                    // lookup reads the hub store, so they keep the last answer.
                                    let previous_owned = previous.map(|(_, _, owned)| *owned);
                                    let supervisor_owned = match previous_owned {
                                        Some(owned)
                                            if !moved
                                                && observation.state
                                                    == crate::agent_control::AgentControlState::Working =>
                                        {
                                            owned
                                        }
                                        _ => {
                                            session_is_supervisor_owned(
                                                &state,
                                                &observation.session_id,
                                            )
                                            .await
                                        }
                                    };
                                    if moved || previous_owned != Some(supervisor_owned) {
                                        if let Ok(mut payload) = serde_json::to_value(&delta) {
                                            if let Some(obj) = payload.as_object_mut() {
                                                if let Some(turn_ms) = turn_duration_ms {
                                                    obj.insert(
                                                        "turnDurationMs".to_owned(),
                                                        serde_json::json!(turn_ms),
                                                    );
                                                }
                                                obj.insert(
                                                    "supervisorOwned".to_owned(),
                                                    serde_json::json!(supervisor_owned),
                                                );
                                            }
                                            let _ = prompt_tx.send(DaemonRemoteEvent {
                                                event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                                                    .to_owned(),
                                                payload,
                                            });
                                        }
                                        last_deltas.insert(
                                            observation.session_id.clone(),
                                            (delta, turn_duration_ms, supervisor_owned),
                                        );
                                    }
                                }
                                if !crate::terminal::paired_runtime::Runtime::owns(
                                    &observation.session_id,
                                ) && panel.lock().moved(&observation)
                                {
                                    if let Some(state) = panel_state.upgrade() {
                                        ferryx_foundation::task::spawn(relay_panel_session(
                                            state,
                                            observation.session_id.clone(),
                                            session_tx.clone(),
                                            panel.clone(),
                                        ));
                                    }
                                }
                            }
                            // The desktop re-reads a row's prompt on a push, so a repaint that keeps
                            // the same prompt occurrence sends none.
                            if !prompt_moved(&mut shown, &observation) {
                                continue;
                            }
                            let Some(frame) = filter.frame(&observation) else {
                                continue;
                            };
                            if let Some(event) = prompt_changed_event(&frame) {
                                let _ = prompt_tx.send(event);
                            }
                        }
                        // Lost pushes: the next reading of every session is a transition again.
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            panel.lock().clear();
                            emit_panel_resync(&session_tx, "observationsLagged");
                            shown.clear();
                            last_deltas.clear();
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }));
        }

        // P14: inventory transitions that originate inside the daemon-owned
        // PairedHostService (not just renderer-driven pair/migrate/forget)
        // must reach the desktop. The sink feeds the daemon's remote-event
        // broadcast; the GUI's remote event bridge (lib.rs
        // start_remote_event_bridge) re-emits it under the same
        // paired_host_inventory_changed Tauri event name the renderer already
        // listens for.
        let mut paired_hosts = paired_hosts;
        {
            // Keep the gateway's CORS allowlist in step with the saved paired hosts. The lister
            // is cloned before the sink is installed, so it shares the inventory but not the sink.
            // The gateway is held weakly: it stores this service (`set_paired_hosts`), so a strong
            // handle here would keep the gateway, and every PTY session under it, alive forever.
            let cors_lister = paired_hosts.clone();
            let cors_state = Arc::downgrade(&remote_state);
            let inventory_sink_tx = remote_event_tx.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(ferryx_foundation::task::boxed(refresh_ssh_config(
                    cors_lister.clone(),
                )));
            }
            paired_hosts.set_event_sink(Arc::new(move |event| {
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(ferryx_foundation::task::boxed(refresh_ssh_config(
                        cors_lister.clone(),
                    )));
                    if let Some(cors_state) = cors_state.upgrade() {
                        runtime.spawn(ferryx_foundation::task::boxed(
                            refresh_cors_saved_host_origins(cors_lister.clone(), cors_state),
                        ));
                    }
                }
                let payload = serde_json::to_value(&event).unwrap_or(serde_json::Value::Null);
                let _ = inventory_sink_tx.send(DaemonRemoteEvent {
                    event: ferryx_paired_host_runtime::service::PAIRED_HOST_INVENTORY_CHANGED_EVENT
                        .to_string(),
                    payload,
                });
            }));
            // Reachability changes ride the same broadcast; the GUI bridge forwards the raw
            // JSON under this event name, and an older GUI simply has no listener for it.
            let reachability_sink_tx = remote_event_tx.clone();
            let platform_sink_tx = remote_event_tx.clone();
            paired_hosts.set_platform_sink(Arc::new(move |entry| {
                let payload = serde_json::to_value(&entry).unwrap_or(serde_json::Value::Null);
                let _ = platform_sink_tx.send(DaemonRemoteEvent {
                    event: crate::paired_host::platform_view::PAIRED_HOST_PLATFORM_CHANGED_EVENT
                        .to_string(),
                    payload,
                });
            }));
            paired_hosts.set_reachability_sink(Arc::new(move |entry| {
                let payload = serde_json::to_value(&entry).unwrap_or(serde_json::Value::Null);
                let _ = reachability_sink_tx.send(DaemonRemoteEvent {
                    event: crate::paired_host::reachability::PAIRED_HOST_REACHABILITY_CHANGED_EVENT
                        .to_string(),
                    payload,
                });
            }));
        }

        let remote_handle_for_handover: Arc<
            Mutex<Option<crate::remote::server::RemoteServerHandle>>,
        > = Arc::new(Mutex::new(None));
        let browser_agent_server: Arc<
            Mutex<Option<ferryx_browser_host::browser_cli::BrowserCliServerHandle>>,
        > = Arc::new(Mutex::new(None));
        {
            let remote_state_cb = Arc::clone(&remote_state);
            let remote_handle_cb = Arc::clone(&remote_handle_for_handover);
            let browser_agent_cb = Arc::clone(&browser_agent_server);
            let machine_events_cb = Arc::clone(&session_service.workspace_service.machine_events);
            handover_manager.on_commit(move || {
                tracing::info!("Handover committed: tearing down legacy Remote Gateway listener and clearing active selection");
                let prev_handle = remote_handle_cb.lock().take();
                if let Some(handle) = prev_handle {
                    handle.stop();
                }
                if let Some(handle) = browser_agent_cb.lock().take() {
                    handle.stop();
                }
                ferryx_browser_host::browser::agent::runtime::release_authority_sync();
                // stop() ends the listener, not sockets it already upgraded: close the events
                // streams so paired holders reconnect to the successor.
                machine_events_cb.retire();
                remote_state_cb.clear_active_selection();
                *remote_state_cb.is_running.write() = false;
                *remote_state_cb.bound_address.write() = None;
            });
        }
        // A request waiting only for the supervisor's reply is not in-flight work: the commit's
        // gate ends its wait before the drain, and an aborted commit lets it wait again.
        #[cfg(feature = "hub")]
        {
            let remote_state_gate = Arc::clone(&remote_state);
            handover_manager.on_accept_gate(move |closed| {
                crate::hub_runtime::release_reply_waits(&remote_state_gate, closed);
            });
        }

        let browser_registry_data_dir = isolated_dir
            .or_else(crate::browser::data_paths::process_data_root)
            .unwrap_or_else(|| {
                crate::remote::auth::canonical_identity_dir()
                    .expect("daemon requires a private data directory")
            });
        let browser_registry = Arc::new(
            crate::daemon::browser_registry::BrowserRegistryService::with_broadcast(
                browser_registry_data_dir.clone(),
                None,
                remote_event_tx.clone(),
            ),
        );
        remote_state.set_browser_registry(Arc::clone(&browser_registry));
        if let Some(headless) = remote_state.headless_browser() {
            headless.set_registry(
                Arc::clone(&browser_registry)
                    as Arc<
                        dyn ferryx_browser_host::remote::headless_browser_backend::HeadlessRegistryAdapter,
                    >,
            );
            let handover_tx = remote_event_tx.clone();
            headless.set_event_sink(Arc::new(move |event, payload| {
                let _ = handover_tx.send(DaemonRemoteEvent {
                    event: event.to_string(),
                    payload,
                });
            }));
            let weak_headless = Arc::downgrade(&headless);
            ferryx_browser_host::browser::agent::runtime::set_lease_change_observer(Some(
                Arc::new(move || {
                    if let Some(headless) = weak_headless.upgrade() {
                        headless.notify_activity_changed();
                    }
                }),
            ));
        }
        let browser_sync = Arc::new(crate::daemon::browser_sync::DaemonBrowserSyncService::new(
            browser_registry_data_dir,
            Arc::clone(&browser_registry),
            Arc::clone(&vault),
            remote_event_tx.clone(),
        ));

        remote_state.set_paired_hosts(paired_hosts.clone());
        *session_service.paired_hosts.lock() = Some(paired_hosts.clone());
        Self {
            paired_hosts,
            paired_fleet: std::sync::OnceLock::new(),
            paired_inventory_watchers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            session_router,
            handover_manager,
            resource_sampler: Arc::new(crate::daemon::resource_usage::ResourceSampler::new()),
            stream_attachments: StreamAttachmentRegistry::default(),
            terminal_service,
            workspace_registry,
            remote_state,
            remote_event_tx,
            remote_server_handle: remote_handle_for_handover,
            remote_configure_lock: tokio::sync::Mutex::new(()),
            epoch,
            binary_path,
            binary_mtime_ms,
            session_service,
            tunnel_dispatch,
            agent_state_endpoint: Mutex::new(None),
            agent_state_ingress_unavailable: std::sync::atomic::AtomicBool::new(false),
            agent_integration,
            #[cfg(not(unix))]
            transport_token: generate_transport_token(),
            published_endpoints: Mutex::new(Vec::new()),
            #[cfg(feature = "test-support")]
            _catalog_fixture: catalog_fixture,
            #[cfg(feature = "test-support")]
            close_park: std::sync::OnceLock::new(),
            #[cfg(feature = "test-support")]
            test_pane_pids: Mutex::new(std::collections::HashSet::new()),
            protocol_reporters,
            vault,
            browser_agent_server,
            browser_registry,
            browser_sync,
        }
    }

    /// Parks every later Close handler after its response flush (see close_park).
    #[cfg(all(unix, feature = "test-support"))]
    pub fn set_close_park_for_test(&self, park: Arc<(tokio::sync::Notify, tokio::sync::Notify)>) {
        assert!(
            self.close_park.set(park).is_ok(),
            "close park installed once"
        );
    }

    /// Installs a loopback-permitting paired inventory for isolated fixtures.
    /// Production pairing always uses the HTTPS-only policy.
    #[cfg(feature = "test-support")]
    pub fn set_paired_hosts_for_test(
        &mut self,
        service: crate::paired_host::service::PairedHostService,
    ) {
        self.remote_state.set_paired_hosts(service.clone());
        *self.session_service.paired_hosts.lock() = Some(service.clone());
        self.paired_hosts = service;
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn terminal_service(&self) -> &Arc<TerminalService> {
        &self.terminal_service
    }

    pub fn workspace_registry(&self) -> &WorkspaceRegistry {
        &self.workspace_registry
    }

    pub fn remote_state(&self) -> &Arc<RemoteGatewayState> {
        &self.remote_state
    }

    #[cfg(feature = "test-support")]
    pub fn set_test_pairing_directory(&mut self, directory: PathBuf) {
        self.paired_hosts = crate::paired_host::service::PairedHostService::open(directory);
    }

    /// This daemon's paired-host inventory (a supervisor move reaches the holder through it).
    pub fn paired_hosts(&self) -> &crate::paired_host::service::PairedHostService {
        &self.paired_hosts
    }

    pub fn session_service(&self) -> &Arc<DaemonSessionService> {
        &self.session_service
    }

    pub fn browser_registry(
        &self,
    ) -> &Arc<crate::daemon::browser_registry::BrowserRegistryService> {
        &self.browser_registry
    }

    pub fn browser_sync(&self) -> &Arc<crate::daemon::browser_sync::DaemonBrowserSyncService> {
        &self.browser_sync
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_browser_sync_for_test(
        &mut self,
        service: Arc<crate::daemon::browser_sync::DaemonBrowserSyncService>,
    ) {
        self.browser_sync = service;
    }
}

/// Whether the supervisor currently owns the next step for `session_id` (a live handling entry
/// with no pending owner escalation, matching `ferryx_hub::fleet::overlay_attention`).
#[cfg(feature = "hub")]
async fn session_is_supervisor_owned(state: &RemoteGatewayState, session_id: &str) -> bool {
    use ferryx_hub_proto::supervisor::panel_contract::SessionRef;

    let Some(autonomy) = crate::hub_runtime::panel_autonomy::installed() else {
        return false;
    };
    let canonical_ref = if let Some(desc) = state.terminal_service.paired().descriptor(session_id) {
        SessionRef::new(&desc.host_id, &desc.target.session_id)
    } else {
        let local_host = crate::remote::reference_chat::files::reference_host_id();
        SessionRef::new(&local_host, session_id)
    };
    let is_local = state
        .terminal_service
        .paired()
        .descriptor(session_id)
        .is_none();
    let matches_session = |session_ref: &SessionRef| {
        session_ref.as_str() == canonical_ref.as_str()
            || (is_local
                && session_ref.host_id() == ferryx_hub::agent_control::LOCAL_HOST_ID
                && session_ref.backend_session_id() == session_id)
    };
    let since_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .saturating_sub(24 * 60 * 60 * 1000);
    let (handling, decisions) = tokio::join!(
        async {
            autonomy
                .action_log()
                .list_today(since_ms)
                .await
                .unwrap_or_default()
        },
        async {
            autonomy
                .escalation_source()
                .pending()
                .await
                .unwrap_or_default()
        },
    );
    if decisions.iter().any(|d| matches_session(&d.session_ref)) {
        return false;
    }
    handling
        .iter()
        .filter(|entry| entry.live)
        .any(|entry| entry.session_ref.as_ref().is_some_and(matches_session))
}

#[cfg(not(feature = "hub"))]
async fn session_is_supervisor_owned(_state: &RemoteGatewayState, _session_id: &str) -> bool {
    false
}

#[cfg(feature = "hub")]
impl ferryx_hub_runtime::HubDaemonHost for DaemonServer {
    fn remote_state(&self) -> &Arc<RemoteGatewayState> {
        &self.remote_state
    }

    fn paired_hosts(&self) -> &crate::paired_host::service::PairedHostService {
        &self.paired_hosts
    }

    fn set_supervisor_lease(
        &self,
        lease: Option<Arc<dyn crate::daemon::handover::SupervisorLeaseHandover>>,
    ) {
        self.handover_manager.set_supervisor_lease(lease);
    }

    fn take_handed_supervisor_lease(
        &self,
    ) -> Option<crate::daemon::handover_transaction::SupervisorLeaseTransfer> {
        self.handover_manager.take_handed_supervisor_lease()
    }

    fn on_handover_commit(&self, cb: fn()) {
        self.handover_manager.on_commit(cb);
    }

    fn spawn_pane_with_env<'a>(
        &'a self,
        client_request_id: &'a str,
        workspace_id: &'a str,
        options: (SpawnOptions, PaneSpawnOptions),
    ) -> futures_util::future::BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            self.session_service
                .handle_spawn_with_pane_env(client_request_id, workspace_id, options, None)
                .await
                .map_err(|error| error.to_string())
        })
    }
}
