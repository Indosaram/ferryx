//! Reference chat for a pane whose session runs on a paired host.
//!
//! A `daemon-session:` pane is a proxy: this daemon holds the descriptor, the owning host holds
//! the PTY and the transcript. The reference-chat surface is scoped per target on the gateway
//! that owns the session, so a proxy pane is answered by forwarding the caller's request to that
//! host rather than reading this daemon's store.
//!
//! Nothing about legitimacy moves here. The owning host still resolves the target through its own
//! fence; the identity values that cross are the ones that host published for itself in its
//! capability document, and the session incarnation is the one this daemon recorded when it
//! attached. A read is safe to repeat. A mutation is forwarded exactly once: a transport failure
//! after the write was dispatched is `OPERATION_OUTCOME_UNKNOWN` and is never replayed, because
//! the owner may have applied it.

use serde::Deserialize;

use crate::daemon::protocol::DesktopReferenceChatKind;
use crate::daemon::protocol::DesktopReferenceChatReply;
use crate::daemon::protocol::DesktopReferenceChatRequest;
use crate::paired_host::client::ClientError;
use crate::paired_host::service::PairedHostService;
use crate::scoped_contracts::{Epoch, ScopeError, ScopeErrorCode, TargetRef};
use crate::terminal::paired_daemon::Descriptor;

/// Where a forwarded chat request goes: the owning host's own route for its own session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PairedChatRoute {
    pub host_id: String,
    /// A proxy id is a digest over the descriptor, so the owner would not recognise it.
    pub session_id: String,
    pub daemon_epoch: Epoch,
}

/// The identity a host publishes about its own reference-chat surface.
///
/// `machineId` is a different value and never stands in for `referenceHostId`: the owner compares
/// an inbound target against exactly the fields read here.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnerIdentity {
    pub reference_host_id: String,
    pub reference_owner_id: String,
}

impl PairedChatRoute {
    /// Resolves the route a proxy pane's chat belongs on.
    ///
    /// `None` means the pane is not a proxy this daemon knows — a local session, or a descriptor
    /// already dropped — and it must be answered locally, never over the network.
    pub(crate) fn resolve(
        descriptor: &Descriptor,
        target: &crate::remote::reference_chat::types::ReferenceTargetRef,
    ) -> Option<Self> {
        if !crate::terminal::paired_runtime::Runtime::owns(&target.target.backend_session_id) {
            return None;
        }
        Some(Self {
            host_id: descriptor.host_id.clone(),
            session_id: descriptor.target.session_id.clone(),
            daemon_epoch: descriptor.target.daemon_epoch,
        })
    }

    /// Rebinds a request onto the identity the owner published for itself.
    ///
    /// The epoch is this daemon's record of the owner incarnation, not a caller-supplied value:
    /// the owner is the authority on whether its own session is still live, and answers a stale
    /// one as `TARGET_EXPIRED` through the same envelope it uses for its own clients.
    pub(crate) fn bind(&self, identity: &OwnerIdentity) -> TargetRef {
        TargetRef {
            host_id: identity.reference_host_id.clone(),
            owner_id: identity.reference_owner_id.clone(),
            epoch: self.daemon_epoch,
            backend_session_id: self.session_id.clone(),
        }
    }

    pub(crate) fn path(&self, kind: DesktopReferenceChatKind) -> String {
        let leaf = match kind {
            DesktopReferenceChatKind::History => "history",
            DesktopReferenceChatKind::Prompt => "prompt",
            DesktopReferenceChatKind::Submit => "submit",
            DesktopReferenceChatKind::Stop => "stop",
            DesktopReferenceChatKind::Answer => "answer",
        };
        let session: String =
            url::form_urlencoded::byte_serialize(self.session_id.as_bytes()).collect();
        format!(
            "{}/{session}/{leaf}",
            crate::remote::reference_chat::types::REFERENCE_CHAT_ROUTE_PREFIX
        )
    }
}

/// Reads an owner's published identity out of its capability document.
pub(crate) fn owner_identity(document: &serde_json::Value) -> Result<OwnerIdentity, ScopeError> {
    serde_json::from_value(document.clone()).map_err(|error| ScopeError {
        code: ScopeErrorCode::Unsupported,
        message: format!(
            "the pane's owning host publishes no reference-chat identity, so it cannot serve chat: {error}"
        ),
        retryable: false,
        details: serde_json::Value::Null,
    })
}

/// The query string a forwarded read carries, with the pane's target rebound to the owner.
///
/// The parameters come from the desktop lane's own reader, so a cursor, a limit or a replacement
/// anchor can never be dropped or reshaped differently on this path.
pub(crate) fn read_query_string(
    request: &DesktopReferenceChatRequest,
    target: &TargetRef,
) -> Result<String, ScopeError> {
    // A payload ref addresses a staged file route, not a history or prompt read.
    let query = crate::remote::server::desktop_reference_read_query(request, Some(target))?;
    let value = serde_json::to_value(query).map_err(|error| ScopeError {
        code: ScopeErrorCode::InvalidRequest,
        message: format!("the read query is not writable: {error}"),
        retryable: false,
        details: serde_json::Value::Null,
    })?;
    let Some(fields) = value.as_object() else {
        return Err(ScopeError {
            code: ScopeErrorCode::InvalidRequest,
            message: "the read query did not encode as an object".into(),
            retryable: false,
            details: serde_json::Value::Null,
        });
    };
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in fields {
        match value {
            // An absent parameter must stay absent: the owner's reader distinguishes "no cursor"
            // from a zero cursor, and the first page from a resumed one.
            serde_json::Value::Null => {}
            serde_json::Value::String(text) => {
                serializer.append_pair(key, text);
            }
            other => {
                serializer.append_pair(key, &other.to_string());
            }
        }
    }
    Ok(serializer.finish())
}

/// The envelope a forwarded mutation carries, byte-identical to the desktop lane's own.
pub(crate) fn mutation_body(
    request: &DesktopReferenceChatRequest,
    target: &TargetRef,
) -> Result<Vec<u8>, ScopeError> {
    let envelope = serde_json::json!({
        "requestId": request.request_id,
        "target": target,
        "providerSessionId": request.target.provider_session_id,
        "registryId": request.registry_id,
        "params": request.params,
    });
    serde_json::to_vec(&envelope).map_err(|error| ScopeError {
        code: ScopeErrorCode::InvalidRequest,
        message: format!("the mutation envelope is not writable: {error}"),
        retryable: false,
        details: serde_json::Value::Null,
    })
}

/// Maps a paired-host transport failure onto the frozen scope envelope.
///
/// A mutation that may already have landed is unknown and non-retryable. The same failure on a
/// read is an outage, which the caller may repeat because nothing was written.
pub(crate) fn transport_error(error: &ClientError, read: bool) -> ScopeError {
    if !read && (error.ambiguous || error.code == "OPERATION_OUTCOME_UNKNOWN") {
        return ScopeError {
            code: ScopeErrorCode::OperationOutcomeUnknown,
            message: "the pane's owning host may have applied this request; it was not sent again"
                .into(),
            retryable: false,
            details: serde_json::Value::Null,
        };
    }
    let code = match error.code.as_str() {
        "TIMEOUT" => ScopeErrorCode::Timeout,
        "NOT_FOUND" => ScopeErrorCode::NotFound,
        "PAIRED_HOST_STALE_GENERATION" => ScopeErrorCode::TargetExpired,
        // No machine-scoped row, or a row that predates the end-to-end attach: the host must be
        // re-paired before chat can reach it, which no retry repairs.
        "HOST_UNAVAILABLE" | "REPAIR_REQUIRED" => ScopeErrorCode::Unsupported,
        _ => ScopeErrorCode::InventoryIncomplete,
    };
    ScopeError {
        code,
        message: format!(
            "the pane's owning host could not be reached ({})",
            if error.code.is_empty() {
                "HOST_UNAVAILABLE"
            } else {
                error.code.as_str()
            }
        ),
        retryable: matches!(
            code,
            ScopeErrorCode::Timeout | ScopeErrorCode::InventoryIncomplete
        ),
        details: serde_json::Value::Null,
    }
}

/// Forwards one chat request to the host that owns the pane's session.
///
/// `None` means the pane is not a proxy this daemon knows, and the caller must answer it locally.
pub(crate) async fn forward(
    hosts: &PairedHostService,
    descriptor: Option<Descriptor>,
    request: &DesktopReferenceChatRequest,
) -> Option<DesktopReferenceChatReply> {
    let route = PairedChatRoute::resolve(&descriptor?, &request.target)?;
    Some(match forward_bound(hosts, &route, request).await {
        Ok(reply) => reply,
        Err(error) => crate::remote::server::reference_chat_refusal_reply(&error),
    })
}

async fn forward_bound(
    hosts: &PairedHostService,
    route: &PairedChatRoute,
    request: &DesktopReferenceChatRequest,
) -> Result<DesktopReferenceChatReply, ScopeError> {
    let identity = read_identity(hosts, &route.host_id).await?;
    let target = route.bind(&identity);
    let (method, path, payload) = match request.kind.is_read() {
        true => {
            let query = read_query_string(request, &target)?;
            ("GET", format!("{}?{query}", route.path(request.kind)), None)
        }
        false => (
            "POST",
            route.path(request.kind),
            Some(mutation_body(request, &target)?),
        ),
    };
    let response = crate::paired_host::client::host_secure_request(
        hosts,
        &route.host_id,
        method,
        &path,
        payload.as_deref(),
        CHAT_REPLY_MAX_BYTES,
    )
    .await
    .map_err(|error| transport_error(&error, request.kind.is_read()))?;
    Ok(owner_reply(response.status, response.body))
}

const CHAT_REPLY_MAX_BYTES: usize = crate::remote::server::REFERENCE_CHAT_MUTATION_MAX_BYTES;

const IDENTITY_MAX_BYTES: usize = crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES;

const CAPABILITIES_PATH: &str = "/api/v1/capabilities";

async fn read_identity(
    hosts: &PairedHostService,
    host_id: &str,
) -> Result<OwnerIdentity, ScopeError> {
    let response = crate::paired_host::client::host_secure_request(
        hosts,
        host_id,
        "GET",
        CAPABILITIES_PATH,
        None,
        IDENTITY_MAX_BYTES,
    )
    .await
    .map_err(|error| transport_error(&error, true))?;
    let document: serde_json::Value =
        serde_json::from_slice(&response.body).map_err(|error| ScopeError {
            code: ScopeErrorCode::Unsupported,
            message: format!(
                "the pane's owning host answered its capability document unreadably: {error}"
            ),
            retryable: false,
            details: serde_json::Value::Null,
        })?;
    owner_identity(&document)
}

fn owner_reply(status: u16, body: Vec<u8>) -> DesktopReferenceChatReply {
    let body = match body.is_empty() {
        true => serde_json::Value::Null,
        false => serde_json::from_slice(&body).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(&body).into_owned())
        }),
    };
    DesktopReferenceChatReply { status, body }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::reference_chat::types::ReferenceTargetRef;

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

    fn target(backend_session_id: &str) -> ReferenceTargetRef {
        ReferenceTargetRef::without_provider_session(TargetRef {
            host_id: "local".into(),
            owner_id: "owner-a".into(),
            epoch: Epoch(1),
            backend_session_id: backend_session_id.into(),
        })
    }

    fn request(
        kind: DesktopReferenceChatKind,
        params: serde_json::Value,
    ) -> DesktopReferenceChatRequest {
        DesktopReferenceChatRequest {
            kind,
            request_id: "req-1".into(),
            target: target("daemon-session:abc"),
            registry_id: Some("claude".into()),
            params,
        }
    }

    fn identity() -> OwnerIdentity {
        OwnerIdentity {
            reference_host_id: "ref-host".into(),
            reference_owner_id: "ref-owner".into(),
        }
    }

    fn route() -> PairedChatRoute {
        PairedChatRoute::resolve(&descriptor(), &target("daemon-session:abc"))
            .expect("a proxy pane resolves")
    }

    #[test]
    fn a_local_session_is_not_this_lanes() {
        assert!(PairedChatRoute::resolve(&descriptor(), &target("local-session-1")).is_none());
    }

    #[test]
    fn a_proxy_pane_forwards_the_owners_session_id() {
        let route = route();
        assert_eq!(route.session_id, "owner-session-9");
        assert_eq!(route.host_id, "host-1");
        let bound = route.bind(&identity());
        assert_eq!(bound.backend_session_id, "owner-session-9");
        assert_eq!(bound.host_id, "ref-host");
        assert_eq!(bound.owner_id, "ref-owner");
        assert_eq!(bound.epoch, Epoch(7));
    }

    #[test]
    fn each_kind_reaches_its_own_owner_route() {
        let route = route();
        for (kind, leaf) in [
            (DesktopReferenceChatKind::History, "history"),
            (DesktopReferenceChatKind::Prompt, "prompt"),
            (DesktopReferenceChatKind::Submit, "submit"),
            (DesktopReferenceChatKind::Stop, "stop"),
            (DesktopReferenceChatKind::Answer, "answer"),
        ] {
            assert_eq!(
                route.path(kind),
                format!("/api/v1/reference-chat/owner-session-9/{leaf}")
            );
        }
    }

    #[test]
    fn a_session_id_cannot_escape_its_path_segment() {
        let mut descriptor = descriptor();
        descriptor.target.session_id = "../escape".into();
        let route = PairedChatRoute::resolve(&descriptor, &target("daemon-session:abc"))
            .expect("a proxy pane resolves");
        assert_eq!(
            route.path(DesktopReferenceChatKind::History),
            "/api/v1/reference-chat/..%2Fescape/history"
        );
    }

    #[test]
    fn a_forwarded_read_states_the_bound_target_and_keeps_its_cursor() {
        let request = request(
            DesktopReferenceChatKind::History,
            serde_json::json!({ "cursor": { "streamId": "stream-a", "offset": 1712 }, "limit": 50 }),
        );
        let bound = route().bind(&identity());
        let query = read_query_string(&request, &bound).expect("the read query is writable");
        assert!(query.contains("hostId=ref-host"), "{query}");
        assert!(query.contains("ownerId=ref-owner"), "{query}");
        assert!(
            query.contains("backendSessionId=owner-session-9"),
            "{query}"
        );
        assert!(query.contains("epoch=7"), "{query}");
        assert!(query.contains("cursorStream=stream-a"), "{query}");
        assert!(query.contains("cursor=1712"), "{query}");
        assert!(query.contains("limit=50"), "{query}");
        assert!(!query.contains("daemon-session"), "{query}");
        assert!(!query.contains("after="), "{query}");
        assert!(!query.contains("ref="), "{query}");
    }

    #[test]
    fn a_mutation_envelope_names_the_bound_target() {
        let request = request(
            DesktopReferenceChatKind::Submit,
            serde_json::json!({ "text": "hi", "attachmentIds": [], "origin": "composer" }),
        );
        let bound = route().bind(&identity());
        let body = mutation_body(&request, &bound).expect("the envelope is writable");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("valid json");
        assert_eq!(parsed["target"]["hostId"], "ref-host");
        assert_eq!(parsed["target"]["ownerId"], "ref-owner");
        assert_eq!(parsed["target"]["backendSessionId"], "owner-session-9");
        assert_eq!(parsed["target"]["epoch"], "7");
        assert_eq!(parsed["requestId"], "req-1");
        assert_eq!(parsed["params"]["text"], "hi");
    }

    fn client_error(code: &str, ambiguous: bool) -> ClientError {
        ClientError {
            code: code.into(),
            machine_error: None,
            request_id: None,
            ambiguous,
        }
    }

    #[test]
    fn an_ambiguous_mutation_failure_is_unknown_and_not_retryable() {
        let scope = transport_error(&client_error("TIMEOUT", true), false);
        assert_eq!(scope.code, ScopeErrorCode::OperationOutcomeUnknown);
        assert!(!scope.retryable);
    }

    #[test]
    fn a_read_timeout_is_retryable() {
        let scope = transport_error(&client_error("TIMEOUT", false), true);
        assert_eq!(scope.code, ScopeErrorCode::Timeout);
        assert!(scope.retryable);
    }

    #[test]
    fn an_unpaired_host_is_a_permanent_refusal_not_an_outage() {
        for code in ["HOST_UNAVAILABLE", "REPAIR_REQUIRED"] {
            let scope = transport_error(&client_error(code, false), true);
            assert_eq!(scope.code, ScopeErrorCode::Unsupported, "{code}");
            assert!(!scope.retryable, "{code}");
        }
    }

    #[test]
    fn a_retired_epoch_is_a_target_expiry() {
        let scope = transport_error(&client_error("PAIRED_HOST_STALE_GENERATION", false), true);
        assert_eq!(scope.code, ScopeErrorCode::TargetExpired);
    }

    #[test]
    fn an_owner_without_published_identity_is_a_capability_gap() {
        let error = owner_identity(&serde_json::json!({ "machineId": "machine-1" }))
            .expect_err("the identity fields are absent");
        assert_eq!(error.code, ScopeErrorCode::Unsupported);
        assert!(!error.retryable);
    }

    #[test]
    fn an_owner_identity_is_read_from_its_own_document() {
        let published = owner_identity(&serde_json::json!({
            "machineId": "machine-1",
            "referenceHostId": "ref-host",
            "referenceOwnerId": "ref-owner",
            "daemonEpoch": "7",
        }))
        .expect("the identity fields are present");
        assert_eq!(published, identity());
    }

    #[test]
    fn an_owner_answer_keeps_its_status_and_body() {
        let reply = owner_reply(409, br#"{"error":{"code":"REQUEST_CONFLICT"}}"#.to_vec());
        assert_eq!(reply.status, 409);
        assert_eq!(reply.body["error"]["code"], "REQUEST_CONFLICT");
    }

    #[test]
    fn an_empty_owner_answer_is_no_body() {
        assert_eq!(owner_reply(204, Vec::new()).body, serde_json::Value::Null);
    }
}
