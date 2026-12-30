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
//!
//! A refusal this lane answers names the owning host and, when it is known, why the host cannot
//! serve chat (`details: { hostId, hostLabel, cause }`), so the pane can say what to do next:
//! update Ferryx there, wait for it, pair it again, or reopen the pane.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::reference_chat::files::reference_file_bounds_check;
use crate::reference_chat::types::ReferenceFileStagePayload;
use ferryx_daemon_protocol::protocol::DesktopChatFileReply;
use ferryx_daemon_protocol::protocol::DesktopReferenceChatKind;
use ferryx_daemon_protocol::protocol::DesktopReferenceChatReply;
use ferryx_daemon_protocol::protocol::DesktopReferenceChatRequest;
use ferryx_daemon_protocol::protocol::ReferenceChatFileOp;
use ferryx_foundation::scoped_contracts::{Epoch, ScopeError, ScopeErrorCode, TargetRef};
use ferryx_paired_host_runtime::client::ClientError;
use ferryx_paired_host_runtime::inventory::{GrantScope, HostView};
use ferryx_paired_host_runtime::service::PairedHostService;
use ferryx_terminal_runtime::paired_daemon::Descriptor;

/// Where a forwarded chat request goes: the owning host's own route for its own session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedChatRoute {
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
pub struct OwnerIdentity {
    pub reference_host_id: String,
    pub reference_owner_id: String,
}

impl PairedChatRoute {
    /// Resolves the route a proxy pane's chat belongs on.
    ///
    /// `None` means the pane is not a proxy this daemon knows — a local session, or a descriptor
    /// already dropped — and it must be answered locally, never over the network.
    pub fn resolve(
        descriptor: &Descriptor,
        target: &crate::reference_chat::types::ReferenceTargetRef,
    ) -> Option<Self> {
        Self::for_session(descriptor, &target.target.backend_session_id)
    }

    /// The same route for a pane named only by its backend session id, as the file lane names it.
    pub fn for_session(descriptor: &Descriptor, backend_session_id: &str) -> Option<Self> {
        if !ferryx_terminal_runtime::paired_runtime::Runtime::owns(backend_session_id) {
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
    pub fn bind(&self, identity: &OwnerIdentity) -> TargetRef {
        TargetRef {
            host_id: identity.reference_host_id.clone(),
            owner_id: identity.reference_owner_id.clone(),
            epoch: self.daemon_epoch,
            backend_session_id: self.session_id.clone(),
        }
    }

    pub fn path(&self, kind: DesktopReferenceChatKind) -> String {
        let leaf = match kind {
            DesktopReferenceChatKind::History => "history",
            DesktopReferenceChatKind::Prompt => "prompt",
            DesktopReferenceChatKind::Submit => "submit",
            DesktopReferenceChatKind::Stop => "stop",
            DesktopReferenceChatKind::Answer => "answer",
            DesktopReferenceChatKind::Control => "control",
            DesktopReferenceChatKind::ResolvePrompt => "prompt/resolve",
            DesktopReferenceChatKind::Payload => "payload",
            DesktopReferenceChatKind::Image => "image",
            DesktopReferenceChatKind::WorkspaceFiles => "workspace-files",
            DesktopReferenceChatKind::Queue => "queue",
        };
        format!("{}/{leaf}", self.session_path())
    }

    /// The owner's file route for this session, or one staged file under it.
    pub fn files_path(&self, attachment_id: Option<&str>) -> String {
        match attachment_id {
            None => format!("{}/files", self.session_path()),
            Some(id) => format!("{}/files/{}", self.session_path(), path_segment(id)),
        }
    }

    fn session_path(&self) -> String {
        format!(
            "{}/{}",
            crate::reference_chat::types::REFERENCE_CHAT_ROUTE_PREFIX,
            path_segment(&self.session_id)
        )
    }
}

/// One value as one path segment. Every byte outside RFC 3986's unreserved set is
/// percent-encoded (`%2F`, `%20`, `%25`, ...), so a `/` or `?` inside it can never address another
/// route, and the owner's path extractor reads back exactly the value that was sent. Form encoding
/// would not: it writes a space as `+`, which a path reads back as a literal `+`.
pub fn path_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut segment = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            segment.push(char::from(byte));
        } else {
            segment.push('%');
            segment.push(char::from(HEX[usize::from(byte >> 4)]));
            segment.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    segment
}

/// Why a paired owner cannot serve chat, as a refusal's `details.cause` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalCause {
    /// The owner's capability document lacks what this lane needs: it runs an older Ferryx.
    OwnerTooOld,
    /// The owner did not answer in time, or the link to it is down.
    Unreachable,
    /// This computer holds no usable machine pairing for the owner.
    RepairRequired,
    /// The pane's session on the owner is gone.
    Expired,
}

impl RefusalCause {
    pub fn wire(self) -> &'static str {
        match self {
            Self::OwnerTooOld => "ownerTooOld",
            Self::Unreachable => "unreachable",
            Self::RepairRequired => "repairRequired",
            Self::Expired => "expired",
        }
    }

    /// The sentence a refusal with this cause carries, naming the host and the next step.
    pub fn message(self, host_label: &str) -> String {
        match self {
            Self::OwnerTooOld => format!("Update Ferryx on {host_label} to use chat there."),
            Self::Unreachable => format!("{host_label} is not reachable right now."),
            Self::RepairRequired => format!("Pair {host_label} again to use chat."),
            Self::Expired => format!("This pane's session on {host_label} has ended."),
        }
    }
}

/// The owning host a refusal names, as this computer's paired inventory knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerHost {
    pub host_id: String,
    /// The inventory's display label, or the host id when the row has none or is gone.
    pub host_label: String,
    /// Whether a machine-scoped row exists. `HOST_UNAVAILABLE` from such a host is a link that
    /// failed; without one it is the missing pairing itself.
    pub machine_row: bool,
}

impl OwnerHost {
    pub fn from_view(view: &HostView) -> Self {
        let label = view.display_label.trim();
        Self {
            host_id: view.host_id.clone(),
            host_label: if label.is_empty() {
                view.host_id.clone()
            } else {
                label.to_owned()
            },
            machine_row: view.grant_scope == GrantScope::Machine,
        }
    }

    /// A host this computer's inventory does not list, named by its id.
    pub fn unlisted(host_id: &str) -> Self {
        Self {
            host_id: host_id.to_owned(),
            host_label: host_id.to_owned(),
            machine_row: false,
        }
    }

    /// The host as this computer's paired inventory lists it, or the refusal an unreadable
    /// inventory earns ([`inventory_unreadable`]).
    pub async fn lookup(hosts: &PairedHostService, host_id: &str) -> Result<Self, ScopeError> {
        let rows = hosts
            .list()
            .await
            .map_err(|error| inventory_unreadable(host_id, &ClientError::from(error)))?;
        let row = rows.into_iter().find(|row| row.host_id == host_id);
        let owner = row.map_or_else(|| Self::unlisted(host_id), |row| Self::from_view(&row));
        Ok(owner)
    }

    /// `{ hostId, hostLabel }`, and `cause` when it is known.
    pub fn details(&self, cause: Option<RefusalCause>) -> serde_json::Map<String, Value> {
        let mut details = serde_json::Map::new();
        details.insert("hostId".into(), Value::from(self.host_id.as_str()));
        details.insert("hostLabel".into(), Value::from(self.host_label.as_str()));
        if let Some(cause) = cause {
            details.insert("cause".into(), Value::from(cause.wire()));
        }
        details
    }

    /// A refusal naming this host, in the cause's own sentence.
    pub fn refusal(&self, code: ScopeErrorCode, cause: RefusalCause) -> ScopeError {
        ScopeError {
            code,
            message: cause.message(&self.host_label),
            retryable: matches!(
                code,
                ScopeErrorCode::Timeout | ScopeErrorCode::InventoryIncomplete
            ),
            details: Value::Object(self.details(Some(cause))),
        }
    }
}

/// This computer's paired inventory could not be read, so nothing here knows whether the host is
/// paired at all. Both forward lanes answer it the same way: a local outage, retryable, with the
/// host named by its id and the `unreachable` cause, never "pair it again".
pub fn inventory_unreadable(host_id: &str, error: &ClientError) -> ScopeError {
    let owner = OwnerHost::unlisted(host_id);
    ScopeError {
        code: ScopeErrorCode::InventoryIncomplete,
        message: format!(
            "this computer's paired hosts could not be read ({})",
            error.code
        ),
        retryable: true,
        details: Value::Object(owner.details(Some(RefusalCause::Unreachable))),
    }
}

/// Reads an owner's published identity out of its capability document.
///
/// A document without `referenceHostId` comes from a Ferryx older than this lane: `ownerTooOld`.
pub fn owner_identity(document: &Value, owner: &OwnerHost) -> Result<OwnerIdentity, ScopeError> {
    serde_json::from_value(document.clone())
        .map_err(|_| owner.refusal(ScopeErrorCode::Unsupported, RefusalCause::OwnerTooOld))
}

/// The owner's capability document came back with an error status.
///
/// That is not a document lacking a capability: a refused bearer has to be paired again, a
/// missing route is an older build, and anything else is an outage the reader may retry.
pub fn capability_status(status: u16, owner: &OwnerHost) -> Result<(), ScopeError> {
    match status {
        200..=299 => Ok(()),
        401 | 403 => Err(owner.refusal(ScopeErrorCode::Unsupported, RefusalCause::RepairRequired)),
        404 => Err(owner.refusal(ScopeErrorCode::Unsupported, RefusalCause::OwnerTooOld)),
        _ => Err(owner.refusal(
            ScopeErrorCode::InventoryIncomplete,
            RefusalCause::Unreachable,
        )),
    }
}

/// Names the owning host in an owner refusal's `details`, keeping its status, code and message.
///
/// The owner's own keys win. An owner `TARGET_EXPIRED` is the `expired` cause; any other cause is
/// the caller's to state.
pub fn name_owner_refusal(body: &mut Value, owner: &OwnerHost, cause: Option<RefusalCause>) {
    let Some(error) = body.get_mut("error").and_then(Value::as_object_mut) else {
        return;
    };
    let expired = error.get("code").and_then(Value::as_str) == Some("TARGET_EXPIRED");
    let cause = cause.or(expired.then_some(RefusalCause::Expired));
    let details = error
        .entry("details")
        .or_insert_with(|| Value::Object(Default::default()));
    if !details.is_object() {
        *details = Value::Object(Default::default());
    }
    if let Some(details) = details.as_object_mut() {
        for (key, value) in owner.details(cause) {
            details.entry(key).or_insert(value);
        }
    }
}

/// The wire code of an `{ error }` body, if it is one.
fn refusal_code(body: &Value) -> Option<&str> {
    body.get("error")?.get("code")?.as_str()
}

/// The query string a forwarded read carries, with the pane's target rebound to the owner.
///
/// The parameters come from the desktop lane's own reader, so a cursor, a limit or a replacement
/// anchor can never be dropped or reshaped differently on this path.
pub fn read_query_string(
    request: &DesktopReferenceChatRequest,
    target: &TargetRef,
) -> Result<String, ScopeError> {
    // A payload ref addresses a staged file route, not a history or prompt read.
    let query = crate::reference_chat::wire::desktop_reference_read_query(request, Some(target))?;
    query_string(&query)
}

/// The query a forwarded file removal carries: the rebound target alone.
///
/// A removal has no `DesktopReferenceChatRequest`, and the owner's delete route binds its target
/// from exactly these four fields of its `ReferenceChatReadQuery` (`hostId`, `ownerId`, `epoch`,
/// `backendSessionId`), the way every other read on the surface does.
pub fn target_query_string(target: &TargetRef) -> Result<String, ScopeError> {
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
pub fn mutation_body(
    request: &DesktopReferenceChatRequest,
    target: &TargetRef,
) -> Result<Vec<u8>, ScopeError> {
    let envelope =
        crate::reference_chat::wire::desktop_reference_mutation_envelope(request, target);
    serde_json::to_vec(&envelope).map_err(|error| ScopeError {
        code: ScopeErrorCode::InvalidRequest,
        message: format!("the mutation envelope is not writable: {error}"),
        retryable: false,
        details: serde_json::Value::Null,
    })
}

/// Maps a paired-host transport failure onto the frozen scope envelope, naming the owner.
///
/// A mutation that may already have landed is unknown and non-retryable. That covers a lost
/// reply, and also the two ways `host_secure_request` abandons an exchange it already started: its
/// outer budget running out (`TIMEOUT`) and a re-pair retiring the row mid-request
/// (`PAIRED_HOST_STALE_GENERATION`). The owner may have applied the write either way, so neither
/// is a retryable timeout or a definite expiry. The same failure on a read is an outage, which
/// the caller may repeat because nothing was written.
pub fn transport_error(error: &ClientError, read: bool, owner: &OwnerHost) -> ScopeError {
    let abandoned = matches!(
        error.code.as_str(),
        "OPERATION_OUTCOME_UNKNOWN" | "TIMEOUT" | "PAIRED_HOST_STALE_GENERATION"
    );
    if !read && (error.ambiguous || abandoned) {
        return ScopeError {
            code: ScopeErrorCode::OperationOutcomeUnknown,
            message: format!(
                "{} may have applied this request; it was not sent again",
                owner.host_label
            ),
            retryable: false,
            details: Value::Object(owner.details(None)),
        };
    }
    match error.code.as_str() {
        "TIMEOUT" => owner.refusal(ScopeErrorCode::Timeout, RefusalCause::Unreachable),
        "PAIRED_HOST_STALE_GENERATION" => {
            owner.refusal(ScopeErrorCode::TargetExpired, RefusalCause::Expired)
        }
        "NOT_FOUND" => ScopeError {
            code: ScopeErrorCode::NotFound,
            message: format!("{} has no such chat route", owner.host_label),
            retryable: false,
            details: Value::Object(owner.details(None)),
        },
        // A row that predates the end-to-end attach, or no machine-scoped row at all: the host
        // must be paired again before chat can reach it, which no retry repairs.
        "REPAIR_REQUIRED" => {
            owner.refusal(ScopeErrorCode::Unsupported, RefusalCause::RepairRequired)
        }
        "HOST_UNAVAILABLE" if !owner.machine_row => {
            owner.refusal(ScopeErrorCode::Unsupported, RefusalCause::RepairRequired)
        }
        // With a machine row, `HOST_UNAVAILABLE` is the link failing, like every other code.
        _ => owner.refusal(
            ScopeErrorCode::InventoryIncomplete,
            RefusalCause::Unreachable,
        ),
    }
}

/// One forwarded file operation, as it goes on the wire to the owning host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardedFile {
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
pub fn file_request(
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
            if body.len() > crate::reference_chat::wire::REFERENCE_CHAT_MUTATION_MAX_BYTES {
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
pub fn file_reply(op: &ReferenceChatFileOp, status: u16, body: Vec<u8>) -> DesktopChatFileReply {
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
pub fn file_refusal_reply(error: &ScopeError) -> DesktopChatFileReply {
    let reply = crate::reference_chat::wire::reference_chat_refusal_reply(error);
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
pub async fn forward_file(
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
    let owner = OwnerHost::lookup(hosts, &route.host_id).await?;
    let identity = read_identity(hosts, &owner, None).await?;
    let request = file_request(route, &route.bind(&identity), op)?;
    let response = ferryx_paired_host_runtime::client::host_secure_request(
        hosts,
        &route.host_id,
        request.method,
        &request.path,
        request.body.as_deref(),
        CHAT_REPLY_MAX_BYTES,
    )
    .await
    .map_err(|error| transport_error(&error, false, &owner))?;
    let mut reply = file_reply(op, response.status, response.body);
    name_expired_refusal(&mut reply.body, &owner);
    Ok(reply)
}

/// Forwards one chat request to the host that owns the pane's session.
///
/// `None` means the pane is not a proxy this daemon knows, and the caller must answer it locally.
pub async fn forward(
    hosts: &PairedHostService,
    descriptor: Option<Descriptor>,
    request: &DesktopReferenceChatRequest,
) -> Option<DesktopReferenceChatReply> {
    let route = PairedChatRoute::resolve(&descriptor?, &request.target)?;
    Some(match forward_bound(hosts, &route, request).await {
        Ok(reply) => reply,
        Err(error) => crate::reference_chat::wire::reference_chat_refusal_reply(&error),
    })
}

async fn forward_bound(
    hosts: &PairedHostService,
    route: &PairedChatRoute,
    request: &DesktopReferenceChatRequest,
) -> Result<DesktopReferenceChatReply, ScopeError> {
    let owner = OwnerHost::lookup(hosts, &route.host_id).await?;
    let required = (request.kind == DesktopReferenceChatKind::Queue)
        .then_some(crate::reference_chat::types::REFERENCE_SEND_QUEUE_V1);
    let identity = read_identity(hosts, &owner, required).await?;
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
    let response = ferryx_paired_host_runtime::client::host_secure_request(
        hosts,
        &route.host_id,
        method,
        &path,
        payload.as_deref(),
        CHAT_REPLY_MAX_BYTES,
    )
    .await
    .map_err(|error| transport_error(&error, request.kind.is_read(), &owner))?;
    let mut reply = owner_reply(response.status, response.body);
    name_expired_refusal(&mut reply.body, &owner);
    Ok(reply)
}

/// An owner `TARGET_EXPIRED` names the host and the `expired` cause beside the owner's own code.
/// Every other owner answer, a session route's `NOT_FOUND` included, passes through unchanged.
fn name_expired_refusal(body: &mut Value, owner: &OwnerHost) {
    if refusal_code(body) == Some("TARGET_EXPIRED") {
        name_owner_refusal(body, owner, None);
    }
}

const CHAT_REPLY_MAX_BYTES: usize = crate::reference_chat::wire::REFERENCE_CHAT_MUTATION_MAX_BYTES;

const IDENTITY_MAX_BYTES: usize =
    ferryx_daemon_client::remote::machine_protocol::MACHINE_JSON_MAX_BYTES;

const CAPABILITIES_PATH: &str = "/api/v1/capabilities";

async fn read_identity(
    hosts: &PairedHostService,
    owner: &OwnerHost,
    required: Option<&str>,
) -> Result<OwnerIdentity, ScopeError> {
    let response = ferryx_paired_host_runtime::client::host_secure_request(
        hosts,
        &owner.host_id,
        "GET",
        CAPABILITIES_PATH,
        None,
        IDENTITY_MAX_BYTES,
    )
    .await
    .map_err(|error| transport_error(&error, true, owner))?;
    capability_status(response.status, owner)?;
    let document: Value = serde_json::from_slice(&response.body)
        .map_err(|_| owner.refusal(ScopeErrorCode::Unsupported, RefusalCause::OwnerTooOld))?;
    if let Some(required) = required {
        require_owner_capability(&document, required, owner)?;
    }
    owner_identity(&document, owner)
}

/// Refuses an owner whose capability document does not name `required`.
pub fn require_owner_capability(
    document: &Value,
    required: &str,
    owner: &OwnerHost,
) -> Result<(), ScopeError> {
    let advertised = document
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|item| item.as_str() == Some(required)));
    match advertised {
        true => Ok(()),
        false => Err(owner.refusal(ScopeErrorCode::Unsupported, RefusalCause::OwnerTooOld)),
    }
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
    use crate::reference_chat::types::ReferenceTargetRef;

    fn descriptor() -> Descriptor {
        Descriptor {
            host_id: "host-1".into(),
            generation: Epoch(3),
            target: ferryx_daemon_client::remote::machine_protocol::RemoteTerminalTarget {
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
            (DesktopReferenceChatKind::Control, "control"),
            (DesktopReferenceChatKind::ResolvePrompt, "prompt/resolve"),
            (DesktopReferenceChatKind::Payload, "payload"),
            (DesktopReferenceChatKind::Image, "image"),
            (DesktopReferenceChatKind::WorkspaceFiles, "workspace-files"),
        ] {
            assert_eq!(
                route.path(kind),
                format!("/api/v1/reference-chat/owner-session-9/{leaf}")
            );
        }
    }

    #[test]
    fn forwarded_v2_reads_and_mutations_preserve_their_wire_shapes() {
        let bound = route().bind(&identity());

        let payload_q = read_query_string(
            &request(
                DesktopReferenceChatKind::Payload,
                serde_json::json!({ "payloadRef": "fp1.abc" }),
            ),
            &bound,
        )
        .expect("payload query");
        assert!(payload_q.contains("ref=fp1.abc"), "{payload_q}");

        let image_q = read_query_string(
            &request(
                DesktopReferenceChatKind::Image,
                serde_json::json!({ "imageRef": "pi:call_1:0" }),
            ),
            &bound,
        )
        .expect("image query");
        assert!(image_q.contains("ref=pi%3Acall_1%3A0"), "{image_q}");

        let files_q = read_query_string(
            &request(
                DesktopReferenceChatKind::WorkspaceFiles,
                serde_json::json!({ "q": "main", "limit": 20 }),
            ),
            &bound,
        )
        .expect("workspace-files query");
        assert!(files_q.contains("q=main"), "{files_q}");
        assert!(files_q.contains("limit=20"), "{files_q}");

        let control_body = mutation_body(
            &request(
                DesktopReferenceChatKind::Control,
                serde_json::json!({ "controlId": "model", "valueId": "sonnet" }),
            ),
            &bound,
        )
        .expect("control body");
        let parsed_control: serde_json::Value = serde_json::from_slice(&control_body).unwrap();
        assert_eq!(parsed_control["controlId"], "model");
        assert_eq!(parsed_control["valueId"], "sonnet");
        assert_eq!(parsed_control["registryId"], "claude");
        assert_eq!(
            parsed_control["target"]["backendSessionId"],
            "owner-session-9"
        );
        assert!(parsed_control.get("params").is_none());

        let resolve_body = mutation_body(
            &request(
                DesktopReferenceChatKind::ResolvePrompt,
                serde_json::json!({ "promptId": "p-1", "screenRevision": "rev-7" }),
            ),
            &bound,
        )
        .expect("resolve prompt body");
        let parsed_resolve: serde_json::Value = serde_json::from_slice(&resolve_body).unwrap();
        assert_eq!(parsed_resolve["params"]["promptId"], "p-1");
        assert_eq!(parsed_resolve["params"]["screenRevision"], "rev-7");
        assert_eq!(parsed_resolve["requestId"], "req-1");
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

    /// A host this computer holds a machine pairing for.
    fn paired_owner() -> OwnerHost {
        OwnerHost {
            host_id: "host-1".into(),
            host_label: "studio".into(),
            machine_row: true,
        }
    }

    fn cause_of(error: &ScopeError) -> Option<&str> {
        error
            .details
            .get("cause")
            .and_then(serde_json::Value::as_str)
    }

    #[test]
    fn an_ambiguous_mutation_failure_is_unknown_and_not_retryable() {
        let scope = transport_error(&client_error("TIMEOUT", true), false, &paired_owner());
        assert_eq!(scope.code, ScopeErrorCode::OperationOutcomeUnknown);
        assert!(!scope.retryable);
    }

    #[test]
    fn an_abandoned_dispatched_mutation_is_unknown_never_a_timeout_or_an_expiry() {
        // `host_secure_request`'s outer budget and a re-pair mid-request both answer a local,
        // non-ambiguous code after the write was sent: the owner may have applied it.
        for code in ["TIMEOUT", "PAIRED_HOST_STALE_GENERATION"] {
            let scope = transport_error(&client_error(code, false), false, &paired_owner());
            assert_eq!(
                scope.code,
                ScopeErrorCode::OperationOutcomeUnknown,
                "{code}"
            );
            assert!(!scope.retryable, "{code}");
            assert_eq!(scope.details["hostId"], "host-1", "{code}");
            assert_eq!(scope.details["hostLabel"], "studio", "{code}");
            assert_eq!(cause_of(&scope), None, "{code}");
            assert!(scope.message.contains("studio"), "{}", scope.message);
        }
    }

    #[test]
    fn a_read_timeout_is_retryable() {
        let scope = transport_error(&client_error("TIMEOUT", false), true, &paired_owner());
        assert_eq!(scope.code, ScopeErrorCode::Timeout);
        assert!(scope.retryable);
        assert_eq!(cause_of(&scope), Some("unreachable"));
        assert!(scope.message.contains("studio"), "{}", scope.message);
    }

    #[test]
    fn an_unpaired_host_is_a_permanent_refusal_not_an_outage() {
        let unpaired = OwnerHost::unlisted("host-1");
        let paired = paired_owner();
        for (code, owner) in [
            ("HOST_UNAVAILABLE", &unpaired),
            ("REPAIR_REQUIRED", &unpaired),
            ("REPAIR_REQUIRED", &paired),
        ] {
            let scope = transport_error(&client_error(code, false), true, owner);
            assert_eq!(scope.code, ScopeErrorCode::Unsupported, "{code}");
            assert!(!scope.retryable, "{code}");
            assert_eq!(cause_of(&scope), Some("repairRequired"), "{code}");
        }
        let scope = transport_error(&client_error("HOST_UNAVAILABLE", false), true, &unpaired);
        assert!(scope.message.contains("host-1"), "{}", scope.message);
        // The id stands in for a label the inventory does not have.
        assert_eq!(scope.details["hostLabel"], "host-1");
    }

    #[test]
    fn a_link_failure_to_a_paired_host_is_an_outage_the_reader_may_retry() {
        for code in [
            "HOST_UNAVAILABLE",
            "MACHINE_OFFLINE",
            "PAIRED_HOST_INVALID_RESPONSE",
        ] {
            let scope = transport_error(&client_error(code, false), true, &paired_owner());
            assert_eq!(scope.code, ScopeErrorCode::InventoryIncomplete, "{code}");
            assert!(scope.retryable, "{code}");
            assert_eq!(cause_of(&scope), Some("unreachable"), "{code}");
        }
    }

    #[test]
    fn an_unreadable_inventory_is_a_local_outage_not_a_missing_pairing() {
        let error = client_error("INVENTORY_INVALID", false);
        let scope = inventory_unreadable("host-1", &error);
        assert_eq!(scope.code, ScopeErrorCode::InventoryIncomplete);
        assert!(scope.retryable);
        assert_eq!(cause_of(&scope), Some("unreachable"));
        assert_eq!(scope.details["hostId"], "host-1");
        assert_eq!(scope.details["hostLabel"], "host-1");
    }

    #[test]
    fn a_retired_epoch_is_a_target_expiry() {
        let error = client_error("PAIRED_HOST_STALE_GENERATION", false);
        let scope = transport_error(&error, true, &paired_owner());
        assert_eq!(scope.code, ScopeErrorCode::TargetExpired);
        assert_eq!(cause_of(&scope), Some("expired"));
    }

    #[test]
    fn each_cause_names_the_host_and_the_next_step() {
        let owner = paired_owner();
        for (cause, wire) in [
            (RefusalCause::OwnerTooOld, "ownerTooOld"),
            (RefusalCause::Unreachable, "unreachable"),
            (RefusalCause::RepairRequired, "repairRequired"),
            (RefusalCause::Expired, "expired"),
        ] {
            let scope = owner.refusal(ScopeErrorCode::Unsupported, cause);
            assert!(scope.message.contains("studio"), "{}", scope.message);
            assert_eq!(
                scope.details,
                serde_json::json!({ "hostId": "host-1", "hostLabel": "studio", "cause": wire })
            );
            // The reply the desktop receives carries the same `details` under `error`.
            let reply = crate::reference_chat::wire::reference_chat_refusal_reply(&scope);
            assert_eq!(reply.body["error"]["details"], scope.details);
            assert_eq!(reply.body["error"]["message"], scope.message.as_str());
            let file = file_refusal_reply(&scope);
            assert_eq!(file.body["error"]["details"]["cause"], wire);
        }
    }

    #[test]
    fn an_inventory_row_without_a_label_is_named_by_its_id() {
        let row = HostView {
            host_id: "host-9".into(),
            relay_origin: "https://relay.example".into(),
            machine_id: "machine-9".into(),
            display_label: "  ".into(),
            grant_scope: GrantScope::Machine,
            generation: Epoch(1),
            auth_status: ferryx_paired_host_runtime::inventory::AuthStatus::Paired,
            online: true,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: None,
            published_origins: Vec::new(),
        };
        let owner = OwnerHost::from_view(&row);
        assert_eq!(owner.host_label, "host-9");
        assert!(owner.machine_row);
        let labelled = OwnerHost::from_view(&HostView {
            display_label: "studio".into(),
            grant_scope: GrantScope::Mirror,
            ..row
        });
        assert_eq!(labelled.host_label, "studio");
        assert!(!labelled.machine_row);
    }

    #[test]
    fn an_owner_without_published_identity_is_too_old() {
        let error = owner_identity(
            &serde_json::json!({ "machineId": "machine-1" }),
            &paired_owner(),
        )
        .expect_err("the identity fields are absent");
        assert_eq!(error.code, ScopeErrorCode::Unsupported);
        assert!(!error.retryable);
        assert_eq!(cause_of(&error), Some("ownerTooOld"));
        assert!(error.message.contains("studio"), "{}", error.message);
    }

    #[test]
    fn a_capability_document_answered_with_an_error_is_not_called_too_old() {
        let owner = paired_owner();
        assert!(capability_status(200, &owner).is_ok());
        for (status, code, cause) in [
            (401, ScopeErrorCode::Unsupported, "repairRequired"),
            (403, ScopeErrorCode::Unsupported, "repairRequired"),
            (404, ScopeErrorCode::Unsupported, "ownerTooOld"),
            (502, ScopeErrorCode::InventoryIncomplete, "unreachable"),
            (503, ScopeErrorCode::InventoryIncomplete, "unreachable"),
        ] {
            let error = capability_status(status, &owner).expect_err("an error status");
            assert_eq!(error.code, code, "{status}");
            assert_eq!(cause_of(&error), Some(cause), "{status}");
        }
    }

    #[test]
    fn an_owner_identity_is_read_from_its_own_document() {
        let published = owner_identity(
            &serde_json::json!({
                "machineId": "machine-1",
                "referenceHostId": "ref-host",
                "referenceOwnerId": "ref-owner",
                "daemonEpoch": "7",
            }),
            &paired_owner(),
        )
        .expect("the identity fields are present");
        assert_eq!(published, identity());
    }

    #[test]
    fn an_owner_expiry_is_named_and_a_session_not_found_passes_through_unchanged() {
        let owner = paired_owner();
        let mut expired = owner_reply(
            410,
            br#"{"error":{"code":"TARGET_EXPIRED","message":"gone","retryable":false}}"#.to_vec(),
        );
        name_expired_refusal(&mut expired.body, &owner);
        assert_eq!(expired.status, 410);
        assert_eq!(expired.body["error"]["code"], "TARGET_EXPIRED");
        assert_eq!(expired.body["error"]["message"], "gone");
        assert_eq!(
            expired.body["error"]["details"],
            serde_json::json!({ "hostId": "host-1", "hostLabel": "studio", "cause": "expired" })
        );

        let raw = br#"{"error":{"code":"NOT_FOUND","message":"NOT_FOUND","details":{}}}"#.to_vec();
        let mut missing = owner_reply(404, raw.clone());
        name_expired_refusal(&mut missing.body, &owner);
        assert_eq!(missing.status, 404);
        assert_eq!(
            missing.body,
            serde_json::from_slice::<serde_json::Value>(&raw).unwrap()
        );
    }

    #[test]
    fn an_owner_refusal_keeps_its_own_details_when_it_is_named() {
        let mut body = serde_json::json!({ "error": {
            "code": "TARGET_EXPIRED",
            "message": "gone",
            "details": { "hostId": "owner-said", "epoch": "8" },
        } });
        name_owner_refusal(&mut body, &paired_owner(), None);
        assert_eq!(body["error"]["details"]["hostId"], "owner-said");
        assert_eq!(body["error"]["details"]["epoch"], "8");
        assert_eq!(body["error"]["details"]["hostLabel"], "studio");
        assert_eq!(body["error"]["details"]["cause"], "expired");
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

    #[test]
    fn a_forwarded_stage_posts_the_owner_envelope_to_the_owner_session() {
        let route = route();
        let bound = route.bind(&identity());
        let request = file_request(&route, &bound, &stage()).expect("a stage is forwardable");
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
        use crate::reference_chat::wire::ReferenceChatReadQuery as ReadQuery;

        let route = route();
        let bound = route.bind(&identity());
        let attachment_id = uuid::Uuid::new_v4().to_string();
        for (id, segment) in [
            (attachment_id.as_str(), attachment_id.as_str()),
            ("../escape", "..%2Fescape"),
            ("a/b c", "a%2Fb%20c"),
            ("a+b%", "a%2Bb%25"),
        ] {
            let op = ReferenceChatFileOp::Remove {
                attachment_id: id.into(),
            };
            let request = file_request(&route, &bound, &op).expect("a removal is forwardable");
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
        let owner = paired_owner();
        let lost = transport_error(&client_error("TIMEOUT", true), false, &owner);
        let unknown = file_refusal_reply(&lost);
        assert_eq!(unknown.status, 409);
        assert_eq!(wire_code(&unknown), "OPERATION_OUTCOME_UNKNOWN");
        assert_eq!(unknown.body["error"]["retryable"], false);
        assert_eq!(unknown.body["error"]["details"]["hostId"], "host-1");

        // A pairing generation retired while the stage was in flight is not a definite 410: the
        // owner may already hold the bytes, so it is the same unknown outcome.
        let error = client_error("PAIRED_HOST_STALE_GENERATION", false);
        let stale = file_refusal_reply(&transport_error(&error, false, &owner));
        assert_eq!(stale.status, 409);
        assert_eq!(wire_code(&stale), "OPERATION_OUTCOME_UNKNOWN");
        assert_eq!(stale.body["error"]["retryable"], false);

        // So is the request's own outer budget running out after dispatch.
        let error = client_error("TIMEOUT", false);
        let timed_out = file_refusal_reply(&transport_error(&error, false, &owner));
        assert_eq!(timed_out.status, 409);
        assert_eq!(wire_code(&timed_out), "OPERATION_OUTCOME_UNKNOWN");
    }

    #[test]
    fn a_malformed_or_oversized_stage_is_refused_before_it_crosses_the_link() {
        use ferryx_foundation::scoped_contracts::ATTACHMENT_MAX_FILE_BYTES;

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
        let filler = "A".repeat(crate::reference_chat::wire::REFERENCE_CHAT_MUTATION_MAX_BYTES);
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
        let details = &refused.body["error"]["details"];
        assert_eq!(details["cause"], "repairRequired", "{refused:?}");
        assert_eq!(details["hostId"], "host-1", "{refused:?}");
        assert_eq!(details["hostLabel"], "host-1", "{refused:?}");
    }
}
