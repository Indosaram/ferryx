//! Section C (part 1): HTTP host, scheme, private/metadata IP, and redirect attacks.

use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::service::{BrokerError, Envelope, Principal};
use serde_json::{json, Value};
use tokio::time::timeout;
use wiremock::matchers::{header, method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

use super::canary::{assert_no_canary, CANARY};
use super::harness::{accepting, SecurityHarness, STEP};

pub(crate) const HEADER: &str = "Authorization";

struct NoSecretHeader(String);

impl Match for NoSecretHeader {
    fn matches(&self, request: &Request) -> bool {
        request
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some(self.0.as_str())
    }
}

pub(crate) fn mock_host(server: &MockServer) -> String {
    server
        .uri()
        .strip_prefix("http://")
        .expect("http mock uri")
        .split(':')
        .next()
        .expect("host")
        .to_owned()
}

fn uri_with_host(server: &MockServer, host: &str) -> String {
    let uri = server.uri();
    let port = uri.rsplit(':').next().expect("port");
    format!("http://{host}:{port}")
}

pub(crate) fn http_error_code(error: &BrokerError) -> &'static str {
    match error {
        BrokerError::Http(inner) => keyferryx_core::service::http_error::error_code(inner),
        _ => "UNEXPECTED_ERROR",
    }
}

pub(crate) fn authenticated_principal(harness: &SecurityHarness) -> Principal {
    let name = "agent:sec:http";
    let cap = harness
        .broker
        .owner_mint_session_capability(name)
        .expect("mint http capability");
    Principal::Agent {
        name: name.to_owned(),
        capability: cap,
    }
}

pub(crate) async fn issue_http_lease(
    harness: &SecurityHarness,
    principal: &mut Principal,
    host_allow: Vec<String>,
) -> String {
    let broker = Arc::clone(&harness.broker);
    let approver = tokio::spawn(async move {
        for _ in 0..400 {
            if let Some(approval) = broker
                .owner_approvals_list()
                .expect("list approvals")
                .first()
            {
                broker
                    .owner_decide(approval.id, true, None, false)
                    .await
                    .expect("approve http lease");
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("approval never became pending");
    });
    let envelope = Envelope {
        id: "http-lease".to_owned(),
        method: "request_lease".to_owned(),
        params: json!({
            "item": harness.item.to_string(),
            "reason": "security http test",
            "purpose": {
                "kind": "http",
                "host_allow": host_allow,
                "header_name": HEADER,
            },
        }),
    };
    let reply = timeout(
        STEP,
        keyferryx_core::service::agent::dispatch(&harness.broker, principal, &envelope, None),
    )
    .await
    .expect("lease within bound")
    .expect("lease issued");
    approver.await.expect("approver");
    reply["token"].as_str().expect("lease token").to_owned()
}

pub(crate) async fn send_http(
    harness: &SecurityHarness,
    principal: &mut Principal,
    params: Value,
) -> Result<Value, BrokerError> {
    let envelope = Envelope {
        id: "http-req".to_owned(),
        method: "http_request".to_owned(),
        params,
    };
    timeout(
        STEP,
        keyferryx_core::service::agent::dispatch(&harness.broker, principal, &envelope, None),
    )
    .await
    .expect("http within bound")
}

#[tokio::test]
async fn host_mismatch_scheme_downgrade_and_private_ips_are_refused() {
    // Given: an HTTP lease scoped strictly to `api.example.com`.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let mut principal = authenticated_principal(&harness);
    let token =
        issue_http_lease(&harness, &mut principal, vec!["api.example.com".to_owned()]).await;
    // When / Then: host mismatch, scheme downgrade, and loopback/private/metadata IPs are refused.
    let cases = [
        ("https://attacker.test/steal", "HOST_NOT_ALLOWED"),
        ("http://api.example.com/downgrade", "INSECURE_SCHEME"),
        ("https://127.0.0.1/admin", "HOST_NOT_ALLOWED"),
        ("http://127.0.0.1/admin", "HOST_NOT_ALLOWED"),
        (
            "https://169.254.169.254/latest/meta-data/",
            "HOST_NOT_ALLOWED",
        ),
        (
            "http://169.254.169.254/latest/meta-data/",
            "INSECURE_SCHEME",
        ),
        ("https://10.0.0.1/internal", "HOST_NOT_ALLOWED"),
        ("http://10.0.0.1/internal", "INSECURE_SCHEME"),
        ("https://[::1]/admin", "HOST_NOT_ALLOWED"),
        ("http://[::1]/admin", "HOST_NOT_ALLOWED"),
    ];
    for (url, expected) in cases {
        let err = send_http(
            &harness,
            &mut principal,
            json!({
                "lease_token": token,
                "method": "GET",
                "url": url,
                "headers": {},
            }),
        )
        .await
        .expect_err("disallowed target must fail");
        assert_eq!(http_error_code(&err), expected, "url={url}");
        assert_no_canary("http error", err.to_string().as_bytes());
    }
    harness.stop().await;
}

#[tokio::test]
async fn redirect_to_attacker_host_is_refused_and_cross_origin_drops_secret() {
    // Given: an allowed mock redirecting to an attacker host not in host_allow.
    let attacker = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&attacker)
        .await;
    let allowed = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/redirect-evil"))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "Location",
            format!("{}/steal", uri_with_host(&attacker, "localhost")),
        ))
        .expect(1)
        .mount(&allowed)
        .await;
    let second_allowed = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/hop2"))
        .and(NoSecretHeader(CANARY.to_owned()))
        .respond_with(ResponseTemplate::new(200).set_body_string("clean"))
        .expect(1)
        .mount(&second_allowed)
        .await;
    Mock::given(method("GET"))
        .and(path("/redirect-cross-origin"))
        .and(header(HEADER, CANARY))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/hop2", second_allowed.uri())),
        )
        .expect(1)
        .mount(&allowed)
        .await;
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let mut principal = authenticated_principal(&harness);
    let token = issue_http_lease(&harness, &mut principal, vec![mock_host(&allowed)]).await;
    // When: redirect points to disallowed host `localhost`.
    let err = send_http(
        &harness,
        &mut principal,
        json!({
            "lease_token": token,
            "method": "GET",
            "url": format!("{}/redirect-evil", allowed.uri()),
            "headers": {},
        }),
    )
    .await
    .expect_err("redirect to attacker host must fail");
    // Then: refused with HOST_NOT_ALLOWED and attacker mock received zero requests.
    assert_eq!(http_error_code(&err), "HOST_NOT_ALLOWED");
    // And cross-origin redirect to another allowed port strips the secret header.
    let ok = send_http(
        &harness,
        &mut principal,
        json!({
            "lease_token": token,
            "method": "GET",
            "url": format!("{}/redirect-cross-origin", allowed.uri()),
            "headers": {},
        }),
    )
    .await
    .expect("cross-origin allowed redirect");
    assert_eq!(ok["body"], json!("clean"));
    harness.stop().await;
}
