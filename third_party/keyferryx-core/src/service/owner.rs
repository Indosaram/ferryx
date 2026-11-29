//! Presence-gated owner API and its standalone socket surface.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncWriteExt, BufReader};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::audit::{Event, VerifySummary};
use crate::identity::DeviceId;
use crate::lease::{
    revoke_all, revoke_item as revoke_lease_item, revoke_lease, revoke_principal, Purpose,
};
use crate::presence::{PresenceError, PresenceMethod};
use crate::store::{Item, ItemId, ItemKind, SecretString};

use super::agent::resolve_approval;
use super::broker::{confirmation_method, secret_from, Broker, BrokerError, LeaseContext};
use super::protocol::{ApprovalInfo, ApprovalKind, ApprovalOutcome, Envelope, ErrorBody, Reply};

/// Target accepted by the emergency revoke operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RevokeTarget {
    Lease(Uuid),
    Principal(String),
    Item(ItemId),
    All,
}

/// Inputs required to create or update one item.
#[derive(Clone, Debug)]
pub struct ItemInput {
    pub id: Option<ItemId>,
    pub kind: ItemKind,
    pub title: String,
    pub username: Option<String>,
    pub secret: String,
    pub origin: Option<String>,
    pub tags: Vec<String>,
}

impl Broker {
    /// Lists pending approval metadata without requiring presence.
    ///
    /// # Errors
    /// Returns an error when the approval map is poisoned.
    pub fn owner_approvals_list(&self) -> Result<Vec<ApprovalInfo>, BrokerError> {
        let approvals = self
            .approvals
            .lock()
            .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))?;
        Ok(approvals.values().map(|entry| entry.info.clone()).collect())
    }

    /// Approves or rejects a pending approval. Approval requires OS presence.
    ///
    /// # Errors
    /// Returns presence, policy or persistence failures.
    pub async fn owner_decide(
        &self,
        approval_id: Uuid,
        approve: bool,
        ttl_override: Option<i64>,
        interpreter_approved: bool,
    ) -> Result<(), BrokerError> {
        let (info, context) = {
            let approvals = self
                .approvals
                .lock()
                .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))?;
            let entry = approvals
                .get(&approval_id)
                .ok_or_else(|| BrokerError::BadRequest("unknown approval".to_owned()))?;
            (entry.info.clone(), entry.context.clone())
        };
        let method = if approve {
            match self.presence.confirm(
                &format!("approve {}", describe_approval(&info)),
                self.config.presence_timeout,
            ) {
                Ok(method) => Some(method),
                Err(error) => {
                    if context.is_some() {
                        self.record(
                            Event::Rejected,
                            &info.principal,
                            info.item_id.clone(),
                            None,
                            None,
                            None,
                        )?;
                    }
                    return Err(BrokerError::Presence(error));
                }
            }
        } else {
            None
        };
        let outcome = if approve {
            self.resolve_approved(context, &info, ttl_override, interpreter_approved, method)?
        } else {
            ApprovalOutcome::Rejected { timeout: false }
        };
        if !approve {
            self.record(
                Event::Rejected,
                &info.principal,
                info.item_id.clone(),
                None,
                None,
                None,
            )?;
        }
        resolve_approval(self, approval_id, Ok(outcome))
    }

    fn resolve_approved(
        &self,
        context: Option<LeaseContext>,
        info: &ApprovalInfo,
        ttl_override: Option<i64>,
        interpreter_approved: bool,
        method: Option<PresenceMethod>,
    ) -> Result<ApprovalOutcome, BrokerError> {
        let approver = method.map(confirmation_method);
        match context {
            Some(mut context) => {
                if interpreter_approved {
                    if let Purpose::Exec {
                        interpreter_approved: flag,
                        ..
                    } = &mut context.purpose
                    {
                        *flag = true;
                    }
                }
                let ttl = ttl_override
                    .map(|seconds| Duration::from_secs(u64::try_from(seconds).unwrap_or(0)))
                    .unwrap_or(context.ttl);
                self.record(
                    Event::Approved,
                    &context.principal,
                    Some(context.item_id.clone()),
                    None,
                    None,
                    approver.map(str::to_owned),
                )?;
                Ok(ApprovalOutcome::Lease(self.issue_lease(
                    &context,
                    ttl,
                    context.max_uses,
                )?))
            }
            None => {
                let name = match &info.kind {
                    ApprovalKind::RegisterAgent { name } => name.clone(),
                    ApprovalKind::Lease { .. } => {
                        return Err(BrokerError::BadRequest("missing lease context".into()))
                    }
                };
                let mut bytes = [0_u8; 32];
                getrandom::fill(&mut bytes)
                    .map_err(|error| BrokerError::Transport(error.to_string()))?;
                let capability = BASE64.encode(bytes);
                let principal = format!("agent:{name}:{}", &capability[..8]);
                let digest = hex::encode(Sha256::digest(capability.as_bytes()));
                let mut capabilities = self.capabilities()?;
                capabilities.entries.insert(digest, principal.clone());
                self.save_capabilities(&capabilities)?;
                self.record(
                    Event::Approved,
                    "owner",
                    None,
                    None,
                    None,
                    approver.map(str::to_owned),
                )?;
                Ok(ApprovalOutcome::Register {
                    principal,
                    capability,
                })
            }
        }
    }

    /// Adds one encrypted item after a broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, store or audit failures.
    pub fn owner_item_add(&self, input: &ItemInput) -> Result<ItemId, BrokerError> {
        self.confirm_owner("add vault item")?;
        let id = input.id.clone().unwrap_or_default();
        let item = build_item(id.clone(), input);
        let mut store = self.store()?;
        store.add(&item)?;
        self.record(
            Event::ItemAdded,
            "owner",
            Some(id.clone()),
            None,
            None,
            None,
        )?;
        Ok(id)
    }

    /// Updates one encrypted item after a broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, store or audit failures.
    pub fn owner_item_update(&self, input: &ItemInput) -> Result<(), BrokerError> {
        self.confirm_owner("update vault item")?;
        let id = input
            .id
            .clone()
            .ok_or_else(|| BrokerError::BadRequest("item id is required".to_owned()))?;
        let item = build_item(id.clone(), input);
        let mut store = self.store()?;
        store.update(&item)?;
        self.record(Event::ItemUpdated, "owner", Some(id), None, None, None)?;
        Ok(())
    }

    /// Tombstones one item after a broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, store or audit failures.
    pub fn owner_item_delete(&self, id: &ItemId) -> Result<(), BrokerError> {
        self.confirm_owner("delete vault item")?;
        let mut store = self.store()?;
        store.delete(id)?;
        self.record(
            Event::ItemDeleted,
            "owner",
            Some(id.clone()),
            None,
            None,
            None,
        )?;
        Ok(())
    }

    /// Reveals one secret strictly to the owner, after presence, and audits it.
    ///
    /// # Errors
    /// Returns presence, store or audit failures.
    pub fn owner_reveal(&self, id: &ItemId) -> Result<Zeroizing<String>, BrokerError> {
        let method = self.confirm_owner("reveal vault item")?;
        let store = self.store()?;
        let item = store.get(id)?;
        self.record(
            Event::LeaseUsed,
            "owner",
            Some(id.clone()),
            None,
            Some("reveal".to_owned()),
            Some(confirmation_method(method).to_owned()),
        )?;
        Ok(secret_from(item.item.secret))
    }

    /// Applies a signed policy TOML after presence.
    ///
    /// # Errors
    /// Returns presence, policy or audit failures.
    pub fn owner_policy_apply(&self, toml_text: &str) -> Result<(), BrokerError> {
        let method = self.confirm_owner("apply vault policy")?;
        let mut store = self.store()?;
        let policy = crate::policy::apply_policy_toml(&mut store, &self.identity, toml_text)?;
        *self
            .policy
            .lock()
            .map_err(|_| BrokerError::Transport("policy mutex poisoned".to_owned()))? = policy;
        self.record(
            Event::PolicyApplied,
            "owner",
            None,
            None,
            None,
            Some(confirmation_method(method).to_owned()),
        )?;
        Ok(())
    }

    /// Returns the stored policy text and any integrity event, read-only.
    ///
    /// # Errors
    /// Returns store failures.
    pub fn owner_policy_show(&self) -> Result<Value, BrokerError> {
        let store = self.store()?;
        let toml_text = store
            .get_meta("policy")?
            .map(|bytes| String::from_utf8(bytes).unwrap_or_default())
            .unwrap_or_default();
        Ok(json!({
            "toml": toml_text,
            "integrity": self.policy_integrity.map(|event| event.to_string()),
        }))
    }

    /// Revokes a target after broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, lease state or audit failures.
    pub fn owner_revoke(&self, target: RevokeTarget) -> Result<(), BrokerError> {
        let method = self.confirm_owner("revoke access")?;
        let mut store = self.store()?;
        let mut leases = self.lease_state(&store)?;
        match target {
            RevokeTarget::Lease(id) => revoke_lease(&mut leases, id)?,
            RevokeTarget::Principal(principal) => revoke_principal(&mut leases, &principal)?,
            RevokeTarget::Item(id) => {
                let uuid = Uuid::parse_str(&String::from(id))
                    .map_err(|_| BrokerError::BadRequest("invalid item id".into()))?;
                revoke_lease_item(&mut leases, uuid)?;
            }
            RevokeTarget::All => revoke_all(&mut leases)?,
        }
        let epoch = leases.state_epoch();
        crate::lease::sync_epoch_anchor(&mut store, epoch)?;
        self.record(
            Event::Revoked,
            "owner",
            None,
            None,
            None,
            Some(confirmation_method(method).to_owned()),
        )?;
        Ok(())
    }

    /// Returns the last `count` audit lines, without secrets.
    ///
    /// # Errors
    /// Returns filesystem errors.
    pub fn owner_audit_tail(&self, count: usize) -> Result<Vec<String>, BrokerError> {
        let path = self.home().join("audit.jsonl");
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(BrokerError::Transport(error.to_string())),
        };
        Ok(text
            .lines()
            .rev()
            .take(count)
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect())
    }

    /// Verifies the signed audit chain.
    ///
    /// # Errors
    /// Returns the first integrity failure.
    pub fn owner_audit_verify(&self) -> Result<VerifySummary, BrokerError> {
        Ok(self.audit()?.verify()?)
    }

    /// Mints an in-process session capability bound to `principal`.
    ///
    /// # Errors
    /// Returns persistence failures.
    pub fn owner_mint_session_capability(&self, principal: &str) -> Result<String, BrokerError> {
        if principal.trim().is_empty() {
            return Err(BrokerError::BadRequest("principal is required".into()));
        }
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| BrokerError::Transport(error.to_string()))?;
        let capability = BASE64.encode(bytes);
        let digest = hex::encode(Sha256::digest(capability.as_bytes()));
        let mut capabilities = self.capabilities()?;
        capabilities.entries.insert(digest, principal.to_owned());
        self.save_capabilities(&capabilities)?;
        Ok(capability)
    }

    /// Revokes a session capability previously minted for `principal`.
    ///
    /// # Errors
    /// Returns persistence failures.
    pub fn owner_revoke_session_capability(&self, principal: &str) -> Result<(), BrokerError> {
        let mut capabilities = self.capabilities()?;
        capabilities.entries.retain(|_, value| value != principal);
        self.save_capabilities(&capabilities)?;
        self.record(Event::Revoked, "owner", None, None, None, None)?;
        Ok(())
    }

    /// Device id of the broker identity, for owner clients.
    #[must_use]
    pub fn owner_device_id(&self) -> DeviceId {
        self.device_id()
    }

    fn confirm_owner(&self, reason: &str) -> Result<PresenceMethod, BrokerError> {
        match self.presence.confirm(reason, self.config.presence_timeout) {
            Ok(method) => Ok(method),
            Err(error) => {
                let event = if matches!(error, PresenceError::Denied | PresenceError::Timeout) {
                    Event::Rejected
                } else {
                    Event::LeaseDenied
                };
                self.record(event, "owner", None, None, None, None)?;
                Err(BrokerError::Presence(error))
            }
        }
    }
}

fn describe_approval(info: &ApprovalInfo) -> String {
    match &info.kind {
        ApprovalKind::RegisterAgent { name } => format!("register agent {name}"),
        ApprovalKind::Lease {
            item_id, reason, ..
        } => format!("lease for {item_id}: {reason}"),
    }
}

fn build_item(id: ItemId, input: &ItemInput) -> Item {
    let mut fields = BTreeMap::new();
    if let Some(username) = &input.username {
        fields.insert("username".to_owned(), SecretString::new(username.clone()));
    }
    Item {
        id,
        kind: input.kind,
        title: input.title.clone(),
        username: None,
        secret: SecretString::new(input.secret.clone()),
        origin: input.origin.clone(),
        fields,
        tags: input.tags.clone(),
        totp: None,
    }
}

/// Dispatches owner operations over the standalone owner socket.
///
/// # Errors
/// Returns broker errors with stable wire codes.
pub async fn dispatch_owner(
    broker: &Arc<Broker>,
    request: &Envelope,
) -> Result<Value, BrokerError> {
    let params = &request.params;
    match request.method.as_str() {
        "approvals.list" => Ok(serde_json::to_value(broker.owner_approvals_list()?)?),
        "decide" | "approvals.decide" => {
            let id = parse_uuid(params, "approval_id")?;
            let approve = params
                .get("approve")
                .and_then(Value::as_bool)
                .ok_or_else(|| BrokerError::BadRequest("approve is required".into()))?;
            let ttl_override = params.get("ttl_override").and_then(Value::as_i64);
            let interpreter = params
                .get("interpreter_approved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            broker
                .owner_decide(id, approve, ttl_override, interpreter)
                .await?;
            Ok(json!({ "ok": true }))
        }
        "item.add" => {
            let input = parse_item(params)?;
            Ok(json!({ "id": broker.owner_item_add(&input)? }))
        }
        "item.update" => {
            let input = parse_item(params)?;
            broker.owner_item_update(&input)?;
            Ok(json!({ "ok": true }))
        }
        "item.delete" => {
            let id = parse_item_id_value(params)?;
            broker.owner_item_delete(&id)?;
            Ok(json!({ "ok": true }))
        }
        "reveal" => {
            let id = parse_item_id_value(params)?;
            let secret = broker.owner_reveal(&id)?;
            Ok(json!({ "secret": secret.as_str() }))
        }
        "policy.apply" => {
            let text = params
                .get("toml")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("toml is required".into()))?;
            broker.owner_policy_apply(text)?;
            Ok(json!({ "ok": true }))
        }
        "policy.show" => broker.owner_policy_show(),
        "revoke" => {
            let target = parse_revoke_target(params)?;
            broker.owner_revoke(target)?;
            Ok(json!({ "ok": true }))
        }
        "audit.tail" => {
            let count = params
                .get("n")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .min(1000) as usize;
            Ok(serde_json::to_value(broker.owner_audit_tail(count)?)?)
        }
        "audit.verify" => {
            let summary = broker.owner_audit_verify()?;
            Ok(json!({ "entries": summary.entries, "files": summary.files }))
        }
        "session.mint" => {
            let principal = params
                .get("principal")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("principal is required".into()))?;
            Ok(json!({
                "capability": broker.owner_mint_session_capability(principal)?
            }))
        }
        "session.revoke" => {
            let principal = params
                .get("principal")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("principal is required".into()))?;
            broker.owner_revoke_session_capability(principal)?;
            Ok(json!({ "ok": true }))
        }
        _ => Err(BrokerError::MethodNotAvailable),
    }
}

fn parse_uuid(params: &Value, field: &str) -> Result<Uuid, BrokerError> {
    let text = params
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest(format!("{field} is required")))?;
    Uuid::parse_str(text).map_err(|_| BrokerError::BadRequest(format!("invalid {field}")))
}

fn parse_item_id_value(params: &Value) -> Result<ItemId, BrokerError> {
    let text = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("id is required".into()))?;
    ItemId::try_from(text.to_owned()).map_err(|_| BrokerError::BadRequest("invalid item id".into()))
}

fn parse_item(params: &Value) -> Result<ItemInput, BrokerError> {
    let kind = params
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("kind is required".into()))?;
    let kind = match kind {
        "login" => ItemKind::Login,
        "api_key" => ItemKind::ApiKey,
        "note" => ItemKind::Note,
        "ssh_key" => ItemKind::SshKey,
        _ => return Err(BrokerError::BadRequest("invalid item kind".into())),
    };
    let id = match params.get("id").and_then(Value::as_str) {
        Some(text) => Some(
            ItemId::try_from(text.to_owned())
                .map_err(|_| BrokerError::BadRequest("invalid item id".into()))?,
        ),
        None => None,
    };
    Ok(ItemInput {
        id,
        kind,
        title: params
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("untitled")
            .to_owned(),
        username: params
            .get("username")
            .and_then(Value::as_str)
            .map(str::to_owned),
        secret: params
            .get("secret")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        origin: params
            .get("origin")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tags: params
            .get("tags")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    })
}

fn parse_revoke_target(params: &Value) -> Result<RevokeTarget, BrokerError> {
    let kind = params
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("target is required".into()))?;
    match kind {
        "all" => Ok(RevokeTarget::All),
        "lease" => Ok(RevokeTarget::Lease(parse_uuid(params, "lease_id")?)),
        "principal" => Ok(RevokeTarget::Principal(
            params
                .get("principal")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("principal is required".into()))?
                .to_owned(),
        )),
        "item" => Ok(RevokeTarget::Item(parse_item_id_value(params)?)),
        _ => Err(BrokerError::BadRequest("invalid revoke target".into())),
    }
}

/// Serves one accepted Unix stream on the owner surface.
#[cfg(unix)]
pub async fn serve_unix(
    broker: Arc<Broker>,
    stream: tokio::net::UnixStream,
) -> Result<(), BrokerError> {
    let shutdown = broker.shutdown_signal();
    serve_until_shutdown(broker, stream, shutdown).await
}

/// Serves an owner Unix stream until shutdown or disconnect.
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
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            frame = super::transport::read_frame(&mut reader, super::transport::MAX_FRAME_BYTES) => {
                match frame {
                    Ok(line) => line,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(error) => return Err(BrokerError::Transport(error.to_string())),
                }
            }
        };
        let request: Envelope = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                let reply = Reply {
                    id: String::new(),
                    result: None,
                    error: Some(ErrorBody {
                        code: "BAD_REQUEST".into(),
                        message: error.to_string(),
                        timeout: None,
                    }),
                };
                write_reply(&mut writer, reply).await?;
                continue;
            }
        };
        let guard = broker.enter_request();
        let result = dispatch_owner(&broker, &request).await;
        drop(guard);
        let reply = match result {
            Ok(result) => Reply {
                id: request.id,
                result: Some(result),
                error: None,
            },
            Err(error) => Reply {
                id: request.id,
                result: None,
                error: Some(ErrorBody {
                    code: "BROKER_ERROR".into(),
                    message: error.to_string(),
                    timeout: matches!(error, BrokerError::Rejected { timeout: true })
                        .then_some(true),
                }),
            },
        };
        write_reply(&mut writer, reply).await?;
    }
}

#[cfg(not(unix))]
pub async fn serve_tcp(
    broker: Arc<Broker>,
    mut stream: tokio::net::TcpStream,
    expected_token: String,
) -> Result<(), BrokerError> {
    let shutdown = broker.shutdown_signal();
    serve_tcp_until_shutdown(broker, stream, expected_token, shutdown).await
}

/// Serves an owner TCP stream until shutdown or disconnect.
#[cfg(not(unix))]
pub async fn serve_tcp_until_shutdown(
    broker: Arc<Broker>,
    mut stream: tokio::net::TcpStream,
    expected_token: String,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), BrokerError> {
    let mut authenticated = false;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            frame = super::transport::read_tcp_frame(&mut stream, super::transport::MAX_FRAME_BYTES) => {
                match frame {
                    Ok(line) => line,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(error) => return Err(BrokerError::Transport(error.to_string())),
                }
            }
        };
        let request: Envelope = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                let reply = Reply {
                    id: String::new(),
                    result: None,
                    error: Some(ErrorBody {
                        code: "BAD_REQUEST".into(),
                        message: error.to_string(),
                        timeout: None,
                    }),
                };
                write_reply_tcp(&mut stream, reply).await?;
                continue;
            }
        };
        if !authenticated {
            let token = request
                .params
                .get("transport_token")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if token == expected_token {
                authenticated = true;
            }
            let reply = Reply {
                id: request.id,
                result: Some(json!({ "authenticated": authenticated })),
                error: (!authenticated).then(|| ErrorBody {
                    code: "UNAUTHENTICATED".into(),
                    message: "transport token required".into(),
                    timeout: None,
                }),
            };
            write_reply_tcp(&mut stream, reply).await?;
            continue;
        }
        let guard = broker.enter_request();
        let result = dispatch_owner(&broker, &request).await;
        drop(guard);
        let reply = match result {
            Ok(result) => Reply {
                id: request.id,
                result: Some(result),
                error: None,
            },
            Err(error) => Reply {
                id: request.id,
                result: None,
                error: Some(ErrorBody {
                    code: "BROKER_ERROR".into(),
                    message: error.to_string(),
                    timeout: None,
                }),
            },
        };
        write_reply_tcp(&mut stream, reply).await?;
    }
}

#[cfg(not(unix))]
async fn write_reply_tcp(
    stream: &mut tokio::net::TcpStream,
    reply: Reply,
) -> Result<(), BrokerError> {
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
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
