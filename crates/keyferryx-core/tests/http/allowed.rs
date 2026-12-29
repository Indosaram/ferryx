//! Allowed exchanges: header injection, literal payloads, redaction.

use super::shared::{allow, Harness, NoHeader, HEADER, SECRET, TITLE};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn allowed_get_injects_header_and_redacts_echo() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/echo"))
        .and(header(HEADER, SECRET))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(format!("echo={SECRET}"))
                .insert_header("X-Echo", SECRET),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut harness = Harness::new();
    let id = harness.item("11111111-1111-4111-8111-111111111111");
    let token = harness.lease(&id, allow(&server)).await;
    let reply = harness
        .request(json!({
            "lease_token": token,
            "method": "GET",
            "url": format!("{}/echo", server.uri()),
            "headers": {},
            "body": null,
        }))
        .await
        .expect("http request");
    let marker = format!("[REDACTED:{TITLE}]");
    assert_eq!(reply["status"], json!(200));
    assert_eq!(reply["body"], json!(format!("echo={marker}")));
    assert_eq!(reply["headers"]["x-echo"], json!(marker));
    assert_eq!(harness.deny_events(), 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn body_template_is_sent_literally() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/literal"))
        .and(wiremock::matchers::body_string("{{secret}}"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .expect(1)
        .mount(&server)
        .await;
    let mut harness = Harness::new();
    let id = harness.item("22222222-2222-4222-8222-222222222222");
    let token = harness.lease(&id, allow(&server)).await;
    let reply = harness
        .request(json!({
            "lease_token": token,
            "method": "POST",
            "url": format!("{}/literal", server.uri()),
            "headers": {},
            "body": "{{secret}}",
        }))
        .await
        .expect("http request");
    assert_eq!(reply["body"], json!("ok"));
    harness.shutdown().await;
}

#[tokio::test]
async fn cross_origin_redirect_drops_secret_header() {
    let second = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/next"))
        .and(NoHeader(SECRET.to_owned()))
        .respond_with(ResponseTemplate::new(200).set_body_string("second"))
        .expect(1)
        .mount(&second)
        .await;
    let first = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/start"))
        .and(header(HEADER, SECRET))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", format!("{}/next", second.uri())),
        )
        .expect(1)
        .mount(&first)
        .await;
    let mut harness = Harness::new();
    let id = harness.item("66666666-6666-4666-8666-666666666666");
    let token = harness.lease(&id, allow(&second)).await;
    let reply = harness
        .request(json!({
            "lease_token": token,
            "method": "GET",
            "url": format!("{}/start", first.uri()),
            "headers": {},
        }))
        .await
        .expect("http request");
    assert_eq!(reply["body"], json!("second"));
    harness.shutdown().await;
}

#[tokio::test]
async fn wildcard_allow_matches_only_subdomains() {
    let allow = vec!["*.example.com".to_owned()];
    assert!(keyferryx_core::service::http_policy::host_allowed_for_test(
        "api.example.com",
        &allow
    ));
    assert!(!keyferryx_core::service::http_policy::host_allowed_for_test("example.com", &allow));
    assert!(
        !keyferryx_core::service::http_policy::host_allowed_for_test("evil-example.com", &allow)
    );
}
