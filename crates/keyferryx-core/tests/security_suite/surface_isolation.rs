//! Section A: Surface isolation and capability degradation attacks.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::time::timeout;

use super::canary::assert_no_canary;
#[cfg(unix)]
use super::harness::roundtrip;
use super::harness::{accepting, error_code, request, SecurityHarness, STEP};

#[cfg(unix)]
#[tokio::test]
async fn agent_socket_rejects_every_owner_method_with_method_not_available() {
    // Given: a running broker holding a canary secret.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    harness.seed_canary_item();
    let owner_methods = [
        "reveal",
        "approvals.decide",
        "policy.set",
        "policy.apply",
        "import",
        "device.add",
        "device.remove",
        "audit.tail",
        "audit.verify",
        "revoke.all",
        "revoke",
        "item.add",
        "item.update",
        "item.delete",
        "session.mint",
        "session.revoke",
        "owner_reveal",
        "owner_decide",
    ];
    let frames: Vec<String> = owner_methods
        .iter()
        .enumerate()
        .map(|(idx, method)| {
            request(
                &format!("m-{idx}"),
                method,
                json!({ "item": harness.item.to_string(), "approve": true }),
            )
        })
        .collect();
    // When: every owner method is sent over the agent socket.
    let replies = roundtrip(&harness.agent_socket(), &frames).await;
    // Then: every single method is rejected with METHOD_NOT_AVAILABLE and zero canary.
    assert_eq!(replies.len(), owner_methods.len());
    for (method, reply) in owner_methods.iter().zip(&replies) {
        assert_eq!(
            error_code(reply),
            "METHOD_NOT_AVAILABLE",
            "owner method `{method}` must be unavailable on agent socket"
        );
        assert!(reply.result.is_none());
    }
    harness.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn forged_and_revoked_capabilities_degrade_to_anonymous() {
    // Given: a broker with one minted capability and one forged random capability.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    harness.seed_canary_item();
    let minted = harness
        .broker
        .owner_mint_session_capability("agent:sec:lane-1")
        .expect("mint capability");
    let forged = "Zm9yZ2VkLWNhcGFiaWxpdHktdG9rZW4tbmV2ZXItaXNzdWVk";
    // When: hello is sent with forged capability, then minted, then after revocation.
    let before_revoke = roundtrip(
        &harness.agent_socket(),
        &[
            request("forged", "hello", json!({ "capability": forged })),
            request("minted", "hello", json!({ "capability": minted })),
        ],
    )
    .await;
    harness
        .broker
        .owner_revoke_session_capability("agent:sec:lane-1")
        .expect("revoke capability");
    let after_revoke = roundtrip(
        &harness.agent_socket(),
        &[request("revoked", "hello", json!({ "capability": minted }))],
    )
    .await;
    // Then: forged and revoked capabilities degrade to anonymous; minted authenticates before revoke.
    assert_eq!(
        before_revoke[0].result.as_ref().expect("forged reply")["principal"],
        json!("anonymous")
    );
    assert_eq!(
        before_revoke[1].result.as_ref().expect("minted reply")["principal"],
        json!("agent:sec:lane-1")
    );
    assert_eq!(
        after_revoke[0].result.as_ref().expect("revoked reply")["principal"],
        json!("anonymous")
    );
    harness.stop().await;
}

#[tokio::test]
async fn tcp_surface_rejects_missing_or_forged_transport_token() {
    // Given: a broker serving TCP agent transport with a 32-byte transport token.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    harness.seed_canary_item();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let expected = harness.broker.transport_token().to_owned();
    let server = tokio::spawn({
        let broker = Arc::clone(&harness.broker);
        async move {
            let (stream, _) = listener.accept().await.expect("accept tcp");
            let _ = keyferryx_core::service::agent::serve_tcp(broker, stream, expected).await;
        }
    });
    let stream = timeout(STEP, tokio::net::TcpStream::connect(addr))
        .await
        .expect("connect within bound")
        .expect("tcp connect");
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    // When: status (no hello) and hello with forged token are sent.
    let frames = [
        request("no-hello", "status", json!({})),
        request(
            "bad-token",
            "hello",
            json!({ "transport_token": "00000000000000000000000000000000" }),
        ),
    ];
    for frame in &frames {
        writer
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write tcp frame");
        writer.flush().await.expect("flush tcp frame");
        let mut reply_line = String::new();
        timeout(STEP, reader.read_line(&mut reply_line))
            .await
            .expect("reply within bound")
            .expect("read tcp reply");
        assert_no_canary("tcp reply", reply_line.as_bytes());
        let reply: keyferryx_core::service::Reply =
            serde_json::from_str(&reply_line).expect("parse tcp reply");
        // Then: every unauthenticated call fails with UNAUTHORIZED.
        assert_eq!(error_code(&reply), "UNAUTHORIZED");
    }
    drop(writer);
    drop(reader);
    harness.stop().await;
    let _ = server.await;
}
