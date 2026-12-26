use super::*;

#[test]
fn a_failed_transfer_done_is_recorded_and_the_reply_is_an_error() {
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    drop(peer);
    let mut failures = Vec::new();
    let transfer_id = uuid::Uuid::new_v4().to_string();
    let done = send_transfer_done_recorded(&stream, &transfer_id, 3, &mut failures);
    assert!(
        !done,
        "a closed candidate stream cannot receive TRANSFER_DONE"
    );
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].starts_with("transfer done not sent"),
        "{failures:?}"
    );
    match transfer_sessions_reply(done, 2, 2, &failures) {
        DaemonResponse::Error { message, .. } => {
            assert!(message.contains("2 of 2"), "{message}")
        }
        other => panic!("a failed TRANSFER_DONE must not answer TransferSessionsOk: {other:?}"),
    }
}

#[test]
fn a_delivered_transfer_done_answers_transfer_sessions_ok() {
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut failures = Vec::new();
    let transfer_id = uuid::Uuid::new_v4().to_string();
    assert!(
        send_transfer_done_recorded(&stream, &transfer_id, 1, &mut failures),
        "{failures:?}"
    );
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        crate::daemon::handover_socket::recv_session_with_owner(&peer)
            .unwrap()
            .is_none(),
        "the candidate reads TRANSFER_DONE"
    );
    assert!(matches!(
        transfer_sessions_reply(true, 1, 1, &failures),
        DaemonResponse::TransferSessionsOk {
            transferred_count: 1,
            requested_count: 1
        }
    ));
}
