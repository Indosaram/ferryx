//! One-request agent operations: authorize, use the secret, return the redacted result.
//!
//! The agent names an item and an operation. Where the value may go comes from the item, so an
//! agent cannot point a secret at a host of its choosing. See `docs/use-layer.md`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::audit::Event;
use crate::lease::{is_interpreter, ArgSlot, ExecLeaseInput, HttpPurpose, LeasePurpose, Purpose};
use crate::store::{Item, ItemId, SecretString, StoreError};

use super::agent::CallerTrust;
use super::broker::{now_secs, Broker, BrokerError};
use super::protocol::{
    ApprovalInfo, ApprovalKind, ApprovalOutcome, NeedRequest, Principal, WirePurpose,
};

/// Field holding the newline-separated hosts the value may be sent to.
pub const FIELD_HTTP_HOSTS: &str = "kfx.http.hosts";
/// Field naming the one header that carries the value.
pub const FIELD_HTTP_HEADER: &str = "kfx.http.header";
/// Field holding the literal text placed before the value.
pub const FIELD_HTTP_PREFIX: &str = "kfx.http.prefix";

/// Refusals specific to one-request operations.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum UseError {
    /// No item has this id or title.
    #[error("no vault item has this id or title")]
    ItemNotFound,
    /// Several items share this title.
    #[error("several vault items have this title; use the item id")]
    ItemAmbiguous,
    /// The owner has not said where this value may be sent.
    #[error("the item has no HTTP delivery rule; the owner must set its hosts and header")]
    DeliveryNotConfigured,
}

impl UseError {
    /// Stable wire code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ItemNotFound => "ITEM_NOT_FOUND",
            Self::ItemAmbiguous => "ITEM_AMBIGUOUS",
            Self::DeliveryNotConfigured => "DELIVERY_NOT_CONFIGURED",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpUse {
    item: String,
    method: String,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunUse {
    item: String,
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    env: String,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    reason: Option<String>,
}

/// Finds one item by id or exact title.
pub(super) fn find_item(broker: &Broker, wanted: &str) -> Result<Item, BrokerError> {
    let store = broker.store()?;
    let id = match ItemId::try_from(wanted.to_owned()) {
        Ok(id) => id,
        Err(_) => {
            let mut matches = store
                .list()?
                .into_iter()
                .filter(|item| item.title == wanted);
            let first = matches.next().ok_or(UseError::ItemNotFound)?;
            if matches.next().is_some() {
                return Err(UseError::ItemAmbiguous.into());
            }
            first.id
        }
    };
    match store.get(&id) {
        Ok(stored) => Ok(stored.item),
        Err(StoreError::NotFound) => Err(UseError::ItemNotFound.into()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn http_delivery(item: &Item) -> Result<HttpPurpose, BrokerError> {
    let field = |name: &str| item.fields.get(name).map(SecretString::expose_secret);
    let (Some(hosts), Some(header)) = (field(FIELD_HTTP_HOSTS), field(FIELD_HTTP_HEADER)) else {
        return Err(UseError::DeliveryNotConfigured.into());
    };
    let hosts = hosts
        .lines()
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect();
    Ok(HttpPurpose::new(
        hosts,
        header,
        field(FIELD_HTTP_PREFIX).map(str::to_owned),
    )?)
}

/// Builds the operation a grant covers. Without an explicit purpose it is the item's HTTP rule.
pub(super) fn grant_purpose(
    broker: &Broker,
    item: &ItemId,
    params: &Value,
) -> Result<Purpose, BrokerError> {
    match params.get("purpose") {
        Some(purpose) => Ok(super::broker::parse_purpose(purpose)?.1),
        None => Ok(LeasePurpose::http(http_delivery(
            &broker.store()?.get(item)?.item,
        )?)?),
    }
}

/// Handles `use.http`.
///
/// # Errors
/// Returns lookup, authorization, provider or HTTP failures with stable codes.
pub(super) async fn http(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
    trust: CallerTrust,
) -> Result<Value, BrokerError> {
    let request: HttpUse = serde_json::from_value(params.clone())?;
    let item = find_item(broker, &request.item)?;
    let purpose = LeasePurpose::http(http_delivery(&item)?)?;
    let grant = super::agent::authorize(
        broker,
        principal,
        item.id,
        WirePurpose::from_lease(&purpose),
        purpose,
        request
            .reason
            .unwrap_or_else(|| format!("{} {}", request.method, request.url)),
        trust,
    )
    .await?;
    let call = json!({
        "lease_token": grant.token,
        "method": request.method,
        "url": request.url,
        "headers": request.headers,
        "body": request.body,
    });
    super::http::execute(broker, principal.as_str(), &call).await
}

/// Handles `use.run`. The approved lease pins the program bytes and every argument literally.
///
/// # Errors
/// Returns lookup, authorization, provider or execution failures with stable codes.
pub(super) async fn run(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
    trust: CallerTrust,
) -> Result<Value, BrokerError> {
    let request: RunUse = serde_json::from_value(params.clone())?;
    let item = find_item(broker, &request.item)?;
    let program = std::fs::canonicalize(&request.program)
        .map_err(|_| crate::lease::LeaseError::NonCanonicalPath)?;
    let mut purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: program,
        argv_template: request.args.into_iter().map(ArgSlot::Literal).collect(),
        env_name: request.env,
        interpreter_approved: true,
    })?;
    // Building the purpose is not the approval: policy or the owner must still allow it.
    if let Purpose::Exec {
        interpreter_approved,
        ..
    } = &mut purpose
    {
        *interpreter_approved = false;
    }
    let grant = super::agent::authorize(
        broker,
        principal,
        item.id,
        WirePurpose::from_lease(&purpose),
        purpose,
        request.reason.unwrap_or_else(|| "run a program".to_owned()),
        trust,
    )
    .await?;
    let result = super::exec::execute(
        broker,
        &super::exec::ExecRequest {
            principal: principal.as_str(),
            token: &grant.token,
            params: &HashMap::new(),
            cwd: request.cwd.as_deref(),
            requested_program: None,
        },
    )
    .await
    .map_err(BrokerError::Exec)?;
    Ok(serde_json::to_value(result)?)
}

/// Handles `need`: returns the item with this title, or waits for the owner to register one.
///
/// # Errors
/// Returns a bad request for an empty title or reason, or the owner's refusal.
pub(super) async fn need(
    broker: &Arc<Broker>,
    principal: &Principal,
    params: &Value,
) -> Result<Value, BrokerError> {
    let request: NeedRequest = serde_json::from_value(params.clone())?;
    if request.title.trim().is_empty() || request.reason.trim().is_empty() {
        return Err(BrokerError::BadRequest(
            "title and reason are required".to_owned(),
        ));
    }
    match find_item(broker, &request.title) {
        Ok(item) => return Ok(json!({ "item": item.id, "registered": false })),
        Err(BrokerError::Use(UseError::ItemNotFound)) => {}
        Err(error) => return Err(error),
    }
    let info = ApprovalInfo {
        id: uuid::Uuid::new_v4(),
        kind: ApprovalKind::Need(request),
        principal: principal.as_str().to_owned(),
        item_id: None,
        requested_ttl: 0,
        requested_uses: 0,
        exec_details: None,
    };
    match broker.await_approval(info, None).await? {
        ApprovalOutcome::Provided(item) => Ok(json!({ "item": item, "registered": true })),
        ApprovalOutcome::Rejected { timeout } => Err(BrokerError::Rejected { timeout }),
        ApprovalOutcome::Lease(_) | ApprovalOutcome::Register { .. } | ApprovalOutcome::Listed => {
            Err(BrokerError::Transport("wrong approval outcome".into()))
        }
    }
}

/// One run on a machine that does not hold the vault.
#[derive(Clone, Debug)]
pub struct RemoteRun {
    /// Item id or exact title.
    pub item: String,
    /// Program path on that machine.
    pub program: PathBuf,
    /// Digest that machine computed; it checks the digest again before running.
    pub program_sha256: [u8; 32],
    /// Exact arguments.
    pub args: Vec<String>,
    /// Environment variable that receives the value.
    pub env: String,
    /// Shown to the owner when approval is needed.
    pub reason: String,
}

/// An authorized remote run. The caller must seal `secret` to the machine that asked.
pub struct RemoteRunGrant {
    /// Lease consumed for this run.
    pub lease_id: uuid::Uuid,
    /// Item in use.
    pub item_id: ItemId,
    /// Item title.
    pub title: String,
    /// Exactly what was approved.
    pub purpose: Purpose,
    /// Expiry as Unix seconds.
    pub expires_at: i64,
    /// The value.
    pub secret: Zeroizing<String>,
}

/// One browser fill on a machine that does not hold the vault.
#[derive(Clone, Debug)]
pub struct RemoteFill {
    /// Item id or exact title.
    pub item: String,
    /// Origin that machine read from the live tab.
    pub origin: String,
    /// Shown to the owner when approval is needed.
    pub reason: String,
}

/// An authorized remote fill. The caller must seal `secret` to the machine that asked.
pub struct RemoteFillGrant {
    /// Lease consumed for this fill.
    pub lease_id: uuid::Uuid,
    /// Item in use.
    pub item_id: ItemId,
    /// Item title.
    pub title: String,
    /// Username to enter with the value.
    pub username: Option<String>,
    /// The only origin the value was approved for.
    pub origin: String,
    /// The value.
    pub secret: Zeroizing<String>,
}

impl Broker {
    /// Authorizes one run on another machine under the same policy, grants and owner approval as
    /// a local run. This is a host API: it returns the value and is never on the agent surface.
    ///
    /// # Errors
    /// Returns lookup, authorization, provider or audit failures.
    pub async fn host_remote_run(
        self: &Arc<Self>,
        principal: &Principal,
        run: RemoteRun,
    ) -> Result<RemoteRunGrant, BrokerError> {
        let item = find_item(self, &run.item)?;
        let mut purpose =
            LeasePurpose::remote_exec(run.program, run.program_sha256, run.args, run.env)?;
        let grant = super::agent::authorize(
            self,
            principal,
            item.id.clone(),
            WirePurpose::from_lease(&purpose),
            purpose.clone(),
            run.reason,
            CallerTrust::Verified,
        )
        .await?;
        if let Purpose::Exec {
            program_path,
            interpreter_approved,
            ..
        } = &mut purpose
        {
            *interpreter_approved = is_interpreter(program_path);
        }
        self.consume_remote(principal, &item, &grant, "remote_exec")?;
        Ok(RemoteRunGrant {
            lease_id: grant.lease_id,
            item_id: item.id.clone(),
            title: item.title.clone(),
            purpose,
            expires_at: grant.expires_at,
            secret: self.resolve_secret(item).await?,
        })
    }

    /// Authorizes one fill of a browser tab on another machine. The item must name the origin it
    /// belongs to. This is a host API: it returns the value and is never on the agent surface.
    ///
    /// # Errors
    /// Returns lookup, authorization, provider or audit failures.
    pub async fn host_remote_fill(
        self: &Arc<Self>,
        principal: &Principal,
        fill: RemoteFill,
    ) -> Result<RemoteFillGrant, BrokerError> {
        let item = find_item(self, &fill.item)?;
        let allowed = item
            .origin
            .as_deref()
            .is_some_and(|origin| super::agent::origin_allowed(origin, &fill.origin));
        if !allowed {
            self.record_denied(
                Event::LeaseDenied,
                principal.as_str(),
                Some(item.id.clone()),
                None,
                "origin_mismatch",
            )?;
            return Err(BrokerError::Denied);
        }
        let purpose = Purpose::BrowserFill {
            origin: fill.origin.clone(),
        };
        let grant = super::agent::authorize(
            self,
            principal,
            item.id.clone(),
            WirePurpose::from_lease(&purpose),
            purpose,
            fill.reason,
            CallerTrust::Verified,
        )
        .await?;
        self.consume_remote(principal, &item, &grant, "remote_browser_fill")?;
        Ok(RemoteFillGrant {
            lease_id: grant.lease_id,
            item_id: item.id.clone(),
            title: item.title.clone(),
            username: item.login_name().map(str::to_owned),
            origin: fill.origin,
            secret: self.resolve_secret(item).await?,
        })
    }

    /// Spends the one use of a lease whose operation finishes on another machine.
    fn consume_remote(
        &self,
        principal: &Principal,
        item: &Item,
        grant: &super::protocol::LeaseGrant,
        operation: &str,
    ) -> Result<(), BrokerError> {
        {
            let mut store = self.store()?;
            let mut leases = self.lease_state(&store)?;
            leases.consume_by_id(
                &grant.lease_id,
                &String::from(item.id.clone()),
                principal.as_str(),
                1,
                grant.expires_at,
                now_secs(),
            )?;
            let epoch = leases.state_epoch();
            crate::lease::sync_epoch_anchor(&mut store, epoch)?;
        }
        self.record(
            Event::LeaseUsed,
            principal.as_str(),
            Some(item.id.clone()),
            Some(grant.lease_id),
            Some(operation.to_owned()),
            None,
        )?;
        Ok(())
    }
}
