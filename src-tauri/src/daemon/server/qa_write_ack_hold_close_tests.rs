use std::time::Duration;

fn connection() -> (
    tokio::io::DuplexStream,
    tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
) {
    let (client, server) = tokio::io::duplex(64);
    let (read_half, write_half) = tokio::io::split(server);
    (client, tokio::io::BufReader::new(read_half), write_half)
}

#[tokio::test]
async fn held_ack_is_dropped_when_connection_closes() {
    let session = "qa-hold-close-on-disconnect";
    let hold = crate::ipc::qa_barrier::write_ack_hold();
    hold.arm(session);
    let mut applied = hold.subscribe_applied();
    let (client, mut reader, _write_half) = connection();
    let parked =
        tokio::spawn(async move { super::qa_hold_write_ack(session, &mut reader).await });
    // The write-applied event proves the task reached the park.
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), applied.recv())
            .await
            .unwrap()
            .unwrap();
        if event.session_id == session {
            break;
        }
    }
    assert!(
        !parked.is_finished(),
        "nothing released the hold and the client is still connected"
    );
    drop(client);
    let deliver = tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("connection close must end the park")
        .unwrap();
    assert!(!deliver, "WriteOk must be dropped for a closed connection");
    assert!(
        hold.release(session),
        "close does not disarm; explicit release still does"
    );
}

#[tokio::test]
async fn held_ack_is_delivered_on_release_while_connected() {
    let session = "qa-hold-release-connected";
    let hold = crate::ipc::qa_barrier::write_ack_hold();
    hold.arm(session);
    let mut applied = hold.subscribe_applied();
    let (_client, mut reader, _write_half) = connection();
    let parked =
        tokio::spawn(async move { super::qa_hold_write_ack(session, &mut reader).await });
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), applied.recv())
            .await
            .unwrap()
            .unwrap();
        if event.session_id == session {
            break;
        }
    }
    assert!(hold.release(session));
    let deliver = tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .unwrap()
        .unwrap();
    assert!(deliver);
}
