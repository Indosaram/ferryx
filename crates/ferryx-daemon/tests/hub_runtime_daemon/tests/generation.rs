use super::*;

#[tokio::test]
async fn a_staged_database_replaces_the_hub_database_on_promotion() {
    a_staged_database_case().await;
}

#[test]
fn move_here_force_needs_the_explicit_confirm() {
    let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    assert_eq!(move_here_flags(&args(&[])), Ok((false, false, false)));
    assert_eq!(
        move_here_flags(&args(&["--force"])),
        Ok((true, false, false)),
        "force alone is not sent forced"
    );
    assert_eq!(
        move_here_flags(&args(&["--force", "--confirm"])),
        Ok((true, true, false))
    );
    assert_eq!(
        move_here_flags(&args(&["--force", "--confirm", "--replace-local"])),
        Ok((true, true, true)),
        "replacing the local supervisor is its own explicit flag"
    );
    assert!(move_here_flags(&args(&["--confirm"])).is_err());
    assert!(move_here_flags(&args(&["--yes"])).is_err());
}

/// Boot (what `start` runs once the hub is open) on a standby: no stored reply is posted,
/// no pane is launched, no generation runs, nothing is sent; the hub is still published.
#[tokio::test]
async fn a_standby_boot_flushes_nothing_launches_no_pane_and_runs_no_generation() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    let effects = CountingEffects::new();
    let (launch, control) = test_launch(pool, pane_config(), &effects);
    let lease = FakeLease::new(false, false);

    let running = boot_hub(&launch, false, Some(&lease as &dyn LeaseGate)).await;

    assert!(
        running.lock().await.is_none(),
        "a standby boots without a generation"
    );
    assert_eq!(
        effects.counts(),
        (0, 0, 0),
        "no flush, no pane, no generation"
    );
    assert!(control.ops().is_empty(), "nothing was sent");
    let (_, published) = supervisor_view().expect("the hub is published for the view");
    assert!(Arc::ptr_eq(&published, &running));

    // The same boot on the holder (pane off, so no launcher is installed) runs the effects.
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let (launch, _) = test_launch(pool, HubConfig::default(), &effects);
    let holder = FakeLease::new(true, false);
    let running = boot_hub(&launch, false, Some(&holder as &dyn LeaseGate)).await;
    assert!(running.lock().await.is_some());
    assert_eq!(effects.counts(), (1, 0, 1));
}

/// The start self-check resolves a workspace only for an armed supervisor pane: an unarmed hub
/// launches nothing in the daemon's working directory (`/` under launchd), so it reports no
/// workspace problem, while an armed pane's directory is still resolved.
#[tokio::test]
async fn the_start_self_check_resolves_a_workspace_only_for_an_armed_pane() {
    let effects = CountingEffects::new();
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let (launch, _) = test_launch(pool, HubConfig::default(), &effects);
    assert_eq!(
        boot_facts(&launch).await.workspace,
        Ok(()),
        "no pane, nothing to resolve"
    );

    // The test bridge runs outside the daemon, so an armed pane's workspace cannot resolve.
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let (launch, _) = test_launch(pool, pane_config(), &effects);
    let workspace = boot_facts(&launch).await.workspace;
    assert!(
        workspace.is_err(),
        "an armed pane's workspace is resolved: {workspace:?}"
    );
}

/// `start` once the hub is open, on a standby: the lease client bound to the relay is the
/// installed gate and the one the boot asks, so no stored reply is posted, no pane is
/// launched, no generation runs and nothing is sent; control.sock serves the published slot.
#[tokio::test]
async fn a_standby_start_flushes_nothing_launches_no_pane_and_runs_no_generation() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    let effects = CountingEffects::new();
    let (launch, control) = test_launch(pool, pane_config(), &effects);

    let (gate, (_, running)) = start_opened_with(launch, false).await;

    assert!(
        lease_gate().is_some_and(|installed| Arc::ptr_eq(&installed, &gate)),
        "the bound gate is installed"
    );
    assert!(
        running.lock().await.is_none(),
        "a standby starts without a generation"
    );
    assert_eq!(
        effects.counts(),
        (0, 0, 0),
        "no flush, no pane, no generation"
    );
    assert!(control.ops().is_empty(), "nothing was sent");
    set_lease_gate(None);
}

#[tokio::test]
async fn a_published_standby_refuses_lifecycle_writes_with_the_service_failure() {
    let pool = ferryx_hub::storage::memory().await.expect("hub database");
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(pool.clone(), HubConfig::default(), &effects);
    let running = Arc::new(tokio::sync::Mutex::new(None));
    publish_hub(&launch, &running);
    stand_by_for_test(Some(("mach-b", "Laptop B")));
    let expected = standby_refusal().expect("standby failure").to_json();
    let refused = lane_lifecycle(
        "apply",
        json!({
            "worktreeKey": "p:ferryx/code/ferryx", "workspaceId": "ferryx",
            "path": "/code/ferryx", "action": "pin", "pinned": true,
        }),
    )
    .await;
    stand_by_for_test(None);
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    assert_eq!(
        refused.expect_err("standby must refuse").to_json(),
        expected
    );
    let model = ferryx_hub::lanes::lifecycle::model(&pool, "2026-11-15T00:00:00Z")
        .await
        .expect("read lifecycle rows");
    assert!(
        model.sections.is_empty(),
        "the published stale database was not written"
    );
}

#[tokio::test]
async fn a_standby_forwards_lane_lifecycle_to_the_paired_holder_and_preserves_domain_status() {
    struct LifecycleForwardHosts {
        host: crate::paired_host::inventory::HostView,
        reply: parking_lot::Mutex<Value>,
        seen: parking_lot::Mutex<Vec<(String, Value, Option<String>)>>,
    }
    #[async_trait]
    impl holder_link::PairedHosts for LifecycleForwardHosts {
        async fn list(&self) -> Result<Vec<crate::paired_host::inventory::HostView>, String> {
            Ok(vec![self.host.clone()])
        }
        async fn redeem(
            &self,
            _grant: holder_link::AccountGrant,
        ) -> Result<crate::paired_host::inventory::HostView, String> {
            Ok(self.host.clone())
        }
        async fn send(
            &self,
            _host: &crate::paired_host::inventory::HostView,
            operation: crate::paired_host::client::Operation,
        ) -> Result<Value, crate::paired_host::client::ClientError> {
            match operation {
                crate::paired_host::client::Operation::LaneLifecycle {
                    operation,
                    body,
                    supervisor_id,
                } => {
                    self.seen.lock().push((operation, body, supervisor_id));
                    Ok(self.reply.lock().clone())
                }
                _ => Err(crate::paired_host::client::ClientError::local(
                    "UNEXPECTED_OP",
                )),
            }
        }
    }
    struct UnusedAccount;
    #[async_trait]
    impl holder_link::AccountGrants for UnusedAccount {
        async fn grant_on(
            &self,
            _holder_machine_id: &str,
        ) -> Result<holder_link::AccountGrant, String> {
            Err("should not redeem when already paired".into())
        }
    }

    let link = holder_link::HolderLink::new();
    let holder = holder_link::Holder {
        machine_id: Some("mach-b".into()),
        label: Some("Laptop B".into()),
    };
    let hosts = LifecycleForwardHosts {
        host: paired_host("mach-b"),
        reply: parking_lot::Mutex::new(json!({
            "status": 200,
            "value": { "sections": [], "revision": 3 },
        })),
        seen: parking_lot::Mutex::new(Vec::new()),
    };
    let (status, value) = forward_lane_lifecycle_with(
        &link,
        &holder,
        &hosts,
        &UnusedAccount,
        "identities",
        json!([{ "worktreeKey": "p:ferryx/code/ferryx", "workspaceId": "ferryx", "path": "/code/ferryx" }]),
    )
    .await
    .expect("forwarded read succeeds");
    assert_eq!(status, 200);
    assert_eq!(value, json!({ "sections": [], "revision": 3 }));

    *hosts.reply.lock() = json!({
        "status": 409,
        "value": { "stale": true, "error": "the row moved on" },
    });
    let (status, conflict) = forward_lane_lifecycle_with(
        &link,
        &holder,
        &hosts,
        &UnusedAccount,
        "apply",
        json!({ "worktreeKey": "p:ferryx/code/ferryx", "action": "pin", "pinned": true }),
    )
    .await
    .expect("domain conflict envelope preserved");
    assert_eq!(status, 409);
    assert_eq!(conflict["stale"], true);
    assert_eq!(hosts.seen.lock().len(), 2);
    assert_eq!(hosts.seen.lock()[0].0, "identities");
    assert_eq!(hosts.seen.lock()[0].2.as_deref(), Some("default"));
    assert_eq!(hosts.seen.lock()[1].0, "apply");
    assert_eq!(hosts.seen.lock()[1].2.as_deref(), Some("default"));
}

/// control.sock `report` on a standby is refused with SUPERVISOR_STANDBY naming the holder
/// and stores nothing: the same report on a serving daemon is then queued as new, not
/// answered as a duplicate.
#[tokio::test]
async fn a_standby_refuses_a_control_report_and_stores_nothing() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(pool, HubConfig::default(), &effects);
    let line = json!({"op":"report", "source":"autopilot", "topic":"card:42",
        "salience":"action", "body":"check the new posting", "state":"eligible"});
    let op = ferryx_hub::control::parse_control(&line.to_string()).unwrap();

    // The English body must not depend on the owner language configured on this host.
    let english = ferryx_hub::locale::OwnerLocale::english_utc();
    stand_by_for_test(Some(("mach-b", "Laptop B")));
    let refused = ferryx_hub::locale::scope(english.clone(), report_control_reply(&launch, &op))
        .await
        .unwrap();
    stand_by_for_test(None);

    assert_eq!(refused["status"], "standby", "{refused}");
    assert_eq!(refused["op"], "report");
    assert_eq!(refused["code"], ferryx_hub::holder::SUPERVISOR_STANDBY);
    assert_eq!(refused["holder"], "Laptop B");
    assert!(refused["outbox_id"].is_null(), "{refused}");

    let served = ferryx_hub::locale::scope(english, report_control_reply(&launch, &op))
        .await
        .unwrap();
    assert_eq!(served["status"], "ok", "{served}");
    assert_eq!(
        served["decision"], "sent",
        "the standby stored nothing to dedupe against: {served}"
    );
    assert!(served["outbox_id"].as_i64().is_some(), "{served}");
}

/// approve_rerun is holder-only on control.sock; the status read and a serving daemon are
/// not refused.
#[test]
fn a_standby_refuses_control_approve_rerun() {
    use ferryx_hub::control::ControlOp;
    stand_by_for_test(Some(("mach-b", "Laptop B")));
    let refused = standby_control_refusal(&ControlOp::ApproveRerun(7))
        .expect("a standby refuses a holder-only op");
    let status = standby_control_refusal(&ControlOp::Status);
    stand_by_for_test(None);

    assert_eq!(refused["op"], "approve_rerun");
    assert_eq!(refused["code"], ferryx_hub::holder::SUPERVISOR_STANDBY);
    assert_eq!(refused["holder"], "Laptop B");
    assert!(status.is_none(), "status is a read and stays served");
    assert!(
        standby_control_refusal(&ControlOp::ApproveRerun(7)).is_none(),
        "a serving daemon runs approve_rerun"
    );
}

/// A standby start with the holder gate installed the way `spawn_lease_client` binds it:
/// a stored chat reply is neither flushed by the boot nor delivered by a flush under the
/// installed gate; it stays queued for the holder.
#[tokio::test]
async fn a_standby_start_leaves_a_stored_chat_reply_undelivered() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    let session = ferryx_hub::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "C1",
        None::<String>,
        "U1",
    );
    let standby: ferryx_hub::holder::HolderGate = Arc::new(|| false);
    ferryx_hub::holder::scope(
        standby,
        ferryx_hub::chat::reply::chat_reply(&pool, &session, "queued", None),
    )
    .await
    .unwrap();
    assert_eq!(
        ferryx_hub::chat::reply::pending(&pool).await.unwrap().len(),
        1,
        "seeded"
    );
    let counting = CountingEffects::new();
    let (mut launch, control) = test_launch(pool.clone(), pane_config(), &counting);
    let effects = Arc::new(FlushingEffects::default());
    launch.effects = effects.clone();
    let transport = Arc::new(CountingChat::default());
    set_lease_gate(None);
    let (_published, published) = tokio::sync::watch::channel(0u64);

    let work = async {
        let followers = start_opened(
            launch,
            false,
            published,
            move || Some(()),
            move |(), _wanted: tokio::sync::watch::Sender<bool>, _carried| {
                let gate: Arc<dyn LeaseGate> =
                    Arc::new(StandbyOnThisThread(std::thread::current().id()));
                // As `spawn_lease_client`: the bound client is the hub crate's holder gate.
                install_holder_gate(Some(Arc::clone(&gate)));
                let (generation, _ended) = pending_generation();
                let task = generation.tasks.into_iter().next().unwrap();
                async move { (gate, task) }
            },
            None,
            |_running, _launch| {},
        )
        .await;
        for task in followers {
            task.abort();
        }
        // Even a flush that ran now would ask the installed gate and post nothing.
        DaemonEffects.flush_pending(&pool).await;
    };
    ferryx_hub::chat::reply::with_transport(transport.clone(), work).await;

    assert_eq!(
        effects.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the standby boot flushed nothing"
    );
    assert_eq!(
        transport.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing reached the chat transport"
    );
    assert_eq!(
        ferryx_hub::chat::reply::pending(&pool).await.unwrap().len(),
        1,
        "the reply stays queued"
    );
    assert!(control.ops().is_empty(), "nothing was sent");
    install_holder_gate(None);
    set_lease_gate(None);
}

/// The same start on the lease holder runs the boot generation through the effects.
#[tokio::test]
async fn a_holder_start_runs_the_generation() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(pool, HubConfig::default(), &effects);

    let (gate, (_, running)) = start_opened_with(launch, true).await;

    assert!(lease_gate()
        .is_some_and(|installed| Arc::ptr_eq(&installed, &gate) && installed.allows_hub()));
    assert!(
        running.lock().await.is_some(),
        "the holder starts a generation"
    );
    assert_eq!(effects.counts(), (1, 0, 1));
    set_lease_gate(None);
}

/// The control.sock / CLI / phone start path asks the installed lease, not a test-only one.
#[tokio::test]
async fn the_control_socket_start_is_refused_on_standby() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::mark_stopped(&pool).await.unwrap();
    let effects = CountingEffects::new();
    let (launch, control) = test_launch(pool.clone(), HubConfig::default(), &effects);
    let lease = Arc::new(FakeLease::new(false, false));
    set_lease_gate(Some(lease.clone() as Arc<dyn LeaseGate>));
    let running = tokio::sync::Mutex::new(None);

    let refused = start_generation(&running, &launch).await.unwrap_err();

    assert!(
        matches!(&refused, HubStartError::Standby { holder_label, .. } if holder_label.as_deref() == Some("Laptop B")),
        "{refused:?}"
    );
    assert_eq!(lease.acquires.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(effects.counts(), (0, 0, 0));
    assert!(control.ops().is_empty());
    assert!(running.lock().await.is_none());
    assert!(
        ferryx_hub::control::is_stopped(&pool).await.unwrap(),
        "a refused start writes nothing"
    );
    set_lease_gate(None);
}

/// Lease loss on the published hub: the generation the view shows is aborted and the pool
/// the view and the next generation use keeps hub_stopped=0; regaining runs one again.
/// Not cfg(unix): the stand-down must stop the hub on Windows too.
#[tokio::test]
async fn a_stand_down_leaves_the_published_hub_unstopped_and_regaining_starts_it() {
    // A lost lease forgets the checkpoint this process published.
    let _shared = HOSTED_TEST_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let config = HubConfig {
        database_path: Some(dir.path().join("hub.sqlite")),
        ..HubConfig::default()
    };
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(pool, config, &effects);
    let (generation, ended) = pending_generation();
    publish_hub(
        &launch,
        &Arc::new(tokio::sync::Mutex::new(Some(generation))),
    );
    let (hub, running) = supervisor_view().unwrap();
    ferryx_hub::control::clear_stopped(&hub.pool).await.unwrap();
    let (wanted, decisions) = tokio::sync::watch::channel(true);
    let follower = tokio::spawn(follow_lease(
        decisions,
        Arc::clone(&running),
        promote_generation,
    ));
    let limit = std::time::Duration::from_secs(10);

    wanted.send_replace(false);
    assert!(
        tokio::time::timeout(limit, ended)
            .await
            .expect("bounded")
            .is_err(),
        "the task was aborted"
    );
    assert!(running.lock().await.is_none());
    let (hub, _) = supervisor_view().unwrap();
    assert!(
        !ferryx_hub::control::is_stopped(&hub.pool).await.unwrap(),
        "the view's pool is not stopped"
    );
    let launch = supervisor_launch().unwrap();
    assert!(
        !ferryx_hub::control::is_stopped(&launch.hub.pool)
            .await
            .unwrap(),
        "the next generation's pool is not stopped"
    );
    assert_eq!(effects.counts(), (0, 0, 0));

    let mut spawned = effects.spawned.subscribe();
    wanted.send_replace(true);
    tokio::time::timeout(limit, spawned.wait_for(|spawned| *spawned == 1))
        .await
        .expect("bounded")
        .expect("spawned");
    assert!(
        running.lock().await.is_some(),
        "regaining the lease runs a generation again"
    );
    follower.abort();
}

/// After a promotion reopens the hub on a staged database, the supervisor's autonomy, its
/// undo and its standing rules act on the reopened hub, not the closed standby pool: the
/// pause flag reads as set by the owner (not "unreadable, so paused"), the rules list, and
/// an autonomous answer's undo reaches autonomy over the new hub's log.
#[tokio::test]
async fn after_a_promotion_autonomy_undo_and_rules_act_on_the_reopened_hub() {
    use ferryx_hub::supervisor::activity::SqliteActionLog;
    use ferryx_hub::supervisor::panel_contract::{
        ActionEntry, ActionKind, ActionLog, SessionRef, UndoHandle,
    };
    use ferryx_hub::supervisor::undo::UndoError;
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.sqlite");
    let local = ferryx_hub::storage::connect(&database).await.unwrap();
    let imported = ferryx_hub::storage::connect(&staged_database(&database).unwrap())
        .await
        .unwrap();
    // Stopped, so the promotion reopens the hub and runs no generation.
    ferryx_hub::control::mark_stopped(&imported).await.unwrap();
    ferryx_hub::storage::close_fully(&imported).await;
    let config = HubConfig {
        database_path: Some(database.clone()),
        ..HubConfig::default()
    };
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(local.clone(), config, &effects);
    let state = Arc::clone(launch.server.remote_state());
    panel_autonomy::install(&launch).await;
    publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));

    assert!(
        promote_generation().await.is_none(),
        "the imported hub is stopped"
    );

    assert!(
        local.is_closed(),
        "the standby's pool was closed for the swap"
    );
    let (hub, _) = supervisor_view().unwrap();
    assert!(!hub.pool.is_closed());
    let autonomy = panel_autonomy::installed().expect("autonomy over the reopened hub");
    assert!(
        !autonomy.gate().paused().await,
        "the pause flag is read from an open hub"
    );
    assert!(panel_autonomy::recovery().is_some());
    let rules = rule_store(&state).expect("the reopened hub's rules");
    assert_eq!(
        rules.list().await.unwrap().len(),
        4,
        "the default rules of the reopened hub"
    );
    let stored = SqliteActionLog::new(hub.pool.clone())
        .upsert_incident(ActionEntry {
            id: 0,
            incident_key: "answer-1".into(),
            session_ref: Some(SessionRef::new("local", "s-1")),
            kind: ActionKind::Answered,
            summary: "Answered npm".into(),
            basis: "you chose npm before".into(),
            evidence: Vec::new(),
            undo: Some(UndoHandle {
                kind: ferryx_hub::supervisor::autonomy::RESTORE_DECISION.into(),
                payload: json!({ "sessionRef": "local:s-1", "promptId": "p1", "screenRevision": "rev-1", "optionIndex": 0 }),
            }),
            live: false,
            created_at_ms: 10,
            updated_at_ms: 10,
        })
        .await
        .unwrap();
    // Autonomy over the reopened hub finds the entry; no answer of its own is on record, so
    // the screen moved on (STALE), not a storage failure on a closed pool.
    match undo_supervisor_action(&state, stored.id).await {
        Err(SupervisorControlError::Undo(UndoError::Stale(id))) => assert_eq!(id, stored.id),
        other => panic!("undo after a promotion answered {other:?}"),
    }
    hub.pool.close().await;
}

/// Promotion with a staged database: the hub reopens on it before the first generation,
/// which sees a goal that exists only in the imported database.
#[tokio::test]
async fn a_promotion_reopens_the_hub_on_the_staged_database_before_the_first_generation() {
    use ferryx_hub::goals::contract::RequirementSpec;
    use ferryx_hub::goals::GoalMode;
    use ferryx_hub::supervisor::{
        self as sv, AdmitRequest, ChannelProvider, ExecutionKind, ExecutionTarget,
    };
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.sqlite");
    let local = ferryx_hub::storage::connect(&database).await.unwrap();
    let imported = ferryx_hub::storage::connect(&staged_database(&database).unwrap())
        .await
        .unwrap();
    let owner = "slack:T1:U-owner";
    let (identity, project, _) = sv::provision_owner(
        &imported,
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
        source_message_id: "d-1".into(),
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
    let goal_id = sv::admit_request(
        &imported,
        &ferryx_hub::supervisor::SupervisorRuntime::new(),
        &request,
    )
    .await
    .unwrap()
    .receipt
    .goal_id;
    ferryx_hub::control::clear_stopped(&imported).await.unwrap();
    ferryx_hub::storage::close_fully(&imported).await;
    assert!(
        sv::goal_of(&local, &goal_id).await.unwrap().is_none(),
        "the goal is only in the import"
    );
    let config = HubConfig {
        database_path: Some(database.clone()),
        ..HubConfig::default()
    };
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(local.clone(), config, &effects);
    let running = Arc::new(tokio::sync::Mutex::new(None));
    publish_hub(&launch, &running);

    let generation = promote_generation().await;

    assert!(
        generation.is_some(),
        "the imported hub is not stopped, so a generation runs"
    );
    assert!(
        local.is_closed(),
        "the standby's pool was closed for the swap"
    );
    let first = effects
        .pools
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("one generation");
    assert!(
        sv::goal_of(&first, &goal_id).await.unwrap().is_some(),
        "the first generation sees the imported goal"
    );
    let (hub, view_running) = supervisor_view().unwrap();
    assert!(
        Arc::ptr_eq(&view_running, &running),
        "the running slot is kept"
    );
    assert!(
        sv::goal_of(&hub.pool, &goal_id).await.unwrap().is_some(),
        "the view shows the imported hub"
    );
    assert!(std::fs::read_dir(dir.path()).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("hub.sqlite.pre-move-")));
    hub.pool.close().await;
}

/// A relay published after the hub started binds the lease client (a standby stands the
/// generation down); a replaced relay rebinds it and the previous client ends. Runs on the
/// current-thread test runtime: `follow_relay` finishes each bind before the test resumes.
#[tokio::test]
async fn a_relay_published_later_binds_and_a_replaced_relay_rebinds_the_lease_client() {
    set_lease_gate(None);
    let (published_tx, published) = tokio::sync::watch::channel(0u64);
    let relay = Arc::new(std::sync::Mutex::new(None::<bool>));
    let (bound_tx, mut bound) = tokio::sync::mpsc::unbounded_channel::<bool>();
    let (ended_tx, mut ended) =
        tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Receiver<()>>();
    let (wanted, mut decisions) = tokio::sync::watch::channel(true);
    let current = Arc::clone(&relay);
    let follower = tokio::spawn(follow_relay(
        published,
        move || *current.lock().unwrap(),
        move |holder: bool, _carried| {
            let (task, alive) = {
                let (generation, alive) = pending_generation();
                (generation.tasks.into_iter().next().unwrap(), alive)
            };
            let _ = ended_tx.send(alive);
            let _ = bound_tx.send(holder);
            let gate: Arc<dyn LeaseGate> = Arc::new(FakeLease::new(holder, false));
            async move { (gate, task) }
        },
        None,
        wanted,
    ));
    let limit = std::time::Duration::from_secs(10);
    assert!(
        lease_gate().is_none(),
        "account-less, no relay yet: unleased"
    );

    *relay.lock().unwrap() = Some(false);
    published_tx.send_modify(|n| *n += 1);
    assert!(!tokio::time::timeout(limit, bound.recv())
        .await
        .expect("bounded")
        .unwrap());
    tokio::time::timeout(limit, decisions.changed())
        .await
        .expect("bounded")
        .unwrap();
    assert!(
        !*decisions.borrow_and_update(),
        "bound on standby: the generation stands down"
    );
    assert!(
        lease_gate().is_some_and(|gate| !gate.allows_hub()),
        "the hub is leased now"
    );
    let first = ended.recv().await.unwrap();

    *relay.lock().unwrap() = Some(true);
    published_tx.send_modify(|n| *n += 1);
    assert!(tokio::time::timeout(limit, bound.recv())
        .await
        .expect("bounded")
        .unwrap());
    assert!(
        tokio::time::timeout(limit, first)
            .await
            .expect("bounded")
            .is_err(),
        "the previous client ended"
    );
    assert!(
        lease_gate().is_some_and(|gate| gate.allows_hub()),
        "rebound to the new relay"
    );
    follower.abort();
    set_lease_gate(None);
}

/// An enrolled, capability-latched standby boots before its relay client is published: no
/// generation opens (no flush, no pane, no Slack), not after the boot wait either, and a
/// relay published after start whose client binds on standby keeps it that way.
#[tokio::test]
async fn a_latched_standby_never_opens_a_generation_before_or_after_its_relay_is_published() {
    use crate::daemon::supervisor_lease_role::LastRole;
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    let effects = CountingEffects::new();
    let (launch, control) = test_launch(pool, pane_config(), &effects);
    set_lease_gate(None);
    // No database work happens past this point on a standby, so paused time is safe.
    tokio::time::pause();
    let (published_tx, published) = tokio::sync::watch::channel(0u64);
    let relay = Arc::new(std::sync::Mutex::new(None::<bool>));
    let current = Arc::clone(&relay);
    let (bound_tx, mut bound) = tokio::sync::mpsc::unbounded_channel::<bool>();
    let served = Arc::new(std::sync::Mutex::new(
        None::<Arc<tokio::sync::Mutex<Option<Generation>>>>,
    ));
    let serves = Arc::clone(&served);
    let pending = Arc::new(PendingLease::new(
        &latched_lease(LastRole::Standby, 2),
        Box::new(|| false),
    ));

    let followers = start_opened(
        launch,
        false,
        published,
        move || *current.lock().unwrap(),
        move |holder: bool, _wanted: tokio::sync::watch::Sender<bool>, _carried| {
            let _ = bound_tx.send(holder);
            let gate: Arc<dyn LeaseGate> = Arc::new(FakeLease::new(holder, false));
            let (generation, _ended) = pending_generation();
            let task = generation.tasks.into_iter().next().unwrap();
            async move { (gate, task) }
        },
        Some(pending),
        move |running, _launch| *serves.lock().unwrap() = Some(running),
    )
    .await;
    let running = served
        .lock()
        .unwrap()
        .take()
        .expect("control.sock was served");

    assert!(
        lease_gate().is_some_and(|gate| !gate.allows_hub()),
        "standby, not unleased"
    );
    assert!(running.lock().await.is_none());
    tokio::time::sleep(crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER * 2).await;
    assert!(
        running.lock().await.is_none(),
        "the boot wait keeps a multi-machine standby off"
    );

    *relay.lock().unwrap() = Some(false);
    published_tx.send_modify(|n| *n += 1);
    let limit = std::time::Duration::from_secs(10);
    assert!(!tokio::time::timeout(limit, bound.recv())
        .await
        .expect("bounded")
        .unwrap());
    tokio::time::sleep(limit).await;

    assert!(
        lease_gate().is_some_and(|gate| !gate.allows_hub()),
        "the bound standby client is installed"
    );
    assert!(running.lock().await.is_none(), "no generation ever opened");
    assert_eq!(
        effects.counts(),
        (0, 0, 0),
        "no flush, no pane, no generation"
    );
    assert!(control.ops().is_empty(), "nothing was sent");
    for task in followers {
        task.abort();
    }
    install_holder_gate(None);
    set_lease_gate(None);
}

/// `start`'s boot path for an enrolled machine whose relay client is not published yet:
/// the boot facts make it hold a pending (standby) lease, so no generation opens before a
/// relay grants the lease. Without the pending lease it would boot unleased and run one.
#[tokio::test]
async fn an_enrolled_boot_without_a_relay_client_opens_no_generation_before_a_lease() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    let effects = CountingEffects::new();
    let (launch, control) = test_launch(pool, pane_config(), &effects);
    set_lease_gate(None);
    let (_published, published) = tokio::sync::watch::channel(0u64);
    let served = Arc::new(std::sync::Mutex::new(
        None::<Arc<tokio::sync::Mutex<Option<Generation>>>>,
    ));
    let serves = Arc::clone(&served);
    let binds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bound = Arc::clone(&binds);

    let followers = start_booted(
        launch,
        false,
        BootLeaseFacts {
            enrolled: true,
            persisted: None,
            hosted: HostedBot::Bot(Default::default()),
        },
        published,
        || None::<bool>,
        move |holder: bool, _wanted: tokio::sync::watch::Sender<bool>, _carried| {
            bound.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let gate: Arc<dyn LeaseGate> = Arc::new(FakeLease::new(holder, false));
            let (generation, _ended) = pending_generation();
            let task = generation.tasks.into_iter().next().unwrap();
            async move { (gate, task) }
        },
        move |running, _launch| *serves.lock().unwrap() = Some(running),
    )
    .await;
    for task in followers {
        task.abort();
    }
    let running = served
        .lock()
        .unwrap()
        .take()
        .expect("control.sock was served");

    assert_eq!(
        binds.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no relay client to bind"
    );
    assert!(
        lease_gate().is_some_and(|gate| !gate.allows_hub()),
        "a pending standby lease, not unleased"
    );
    assert!(
        running.lock().await.is_none(),
        "no generation before a lease"
    );
    assert_eq!(
        effects.counts(),
        (0, 0, 0),
        "no flush, no pane, no generation"
    );
    assert!(control.ops().is_empty(), "nothing was sent");
    install_holder_gate(None);
    set_lease_gate(None);
}

/// An account-less install (not enrolled, no persisted lease) still boots unleased.
#[tokio::test]
async fn only_an_enrolled_or_latched_boot_holds_a_pending_lease() {
    let remote = Arc::clone(DaemonServer::new().remote_state());
    let facts = |enrolled, persisted| BootLeaseFacts {
        enrolled,
        persisted,
        hosted: HostedBot::Bot(Default::default()),
    };
    assert!(boot_pending_lease(facts(false, None), Arc::clone(&remote)).is_none());
    assert!(boot_pending_lease(facts(true, None), Arc::clone(&remote)).is_some());
    let latched = latched_lease(crate::daemon::supervisor_lease_role::LastRole::Standby, 2);
    assert!(boot_pending_lease(facts(false, Some(latched)), remote).is_some());
}

/// The boot lease is the hosted bot's: a bot other than `default` is never unleased (it needs
/// an account and the relay), and a machine that hosts no bot, or cannot read which one, holds a
/// lease that never runs a generation, not even provisionally after the boot wait.
#[tokio::test]
async fn the_boot_lease_follows_the_one_hosted_bot() {
    let remote = Arc::clone(DaemonServer::new().remote_state());
    let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
    let facts = |enrolled, hosted| BootLeaseFacts {
        enrolled,
        persisted: None,
        hosted,
    };
    let enrolled_work = boot_pending_lease(
        facts(true, HostedBot::Bot(work.clone())),
        Arc::clone(&remote),
    )
    .expect("an enrolled host of work always waits for its lease");
    assert!(!enrolled_work.allows_hub());

    for (hosted, code) in [
        (
            HostedBot::Bot(work.clone()),
            crate::daemon::supervisor_lease_role::SUPERVISOR_ACCOUNT_REQUIRED,
        ),
        (HostedBot::Unhosted, SUPERVISOR_NOT_HOSTED),
        (
            HostedBot::Unreadable("SUPERVISORS_FILE_CORRUPT"),
            "SUPERVISORS_FILE_CORRUPT",
        ),
    ] {
        let pending = boot_pending_lease(facts(false, hosted.clone()), Arc::clone(&remote))
            .expect("never unleased");
        assert!(
            !pending.relay_unreachable(),
            "{hosted:?} never runs provisionally"
        );
        assert!(!pending.allows_hub());
        assert_eq!(pending.unavailable().map(|(code, _)| code), Some(code));
        assert!(!follows_holder(&facts(true, HostedBot::Unhosted)));
    }
    // A relay published later binds no client for a machine that hosts no bot.
    let (gate, task) = unleased_bot_gate(&HostedBot::Unhosted);
    assert!(!gate.allows_hub());
    assert_eq!(
        gate.unavailable().map(|(code, _)| code),
        Some(SUPERVISOR_NOT_HOSTED)
    );
    task.await.expect("nothing to run");
    install_holder_gate(None);
}

/// The boot wait applies the provisional rule: only a last holder of a single-machine
/// account starts the hub without a relay client; it starts nothing before the wait.
#[tokio::test(start_paused = true)]
async fn the_boot_wait_runs_the_hub_provisionally_only_for_a_last_single_machine_holder() {
    use crate::daemon::supervisor_lease_role::{LastRole, Role};
    for (persisted, provisional) in [
        (latched_lease(LastRole::Holder, 1), true),
        (latched_lease(LastRole::Holder, 2), false),
        (latched_lease(LastRole::Standby, 1), false),
        (
            crate::daemon::supervisor_lease_role::PersistedLease::default(),
            false,
        ),
    ] {
        let pending = Arc::new(PendingLease::new(&persisted, Box::new(|| false)));
        assert!(!pending.allows_hub(), "standby before the wait");
        let (wanted, decisions) = tokio::sync::watch::channel(false);
        let wait = tokio::spawn(provisional_after_boot_wait(Arc::clone(&pending), wanted));
        tokio::time::sleep(
            crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER
                - std::time::Duration::from_secs(1),
        )
        .await;
        assert!(!*decisions.borrow(), "nothing starts before the boot wait");
        wait.await.unwrap();
        assert_eq!(*decisions.borrow(), provisional, "{persisted:?}");
        assert_eq!(pending.allows_hub(), provisional);
        let role = if provisional {
            Role::Provisional
        } else {
            Role::standby_unknown()
        };
        assert_eq!(pending.current_role(), role);
    }
}

/// An enrolled machine whose gateway mode is not Relay has no lease client: it reports
/// standby with the RELAY_MODE_OFF reason, never an unleased holder.
#[test]
fn an_enrolled_machine_without_relay_mode_reports_why_the_lease_is_unavailable() {
    let off = PendingLease::new(&Default::default(), Box::new(|| true));
    let status = lease_status_with(
        Some(&off as &dyn LeaseGate),
        crate::supervisor_checkpoint::CheckpointState::default().status(0),
    );
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(wire["role"], "standby");
    assert_eq!(wire["leaseUnavailable"]["code"], LEASE_RELAY_MODE_OFF);
    assert_eq!(wire["leaseUnavailable"]["message"], "relay mode off");

    let restoring = PendingLease::new(&Default::default(), Box::new(|| false));
    let status = lease_status_with(
        Some(&restoring as &dyn LeaseGate),
        crate::supervisor_checkpoint::CheckpointState::default().status(0),
    );
    assert!(
        status.lease_unavailable.is_none(),
        "relay mode on: the client is being restored"
    );
    assert_eq!(status.role, ferryx_hub::control::LeaseRole::Standby);
}

/// Relay mode on, but the boot wait passed without a relay client (the gateway could not
/// bind): the lease is reported unavailable instead of a silent standby with no holder.
#[test]
fn a_pending_lease_past_the_boot_wait_reports_the_missing_relay_client() {
    let pending = PendingLease::new(&Default::default(), Box::new(|| false));
    assert!(!pending.relay_unreachable(), "no provisional rule applies");
    let status = lease_status_with(
        Some(&pending as &dyn LeaseGate),
        crate::supervisor_checkpoint::CheckpointState::default().status(0),
    );
    assert_eq!(status.role, ferryx_hub::control::LeaseRole::Standby);
    let block = status
        .lease_unavailable
        .expect("a missing relay client is reported");
    assert_eq!(block.code, LEASE_RELAY_CLIENT_MISSING);

    // Relay mode off still names the configuration, not the missing client.
    let off = PendingLease::new(&Default::default(), Box::new(|| true));
    off.relay_unreachable();
    let status = lease_status_with(
        Some(&off as &dyn LeaseGate),
        crate::supervisor_checkpoint::CheckpointState::default().status(0),
    );
    assert_eq!(status.lease_unavailable.unwrap().code, LEASE_RELAY_MODE_OFF);
}

/// A replaced relay rebinds the lease client with the live grant of the replaced one, and
/// the holder's generation is not stood down by the replacement.
#[tokio::test]
async fn a_rebind_carries_the_live_grant_and_keeps_the_holder_running() {
    set_lease_gate(None);
    let grant = crate::daemon::supervisor_lease_client::LiveGrant {
        fence: 7,
        deadline: std::time::SystemTime::now() + std::time::Duration::from_secs(60),
    };
    let (published_tx, published) = tokio::sync::watch::channel(0u64);
    let (carried_tx, mut carried) = tokio::sync::mpsc::unbounded_channel::<
        Option<crate::daemon::supervisor_lease_client::LiveGrant>,
    >();
    let (wanted, decisions) = tokio::sync::watch::channel(true);
    let first: Arc<dyn LeaseGate> = Arc::new(Granted(grant));
    let (generation, first_alive) = pending_generation();
    let first_task = generation.tasks.into_iter().next().unwrap();
    let follower = tokio::spawn(follow_relay(
        published,
        || Some(()),
        move |(), resumed| {
            let _ = carried_tx.send(resumed);
            // As the real client: holder on the carried grant from the start.
            let gate: Arc<dyn LeaseGate> = match resumed {
                Some(grant) => Arc::new(Granted(grant)),
                None => Arc::new(FakeLease::new(false, false)),
            };
            let (generation, _alive) = pending_generation();
            let task = generation.tasks.into_iter().next().unwrap();
            async move { (gate, task) }
        },
        Some((first, first_task)),
        wanted,
    ));
    let limit = std::time::Duration::from_secs(10);

    published_tx.send_modify(|n| *n += 1);
    let resumed = tokio::time::timeout(limit, carried.recv())
        .await
        .expect("bounded")
        .unwrap();

    assert_eq!(
        resumed,
        Some(grant),
        "the replaced client's grant was carried"
    );
    assert!(
        tokio::time::timeout(limit, first_alive)
            .await
            .expect("bounded")
            .is_err(),
        "the previous client ended"
    );
    assert!(lease_gate().is_some_and(|gate| gate.allows_hub() && gate.live_grant() == Some(grant)));
    assert!(
        *decisions.borrow(),
        "the holder generation was not stood down"
    );
    follower.abort();
    set_lease_gate(None);
}

/// The desktop's Turn on where there is no control socket (Windows): `SupervisorHubStart`
/// over the daemon wire starts the stopped hub in process for the owner's own process, and
/// a second start reports it already ran. Starting clears the owner's Stop, so a connection
/// whose process is not identified (a pane could be behind it) is refused and the hub stays
/// stopped.
#[tokio::test]
async fn the_daemon_wire_hub_start_starts_the_stopped_hub_for_the_owner_only() {
    use crate::daemon::supervisor_peer::PeerOrigin;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    set_lease_gate(None);
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::mark_stopped(&pool).await.unwrap();
    let effects = CountingEffects::new();
    let server = Arc::new(DaemonServer::new());
    let (mut launch, _) = test_launch(pool.clone(), HubConfig::default(), &effects);
    launch.server = Arc::clone(&server) as Arc<dyn HubDaemonHost>;
    let running = Arc::new(tokio::sync::Mutex::new(None));
    publish_hub(&launch, &running);
    let exchange = |origin: Option<PeerOrigin>| {
        let server = Arc::clone(&server);
        async move {
            let (client, server_side) = tokio::io::duplex(64 * 1024);
            let serving = tokio::spawn({
                let server = Arc::clone(&server);
                async move {
                    match origin {
                        Some(origin) => server.handle_client_with_origin(server_side, origin).await,
                        None => server.handle_client(server_side).await,
                    }
                }
            });
            let mut frame = json!({"type": "supervisorHubStart"});
            if let Some(token) = server.transport_token() {
                frame["token"] = json!(token);
            }
            let (read_half, mut write_half) = tokio::io::split(client);
            write_half
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            tokio::io::BufReader::new(read_half)
                .read_line(&mut line)
                .await
                .unwrap();
            serving.abort();
            serde_json::from_str::<DaemonResponse>(line.trim()).unwrap()
        }
    };

    match exchange(None).await {
        DaemonResponse::Error { code, .. } => assert_eq!(code.as_deref(), Some("FORBIDDEN")),
        other => panic!("an unidentified peer's start answered {other:?}"),
    }
    assert_eq!(effects.counts().2, 0, "a refused start runs nothing");
    assert!(
        ferryx_hub::control::is_stopped(&pool).await.unwrap(),
        "the owner's stop stands"
    );

    let owner = own_process_origin().await;
    assert!(matches!(owner, PeerOrigin::Process(_)), "{owner:?}");
    match exchange(Some(owner)).await {
        DaemonResponse::SupervisorControlOk { result } => {
            assert_eq!(result, json!({"started": true}))
        }
        other => panic!("the owner's first start answered {other:?}"),
    }
    assert_eq!(effects.counts().2, 1, "one generation runs");
    assert!(running.lock().await.is_some());
    assert!(
        !ferryx_hub::control::is_stopped(&pool).await.unwrap(),
        "the owner's stop is cleared"
    );
    match exchange(Some(owner)).await {
        DaemonResponse::SupervisorControlOk { result } => {
            assert_eq!(result, json!({"started": false}))
        }
        other => panic!("the owner's second start answered {other:?}"),
    }
    assert_eq!(
        effects.counts().2,
        1,
        "an already running hub is not started again"
    );
}

/// A hub at `dir` with its own database and, staged beside it, one another machine wrote.
pub(super) async fn hub_with_staged_state(
    dir: &std::path::Path,
    effects: &Arc<CountingEffects>,
) -> HubLaunch {
    let database = dir.join("hub.sqlite");
    let local = ferryx_hub::storage::connect(&database).await.unwrap();
    let staged = ferryx_hub::storage::connect(&staged_database(&database).unwrap())
        .await
        .unwrap();
    ferryx_hub::control::clear_stopped(&staged).await.unwrap();
    ferryx_hub::storage::close_fully(&staged).await;
    let config = HubConfig {
        database_path: Some(database),
        ..HubConfig::default()
    };
    test_launch(local, config, effects).0
}

/// Boot and `hub start` run on the state a takeover staged, as a promotion does.
#[tokio::test]
async fn every_start_of_a_generation_takes_the_staged_state_over() {
    for boot in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let effects = CountingEffects::new();
        let launch = hub_with_staged_state(dir.path(), &effects).await;
        let running = if boot {
            let holder = FakeLease::new(true, false);
            boot_hub(&launch, false, Some(&holder as &dyn LeaseGate)).await
        } else {
            let running = Arc::new(tokio::sync::Mutex::new(None));
            publish_hub(&launch, &running);
            assert!(start_generation(&running, &launch).await.unwrap());
            running
        };
        assert!(running.lock().await.is_some(), "boot {boot}");
        assert!(launch.hub.pool.is_closed(), "boot {boot}: the older state");
        let ran_on = effects.pools.lock().unwrap().clone();
        assert_eq!(ran_on.len(), 1, "boot {boot}");
        assert!(!ran_on[0].is_closed(), "boot {boot}: the staged state");
        assert!(!staged_database(&dir.path().join("hub.sqlite"))
            .unwrap()
            .exists());
    }
}

/// A grant that names a state to import reaches a hub that started before it: that generation
/// ends and the next one starts through the import.
#[tokio::test]
async fn a_grant_with_a_state_to_import_replaces_a_generation_started_before_it() {
    let state = crate::supervisor_checkpoint::shared();
    let (older, ended) = pending_generation();
    let running = Arc::new(tokio::sync::Mutex::new(Some(older)));
    let (wanted, decisions) = tokio::sync::watch::channel(false);
    let (promoted_tx, mut promoted) = tokio::sync::mpsc::unbounded_channel();
    let follower = tokio::spawn(follow_lease(decisions, Arc::clone(&running), move || {
        let _ = promoted_tx.send(
            crate::supervisor_checkpoint::shared()
                .pending_import()
                .map(|(id, _)| id),
        );
        async { None }
    }));
    state.set_local(Some(crate::supervisor_checkpoint::StoredCheckpoint {
        id: "recorded".into(),
        at: 1,
        pulled: true,
    }));
    state.note_granted(Some("recorded"), false, Some(1));
    wanted.send_replace(true);

    let limit = std::time::Duration::from_secs(10);
    let imported = tokio::time::timeout(limit, promoted.recv())
        .await
        .expect("bounded");
    assert_eq!(imported, Some(Some("recorded".to_owned())));
    assert!(tokio::time::timeout(limit, ended)
        .await
        .expect("bounded")
        .is_err());
    follower.abort();
}

/// A staged database that cannot be opened leaves this holder without a hub, and says so.
#[tokio::test]
async fn a_staged_state_that_does_not_open_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.sqlite");
    let local = ferryx_hub::storage::connect(&database).await.unwrap();
    std::fs::write(staged_database(&database).unwrap(), "no database").unwrap();
    let config = HubConfig {
        database_path: Some(database),
        ..HubConfig::default()
    };
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(local, config, &effects);
    publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));

    assert!(promote_generation().await.is_none());
    let problem = crate::supervisor_checkpoint::shared().takeover_problem();
    assert_eq!(
        problem.map(|problem| problem.code).as_deref(),
        Some("SUPERVISOR_HUB_NOT_STARTED")
    );
    let holder = FakeLease::new(true, false);
    let status = lease_status(Some(&holder as &dyn LeaseGate));
    assert!(status.takeover_problem.is_some(), "the status names it");
    assert_eq!(effects.counts().2, 0);
}
