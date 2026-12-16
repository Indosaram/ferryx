#![cfg(unix)]
use super::*;
use crate::ssh::bridge::BridgeConnection;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(10);

/// A mux with no transport behind it whose frames go to `outbound`.
fn idle_mux(outbound: mpsc::Sender<MuxFrame>) -> Arc<HostMux> {
    Arc::new(HostMux {
        outbound,
        channels: std::sync::Mutex::new(Channels {
            next_id: 1,
            inbound: HashMap::new(),
            open_streams: 0,
            dead: false,
            idle_since: None,
            last_inbound: Instant::now(),
        }),
        _transport: std::sync::Mutex::new(None),
    })
}

#[test]
fn mux_frames_encode_length_channel_and_kind() {
    let bytes = encode_mux_frame(&MuxFrame {
        channel: 7,
        kind: MuxKind::Data,
        payload: vec![1, 2, 3],
    });
    assert_eq!(bytes, [0, 0, 0, 8, 0, 0, 0, 7, 3, 1, 2, 3]);
}

#[tokio::test]
async fn mux_frames_round_trip_through_the_reader() {
    let frame = MuxFrame {
        channel: 3,
        kind: MuxKind::Close,
        payload: b"bye".to_vec(),
    };
    let bytes = encode_mux_frame(&frame);
    let mut reader = bytes.as_slice();
    assert_eq!(read_frame_async(&mut reader).await.unwrap(), Some(frame));
    assert_eq!(read_frame_async(&mut reader).await.unwrap(), None);
    let mut unknown = &[0, 0, 0, 5, 0, 0, 0, 1, 9][..];
    assert!(read_frame_async(&mut unknown).await.is_err());
}

#[tokio::test]
async fn transport_loss_fails_every_open_connection() {
    let (client_read, helper_write) = std::io::pipe().unwrap();
    let (helper_read, client_write) = std::io::pipe().unwrap();
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(client_read.into()).unwrap();
    let writer = tokio::net::unix::pipe::Sender::from_owned_fd(client_write.into()).unwrap();
    let mux = HostMux::start(writer, tokio::io::BufReader::new(reader), None);
    let mut first = BridgeConnection::from_mux_stream(mux.open_stream().await.unwrap());
    let mut second = BridgeConnection::from_mux_stream(mux.open_stream().await.unwrap());
    drop(helper_write);
    drop(helper_read);

    let a = tokio::time::timeout(BOUND, first.handshake())
        .await
        .unwrap();
    let b = tokio::time::timeout(BOUND, second.handshake())
        .await
        .unwrap();
    assert!(a.is_err() && b.is_err(), "{a:?} {b:?}");
    tokio::time::timeout(BOUND, async {
        while mux.alive() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("mux marks itself dead after transport loss");
    assert!(matches!(
        mux.open_stream().await,
        Err(BridgeError::ConnectionClosed)
    ));
}

#[test]
fn only_a_usage_error_without_mux_means_unsupported() {
    assert!(is_unsupported_mux(
        "Usage: ferryx-remote-helper start|daemon --root <private-root> --host-id <id> | bridge --stdio [--root <private-root>]"
    ));
    assert!(!is_unsupported_mux(
        "Usage: ferryx-remote-helper start|daemon --root <private-root> --host-id <id> | bridge --stdio|--mux [--root <private-root>]"
    ));
    assert!(!is_unsupported_mux("Permission denied (publickey)."));
    assert!(!is_unsupported_mux(""));
}

fn test_key(name: &str) -> MuxKey {
    MuxKey {
        connection: ConnectionKey::of(&crate::ssh::SshHost {
            os: None,
            id: name.into(),
            label: name.into(),
            hostname: format!("{name}.test"),
            username: None,
            port: None,
            identity_file: Some("/tmp/ferryx-test-identity".into()),
            jump_host: None,
            source: crate::ssh::SshHostSource::Manual,
            auth_method: crate::ssh::SshAuthMethod::Key,
            disabled: None,
            shell: None,
        }),
        root: format!("/tmp/{name}"),
    }
}

#[tokio::test]
async fn callers_queued_behind_a_failed_dial_share_its_error() {
    let key = test_key("failed-dial");
    let dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let released = Arc::new(Mutex::new(Some(released)));
    let mut tasks = Vec::new();
    for _ in 0..5 {
        let (key, dials, released) = (key.clone(), Arc::clone(&dials), Arc::clone(&released));
        tasks.push(tokio::spawn(async move {
            open_stream_with(key, || async move {
                dials.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(wait) = released.lock().await.take() {
                    let _ = wait.await;
                }
                Err(DialError::Bridge(BridgeError::ConnectionClosed))
            })
            .await
        }));
    }
    tokio::task::yield_now().await;
    release.send(()).unwrap();
    for task in tasks {
        assert!(task.await.unwrap().is_err());
    }
    assert_eq!(
        dials.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a failure is not redialed by every waiter"
    );

    let later = open_stream_with(key, || async { Err(DialError::Unsupported) }).await;
    assert!(
        matches!(later, Ok(Acquired::Legacy)),
        "a later caller dials again"
    );
}

#[tokio::test]
async fn open_waits_for_outbound_backpressure_and_release_delivers_close() {
    let (outbound, mut outbound_rx) = mpsc::channel(1);
    // Saturate the bounded outbound queue to simulate bursty traffic from other panes.
    outbound
        .send(MuxFrame {
            channel: 99,
            kind: MuxKind::Data,
            payload: vec![1, 2, 3],
        })
        .await
        .unwrap();

    let mux = idle_mux(outbound.clone());

    let opener = {
        let mux = Arc::clone(&mux);
        tokio::spawn(async move { mux.open_stream().await })
    };

    // Drain the filler frame; the waiting open must now proceed and emit MuxKind::Open.
    let filler = tokio::time::timeout(BOUND, outbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((filler.channel, filler.kind), (99, MuxKind::Data));

    let stream = tokio::time::timeout(BOUND, opener)
        .await
        .unwrap()
        .unwrap()
        .expect("open must wait for backpressure instead of failing with ConnectionClosed");
    let open_frame = tokio::time::timeout(BOUND, outbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let ch = stream.channel();
    assert_eq!((open_frame.channel, open_frame.kind), (ch, MuxKind::Open));

    // Saturate outbound again before dropping the stream; release must still deliver Close.
    outbound
        .send(MuxFrame {
            channel: 99,
            kind: MuxKind::Data,
            payload: vec![4, 5, 6],
        })
        .await
        .unwrap();
    drop(stream);

    let filler2 = tokio::time::timeout(BOUND, outbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((filler2.channel, filler2.kind), (99, MuxKind::Data));
    let close_frame = tokio::time::timeout(BOUND, outbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (close_frame.channel, close_frame.kind),
        (ch, MuxKind::Close)
    );
}

#[tokio::test]
async fn invalidate_key_evicts_live_mux_and_preserves_legacy() {
    let live_key = test_key("invalidate-live");
    let (outbound, _outbound_rx) = mpsc::channel(1);
    let mux = idle_mux(outbound);
    REGISTRY
        .slots
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(live_key.clone(), Slot::Live(Arc::clone(&mux)));
    assert!(mux.alive());

    invalidate_key(&live_key);
    assert!(!mux.alive(), "invalidated mux must be marked dead");
    assert!(existing_slot(&live_key).is_none());

    let legacy_key = test_key("invalidate-legacy");
    REGISTRY
        .slots
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(legacy_key.clone(), Slot::Legacy(Instant::now()));
    invalidate_key(&legacy_key);
    assert!(matches!(
        existing_slot(&legacy_key),
        Some(ExistingSlot::Legacy)
    ));
    REGISTRY
        .slots
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&legacy_key);
}
