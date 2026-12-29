use super::*;
use std::cell::Cell;

fn daemon() -> DaemonProbe {
    DaemonProbe::Daemon {
        machine_id: "machine-b".into(),
        attach_public_key: "pk".into(),
        gateway_port: 43821,
        version: "2026.12.16".into(),
    }
}

fn custom_code(error: &IpcError) -> Option<&str> {
    match &error.code {
        IpcErrorCode::Custom(code) => Some(code.as_str()),
        _ => None,
    }
}

fn absent() -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(crate::ssh_forward::SSH_DAEMON_NOT_RUNNING.into()),
        "SSH command failed (exit 3)",
    )
}

struct Calls {
    probe: Cell<u32>,
    install: Cell<u32>,
    link: Cell<u32>,
    start: Cell<u32>,
}

impl Calls {
    fn new() -> Self {
        Self {
            probe: Cell::new(0),
            install: Cell::new(0),
            link: Cell::new(0),
            start: Cell::new(0),
        }
    }

    fn counts(&self) -> (u32, u32, u32, u32) {
        (
            self.probe.get(),
            self.install.get(),
            self.link.get(),
            self.start.get(),
        )
    }
}

/// Routes with scripted answers: one probe result per probe call, then the install result.
async fn route_scripted(
    probes: Vec<DaemonProbe>,
    install_result: Result<(), IpcError>,
    calls: &Calls,
    link_results: Vec<Result<u32, IpcError>>,
    start_result: Result<(), IpcError>,
) -> Result<u32, IpcError> {
    let probes = std::cell::RefCell::new(probes.into_iter());
    let results = std::cell::RefCell::new(link_results.into_iter());
    route_with(
        "host-b",
        || {
            calls.probe.set(calls.probe.get() + 1);
            std::future::ready(Ok(probes.borrow_mut().next().expect("probe result")))
        },
        || {
            calls.install.set(calls.install.get() + 1);
            std::future::ready(install_result)
        },
        |identity| {
            assert_eq!(identity.machine_id, "machine-b");
            assert_eq!(identity.gateway_port, 43821);
            calls.link.set(calls.link.get() + 1);
            std::future::ready(results.borrow_mut().next().expect("link result"))
        },
        || {
            calls.start.set(calls.start.get() + 1);
            std::future::ready(start_result)
        },
    )
    .await
}

async fn route_answering(
    probe: DaemonProbe,
    calls: &Calls,
    link_results: Vec<Result<u32, IpcError>>,
    start_result: Result<(), IpcError>,
) -> Result<u32, IpcError> {
    route_scripted(vec![probe], Ok(()), calls, link_results, start_result).await
}

fn install_failed(stage: &str) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(crate::ssh_install::SSH_NODE_INSTALL_FAILED.into()),
        "install failed",
    )
    .with_details(serde_json::json!({ "stage": stage }))
}

#[tokio::test]
async fn not_installed_is_installed_probed_again_and_linked() {
    let calls = Calls::new();
    let linked = route_scripted(
        vec![DaemonProbe::NotInstalled, daemon()],
        Ok(()),
        &calls,
        vec![Ok(5)],
        Ok(()),
    )
    .await;
    assert_eq!(linked.unwrap(), 5);
    assert_eq!(calls.counts(), (2, 1, 1, 0));
}

#[tokio::test]
async fn incompatible_cli_is_upgraded_probed_again_and_linked() {
    let calls = Calls::new();
    let linked = route_scripted(
        vec![
            DaemonProbe::Incompatible {
                version: Some("2026.11.1".into()),
            },
            daemon(),
        ],
        Ok(()),
        &calls,
        vec![Err(absent()), Ok(6)],
        Ok(()),
    )
    .await;
    assert_eq!(linked.unwrap(), 6);
    assert_eq!(calls.counts(), (2, 1, 2, 1));
}

#[tokio::test]
async fn failed_install_keeps_its_stage_and_never_probes_again_or_links() {
    let calls = Calls::new();
    let error = route_scripted(
        vec![DaemonProbe::NotInstalled],
        Err(install_failed("download")),
        &calls,
        Vec::new(),
        Ok(()),
    )
    .await
    .unwrap_err();
    assert_eq!(
        custom_code(&error),
        Some(crate::ssh_install::SSH_NODE_INSTALL_FAILED)
    );
    assert_eq!(error.details.as_ref().unwrap()["stage"], "download");
    assert_eq!(calls.counts(), (1, 1, 0, 0));
}

#[tokio::test]
async fn install_that_leaves_no_usable_cli_fails_at_verify() {
    for second in [
        DaemonProbe::NotInstalled,
        DaemonProbe::Incompatible {
            version: Some("2026.11.1".into()),
        },
    ] {
        let calls = Calls::new();
        let error = route_scripted(
            vec![DaemonProbe::NotInstalled, second],
            Ok(()),
            &calls,
            Vec::new(),
            Ok(()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            custom_code(&error),
            Some(crate::ssh_install::SSH_NODE_INSTALL_FAILED)
        );
        assert_eq!(error.details.as_ref().unwrap()["stage"], "verify");
        assert_eq!(calls.counts(), (2, 1, 0, 0));
    }
}

#[tokio::test]
async fn daemon_target_is_never_installed() {
    let calls = Calls::new();
    route_answering(daemon(), &calls, vec![Ok(1)], Ok(()))
        .await
        .unwrap();
    assert_eq!(calls.counts(), (1, 0, 1, 0));
}

#[test]
fn install_progress_is_visible_only_while_the_entry_lives() {
    assert_eq!(install_progress("host-progress"), None);
    {
        let entry = ProgressEntry("host-progress");
        entry.set("installing");
        assert_eq!(install_progress("host-progress"), Some("installing"));
        entry.set("starting");
        assert_eq!(install_progress("host-progress"), Some("starting"));
    }
    assert_eq!(install_progress("host-progress"), None);
}

#[tokio::test]
async fn daemon_links_without_starting() {
    let calls = Calls::new();
    let linked = route_answering(daemon(), &calls, vec![Ok(7)], Ok(())).await;
    assert_eq!(linked.unwrap(), 7);
    assert_eq!((calls.link.get(), calls.start.get()), (1, 0));
}

#[tokio::test]
async fn absent_daemon_is_started_once_and_relinked() {
    let calls = Calls::new();
    let linked = route_answering(daemon(), &calls, vec![Err(absent()), Ok(9)], Ok(())).await;
    assert_eq!(linked.unwrap(), 9);
    assert_eq!((calls.link.get(), calls.start.get()), (2, 1));
}

#[tokio::test]
async fn absent_daemon_that_stays_absent_is_not_started_twice() {
    let calls = Calls::new();
    let error = route_answering(daemon(), &calls, vec![Err(absent()), Err(absent())], Ok(()))
        .await
        .unwrap_err();
    assert!(is_daemon_absent(&error));
    assert_eq!((calls.link.get(), calls.start.get()), (2, 1));
}

#[tokio::test]
async fn failed_start_is_reported_without_relinking() {
    let calls = Calls::new();
    let error = route_answering(
        daemon(),
        &calls,
        vec![Err(absent())],
        Err(IpcError::internal("service install failed")),
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, "service install failed");
    assert_eq!((calls.link.get(), calls.start.get()), (1, 1));
}

#[tokio::test]
async fn trust_failure_is_not_treated_as_an_absent_daemon() {
    let calls = Calls::new();
    let refused = IpcError::new(IpcErrorCode::Unauthorized, "PAIRED_HOST_WRONG_MACHINE");
    let error = route_answering(daemon(), &calls, vec![Err(refused)], Ok(()))
        .await
        .unwrap_err();
    assert_eq!(error.message, "PAIRED_HOST_WRONG_MACHINE");
    assert_eq!((calls.link.get(), calls.start.get()), (1, 0));
}

/// The old text of an absent daemon is not a signal: only the structured code starts it.
#[tokio::test]
async fn absent_daemon_text_without_its_code_does_not_start_the_daemon() {
    let calls = Calls::new();
    let text_only = IpcError::new(
        IpcErrorCode::Custom("SSH_GRANT_FAILED".into()),
        "SSH command failed (exit 1): HOST_UNAVAILABLE: No daemon is running on this machine",
    );
    route_answering(daemon(), &calls, vec![Err(text_only)], Ok(()))
        .await
        .unwrap_err();
    assert_eq!((calls.link.get(), calls.start.get()), (1, 0));
}

#[test]
fn only_identity_failures_drop_the_cached_probe() {
    assert!(link_error_disproves_probe("SSH_IDENTITY_MISMATCH"));
    assert!(link_error_disproves_probe("PAIRED_HOST_WRONG_MACHINE"));
    assert!(!link_error_disproves_probe(
        crate::ssh_forward::SSH_DAEMON_NOT_RUNNING
    ));
    assert!(!link_error_disproves_probe("SSH_GRANT_FAILED"));
    assert!(!link_error_disproves_probe("HOST_UNAVAILABLE"));
}

#[test]
fn require_daemon_maps_each_probe() {
    assert!(require_daemon("host-b", daemon()).is_ok());
    assert_eq!(
        custom_code(&require_daemon("host-b", DaemonProbe::NotInstalled).unwrap_err()),
        Some(SSH_DAEMON_NOT_INSTALLED)
    );
    assert_eq!(
        custom_code(
            &require_daemon("host-b", DaemonProbe::Incompatible { version: None }).unwrap_err()
        ),
        Some(SSH_DAEMON_UPGRADE_REQUIRED)
    );
}

#[test]
fn service_install_command_starts_through_the_target_cli() {
    let sh = service_install_command(RemoteExecutor::Sh);
    assert!(sh.starts_with("sh -c "));
    assert!(sh.contains("\"$c\" service install --json"));
    assert!(!sh.contains("stop") && !sh.contains("restart"));
    let ps = service_install_command(RemoteExecutor::Pwsh);
    assert!(ps.contains("-EncodedCommand"));
}

#[test]
fn derived_request_ids_are_stable_valid_and_purpose_bound() {
    let register = derived_request_id("client-1", "register");
    assert_eq!(register, derived_request_id("client-1", "register"));
    assert_ne!(register, derived_request_id("client-1", "create"));
    assert_ne!(register, derived_request_id("client-2", "register"));
    let parsed = uuid::Uuid::parse_str(&register).unwrap();
    assert_eq!(parsed.get_version_num(), 4);
}

#[test]
fn a_close_answer_counts_as_gone_only_when_nothing_can_still_run() {
    for gone in ["SESSION_NOT_FOUND", "STALE_EPOCH", "SESSION_EXPIRED"] {
        assert!(close_answer_means_gone(gone), "{gone}");
    }
    for running in [
        "PAIRED_HOST_UNAVAILABLE",
        "HOST_UNAVAILABLE",
        "CONTROL_CONFLICT",
        "OPERATION_OUTCOME_UNKNOWN",
        "TIMEOUT",
        "PAIRED_HOST_STALE_GENERATION",
    ] {
        assert!(!close_answer_means_gone(running), "{running}");
    }
}

#[test]
fn helper_drain_rechecks_kept_helpers_later_and_retries_failed_passes() {
    let mut drains = HashMap::new();
    let now = Instant::now();
    assert!(claim_drain(&mut drains, "h", now));
    assert!(!claim_drain(&mut drains, "h", now), "one pass at a time");
    settle_drain(&mut drains, "h", None, now);
    assert!(
        claim_drain(&mut drains, "h", now),
        "a failed pass is retried on the next route"
    );
    settle_drain(&mut drains, "h", Some(true), now);
    assert!(!claim_drain(
        &mut drains,
        "h",
        now + DRAIN_RECHECK_AFTER / 2
    ));
    assert!(claim_drain(&mut drains, "h", now + DRAIN_RECHECK_AFTER));
    settle_drain(&mut drains, "h", Some(false), now);
    assert!(
        !claim_drain(&mut drains, "h", now + DRAIN_RECHECK_AFTER * 10),
        "a pass that kept nothing leaves nothing to drain"
    );
    assert!(claim_drain(&mut drains, "other", now));
}

fn pane_row(session_id: &str, running: bool, continuity: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "target": {"machineId": "machine-b", "daemonEpoch": "4", "sessionId": session_id},
        "workspaceId": "ws", "worktree": null, "cwd": "/srv", "cols": 80, "rows": 24,
        "running": running, "providerSession": null, "startSequence": "0", "endSequence": "0",
        "continuity": continuity,
    })
}

fn listed(
    rows: Vec<serde_json::Value>,
) -> ferryx_daemon_client::remote::machine_protocol::Sessions {
    serde_json::from_value(serde_json::json!({
        "revision": "1", "completeness": "complete", "sessions": rows,
        "unavailableWorkspaceIds": [],
    }))
    .expect("session list")
}

#[test]
fn only_a_complete_listing_proves_that_a_session_stopped() {
    let mut list = listed(Vec::new());
    assert!(listing_shows_stopped(&list, "gone").is_ok());
    list.completeness = ferryx_daemon_client::remote::machine_protocol::Completeness::Partial;
    let error = listing_shows_stopped(&list, "gone").expect_err("a partial list proves nothing");
    assert_eq!(error.code, "MACHINE_SERVICE_UNAVAILABLE");
}

#[test]
fn only_a_restoring_target_settles_a_session_it_no_longer_has() {
    use ferryx_daemon_client::terminal::paired_runtime::TargetPaneEnd;
    let new = vec![ferryx_daemon_client::daemon::protocol::PANE_CONTINUITY_CAPABILITY.to_owned()];
    for (capabilities, recorded, ended) in [
        (
            &new[..],
            Some(TargetPaneEnd::Ended),
            Some(TargetPaneEnd::Ended),
        ),
        (
            &new[..],
            Some(TargetPaneEnd::Closed),
            Some(TargetPaneEnd::Closed),
        ),
        (&new[..], None, None),
        (&[], Some(TargetPaneEnd::Ended), None),
    ] {
        assert_eq!(
            gone_session(capabilities, recorded),
            LostSession::Gone {
                target_restores: ended.is_some(),
                ended,
                continuity: None
            }
        );
    }
}

fn replaced_id(found: Option<LostSession>) -> Option<String> {
    match found {
        Some(LostSession::Replaced(session)) => Some(session.target.session_id),
        _ => None,
    }
}

#[test]
fn a_replacement_is_found_by_its_origin_or_by_the_id_the_target_named() {
    let sessions = listed(vec![
        pane_row("other", true, serde_json::Value::Null),
        pane_row(
            "new",
            true,
            serde_json::json!({"state": "restored", "owned": true, "recoveredFrom": "old"}),
        ),
    ]);
    assert_eq!(
        replaced_id(classify_replacement(&sessions, "old", None)),
        Some("new".into())
    );
    // A chain collapses to the latest id, which only the target's answer can name.
    assert_eq!(
        replaced_id(classify_replacement(&sessions, "older", Some("new"))),
        Some("new".into())
    );
    assert_eq!(classify_replacement(&sessions, "unrelated", None), None);
}

#[test]
fn a_replacement_that_is_not_running_is_waited_for_or_reported_gone() {
    let continuity = |state: &str, owned: bool| {
        serde_json::json!({"state": state, "owned": owned, "recoveredFrom": "old", "reason": "spawnFailed"})
    };
    let classify = |state: &str, owned: bool| {
        let sessions = listed(vec![pane_row("new", false, continuity(state, owned))]);
        classify_replacement(&sessions, "old", None)
    };
    // The reason goes along, so the pane can say why it was not restored.
    let reported = |state: &str, owned: bool| {
        Some(serde_json::from_value(continuity(state, owned)).unwrap())
    };
    assert_eq!(classify("restoring", true), Some(LostSession::Pending));
    assert_eq!(
        classify("failed", true),
        Some(LostSession::Gone {
            target_restores: true,
            ended: None,
            continuity: reported("failed", true)
        })
    );
    assert_eq!(
        classify("interrupted", false),
        Some(LostSession::Gone {
            target_restores: false,
            ended: None,
            continuity: reported("interrupted", false)
        })
    );
}

#[test]
fn a_listed_session_needs_no_lookup_of_its_own() {
    let sessions = listed(vec![
        pane_row("held", true, serde_json::Value::Null),
        pane_row("stopped", false, serde_json::Value::Null),
    ]);
    let mut lost = sessions.sessions[0].target.clone();
    assert_eq!(
        settled_by_list(&sessions, &lost),
        Some(LostSession::Pending)
    );
    lost.daemon_epoch.0 += 1;
    assert_eq!(settled_by_list(&sessions, &lost), None);
    assert_eq!(
        settled_by_list(&sessions, &sessions.sessions[1].target),
        None
    );
}

/// The desktop asks for each held pane in turn, over one connection.
#[tokio::test(start_paused = true)]
async fn twenty_held_panes_of_a_host_cost_one_list_a_round() {
    use ferryx_foundation::scoped_contracts::Epoch;
    let lists = HeldSessionLists::default();
    let calls = std::cell::Cell::new(0);
    let round = |host: &'static str, generation: u64, reachable: bool| {
        let (lists, calls) = (&lists, &calls);
        async move {
            calls.set(0);
            for _ in 0..20 {
                let answer = lists
                    .get(host, Epoch(generation), || async {
                        calls.set(calls.get() + 1);
                        reachable.then(|| Arc::new(listed(Vec::new())))
                    })
                    .await;
                assert_eq!(answer.is_some(), reachable);
            }
            calls.get()
        }
    };

    assert_eq!(round("a", 1, true).await, 1);
    assert_eq!(round("b", 1, true).await, 1, "each host answers for itself");
    lists.forget("a");
    assert_eq!(round("b", 1, true).await, 0, "only the host that changed");
    // An unreachable host is asked once a round too, not once per pane.
    assert_eq!(round("a", 1, false).await, 1, "a change is read at once");
    assert_eq!(round("a", 2, true).await, 1, "the host was paired again");
    tokio::time::advance(HELD_LIST_TTL).await;
    assert_eq!(round("a", 2, true).await, 1, "the next round lists again");

    // A list that was under way when the change came may miss it.
    lists.forget("a");
    let _ = lists
        .get("a", Epoch(2), || async {
            lists.forget("a");
            Some(Arc::new(listed(Vec::new())))
        })
        .await;
    assert_eq!(round("a", 2, true).await, 1);
}
