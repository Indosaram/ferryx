//! Uses the vault of another paired machine instead of this one.
//!
//! A machine can name one paired machine as its holder. Its own broker then only identifies the
//! local pane or supervisor task that asks, and passes every one-request operation to the holder
//! over the end-to-end paired channel. The owner registers, approves and revokes on the holder.
//!
//! `use.http` runs on the holder. `use.run` and `use.fill` finish here: the holder seals the value to
//! this machine's attach key, and this daemon runs exactly the program, or fills exactly the origin,
//! that the owner approved. The value stays in memory and never reaches the agent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use keyferryx_core::lease::{hash_executable, Purpose};
use keyferryx_core::service::broker::{BrowserFillHandler, BrowserFillRequest};
use keyferryx_core::service::exec::run_sealed;
use keyferryx_core::service::holder::{
    machine_principal, serve_machine, Holder, HolderError, HolderFuture, HOLDER_METHODS,
};
use keyferryx_core::service::use_layer::{RemoteFill, RemoteRun};
use keyferryx_core::service::{error_code, Broker, BrokerError, Principal};
use keyferryx_core::store::ItemId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use zeroize::Zeroizing;

use ferryx_foundation::attach_identity::AttachIdentity;
use ferryx_paired_host_runtime::client::{host_secure_request_with, ClientError, RequestOptions};
use ferryx_paired_host_runtime::inventory::GrantScope;
use ferryx_paired_host_runtime::service::PairedHostService;
use ferryx_remote_core::sealed_offer::{open_with_aad, seal_with_aad};

/// Route on the holder that serves another machine's request.
pub const VAULT_USE_PATH: &str = "/api/v1/vault/use";
/// Largest request a machine may send, including an HTTP body.
pub const VAULT_USE_MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
/// The holder's approval wait (120 s), password manager read (120 s) and HTTP budget (30 s), plus
/// transport. Giving up earlier would report a failure for a request that is still sent.
const REQUEST_BUDGET: Duration = Duration::from_secs(280);
const CONFIG_FILE: &str = "holder.json";
const RUN_SEAL_DOMAIN: &str = "ferryx-vault-run-v1";
const FILL_SEAL_DOMAIN: &str = "ferryx-vault-fill-v1";

/// One operation another machine asks the holder for.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultUseRequest {
    /// Pane or supervisor task on the asking machine. Its claim, shown to the owner as such.
    pub principal: String,
    /// One of the holder methods.
    pub method: String,
    /// The method's parameters.
    pub params: Value,
}

/// The holder's answer. Exactly one field is set.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultUseReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VaultUseError>,
}

/// Refusal with the broker's stable code.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultUseError {
    pub code: String,
    pub message: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HolderConfig {
    host_id: String,
}

/// Reads the chosen holder's paired host id.
///
/// # Errors
/// Fails when the setting exists but cannot be read, so the machine never falls back to its own
/// vault by accident.
pub fn load(home: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read(home.join(CONFIG_FILE)) {
        Ok(bytes) => serde_json::from_slice::<HolderConfig>(&bytes)
            .map(|config| Some(config.host_id))
            .map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Stores or clears the chosen holder.
///
/// # Errors
/// Returns filesystem failures.
pub fn save(home: &Path, host_id: Option<&str>) -> std::io::Result<()> {
    let path = home.join(CONFIG_FILE);
    let Some(host_id) = host_id else {
        return match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    };
    let config = HolderConfig {
        host_id: host_id.to_owned(),
    };
    let staged = home.join(format!(".{CONFIG_FILE}.{}", Uuid::new_v4().simple()));
    std::fs::write(&staged, serde_json::to_vec(&config)?)?;
    std::fs::rename(&staged, &path)
}

/// A paired machine used as the holder.
pub struct PairedHolder {
    service: PairedHostService,
    host_id: String,
    fills: Arc<ApprovedFills>,
    browser: Option<Arc<dyn BrowserFillHandler>>,
}

impl PairedHolder {
    #[must_use]
    pub const fn new(
        service: PairedHostService,
        host_id: String,
        fills: Arc<ApprovedFills>,
        browser: Option<Arc<dyn BrowserFillHandler>>,
    ) -> Self {
        Self {
            service,
            host_id,
            fills,
            browser,
        }
    }

    async fn request(
        &self,
        principal: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, HolderError> {
        let body = serde_json::to_vec(&VaultUseRequest {
            principal: principal.to_owned(),
            method: method.to_owned(),
            params,
        })
        .map_err(|error| refusal("BAD_REQUEST", error.to_string()))?;
        // Never replayed: the first attempt may already have sent the secret somewhere.
        let response = host_secure_request_with(
            &self.service,
            &self.host_id,
            "POST",
            VAULT_USE_PATH,
            Some(&body),
            MAX_REPLY_BYTES,
            RequestOptions {
                retry: false,
                timeout: REQUEST_BUDGET,
            },
        )
        .await
        .map_err(|error| transport_refusal(&error))?;
        match response.status {
            200 => reply_result(&response.body),
            404 | 405 => Err(refusal(
                "HOLDER_UNSUPPORTED",
                "update Ferryx on the machine that holds the vault",
            )),
            401 | 403 => Err(refusal(
                "HOLDER_REFUSED",
                "the machine that holds the vault does not accept this machine; pair them again",
            )),
            _ => Err(refusal(
                "HOLDER_UNAVAILABLE",
                "the vault on the holding machine is not ready",
            )),
        }
    }

    async fn run(&self, principal: &str, params: Value) -> Result<Value, HolderError> {
        let request: LocalRun = serde_json::from_value(params)
            .map_err(|error| refusal("BAD_REQUEST", error.to_string()))?;
        let program = request.program;
        let (program, digest) = ferryx_foundation::task::spawn_blocking(move || {
            let program = std::fs::canonicalize(program)?;
            let digest = hash_executable(&program).map_err(std::io::Error::other)?;
            Ok::<_, std::io::Error>((program, digest))
        })
        .await
        .map_err(|error| refusal("EXEC_FAILED", error.to_string()))?
        .map_err(|error| refusal("PROGRAM_NOT_FOUND", error.to_string()))?;
        let run = RunRequest {
            item: request.item,
            program: program.clone(),
            program_sha256: digest,
            args: request.args,
            env: request.env,
            reason: request.reason,
        };
        let params = serde_json::to_value(&run)
            .map_err(|error| refusal("BAD_REQUEST", error.to_string()))?;
        let payload: RunPayload = self
            .request_sealed(principal, "use.run", params, RUN_SEAL_DOMAIN)
            .await?
            .1;
        if !payload.is_for(&program, &digest) {
            return Err(refusal(
                "PROGRAM_MISMATCH",
                "the holder approved another program",
            ));
        }
        let secret = Zeroizing::new(payload.secret);
        let result = run_sealed(
            &payload.purpose,
            request.cwd.as_deref(),
            &secret,
            &payload.title,
        )
        .await
        .map_err(|error| refusal(error.code(), error.to_string()))?;
        serde_json::to_value(result).map_err(|error| refusal("EXEC_FAILED", error.to_string()))
    }

    /// Fills a tab of this machine's app with a login the holder approved for the tab's origin.
    async fn fill(&self, principal: &str, params: Value) -> Result<Value, HolderError> {
        let request: LocalFill = serde_json::from_value(params)
            .map_err(|error| refusal("BAD_REQUEST", error.to_string()))?;
        let browser = self
            .browser
            .as_ref()
            .ok_or_else(|| refusal("TAB_UNAVAILABLE", "this machine serves no browser tabs"))?;
        let origin = browser
            .resolve_tab_origin(&request.tab)
            .await
            .map_err(|_| refusal("TAB_UNAVAILABLE", "this machine has no such browser tab"))?;
        let params = serde_json::to_value(FillRequest {
            item: request.item,
            origin: origin.clone(),
            reason: request.reason,
        })
        .map_err(|error| refusal("BAD_REQUEST", error.to_string()))?;
        let (lease_id, payload): (Uuid, FillPayload) = self
            .request_sealed(principal, "use.fill", params, FILL_SEAL_DOMAIN)
            .await?;
        if payload.origin != origin {
            return Err(refusal(
                "ORIGIN_MISMATCH",
                "the holder approved another site",
            ));
        }
        let item_id = ItemId::try_from(payload.item_id.clone())
            .map_err(|_| refusal("UNSEAL_FAILED", "the holder's answer names no item"))?;
        let title = payload.title.clone();
        let username = payload.username.clone();
        let _waiting = self.fills.offer(lease_id, payload);
        let outcome = browser
            .execute_fill(BrowserFillRequest {
                principal: principal.to_owned(),
                item_id: item_id.clone(),
                title,
                username,
                secret: Zeroizing::new(String::new()),
                origin: origin.clone(),
                tab: request.tab,
                lease_id,
            })
            .await
            .map_err(|_| refusal("FILL_FAILED", "the tab could not be filled"))?;
        Ok(json!({
            "ok": true,
            "filled": outcome.filled,
            "lease_id": lease_id,
            "item_id": item_id.to_string(),
            "origin": origin,
        }))
    }

    async fn request_sealed<T: DeserializeOwned>(
        &self,
        principal: &str,
        method: &str,
        params: Value,
        domain: &str,
    ) -> Result<(Uuid, T), HolderError> {
        let sealed: SealedValue =
            serde_json::from_value(self.request(principal, method, params).await?)
                .map_err(|_| refusal("UNSEAL_FAILED", "the holder's answer is not sealed"))?;
        let identity = ferryx_foundation::task::spawn_blocking(|| {
            let dir = ferryx_paired_host_runtime::secure_http::client_attach_dir()
                .map_err(|error| error.code)?;
            ferryx_remote_core::attach_client::load_or_generate_client_attach_identity(&dir)
                .map_err(|_| "ATTACH_IDENTITY_UNAVAILABLE".to_owned())
        })
        .await
        .map_err(|error| refusal("UNSEAL_FAILED", error.to_string()))?
        .map_err(|code| refusal(&code, "this machine's attach key is unavailable"))?;
        Ok((sealed.lease_id, sealed.open(domain, &identity)?))
    }
}

/// Logins a holder approved, waiting for this machine's app to read them once.
///
/// The app redeems a fill lease over the owner channel. A lease of this machine's own broker is
/// redeemed there; one the holder issued is answered from here, so the value never crosses the
/// browser socket.
#[derive(Default)]
pub struct ApprovedFills(Mutex<HashMap<Uuid, FillPayload>>);

impl ApprovedFills {
    fn offer(&self, lease_id: Uuid, payload: FillPayload) -> WaitingFill<'_> {
        self.entries().insert(lease_id, payload);
        WaitingFill {
            fills: self,
            lease_id,
        }
    }

    /// Takes the login of one lease. A request for another item or origin gets nothing and ends
    /// the lease. `None` means this lease did not come from a holder.
    pub fn redeem(&self, params: &Value) -> Option<Result<Value, HolderError>> {
        let field = |name: &str| params.get(name).and_then(Value::as_str);
        let lease_id = field("lease_id").and_then(|id| Uuid::parse_str(id).ok())?;
        let mut payload = self.entries().remove(&lease_id)?;
        if field("item_id") != Some(&payload.item_id) || field("origin") != Some(&payload.origin) {
            return Some(Err(refusal("DENIED", "the approval is for another fill")));
        }
        Some(Ok(json!({
            "secret": std::mem::take(&mut *payload.secret),
            "username": payload.username.take().unwrap_or_default(),
        })))
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, FillPayload>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl super::VaultBrokerSlot {
    /// Leaves an approved login waiting, as a fill the holder approved does.
    pub fn offer_fill_for_test(
        &self,
        lease_id: Uuid,
        item_id: &ItemId,
        origin: &str,
        secret: &str,
    ) -> impl Drop + '_ {
        self.approved_fills().offer(
            lease_id,
            FillPayload {
                item_id: item_id.to_string(),
                title: "Example".to_owned(),
                username: Some("me".to_owned()),
                origin: origin.to_owned(),
                secret: Zeroizing::new(secret.to_owned()),
            },
        )
    }
}

/// Drops an unread login when its fill ends for any reason.
struct WaitingFill<'a> {
    fills: &'a ApprovedFills,
    lease_id: Uuid,
}

impl Drop for WaitingFill<'_> {
    fn drop(&mut self) {
        self.fills.entries().remove(&self.lease_id);
    }
}

impl Holder for PairedHolder {
    fn call<'a>(&'a self, principal: &'a str, method: &'a str, params: Value) -> HolderFuture<'a> {
        Box::pin(async move {
            match method {
                "use.run" => self.run(principal, params).await,
                "use.fill" => self.fill(principal, params).await,
                _ => self.request(principal, method, params).await,
            }
        })
    }
}

fn refusal(code: &str, message: impl Into<String>) -> HolderError {
    HolderError {
        code: code.to_owned(),
        message: message.into(),
    }
}

fn transport_refusal(error: &ClientError) -> HolderError {
    match error.code.as_str() {
        "REPAIR_REQUIRED" | "PAIRED_HOST_STALE_GENERATION" => refusal(
            &error.code,
            "pair this machine with the machine that holds the vault again",
        ),
        code => refusal(
            "HOLDER_OFFLINE",
            format!("the machine that holds the vault did not answer ({code})"),
        ),
    }
}

fn reply_result(body: &[u8]) -> Result<Value, HolderError> {
    let reply: VaultUseReply = serde_json::from_slice(body)
        .map_err(|_| refusal("HOLDER_UNAVAILABLE", "unreadable answer from the holder"))?;
    match (reply.result, reply.error) {
        (_, Some(error)) => Err(refusal(&error.code, error.message)),
        (result, None) => Ok(result.unwrap_or(Value::Null)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalRun {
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RunRequest {
    item: String,
    program: PathBuf,
    program_sha256: [u8; 32],
    args: Vec<String>,
    env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalFill {
    item: String,
    tab: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FillRequest {
    item: String,
    origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct FillPayload {
    item_id: String,
    title: String,
    username: Option<String>,
    origin: String,
    secret: Zeroizing<String>,
}

/// An approved value that only the asking machine can open.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SealedValue {
    lease_id: Uuid,
    sealed: String,
}

#[derive(Deserialize, Serialize)]
struct RunPayload {
    title: String,
    purpose: Purpose,
    secret: String,
}

impl RunPayload {
    fn is_for(&self, program: &Path, digest: &[u8; 32]) -> bool {
        matches!(
            &self.purpose,
            Purpose::Exec { program_path, program_sha256, .. }
                if program_path == program && program_sha256 == digest
        )
    }
}

impl SealedValue {
    fn seal<T: Serialize>(
        domain: &str,
        lease_id: Uuid,
        attach_key: &str,
        payload: &T,
    ) -> Result<Self, HolderError> {
        use base64::Engine as _;
        let failed = || refusal("SEAL_FAILED", "the value could not be sealed");
        let plaintext = Zeroizing::new(serde_json::to_vec(payload).map_err(|_| failed())?);
        let sealed =
            seal_with_aad(attach_key, &aad(domain, lease_id), &plaintext).map_err(|_| failed())?;
        Ok(Self {
            lease_id,
            sealed: base64::engine::general_purpose::STANDARD.encode(sealed),
        })
    }

    fn open<T: DeserializeOwned>(
        &self,
        domain: &str,
        identity: &AttachIdentity,
    ) -> Result<T, HolderError> {
        use base64::Engine as _;
        let failed = || refusal("UNSEAL_FAILED", "the sealed value is not for this machine");
        let sealed = base64::engine::general_purpose::STANDARD
            .decode(&self.sealed)
            .map_err(|_| failed())?;
        let plaintext = Zeroizing::new(
            open_with_aad(identity, &aad(domain, self.lease_id), &sealed).map_err(|_| failed())?,
        );
        serde_json::from_slice(&plaintext).map_err(|_| failed())
    }
}

fn aad(domain: &str, lease_id: Uuid) -> String {
    format!("{domain}:{lease_id}")
}

/// Serves one request from an authenticated paired machine on this holder.
///
/// `machine_id` and `attach_key` come from this machine's own device record, never from the
/// request.
pub async fn serve(
    broker: &Arc<Broker>,
    machine_id: &str,
    attach_key: Option<&str>,
    request: VaultUseRequest,
) -> VaultUseReply {
    let outcome = async {
        if !HOLDER_METHODS.contains(&request.method.as_str()) {
            return Err(broker_refusal(&BrokerError::MethodNotAvailable));
        }
        let principal = machine_principal(machine_id, &request.principal)
            .map_err(|error| broker_refusal(&error))?;
        let attach_key = || {
            attach_key.ok_or_else(|| refusal("ATTACH_KEY_MISSING", "pair the two machines again"))
        };
        match request.method.as_str() {
            "use.run" => serve_run(broker, &principal, attach_key()?, request.params).await,
            "use.fill" => serve_fill(broker, &principal, attach_key()?, request.params).await,
            method => serve_machine(broker, &principal, method, &request.params)
                .await
                .map_err(|error| broker_refusal(&error)),
        }
    }
    .await;
    match outcome {
        Ok(result) => VaultUseReply {
            result: Some(result),
            error: None,
        },
        Err(error) => VaultUseReply {
            result: None,
            error: Some(VaultUseError {
                code: error.code,
                message: error.message,
            }),
        },
    }
}

async fn serve_run(
    broker: &Arc<Broker>,
    principal: &Principal,
    attach_key: &str,
    params: Value,
) -> Result<Value, HolderError> {
    let run: RunRequest = serde_json::from_value(params)
        .map_err(|error| refusal("BAD_REQUEST", error.to_string()))?;
    let mut grant = broker
        .host_remote_run(
            principal,
            RemoteRun {
                item: run.item,
                program: run.program,
                program_sha256: run.program_sha256,
                args: run.args,
                env: run.env,
                reason: run.reason.unwrap_or_else(|| "run a program".to_owned()),
            },
        )
        .await
        .map_err(|error| broker_refusal(&error))?;
    let mut payload = RunPayload {
        title: grant.title,
        purpose: grant.purpose,
        secret: std::mem::take(&mut *grant.secret),
    };
    let sealed = SealedValue::seal(RUN_SEAL_DOMAIN, grant.lease_id, attach_key, &payload);
    zeroize::Zeroize::zeroize(&mut payload.secret);
    serde_json::to_value(sealed?).map_err(|error| refusal("SEAL_FAILED", error.to_string()))
}

async fn serve_fill(
    broker: &Arc<Broker>,
    principal: &Principal,
    attach_key: &str,
    params: Value,
) -> Result<Value, HolderError> {
    let fill: FillRequest = serde_json::from_value(params)
        .map_err(|error| refusal("BAD_REQUEST", error.to_string()))?;
    let grant = broker
        .host_remote_fill(
            principal,
            RemoteFill {
                item: fill.item,
                origin: fill.origin,
                reason: fill
                    .reason
                    .unwrap_or_else(|| "sign in to a site".to_owned()),
            },
        )
        .await
        .map_err(|error| broker_refusal(&error))?;
    let payload = FillPayload {
        item_id: grant.item_id.to_string(),
        title: grant.title,
        username: grant.username,
        origin: grant.origin,
        secret: grant.secret,
    };
    let sealed = SealedValue::seal(FILL_SEAL_DOMAIN, grant.lease_id, attach_key, &payload)?;
    serde_json::to_value(sealed).map_err(|error| refusal("SEAL_FAILED", error.to_string()))
}

fn broker_refusal(error: &BrokerError) -> HolderError {
    refusal(error_code(error), error.to_string())
}

/// Lists the chosen holder and the paired machines that can be one.
pub async fn status(home: &Path, service: Option<&PairedHostService>) -> std::io::Result<Value> {
    let chosen = load(home)?;
    let hosts = match service {
        Some(service) => service.list().await.unwrap_or_default(),
        None => Vec::new(),
    };
    let hosts: Vec<Value> = hosts
        .iter()
        .filter(|host| host.grant_scope == GrantScope::Machine)
        .map(|host| {
            json!({
                "hostId": host.host_id,
                "displayLabel": host.display_label,
                "online": host.online,
            })
        })
        .collect();
    Ok(json!({ "hostId": chosen, "hosts": hosts }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_foundation::attach_identity::load_or_generate_attach_identity;

    #[test]
    fn the_choice_survives_a_restart_and_can_be_cleared() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(load(home.path()).unwrap(), None);
        save(home.path(), Some("host-a")).unwrap();
        assert_eq!(load(home.path()).unwrap().as_deref(), Some("host-a"));
        save(home.path(), None).unwrap();
        save(home.path(), None).unwrap();
        assert_eq!(load(home.path()).unwrap(), None);
        std::fs::write(home.path().join(CONFIG_FILE), b"{").unwrap();
        assert!(load(home.path()).is_err());
    }

    #[test]
    fn a_sealed_run_opens_only_for_its_machine_and_lease() {
        let dir = tempfile::tempdir().unwrap();
        let own = load_or_generate_attach_identity(&dir.path().join("own")).unwrap();
        let other = load_or_generate_attach_identity(&dir.path().join("other")).unwrap();
        let payload = RunPayload {
            title: "API".to_owned(),
            purpose: Purpose::Exec {
                program_path: PathBuf::from("/usr/bin/env"),
                program_sha256: [7; 32],
                argv_template: Vec::new(),
                env_name: "TOKEN".to_owned(),
                interpreter_approved: false,
            },
            secret: "sentinel".to_owned(),
        };
        let mut sealed =
            SealedValue::seal(RUN_SEAL_DOMAIN, Uuid::new_v4(), &own.public_key, &payload).unwrap();
        assert!(!serde_json::to_string(&sealed).unwrap().contains("sentinel"));
        let opened: RunPayload = sealed.open(RUN_SEAL_DOMAIN, &own).unwrap();
        assert_eq!(opened.secret, "sentinel");
        assert!(opened.is_for(Path::new("/usr/bin/env"), &[7; 32]));
        assert!(!opened.is_for(Path::new("/usr/bin/env"), &[8; 32]));
        let refused = |sealed: &SealedValue, domain: &str, identity: &AttachIdentity| {
            sealed
                .open::<RunPayload>(domain, identity)
                .err()
                .unwrap()
                .code
        };
        assert_eq!(refused(&sealed, RUN_SEAL_DOMAIN, &other), "UNSEAL_FAILED");
        assert_eq!(refused(&sealed, FILL_SEAL_DOMAIN, &own), "UNSEAL_FAILED");
        sealed.lease_id = Uuid::new_v4();
        assert_eq!(refused(&sealed, RUN_SEAL_DOMAIN, &own), "UNSEAL_FAILED");
    }

    #[test]
    fn an_approved_login_is_read_once_for_its_own_item_and_site_only() {
        let fills = ApprovedFills::default();
        let login = || FillPayload {
            item_id: "item-1".to_owned(),
            title: "Example".to_owned(),
            username: Some("me".to_owned()),
            origin: "https://example.com".to_owned(),
            secret: Zeroizing::new("sentinel".to_owned()),
        };
        let lease = Uuid::new_v4();
        let ask =
            |origin: &str| json!({ "lease_id": lease, "item_id": "item-1", "origin": origin });

        let waiting = fills.offer(lease, login());
        let reply = fills.redeem(&ask("https://example.com")).unwrap().unwrap();
        assert_eq!(reply, json!({ "secret": "sentinel", "username": "me" }));
        assert!(fills.redeem(&ask("https://example.com")).is_none());
        drop(waiting);

        let waiting = fills.offer(lease, login());
        assert!(fills
            .redeem(&ask("https://other.example"))
            .unwrap()
            .is_err());
        assert!(fills.redeem(&ask("https://example.com")).is_none());
        drop(waiting);

        drop(fills.offer(lease, login()));
        assert!(fills.redeem(&ask("https://example.com")).is_none());
    }
}
