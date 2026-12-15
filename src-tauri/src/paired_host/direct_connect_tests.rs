use super::*;
use axum::{http::StatusCode, routing::post, Json, Router};

fn attempt(base_url: String) -> DirectAttempt {
    DirectAttempt {
        host_id: "host".into(),
        base_url,
        bearer: "token".into(),
        own_machine_id: "client-machine".into(),
        host_machine_id: "host-machine".into(),
        signing_key: SigningKey::from_bytes(&[1; 32]),
        host_key: SigningKey::from_bytes(&[2; 32]).verifying_key(),
    }
}

fn envelope() -> DirectOfferEnvelope {
    let key = SigningKey::from_bytes(&[1; 32]);
    DirectOfferEnvelope {
        version: 1,
        source_machine_id: "client-machine".into(),
        target_machine_id: "host-machine".into(),
        offer: DirectConnectionOffer::new(
            offer_session_id("client-machine", "host-machine"),
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 4000),
            vec![1; 16],
            [3; 32],
            DirectRole::Initiator,
            &key,
        ),
    }
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}/host/abc")
}

#[test]
fn offer_url_keeps_relay_host_prefix() {
    let url = offer_url("https://relay.example.com/host/abc").unwrap();
    assert_eq!(
        url.as_str(),
        "https://relay.example.com/host/abc/api/v1/direct/offer"
    );
    let trailing = offer_url("https://relay.example.com/host/abc/").unwrap();
    assert_eq!(trailing.path(), "/host/abc/api/v1/direct/offer");
}

#[tokio::test]
async fn older_host_without_the_route_means_unsupported() {
    let base = serve(Router::new()).await;
    let err = post_offer(&reqwest::Client::new(), &attempt(base), &envelope())
        .await
        .unwrap_err();
    assert_eq!(err, DirectConnectError::Unsupported);
}

#[tokio::test]
async fn forbidden_offer_stays_on_relay() {
    let router = Router::new().route(
        "/host/abc/api/v1/direct/offer",
        post(|| async { StatusCode::FORBIDDEN }),
    );
    let base = serve(router).await;
    let err = post_offer(&reqwest::Client::new(), &attempt(base), &envelope())
        .await
        .unwrap_err();
    assert_eq!(err, DirectConnectError::Unsupported);
}

#[tokio::test]
async fn unpaid_relay_offer_means_unsupported_not_transport() {
    // The relay answers 402 when this account has no direct entitlement. It is answering, so the
    // host is not unreachable — classifying this as a transport failure made every retry log a
    // network fault and hid the real cause. It must stay on relay like any other "no direct".
    let router = Router::new().route(
        "/host/abc/api/v1/direct/offer",
        post(|| async { StatusCode::PAYMENT_REQUIRED }),
    );
    let base = serve(router).await;
    let err = post_offer(&reqwest::Client::new(), &attempt(base), &envelope())
        .await
        .unwrap_err();
    assert_eq!(err, DirectConnectError::Unsupported);
}

#[tokio::test]
async fn garbage_answer_is_untrusted() {
    let router = Router::new().route(
        "/host/abc/api/v1/direct/offer",
        post(|| async { Json(serde_json::json!({ "version": 1, "answer": "nope" })) }),
    );
    let base = serve(router).await;
    let err = post_offer(&reqwest::Client::new(), &attempt(base), &envelope())
        .await
        .unwrap_err();
    assert_eq!(err, DirectConnectError::Untrusted);
}

#[tokio::test]
async fn unreachable_host_is_a_transport_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let err = post_offer(
        &reqwest::Client::new(),
        &attempt(format!("http://{addr}")),
        &envelope(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, DirectConnectError::Transport(_)));
}

#[test]
fn symmetric_nat_skip_requires_both_ends() {
    use NatClass::{EndpointDependent, EndpointIndependent, Unknown};

    // Both ends map per destination: skipped with the typed reason, counted as symmetric_nat.
    let skipped = check_nat_pair(EndpointDependent, EndpointDependent).unwrap_err();
    assert_eq!(skipped, DirectConnectError::SymmetricNat);
    assert_eq!(
        DirectFailureReason::from_connect_error(&skipped).as_str(),
        "symmetric_nat"
    );

    // One symmetric end against a cone end, either way round, is still attempted, and so is any
    // pair with an unknown end (an old host publishes no class at all).
    for (own, host) in [
        (EndpointDependent, EndpointIndependent),
        (EndpointIndependent, EndpointDependent),
        (EndpointDependent, Unknown),
        (Unknown, EndpointDependent),
        (Unknown, Unknown),
        (EndpointIndependent, EndpointIndependent),
    ] {
        assert_eq!(
            check_nat_pair(own, host),
            Ok(()),
            "{own:?} -> {host:?} must be attempted"
        );
    }

    // A capabilities document without `directNatClass` reads as unknown, never as symmetric.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Capabilities {
        #[serde(default)]
        direct_nat_class: NatClass,
    }
    let old: Capabilities = serde_json::from_str("{}").unwrap();
    assert_eq!(old.direct_nat_class, Unknown);
    assert_eq!(
        check_nat_pair(EndpointDependent, old.direct_nat_class),
        Ok(())
    );
}

#[test]
fn nat_diagnosis_reports_classes_and_blocked_udp() {
    use std::net::{Ipv4Addr, SocketAddrV4};
    let addr = |port| Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), port));

    let cone = NatDiagnosis::from_mapped(&[addr(40000), addr(40000)]);
    assert_eq!(
        serde_json::to_value(&cone).unwrap(),
        serde_json::json!({
            "servers": DEFAULT_STUN_SERVERS,
            "mapped_v4": ["203.0.113.7:40000", "203.0.113.7:40000"],
            "mapping": "endpoint_independent",
            "udp_out": "ok",
        })
    );
    let symmetric = NatDiagnosis::from_mapped(&[addr(40000), addr(40001)]);
    assert_eq!(symmetric.mapping, NatClass::EndpointDependent);
    let half = NatDiagnosis::from_mapped(&[addr(40000), None]);
    assert_eq!(
        (half.mapping, half.udp_out),
        (NatClass::Unknown, UdpOut::Ok)
    );
    let blocked = NatDiagnosis::from_mapped(&[None, None]);
    assert_eq!(
        serde_json::to_value(&blocked).unwrap()["udp_out"],
        "blocked"
    );
    assert_eq!(blocked.mapping, NatClass::Unknown);
}
