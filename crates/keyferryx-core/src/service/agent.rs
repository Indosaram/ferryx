//! Agent surface dispatch. Every owner-only method is rejected here.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use uuid::Uuid;

use crate::audit::Event;
use crate::lease::{
    revoke_lease, revoke_principal, verify as verify_lease, verify_readonly, Purpose,
};
use crate::policy::{AskReason, PolicyDecision};

use super::broker::{
    is_forbidden_agent_method, now_secs, parse_item_id, parse_purpose, Broker, BrokerError,
};
use super::protocol::{
    ApprovalInfo, ApprovalKind, ApprovalOutcome, Envelope, ErrorBody, LeaseGrant, LeaseStatus,
    Principal, Reply, Status, WirePurpose,
};
#[cfg(unix)]
use super::transport::read_frame;
use super::transport::read_tcp_frame;

/// Agent-side methods that have a real implementation in this wave.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentMethod {
    Hello,
    Status,
    ListItems,
    Register,
    RequestLease,
    Exec,
    HttpRequest,
    UseHttp,
    UseRun,
    Need,
    BrowserFill,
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
            "exec" => Self::Exec,
            "lease_status" => Self::LeaseStatus,
            "revoke_own" => Self::RevokeOwn,
            "http_request" => Self::HttpRequest,
            "use.http" => Self::UseHttp,
            "use.run" => Self::UseRun,
            "browser_fill" | "use.fill" => Self::BrowserFill,
            "need" => Self::Need,
            _ if is_forbidden_agent_method(method) => Self::Forbidden,
            _ => Self::Unknown,
        }
    }
}

/// How far the host application trusts the process behind one connection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CallerTrust {
    /// The connection is served under policy as written.
    #[default]
    Verified,
    /// Without a valid capability, a policy `allow` asks the owner and listing items needs
    /// approval. A `deny` is still a deny.
    Unverified,
}

/// A live capability vouches for its holder, whatever the host concluded about the process.
fn effective_trust(
    broker: &Broker,
    principal: &Principal,
    trust: CallerTrust,
) -> Result<CallerTrust, BrokerError> {
    if let Principal::Agent { name, capability } = principal {
        if trust == CallerTrust::Unverified
            && broker.principal_for_capability(capability)? == *name
        {
            return Ok(CallerTrust::Verified);
        }
    }
    Ok(trust)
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
    dispatch_as(
        broker,
        principal,
        request,
        transport_token,
        CallerTrust::Verified,
    )
    .await
}

/// [`dispatch`] for a connection the host has judged.
///
/// # Errors
/// As [`dispatch`]. A broker that forwards to a holder refuses an unverified caller, because the
/// holder cannot be told to ask.
pub async fn dispatch_as(
    broker: &Arc<Broker>,
    principal: &mut Principal,
    request: &Envelope,
    transport_token: Option<&str>,
    trust: CallerTrust,
) -> Result<Value, BrokerError> {
    let trust = effective_trust(broker, principal, trust)?;
    let forwarded = super::holder::HOLDER_METHODS.contains(&request.method.as_str())
        || AgentMethod::parse(&request.method) == AgentMethod::BrowserFill;
    if trust == CallerTrust::Unverified && forwarded && broker.holder().is_some() {
        return Err(BrokerError::Denied);
    }
    if let Some(reply) =
        super::holder::forward(broker, principal, &request.method, &request.params).await
    {
        return reply;
    }
    match AgentMethod::parse(&request.method) {
        AgentMethod::Hello => hello(broker, principal, &request.params, transport_token).await,
        AgentMethod::Status => status(broker).await,
        AgentMethod::ListItems => list_items_as(broker, principal, trust).await,
        AgentMethod::Register => register(broker, &request.params).await,
        AgentMethod::RequestLease => request_lease(broker, principal, &request.params, trust).await,
        AgentMethod::Exec => exec(broker, principal, &request.params).await,
        AgentMethod::HttpRequest => {
            super::http::execute(broker, principal.as_str(), &request.params).await
        }
        AgentMethod::UseHttp => {
            super::use_layer::http(broker, principal, &request.params, trust).await
        }
        AgentMethod::UseRun => {
            super::use_layer::run(broker, principal, &request.params, trust).await
        }
        AgentMethod::Need => super::use_layer::need(broker, principal, &request.params).await,
        AgentMethod::BrowserFill => browser_fill(broker, principal, &request.params, trust).await,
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
        let matched = token.is_some_and(|presented| constant_time_eq(presented, expected));
        if !matched {
            return Err(BrokerError::Unauthorized);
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
    let mut capabilities = vec![
        "status",
        "list_items",
        "agent.register",
        "request_lease",
        "exec",
        "http_request",
        "use.http",
        "use.run",
        "need",
        "lease_status",
        "revoke_own",
    ];
    if broker.browser_fill_handler().is_some() {
        capabilities.push("browserFill");
    }
    Ok(json!({
        "principal": principal.as_str(),
        "capabilities": capabilities,
        "version": "v1"
    }))
}

async fn status(broker: &Arc<Broker>) -> Result<Value, BrokerError> {
    Ok(serde_json::to_value(Status {
        ready: true,
        device_id: broker.device_id().to_string(),
        writer_epoch: broker.writer_epoch(),
        pending_approvals: broker.pending_approvals()?,
        acl_degraded: broker.acl_degraded(),
    })?)
}

async fn list_items_as(
    broker: &Arc<Broker>,
    principal: &Principal,
    trust: CallerTrust,
) -> Result<Value, BrokerError> {
    if trust == CallerTrust::Verified {
        return list_items(broker);
    }
    let info = ApprovalInfo {
        id: Uuid::new_v4(),
        kind: ApprovalKind::ListItems,
        principal: principal.as_str().to_owned(),
        item_id: None,
        requested_ttl: 0,
        requested_uses: 0,
        exec_details: None,
    };
    match broker.await_approval(info, None).await? {
        ApprovalOutcome::Listed => list_items(broker),
        ApprovalOutcome::Rejected { timeout } => Err(BrokerError::Rejected { timeout }),
        ApprovalOutcome::Lease(_)
        | ApprovalOutcome::Register { .. }
        | ApprovalOutcome::Provided(_) => {
            Err(BrokerError::Transport("wrong approval outcome".into()))
        }
    }
}

pub(super) fn list_items(broker: &Broker) -> Result<Value, BrokerError> {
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
        exec_details: None,
    };
    match broker.await_approval(info, None).await? {
        ApprovalOutcome::Register {
            principal,
            capability,
        } => Ok(json!({ "principal": principal, "capability": capability })),
        ApprovalOutcome::Rejected { timeout } => Err(BrokerError::Rejected { timeout }),
        ApprovalOutcome::Lease(_) | ApprovalOutcome::Provided(_) | ApprovalOutcome::Listed => {
            Err(BrokerError::Transport("wrong approval outcome".into()))
        }
    }
}

async fn request_lease(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
    trust: CallerTrust,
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
    let grant = authorize(broker, principal, item_id, wire, purpose, reason, trust).await?;
    Ok(serde_json::to_value(grant)?)
}

/// Applies policy, asks the owner when policy says so, and issues one lease.
pub(super) async fn authorize(
    broker: &Arc<Broker>,
    principal: &Principal,
    item_id: crate::store::ItemId,
    wire: WirePurpose,
    mut purpose: Purpose,
    reason: String,
    trust: CallerTrust,
) -> Result<LeaseGrant, BrokerError> {
    let decision = match broker.evaluate(principal.as_str(), &item_id, &purpose)? {
        PolicyDecision::Allow { ttl, max_uses } if trust == CallerTrust::Unverified => {
            PolicyDecision::Ask {
                reason: AskReason::UnverifiedCaller,
                ttl,
                max_uses,
            }
        }
        decision => decision,
    };
    let (ttl, max_uses) = match decision {
        PolicyDecision::Deny { .. } => {
            broker.record_denied(
                Event::LeaseDenied,
                principal.as_str(),
                Some(item_id.clone()),
                None,
                "policy_deny",
            )?;
            return Err(BrokerError::Denied);
        }
        PolicyDecision::Allow { ttl, max_uses } => (ttl, max_uses),
        PolicyDecision::Ask { ttl, max_uses, .. } => (ttl, max_uses),
    };
    let granted = matches!(decision, PolicyDecision::Ask { .. })
        && broker.consume_grant(principal.as_str(), &item_id, &purpose)?;
    if granted {
        if let Purpose::Exec {
            program_path,
            interpreter_approved,
            ..
        } = &mut purpose
        {
            *interpreter_approved = crate::lease::is_interpreter(program_path);
        }
    }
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
        exec_details: exec_approval_details(&purpose),
    };
    let outcome = match decision {
        PolicyDecision::Ask { .. } if granted => broker
            .issue_lease(&context, super::grants::USE_TTL, 1, Some("task_grant"))
            .map(ApprovalOutcome::Lease)?,
        PolicyDecision::Allow { .. } => broker
            .issue_lease(&context, context.ttl, context.max_uses, None)
            .map(ApprovalOutcome::Lease)?,
        PolicyDecision::Ask { .. } => broker.await_approval(info, Some(context.clone())).await?,
        PolicyDecision::Deny { .. } => return Err(BrokerError::Denied),
    };
    match outcome {
        ApprovalOutcome::Lease(grant) => Ok(grant),
        ApprovalOutcome::Rejected { timeout } => Err(BrokerError::Rejected { timeout }),
        ApprovalOutcome::Register { .. }
        | ApprovalOutcome::Provided(_)
        | ApprovalOutcome::Listed => {
            Err(BrokerError::Transport("wrong approval outcome".into()))
        }
    }
}

async fn exec(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
) -> Result<Value, BrokerError> {
    let token = params
        .get("lease_token")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::Exec(super::exec::ExecError::MissingLease))?;
    let argv: HashMap<String, String> =
        serde_json::from_value(params.get("params").cloned().unwrap_or_else(|| json!({})))?;
    let cwd = match params.get("cwd") {
        Some(Value::String(path)) => Some(PathBuf::from(path)),
        Some(_) => return Err(BrokerError::Exec(super::exec::ExecError::InvalidCwd)),
        None => None,
    };
    let requested_program = match params.get("program") {
        Some(Value::String(path)) if !path.is_empty() => Some(PathBuf::from(path)),
        None | Some(Value::Null | Value::String(_)) => None,
        Some(_) => {
            return Err(BrokerError::Exec(super::exec::ExecError::InvalidArgs(
                "program must be a string".to_owned(),
            )))
        }
    };
    let request = super::exec::ExecRequest {
        principal: principal.as_str(),
        token,
        params: &argv,
        cwd: cwd.as_deref(),
        requested_program: requested_program.as_deref(),
    };
    let result = super::exec::execute(broker, &request)
        .await
        .map_err(BrokerError::Exec)?;
    Ok(serde_json::to_value(result)?)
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

pub(super) async fn browser_fill(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
    trust: CallerTrust,
) -> Result<Value, BrokerError> {
    let handler = broker
        .browser_fill_handler()
        .ok_or(BrokerError::Unsupported)?;
    let identity = principal.as_str().to_owned();
    let wanted = params
        .get("item")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("item is required".to_owned()))?;
    let item = super::use_layer::find_item(broker, wanted)?;
    let item_id = item.id.clone();
    let tab = params
        .get("tab")
        .and_then(Value::as_str)
        .filter(|tab| !tab.trim().is_empty())
        .ok_or_else(|| BrokerError::BadRequest("tab is required".to_owned()))?
        .to_owned();
    let origin = handler.resolve_tab_origin(&tab).await?;
    if let Some(item_origin) = item.origin.as_deref() {
        if !origin_allowed(item_origin, &origin) {
            broker.record_denied(
                Event::LeaseDenied,
                &identity,
                Some(item_id.clone()),
                None,
                "origin_mismatch",
            )?;
            return Err(BrokerError::Denied);
        }
    }
    let purpose = Purpose::BrowserFill {
        origin: origin.clone(),
    };
    let token = params.get("lease_token").and_then(Value::as_str);
    let grant = match token {
        Some(token) => {
            let mut store = broker.store()?;
            let mut leases = broker.lease_state(&store)?;
            let pending = verify_readonly(
                token,
                now_secs(),
                broker.config.machine_id_ref(),
                &identity,
                &leases,
            )?;
            let leased_origin = match &pending.purpose {
                Purpose::BrowserFill { origin } => origin.clone(),
                _ => {
                    broker.record_denied(
                        Event::LeaseDenied,
                        &identity,
                        Some(item_id.clone()),
                        Some(pending.lease_id),
                        "wrong_purpose",
                    )?;
                    return Err(BrokerError::Denied);
                }
            };
            if leased_origin != origin
                || pending.item_id.to_string() != String::from(item_id.clone())
            {
                broker.record_denied(
                    Event::LeaseDenied,
                    &identity,
                    Some(item_id.clone()),
                    Some(pending.lease_id),
                    "origin_mismatch",
                )?;
                return Err(BrokerError::Denied);
            }
            if !handler.redeems_browser_fill_lease() {
                verify_lease(
                    token,
                    now_secs(),
                    broker.config.machine_id_ref(),
                    &identity,
                    &mut leases,
                )?;
                let epoch = leases.state_epoch();
                crate::lease::sync_epoch_anchor(&mut store, epoch)?;
            }
            LeaseGrant {
                lease_id: pending.lease_id,
                token: token.to_owned(),
                expires_at: pending.expires_at,
            }
        }
        None => {
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("agent browser fill")
                .to_owned();
            authorize(
                broker,
                principal,
                item_id.clone(),
                WirePurpose::from_lease(&purpose),
                purpose,
                reason,
                trust,
            )
            .await?
        }
    };
    // A remote host redeems at the owner boundary, exactly once; never hand it a
    // second decrypted copy or consume a token here before it can redeem.
    let secret = if handler.redeems_browser_fill_lease() {
        zeroize::Zeroizing::new(String::new())
    } else {
        broker.resolve_secret(item.clone()).await?
    };
    let title = item.title.clone();
    let username = item.login_name().map(str::to_owned);
    let outcome = handler
        .execute_fill(super::broker::BrowserFillRequest {
            principal: identity.clone(),
            item_id: item_id.clone(),
            title,
            username,
            secret,
            origin: origin.clone(),
            tab,
            lease_id: grant.lease_id,
        })
        .await;
    let filled = match outcome {
        Ok(outcome) => outcome.filled,
        Err(error) => {
            broker.record_denied(
                Event::LeaseDenied,
                &identity,
                Some(item_id.clone()),
                Some(grant.lease_id),
                "browser_fill_failed",
            )?;
            // Handler text never reaches the agent: it may quote the secret.
            let _ = error;
            return Err(BrokerError::Transport(
                "browser fill failed in the host".to_owned(),
            ));
        }
    };
    if !handler.redeems_browser_fill_lease() {
        broker.record(
            Event::LeaseUsed,
            &identity,
            Some(item_id.clone()),
            Some(grant.lease_id),
            Some("browser".to_owned()),
            None,
        )?;
    }
    Ok(json!({
        "ok": true,
        "filled": filled,
        "lease_id": grant.lease_id,
        "item_id": item_id,
        "origin": origin,
    }))
}

/// True when `origin` equals `item_origin` or shares a wildcard suffix match.
pub(super) fn origin_allowed(item_origin: &str, origin: &str) -> bool {
    if item_origin == origin {
        return true;
    }
    match item_origin.strip_prefix("*.") {
        Some(suffix) => origin
            .split_once("://")
            .map_or(origin, |(_, host)| host)
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.') || prefix.is_empty()),
        None => false,
    }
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
            broker.drop_grants(|_, scope, _| scope == principal.as_str())?;
            1
        }
    };
    let epoch = leases.state_epoch();
    crate::lease::sync_epoch_anchor(&mut store, epoch)?;
    broker.record(Event::Revoked, principal.as_str(), None, None, None, None)?;
    Ok(json!({ "revoked": revoked }))
}

fn exec_approval_details(purpose: &Purpose) -> Option<super::protocol::ExecApprovalDetails> {
    match purpose {
        Purpose::Exec {
            program_path,
            program_sha256,
            argv_template,
            ..
        } => Some(super::protocol::ExecApprovalDetails {
            program_path: program_path.to_string_lossy().into_owned(),
            program_sha256: hex::encode(program_sha256),
            argv_template: argv_template.clone(),
            interpreter_warning: crate::lease::is_interpreter(program_path),
        }),
        Purpose::Http { .. } | Purpose::BrowserFill { .. } | Purpose::SshAskpass { .. } => None,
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
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), BrokerError> {
    serve_until_shutdown_as(broker, stream, shutdown, CallerTrust::Verified).await
}

/// [`serve_until_shutdown`] for a connection the host has judged.
///
/// # Errors
/// Returns transport or peer verification errors.
#[cfg(unix)]
pub async fn serve_until_shutdown_as(
    broker: Arc<Broker>,
    stream: tokio::net::UnixStream,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    trust: CallerTrust,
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
        let reply = handle_line_as(&broker, &mut principal, &line, None, trust).await;
        write_reply(&mut writer, reply).await?;
    }
}

/// Serves one accepted TCP stream on any host.
///
/// # Errors
/// Returns transport or dispatch errors.
pub async fn serve_tcp(
    broker: Arc<Broker>,
    stream: TcpStream,
    expected_token: String,
) -> Result<(), BrokerError> {
    let shutdown = broker.shutdown_signal();
    serve_tcp_until_shutdown(broker, stream, expected_token, shutdown).await
}

/// Parses and dispatches one line into a reply envelope.
pub async fn handle_line(
    broker: &Arc<Broker>,
    principal: &mut Principal,
    line: &str,
    transport_token: Option<&str>,
) -> Reply {
    handle_line_as(
        broker,
        principal,
        line,
        transport_token,
        CallerTrust::Verified,
    )
    .await
}

/// [`handle_line`] for a connection the host has judged.
pub async fn handle_line_as(
    broker: &Arc<Broker>,
    principal: &mut Principal,
    line: &str,
    transport_token: Option<&str>,
    trust: CallerTrust,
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
    let result = dispatch_as(broker, principal, &request, transport_token, trust).await;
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

fn error_code(error: &BrokerError) -> &str {
    super::error_code(error)
}

/// Serves a TCP stream until shutdown or disconnect; the first request must be `hello` with the token.
///
/// # Errors
/// Returns transport or dispatch errors.
pub async fn serve_tcp_until_shutdown(
    broker: Arc<Broker>,
    stream: TcpStream,
    expected_token: String,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), BrokerError> {
    if expected_token.is_empty() {
        return Err(BrokerError::BadRequest("empty transport token".to_owned()));
    }
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut principal = Principal::Anonymous;
    let mut authenticated = false;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            frame = read_tcp_frame(&mut reader, super::transport::MAX_FRAME_BYTES) => {
                match frame {
                    Ok(line) => line,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(error) => return Err(BrokerError::Transport(error.to_string())),
                }
            }
        };
        let reply = if authenticated {
            handle_line(&broker, &mut principal, &line, None).await
        } else {
            match serde_json::from_str::<Envelope>(&line) {
                Ok(envelope)
                    if envelope.method == "hello"
                        && envelope.params["transport_token"].as_str().is_some_and(
                            |presented| constant_time_eq(presented, &expected_token),
                        ) =>
                {
                    authenticated = true;
                    handle_line(&broker, &mut principal, &line, None).await
                }
                Ok(envelope) => unauthorized_reply(&envelope.id),
                Err(_) => unauthorized_reply("unknown"),
            }
        };
        write_reply(&mut writer, reply).await?;
    }
}

fn constant_time_eq(presented: &str, expected: &str) -> bool {
    bool::from(presented.as_bytes().ct_eq(expected.as_bytes()))
}

fn unauthorized_reply(id: &str) -> Reply {
    Reply {
        id: id.to_owned(),
        result: None,
        error: Some(ErrorBody {
            code: error_code(&BrokerError::Unauthorized).to_owned(),
            message: "transport token is missing or invalid".to_owned(),
            timeout: None,
        }),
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
