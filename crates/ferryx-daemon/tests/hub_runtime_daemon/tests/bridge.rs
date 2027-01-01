use super::*;

#[tokio::test]
async fn a_configured_workspace_is_used_without_registering_one() {
    let (_root, bridge) = machine_bridge().await;
    let before = machine_catalog(&bridge);
    let workspace = bridge
        .lane_workspace_with(Some("ws-configured".into()), "/not/a/lane")
        .await
        .expect("override");
    assert_eq!(workspace, "ws-configured");
    let after = machine_catalog(&bridge);
    assert_eq!(
        after.revision.0, before.revision.0,
        "the override registers nothing"
    );
    assert_eq!(after.workspaces.len(), before.workspaces.len());
}

#[tokio::test]
async fn an_unset_workspace_registers_the_lane_worktree_as_its_own_machine_root() {
    let (_root, bridge) = machine_bridge().await;
    let (_repo, lane) = ferryx_foundation::blocking::run_blocking(|| Ok(repo_with_lane()))
        .await
        .expect("repo");
    let canonical = std::fs::canonicalize(&lane).expect("canonical lane");
    let cwd = lane.to_str().expect("utf-8 lane path").to_owned();

    // A blank override counts as unset.
    let first = bridge
        .lane_workspace_with(Some("  ".into()), &cwd)
        .await
        .expect("registered");
    let catalog = machine_catalog(&bridge);
    let row = catalog.workspaces.get(&first).expect("catalog row");
    assert_eq!(
        row.repo_root, canonical,
        "the lane worktree is the workspace root"
    );
    assert!(
        row.internal,
        "a hub-registered lane workspace stays daemon-internal and out of user project lists"
    );
    assert!(catalog.projects().iter().all(|p| p.workspace_id != first));

    let second = bridge
        .lane_workspace_with(None, &cwd)
        .await
        .expect("registered again");
    assert_eq!(second, first, "the same lane reuses its workspace");
    assert_eq!(
        machine_catalog(&bridge).workspaces.len(),
        catalog.workspaces.len()
    );

    let jail = crate::worktree::WorktreeManager::try_new(lane.clone()).expect("manager");
    assert_eq!(
        jail.repo_root(),
        canonical,
        "a pane cwd of the lane passes the root jail"
    );
}

/// A paired send re-reads its claim right before the wire send: a correction committed
/// after the dispatcher confirmed the claim (here by another process, whose runtime revokes
/// nothing in this generation) refuses the send before any byte, and revokes the request in
/// this generation's fence so the dispatcher releases the claim.
#[tokio::test]
async fn a_paired_send_is_refused_when_the_goal_moved_after_its_claim() {
    use ferryx_hub::goals::contract::RequirementSpec;
    use ferryx_hub::goals::GoalMode;
    use ferryx_hub::supervisor::{
        self as sv, AdmitRequest, ChannelProvider, ExecutionKind, ExecutionTarget,
    };
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let owner = "slack:T1:U-owner";
    let (identity, project, _) = sv::provision_owner(
        &pool,
        owner,
        "ferryx",
        "github.com/example/ferryx",
        "host-b",
        "/repo/.git",
    )
    .await
    .unwrap();
    let request = AdmitRequest {
        supervisor_id: identity.supervisor_id,
        owner_principal: owner.into(),
        source_adapter: ChannelProvider::DESKTOP,
        source_message_id: "paired-1".into(),
        body: "Create result.txt containing READY.".into(),
        project_id: project.project_id,
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: "host-b".into(),
        },
        title: "Write result.txt".into(),
        cwd: "/repo".into(),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "test -f result.txt".into(),
        }],
        mode: GoalMode::Full,
        turn_limit: 5,
        operation_grant: sv::admission::OperationClass::BASELINE.to_vec(),
    };
    // This task holds the lease, whatever gate another test installed for the process.
    ferryx_hub::holder::scope(Arc::new(|| true), async move {
        let supervisor = ferryx_hub::supervisor::SupervisorRuntime::new();
        let receipt = sv::admit_request(&pool, &supervisor, &request).await.unwrap().receipt;
        let request_id = receipt.dispatch_request_id.clone();
        let claim = ferryx_hub_work::Command::Claim {
            run_id: "run-claimed".to_owned(),
            harness_id: String::new(),
            account_id: String::new(),
        };
        let context = ferryx_hub_work::store::Context {
            revocations: supervisor.revocations(),
            now_ms: i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap(),
            delivery: None,
        };
        ferryx_hub_work::store::apply(&pool, &context, &receipt.goal_id, claim).await.unwrap();
        let bridge = DaemonBridge::new(DaemonClient::new(), None).for_generation(&supervisor, pool.clone());
        assert!(bridge.paired_claim_moved(&request_id).await.is_none(), "an unchanged claim may be sent");

        let elsewhere = ferryx_hub::supervisor::SupervisorRuntime::new();
        let correction = ferryx_hub_work::Command::Correct { revision: 1, text: "Use DONE instead.".to_owned() };
        let context = ferryx_hub_work::store::Context {
            revocations: elsewhere.revocations(),
            now_ms: context.now_ms,
            delivery: None,
        };
        ferryx_hub_work::store::apply(&pool, &context, &receipt.goal_id, correction).await.unwrap();
        assert!(
            supervisor.revocations().check_before_typing(&request_id).is_ok(),
            "the correction revoked nothing in this generation"
        );
        // Through the bridge's own deliver path to the paired host, so the test fails if
        // the re-check before the wire send is removed.
        let send = ferryx_hub::agent_control::WorkerSend {
            host_id: Some("host-b".into()),
            session_id: "pane-1".into(),
            text: "Create result.txt containing READY.".into(),
            request_id: request_id.clone(),
        };
        let refused = ferryx_hub::agent_control::AgentControl::deliver(&bridge, &send).await;
        assert!(
            matches!(&refused, ferryx_hub::agent_control::Delivery::Refused { code }
                if code.message().is_some_and(|message| message.starts_with(ferryx_hub::supervisor::delivery::SEND_REVOKED))),
            "a pre-write refusal: {refused:?}"
        );
        assert!(
            supervisor.revocations().check_before_typing(&request_id).is_err(),
            "revoked in this generation's fence, so the dispatcher releases the claim"
        );
    })
    .await;
}

/// `ferryx_hub::paired_lane` installs its transport into a process-wide slot (`ferryx-hub` is
/// compiled without `cfg(test)` here), so tests that install or assert on the process-wide
/// paired-lane transport must not interleave across test threads.
static PAIRED_LANE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Once a generation's tasks ended, nothing it installed for the process is left: no
/// paired-lane transport, no dispatcher fence gate, and its runtime is no longer the one
/// requests write through.
#[tokio::test]
async fn an_ended_generation_leaves_no_paired_transport_fence_gate_or_runtime_behind() {
    let _serial = PAIRED_LANE_TEST_LOCK.lock().await;
    let supervisor = ferryx_hub::supervisor::SupervisorRuntime::new();
    let bridge = Arc::new(DaemonBridge::new(DaemonClient::new(), None));
    ferryx_hub::paired_lane::install(Arc::new(paired_lane::PairedLanes(bridge)));
    slot_set(
        &FENCE_GATE,
        Some(crate::agent_control::fence::dispatcher_fence_gate(
            DaemonClient::new(),
            None,
        )),
    );
    slot_set(&SUPERVISOR_RUNTIME, Some(Arc::clone(&supervisor)));
    assert_eq!(generation_runtime().id(), supervisor.id());

    let mine = Installed {
        paired: ferryx_hub::paired_lane::installed_host(),
        fence_gate: slot_get(&FENCE_GATE),
        ..Installed::default()
    };
    // A real task, aborted by end(): it still sees the transport installed when it stops.
    let (seen_tx, seen) = tokio::sync::oneshot::channel::<bool>();
    struct OnStop(Option<tokio::sync::oneshot::Sender<bool>>);
    impl Drop for OnStop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(ferryx_hub::paired_lane::is_installed());
            }
        }
    }
    // Built before the spawn, so a task aborted before its first poll still drops it and sends.
    let stop = OnStop(Some(seen_tx));
    let task = tokio::spawn(async move {
        let _stop = stop;
        std::future::pending::<()>().await;
    });
    Generation {
        tasks: vec![task],
        supervisor: Arc::clone(&supervisor),
        installed: mine,
    }
    .end()
    .await;
    assert!(
        seen.await.unwrap(),
        "the transport was cleared only after the tasks finished"
    );

    assert!(
        !ferryx_hub::paired_lane::is_installed(),
        "the paired-lane transport is cleared"
    );
    assert!(slot_get(&FENCE_GATE).is_none(), "the fence gate is cleared");
    assert!(
        slot_get(&SUPERVISOR_RUNTIME).is_none(),
        "the runtime slot is cleared"
    );
    assert_ne!(
        generation_runtime().id(),
        supervisor.id(),
        "a request now writes through a runtime of no generation"
    );
}

/// A generation that ends while a newer one already installed its transport and fence
/// gate (a lease promotion overlapping the stand-down) leaves the newer ones in place.
#[tokio::test]
async fn an_ending_generation_keeps_a_newer_generations_transport_and_fence_gate() {
    let _serial = PAIRED_LANE_TEST_LOCK.lock().await;
    let old = ferryx_hub::supervisor::SupervisorRuntime::new();
    let old_host: Arc<dyn ferryx_hub::paired_lane::PairedLaneHost> = Arc::new(
        paired_lane::PairedLanes(Arc::new(DaemonBridge::new(DaemonClient::new(), None))),
    );
    let old_gate = crate::agent_control::fence::dispatcher_fence_gate(DaemonClient::new(), None);
    let new_host: Arc<dyn ferryx_hub::paired_lane::PairedLaneHost> = Arc::new(
        paired_lane::PairedLanes(Arc::new(DaemonBridge::new(DaemonClient::new(), None))),
    );
    let new_gate = crate::agent_control::fence::dispatcher_fence_gate(DaemonClient::new(), None);
    ferryx_hub::paired_lane::install(Arc::clone(&new_host));
    slot_set(&FENCE_GATE, Some(Arc::clone(&new_gate)));
    Generation {
        tasks: vec![tokio::spawn(std::future::pending::<()>())],
        supervisor: old,
        installed: Installed {
            paired: Some(old_host),
            fence_gate: Some(old_gate),
            ..Installed::default()
        },
    }
    .end()
    .await;
    let kept = ferryx_hub::paired_lane::installed_host().expect("the newer transport is kept");
    assert!(std::ptr::addr_eq(
        Arc::as_ptr(&kept),
        Arc::as_ptr(&new_host)
    ));
    assert!(slot_get(&FENCE_GATE).is_some_and(|gate| Arc::ptr_eq(&gate, &new_gate)));
    ferryx_hub::paired_lane::clear_if(&new_host);
}

/// A paired send that is no supervisor dispatch (a lane oversight reminder) is not
/// re-checked against the dispatch table: it goes as before.
#[tokio::test]
async fn a_paired_send_that_is_no_dispatch_is_not_refused() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let supervisor = ferryx_hub::supervisor::SupervisorRuntime::new();
    let bridge = DaemonBridge::new(DaemonClient::new(), None).for_generation(&supervisor, pool);
    assert!(bridge
        .paired_claim_moved("lane-oversight-lane-a-1")
        .await
        .is_none());
}

#[tokio::test]
async fn an_unset_workspace_outside_the_daemon_is_a_config_error() {
    let bridge = DaemonBridge::new(DaemonClient::new(), None);
    let error = bridge
        .lane_workspace_with(None, "/tmp")
        .await
        .expect_err("no gateway");
    assert!(matches!(error, HubError::Config(_)), "{error:?}");
}

#[tokio::test]
async fn a_malformed_lane_cwd_is_refused_without_a_catalog_row() {
    let (root, bridge) = machine_bridge().await;
    let before = machine_catalog(&bridge).workspaces.len();
    let missing = root.path().join("missing-lane");
    for cwd in ["relative/lane", missing.to_str().expect("utf-8 path")] {
        let error = bridge.lane_workspace_with(None, cwd).await.expect_err(cwd);
        assert!(matches!(error, HubError::Message(_)), "{cwd}: {error:?}");
    }
    assert_eq!(machine_catalog(&bridge).workspaces.len(), before);
}

#[test]
fn a_lane_agent_prefers_the_configured_one_when_it_is_installed() {
    let agent = lane_agent(Some("codex"), installed_on(&["claude", "codex"])).expect("codex");
    assert_eq!(agent.id, "codex");
    assert_eq!(
        agent.command_names[0], "codex",
        "the launched command is the agent's own"
    );
}

#[test]
fn the_preference_order_lists_claude_before_codex() {
    let preferred = lane_agent(None, installed_on(&["mhc", "claude"])).expect("claude");
    assert_eq!(
        preferred.id, "claude",
        "the preference order decides, not the install order"
    );
    let claude = lane_agent(None, installed_on(&["codex", "claude"])).expect("claude");
    assert_eq!(claude.id, "claude");
    assert_eq!(claude.command_names, &["claude"]);
    let codex = lane_agent(None, installed_on(&["codex", "mhc"])).expect("codex");
    assert_eq!(codex.id, "codex");
}

/// The engine's agent CLI is `mhc`, but its registry id is `maho`: a lane must resolve the
/// spec by id and launch `mhc`, or an engine-only host would look like it has no agent.
#[test]
fn an_engine_only_host_resolves_maho_for_its_mhc_command() {
    let agent = lane_agent(None, installed_on(&["mhc"])).expect("maho");
    assert_eq!(agent.id, "maho");
    assert_eq!(
        agent.command_names.first().copied(),
        Some("mhc"),
        "the launched command is mhc; the id only names the spec"
    );
}

#[test]
fn a_configured_agent_that_is_not_installed_is_not_replaced_silently() {
    assert!(
        lane_agent(Some("codex"), installed_on(&["claude"])).is_none(),
        "a lane never runs under an agent the owner did not choose"
    );
    assert!(
        lane_agent(Some("not-an-agent"), installed_on(&["claude"])).is_none(),
        "an unknown id is a refusal, not a fallback"
    );
}

#[test]
fn a_host_with_no_installed_agent_names_no_lane_agent() {
    assert!(
        lane_agent(None, installed_on(&[])).is_none(),
        "the caller holds the goal LAUNCH_FAILED instead of typing into a shell"
    );
}

#[test]
fn claude_and_codex_history_parsers_feed_the_hub_transcript() {
    let claude = history_lines("claude", "");
    assert!(claude.is_empty());
    let codex = history_lines("codex", "");
    assert!(codex.is_empty());
}

#[test]
fn an_answer_op_keeps_the_callers_request_id() {
    let op = AgentOp::Answer {
        session_id: "pane".into(),
        prompt_id: "prompt".into(),
        screen_revision: "rev".into(),
        answer: json!({"optionIndex": 0}),
        request_id: "slack-approval-prompt".into(),
    };
    let mapped = to_agent_control_op(&op).unwrap();
    match mapped {
        AgentControlOp::Answer {
            request_id,
            screen_revision,
            answer,
            ..
        } => {
            assert_eq!(request_id.as_deref(), Some("slack-approval-prompt"));
            assert_eq!(screen_revision, "rev");
            assert_eq!(answer.option_index, Some(0));
        }
        other => panic!("expected an answer, got {other:?}"),
    }
}

#[tokio::test]
async fn an_engine_action_without_an_installed_engine_is_mhc_not_running() {
    use crate::daemon::protocol::SupervisorEngineAction as Action;
    assert_eq!(SUPERVISOR_ENGINE_CAPABILITY, "supervisorEngineV1");
    for action in [
        Action::Status,
        Action::Assess {
            prompt: "grade this".into(),
        },
        Action::AssessGoal {
            goal_id: "g-1".into(),
        },
    ] {
        let refused = engine_view(None, None, None, action).await.unwrap_err();
        assert_eq!(refused.code(), "MHC_NOT_RUNNING");
        assert!(
            refused.to_string().starts_with("MHC_NOT_RUNNING:"),
            "{refused}"
        );
    }
    assert_eq!(
        SupervisorEngineError::Unavailable.code(),
        "SUPERVISOR_UNAVAILABLE"
    );
}

#[test]
fn a_host_resources_op_maps_to_the_daemon_read_with_a_fresh_request_id() {
    let first = to_agent_control_op(&AgentOp::HostResources).unwrap();
    let second = to_agent_control_op(&AgentOp::HostResources).unwrap();
    let (AgentControlOp::HostResources(first), AgentControlOp::HostResources(second)) =
        (first, second)
    else {
        panic!("expected host resource reads");
    };
    assert!(!first.request_id.is_empty());
    assert_ne!(first.request_id, second.request_id);
}

#[test]
fn the_hub_admission_reading_parses_into_a_placement_sample() {
    let sample = hub_resource_sample().expect("the shared sampler's shape parses");
    assert!(sample.cpu_count >= 1);
    assert!(sample.sampled_at_ms > 0);
    assert!(sample.held_cores >= 0.0);
}

/// The real client refuses the opener key for a host that does not advertise it, before anything
/// is sent, and the session then starts without the key.
#[tokio::test]
async fn an_older_paired_host_starts_a_supervisor_pane_without_the_opener() {
    use crate::paired_host::client::{MachineClient, OperationRequest, OperationResult};
    use crate::paired_host::service::PairedHostService;
    use crate::remote::machine_protocol as m;
    use axum::{
        extract::Path,
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    let received = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&received);
    let gateway = Router::new()
        .route(
            "/api/v1/capabilities",
            get(|| async {
                Json(json!({
                    "apiVersion": 1, "machineId": "older", "daemonEpoch": "1", "platform": "linux",
                    "accessScope": "machine", "permission": "control",
                    "capabilities": ["machineWorkspaceV1", "terminalCreateV1"],
                    "limits": { "directoryEntries": 1000, "terminalSessions": 64 },
                }))
            }),
        )
        // Asked before every create; a host answers this for a request it has not seen.
        .route(
            "/api/v1/workspace/operations/{requestId}",
            get(|Path(id): Path<String>| async move {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": {
                        "code": "OPERATION_NOT_FOUND", "message": "OPERATION_NOT_FOUND",
                        "retryable": false, "requestId": id, "details": {},
                    } })),
                )
            }),
        )
        .route(
            "/api/v1/sessions",
            post(move |Json(body): Json<Value>| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push(body);
                    Json(json!({
                        "target": { "machineId": "older", "daemonEpoch": "1", "sessionId": "s" },
                        "workspaceId": "project", "worktree": null, "cwd": "/repo", "cols": 100,
                        "rows": 32, "running": true, "providerSession": null,
                        "startSequence": "0", "endSequence": "0",
                    }))
                }
            }),
        );
    let root = tempfile::tempdir().unwrap();
    let relay = crate::test_e2e_relay::MockE2eRelay::spawn("older", gateway).await;
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let paired = relay.pair(&service).await;
    let (client, refusals) = (MachineClient::new(), std::sync::Mutex::new(Vec::new()));
    let request = m::CreateSessionRequest {
        request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
        workspace_id: "project".into(),
        worktree: None,
        worktree_path: None,
        cols: 100,
        rows: 32,
        inherit_from_session_id: None,
        cwd_relative: None,
        startup: m::Startup::Shell,
        shell: None,
        opener: Some(m::SessionOpener::Supervisor),
    };
    let (client, service, host, refused) = (&client, &service, &paired, &refusals);
    let created = create_opened_session(request, |operation| async move {
        let request = OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation,
        };
        let sent = client.execute(service, request).await;
        if let Err(error) = &sent {
            refused.lock().unwrap().push(error.code.clone());
        }
        sent.map(|response| response.result)
    })
    .await;
    relay.shutdown().await;

    let OperationResult::CreateSession(session) = created.expect("the pane starts") else {
        panic!("a created session")
    };
    assert_eq!(session.target.session_id, "s");
    assert_eq!(
        *refusals.lock().unwrap(),
        ["PAIRED_HOST_CAPABILITY_UNAVAILABLE"]
    );
    let received = received.lock().unwrap();
    assert_eq!(received.len(), 1, "the refused request was never sent");
    assert!(received[0].get("opener").is_none(), "{}", received[0]);
}
