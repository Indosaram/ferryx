//! One-request operations: the item decides where its value may go.

use super::shared::{allow, Harness, HEADER, SECRET};
use keyferryx_core::service::provider_admin::ItemPatch;
use serde_json::{json, Value};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ITEM: &str = "22222222-2222-4222-8222-222222222222";

fn delivery(hosts: &[String]) -> ItemPatch {
    serde_json::from_value(json!({ "settings": {
        "kfx.http.hosts": hosts.join("\n"),
        "kfx.http.header": HEADER,
        "kfx.http.prefix": "Bearer ",
    }}))
    .expect("patch")
}

fn call(server: &MockServer) -> Value {
    json!({ "item": ITEM, "method": "GET", "url": format!("{}/v1", server.uri()) })
}

#[tokio::test]
async fn one_request_is_approved_sent_with_the_items_rule_and_redacted() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1"))
        .and(header(HEADER, format!("Bearer {SECRET}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("saw {SECRET}")))
        .expect(1)
        .mount(&server)
        .await;
    let mut harness = Harness::new();
    let id = harness.item(ITEM);
    harness
        .broker
        .owner_item_patch(&id, delivery(&allow(&server)))
        .expect("set delivery");
    let reply = harness
        .approved("use.http", call(&server))
        .await
        .expect("use.http");
    assert_eq!(reply["status"], json!(200));
    assert!(!reply.to_string().contains(SECRET));
    harness.shutdown().await;
}

#[tokio::test]
async fn an_item_without_a_delivery_rule_is_refused_before_asking_the_owner() {
    let server = MockServer::start().await;
    let mut harness = Harness::new();
    harness.item(ITEM);
    let error = harness
        .dispatch("use.http", call(&server))
        .await
        .expect_err("no delivery rule");
    assert_eq!(
        keyferryx_core::service::error_code(&error),
        "DELIVERY_NOT_CONFIGURED"
    );
    assert_eq!(harness.broker.pending_approvals().expect("pending"), 0);
    assert!(server
        .received_requests()
        .await
        .expect("requests")
        .is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn an_agent_cannot_send_the_value_to_a_host_the_item_does_not_name() {
    let server = MockServer::start().await;
    let mut harness = Harness::new();
    let id = harness.item(ITEM);
    harness
        .broker
        .owner_item_patch(&id, delivery(&["api.example.com".to_owned()]))
        .expect("set delivery");
    harness
        .approved("use.http", call(&server))
        .await
        .expect_err("host is not allowed");
    assert!(server
        .received_requests()
        .await
        .expect("requests")
        .is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_task_grant_covers_its_uses_and_then_the_owner_is_asked_again() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(3)
        .mount(&server)
        .await;
    let mut harness = Harness::new();
    let id = harness.item(ITEM);
    harness
        .broker
        .owner_item_patch(&id, delivery(&allow(&server)))
        .expect("set delivery");
    keyferryx_core::service::owner::dispatch_owner(
        &harness.broker,
        &keyferryx_core::service::Envelope {
            id: "grant".to_owned(),
            method: "grant.create".to_owned(),
            params: json!({
                "item": ITEM,
                "principal": "agent:cli:*",
                "limits": { "ttl_seconds": 600, "max_uses": 2 },
            }),
        },
    )
    .await
    .expect("create grant");
    for _ in 0..2 {
        harness
            .dispatch("use.http", call(&server))
            .await
            .expect("covered by the grant");
    }
    assert!(harness
        .broker
        .owner_grants_list()
        .expect("grants")
        .is_empty());
    harness
        .approved("use.http", call(&server))
        .await
        .expect("asked again");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_needed_secret_returns_the_item_the_owner_registers_and_never_its_value() {
    let mut harness = Harness::new();
    let mut changes = harness.broker.subscribe_approvals();
    let owner = tokio::spawn({
        let broker = std::sync::Arc::clone(&harness.broker);
        async move {
            changes.changed().await.expect("broker is running");
            let need = broker.owner_approvals_list().expect("approvals").remove(0);
            keyferryx_core::service::owner::dispatch_owner(
                &broker,
                &keyferryx_core::service::Envelope {
                    id: "need".to_owned(),
                    method: "need.fulfill".to_owned(),
                    params: json!({
                        "approval_id": need.id,
                        "item": {
                            "kind": "api_key",
                            "title": "Example API",
                            "secret": SECRET,
                            "settings": {
                                "kfx.http.hosts": "api.example.com",
                                "kfx.http.header": HEADER,
                            },
                        },
                    }),
                },
            )
            .await
            .expect("fulfill")
        }
    });
    let request = json!({
        "title": "Example API",
        "item_kind": "api_key",
        "reason": "call the example API",
    });
    let reply = harness
        .dispatch("need", request.clone())
        .await
        .expect("need");
    assert_eq!(reply["item"], owner.await.expect("owner")["id"]);
    assert!(!reply.to_string().contains(SECRET));
    let again = harness.dispatch("need", request).await.expect("known item");
    assert_eq!(again["registered"], json!(false));
    harness.shutdown().await;
}

struct SecondBroker(std::sync::Arc<keyferryx_core::service::Broker>);

impl keyferryx_core::service::holder::Holder for SecondBroker {
    fn call<'a>(
        &'a self,
        principal: &'a str,
        method: &'a str,
        params: Value,
    ) -> keyferryx_core::service::holder::HolderFuture<'a> {
        use keyferryx_core::service::{error_code, holder};
        Box::pin(async move {
            let principal = holder::machine_principal("linux-box", principal).expect("principal");
            holder::serve_machine(&self.0, &principal, method, &params)
                .await
                .map_err(|error| holder::HolderError {
                    code: error_code(&error).to_owned(),
                    message: error.to_string(),
                })
        })
    }
}

#[tokio::test]
async fn a_machine_uses_items_through_its_holder() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header(HEADER, format!("Bearer {SECRET}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_string(SECRET))
        .expect(1)
        .mount(&server)
        .await;
    let holder = Harness::new();
    let id = holder.item(ITEM);
    holder
        .broker
        .owner_item_patch(&id, delivery(&allow(&server)))
        .expect("set delivery");
    holder
        .broker
        .owner_grant_create(
            "machine:linux-box/*",
            &id,
            keyferryx_core::lease::LeasePurpose::http(
                keyferryx_core::lease::HttpPurpose::new(
                    allow(&server),
                    HEADER,
                    Some("Bearer ".to_owned()),
                )
                .expect("rule"),
            )
            .expect("purpose"),
            keyferryx_core::service::grants::GrantLimits {
                ttl_seconds: 600,
                max_uses: 1,
            },
        )
        .expect("grant");
    let mut remote = Harness::new();
    remote
        .broker
        .set_holder(Some(std::sync::Arc::new(SecondBroker(
            std::sync::Arc::clone(&holder.broker),
        ))));

    let listed = remote
        .dispatch("list_items", json!({}))
        .await
        .expect("list");
    assert_eq!(listed[0]["id"], json!(ITEM));
    let reply = remote
        .dispatch("use.http", call(&server))
        .await
        .expect("use through the holder");
    assert_eq!(reply["status"], json!(200));
    assert!(!reply.to_string().contains(SECRET));
    assert!(remote.broker.owner_items_list().expect("items").is_empty());
    remote.shutdown().await;
    holder.shutdown().await;
}
