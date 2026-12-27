use super::*;
use crate::daemon::keeper_session::{OwnershipRecord, SessionOwner};
use std::cell::RefCell;

fn view(session_id: &str, generation: &str) -> KeeperSessionView {
    KeeperSessionView {
        session_id: session_id.to_string(),
        pid: 1,
        epoch: 1,
        sequence_offset: 0,
        cols: 80,
        rows: 24,
        owner: "keeper".to_string(),
        generation: generation.to_string(),
    }
}

fn keeper_record(session_id: &str, principal: &str) -> OwnershipRecord {
    OwnershipRecord {
        session_id: session_id.to_string(),
        owner: SessionOwner::Keeper,
        epoch: 3,
        cols: 80,
        rows: 24,
        pid: 4242,
        process_start_time: None,
        generation: Some("9.9.9".into()),
        created_at: 1,
        checkpoint_offset: 0,
        vault_principal: Some(principal.to_string()),
    }
}

fn refused() -> Result<Vec<KeeperSessionView>, KeeperSessionError> {
    Err(KeeperSessionError::Keeper(KeeperClientError::Io(
        std::io::ErrorKind::ConnectionRefused.into(),
    )))
}

/// A socket nothing listens on, with a keeper job that runs no process: the keeper is gone, so
/// its records are written off (principals queued) and the stale socket is removed.
#[test]
fn a_stale_socket_with_no_keeper_process_writes_off_the_keeper_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let store = OwnershipStore::in_runtime_dir(dir.path());
    store.record(keeper_record("a", "ferryx::a")).unwrap();
    store.set_keeper_enabled(true).unwrap();
    let socket = dir.path().join("keeper.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

    let gone = match discover(&store, &socket, refused, || Some(Ok(None))).unwrap() {
        KeeperDiscovery::Gone(gone) => gone,
        KeeperDiscovery::Live(live) => panic!("a live keeper was reported: {live:?}"),
    };
    assert_eq!(gone.vanished, vec!["a".to_string()]);
    assert_eq!(gone.vanished_principals, vec!["ferryx::a".to_string()]);
    let table = store.load().unwrap();
    assert!(table.keeper_owned().is_empty());
    assert!(table.pending_vault_revocations.contains("ferryx::a"));
    assert!(!socket.exists(), "the stale socket is removed");
    let flag = clear_keeper_routing(&store).unwrap();
    assert!(!flag.is_active());
    assert!(!store.load().unwrap().keeper_ownership_enabled);
}

/// Without proof the keeper is gone (its job still runs a pid, cannot be asked, or there is no
/// job), a refused connect stays a discovery failure and the table is left as it was.
#[test]
fn a_refused_connect_without_proof_of_a_gone_keeper_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = OwnershipStore::in_runtime_dir(dir.path());
    store.record(keeper_record("a", "ferryx::a")).unwrap();
    let socket = dir.path().join("keeper.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let job_answers: [fn() -> JobPidAnswer; 3] = [
        || Some(Ok(Some(77))),
        || Some(Err("launchctl print failed".into())),
        || None,
    ];
    for job_pid in job_answers {
        assert!(matches!(
            discover(&store, &socket, refused, job_pid),
            Err(KeeperStartupError::Discovery { .. })
        ));
        assert_eq!(store.load().unwrap().keeper_owned().len(), 1);
        assert!(socket.exists());
    }
    let protocol = || -> Result<Vec<KeeperSessionView>, KeeperSessionError> {
        Err(KeeperSessionError::Keeper(KeeperClientError::Protocol(
            "bad".into(),
        )))
    };
    assert!(discover(&store, &socket, protocol, || Some(Ok(None))).is_err());
    assert_eq!(store.load().unwrap().keeper_owned().len(), 1);
}

#[test]
fn every_keeper_session_is_attached_before_new_sessions_are_routed_to_the_daemon() {
    let discovered = vec![view("a", "9.9.9"), view("b", "9.9.9"), view("c", "9.9.8")];
    let order = RefCell::new(Vec::new());
    let (attachment, outcome) = attach_then_route_new_sessions_to_daemon(
        &discovered,
        &|session_id| {
            order.borrow_mut().push(format!("attach:{session_id}"));
            Ok(())
        },
        &|| {
            order.borrow_mut().push("route-to-daemon".to_string());
            Ok(())
        },
    );

    // The whole contract is here: every attach precedes the flag write.
    assert_eq!(
        order.borrow().to_vec(),
        vec![
            "attach:a".to_string(),
            "attach:b".to_string(),
            "attach:c".to_string(),
            "route-to-daemon".to_string(),
        ]
    );
    assert_eq!(
        attachment.attached,
        vec!["a".to_string(), "b".to_string(), "c".to_string()]
    );
    assert!(attachment.unserved.is_empty());
    assert_eq!(
        outcome.expect("clearing the flag is a success"),
        crate::daemon::keeper_session::ActivationOutcome::Suppressed { keeper_sessions: 3 }
    );
}

#[test]
fn a_session_that_cannot_attach_is_reported_and_never_counted_as_served() {
    let discovered = vec![view("live", "9.9.9"), view("gone", "9.9.9")];
    let (attachment, outcome) = attach_then_route_new_sessions_to_daemon(
        &discovered,
        &|session_id| {
            if session_id == "gone" {
                return Err(KeeperSessionError::NotKeeperOwned {
                    session_id: session_id.to_string(),
                });
            }
            Ok(())
        },
        &|| Ok(()),
    );
    assert_eq!(attachment.attached, vec!["live".to_string()]);
    assert_eq!(attachment.unserved.len(), 1);
    assert_eq!(attachment.unserved[0].0, "gone");
    // The count is what is actually served, not what was discovered.
    assert_eq!(
        outcome.expect("still a success"),
        crate::daemon::keeper_session::ActivationOutcome::Suppressed { keeper_sessions: 1 }
    );
}

#[test]
fn a_refused_flag_write_is_typed_and_leaves_the_attached_sessions_in_place() {
    let discovered = vec![view("a", "9.9.9")];
    let (attachment, outcome) =
        attach_then_route_new_sessions_to_daemon(&discovered, &|_session_id: &str| Ok(()), &|| {
            Err("permission denied".to_string())
        });
    assert_eq!(attachment.attached, vec!["a".to_string()]);
    let refusal = outcome.expect_err("the write failed");
    assert!(matches!(
        refusal,
        KeeperStartupError::OwnershipWriteRefused { .. }
    ));
    let text = refusal.to_string();
    assert!(text.contains("KEEPER_OWNERSHIP_WRITE_REFUSED"), "{text}");
    assert!(text.contains("permission denied"), "{text}");
}
