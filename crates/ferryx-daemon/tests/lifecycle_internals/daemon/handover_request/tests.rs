use super::*;
use std::cell::RefCell;

const KEY: &str = "2026.1013.2-0a1b2c3d";

fn request(dir: &Path, pid: u32, start_time: u64, now: u64) -> HandoverRequest {
    HandoverRequest::new(
        dir.join("legacy-1.sock"),
        pid,
        start_time,
        7,
        KEY.to_string(),
        dir.join(format!("daemon-runtime/{KEY}/ferryx")),
        now,
    )
}

#[derive(Default)]
struct CountingStarter {
    calls: RefCell<Vec<String>>,
}

impl CandidateStarter for CountingStarter {
    fn start_candidate(&self, request: &HandoverRequest) -> Result<CandidateStart, String> {
        self.calls.borrow_mut().push(request.generation_key.clone());
        Ok(CandidateStart::Started)
    }
}

#[test]
fn session_snapshot_classifies_listed_ids_by_component_sorted_and_deduplicated() {
    let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    let snapshot = HandoverSessionSnapshot::new(
        KEY.to_string(),
        41,
        7,
        1_000,
        &ids(&["remote-1", "local-2", "routed-9", "local-1", "local-1"]),
        &[
            (SnapshotSessionKind::Local, ids(&["local-1", "local-2"])),
            (SnapshotSessionKind::Keeper, ids(&["keeper-1"])),
            (SnapshotSessionKind::Remote, ids(&["remote-1"])),
            (SnapshotSessionKind::Paired, Vec::new()),
        ],
    );
    let kinds: Vec<(&str, SnapshotSessionKind)> = snapshot
        .sessions
        .iter()
        .map(|session| (session.backend_session_id.as_str(), session.kind))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("keeper-1", SnapshotSessionKind::Keeper),
            ("local-1", SnapshotSessionKind::Local),
            ("local-2", SnapshotSessionKind::Local),
            ("remote-1", SnapshotSessionKind::Remote),
            ("routed-9", SnapshotSessionKind::Routed),
        ]
    );
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|id| id.to_string()).collect()
}

fn set(list: &[&str]) -> HashSet<String> {
    list.iter().map(|id| id.to_string()).collect()
}

/// A predecessor (pid 41) with two local PTYs that move, one that does not, one that ended
/// before the transfer, and one session of every other kind.
fn accounting_snapshot() -> HandoverSessionSnapshot {
    HandoverSessionSnapshot::new(
        KEY.to_string(),
        41,
        7,
        1_000,
        &ids(&[
            "local-1",
            "local-2",
            "local-gone",
            "exited-early",
            "remote-1",
            "paired-1",
            "keeper-1",
            "routed-1",
            "mystery",
        ]),
        &[
            (
                SnapshotSessionKind::Local,
                ids(&["local-1", "local-2", "local-gone", "exited-early"]),
            ),
            (SnapshotSessionKind::Keeper, ids(&["keeper-1"])),
            (SnapshotSessionKind::Remote, ids(&["remote-1"])),
            (SnapshotSessionKind::Paired, ids(&["paired-1"])),
        ],
    )
}

fn accounting_offered() -> Vec<String> {
    // `exited-early` ended between the snapshot and the transfer.
    ids(&[
        "local-2",
        "local-1",
        "local-gone",
        "remote-1",
        "paired-1",
        "keeper-1",
        "routed-1",
        "durable-1",
        "mystery",
        "local-1",
    ])
}

/// Everything the successor really serves after commit, with its keeper pass done.
fn served_observation() -> SuccessorObservation {
    SuccessorObservation {
        routed_here: set(&["remote-1", "paired-1", "mystery"]),
        routed_older: set(&["routed-1"]),
        remote_restored: set(&["durable-1"]),
        keeper_attached: Some(set(&["keeper-1"])),
        durable_remote: set(&["durable-1"]),
        expected_routed: set(&["remote-1", "paired-1", "mystery"]),
        restore: PostCommitRestore::default(),
    }
}

fn account(
    offered: &[String],
    offered_complete: bool,
    observed: &SuccessorObservation,
    snapshot: Option<&HandoverSessionSnapshot>,
) -> SessionAccounting {
    account_sessions(&AccountingInputs {
        offered,
        offered_complete,
        adopted: &ids(&["local-1", "local-2"]),
        observed,
        snapshot,
    })
}

fn retained_reasons(accounting: &SessionAccounting) -> Vec<(&str, RetainReason)> {
    accounting
        .retained
        .iter()
        .map(|session| (session.backend_session_id.as_str(), session.reason))
        .collect()
}

#[test]
fn session_accounting_splits_offered_into_adopted_retained_and_lost() {
    let snapshot = accounting_snapshot();
    let accounting = account(
        &accounting_offered(),
        true,
        &served_observation(),
        Some(&snapshot),
    );
    assert!(accounting.offered_complete);
    assert_eq!(
        accounting.offered,
        [
            "durable-1",
            "keeper-1",
            "local-1",
            "local-2",
            "local-gone",
            "mystery",
            "paired-1",
            "remote-1",
            "routed-1"
        ]
    );
    assert_eq!(accounting.adopted, ["local-1", "local-2"]);
    assert_eq!(
        retained_reasons(&accounting),
        vec![
            ("durable-1", RetainReason::DurableRemoteRestore),
            ("keeper-1", RetainReason::KeeperOwned),
            ("mystery", RetainReason::RetainedRoute),
            ("paired-1", RetainReason::PairedSession),
            ("remote-1", RetainReason::RemoteSession),
            ("routed-1", RetainReason::OlderPredecessorRoute),
        ]
    );
    assert_eq!(
        accounting.lost,
        ["local-gone"],
        "a local PTY neither adopted nor served is lost"
    );
    assert!(accounting.restore_failed.is_empty());
    assert!(accounting.unconfirmed.is_empty());
    assert_eq!(
        accounting.snapshot_only,
        ["exited-early"],
        "a local id missing from a complete listing of the predecessor's own sessions ended"
    );
}

#[test]
fn session_accounting_credits_a_keeper_session_only_when_the_successor_attached_it() {
    let snapshot = accounting_snapshot();
    let mut observed = served_observation();

    observed.keeper_attached = Some(HashSet::new());
    let accounting = account(&accounting_offered(), true, &observed, Some(&snapshot));
    assert_eq!(
        accounting.lost,
        ["keeper-1", "local-gone"],
        "a keeper session the pass did not attach is lost"
    );
    assert!(!retained_reasons(&accounting).contains(&("keeper-1", RetainReason::KeeperOwned)));

    observed.keeper_attached = None;
    let accounting = account(&accounting_offered(), true, &observed, Some(&snapshot));
    assert_eq!(
        accounting.unconfirmed,
        ["keeper-1"],
        "an unchecked keeper session is unconfirmed, not safe"
    );
    assert_eq!(
        accounting.lost,
        ["local-gone"],
        "a local PTY does not depend on the keeper check"
    );
}

#[test]
fn session_accounting_without_a_snapshot_classifies_keeper_ids_by_successor_ownership() {
    let observed = served_observation();
    let accounting = account(&accounting_offered(), true, &observed, None);
    assert_eq!(
        accounting.lost,
        ["local-gone"],
        "the attached keeper session is not reported lost"
    );
    assert!(retained_reasons(&accounting).contains(&("keeper-1", RetainReason::KeeperOwned)));
    assert!(retained_reasons(&accounting).contains(&("remote-1", RetainReason::RetainedRoute)));
    assert!(accounting.snapshot_only.is_empty());

    let unchecked = SuccessorObservation {
        keeper_attached: None,
        ..observed
    };
    let accounting = account(&accounting_offered(), true, &unchecked, None);
    assert!(
        accounting.lost.is_empty(),
        "without a snapshot or a keeper check nothing is proven lost"
    );
    assert_eq!(accounting.unconfirmed, ["keeper-1", "local-gone"]);
}

#[test]
fn session_accounting_after_a_failed_listing_is_incomplete_and_unconfirmed() {
    let snapshot = accounting_snapshot();
    let mut observed = served_observation();
    observed.routed_older.clear();
    let accounting = account(
        &ids(&["local-1", "local-2"]),
        false,
        &observed,
        Some(&snapshot),
    );
    assert!(!accounting.offered_complete);
    assert!(accounting.lost.is_empty());
    assert!(
        accounting.snapshot_only.is_empty(),
        "nothing is proven ended by a failed listing"
    );
    assert_eq!(
        accounting.unconfirmed,
        ["exited-early", "local-gone", "routed-1"]
    );
    // Sessions the successor provably serves are still credited.
    assert!(retained_reasons(&accounting).contains(&("keeper-1", RetainReason::KeeperOwned)));
    assert!(retained_reasons(&accounting).contains(&("remote-1", RetainReason::RemoteSession)));

    // A complete listing proves a missing local id ended, never a routed one: the
    // predecessor's router drops an unreachable older peer's ids without an error.
    let accounting = account(
        &ids(&["local-1", "local-2", "local-gone"]),
        true,
        &observed,
        Some(&snapshot),
    );
    assert_eq!(accounting.snapshot_only, ["exited-early"]);
    assert_eq!(accounting.unconfirmed, ["routed-1"]);
    assert_eq!(accounting.lost, ["local-gone"]);
}

#[test]
fn session_accounting_records_restore_failures_per_id_with_their_error() {
    let snapshot = accounting_snapshot();
    let mut observed = served_observation();
    observed.remote_restored.clear();
    observed.routed_here.remove("remote-1");
    observed.restore = PostCommitRestore {
        route_error: Some("Failed to load handover routes: denied".to_string()),
        restore_error: Some("remote_sessions.json: invalid".to_string()),
    };
    let accounting = account(&accounting_offered(), true, &observed, Some(&snapshot));
    assert_eq!(
        accounting.restore_failed,
        vec![
            RestoreFailure {
                backend_session_id: "durable-1".to_string(),
                error: "remote_sessions.json: invalid".to_string(),
            },
            RestoreFailure {
                backend_session_id: "remote-1".to_string(),
                error: "Failed to load handover routes: denied".to_string(),
            },
        ]
    );
    assert_eq!(
        accounting.lost,
        ["local-gone"],
        "a failed restore is reported as such, not as lost"
    );

    // Without an error from either step, the failure still names what did not happen.
    observed.restore = PostCommitRestore::default();
    let accounting = account(&accounting_offered(), true, &observed, Some(&snapshot));
    assert!(accounting
        .restore_failed
        .iter()
        .all(|failure| !failure.error.is_empty()));
    assert_eq!(accounting.restore_failed.len(), 2);
}

#[test]
fn session_accounting_record_is_written_beside_the_legacy_socket_with_camel_case_fields() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("legacy-41-1.sock");
    write_session_snapshot(dir.path(), &accounting_snapshot()).unwrap();
    crate::daemon::manifest::HandoverManifest {
        routes: vec![crate::daemon::manifest::HandoverRoute {
            legacy_socket_path: legacy.clone(),
            sessions: ids(&["remote-1", "paired-1", "mystery"]),
        }],
    }
    .save_to_path(&dir.path().join("handover_routes.json"))
    .unwrap();
    let mut observed = served_observation();
    observed.expected_routed.clear();
    let pending = PendingAccounting {
        legacy_socket_path: legacy.clone(),
        offered: accounting_offered(),
        offered_complete: true,
        adopted: ids(&["local-1", "local-2"]),
        observed,
    };

    let record = write_session_accounting(&pending, KEY, 5_000).unwrap();
    assert!(record.snapshot_found);
    assert_eq!(record.predecessor_pid, Some(41));
    assert_eq!(record.successor_pid, std::process::id());
    assert_eq!(record.sessions.lost, ["local-gone"]);

    let path = accounting_path(dir.path(), KEY);
    assert_eq!(
        path.file_name().unwrap(),
        format!("handover-accounting-{KEY}.json").as_str()
    );
    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(on_disk["generationKey"], KEY);
    assert_eq!(on_disk["predecessorPid"], 41);
    assert_eq!(on_disk["recordedAtUnixMs"], 5_000);
    assert_eq!(on_disk["snapshotFound"], true);
    assert_eq!(on_disk["offeredComplete"], true);
    assert_eq!(
        on_disk["adopted"],
        serde_json::json!(["local-1", "local-2"])
    );
    assert_eq!(on_disk["lost"], serde_json::json!(["local-gone"]));
    assert_eq!(on_disk["unconfirmed"], serde_json::json!([]));
    assert_eq!(on_disk["restoreFailed"], serde_json::json!([]));
    assert_eq!(on_disk["snapshotOnly"], serde_json::json!(["exited-early"]));
    assert_eq!(on_disk["offered"].as_array().unwrap().len(), 9);
    assert!(on_disk["retained"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!({"backendSessionId": "keeper-1", "reason": "keeperOwned"})));
    let read: Option<HandoverAccountingRecord> = read_record(&path).unwrap();
    assert_eq!(read, Some(record));

    let snapshot_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(session_snapshot_path(dir.path(), KEY)).unwrap())
            .unwrap();
    assert_eq!(snapshot_json["predecessorPid"], 41);
    assert_eq!(
        snapshot_json["sessions"][0],
        serde_json::json!({"backendSessionId": "exited-early", "kind": "local"})
    );
}

#[test]
fn session_snapshot_is_used_only_for_its_generation_and_predecessor_and_removable() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        legacy_socket_pid(&dir.path().join("legacy-41-1765000000-2.sock")),
        Some(41)
    );
    assert_eq!(legacy_socket_pid(&dir.path().join("daemon.sock")), None);
    write_session_snapshot(dir.path(), &accounting_snapshot()).unwrap();
    assert!(read_session_snapshot(&dir.path().join("legacy-41-1.sock"), KEY).is_some());
    assert!(
        read_session_snapshot(&dir.path().join("legacy-42-1.sock"), KEY).is_none(),
        "another predecessor's pid"
    );
    assert!(
        read_session_snapshot(&dir.path().join("legacy-41-1.sock"), "other-00000000").is_none()
    );

    // A record written against a foreign snapshot says it found none.
    let pending = PendingAccounting {
        legacy_socket_path: dir.path().join("legacy-42-1.sock"),
        offered: ids(&["local-1"]),
        offered_complete: true,
        adopted: ids(&["local-1"]),
        observed: SuccessorObservation {
            keeper_attached: Some(HashSet::new()),
            ..SuccessorObservation::default()
        },
    };
    let record = write_session_accounting(&pending, KEY, 1).unwrap();
    assert!(!record.snapshot_found);
    assert_eq!(record.predecessor_pid, None);
    assert!(record.sessions.lost.is_empty());

    remove_session_snapshot(dir.path(), KEY);
    assert!(!session_snapshot_path(dir.path(), KEY).exists());
    remove_session_snapshot(dir.path(), KEY);
}

#[test]
fn take_outcome_returns_the_current_attempts_record_once_and_ignores_an_older_one() {
    let dir = tempfile::tempdir().unwrap();
    let outcome = |expires| CandidateOutcome {
        generation_key: KEY.to_string(),
        code: crate::daemon::handover::HANDOVER_BUSY.to_string(),
        request_expires_at_unix_ms: expires,
    };
    write_outcome(dir.path(), &outcome(1_000)).unwrap();
    assert_eq!(
        take_outcome(dir.path(), KEY, 2_000),
        None,
        "a record from before the request"
    );
    assert!(
        !outcome_path(dir.path(), KEY).exists(),
        "the stale record is removed"
    );

    // Written for a request received after 2_000 - REQUEST_TTL_MS but before 2_000: its expiry
    // falls inside (requested_at, requested_at + TTL), so it is an earlier request's record.
    for expires in [2_001, 2_000 + REQUEST_TTL_MS - 1] {
        write_outcome(dir.path(), &outcome(expires)).unwrap();
        assert_eq!(
            take_outcome(dir.path(), KEY, 2_000),
            None,
            "expires {expires} predates the request"
        );
        assert!(
            !outcome_path(dir.path(), KEY).exists(),
            "the stale record is removed"
        );
    }

    write_outcome(dir.path(), &outcome(32_000)).unwrap();
    assert_eq!(take_outcome(dir.path(), "other-key", 2_000), None);
    assert_eq!(take_outcome(dir.path(), KEY, 2_000), Some(outcome(32_000)));
    assert_eq!(
        take_outcome(dir.path(), KEY, 2_000),
        None,
        "a record is consumed once"
    );
}

#[test]
fn handover_request_has_a_fresh_32_byte_nonce_and_a_30s_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let a = request(dir.path(), 1, 2, 1_000);
    let b = request(dir.path(), 1, 2, 1_000);
    assert_eq!(a.nonce.len(), 64);
    assert!(a.nonce.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a.nonce, b.nonce);
    assert_eq!(a.expires_at_unix_ms, 31_000);
}

#[cfg(unix)]
#[test]
fn handover_request_is_written_mode_0600_and_round_trips() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let written = request(dir.path(), 11, 22, 0);
    write_request(dir.path(), &written).unwrap();
    let mode = std::fs::metadata(request_path(dir.path()))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let read: Option<HandoverRequest> = read_record(&request_path(dir.path())).unwrap();
    assert_eq!(read, Some(written));
}

#[test]
fn staged_executable_must_be_inside_its_generation_dir_under_the_runtime_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("daemon-runtime");
    let exe = root.join(KEY).join("ferryx");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"x").unwrap();
    assert_eq!(validate_staged_executable(&root, &exe, KEY), Ok(()));
    assert!(validate_staged_executable(&root, &exe, "2026.1012.1-ffee0011").is_err());
    assert!(validate_staged_executable(&root, &dir.path().join("ferryx"), KEY).is_err());
    assert!(validate_staged_executable(&root, &root.join(KEY).join("../x/ferryx"), KEY).is_err());
    assert!(
        validate_staged_executable(&root, &root.join(KEY), KEY).is_err(),
        "the dir itself is not an executable inside it"
    );
    assert!(validate_staged_executable(&root, &root.join(KEY).join("missing"), KEY).is_err());
    let bundle = root
        .join(KEY)
        .join("Ferryx Daemon.app/Contents/MacOS/ferryx");
    assert_eq!(generation_key_under(&root, &bundle).as_deref(), Some(KEY));
}

#[test]
fn startup_role_is_candidate_only_for_an_unexpired_own_generation_request_of_a_live_predecessor() {
    let dir = tempfile::tempdir().unwrap();
    let req = request(dir.path(), 4242, 99, 1_000);
    let alive = |pid: u32| (pid == 4242).then_some(99);
    assert_eq!(
        startup_role(Ok(Some(req.clone())), Some(KEY), 2_000, &alive),
        StartupRole::Candidate {
            legacy_socket_path: req.legacy_socket_path.clone(),
            expires_at_unix_ms: req.expires_at_unix_ms,
        }
    );
    assert_eq!(
        startup_role(Ok(None), Some(KEY), 2_000, &alive),
        StartupRole::Ordinary
    );
}

#[test]
fn expired_request_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let req = request(dir.path(), 4242, 99, 1_000);
    let alive = |pid: u32| (pid == 4242).then_some(99);
    assert!(matches!(
        startup_role(
            Ok(Some(req.clone())),
            Some(KEY),
            req.expires_at_unix_ms,
            &alive
        ),
        StartupRole::Exit { .. }
    ));
}

#[test]
fn wrong_generation_key_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let req = request(dir.path(), 4242, 99, 1_000);
    let alive = |pid: u32| (pid == 4242).then_some(99);
    assert!(matches!(
        startup_role(Ok(Some(req.clone())), Some("other-00000000"), 2_000, &alive),
        StartupRole::Exit { .. }
    ));
    assert!(matches!(
        startup_role(Ok(Some(req)), None, 2_000, &alive),
        StartupRole::Exit { .. }
    ));
}

#[test]
fn predecessor_identity_mismatch_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let req = request(dir.path(), 4242, 99, 1_000);
    let reused_pid = |pid: u32| (pid == 4242).then_some(100);
    let dead = |_pid: u32| None;
    assert!(matches!(
        startup_role(Ok(Some(req.clone())), Some(KEY), 2_000, &reused_pid),
        StartupRole::Exit { .. }
    ));
    assert!(matches!(
        startup_role(Ok(Some(req)), Some(KEY), 2_000, &dead),
        StartupRole::Exit { .. }
    ));
    assert!(matches!(
        startup_role(Err("malformed".into()), Some(KEY), 2_000, &dead),
        StartupRole::Exit { .. }
    ));
}

#[test]
fn take_startup_request_consumes_the_file_in_every_case() {
    let dir = tempfile::tempdir().unwrap();
    let alive = |pid: u32| (pid == 4242).then_some(99);
    let req = request(dir.path(), 4242, 99, 1_000);
    write_request(dir.path(), &req).unwrap();
    assert!(matches!(
        take_startup_request(dir.path(), Some(KEY), 2_000, &alive),
        StartupRole::Candidate { .. }
    ));
    assert!(!request_path(dir.path()).exists());
    write_request(dir.path(), &req).unwrap();
    assert!(matches!(
        take_startup_request(dir.path(), Some(KEY), u64::MAX, &alive),
        StartupRole::Exit { .. }
    ));
    assert!(
        !request_path(dir.path()).exists(),
        "an invalid request is deleted"
    );
    std::fs::write(request_path(dir.path()), b"not json").unwrap();
    assert!(matches!(
        take_startup_request(dir.path(), Some(KEY), 2_000, &alive),
        StartupRole::Exit { .. }
    ));
    assert!(
        !request_path(dir.path()).exists(),
        "a malformed request is deleted"
    );
    assert_eq!(
        take_startup_request(dir.path(), Some(KEY), 2_000, &alive),
        StartupRole::Ordinary
    );
}

#[test]
fn start_handover_candidate_with_a_matching_request_starts_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let req = request(dir.path(), 4242, 99, 1_000);
    write_request(dir.path(), &req).unwrap();
    let starter = CountingStarter::default();
    let lock = dir.path().join("admission.lock");
    let outcome = start_handover_candidate_with(
        dir.path(),
        &lock,
        &req,
        4242,
        &starter,
        Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(outcome, CandidateStart::Started);
    assert_eq!(starter.calls.borrow().len(), 1);
}

#[test]
fn start_handover_candidate_with_a_mismatched_nonce_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let req = request(dir.path(), 4242, 99, 1_000);
    write_request(dir.path(), &req).unwrap();
    let mut forged = req.clone();
    forged.nonce = "00".repeat(32);
    let starter = CountingStarter::default();
    let lock = dir.path().join("admission.lock");
    let outcome = start_handover_candidate_with(
        dir.path(),
        &lock,
        &forged,
        4242,
        &starter,
        Duration::from_secs(1),
    )
    .unwrap();
    assert!(matches!(outcome, CandidateStart::Refused(_)));
    assert!(starter.calls.borrow().is_empty());
}

#[test]
fn start_handover_candidate_for_a_request_written_by_another_pid_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let req = request(dir.path(), 5151, 99, 1_000);
    write_request(dir.path(), &req).unwrap();
    let starter = CountingStarter::default();
    let lock = dir.path().join("admission.lock");
    let outcome = start_handover_candidate_with(
        dir.path(),
        &lock,
        &req,
        4242,
        &starter,
        Duration::from_secs(1),
    )
    .unwrap();
    assert!(matches!(outcome, CandidateStart::Refused(_)));
    assert!(starter.calls.borrow().is_empty());
    std::fs::remove_file(request_path(dir.path())).unwrap();
    let outcome = start_handover_candidate_with(
        dir.path(),
        &lock,
        &req,
        5151,
        &starter,
        Duration::from_secs(1),
    )
    .unwrap();
    assert!(
        matches!(outcome, CandidateStart::Refused(_)),
        "no request on disk authorizes nothing"
    );
    assert!(starter.calls.borrow().is_empty());
}
