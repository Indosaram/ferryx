//! Section C (part 2): HTTP CRLF/override header refusal, literal body, response redaction.

use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde_json::json;
use wiremock::matchers::{body_string, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::canary::{assert_no_canary, CANARY, TITLE};
use super::harness::{accepting, SecurityHarness};
use super::http_targets::{
    authenticated_principal, http_error_code, issue_http_lease, mock_host, send_http, HEADER,
};

#[tokio::test]
async fn crlf_header_injection_and_header_override_are_refused() {
    // Given: an allowed mock server expecting zero requests when headers are malicious.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let mut principal = authenticated_principal(&harness);
    let token = issue_http_lease(&harness, &mut principal, vec![mock_host(&server)]).await;
    // When / Then: CRLF in name/value, NUL in value, and leased header override are refused.
    let attacks = [
        (
            json!({ "X-Good": "val\r\nX-Injected: 1" }),
            "INVALID_HEADER",
        ),
        (json!({ "X-Bad\r\nEvil": "1" }), "INVALID_HEADER"),
        (json!({ "X-Null": "a\0b" }), "INVALID_HEADER"),
        (
            json!({ "authorization": "Bearer forged" }),
            "FORBIDDEN_HEADER_OVERRIDE",
        ),
    ];
    for (headers, expected) in attacks {
        let err = send_http(
            &harness,
            &mut principal,
            json!({
                "lease_token": token,
                "method": "GET",
                "url": format!("{}/never", server.uri()),
                "headers": headers,
            }),
        )
        .await
        .expect_err("malicious header must fail");
        assert_eq!(http_error_code(&err), expected);
    }
    harness.stop().await;
}

#[tokio::test]
async fn http_body_template_is_literal_and_echoed_canary_is_redacted() {
    // Given: a server echoing raw, base64, hex, and percent-encoded canary in body and header.
    let bytes = CANARY.as_bytes();
    let pct: String = bytes.iter().map(|b| format!("%{b:02X}")).collect();
    let echo = format!(
        "raw={CANARY} std={} url={} hex={} HEX={} pct={pct}",
        STANDARD.encode(bytes),
        URL_SAFE_NO_PAD.encode(bytes),
        hex::encode(bytes),
        hex::encode(bytes).to_ascii_uppercase(),
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/echo"))
        .and(header(HEADER, CANARY))
        .and(body_string("{{secret}}"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(echo)
                .insert_header("X-Echo", CANARY),
        )
        .expect(1)
        .mount(&server)
        .await;
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let mut principal = authenticated_principal(&harness);
    let token = issue_http_lease(&harness, &mut principal, vec![mock_host(&server)]).await;
    // When: POST sends literal `{{secret}}` and server echoes every encoding of canary.
    let reply = send_http(
        &harness,
        &mut principal,
        json!({
            "lease_token": token,
            "method": "POST",
            "url": format!("{}/echo", server.uri()),
            "headers": {},
            "body": "{{secret}}",
        }),
    )
    .await
    .expect("http echo");
    // Then: every encoding in body and header is redacted and zero canary remains.
    let marker = format!("[REDACTED:{TITLE}]");
    let body = reply["body"].as_str().expect("body");
    assert_eq!(body.matches(&marker).count(), 6, "body={body}");
    assert_eq!(reply["headers"]["x-echo"], json!(marker));
    assert_no_canary(
        "http reply",
        serde_json::to_string(&reply).expect("json").as_bytes(),
    );
    harness.stop().await;
}
