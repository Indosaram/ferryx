//! Silent loss of a published direct path: the liveness watch closes the connection, the route
//! falls back, and an in-flight idempotent request is answered by the relay within 3 s.
use crate::paired_host::direct::cert::generate_ephemeral_cert;
use crate::paired_host::direct::datagram::{spawn_datagram_reader, DatagramMux};
use crate::paired_host::direct::quic::create_quic_endpoint;
use crate::paired_host::direct_connect::*;
use crate::paired_host::client::{MachineClient, Operation, OperationRequest, OperationResult};
use crate::paired_host::direct::bridge::bridge_quic_connection_to_tcp;
use crate::paired_host::direct::quic::LIVENESS_DEADLINE;
use crate::paired_host::direct_route::{RouteState, GLOBAL_DIRECT_ROUTES};
use crate::paired_host::service::{PairRequest, PairedHostService, Secret};
use axum::{routing::get, Json, Router};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

/// Upper bound on every wait, so a regression fails instead of hanging.
const LIMIT: Duration = Duration::from_secs(10);
/// IS-2: a lost direct path hands requests back to the relay within this bound.
const FALLBACK_BOUND: Duration = Duration::from_secs(3);

fn caps() -> serde_json::Value {
    json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["directoryBrowseV1","machineWorkspaceV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}})
}

async fn serve(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (
        addr,
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    )
}

/// A UDP relay between the client and the host endpoints that drops every packet in both
/// directions once `blackhole` is set: the path goes silent without any close or ICMP signal.
struct BlackholeProxy {
    addr: SocketAddr,
    blackhole: Arc<AtomicBool>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl BlackholeProxy {
    async fn start(host: SocketAddr) -> Self {
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        back.connect(host).await.unwrap();
        let addr = front.local_addr().unwrap();
        let blackhole = Arc::new(AtomicBool::new(false));
        let client = Arc::new(OnceLock::<SocketAddr>::new());
        let upstream = {
            let (front, back, blackhole, client) = (
                front.clone(),
                back.clone(),
                blackhole.clone(),
                client.clone(),
            );
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_535];
                loop {
                    let Ok((n, from)) = front.recv_from(&mut buf).await else {
                        continue;
                    };
                    let _ = client.set(from);
                    if !blackhole.load(Ordering::SeqCst) {
                        let _ = back.send(&buf[..n]).await;
                    }
                }
            })
        };
        let downstream = {
            let blackhole = blackhole.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_535];
                loop {
                    let Ok(n) = back.recv(&mut buf).await else {
                        continue;
                    };
                    if let (false, Some(to)) = (blackhole.load(Ordering::SeqCst), client.get()) {
                        let _ = front.send_to(&buf[..n], to).await;
                    }
                }
            })
        };
        Self {
            addr,
            blackhole,
            tasks: [upstream, downstream],
        }
    }
}

impl Drop for BlackholeProxy {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// A pinned QUIC connection from a client endpoint through `proxy` to a host endpoint whose
/// bridge forwards streams to a gateway, the way `direct_host_task` serves a direct peer.
struct DirectPair {
    proxy: BlackholeProxy,
    host_endpoint: quinn::Endpoint,
    host_tasks: [tokio::task::AbortHandle; 2],
}

impl DirectPair {
    fn close_host(self) {
        for task in &self.host_tasks {
            task.abort();
        }
        self.host_endpoint.close(0u32.into(), b"done");
    }
}

async fn direct_pair(gateway: SocketAddr) -> (DirectPair, quinn::Connection, quinn::Endpoint) {
    let host_cert = generate_ephemeral_cert().unwrap();
    let client_cert = generate_ephemeral_cert().unwrap();
    let host_endpoint = create_quic_endpoint(
        std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
        &host_cert,
        &client_cert.cert_der,
        true,
    )
    .unwrap();
    let proxy = BlackholeProxy::start(host_endpoint.local_addr().unwrap()).await;
    let client_endpoint = create_quic_endpoint(
        std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
        &client_cert,
        &host_cert.cert_der,
        false,
    )
    .unwrap();
    let accept = async {
        host_endpoint
            .accept()
            .await
            .expect("host endpoint open")
            .await
            .expect("host handshake")
    };
    let connect = async {
        client_endpoint
            .connect(proxy.addr, QUIC_SERVER_NAME)
            .unwrap()
            .await
            .expect("client handshake")
    };
    let (host_conn, client_conn) = tokio::join!(accept, connect);
    let bridge = bridge_quic_connection_to_tcp(host_conn.clone(), gateway);
    let reader = spawn_datagram_reader(host_conn, DatagramMux::new());
    let pair = DirectPair {
        proxy,
        host_endpoint,
        host_tasks: [bridge.abort_handle(), reader.abort_handle()],
    };
    (pair, client_conn, client_endpoint)
}

#[tokio::test]
async fn blackholed_direct_route_falls_back_to_relay_within_3s() {
    let relay_hits = Arc::new(AtomicUsize::new(0));
    let relay_gateway = {
        let hits = relay_hits.clone();
        Router::new().route(
            "/api/v1/capabilities",
            get(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(caps())
                }
            }),
        )
    };
    let relay = crate::paired_host::test_e2e_relay::MockE2eRelay::spawn_with_relay_delay(
        "a",
        relay_gateway,
        Duration::from_millis(25),
    )
    .await;
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = service
        .pair(PairRequest {
            relay_origin: relay.origin.clone(),
            pin: Secret("fixture".into()),
            display_label: "fixture".into(),
        })
        .await
        .unwrap();

    // The host gateway takes the request and never answers: it is in flight when the path dies.
    let (arrived_tx, mut arrived) = tokio::sync::mpsc::unbounded_channel();
    let direct_gateway = relay
        .spawn_direct(Router::new().route(
            "/api/v1/capabilities",
            get(move || {
                let _ = arrived_tx.send(());
                std::future::pending::<Json<serde_json::Value>>()
            }),
        ))
        .await;
    let (pair, conn, client_endpoint) = direct_pair(direct_gateway.addr).await;
    let (origin, conn, guard) = expose_on_loopback(conn, client_endpoint).await.unwrap();
    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    let epoch = GLOBAL_DIRECT_ROUTES
        .begin_attempt(&host.host_id, Instant::now())
        .expect("fresh route admits an attempt");
    assert!(GLOBAL_DIRECT_ROUTES.publish(&host.host_id, epoch, origin, guard));
    let hold = {
        let host_id = host.host_id.clone();
        tokio::spawn(async move {
            hold_direct_route(&GLOBAL_DIRECT_ROUTES, &host_id, epoch, &conn).await;
        })
    };

    let request = {
        let (service, host) = (service.clone(), host.clone());
        tokio::spawn(async move {
            MachineClient::new()
                .execute(
                    &service,
                    OperationRequest {
                        host_id: host.host_id.clone(),
                        generation: host.generation,
                        operation: Operation::Capabilities,
                    },
                )
                .await
        })
    };
    tokio::time::timeout(LIMIT, arrived.recv())
        .await
        .expect("request reaches the host over the direct path")
        .unwrap();
    let relay_before = relay_hits.load(Ordering::SeqCst);
    pair.proxy.blackhole.store(true, Ordering::SeqCst);
    let silenced = Instant::now();

    let response = tokio::time::timeout(LIMIT, request)
        .await
        .expect("in-flight request ends once the silent path is detected")
        .unwrap()
        .expect("idempotent request is answered over the relay");
    let elapsed = silenced.elapsed();
    println!("blackhole_fallback_ms={}", elapsed.as_millis());
    assert!(matches!(response.result, OperationResult::Capabilities(_)));
    assert!(
        elapsed <= FALLBACK_BOUND,
        "fell back after {elapsed:?}, bound {FALLBACK_BOUND:?}"
    );
    assert_eq!(
        relay_hits.load(Ordering::SeqCst) - relay_before,
        1,
        "exactly one relay retry"
    );
    assert!(
        arrived.try_recv().is_err(),
        "the request is never resent over the dead direct path"
    );
    tokio::time::timeout(LIMIT, hold)
        .await
        .expect("route holder sees the connection end")
        .unwrap();
    assert_eq!(GLOBAL_DIRECT_ROUTES.state(&host.host_id), RouteState::Relay);
    assert_eq!(GLOBAL_DIRECT_ROUTES.origin_for(&host.host_id), None);

    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    pair.close_host();
    direct_gateway.shutdown().await;
    relay.shutdown().await;
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

/// The watch must not cut a healthy but idle route: its probes keep drawing ACKs.
#[tokio::test]
async fn quiet_direct_route_outlives_the_liveness_deadline() {
    let (gateway, gateway_task) = serve(Router::new()).await;
    let (pair, conn, client_endpoint) = direct_pair(gateway).await;
    let (_origin, conn, guard) = expose_on_loopback(conn, client_endpoint).await.unwrap();
    // Time is the behaviour under test: no close may arrive across two full deadlines.
    let closed = tokio::time::timeout(LIVENESS_DEADLINE * 2, conn.closed()).await;
    assert!(closed.is_err(), "idle route was closed: {closed:?}");
    drop(guard);
    pair.close_host();
    gateway_task.abort();
}
