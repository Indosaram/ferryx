//! Pairs every machine of the signed-in account with no registration or Connect step.
//!
//! Signing in *is* the connection. This lives in the daemon, not a UI hook, because the daemon
//! already owns the account credential, the generation-fenced inventory, and single-process
//! serialization; a hook would make a second owner and would redeem twice with two windows open.
//!
//! Nothing here polls or sleeps: a retryable failure waits for the next observed event, and a
//! terminal one parks that machine until the next sign-in or daemon restart.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::inventory::HostView;
use super::service::{PairedHostService, RedeemGrantRequest, Secret, ServiceError};
pub use ferryx_daemon_client::paired_host::account_reconcile::{ReconcileReport, ReconcileSkip};
use ferryx_remote_core::home_relay::HomeRelay;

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
    /// Whether the signed-in account owns this machine. A team admin's list also carries its
    /// teammates' machines, which grants refuse, so those (`false`) are never paired. Absent from
    /// an account service that predates the field, where every listed machine is tried.
    #[serde(default)]
    pub owned_by_caller: Option<bool>,
    /// The published home as sent; [`AccountMachine::home_relay`] checks it. A pair that does not
    /// decode is no route and never drops the machine from the list.
    #[serde(flatten)]
    pub home: Option<HomeRelay>,
}

impl AccountMachine {
    /// The machine's home relay, once its origin passed the check against the enrolled relay.
    pub fn home_relay(&self) -> Option<HomeRelay> {
        let relay_origin = self.relay_origin.as_deref()?;
        ferryx_remote_core::relay_url::check_home_relay(relay_origin, self.home.as_ref()?)
            .inspect_err(|refusal| {
                tracing::warn!(machine_id = %self.machine_id, "ignored a listed home relay: {refusal}");
            })
            .ok()
    }

    pub fn parsed_platform(
        &self,
    ) -> Option<ferryx_daemon_client::remote::machine_protocol::Platform> {
        use ferryx_daemon_client::remote::machine_protocol::Platform;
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

#[cfg(test)]
fn machines_of(body: &serde_json::Value) -> Vec<AccountMachine> {
    machine_list_of(body).machines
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
        // A suspended account (402) recovers when the owner pays, which the daemon never
        // observes, so the machine is asked again on the next periodic pass instead of parked.
        "REMOTE_SUSPENDED" => Class::Retryable,
        // The account signed out under the pass; nothing is known about the machine itself.
        "ACCOUNT_SESSION_ENDED" => Class::Retryable,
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
    /// Counts the account sessions that ended in this daemon.
    ended_sessions: Arc<AtomicU64>,
}

/// The account session a pass works for. It ends when the account signs out or another session is
/// saved in its place, even while the pass still holds the old token.
#[derive(Clone, Default)]
pub(super) struct AccountSessionFence {
    ended_sessions: Arc<AtomicU64>,
    seen: u64,
    /// The session file and what it held when the work started. Another process
    /// (`ferryx-cli account login`) replaces it without this daemon counting an end.
    saved: Option<(
        std::path::PathBuf,
        ferryx_remote_core::enroll_client::StoredAccountSession,
    )>,
}

impl AccountSessionFence {
    /// Blocking: reads the session file.
    pub(super) fn is_current(&self) -> bool {
        use ferryx_remote_core::enroll_client::load_account_session_at;
        self.ended_sessions.load(Ordering::SeqCst) == self.seen
            && self.saved.as_ref().is_none_or(|(path, started)| {
                load_account_session_at(path).is_some_and(|saved| saved == *started)
            })
    }
}

impl ReconcileState {
    fn session_fence(&self) -> AccountSessionFence {
        AccountSessionFence {
            ended_sessions: Arc::clone(&self.ended_sessions),
            seen: self.ended_sessions.load(Ordering::SeqCst),
            saved: None,
        }
    }

    fn end_session(&self) {
        self.ended_sessions.fetch_add(1, Ordering::SeqCst);
    }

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

    /// Forgets every parked machine. A new sign-in may be another account or a changed plan, so a
    /// refusal recorded under the previous credential no longer decides anything.
    async fn unpark_all(&self) {
        self.parked.lock().await.clear();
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
        ferryx_foundation::task::spawn(async move {
            parked.lock().await.remove(&machine);
        });
    }
}

struct Credential {
    origin: String,
    token: String,
    session: AccountSessionFence,
}

impl Credential {
    fn read(session: AccountSessionFence) -> Option<Self> {
        Self::read_from(
            ferryx_remote_core::enroll_client::account_session_path()?,
            session,
        )
    }

    fn read_in(dir: &std::path::Path, session: AccountSessionFence) -> Option<Self> {
        let path = dir.join(ferryx_remote_core::enroll_client::ACCOUNT_SESSION_FILE);
        Self::read_from(path, session)
    }

    fn read_from(path: std::path::PathBuf, session: AccountSessionFence) -> Option<Self> {
        let stored = ferryx_remote_core::enroll_client::load_account_session_at(&path)?;
        let origin = stored.account_origin.trim_end_matches('/').to_owned();
        if origin.is_empty() || stored.session_token.trim().is_empty() {
            return None;
        }
        Some(Self {
            origin,
            token: stored.session_token.clone(),
            session: AccountSessionFence {
                saved: Some((path, stored)),
                ..session
            },
        })
    }
}

fn attach_public_key() -> Option<String> {
    crate::secure_http::client_attach_public_key().ok()
}

fn installation_id_in(dir: &std::path::Path) -> Option<String> {
    ferryx_remote_core::auth::load_or_generate_machine_identity(dir)
        .ok()
        .map(|identity| identity.machine_id)
}

fn installation_id() -> Option<String> {
    let dir = ferryx_remote_core::auth::canonical_identity_dir().ok()?;
    installation_id_in(&dir)
}

/// Local state directory and device-key reader used by a reconcile pass. Production reads the
/// canonical remote directory and the platform device key; tests inject a tempdir and a
/// deterministic key reader so concurrent tests never contend on process environment variables
/// or host container detection.
#[derive(Clone)]
struct ReconcileEnv {
    remote_dir: Option<std::path::PathBuf>,
    device_key_reader: fn(&str) -> Option<String>,
}

impl ReconcileEnv {
    fn production() -> Self {
        Self {
            remote_dir: None,
            device_key_reader: ferryx_remote_core::device_key::device_key,
        }
    }

    fn read_credential(&self, session: AccountSessionFence) -> Option<Credential> {
        match self.remote_dir.as_deref() {
            Some(dir) => Credential::read_in(dir, session),
            None => Credential::read(session),
        }
    }

    fn installation_id(&self) -> Option<String> {
        match self.remote_dir.as_deref() {
            Some(dir) => installation_id_in(dir),
            None => installation_id(),
        }
    }

    fn account_relays_path(&self) -> Option<std::path::PathBuf> {
        match self.remote_dir.as_deref() {
            Some(dir) => Some(dir.join(ACCOUNT_RELAYS_FILE)),
            None => ferryx_remote_core::enroll_client::account_session_path()
                .map(|session| session.with_file_name(ACCOUNT_RELAYS_FILE)),
        }
    }

    /// The relays the account at `origin` was seen to list machines on.
    fn account_relays(&self, origin: &str) -> std::collections::BTreeSet<String> {
        self.account_relays_path()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<AccountRelays>(&bytes).ok())
            .filter(|saved| saved.account_origin == origin)
            .map(|saved| saved.relay_origins)
            .unwrap_or_default()
    }

    fn attach_public_key(&self) -> Option<String> {
        match self.remote_dir.as_deref() {
            Some(dir) => {
                ferryx_remote_core::attach_client::load_or_generate_client_attach_identity(dir)
                    .ok()
                    .map(|identity| identity.public_key)
            }
            None => attach_public_key(),
        }
    }

    fn load_enrollment_record(
        &self,
    ) -> Option<ferryx_remote_core::enroll_client::AccountEnrollmentRecord> {
        match self.remote_dir.as_deref() {
            Some(dir) => ferryx_remote_core::enroll_client::load_enrollment_record_in(dir),
            None => ferryx_remote_core::enroll_client::load_enrollment_record(),
        }
    }
}

const ACCOUNT_RELAYS_FILE: &str = "account-relays.json";

/// Kept beside the account session: sign-out has no machine list to ask, and inventory rows only
/// name the relay they were paired through.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountRelays {
    account_origin: String,
    relay_origins: std::collections::BTreeSet<String>,
}

async fn remember_listed_relays(
    credential: &Credential,
    listed: &[AccountMachine],
    env: &ReconcileEnv,
) {
    let relays: Vec<String> = listed
        .iter()
        .filter_map(|machine| normalize_relay_origin(machine.relay_origin.as_deref()?))
        .collect();
    let (origin, env) = (credential.origin.clone(), env.clone());
    let saved = ferryx_foundation::blocking::run_blocking(move || {
        let mut known = env.account_relays(&origin);
        let before = known.len();
        known.extend(relays);
        let Some(path) = env.account_relays_path().filter(|_| known.len() > before) else {
            return Ok(());
        };
        let relays = AccountRelays {
            account_origin: origin,
            relay_origins: known,
        };
        ferryx_remote_core::auth::write_private_json(&path, &relays).map_err(|error| {
            ferryx_foundation::ipc_error::IpcError::internal(format!(
                "account relays were not saved: {error}"
            ))
        })
    })
    .await;
    if let Err(error) = saved {
        tracing::warn!(%error, "sign-out may keep hosts of a relay on another origin");
    }
}

/// Decides whether self-heal attaches a device key from the authoritative account listing and
/// the local enrollment record.
///
/// The same record id at the same epoch under another machine id means this install's identity
/// was regenerated, so `Compute` lets the device key take its own offline record back. Absent
/// (revoked) or present at a higher epoch (taken over by another install) yields `Omit`, so two
/// installs sharing a key never bounce one record between them.
fn self_heal_policy(
    listed: &[AccountMachine],
    record: &ferryx_remote_core::enroll_client::AccountEnrollmentRecord,
) -> ferryx_remote_core::enroll_client::DeviceKeyPolicy {
    match listed.iter().find(|machine| {
        machine.machine_record_id.as_deref() == Some(record.machine_record_id.as_str())
    }) {
        Some(machine) if machine.epoch().as_deref() == Some(record.enrollment_epoch.as_str()) => {
            ferryx_remote_core::enroll_client::DeviceKeyPolicy::Compute
        }
        _ => ferryx_remote_core::enroll_client::DeviceKeyPolicy::Omit,
    }
}

fn transport_code(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "TIMEOUT".into()
    } else {
        "SERVICE_UNAVAILABLE".into()
    }
}

impl PairedHostService {
    pub async fn account_machine_already_usable(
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

    pub async fn seed_account_platform(&self, machine: &AccountMachine) {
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

    /// [`PairedHostService::redeem_grant`] for a grant issued to the account session saved on this
    /// machine: nothing is stored once that session has ended or was replaced, also when that
    /// happened before the grant arrived here.
    pub async fn redeem_saved_session_grant(
        &self,
        request: RedeemGrantRequest,
    ) -> Result<HostView, ServiceError> {
        self.redeem_saved_session_grant_with(request, ReconcileEnv::production())
            .await
    }

    async fn redeem_saved_session_grant_with(
        &self,
        request: RedeemGrantRequest,
        env: ReconcileEnv,
    ) -> Result<HostView, ServiceError> {
        // Taken before the credential is read, as a reconcile pass does.
        let fence = self.reconcile_state.session_fence();
        let saved =
            ferryx_foundation::blocking::run_blocking(move || Ok(env.read_credential(fence)))
                .await
                .ok()
                .flatten();
        let token = request.account_session_token.0.trim();
        let Some(credential) = saved.filter(|saved| saved.token.trim() == token) else {
            return Err(ServiceError::account_session_ended());
        };
        self.redeem_account_grant(request, credential.session).await
    }

    /// Idempotent: an already-usable host costs one inventory read and no network call.
    pub async fn reconcile_account_machines(&self) -> ReconcileReport {
        self.reconcile_account_machines_with(ReconcileEnv::production())
            .await
    }

    /// A pass whose session was replaced under it starts over with the one saved now: the pass
    /// of the new sign-in leaves out the machines this one still had claimed.
    async fn reconcile_account_machines_with(&self, env: ReconcileEnv) -> ReconcileReport {
        let mut paired = Vec::new();
        loop {
            match self.reconcile_session(env.clone()).await {
                Ok(mut report) => {
                    report.paired.extend(paired);
                    return report;
                }
                Err(before) => paired.extend(before),
            }
        }
    }

    /// One pass for the session saved now; `Err` with the hosts it paired when that session ended
    /// before the account's list could be applied to this machine.
    async fn reconcile_session(&self, env: ReconcileEnv) -> Result<ReconcileReport, Vec<String>> {
        let mut report = ReconcileReport::default();
        let cred_env = env.clone();
        // Taken before the credential is read: a sign-out clears the credential first and ends
        // the session second, so a pass that still read the old one is fenced off.
        let session = self.reconcile_state.session_fence();
        let Some(credential) =
            ferryx_foundation::blocking::run_blocking(
                move || Ok(cred_env.read_credential(session)),
            )
            .await
            .ok()
            .flatten()
        else {
            report.blocked = Some("NOT_SIGNED_IN".into());
            return Ok(report);
        };
        let mut list = match self.account_machines(&credential).await {
            Ok(list) => list,
            Err(code) => {
                report.blocked = Some(code);
                return Ok(report);
            }
        };
        let paired = match self.paired_machine_epochs().await {
            Ok(epochs) => epochs,
            Err(_) => {
                report.blocked = Some("INVENTORY_UNAVAILABLE".into());
                return Ok(report);
            }
        };
        let id_env = env.clone();
        let local = ferryx_foundation::blocking::run_blocking(move || Ok(id_env.installation_id()))
            .await
            .ok()
            .flatten();
        if let Some(listed) = &list.listed {
            self.learn_listed_homes(&credential, listed).await;
            // Before the batch: a row it stores must be found again by a sign-out.
            remember_listed_relays(&credential, listed, &env).await;
        }
        let mut report = self
            .reconcile_machine_batch(&credential, list.machines, &paired, local.as_deref(), &env)
            .await;
        // The list of an ended session neither forgets rows nor enrolls this machine again.
        let session = credential.session.clone();
        let current = ferryx_foundation::blocking::run_blocking(move || Ok(session.is_current()));
        if !current.await.unwrap_or(false) {
            return Err(report.paired);
        }
        // From here the pass pairs or self-heals; the prune must not have run yet, because a
        // forget may still be needed for a host the pairing pass itself dropped from the list.
        if list.authoritative {
            let listed = list.listed.take().unwrap_or_default();
            let forgotten = self
                .forget_unlisted_account_hosts(&credential, &listed, local.as_deref())
                .await;
            report.forgotten.extend(forgotten);
            self.heal_own_enrollment(&credential, &listed, local.as_deref(), &env, &mut report)
                .await;
        } else {
            tracing::debug!("account machine list was not an authoritative array; prune skipped");
        }
        Ok(report)
    }

    /// Takes the home relay of every listed machine over into its inventory row. A machine that is
    /// listed without one is dialed on the canonical relay again.
    async fn learn_listed_homes(&self, credential: &Credential, listed: &[AccountMachine]) {
        let Ok(hosts) = self.list().await else {
            return;
        };
        let homes = hosts
            .into_iter()
            .filter_map(|host| {
                let origin = normalize_relay_origin(&host.relay_origin)?;
                let machine = listed.iter().find(|machine| {
                    let enrolled = machine
                        .relay_origin
                        .as_deref()
                        .unwrap_or(&credential.origin);
                    machine.machine_id == host.machine_id
                        && normalize_relay_origin(enrolled).as_ref() == Some(&origin)
                })?;
                Some((host.host_id, machine.home_relay()))
            })
            .collect();
        self.learn_homes(homes).await;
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
        let hosts = match self.account_sourced_hosts().await {
            Ok(hosts) => hosts,
            Err(error) => {
                tracing::debug!(code = %error.code, "account prune inventory unavailable");
                return Vec::new();
            }
        };
        self.forget_unlisted_snapshot(credential, listed, local, hosts)
            .await
    }

    /// Prunes a previously captured `account_sourced_hosts` snapshot against `listed`.
    async fn forget_unlisted_snapshot(
        &self,
        credential: &Credential,
        listed: &[AccountMachine],
        local: Option<&str>,
        hosts: Vec<super::inventory::HostView>,
    ) -> Vec<String> {
        // A row is forgettable only for an origin this account can speak for: the credential's
        // own, and every origin the listed machines still enroll through. Another relay's rows
        // are never pruned here, and a previous account's rows return on signing back in.
        let origins: HashSet<String> = listed
            .iter()
            .filter_map(|machine| machine.relay_origin.as_deref())
            .chain([credential.origin.as_str()])
            .filter_map(normalize_relay_origin)
            .collect();
        let listed_ids: HashSet<&str> = listed
            .iter()
            .map(|machine| machine.machine_id.as_str())
            .collect();
        let mut targets = Vec::new();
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
            if normalize_relay_origin(&host.relay_origin)
                .is_some_and(|origin| origins.contains(&origin))
            {
                targets.push((host.host_id, host.generation));
            }
        }
        self.forget_account_rows(targets).await
    }

    /// Forgets all `targets` in one atomic batch commit, returning the ids actually forgotten.
    async fn forget_account_rows(
        &self,
        targets: Vec<(String, ferryx_foundation::scoped_contracts::Epoch)>,
    ) -> Vec<String> {
        if targets.is_empty() {
            return Vec::new();
        }
        tracing::info!(hosts = ?targets, "forgetting paired hosts the account no longer covers");
        match self.forget_many(targets).await {
            Ok(forgotten) => forgotten,
            Err(error) => {
                tracing::debug!(code = %error.code, "account prune batch forget failed");
                Vec::new()
            }
        }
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
        env: &ReconcileEnv,
        report: &mut ReconcileReport,
    ) {
        let Some(local) = local else { return };
        if listed.iter().any(|machine| machine.machine_id == local) {
            return;
        }
        if self.reconcile_state.is_parked(local).await {
            return;
        }
        let record_env = env.clone();
        let record = ferryx_foundation::blocking::run_blocking(move || {
            Ok(record_env.load_enrollment_record())
        })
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
        let policy = self_heal_policy(listed, &record);
        match self.reenroll_after_loss(credential, policy, env).await {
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
        policy: ferryx_remote_core::enroll_client::DeviceKeyPolicy,
        env: &ReconcileEnv,
    ) -> Result<(), (String, u16)> {
        let code = self
            .mint_enrollment_code(&credential.origin, &credential.token)
            .await
            .map_err(|code| (code, 0))?;
        let origin = credential.origin.clone();
        let remote_dir = env.remote_dir.clone();
        let device_key_reader = env.device_key_reader;
        let enrolled = ferryx_foundation::blocking::run_blocking(move || {
            use ferryx_remote_core::enroll_client::{
                enroll_machine_named, enroll_machine_named_in,
            };
            let handle = tokio::runtime::Handle::current();
            let result = match remote_dir.as_deref() {
                Some(dir) => handle.block_on(enroll_machine_named_in(
                    dir,
                    &origin,
                    &code,
                    None,
                    policy,
                    device_key_reader,
                )),
                None => handle.block_on(enroll_machine_named(&origin, &code, None, policy)),
            };
            Ok(result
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
        env: &ReconcileEnv,
    ) -> ReconcileReport {
        let mut report = ReconcileReport::default();
        let outcomes = stream::iter(machines).map(|machine| {
            async move {
                let mut report = ReconcileReport::default();
                if Some(machine.machine_id.as_str()) == local {
                    return report;
                }
                // A teammate's machine is listed for a team admin to manage, but grants are
                // owner-only: asking would only earn a 404 on every pass.
                if machine.owned_by_caller == Some(false) {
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
                let result = self.redeem_machine(credential, &machine, env).await;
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
    /// of the account. Passing `None` clears the stored account session; when
    /// `forget_account_hosts` is `true` (explicit sign-out or origin switch), it also forgets
    /// account-sourced paired hosts for `origin` so their device tokens do not outlive sign-out.
    pub async fn adopt_account_session(
        &self,
        origin: String,
        session_token: Option<String>,
    ) -> ReconcileReport {
        self.adopt_account_session_with_options(origin, session_token, false)
            .await
    }

    pub async fn adopt_account_session_with_options(
        &self,
        origin: String,
        session_token: Option<String>,
        forget_account_hosts: bool,
    ) -> ReconcileReport {
        let origin = origin.trim_end_matches('/').to_owned();
        match session_token {
            Some(token) if !token.trim().is_empty() => {
                let saved = {
                    let origin = origin.clone();
                    let token = token.trim().to_owned();
                    ferryx_foundation::blocking::run_blocking(move || {
                        ferryx_remote_core::enroll_client::save_account_session(&origin, &token)
                            .map_err(|error| {
                                ferryx_foundation::ipc_error::IpcError::internal(format!(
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
                self.reconcile_state.unpark_all().await;
                if let Err(code) = self.ensure_enrollment(&origin, token.trim()).await {
                    tracing::warn!(%code, "silent enrollment of this machine did not complete");
                    return ReconcileReport {
                        blocked: Some(code),
                        ..ReconcileReport::default()
                    };
                }
            }
            _ => {
                let cleared = ferryx_foundation::blocking::run_blocking(|| {
                    ferryx_remote_core::enroll_client::clear_account_session().map_err(|error| {
                        ferryx_foundation::ipc_error::IpcError::internal(format!(
                            "account session was not cleared: {error}"
                        ))
                    })
                })
                .await;
                if let Err(error) = cleared {
                    tracing::warn!(%error, "the account session was not cleared");
                }
                self.reconcile_state.end_session();
                let forgotten = if forget_account_hosts {
                    self.forget_account_hosts_for_origin(&origin, &ReconcileEnv::production())
                        .await
                } else {
                    Vec::new()
                };
                return ReconcileReport {
                    blocked: Some("NOT_SIGNED_IN".into()),
                    forgotten,
                    ..ReconcileReport::default()
                };
            }
        }
        self.reconcile_account_machines().await
    }

    /// Forgets the account-sourced rows of the account at `origin`. Rows name the relay their
    /// machine enrolled through, which a self-hosted account serves on another origin than its
    /// own; this machine's enrollment record and the lists of earlier passes say which ones. The
    /// session has ended by now, so a pass still pairing one of them can no longer store it and
    /// its claim protects nothing.
    async fn forget_account_hosts_for_origin(
        &self,
        origin: &str,
        env: &ReconcileEnv,
    ) -> Vec<String> {
        let origin = origin.trim_end_matches('/');
        let (read_env, account) = (env.clone(), origin.to_owned());
        let (local, enrollment, listed) = ferryx_foundation::blocking::run_blocking(move || {
            Ok((
                read_env.installation_id(),
                read_env.load_enrollment_record(),
                read_env.account_relays(&account),
            ))
        })
        .await
        .unwrap_or_default();
        let enrolled_relay = enrollment
            .filter(|record| record.account_origin.trim_end_matches('/') == origin)
            .map(|record| record.relay_origin);
        let origins: HashSet<String> = enrolled_relay
            .as_deref()
            .into_iter()
            .chain([origin])
            .filter_map(normalize_relay_origin)
            .chain(listed)
            .collect();
        let hosts = match self.account_sourced_hosts().await {
            Ok(hosts) => hosts,
            Err(error) => {
                tracing::debug!(code = %error.code, "sign-out inventory unavailable");
                return Vec::new();
            }
        };
        let targets: Vec<_> = hosts
            .into_iter()
            .filter(|host| Some(&host.machine_id) != local.as_ref())
            .filter(|host| {
                normalize_relay_origin(&host.relay_origin)
                    .is_some_and(|origin| origins.contains(&origin))
            })
            .map(|host| (host.host_id, host.generation))
            .collect();
        self.forget_account_rows(targets).await
    }

    /// Enrolls this machine into `origin` when it holds no local enrollment there. The enrollment
    /// code is minted from the signed-in session, so the user never sees one. A local record only
    /// shows this machine enrolled at `origin`; whether the signed-in account still lists it is
    /// settled by the reconcile pass that follows (`heal_own_enrollment`), which re-enrolls a
    /// machine missing from that account's list - also one enrolled there under another account.
    /// The same claim the periodic reconcile holds guards it, so a sign-in and a pass can never
    /// enroll this machine concurrently.
    async fn ensure_enrollment(&self, origin: &str, token: &str) -> Result<(), String> {
        if ferryx_foundation::blocking::run_blocking(|| {
            Ok(ferryx_remote_core::enroll_client::load_enrollment_record())
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|record| record.account_origin.trim_end_matches('/') == origin)
        {
            return Ok(());
        }
        let Some(local) = ferryx_foundation::blocking::run_blocking(|| Ok(installation_id()))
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
        if ferryx_foundation::blocking::run_blocking(|| {
            Ok(ferryx_remote_core::enroll_client::load_enrollment_record())
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|record| record.account_origin.trim_end_matches('/') == origin)
        {
            return Ok(());
        }
        let code = self.mint_enrollment_code(origin, token).await?;
        let origin_owned = origin.to_owned();
        let enrolled = ferryx_foundation::blocking::run_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            Ok(handle
                .block_on(ferryx_remote_core::enroll_client::enroll_machine(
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
            .http()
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
            .http()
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
        env: &ReconcileEnv,
    ) -> Result<String, String> {
        use ferryx_remote_core::account_protocol::AccountGrantScope;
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
        let key_env = env.clone();
        let key =
            ferryx_foundation::blocking::run_blocking(move || Ok(key_env.attach_public_key()))
                .await
                .ok()
                .flatten()
                .ok_or("ATTACH_IDENTITY_UNAVAILABLE")?;
        let id_env = env.clone();
        let installation =
            ferryx_foundation::blocking::run_blocking(move || Ok(id_env.installation_id()))
                .await
                .ok()
                .flatten()
                .ok_or("IDENTITY_UNAVAILABLE")?;
        let label = machine
            .display_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| machine.machine_id.clone());
        let request = ferryx_remote_core::account_protocol::AccountGrantRequest {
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
            .http()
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
                402 => "REMOTE_SUSPENDED",
                404 => "MACHINE_NOT_FOUND",
                409 => "ENROLLMENT_EPOCH_STALE",
                429 => "RATE_LIMITED",
                status if status >= 500 => "SERVICE_UNAVAILABLE",
                _ => "GRANT_REFUSED",
            }
            .into());
        }
        let grant: ferryx_remote_core::account_protocol::AccountGrantResponse =
            response.json().await.map_err(|_| "BAD_RESPONSE")?;
        let request = RedeemGrantRequest {
            relay_origin: grant.relay_origin,
            machine_id: grant.machine_id,
            display_label: label,
            pairing_token: Secret(grant.pairing_token),
            machine_attach_public_key: grant.machine_attach_public_key,
            enrollment_epoch: epoch,
            account_session_token: Secret(credential.token.clone()),
        };
        let host = self
            .redeem_account_grant(request, credential.session.clone())
            .await
            .map_err(|error| error.code)?;
        self.learn_homes(vec![(host.host_id.clone(), grant.home)])
            .await;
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
            session: AccountSessionFence::default(),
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
            .reconcile_machine_batch(
                &credential,
                machines,
                &paired,
                Some("local"),
                &ReconcileEnv::production(),
            )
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

    /// The list speaks for the rows of its own relay only, and a machine listed without a home goes
    /// back to the canonical relay.
    #[tokio::test]
    async fn the_account_list_sets_and_clears_the_home_of_its_own_rows() {
        use super::super::{
            home_route::dial_origin,
            inventory::{GrantScope, Pairing},
        };
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open(directory.path().to_owned());
        let mut hosts = Vec::new();
        for origin in ["https://listed.example", "https://other.example"] {
            let pairing = Pairing {
                relay_origin: origin.into(),
                machine_id: "homed".into(),
                display_label: "homed".into(),
                grant_scope: GrantScope::Machine,
                device_token: "token".into(),
            };
            hosts.push(service.test_pair(pairing).await.unwrap());
        }
        let credential = Credential {
            origin: "https://listed.example".into(),
            token: String::new(),
            session: AccountSessionFence::default(),
        };
        let dialed = || -> Vec<String> {
            hosts
                .iter()
                .map(|host| dial_origin(Some(&host.host_id), &host.relay_origin).origin)
                .collect()
        };
        let mut row = serde_json::json!({
            "machineId": "homed",
            "relayOrigin": "https://listed.example/",
            "homeOrigin": "https://node-1.listed.example",
            "routeEpoch": 3
        });
        let listed = machines_of(&serde_json::json!([row]));
        service.learn_listed_homes(&credential, &listed).await;
        assert_eq!(
            dialed(),
            ["https://node-1.listed.example", "https://other.example"]
        );

        row.as_object_mut().unwrap().remove("homeOrigin");
        let listed = machines_of(&serde_json::json!([row]));
        service.learn_listed_homes(&credential, &listed).await;
        assert_eq!(
            dialed(),
            ["https://listed.example", "https://other.example"]
        );
    }

    /// A team admin's list carries teammates' machines (`ownedByCaller: false`). Grants refuse
    /// them, so the batch never asks for one, reports nothing for it and never parks it, while
    /// owned and unmarked (older service) rows are still tried.
    #[tokio::test]
    async fn machine_batch_skips_machines_the_account_does_not_own() {
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open(directory.path().to_owned());
        let credential = Credential {
            origin: String::new(),
            token: String::new(),
            session: AccountSessionFence::default(),
        };
        let machines = machines_of(&serde_json::json!([
            { "machineId": "teammate", "ownedByCaller": false },
            { "machineId": "mine", "ownedByCaller": true },
            { "machineId": "unmarked" }
        ]));

        let report = service
            .reconcile_machine_batch(
                &credential,
                machines,
                &std::collections::BTreeMap::new(),
                None,
                &ReconcileEnv::production(),
            )
            .await;

        assert_eq!(
            report.skipped,
            ["mine", "unmarked"]
                .into_iter()
                .map(|machine_id| ReconcileSkip {
                    machine_id: machine_id.to_owned(),
                    code: "MACHINE_RECORD_MISSING".into(),
                })
                .collect::<Vec<_>>()
        );
        assert!(!service.reconcile_state.is_parked("teammate").await);
    }

    /// A suspended account answers 402. It recovers when the owner pays, which the daemon never
    /// observes, so the machine is skipped as `REMOTE_SUSPENDED`, never parked, and asked again
    /// on the next pass.
    #[tokio::test]
    async fn a_suspended_account_does_not_park_the_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let grant_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests = Arc::clone(&grant_requests);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().route(
            "/api/account/v1/machines/rec-1/grants",
            axum::routing::post(move || {
                let requests = Arc::clone(&requests);
                async move {
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (
                        axum::http::StatusCode::PAYMENT_REQUIRED,
                        axum::Json(serde_json::json!({
                            "code": "REMOTE_SUSPENDED",
                            "message": "remote access is suspended for this account"
                        })),
                    )
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let remote_dir = tmp.path().join("remote");
        std::fs::create_dir_all(&remote_dir).unwrap();
        let env = ReconcileEnv {
            remote_dir: Some(remote_dir),
            device_key_reader: fixed_device_key,
        };
        let service = PairedHostService::open_test_loopback(tmp.path().join("inventory"));

        for pass in 1..=2 {
            // The previous pass released its claim from a spawned task (Drop cannot await).
            for _ in 0..64 {
                if !service.reconcile_state.is_claimed("machine-s").await {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(!service.reconcile_state.is_claimed("machine-s").await);
            let report = service
                .reconcile_machine_batch(
                    &credential(&origin),
                    vec![machine("machine-s", &origin, "rec-1", 1)],
                    &std::collections::BTreeMap::new(),
                    None,
                    &env,
                )
                .await;
            assert_eq!(
                report.skipped,
                vec![ReconcileSkip {
                    machine_id: "machine-s".into(),
                    code: "REMOTE_SUSPENDED".into(),
                }]
            );
            assert!(!service.reconcile_state.is_parked("machine-s").await);
            assert_eq!(
                grant_requests.load(std::sync::atomic::Ordering::SeqCst),
                pass
            );
        }
        server.abort();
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
    fn transient_codes_are_retried_and_unknown_codes_park_the_machine() {
        for code in [
            "RATE_LIMITED",
            "SERVICE_UNAVAILABLE",
            "TIMEOUT",
            "HOST_UNAVAILABLE",
            "UNAUTHORIZED",
            "ENROLLMENT_EPOCH_STALE",
            "MACHINE_NOT_FOUND",
            "REMOTE_SUSPENDED",
            "ACCOUNT_SESSION_ENDED",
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

    fn pairing(origin: &str, machine_id: &str) -> crate::inventory::Pairing {
        crate::inventory::Pairing {
            relay_origin: origin.to_owned(),
            machine_id: machine_id.to_owned(),
            display_label: machine_id.to_owned(),
            grant_scope: crate::inventory::GrantScope::Machine,
            device_token: format!("token-{machine_id}"),
        }
    }

    fn test_attach() -> crate::inventory::HostAttach {
        use base64::Engine as _;
        crate::inventory::HostAttach {
            machine_attach_public_key: base64::engine::general_purpose::STANDARD.encode([7u8; 32]),
            enrollment_epoch: "1".into(),
        }
    }

    #[test]
    fn home_relay_contract_reads_a_listed_home_and_drops_only_a_bad_one() {
        let row = |home: serde_json::Value| {
            let mut row = serde_json::json!({
                "machineId": "m1", "relayOrigin": "https://relay.test", "enrollmentEpoch": 1,
            });
            for (name, value) in home.as_object().unwrap() {
                row[name] = value.clone();
            }
            let machines = machines_of(&serde_json::json!([row]));
            assert_eq!(machines.len(), 1, "{row}");
            machines[0].home_relay()
        };
        let epoch = (3u64 << 32) | 5;
        assert_eq!(
            row(serde_json::json!({
                "homeOrigin": "https://node-1.relay.test", "routeEpoch": epoch,
            })),
            Some(HomeRelay {
                home_origin: "https://node-1.relay.test".into(),
                route_epoch: epoch,
            })
        );
        for none in [
            serde_json::json!({}),
            serde_json::json!({ "homeOrigin": "https://node-1.relay.test" }),
            serde_json::json!({ "homeOrigin": "https://node-1.relay.test", "routeEpoch": "7" }),
            serde_json::json!({ "homeOrigin": "https://node-1.relay.test", "routeEpoch": 0 }),
            serde_json::json!({ "homeOrigin": "http://127.0.0.1:9", "routeEpoch": 7 }),
            serde_json::json!({ "homeOrigin": "https://relay.test", "routeEpoch": 7 }),
        ] {
            assert_eq!(row(none.clone()), None, "{none}");
        }
    }

    async fn pair_attached(service: &PairedHostService, origin: &str, machine_id: &str) -> String {
        service
            .test_pair_attached(pairing(origin, machine_id), test_attach())
            .await
            .expect("pair")
            .host_id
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
            session: AccountSessionFence::default(),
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
            .test_pair(pairing(origin, "machine-c"))
            .await
            .expect("pair c")
            .host_id;
        let host_d = pair_attached(&service, "http://127.0.0.1:10", "machine-d").await;

        let listed = vec![machine("machine-a", origin, "record-a", 1)];
        let forgotten = service
            .forget_unlisted_account_hosts(&credential(origin), &listed, None)
            .await;

        assert_eq!(forgotten, vec![host_b.clone()]);
        let remaining: HashSet<String> = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .map(|host| host.host_id)
            .collect();
        assert_eq!(remaining, HashSet::from([host_a, host_c, host_d]));
        // A stale generation from before a concurrent re-pair is a benign skip, not an error:
        // the forget above used the snapshot's generation and only B lost it.
    }

    /// An SSH-linked host (for example one paired through `ssh-grant` whose target still holds an
    /// old enrollment epoch) must not be forgotten by account reconcile or sign-out cleanup.
    #[tokio::test]
    async fn sign_out_and_prune_keep_ssh_linked_hosts_and_other_origins() {
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open_test_loopback(directory.path().to_owned());
        let origin = "http://127.0.0.1:9";
        let account_host = pair_attached(&service, origin, "machine-account").await;
        let ssh_row = service
            .test_pair_attached(pairing(origin, "machine-ssh"), test_attach())
            .await
            .expect("pair ssh host");
        service
            .adopt_verified_ssh_link(
                ssh_row.host_id.clone(),
                ssh_row.generation,
                "ssh-omarchy".into(),
            )
            .await
            .expect("adopt ssh link");
        let other_origin_host =
            pair_attached(&service, "http://127.0.0.1:10", "machine-other").await;

        let forgotten = service
            .forget_account_hosts_for_origin(origin, &env_in(directory.path()))
            .await;

        assert_eq!(forgotten, vec![account_host]);
        let remaining: HashSet<String> = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .map(|host| host.host_id)
            .collect();
        assert_eq!(
            remaining,
            HashSet::from([ssh_row.host_id, other_origin_host])
        );
    }

    fn env_in(remote_dir: &std::path::Path) -> ReconcileEnv {
        ReconcileEnv {
            remote_dir: Some(remote_dir.to_owned()),
            device_key_reader: fixed_device_key,
        }
    }

    /// A self-hosted account and its relay on two origins: rows carry the relay's origin, which
    /// only the enrollment record connects to the account being signed out.
    #[tokio::test]
    async fn sign_out_forgets_the_hosts_of_an_account_whose_relay_has_another_origin() {
        use ferryx_remote_core::enroll_client::{AccountEnrollmentRecord, ACCOUNT_ENROLLMENT_FILE};
        let directory = tempfile::tempdir().unwrap();
        let service = PairedHostService::open_test_loopback(directory.path().to_owned());
        let account = "http://127.0.0.1:8";
        let relay = "http://127.0.0.1:9";
        let account_host = pair_attached(&service, relay, "machine-account").await;
        let other_relay_host =
            pair_attached(&service, "http://127.0.0.1:10", "machine-other").await;
        ferryx_remote_core::auth::write_private_json(
            &directory.path().join(ACCOUNT_ENROLLMENT_FILE),
            &AccountEnrollmentRecord {
                account_id: "user-a".into(),
                machine_record_id: "record-local".into(),
                account_origin: format!("{account}/"),
                relay_origin: relay.into(),
                enrollment_epoch: "1".into(),
                enrolled_at: 1,
                device_key_omitted: false,
            },
        )
        .unwrap();
        let env = env_in(directory.path());

        let other_account = service
            .forget_account_hosts_for_origin("http://127.0.0.1:7", &env)
            .await;
        assert!(other_account.is_empty(), "{other_account:?}");

        let forgotten = service.forget_account_hosts_for_origin(account, &env).await;

        assert_eq!(forgotten, vec![account_host]);
        let remaining: Vec<String> = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .map(|host| host.host_id)
            .collect();
        assert_eq!(remaining, vec![other_relay_host]);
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
        let remaining: HashSet<String> = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .map(|host| host.host_id)
            .collect();
        assert_eq!(remaining, HashSet::from([busy, local]));
    }

    /// Signing out while a pass is still pairing: a row the pass already claimed goes, and a
    /// machine the host accepted afterwards is refused instead of stored. A pairing the user asks
    /// for is not tied to the account session. The supervisor link's grant for the saved session
    /// is, also when the sign-out came before its request.
    #[tokio::test]
    async fn a_pass_that_outlives_its_session_stores_nothing() {
        use axum::{routing::get, routing::post, Json};
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let env = env_in(directory.path());
        let (arrived, mut arrivals) =
            tokio::sync::mpsc::channel::<tokio::sync::oneshot::Sender<()>>(1);
        let exchange = post(|Json(input): Json<serde_json::Value>| async move {
            Json(json!({
                "token": input["code"],
                "machineId": "a",
                "device": {
                    "id": "fixture", "name": "fixture", "permission": "control",
                    "accessScope": "machine", "createdAt": 1, "lastSeenAt": 1,
                },
            }))
        });
        let capabilities = get(move |headers: axum::http::HeaderMap| {
            let arrived = arrived.clone();
            async move {
                if headers["authorization"] == "Bearer from-pass" {
                    let (release, gate) = tokio::sync::oneshot::channel();
                    arrived.send(release).await.unwrap();
                    gate.await.unwrap();
                }
                Json(json!({
                    "apiVersion": 1, "machineId": "a", "daemonEpoch": "1", "platform": "macos",
                    "accessScope": "machine", "permission": "control", "capabilities": [],
                    "limits": { "directoryEntries": 10, "terminalSessions": 10 },
                }))
            }
        });
        let gateway = axum::Router::new()
            .route("/api/v1/pair/exchange", exchange)
            .route("/api/v1/capabilities", capabilities);
        let relay = crate::test_e2e_relay::MockE2eRelay::spawn_enrolled("a", "1", gateway).await;
        let service = PairedHostService::open_test_loopback(directory.path().join("data"));
        let claimed = pair_attached(&service, &relay.origin, "machine-claimed").await;
        let _claim = service
            .reconcile_state
            .claim("machine-claimed")
            .await
            .unwrap();
        let grant = |code: &str| RedeemGrantRequest {
            relay_origin: relay.origin.clone(),
            machine_id: "a".into(),
            display_label: "fixture".into(),
            pairing_token: Secret(code.into()),
            machine_attach_public_key: relay.attach_public_key.clone(),
            enrollment_epoch: "1".into(),
            account_session_token: Secret("fixture-session".into()),
        };

        let session_file = directory
            .path()
            .join(ferryx_remote_core::enroll_client::ACCOUNT_SESSION_FILE);
        let sign_in = |token: &str| {
            ferryx_remote_core::enroll_client::save_account_session_at(
                &session_file,
                &relay.origin,
                token,
            )
            .unwrap();
        };

        // First a machine without a row, then one whose row the sign-out forgets, then the
        // supervisor link's grant.
        let mut stored = claimed;
        for from_link in [false, false, true] {
            sign_in("fixture-session");
            let pass = async {
                if from_link {
                    return service
                        .redeem_saved_session_grant_with(grant("from-pass"), env.clone())
                        .await;
                }
                let fence = service.reconcile_state.session_fence();
                service
                    .redeem_account_grant(grant("from-pass"), fence)
                    .await
            };
            let sign_out = async {
                let wait = std::time::Duration::from_secs(20);
                let release = tokio::time::timeout(wait, arrivals.recv()).await;
                std::fs::remove_file(&session_file).unwrap();
                service.reconcile_state.end_session();
                let forgotten = service
                    .forget_account_hosts_for_origin(&relay.origin, &env)
                    .await;
                release.unwrap().unwrap().send(()).unwrap();
                forgotten
            };
            let (paired, forgotten) = tokio::join!(pass, sign_out);

            assert_eq!(forgotten, vec![stored]);
            assert_eq!(paired.unwrap_err().code, "ACCOUNT_SESSION_ENDED");
            assert!(service.list().await.unwrap().is_empty());

            let direct = service.redeem_grant(grant("from-user")).await.unwrap();
            assert_eq!(service.list().await.unwrap().len(), 1);
            stored = direct.host_id;
        }

        service
            .forget_account_hosts_for_origin(&relay.origin, &env)
            .await;
        // A login by another process replaces the saved session without ending it in this daemon.
        for from_link in [false, true] {
            sign_in("fixture-session");
            let pass = async {
                if from_link {
                    return service
                        .redeem_saved_session_grant_with(grant("from-pass"), env.clone())
                        .await;
                }
                let credential = env
                    .read_credential(service.reconcile_state.session_fence())
                    .unwrap();
                service
                    .redeem_account_grant(grant("from-pass"), credential.session)
                    .await
            };
            let login = async {
                let wait = std::time::Duration::from_secs(20);
                let release = tokio::time::timeout(wait, arrivals.recv()).await;
                sign_in("other-session");
                release.unwrap().unwrap().send(()).unwrap();
            };
            let (paired, ()) = tokio::join!(pass, login);

            assert_eq!(paired.unwrap_err().code, "ACCOUNT_SESSION_ENDED");
            assert!(service.list().await.unwrap().is_empty());
        }

        // The saved session ended, or another one replaced it, before the link's request arrived.
        for replaced_by in [None, Some("next-session")] {
            if let Some(token) = replaced_by {
                sign_in(token);
            }
            let late = service
                .redeem_saved_session_grant_with(grant("from-link"), env.clone())
                .await;
            assert_eq!(late.unwrap_err().code, "ACCOUNT_SESSION_ENDED");
            assert!(service.list().await.unwrap().is_empty());
        }
        // While it lasts the link's grant pairs as before.
        sign_in("fixture-session");
        service
            .redeem_saved_session_grant_with(grant("from-link"), env.clone())
            .await
            .unwrap();
        assert_eq!(service.list().await.unwrap().len(), 1);
        relay.shutdown_graceful().await;
    }

    /// Another process signs in while a pass reads the old session's list: that list forgets no
    /// row, and the pass goes on with the session saved now.
    #[tokio::test]
    async fn a_pass_whose_session_was_replaced_applies_the_new_sessions_list() {
        let directory = tempfile::tempdir().unwrap();
        let env = env_in(directory.path());
        let session_file = directory
            .path()
            .join(ferryx_remote_core::enroll_client::ACCOUNT_SESSION_FILE);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let account = origin.clone();
        let sign_in = move |token: &str| {
            ferryx_remote_core::enroll_client::save_account_session_at(
                &session_file,
                &account,
                token,
            )
            .unwrap();
        };
        sign_in("old-session");
        let list = axum::routing::get(move |headers: axum::http::HeaderMap| {
            let mut machines = serde_json::json!([]);
            if headers["authorization"] == "Bearer old-session" {
                sign_in("new-session");
            } else {
                machines =
                    serde_json::json!([{ "machineId": "machine-kept", "enrollmentEpoch": 1 }]);
            }
            async move { axum::Json(machines) }
        });
        let router = axum::Router::new().route("/api/account/v1/machines", list);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let service = PairedHostService::open_test_loopback(directory.path().join("data"));
        let kept = pair_attached(&service, &origin, "machine-kept").await;

        let report = service.reconcile_account_machines_with(env).await;

        assert_eq!(report.blocked, None);
        assert!(report.forgotten.is_empty(), "{:?}", report.forgotten);
        assert_eq!(report.already_usable, vec!["machine-kept".to_owned()]);
        assert_eq!(service.list().await.unwrap()[0].host_id, kept);
        server.abort();
    }

    /// A forget that loses the generation race inside the prune loop hits the
    /// `PAIRED_HOST_STALE_GENERATION` skip arm without error; the row the concurrent re-pair
    /// wrote stays and no forget event is emitted.
    #[tokio::test]
    async fn a_stale_generation_during_forget_is_a_benign_skip() {
        let directory = tempfile::tempdir().unwrap();
        let mut service = PairedHostService::open_test_loopback(directory.path().to_owned());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        service.set_event_sink(Arc::new(move |event| {
            let _ = tx.send(event);
        }));
        let origin = "http://127.0.0.1:9";
        let host = pair_attached(&service, origin, "machine-a").await;
        let snapshot = service
            .account_sourced_hosts()
            .await
            .expect("account-sourced snapshot");
        let old_generation = snapshot
            .iter()
            .find(|row| row.host_id == host)
            .expect("snapshot row")
            .generation;
        // A concurrent re-pair bumps the generation between the snapshot and the prune loop.
        let repaired = service
            .test_pair_attached(pairing(origin, "machine-a"), test_attach())
            .await
            .expect("re-pair");
        assert!(repaired.generation.0 > old_generation.0);

        let forgotten = service
            .forget_unlisted_snapshot(&credential(origin), &[], None, snapshot)
            .await;

        assert!(forgotten.is_empty());
        assert!(rx.try_recv().is_err(), "stale forget must emit no event");
        let current = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .find(|row| row.host_id == host)
            .expect("re-paired row stays");
        assert_eq!(current.generation, repaired.generation);
    }

    /// The policy for self-heal: the listed record decides. The same record id at the same
    /// epoch under another machine id means this install's identity was regenerated, so the
    /// device key takes its offline record back; an absent or higher-epoch record means the
    /// machine rejoins keyless so two installs never bounce the record between them.
    #[test]
    fn the_self_heal_policy_follows_the_listed_record() {
        use ferryx_remote_core::enroll_client::DeviceKeyPolicy;
        let local = ferryx_remote_core::enroll_client::AccountEnrollmentRecord {
            account_id: "account".into(),
            machine_record_id: "record-1".into(),
            account_origin: "https://account.example".into(),
            relay_origin: "https://account.example".into(),
            enrollment_epoch: "3".into(),
            enrolled_at: 1,
            device_key_omitted: false,
        };
        // Revoked: the record is absent from the list.
        assert_eq!(self_heal_policy(&[], &local), DeviceKeyPolicy::Omit);
        // Taken over at a higher epoch.
        let taken = vec![machine(
            "other-install",
            "https://account.example",
            "record-1",
            4,
        )];
        assert_eq!(self_heal_policy(&taken, &local), DeviceKeyPolicy::Omit);
        // Identity regenerated: our record id and epoch, another machine id.
        let regenerated = vec![machine(
            "other-machine",
            "https://account.example",
            "record-1",
            3,
        )];
        assert_eq!(
            self_heal_policy(&regenerated, &local),
            DeviceKeyPolicy::Compute
        );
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

    // ---- end-to-end reconcile_account_machines tests (F1) ----------------------------------

    fn fixed_device_key(_origin: &str) -> Option<String> {
        Some("ab".repeat(32))
    }

    struct ReconcileAccountFixture {
        origin: String,
        account: Arc<ferryx_account::service::AccountState>,
        remote_dir: std::path::PathBuf,
        enroll_bodies: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        code_mints: Arc<std::sync::atomic::AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
        _tmp: tempfile::TempDir,
    }

    impl Drop for ReconcileAccountFixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl ReconcileAccountFixture {
        async fn spawn() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
                tmp.path().join("mail"),
            ));
            let account = Arc::new(
                ferryx_account::service::AccountState::new(
                    tmp.path().join("account"),
                    &origin,
                    mailer,
                )
                .with_liveness_probe(Arc::new(|_| false)),
            );
            let now = ferryx_foundation::util::now_secs();
            account
                .mutate(|store| {
                    store.users.insert(
                        "user-a".into(),
                        ferryx_account::store::UserRecord {
                            user_id: "user-a".into(),
                            email: "a@test.local".into(),
                            created_at: now,
                        },
                    );
                    store.sessions.insert(
                        ferryx_account::store::token_hash("session-a"),
                        ferryx_account::store::SessionRecord {
                            user_id: "user-a".into(),
                            expires_at: now + 3600,
                        },
                    );
                    Ok(())
                })
                .unwrap();

            let remote_dir = tmp.path().join("remote");
            std::fs::create_dir_all(&remote_dir).unwrap();
            ferryx_remote_core::enroll_client::save_account_session_at(
                &remote_dir.join(ferryx_remote_core::enroll_client::ACCOUNT_SESSION_FILE),
                &origin,
                "session-a",
            )
            .unwrap();

            use axum::body::Bytes;
            use axum::extract::State;
            use axum::http::HeaderMap;
            use axum::routing::{get, post};
            use ferryx_account::service::{
                create_enrollment_code, enroll, enroll_challenge, get_public_key, list_machines,
                AccountState,
            };

            let enroll_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
            let code_mints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mints = Arc::clone(&code_mints);
            let bodies = Arc::clone(&enroll_bodies);
            let router = axum::Router::new()
                .route("/api/account/v1/public-key", get(get_public_key))
                .route("/api/account/v1/machines", get(list_machines))
                .route(
                    "/api/account/v1/machines/enroll/challenge",
                    post(enroll_challenge),
                )
                .route(
                    "/api/account/v1/enrollment-codes",
                    post(move |state: State<Arc<AccountState>>, headers: HeaderMap| {
                        let mints = Arc::clone(&mints);
                        async move {
                            mints.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            create_enrollment_code(state, headers).await
                        }
                    }),
                )
                .route(
                    "/api/account/v1/machines/enroll",
                    post(move |state: State<Arc<AccountState>>, body: Bytes| {
                        let bodies = Arc::clone(&bodies);
                        async move {
                            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body) {
                                bodies.lock().unwrap().push(json);
                            }
                            enroll(state, body).await
                        }
                    }),
                )
                .with_state(Arc::clone(&account));
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });

            Self {
                origin,
                account,
                remote_dir,
                enroll_bodies,
                code_mints,
                server,
                _tmp: tmp,
            }
        }

        fn env(&self) -> ReconcileEnv {
            ReconcileEnv {
                remote_dir: Some(self.remote_dir.clone()),
                device_key_reader: fixed_device_key,
            }
        }

        fn local_identity(&self) -> ferryx_remote_core::auth::MachineIdentity {
            ferryx_remote_core::auth::load_or_generate_machine_identity(&self.remote_dir).unwrap()
        }

        fn write_enrollment(&self, record_id: &str, epoch: &str) {
            use ferryx_remote_core::enroll_client::{
                AccountEnrollmentRecord, ACCOUNT_ENROLLMENT_FILE,
            };
            let record = AccountEnrollmentRecord {
                account_id: "user-a".into(),
                machine_record_id: record_id.into(),
                account_origin: self.origin.clone(),
                relay_origin: self.origin.clone(),
                enrollment_epoch: epoch.into(),
                enrolled_at: 1,
                device_key_omitted: false,
            };
            let path = self.remote_dir.join(ACCOUNT_ENROLLMENT_FILE);
            ferryx_remote_core::auth::write_private_json(&path, &record).unwrap();
        }

        fn enrollment_bytes(&self) -> Vec<u8> {
            let path = self
                .remote_dir
                .join(ferryx_remote_core::enroll_client::ACCOUNT_ENROLLMENT_FILE);
            std::fs::read(path).unwrap()
        }

        fn seed_machine(
            &self,
            owner: &str,
            record_id: &str,
            machine_id: &str,
            epoch: u64,
            device_key: Option<String>,
        ) {
            let now = ferryx_foundation::util::now_secs();
            let owner = owner.to_owned();
            let record_id = record_id.to_owned();
            let machine_id = machine_id.to_owned();
            let relay_origin = self.origin.clone();
            self.account
                .mutate(|store| {
                    store.users.entry(owner.clone()).or_insert_with(|| {
                        ferryx_account::store::UserRecord {
                            user_id: owner.clone(),
                            email: format!("{owner}@test.local"),
                            created_at: now,
                        }
                    });
                    store.machines.insert(
                        record_id.clone(),
                        ferryx_account::store::MachineRecord {
                            machine_record_id: record_id,
                            owner_user_id: owner,
                            machine_id: machine_id.clone(),
                            display_name: machine_id.clone(),
                            public_key: format!("pk-{machine_id}"),
                            attach_public_key: format!("apk-{machine_id}"),
                            relay_origin,
                            platform: "linux".into(),
                            enrollment_epoch: epoch,
                            enrolled_at: 10,
                            last_seen_at: 10,
                            device_key,
                        },
                    );
                    Ok(())
                })
                .unwrap();
        }
    }

    /// This machine never enrolled, so only the list a pass read names the account's relay.
    #[tokio::test]
    async fn sign_out_forgets_the_hosts_of_a_listed_relay_without_a_local_enrollment() {
        let fx = ReconcileAccountFixture::spawn().await;
        let relay = "http://127.0.0.1:9";
        fx.seed_machine("user-a", "rec-a", "machine-a", 1, None);
        fx.account
            .mutate(|store| {
                store.machines.get_mut("rec-a").unwrap().relay_origin = relay.into();
                Ok(())
            })
            .unwrap();
        let service = PairedHostService::open_test_loopback(fx._tmp.path().join("inventory"));
        let report = service.reconcile_account_machines_with(fx.env()).await;
        assert_eq!(report.blocked, None);
        let host = pair_attached(&service, relay, "machine-a").await;

        let forgotten = service
            .forget_account_hosts_for_origin(&fx.origin, &fx.env())
            .await;

        assert_eq!(forgotten, vec![host]);
    }

    /// F1 (a) + (c): when the local enrollment record is absent from the authoritative list,
    /// reconcile re-enrolls without `deviceKey` and replaces the local enrollment file on success.
    #[tokio::test]
    async fn e2e_reconcile_absent_record_reenrolls_keyless_and_replaces_file() {
        let fx = ReconcileAccountFixture::spawn().await;
        let local = fx.local_identity();
        fx.write_enrollment("rec-revoked", "2");
        let service = PairedHostService::open_test_loopback(fx._tmp.path().join("inventory"));

        let report = service.reconcile_account_machines_with(fx.env()).await;

        assert_eq!(report.blocked, None);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(fx.code_mints.load(std::sync::atomic::Ordering::SeqCst), 1);
        let bodies = fx.enroll_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0].get("deviceKey").is_none(),
            "revoked record must re-enroll without deviceKey: {}",
            bodies[0]
        );
        let updated = ferryx_remote_core::enroll_client::load_enrollment_record_in(&fx.remote_dir)
            .expect("updated local enrollment");
        assert_ne!(updated.machine_record_id, "rec-revoked");
        assert_eq!(updated.enrollment_epoch, "1");
        let machines: Vec<_> = fx.account.load().unwrap().machines.into_values().collect();
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].machine_id, local.machine_id);
        assert_eq!(machines[0].device_key, None);
    }

    /// F1 (b) + (c): when the local identity was regenerated (same record id and epoch listed
    /// under another machine id), reconcile re-enrolls with `deviceKey`, the account takes over
    /// that record (1 record, epoch+1), and the local enrollment file is updated.
    #[tokio::test]
    async fn e2e_reconcile_regenerated_identity_sends_device_key_and_keeps_one_record() {
        let fx = ReconcileAccountFixture::spawn().await;
        let local = fx.local_identity();
        let key = fixed_device_key(&fx.origin).unwrap();
        fx.seed_machine("user-a", "rec-1", "old-machine-id", 3, Some(key.clone()));
        fx.write_enrollment("rec-1", "3");
        let service = PairedHostService::open_test_loopback(fx._tmp.path().join("inventory"));

        let report = service.reconcile_account_machines_with(fx.env()).await;

        assert_eq!(report.blocked, None);
        let bodies = fx.enroll_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(
            bodies[0]["deviceKey"].as_str(),
            Some(key.as_str()),
            "regenerated identity must send deviceKey"
        );
        let machines: Vec<_> = fx.account.load().unwrap().machines.into_values().collect();
        assert_eq!(
            machines.len(),
            1,
            "takeover must reuse the single existing record"
        );
        assert_eq!(machines[0].machine_record_id, "rec-1");
        assert_eq!(machines[0].machine_id, local.machine_id);
        assert_eq!(machines[0].enrollment_epoch, 4);
        assert_eq!(machines[0].device_key.as_deref(), Some(key.as_str()));
        let updated = ferryx_remote_core::enroll_client::load_enrollment_record_in(&fx.remote_dir)
            .expect("updated local enrollment");
        assert_eq!(updated.machine_record_id, "rec-1");
        assert_eq!(updated.enrollment_epoch, "4");
    }

    /// F1 (c) + (d): a 409 `ACCOUNT_MACHINE_CLAIMED` leaves the local enrollment file untouched,
    /// parks the local machine, and prevents a second reconcile pass from minting another code.
    #[tokio::test]
    async fn e2e_reconcile_claimed_machine_keeps_file_and_parks_without_reminting() {
        let fx = ReconcileAccountFixture::spawn().await;
        let local = fx.local_identity();
        // Another account owns this installation's machine id -> enroll answers 409.
        fx.seed_machine("user-b", "rec-foreign", &local.machine_id, 1, None);
        fx.write_enrollment("rec-old", "1");
        let before_bytes = fx.enrollment_bytes();
        let service = PairedHostService::open_test_loopback(fx._tmp.path().join("inventory"));

        let first = service.reconcile_account_machines_with(fx.env()).await;

        assert_eq!(first.blocked, None);
        assert_eq!(
            first.skipped,
            vec![ReconcileSkip {
                machine_id: local.machine_id.clone(),
                code: "ACCOUNT_MACHINE_CLAIMED".into(),
            }]
        );
        assert_eq!(
            fx.enrollment_bytes(),
            before_bytes,
            "failed self-heal must leave the enrollment file untouched"
        );
        assert!(service.reconcile_state.is_parked(&local.machine_id).await);
        assert_eq!(fx.code_mints.load(std::sync::atomic::Ordering::SeqCst), 1);

        let second = service.reconcile_account_machines_with(fx.env()).await;

        assert_eq!(second.blocked, None);
        assert!(second.skipped.is_empty());
        assert_eq!(
            fx.code_mints.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a parked machine must not mint a second enrollment code"
        );
        assert_eq!(fx.enrollment_bytes(), before_bytes);
    }

    /// F1 (c): a transient 503 during self-heal leaves the enrollment file untouched and does
    /// not park the machine.
    #[tokio::test]
    async fn e2e_reconcile_failed_enroll_leaves_enrollment_file_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .route(
                "/api/account/v1/machines",
                axum::routing::get(|| async { axum::Json(serde_json::json!([])) }),
            )
            .route(
                "/api/account/v1/enrollment-codes",
                axum::routing::post(|| async { axum::Json(serde_json::json!({ "code": "c1" })) }),
            )
            .route(
                "/api/account/v1/machines/enroll/challenge",
                axum::routing::post(|| async { axum::Json(serde_json::json!({ "nonce": "n1" })) }),
            )
            .route(
                "/api/account/v1/machines/enroll",
                axum::routing::post(|| async {
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(serde_json::json!({
                            "code": "SERVICE_UNAVAILABLE",
                            "message": "temporarily unavailable"
                        })),
                    )
                }),
            );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let remote_dir = tmp.path().join("remote");
        std::fs::create_dir_all(&remote_dir).unwrap();
        let local =
            ferryx_remote_core::auth::load_or_generate_machine_identity(&remote_dir).unwrap();
        ferryx_remote_core::enroll_client::save_account_session_at(
            &remote_dir.join(ferryx_remote_core::enroll_client::ACCOUNT_SESSION_FILE),
            &origin,
            "session-a",
        )
        .unwrap();
        let original = ferryx_remote_core::enroll_client::AccountEnrollmentRecord {
            account_id: "user-a".into(),
            machine_record_id: "rec-old".into(),
            account_origin: origin.clone(),
            relay_origin: origin,
            enrollment_epoch: "1".into(),
            enrolled_at: 1,
            device_key_omitted: false,
        };
        let enrollment_path =
            remote_dir.join(ferryx_remote_core::enroll_client::ACCOUNT_ENROLLMENT_FILE);
        ferryx_remote_core::auth::write_private_json(&enrollment_path, &original).unwrap();
        let before = std::fs::read(&enrollment_path).unwrap();

        let service = PairedHostService::open_test_loopback(tmp.path().join("inventory"));
        let env = ReconcileEnv {
            remote_dir: Some(remote_dir),
            device_key_reader: fixed_device_key,
        };
        let report = service.reconcile_account_machines_with(env).await;

        assert_eq!(report.blocked, None);
        assert_eq!(
            report.skipped,
            vec![ReconcileSkip {
                machine_id: local.machine_id.clone(),
                code: "SERVICE_UNAVAILABLE".into(),
            }]
        );
        assert_eq!(std::fs::read(&enrollment_path).unwrap(), before);
        assert!(!service.reconcile_state.is_parked(&local.machine_id).await);
        server.abort();
    }

    /// F1 (e): when this installation's machine id is present in the account listing, reconcile
    /// performs no re-enrollment and mints no code.
    #[tokio::test]
    async fn e2e_reconcile_listed_machine_performs_no_reenroll() {
        let fx = ReconcileAccountFixture::spawn().await;
        let local = fx.local_identity();
        fx.seed_machine("user-a", "rec-self", &local.machine_id, 1, None);
        fx.write_enrollment("rec-self", "1");
        let service = PairedHostService::open_test_loopback(fx._tmp.path().join("inventory"));

        let report = service.reconcile_account_machines_with(fx.env()).await;

        assert_eq!(report.blocked, None);
        assert!(report.skipped.is_empty());
        assert_eq!(fx.code_mints.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(fx.enroll_bodies.lock().unwrap().is_empty());
    }

    /// F1 (f): pruning an unlisted account host through `reconcile_account_machines` forgets
    /// only the unlisted row and emits the `paired_host_inventory_changed` forget event.
    #[tokio::test]
    async fn e2e_reconcile_prune_emits_inventory_changed_event() {
        let fx = ReconcileAccountFixture::spawn().await;
        let local = fx.local_identity();
        fx.seed_machine("user-a", "rec-self", &local.machine_id, 1, None);
        fx.seed_machine("user-a", "rec-a", "machine-a", 1, None);
        fx.write_enrollment("rec-self", "1");

        let mut service = PairedHostService::open_test_loopback(fx._tmp.path().join("inventory"));
        let host_a = pair_attached(&service, &fx.origin, "machine-a").await;
        let host_b = pair_attached(&service, &fx.origin, "machine-b").await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        service.set_event_sink(Arc::new(move |event| {
            let _ = tx.send(event);
        }));

        let report = service.reconcile_account_machines_with(fx.env()).await;

        assert_eq!(report.blocked, None);
        assert_eq!(report.already_usable, vec!["machine-a".to_owned()]);
        assert_eq!(report.forgotten, vec![host_b.clone()]);
        let event = rx
            .try_recv()
            .expect("prune must emit paired_host_inventory_changed");
        assert_eq!(event.r#type, "forget");
        assert_eq!(event.host_id.as_deref(), Some(host_b.as_str()));
        assert!(rx.try_recv().is_err());
        let remaining: Vec<String> = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .map(|host| host.host_id)
            .collect();
        assert_eq!(remaining, vec![host_a]);
    }

    /// F1 (g): an HTTP error or a non-array `{}` body on `/api/account/v1/machines` forgets
    /// nothing and triggers no self-heal.
    #[tokio::test]
    async fn e2e_reconcile_list_failure_or_object_body_forgets_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let mints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let list_mode = Arc::clone(&mode);
        let code_mints = Arc::clone(&mints);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .route(
                "/api/account/v1/machines",
                axum::routing::get(move || {
                    let list_mode = Arc::clone(&list_mode);
                    async move {
                        if list_mode.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                            (
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                axum::Json(serde_json::json!({ "code": "BOOM" })),
                            )
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({})),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/account/v1/enrollment-codes",
                axum::routing::post(move || {
                    let code_mints = Arc::clone(&code_mints);
                    async move {
                        code_mints.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(serde_json::json!({ "code": "unexpected" }))
                    }
                }),
            );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let remote_dir = tmp.path().join("remote");
        std::fs::create_dir_all(&remote_dir).unwrap();
        let _ = ferryx_remote_core::auth::load_or_generate_machine_identity(&remote_dir).unwrap();
        ferryx_remote_core::enroll_client::save_account_session_at(
            &remote_dir.join(ferryx_remote_core::enroll_client::ACCOUNT_SESSION_FILE),
            &origin,
            "session-a",
        )
        .unwrap();
        ferryx_remote_core::auth::write_private_json(
            &remote_dir.join(ferryx_remote_core::enroll_client::ACCOUNT_ENROLLMENT_FILE),
            &ferryx_remote_core::enroll_client::AccountEnrollmentRecord {
                account_id: "user-a".into(),
                machine_record_id: "rec-self".into(),
                account_origin: origin.clone(),
                relay_origin: origin.clone(),
                enrollment_epoch: "1".into(),
                enrolled_at: 1,
                device_key_omitted: false,
            },
        )
        .unwrap();

        let mut service = PairedHostService::open_test_loopback(tmp.path().join("inventory"));
        let host = pair_attached(&service, &origin, "machine-a").await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        service.set_event_sink(Arc::new(move |event| {
            let _ = tx.send(event);
        }));
        let env = ReconcileEnv {
            remote_dir: Some(remote_dir),
            device_key_reader: fixed_device_key,
        };

        // 1. HTTP 500 list failure -> blocked, nothing forgotten, no event.
        let failed = service.reconcile_account_machines_with(env.clone()).await;
        assert_eq!(failed.blocked.as_deref(), Some("SERVICE_UNAVAILABLE"));
        assert!(failed.forgotten.is_empty());
        assert!(rx.try_recv().is_err());

        // 2. HTTP 200 with `{}` body -> non-authoritative, nothing forgotten, no self-heal.
        mode.store(1, std::sync::atomic::Ordering::SeqCst);
        let non_array = service.reconcile_account_machines_with(env).await;
        assert_eq!(non_array.blocked, None);
        assert!(non_array.forgotten.is_empty());
        assert!(rx.try_recv().is_err());
        assert_eq!(mints.load(std::sync::atomic::Ordering::SeqCst), 0);
        let remaining: Vec<String> = service
            .list()
            .await
            .expect("list")
            .into_iter()
            .map(|row| row.host_id)
            .collect();
        assert_eq!(remaining, vec![host]);
        server.abort();
    }
}
