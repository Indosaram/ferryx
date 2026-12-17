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
//!
//! A chat attachment follows the same rule: its bytes are staged by the owning host's own file
//! route, inside the pane's working directory on THAT machine, so the mention the agent receives
//! resolves where the agent runs. Nothing is written on this computer for a proxy pane.

use serde::{Deserialize, Serialize};

use crate::daemon::protocol::DesktopChatFileReply;
use crate::daemon::protocol::DesktopReferenceChatKind;
use crate::daemon::protocol::DesktopReferenceChatReply;
use crate::daemon::protocol::DesktopReferenceChatRequest;
use crate::daemon::protocol::ReferenceChatFileOp;
use crate::paired_host::client::ClientError;
use crate::paired_host::service::PairedHostService;
use crate::remote::reference_chat::files::reference_file_bounds_check;
use crate::remote::reference_chat::types::ReferenceFileStagePayload;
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
        Self::for_session(descriptor, &target.target.backend_session_id)
    }

    /// The same route for a pane named only by its backend session id, as the file lane names it.
    pub(crate) fn for_session(descriptor: &Descriptor, backend_session_id: &str) -> Option<Self> {
        if !crate::terminal::paired_runtime::Runtime::owns(backend_session_id) {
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
        format!("{}/{leaf}", self.session_path())
    }

    /// The owner's file route for this session, or one staged file under it.
    pub(crate) fn files_path(&self, attachment_id: Option<&str>) -> String {
        match attachment_id {
            None => format!("{}/files", self.session_path()),
            Some(id) => format!("{}/files/{}", self.session_path(), path_segment(id)),
        }
    }

    fn session_path(&self) -> String {
        format!(
            "{}/{}",
            crate::remote::reference_chat::types::REFERENCE_CHAT_ROUTE_PREFIX,
            path_segment(&self.session_id)
        )
    }
}

/// One value as one path segment: a `/` or `..` inside it can never address another route.
fn path_segment(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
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
    query_string(&query)
}

/// The query a forwarded file removal carries: the rebound target alone.
///
/// A removal has no `DesktopReferenceChatRequest`, and the owner's delete route binds its target
/// from exactly these four fields of its `ReferenceChatReadQuery` (`hostId`, `ownerId`, `epoch`,
/// `backendSessionId`), the way every other read on the surface does.
pub(crate) fn target_query_string(target: &TargetRef) -> Result<String, ScopeError> {
    query_string(target)
}

fn query_string<T: Serialize>(query: &T) -> Result<String, ScopeError> {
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

/// One forwarded file operation, as it goes on the wire to the owning host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForwardedFile {
    pub method: &'static str,
    pub path: String,
    pub body: Option<Vec<u8>>,
}

/// The owner request one file operation becomes, with the target rebound to the owner.
///
/// A stage carries the frozen `ReferenceChatMutation` envelope with a request id minted here: the
/// operation is sent once, so the id names that one dispatch. The payload is checked against the
/// route's own per-file and envelope caps first, so a file the owner would refuse for its size
/// never crosses the link.
pub(crate) fn file_request(
    route: &PairedChatRoute,
    target: &TargetRef,
    op: &ReferenceChatFileOp,
) -> Result<ForwardedFile, ScopeError> {
    match op {
        ReferenceChatFileOp::Stage { params } => {
            let payload: ReferenceFileStagePayload = serde_json::from_value(params.clone())
                .map_err(|error| ScopeError {
                    code: ScopeErrorCode::InvalidRequest,
                    message: format!("the stage params are not readable: {error}"),
                    retryable: false,
                    details: serde_json::Value::Null,
                })?;
            reference_file_bounds_check(payload.size_bytes, 0, 0).map_err(|code| ScopeError {
                code,
                message: "the file is larger than one staged file may be".into(),
                retryable: false,
                details: serde_json::Value::Null,
            })?;
            let envelope = serde_json::json!({
                "requestId": uuid::Uuid::new_v4().to_string(),
                "target": target,
                "params": payload,
            });
            let body = serde_json::to_vec(&envelope).map_err(|error| ScopeError {
                code: ScopeErrorCode::InvalidRequest,
                message: format!("the stage envelope is not writable: {error}"),
                retryable: false,
                details: serde_json::Value::Null,
            })?;
            if body.len() > crate::remote::server::REFERENCE_CHAT_MUTATION_MAX_BYTES {
                return Err(ScopeError {
                    code: ScopeErrorCode::PayloadTooLarge,
                    message: "the stage envelope is larger than one mutation may carry".into(),
                    retryable: false,
                    details: serde_json::Value::Null,
                });
            }
            Ok(ForwardedFile {
                method: "POST",
                path: route.files_path(None),
                body: Some(body),
            })
        }
        ReferenceChatFileOp::Remove { attachment_id } => Ok(ForwardedFile {
            method: "DELETE",
            path: format!(
                "{}?{}",
                route.files_path(Some(attachment_id)),
                target_query_string(target)?
            ),
            body: None,
        }),
    }
}

/// The owner's answer to one file operation, in the shape the local path answers.
///
/// A staged file comes back inside the owner's `{ requestId, ok, data }` result; the caller sees
/// the flat `{ receipt, displayName, mentionText }` the local path returns. A 2xx stage without a
/// receipt is not a success: the owner may have staged the bytes, but nothing here can name or
/// remove them, so it is an unknown outcome rather than an attachment. A refusal keeps the owner's
/// own status and `{ error }` body, and an empty body (the 204 a removal answers) is `null`.
pub(crate) fn file_reply(
    op: &ReferenceChatFileOp,
    status: u16,
    body: Vec<u8>,
) -> DesktopChatFileReply {
    let reply = owner_reply(status, body);
    let staged = matches!(op, ReferenceChatFileOp::Stage { .. }) && (200..300).contains(&status);
    if !staged {
        return DesktopChatFileReply {
            status,
            body: reply.body,
        };
    }
    let accepted = reply.body.get("ok").and_then(serde_json::Value::as_bool) != Some(false);
    let receipt_data = reply.body.get("data").cloned().unwrap_or_default();
    let has_receipt = receipt_data
        .get("receipt")
        .is_some_and(serde_json::Value::is_object);
    if accepted && has_receipt {
        return DesktopChatFileReply {
            status,
            body: receipt_data,
        };
    }
    file_refusal_reply(&ScopeError {
        code: ScopeErrorCode::OperationOutcomeUnknown,
        message: "the owning host sent no receipt; the stage was not sent again".into(),
        retryable: false,
        details: serde_json::Value::Null,
    })
}

/// A refusal on the file lane, in the same envelope the owner's own routes answer with.
pub(crate) fn file_refusal_reply(error: &ScopeError) -> DesktopChatFileReply {
    let reply = crate::remote::server::reference_chat_refusal_reply(error);
    DesktopChatFileReply {
        status: reply.status,
        body: reply.body,
    }
}

/// Forwards one chat file operation to the host that owns the pane's session.
///
/// `None` means the pane is not a proxy this daemon knows, and the caller must stage or remove it
/// locally. Both operations are mutations: they are sent once, and a transport failure after
/// dispatch is `OPERATION_OUTCOME_UNKNOWN`, never a retry.
pub(crate) async fn forward_file(
    hosts: &PairedHostService,
    descriptor: Option<Descriptor>,
    session_id: &str,
    op: &ReferenceChatFileOp,
) -> Option<DesktopChatFileReply> {
    let route = PairedChatRoute::for_session(&descriptor?, session_id)?;
    Some(match forward_file_bound(hosts, &route, op).await {
        Ok(reply) => reply,
        Err(error) => file_refusal_reply(&error),
    })
}

async fn forward_file_bound(
    hosts: &PairedHostService,
    route: &PairedChatRoute,
    op: &ReferenceChatFileOp,
) -> Result<DesktopChatFileReply, ScopeError> {
    let identity = read_identity(hosts, &route.host_id).await?;
    let request = file_request(route, &route.bind(&identity), op)?;
    let response = crate::paired_host::client::host_secure_request(
        hosts,
        &route.host_id,
        request.method,
        &request.path,
        request.body.as_deref(),
        CHAT_REPLY_MAX_BYTES,
    )
    .await
    .map_err(|error| transport_error(&error, false))?;
    Ok(file_reply(op, response.status, response.body))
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

    fn stage_params() -> serde_json::Value {
        serde_json::json!({
            "name": "notes.txt",
            "mediaType": "text/plain",
            "sizeBytes": 4,
            "contentBase64": "bm90ZQ==",
        })
    }

    fn stage() -> ReferenceChatFileOp {
        ReferenceChatFileOp::Stage {
            params: stage_params(),
        }
    }

    fn wire_code(reply: &DesktopChatFileReply) -> &str {
        reply.body["error"]["code"].as_str().unwrap_or_default()
    }

    fn print_forwarded(label: &str, request: &ForwardedFile) {
        let body = request
            .body
            .as_deref()
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        println!("{label}: {} {}", request.method, request.path);
        println!("{label} body: {body}");
    }

    #[test]
    fn a_forwarded_stage_posts_the_owner_envelope_to_the_owner_session() {
        let route = route();
        let bound = route.bind(&identity());
        let request = file_request(&route, &bound, &stage()).expect("a stage is forwardable");
        print_forwarded("stage", &request);
        assert_eq!(request.method, "POST");
        let files = "/api/v1/reference-chat/owner-session-9/files";
        assert_eq!(request.path, files);
        let raw = request.body.as_deref().expect("a stage has a body");
        let body: serde_json::Value = serde_json::from_slice(raw).expect("valid json");
        assert_eq!(body["target"]["hostId"], "ref-host");
        assert_eq!(body["target"]["ownerId"], "ref-owner");
        assert_eq!(body["target"]["epoch"], "7");
        assert_eq!(body["target"]["backendSessionId"], "owner-session-9");
        assert_eq!(body["params"], stage_params());
        assert!(!body.to_string().contains("daemon-session"), "{body}");
        let request_id = body["requestId"].as_str().expect("a request id");
        assert!(uuid::Uuid::parse_str(request_id).is_ok(), "{request_id}");

        // Each dispatch names itself: a second stage is a second request, never a replay.
        let again = file_request(&route, &bound, &stage()).expect("a stage is forwardable");
        let raw = again.body.as_deref().expect("a stage has a body");
        let again: serde_json::Value = serde_json::from_slice(raw).expect("valid json");
        assert_ne!(again["requestId"], body["requestId"]);
    }

    #[test]
    fn a_forwarded_removal_names_the_file_in_one_segment_and_the_bound_target() {
        use crate::remote::server::ReferenceChatReadQuery as ReadQuery;

        let route = route();
        let bound = route.bind(&identity());
        let attachment_id = uuid::Uuid::new_v4().to_string();
        for (id, segment) in [
            (attachment_id.as_str(), attachment_id.as_str()),
            ("../escape", "..%2Fescape"),
            ("a/b c", "a%2Fb+c"),
        ] {
            let op = ReferenceChatFileOp::Remove {
                attachment_id: id.into(),
            };
            let request = file_request(&route, &bound, &op).expect("a removal is forwardable");
            print_forwarded("remove", &request);
            assert_eq!(request.method, "DELETE");
            assert!(request.body.is_none());
            let (path, query) = request.path.split_once('?').expect("a removal has a query");
            let expected = format!("/api/v1/reference-chat/owner-session-9/files/{segment}");
            assert_eq!(path, expected);
            let fields: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect();
            assert_eq!(fields.len(), 4, "{query}");
            for (key, value) in [
                ("hostId", "ref-host"),
                ("ownerId", "ref-owner"),
                ("epoch", "7"),
                ("backendSessionId", "owner-session-9"),
            ] {
                assert!(fields.contains(&(key.into(), value.into())), "{query}");
            }

            // The owner's own delete extractor reads the same four fields.
            let uri: axum::http::Uri = format!("http://owner{}", request.path)
                .parse()
                .expect("a valid uri");
            let owner = axum::extract::Query::<ReadQuery>::try_from_uri(&uri)
                .expect("the owner reads the removal query");
            let owner = serde_json::to_value(owner.0).expect("the query encodes");
            assert_eq!(owner["hostId"], "ref-host");
            assert_eq!(owner["ownerId"], "ref-owner");
            assert_eq!(owner["epoch"], "7");
            assert_eq!(owner["backendSessionId"], "owner-session-9");
        }
    }

    #[test]
    fn a_staged_owner_reply_is_the_flat_receipt_the_local_path_returns() {
        let owner = serde_json::json!({
            "ok": true,
            "requestId": "req-9",
            "data": {
                "receipt": {
                    "hostId": "ref-host",
                    "attachmentId": "5d3f9f5e-8f7a-4f55-9c51-1f6f3f6f2a10",
                    "sha256": "abc",
                    "sizeBytes": 4,
                    "mediaType": "text/plain",
                },
                "displayName": "notes.txt",
                "mentionText": "@.ferryx-chat-files/notes.txt ",
            },
        });
        let reply = file_reply(&stage(), 200, owner.to_string().into_bytes());
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, owner["data"]);
    }

    #[test]
    fn a_stage_answered_2xx_without_a_receipt_is_an_unknown_outcome_not_an_attachment() {
        for body in [
            br#"{"ok":false,"data":{"receipt":{}}}"#.to_vec(),
            br#"{"ok":true,"data":{}}"#.to_vec(),
            br#"{"ok":true}"#.to_vec(),
            b"staged".to_vec(),
            Vec::new(),
        ] {
            let reply = file_reply(&stage(), 200, body.clone());
            let shown = String::from_utf8_lossy(&body).into_owned();
            assert_eq!(reply.status, 409, "{shown}");
            assert_eq!(wire_code(&reply), "OPERATION_OUTCOME_UNKNOWN", "{shown}");
            assert_eq!(reply.body["error"]["retryable"], false, "{shown}");
        }
    }

    #[test]
    fn an_owner_refusal_and_an_empty_removal_pass_through_unchanged() {
        // A stale epoch is the owner's call: its TARGET_EXPIRED reaches the pane as it answered.
        let expired = br#"{"ok":false,"error":{"code":"TARGET_EXPIRED","message":"gone"}}"#;
        let reply = file_reply(&stage(), 410, expired.to_vec());
        assert_eq!(reply.status, 410);
        assert_eq!(wire_code(&reply), "TARGET_EXPIRED");
        assert_eq!(reply.body["error"]["message"], "gone");

        let remove = ReferenceChatFileOp::Remove {
            attachment_id: "5d3f9f5e-8f7a-4f55-9c51-1f6f3f6f2a10".into(),
        };
        let removed = file_reply(&remove, 204, Vec::new());
        assert_eq!(removed.status, 204);
        assert_eq!(removed.body, serde_json::Value::Null);
    }

    #[test]
    fn a_file_transport_failure_after_dispatch_is_unknown_and_never_resent() {
        let unknown = file_refusal_reply(&transport_error(&client_error("TIMEOUT", true), false));
        assert_eq!(unknown.status, 409);
        assert_eq!(wire_code(&unknown), "OPERATION_OUTCOME_UNKNOWN");
        assert_eq!(unknown.body["error"]["retryable"], false);

        // A retired pairing generation is the stale-epoch refusal, not an unknown outcome.
        let error = transport_error(&client_error("PAIRED_HOST_STALE_GENERATION", false), false);
        let stale = file_refusal_reply(&error);
        assert_eq!(stale.status, 410);
        assert_eq!(wire_code(&stale), "TARGET_EXPIRED");
    }

    #[test]
    fn a_malformed_or_oversized_stage_is_refused_before_it_crosses_the_link() {
        use crate::scoped_contracts::ATTACHMENT_MAX_FILE_BYTES;

        let route = route();
        let bound = route.bind(&identity());
        let unreadable = ReferenceChatFileOp::Stage {
            params: serde_json::json!({ "name": "notes.txt" }),
        };
        let error = file_request(&route, &bound, &unreadable).expect_err("unreadable params");
        assert_eq!(error.code, ScopeErrorCode::InvalidRequest);

        let mut params = stage_params();
        params["sizeBytes"] = serde_json::json!(ATTACHMENT_MAX_FILE_BYTES + 1);
        let declared = ReferenceChatFileOp::Stage { params };
        let error = file_request(&route, &bound, &declared).expect_err("over the per-file cap");
        assert_eq!(error.code, ScopeErrorCode::PayloadTooLarge);

        // A small declared size cannot smuggle a body past the route's own envelope cap.
        let mut params = stage_params();
        let filler = "A".repeat(crate::remote::server::REFERENCE_CHAT_MUTATION_MAX_BYTES);
        params["contentBase64"] = serde_json::Value::String(filler);
        let smuggled = ReferenceChatFileOp::Stage { params };
        let error = file_request(&route, &bound, &smuggled).expect_err("over the envelope cap");
        assert_eq!(error.code, ScopeErrorCode::PayloadTooLarge);
    }

    #[test]
    fn a_file_for_a_pane_that_is_not_a_proxy_is_not_this_lanes() {
        assert!(PairedChatRoute::for_session(&descriptor(), "local-session-1").is_none());
        let route = PairedChatRoute::for_session(&descriptor(), "daemon-session:abc")
            .expect("a proxy pane resolves");
        assert_eq!(route.session_id, "owner-session-9");
    }

    #[tokio::test]
    async fn forward_file_answers_only_for_a_proxy_pane_and_never_guesses_an_outcome() {
        let root = tempfile::tempdir().expect("tempdir");
        let hosts = PairedHostService::open(root.path().join("paired"));
        let unknown_pane = forward_file(&hosts, None, "daemon-session:abc", &stage()).await;
        assert!(unknown_pane.is_none());
        let local = forward_file(&hosts, Some(descriptor()), "local-session-1", &stage()).await;
        assert!(local.is_none());
        // A proxy pane on a host this daemon never paired: refused before anything is sent, so
        // the outcome is known and nothing was staged anywhere.
        let refused = forward_file(&hosts, Some(descriptor()), "daemon-session:abc", &stage())
            .await
            .expect("a proxy pane is this lane's");
        assert!(!(200..300).contains(&refused.status), "{refused:?}");
        assert_ne!(wire_code(&refused), "OPERATION_OUTCOME_UNKNOWN");
        assert!(!wire_code(&refused).is_empty(), "{refused:?}");
    }
}
