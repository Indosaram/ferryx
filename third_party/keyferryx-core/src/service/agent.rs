//! Agent surface dispatch. Every owner-only method is rejected here.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};
use uuid::Uuid;

use crate::audit::Event;
use crate::lease::{revoke_lease, revoke_principal, Purpose};
use crate::policy::PolicyDecision;

use super::broker::{
    is_forbidden_agent_method, parse_item_id, parse_purpose, presence_error_code, Broker,
    BrokerError,
};
use super::protocol::{
    ApprovalInfo, ApprovalKind, ApprovalOutcome, Envelope, ErrorBody, LeaseStatus, Principal,
    Reply, Status,
};
use super::transport::read_frame;
#[cfg(not(unix))]
use super::transport::read_tcp_frame;

/// Agent-side methods that have a real implementation in this wave.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentMethod {
    Hello,
    Status,
    ListItems,
    Register,
    RequestLease,
    LeaseStatus,
    RevokeOwn,
    NotImplemented,
    Unsupported,
    Forbidden,
    Unknown,
}

impl AgentMethod {
    /// Maps a method name to one dispatch slot; forbidden names never reach owner code.
    #[must_use]
    pub fn parse(method: &str) -> Self {
        match method {
            "hello" => Self::Hello,
            "status" => Self::Status,
            "list_items" => Self::ListItems,
            "agent.register" => Self::Register,
            "request_lease" => Self::RequestLease,
            "lease_status" => Self::LeaseStatus,
            "revoke_own" => Self::RevokeOwn,
            "exec" => Self::NotImplemented,
            "http_request" => Self::NotImplemented,
            "browser_fill" => Self::Unsupported,
            _ if is_forbidden_agent_method(method) => Self::Forbidden,
            _ => Self::Unknown,
        }
    }
}

/// Dispatches one agent request. The caller tracks in-flight requests.
///
/// # Errors
/// Returns transport, validation, policy or approval errors with stable codes.
pub async fn dispatch(
    broker: &Arc<Broker>,
    principal: &mut Principal,
    request: &Envelope,
    transport_token: Option<&str>,
) -> Result<Value, BrokerError> {
    match AgentMethod::parse(&request.method) {
        AgentMethod::Hello => hello(broker, principal, &request.params, transport_token).await,
        AgentMethod::Status => status(broker).await,
        AgentMethod::ListItems => list_items(broker).await,
        AgentMethod::Register => register(broker, &request.params).await,
        AgentMethod::RequestLease => request_lease(broker, principal, &request.params).await,
        AgentMethod::LeaseStatus => lease_status(broker, principal, &request.params).await,
        AgentMethod::RevokeOwn => revoke_own(broker, principal, &request.params).await,
        AgentMethod::NotImplemented => Err(BrokerError::NotImplemented),
        AgentMethod::Unsupported => Err(BrokerError::Unsupported),
        AgentMethod::Forbidden | AgentMethod::Unknown => Err(BrokerError::MethodNotAvailable),
    }
}

async fn hello(
    broker: &Arc<Broker>,
    principal: &mut Principal,
    params: &Value,
    transport_token: Option<&str>,
) -> Result<Value, BrokerError> {
    let capability = params.get("capability").and_then(Value::as_str);
    let token = params.get("transport_token").and_then(Value::as_str);
    if let Some(expected) = transport_token {
        if token != Some(expected) {
            return Err(BrokerError::BadRequest(
                "transport token required".to_owned(),
            ));
        }
    }
    *principal = match capability {
        Some(capability) if !capability.is_empty() => {
            let bound = broker.principal_for_capability(capability)?;
            if bound == "anonymous" {
                Principal::Anonymous
            } else {
                Principal::Agent {
                    name: bound,
                    capability: capability.to_owned(),
                }
            }
        }
        _ => Principal::Anonymous,
    };
    Ok(json!({
        "principal": principal.as_str(),
        "capabilities": ["status", "list_items", "agent.register", "request_lease", "lease_status", "revoke_own"],
        "version": "v1"
    }))
}

async fn status(broker: &Arc<Broker>) -> Result<Value, BrokerError> {
    Ok(serde_json::to_value(Status {
        ready: true,
        device_id: broker.device_id().to_string(),
        writer_epoch: broker.writer_epoch(),
        pending_approvals: broker.pending_approvals()?,
    })?)
}

async fn list_items(broker: &Arc<Broker>) -> Result<Value, BrokerError> {
    let store = broker.store()?;
    let summaries = store
        .list()?
        .into_iter()
        .map(|item| super::protocol::ItemSummary {
            id: item.id,
            kind: item.kind,
            title: item.title,
            tags: item.tags,
            origin: item.origin,
            version: item.version.value(),
        })
        .collect::<Vec<_>>();
    Ok(serde_json::to_value(summaries)?)
}

async fn register(broker: &Arc<Broker>, params: &Value) -> Result<Value, BrokerError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("name is required".to_owned()))?;
    if name.trim().is_empty() || name.len() > 128 {
        return Err(BrokerError::BadRequest("invalid agent name".to_owned()));
    }
    let info = ApprovalInfo {
        id: Uuid::new_v4(),
        kind: ApprovalKind::RegisterAgent {
            name: name.to_owned(),
        },
        principal: "anonymous".to_owned(),
        item_id: None,
        requested_ttl: 0,
        requested_uses: 0,
    };
    match broker.await_approval(info, None).await? {
        ApprovalOutcome::Register {
            principal,
            capability,
        } => Ok(json!({ "principal": principal, "capability": capability })),
        ApprovalOutcome::Rejected { timeout } => Err(BrokerError::Rejected { timeout }),
        ApprovalOutcome::Lease(_) => Err(BrokerError::Transport("wrong approval outcome".into())),
    }
}

async fn request_lease(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
) -> Result<Value, BrokerError> {
    let item_id = parse_item_id(
        params
            .get("item")
            .ok_or_else(|| BrokerError::BadRequest("item is required".to_owned()))?,
    )?;
    let (wire, purpose, _kind) = parse_purpose(
        params
            .get("purpose")
            .ok_or_else(|| BrokerError::BadRequest("purpose is required".to_owned()))?,
    )?;
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("agent request")
        .to_owned();
    let decision = broker.evaluate(principal.as_str(), &item_id, &purpose)?;
    let (ttl, max_uses) = match decision {
        PolicyDecision::Deny { .. } => {
            broker.record(
                Event::LeaseDenied,
                principal.as_str(),
                Some(item_id.clone()),
                None,
                Some(purpose_kind_name(&purpose).to_owned()),
                None,
            )?;
            return Err(BrokerError::Denied);
        }
        PolicyDecision::Allow { ttl, max_uses } => (ttl, max_uses),
        PolicyDecision::Ask { ttl, max_uses, .. } => (ttl, max_uses),
    };
    let context = super::broker::LeaseContext {
        item_id: item_id.clone(),
        principal: principal.as_str().to_owned(),
        purpose: purpose.clone(),
        max_uses,
        ttl,
    };
    let info = ApprovalInfo {
        id: Uuid::new_v4(),
        kind: ApprovalKind::Lease {
            item_id,
            purpose: wire,
            reason,
        },
        principal: principal.as_str().to_owned(),
        item_id: Some(context.item_id.clone()),
        requested_ttl: ttl.as_secs(),
        requested_uses: max_uses,
    };
    let outcome = match decision {
        PolicyDecision::Allow { .. } => broker
            .issue_lease(&context, context.ttl, context.max_uses)
            .map(ApprovalOutcome::Lease)?,
        PolicyDecision::Ask { .. } => broker.await_approval(info, Some(context.clone())).await?,
        PolicyDecision::Deny { .. } => return Err(BrokerError::Denied),
    };
    match outcome {
        ApprovalOutcome::Lease(grant) => Ok(serde_json::to_value(grant)?),
        ApprovalOutcome::Rejected { timeout } => Err(BrokerError::Rejected { timeout }),
        ApprovalOutcome::Register { .. } => {
            Err(BrokerError::Transport("wrong approval outcome".into()))
        }
    }
}

async fn lease_status(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
) -> Result<Value, BrokerError> {
    let text = params
        .get("lease_id")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("lease_id is required".to_owned()))?;
    let lease_id = Uuid::parse_str(text)
        .map_err(|_| BrokerError::BadRequest("invalid lease id".to_owned()))?;
    let meta = broker
        .lease_meta(lease_id)?
        .ok_or_else(|| BrokerError::BadRequest("unknown lease".to_owned()))?;
    if meta.principal != principal.as_str() {
        return Err(BrokerError::Denied);
    }
    let store = broker.store()?;
    let leases = broker.lease_state(&store)?;
    let now = super::broker::now_secs();
    Ok(serde_json::to_value(LeaseStatus {
        lease_id,
        active: !leases.is_revoked(&lease_id) && meta.expires_at > now,
        revoked: leases.is_revoked(&lease_id),
        expired: meta.expires_at <= now,
        uses: leases.uses(&lease_id),
    })?)
}

async fn revoke_own(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
) -> Result<Value, BrokerError> {
    let mut store = broker.store()?;
    let mut leases = broker.lease_state(&store)?;
    let target = params.get("lease_id").and_then(Value::as_str);
    let revoked = match target {
        Some(text) => {
            let lease_id = Uuid::parse_str(text)
                .map_err(|_| BrokerError::BadRequest("invalid lease id".to_owned()))?;
            let meta = broker
                .lease_meta(lease_id)?
                .ok_or_else(|| BrokerError::BadRequest("unknown lease".to_owned()))?;
            if meta.principal != principal.as_str() {
                return Err(BrokerError::Denied);
            }
            revoke_lease(&mut leases, lease_id)?;
            1
        }
        None => {
            revoke_principal(&mut leases, principal.as_str())?;
            1
        }
    };
    let epoch = leases.state_epoch();
    crate::lease::sync_epoch_anchor(&mut store, epoch)?;
    broker.record(Event::Revoked, principal.as_str(), None, None, None, None)?;
    Ok(json!({ "revoked": revoked }))
}

fn purpose_kind_name(purpose: &Purpose) -> &'static str {
    match purpose {
        Purpose::Exec { .. } => "exec",
        Purpose::Http { .. } => "http",
        Purpose::BrowserFill { .. } => "browser",
        Purpose::SshAskpass { .. } => "ssh",
    }
}

/// Serves one accepted Unix stream until the peer disconnects or the broker shuts down.
#[cfg(unix)]
pub async fn serve_unix(
    broker: Arc<Broker>,
    stream: tokio::net::UnixStream,
) -> Result<(), BrokerError> {
    let shutdown = broker.shutdown_signal();
    serve_until_shutdown(broker, stream, shutdown).await
}

/// Serves a Unix stream until shutdown or disconnect.
#[cfg(unix)]
pub async fn serve_until_shutdown(
    broker: Arc<Broker>,
    stream: tokio::net::UnixStream,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), BrokerError> {
    super::transport::verify_unix_peer(&stream, super::transport::current_uid())
        .map_err(|error| BrokerError::Transport(error.to_string()))?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut principal = Principal::Anonymous;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            frame = read_frame(&mut reader, super::transport::MAX_FRAME_BYTES) => {
                match frame {
                    Ok(line) => line,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(error) => return Err(BrokerError::Transport(error.to_string())),
                }
            }
        };
        let reply = handle_line(&broker, &mut principal, &line, None).await;
        write_reply(&mut writer, reply).await?;
    }
}

/// Serves one accepted TCP stream on non-Unix hosts.
#[cfg(not(unix))]
pub async fn serve_tcp(
    broker: Arc<Broker>,
    mut stream: TcpStream,
    expected_token: String,
) -> Result<(), BrokerError> {
    let mut principal = Principal::Anonymous;
    loop {
        let line = read_tcp_frame(&mut stream, 1_048_576).await?;
        let reply = handle_line(
            &broker,
            &mut principal,
            &line,
            Some(expected_token.as_str()),
        )
        .await;
        let bytes = serde_json::to_vec(&reply)?;
        stream.write_all(&bytes).await?;
        stream.write_all(b"\n").await?;
    }
}

/// Parses and dispatches one line into a reply envelope.
pub async fn handle_line(
    broker: &Arc<Broker>,
    principal: &mut Principal,
    line: &str,
    transport_token: Option<&str>,
) -> Reply {
    let request: Envelope = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(error) => {
            return Reply {
                id: String::new(),
                result: None,
                error: Some(ErrorBody {
                    code: "BAD_REQUEST".to_owned(),
                    message: error.to_string(),
                    timeout: None,
                }),
            }
        }
    };
    let guard = broker.enter_request();
    let result = dispatch(broker, principal, &request, transport_token).await;
    drop(guard);
    match result {
        Ok(result) => Reply {
            id: request.id,
            result: Some(result),
            error: None,
        },
        Err(error) => Reply {
            id: request.id,
            result: None,
            error: Some(ErrorBody {
                code: error_code(&error).to_owned(),
                message: error.to_string(),
                timeout: matches!(error, BrokerError::Rejected { timeout: true }).then_some(true),
            }),
        },
    }
}

fn error_code(error: &BrokerError) -> &'static str {
    match error {
        BrokerError::Busy => "BROKER_BUSY",
        BrokerError::Stopped => "BROKER_STOPPED",
        BrokerError::BadRequest(_) => "BAD_REQUEST",
        BrokerError::MethodNotAvailable => "METHOD_NOT_AVAILABLE",
        BrokerError::NotImplemented => "NOT_IMPLEMENTED",
        BrokerError::Unsupported => "UNSUPPORTED",
        BrokerError::Denied => "DENIED",
        BrokerError::Rejected { .. } => "REJECTED",
        BrokerError::Presence(error) => presence_error_code(error),
        BrokerError::Identity(_) => "IDENTITY_FAILED",
        BrokerError::Store(_) => "STORE_FAILED",
        BrokerError::Lease(_) => "LEASE_FAILED",
        BrokerError::LeaseState(_) => "LEASE_STATE_FAILED",
        BrokerError::Policy(_) => "POLICY_FAILED",
        BrokerError::Audit(_) => "AUDIT_FAILED",
        BrokerError::Transport(_) => "TRANSPORT_FAILED",
        BrokerError::Json(_) => "BAD_REQUEST",
    }
}

/// Serves a TCP stream until shutdown or disconnect.
#[cfg(not(unix))]
pub async fn serve_tcp_until_shutdown(
    broker: Arc<Broker>,
    mut stream: TcpStream,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), BrokerError> {
    let mut principal = Principal::Anonymous;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            frame = read_tcp_frame(&mut stream, super::transport::MAX_FRAME_BYTES) => {
                match frame {
                    Ok(line) => line,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(error) => return Err(BrokerError::Transport(error.to_string())),
                }
            }
        };
        let reply = handle_line(&broker, &mut principal, &line, None).await;
        let bytes = serde_json::to_vec(&reply)?;
        stream.write_all(&bytes).await?;
        stream.write_all(b"\n").await?;
    }
}

async fn write_reply<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    reply: Reply,
) -> Result<(), BrokerError> {
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Completes an approval from the owner surface.
pub(crate) fn resolve_approval(
    broker: &Broker,
    approval_id: Uuid,
    outcome: Result<ApprovalOutcome, BrokerError>,
) -> Result<(), BrokerError> {
    match broker.take_pending(approval_id)? {
        Some(pending) => {
            let _ = pending.reply.send(outcome);
            Ok(())
        }
        None => Err(BrokerError::BadRequest("unknown approval".to_owned())),
    }
}
