use std::collections::VecDeque;
use std::sync::Mutex;

use super::*;
use crate::paired_host::inventory::AuthStatus;

/// A scripted owner: answers each exchange from a queue and records what was sent.
#[derive(Default)]
struct FakeOwner {
    hosts: Vec<HostView>,
    replies: Mutex<VecDeque<Result<HttpResponse, ClientError>>>,
    sent: Mutex<Vec<(String, OwnerRequest)>>,
}

impl FakeOwner {
    fn with_host(scope: GrantScope) -> Self {
        Self {
            hosts: vec![host("host-1", scope)],
            ..Self::default()
        }
    }

    fn reply(self, status: u16, body: Value) -> Self {
        self.replies.lock().unwrap().push_back(Ok(HttpResponse {
            status,
            headers: Vec::new(),
            body: serde_json::to_vec(&body).unwrap(),
        }));
        self
    }

    fn reply_bytes(self, status: u16, body: &[u8]) -> Self {
        self.replies.lock().unwrap().push_back(Ok(HttpResponse {
            status,
            headers: Vec::new(),
            body: body.to_vec(),
        }));
        self
    }

    fn fail(self, error: ClientError) -> Self {
        self.replies.lock().unwrap().push_back(Err(error));
        self
    }

    fn sent(&self) -> Vec<(String, OwnerRequest)> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl OwnerLink for FakeOwner {
    async fn hosts(&self) -> Result<Vec<HostView>, ClientError> {
        Ok(self.hosts.clone())
    }

    async fn send(
        &self,
        host_id: &str,
        request: &OwnerRequest,
        _limit: usize,
    ) -> Result<HttpResponse, ClientError> {
        self.sent
            .lock()
            .unwrap()
            .push((host_id.to_owned(), request.clone()));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("the owner was asked more often than the test scripted")
    }
}

fn host(host_id: &str, grant_scope: GrantScope) -> HostView {
    HostView {
        host_id: host_id.into(),
        relay_origin: "https://relay.example".into(),
        machine_id: "machine-1".into(),
        display_label: "studio".into(),
        grant_scope,
        generation: Epoch(3),
        auth_status: AuthStatus::Paired,
        online: true,
        ssh_host_id: None,
        device_id: None,
        unavailable_reason: None,
        published_origins: Vec::new(),
    }
}

fn descriptor() -> Descriptor {
    Descriptor {
        host_id: "host-1".into(),
        generation: Epoch(3),
        target: crate::remote::machine_protocol::RemoteTerminalTarget {
            machine_id: "machine-1".into(),
            daemon_epoch: Epoch(7),
            session_id: "owner-session-9".into(),
        },
        after_sequence: None,
    }
}

fn request(op: &str, session_id: Option<&str>, body: Option<Value>) -> StructuredChatRequest {
    StructuredChatRequest {
        op: op.into(),
        session_id: session_id.map(str::to_owned),
        body,
    }
}

fn pane() -> StructuredChatRoute {
    StructuredChatRoute::Pane {
        backend_session_id: "daemon-session:abc".into(),
    }
}

fn on_host() -> StructuredChatRoute {
    StructuredChatRoute::Host {
        host_id: "host-1".into(),
    }
}

fn answer(response: DaemonResponse) -> (String, u16, Value) {
    match response {
        DaemonResponse::StructuredChatForwardOk {
            host_id,
            status,
            body,
        } => (host_id, status, body),
        other => panic!("unexpected daemon response {other:?}"),
    }
}

fn capabilities_with(names: &[&str]) -> Value {
    serde_json::json!({ "apiVersion": 1, "capabilities": names })
}

/// The op names `cmd_structured_chat` matches, read from its own source so a new op that is not
/// mapped here fails this test instead of silently answering "unknown op" for a paired pane.
fn local_ops() -> Vec<String> {
    let source = include_str!("../ipc/structured_chat.rs");
    let start = source
        .find("pub async fn cmd_structured_chat(")
        .expect("the local command");
    let end = source[start..]
        .find("pub async fn cmd_paired_structured_chat(")
        .map(|offset| start + offset)
        .expect("the paired command follows the local one");
    source[start..end]
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let rest = line.strip_prefix('"')?;
            let (name, tail) = rest.split_once('"')?;
            tail.trim_start().starts_with("=>").then(|| name.to_owned())
        })
        .collect()
}

#[test]
fn every_local_op_maps_to_a_route_the_owner_mounts() {
    let mut local = local_ops();
    local.sort();
    let mut mapped: Vec<String> = OPS.iter().map(|(op, _, _)| (*op).to_owned()).collect();
    mapped.sort();
    assert_eq!(local.len(), 28, "{local:?}");
    assert_eq!(mapped, local);
    for (op, method, template) in OPS {
        let path = format!("{SESSIONS_PATH}{template}");
        assert!(
            crate::remote::api_catalog::routes()
                .any(|route| route.method == method && route.path == path),
            "{op} maps to {method} {path}, which the owner does not mount"
        );
    }
    assert!(crate::remote::api_catalog::routes()
        .any(|route| route.method == "POST" && route.path == OPEN_FOR_PANE_PATH));
}

#[test]
fn ids_cursors_and_bodies_land_where_the_owner_reads_them() {
    let approve = owner_request(&request(
        "approve",
        Some("sc/1"),
        Some(serde_json::json!({ "requestId": "req 1", "decision": "accept" })),
    ))
    .unwrap();
    assert_eq!(approve.method, "POST");
    assert_eq!(
        approve.path,
        "/api/v1/structured-chat/sessions/sc%2F1/approvals/req%201"
    );
    let sent: Value = serde_json::from_slice(approve.body.as_deref().unwrap()).unwrap();
    assert_eq!(sent["decision"], "accept");
    assert!(!approve.options.retry, "a mutation is sent once");

    let media = owner_request(&request(
        "media",
        Some("sc-1"),
        Some(serde_json::json!({ "toolCallId": "call-1", "contentIndex": 2 })),
    ))
    .unwrap();
    assert_eq!(
        media.path,
        "/api/v1/structured-chat/sessions/sc-1/media/call-1/2"
    );
    assert!(media.body.is_none());
    assert!(media.options.retry, "a read may be replayed");

    let history = owner_request(&request(
        "history",
        Some("sc-1"),
        Some(serde_json::json!({ "after": 4, "before": 90, "limit": 50 })),
    ))
    .unwrap();
    assert_eq!(
        history.path,
        "/api/v1/structured-chat/sessions/sc-1/history?after=4&before=90&limit=50"
    );

    let close = owner_request(&request("closeSession", Some("sc-1"), None)).unwrap();
    assert_eq!(
        (close.method, close.path.as_str(), close.body.is_none()),
        ("DELETE", "/api/v1/structured-chat/sessions/sc-1", true)
    );

    let interrupt = owner_request(&request("interrupt", Some("sc-1"), None)).unwrap();
    assert_eq!(interrupt.body.as_deref(), Some(&b"{}"[..]));
}

#[test]
fn the_events_long_poll_is_sent_once_and_outlasts_the_owners_poll() {
    let events = owner_request(&request(
        "events",
        Some("sc-1"),
        Some(serde_json::json!({ "after": 12, "before": 99 })),
    ))
    .unwrap();
    assert_eq!(
        events.path, "/api/v1/structured-chat/sessions/sc-1/events?after=12",
        "events asks one question: a `before` never rides along"
    );
    assert_eq!(
        events.options,
        RequestOptions {
            retry: false,
            timeout: crate::structured_chat::store::EVENTS_LONG_POLL_TIMEOUT
                + Duration::from_secs(10),
        }
    );
}

#[test]
fn malformed_requests_are_refused_before_anything_is_sent() {
    let cases = [
        request("dropTables", Some("sc-1"), None),
        request("turn", None, Some(serde_json::json!({ "text": "hi" }))),
        request(
            "turn",
            Some(".."),
            Some(serde_json::json!({ "text": "hi" })),
        ),
        request(
            "approve",
            Some("sc-1"),
            Some(serde_json::json!({ "decision": "accept" })),
        ),
        request(
            "media",
            Some("sc-1"),
            Some(serde_json::json!({ "toolCallId": "." })),
        ),
        request(
            "history",
            Some("sc-1"),
            Some(serde_json::json!({ "after": "zero" })),
        ),
        request(
            "history",
            Some("sc-1"),
            Some(serde_json::json!({ "after": -1 })),
        ),
        request(
            "turn",
            Some("sc-1"),
            Some(serde_json::json!(["not", "an", "object"])),
        ),
    ];
    for case in cases {
        let refused = owner_request(&case).unwrap_err();
        assert_eq!(refused.status, 400, "{case:?}");
        assert_eq!(refused.body["error"]["code"], "INVALID_REQUEST", "{case:?}");
    }
    let huge = "x".repeat(crate::remote::server::STRUCTURED_CHAT_BODY_MAX);
    let refused = owner_request(&request(
        "turn",
        Some("sc-1"),
        Some(serde_json::json!({ "text": huge })),
    ))
    .unwrap_err();
    assert_eq!(refused.status, 413);
}

#[tokio::test]
async fn opening_a_pane_names_it_by_owner_session_and_epoch_never_by_path() {
    let owner = FakeOwner::with_host(GrantScope::Machine)
        .reply(
            200,
            capabilities_with(&["vaultSyncV1", STRUCTURED_CHAT_CAPABILITY]),
        )
        .reply(
            200,
            serde_json::json!({ "sessionId": "sc-1", "cwdLabel": "src/app" }),
        );
    let (host_id, status, body) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &pane(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!((host_id.as_str(), status), ("host-1", 200));
    assert_eq!(
        body,
        serde_json::json!({
            "hostId": "host-1",
            "hostLabel": "studio",
            "sessionId": "sc-1",
            "cwdLabel": "src/app",
        })
    );
    let sent = owner.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].1.path, CAPABILITIES_PATH);
    let (to, open) = &sent[1];
    assert_eq!(to, "host-1");
    assert_eq!(
        (open.method, open.path.as_str()),
        ("POST", OPEN_FOR_PANE_PATH)
    );
    assert!(!open.options.retry, "the open is sent once");
    let wire: Value = serde_json::from_slice(open.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({
            "provider": "codex",
            "paneSessionId": "owner-session-9",
            "daemonEpoch": "7",
        }),
        "the owner resolves the directory; no path and no proxy id crosses"
    );
}

#[tokio::test]
async fn an_owner_without_the_capability_is_refused_as_too_old_and_never_opened() {
    let owner =
        FakeOwner::with_host(GrantScope::Machine).reply(200, capabilities_with(&["vaultSyncV1"]));
    let (_, status, body) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &pane(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 422);
    assert_eq!(body["error"]["code"], "UNSUPPORTED");
    assert_eq!(body["error"]["details"]["cause"], "ownerTooOld");
    assert_eq!(body["error"]["details"]["hostLabel"], "studio");
    assert_eq!(
        body["error"]["message"],
        "Update Ferryx on studio to use chat there."
    );
    assert_eq!(owner.sent().len(), 1, "only the capability read went out");
}

#[tokio::test]
async fn an_owner_answering_its_capabilities_with_an_error_is_unreachable_not_too_old() {
    let owner = FakeOwner::with_host(GrantScope::Machine).reply_bytes(502, b"Bad Gateway");
    let (_, status, body) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &pane(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "INVENTORY_INCOMPLETE");
    assert_eq!(body["error"]["retryable"], true);
    assert_eq!(body["error"]["details"]["cause"], "unreachable");
    assert_eq!(
        body["error"]["message"],
        "studio is not reachable right now."
    );
    assert_eq!(owner.sent().len(), 1, "nothing was opened");
}

#[tokio::test]
async fn a_cwd_from_the_desktop_or_a_local_pane_is_refused_without_a_network_call() {
    let owner = FakeOwner::with_host(GrantScope::Machine);
    let (_, status, body) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &pane(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex", "cwd": "/etc" })),
            ),
        )
        .await,
    );
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (400, Some("INVALID_REQUEST"))
    );

    let local = StructuredChatRoute::Pane {
        backend_session_id: "local-session-1".into(),
    };
    let (_, status, body) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &local,
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (422, Some("UNSUPPORTED"))
    );

    let (_, status, _) = answer(
        forward(
            &owner,
            None,
            &pane(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!(
        status, 422,
        "a dropped descriptor is not a pane this daemon can forward"
    );
    assert!(owner.sent().is_empty());
}

#[tokio::test]
async fn a_host_outside_the_machine_inventory_is_refused_without_a_network_call() {
    let owner = FakeOwner::with_host(GrantScope::Machine);
    let elsewhere = StructuredChatRoute::Host {
        host_id: "host-gone".into(),
    };
    let (_, status, body) = answer(
        forward(
            &owner,
            None,
            &elsewhere,
            &request("listSessions", None, None),
        )
        .await,
    );
    assert_eq!(status, 404);
    assert_eq!(body["error"]["details"]["cause"], "repairRequired");
    assert_eq!(body["error"]["details"]["hostId"], "host-gone");
    assert_eq!(
        body["error"]["details"]["hostLabel"], "host-gone",
        "an unlisted host is named by its id"
    );

    let mirror = FakeOwner::with_host(GrantScope::Mirror);
    let (_, status, body) = answer(
        forward(
            &mirror,
            None,
            &on_host(),
            &request("listSessions", None, None),
        )
        .await,
    );
    assert_eq!(status, 422);
    assert_eq!(body["error"]["details"]["cause"], "repairRequired");
    assert!(owner.sent().is_empty() && mirror.sent().is_empty());
}

#[tokio::test]
async fn a_lost_mutation_reply_is_outcome_unknown_and_never_resent() {
    let owner = FakeOwner::with_host(GrantScope::Machine).fail(ClientError {
        code: "HOST_UNAVAILABLE".into(),
        machine_error: None,
        request_id: Some("r-1".into()),
        ambiguous: true,
    });
    let (_, status, body) = answer(
        forward(
            &owner,
            None,
            &on_host(),
            &request(
                "turn",
                Some("sc-1"),
                Some(serde_json::json!({ "text": "hi" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 409);
    assert_eq!(body["error"]["code"], "OPERATION_OUTCOME_UNKNOWN");
    assert_eq!(body["error"]["retryable"], false);
    assert_eq!(owner.sent().len(), 1);
    assert!(!owner.sent()[0].1.options.retry);
}

#[tokio::test]
async fn a_mutation_abandoned_after_dispatch_is_unknown_not_a_timeout_or_an_expiry() {
    for code in ["TIMEOUT", "PAIRED_HOST_STALE_GENERATION"] {
        let owner = FakeOwner::with_host(GrantScope::Machine).fail(ClientError::local(code));
        let (_, status, body) = answer(
            forward(
                &owner,
                None,
                &on_host(),
                &request(
                    "turn",
                    Some("sc-1"),
                    Some(serde_json::json!({ "text": "hi" })),
                ),
            )
            .await,
        );
        assert_eq!(status, 409, "{code}");
        assert_eq!(body["error"]["code"], "OPERATION_OUTCOME_UNKNOWN", "{code}");
        assert_eq!(body["error"]["retryable"], false, "{code}");
        assert_eq!(body["error"]["details"]["hostLabel"], "studio", "{code}");
        assert_eq!(owner.sent().len(), 1, "{code}: sent once");
    }
}

#[tokio::test]
async fn a_dropped_link_to_a_paired_host_is_named_unreachable() {
    let owner =
        FakeOwner::with_host(GrantScope::Machine).fail(ClientError::local("HOST_UNAVAILABLE"));
    let (_, status, body) = answer(
        forward(
            &owner,
            None,
            &on_host(),
            &request("history", Some("sc-1"), None),
        )
        .await,
    );
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "INVENTORY_INCOMPLETE");
    assert_eq!(body["error"]["retryable"], true);
    assert_eq!(
        body["error"]["details"],
        serde_json::json!({ "hostId": "host-1", "hostLabel": "studio", "cause": "unreachable" })
    );
}

#[tokio::test]
async fn an_owner_expiry_on_a_later_op_is_named_expired_with_its_code_kept() {
    let expired = serde_json::json!({ "error": {
        "code": "TARGET_EXPIRED",
        "message": "gone",
        "retryable": false,
        "requestId": "r-4",
    } });
    let owner = FakeOwner::with_host(GrantScope::Machine).reply(410, expired);
    let (_, status, body) = answer(
        forward(
            &owner,
            None,
            &on_host(),
            &request(
                "turn",
                Some("sc-1"),
                Some(serde_json::json!({ "text": "hi" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 410);
    assert_eq!(body["error"]["code"], "TARGET_EXPIRED");
    assert_eq!(body["error"]["message"], "gone");
    assert_eq!(body["error"]["details"]["cause"], "expired");
    assert_eq!(body["error"]["details"]["hostLabel"], "studio");
}

#[tokio::test]
async fn a_hung_long_poll_answers_timeout_once_instead_of_stacking_polls() {
    let owner = FakeOwner::with_host(GrantScope::Machine).fail(ClientError::local("TIMEOUT"));
    let (_, status, body) = answer(
        forward(
            &owner,
            None,
            &on_host(),
            &request(
                "events",
                Some("sc-1"),
                Some(serde_json::json!({ "after": 3 })),
            ),
        )
        .await,
    );
    assert_eq!(status, 504);
    assert_eq!(body["error"]["code"], "TIMEOUT");
    assert_eq!(
        body["error"]["retryable"], true,
        "the lane may ask the same question again"
    );
    assert_eq!(body["error"]["details"]["cause"], "unreachable");
    let sent = owner.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1.options.timeout, EVENTS_FORWARD_TIMEOUT);
}

#[tokio::test]
async fn an_owner_refusal_keeps_its_code_and_cause_and_names_the_host() {
    let owner = FakeOwner::with_host(GrantScope::Machine)
        .reply(200, capabilities_with(&[STRUCTURED_CHAT_CAPABILITY]))
        .reply(
            410,
            serde_json::json!({ "error": {
                "code": "TARGET_EXPIRED",
                "message": "the pane names daemon incarnation 7; this host is at 8",
                "retryable": false,
                "requestId": "r-2",
                "details": { "cause": "expired" },
            } }),
        );
    let (_, status, body) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &pane(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 410);
    assert_eq!(body["error"]["code"], "TARGET_EXPIRED");
    assert_eq!(body["error"]["details"]["cause"], "expired");
    assert_eq!(body["error"]["details"]["hostId"], "host-1");
    assert_eq!(body["error"]["details"]["hostLabel"], "studio");
}

#[tokio::test]
async fn an_unknown_pane_stays_not_found_and_is_named_expired() {
    let owner = FakeOwner::with_host(GrantScope::Machine)
        .reply(200, capabilities_with(&[STRUCTURED_CHAT_CAPABILITY]))
        .reply(
            404,
            serde_json::json!({ "error": {
                "code": "NOT_FOUND",
                "message": "NOT_FOUND",
                "retryable": false,
                "requestId": "r-3",
                "details": {},
            } }),
        );
    let (_, status, body) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &pane(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 404);
    assert_eq!(
        body["error"]["code"], "NOT_FOUND",
        "the owner's code is never rewritten"
    );
    assert_eq!(body["error"]["details"]["cause"], "expired");
}

#[tokio::test]
async fn an_open_answered_without_a_session_is_not_reported_as_opened() {
    let owner = FakeOwner::with_host(GrantScope::Machine)
        .reply(200, capabilities_with(&[STRUCTURED_CHAT_CAPABILITY]))
        .reply(200, serde_json::json!({ "ok": true }));
    let (_, status, body) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &pane(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 409);
    assert_eq!(body["error"]["code"], "OPERATION_OUTCOME_UNKNOWN");
    assert_eq!(owner.sent().len(), 2, "the open was not sent again");
}

#[tokio::test]
async fn a_later_op_on_the_pane_route_or_an_open_on_the_host_route_is_refused() {
    let owner = FakeOwner::with_host(GrantScope::Machine);
    let (_, status, _) = answer(
        forward(
            &owner,
            Some(descriptor()),
            &pane(),
            &request(
                "turn",
                Some("sc-1"),
                Some(serde_json::json!({ "text": "hi" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 400);
    let (_, status, _) = answer(
        forward(
            &owner,
            None,
            &on_host(),
            &request(
                "openForPane",
                None,
                Some(serde_json::json!({ "provider": "codex" })),
            ),
        )
        .await,
    );
    assert_eq!(status, 400);
    assert!(owner.sent().is_empty());
}

/// The owner route keeps the gateway's own admission: a machine Control device reaches the
/// pane fence, a machine View device is refused before it, and nothing about admission moved.
#[tokio::test]
async fn open_for_pane_admits_machine_control_and_refuses_machine_view() {
    use crate::remote::server::machine_input_fixture::Fixture;
    use crate::remote::{DeviceAccessScope, DevicePermission};
    use futures_util::FutureExt;

    let fixture = Fixture::new().await;
    let outcome = std::panic::AssertUnwindSafe(async {
        let session = fixture.create().await;
        let session_id = session["target"]["sessionId"].as_str().unwrap().to_owned();
        let epoch: u64 = session["target"]["daemonEpoch"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        // A machine grant is always Control (`validate_machine_grant`), so a View device is
        // the one a viewer actually pairs with: it must be refused before anything opens.
        assert!(fixture
            .state
            .auth_manager
            .create_scoped_pairing_code(DevicePermission::View, DeviceAccessScope::Machine)
            .is_err());
        let view_code = fixture
            .state
            .auth_manager
            .create_pairing_code(DevicePermission::View);
        let (view_token, _) = fixture
            .state
            .auth_manager
            .exchange_pairing_code(&view_code, "viewer")
            .unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        let open = |token: String, body: Value| {
            let client = client.clone();
            let url = format!("{}{OPEN_FOR_PANE_PATH}", fixture.base);
            async move {
                let response = client
                    .post(url)
                    .bearer_auth(token)
                    .header("content-type", "application/json")
                    .body(body.to_string())
                    .send()
                    .await
                    .unwrap();
                let status = response.status().as_u16();
                let body: Value = response.json().await.unwrap_or(Value::Null);
                (status, body)
            }
        };
        let stale = serde_json::json!({
            "provider": "codex",
            "paneSessionId": session_id,
            "daemonEpoch": (epoch + 1).to_string(),
        });

        let (status, body) = open(view_token, stale.clone()).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (403, Some("FORBIDDEN"))
        );

        let (status, body) = open(fixture.token.clone(), stale).await;
        assert_eq!(status, 410, "{body}");
        assert_eq!(body["error"]["code"], "TARGET_EXPIRED");
        assert_eq!(body["error"]["details"]["cause"], "expired");

        let unknown = serde_json::json!({
            "provider": "codex",
            "paneSessionId": "no-such-pane",
            "daemonEpoch": epoch.to_string(),
        });
        let (status, body) = open(fixture.token.clone(), unknown).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (404, Some("NOT_FOUND")),
            "{body}"
        );

        let with_path = serde_json::json!({
            "provider": "codex",
            "paneSessionId": session_id,
            "daemonEpoch": epoch.to_string(),
            "cwd": "/etc",
        });
        let (status, _) = open(fixture.token.clone(), with_path).await;
        assert_eq!(status, 400, "a caller-supplied path is refused, never used");

        // A running row for the same provider in the pane's directory is reused: Control gets
        // 200 with the relative label, and no provider is started.
        let store = crate::remote::server::structured_chat_test_store().await;
        let journal = tempfile::tempdir().unwrap();
        let reused_id = format!("sc-reuse-{}", uuid::Uuid::new_v4());
        let pane_dir = std::fs::canonicalize(fixture.root.path()).unwrap();
        store
            .insert_test_session(
                &reused_id,
                "codex",
                pane_dir.clone(),
                crate::structured_chat::types::SessionState::Running,
                journal.path(),
            )
            .await;
        let live = serde_json::json!({
            "provider": "codex",
            "paneSessionId": session_id,
            "daemonEpoch": epoch.to_string(),
        });
        let first = open(fixture.token.clone(), live.clone()).await;
        let again = open(fixture.token.clone(), live).await;
        store.remove_test_session(&reused_id).await;
        assert_eq!(first.0, 200, "{}", first.1);
        assert_eq!(first.1["sessionId"], reused_id.as_str());
        assert_eq!(first.1["cwdLabel"], ".");
        assert_eq!(
            again.1["sessionId"],
            reused_id.as_str(),
            "reopening reuses the row"
        );
        assert!(
            !first.1.to_string().contains(&*pane_dir.to_string_lossy()),
            "no host path crosses: {}",
            first.1
        );
    })
    .catch_unwind()
    .await;
    fixture.cleanup().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn an_owner_refusal_without_an_envelope_still_names_the_host() {
    let owner = FakeOwner::with_host(GrantScope::Machine)
        .reply_bytes(502, b"Bad Gateway")
        .reply_bytes(404, b"");
    let (_, status, body) = answer(
        forward(
            &owner,
            None,
            &on_host(),
            &request("history", Some("s1"), None),
        )
        .await,
    );
    assert_eq!(status, 502);
    assert_eq!(body["error"]["code"], "PAIRED_HOST_REMOTE_ERROR");
    assert_eq!(body["error"]["message"], "Bad Gateway");
    assert_eq!(body["error"]["details"]["hostId"], "host-1");
    assert_eq!(body["error"]["details"]["hostLabel"], "studio");
    let (_, status, body) = answer(
        forward(
            &owner,
            None,
            &on_host(),
            &request("history", Some("s1"), None),
        )
        .await,
    );
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "NOT_FOUND");
    assert_eq!(body["error"]["details"]["hostId"], "host-1");
}

/// The real owner gateway behind the paired link: each forwarded request goes over HTTP to the
/// fixture's router with its machine Control token, so the forwarder and the owner's own routes
/// and store run together.
struct GatewayOwner {
    base: String,
    token: String,
    client: reqwest::Client,
}

impl GatewayOwner {
    fn new(fixture: &crate::remote::server::machine_input_fixture::Fixture) -> Self {
        Self {
            base: fixture.base.clone(),
            token: fixture.token.clone(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        }
    }

    /// The owner route itself, as the forwarder's open calls it.
    async fn open(&self, body: &Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}{OPEN_FOR_PANE_PATH}", self.base))
            .bearer_auth(&self.token)
            .header("content-type", "application/json")
            .body(body.to_string())
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

#[async_trait::async_trait]
impl OwnerLink for GatewayOwner {
    async fn hosts(&self) -> Result<Vec<HostView>, ClientError> {
        Ok(vec![host("host-1", GrantScope::Machine)])
    }

    async fn send(
        &self,
        _host_id: &str,
        request: &OwnerRequest,
        _limit: usize,
    ) -> Result<HttpResponse, ClientError> {
        let method = reqwest::Method::from_bytes(request.method.as_bytes()).unwrap();
        let mut call = self
            .client
            .request(method, format!("{}{}", self.base, request.path))
            .bearer_auth(&self.token)
            .timeout(request.options.timeout);
        if let Some(body) = &request.body {
            call = call
                .header("content-type", "application/json")
                .body(body.clone());
        }
        let response = call.send().await.unwrap();
        let status = response.status().as_u16();
        let body = response.bytes().await.unwrap().to_vec();
        Ok(HttpResponse {
            status,
            headers: Vec::new(),
            body,
        })
    }
}

/// The live pane the fixture's owner serves: its session id and the open body naming it.
async fn live_pane(fixture: &crate::remote::server::machine_input_fixture::Fixture) -> Value {
    let session = fixture.create().await;
    serde_json::json!({
        "provider": "codex",
        "paneSessionId": session["target"]["sessionId"],
        "daemonEpoch": session["target"]["daemonEpoch"],
    })
}

/// Ends a session a gateway test created in the shared store and drops its journal file.
async fn close_created(session_id: &str) {
    let store = crate::remote::server::structured_chat_test_store().await;
    let _ = store.close_session(session_id).await;
    if let Some(dir) = crate::structured_chat::store::journal_dir() {
        let _ = tokio::fs::remove_file(dir.join(format!("{session_id}.jsonl"))).await;
    }
}

/// With no running row for the provider in the pane's directory, the owner creates one in the
/// directory it resolves itself (on the scripted provider, so no agent process starts), answers
/// a new session with a relative label, and the next open reuses that same session.
#[tokio::test]
async fn open_for_pane_creates_a_session_in_the_owners_directory_and_then_reuses_it() {
    use crate::remote::server::machine_input_fixture::Fixture;
    use futures_util::FutureExt;

    let fixture = Fixture::new().await;
    let _scripted = crate::structured_chat::store::serve_scripted_provider_in(fixture.root.path());
    let created = std::sync::Mutex::new(None::<String>);
    let outcome = std::panic::AssertUnwindSafe(async {
        let live = live_pane(&fixture).await;
        let owner = GatewayOwner::new(&fixture);
        let store = crate::remote::server::structured_chat_test_store().await;
        let pane_dir = std::fs::canonicalize(fixture.root.path()).unwrap();
        assert!(
            store.running_session_for("codex", &pane_dir).await.is_none(),
            "no running row matches before the open"
        );

        let (status, first) = owner.open(&live).await;
        println!("open #1 (no running row) -> {status} {first}");
        assert_eq!(status, 200, "{first}");
        let session_id = first["sessionId"].as_str().unwrap().to_owned();
        *created.lock().unwrap() = Some(session_id.clone());
        assert_eq!(first["cwdLabel"], ".");
        assert!(
            !first.to_string().contains(&*pane_dir.to_string_lossy()),
            "no host path crosses: {first}"
        );
        let row = store
            .running_session_for("codex", &pane_dir)
            .await
            .expect("the open created a running row");
        println!(
            "created row: sessionId={} provider={} cwd=<owner-resolved pane dir: {}> terminalSessionId={:?}",
            row.session_id,
            row.provider,
            row.cwd == pane_dir.to_string_lossy(),
            row.terminal_session_id
        );
        assert_eq!(row.session_id, session_id);
        assert_eq!(row.cwd, pane_dir.to_string_lossy());
        assert_eq!(
            row.terminal_session_id.as_deref(),
            live["paneSessionId"].as_str()
        );

        let (status, again) = owner.open(&live).await;
        println!("open #2 (row now running) -> {status} {again}");
        assert_eq!(status, 200, "{again}");
        assert_eq!(again["sessionId"], session_id.as_str(), "the second open reuses it");
    })
    .catch_unwind()
    .await;
    let leftover = created.lock().unwrap().take();
    if let Some(session_id) = leftover {
        close_created(&session_id).await;
    }
    fixture.cleanup().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// Two opens racing for one pane start one provider and answer the same session, and an open for
/// another provider beside the same pane runs while the first pair's lock is held: opens wait
/// only on opens for the same provider in the same directory, never on the whole host.
#[tokio::test]
async fn concurrent_opens_share_one_session_and_other_providers_do_not_wait() {
    use crate::remote::server::machine_input_fixture::Fixture;
    use futures_util::FutureExt;

    let fixture = Fixture::new().await;
    let _scripted = crate::structured_chat::store::serve_scripted_provider_in(fixture.root.path());
    let created = std::sync::Mutex::new(Vec::<String>::new());
    let record = |body: &Value| {
        if let Some(session_id) = body["sessionId"].as_str() {
            created.lock().unwrap().push(session_id.to_owned());
        }
    };
    let outcome = std::panic::AssertUnwindSafe(async {
        let live = live_pane(&fixture).await;
        let owner = GatewayOwner::new(&fixture);
        let store = crate::remote::server::structured_chat_test_store().await;
        let pane_dir = std::fs::canonicalize(fixture.root.path()).unwrap();

        let ((first_status, first), (second_status, second)) =
            tokio::join!(owner.open(&live), owner.open(&live));
        record(&first);
        record(&second);
        assert_eq!(first_status, 200, "{first}");
        assert_eq!(second_status, 200, "{second}");
        assert_eq!(first["sessionId"], second["sessionId"], "both opens answer one session");
        let rows = store
            .list_sessions()
            .await
            .into_iter()
            .filter(|row| row.provider == "codex" && row.cwd == pane_dir.to_string_lossy())
            .count();
        assert_eq!(rows, 1, "one provider started for the pane");

        // Hold the codex lock for this directory: a claude open beside the same pane still runs.
        let held = crate::remote::server::open_for_pane_gate("codex", &pane_dir);
        let _held = held.lock().await;
        let mut other = live.clone();
        other["provider"] = Value::from("claude");
        let answered = tokio::time::timeout(Duration::from_secs(10), owner.open(&other)).await;
        let (status, opened) =
            answered.expect("an open for another provider never waits on the held lock");
        record(&opened);
        assert_eq!(status, 200, "{opened}");
        assert_ne!(opened["sessionId"], first["sessionId"]);
    })
    .catch_unwind()
    .await;
    let mut leftover = std::mem::take(&mut *created.lock().unwrap());
    leftover.dedup();
    for session_id in leftover {
        close_created(&session_id).await;
    }
    fixture.cleanup().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// The todo 3 failure scenario, forwarded through this module to the real owner: an interrupt
/// mid-turn answers ok and leaves the session idle, and a turn against a closed session keeps
/// the owner's NOT_FOUND code with the host named beside it.
#[tokio::test]
async fn a_forwarded_interrupt_idles_the_turn_and_a_closed_session_stays_not_found() {
    use crate::remote::server::machine_input_fixture::Fixture;
    use futures_util::FutureExt;

    let fixture = Fixture::new().await;
    let _scripted = crate::structured_chat::store::serve_scripted_provider_in(fixture.root.path());
    let created = std::sync::Mutex::new(None::<String>);
    let outcome = std::panic::AssertUnwindSafe(async {
        let owner = GatewayOwner::new(&fixture);
        let (status, opened) = owner.open(&live_pane(&fixture).await).await;
        assert_eq!(status, 200, "{opened}");
        let session_id = opened["sessionId"].as_str().unwrap().to_owned();
        *created.lock().unwrap() = Some(session_id.clone());
        let op = |name: &'static str, body: Option<Value>| {
            let request = request(name, Some(session_id.as_str()), body);
            let owner = &owner;
            async move {
                let (host_id, status, body) =
                    answer(forward(owner, None, &on_host(), &request).await);
                println!("forward {name} -> host={host_id} {status} {body}");
                (status, body)
            }
        };
        let row = |body: &Value| {
            body["sessions"]
                .as_array()
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| row["sessionId"] == session_id.as_str())
                        .cloned()
                })
                .expect("the session is listed")
        };

        let (status, turn) = op("turn", Some(serde_json::json!({ "text": "long job" }))).await;
        assert_eq!(status, 200, "{turn}");
        let cursor = turn["seq"].as_u64().expect("the turn's user part seq");
        let (status, listed) = op("listSessions", None).await;
        assert_eq!(status, 200, "{listed}");
        assert_eq!(row(&listed)["activeTurnId"], "t1", "the turn is in flight");

        let (status, interrupted) = op("interrupt", Some(serde_json::json!({}))).await;
        assert_eq!(status, 200, "{interrupted}");
        // The scripted provider completes the turn and then appends a part, so the long-poll
        // wakes only once the owner has already applied the completion.
        let (status, events) = op("events", Some(serde_json::json!({ "after": cursor }))).await;
        assert_eq!(status, 200, "{events}");
        assert!(!events["parts"].as_array().unwrap().is_empty(), "{events}");
        let (status, listed) = op("listSessions", None).await;
        assert_eq!(status, 200, "{listed}");
        let idle = row(&listed);
        assert!(
            idle["activeTurnId"].is_null(),
            "the session is idle: {idle}"
        );
        assert_eq!(idle["state"], "running");

        let (status, closed) = op("closeSession", None).await;
        assert_eq!(status, 200, "{closed}");
        created.lock().unwrap().take();
        let (status, refused) = op("turn", Some(serde_json::json!({ "text": "again" }))).await;
        assert_eq!(status, 404, "{refused}");
        assert_eq!(
            refused["error"]["code"], "NOT_FOUND",
            "the owner's code is unchanged"
        );
        assert_eq!(refused["error"]["details"]["hostId"], "host-1");
        assert_eq!(refused["error"]["details"]["hostLabel"], "studio");
    })
    .catch_unwind()
    .await;
    let leftover = created.lock().unwrap().take();
    if let Some(session_id) = leftover {
        close_created(&session_id).await;
    }
    fixture.cleanup().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}
