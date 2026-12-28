use super::*;

/// A holder move (B -> C) pairs this standby to the new holder at once, not on the next
/// 300 s pull; a role naming the same holder again does not pair again.
#[tokio::test(start_paused = true)]
async fn a_newly_named_holder_is_paired_at_once_and_an_unchanged_one_is_not_repaired() {
    use holder_link::tests::{FakeAccount, FakeHosts};
    let limit = std::time::Duration::from_secs(1);
    let link = Arc::new(holder_link::HolderLink::new());
    let hosts = Arc::new(FakeHosts::default());
    let account = Arc::new(FakeAccount {
        session: true,
        grants: parking_lot::Mutex::new(Vec::new()),
    });
    let (paired_tx, mut paired) = tokio::sync::mpsc::unbounded_channel();
    let (roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
    let follower = {
        let (link, hosts, account) = (Arc::clone(&link), Arc::clone(&hosts), Arc::clone(&account));
        tokio::spawn(async move {
            let pairing_link = Arc::clone(&link);
            follow_holder_pairing_with(roles, "mach-a".into(), &link, move |holder| {
                let (link, hosts, account) = (
                    Arc::clone(&pairing_link),
                    Arc::clone(&hosts),
                    Arc::clone(&account),
                );
                let paired_tx = paired_tx.clone();
                async move {
                    let host = link
                        .holder_host(&holder, hosts.as_ref(), account.as_ref())
                        .await;
                    let _ = paired_tx.send((holder.machine_id, host.is_some()));
                }
            })
            .await;
        })
    };

    let first = tokio::time::timeout(limit, paired.recv())
        .await
        .expect("paired at once")
        .unwrap();
    assert_eq!(first, (Some("mach-b".to_owned()), true));

    // The same holder under a renewed fence: no second pairing, even well past the backoff.
    roles_tx.send_replace(crate::daemon::supervisor_lease_role::Role::Standby {
        holder_machine_id: Some("mach-b".into()),
        holder_label: None,
        fence: Some(2),
    });
    tokio::time::sleep(holder_link::PAIRING_RETRY * 2).await;
    assert!(
        paired.try_recv().is_err(),
        "an unchanged holder was paired again"
    );

    let moved = tokio::time::Instant::now();
    roles_tx.send_replace(standby_under("mach-c"));
    let second = tokio::time::timeout(limit, paired.recv())
        .await
        .expect("paired without the 300 s pull")
        .unwrap();
    assert_eq!(second, (Some("mach-c".to_owned()), true));
    assert!(moved.elapsed() < limit);
    assert_eq!(
        *account.grants.lock(),
        vec!["mach-b".to_owned(), "mach-c".to_owned()]
    );
    assert_eq!(link.pairing_state(), "paired");

    drop(roles_tx);
    tokio::time::timeout(limit, follower)
        .await
        .expect("ends with the role stream")
        .unwrap();
}

/// Q6: a standby whose holder has no checkpoint yet pulls again soon (the old code pulled
/// once) and stops as soon as the holder's supervisor identity is known.
#[tokio::test(start_paused = true)]
async fn the_first_standby_pull_retries_until_the_holder_identity_is_known() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (_roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
    let pulls = Arc::new(AtomicUsize::new(0));
    let (pulled, known_after) = (Arc::clone(&pulls), Arc::clone(&pulls));
    let started = tokio::time::Instant::now();

    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        pull_until_holder_checkpoint(
            roles,
            "mach-a".into(),
            FIRST_PUBLISH_RETRY,
            crate::supervisor_checkpoint::PUBLISH_EVERY,
            move || {
                pulled.fetch_add(1, Ordering::SeqCst);
                std::future::ready(false)
            },
            move || {
                let known =
                    (known_after.load(Ordering::SeqCst) >= 3).then(|| "sv-holder".to_owned());
                async move { known }
            },
        ),
    )
    .await
    .expect("the loop returns once the identity is known");

    assert_eq!(
        pulls.load(Ordering::SeqCst),
        3,
        "pulled until the identity was known, then stopped"
    );
    assert_eq!(
        started.elapsed(),
        FIRST_PUBLISH_RETRY * 3,
        "after 5 s, then 10 s"
    );
}

/// Run m: a stored holder checkpoint that names no identity (a young holder's first one,
/// published before its supervisor was set up) does not end the retry; it ends once the
/// holder's identity is known.
#[tokio::test(start_paused = true)]
async fn the_first_standby_pull_keeps_pulling_past_a_checkpoint_without_identity() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (_roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
    let pulls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&pulls);
    let (pull, mut pulled) = scripted_pulls(move |count| {
        counted.store(count, Ordering::SeqCst);
        true
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(120),
        pull_until_holder_checkpoint(
            roles,
            "mach-a".into(),
            FIRST_PUBLISH_RETRY,
            crate::supervisor_checkpoint::PUBLISH_EVERY,
            pull,
            move || {
                let known = (pulls.load(Ordering::SeqCst) >= 4).then(|| "sv-holder".to_owned());
                async move { known }
            },
        ),
    )
    .await
    .expect("the loop returns once the identity is known");
    assert_eq!(
        drained(&mut pulled).len(),
        4,
        "stored checkpoints without identity kept it pulling"
    );
}

/// Run m: a hold whose checkpoints name no supervisor identity yet publishes again after
/// 5 s, then backs off to the publish interval instead of exporting every 5 s forever.
#[test]
fn the_first_publish_retry_backs_off_to_the_publish_interval() {
    let every = crate::supervisor_checkpoint::PUBLISH_EVERY;
    let retries: Vec<_> = (0..8)
        .map(|failed| first_publish_retry(failed, every))
        .collect();
    let secs: Vec<u64> = retries.iter().map(std::time::Duration::as_secs).collect();
    assert_eq!(secs[..6], [5, 5, 10, 20, 40, 80]);
    assert!(retries.iter().all(|retry| *retry <= every), "{retries:?}");
    assert_eq!(first_publish_retry(40, every), every);
    assert_eq!(first_publish_retry(u32::MAX, every), every);
}

/// F2: a holder that never publishes (or whose pulls keep failing) is pulled with a backoff
/// capped at the publish interval, not every 5 s: 17 pulls in an hour instead of 720.
#[tokio::test(start_paused = true)]
async fn the_first_standby_pull_backs_off_to_the_publish_interval() {
    let every = crate::supervisor_checkpoint::PUBLISH_EVERY;
    let (_roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
    let (pull, mut pulled) = scripted_pulls(|_| false);
    let retry = tokio::spawn(pull_until_holder_checkpoint(
        roles,
        "mach-a".into(),
        FIRST_PUBLISH_RETRY,
        every,
        pull,
        || async { None::<String> },
    ));
    // Paused clock: the runtime jumps straight through the loop's timers.
    tokio::time::sleep(std::time::Duration::from_secs(60 * 60)).await;
    retry.abort();

    let pulls = drained(&mut pulled);
    assert!(pulls.len() <= 17, "{} pulls in an hour", pulls.len());
    let gaps: Vec<_> = pulls.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(gaps.first(), Some(&FIRST_PUBLISH_RETRY));
    assert!(gaps.iter().all(|gap| *gap <= every), "{gaps:?}");
    assert_eq!(
        gaps.last(),
        Some(&every),
        "capped at the publish interval: {gaps:?}"
    );
}

/// Q6: the retry pauses while this machine is not standby under another holder and pulls
/// again when it is (the old code pulled once and returned for good).
#[tokio::test(start_paused = true)]
async fn the_first_standby_pull_pauses_off_standby_and_resumes_under_a_new_holder() {
    let limit = std::time::Duration::from_secs(60);
    let (roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
    let (pull, mut pulled) = scripted_pulls(|_| false);
    let retry = tokio::spawn(pull_until_holder_checkpoint(
        roles,
        "mach-a".into(),
        FIRST_PUBLISH_RETRY,
        crate::supervisor_checkpoint::PUBLISH_EVERY,
        pull,
        || async { None::<String> },
    ));
    for _ in 0..2 {
        tokio::time::timeout(limit, pulled.recv())
            .await
            .expect("pulled again soon")
            .unwrap();
    }

    roles_tx.send_replace(crate::daemon::supervisor_lease_role::Role::Holder { fence: 2 });
    tokio::time::sleep(crate::supervisor_checkpoint::PUBLISH_EVERY * 2).await;
    assert!(
        pulled.try_recv().is_err(),
        "no pull while this machine holds the lease"
    );

    roles_tx.send_replace(standby_under("mach-c"));
    tokio::time::timeout(limit, pulled.recv())
        .await
        .expect("pulled under the new holder")
        .unwrap();
    tokio::time::timeout(limit, pulled.recv())
        .await
        .expect("on the short retry again")
        .unwrap();

    drop(roles_tx);
    tokio::time::timeout(crate::supervisor_checkpoint::PUBLISH_EVERY, retry)
        .await
        .expect("the loop ends with the role stream")
        .unwrap();
}

/// Plan todo 9 wiring: the lease a committed predecessor recorded reaches the successor's
/// lease client config exactly once; a later client (a hub restart) acquires normally.
#[test]
fn the_lease_client_config_carries_the_lease_handed_over_at_commit() {
    use crate::daemon::handover_transaction::{
        HandoverState, HandoverTransaction, SupervisorLeaseTransfer,
    };
    let root = tempfile::tempdir().unwrap();
    let legacy = root.path().join("legacy.sock");
    let identity = legacy.to_string_lossy().into_owned();
    let lease = SupervisorLeaseTransfer {
        machine_id: "rec-a".into(),
        fence: 7,
        deadline_unix_ms: 1_800_000_105_000,
        supervisor_id: "default".into(),
    };
    let mut record = HandoverTransaction::new_simple(&identity, &identity, 1, 0, 0, 0, &identity);
    record.state = HandoverState::Retired;
    record.supervisor_lease = Some(lease.clone());
    std::fs::write(
        legacy.with_extension("transaction"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();

    let successor = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    successor
        .handover_manager
        .adopt_recorded_supervisor_lease(&legacy);
    let config = lease_client_config(
        "rec-a".to_owned(),
        Some("acct".to_owned()),
        Default::default(),
        &successor,
    );
    assert_eq!(config.handed_over, Some(lease));
    assert_eq!(
        (config.machine_id.as_str(), config.account.as_deref()),
        ("rec-a", Some("acct"))
    );
    let again = lease_client_config(
        "rec-a".to_owned(),
        Some("acct".to_owned()),
        Default::default(),
        &successor,
    );
    assert_eq!(again.handed_over, None, "handed over once");
}

/// Paired machine hosts the relay did not list are named by label, and a shortfall the
/// paired hosts cannot name is counted; an older relay (no list) names nobody.
#[test]
fn machines_without_lease_names_paired_hosts_the_relay_did_not_list() {
    use crate::daemon::supervisor_lease_client::LeasePeers;
    let mut desk = paired_host("mach-c");
    desk.display_label = "Desk".into();
    let hosts = [paired_host("mach-a"), desk.clone()];
    let peers = |speaking: &[&str], count| LeasePeers {
        capable: vec!["me".into()],
        speaking: Some(speaking.iter().map(|id| (*id).to_owned()).collect()),
        account_machine_count: Some(count),
    };
    let per_bot_only = LeasePeers {
        speaking: None,
        ..peers(&[], 3)
    };
    assert!(
        machines_without_lease(Some(&per_bot_only), &hosts).is_empty(),
        "a relay that lists machines only per bot cannot be compared with the account"
    );

    assert!(
        machines_without_lease(None, &hosts).is_empty(),
        "an older relay names nobody"
    );
    assert!(
        machines_without_lease(Some(&peers(&["me", "mach-a", "mach-c"], 3)), &hosts).is_empty()
    );
    assert_eq!(
        machines_without_lease(Some(&peers(&["me", "mach-a"], 3)), &hosts),
        ["Desk"]
    );
    assert_eq!(
        machines_without_lease(Some(&peers(&["me"], 4)), &hosts),
        ["Laptop A", "Desk", "1 unpaired machine"]
    );
    assert_eq!(
        machines_without_lease(Some(&peers(&["me"], 3)), &[]),
        ["2 unpaired machines"]
    );

    let mut offline_desk = paired_host("mach-off");
    offline_desk.display_label = "Offline Desk".into();
    offline_desk.online = false;
    assert!(
        machines_without_lease(
            Some(&peers(&["me", "mach-a", "mach-c"], 4)),
            &[paired_host("mach-a"), desk, offline_desk]
        )
        .is_empty(),
        "an offline paired host runs no competing supervisor and is not an unpaired machine"
    );
}

/// A forwarding standby is the holder's paired host `<origin>/host/<machine>`, the key the
/// holder bound its panes under, never its bare machine id; an unpaired machine maps to none.
#[test]
fn a_forwarding_standby_maps_to_the_holders_paired_host_key() {
    let hosts = [paired_host("mach-a"), paired_host("mach-c")];
    assert_eq!(
        observer_host(&hosts, "mach-a").as_deref(),
        Some("https://relay.test/host/mach-a")
    );
    assert_eq!(observer_host(&hosts, "mach-z"), None);
}

/// The observe entry point the HTTP route calls attributes an observation to the calling
/// device's machine, mapped to the paired host key this holder bound its panes under: never
/// the holder's own (`local`) lane with the same pane id, never the bare machine id. A
/// device naming no machine, or a machine this holder has not paired, writes nothing.
#[tokio::test]
async fn an_observation_is_attributed_to_the_calling_devices_paired_host() {
    set_lease_gate(None);
    let pool = lane_pool().await;
    let hosts = [paired_host("mach-a"), paired_host("mach-c")];
    let host_a = observer_host(&hosts, "mach-a").unwrap();
    ferryx_hub::lanes::state::insert_lane(
        &pool,
        "remote-ledger",
        "Remote",
        "lead",
        "/tmp",
        "file marker",
    )
    .await
    .unwrap();
    ferryx_hub::lanes::state::set_pane(&pool, "remote-ledger", "pane-1")
        .await
        .unwrap();
    ferryx_hub::lanes::state::set_host(&pool, "remote-ledger", &host_a)
        .await
        .unwrap();
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(pool.clone(), HubConfig::default(), &effects);
    publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));
    let op = AgentControlOp::Send {
        session_id: "pane-1".into(),
        text: "please also fix the docs".into(),
        request_id: Some("lane-ledger-owner-msg9".into()),
        expected_conversation_id: None,
    };
    let observation = json!({"kind": "agentControlInput", "op": op});
    let remote_rows = || {
        let pool = pool.clone();
        async move {
            ferryx_hub::goals::turns::turns_of(&pool, "remote-ledger")
                .await
                .unwrap()
                .len()
        }
    };

    let machine = |id| Observer {
        account_machine: Some(id),
        ..Observer::default()
    };
    let applied = apply_observation(machine("mach-a"), &hosts, observation.clone())
        .await
        .unwrap();
    assert_eq!(
        applied["hostId"],
        host_a.as_str(),
        "attributed to the caller's paired host"
    );
    assert_eq!(applied["recorded"], true);
    assert_eq!(remote_rows().await, 1, "the caller's lane got the turn");
    assert!(
        turn_rows(&pool).await.is_empty(),
        "the holder's own pane-1 lane did not"
    );

    let anonymous = apply_observation(Observer::default(), &hosts, observation.clone())
        .await
        .unwrap_err();
    assert_eq!(anonymous.code, "FORBIDDEN");
    let unpaired = apply_observation(machine("mach-z"), &hosts, observation)
        .await
        .unwrap_err();
    assert_eq!(unpaired.code, "NOT_FOUND");
    assert_eq!(remote_rows().await, 1);
    assert!(turn_rows(&pool).await.is_empty());
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
}

/// A standby pairs itself to the holder through their account, which need not have paired it:
/// its line for the owner is taken all the same and posted before the answer, once when the answer
/// was lost and it is offered again. A device the account does not vouch for is no standby.
#[tokio::test]
async fn an_owner_notice_is_taken_from_a_standby_this_holder_never_paired() {
    set_lease_gate(None);
    let pool = lane_pool().await;
    let (launch, _) = test_launch(pool.clone(), HubConfig::default(), &CountingEffects::new());
    publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));
    // The configuration names no owner: his chat is the one he last wrote from.
    let owner = ferryx_hub::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "U1",
        None::<String>,
        "U1",
    );
    ferryx_hub::chat::reply::note_owner_address(&pool, &owner.storage_key())
        .await
        .unwrap();
    let notice = json!({"kind": "ownerNotice", "key": "fence:omo:m-z:1", "text": "omo is fenced"});

    let device = Observer {
        installation: Some("mach-z"),
        ..Observer::default()
    };
    let refused = apply_observation(device, &[], notice.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.code, "NOT_FOUND");
    let standby = Observer {
        account_machine: Some("mach-z"),
        ..Observer::default()
    };
    let transport = Arc::new(CountingChat::default());
    for _ in 0..2 {
        let answer = apply_observation(standby, &[], notice.clone());
        let answer = ferryx_hub::chat::reply::with_transport(transport.clone(), answer);
        let as_holder: ferryx_hub::holder::HolderGate = Arc::new(|| true);
        let answer = ferryx_hub::holder::scope(as_holder, answer).await.unwrap();
        assert_eq!(answer, json!({"ok": true, "delivered": true}));
    }
    assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    // So "resume" said here is taken as the owner's command.
    assert!(ferryx_hub::spend_guard::harness_fenced(&pool)
        .await
        .unwrap());
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
}

/// A stop said on the former holder is taken from it as a standby, and the snapshot a standby reads
/// carries the holder's last decision.
#[tokio::test]
async fn the_owners_stop_is_taken_from_a_standby_and_shown_to_the_others() {
    use ferryx_hub::supervisor::owner_commands::{is_stopped, stop_all, stop_state};
    set_lease_gate(None);
    let former = ferryx_hub::storage::memory().await.unwrap();
    stop_all(&former).await.unwrap();
    let said = stop_state(&former).await.unwrap();
    let pool = lane_pool().await;
    let (launch, _) = test_launch(pool.clone(), HubConfig::default(), &CountingEffects::new());
    publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));
    let server = DaemonServer::new();
    let before = supervisor_snapshot(server.remote_state()).await;
    assert_eq!(before["ownerStop"]["stops"], json!({}));

    let mut observation = json!(said);
    observation["kind"] = json!(holder_events::OWNER_DECISION);
    let standby = Observer {
        account_machine: Some("mach-z"),
        ..Observer::default()
    };
    let answer = apply_observation(standby, &[], observation).await.unwrap();
    assert_eq!(answer, json!({"ok": true}));
    assert!(is_stopped(&pool).await.unwrap());
    let after = supervisor_snapshot(server.remote_state()).await;
    assert_eq!(after["ownerStop"], json!(said));
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
}

/// A holder on a release that says nothing of the owner's stop cannot lift the one said here: the
/// lease status names the computer to update while that keeps this standby's jobs stopped.
#[tokio::test]
async fn a_stop_an_older_holder_cannot_lift_names_the_computer_to_update() {
    use holder_link::tests::{holder, host, FakeAccount, FakeHosts};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.sqlite");
    let pool = ferryx_hub::storage::connect(&path).await.unwrap();
    // Owned with and without a machine id, whichever this process has now.
    for (id, machine) in [("unpinned", None), ("pinned", Some("mach-a"))] {
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json, machine_id)
                 VALUES(?1, 'every 1h', '{}', 1, '2026-11-01T10:00:00Z', '[]', ?2)",
                rusqlite::params![id, machine],
            )
            .unwrap();
    }
    set_lease_gate(Some(
        Arc::new(FakeLease::new(false, false)) as Arc<dyn LeaseGate>
    ));
    let link = holder_link::HolderLink::new();
    let hosts = FakeHosts::default();
    hosts.hosts.lock().push(host(
        "mach-b",
        crate::paired_host::inventory::AuthStatus::Paired,
    ));
    let account = FakeAccount {
        session: false,
        grants: parking_lot::Mutex::new(Vec::new()),
    };
    let holder = holder();
    let route = holder_forward::HolderRoute {
        link: &link,
        holder: &holder,
        hosts: &hosts,
        account: &account,
    };
    let reads = async |snapshot: Value| {
        hosts.replies.lock().push_back(Ok(snapshot));
        let agreed = holder_events::agree_on_owner_stop(&pool, &route, || true).await;
        (agreed.is_ok(), live_lease(Some(&pool)).await.jobs_stopped)
    };
    let older = json!({ "hub": { "available": true } });
    let nothing_stopped = reads(older.clone()).await;
    assert_eq!(nothing_stopped, (true, None));
    ferryx_hub::supervisor::owner_commands::stop_all(&pool)
        .await
        .unwrap();
    // A holder whose hub is closed says nothing either, whatever its release: it is asked again.
    let closed = json!({ "hub": { "available": false } });
    assert_eq!(reads(closed).await, (false, None));
    let told = reads(older).await.1.expect("the owner is told");
    assert!(told.contains("Laptop B"), "{told}");
    let updated = json!({"known": {}, "stops": {}});
    assert_eq!(reads(json!({ "ownerStop": updated })).await, (true, None));
    let handed = hosts.sent.lock().last().unwrap().1.clone();
    assert_eq!(handed["kind"], holder_events::OWNER_DECISION);
    set_lease_gate(None);
}

/// Pane ids are only unique per machine: a standby's keystrokes and relayed input land on
/// the lane bound to that pane on the standby's paired host, never on the holder's own lane
/// with the same pane id, and a pane of another host records nothing.
#[tokio::test]
async fn forwarded_keystrokes_and_input_match_the_lane_of_the_senders_host() {
    let pool = lane_pool().await;
    let host_a = observer_host(&[paired_host("mach-a")], "mach-a").unwrap();
    ferryx_hub::lanes::state::insert_lane(
        &pool,
        "remote-ledger",
        "Remote",
        "lead",
        "/tmp",
        "file marker",
    )
    .await
    .unwrap();
    ferryx_hub::lanes::state::set_pane(&pool, "remote-ledger", "pane-1")
        .await
        .unwrap();
    ferryx_hub::lanes::state::set_host(&pool, "remote-ledger", &host_a)
        .await
        .unwrap();
    let remote_rows = || {
        let pool = pool.clone();
        async move {
            ferryx_hub::goals::turns::turns_of(&pool, "remote-ledger")
                .await
                .unwrap()
                .len()
        }
    };

    let applied = apply_observation_to(
        &pool,
        &host_a,
        json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 7_000_000_u64}),
    )
    .await
    .unwrap();
    assert_eq!(applied["recorded"], true);
    assert_eq!(remote_rows().await, 1, "the sender's lane got the note");
    assert!(
        turn_rows(&pool).await.is_empty(),
        "the holder's own pane-1 lane did not"
    );

    let op = AgentControlOp::Send {
        session_id: "pane-1".into(),
        text: "please also fix the docs".into(),
        request_id: Some("lane-ledger-owner-msg9".into()),
        expected_conversation_id: None,
    };
    let applied = apply_observation_to(
        &pool,
        &host_a,
        json!({"kind": "agentControlInput", "op": op}),
    )
    .await
    .unwrap();
    assert_eq!(applied["recorded"], true);
    assert_eq!(remote_rows().await, 2);
    assert!(turn_rows(&pool).await.is_empty());

    let elsewhere = observer_host(&[paired_host("mach-c")], "mach-c").unwrap();
    let applied = apply_observation_to(
        &pool,
        &elsewhere,
        json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 7_000_000_u64}),
    )
    .await
    .unwrap();
    assert_eq!(
        applied["recorded"], false,
        "pane-1 of another host is no lane here"
    );
    assert_eq!(remote_rows().await, 2);
    assert!(turn_rows(&pool).await.is_empty());
}

/// A forwarded worker report matches the goal bound under the sender's paired host key.
#[tokio::test]
async fn a_forwarded_worker_report_matches_the_binding_under_the_senders_host_key() {
    use ferryx_hub::supervisor as sv;
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let host_a = observer_host(&[paired_host("mach-a")], "mach-a").unwrap();
    let owner = "desktop:qa-owner";
    let (identity, project, _) = sv::provision_owner(
        &pool,
        owner,
        "qa",
        "github.com/example/qa",
        &host_a,
        "/qa/repo/.git",
    )
    .await
    .unwrap();
    let request = sv::AdmitRequest {
        supervisor_id: identity.supervisor_id.clone(),
        owner_principal: owner.into(),
        source_adapter: sv::ChannelProvider::DESKTOP,
        source_message_id: "qa-remote-1".into(),
        body: "Create result.txt containing READY.".into(),
        project_id: project.project_id.clone(),
        channel_binding_id: None,
        target: sv::ExecutionTarget {
            kind: sv::ExecutionKind::Pty,
            host_id: host_a.clone(),
        },
        title: "Write result.txt".into(),
        cwd: "/qa/repo".into(),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![ferryx_hub::goals::contract::RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        mode: ferryx_hub::goals::GoalMode::Full,
        turn_limit: sv::DEFAULT_TURN_LIMIT,
        operation_grant: Vec::new(),
    };
    let goal_id = sv::admit_request(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::new(),
        &request,
    )
    .await
    .unwrap()
    .receipt
    .goal_id;
    sv::attach_session(&pool, &goal_id, 1, "pane-remote")
        .await
        .unwrap();
    let report = json!({"kind": "workerReport", "sessionId": "pane-remote", "eventId": "r-1", "body": "progress"});

    let applied = apply_observation_to(&pool, &host_a, report.clone())
        .await
        .unwrap();
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["goalId"], goal_id.as_str());
    let bare_machine = apply_observation_to(&pool, "mach-a", report)
        .await
        .unwrap_err();
    assert_eq!(
        bare_machine.code, "NOT_FOUND",
        "the bare machine id binds nothing"
    );
}

/// `hub status` names the pairing next to `holderPaired`, and the stderr hint carries it.
#[tokio::test]
async fn hub_status_reports_the_holder_pairing_state() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let live = ferryx_hub::control::LiveHub {
        lease: Some(lease_status(Some(
            &FakeLease::new(false, false) as &dyn LeaseGate
        ))),
        ..Default::default()
    };
    let report = with_holder_pairing(
        ferryx_hub::control::status_report(&pool, &live).await,
        "not paired to holder",
        None,
    );
    assert_eq!(
        report["supervisor_lease"]["holderPairing"],
        "not paired to holder"
    );
    assert!(report["supervisor_lease"]
        .get("holderPairingReason")
        .is_none());
    assert!(report["supervisor_lease"]["holderPaired"].is_boolean());
    assert!(report["supervisor_lease"]["observeDropped"].is_u64());
    let hint =
        status_hint_line(ferryx_hub::control::ControlOp::Status, &report.to_string()).unwrap();
    assert!(
        hint.ends_with("holder pairing: not paired to holder"),
        "{hint}"
    );

    let report = with_holder_pairing(
        ferryx_hub::control::status_report(&pool, &live).await,
        "not paired to holder",
        Some(holder_link::NEEDS_LOGIN_REASON),
    );
    assert_eq!(
        report["supervisor_lease"]["holderPairingReason"],
        holder_link::NEEDS_LOGIN_REASON
    );
    let hint =
        status_hint_line(ferryx_hub::control::ControlOp::Status, &report.to_string()).unwrap();
    assert!(hint.contains("ferryx account login"), "{hint}");
}

/// `ferryx-cli mcp` fails closed: with a lease client configured, an unanswered role
/// refuses supervisor state; without one it serves as before.
#[test]
fn the_mcp_role_fails_closed_when_a_leased_daemon_cannot_answer() {
    let refused = mcp_refusal(None, true).expect("a leased machine refuses");
    assert_eq!(refused.code, "SUPERVISOR_UNAVAILABLE");
    assert!(
        mcp_refusal(None, false).is_none(),
        "an unleased hub serves as before"
    );
    let standby = json!({"standby": true, "holderMachineId": "mach-b", "holderLabel": "Laptop B"});
    assert_eq!(
        mcp_refusal(Some(&standby), true).unwrap().code,
        ferryx_hub::holder::SUPERVISOR_STANDBY
    );
    assert!(mcp_refusal(Some(&json!({"standby": false})), true).is_none());
}

/// The role `ferryx-cli mcp` asks the daemon for reports a standby with its holder, so the
/// MCP process refuses supervisor writes there; a daemon without a lease client serves.
#[tokio::test]
async fn a_standby_daemon_reports_its_role_so_mcp_refuses_writes() {
    let home = tempfile::tempdir().unwrap();
    let role = || supervisor_role_in(Some(home.path().to_owned()), Some(home.path().to_owned()));
    stand_by_for_test(Some(("mach-b", "Laptop B")));
    let standby = role().await;
    stand_by_for_test(None);
    let serving = role().await;

    assert_eq!(standby["standby"], json!(true), "{standby}");
    assert_eq!(standby["holderMachineId"], json!("mach-b"));
    let refused =
        mcp_refusal(Some(&standby), true).expect("a standby refuses MCP supervisor writes");
    assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_STANDBY);
    assert_eq!(
        refused.holder,
        Some((Some("mach-b".to_owned()), Some("Laptop B".to_owned())))
    );
    assert_eq!(serving["standby"], json!(false), "{serving}");
    assert!(
        mcp_refusal(Some(&serving), true).is_none(),
        "a serving daemon lets MCP write"
    );
}

/// The role is re-read while `ferryx-cli mcp` serves: a takeover elsewhere refuses with
/// the new holder on the next check, and a process that started on standby never serves
/// its empty store.
#[tokio::test(start_paused = true)]
async fn the_mcp_role_is_rechecked_while_serving() {
    type Seen = Arc<std::sync::Mutex<Vec<Option<String>>>>;
    let follow = |started_on_standby: bool, answers: Vec<Option<Value>>| {
        let seen: Seen = Arc::default();
        let record = Arc::clone(&seen);
        let answers = Arc::new(std::sync::Mutex::new(answers.into_iter()));
        let task = tokio::spawn(follow_mcp_role(
            started_on_standby,
            true,
            move || {
                let next = answers.lock().unwrap().next().flatten();
                async move { next }
            },
            move |refusal: Option<ferryx_hub::supervisor::request::RequestFailure>| {
                record
                    .lock()
                    .unwrap()
                    .push(refusal.map(|refusal| refusal.code));
            },
        ));
        (seen, task)
    };
    let serving = json!({"standby": false});
    let standby = json!({"standby": true, "holderMachineId": "mach-b", "holderLabel": "Laptop B"});

    let (seen, task) = follow(
        false,
        vec![Some(serving.clone()), Some(standby.clone()), None],
    );
    tokio::time::sleep(MCP_ROLE_RECHECK * 3 + std::time::Duration::from_millis(1)).await;
    task.abort();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            None,
            Some("SUPERVISOR_STANDBY".to_owned()),
            Some("SUPERVISOR_UNAVAILABLE".to_owned())
        ]
    );

    let (seen, task) = follow(true, vec![Some(serving)]);
    tokio::time::sleep(MCP_ROLE_RECHECK + std::time::Duration::from_millis(1)).await;
    task.abort();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some("SUPERVISOR_UNAVAILABLE".to_owned())]
    );
}

#[tokio::test(start_paused = true)]
async fn follow_mcp_role_skips_unchanged_updates_and_slows_when_unleased() {
    let serving = json!({"standby": false});
    let standby = json!({"standby": true, "holderMachineId": "mach-b", "holderLabel": "Laptop B"});
    let answers = Arc::new(std::sync::Mutex::new(
        vec![
            Some(serving.clone()),
            Some(serving.clone()),
            Some(serving.clone()),
            Some(standby.clone()),
            Some(standby),
        ]
        .into_iter(),
    ));
    let seen: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
    let record = Arc::clone(&seen);
    let task = tokio::spawn(follow_mcp_role(
        false,
        true,
        move || {
            let next = answers.lock().unwrap().next().flatten();
            async move { next }
        },
        move |refusal| {
            record.lock().unwrap().push(refusal.map(|r| r.code));
        },
    ));
    tokio::time::sleep(MCP_ROLE_RECHECK * 5 + std::time::Duration::from_millis(1)).await;
    task.abort();
    // Five ticks with only one state transition produce two `set` calls, not five.
    assert_eq!(
        *seen.lock().unwrap(),
        vec![None, Some("SUPERVISOR_STANDBY".to_owned())]
    );

    let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let poll_counter = Arc::clone(&polls);
    let unleased = tokio::spawn(follow_mcp_role(
        false,
        false,
        move || {
            poll_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let serving = serving.clone();
            async move { Some(serving) }
        },
        |_| {},
    ));
    tokio::time::sleep(MCP_ROLE_RECHECK * 3).await;
    assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
    tokio::time::sleep(MCP_ROLE_RECHECK_UNLEASED).await;
    unleased.abort();
    assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A parked daemon reads the persisted stop on a connection it closes again, and never
/// creates a hub database to do it.
#[tokio::test]
async fn the_stored_stop_is_read_without_opening_the_hub() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.sqlite");
    let default = ferryx_hub::supervisor_home::SupervisorId::default();
    let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
    assert!(
        stored_stop(&database, &default).await,
        "no database is a fresh install, stopped"
    );
    assert!(
        !stored_stop(&database, &work).await,
        "a hosted bot is started by hosting it"
    );
    assert!(!database.exists(), "reading the flag created no database");
    let pool = ferryx_hub::storage::connect(&database).await.unwrap();
    assert!(
        settle_stop(&pool, &default).await,
        "default waits for hub start"
    );
    assert!(!settle_stop(&pool, &work).await);
    assert!(
        !stored_stop(&database, &default).await,
        "the start of a hosted bot is recorded"
    );
    ferryx_hub::control::mark_stopped(&pool).await.unwrap();
    for bot in [&default, &work] {
        assert!(stored_stop(&database, bot).await, "hub stop persisted");
        assert!(settle_stop(&pool, bot).await, "hub stop stands");
    }
    ferryx_hub::storage::close_fully(&pool).await;
}

#[test]
fn only_an_enrolled_machine_that_may_share_its_account_follows_a_holder() {
    use crate::daemon::supervisor_lease_role::PersistedLease;
    let alone = PersistedLease {
        account_machine_count: Some(1),
        ..PersistedLease::default()
    };
    let shared = PersistedLease {
        account_machine_count: Some(2),
        ..PersistedLease::default()
    };
    assert!(!follows_holder(&BootLeaseFacts {
        enrolled: false,
        persisted: Some(shared.clone()),
        hosted: HostedBot::Bot(Default::default()),
    }));
    assert!(!follows_holder(&BootLeaseFacts {
        enrolled: true,
        persisted: Some(alone),
        hosted: HostedBot::Bot(Default::default()),
    }));
    assert!(follows_holder(&BootLeaseFacts {
        enrolled: true,
        persisted: Some(shared),
        hosted: HostedBot::Bot(Default::default()),
    }));
    assert!(
        follows_holder(&BootLeaseFacts {
            enrolled: true,
            persisted: None,
            hosted: HostedBot::Bot(Default::default()),
        }),
        "unknown account size"
    );
}

/// The boot race: a supervisor surface that arrives while the boot still reads its lease
/// facts sees the hub parked, but waits behind the boot decision and finds the hub open, so
/// the hub (its publisher and lease client) is opened exactly once.
#[tokio::test]
async fn a_surface_during_the_boot_decision_never_opens_the_hub_a_second_time() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let effects = CountingEffects::new();
    let (launch, _control) = test_launch(pool, HubConfig::default(), &effects);
    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reading = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    // A stopped hub on an enrolled machine that may share its account opens at boot.
    let facts = {
        let (reading, release) = (Arc::clone(&reading), Arc::clone(&release));
        move || async move {
            reading.notify_one();
            release.notified().await;
            BootLeaseFacts {
                enrolled: true,
                persisted: None,
                hosted: HostedBot::Bot(Default::default()),
            }
        }
    };
    let booting = tokio::spawn(boot(
        inputs_of(&launch),
        true,
        facts,
        counting_open(&launch, &opens, Ok(())),
    ));
    reading.notified().await;
    assert!(
        hub_parked(),
        "the window: the inputs are published and no hub is open yet"
    );
    let surface = tokio::spawn(ensure_open_with(
        false,
        counting_open(&launch, &opens, Ok(())),
    ));
    // One turn of this (current-thread) runtime lets the surface reach the transition lock.
    tokio::task::yield_now().await;
    assert!(
        !surface.is_finished(),
        "the surface waits for the boot decision"
    );
    release.notify_one();
    booting.await.unwrap().unwrap();
    surface.await.unwrap();
    assert_eq!(
        opens.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the hub was opened once"
    );
    assert!(supervisor_view().is_some() && !hub_parked());
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    slot_set(&HUB_INPUTS, None);
}

/// A parked hub whose open failed is not reopened by every GUI poll: surfaces wait out
/// [`OPEN_RETRY_AFTER`], while `hub start` retries at once. The clock stays real (a paused
/// clock times out the in-memory pool's acquire); the backoff is passed by backdating the
/// recorded failure.
#[tokio::test]
async fn a_failed_open_is_retried_by_surfaces_only_after_the_backoff() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let effects = CountingEffects::new();
    let (launch, _control) = test_launch(pool, HubConfig::default(), &effects);
    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    slot_set(&HUB_INPUTS, Some(inputs_of(&launch)));
    let count = || opens.load(std::sync::atomic::Ordering::SeqCst);
    ensure_open_with(false, counting_open(&launch, &opens, Err("broken".into()))).await;
    assert_eq!(count(), 1);
    ensure_open_with(false, counting_open(&launch, &opens, Err("broken".into()))).await;
    assert_eq!(
        count(),
        1,
        "a poll right after the failure does not open again"
    );
    ensure_open_with(true, counting_open(&launch, &opens, Err("broken".into()))).await;
    assert_eq!(count(), 2, "hub start retries at once");
    slot_set(
        &OPEN_FAILED_AT,
        Some(tokio::time::Instant::now() - OPEN_RETRY_AFTER),
    );
    ensure_open_with(false, counting_open(&launch, &opens, Ok(()))).await;
    assert_eq!(count(), 3, "after the backoff a surface opens it");
    assert!(slot_get(&OPEN_FAILED_AT).is_none() && !hub_parked());
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    slot_set(&HUB_INPUTS, None);
}

/// A view read or order write is not a supervisor surface: the parked hub stays parked.
#[tokio::test]
async fn workspace_view_read_and_put_leave_a_parked_hub_parked() {
    let root = tempfile::tempdir().unwrap();
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let effects = CountingEffects::new();
    // A database under the temporary root, so a regression that opens the hub stays out of HOME.
    let config = HubConfig {
        database_path: Some(root.path().join("hub.sqlite")),
        ..HubConfig::default()
    };
    let (launch, _control) = test_launch(pool, config, &effects);
    let server = DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    slot_set(&HUB_INPUTS, Some(inputs_of(&launch)));
    assert!(hub_parked());

    let views = Arc::clone(&server.session_service().workspace_views);
    let view = views.view("ws").await;
    let order = vec!["wt:lane".to_owned()];
    let written = views
        .put("ws", view.revision, Some(order.clone()), Vec::new())
        .await
        .expect("a parked hub holds no order");

    assert_eq!(written.worktree_order, Some(order));
    assert!(hub_parked() && supervisor_view().is_none());
    assert!(slot_get(&OPEN_FAILED_AT).is_none(), "no open was attempted");
    assert!(!root.path().join("hub.sqlite").exists());
    slot_set(&HUB_INPUTS, None);
}

/// A write arriving while the boot still decides waits for the decision instead of treating
/// the hub about to open as parked.
#[tokio::test]
async fn workspace_view_put_waits_for_the_boot_decision() {
    let root = tempfile::tempdir().unwrap();
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let effects = CountingEffects::new();
    let (launch, _control) = test_launch(pool, HubConfig::default(), &effects);
    let server = DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reading = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let facts = {
        let (reading, release) = (Arc::clone(&reading), Arc::clone(&release));
        move || async move {
            reading.notify_one();
            release.notified().await;
            BootLeaseFacts {
                enrolled: true,
                persisted: None,
                hosted: HostedBot::Bot(Default::default()),
            }
        }
    };
    let booting = tokio::spawn(boot(
        inputs_of(&launch),
        true,
        facts,
        counting_open(&launch, &opens, Ok(())),
    ));
    reading.notified().await;
    let views = Arc::clone(&server.session_service().workspace_views);
    let writing = tokio::spawn(async move {
        views
            .put("ws", 0, Some(vec!["wt:lane".to_owned()]), Vec::new())
            .await
    });
    // One turn of this (current-thread) runtime lets the write reach the transition lock.
    tokio::task::yield_now().await;
    assert!(!writing.is_finished(), "the write waits for the boot");
    release.notify_one();
    booting.await.unwrap().unwrap();
    writing
        .await
        .unwrap()
        .expect("the opened hub has no lanes for this workspace");
    assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 1);
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    slot_set(&HUB_INPUTS, None);
}

/// Without a `start`, nothing is parked: the surfaces answer as before (no hub here).
#[tokio::test]
async fn a_daemon_that_never_started_the_hub_parks_nothing() {
    assert!(!hub_parked());
    ensure_open().await;
    assert!(supervisor_view().is_none());
    assert!(!supervisor_available());
}

#[tokio::test]
async fn a_start_on_standby_is_refused_with_the_holder_and_spawns_nothing() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::mark_stopped(&pool).await.unwrap();
    let running = tokio::sync::Mutex::new(None);
    let lease = FakeLease::new(false, false);
    let calls = std::sync::atomic::AtomicUsize::new(0);

    let refused = gated_start(&running, &pool, Some(&lease as &dyn LeaseGate), || {
        counting_spawn(&calls)
    })
    .await
    .unwrap_err();

    assert!(
        matches!(&refused, HubStartError::Standby { holder_machine_id, holder_label }
            if holder_machine_id.as_deref() == Some("mach-b") && holder_label.as_deref() == Some("Laptop B")),
        "{refused:?}"
    );
    assert_eq!(
        lease.acquires.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "asked for the lease once, unforced"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no replies flushed, no pane, no tasks"
    );
    assert!(running.lock().await.is_none());
    assert_eq!(HUB_TASKS.live(), 0);
    assert!(
        ferryx_hub::control::is_stopped(&pool).await.unwrap(),
        "a refused start writes nothing"
    );
    assert_eq!(
        standby_reply(&refused),
        json!({"status": "standby", "op": "start", "holder": "Laptop B"})
    );
    assert!(
        !ferryx_hub::control::reply_ok(&standby_reply(&refused).to_string()),
        "the CLI exits non-zero"
    );
}

/// `ferryx-cli mcp` reads the daemon's role before it opens the hub database: a standby
/// answer becomes SUPERVISOR_STANDBY naming the holder; a serving or older daemon none.
#[test]
fn the_mcp_role_answer_on_standby_refuses_with_the_holder() {
    let refused = mcp_role_refusal(
        &json!({"standby": true, "holderMachineId": "mach-b", "holderLabel": "Laptop B"}),
    )
    .expect("standby refuses");
    assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_STANDBY);
    assert_eq!(
        refused.holder,
        Some((Some("mach-b".into()), Some("Laptop B".into())))
    );
    assert!(mcp_role_refusal(&json!({"standby": false})).is_none());
    assert!(
        mcp_role_refusal(&json!({})).is_none(),
        "an older daemon serves as before"
    );
}

/// The lease is re-read at use: one installed predicate flips every gate.
#[tokio::test]
async fn the_installed_holder_gate_follows_the_lease_now() {
    let lease = Arc::new(FakeLease::new(false, false));
    let gate: Arc<dyn LeaseGate> = lease.clone();
    let predicate: ferryx_hub::holder::HolderGate = Arc::new(move || gate.may_act_now());
    let flag = Arc::clone(&lease);
    ferryx_hub::holder::scope(predicate, async move {
        assert!(!ferryx_hub::holder::is_holder_now());
        flag.allows.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(ferryx_hub::holder::is_holder_now());
    })
    .await;
}

#[test]
fn the_lease_status_reports_the_holder_and_the_standby_role() {
    let holder = lease_status(Some(&FakeLease::new(true, false) as &dyn LeaseGate));
    let wire = serde_json::to_value(&holder).unwrap();
    assert_eq!(wire["role"], "holder");
    assert_eq!(wire["fence"], 7);
    assert_eq!(
        wire["leaseExpiresIn"], 0,
        "the fake holds no expiring grant"
    );
    assert!(wire["holderMachineId"].is_null());

    let standby = lease_status(Some(&FakeLease::new(false, false) as &dyn LeaseGate));
    let wire = serde_json::to_value(&standby).unwrap();
    assert_eq!(wire["role"], "standby");
    assert_eq!(wire["holderMachineId"], "mach-b");
    assert_eq!(wire["holderLabel"], "Laptop B");
    assert_eq!(wire["fence"], 7);
    assert!(wire["holderPaired"].is_boolean());
    assert!(wire["observeDropped"].is_u64());
    assert!(!standby.no_holder_past_ttl);
    for absent in [
        "checkpointId",
        "checkpointAge",
        "promotionBlockReason",
        "adoptable",
    ] {
        assert!(wire.get(absent).is_none(), "{absent} in {wire}");
    }

    let unleased = lease_status(None);
    assert_eq!(
        unleased.role,
        ferryx_hub::control::LeaseRole::Holder,
        "no lease client runs the hub"
    );
    assert_eq!(unleased.fence, 0);
}

/// The status `adoptable` field carries the archived goals the owner can adopt, pinned
/// to its wire fields, and is absent when there are none.
#[test]
fn the_lease_status_reports_the_adoptable_archived_goals() {
    let none = ferryx_hub::control::LiveLease {
        adoptable: status_adoptable(Vec::new()),
        ..Default::default()
    };
    let wire = serde_json::to_value(&none).unwrap();
    assert!(wire.get("adoptable").is_none(), "{wire}");

    let goal = ferryx_hub::adoption::AdoptableGoal {
        goal_id: "goal-1".into(),
        title: "Ship it".into(),
        from_machine: "mach-a".into(),
        supervisor_id: "sup-1".into(),
        project_name: "ferryx".into(),
        run_state: "running".into(),
    };
    let some = ferryx_hub::control::LiveLease {
        adoptable: status_adoptable(vec![goal]),
        ..Default::default()
    };
    let wire = serde_json::to_value(&some).unwrap();
    assert_eq!(
        wire["adoptable"],
        json!([{"goalId": "goal-1", "title": "Ship it", "supervisorId": "sup-1", "fromMachine": "mach-a"}])
    );
}

/// A standby with a recorded checkpoint reports its id, its age and why it does not
/// take over, in the status and snapshot wire shape.
#[test]
fn a_standby_status_reports_its_checkpoint_and_the_promotion_block() {
    use crate::supervisor_checkpoint::{CheckpointState, LeaseRefusal, StoredCheckpoint};
    let have = "a".repeat(64);
    let expected = "b".repeat(64);
    let checkpoints = CheckpointState::default();
    checkpoints.set_local(Some(StoredCheckpoint {
        id: have.clone(),
        at: 1_000,
        pulled: true,
    }));
    checkpoints.note_refusal(Some(LeaseRefusal {
        code: crate::daemon::supervisor_lease_role::LEASE_CHECKPOINT_MISMATCH.to_owned(),
        expected_checkpoint: Some(expected.clone()),
        holder_machine_id: None,
        holder_label: None,
    }));
    let standby = FakeLease::new(false, false);

    let stale = lease_status_with(Some(&standby as &dyn LeaseGate), checkpoints.status(1_090));
    let wire = serde_json::to_value(&stale).unwrap();
    assert_eq!(wire["role"], "standby");
    assert_eq!(wire["checkpointId"], have.as_str());
    assert_eq!(wire["checkpointAge"], 90);
    assert_eq!(wire["promotionBlockReason"]["code"], "CHECKPOINT_STALE");
    let message = wire["promotionBlockReason"]["message"].as_str().unwrap();
    assert!(message.contains(&expected), "{message}");
    assert_eq!(
        wire["promotionBlockReason"].as_object().unwrap().len(),
        2,
        "{wire}"
    );

    checkpoints.set_hub_stopped(true);
    let stopped = lease_status_with(Some(&standby as &dyn LeaseGate), checkpoints.status(1_090));
    let wire = serde_json::to_value(&stopped).unwrap();
    assert_eq!(wire["promotionBlockReason"]["code"], "HUB_STOPPED");
    assert_eq!(wire["checkpointId"], have.as_str());

    let nothing = lease_status_with(
        Some(&standby as &dyn LeaseGate),
        CheckpointState::default().status(1_090),
    );
    let wire = serde_json::to_value(&nothing).unwrap();
    for absent in ["checkpointId", "checkpointAge", "promotionBlockReason"] {
        assert!(wire.get(absent).is_none(), "{absent} in {wire}");
    }
}

/// A standby is healthy; one that has known no holder for longer than the TTL is not.
#[tokio::test]
async fn a_standby_status_is_healthy_until_no_holder_is_known_past_the_ttl() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let ttl = std::time::Duration::from_secs(crate::account::supervisor_lease::TTL_SECS);
    let live = |lease: ferryx_hub::control::LiveLease| ferryx_hub::control::LiveHub {
        lease: Some(lease),
        ..Default::default()
    };

    let known = ferryx_hub::control::status_report(
        &pool,
        &live(lease_status(Some(
            &FakeLease::new(false, false) as &dyn LeaseGate
        ))),
    )
    .await;
    assert_eq!(known["healthy"], true, "{known}");
    assert_eq!(known["supervisor_lease"]["role"], "standby");
    let hint =
        status_hint_line(ferryx_hub::control::ControlOp::Status, &known.to_string()).unwrap();
    assert!(
        hint.starts_with("status_hint ") && hint.contains("Laptop B"),
        "{hint}"
    );
    assert!(status_hint_line(ferryx_hub::control::ControlOp::Start, &known.to_string()).is_none());

    let at_ttl = lease_status(Some(&NoHolder { unknown_for: ttl } as &dyn LeaseGate));
    assert!(!at_ttl.no_holder_past_ttl);
    let past = ferryx_hub::control::status_report(
        &pool,
        &live(lease_status(Some(&NoHolder {
            unknown_for: ttl + std::time::Duration::from_secs(1),
        } as &dyn LeaseGate))),
    )
    .await;
    assert_eq!(past["healthy"], false);
    assert_eq!(past["problems"], json!(["no supervisor holds the lease"]));
}

/// The snapshot the desktop IPC and the phone API both serve carries the lease fields.
#[tokio::test]
async fn the_supervisor_snapshot_hub_reports_the_lease_role() {
    let server = DaemonServer::new();
    set_lease_gate(Some(
        Arc::new(FakeLease::new(false, false)) as Arc<dyn LeaseGate>
    ));
    let standby = supervisor_snapshot(server.remote_state()).await;
    let hub = &standby["hub"];
    assert_eq!(hub["available"], false);
    assert_eq!(hub["role"], "standby");
    assert_eq!(hub["holderMachineId"], "mach-b");
    assert_eq!(hub["holderLabel"], "Laptop B");
    assert!(hub["holderPaired"].is_boolean());
    assert_eq!(hub["unmappedHosts"], json!([]));
    assert_eq!(hub["unreachableHosts"], json!([]));
    assert!(hub["observeDropped"].is_u64());
    assert!(
        hub["holderPairing"].is_string(),
        "the pairing state sits next to holderPaired"
    );

    set_lease_gate(Some(
        Arc::new(FakeLease::new(true, false)) as Arc<dyn LeaseGate>
    ));
    let holder = supervisor_snapshot(server.remote_state()).await;
    assert_eq!(holder["hub"]["role"], "holder");
    assert_eq!(holder["hub"]["fence"], 7);
    assert!(holder["hub"]["holderMachineId"].is_null());
    assert!(holder["hub"]["leaseExpiresIn"].is_u64());
    set_lease_gate(None);
}

#[tokio::test]
async fn a_standby_start_that_wins_the_lease_runs_the_generation() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::control::mark_stopped(&pool).await.unwrap();
    let running = tokio::sync::Mutex::new(None);
    let lease = FakeLease::new(false, true);
    let calls = std::sync::atomic::AtomicUsize::new(0);

    let started = gated_start(&running, &pool, Some(&lease as &dyn LeaseGate), || {
        counting_spawn(&calls)
    })
    .await
    .unwrap();

    assert!(started);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(running.lock().await.is_some());
    assert!(
        !ferryx_hub::control::is_stopped(&pool).await.unwrap(),
        "start clears the owner's stop"
    );
}

#[tokio::test]
async fn an_unleased_daemon_starts_as_before() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let running = tokio::sync::Mutex::new(None);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    assert!(
        gated_start(&running, &pool, None, || counting_spawn(&calls))
            .await
            .unwrap()
    );
    assert!(
        !gated_start(&running, &pool, None, || counting_spawn(&calls))
            .await
            .unwrap(),
        "already running"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A move whose export fails or whose release the relay does not acknowledge restarts the
/// generation it stood down and reports the error; a released move leaves the slot empty.
#[tokio::test(start_paused = true)]
async fn a_failed_move_release_restarts_the_generation_and_a_released_one_does_not() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (export_ok, released, code) in [
        (false, true, Some("CHECKPOINT_EXPORT_FAILED")),
        (true, false, Some("SUPERVISOR_UNAVAILABLE")),
        (true, true, None),
    ] {
        let (generation, ended) = pending_generation();
        let running = tokio::sync::Mutex::new(Some(generation));
        let releases = AtomicUsize::new(0);
        let restarts = AtomicUsize::new(0);
        let result = release_generation_to(
            &running,
            || async move {
                if export_ok {
                    Ok("c".repeat(64))
                } else {
                    Err("disk full".to_owned())
                }
            },
            || {
                releases.fetch_add(1, Ordering::SeqCst);
                async move { released }
            },
            || {
                restarts.fetch_add(1, Ordering::SeqCst);
                async {
                    Some(Generation {
                        tasks: Vec::new(),
                        supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
                        installed: Default::default(),
                    })
                }
            },
        )
        .await;

        assert!(
            ended.await.is_err(),
            "the generation was quiesced before the export"
        );
        assert_eq!(result.as_ref().err().map(|error| error.code.as_str()), code);
        // No release is attempted without a published checkpoint.
        assert_eq!(releases.load(Ordering::SeqCst), usize::from(export_ok));
        let failed = code.is_some();
        assert_eq!(restarts.load(Ordering::SeqCst), usize::from(failed));
        assert_eq!(
            running.lock().await.is_some(),
            failed,
            "export_ok={export_ok} released={released}"
        );
    }
}

/// A failed move with no generation running (owner stopped the hub) starts none.
#[tokio::test(start_paused = true)]
async fn a_failed_move_starts_no_generation_that_was_not_running() {
    let running = tokio::sync::Mutex::new(None);
    let result = release_generation_to(
        &running,
        || async { Ok("c".repeat(64)) },
        || async { false },
        || async {
            Some(Generation {
                tasks: Vec::new(),
                supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
                installed: Default::default(),
            })
        },
    )
    .await;
    assert_eq!(
        result.err().map(|error| error.code),
        Some("SUPERVISOR_UNAVAILABLE".to_owned())
    );
    assert!(running.lock().await.is_none());
}

#[test]
fn mcp_and_cli_resolve_the_hosted_bots_lease_file_and_fail_closed() {
    use crate::daemon::supervisor_lease_client::{write_persisted, LEASE_FILE};
    use crate::daemon::supervisor_lease_role::{LastRole, PersistedLease};
    use ferryx_hub::supervisor_home::{
        save_supervisors_in, supervisors_file_in, MachineSupervisors, SupervisorId,
    };

    let lease = PersistedLease {
        last_role: LastRole::Holder,
        last_fence: 2,
        account_machine_count: Some(2),
        holder_machine_id: Some("mach-a".into()),
        lease_capable: true,
    };

    // Host running only `work` with only `work`'s lease file.
    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let work = SupervisorId::parse("work").unwrap();
    save_supervisors_in(
        home.path(),
        &MachineSupervisors::single(Some(work.clone()), None),
    )
    .unwrap();
    let work_path = remote.path().join("supervisor-lease-work.json");
    assert!(mcp_lease_configured_for(
        Some(home.path()),
        Some(remote.path())
    ));
    write_persisted(&work_path, &lease).unwrap();
    assert!(mcp_lease_configured_for(
        Some(home.path()),
        Some(remote.path())
    ));
    assert_eq!(
        hosted_lease_file_for_cli(Some(home.path()), Some(remote.path())).unwrap(),
        work_path
    );

    // A default lease file alone still resolves `work`'s lease file and keeps `work` lease-configured.
    let remote_default_only = tempfile::tempdir().unwrap();
    write_persisted(&remote_default_only.path().join(LEASE_FILE), &lease).unwrap();
    assert!(mcp_lease_configured_for(
        Some(home.path()),
        Some(remote_default_only.path())
    ));
    assert_eq!(
        hosted_lease_file_for_cli(Some(home.path()), Some(remote_default_only.path())).unwrap(),
        remote_default_only
            .path()
            .join("supervisor-lease-work.json")
    );

    // Missing supervisors.json keeps default behaviour (only `default` depends on its lease file).
    let default_home = tempfile::tempdir().unwrap();
    assert!(!mcp_lease_configured_for(
        Some(default_home.path()),
        Some(remote.path())
    ));
    assert!(mcp_lease_configured_for(
        Some(default_home.path()),
        Some(remote_default_only.path())
    ));
    assert_eq!(
        hosted_lease_file_for_cli(Some(default_home.path()), Some(remote_default_only.path()))
            .unwrap(),
        remote_default_only.path().join(LEASE_FILE)
    );

    // Unhosted machine fails closed for MCP and refuses latch reset.
    let unhosted_home = tempfile::tempdir().unwrap();
    save_supervisors_in(
        unhosted_home.path(),
        &MachineSupervisors::single(None, None),
    )
    .unwrap();
    assert!(mcp_lease_configured_for(
        Some(unhosted_home.path()),
        Some(remote.path())
    ));
    assert!(hosted_lease_file_for_cli(Some(unhosted_home.path()), Some(remote.path())).is_err());

    // Corrupt and unreadable (directory) supervisors.json both fail closed.
    let corrupt_home = tempfile::tempdir().unwrap();
    let corrupt_path = supervisors_file_in(corrupt_home.path());
    std::fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
    std::fs::write(&corrupt_path, "{not json").unwrap();
    assert!(mcp_lease_configured_for(
        Some(corrupt_home.path()),
        Some(remote.path())
    ));
    assert!(hosted_lease_file_for_cli(Some(corrupt_home.path()), Some(remote.path())).is_err());

    let dir_home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(supervisors_file_in(dir_home.path())).unwrap();
    assert!(mcp_lease_configured_for(
        Some(dir_home.path()),
        Some(remote.path())
    ));
    assert!(hosted_lease_file_for_cli(Some(dir_home.path()), Some(remote.path())).is_err());
}

#[test]
fn require_hosted_bot_against_enforces_hosted_default_unhosted_and_preserves_holder() {
    use ferryx_hub::supervisor_home::{InvalidSupervisorId, SupervisorId};
    // The tests that put a holder of `ops` in the shared [`HOLDER_LOOKUP`] take turns.
    let _guard = HOSTED_TEST_LOCK.blocking_lock();
    let work = SupervisorId::parse("work").unwrap();
    let work_hosted = HostedBot::Bot(work.clone());

    // Local entry points (AbsentBot::Hosted) resolve None -> hosted bot, reject foreign/invalid.
    assert_eq!(
        require_hosted_bot_against(&work_hosted, None, AbsentBot::Hosted).unwrap(),
        work
    );
    assert_eq!(
        require_hosted_bot_against(&work_hosted, Some("work"), AbsentBot::Hosted).unwrap(),
        work
    );
    assert_eq!(
        require_hosted_bot_against(&work_hosted, Some("default"), AbsentBot::Hosted)
            .unwrap_err()
            .code,
        SUPERVISOR_NOT_HOSTED
    );
    // Peer entry points (AbsentBot::Default) treat omitted supervisorId as "default", so a
    // machine hosting "work" refuses an omitted peer supervisorId with SUPERVISOR_NOT_HOSTED.
    assert_eq!(
        require_hosted_bot_against(&work_hosted, None, AbsentBot::Default)
            .unwrap_err()
            .code,
        SUPERVISOR_NOT_HOSTED
    );
    assert_eq!(
        require_hosted_bot_against(&work_hosted, Some("bad id"), AbsentBot::Hosted)
            .unwrap_err()
            .code,
        InvalidSupervisorId::CODE
    );

    // Unhosted refuses any explicit supervisorId and any peer AbsentBot::Default.
    assert_eq!(
        require_hosted_bot_against(&HostedBot::Unhosted, Some("default"), AbsentBot::Hosted)
            .unwrap_err()
            .code,
        SUPERVISOR_NOT_HOSTED
    );
    assert_eq!(
        require_hosted_bot_against(&HostedBot::Unhosted, None, AbsentBot::Default)
            .unwrap_err()
            .code,
        SUPERVISOR_NOT_HOSTED
    );

    // An omitted local supervisorId is refused when nothing, or nothing readable, is hosted.
    for hosted in [
        HostedBot::Unhosted,
        HostedBot::Unreadable("SUPERVISORS_FILE_UNREADABLE"),
    ] {
        assert_eq!(
            require_hosted_bot_against(&hosted, None, AbsentBot::Hosted)
                .unwrap_err()
                .code,
            SUPERVISOR_NOT_HOSTED
        );
    }

    // Cached holder details on HOLDER_LOOKUP are preserved in the 409 SUPERVISOR_NOT_HOSTED.
    let ops = SupervisorId::parse("ops").unwrap();
    HOLDER_LOOKUP.cache_holder_for_test(
        &ops,
        Some(crate::remote::protocol::SupervisorBotHolder {
            machine_id: "mach-ops".to_owned(),
            label: Some("Ops Box".to_owned()),
            fence: 4,
            expires_in_secs: 60,
        }),
    );
    let err = require_hosted_bot_against(&work_hosted, Some("ops"), AbsentBot::Hosted).unwrap_err();
    HOLDER_LOOKUP.cache_holder_for_test(&ops, None);
    assert_eq!(err.code, SUPERVISOR_NOT_HOSTED);
    assert_eq!(err.status, 409);
    assert_eq!(
        err.holder,
        Some((Some("mach-ops".to_owned()), Some("Ops Box".to_owned())))
    );
}

#[tokio::test]
async fn switch_hosted_bot_in_replaces_bot_without_touching_daemon_or_reopening_on_unhost() {
    use ferryx_hub::supervisor_home::{load_supervisors_in, SupervisorId};
    let _guard = HOSTED_TEST_LOCK.lock().await;
    let prev = set_hosted_state_for_test(None);
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let opened = Arc::new(std::sync::Mutex::new(
        Vec::<Option<std::path::PathBuf>>::new(),
    ));
    let work = SupervisorId::parse("work").unwrap();

    let before_sessions = server.session_router.list_sessions().await;
    let opened_work = Arc::clone(&opened);
    switch_hosted_bot_in(
        home.path(),
        Arc::clone(&server),
        None,
        Some(work.clone()),
        move |_, cfg| {
            opened_work.lock().unwrap().push(cfg.database_path);
            async { Ok(()) }
        },
    )
    .await
    .expect("switch to work");

    assert_eq!(hosted_state(), HostedBot::Bot(work.clone()));
    assert_eq!(
        load_supervisors_in(home.path()).unwrap().hosted_bot(),
        Some(work.clone())
    );
    let expected_db = home
        .path()
        .join(".ferryx/hubs")
        .join(work.as_str())
        .join("hub.sqlite");
    assert_eq!(
        opened.lock().unwrap().first().and_then(|p| p.as_deref()),
        Some(expected_db.as_path()),
        "host work opens ~/.ferryx/hubs/work/hub.sqlite"
    );
    assert_eq!(
        server.session_router.list_sessions().await,
        before_sessions,
        "switching hosted bot never touches daemon PTY sessions"
    );
    assert!(server.handover_manager.accept_gate_open());

    // Unhost parks without calling open and keeps hub_parked() false so ensure_open stays inert.
    let opened_unhost = Arc::clone(&opened);
    switch_hosted_bot_in(
        home.path(),
        Arc::clone(&server),
        None,
        None,
        move |_, cfg| {
            opened_unhost.lock().unwrap().push(cfg.database_path);
            async { Ok(()) }
        },
    )
    .await
    .expect("unhost");

    assert_eq!(hosted_state(), HostedBot::Unhosted);
    assert_eq!(load_supervisors_in(home.path()).unwrap().hosted_bot(), None);
    assert_eq!(opened.lock().unwrap().len(), 1);
    assert!(!hub_parked());
    let unhost_err = require_hosted_bot(None, AbsentBot::Hosted)
        .expect_err("after unhost, omitted local supervisorId must be refused");
    assert_eq!(unhost_err.code, SUPERVISOR_NOT_HOSTED);
    set_hosted_state_for_test(prev);
}

#[tokio::test]
async fn switch_hosted_bot_in_refuses_an_invalid_bot_config_and_keeps_the_old_bot() {
    use ferryx_hub::supervisor_home::{load_supervisors_in, supervisor_home_in, SupervisorId};
    use std::sync::atomic::{AtomicBool, Ordering};
    let _guard = HOSTED_TEST_LOCK.lock().await;
    let prev = set_hosted_state_for_test(None);
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let work = SupervisorId::parse("work").unwrap();
    switch_hosted_bot_in(
        home.path(),
        Arc::clone(&server),
        None,
        Some(work.clone()),
        |_, _| async { Ok(()) },
    )
    .await
    .expect("switch to work");
    let work_db = slot_get(&HUB_INPUTS).and_then(|inputs| inputs.config.database_path);

    let ops = SupervisorId::parse("ops").unwrap();
    let ops_home = supervisor_home_in(home.path(), &ops);
    std::fs::create_dir_all(&ops_home).unwrap();
    std::fs::write(ops_home.join("config.json"), "{not json").unwrap();
    let opened = Arc::new(AtomicBool::new(false));
    let opened_ops = Arc::clone(&opened);
    let refused = switch_hosted_bot_in(
        home.path(),
        Arc::clone(&server),
        None,
        Some(ops),
        move |_, _| {
            opened_ops.store(true, Ordering::SeqCst);
            async { Ok(()) }
        },
    )
    .await;

    assert!(refused.is_err());
    assert!(!opened.load(Ordering::SeqCst));
    assert_eq!(
        load_supervisors_in(home.path()).unwrap().hosted_bot(),
        Some(work.clone())
    );
    assert_eq!(hosted_state(), HostedBot::Bot(work));
    assert!(work_db.is_some());
    assert_eq!(
        slot_get(&HUB_INPUTS).and_then(|inputs| inputs.config.database_path),
        work_db
    );
    set_hosted_state_for_test(prev);
}

#[tokio::test]
async fn boot_checkpoint_resolves_hosted_bot_first_and_never_seeds_default_for_other_bot() {
    use crate::supervisor_checkpoint::{checkpoint_id_of, shared, CheckpointStore};
    use ferryx_hub::supervisor_home::{
        save_supervisors_in, supervisors_file_in, MachineSupervisors, SupervisorId,
    };

    let _guard = HOSTED_TEST_LOCK.lock().await;
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            set_hosted_state_for_test(None);
            shared().set_local(None);
        }
    }
    let _reset = Reset;

    set_hosted_state_for_test(None);
    shared().set_local(None);
    assert!(
        crate::hub_runtime::hosted_bot().is_none(),
        "unread settings must not silently answer default"
    );
    assert!(
        crate::supervisor_checkpoint::checkpoint_dir().is_none(),
        "checkpoint_dir must stay None before hosted bot is read"
    );

    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let default_dir = remote.path().join("supervisor-checkpoint");
    let work_dir = remote.path().join("supervisor-checkpoint-work");
    let default_bytes = b"old-default-checkpoint";
    let default_id = checkpoint_id_of(default_bytes);
    CheckpointStore::new(&default_dir)
        .save(&default_id, default_bytes, 100, false)
        .unwrap();

    let work = SupervisorId::parse("work").unwrap();
    save_supervisors_in(
        home.path(),
        &MachineSupervisors::single(Some(work.clone()), None),
    )
    .unwrap();

    // Restart while hosting `work` with an old `default` checkpoint and no `work` checkpoint:
    // `hosted_bot()` resolves to `work` first, so `default`'s checkpoint is never seeded.
    crate::hub_runtime::lifecycle::seed_local_checkpoint_for_boot_in(
        Some(home.path().to_path_buf()),
        Some(remote.path().to_path_buf()),
    )
    .await;
    assert_eq!(crate::hub_runtime::hosted_bot(), Some(work.clone()));
    assert_eq!(
        crate::supervisor_checkpoint::checkpoint_dir_with(Some(remote.path())),
        Some(work_dir.clone())
    );
    assert!(
        shared().local().is_none(),
        "work host must not seed default's old checkpoint"
    );

    // Once `work` has its own checkpoint, restarting seeds `work`'s checkpoint only.
    let work_bytes = b"work-bot-checkpoint";
    let work_id = checkpoint_id_of(work_bytes);
    CheckpointStore::new(&work_dir)
        .save(&work_id, work_bytes, 200, false)
        .unwrap();
    set_hosted_state_for_test(None);
    shared().set_local(None);
    crate::hub_runtime::lifecycle::seed_local_checkpoint_for_boot_in(
        Some(home.path().to_path_buf()),
        Some(remote.path().to_path_buf()),
    )
    .await;
    assert_eq!(
        shared().local().map(|entry| entry.id),
        Some(work_id),
        "restart hosting work must seed work's checkpoint"
    );

    // Unhosted and unreadable settings resolve hosted_bot() to None and clear local seed.
    save_supervisors_in(home.path(), &MachineSupervisors::single(None, None)).unwrap();
    crate::hub_runtime::lifecycle::seed_local_checkpoint_for_boot_in(
        Some(home.path().to_path_buf()),
        Some(remote.path().to_path_buf()),
    )
    .await;
    assert!(crate::hub_runtime::hosted_bot().is_none());
    assert!(crate::supervisor_checkpoint::checkpoint_dir_with(Some(remote.path())).is_none());
    assert!(shared().local().is_none());

    std::fs::write(supervisors_file_in(home.path()), "{not json").unwrap();
    crate::hub_runtime::lifecycle::seed_local_checkpoint_for_boot_in(
        Some(home.path().to_path_buf()),
        Some(remote.path().to_path_buf()),
    )
    .await;
    assert!(crate::hub_runtime::hosted_bot().is_none());
    assert!(shared().local().is_none());

    // Missing supervisors.json still resolves to `default` and seeds `default`'s checkpoint.
    let missing_home = tempfile::tempdir().unwrap();
    crate::hub_runtime::lifecycle::seed_local_checkpoint_for_boot_in(
        Some(missing_home.path().to_path_buf()),
        Some(remote.path().to_path_buf()),
    )
    .await;
    assert_eq!(
        crate::hub_runtime::hosted_bot(),
        Some(SupervisorId::default())
    );
    assert_eq!(shared().local().map(|entry| entry.id), Some(default_id));
}

#[tokio::test]
async fn mcp_for_non_default_bot_without_lease_file_refuses_when_daemon_is_stopped() {
    use ferryx_hub::supervisor_home::{save_supervisors_in, MachineSupervisors, SupervisorId};

    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let hub_dir = tempfile::tempdir().unwrap();
    let db_path = hub_dir.path().join("hub.sqlite");
    save_supervisors_in(
        home.path(),
        &MachineSupervisors::single(Some(SupervisorId::parse("work").unwrap()), None),
    )
    .unwrap();

    // No `supervisor-lease-work.json` exists yet, and daemon is stopped (`daemon_role = None`).
    let lease_configured = mcp_lease_configured_for(Some(home.path()), Some(remote.path()));
    assert!(
        lease_configured,
        "a non-default bot always counts as lease-configured even without a lease file"
    );
    let (opened, standby) =
        crate::hub_runtime::mcp::open_mcp_pool_for(&db_path, lease_configured, None).await;
    assert_eq!(
        standby.as_ref().map(|failure| failure.code.as_str()),
        Some("SUPERVISOR_UNAVAILABLE"),
        "stopped daemon must refuse unleased MCP access for a non-default bot"
    );
    assert!(opened.is_ok(), "standby falls back to empty memory store");
    assert!(
        !db_path.exists(),
        "stopped daemon must not open or create the on-disk hub store unleased"
    );

    // Only `default` with missing lease file stays unleased.
    let default_home = tempfile::tempdir().unwrap();
    assert!(!mcp_lease_configured_for(
        Some(default_home.path()),
        Some(remote.path())
    ));
}

/// A parked daemon installs no lease gate: only `default` may be served from it.
#[tokio::test]
async fn mcp_on_a_parked_daemon_serves_only_the_default_bot() {
    use ferryx_hub::supervisor_home::{save_supervisors_in, MachineSupervisors, SupervisorId};

    stand_by_for_test(None);
    let remote = tempfile::tempdir().unwrap();
    let hosting = |bot: Option<&str>| {
        let home = tempfile::tempdir().unwrap();
        save_supervisors_in(
            home.path(),
            &MachineSupervisors::single(bot.map(|bot| SupervisorId::parse(bot).unwrap()), None),
        )
        .unwrap();
        home
    };
    let unreadable = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(unreadable.path().join(".ferryx/supervisors.json")).unwrap();
    let HostedBot::Unreadable(unreadable_code) = read_hosted_bot_in(Some(unreadable.path())) else {
        panic!("a directory is not a readable supervisors.json");
    };

    for (home, code) in [
        (
            hosting(Some("work")),
            crate::daemon::supervisor_lease_role::SUPERVISOR_ACCOUNT_REQUIRED,
        ),
        (hosting(None), SUPERVISOR_NOT_HOSTED),
        (unreadable, unreadable_code),
    ] {
        let hub_dir = tempfile::tempdir().unwrap();
        let db_path = hub_dir.path().join("hub.sqlite");
        let role =
            supervisor_role_in(Some(home.path().to_owned()), Some(remote.path().to_owned())).await;
        let (opened, refusal) =
            crate::hub_runtime::mcp::open_mcp_pool_for(&db_path, true, Some(&role)).await;
        assert_eq!(
            refusal.as_ref().map(|failure| failure.code.as_str()),
            Some(code),
            "{role}"
        );
        assert!(opened.is_ok());
        assert!(!db_path.exists(), "a refused MCP must not create the store");
    }

    let home = hosting(Some("default"));
    let hub_dir = tempfile::tempdir().unwrap();
    let db_path = hub_dir.path().join("hub.sqlite");
    let role =
        supervisor_role_in(Some(home.path().to_owned()), Some(remote.path().to_owned())).await;
    let (opened, refusal) =
        crate::hub_runtime::mcp::open_mcp_pool_for(&db_path, false, Some(&role)).await;
    assert_eq!(refusal, None, "{role}");
    assert!(opened.is_ok());
    assert!(db_path.exists());
}

/// An older daemon answers "serving" without having checked the hosted bot.
#[test]
fn mcp_trusts_an_older_daemons_serving_answer_only_for_default() {
    let older = json!({"standby": false});
    let refused = mcp_refusal(trusted_role(Some(older.clone()), false).as_ref(), true);
    assert_eq!(
        refused.map(|failure| failure.code),
        Some("SUPERVISOR_UNAVAILABLE".to_owned())
    );
    assert_eq!(trusted_role(Some(older.clone()), true), Some(older));
    let checked = json!({"standby": false, "hostedBotChecked": true});
    assert_eq!(trusted_role(Some(checked.clone()), false), Some(checked));
    let standby = json!({"standby": true, "holderMachineId": "mach-b"});
    assert_eq!(trusted_role(Some(standby.clone()), false), Some(standby));
}

#[tokio::test(start_paused = true)]
async fn follow_mcp_role_refuses_once_the_daemon_refuses_the_hosted_bot() {
    let serving = json!({"standby": false, "hostedBotChecked": true});
    let refused = json!({
        "standby": true,
        "hostedBotChecked": true,
        "refusal": {"code": SUPERVISOR_NOT_HOSTED, "message": "unhosted"},
    });
    let mut answers = vec![serving, refused].into_iter();
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(follow_mcp_role(
        false,
        true,
        move || {
            let next = answers.next();
            async move { next }
        },
        move |refusal: Option<ferryx_hub::supervisor::request::RequestFailure>| {
            let _ = sent.send(refusal.map(|refusal| refusal.code));
        },
    ));
    assert_eq!(seen.recv().await, Some(None));
    assert_eq!(
        seen.recv().await,
        Some(Some(SUPERVISOR_NOT_HOSTED.to_owned()))
    );
    task.abort();
}

#[test]
fn a_serving_answer_for_another_bot_than_the_opened_one_is_refused() {
    use ferryx_hub::supervisor_home::SupervisorId;
    let work = SupervisorId::parse("work").unwrap();
    let default = SupervisorId::default();
    let refused = |role: serde_json::Value, opened: &SupervisorId| {
        mcp_role_refusal(&crate::hub_runtime::mcp::bound_role(Some(role), opened).unwrap())
            .map(|failure| failure.code)
    };
    let serving = |bot: serde_json::Value| serde_json::json!({"standby": false, "hostedBot": bot});
    assert_eq!(refused(serving("work".into()), &work), None);
    for other in ["ops".into(), serde_json::Value::Null] {
        assert_eq!(
            refused(serving(other), &work).as_deref(),
            Some(SUPERVISOR_NOT_HOSTED)
        );
    }
    // An older daemon names no bot: only `default` accepts that.
    let unnamed = serde_json::json!({"standby": false});
    assert_eq!(refused(unnamed.clone(), &default), None);
    assert_eq!(
        refused(unnamed, &work).as_deref(),
        Some(SUPERVISOR_NOT_HOSTED)
    );
}

#[tokio::test]
async fn a_start_waits_for_a_hub_transition_under_way() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let running = tokio::sync::Mutex::new(None);
    // A refusing lease answers without any I/O, so only the transition lock can hold the start.
    let lease = FakeLease::new(false, false);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let switching = HUB_TRANSITION.lock().await;
    let start = gated_start(&running, &pool, Some(&lease as &dyn LeaseGate), || {
        counting_spawn(&calls)
    });
    tokio::pin!(start);

    assert!(futures_util::poll!(start.as_mut()).is_pending());
    drop(switching);
    assert!(start.await.is_err());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn an_unhosted_or_switched_daemon_refuses_the_mcp_process() {
    let reply = crate::daemon::protocol::DaemonResponse::Error {
        message: "not hosted".to_owned(),
        code: Some(SUPERVISOR_NOT_HOSTED.to_owned()),
        details: None,
    };
    let role = crate::hub_runtime::mcp::role_of_answer(reply).expect("a refusal is an answer");

    // Even without a lease client, where an unanswered role would keep serving.
    let refusal = mcp_refusal(Some(&role), false).expect("refused");
    assert_eq!(refusal.code, SUPERVISOR_NOT_HOSTED);
    assert_eq!(
        crate::hub_runtime::mcp::opened_bot().as_deref(),
        hosted_state().bot().map(|bot| bot.as_str())
    );
}

#[tokio::test]
async fn a_request_admitted_before_a_switch_never_reaches_the_new_bots_hub() {
    use ferryx_hub::supervisor_home::SupervisorId;
    let _guard = HOSTED_TEST_LOCK.lock().await;
    let bot = |id| HostedBot::Bot(SupervisorId::parse(id).unwrap());
    let prev = set_hosted_state_for_test(Some(bot("work")));
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let effects = CountingEffects::new();
    let (launch, _control) = test_launch(pool, HubConfig::default(), &effects);
    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    slot_set(&HUB_INPUTS, Some(inputs_of(&launch)));
    let switching = HUB_TRANSITION.lock().await;

    let request = with_admission(async {
        require_hosted_bot_async(None, Some("work"), AbsentBot::Hosted)
            .await
            .expect("admitted while work is hosted");
        ensure_open_with(false, counting_open(&launch, &opens, Ok(()))).await;
        (supervisor_view().is_some(), admission_refusal())
    });
    tokio::pin!(request);
    assert!(futures_util::poll!(request.as_mut()).is_pending());

    // The switch: the other bot is hosted and its hub is published.
    set_hosted_state(bot("ops"));
    publish_hub(&launch, &Arc::default());
    drop(switching);
    let (reached_a_hub, refusal) = request.await;

    assert!(!reached_a_hub);
    assert_eq!(refusal.expect("refused").code, SUPERVISOR_NOT_HOSTED);
    assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 0);
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    slot_set(&HUB_INPUTS, None);
    set_hosted_state_for_test(prev);
}

#[cfg(unix)]
#[tokio::test]
async fn a_committed_goal_stays_a_success_when_the_switch_lands_before_the_re_read() {
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse, SupervisorGoalAction};
    use ferryx_hub::supervisor_home::SupervisorId;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let _guard = HOSTED_TEST_LOCK.lock().await;
    let bot = |id| HostedBot::Bot(SupervisorId::parse(id).unwrap());
    let prev = set_hosted_state_for_test(Some(bot("work")));
    let effects = CountingEffects::new();
    let server = Arc::new(DaemonServer::new());
    let (mut launch, _control) = test_launch(lane_pool().await, HubConfig::default(), &effects);
    launch.server = Arc::clone(&server) as Arc<dyn HubDaemonHost>;
    publish_hub(&launch, &Arc::default());
    let request = DaemonRequest::SupervisorGoal {
        request: SupervisorGoalAction::Set {
            lane_key: "ledger".into(),
            requirements: vec![ferryx_hub::goals::contract::RequirementSpec {
                id: "r1".into(),
                text: "result.txt contains READY".into(),
                verifier: "check r1".into(),
            }],
            mode: None,
            turn_limit: None,
        },
        supervisor_id: Some("work".into()),
    };
    let mut frame = serde_json::to_value(&request).unwrap();
    if let Some(token) = server.transport_token() {
        frame["token"] = token.into();
    }
    let (client, server_side) = tokio::net::UnixStream::pair().unwrap();
    switch_at("committed", bot("ops"));
    let serving = tokio::spawn(Arc::clone(&server).handle_unix_client(server_side));
    let (read_half, mut write_half) = client.into_split();
    write_half
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();

    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::io::BufReader::new(read_half).read_line(&mut line),
    )
    .await
    .expect("bounded reply")
    .unwrap();
    serving.abort();

    let reply: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(
        matches!(reply, DaemonResponse::SupervisorGoalOk { .. }),
        "the committed change is reported as done: {reply:?}"
    );
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    slot_set(&HUB_INPUTS, None);
    set_hosted_state_for_test(prev);
}

// An unhost confirmed for one bot waits behind a switch to another: that one keeps running.
#[tokio::test]
async fn an_unhost_confirmed_for_a_bot_is_refused_after_the_switch_it_waited_behind() {
    use ferryx_hub::supervisor_home::{load_supervisors_in, SupervisorId};
    let _guard = HOSTED_TEST_LOCK.lock().await;
    let prev = set_hosted_state_for_test(None);
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let confirmed = SupervisorId::parse("work").unwrap();
    let chosen_since = SupervisorId::parse("ops").unwrap();
    let open = |_, _| async { Ok::<(), String>(()) };
    switch_hosted_bot_in(
        home.path(),
        Arc::clone(&server),
        None,
        Some(confirmed.clone()),
        open,
    )
    .await
    .expect("host the confirmed bot");

    let held = HUB_TRANSITION.lock().await;
    let switch = switch_hosted_bot_in(
        home.path(),
        Arc::clone(&server),
        None,
        Some(chosen_since.clone()),
        open,
    );
    let unhost = switch_hosted_bot_in(
        home.path(),
        Arc::clone(&server),
        Some(confirmed),
        None,
        open,
    );
    tokio::pin!(switch, unhost);
    // Both queue on the transition lock, the switch first.
    tokio::select! {
        biased;
        _ = &mut switch => unreachable!("the transition lock is held"),
        _ = &mut unhost => unreachable!("the transition lock is held"),
        _ = std::future::ready(()) => {}
    }
    drop(held);
    let (switched, unhosted) = tokio::join!(switch, unhost);

    assert!(switched.is_ok());
    let refused = unhosted.err().expect("the unhost must be refused");
    assert_eq!(refused.code, SUPERVISOR_NOT_HOSTED);
    assert_eq!(hosted_state(), HostedBot::Bot(chosen_since.clone()));
    assert_eq!(
        load_supervisors_in(home.path()).unwrap().hosted_bot(),
        Some(chosen_since)
    );
    set_hosted_state_for_test(prev);
}
