//! Pairs every machine of the signed-in account with no registration or Connect step.
//!
//! Signing in *is* the connection. This lives in the daemon, not a UI hook, because the daemon
//! already owns the account credential, the generation-fenced inventory, and single-process
//! serialization; a hook would make a second owner and would redeem twice with two windows open.
//!
//! Nothing here polls or sleeps: a retryable failure waits for the next observed event, and a
//! terminal one parks that machine for the daemon's lifetime.

use std::collections::HashSet;
use std::sync::Arc;

use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::service::{PairedHostService, RedeemGrantRequest, Secret};

const RECONCILE_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountMachine {
    pub machine_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub machine_record_id: Option<String>,
    /// The relay this machine enrolled through. The reconcile prune only forgets inventory rows
    /// of the credential's own origin and of origins the account itself still lists.
    #[serde(default)]
    pub relay_origin: Option<String>,
    /// The account service serializes this as a JSON number while the paired-host inventory
    /// stores it as text, so it is read as either and normalized by [`AccountMachine::epoch`].
    #[serde(default)]
    pub enrollment_epoch: Option<serde_json::Value>,
}

impl AccountMachine {
    pub(crate) fn parsed_platform(&self) -> Option<crate::remote::machine_protocol::Platform> {
        use crate::remote::machine_protocol::Platform;
        match self.platform.as_deref()? {
            "macos" | "darwin" => Some(Platform::Macos),
            "linux" => Some(Platform::Linux),
            "windows" => Some(Platform::Windows),
            _ => None,
        }
    }

    fn epoch(&self) -> Option<String> {
        match self.enrollment_epoch.as_ref()? {
            serde_json::Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        }
        .filter(|text| !text.is_empty())
    }
}

/// One relay origin, canonicalized so a trailing slash or an uppercased host cannot make the
/// same relay look like another one: the URL origin, lowercased as the URL crate writes it.
fn normalize_relay_origin(origin: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(origin).ok()?;
    parsed.host_str()?;
    Some(parsed.origin().ascii_serialization())
}

/// The machines a successful list answer holds, and whether the body was the authoritative
/// JSON array. A 200 with any other body proves nothing about the account's membership, so the
/// prune must treat it as "no answer" rather than as an empty list.
struct MachineList {
    machines: Vec<AccountMachine>,
    /// The same machines again, kept for the prune and self-heal after `machines` is consumed
    /// by the pairing pass.
    listed: Option<Vec<AccountMachine>>,
    authoritative: bool,
}

fn machine_list_of(body: &serde_json::Value) -> MachineList {
    let rows = body.as_array();
    let machines = rows
        .map(|rows| {
            rows.iter()
                .filter_map(|row| serde_json::from_value::<AccountMachine>(row.clone()).ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    MachineList {
        listed: rows.map(|_| machines.clone()),
        machines,
        authoritative: rows.is_some(),
    }
}

fn machines_of(body: &serde_json::Value) -> Vec<AccountMachine> {
    machine_list_of(body).machines
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileSkip {
    pub machine_id: String,
    pub code: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileReport {
    pub paired: Vec<String>,
    pub already_usable: Vec<String>,
    pub skipped: Vec<ReconcileSkip>,
    pub blocked: Option<String>,
    /// Inventory hosts the pass forgot because the account no longer lists their machine.
    /// Always serialized (never skipped): the renderer counts on every key being present.
    #[serde(default)]
    pub forgotten: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Retryable,
    Terminal,
}

fn classify(code: &str) -> Class {
    match code {
        // A machine that is not usable yet is retried on the next observed event: it becomes
        // reachable, its epoch moves, or the account finishes provisioning it.
        "RATE_LIMITED"
        | "SERVICE_UNAVAILABLE"
        | "TIMEOUT"
        | "HOST_UNAVAILABLE"
        | "UNAUTHORIZED"
        | "ENROLLMENT_EPOCH_STALE"
        | "MACHINE_NOT_FOUND" => Class::Retryable,
        // An outage (or the account throttling us) is never terminal: self-heal must survive
        // the account being down, or one bad pass would park a removed machine forever.
        "ACCOUNT_UNREACHABLE" | "ENROLLMENT_CODE_REFUSED" => Class::Retryable,
        _ => Class::Terminal,
    }
}

/// An `EnrollError` code as reconcile sees it: the raw HTTP statuses an `ACCOUNT_HTTP_<status>`
/// transport answer folds into a code `classify` understands, so an outage is retryable.
fn enroll_code_class(code: &str, status: u16) -> Class {
    if status == 429 || status >= 500 {
        return Class::Retryable;
    }
    classify(code)
}

#[derive(Default, Clone)]
pub struct ReconcileState {
    parked: Arc<Mutex<HashSet<String>>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl ReconcileState {
    async fn is_parked(&self, machine_id: &str) -> bool {
        self.parked.lock().await.contains(machine_id)
    }

    /// Whether a pass currently works on this machine (pairing or self-heal): a claimed machine
    /// is never forgotten underneath its pass.
    async fn is_claimed(&self, machine_id: &str) -> bool {
        self.in_flight.lock().await.contains(machine_id)
    }

    async fn park(&self, machine_id: &str) {
        self.parked.lock().await.insert(machine_id.to_owned());
    }

    async fn claim(&self, machine_id: &str) -> Option<InFlight<'_>> {
        if !self.in_flight.lock().await.insert(machine_id.to_owned()) {
            return None;
        }
        Some(InFlight {
            state: self,
            machine_id: machine_id.to_owned(),
        })
    }
}

struct InFlight<'a> {
    state: &'a ReconcileState,
    machine_id: String,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let machine = std::mem::take(&mut self.machine_id);
        let parked = Arc::clone(&self.state.in_flight);
        // Drop cannot await. A leaked claim would block this machine for the daemon's life, so
        // the release is scheduled instead of skipped.
        tokio::spawn(async move {
            parked.lock().await.remove(&machine);
        });
    }
}

struct Credential {
    origin: String,
    token: String,
}

impl Credential {
    fn read() -> Option<Self> {
        let session = crate::account::enroll_client::load_account_session()?;
        let origin = session.account_origin.trim_end_matches('/').to_owned();
        if origin.is_empty() || session.session_token.trim().is_empty() {
            return None;
        }
        Some(Self {
            origin,
            token: session.session_token,
        })
    }
}

fn attach_public_key() -> Option<String> {
    crate::paired_host::secure_http::client_attach_public_key().ok()
}

fn installation_id() -> Option<String> {
    let dir = crate::remote::auth::canonical_identity_dir().ok()?;
    crate::remote::auth::load_or_generate_machine_identity(&dir)
        .ok()
        .map(|identity| identity.machine_id)
}

fn transport_code(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "TIMEOUT".into()
    } else {
        "SERVICE_UNAVAILABLE".into()
    }
}

impl PairedHostService {
    pub(crate) async fn account_machine_already_usable(
        &self,
        machine: &AccountMachine,
        paired: &std::collections::BTreeMap<String, String>,
    ) -> bool {
        let current = machine.epoch();
        if current.is_some() && paired.get(&machine.machine_id) == current.as_ref() {
            self.seed_account_platform(machine).await;
            return true;
        }
        false
    }

    pub(crate) async fn seed_account_platform(&self, machine: &AccountMachine) {
        let Some(platform) = machine.parsed_platform() else {
            return;
        };
        match self.list().await {
            Ok(hosts) => {
                if let Some(host) = hosts
                    .into_iter()
                    .find(|host| host.machine_id == machine.machine_id)
                {
                    self.seed_platform_if_absent(host.host_id, host.generation, platform)
                        .await;
                }
            }
            Err(error) => {
                tracing::debug!(code = %error.code, "account platform seed inventory unavailable")
            }
        }
    }

    /// Idempotent: an already-usable host costs one inventory read and no network call.
    pub async fn reconcile_account_machines(&self) -> ReconcileReport {
        let mut report = ReconcileReport::default();
        let Some(credential) = crate::ipc::run_blocking(|| Ok(Credential::read()))
            .await
            .ok()
            .flatten()
        else {
            report.blocked = Some("NOT_SIGNED_IN".into());
            return report;
        };
        let mut list = match self.account_machines(&credential).await {
            Ok(list) => list,
            Err(code) => {
                report.blocked = Some(code);
                return report;
            }
        };
        let paired = match self.paired_machine_epochs().await {
            Ok(epochs) => epochs,
            Err(_) => {
                report.blocked = Some("INVENTORY_UNAVAILABLE".into());
                return report;
            }
        };
        let local = crate::ipc::run_blocking(|| Ok(installation_id()))
            .await
            .ok()
            .flatten();
        let mut report = self
            .reconcile_machine_batch(&credential, list.machines, &paired, local.as_deref())
            .await;
        // From here the pass pairs or self-heals; the prune must not have run yet, because a
        // forget may still be needed for a host the pairing pass itself dropped from the list.
        if list.authoritative {
            let listed = list.listed.take().unwrap_or_default();
            let forgotten = self
                .forget_unlisted_account_hosts(&credential, &listed, local.as_deref())
                .await;
            report.forgotten.extend(forgotten);
            self.heal_own_enrollment(&credential, &listed, local.as_deref(), &mut report)
                .await;
        } else {
            tracing::debug!("account machine list was not an authoritative array; prune skipped");
        }
        report
    }

    /// Forgets every account-sourced inventory row of this account's origins whose machine the
    /// account no longer lists. Only an authoritative list reaches this: a failed, blocked or
    /// malformed answer proves nothing, and forgetting then would drop healthy pairings.
    async fn forget_unlisted_account_hosts(
        &self,
        credential: &Credential,
        listed: &[AccountMachine],
        local: Option<&str>,
    ) -> Vec<String> {
        let mut forgotten = Vec::new();
        let hosts = match self.account_sourced_hosts().await {
            Ok(hosts) => hosts,
            Err(error) => {
                tracing::debug!(code = %error.code, "account prune inventory unavailable");
                return forgotten;
            }
        };
        // A row is forgettable only for an origin this account can speak for: the credential's
        // own, and every origin the listed machines still enroll through. Another relay's rows
        // are never pruned here, and a previous account's rows return on signing back in.
        let mut origins: HashSet<String> = HashSet::new();
        if let Some(origin) = normalize_relay_origin(&credential.origin) {
            origins.insert(origin);
        }
        for machine in listed {
            if let Some(origin) = machine
                .relay_origin
                .as_deref()
                .and_then(normalize_relay_origin)
            {
                origins.insert(origin);
            }
        }
        if origins.is_empty() {
            return forgotten;
        }
        let listed_ids: HashSet<&str> = listed
            .iter()
            .map(|machine| machine.machine_id.as_str())
            .collect();
        for host in hosts {
            if listed_ids.contains(host.machine_id.as_str()) {
                continue;
            }
            if Some(host.machine_id.as_str()) == local {
                continue;
            }
            if self.reconcile_state.is_claimed(&host.machine_id).await {
                continue;
            }
            let Some(origin) = normalize_relay_origin(&host.relay_origin) else {
                continue;
            };
            if !origins.contains(&origin) {
                continue;
            }
            match self.forget(host.host_id.clone(), host.generation).await {
                Ok(()) => forgotten.push(host.host_id),
                // A concurrent re-pair bumped the generation between the snapshot and the
                // forget: the newer pairing wins and the row stays.
                Err(error) if error.code == "PAIRED_HOST_STALE_GENERATION" => {}
                Err(error) => {
                    tracing::debug!(
                        code = %error.code,
                        host_id = %host.host_id,
                        "account prune forget failed"
                    )
                }
            }
        }
        forgotten
    }

    /// Re-enrolls this machine when the account lost its record while it is still signed in:
    /// removed from the account (record absent), its identity regenerated under it (same record
    /// id and epoch, another machine id), or taken over by another install (a higher epoch).
    /// A takeover victim re-enrolls without a device key, so two installs sharing one device key
    /// never keep taking the record from each other; the victim becomes its own record.
    async fn heal_own_enrollment(
        &self,
        credential: &Credential,
        listed: &[AccountMachine],
        local: Option<&str>,
        report: &mut ReconcileReport,
    ) {
        let Some(local) = local else { return };
        if listed.iter().any(|machine| machine.machine_id == local) {
            return;
        }
        if self.reconcile_state.is_parked(local).await {
            return;
        }
        let record =
            crate::ipc::run_blocking(
                || Ok(crate::account::enroll_client::load_enrollment_record()),
            )
            .await
            .ok()
            .flatten();
        let Some(record) = record
            .filter(|record| record.account_origin.trim_end_matches('/') == credential.origin)
        else {
            // No local enrollment: signing in owns enrollment, through `ensure_enrollment`.
            return;
        };
        // The claim is held across the mint, the enroll and every error path: a periodic pass
        // or a sign-in that started now would enroll this machine twice otherwise.
        let Some(_claim) = self.reconcile_state.claim(local).await else {
            return;
        };
        let policy = match listed.iter().find(|machine| {
            machine.machine_record_id.as_deref() == Some(record.machine_record_id.as_str())
        }) {
            // Our own record id at our own epoch under another machine id: this install's
            // identity was regenerated, so the device key takes its offline record back.
            Some(machine)
                if machine.epoch().as_deref() == Some(record.enrollment_epoch.as_str()) =>
            {
                crate::account::enroll_client::DeviceKeyPolicy::Compute
            }
            // Absent (revoked) or taken over at a higher epoch: rejoin without a key.
            _ => crate::account::enroll_client::DeviceKeyPolicy::Omit,
        };
        match self.reenroll_after_loss(credential, policy).await {
            Ok(()) => {}
            Err((code, status)) => {
                if enroll_code_class(&code, status) == Class::Terminal {
                    self.reconcile_state.park(local).await;
                }
                report.skipped.push(ReconcileSkip {
                    machine_id: local.to_owned(),
                    code,
                });
            }
        }
    }

    /// The enroll half of [`Self::heal_own_enrollment`]: mints a code and enrolls under
    /// `policy`. The local enrollment record is never deleted first - `enroll_machine_named`
    /// writes the new record only after the account answered, so a failed heal keeps the file.
    async fn reenroll_after_loss(
        &self,
        credential: &Credential,
        policy: crate::account::enroll_client::DeviceKeyPolicy,
    ) -> Result<(), (String, u16)> {
        let code = self
            .mint_enrollment_code(&credential.origin, &credential.token)
            .await
            .map_err(|code| (code, 0))?;
        let origin = credential.origin.clone();
        let enrolled = crate::ipc::run_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            Ok(handle
                .block_on(crate::account::enroll_client::enroll_machine_named(
                    &origin, &code, None, policy,
                ))
                .map(|_| ())
                .map_err(|error| (error.code, error.status)))
        })
        .await;
        match enrolled {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(("ENROLLMENT_UNAVAILABLE".to_owned(), 0)),
        }
    }

    async fn reconcile_machine_batch(
        &self,
        credential: &Credential,
        machines: Vec<AccountMachine>,
        paired: &std::collections::BTreeMap<String, String>,
        local: Option<&str>,
    ) -> ReconcileReport {
        let mut report = ReconcileReport::default();
        let outcomes = stream::iter(machines).map(|machine| {
            async move {
                let mut report = ReconcileReport::default();
                if Some(machine.machine_id.as_str()) == local {
                    return report;
                }
                if self.reconcile_state.is_parked(&machine.machine_id).await {
                    return report;
                }
                // A matching epoch only proves the host did not re-enroll. A host that refused this
                // client's attach key dropped the binding without changing its epoch, so it is
                // re-paired even though the inventory row still looks current.
                let key_refused = super::attach::attach_key_refused(&machine.machine_id);
                if !key_refused && self.account_machine_already_usable(&machine, paired).await {
                    report.already_usable.push(machine.machine_id);
                    return report;
                }
                let Some(claim) = self.reconcile_state.claim(&machine.machine_id).await else {
                    // Another pass is pairing this machine right now.
                    return report;
                };
                let result = self.redeem_machine(credential, &machine).await;
                drop(claim);
                match result {
                    Ok(host_id) => {
                        super::attach::clear_attach_key_refused(&machine.machine_id);
                        self.seed_account_platform(&machine).await;
                        report.paired.push(host_id);
                    }
                    Err(code) => {
                        if classify(&code) == Class::Terminal {
                            self.reconcile_state.park(&machine.machine_id).await;
                        }
                        report.skipped.push(ReconcileSkip {
                            machine_id: machine.machine_id,
                            code,
                        });
                    }
                }
                report
            }
        });
        let outcomes = outcomes.buffered(RECONCILE_CONCURRENCY);
        tokio::pin!(outcomes);
        while let Some(outcome) = outcomes.next().await {
            report.paired.extend(outcome.paired);
            report.already_usable.extend(outcome.already_usable);
            report.skipped.extend(outcome.skipped);
        }
        report
    }

    /// Signing in *is* the registration: this writes the daemon's own account session, enrolls
    /// this machine silently when the account has no record for it yet, then pairs every machine
    /// of the account. Signing out passes `None` and only forgets the credential.
    pub async fn adopt_account_session(
        &self,
        origin: String,
        session_token: Option<String>,
    ) -> ReconcileReport {
        let origin = origin.trim_end_matches('/').to_owned();
        match session_token {
            Some(token) if !token.trim().is_empty() => {
                let saved = {
                    let origin = origin.clone();
                    let token = token.trim().to_owned();
                    crate::ipc::run_blocking(move || {
                        crate::account::enroll_client::save_account_session(&origin, &token)
                            .map_err(|error| {
                                crate::ipc::error::IpcError::internal(format!(
                                    "account session was not saved: {error}"
                                ))
                            })
                    })
                    .await
                };
                if let Err(error) = saved {
                    tracing::warn!(%error, "the account session was not saved for the daemon");
                    return ReconcileReport {
                        blocked: Some("SESSION_NOT_SAVED".into()),
                        ..ReconcileReport::default()
                    };
                }
                if let Err(code) = self.ensure_enrollment(&origin, token.trim()).await {
                    tracing::warn!(%code, "silent enrollment of this machine did not complete");
                    return ReconcileReport {
                        blocked: Some(code),
                        ..ReconcileReport::default()
                    };
                }
            }
            _ => {
                let cleared = crate::ipc::run_blocking(|| {
                    crate::account::enroll_client::clear_account_session().map_err(|error| {
                        crate::ipc::error::IpcError::internal(format!(
                            "account session was not cleared: {error}"
                        ))
                    })
                })
                .await;
                if let Err(error) = cleared {
                    tracing::warn!(%error, "the account session was not cleared");
                }
                return ReconcileReport {
                    blocked: Some("NOT_SIGNED_IN".into()),
                    ..ReconcileReport::default()
                };
            }
        }
        self.reconcile_account_machines().await
    }

    /// Enrolls this machine into `origin` when the account does not already hold a record for
    /// it. The enrollment code is minted from the signed-in session, so the user never sees
    /// one. The same claim the periodic reconcile holds guards it, so a sign-in and a pass can
    /// never enroll this machine concurrently.
    async fn ensure_enrollment(&self, origin: &str, token: &str) -> Result<(), String> {
        if crate::ipc::run_blocking(|| Ok(crate::account::enroll_client::load_enrollment_record()))
            .await
            .ok()
            .flatten()
            .is_some_and(|record| record.account_origin.trim_end_matches('/') == origin)
        {
            return Ok(());
        }
        let Some(local) = crate::ipc::run_blocking(|| Ok(installation_id()))
            .await
            .ok()
            .flatten()
        else {
            return Err("IDENTITY_UNAVAILABLE".to_owned());
        };
        let Some(_claim) = self.reconcile_state.claim(&local).await else {
            return Err("ENROLLMENT_IN_FLIGHT".to_owned());
        };
        // Re-check under the claim: the pass that held it a moment ago may have enrolled us.
        if crate::ipc::run_blocking(|| Ok(crate::account::enroll_client::load_enrollment_record()))
            .await
            .ok()
            .flatten()
            .is_some_and(|record| record.account_origin.trim_end_matches('/') == origin)
        {
            return Ok(());
        }
        let code = self.mint_enrollment_code(origin, token).await?;
        let origin_owned = origin.to_owned();
        let enrolled = crate::ipc::run_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            Ok(handle
                .block_on(crate::account::enroll_client::enroll_machine(
                    &origin_owned,
                    &code,
                ))
                .map(|_| ())
                .map_err(|error| error.code))
        })
        .await;
        match enrolled {
            Ok(Ok(())) => Ok(()),
            Ok(Err(code)) => Err(code),
            Err(_) => Err("ENROLLMENT_UNAVAILABLE".to_owned()),
        }
    }

    async fn mint_enrollment_code(&self, origin: &str, token: &str) -> Result<String, String> {
        let response = self
            .http
            .post(format!("{origin}/api/account/v1/enrollment-codes"))
            .bearer_auth(token)
            .send()
            .await
            .map_err(|error| transport_code(&error))?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                401 | 403 => "UNAUTHORIZED",
                status if status >= 500 => "SERVICE_UNAVAILABLE",
                _ => "ENROLLMENT_CODE_REFUSED",
            }
            .into());
        }
        let body: serde_json::Value = response.json().await.map_err(|_| "BAD_RESPONSE")?;
        body.get("code")
            .and_then(serde_json::Value::as_str)
            .filter(|code| !code.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "BAD_RESPONSE".to_owned())
    }

    async fn account_machines(&self, credential: &Credential) -> Result<MachineList, String> {
        let response = self
            .http
            .get(format!("{}/api/account/v1/machines", credential.origin))
            .bearer_auth(&credential.token)
            .send()
            .await
            .map_err(|error| transport_code(&error))?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                401 | 403 => "UNAUTHORIZED",
                status if status >= 500 => "SERVICE_UNAVAILABLE",
                _ => "ACCOUNT_REFUSED",
            }
            .into());
        }
        let body: serde_json::Value = response.json().await.map_err(|_| "BAD_RESPONSE")?;
        Ok(machine_list_of(&body))
    }

    async fn redeem_machine(
        &self,
        credential: &Credential,
        machine: &AccountMachine,
    ) -> Result<String, String> {
        use crate::remote::account_protocol::AccountGrantScope;
        let Some(record_id) = machine
            .machine_record_id
            .as_deref()
            .filter(|id| !id.is_empty())
        else {
            return Err("MACHINE_RECORD_MISSING".into());
        };
        let Some(epoch) = machine.epoch() else {
            return Err("ENROLLMENT_EPOCH_MISSING".into());
        };
        let key = crate::ipc::run_blocking(|| Ok(attach_public_key()))
            .await
            .ok()
            .flatten()
            .ok_or("ATTACH_IDENTITY_UNAVAILABLE")?;
        let installation = crate::ipc::run_blocking(|| Ok(installation_id()))
            .await
            .ok()
            .flatten()
            .ok_or("IDENTITY_UNAVAILABLE")?;
        let label = machine
            .display_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| machine.machine_id.clone());
        let request = crate::remote::account_protocol::AccountGrantRequest {
            machine_record_id: record_id.to_owned(),
            enrollment_epoch: epoch.clone(),
            device_label: label.clone(),
            installation_id: installation,
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: key,
            // Omitted on purpose: the same-machine proof would additionally open the peer
            // routes, which a plain machine-scope pairing must not reach.
            requester_machine: None,
        };
        let response = self
            .http
            .post(format!(
                "{}/api/account/v1/machines/{record_id}/grants",
                credential.origin
            ))
            .bearer_auth(&credential.token)
            .json(&request)
            .send()
            .await
            .map_err(|error| transport_code(&error))?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                401 | 403 => "UNAUTHORIZED",
                404 => "MACHINE_NOT_FOUND",
                409 => "ENROLLMENT_EPOCH_STALE",
                429 => "RATE_LIMITED",
                status if status >= 500 => "SERVICE_UNAVAILABLE",
                _ => "GRANT_REFUSED",
            }
            .into());
        }
        let grant: crate::remote::account_protocol::AccountGrantResponse =
            response.json().await.map_err(|_| "BAD_RESPONSE")?;
        let host = self
            .redeem_grant(RedeemGrantRequest {
                relay_origin: grant.relay_origin,
                machine_id: grant.machine_id,
                display_label: label,
                pairing_token: Secret(grant.pairing_token),
                machine_attach_public_key: grant.machine_attach_public_key,
                enrollment_epoch: epoch,
                account_session_token: Secret(credential.token.clone()),
            })
            .await
            .map_err(|error| error.code)?;
        Ok(host.host_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn machine_batch_preserves_report_order_and_skip_semantics() {
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open(directory.path().to_owned());
        let credential = Credential {
            origin: String::new(),
            token: String::new(),
        };
        let machines = machines_of(&serde_json::json!([
            { "machineId": "local" },
            { "machineId": "parked" },
            { "machineId": "usable-a", "enrollmentEpoch": 1 },
            { "machineId": "missing-a" },
            { "machineId": "busy" },
            { "machineId": "missing-b" },
            { "machineId": "usable-b", "enrollmentEpoch": 2 },
            { "machineId": "missing-c" }
        ]));
        let paired = std::collections::BTreeMap::from([
            ("usable-a".to_owned(), "1".to_owned()),
            ("usable-b".to_owned(), "2".to_owned()),
        ]);
        service.reconcile_state.park("parked").await;
        let _busy = service.reconcile_state.claim("busy").await.unwrap();

        let report = service
            .reconcile_machine_batch(&credential, machines, &paired, Some("local"))
            .await;

        assert_eq!(
            report,
            ReconcileReport {
                already_usable: vec!["usable-a".into(), "usable-b".into()],
                skipped: ["missing-a", "missing-b", "missing-c"]
                    .into_iter()
                    .map(|machine_id| ReconcileSkip {
                        machine_id: machine_id.to_owned(),
                        code: "MACHINE_RECORD_MISSING".into(),
                    })
                    .collect(),
                ..ReconcileReport::default()
            }
        );
        for machine_id in ["missing-a", "missing-b", "missing-c"] {
            assert!(service.reconcile_state.is_parked(machine_id).await);
        }
    }

    #[test]
    fn report_wire_shape_matches_the_ui_mirror() {
        let report = ReconcileReport {
            paired: vec!["host-a".into()],
            already_usable: vec!["host-b".into()],
            skipped: vec![ReconcileSkip {
                machine_id: "m3".into(),
                code: "MACHINE_RECORD_MISSING".into(),
            }],
            blocked: Some("SESSION_NOT_SAVED".into()),
            forgotten: vec!["host-c".into()],
        };
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "paired": ["host-a"],
                "alreadyUsable": ["host-b"],
                "skipped": [{ "machineId": "m3", "code": "MACHINE_RECORD_MISSING" }],
                "blocked": "SESSION_NOT_SAVED",
                "forgotten": ["host-c"],
            })
        );
        // The daemon always sends all five keys, so the renderer never has to guard for absence.
        assert_eq!(
            serde_json::to_value(ReconcileReport::default()).unwrap(),
            serde_json::json!({ "paired": [], "alreadyUsable": [], "skipped": [], "blocked": null, "forgotten": [] })
        );
        assert_eq!(
            serde_json::from_value::<ReconcileReport>(serde_json::to_value(&report).unwrap())
                .unwrap(),
            report
        );
    }

    #[test]
    fn epoch_reads_numeric_and_text_forms_identically() {
        let numeric: AccountMachine = serde_json::from_value(serde_json::json!({
            "machineId": "m1",
            "enrollmentEpoch": 7,
        }))
        .expect("numeric epoch");
        let text: AccountMachine = serde_json::from_value(serde_json::json!({
            "machineId": "m1",
            "enrollmentEpoch": "7",
        }))
        .expect("text epoch");
        assert_eq!(numeric.epoch().as_deref(), Some("7"));
        assert_eq!(numeric.epoch(), text.epoch());
    }

    #[test]
    fn epoch_absent_or_empty_is_none() {
        let absent: AccountMachine =
            serde_json::from_value(serde_json::json!({ "machineId": "m1" })).expect("absent");
        let empty: AccountMachine = serde_json::from_value(serde_json::json!({
            "machineId": "m1",
            "enrollmentEpoch": "",
        }))
        .expect("empty");
        assert_eq!(absent.epoch(), None);
        assert_eq!(empty.epoch(), None);
    }

    #[test]
    fn machines_of_keeps_well_formed_rows_and_drops_the_rest() {
        let body = serde_json::json!([
            { "machineId": "a", "displayName": "Alpha", "machineRecordId": "rec-a", "enrollmentEpoch": 1 },
            { "displayName": "no id" },
            "not an object",
        ]);
        let machines = machines_of(&body);
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].machine_id, "a");
        assert_eq!(machines[0].display_name.as_deref(), Some("Alpha"));
    }

    #[test]
    fn machines_of_treats_a_non_array_body_as_empty_and_not_authoritative() {
        assert!(machines_of(&serde_json::json!({ "machines": [] })).is_empty());
        assert!(!machine_list_of(&serde_json::json!({ "machines": [] })).authoritative);
    }

    #[test]
    fn transient_codes_are_retried_and_unknown_codes_park_the_machine() {
        for code in [
            "RATE_LIMITED",
            "SERVICE_UNAVAILABLE",
            "TIMEOUT",
            "HOST_UNAVAILABLE",
            "UNAUTHORIZED",
            "ENROLLMENT_EPOCH_STALE",
            "MACHINE_NOT_FOUND",
        ] {
            assert!(matches!(classify(code), Class::Retryable), "{code}");
        }
        assert!(matches!(
            classify("MACHINE_RECORD_MISSING"),
            Class::Terminal
        ));
        assert!(matches!(classify("ACCOUNT_REFUSED"), Class::Terminal));
    }

    #[tokio::test]
    async fn a_second_pass_cannot_claim_a_machine_already_in_flight() {
        let state = ReconcileState::default();
        let claim = state.claim("m1").await.expect("first claim");
        assert!(state.claim("m1").await.is_none());
        // A different machine is independent of the first.
        assert!(state.claim("m2").await.is_some());
        drop(claim);
    }

    #[tokio::test]
    async fn dropping_a_claim_releases_the_machine() {
        let state = ReconcileState::default();
        let claim = state.claim("m1").await.expect("first claim");
        drop(claim);
        // The release is scheduled on a spawned task because Drop cannot await, so yield until
        // the pool has run it instead of assuming a fixed delay.
        for _ in 0..64 {
            if state.claim("m1").await.is_some() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("claim was never released");
    }

    // ---- prune and self-heal ---------------------------------------------------------------

    fn pairing(origin: &str, machine_id: &str) -> crate::paired_host::inventory::Pairing {
        crate::paired_host::inventory::Pairing {
            relay_origin: origin.to_owned(),
            machine_id: machine_id.to_owned(),
            display_label: machine_id.to_owned(),
            grant_scope: crate::paired_host::inventory::GrantScope::Machine,
            device_token: format!("token-{machine_id}"),
        }
    }

    async fn attach(service: &PairedHostService, host_id: &str) {
        let host = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .find(|host| host.host_id == host_id)
            .expect("host");
        service
            .test_set_attach(host.host_id, host.generation)
            .await
            .expect("attach");
    }

    async fn pair_attached(service: &PairedHostService, origin: &str, machine_id: &str) -> String {
        let host = service
            .pair(pairing(origin, machine_id))
            .await
            .expect("pair");
        attach(service, &host.host_id).await;
        host.host_id
    }

    fn machine(machine_id: &str, relay_origin: &str, record: &str, epoch: u64) -> AccountMachine {
        serde_json::from_value(serde_json::json!({
            "machineId": machine_id,
            "relayOrigin": relay_origin,
            "machineRecordId": record,
            "enrollmentEpoch": epoch,
        }))
        .expect("machine")
    }

    fn credential(origin: &str) -> Credential {
        Credential {
            origin: origin.to_owned(),
            token: "session".to_owned(),
        }
    }

    /// The account lists [A]; the inventory holds A (attach, same origin), B (attach, same
    /// origin), C (no attach, same origin) and D (attach, another origin). Only B goes.
    #[tokio::test]
    async fn the_prune_forgets_only_unlisted_account_rows_of_this_account() {
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open_test_loopback(directory.path().to_owned());
        let origin = "http://127.0.0.1:9";
        let host_a = pair_attached(&service, origin, "machine-a").await;
        let host_b = pair_attached(&service, origin, "machine-b").await;
        let host_c = service
            .pair(pairing(origin, "machine-c"))
            .await
            .expect("pair c")
            .host_id;
        let host_d = pair_attached(&service, "http://127.0.0.1:10", "machine-d").await;

        let listed = vec![machine("machine-a", origin, "record-a", 1)];
        let forgotten = service
            .forget_unlisted_account_hosts(&credential(origin), &listed, None)
            .await;

        assert_eq!(forgotten, vec![host_b.clone()]);
        let remaining: Vec<String> = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .map(|host| host.host_id)
            .collect();
        assert_eq!(remaining, vec![host_a, host_c, host_d]);
        // A stale generation from before a concurrent re-pair is a benign skip, not an error:
        // the forget above used the snapshot's generation and only B lost it.
    }

    /// A machine still being paired by another pass is never forgotten underneath it, and the
    /// local installation is never forgotten even when the account dropped it from the list
    /// (self-heal, not the prune, owns that case).
    #[tokio::test]
    async fn the_prune_never_forgets_a_claimed_or_the_local_machine() {
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open_test_loopback(directory.path().to_owned());
        let origin = "http://127.0.0.1:9";
        let busy = pair_attached(&service, origin, "machine-busy").await;
        let local = pair_attached(&service, origin, "machine-local").await;
        let _claim = service.reconcile_state.claim("machine-busy").await.unwrap();

        let forgotten = service
            .forget_unlisted_account_hosts(&credential(origin), &[], Some("machine-local"))
            .await;

        assert!(forgotten.is_empty());
        let remaining: Vec<String> = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .map(|host| host.host_id)
            .collect();
        assert_eq!(remaining, vec![busy, local]);
    }

    /// A forget that loses the generation race is skipped without an error; the row the
    /// concurrent re-pair wrote stays.
    #[tokio::test]
    async fn a_stale_generation_during_forget_is_a_benign_skip() {
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open_test_loopback(directory.path().to_owned());
        let origin = "http://127.0.0.1:9";
        let host = pair_attached(&service, origin, "machine-a").await;
        let snapshot = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .find(|row| row.host_id == host)
            .expect("row");
        // A concurrent re-pair bumps the generation after the snapshot.
        service
            .pair(pairing(origin, "machine-a"))
            .await
            .expect("re-pair");

        let outcome = service.forget(host.clone(), snapshot.generation).await;
        assert_eq!(
            outcome.expect_err("the stale generation is refused").code,
            "PAIRED_HOST_STALE_GENERATION"
        );
        assert!(service
            .list()
            .await
            .expect("list")
            .into_iter()
            .any(|row| row.host_id == host));
    }

    /// The policy for self-heal: the listed record decides. The same record id at the same
    /// epoch under another machine id means this install's identity was regenerated, so the
    /// device key takes its offline record back; an absent or higher-epoch record means the
    /// machine rejoins keyless so two installs never bounce the record between them.
    #[test]
    fn the_self_heal_policy_follows_the_listed_record() {
        use crate::account::enroll_client::DeviceKeyPolicy;
        let policy =
            |listed: &[AccountMachine],
             record: &crate::account::enroll_client::AccountEnrollmentRecord| {
                match listed.iter().find(|machine| {
                    machine.machine_record_id.as_deref() == Some(record.machine_record_id.as_str())
                }) {
                    Some(machine)
                        if machine.epoch().as_deref() == Some(record.enrollment_epoch.as_str()) =>
                    {
                        DeviceKeyPolicy::Compute
                    }
                    _ => DeviceKeyPolicy::Omit,
                }
            };
        let local = crate::account::enroll_client::AccountEnrollmentRecord {
            account_id: "account".into(),
            machine_record_id: "record-1".into(),
            account_origin: "https://account.example".into(),
            relay_origin: "https://account.example".into(),
            enrollment_epoch: "3".into(),
            enrolled_at: 1,
        };
        // Revoked: the record is absent from the list.
        assert_eq!(policy(&[], &local), DeviceKeyPolicy::Omit);
        // Taken over at a higher epoch.
        let taken = vec![machine(
            "other-install",
            "https://account.example",
            "record-1",
            4,
        )];
        assert_eq!(policy(&taken, &local), DeviceKeyPolicy::Omit);
        // Identity regenerated: our record id and epoch, another machine id.
        let regenerated = vec![machine(
            "other-machine",
            "https://account.example",
            "record-1",
            3,
        )];
        assert_eq!(policy(&regenerated, &local), DeviceKeyPolicy::Compute);
    }

    /// A self-heal failure parks the machine only when the error is terminal: an outage or a
    /// throttle (429/5xx, an unreachable account) is retryable, or one bad pass would stop the
    /// removed machine from ever rejoining.
    #[test]
    fn self_heal_errors_park_only_on_terminal_codes() {
        assert!(matches!(
            enroll_code_class("ACCOUNT_MACHINE_CLAIMED", 409),
            Class::Terminal
        ));
        assert!(matches!(
            enroll_code_class("ACCOUNT_UNREACHABLE", 0),
            Class::Retryable
        ));
        assert!(matches!(
            enroll_code_class("ACCOUNT_HTTP_429", 429),
            Class::Retryable
        ));
        assert!(matches!(
            enroll_code_class("ACCOUNT_HTTP_503", 503),
            Class::Retryable
        ));
        assert!(matches!(
            enroll_code_class("ENROLLMENT_CODE_REFUSED", 0),
            Class::Retryable
        ));
        assert!(matches!(
            enroll_code_class("ACCOUNT_BAD_RESPONSE", 0),
            Class::Terminal
        ));
    }

    /// The list is authoritative only as a JSON array; a 200 with any other body must not prune.
    #[test]
    fn a_non_array_list_body_is_not_authoritative() {
        let authoritative = machine_list_of(&serde_json::json!([
            { "machineId": "a", "relayOrigin": "https://relay.example" }
        ]));
        assert!(authoritative.authoritative);
        assert_eq!(authoritative.listed.as_ref().map(Vec::len), Some(1));
        assert!(!machine_list_of(&serde_json::json!({ "machines": [] })).authoritative);
        assert!(!machine_list_of(&serde_json::json!(null)).authoritative);
    }

    /// Origins compare canonicalized: a trailing slash or an uppercased host cannot hide a row
    /// from its account, or another relay's row inside this account's prune.
    #[test]
    fn relay_origins_normalize_before_comparison() {
        assert_eq!(
            normalize_relay_origin("https://Relay.Example/"),
            Some("https://relay.example".to_owned())
        );
        assert_eq!(
            normalize_relay_origin("https://relay.example:8443/"),
            Some("https://relay.example:8443".to_owned())
        );
        assert_eq!(normalize_relay_origin("not a url"), None);
    }
}
