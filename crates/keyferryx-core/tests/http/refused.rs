//! Refusals: header override, host allowlist, scheme, redirects, size.

use super::shared::{allow, error_code, uri_as, Harness};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn agent_header_override_is_refused_before_any_http_call() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let mut harness = Harness::new();
    let id = harness.item("33333333-3333-4333-8333-333333333333");
    let token = harness.lease(&id, allow(&server)).await;
    let error = harness
        .request(json!({
            "lease_token": token,
            "method": "GET",
            "url": format!("{}/echo", server.uri()),
            "headers": {"authorization": "Bearer evil"},
        }))
        .await
        .expect_err("forbidden header must fail");
    assert_eq!(error_code(&error), "FORBIDDEN_HEADER_OVERRIDE");
    assert_eq!(harness.deny_events(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn disallowed_host_is_refused_before_any_http_call() {
    let mut harness = Harness::new();
    let id = harness.item("44444444-4444-4444-8444-444444444444");
    let token = harness
        .lease(&id, vec!["allowed.example.test".to_owned()])
        .await;
    let error = harness
        .request(json!({
            "lease_token": token,
            "method": "GET",
            "url": "https://attacker.test/",
            "headers": {},
        }))
        .await
        .expect_err("disallowed host must fail");
    assert_eq!(error_code(&error), "HOST_NOT_ALLOWED");
    assert_eq!(harness.deny_events(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn plain_http_to_non_loopback_is_refused() {
    let mut harness = Harness::new();
    let id = harness.item("55555555-5555-4555-8555-555555555555");
    let token = harness.lease(&id, vec!["example.com".to_owned()]).await;
    let error = harness
        .request(json!({
            "lease_token": token,
            "method": "GET",
            "url": "http://example.com/",
            "headers": {},
        }))
        .await
        .expect_err("insecure scheme must fail");
    assert_eq!(error_code(&error), "INSECURE_SCHEME");
    assert_eq!(harness.deny_events(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn redirect_to_disallowed_host_is_refused_before_contact() {
    let second = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&second)
        .await;
    let first = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/next", uri_as(&second, "localhost"))),
        )
        .expect(1)
        .mount(&first)
        .await;
    let mut harness = Harness::new();
    let id = harness.item("77777777-7777-4777-8777-777777777777");
    let token = harness.lease(&id, allow(&first)).await;
    let error = harness
        .request(json!({
            "lease_token": token,
            "method": "GET",
            "url": format!("{}/start", first.uri()),
            "headers": {},
        }))
        .await
        .expect_err("redirect to disallowed host must fail");
    assert_eq!(error_code(&error), "HOST_NOT_ALLOWED");
    assert_eq!(harness.deny_events(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn oversized_response_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 10 * 1024 * 1024 + 1]))
        .expect(1)
        .mount(&server)
        .await;
    let mut harness = Harness::new();
    let id = harness.item("88888888-8888-4888-8888-888888888888");
    let token = harness.lease(&id, allow(&server)).await;
    let error = harness
        .request(json!({
            "lease_token": token,
            "method": "GET",
            "url": format!("{}/big", server.uri()),
            "headers": {},
        }))
        .await
        .expect_err("oversized response must fail");
    assert_eq!(error_code(&error), "RESPONSE_TOO_LARGE");
    assert_eq!(harness.deny_events(), 1);
    harness.shutdown().await;
}
