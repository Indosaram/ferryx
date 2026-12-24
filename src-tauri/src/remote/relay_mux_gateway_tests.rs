//! The mux tunnel serving a real axum gateway to the paired-host HTTP client.

use ferryx_remote_core::relay_mux::RelayMuxClient;
use ferryx_remote_core::session_transport::serve_secure_gateway;
use ferryx_remote_core::test_support::encrypted_pair;
use std::time::Duration;

/// A paired HTTP request over a mux channel must reach a real gateway and get its answer.
/// The gateway is the daemon's axum server, whose hyper HTTP/1 connection treats a read EOF
/// before the response as an aborted request: a client that half-closed the channel after
/// writing the request never received a response, and every paired request fell back to a
/// new legacy relay session.
#[tokio::test]
async fn a_paired_http_request_over_mux_is_answered_by_an_axum_gateway() {
    let app = axum::Router::new().route(
        "/api/v1/health",
        axum::routing::get(|| async {
            // A handler still running when the request's channel would have been half-closed,
            // as any real paired route is. The fixed code passes whatever this latency is.
            tokio::time::sleep(Duration::from_millis(20)).await;
            axum::Json(serde_json::json!({ "ok": true }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (client_secure, server_secure) = encrypted_pair().await;
    let server_task = tokio::spawn(async move {
        serve_secure_gateway(server_secure, move || async move {
            tokio::net::TcpStream::connect(addr).await
        })
        .await
    });
    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .expect("mux handshake");

    for _ in 0..3 {
        let mut stream = mux.open_stream().unwrap();
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            crate::paired_host::secure_http::mux_http_request(
                &mut stream,
                "GET",
                "/api/v1/health",
                &[],
                None,
                64 * 1024,
            ),
        )
        .await
        .expect("the gateway answers")
        .map_err(|(error, _)| error.code)
        .expect("a response, not a dropped connection");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, br#"{"ok":true}"#);
    }
    assert!(mux.is_live());
    mux.mark_dead();
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}
