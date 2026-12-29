//! Shared harness for the brokered HTTP delivery tests.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::identity::{DeviceId, FileStore, MemoryStore};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{Broker, BrokerConfig, Envelope, Principal};
use keyferryx_core::store::{ItemId, ItemKind};
use serde_json::{json, Value};
use tokio::time::timeout;
use wiremock::{Match, MockServer, Request};

pub(crate) const STEP: Duration = Duration::from_secs(15);
pub(crate) const SECRET: &str = "KFX-CANARY-7f3a9-s3cr3t+/=";
pub(crate) const TITLE: &str = "http key";
pub(crate) const HEADER: &str = "Authorization";
const PRINCIPAL: &str = "agent:cli:http-agent";

/// Matches only when the broker-owned header is absent or carries another value.
pub(crate) struct NoHeader(pub(crate) String);

impl Match for NoHeader {
    fn matches(&self, request: &Request) -> bool {
        request
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some(self.0.as_str())
    }
}

pub(crate) struct Harness {
    home: PathBuf,
    pub(crate) broker: Arc<Broker>,
    principal: Principal,
}

impl Harness {
    pub(crate) fn new() -> Self {
        let home = std::env::temp_dir().join(format!("kfx-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).expect("create home");
        let device = DeviceId::new();
        let config = if cfg!(target_os = "linux") {
            // The broker identity is created in this test process, so it needs the same
            // explicit fallback opt-in the CLI child gets; otherwise FileStore::new refuses.
            std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
            let store = Arc::new(FileStore::new(&home).expect("file identity store"));
            BrokerConfig::new(home.clone(), device, store)
        } else {
            BrokerConfig::new(home.clone(), device, Arc::new(MemoryStore::default()))
        }
        .approval_timeout(Duration::from_secs(5))
        .presence_timeout(Duration::from_secs(5))
        .machine_id("test-machine".to_owned());
        let presence = Arc::new(ScriptedPresence::new(
            std::iter::repeat_with(|| Ok(PresenceMethod::Scripted)).take(64),
        ));
        let broker = Broker::start(config, presence).expect("broker start");
        let capability = broker
            .owner_mint_session_capability(PRINCIPAL)
            .expect("register agent capability");
        Self {
            home,
            broker,
            principal: Principal::Agent {
                name: PRINCIPAL.to_owned(),
                capability,
            },
        }
    }

    pub(crate) fn item(&self, id: &str) -> ItemId {
        let id = ItemId::try_from(id.to_owned()).expect("item id");
        self.broker
            .owner_item_add(&ItemInput {
                id: Some(id.clone()),
                kind: ItemKind::ApiKey,
                title: TITLE.to_owned(),
                username: None,
                secret: SECRET.to_owned(),
                origin: None,
                tags: Vec::new(),
            })
            .expect("add item");
        id
    }

    pub(crate) async fn lease(&mut self, item_id: &ItemId, host_allow: Vec<String>) -> String {
        let reply = self
            .approved(
                "request_lease",
                json!({
                    "item": item_id.to_string(),
                    "purpose": {
                        "kind": "http",
                        "host_allow": host_allow,
                        "header_name": HEADER,
                    },
                    "reason": "http test",
                }),
            )
            .await
            .expect("lease request");
        reply["token"].as_str().expect("lease token").to_owned()
    }

    /// Dispatches one agent request while the owner approves the request it raises.
    pub(crate) async fn approved(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, keyferryx_core::service::BrokerError> {
        let mut changes = self.broker.subscribe_approvals();
        let approver = tokio::spawn({
            let broker = Arc::clone(&self.broker);
            async move {
                loop {
                    let approvals = broker.owner_approvals_list().expect("list approvals");
                    if let Some(approval) = approvals.first() {
                        broker
                            .owner_decide(approval.id, true, None, false)
                            .await
                            .expect("decide approval");
                        return;
                    }
                    changes.changed().await.expect("broker is running");
                }
            }
        });
        let reply = self.dispatch(method, params).await;
        timeout(STEP, approver)
            .await
            .expect("approval within bound")
            .expect("approver task");
        reply
    }

    pub(crate) async fn request(
        &mut self,
        params: Value,
    ) -> Result<Value, keyferryx_core::service::BrokerError> {
        self.dispatch("http_request", params).await
    }

    pub(crate) async fn dispatch(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, keyferryx_core::service::BrokerError> {
        let envelope = Envelope {
            id: "http".to_owned(),
            method: method.to_owned(),
            params,
        };
        timeout(
            STEP,
            keyferryx_core::service::agent::dispatch(
                &self.broker,
                &mut self.principal,
                &envelope,
                None,
            ),
        )
        .await
        .expect("reply within bound")
    }

    pub(crate) fn deny_events(&self) -> usize {
        self.broker
            .owner_audit_tail(100)
            .expect("audit tail")
            .iter()
            .filter(|line| line.contains("\"event\":\"lease_denied\""))
            .count()
    }

    pub(crate) async fn shutdown(self) {
        self.broker.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

pub(crate) fn error_code(error: &keyferryx_core::service::BrokerError) -> &'static str {
    match error {
        keyferryx_core::service::BrokerError::Http(error) => {
            keyferryx_core::service::http_error::error_code(error)
        }
        _ => "UNEXPECTED_ERROR",
    }
}

pub(crate) fn host(server: &MockServer) -> String {
    server
        .uri()
        .strip_prefix("http://")
        .expect("http uri")
        .split(':')
        .next()
        .expect("host")
        .to_owned()
}

pub(crate) fn allow(server: &MockServer) -> Vec<String> {
    vec![host(server)]
}

/// Re-points a mock server URI at `name` on the same port, so one test can
/// redirect to a host the lease does not allow without leaving the loopback.
pub(crate) fn uri_as(server: &MockServer, name: &str) -> String {
    let port = server.uri().rsplit(':').next().expect("port").to_owned();
    format!("http://{name}:{port}")
}
