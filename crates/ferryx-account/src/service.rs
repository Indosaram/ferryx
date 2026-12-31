use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::machine_requests::{Peer, ProxyHeaders};
use super::mailer::Mailer;
use super::origin::DeploymentMode;
use super::store::{
    lock_account_dir, normalize_email, now_secs, random_token, signing_key_path, token_hash,
    write_private_json, AccountSigningKeyRecord, AccountStore, EnrollmentCodeRecord, GrantRecord,
    LoginCodeRecord, MachineRecord, SessionRecord, UserRecord, DEFAULT_LOGIN_REQUESTS_PER_HOUR,
    DEFAULT_MAX_BODY_BYTES, ENROLLMENT_CODE_TTL, LOGIN_CODE_TTL, SESSION_TTL,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signer, SigningKey};
use ferryx_remote_core::account_grants::{submission_signing_input, GrantSubmission};
use ferryx_remote_core::account_protocol::{
    grant_requester_nonce, AccountEnrollChallenge, AccountEnrollRequest, AccountEnrollResponse,
    AccountGrantOffer, AccountGrantOfferEnvelope, AccountGrantRequest, AccountGrantResponse,
    AccountGrantScope,
};
use ferryx_remote_core::home_relay::HomeRelay;

pub const GRANT_TTL: Duration = Duration::from_secs(600);

/// Status for every grant delivery failure. Not 502: Cloudflare replaces a 502 body from the
/// origin with its own page, which strips the typed code and message the client shows.
const GRANT_DELIVERY_FAILURE_STATUS: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

/// Hard upper bound on in-memory rate-limiter and challenge maps so distinct keys cannot grow
/// without bound even within a single expiry window.
const RATE_TABLE_MAX_ENTRIES: usize = 4096;

/// Interval between amortized full-table sweeps of rate-limiter maps.
const RATE_TABLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Minimum spacing between capacity-triggered full-table sweeps so a flood of new keys at
/// capacity degrades to O(1) FIFO eviction instead of scanning every entry per request.
const RATE_TABLE_FULL_SWEEP_COOLDOWN: Duration = Duration::from_secs(1);

/// Interval between amortized full-table sweeps of open enrollment challenges (seconds).
const CHALLENGE_SWEEP_INTERVAL_SECS: u64 = 60;

#[derive(Default)]
struct RateTableMeta {
    order: VecDeque<String>,
    last_sweep: Option<Instant>,
}

#[derive(Default)]
struct ChallengeMeta {
    per_machine: HashMap<String, usize>,
    order: VecDeque<String>,
    last_sweep: Option<u64>,
}

/// Freshness window for determining machine online status from `last_seen_at`.
///
/// In Ferryx, daemons establish active presence through control channels and periodic
/// keepalives. When the account service is hosted separately or without a direct
/// in-memory handle to the relay's control-channel registry, machine liveness is
/// derived from the recency of `last_seen_at`.
///
/// A 300-second (5-minute) freshness window provides an optimal balance: it tolerates
/// transient network reconnects, relay restarts, and client backoff cycles (which typically
/// operate on 30-60 second intervals) without prematurely showing an active daemon as
/// OFFLINE, while reliably reporting machines offline after 5 minutes of silence.
pub const MACHINE_ONLINE_FRESHNESS_WINDOW_SECS: u64 = 300;

pub type MachineLivenessProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type MachineRevokedHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Asks the relay beside this account service for a machine's published home. It may read the
/// store, so it runs on a blocking thread and outside [`AccountState::read`].
pub type HomeRelayProbe = Arc<dyn Fn(&str) -> Option<HomeRelay> + Send + Sync>;

pub struct AccountState {
    pub data_dir: PathBuf,
    pub origin: String,
    pub relay_origin: String,
    pub deployment_mode: DeploymentMode,
    pub mailer: Arc<dyn Mailer>,
    pub login_requests_per_hour: u32,
    pub max_body_bytes: usize,
    /// Forwarding header the per-address limits trust, if the deployment opted in.
    pub proxy_headers: ProxyHeaders,
    http_client: reqwest::Client,
    login_attempts: Mutex<HashMap<String, Vec<Instant>>>,
    login_attempts_meta: Mutex<RateTableMeta>,
    onboarding_rates: Mutex<HashMap<String, Vec<Instant>>>,
    onboarding_rates_meta: Mutex<RateTableMeta>,
    /// Open enrollment challenges keyed by their nonce, so one machine may hold several and an
    /// attempt with a wrong nonce cannot reach, overwrite or consume another caller's challenge.
    challenges: Mutex<HashMap<String, EnrollChallenge>>,
    challenge_meta: Mutex<ChallengeMeta>,
    signing_key: Mutex<Option<Arc<SigningKey>>>,
    liveness_probe: Mutex<Option<MachineLivenessProbe>>,
    home_relay_probe: Mutex<Option<HomeRelayProbe>>,
    revoked_hook: Mutex<Option<MachineRevokedHook>>,
    sidebar_watches: Mutex<HashMap<String, tokio::sync::watch::Sender<i64>>>,
    pub mail_alerts: Arc<crate::mail_alerts::MailAlertState>,
    sync_watches: Mutex<HashMap<String, SyncWatchEntry>>,
    #[cfg(test)]
    sync_park_events: tokio::sync::watch::Sender<u64>,
}

struct SyncWatchEntry {
    parked: usize,
    #[cfg(test)]
    sleeping: usize,
    sender: Option<tokio::sync::watch::Sender<u64>>,
}

#[derive(Debug, Clone)]
struct EnrollChallenge {
    machine_id: String,
    expires_at: u64,
}

/// Unauthenticated enrollment challenges one address may open per onboarding rate window.
const ENROLL_CHALLENGE_PER_IP_PER_WINDOW: usize = 30;

/// Open challenges one machine id may hold. Past it a new one is refused rather than evicting
/// an older one, so load aimed at a machine id cannot push out the challenge that machine is
/// about to answer.
const ENROLL_CHALLENGES_PER_MACHINE: usize = 8;

/// Headless sign-in requests (each sends an approval email) one address may start per
/// onboarding rate window. The recipient is limited separately, like `login_request`.
const DEVICE_REQUEST_PER_IP_PER_WINDOW: usize = 10;

/// How long the account waits for the relay to answer a grant delivery. It must outlast the
/// relay's own wait for the daemon's acknowledgement (`GRANT_DELIVERY_TIMEOUT`, 10 s, in
/// `ferryx_remote_core::relay_protocol`): giving up first would roll back a grant the daemon has already
/// installed and answer `GRANT_DELIVERY_FAILED` for a pairing that worked.
const GRANT_DELIVERY_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const _: () = assert!(
    GRANT_DELIVERY_REQUEST_TIMEOUT.as_secs()
        > ferryx_remote_core::relay_protocol::GRANT_DELIVERY_TIMEOUT.as_secs()
);

fn parse_signing_key(bytes: &[u8]) -> Result<SigningKey, String> {
    let record: AccountSigningKeyRecord = serde_json::from_slice(bytes)
        .map_err(|error| format!("ACCOUNT_SIGNING_KEY_CORRUPT: {error}"))?;
    let secret_bytes = STANDARD
        .decode(&record.private_key)
        .map_err(|error| format!("ACCOUNT_SIGNING_KEY_INVALID: {error}"))?;
    let secret_arr: [u8; 32] = secret_bytes
        .as_slice()
        .try_into()
        .map_err(|_| "ACCOUNT_SIGNING_KEY_INVALID: private key must be 32 bytes".to_string())?;
    let key = SigningKey::from_bytes(&secret_arr);
    let public_str = STANDARD.encode(key.verifying_key().as_bytes());
    if public_str != record.public_key {
        return Err("ACCOUNT_SIGNING_KEY_MISMATCH: public key does not match private key".into());
    }
    Ok(key)
}

fn load_or_generate_account_signing_key(dir: &Path) -> Result<SigningKey, String> {
    let path = signing_key_path(dir);
    match std::fs::read(&path) {
        Ok(bytes) => return parse_signing_key(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Failed to read account signing key: {error}")),
    }

    let _guard = lock_account_dir(dir)
        .map_err(|error| format!("Failed to lock account directory for signing key: {error}"))?;

    match std::fs::read(&path) {
        Ok(bytes) => return parse_signing_key(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Failed to read account signing key: {error}")),
    }

    let key = SigningKey::generate(&mut rand::rngs::OsRng);
    let record = AccountSigningKeyRecord {
        public_key: STANDARD.encode(key.verifying_key().as_bytes()),
        private_key: STANDARD.encode(key.to_bytes()),
    };
    write_private_json(&path, &record)
        .map_err(|error| format!("Failed to persist account signing key: {error}"))?;
    Ok(key)
}

impl AccountState {
    pub fn new(
        data_dir: impl Into<PathBuf>,
        origin: impl Into<String>,
        mailer: Arc<dyn Mailer>,
    ) -> Self {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        Self {
            data_dir: data_dir.into(),
            origin: origin.into(),
            relay_origin: ferryx_remote_core::relay_url::DEFAULT_RELAY_URL.to_string(),
            deployment_mode: DeploymentMode::SelfHost,
            mailer,
            login_requests_per_hour: DEFAULT_LOGIN_REQUESTS_PER_HOUR,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            proxy_headers: ProxyHeaders::Untrusted,
            http_client,
            login_attempts: Mutex::new(HashMap::new()),
            login_attempts_meta: Mutex::new(RateTableMeta::default()),
            onboarding_rates: Mutex::new(HashMap::new()),
            onboarding_rates_meta: Mutex::new(RateTableMeta::default()),
            challenges: Mutex::new(HashMap::new()),
            challenge_meta: Mutex::new(ChallengeMeta::default()),
            signing_key: Mutex::new(None),
            liveness_probe: Mutex::new(None),
            home_relay_probe: Mutex::new(None),
            revoked_hook: Mutex::new(None),
            sidebar_watches: Mutex::new(HashMap::new()),
            mail_alerts: Arc::new(crate::mail_alerts::MailAlertState::from_env()),
            sync_watches: Mutex::new(HashMap::new()),
            #[cfg(test)]
            sync_park_events: tokio::sync::watch::channel(0).0,
        }
    }

    pub fn with_deployment_mode(mut self, deployment_mode: DeploymentMode) -> Self {
        self.deployment_mode = deployment_mode;
        self
    }

    /// True on a warm standby: the data directory carries the standby marker, so the account
    /// store is a read-only replica of the primary.
    pub fn is_read_only(&self) -> bool {
        super::store::store_sqlite::is_read_only(&self.data_dir)
    }

    pub fn with_liveness_probe(self, probe: MachineLivenessProbe) -> Self {
        *self.liveness_probe.lock() = Some(probe);
        self
    }

    pub fn set_liveness_probe(&self, probe: Option<MachineLivenessProbe>) {
        *self.liveness_probe.lock() = probe;
    }

    pub fn set_home_relay_probe(&self, probe: HomeRelayProbe) {
        *self.home_relay_probe.lock() = Some(probe);
    }

    /// The home to publish for `machine_id`; `None` on the canonical relay, and always `None`
    /// in a standalone account service.
    fn home_relay(&self, machine_id: &str) -> Option<HomeRelay> {
        let probe = self.home_relay_probe.lock().clone()?;
        probe(machine_id)
    }

    pub fn set_revoked_hook(&self, hook: Option<MachineRevokedHook>) {
        *self.revoked_hook.lock() = hook;
    }

    pub fn notify_machine_revoked(&self, machine_id: &str) {
        let hook = self.revoked_hook.lock().clone();
        if let Some(hook) = hook {
            hook(machine_id);
        }
    }

    pub fn is_machine_online(&self, machine: &MachineRecord, now: u64) -> bool {
        if let Some(ref probe) = *self.liveness_probe.lock() {
            if probe(&machine.machine_id) {
                return true;
            }
        }
        if machine.last_seen_at == 0 {
            return false;
        }
        machine.last_seen_at.abs_diff(now) <= MACHINE_ONLINE_FRESHNESS_WINDOW_SECS
    }

    pub fn machine_view(&self, record: &MachineRecord, now: u64) -> MachineViewResponse {
        let online = self.is_machine_online(record, now);
        MachineViewResponse::from_record(record, online)
    }

    /// Liveness for the device-key takeover at enroll. Only the relay's control-channel registry
    /// is trusted here: `last_seen_at` can still look fresh for a machine that just went away.
    /// Without that registry (a standalone `ferryx-account`) liveness is unknown, so every
    /// record counts as live and no record is ever taken over.
    pub fn is_machine_live_for_takeover(&self, machine: &MachineRecord) -> bool {
        self.liveness_probe
            .lock()
            .as_ref()
            .is_none_or(|probe| probe(&machine.machine_id))
    }

    pub fn signing_key(&self) -> Result<Arc<SigningKey>, String> {
        let mut guard = self.signing_key.lock();
        if let Some(key) = guard.as_ref() {
            return Ok(key.clone());
        }
        let key = load_or_generate_account_signing_key(&self.data_dir)?;
        let arc_key = Arc::new(key);
        *guard = Some(arc_key.clone());
        Ok(arc_key)
    }

    pub fn account_public_key(&self) -> String {
        let key = self
            .signing_key()
            .expect("account signing key must be available");
        STANDARD.encode(key.verifying_key().as_bytes())
    }

    pub fn with_relay_origin(mut self, relay_origin: impl Into<String>) -> Self {
        self.relay_origin = relay_origin.into();
        self
    }

    pub fn with_limits(mut self, per_hour: u32, max_body_bytes: usize) -> Self {
        self.login_requests_per_hour = per_hour;
        self.max_body_bytes = max_body_bytes;
        self
    }

    pub fn with_proxy_headers(mut self, proxy_headers: ProxyHeaders) -> Self {
        self.proxy_headers = proxy_headers;
        self
    }

    fn allow_rate_key(
        map: &mut HashMap<String, Vec<Instant>>,
        meta: &mut RateTableMeta,
        key: &str,
        limit: usize,
        window: Duration,
    ) -> bool {
        if limit == 0 {
            return false;
        }
        let now = Instant::now();
        let needs_periodic_sweep = meta
            .last_sweep
            .is_none_or(|last| now.saturating_duration_since(last) >= RATE_TABLE_SWEEP_INTERVAL);
        if needs_periodic_sweep {
            map.retain(|_, hits| {
                hits.retain(|at| now.saturating_duration_since(*at) < window);
                !hits.is_empty()
            });
            meta.order.retain(|k| map.contains_key(k));
            meta.last_sweep = Some(now);
        }
        if let Some(hits) = map.get_mut(key) {
            hits.retain(|at| now.saturating_duration_since(*at) < window);
            if hits.len() >= limit {
                return false;
            }
            hits.push(now);
            return true;
        }
        if map.len() >= RATE_TABLE_MAX_ENTRIES {
            let can_sweep_now = meta.last_sweep.is_none_or(|last| {
                now.saturating_duration_since(last) >= RATE_TABLE_FULL_SWEEP_COOLDOWN
            });
            if can_sweep_now {
                map.retain(|_, hits| {
                    hits.retain(|at| now.saturating_duration_since(*at) < window);
                    !hits.is_empty()
                });
                meta.order.retain(|k| map.contains_key(k));
                meta.last_sweep = Some(now);
            }
        }
        if map.len() >= RATE_TABLE_MAX_ENTRIES {
            let mut evicted = false;
            while let Some(candidate) = meta.order.pop_front() {
                if map.remove(&candidate).is_some() {
                    evicted = true;
                    break;
                }
            }
            if !evicted {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, hits)| hits.last().copied())
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_key);
                }
            }
        }
        if meta.order.len() > RATE_TABLE_MAX_ENTRIES.saturating_mul(2) {
            meta.order.retain(|k| map.contains_key(k));
        }
        let key_owned = key.to_string();
        meta.order.push_back(key_owned.clone());
        map.insert(key_owned, vec![now]);
        true
    }

    fn sweep_challenges_locked(
        challenges: &mut HashMap<String, EnrollChallenge>,
        meta: &mut ChallengeMeta,
        timestamp: u64,
    ) {
        challenges.retain(|_, challenge| challenge.expires_at > timestamp);
        meta.per_machine.clear();
        for challenge in challenges.values() {
            *meta
                .per_machine
                .entry(challenge.machine_id.clone())
                .or_insert(0) += 1;
        }
        meta.order.retain(|nonce| challenges.contains_key(nonce));
        meta.last_sweep = Some(timestamp);
    }

    fn allow_login_request(&self, email: &str) -> bool {
        let mut attempts = self.login_attempts.lock();
        let mut meta = self.login_attempts_meta.lock();
        Self::allow_rate_key(
            &mut attempts,
            &mut meta,
            email,
            self.login_requests_per_hour as usize,
            Duration::from_secs(3600),
        )
    }

    /// Sliding-window limiter for the onboarding endpoints (machine-request create per IP,
    /// lookup per user). Records the attempt only when it is allowed.
    pub(crate) fn allow_onboarding_rate(&self, key: &str, limit: usize, window: Duration) -> bool {
        let mut rates = self.onboarding_rates.lock();
        let mut meta = self.onboarding_rates_meta.lock();
        Self::allow_rate_key(&mut rates, &mut meta, key, limit, window)
    }

    /// Opens a challenge for `machine_id`, or `None` when that machine already holds
    /// `ENROLL_CHALLENGES_PER_MACHINE` open ones.
    fn open_challenge(&self, machine_id: &str) -> Option<AccountEnrollChallenge> {
        let nonce = random_token();
        let timestamp = now_secs();
        let expires_at = timestamp + 120;
        let mut challenges = self.challenges.lock();
        let mut meta = self.challenge_meta.lock();
        let needs_periodic_sweep = meta
            .last_sweep
            .is_none_or(|last| timestamp.saturating_sub(last) >= CHALLENGE_SWEEP_INTERVAL_SECS);
        if needs_periodic_sweep {
            Self::sweep_challenges_locked(&mut challenges, &mut meta, timestamp);
        }
        let open_for_machine = meta.per_machine.get(machine_id).copied().unwrap_or(0);
        if open_for_machine >= ENROLL_CHALLENGES_PER_MACHINE {
            Self::sweep_challenges_locked(&mut challenges, &mut meta, timestamp);
            if meta.per_machine.get(machine_id).copied().unwrap_or(0)
                >= ENROLL_CHALLENGES_PER_MACHINE
            {
                return None;
            }
        }
        if challenges.len() >= RATE_TABLE_MAX_ENTRIES {
            let can_sweep_now = meta
                .last_sweep
                .is_none_or(|last| timestamp.saturating_sub(last) >= 1);
            if can_sweep_now {
                Self::sweep_challenges_locked(&mut challenges, &mut meta, timestamp);
            }
        }
        if challenges.len() >= RATE_TABLE_MAX_ENTRIES {
            let mut evicted_machine: Option<String> = None;
            while let Some(candidate) = meta.order.pop_front() {
                if let Some(removed) = challenges.remove(&candidate) {
                    evicted_machine = Some(removed.machine_id);
                    break;
                }
            }
            if evicted_machine.is_none() {
                if let Some(oldest_key) = challenges
                    .iter()
                    .min_by_key(|(_, challenge)| challenge.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    if let Some(removed) = challenges.remove(&oldest_key) {
                        evicted_machine = Some(removed.machine_id);
                    }
                }
            }
            if let Some(evicted_machine_id) = evicted_machine {
                if let Some(count) = meta.per_machine.get_mut(&evicted_machine_id) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        meta.per_machine.remove(&evicted_machine_id);
                    }
                }
            }
        }
        if meta.order.len() > RATE_TABLE_MAX_ENTRIES.saturating_mul(2) {
            meta.order.retain(|n| challenges.contains_key(n));
        }
        challenges.insert(
            nonce.clone(),
            EnrollChallenge {
                machine_id: machine_id.to_string(),
                expires_at,
            },
        );
        meta.order.push_back(nonce.clone());
        *meta.per_machine.entry(machine_id.to_string()).or_insert(0) += 1;
        Some(AccountEnrollChallenge {
            nonce,
            timestamp,
            audience: self.origin.clone(),
            expires_at,
        })
    }

    /// Consumes the challenge only when `nonce` names one opened for `machine_id`; any other
    /// attempt leaves every open challenge in place.
    fn take_challenge(&self, machine_id: &str, nonce: &str, now: u64) -> bool {
        let mut challenges = self.challenges.lock();
        if !challenges
            .get(nonce)
            .is_some_and(|challenge| challenge.machine_id == machine_id)
        {
            return false;
        }
        let mut meta = self.challenge_meta.lock();
        let Some(removed) = challenges.remove(nonce) else {
            return false;
        };
        if let Some(count) = meta.per_machine.get_mut(&removed.machine_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                meta.per_machine.remove(&removed.machine_id);
            }
        }
        removed.expires_at > now
    }

    fn load_inner(&self) -> Result<AccountStore, String> {
        AccountStore::load(&self.data_dir)
    }

    #[cfg(not(feature = "test-support"))]
    pub(crate) fn load(&self) -> Result<AccountStore, String> {
        self.load_inner()
    }

    #[cfg(feature = "test-support")]
    pub fn load(&self) -> Result<AccountStore, String> {
        self.load_inner()
    }

    /// Subscribes to `user_id`'s sidebar revision. The registry is bounded like the rate maps:
    /// when it is full, entries without a reader go first, then any entry, whose parked readers
    /// wake and re-read the store.
    pub(crate) fn subscribe_sidebar(&self, user_id: &str) -> tokio::sync::watch::Receiver<i64> {
        let mut watches = self.sidebar_watches.lock();
        if let Some(sender) = watches.get(user_id) {
            return sender.subscribe();
        }
        if watches.len() >= RATE_TABLE_MAX_ENTRIES {
            watches.retain(|_, sender| sender.receiver_count() > 0);
        }
        if watches.len() >= RATE_TABLE_MAX_ENTRIES {
            if let Some(evicted) = watches.keys().next().cloned() {
                watches.remove(&evicted);
            }
        }
        let (sender, receiver) = tokio::sync::watch::channel(0);
        watches.insert(user_id.to_string(), sender);
        receiver
    }

    /// Wakes every reader parked on `user_id`; called only after the write committed.
    pub(crate) fn notify_sidebar(&self, user_id: &str, revision: i64) {
        let mut watches = self.sidebar_watches.lock();
        if let Some(sender) = watches.get(user_id) {
            sender.send_replace(revision);
            if sender.receiver_count() == 0 {
                watches.remove(user_id);
            }
        }
    }

    /// Drops `user_id`'s entry once its last reader is gone.
    pub(crate) fn release_sidebar_watch(&self, user_id: &str) {
        let mut watches = self.sidebar_watches.lock();
        if watches
            .get(user_id)
            .is_some_and(|sender| sender.receiver_count() == 0)
        {
            watches.remove(user_id);
        }
    }

    /// Removes `user_id`'s entry; dropping its sender wakes every parked reader.
    pub(crate) fn close_sidebar_watch(&self, user_id: &str) {
        self.sidebar_watches.lock().remove(user_id);
    }

    #[cfg(test)]
    pub(crate) fn sidebar_watch_count(&self) -> usize {
        self.sidebar_watches.lock().len()
    }

    #[cfg(test)]
    pub(crate) fn sidebar_receivers(&self, user_id: &str) -> usize {
        self.sidebar_watches
            .lock()
            .get(user_id)
            .map_or(0, |sender| sender.receiver_count())
    }

    /// Reserves a long-poll waiter slot for `user_id` (capped at
    /// [`super::browser_sync::MAX_SYNC_PARKED_WAITERS_PER_USER`] per account) and, when
    /// `subscribe` is true, subscribes to `user_id`'s browser sync watch. Returns `None` when
    /// the cap is reached so the caller can answer `429`.
    pub(crate) fn try_park_browser_sync(
        &self,
        user_id: &str,
        subscribe: bool,
    ) -> Option<Option<tokio::sync::watch::Receiver<u64>>> {
        let receiver = {
            let mut watches = self.sync_watches.lock();
            if let Some(entry) = watches.get_mut(user_id) {
                if entry.parked >= super::browser_sync::MAX_SYNC_PARKED_WAITERS_PER_USER {
                    return None;
                }
                entry.parked += 1;
                if subscribe {
                    let sender = entry
                        .sender
                        .get_or_insert_with(|| tokio::sync::watch::channel(0).0);
                    Some(sender.subscribe())
                } else {
                    None
                }
            } else {
                if watches.len() >= RATE_TABLE_MAX_ENTRIES {
                    watches.retain(|_, entry| entry.parked > 0);
                }
                if watches.len() >= RATE_TABLE_MAX_ENTRIES {
                    return None;
                }
                let (sender, receiver) = if subscribe {
                    let (sender, receiver) = tokio::sync::watch::channel(0);
                    (Some(sender), Some(receiver))
                } else {
                    (None, None)
                };
                watches.insert(
                    user_id.to_string(),
                    SyncWatchEntry {
                        parked: 1,
                        #[cfg(test)]
                        sleeping: 0,
                        sender,
                    },
                );
                receiver
            }
        };
        #[cfg(test)]
        self.sync_park_events
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        Some(receiver)
    }

    /// Wakes every browser sync long-poll parked on `user_id`; called only after the write
    /// transaction committed.
    pub(crate) fn notify_browser_sync(&self, user_id: &str) {
        let mut watches = self.sync_watches.lock();
        if let Some(entry) = watches.get(user_id) {
            if let Some(sender) = entry.sender.as_ref() {
                sender.send_modify(|generation| *generation = generation.wrapping_add(1));
            }
            if entry.parked == 0 {
                watches.remove(user_id);
            }
        }
    }

    /// Releases one parked browser sync waiter slot for `user_id`, removing the map entry once
    /// the last waiter leaves.
    pub(crate) fn release_browser_sync_park(&self, user_id: &str) {
        {
            let mut watches = self.sync_watches.lock();
            if let Some(entry) = watches.get_mut(user_id) {
                entry.parked = entry.parked.saturating_sub(1);
                if entry.parked == 0 {
                    watches.remove(user_id);
                }
            }
        }
        #[cfg(test)]
        self.sync_park_events
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Drops `user_id`'s browser sync watch sender so every parked long-poll wakes immediately
    /// (used on account deletion). Active waiter slots stay counted until their guards drop.
    pub(crate) fn close_browser_sync_watch(&self, user_id: &str) {
        let mut watches = self.sync_watches.lock();
        if let Some(entry) = watches.get_mut(user_id) {
            entry.sender = None;
            if entry.parked == 0 {
                watches.remove(user_id);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn browser_sync_watch_count(&self) -> usize {
        self.sync_watches.lock().len()
    }

    #[cfg(test)]
    pub(crate) fn browser_sync_parked(&self, user_id: &str) -> usize {
        self.sync_watches
            .lock()
            .get(user_id)
            .map_or(0, |entry| entry.parked)
    }

    #[cfg(test)]
    pub(crate) fn browser_sync_receivers(&self, user_id: &str) -> usize {
        self.sync_watches
            .lock()
            .get(user_id)
            .and_then(|entry| entry.sender.as_ref())
            .map_or(0, |sender| sender.receiver_count())
    }

    #[cfg(test)]
    pub(crate) fn note_browser_sync_sleeping(&self, user_id: &str) {
        {
            let mut watches = self.sync_watches.lock();
            if let Some(entry) = watches.get_mut(user_id) {
                entry.sleeping += 1;
            }
        }
        self.sync_park_events
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    #[cfg(test)]
    pub(crate) fn unnote_browser_sync_sleeping(&self, user_id: &str) {
        let mut watches = self.sync_watches.lock();
        if let Some(entry) = watches.get_mut(user_id) {
            entry.sleeping = entry.sleeping.saturating_sub(1);
        }
    }

    #[cfg(test)]
    pub(crate) fn browser_sync_sleeping(&self, user_id: &str) -> usize {
        self.sync_watches
            .lock()
            .get(user_id)
            .map_or(0, |entry| entry.sleeping)
    }

    #[cfg(test)]
    pub(crate) async fn wait_browser_sync_sleeping(&self, user_id: &str, expected: usize) {
        let mut events = self.sync_park_events.subscribe();
        loop {
            if self.browser_sync_sleeping(user_id) == expected {
                return;
            }
            events.changed().await.expect("sync park watch stays open");
        }
    }

    fn mutate_inner<T>(
        &self,
        change: impl FnOnce(&mut AccountStore) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        AccountStore::mutate_transaction(&self.data_dir, change)
    }

    #[cfg(not(feature = "test-support"))]
    pub(crate) fn mutate<T>(
        &self,
        change: impl FnOnce(&mut AccountStore) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        self.mutate_inner(change)
    }

    #[cfg(feature = "test-support")]
    pub fn mutate<T>(
        &self,
        change: impl FnOnce(&mut AccountStore) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        self.mutate_inner(change)
    }

    fn read<T>(
        &self,
        read: impl FnOnce(&AccountStore) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let store = self.load().map_err(ApiError::internal)?;
        read(&store)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub details: Option<serde_json::Value>,
}

impl From<String> for ApiError {
    fn from(error: String) -> Self {
        if error.starts_with(super::store::store_sqlite::READ_ONLY_ERROR_CODE) {
            return Self::read_only();
        }
        Self::internal(error)
    }
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }

    /// Attaches the structured `details` object clients branch on (AGENTS.md: no regex matching
    /// on error strings). Omitted from the wire body when absent.
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", message)
    }

    /// A warm-standby relay serves account reads from its replica and refuses every write
    /// until a failover promotes it, so two writable account databases never coexist.
    pub fn read_only() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ACCOUNT_STORE_READ_ONLY",
            "this relay is a read-only standby; account changes are accepted only by the primary",
        )
        .with_details(serde_json::json!({ "role": "standby" }))
    }

    fn unauthorized(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code, message)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorBody {
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<serde_json::Value>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorBody {
                code: self.code,
                message: self.message,
                details: self.details,
            }),
        )
            .into_response()
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPublicKeyResponse {
    pub public_key: String,
}

pub async fn get_public_key(
    State(state): State<Arc<AccountState>>,
) -> Result<Json<AccountPublicKeyResponse>, ApiError> {
    let key = state
        .signing_key()
        .map_err(|error| ApiError::internal(format!("signing key unavailable: {error}")))?;
    Ok(Json(AccountPublicKeyResponse {
        public_key: STANDARD.encode(key.verifying_key().as_bytes()),
    }))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountIdentityResponse {
    pub account_id: String,
}

pub async fn get_me(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
) -> Result<Json<AccountIdentityResponse>, ApiError> {
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        Ok(AccountIdentityResponse {
            account_id: user.user_id,
        })
    })
    .await
    .map(Json)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountHealthResponse {
    pub ok: bool,
}

/// Cheap, side-effect-free probe so a client can tell whether this origin serves the account API.
pub async fn health_check() -> Json<AccountHealthResponse> {
    Json(AccountHealthResponse { ok: true })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginRequestBody {
    pub email: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginRequestResponse {
    pub login_handle: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginPollBody {
    pub login_handle: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginPollResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginConsumeBody {
    pub code: String,
}

/// The code an emailed sign-in link carries, as its query and as the confirmation form.
#[derive(Deserialize)]
pub struct LoginLinkQuery {
    #[serde(default)]
    pub code: String,
}

#[derive(Deserialize)]
pub struct ApproveGuideQuery {
    #[serde(default)]
    pub code: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginConsumeResponse {
    pub token: String,
    pub account_id: String,
    pub email: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentCodeResponse {
    pub code: String,
    pub expires_at: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineViewResponse {
    pub machine_record_id: String,
    pub machine_id: String,
    pub display_name: String,
    pub public_key: String,
    pub attach_public_key: String,
    pub relay_origin: String,
    pub platform: String,
    pub online: bool,
    pub enrollment_epoch: u64,
    pub last_seen_at: u64,
    pub enrolled_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    /// Whether the listing caller owns this machine. A team admin's list also carries its
    /// teammates' machines, which it may manage but never pair with (grants are owner-only), so
    /// a client that pairs from the list skips rows marked `false`. Set only by the list route.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by_caller: Option<bool>,
    /// Set only by the list route.
    #[serde(flatten)]
    pub home: Option<HomeRelay>,
}

impl MachineViewResponse {
    pub fn from_record(record: &MachineRecord, online: bool) -> Self {
        Self {
            machine_record_id: record.machine_record_id.clone(),
            machine_id: record.machine_id.clone(),
            display_name: record.display_name.clone(),
            public_key: record.public_key.clone(),
            attach_public_key: record.attach_public_key.clone(),
            relay_origin: record.relay_origin.clone(),
            platform: record.platform.clone(),
            online,
            enrollment_epoch: record.enrollment_epoch,
            last_seen_at: record.last_seen_at,
            enrolled_at: record.enrolled_at,
            device_key: record.device_key.clone(),
            owned_by_caller: None,
            home: None,
        }
    }
}

pub fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    value
        .strip_prefix("Bearer ")
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

fn require_user(state: &AccountState, headers: &HeaderMap) -> Result<UserRecord, ApiError> {
    let token = bearer(headers)
        .ok_or_else(|| ApiError::unauthorized("UNAUTHORIZED", "missing bearer token"))?;
    let now = now_secs();
    let hash = token_hash(&token);
    super::store::store_sqlite::lease_read(&state.data_dir, |conn| {
        super::store::store_sqlite::codec::load_user_for_session_hash(conn, &hash, now)
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::unauthorized("UNAUTHORIZED", "unknown or expired session"))
    })
}

pub fn authenticate_user(
    state: &AccountState,
    headers: &HeaderMap,
) -> Result<UserRecord, ApiError> {
    require_user(state, headers)
}

pub fn try_machine_for_owner(
    state: &AccountState,
    user_id: &str,
    machine_id: &str,
) -> Result<Option<MachineRecord>, ApiError> {
    super::store::store_sqlite::lease_read(&state.data_dir, |conn| {
        super::store::store_sqlite::codec::load_machine_for_owner(conn, user_id, machine_id)
            .map_err(ApiError::internal)
    })
}

/// Looks up an enrolled machine by the daemon's own machine id, regardless of owner.
///
/// The relay's control-channel admission uses this: on an account-enabled relay a machine
/// that enrolled itself with its account may open its control tunnel using the machine key
/// it enrolled, without the operator having to hand out a static enrollment token for it.
/// Ownership is proven by the exact `machine_id` + `public_key` pair recorded at enrollment.
pub fn enrolled_machine_by_id(state: &AccountState, machine_id: &str) -> Option<MachineRecord> {
    try_enrolled_machine_by_id(state, machine_id).ok().flatten()
}

/// Looks up an enrolled machine by machine id, propagating any underlying store read error.
///
/// Used by relay control admission when billing evaluation is enabled so that a store read
/// failure fails closed rather than bypassing entitlement checks.
pub fn try_enrolled_machine_by_id(
    state: &AccountState,
    machine_id: &str,
) -> Result<Option<MachineRecord>, ApiError> {
    super::store::store_sqlite::lease_read(&state.data_dir, |conn| {
        super::store::store_sqlite::codec::load_machine_by_id(conn, machine_id)
            .map_err(ApiError::internal)
    })
}

/// How often the relay refreshes `last_seen_at` while a machine's control channel stays open.
pub const MACHINE_TOUCH_INTERVAL: Duration = Duration::from_secs(120);

/// A machine whose `last_seen_at` is younger than this is not written again, so a reconnect
/// storm does not become a write storm.
pub const MACHINE_TOUCH_MIN_GAP_SECS: u64 = 60;

/// Records that `machine_id` was seen at `now` with one targeted row update, never loading or
/// rewriting the whole store. Returns whether a row changed (false for an unknown machine or one
/// touched under [`MACHINE_TOUCH_MIN_GAP_SECS`] ago). A read-only replica refuses with
/// `ACCOUNT_STORE_READ_ONLY`. Blocking: callers run it off the async runtime.
pub fn touch_enrolled_machine(
    state: &AccountState,
    machine_id: &str,
    now: u64,
) -> Result<bool, String> {
    super::store::store_sqlite::lease_transaction(&state.data_dir, |tx| {
        tx.execute(
            "UPDATE machines SET last_seen_at = ?1 WHERE machine_id = ?2 AND last_seen_at <= ?3",
            rusqlite::params![
                i64::try_from(now).unwrap_or(i64::MAX),
                machine_id,
                i64::try_from(now.saturating_sub(MACHINE_TOUCH_MIN_GAP_SECS)).unwrap_or(i64::MAX)
            ],
        )
        .map(|changed| changed > 0)
        .map_err(|error| format!("Failed to record machine last_seen_at: {error}"))
    })
}

/// Backfills `device_key` on an already-enrolled machine record when that record has none
/// (`device_key IS NULL`). Machines enrolled before device keys existed never re-enroll, so
/// control-channel admission fills the column once and allows a later reinstall to take over
/// that record instead of creating a duplicate.
///
/// Ignores malformed keys (via [`accepted_device_key`]), never overwrites a non-NULL key, and
/// matches by `(machine_id, user_id, public_key)` so revoked records (removed from `machines`)
/// and mismatched identities are never touched. Runs a targeted single-row `UPDATE` without
/// reloading or rewriting the store. A read-only replica refuses with `ACCOUNT_STORE_READ_ONLY`.
/// Blocking: callers run it off the async runtime.
pub fn backfill_enrolled_machine_device_key(
    state: &AccountState,
    machine_id: &str,
    owner_user_id: &str,
    public_key: &str,
    raw_device_key: &str,
) -> Result<bool, String> {
    let Some(device_key) = accepted_device_key(Some(raw_device_key)) else {
        return Ok(false);
    };
    super::store::store_sqlite::lease_transaction(&state.data_dir, |tx| {
        if !super::store::store_sqlite::codec::column_exists(tx, "machines", "device_key")? {
            return Ok(false);
        }
        tx.execute(
            "UPDATE machines SET device_key = ?1 \
             WHERE machine_id = ?2 AND user_id = ?3 AND public_key = ?4 AND device_key IS NULL",
            rusqlite::params![device_key, machine_id, owner_user_id, public_key],
        )
        .map(|changed| changed > 0)
        .map_err(|error| format!("Failed to backfill machine device_key: {error}"))
    })
}

pub async fn parse_json<T: for<'de> Deserialize<'de>>(body: Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(&body)
        .map_err(|error| ApiError::new(StatusCode::BAD_REQUEST, "BAD_REQUEST", error.to_string()))
}

/// Runs a synchronous account-store operation on a blocking thread (`ferryx_foundation::blocking::run_blocking`)
/// and flattens the join failure into an internal `ApiError`.
pub(crate) async fn run_account_blocking<T, F>(operation: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
{
    ferryx_foundation::blocking::run_blocking(move || Ok(operation()))
        .await
        .map_err(|error| ApiError::internal(format!("account blocking task failed: {error}")))?
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuthRequestBody {
    pub email: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuthResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevicePollRequestBody {
    pub device_code: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevicePollResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enrollment_code: Option<String>,
    /// An account session for the approving user, minted with the enrollment code so a
    /// headless machine can later ask for grants on its sibling machines (supervisor failover)
    /// without a user-exported `FERRYX_ACCOUNT_SESSION_TOKEN`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DeviceApproveQuery {
    pub code: String,
    pub token: String,
}

pub async fn device_request(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    peer: Peer,
    body: Bytes,
) -> Result<Json<DeviceAuthResponse>, ApiError> {
    let request: DeviceAuthRequestBody = parse_json(body).await?;
    let email = normalize_email(&request.email);
    if email.is_empty() || !email.contains('@') {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
            "valid email is required",
        ));
    }
    // Every request mails an approval link, so it is throttled like `login_request`: per
    // address it asks from, and per recipient, with the recipient budget kept apart from
    // the magic-link one.
    let ip = super::machine_requests::requester_ip(&headers, peer, state.proxy_headers);
    if !state.allow_onboarding_rate(
        &format!("device-request:{ip}"),
        DEVICE_REQUEST_PER_IP_PER_WINDOW,
        super::machine_requests::RATE_WINDOW,
    ) || !state.allow_login_request(&format!("device:{email}"))
    {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "DEVICE_RATE_LIMITED",
            "too many sign-in requests; wait a few minutes and try again",
        ));
    }
    let device_code = random_token();
    let mut rng = rand::rngs::OsRng;
    let chars: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut part1 = String::new();
    let mut part2 = String::new();
    for _ in 0..4 {
        part1.push(chars[rand::Rng::gen_range(&mut rng, 0..chars.len())] as char);
        part2.push(chars[rand::Rng::gen_range(&mut rng, 0..chars.len())] as char);
    }
    let user_code = format!("{part1}-{part2}");
    let origin = state.origin.trim_end_matches('/');
    let verification_uri = format!("{origin}/approve");
    let email_token = random_token();
    let email_token_hash = token_hash(&email_token);
    let email_approve_url =
        format!("{origin}/api/account/v1/device/approve?code={user_code}&token={email_token}");
    let device_code_hash = token_hash(&device_code);
    let record_user_code = user_code.clone();
    let blocking_state = Arc::clone(&state);
    // Mail delivery and the store write are both blocking.
    run_account_blocking(move || {
        blocking_state
            .mailer
            .send_approval_link(&email, &email_approve_url)
            .map_err(|e| {
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "MAIL_FAILED",
                    e.to_string(),
                )
            })?;
        let expires_at = now_secs() + 900;
        blocking_state.mutate(|store| {
            store.device_auths.retain(|_, d| d.expires_at > now_secs());
            store.device_auths.insert(
                device_code_hash.clone(),
                crate::store::DeviceAuthRecord {
                    device_code_hash,
                    user_code: record_user_code,
                    email,
                    email_token_hash,
                    enrollment_code: None,
                    expires_at,
                },
            );
            Ok(())
        })
    })
    .await?;

    Ok(Json(DeviceAuthResponse {
        device_code,
        user_code,
        verification_uri,
        expires_in: 900,
        interval: 2,
    }))
}

pub async fn device_poll(
    State(state): State<Arc<AccountState>>,
    body: Bytes,
) -> Result<Json<DevicePollResponse>, ApiError> {
    let request: DevicePollRequestBody = parse_json(body).await?;
    let now = now_secs();
    let code_hash = token_hash(&request.device_code);
    run_account_blocking(move || device_poll_blocking(&state, &code_hash, now))
        .await
        .map(Json)
}

fn device_poll_blocking(
    state: &AccountState,
    code_hash: &str,
    now: u64,
) -> Result<DevicePollResponse, ApiError> {
    // A pending device is polled every few seconds for minutes, so the common answer is served
    // from a read and takes no write lock; only expiry and approval change the store.
    let pending = state.read(|store| {
        Ok(store
            .device_auths
            .get(code_hash)
            .is_some_and(|record| record.expires_at > now && record.enrollment_code.is_none()))
    })?;
    if pending {
        return Ok(DevicePollResponse {
            status: "authorization_pending".into(),
            enrollment_code: None,
            session_token: None,
        });
    }
    state.mutate(|store| {
        let record = store.device_auths.get(code_hash).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "DEVICE_CODE_INVALID",
                "invalid code",
            )
        })?;
        if record.expires_at <= now {
            store.device_auths.remove(code_hash);
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "DEVICE_CODE_EXPIRED",
                "expired",
            ));
        }
        if let Some(ref enrollment_code) = record.enrollment_code {
            let code = enrollment_code.clone();
            let email = record.email.clone();
            store.device_auths.remove(code_hash);
            let session_token = store
                .user_by_email(&email)
                .map(|user| user.user_id.clone())
                .map(|user_id| {
                    let bearer_token = random_token();
                    store.sessions.insert(
                        token_hash(&bearer_token),
                        SessionRecord {
                            user_id,
                            expires_at: now + SESSION_TTL.as_secs(),
                        },
                    );
                    bearer_token
                });
            Ok(DevicePollResponse {
                status: "approved".into(),
                enrollment_code: Some(code),
                session_token,
            })
        } else {
            Ok(DevicePollResponse {
                status: "authorization_pending".into(),
                enrollment_code: None,
                session_token: None,
            })
        }
    })
}

/// Whether the request is a browser navigation, which gets a branded page instead of the
/// structured `{ code, message }` body an API client parses.
fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"))
}

fn approval_response(html: bool, result: Result<String, ApiError>) -> Response {
    match result {
        Ok(page) => axum::response::Html(page).into_response(),
        Err(error) if html => (
            error.status,
            axum::response::Html(approval_error_page(&error)),
        )
            .into_response(),
        Err(error) => error.into_response(),
    }
}

/// `GET` handler for the emailed approval link. It only shows the code the computer displays and a
/// button that `POST`s the approval: mail scanners and link previews open links on their own, so
/// a plain `GET` must never approve. Nothing here signs the browser in.
pub async fn device_approve_page(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<DeviceApproveQuery>,
) -> Response {
    approval_response(
        wants_html(&headers),
        device_approve_get(State(state), query).await,
    )
}

/// `POST` handler behind the confirmation page's button. The emailed token in the form is the
/// per-request secret, so a cross-site form cannot approve a request it was never mailed.
pub async fn device_approve_submit(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    form: Result<axum::extract::Form<DeviceApproveQuery>, axum::extract::rejection::FormRejection>,
) -> Response {
    let result = match form {
        Ok(axum::extract::Form(query)) => device_approve_post(State(state), query).await,
        Err(rejection) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
            rejection.to_string(),
        )),
    };
    approval_response(wants_html(&headers), result)
}

/// The user code and the hash of the emailed token an approval link carries.
fn approval_link_parts(query: &DeviceApproveQuery) -> Result<(String, String), ApiError> {
    let token_clean = query.token.trim();
    if token_clean.is_empty() {
        return Err(ApiError::unauthorized(
            "EMAIL_TOKEN_REQUIRED",
            "email verification token is required",
        ));
    }
    Ok((query.code.trim().to_uppercase(), token_hash(token_clean)))
}

/// The live device authorization an approval link names, proven by its emailed token: its store
/// key, the email it was requested for, and whether it is already approved.
fn emailed_device_auth(
    store: &AccountStore,
    user_code: &str,
    email_token_hash: &str,
    now: u64,
) -> Result<(String, String, bool), ApiError> {
    let (key, record) = store
        .device_auths
        .iter()
        .find(|(_, record)| record.user_code == user_code && record.expires_at > now)
        .ok_or_else(|| {
            ApiError::unauthorized("EMAIL_TOKEN_INVALID", "email token is invalid or expired")
        })?;
    if record.email_token_hash != email_token_hash {
        return Err(ApiError::unauthorized(
            "EMAIL_TOKEN_INVALID",
            "invalid email token",
        ));
    }
    Ok((
        key.clone(),
        record.email.clone(),
        record.enrollment_code.is_some(),
    ))
}

/// Checks the emailed link without changing anything and renders the confirmation page (or the
/// success page when the request is already approved).
pub async fn device_approve_get(
    State(state): State<Arc<AccountState>>,
    query: DeviceApproveQuery,
) -> Result<String, ApiError> {
    let (user_code, email_token_hash) = approval_link_parts(&query)?;
    let lookup_code = user_code.clone();
    let approved = run_account_blocking(move || {
        let now = now_secs();
        state.read(|store| {
            emailed_device_auth(store, &lookup_code, &email_token_hash, now)
                .map(|(_, _, approved)| approved)
        })
    })
    .await?;
    if approved {
        return Ok(approval_success_page());
    }
    // Both values are proven by now: the code matched a stored user code and the token matched
    // its stored hash, so neither carries markup into the page.
    Ok(approval_confirm_page(&user_code, query.token.trim()))
}

/// Approves the device authorization the emailed link names: creates the account on first use
/// and stamps the enrollment code the polling CLI collects. Approving twice changes nothing.
pub async fn device_approve_post(
    State(state): State<Arc<AccountState>>,
    query: DeviceApproveQuery,
) -> Result<String, ApiError> {
    let (user_code, email_token_hash) = approval_link_parts(&query)?;
    run_account_blocking(move || {
        let now = now_secs();
        state.mutate(|store| {
            let (found_key, email, approved) =
                emailed_device_auth(store, &user_code, &email_token_hash, now)?;
            if approved {
                return Ok(());
            }
            let user_id = store
                .users
                .values()
                .find(|u| u.email == email)
                .map(|u| u.user_id.clone())
                .unwrap_or_else(|| {
                    let uid = format!("usr_{}", &random_token()[..16]);
                    store.users.insert(
                        uid.clone(),
                        crate::store::UserRecord {
                            user_id: uid.clone(),
                            email,
                            created_at: now,
                        },
                    );
                    uid
                });

            let enrollment_code = random_token();
            store.enrollment_codes.insert(
                token_hash(&enrollment_code),
                crate::store::EnrollmentCodeRecord {
                    user_id,
                    account_origin: state.origin.clone(),
                    expires_at: now + 600,
                    ..Default::default()
                },
            );

            if let Some(record) = store.device_auths.get_mut(&found_key) {
                record.enrollment_code = Some(enrollment_code);
            }
            Ok(())
        })
    })
    .await?;

    Ok(approval_success_page())
}

/// Shared shell for the pages a browser can land on from the emailed link. Self-contained and
/// mobile-first: this is opened from a phone mail client, with no session and no app shell around
/// it. Cardless full-viewport dot-matrix stage matching `/approve`, dark- and light-mode aware.
fn approval_document(title: &str, tone: &str, badge: &str, body: &str) -> String {
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover"/>
<meta name="color-scheme" content="dark light"/>
<meta name="robots" content="noindex,nofollow"/>
<title>{title} · Ferryx</title>
<style>
:root{{--bg:#0a0a0a;--bg-rgb:10,10,10;--fg:#f5f5f5;--fg-rgb:245,245,245;--fg-2:#a1a1a1;--fg-3:#858585;--line:rgba(255,255,255,.12);--dot-a:.16;--acc:#86efac;--acc-rgb:134,239,172;--on-acc:#0a0a0a;--halo-a:.18;--wave-a:.68}}
[data-tone="warning"]{{--acc:#fbbf24;--acc-rgb:251,191,36;--on-acc:#0a0a0a;--halo-a:.15;--wave-a:.52}}
@media (prefers-color-scheme:light){{
:root{{--bg:#ffffff;--bg-rgb:255,255,255;--fg:#0a0a0a;--fg-rgb:10,10,10;--fg-2:#52525b;--fg-3:#63636d;--line:rgba(10,10,10,.12);--dot-a:.14;--acc:#166534;--acc-rgb:22,101,52;--on-acc:#ffffff;--halo-a:.14;--wave-a:.48}}
[data-tone="warning"]{{--acc:#92400e;--acc-rgb:146,64,14;--on-acc:#ffffff;--halo-a:.12;--wave-a:.42}}
}}
*{{box-sizing:border-box}}
html,body{{margin:0;padding:0;min-height:100%;background:var(--bg);color:var(--fg)}}
body{{font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;-webkit-font-smoothing:antialiased;line-height:1.6}}
::selection{{background:rgba(var(--acc-rgb),.24);color:var(--fg)}}
.stage{{position:relative;isolation:isolate;min-height:100dvh;width:100%;display:grid;place-items:center;overflow-x:clip;padding:max(4.5rem,env(safe-area-inset-top,0px)) max(1rem,env(safe-area-inset-right,0px)) max(3.5rem,env(safe-area-inset-bottom,0px)) max(1rem,env(safe-area-inset-left,0px))}}
@media (min-width:600px){{.stage{{padding-top:max(5.5rem,env(safe-area-inset-top,0px));padding-bottom:max(4.5rem,env(safe-area-inset-bottom,0px))}}}}
.grid-bg{{position:fixed;inset:0;z-index:0;pointer-events:none;overflow:hidden}}
.grid-svg{{display:block;width:100%;height:100%}}
.dot-base{{fill:rgba(var(--fg-rgb),var(--dot-a))}}
.dot-lit{{fill:rgba(var(--acc-rgb),var(--wave-a))}}
.wave-ring{{transform-origin:720px 396px;opacity:.32;transform:scale(.42)}}
.vignette{{position:fixed;inset:0;z-index:1;pointer-events:none;background:radial-gradient(closest-side at 50% 44%,rgba(var(--bg-rgb),0) 38%,rgba(var(--bg-rgb),.88) 100%)}}
.mid{{position:relative;z-index:2;width:100%;max-width:22.5rem;display:flex;flex-direction:column;align-items:center;text-align:center;gap:1.5rem}}
@media (min-width:600px){{.mid{{gap:1.75rem}}}}
.mark-wrap{{position:relative;display:grid;place-items:center;width:4.75rem;height:4.75rem}}
@media (min-width:600px){{.mark-wrap{{width:5.25rem;height:5.25rem}}}}
.mark-halo{{position:absolute;width:11.5rem;height:11.5rem;border-radius:9999px;pointer-events:none;background:radial-gradient(circle,rgba(var(--acc-rgb),var(--halo-a)) 0%,rgba(var(--acc-rgb),0) 70%)}}
.mark-tile{{position:relative;z-index:1;width:100%;height:100%;display:block;border-radius:1.125rem}}
@media (min-width:600px){{.mark-tile{{border-radius:1.25rem}}}}
.mark-status{{position:absolute;right:-4px;bottom:-4px;z-index:2;width:24px;height:24px;border-radius:9999px;display:grid;place-items:center;background:var(--acc);color:var(--on-acc);box-shadow:0 0 0 2px var(--bg)}}
.copy{{width:100%}}
h1{{margin:0;font-size:21px;font-weight:600;line-height:1.35;letter-spacing:-.025em;color:var(--fg);text-wrap:balance}}
@media (min-width:600px){{h1{{font-size:22px}}}}
p{{margin:.5rem 0 0;font-size:14px;line-height:1.65;color:var(--fg-2);text-wrap:balance}}
.hint{{margin-top:1.125rem;font-size:12.5px;line-height:1.7;color:var(--fg-3)}}
kbd{{font-family:ui-monospace,'SF Mono',Menlo,Monaco,Consolas,monospace;font-size:12px;font-weight:600;color:var(--fg);background:rgba(var(--fg-rgb),.08);border:1px solid var(--line);border-radius:6px;padding:1px 6px}}
.code{{display:inline-block;margin-top:.75rem;font-family:ui-monospace,'SF Mono',Menlo,Monaco,Consolas,monospace;font-size:22px;font-weight:600;letter-spacing:.14em;color:var(--fg);background:rgba(var(--fg-rgb),.06);border:1px solid var(--line);border-radius:10px;padding:.4rem .9rem}}
form{{margin:1.25rem 0 0}}
button{{appearance:none;-webkit-appearance:none;border:0;border-radius:10px;padding:.7rem 1.4rem;font:inherit;font-size:14px;font-weight:600;background:var(--acc);color:var(--on-acc);cursor:pointer}}
button:focus-visible{{outline:2px solid var(--acc);outline-offset:3px}}
@keyframes stage-in{{from{{opacity:0;transform:translateY(6px)}}to{{opacity:1;transform:none}}}}
@keyframes stage-wave{{0%{{opacity:0;transform:scale(.16)}}12%{{opacity:.92}}65%{{opacity:.28}}100%{{opacity:0;transform:scale(1.38)}}}}
@media (prefers-reduced-motion:no-preference){{
.mid>*{{animation:stage-in .28s ease both}}
.mid>:nth-child(2){{animation-delay:40ms}}
.wave-ring{{animation:stage-wave 6.8s cubic-bezier(.22,.61,.36,1) infinite}}
}}
</style>
</head>
<body>
<main class="stage" data-tone="{tone}">
<div class="grid-bg" aria-hidden="true">
<svg class="grid-svg" viewBox="0 0 1440 900" preserveAspectRatio="xMidYMid slice" focusable="false">
<defs>
<pattern id="fx-dot-base" width="26" height="26" patternUnits="userSpaceOnUse"><circle cx="13" cy="13" r="1.25" class="dot-base"/></pattern>
<pattern id="fx-dot-lit" width="26" height="26" patternUnits="userSpaceOnUse"><circle cx="13" cy="13" r="1.35" class="dot-lit"/></pattern>
<radialGradient id="fx-ring-grad" cx="50%" cy="50%" r="50%"><stop offset="0%" stop-color="black"/><stop offset="68%" stop-color="black"/><stop offset="84%" stop-color="white"/><stop offset="100%" stop-color="black"/></radialGradient>
<mask id="fx-ring-mask"><rect width="1440" height="900" fill="black"/><circle cx="720" cy="396" r="460" fill="url(#fx-ring-grad)" class="wave-ring"/></mask>
</defs>
<rect width="1440" height="900" fill="url(#fx-dot-base)"/>
<rect width="1440" height="900" fill="url(#fx-dot-lit)" mask="url(#fx-ring-mask)"/>
</svg>
</div>
<div class="vignette" aria-hidden="true"></div>
<div class="mid">
<div class="mark-wrap" aria-hidden="true">
<div class="mark-halo"></div>
<svg class="mark-tile" viewBox="0 0 84 84" fill="none" xmlns="http://www.w3.org/2000/svg">
<defs>
<linearGradient id="fx-tile" x1="12" y1="6" x2="72" y2="78" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#1e2025"/><stop offset="50%" stop-color="#0b0c0e"/><stop offset="100%" stop-color="#050607"/></linearGradient>
<linearGradient id="fx-bezel" x1="14" y1="6" x2="70" y2="78" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#ffffff" stop-opacity=".42"/><stop offset="45%" stop-color="#ffffff" stop-opacity=".14"/><stop offset="100%" stop-color="#ffffff" stop-opacity=".28"/></linearGradient>
<linearGradient id="fx-crown-l" x1="16" y1="24" x2="42" y2="54" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#f3f4f6"/><stop offset="100%" stop-color="#9ca3af"/></linearGradient>
<linearGradient id="fx-crown-r" x1="42" y1="24" x2="68" y2="54" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#d4d7dd"/><stop offset="100%" stop-color="#6b7280"/></linearGradient>
</defs>
<rect x="1" y="1" width="82" height="82" rx="19" fill="url(#fx-tile)" stroke="url(#fx-bezel)" stroke-width="1.25"/>
<path d="M42 23.5L36.2 31.2L30.4 27.6L26.8 34.4L22.2 33.4L16.2 46.8L25.6 58.6L28.6 56.2L22.6 46.2L31.6 38.6L42 36.8Z" fill="url(#fx-crown-l)"/>
<path d="M42 23.5L47.8 31.2L53.6 27.6L57.2 34.4L61.8 33.4L67.8 46.8L58.4 58.6L55.4 56.2L61.4 46.2L52.4 38.6L42 36.8Z" fill="url(#fx-crown-r)"/>
</svg>
<span class="mark-status">{badge}</span>
</div>
<div class="copy">
<h1>{title}</h1>
{body}
</div>
</div>
</main>
</body>
</html>"##
    )
}

/// Success page for the emailed approval link. It deliberately offers no link onward into the web
/// app: this endpoint approves a machine and mints nothing for the browser, so any route out of
/// here would only land the owner in a remote session they never asked for.
fn approval_success_page() -> String {
    let check = r#"<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6 9 17l-5-5"/></svg>"#;
    let body = r#"<p>Go back to your terminal — the computer finishes enrolling on its own. You can close this tab.</p>
<p class="hint">This link only authorized that computer for your Ferryx account. You are not signed in here.</p>"#;
    approval_document("Computer approved", "success", check, body)
}

/// Confirmation page for the emailed approval link. Approving takes the button's `POST`, so a
/// scanner that only opens the link approves nothing. `user_code` and `token` must already be
/// verified against the stored request: they are written into the page unescaped.
fn approval_confirm_page(user_code: &str, token: &str) -> String {
    let key = r#"<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>"#;
    let body = format!(
        r#"<p>A computer asked to join your Ferryx account with this code:</p>
<p><span class="code">{user_code}</span></p>
<form method="post" action="approve"><input type="hidden" name="code" value="{user_code}"/><input type="hidden" name="token" value="{token}"/><button type="submit">Approve this computer</button></form>
<p class="hint">Approve only if your terminal shows the same code. If you did not start this, close this tab.</p>"#
    );
    approval_document("Approve this computer?", "success", key, &body)
}

/// `GET /login?code=...`, the emailed sign-in link. It only shows a button that `POST`s the
/// confirmation: mail scanners and link previews open links on their own, so a plain `GET` must
/// never use up the code.
pub async fn login_link_page(
    State(state): State<Arc<AccountState>>,
    axum::extract::Query(query): axum::extract::Query<LoginLinkQuery>,
) -> Response {
    let code = query.code.trim().to_owned();
    let key = token_hash(&code);
    let live = run_account_blocking(move || {
        let now = now_secs();
        state.read(|store| {
            Ok(store
                .login_codes
                .get(&key)
                .is_some_and(|record| record.consumed_at.is_none() && record.expires_at > now))
        })
    })
    .await;
    match live {
        // The code matched a stored hash of our own hex token, so it carries no markup.
        Ok(true) => axum::response::Html(login_confirm_page(&code)).into_response(),
        Ok(false) => login_link_dead_response(StatusCode::UNAUTHORIZED),
        Err(error) => login_link_dead_response(error.status),
    }
}

/// `POST` handler behind the sign-in button. It confirms the code for the app that is polling and
/// mints nothing for the browser: Ferryx has no web version to sign in to.
pub async fn login_link_submit(
    State(state): State<Arc<AccountState>>,
    form: Result<axum::extract::Form<LoginLinkQuery>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Ok(axum::extract::Form(query)) = form else {
        return login_link_dead_response(StatusCode::BAD_REQUEST);
    };
    let confirmed = run_account_blocking(move || {
        state.mutate(|store| consume_login_code(store, query.code.trim(), now_secs()))
    })
    .await;
    match confirmed {
        Ok(_) => axum::response::Html(login_success_page()).into_response(),
        Err(error) => login_link_dead_response(error.status),
    }
}

fn login_confirm_page(code: &str) -> String {
    let key = r#"<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>"#;
    let body = format!(
        r#"<p>This signs in the Ferryx app that asked for this link.</p>
<form method="post" action="login"><input type="hidden" name="code" value="{code}"/><button type="submit">Sign in to the app</button></form>
<p class="hint">If you did not ask to sign in, close this tab.</p>"#
    );
    approval_document("Sign in to Ferryx?", "success", key, &body)
}

fn login_success_page() -> String {
    let check = r#"<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6 9 17l-5-5"/></svg>"#;
    approval_document(
        "You're signed in",
        "success",
        check,
        "<p>Go back to the Ferryx app. It finishes signing in on its own. You can close this tab.</p>",
    )
}

fn login_link_dead_response(status: StatusCode) -> Response {
    let cross = r#"<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.8" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18M6 6l12 12"/></svg>"#;
    let page = approval_document(
        "This link no longer works",
        "warning",
        cross,
        "<p>Sign-in links work once and expire after 10 minutes. If the app is not signed in yet, ask for a new link there.</p>",
    );
    (status, axum::response::Html(page)).into_response()
}

/// `GET /approve?code=XXXX-XXXX`, the address a computer prints while it waits to be added.
/// Approving needs a signed-in owner, so the page only says where in the app to do it.
pub async fn approve_guide_page(
    axum::extract::Query(query): axum::extract::Query<ApproveGuideQuery>,
) -> axum::response::Html<String> {
    // Anyone can put anything in this link: only the characters of a user code reach the page.
    let code: String = query
        .code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(16)
        .collect();
    let shown = if code.is_empty() {
        String::new()
    } else {
        format!(
            r#"<p><span class="code">{}</span></p>"#,
            code.to_ascii_uppercase()
        )
    };
    let key = r#"<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>"#;
    let body = format!(
        r#"{shown}<p>Open Ferryx on a computer where you are signed in and go to Settings, Remote. If the new computer is not listed under Waiting for approval, choose Add machine, Approve a machine, and enter its code.</p>
<p class="hint">Approve it only if the code there matches the one on the new computer.</p>"#
    );
    axum::response::Html(approval_document(
        "Approve this computer in Ferryx",
        "success",
        key,
        &body,
    ))
}

fn approval_error_page(error: &ApiError) -> String {
    let (heading, body) = match error.code {
        "EMAIL_TOKEN_REQUIRED" | "BAD_REQUEST" => (
            "This link is incomplete",
            "Open the approval link straight from the email — the code and token have to come together.",
        ),
        _ => (
            "This link has expired",
            "Approval links work once and expire after 15 minutes. Start the request again on the computer and use the new email.",
        ),
    };
    let cross = r#"<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.8" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18M6 6l12 12"/></svg>"#;
    let detail = format!(
        r#"<p>{body}</p><p class="hint">Run <kbd>ferryx-cli up</kbd> on the computer to request a fresh link.</p>"#,
        body = body
    );
    approval_document(heading, "warning", cross, &detail)
}

pub async fn login_request(
    State(state): State<Arc<AccountState>>,
    body: Bytes,
) -> Result<(StatusCode, Json<LoginRequestResponse>), ApiError> {
    let request: LoginRequestBody = parse_json(body).await?;
    let email = normalize_email(&request.email);
    if email.is_empty() || !email.contains('@') {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
            "email is required",
        ));
    }
    if !state.allow_login_request(&email) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "LOGIN_RATE_LIMITED",
            "too many login requests for this address",
        ));
    }

    let code = random_token();
    let login_handle = random_token();
    let login_handle_hash = token_hash(&login_handle);
    let url = format!("{}/login?code={}", state.origin.trim_end_matches('/'), code);
    let blocking_state = Arc::clone(&state);
    // Mail delivery and the store write are both blocking.
    run_account_blocking(move || {
        blocking_state
            .mailer
            .send_magic_link(&email, &url)
            .map_err(|error| {
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "MAIL_FAILED",
                    error.to_string(),
                )
            })?;
        let expires_at = now_secs() + LOGIN_CODE_TTL.as_secs();
        blocking_state.mutate(|store| {
            store
                .login_codes
                .retain(|_, code| code.expires_at > now_secs());
            store.login_codes.insert(
                token_hash(&code),
                LoginCodeRecord {
                    email,
                    expires_at,
                    consumed_at: None,
                    login_handle_hash: Some(login_handle_hash),
                },
            );
            Ok(())
        })
    })
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(LoginRequestResponse { login_handle }),
    ))
}

/// Polls for completion of a magic link sign-in request.
///
/// The button on the emailed link's page (`/login?code=...`, [`login_link_submit`]) marks the code
/// as consumed (`consumed_at = Some(now)`), and so does [`login_consume`] for a code pasted into
/// the desktop app.
///
/// That consumption serves as the approval signal for this endpoint: while `consumed_at`
/// is none, `login_poll` returns `{ status: "pending" }`. Once consumed, `login_poll`
/// mints a session for the requesting app and removes the record, so subsequent polls fail.
pub async fn login_poll(
    State(state): State<Arc<AccountState>>,
    body: Bytes,
) -> Result<Json<LoginPollResponse>, ApiError> {
    let request: LoginPollBody = parse_json(body).await?;
    let now = now_secs();
    let handle_hash = token_hash(request.login_handle.trim());

    let maybe_session =
        run_account_blocking(move || login_poll_blocking(&state, &handle_hash, now)).await?;

    if let Some((token, user)) = maybe_session {
        Ok(Json(LoginPollResponse {
            status: "approved".into(),
            token: Some(token),
            account_id: Some(user.user_id),
            email: Some(user.email),
        }))
    } else {
        Ok(Json(LoginPollResponse {
            status: "pending".into(),
            token: None,
            account_id: None,
            email: None,
        }))
    }
}

/// The blocking half of [`login_poll`]. A pending handle is polled every few seconds until the
/// browser consumes the code, so that common answer comes from a read and takes no write lock;
/// only expiry and the consumed code change the store.
fn login_poll_blocking(
    state: &AccountState,
    handle_hash: &str,
    now: u64,
) -> Result<Option<(String, UserRecord)>, ApiError> {
    let pending = state.read(|store| {
        Ok(store.login_codes.values().any(|r| {
            r.login_handle_hash.as_deref() == Some(handle_hash)
                && r.expires_at > now
                && r.consumed_at.is_none()
        }))
    })?;
    if pending {
        return Ok(None);
    }
    state.mutate(|store| {
        let found = store
            .login_codes
            .iter()
            .find(|(_, r)| r.login_handle_hash.as_deref() == Some(handle_hash))
            .map(|(k, r)| (k.clone(), r.email.clone(), r.expires_at, r.consumed_at));
        let (key, email, expires_at, consumed_at) = found.ok_or_else(|| {
            ApiError::unauthorized("LOGIN_HANDLE_INVALID", "login handle is invalid")
        })?;
        if expires_at <= now {
            store.login_codes.remove(&key);
            return Err(ApiError::unauthorized(
                "LOGIN_CODE_EXPIRED",
                "login code has expired",
            ));
        }
        if consumed_at.is_none() {
            return Ok(None);
        }

        // The browser consumed the code; now mint a session for this polling app
        // and remove the record so this poll handle cannot be used again.
        store.login_codes.remove(&key);
        let user = store
            .user_by_email(&email)
            .cloned()
            .unwrap_or_else(|| UserRecord {
                user_id: uuid::Uuid::new_v4().to_string(),
                email: email.clone(),
                created_at: now,
            });
        store.users.insert(user.user_id.clone(), user.clone());
        let bearer_token = random_token();
        store.sessions.insert(
            token_hash(&bearer_token),
            SessionRecord {
                user_id: user.user_id.clone(),
                expires_at: now + SESSION_TTL.as_secs(),
            },
        );
        Ok(Some((bearer_token, user)))
    })
}

/// Marks an emailed sign-in code as used, which is what the polling app waits for, and returns
/// the address it was mailed to.
fn consume_login_code(store: &mut AccountStore, code: &str, now: u64) -> Result<String, ApiError> {
    let key = token_hash(code);
    let (expires_at, consumed_at) = match store.login_codes.get(&key) {
        Some(record) => (record.expires_at, record.consumed_at),
        None => {
            return Err(ApiError::unauthorized(
                "LOGIN_CODE_USED",
                "login code is unknown or already used",
            ));
        }
    };
    if consumed_at.is_some() {
        return Err(ApiError::unauthorized(
            "LOGIN_CODE_USED",
            "login code is unknown or already used",
        ));
    }
    if expires_at <= now {
        store.login_codes.remove(&key);
        return Err(ApiError::unauthorized(
            "LOGIN_CODE_EXPIRED",
            "login code has expired",
        ));
    }
    let Some(record) = store.login_codes.get_mut(&key) else {
        return Err(ApiError::unauthorized(
            "LOGIN_CODE_USED",
            "login code is unknown or already used",
        ));
    };
    record.consumed_at = Some(now);
    Ok(record.email.clone())
}

pub async fn login_consume(
    State(state): State<Arc<AccountState>>,
    body: Bytes,
) -> Result<Json<LoginConsumeResponse>, ApiError> {
    let request: LoginConsumeBody = parse_json(body).await?;
    let now = now_secs();
    let (bearer_token, user) = run_account_blocking(move || {
        state.mutate(|store| {
            let email = consume_login_code(store, &request.code, now)?;
            let user = store
                .user_by_email(&email)
                .cloned()
                .unwrap_or_else(|| UserRecord {
                    user_id: uuid::Uuid::new_v4().to_string(),
                    email: email.clone(),
                    created_at: now,
                });
            store.users.insert(user.user_id.clone(), user.clone());
            let bearer_token = random_token();
            store.sessions.insert(
                token_hash(&bearer_token),
                SessionRecord {
                    user_id: user.user_id.clone(),
                    expires_at: now + SESSION_TTL.as_secs(),
                },
            );
            Ok((bearer_token, user))
        })
    })
    .await?;

    Ok(Json(LoginConsumeResponse {
        token: bearer_token,
        account_id: user.user_id,
        email: user.email,
    }))
}

pub async fn logout(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let token = bearer(&headers)
        .ok_or_else(|| ApiError::unauthorized("UNAUTHORIZED", "missing bearer token"))?;
    let key = token_hash(&token);
    run_account_blocking(move || {
        state.mutate(|store| {
            store.sessions.remove(&key);
            Ok(())
        })
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn create_enrollment_code(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
) -> Result<Json<EnrollmentCodeResponse>, ApiError> {
    let code = random_token();
    let expires_at = now_secs() + ENROLLMENT_CODE_TTL.as_secs();
    let code_hash = token_hash(&code);
    run_account_blocking(move || {
        let user = require_user(&state, &headers)?;
        state.mutate(|store| {
            store.enrollment_codes.insert(
                code_hash,
                EnrollmentCodeRecord {
                    user_id: user.user_id,
                    account_origin: state.origin.clone(),
                    expires_at,
                    ..Default::default()
                },
            );
            Ok(())
        })
    })
    .await?;
    Ok(Json(EnrollmentCodeResponse { code, expires_at }))
}

/// Reuses peer-record Ed25519 headers, binding proofs to the HTTP method and exact path.
/// A session, when supplied, must be valid; failed bearer auth never falls back to a machine.
fn account_reader_in_store(
    store: &AccountStore,
    headers: &HeaderMap,
    method: &str,
    path: &str,
) -> Result<UserRecord, ApiError> {
    let now = now_secs();
    if headers.contains_key(axum::http::header::AUTHORIZATION) {
        return bearer(headers)
            .and_then(|token| store.user_for_session(&token, now).cloned())
            .ok_or_else(|| ApiError::unauthorized("UNAUTHORIZED", "unknown or expired session"));
    }
    use crate::peer_record as pr;
    // No credential at all keeps the existing UNAUTHORIZED answer every client already handles;
    // MACHINE_AUTH_REQUIRED is reserved for a machine signature that was sent and failed.
    let Some(id) = header_str(headers, pr::PEER_AUTH_MACHINE_HEADER) else {
        return Err(ApiError::unauthorized(
            "UNAUTHORIZED",
            "missing bearer token",
        ));
    };
    let refused = || {
        ApiError::unauthorized(
            "MACHINE_AUTH_REQUIRED",
            "valid enrolled machine signature required",
        )
    };
    let timestamp = header_str(headers, pr::PEER_AUTH_TS_HEADER)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(refused)?;
    let signature = header_str(headers, pr::PEER_AUTH_SIG_HEADER).ok_or_else(refused)?;
    if timestamp.abs_diff(now) > PEER_RECORD_CLOCK_SKEW_SECS {
        return Err(refused());
    }
    let machine = store
        .machines
        .values()
        .find(|machine| machine.machine_id == id)
        .ok_or_else(refused)?;
    let nonce = format!("ferryx-account-machine-v1:{id}:{method}:{path}");
    if !ferryx_remote_core::auth::verify_machine_signature(
        &machine.public_key,
        &nonce,
        timestamp,
        signature,
    ) {
        return Err(refused());
    }
    store
        .users
        .get(&machine.owner_user_id)
        .cloned()
        .ok_or_else(refused)
}

pub(crate) fn authenticate_account_reader(
    state: &AccountState,
    headers: &HeaderMap,
    method: &str,
    path: &str,
) -> Result<UserRecord, ApiError> {
    let now = now_secs();
    if headers.contains_key(axum::http::header::AUTHORIZATION) {
        let Some(token) = bearer(headers) else {
            return Err(ApiError::unauthorized(
                "UNAUTHORIZED",
                "unknown or expired session",
            ));
        };
        let hash = token_hash(&token);
        return super::store::store_sqlite::lease_read(&state.data_dir, |conn| {
            super::store::store_sqlite::codec::load_user_for_session_hash(conn, &hash, now)
                .map_err(ApiError::internal)?
                .ok_or_else(|| ApiError::unauthorized("UNAUTHORIZED", "unknown or expired session"))
        });
    }
    use crate::peer_record as pr;
    let Some(id) = header_str(headers, pr::PEER_AUTH_MACHINE_HEADER) else {
        return Err(ApiError::unauthorized(
            "UNAUTHORIZED",
            "missing bearer token",
        ));
    };
    let refused = || {
        ApiError::unauthorized(
            "MACHINE_AUTH_REQUIRED",
            "valid enrolled machine signature required",
        )
    };
    let timestamp = header_str(headers, pr::PEER_AUTH_TS_HEADER)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(refused)?;
    let signature = header_str(headers, pr::PEER_AUTH_SIG_HEADER).ok_or_else(refused)?;
    if timestamp.abs_diff(now) > PEER_RECORD_CLOCK_SKEW_SECS {
        return Err(refused());
    }
    let nonce = format!("ferryx-account-machine-v1:{id}:{method}:{path}");
    super::store::store_sqlite::lease_read(&state.data_dir, |conn| {
        let machine = super::store::store_sqlite::codec::load_machine_by_id(conn, id)
            .map_err(ApiError::internal)?
            .ok_or_else(refused)?;
        if !ferryx_remote_core::auth::verify_machine_signature(
            &machine.public_key,
            &nonce,
            timestamp,
            signature,
        ) {
            return Err(refused());
        }
        super::store::store_sqlite::codec::load_user_by_id(conn, &machine.owner_user_id)
            .map_err(ApiError::internal)?
            .ok_or_else(refused)
    })
}

/// Owners whose machines `user_id` may list and revoke: themselves, plus every member of their
/// team when they own or administer it. The plan limit counts the whole team pool, so a team
/// admin must be able to see and free any of its slots, not only their own.
fn manageable_owner_ids(store: &AccountStore, user_id: &str) -> std::collections::HashSet<String> {
    let mut owners = std::collections::HashSet::from([user_id.to_owned()]);
    let admin_of = store
        .org_members
        .values()
        .filter(|member| member.user_id == user_id && store.orgs.contains_key(&member.org_id))
        .filter(|member| {
            matches!(
                member.role.as_str(),
                crate::billing::routes::ROLE_OWNER | crate::billing::routes::ROLE_ADMIN
            )
        })
        .map(|member| member.org_id.clone())
        .collect::<std::collections::HashSet<_>>();
    owners.extend(
        store
            .org_members
            .values()
            .filter(|member| admin_of.contains(&member.org_id))
            .map(|member| member.user_id.clone()),
    );
    owners
}

pub async fn revoke_machine(
    State(state): State<Arc<AccountState>>,
    axum::extract::Path(record_id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let path = format!("/api/account/v1/machines/{record_id}/revoke");
    let state = state.clone();
    // The store mutation is a SQLite transaction plus a full load and save: synchronous disk IO
    // that must stay off the async runtime threads.
    run_account_blocking(move || {
        let revoked_machine_id = state.mutate(|store| {
            // Authenticate inside the mutation so a concurrently revoked caller cannot remove peers.
            let user = account_reader_in_store(store, &headers, "POST", &path)?;
            // A missing record and one this caller may not manage answer the same way, so the
            // route does not reveal which machine ids exist on other accounts.
            let machine = store
                .machines
                .get(&record_id)
                .filter(|machine| {
                    manageable_owner_ids(store, &user.user_id).contains(&machine.owner_user_id)
                })
                .cloned()
                .ok_or_else(|| {
                    ApiError::new(
                        StatusCode::NOT_FOUND,
                        "MACHINE_NOT_FOUND",
                        "no such machine on this account",
                    )
                })?;
            // Removing the enrollment frees its slot and drops its grants. Its direct-path lease is
            // not revocable from here (leases are verified offline), so the host drops it on its
            // next renewal, which the account answers with 404 for a machine it no longer has.
            // A later enrollment receives a fresh record id, so old capabilities cannot revive.
            // The grants rows must go in the same mutation: they carry a foreign key on the machine
            // record, so a save that kept them would fail to re-insert them against the deleted row
            // and the whole revoke (slot included) would roll back.
            store.machines.remove(&record_id);
            store
                .grants
                .retain(|_, grant| grant.machine_record_id != record_id);
            // A supervisor lease held by the revoked machine would keep refusing its siblings
            // until the lease timed out; release it now so another machine can take over.
            release_supervisor_leases_of(store, &machine.machine_id, now_secs());
            Ok(machine.machine_id)
        })?;
        state.notify_machine_revoked(&revoked_machine_id);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Releases every un-released supervisor lease `machine_id` holds, for every bot of the
/// account, so a sibling can take over at once instead of waiting for the lease to time out.
fn release_supervisor_leases_of(store: &mut AccountStore, machine_id: &str, now: u64) {
    for lease in store
        .supervisor_leases
        .values_mut()
        .flat_map(|bots| bots.values_mut())
    {
        if lease.holder_machine_id == machine_id && !lease.released {
            lease.released = true;
            lease.expires_at = now;
            lease.reserved_for = None;
            lease.reserved_fence = None;
            // The store only overwrites a lease row with a strictly newer update at the
            // same fence, so the release must not reuse a same-second timestamp.
            lease.updated_at = now.max(lease.updated_at.saturating_add(1));
        }
    }
}

/// The device key the account stores: exactly 64 lowercase hex characters. Any other shape
/// is treated as absent, as if an older client had sent none.
fn accepted_device_key(raw: Option<&str>) -> Option<String> {
    raw.filter(|key| key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .map(str::to_owned)
}

/// Third enroll tier: a reinstall of the same device (same owner, same device key) takes back
/// its own record, but only when no record of that device is live. A live one means a second
/// install (a cloned VM, a copied disk) is running beside it, and the two must stay apart.
/// Among offline candidates the most recently seen wins, ties broken by enrollment time and
/// then record id so the choice is deterministic.
fn device_key_takeover(
    state: &AccountState,
    store: &AccountStore,
    owner_user_id: &str,
    device_key: &str,
) -> Option<MachineRecord> {
    let same_device: Vec<&MachineRecord> = store
        .machines
        .values()
        .filter(|machine| {
            machine.owner_user_id == owner_user_id
                && machine.device_key.as_deref() == Some(device_key)
        })
        .collect();
    if same_device
        .iter()
        .any(|machine| state.is_machine_live_for_takeover(machine))
    {
        return None;
    }
    same_device
        .into_iter()
        .max_by(|a, b| {
            (a.last_seen_at, a.enrolled_at, &a.machine_record_id).cmp(&(
                b.last_seen_at,
                b.enrolled_at,
                &b.machine_record_id,
            ))
        })
        .cloned()
}

pub async fn list_machines(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<MachineViewResponse>>, ApiError> {
    let state = state.clone();
    // One store load serves both the authentication and the listing, on a blocking thread.
    run_account_blocking(move || {
        let now = now_secs();
        let mut views: Vec<MachineViewResponse> = state.read(|store| {
            let user = account_reader_in_store(store, &headers, "GET", "/api/account/v1/machines")?;
            let owners = manageable_owner_ids(store, &user.user_id);
            Ok(store
                .machines
                .values()
                .filter(|machine| owners.contains(&machine.owner_user_id))
                .map(|machine| {
                    let mut view = state.machine_view(machine, now);
                    view.owned_by_caller = Some(machine.owner_user_id == user.user_id);
                    view
                })
                .collect())
        })?;
        for view in &mut views {
            view.home = state.home_relay(&view.machine_id);
        }
        Ok(views)
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EnrollChallengeBody {
    machine_id: String,
}

fn platform_name(platform: &ferryx_remote_core::machine_error::Platform) -> String {
    use ferryx_remote_core::machine_error::Platform;
    match platform {
        Platform::Linux => "linux",
        Platform::Macos => "macos",
        Platform::Windows => "windows",
    }
    .to_string()
}

fn scope_name(scope: AccountGrantScope) -> String {
    match scope {
        AccountGrantScope::Mirror => "mirror",
        AccountGrantScope::Machine => "machine",
    }
    .to_string()
}

pub(crate) fn plan_key_str(plan: crate::billing::entitlement::PlanKey) -> &'static str {
    match plan {
        crate::billing::entitlement::PlanKey::Free => "free",
        crate::billing::entitlement::PlanKey::ProMonthly => "pro_monthly",
        crate::billing::entitlement::PlanKey::ProAnnual => "pro_annual",
        crate::billing::entitlement::PlanKey::TeamMonthly => "team_monthly",
        crate::billing::entitlement::PlanKey::TeamAnnual => "team_annual",
    }
}

fn entitlement_status_str(status: crate::billing::entitlement::EntitlementStatus) -> &'static str {
    match status {
        crate::billing::entitlement::EntitlementStatus::Ok => "ok",
        crate::billing::entitlement::EntitlementStatus::OverLimit => "over_limit",
        crate::billing::entitlement::EntitlementStatus::PastDue => "past_due",
        crate::billing::entitlement::EntitlementStatus::Stopped => "stopped",
    }
}

pub(crate) fn machines_used_for_user(store: &AccountStore, user_id: &str) -> u32 {
    let org_member = store
        .org_members
        .values()
        .filter(|m| m.user_id == user_id && store.orgs.contains_key(&m.org_id))
        .min_by(|left, right| left.org_id.cmp(&right.org_id));
    if let Some(member) = org_member {
        let org_users: std::collections::HashSet<&str> = store
            .org_members
            .values()
            .filter(|m| m.org_id == member.org_id)
            .map(|m| m.user_id.as_str())
            .collect();
        store
            .machines
            .values()
            .filter(|m| org_users.contains(m.owner_user_id.as_str()))
            .count() as u32
    } else {
        store
            .machines
            .values()
            .filter(|m| m.owner_user_id == user_id)
            .count() as u32
    }
}

fn owner_key_for_user(store: &AccountStore, user_id: &str) -> String {
    let org_member = store
        .org_members
        .values()
        .filter(|m| m.user_id == user_id && store.orgs.contains_key(&m.org_id))
        .min_by(|left, right| left.org_id.cmp(&right.org_id));
    match org_member {
        Some(m) => format!("org:{}", m.org_id),
        None => user_id.to_string(),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerRecordResponse {
    pub record: String,
    pub expires_at: u64,
}

/// Accepted distance between the caller's signature timestamp and the account clock.
pub const PEER_RECORD_CLOCK_SKEW_SECS: u64 = 60;

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The requester machine an account grant may vouch for: `None` without a proof; the proof's
/// machine id when it names an enrolled machine of `user_id` whose key signed
/// [`grant_requester_nonce`] for the request's own attach key within the clock window and whose
/// machine id is the request's installation id. Any other proof is refused 401 so a forged one never degrades silently.
fn requester_machine_id(
    store: &AccountStore,
    user_id: &str,
    target_machine_record_id: &str,
    request: &AccountGrantRequest,
    now: u64,
) -> Result<Option<String>, ApiError> {
    let Some(proof) = request.requester_machine.as_ref() else {
        return Ok(None);
    };
    let refused = || {
        ApiError::unauthorized(
            "GRANT_REQUESTER_INVALID",
            "the requesting machine could not be verified",
        )
    };
    if proof.machine_id != request.installation_id
        || proof.timestamp.abs_diff(now) > PEER_RECORD_CLOCK_SKEW_SECS
    {
        return Err(refused());
    }
    let requester = store
        .machines
        .values()
        .find(|machine| machine.machine_id == proof.machine_id && machine.owner_user_id == user_id)
        .ok_or_else(refused)?;
    let nonce = grant_requester_nonce(
        &requester.machine_id,
        target_machine_record_id,
        &request.attach_public_key,
    );
    if !ferryx_remote_core::auth::verify_machine_signature(
        &requester.public_key,
        &nonce,
        proof.timestamp,
        &proof.signature,
    ) {
        return Err(refused());
    }
    Ok(Some(requester.machine_id.clone()))
}

/// `GET /api/account/v1/machines/{machine_id}/peer-record`
///
/// The caller authenticates as an enrolled machine: headers carry its machine id, a timestamp and
/// an Ed25519 signature by its enrolled key over `"{peer_record_auth_nonce(caller, target)}:{ts}"`.
/// Only a caller whose owner key equals the target's owner key receives the signed record.
/// 401 = missing/invalid machine auth, 404 = unknown target, 403 = different owner.
pub async fn get_peer_record(
    State(state): State<Arc<AccountState>>,
    axum::extract::Path(target_machine_id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Result<Json<PeerRecordResponse>, ApiError> {
    use crate::peer_record as pr;
    let unauthorized =
        || ApiError::unauthorized("MACHINE_AUTH_REQUIRED", "machine signature required");
    let caller_id = header_str(&headers, pr::PEER_AUTH_MACHINE_HEADER).ok_or_else(unauthorized)?;
    let ts: u64 = header_str(&headers, pr::PEER_AUTH_TS_HEADER)
        .and_then(|value| value.parse().ok())
        .ok_or_else(unauthorized)?;
    let sig = header_str(&headers, pr::PEER_AUTH_SIG_HEADER).ok_or_else(unauthorized)?;
    let now = now_secs();
    if ts.abs_diff(now) > PEER_RECORD_CLOCK_SKEW_SECS {
        return Err(ApiError::unauthorized(
            "MACHINE_SIGNATURE_STALE",
            "machine signature timestamp is outside the accepted window",
        ));
    }
    let (caller_id, sig) = (caller_id.to_string(), sig.to_string());
    let read_state = Arc::clone(&state);
    let (caller, caller_owner, target) = ferryx_foundation::blocking::run_blocking(move || {
        Ok(read_state.read(|store| {
            let caller = store
                .machines
                .values()
                .find(|m| m.machine_id == caller_id)
                .cloned();
            let caller_owner = caller
                .as_ref()
                .map(|m| owner_key_for_user(store, &m.owner_user_id));
            let target = store
                .machines
                .values()
                .find(|m| m.machine_id == target_machine_id)
                .map(|m| (m.clone(), owner_key_for_user(store, &m.owner_user_id)));
            Ok((caller, caller_owner, target))
        }))
    })
    .await
    .map_err(|error| ApiError::internal(format!("account blocking task failed: {error}")))??;

    let (Some(caller), Some(caller_owner)) = (caller, caller_owner) else {
        return Err(unauthorized());
    };
    let Some((target, target_owner)) = target else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "no such machine",
        ));
    };
    let nonce = pr::peer_record_auth_nonce(&caller.machine_id, &target.machine_id);
    if !ferryx_remote_core::auth::verify_machine_signature(&caller.public_key, &nonce, ts, &sig) {
        return Err(ApiError::unauthorized(
            "MACHINE_SIGNATURE_INVALID",
            "machine signature verification failed",
        ));
    }
    if caller_owner != target_owner {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "PEER_OWNER_MISMATCH",
            "the machine belongs to a different owner",
        ));
    }
    let expires_at = now.saturating_add(pr::PEER_RECORD_TTL_SECS);
    let record = ferryx_foundation::blocking::run_blocking(move || {
        Ok((|| {
            let key = state
                .signing_key()
                .map_err(|error| ApiError::internal(format!("signing key unavailable: {error}")))?;
            pr::sign_peer_record(
                &key,
                &target.machine_id,
                &target.public_key,
                &target_owner,
                target.enrollment_epoch,
                expires_at,
            )
            .map_err(ApiError::internal)
        })())
    })
    .await
    .map_err(|error| ApiError::internal(format!("account blocking task failed: {error}")))??;
    Ok(Json(PeerRecordResponse { record, expires_at }))
}

pub fn owner_stopped_at(state: &AccountState, user_id: &str) -> Option<u64> {
    super::store::store_sqlite::lease_read(&state.data_dir, |conn| {
        let owner_key =
            match super::store::store_sqlite::codec::load_primary_org_membership(conn, user_id)? {
                Some((org_id, _)) => format!("org:{org_id}"),
                None => user_id.to_string(),
            };
        Ok::<_, String>(
            super::store::store_sqlite::codec::load_billing_state(conn, &owner_key)?
                .and_then(|b| b.stopped_at),
        )
    })
    .ok()
    .flatten()
}

pub fn owner_stopped_at_in_store(store: &AccountStore, user_id: &str) -> Option<u64> {
    let key = owner_key_for_user(store, user_id);
    store.billing_states.get(&key).and_then(|b| b.stopped_at)
}

pub async fn enroll_challenge(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    peer: Peer,
    body: Bytes,
) -> Result<Json<AccountEnrollChallenge>, ApiError> {
    let request: EnrollChallengeBody = parse_json(body).await?;
    if request.machine_id.trim().is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
            "machineId is required",
        ));
    }
    // The route is unauthenticated and each call holds memory until the challenge expires, so
    // one address cannot fill the table and evict other machines' challenges.
    let ip = super::machine_requests::requester_ip(&headers, peer, state.proxy_headers);
    if !state.allow_onboarding_rate(
        &format!("enroll-challenge:{ip}"),
        ENROLL_CHALLENGE_PER_IP_PER_WINDOW,
        super::machine_requests::RATE_WINDOW,
    ) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "too many enrollment challenges from this address",
        ));
    }
    let Some(challenge) = state.open_challenge(request.machine_id.trim()) else {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "too many open enrollment challenges for this machine",
        ));
    };
    Ok(Json(challenge))
}

pub async fn enroll(
    State(state): State<Arc<AccountState>>,
    body: Bytes,
) -> Result<Json<AccountEnrollResponse>, ApiError> {
    let request: AccountEnrollRequest = parse_json(body).await?;
    if request.api_version != 1 {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "ACCOUNT_VERSION_UNSUPPORTED",
            "only account api version 1 is supported",
        ));
    }
    let now = now_secs();
    let billing_now = crate::billing::routes::billing_now();
    if !state.take_challenge(&request.machine_id, &request.nonce, now) {
        return Err(ApiError::unauthorized(
            "ENROLL_CHALLENGE_INVALID",
            "unknown, reused, or expired enrollment challenge",
        ));
    }
    if now.abs_diff(request.timestamp) > 120 {
        return Err(ApiError::unauthorized(
            "ENROLL_STALE",
            "enrollment timestamp is outside the accepted window",
        ));
    }
    let code_hash = ferryx_remote_core::auth::enrollment_code_hash(&request.enrollment_code);
    if !ferryx_remote_core::auth::verify_account_enrollment(
        &request.public_key,
        &request.machine_id,
        &state.origin,
        &code_hash,
        &request.nonce,
        request.timestamp,
        &request.signature,
    ) {
        return Err(ApiError::unauthorized(
            "ENROLL_SIGNATURE_INVALID",
            "enrollment signature did not verify against the submitted machine key",
        ));
    }

    let state_clone = state.clone();
    let request_clone = request.clone();
    let (user_id, machine_record_id, epoch) = ferryx_foundation::blocking::run_blocking(move || {
        Ok((|| -> Result<(String, String, u64), ApiError> {
            let decision = state_clone.mutate(|store| {
                let record = store
                .enrollment_codes
                .get(&code_hash)
                .cloned()
                .ok_or_else(|| {
                    ApiError::unauthorized("ENROLL_CODE_INVALID", "unknown enrollment code")
                })?;
            if record.is_install_key() {
                if record.consumed_at.is_some() {
                    return Err(ApiError::new(
                        StatusCode::CONFLICT,
                        "INSTALL_KEY_USED",
                        "this install key was already used to enroll a machine",
                    ));
                }
                if record.expires_at <= now {
                    store.enrollment_codes.remove(&code_hash);
                    // Ok(Err(..)) commits the deletion of the expired key.
                    return Ok(Err(ApiError::unauthorized(
                        "INSTALL_KEY_EXPIRED",
                        "install key has expired",
                    )));
                }
            }
            if record.expires_at <= now {
                store.enrollment_codes.remove(&code_hash);
                return Err(ApiError::unauthorized(
                    "ENROLL_CODE_EXPIRED",
                    "enrollment code has expired",
                ));
            }
            if record.account_origin != state_clone.origin {
                return Err(ApiError::unauthorized(
                    "ENROLL_ORIGIN_MISMATCH",
                    "enrollment code was issued for a different account origin",
                ));
            }
            let bound_machine_mismatch = record
                .bound_machine_id
                .as_deref()
                .is_some_and(|bound| bound != request_clone.machine_id);
            let bound_key_mismatch = record
                .bound_public_key
                .as_deref()
                .is_some_and(|bound| bound != request_clone.public_key);
            if bound_machine_mismatch || bound_key_mismatch {
                return Err(ApiError::unauthorized(
                    "ENROLL_CODE_MACHINE_MISMATCH",
                    "this enrollment code was approved for a different machine",
                ));
            }
            let user_id = record.user_id.clone();

            let existing = store
                .machines
                .values()
                .find(|machine| machine.machine_id == request_clone.machine_id)
                .or_else(|| store.machines.values().find(|machine|
                    machine.owner_user_id == user_id && machine.public_key == request_clone.public_key))
                .cloned();

            if let Some(ref machine) = existing {
                if machine.owner_user_id != user_id {
                    return Err(ApiError::new(
                        StatusCode::CONFLICT,
                        "ACCOUNT_MACHINE_CLAIMED",
                        "this machine id is already enrolled to a different account",
                    ));
                }
            }
            // Third tier, before the plan limit so a reinstall at the limit still enrolls.
            let device_key = accepted_device_key(request_clone.device_key.as_deref());
            let device_takeover = match (&existing, device_key.as_deref()) {
                (None, Some(key)) => device_key_takeover(&state_clone, store, &user_id, key),
                _ => None,
            };
            let taken_over = device_takeover.is_some();
            let existing = existing.or(device_takeover);

            if state_clone.deployment_mode.is_billing_enabled() {
                let entitlement = crate::billing::routes::entitlement_for_user_in_store(
                    store,
                    &user_id,
                    billing_now,
                );
                if entitlement.status == crate::billing::entitlement::EntitlementStatus::Stopped {
                    let owner_key = owner_key_for_user(store, &user_id);
                    let stopped_at = store
                        .billing_states
                        .get(&owner_key)
                        .and_then(|b| b.stopped_at)
                        .or(Some(billing_now));
                    let refusal = ApiError::new(
                        StatusCode::PAYMENT_REQUIRED,
                        "REMOTE_SUSPENDED",
                        "remote access is suspended for this account",
                    )
                    .with_details(serde_json::json!({
                        "plan": plan_key_str(entitlement.effective_plan),
                        "status": entitlement_status_str(entitlement.status),
                        "graceEndsAt": entitlement.grace_ends_at,
                        "stoppedAt": stopped_at,
                    }));
                    // Return Ok(Err(refusal)) so the updated billing state is committed to SQLite,
                    // while the machine is not enrolled and the enrollment code is preserved.
                    return Ok(Err(refusal));
                }

                if existing.is_none() && !entitlement.may_enroll_new {
                    let used = machines_used_for_user(store, &user_id);
                    let refusal = ApiError::new(
                        StatusCode::PAYMENT_REQUIRED,
                        "PLAN_LIMIT_REACHED",
                        format!("{used}/{} machines used; run `ferryx-cli account machines` to list and `ferryx-cli account machines remove <id>` to free a slot", entitlement.machine_limit),
                    )
                    .with_details(serde_json::json!({
                        "plan": plan_key_str(entitlement.effective_plan),
                        "limit": entitlement.machine_limit,
                        "used": used,
                    }));
                    // Return Ok(Err(refusal)) so the updated billing state is committed to SQLite,
                    // while the machine is not enrolled and the enrollment code is preserved.
                    return Ok(Err(refusal));
                }
            }

            if record.is_install_key() {
                // Install keys stay as the audit record of which machine consumed them.
                if let Some(stored) = store.enrollment_codes.get_mut(&code_hash) {
                    stored.consumed_at = Some(now);
                    stored.consumed_machine_id = Some(request_clone.machine_id.clone());
                }
            } else {
                store.enrollment_codes.remove(&code_hash);
            }
            let platform = platform_name(&request_clone.platform);
            let (machine_record_id, epoch) = match existing {
                Some(machine) => {
                    let epoch = machine.enrollment_epoch + 1;
                    let updated = MachineRecord {
                        machine_record_id: machine.machine_record_id.clone(),
                        owner_user_id: machine.owner_user_id.clone(),
                        machine_id: request_clone.machine_id.clone(),
                        display_name: request_clone.display_name.clone(),
                        public_key: request_clone.public_key.clone(),
                        attach_public_key: request_clone.attach_public_key.clone(),
                        relay_origin: state_clone.relay_origin.clone(),
                        platform,
                        enrollment_epoch: epoch,
                        enrolled_at: machine.enrolled_at,
                        last_seen_at: now,
                        // An older client sends no key; it must not wipe the one on record.
                        device_key: device_key.clone().or_else(|| machine.device_key.clone()),
                    };
                    // A re-key under a new machine id keeps the record (and its slot); rows that
                    // name the machine by its old id would otherwise point at nothing.
                    if taken_over {
                        // A reinstall is a new daemon: the old install's supervisor lease is
                        // released, as on revoke, instead of handed to a process that never held it.
                        tracing::info!(
                            machine_record_id = %machine.machine_record_id,
                            old_machine_id = %machine.machine_id,
                            new_machine_id = %updated.machine_id,
                            "enroll took over an offline record of the same device"
                        );
                        release_supervisor_leases_of(store, &machine.machine_id, now);
                        for pending in store.machine_requests.values_mut() {
                            if pending.machine_id == machine.machine_id {
                                pending.machine_id = updated.machine_id.clone();
                            }
                        }
                    } else if machine.machine_id != updated.machine_id {
                        for lease in store
                            .supervisor_leases
                            .values_mut()
                            .flat_map(|bots| bots.values_mut())
                        {
                            if lease.holder_machine_id == machine.machine_id {
                                lease.holder_machine_id = updated.machine_id.clone();
                                lease.updated_at = now.max(lease.updated_at.saturating_add(1));
                            }
                        }
                        for pending in store.machine_requests.values_mut() {
                            if pending.machine_id == machine.machine_id {
                                pending.machine_id = updated.machine_id.clone();
                            }
                        }
                    }
                    store
                        .machines
                        .insert(updated.machine_record_id.clone(), updated.clone());
                    (updated.machine_record_id, epoch)
                }
                None => {
                    let record = MachineRecord {
                        machine_record_id: uuid::Uuid::new_v4().to_string(),
                        owner_user_id: user_id.clone(),
                        machine_id: request_clone.machine_id.clone(),
                        display_name: request_clone.display_name.clone(),
                        public_key: request_clone.public_key.clone(),
                        attach_public_key: request_clone.attach_public_key.clone(),
                        relay_origin: state_clone.relay_origin.clone(),
                        platform,
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key,
                    };
                    store
                        .machines
                        .insert(record.machine_record_id.clone(), record.clone());
                    (record.machine_record_id, 1)
                }
            };
            Ok(Ok((user_id, machine_record_id, epoch)))
        })?;
        decision
        })())
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))??;

    Ok(Json(AccountEnrollResponse {
        account_id: user_id,
        machine_record_id,
        relay_origin: state.relay_origin.clone(),
        enrolled_at: now,
        enrollment_epoch: epoch.to_string(),
    }))
}

pub async fn issue_grant(
    State(state): State<Arc<AccountState>>,
    axum::extract::Path(machine_record_id): axum::extract::Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<AccountGrantResponse>, ApiError> {
    let request: AccountGrantRequest = parse_json(body).await?;
    let now = now_secs();
    let billing_now = crate::billing::routes::billing_now();

    let state_clone = state.clone();
    let machine_record_id_clone = machine_record_id.clone();
    let request_clone = request.clone();
    let headers_clone = headers.clone();

    let (grant, pairing_token, machine, _offer, sealed_offer, submission) =
        ferryx_foundation::blocking::run_blocking(move || {
            Ok((|| -> Result<_, ApiError> {
                let user = require_user(&state_clone, &headers_clone)?;

                let decision = state_clone.mutate(|store| {
                    let machine = store
                        .machines
                        .get(&machine_record_id_clone)
                        .cloned()
                        .ok_or_else(|| {
                            ApiError::new(
                                StatusCode::NOT_FOUND,
                                "MACHINE_NOT_FOUND",
                                "no such machine",
                            )
                        })?;
                    if machine.owner_user_id != user.user_id {
                        return Err(ApiError::new(
                            StatusCode::NOT_FOUND,
                            "MACHINE_NOT_FOUND",
                            "no such machine on this account",
                        ));
                    }
                    if machine.enrollment_epoch.to_string() != request_clone.enrollment_epoch {
                        return Err(ApiError::new(
                            StatusCode::CONFLICT,
                            "ACCOUNT_ENROLLMENT_EPOCH_MISMATCH",
                            "machine re-enrolled since this view was fetched",
                        ));
                    }

                    if state_clone.deployment_mode.is_billing_enabled() {
                        let entitlement = crate::billing::routes::entitlement_for_user_in_store(
                            store,
                            &user.user_id,
                            billing_now,
                        );
                        if !entitlement.remote_allowed {
                            let owner_key = owner_key_for_user(store, &user.user_id);
                            let stopped_at = store
                                .billing_states
                                .get(&owner_key)
                                .and_then(|b| b.stopped_at)
                                .or(Some(billing_now));
                            let refusal = ApiError::new(
                                StatusCode::PAYMENT_REQUIRED,
                                "REMOTE_SUSPENDED",
                                "remote access is suspended for this account",
                            )
                            .with_details(serde_json::json!({
                                "plan": plan_key_str(entitlement.effective_plan),
                                "status": entitlement_status_str(entitlement.status),
                                "graceEndsAt": entitlement.grace_ends_at,
                                "stoppedAt": stopped_at,
                            }));
                            // Return Ok(Err(refusal)) so the updated billing state is committed to SQLite,
                            // while the grant is not issued.
                            return Ok(Err(refusal));
                        }
                    }

                    let pairing_token = random_token();
                    let grant = GrantRecord {
                        grant_id: uuid::Uuid::new_v4().to_string(),
                        machine_record_id: machine.machine_record_id.clone(),
                        owner_user_id: machine.owner_user_id.clone(),
                        pairing_token_hash: token_hash(&pairing_token),
                        grant_scope: scope_name(request_clone.grant_scope),
                        device_attach_public_key: request_clone.attach_public_key.clone(),
                        installation_id: request_clone.installation_id.clone(),
                        issued_at: now,
                        expires_at: now + GRANT_TTL.as_secs(),
                    };
                    store.grants.insert(grant.grant_id.clone(), grant.clone());
                    let offer = AccountGrantOffer {
                        grant_id: grant.grant_id.clone(),
                        machine_id: machine.machine_id.clone(),
                        enrollment_epoch: machine.enrollment_epoch.to_string(),
                        pairing_token: pairing_token.clone(),
                        device_label: request_clone.device_label.clone(),
                        installation_id: request_clone.installation_id.clone(),
                        grant_scope: request_clone.grant_scope,
                        expires_at: grant.expires_at,
                        device_attach_public_key: request_clone.attach_public_key.clone(),
                        account_machine_id: requester_machine_id(
                            store,
                            &user.user_id,
                            &machine.machine_record_id,
                            &request_clone,
                            now,
                        )?,
                    };
                    Ok(Ok((grant, pairing_token, machine, offer)))
                })?;

                let (grant, pairing_token, machine, offer) = decision?;

                let sealed_offer = serde_json::to_vec(&offer)
                    .map_err(|error| ApiError::internal(error.to_string()))
                    .and_then(|plaintext| {
                        ferryx_remote_core::sealed_offer::seal_offer(
                            &machine.attach_public_key,
                            &machine.machine_id,
                            &offer.enrollment_epoch,
                            &plaintext,
                        )
                        .map_err(|error| ApiError::internal(error.to_string()))
                    })
                    .map(|sealed| AccountGrantOfferEnvelope {
                        machine_id: machine.machine_id.clone(),
                        enrollment_epoch: offer.enrollment_epoch.clone(),
                        sealed: STANDARD.encode(sealed),
                    })?;

                let signing_key = state_clone.signing_key().map_err(|error| {
                    ApiError::internal(format!("signing key unavailable: {error}"))
                })?;
                let mut submission = GrantSubmission {
                    machine_id: machine.machine_id.clone(),
                    enrollment_epoch: offer.enrollment_epoch.clone(),
                    envelope: sealed_offer.clone(),
                    signature: String::new(),
                };
                let signing_input = submission_signing_input(&submission);
                let signature = signing_key.sign(&signing_input);
                submission.signature = STANDARD.encode(signature.to_bytes());

                Ok((
                    grant,
                    pairing_token,
                    machine,
                    offer,
                    sealed_offer,
                    submission,
                ))
            })())
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))??;

    let relay_url = format!(
        "{}/api/v1/attach/grant",
        ferryx_remote_core::relay_url::live_relay_url(&machine.relay_origin).trim_end_matches('/')
    );
    let rollback_grant = || {
        let rollback_state = state.clone();
        let rollback_grant_id = grant.grant_id.clone();
        let log_grant_id = rollback_grant_id.clone();
        async move {
            let rollback_res = ferryx_foundation::blocking::run_blocking(move || {
                Ok(rollback_state.mutate(|store| {
                    store.grants.remove(&rollback_grant_id);
                    Ok(())
                }))
            })
            .await;
            match rollback_res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(api_err)) => {
                    eprintln!("failed to rollback grant {log_grant_id}: {api_err:?}");
                    Err(api_err)
                }
                Err(ipc_err) => {
                    eprintln!("failed to dispatch rollback grant {log_grant_id}: {ipc_err}");
                    Err(ApiError::internal(ipc_err.to_string()))
                }
            }
        }
    };

    let delivery_response = match state
        .http_client
        .post(&relay_url)
        .timeout(GRANT_DELIVERY_REQUEST_TIMEOUT)
        .json(&submission)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(error) => {
            if let Err(rb_err) = rollback_grant().await {
                eprintln!("rollback failed on delivery send error: {rb_err:?}");
            }
            return Err(ApiError::new(
                GRANT_DELIVERY_FAILURE_STATUS,
                "GRANT_DELIVERY_FAILED",
                format!("failed to deliver grant to relay at {relay_url}: {error}"),
            ));
        }
    };

    if !delivery_response.status().is_success() {
        let status = delivery_response.status();
        let body = delivery_response
            .text()
            .await
            .unwrap_or_else(|_| "<unreadable response body>".to_string());
        if let Err(rb_err) = rollback_grant().await {
            eprintln!("rollback failed on delivery status error: {rb_err:?}");
        }
        // The relay answers 404 when no control channel holds the machine.
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ApiError::new(
                GRANT_DELIVERY_FAILURE_STATUS,
                "MACHINE_OFFLINE",
                "machine is offline: its daemon is not connected to the relay",
            ));
        }
        return Err(ApiError::new(
            GRANT_DELIVERY_FAILURE_STATUS,
            "GRANT_DELIVERY_FAILED",
            format!("relay refused grant delivery with status {status}: {body}"),
        ));
    }

    let body_text = delivery_response.text().await.unwrap_or_default();
    let value: serde_json::Value = match serde_json::from_str(&body_text) {
        Ok(v) => v,
        Err(_) => {
            if let Err(rb_err) = rollback_grant().await {
                eprintln!("rollback failed on delivery response parse error: {rb_err:?}");
            }
            return Err(ApiError::new(
                GRANT_DELIVERY_FAILURE_STATUS,
                "GRANT_DELIVERY_FAILED",
                "relay returned invalid grant delivery response",
            ));
        }
    };

    if value.get("accepted").and_then(|v| v.as_bool()) == Some(false) {
        if let Err(rb_err) = rollback_grant().await {
            eprintln!("rollback failed on delivery rejected: {rb_err:?}");
        }
        return Err(ApiError::new(
            GRANT_DELIVERY_FAILURE_STATUS,
            "GRANT_DELIVERY_FAILED",
            "relay refused grant delivery",
        ));
    }

    let status = value
        .get("delivered")
        .and_then(|delivered| delivered.get("status"))
        .and_then(|s| s.as_str());

    match status {
        Some("ready") => {}
        Some(other) => {
            if let Err(rb_err) = rollback_grant().await {
                eprintln!("rollback failed on machine delivery error: {rb_err:?}");
            }
            return Err(ApiError::new(
                GRANT_DELIVERY_FAILURE_STATUS,
                "GRANT_DELIVERY_FAILED",
                format!("machine refused grant delivery: {other}"),
            ));
        }
        None => {
            if let Err(rb_err) = rollback_grant().await {
                eprintln!("rollback failed on missing delivered status: {rb_err:?}");
            }
            return Err(ApiError::new(
                GRANT_DELIVERY_FAILURE_STATUS,
                "GRANT_DELIVERY_FAILED",
                "relay grant delivery response missing delivered status",
            ));
        }
    }

    let machine_id = machine.machine_id.clone();
    // The machine already holds the grant, so a lost route answer must not fail it.
    let home = run_account_blocking(move || Ok(state.home_relay(&machine_id)))
        .await
        .unwrap_or_else(|error| {
            tracing::warn!("home relay lookup failed: {}", error.message);
            None
        });

    Ok(Json(AccountGrantResponse {
        grant_id: grant.grant_id,
        machine_id: machine.machine_id,
        relay_origin: machine.relay_origin,
        pairing_token,
        machine_attach_public_key: machine.attach_public_key,
        grant_scope: request.grant_scope,
        expires_at: grant.expires_at,
        sealed_offer: Some(sealed_offer),
        home,
    }))
}

pub fn router(state: Arc<AccountState>) -> Router {
    let limit = state.max_body_bytes;
    let mut router = Router::new()
        .route("/login", get(login_link_page).post(login_link_submit))
        .route("/approve", get(approve_guide_page))
        .route("/api/account/v1/public-key", get(get_public_key))
        .route("/api/account/v1/login/request", post(login_request))
        .route("/api/account/v1/login/poll", post(login_poll))
        .route("/api/account/v1/health", get(health_check))
        .route(
            "/api/account/v1/mail-alerts/register",
            post(super::mail_alerts::routes::register_device),
        )
        .route(
            "/api/account/v1/mail-alerts/confirm",
            post(super::mail_alerts::routes::confirm_device),
        )
        .route(
            "/api/account/v1/mail-alerts/mailboxes",
            get(super::mail_alerts::routes::list_mailboxes_handler)
                .post(super::mail_alerts::routes::create_mailbox_handler),
        )
        .route(
            "/api/account/v1/mail-alerts/mailboxes/{handle}",
            axum::routing::patch(super::mail_alerts::routes::update_mailbox_handler)
                .delete(super::mail_alerts::routes::delete_mailbox_handler),
        )
        .route(
            "/api/account/v1/mail-alerts/checkin",
            post(super::mail_alerts::routes::checkin_handler),
        )
        .route(
            "/api/account/v1/mail-alerts/device",
            axum::routing::delete(super::mail_alerts::routes::delete_device_handler),
        )
        .route("/api/account/v1/me", get(get_me))
        .route(
            "/api/account/v1/continuity",
            get(super::continuity::get)
                .put(super::continuity::put)
                // Continuity validates each field up to 4096 bytes, which four fields can exceed,
                // so it raises the body limit above the router-wide one rather than answering
                // `413` where the handler types `400 INVALID_CONTINUITY`.
                .layer(DefaultBodyLimit::max(
                    super::continuity::MAX_BODY_BYTES.max(limit),
                )),
        )
        .route(
            "/api/account/v1/sidebar",
            get(super::sidebar_doc::get)
                .put(super::sidebar_doc::put)
                // The handler answers a typed `413 SIDEBAR_TOO_LARGE` past 64 KiB, so the route
                // limit sits above it, like continuity's.
                .layer(DefaultBodyLimit::max(
                    super::sidebar_doc::MAX_BODY_BYTES.max(limit),
                )),
        )
        .route("/api/account/v1/login/consume", post(login_consume))
        .route("/api/account/v1/device/request", post(device_request))
        .route("/api/account/v1/device/poll", post(device_poll))
        .route(
            "/api/account/v1/device/approve",
            get(device_approve_page).post(device_approve_submit),
        )
        .route("/api/account/v1/logout", post(logout))
        .route(
            "/api/account/v1/account/delete",
            post(super::deletion::delete_account),
        )
        .route(
            "/api/account/v1/enrollment-codes",
            post(create_enrollment_code),
        )
        .route("/api/account/v1/machines", get(list_machines))
        .route(
            "/api/account/v1/machines/{machine_record_id}/revoke",
            post(revoke_machine),
        )
        .route(
            "/api/account/v1/install-keys",
            post(super::install_keys::issue_install_key)
                .get(super::install_keys::list_install_keys),
        )
        .route(
            "/api/account/v1/install-keys/{key_id}/revoke",
            post(super::install_keys::revoke_install_key),
        )
        .route(
            "/api/account/v1/machine-requests",
            post(super::machine_requests::create_machine_request)
                .get(super::machine_requests::list_pending_machine_requests),
        )
        .route(
            "/api/account/v1/machine-requests/poll",
            post(super::machine_requests::poll_machine_request),
        )
        .route(
            "/api/account/v1/machine-requests/lookup",
            post(super::machine_requests::lookup_machine_request),
        )
        .route(
            "/api/account/v1/machine-requests/{request_id}/approve",
            post(super::machine_requests::approve_machine_request),
        )
        .route(
            "/api/account/v1/machine-requests/{request_id}/deny",
            post(super::machine_requests::deny_machine_request),
        )
        .route(
            "/api/account/v1/machines/enroll/challenge",
            post(enroll_challenge),
        )
        .route("/api/account/v1/machines/enroll", post(enroll))
        .route(
            "/api/account/v1/machines/{machine_record_id}/grants",
            post(issue_grant),
        )
        .route(
            "/api/account/v1/machines/{machine_id}/peer-record",
            get(get_peer_record),
        )
        .merge(super::browser_sync::routes())
        .merge(super::mail_sync::routes());

    // Self-hosted deployments never expose billing, lease or team routes: nothing is registered,
    // so every billing path answers the router default 404.
    if state.deployment_mode.is_billing_enabled() {
        router = router.merge(crate::billing::routes::billing_routes(
            crate::billing::lemonsqueezy::LemonSqueezyConfig::from_env(),
        ));
    }

    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            standby_write_guard,
        ))
        .layer(DefaultBodyLimit::max(limit))
        .with_state(state)
}

/// Refuses every non-read request on a warm standby before any handler runs, so a client gets
/// the typed `ACCOUNT_STORE_READ_ONLY` error instead of a half-validated request. The store
/// itself refuses writes as well (`store_sqlite::mutate_transaction`), which also covers the
/// few GET handlers that write.
async fn standby_write_guard(
    State(state): State<Arc<AccountState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let read = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    );
    if !read && state.is_read_only() {
        return ApiError::read_only().into_response();
    }
    next.run(request).await
}

/// The account router as the standalone `ferryx-account` binary serves it. The desktop app
/// (`tauri://localhost`) and the mobile app call the account API cross-origin, so it
/// answers preflights and carries the same CORS headers the relay adds when it embeds
/// [`router`] (`relay_router_with_account`). The relay applies its own layer instead of this one.
pub fn standalone_router(state: Arc<AccountState>) -> Router {
    router(state).layer(axum::middleware::from_fn(account_cors_middleware))
}

fn apply_account_cors_headers(headers: &mut HeaderMap) {
    use axum::http::{header, HeaderValue};
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "Authorization, Content-Type, X-Device-Name, X-Requested-With, Accept, X-Ferryx-Client-Build",
        ),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
}

async fn account_cors_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.method() == axum::http::Method::OPTIONS {
        let mut response = StatusCode::OK.into_response();
        apply_account_cors_headers(response.headers_mut());
        return response;
    }
    let mut response = next.run(request).await;
    apply_account_cors_headers(response.headers_mut());
    response
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    state: Arc<AccountState>,
) -> Result<(), String> {
    // The grace, suspension and recovery notices are clock-driven and must fire while the
    // entitlement state stays unchanged, so commercial deployments run one background notice
    // sweeper. Self-host never enables billing and must not start it.
    let sweeper = state
        .deployment_mode
        .is_billing_enabled()
        .then(|| crate::billing::notices::spawn_billing_notice_sweeper(Arc::clone(&state)));
    let expiry = (!state.is_read_only())
        .then(|| crate::mail_alerts::spawn_expiry_sweeper(state.data_dir.clone()));
    let served = axum::serve(
        listener,
        standalone_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .map_err(|error| format!("account server failed: {error}"));
    for task in sweeper.into_iter().chain(expiry) {
        task.abort();
    }
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer_at(ip: &str) -> Peer {
        let addr = std::net::SocketAddr::new(ip.parse().unwrap(), 443);
        Some(axum::Extension(axum::extract::ConnectInfo(addr)))
    }

    fn read_magic_link(mail_dir: &std::path::Path) -> String {
        let entries: Vec<_> = std::fs::read_dir(mail_dir)
            .expect("mail dir")
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "device request sends exactly one magic link"
        );
        std::fs::read_to_string(entries[0].path()).expect("magic link content")
    }

    fn extract_token(approve_url: &str) -> String {
        assert!(
            approve_url.contains("/api/account/v1/device/approve?code="),
            "magic link must target the device approve endpoint: {approve_url}"
        );
        let token = approve_url
            .split("token=")
            .nth(1)
            .expect("magic link carries the email token")
            .to_string();
        assert!(!token.is_empty(), "email token must not be empty");
        token
    }

    #[tokio::test]
    async fn device_flow_lifecycle_request_poll_approve() {
        let tmp = tempfile::tempdir().unwrap();
        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir.clone()));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));

        let req_body = serde_json::to_vec(&serde_json::json!({
            "email": "headless@test.local"
        }))
        .unwrap();
        let resp = device_request(
            State(state.clone()),
            HeaderMap::new(),
            None,
            Bytes::from(req_body),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(resp.interval, 2);
        assert!(!resp.user_code.is_empty());
        assert_eq!(resp.verification_uri, "https://relay.test/approve");

        let wire = serde_json::to_value(&resp).expect("serialize response");
        assert!(
            wire.get("verificationUriComplete").is_none(),
            "the approval URL must never be returned to the client"
        );

        let approve_url = read_magic_link(&mail_dir);
        assert!(
            approve_url.contains(&format!("code={}", resp.user_code)),
            "magic link must carry the displayed user code"
        );
        let valid_token = extract_token(&approve_url);

        let poll_body = serde_json::to_vec(&serde_json::json!({
            "deviceCode": resp.device_code
        }))
        .unwrap();
        let pending = device_poll(State(state.clone()), Bytes::from(poll_body.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(pending.status, "authorization_pending");
        assert!(pending.enrollment_code.is_none());

        let rejected = device_approve_get(
            State(state.clone()),
            DeviceApproveQuery {
                code: resp.user_code.clone(),
                token: "wrong_token".into(),
            },
        )
        .await;
        let error = match rejected {
            Err(error) => error,
            Ok(_) => panic!("approval without the emailed token must fail"),
        };
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
        assert_eq!(error.code, "EMAIL_TOKEN_INVALID");

        let still_pending = device_poll(State(state.clone()), Bytes::from(poll_body.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(still_pending.status, "authorization_pending");
        assert!(still_pending.enrollment_code.is_none());

        let approve_res = device_approve_get(
            State(state.clone()),
            DeviceApproveQuery {
                code: resp.user_code.clone(),
                token: valid_token.clone(),
            },
        )
        .await;
        let confirm = approve_res.expect("the emailed token opens the confirmation page");
        assert!(
            confirm.contains(&resp.user_code),
            "the confirmation page shows the code the computer displays"
        );
        assert!(
            confirm.contains("method=\"post\""),
            "approval is a POST behind the page's button"
        );
        let after_get = device_poll(State(state.clone()), Bytes::from(poll_body.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(
            after_get.status, "authorization_pending",
            "opening the emailed link (a GET, as a mail scanner does) must not approve"
        );
        assert!(after_get.enrollment_code.is_none());

        let page = device_approve_post(
            State(state.clone()),
            DeviceApproveQuery {
                code: resp.user_code.clone(),
                token: valid_token.clone(),
            },
        )
        .await
        .expect("the POST with the emailed token approves the machine");
        assert!(
            page.contains("Computer approved"),
            "the browser sees a branded confirmation, not raw JSON"
        );
        assert!(
            !page.contains("href=\"/\""),
            "the approval page must not funnel the browser into the web app"
        );

        let approved = device_poll(State(state.clone()), Bytes::from(poll_body))
            .await
            .unwrap()
            .0;
        assert_eq!(approved.status, "approved");
        assert!(approved.enrollment_code.is_some());
        let session = approved
            .session_token
            .expect("an approved poll carries an account session");
        let user = state
            .read(|store| Ok(store.user_for_session(&session, now_secs()).cloned()))
            .unwrap()
            .expect("the minted session resolves to the approving user");
        assert_eq!(user.email, "headless@test.local");
    }

    /// The emailed approval link is opened by a browser, so a bad or missing token must render a
    /// page a person can read - not the JSON an API client parses. The two branches decide whether
    /// the owner sees "This link is incomplete" or a raw \`{"code":...}\` body.
    #[tokio::test]
    async fn device_approve_page_renders_html_for_browsers_and_json_for_clients() {
        let tmp = tempfile::tempdir().unwrap();
        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir.clone()));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));

        let browser = |accept: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(axum::http::header::ACCEPT, accept.parse().unwrap());
            headers
        };
        let missing_token = || DeviceApproveQuery {
            code: "ABCD-1234".into(),
            token: String::new(),
        };
        let html_accept = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

        let response = device_approve_page(
            State(state.clone()),
            browser(html_accept),
            axum::extract::Query(missing_token()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            content_type.starts_with("text/html"),
            "a browser navigation must get a page, got {content_type}"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            html.contains("This link is incomplete"),
            "the browser sees a human-readable reason, not a JSON code"
        );
        assert!(
            !html.contains("\"EMAIL_TOKEN_REQUIRED\""),
            "the browser page must not leak the machine-readable error envelope"
        );
        assert!(
            !html.contains("href=\"/\""),
            "the failure page must not funnel the browser into the web app"
        );

        let response = device_approve_page(
            State(state),
            browser("application/json"),
            axum::extract::Query(missing_token()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            content_type.starts_with("application/json"),
            "an API client keeps the structured body, got {content_type}"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["code"], "EMAIL_TOKEN_REQUIRED");
    }

    /// The confirmation page's button posts a urlencoded form; the handler approves from it and
    /// a browser gets the success page.
    #[tokio::test]
    async fn device_approve_submit_approves_from_the_posted_form() {
        let tmp = tempfile::tempdir().unwrap();
        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir.clone()));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));
        let req_body = serde_json::to_vec(&serde_json::json!({
            "email": "form@test.local"
        }))
        .unwrap();
        let resp = device_request(
            State(state.clone()),
            HeaderMap::new(),
            None,
            Bytes::from(req_body),
        )
        .await
        .unwrap()
        .0;
        let token = extract_token(&read_magic_link(&mail_dir));
        let mut browser = HeaderMap::new();
        browser.insert(axum::http::header::ACCEPT, "text/html".parse().unwrap());

        let response = device_approve_submit(
            State(state.clone()),
            browser,
            Ok(axum::extract::Form(DeviceApproveQuery {
                code: resp.user_code.to_lowercase(),
                token,
            })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let poll_body = serde_json::to_vec(&serde_json::json!({
            "deviceCode": resp.device_code
        }))
        .unwrap();
        let approved = device_poll(State(state.clone()), Bytes::from(poll_body))
            .await
            .unwrap()
            .0;
        assert_eq!(approved.status, "approved");
    }

    #[tokio::test]
    async fn login_poll_returns_pending_until_the_browser_consumes_the_code() {
        let tmp = tempfile::tempdir().unwrap();
        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir.clone()));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));

        let req_body = serde_json::to_vec(&serde_json::json!({
            "email": "user@test.local"
        }))
        .unwrap();
        let (status, resp) = login_request(State(state.clone()), Bytes::from(req_body))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(!resp.login_handle.is_empty());

        let mail_url = read_magic_link(&mail_dir);
        assert!(
            mail_url.contains("/login?code="),
            "mailed url must be browser flow /login?code=: {mail_url}"
        );
        assert!(
            !mail_url.contains(&resp.login_handle),
            "mailed url must never contain loginHandle: {mail_url}"
        );
        let code = mail_url
            .split("code=")
            .nth(1)
            .expect("code in mail url")
            .to_string();

        // 1. Poll before browser consumption -> pending, no token
        let poll_body = serde_json::to_vec(&serde_json::json!({
            "loginHandle": resp.login_handle
        }))
        .unwrap();
        let pending = login_poll(State(state.clone()), Bytes::from(poll_body.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(pending.status, "pending");
        assert!(pending.token.is_none());

        // 2. Browser consumes the code -> returns a token
        let consume_body = serde_json::to_vec(&serde_json::json!({
            "code": code
        }))
        .unwrap();
        let browser_session =
            login_consume(State(state.clone()), Bytes::from(consume_body.clone()))
                .await
                .unwrap()
                .0;
        assert!(!browser_session.token.is_empty());
        assert_eq!(browser_session.email, "user@test.local");

        // 3. Poll after browser consumption -> approved, mints session for app
        let approved = login_poll(State(state.clone()), Bytes::from(poll_body.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(approved.status, "approved");
        assert!(approved.token.is_some());
        assert_eq!(approved.email.as_deref(), Some("user@test.local"));
        assert_eq!(
            approved.account_id.as_deref(),
            Some(browser_session.account_id.as_str())
        );

        // 4. Poll third time -> fails with 401 LOGIN_HANDLE_INVALID (record was removed)
        let third_poll_err = login_poll(State(state.clone()), Bytes::from(poll_body))
            .await
            .unwrap_err();
        assert_eq!(third_poll_err.status, StatusCode::UNAUTHORIZED);
        assert_eq!(third_poll_err.code, "LOGIN_HANDLE_INVALID");

        // 5. Second consume with same code -> fails with 401 LOGIN_CODE_USED
        let second_consume_err = login_consume(State(state.clone()), Bytes::from(consume_body))
            .await
            .unwrap_err();
        assert_eq!(second_consume_err.status, StatusCode::UNAUTHORIZED);
        assert_eq!(second_consume_err.code, "LOGIN_CODE_USED");
    }

    #[tokio::test]
    async fn the_emailed_link_signs_in_only_the_polling_app() {
        let tmp = tempfile::tempdir().unwrap();
        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir.clone()));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));
        let body = serde_json::to_vec(&serde_json::json!({ "email": "user@test.local" })).unwrap();
        let (_, requested) = login_request(State(state.clone()), Bytes::from(body))
            .await
            .unwrap();
        let code = read_magic_link(&mail_dir)
            .split("code=")
            .nth(1)
            .expect("code in mail url")
            .to_string();
        let query = |code: &str| LoginLinkQuery { code: code.into() };
        let poll = || {
            let body =
                serde_json::to_vec(&serde_json::json!({ "loginHandle": requested.login_handle }))
                    .unwrap();
            login_poll(State(state.clone()), Bytes::from(body))
        };

        // Opening the link, as a mail scanner does, changes nothing.
        for _ in 0..2 {
            let page =
                login_link_page(State(state.clone()), axum::extract::Query(query(&code))).await;
            assert_eq!(page.status(), StatusCode::OK);
            let html = axum::body::to_bytes(page.into_body(), 64 * 1024)
                .await
                .unwrap();
            let html = String::from_utf8(html.to_vec()).unwrap();
            assert!(html.contains(&format!(r#"name="code" value="{code}""#)));
        }
        assert_eq!(poll().await.unwrap().0.status, "pending");

        let submitted =
            login_link_submit(State(state.clone()), Ok(axum::extract::Form(query(&code)))).await;
        assert_eq!(submitted.status(), StatusCode::OK);
        assert_eq!(
            state.read(|store| Ok(store.sessions.len())).unwrap(),
            0,
            "the browser gets no session"
        );
        assert!(poll().await.unwrap().0.token.is_some());

        // A used, unknown or marked-up code answers the dead-link page and is never echoed.
        for dead in [code.as_str(), "<script>x</script>", ""] {
            let page =
                login_link_page(State(state.clone()), axum::extract::Query(query(dead))).await;
            assert_eq!(page.status(), StatusCode::UNAUTHORIZED);
            let html = axum::body::to_bytes(page.into_body(), 64 * 1024)
                .await
                .unwrap();
            assert!(!String::from_utf8(html.to_vec())
                .unwrap()
                .contains("<script>"));
            let submitted =
                login_link_submit(State(state.clone()), Ok(axum::extract::Form(query(dead)))).await;
            assert_eq!(submitted.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn the_approve_page_shows_only_the_characters_of_a_user_code() {
        let page = approve_guide_page(axum::extract::Query(ApproveGuideQuery {
            code: "abcd-2345\"><script>x</script>".into(),
        }))
        .await
        .0;
        assert!(page.contains(r#"<span class="code">ABCD-2345SCRIPTX</span>"#));
        assert!(!page.contains("<script>"));
    }

    #[tokio::test]
    async fn device_request_rejects_invalid_email() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));

        for email in ["", "not-an-email"] {
            let req_body = serde_json::to_vec(&serde_json::json!({ "email": email })).unwrap();
            let error = device_request(
                State(state.clone()),
                HeaderMap::new(),
                None,
                Bytes::from(req_body),
            )
            .await
            .expect_err("invalid email must be rejected");
            assert_eq!(error.status, StatusCode::BAD_REQUEST);
            assert_eq!(error.code, "BAD_REQUEST");
            assert_eq!(error.message, "valid email is required");
        }
    }

    /// Every device request mails an approval link, so one address and one recipient are each
    /// throttled; a refused request sends no mail.
    #[tokio::test]
    async fn device_request_is_rate_limited_per_address_and_per_recipient() {
        let tmp = tempfile::tempdir().unwrap();
        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir.clone()));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_limits(2, DEFAULT_MAX_BODY_BYTES),
        );
        let from = peer_at;
        let body = |email: &str| {
            Bytes::from(serde_json::to_vec(&serde_json::json!({ "email": email })).unwrap())
        };
        let mails = || std::fs::read_dir(&mail_dir).unwrap().count();

        // Per recipient: the login budget (2 per hour here) also caps one address's device mail.
        for ip in ["198.51.100.1", "198.51.100.2"] {
            let _ = device_request(
                State(state.clone()),
                HeaderMap::new(),
                from(ip),
                body("victim@test.local"),
            )
            .await
            .expect("within the recipient budget");
        }
        let refused = device_request(
            State(state.clone()),
            HeaderMap::new(),
            from("198.51.100.3"),
            body("victim@test.local"),
        )
        .await
        .expect_err("a third mail to one recipient within the hour is refused");
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.code, "DEVICE_RATE_LIMITED");
        assert_eq!(mails(), 2, "a refused request sends no mail");

        // Per address: one address cannot fan out across many recipients.
        for index in 0..DEVICE_REQUEST_PER_IP_PER_WINDOW {
            let _ = device_request(
                State(state.clone()),
                HeaderMap::new(),
                from("203.0.113.9"),
                body(&format!("user{index}@test.local")),
            )
            .await
            .expect("within the address budget");
        }
        let refused = device_request(
            State(state.clone()),
            HeaderMap::new(),
            from("203.0.113.9"),
            body("one-more@test.local"),
        )
        .await
        .expect_err("one address past its budget is refused");
        assert_eq!(refused.code, "DEVICE_RATE_LIMITED");
        assert_eq!(mails(), 2 + DEVICE_REQUEST_PER_IP_PER_WINDOW);
    }

    #[tokio::test]
    async fn account_signing_key_is_stable_across_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir));

        let state1 = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer.clone(),
        ));
        let pk1 = state1.account_public_key();
        assert!(!pk1.is_empty(), "public key must not be empty");

        let key_file = tmp.path().join("account-signing-key.json");
        assert!(
            key_file.exists(),
            "signing key file must be created on disk"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&key_file).unwrap();
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "signing key file must be mode 0600 on unix"
            );
        }

        let state2 = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));
        let pk2 = state2.account_public_key();
        assert_eq!(
            pk1, pk2,
            "reloading the same directory must yield the same public key"
        );
    }

    #[tokio::test]
    async fn public_key_endpoint_returns_base64_pinned_key() {
        let tmp = tempfile::tempdir().unwrap();
        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));
        let expected_key = state.account_public_key();

        let resp = get_public_key(State(state))
            .await
            .expect("valid public key")
            .0;
        assert_eq!(resp.public_key, expected_key);

        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(
            json.get("publicKey").and_then(|v| v.as_str()),
            Some(expected_key.as_str())
        );
    }

    #[tokio::test]
    async fn public_key_endpoint_corrupt_key_returns_500_without_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        let key_file = tmp.path().join("account-signing-key.json");
        std::fs::write(
            &key_file,
            b"{\"publicKey\":\"corrupt\",\"privateKey\":\"invalid\"}",
        )
        .unwrap();

        let mail_dir = tmp.path().join("mail");
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(mail_dir));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));

        let err = get_public_key(State(state))
            .await
            .expect_err("corrupt signing key file must return an error response, not panic");
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.code, "INTERNAL_ERROR");
        assert!(err.message.contains("signing key unavailable"));
    }

    #[tokio::test]
    async fn health_endpoint_reports_ok_and_unknown_path_is_404() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let served_state = state.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router(served_state)).await;
        });

        let health = state
            .http_client
            .get(format!("{origin}/api/account/v1/health"))
            .send()
            .await
            .expect("health probe must be served");
        assert_eq!(health.status(), StatusCode::OK);
        let body = health.text().await.expect("health body must be readable");
        assert!(
            body.contains("\"ok\":true"),
            "health body must carry the ok:true marker: {body}"
        );

        // An unknown path under the same prefix must stay a 404, the signal the client keys off.
        let missing = state
            .http_client
            .get(format!("{origin}/api/account/v1/nope"))
            .send()
            .await
            .expect("unknown account path must still answer");
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    /// A warm standby answers reads but refuses an enrollment with the typed read-only error,
    /// and its store refuses a direct write, so it can never fork the primary's account data.
    #[tokio::test]
    async fn standby_refuses_enrollment_with_typed_read_only_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));
        assert!(!state.is_read_only());
        std::fs::write(
            tmp.path()
                .join(crate::store::store_sqlite::STANDBY_MARKER_FILENAME),
            b"",
        )
        .unwrap();
        assert!(state.is_read_only());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let served_state = state.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router(served_state)).await;
        });

        let health = state
            .http_client
            .get(format!("{origin}/api/account/v1/health"))
            .send()
            .await
            .expect("health probe must be served");
        assert_eq!(health.status(), StatusCode::OK);

        let enroll = state
            .http_client
            .post(format!("{origin}/api/account/v1/machines/enroll"))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .expect("enroll must answer");
        assert_eq!(enroll.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = enroll.json().await.expect("typed error body");
        assert_eq!(body["code"], "ACCOUNT_STORE_READ_ONLY");
        assert_eq!(body["details"]["role"], "standby");

        let direct = state.mutate(|_store| Ok(()));
        let error = direct.expect_err("the standby store must refuse writes");
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.code, "ACCOUNT_STORE_READ_ONLY");
    }

    fn setup_test_user_and_machine(
        state: &AccountState,
        relay_origin: &str,
    ) -> (String, MachineRecord) {
        let now = now_secs();
        let user_id = uuid::Uuid::new_v4().to_string();
        let session_token = random_token();
        let attach_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let attach_public = x25519_dalek::PublicKey::from(&attach_secret);
        let attach_public_key = STANDARD.encode(attach_public.as_bytes());

        let machine = MachineRecord {
            machine_record_id: uuid::Uuid::new_v4().to_string(),
            owner_user_id: user_id.clone(),
            // machines_machine_id_unique is a store-level unique index, so a fixed literal
            // collides as soon as one test mints a second machine into the same store.
            machine_id: format!("test-machine-{user_id}"),
            display_name: "Test Machine".to_string(),
            public_key: STANDARD.encode([1u8; 32]),
            attach_public_key,
            relay_origin: relay_origin.to_string(),
            platform: "macos".to_string(),
            enrollment_epoch: 1,
            enrolled_at: now,
            last_seen_at: now,
            device_key: None,
        };

        state
            .mutate(|store| {
                store.users.insert(
                    user_id.clone(),
                    UserRecord {
                        user_id: user_id.clone(),
                        // users_email_unique is a store-level unique index; the email must differ
                        // per fixture user even though the conflict target is only user_id.
                        email: format!("tester-{user_id}@example.com"),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    token_hash(&session_token),
                    SessionRecord {
                        user_id: user_id.clone(),
                        expires_at: now + 3600,
                    },
                );
                store
                    .machines
                    .insert(machine.machine_record_id.clone(), machine.clone());
                Ok(())
            })
            .unwrap();

        (session_token, machine)
    }

    #[tokio::test]
    async fn grant_request_delivers_verifiable_submission_to_relay() {
        use ferryx_remote_core::account_grants::verify_grant_signature;

        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, GrantSubmission)>(1);
        let stub_relay = Router::new().route(
            "/api/v1/attach/grant",
            post(move |body: Bytes| {
                let tx = tx.clone();
                async move {
                    let raw_body = String::from_utf8(body.to_vec()).expect("utf8 json");
                    let sub: GrantSubmission =
                        serde_json::from_str(&raw_body).expect("valid submission json");
                    let _ = tx.send((raw_body, sub)).await;
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "accepted": true,
                            "delivered": { "grantId": "g1", "status": "ready" }
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = listener.local_addr().unwrap();
        let relay_origin = format!("http://{relay_addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, stub_relay).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));

        let (session_token, machine) = setup_test_user_and_machine(&state, &relay_origin);

        let device_attach_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let device_attach_public = x25519_dalek::PublicKey::from(&device_attach_secret);
        let device_attach_key = STANDARD.encode(device_attach_public.as_bytes());

        let req_body = serde_json::to_vec(&AccountGrantRequest {
            machine_record_id: machine.machine_record_id.clone(),
            enrollment_epoch: "1".into(),
            device_label: "iPhone".into(),
            installation_id: "inst-test".into(),
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: device_attach_key,
            requester_machine: None,
        })
        .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token}").parse().unwrap(),
        );

        let response = issue_grant(
            State(state.clone()),
            axum::extract::Path(machine.machine_record_id.clone()),
            headers,
            Bytes::from(req_body),
        )
        .await
        .expect("grant issuance and delivery must succeed");

        assert_eq!(response.0.machine_id, machine.machine_id);
        assert!(response.0.sealed_offer.is_some());

        let (raw_body, submission) = rx.recv().await.expect("relay must receive submission");
        assert_eq!(submission.machine_id, machine.machine_id);
        assert_eq!(submission.enrollment_epoch, "1");

        // Verify that the relay NEVER sees the pairing token or plaintext grant offer JSON
        let pairing_token = &response.0.pairing_token;
        assert!(
            !raw_body.contains(pairing_token),
            "relay submission body must never contain the plaintext pairing token"
        );
        let sealed_plaintext_json_fragment = format!("\"grantId\":\"{}\"", response.0.grant_id);
        assert!(
            !raw_body.contains(&sealed_plaintext_json_fragment),
            "relay submission body must not contain plaintext offer json fields"
        );
        assert!(
            !raw_body.contains("\"grantScope\""),
            "relay submission body must carry only ciphertext envelope, never unencrypted offer json"
        );

        let sealed_bytes = STANDARD
            .decode(&submission.envelope.sealed)
            .expect("valid base64 sealed offer");
        assert!(
            !String::from_utf8_lossy(&sealed_bytes).contains(pairing_token),
            "sealed envelope bytes must be encrypted ciphertext, never plaintext"
        );

        let account_pk = Some(state.account_public_key());
        assert_eq!(
            verify_grant_signature(&account_pk, &submission),
            Ok(()),
            "submission signature must verify against the account public key"
        );

        let foreign = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let foreign_key = Some(STANDARD.encode(foreign.verifying_key().as_bytes()));
        assert_eq!(
            verify_grant_signature(&foreign_key, &submission),
            Err(StatusCode::FORBIDDEN),
            "submission signature must fail against a valid but foreign key"
        );

        // Operator pinned an invalid Ed25519 point: distinct from signature mismatch
        let malformed_key = Some(STANDARD.encode([8u8; 32]));
        assert_eq!(
            verify_grant_signature(&malformed_key, &submission),
            Err(StatusCode::INTERNAL_SERVER_ERROR),
            "malformed pinned key must yield 500 internal server error"
        );

        assert_eq!(
            verify_grant_signature(&None, &submission),
            Err(StatusCode::FORBIDDEN),
            "submission signature must fail with no pinned key"
        );

        let grant_count = state.read(|s| Ok(s.grants.len())).unwrap();
        assert_eq!(grant_count, 1, "delivered grant must be recorded in store");
    }

    #[tokio::test]
    async fn delivery_failure_relay_refuses_or_unreachable_yields_503() {
        // Case A: Relay returns 403 Forbidden
        let stub_relay_403 = Router::new().route(
            "/api/v1/attach/grant",
            post(|| async { (StatusCode::FORBIDDEN, "unpinned relay refuses grant") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_origin_403 = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, stub_relay_403).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));

        let (session_token, machine) = setup_test_user_and_machine(&state, &relay_origin_403);
        let device_attach_key = STANDARD.encode([3u8; 32]);
        let req_body = serde_json::to_vec(&AccountGrantRequest {
            machine_record_id: machine.machine_record_id.clone(),
            enrollment_epoch: "1".into(),
            device_label: "iPhone".into(),
            installation_id: "inst-test".into(),
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: device_attach_key.clone(),
            requester_machine: None,
        })
        .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token}").parse().unwrap(),
        );

        let err_403 = issue_grant(
            State(state.clone()),
            axum::extract::Path(machine.machine_record_id.clone()),
            headers.clone(),
            Bytes::from(req_body.clone()),
        )
        .await
        .expect_err("relay 403 must fail grant issuance");

        assert_eq!(err_403.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err_403.code, "GRANT_DELIVERY_FAILED");
        assert!(err_403.message.contains("403"));

        let grants_after_403 = state.read(|s| Ok(s.grants.len())).unwrap();
        assert_eq!(
            grants_after_403, 0,
            "refused delivery must not leave orphan grant in store"
        );

        // Case B: Nothing is listening (closed port)
        let (session_token2, machine_dead) =
            setup_test_user_and_machine(&state, "http://127.0.0.1:1");
        let mut headers2 = HeaderMap::new();
        headers2.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token2}").parse().unwrap(),
        );
        let req_body2 = serde_json::to_vec(&AccountGrantRequest {
            machine_record_id: machine_dead.machine_record_id.clone(),
            enrollment_epoch: "1".into(),
            device_label: "iPhone".into(),
            installation_id: "inst-test-2".into(),
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: device_attach_key.clone(),
            requester_machine: None,
        })
        .unwrap();

        let err_unreachable = issue_grant(
            State(state.clone()),
            axum::extract::Path(machine_dead.machine_record_id.clone()),
            headers2,
            Bytes::from(req_body2),
        )
        .await
        .expect_err("unreachable relay must fail grant issuance");

        assert_eq!(err_unreachable.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err_unreachable.code, "GRANT_DELIVERY_FAILED");

        let grants_after_unreachable = state.read(|s| Ok(s.grants.len())).unwrap();
        assert_eq!(
            grants_after_unreachable, 0,
            "unreachable delivery must not leave orphan grant in store"
        );

        // Case C: Machine refused grant offer (status != "ready", e.g. ACCOUNT_OFFER_UNSEAL_FAILED)
        let stub_relay_refusal = Router::new().route(
            "/api/v1/attach/grant",
            post(|| async {
                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "accepted": true,
                        "delivered": {
                            "grantId": "g1",
                            "status": "ACCOUNT_OFFER_UNSEAL_FAILED"
                        }
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_origin_refusal = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, stub_relay_refusal).await;
        });

        let (session_token3, machine_refused) =
            setup_test_user_and_machine(&state, &relay_origin_refusal);
        let mut headers3 = HeaderMap::new();
        headers3.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token3}").parse().unwrap(),
        );
        let req_body3 = serde_json::to_vec(&AccountGrantRequest {
            machine_record_id: machine_refused.machine_record_id.clone(),
            enrollment_epoch: "1".into(),
            device_label: "iPhone".into(),
            installation_id: "inst-test-3".into(),
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: device_attach_key.clone(),
            requester_machine: None,
        })
        .unwrap();

        let err_refusal = issue_grant(
            State(state.clone()),
            axum::extract::Path(machine_refused.machine_record_id.clone()),
            headers3,
            Bytes::from(req_body3),
        )
        .await
        .expect_err("machine refusal status must fail grant issuance");

        assert_eq!(err_refusal.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err_refusal.code, "GRANT_DELIVERY_FAILED");
        assert!(
            err_refusal.message.contains("ACCOUNT_OFFER_UNSEAL_FAILED"),
            "refusal message must include status verbatim: {}",
            err_refusal.message
        );

        let grants_after_refusal = state.read(|s| Ok(s.grants.len())).unwrap();
        assert_eq!(
            grants_after_refusal, 0,
            "refused delivery must not leave orphan grant in store"
        );

        // Case D: Relay returns 200 with non-JSON body (e.g. captive portal or HTML)
        let stub_relay_html = Router::new().route(
            "/api/v1/attach/grant",
            post(|| async { (StatusCode::OK, "<html><body>Captive Portal</body></html>") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_origin_html = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, stub_relay_html).await;
        });

        let (session_token4, machine_html) =
            setup_test_user_and_machine(&state, &relay_origin_html);
        let mut headers4 = HeaderMap::new();
        headers4.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token4}").parse().unwrap(),
        );
        let req_body4 = serde_json::to_vec(&AccountGrantRequest {
            machine_record_id: machine_html.machine_record_id.clone(),
            enrollment_epoch: "1".into(),
            device_label: "iPhone".into(),
            installation_id: "inst-test-4".into(),
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: device_attach_key.clone(),
            requester_machine: None,
        })
        .unwrap();

        let err_html = issue_grant(
            State(state.clone()),
            axum::extract::Path(machine_html.machine_record_id.clone()),
            headers4,
            Bytes::from(req_body4),
        )
        .await
        .expect_err("non-JSON 200 body must fail grant issuance");

        assert_eq!(err_html.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err_html.code, "GRANT_DELIVERY_FAILED");

        let grants_after_html = state.read(|s| Ok(s.grants.len())).unwrap();
        assert_eq!(
            grants_after_html, 0,
            "non-JSON response must not leave orphan grant in store"
        );

        // Case E: Relay returns 200 with JSON but delivered is absent
        let stub_relay_no_delivered = Router::new().route(
            "/api/v1/attach/grant",
            post(|| async {
                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "accepted": true
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_origin_no_delivered = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, stub_relay_no_delivered).await;
        });

        let (session_token5, machine_no_delivered) =
            setup_test_user_and_machine(&state, &relay_origin_no_delivered);
        let mut headers5 = HeaderMap::new();
        headers5.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token5}").parse().unwrap(),
        );
        let req_body5 = serde_json::to_vec(&AccountGrantRequest {
            machine_record_id: machine_no_delivered.machine_record_id.clone(),
            enrollment_epoch: "1".into(),
            device_label: "iPhone".into(),
            installation_id: "inst-test-5".into(),
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: device_attach_key,
            requester_machine: None,
        })
        .unwrap();

        let err_no_delivered = issue_grant(
            State(state.clone()),
            axum::extract::Path(machine_no_delivered.machine_record_id.clone()),
            headers5,
            Bytes::from(req_body5),
        )
        .await
        .expect_err("absent delivered field must fail grant issuance");

        assert_eq!(err_no_delivered.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err_no_delivered.code, "GRANT_DELIVERY_FAILED");

        let grants_after_no_delivered = state.read(|s| Ok(s.grants.len())).unwrap();
        assert_eq!(
            grants_after_no_delivered, 0,
            "absent delivered response must not leave orphan grant in store"
        );
    }

    #[tokio::test]
    async fn delivery_to_offline_machine_yields_503_machine_offline() {
        // The relay answers 404 when no control channel holds the machine: it is offline.
        let stub_relay_offline = Router::new().route(
            "/api/v1/attach/grant",
            post(|| async { StatusCode::NOT_FOUND }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, stub_relay_offline).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));
        let (session_token, machine) = setup_test_user_and_machine(&state, &relay_origin);
        let req_body = serde_json::to_vec(&AccountGrantRequest {
            machine_record_id: machine.machine_record_id.clone(),
            enrollment_epoch: "1".into(),
            device_label: "iPhone".into(),
            installation_id: "inst-offline".into(),
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: STANDARD.encode([3u8; 32]),
            requester_machine: None,
        })
        .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token}").parse().unwrap(),
        );

        let err = issue_grant(
            State(state.clone()),
            axum::extract::Path(machine.machine_record_id.clone()),
            headers,
            Bytes::from(req_body),
        )
        .await
        .expect_err("an offline machine must fail grant issuance");

        // 503, not 502: Cloudflare replaces a 502 body, which hides the reason from the client.
        assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.code, "MACHINE_OFFLINE");
        assert_eq!(state.read(|s| Ok(s.grants.len())).unwrap(), 0);
    }

    #[tokio::test]
    async fn machine_online_status_freshness_and_liveness_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));
        let now = now_secs();

        // 1. Fresh machine (last_seen_at = now) -> online: true
        let (session_token, fresh_machine) =
            setup_test_user_and_machine(&state, "https://relay.test");
        let view = state.machine_view(&fresh_machine, now);
        assert!(
            view.online,
            "a machine seen within the freshness window must report online: true"
        );

        // 2. Stale machine (last_seen_at = now - 600s, beyond 300s window) -> online: false
        let mut stale_machine = fresh_machine.clone();
        stale_machine.last_seen_at = now.saturating_sub(MACHINE_ONLINE_FRESHNESS_WINDOW_SECS + 300);
        let stale_view = state.machine_view(&stale_machine, now);
        assert!(
            !stale_view.online,
            "a stale machine must report online: false"
        );

        // 3. Machine never seen (last_seen_at = 0) -> online: false
        let mut unseen_machine = fresh_machine.clone();
        unseen_machine.last_seen_at = 0;
        let unseen_view = state.machine_view(&unseen_machine, now);
        assert!(
            !unseen_view.online,
            "a machine with last_seen_at == 0 must report online: false"
        );

        // 4. Stale machine with live control channel probe -> online: true
        let live_machine_id = stale_machine.machine_id.clone();
        state.set_liveness_probe(Some(Arc::new(move |id| id == live_machine_id)));
        let live_view = state.machine_view(&stale_machine, now);
        assert!(
            live_view.online,
            "a machine with a live control channel probe must report online: true even if last_seen_at is stale"
        );

        // 5. Test through HTTP GET /api/account/v1/machines endpoint
        state.set_liveness_probe(None);
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token}").parse().unwrap(),
        );

        let machines_response = list_machines(State(state.clone()), headers)
            .await
            .expect("list_machines succeeds")
            .0;
        assert_eq!(machines_response.len(), 1);
        assert!(
            machines_response[0].online,
            "list_machines endpoint must report newly enrolled machine online: true"
        );

        // Update the machine in store to be stale
        state
            .mutate(|store| {
                if let Some(m) = store.machines.get_mut(&fresh_machine.machine_record_id) {
                    m.last_seen_at = now.saturating_sub(MACHINE_ONLINE_FRESHNESS_WINDOW_SECS + 100);
                }
                Ok(())
            })
            .unwrap();

        let mut headers2 = HeaderMap::new();
        headers2.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token}").parse().unwrap(),
        );
        let stale_response = list_machines(State(state.clone()), headers2)
            .await
            .expect("list_machines succeeds")
            .0;
        assert_eq!(stale_response.len(), 1);
        assert!(
            !stale_response[0].online,
            "list_machines endpoint must report stale machine online: false"
        );
    }

    #[tokio::test]
    async fn mutate_rolls_back_on_error_and_commits_on_success() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));

        // 1. Initial successful mutation
        state
            .mutate(|store| {
                store.users.insert(
                    "user_initial".into(),
                    UserRecord {
                        user_id: "user_initial".into(),
                        email: "initial@example.com".into(),
                        created_at: 1000,
                    },
                );
                Ok(())
            })
            .expect("initial mutation must commit");

        let initial_store = state.load().expect("load store");
        assert_eq!(initial_store.users.len(), 1);
        assert!(initial_store.users.contains_key("user_initial"));

        // 2. Failing mutation rolls back: closure modifies store in-memory then returns Err
        let mutate_err = state.mutate(|store| -> Result<(), ApiError> {
            store.users.insert(
                "user_transient".into(),
                UserRecord {
                    user_id: "user_transient".into(),
                    email: "transient@example.com".into(),
                    created_at: 2000,
                },
            );
            Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "INTENTIONAL_ERROR",
                "simulated failure before commit",
            ))
        });
        assert!(
            mutate_err.is_err(),
            "mutating closure returning Err must yield error"
        );
        let err = mutate_err.unwrap_err();
        assert_eq!(err.code, "INTENTIONAL_ERROR");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        // Verify rollback: user_transient was never committed to sqlite
        let store_after_abort = state.load().expect("load store after abort");
        assert_eq!(store_after_abort.users.len(), 1);
        assert!(!store_after_abort.users.contains_key("user_transient"));
        assert!(store_after_abort.users.contains_key("user_initial"));

        // 3. Second successful mutation commits cleanly
        state
            .mutate(|store| {
                store.users.insert(
                    "user_second".into(),
                    UserRecord {
                        user_id: "user_second".into(),
                        email: "second@example.com".into(),
                        created_at: 3000,
                    },
                );
                Ok(())
            })
            .expect("second mutation must commit");

        let store_after_second = state.load().expect("load store after second");
        assert_eq!(store_after_second.users.len(), 2);
        assert!(store_after_second.users.contains_key("user_initial"));
        assert!(store_after_second.users.contains_key("user_second"));
    }

    fn test_identity(machine_id: &str) -> ferryx_remote_core::auth::MachineIdentity {
        let key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        ferryx_remote_core::auth::MachineIdentity {
            machine_id: machine_id.into(),
            display_name: format!("{machine_id}-box"),
            public_key: STANDARD.encode(key.verifying_key().as_bytes()),
            private_key: STANDARD.encode(key.to_bytes()),
        }
    }

    fn test_enroll_request(
        state: &AccountState,
        identity: &ferryx_remote_core::auth::MachineIdentity,
        code: &str,
    ) -> AccountEnrollRequest {
        let challenge = state
            .open_challenge(&identity.machine_id)
            .expect("the machine holds no other open challenge");
        let now = now_secs();
        let code_hash = ferryx_remote_core::auth::enrollment_code_hash(code);
        let signature = ferryx_remote_core::auth::sign_account_enrollment(
            identity,
            &state.origin,
            &code_hash,
            &challenge.nonce,
            now,
        )
        .expect("sign enrollment");
        AccountEnrollRequest {
            api_version: 1,
            enrollment_code: code.to_string(),
            machine_id: identity.machine_id.clone(),
            display_name: identity.display_name.clone(),
            public_key: identity.public_key.clone(),
            attach_public_key: identity.public_key.clone(),
            platform: ferryx_remote_core::machine_error::Platform::Linux,
            app_version: "2026.930.1".into(),
            nonce: challenge.nonce,
            timestamp: now,
            signature,
            device_key: None,
        }
    }

    /// Seeds `count` already-enrolled machines for `user_id`, so a fixture reaches the Free
    /// limit (`FREE_HOSTS`) without enrolling each machine through the API.
    fn seed_filler_machines(store: &mut AccountStore, user_id: &str, count: u32, now: u64) {
        for index in 0..count {
            let record_id = format!("rec-filler-{user_id}-{index}");
            store.machines.insert(
                record_id.clone(),
                MachineRecord {
                    machine_record_id: record_id,
                    owner_user_id: user_id.into(),
                    machine_id: format!("filler-{user_id}-{index}"),
                    display_name: format!("Filler {index}"),
                    public_key: format!("pubkey-filler-{user_id}-{index}"),
                    attach_public_key: format!("attachkey-filler-{user_id}-{index}"),
                    relay_origin: "https://relay.test".into(),
                    platform: "linux".into(),
                    enrollment_epoch: 1,
                    enrolled_at: now,
                    last_seen_at: now,
                    device_key: None,
                },
            );
        }
    }

    #[tokio::test]
    async fn free_enroll_past_the_limit_is_402() {
        use crate::billing::entitlement::FREE_HOSTS;
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::Commercial),
        );

        let now = now_secs();
        let user_id = "test-user-free";
        let code1 = "free-code-1";
        let code2 = "free-code-2";

        state
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    UserRecord {
                        user_id: user_id.into(),
                        email: "free@example.com".into(),
                        created_at: now,
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code1),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code2),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                // The first FREE_HOSTS - 1 machines are already enrolled.
                seed_filler_machines(store, user_id, FREE_HOSTS - 1, now);
                Ok(())
            })
            .unwrap();

        let id1 = test_identity("free-machine-1");
        let req1 = test_enroll_request(&state, &id1, code1);
        let resp1 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req1).unwrap()),
        )
        .await
        .expect("the last machine within the Free limit must enroll");
        assert_eq!(resp1.0.account_id, user_id);

        let id2 = test_identity("free-machine-2");
        let req2 = test_enroll_request(&state, &id2, code2);
        let err2 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req2).unwrap()),
        )
        .await
        .expect_err("enrolling past the Free limit must fail with 402");
        assert_eq!(err2.status, StatusCode::PAYMENT_REQUIRED);
        assert_eq!(err2.code, "PLAN_LIMIT_REACHED");
        let details = err2.details.expect("PLAN_LIMIT_REACHED carries details");
        assert_eq!(details["plan"], "free");
        assert_eq!(details["limit"], FREE_HOSTS);
        assert_eq!(details["used"], FREE_HOSTS);
    }

    #[tokio::test]
    async fn reenroll_is_not_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::Commercial),
        );

        let now = now_secs();
        let user_id = "test-user-reenroll";
        let code1 = "reenroll-code-1";
        let code2 = "reenroll-code-2";

        state
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    UserRecord {
                        user_id: user_id.into(),
                        email: "reenroll@example.com".into(),
                        created_at: now,
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code1),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code2),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .unwrap();

        let id1 = test_identity("reenroll-machine");
        let req1 = test_enroll_request(&state, &id1, code1);
        let resp1 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req1).unwrap()),
        )
        .await
        .expect("initial enrollment must succeed");
        assert_eq!(resp1.0.enrollment_epoch, "1");
        let machine_rec_id = resp1.0.machine_record_id.clone();

        // Re-enrolling the same machine id: exempt from machine limit
        let req2 = test_enroll_request(&state, &id1, code2);
        let resp2 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req2).unwrap()),
        )
        .await
        .expect("re-enrollment must succeed and not be blocked by capacity");
        assert_eq!(resp2.0.enrollment_epoch, "2");
        assert_eq!(
            resp2.0.machine_record_id, machine_rec_id,
            "machine_record_id must be preserved across re-enrollment"
        );

        let store_after = state.load().expect("load store after reenroll");
        assert_eq!(
            store_after.machines.len(),
            1,
            "stored machines count must remain exactly 1 after reenrollment"
        );
        let stored_machine = store_after
            .machines
            .values()
            .find(|m| m.machine_id == id1.machine_id)
            .expect("machine must exist in store");
        assert_eq!(stored_machine.machine_record_id, machine_rec_id);
        assert_eq!(stored_machine.enrollment_epoch, 2);
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    /// Machine auth headers exactly as `account_reader_in_store` reads them: the caller signs
    /// `"{nonce}:{ts}"` with its enrolled key, so `nonce` is the thing a test can vary.
    fn machine_headers(
        identity: &ferryx_remote_core::auth::MachineIdentity,
        nonce: &str,
        timestamp: u64,
    ) -> HeaderMap {
        use crate::peer_record as pr;
        let signature = ferryx_remote_core::auth::sign_challenge(identity, nonce, timestamp)
            .expect("sign nonce");
        let mut headers = HeaderMap::new();
        headers.insert(
            pr::PEER_AUTH_MACHINE_HEADER,
            axum::http::HeaderValue::from_str(&identity.machine_id).unwrap(),
        );
        headers.insert(
            pr::PEER_AUTH_TS_HEADER,
            axum::http::HeaderValue::from_str(&timestamp.to_string()).unwrap(),
        );
        headers.insert(
            pr::PEER_AUTH_SIG_HEADER,
            axum::http::HeaderValue::from_str(&signature).unwrap(),
        );
        headers
    }

    fn machine_nonce(
        identity: &ferryx_remote_core::auth::MachineIdentity,
        method: &str,
        path: &str,
    ) -> String {
        format!(
            "ferryx-account-machine-v1:{}:{method}:{path}",
            identity.machine_id
        )
    }

    fn seed_user_with_session(state: &AccountState, user_id: &str) -> String {
        let now = now_secs();
        let token = random_token();
        let key = token_hash(&token);
        state
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    UserRecord {
                        user_id: user_id.into(),
                        email: format!("{user_id}@example.test"),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    key,
                    SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now + 3600,
                    },
                );
                Ok(())
            })
            .unwrap();
        token
    }

    /// Enrolls `identity` as `record_id` for `user_id` and issues it one live grant, so a test can
    /// tell "machine removed" apart from "machine removed with its grants".
    fn seed_machine_with_grant(
        state: &AccountState,
        user_id: &str,
        identity: &ferryx_remote_core::auth::MachineIdentity,
        record_id: &str,
        epoch: u64,
    ) {
        let now = now_secs();
        let grant_id = format!("grant-{record_id}");
        state
            .mutate(|store| {
                store.machines.insert(
                    record_id.into(),
                    MachineRecord {
                        machine_record_id: record_id.into(),
                        owner_user_id: user_id.into(),
                        machine_id: identity.machine_id.clone(),
                        display_name: identity.display_name.clone(),
                        public_key: identity.public_key.clone(),
                        attach_public_key: identity.public_key.clone(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: epoch,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                store.grants.insert(
                    grant_id.clone(),
                    GrantRecord {
                        grant_id,
                        machine_record_id: record_id.into(),
                        owner_user_id: user_id.into(),
                        pairing_token_hash: format!("hash-{record_id}"),
                        grant_scope: "machine".into(),
                        device_attach_public_key: STANDARD.encode([7u8; 32]),
                        installation_id: format!("install-{record_id}"),
                        issued_at: now,
                        expires_at: now + 600,
                    },
                );
                Ok(())
            })
            .unwrap();
    }

    const REVOKE_PREFIX: &str = "/api/account/v1/machines";

    fn revoke_path(record_id: &str) -> String {
        format!("{REVOKE_PREFIX}/{record_id}/revoke")
    }

    #[tokio::test]
    async fn owner_session_revoke_removes_the_machine_its_grants_and_frees_the_slot() {
        use crate::billing::entitlement::FREE_HOSTS;
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::Commercial),
        );
        let user_id = "revoke-owner";
        let token = seed_user_with_session(&state, user_id);
        let doomed = test_identity("revoke-doomed");
        seed_machine_with_grant(&state, user_id, &doomed, "rec-doomed", 1);
        let now = now_secs();
        state
            .mutate(|store| {
                seed_filler_machines(store, user_id, FREE_HOSTS - 1, now);
                Ok(())
            })
            .unwrap();

        let used_before = state.load().expect("load before revoke");
        assert_eq!(
            machines_used_for_user(&used_before, user_id),
            FREE_HOSTS,
            "fixture must start at the plan limit"
        );
        assert_eq!(
            used_before.grants.len(),
            1,
            "the doomed machine holds one grant"
        );

        let status = revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-doomed".to_string()),
            bearer_headers(&token),
        )
        .await
        .expect("the owner may revoke its own machine");
        assert_eq!(status, StatusCode::NO_CONTENT);

        let store = state.load().expect("reload after revoke");
        assert!(
            !store.machines.contains_key("rec-doomed"),
            "the machine row must be gone"
        );
        assert!(
            store
                .grants
                .values()
                .all(|grant| grant.machine_record_id != "rec-doomed"),
            "every grant of the revoked machine must be gone"
        );
        assert_eq!(store.grants.len(), 0, "the seeded grant was the only one");
        assert_eq!(
            machines_used_for_user(&store, user_id),
            FREE_HOSTS - 1,
            "revoking must free exactly one slot"
        );
    }

    #[tokio::test]
    async fn other_owner_session_revoke_is_forbidden_and_keeps_the_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));
        let owner = "revoke-victim";
        let owner_token = seed_user_with_session(&state, owner);
        let intruder = "revoke-intruder";
        let victim = test_identity("revoke-victim-machine");
        seed_machine_with_grant(&state, owner, &victim, "rec-victim", 1);
        let intruder_token = seed_user_with_session(&state, intruder);

        let error = revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-victim".to_string()),
            bearer_headers(&intruder_token),
        )
        .await
        .expect_err("a different owner must not revoke the machine");
        // Indistinguishable from a missing record: the route must not confirm that the id exists.
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        assert_eq!(error.code, "MACHINE_NOT_FOUND");

        let store = state.load().expect("reload after refused revoke");
        assert!(
            store.machines.contains_key("rec-victim"),
            "the machine must survive"
        );
        assert_eq!(store.grants.len(), 1, "the machine's grants must survive");
        // And a 404 stays a 404 for the owner, not a silent success.
        let missing = revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-does-not-exist".to_string()),
            bearer_headers(&owner_token),
        )
        .await
        .expect_err("an unknown record id must 404");
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
        assert_eq!(
            missing.code, error.code,
            "missing and foreign records answer alike"
        );
    }

    #[tokio::test]
    async fn a_team_admin_lists_and_revokes_a_member_machine_but_a_member_cannot() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));
        let admin = "team-admin";
        let member = "team-member";
        let admin_token = seed_user_with_session(&state, admin);
        let member_token = seed_user_with_session(&state, member);
        let member_machine = test_identity("team-member-machine");
        let admin_machine = test_identity("team-admin-machine");
        seed_machine_with_grant(&state, member, &member_machine, "rec-member", 1);
        seed_machine_with_grant(&state, admin, &admin_machine, "rec-admin", 1);
        state
            .mutate(|store| {
                store.orgs.insert(
                    "org-1".into(),
                    crate::store::OrgRecord {
                        org_id: "org-1".into(),
                        owner_user_id: admin.into(),
                        name: "Team".into(),
                        created_at: 1,
                    },
                );
                for (user, role) in [(admin, "admin"), (member, "member")] {
                    store.org_members.insert(
                        format!("org-1:{user}"),
                        crate::store::OrgMemberRecord {
                            org_id: "org-1".into(),
                            user_id: user.into(),
                            role: role.into(),
                            joined_at: 1,
                        },
                    );
                }
                Ok(())
            })
            .unwrap();

        let listed = list_machines(State(state.clone()), bearer_headers(&admin_token))
            .await
            .expect("admin list");
        let mut ids: Vec<&str> = listed
            .0
            .iter()
            .map(|m| m.machine_record_id.as_str())
            .collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec!["rec-admin", "rec-member"],
            "an admin sees every slot of the team pool"
        );
        // Grants stay owner-only, so a client pairing from this list must tell its own rows from
        // the teammates' it only manages.
        for view in &listed.0 {
            assert_eq!(
                view.owned_by_caller,
                Some(view.machine_record_id == "rec-admin"),
                "{}",
                view.machine_record_id
            );
        }

        let listed = list_machines(State(state.clone()), bearer_headers(&member_token))
            .await
            .expect("member list");
        assert_eq!(
            listed
                .0
                .iter()
                .map(|m| m.machine_record_id.as_str())
                .collect::<Vec<_>>(),
            vec!["rec-member"],
            "a plain member sees only its own machines"
        );

        let refused = revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-admin".to_string()),
            bearer_headers(&member_token),
        )
        .await
        .expect_err("a member must not revoke the admin's machine");
        assert_eq!(refused.status, StatusCode::NOT_FOUND);

        revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-member".to_string()),
            bearer_headers(&admin_token),
        )
        .await
        .expect("an admin frees a member's slot");
        assert!(!state.load().unwrap().machines.contains_key("rec-member"));
    }

    #[tokio::test]
    async fn revoking_the_supervisor_lease_holder_releases_its_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));
        let user_id = "lease-owner";
        let token = seed_user_with_session(&state, user_id);
        let holder = test_identity("lease-holder");
        seed_machine_with_grant(&state, user_id, &holder, "rec-holder", 1);
        let far = now_secs() + 3600;
        let held = |supervisor_id: &str| crate::store::SupervisorLeaseRecord {
            user_id: user_id.into(),
            supervisor_id: supervisor_id.into(),
            holder_machine_id: holder.machine_id.clone(),
            fence: 7,
            expires_at: far,
            checkpoint_id: None,
            checkpoint_at: None,
            released: false,
            reserved_for: None,
            reserved_fence: None,
            updated_at: 1,
        };
        state
            .mutate(|store| {
                store.supervisor_leases.insert(
                    user_id.into(),
                    ["default", "work"]
                        .into_iter()
                        .map(|bot| (bot.to_string(), held(bot)))
                        .collect(),
                );
                Ok(())
            })
            .unwrap();

        revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-holder".to_string()),
            bearer_headers(&token),
        )
        .await
        .expect("revoke the holder");
        let leases = state
            .load()
            .unwrap()
            .supervisor_leases
            .get(user_id)
            .cloned()
            .expect("lease rows kept");
        assert_eq!(leases.len(), 2, "one row per bot");
        for (bot, lease) in leases {
            assert!(
                lease.released,
                "the revoked holder's {bot} lease is released"
            );
            assert!(
                lease.expires_at < far,
                "and no longer blocks a sibling until its old expiry"
            );
            assert_eq!(lease.fence, 7, "the fence never moves backwards");
        }
    }

    #[tokio::test]
    async fn enrolled_machine_signature_revokes_a_sibling_and_refuses_any_other_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));
        let user_id = "machine-auth-owner";
        seed_user_with_session(&state, user_id);
        let caller = test_identity("machine-auth-caller");
        let sibling = test_identity("machine-auth-sibling");
        seed_machine_with_grant(&state, user_id, &caller, "rec-caller", 1);
        seed_machine_with_grant(&state, user_id, &sibling, "rec-sibling", 1);

        let path = revoke_path("rec-sibling");
        let now = now_secs();

        // A signature bound to a different path, a different method, or a stale clock is refused.
        for (label, nonce, timestamp) in [
            (
                "other path",
                machine_nonce(&caller, "POST", &revoke_path("rec-caller")),
                now,
            ),
            ("other method", machine_nonce(&caller, "DELETE", &path), now),
            (
                "stale",
                machine_nonce(&caller, "POST", &path),
                now - PEER_RECORD_CLOCK_SKEW_SECS - 1,
            ),
        ] {
            let error = revoke_machine(
                State(state.clone()),
                axum::extract::Path("rec-sibling".to_string()),
                machine_headers(&caller, &nonce, timestamp),
            )
            .await
            .expect_err(label);
            assert_eq!(error.status, StatusCode::UNAUTHORIZED, "{label}");
            assert_eq!(error.code, "MACHINE_AUTH_REQUIRED", "{label}");
            assert!(
                state.load().unwrap().machines.contains_key("rec-sibling"),
                "a refused proof must not revoke anything ({label})"
            );
        }

        // A bearer token that does not resolve never falls back to a valid machine signature.
        let mut mixed = machine_headers(&caller, &machine_nonce(&caller, "POST", &path), now);
        mixed.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str("Bearer not-a-real-session").unwrap(),
        );
        let error = revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-sibling".to_string()),
            mixed,
        )
        .await
        .expect_err("an invalid bearer must fail closed");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
        assert_eq!(error.code, "UNAUTHORIZED");
        assert!(state.load().unwrap().machines.contains_key("rec-sibling"));

        // The real binding works and removes the sibling plus its grants.
        let status = revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-sibling".to_string()),
            machine_headers(&caller, &machine_nonce(&caller, "POST", &path), now),
        )
        .await
        .expect("a same-owner machine may revoke its sibling");
        assert_eq!(status, StatusCode::NO_CONTENT);
        let store = state.load().unwrap();
        assert!(!store.machines.contains_key("rec-sibling"));
        assert!(
            store.machines.contains_key("rec-caller"),
            "the caller keeps its own enrollment"
        );
        assert!(store
            .grants
            .values()
            .all(|grant| grant.machine_record_id != "rec-sibling"));
    }

    #[tokio::test]
    async fn list_machines_accepts_machine_signature_auth() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));
        let user_id = "list-maker-owner";
        let other = "list-maker-stranger";
        seed_user_with_session(&state, user_id);
        let caller = test_identity("list-maker-caller");
        let sibling = test_identity("list-maker-sibling");
        seed_machine_with_grant(&state, user_id, &caller, "rec-list-caller", 1);
        seed_machine_with_grant(&state, user_id, &sibling, "rec-list-sibling", 4);
        let stranger = test_identity("list-maker-stranger-machine");
        seed_user_with_session(&state, other);
        seed_machine_with_grant(&state, other, &stranger, "rec-list-stranger", 1);

        let now = now_secs();
        let list_path = "/api/account/v1/machines";
        let json = list_machines(
            State(state.clone()),
            machine_headers(&caller, &machine_nonce(&caller, "GET", list_path), now),
        )
        .await
        .expect("an enrolled machine may list its owner's machines");
        let mut ids: Vec<&str> = json
            .0
            .iter()
            .map(|view| view.machine_record_id.as_str())
            .collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec!["rec-list-caller", "rec-list-sibling"],
            "only the caller's owner is listed"
        );
        let sibling_view = json
            .0
            .iter()
            .find(|view| view.machine_record_id == "rec-list-sibling")
            .expect("sibling row");
        assert_eq!(sibling_view.enrollment_epoch, 4);

        let error = list_machines(
            State(state.clone()),
            machine_headers(&caller, &machine_nonce(&caller, "POST", list_path), now),
        )
        .await
        .err()
        .expect("the list route binds GET");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn reenroll_with_a_new_machine_id_at_the_limit_reuses_the_record() {
        use crate::billing::entitlement::FREE_HOSTS;
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::Commercial),
        );
        let now = now_secs();
        let user_id = "rekey-user";
        let code1 = "rekey-code-1";
        let code2 = "rekey-code-2";
        state
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    UserRecord {
                        user_id: user_id.into(),
                        email: "rekey@example.com".into(),
                        created_at: now,
                    },
                );
                for code in [code1, code2] {
                    store.enrollment_codes.insert(
                        ferryx_remote_core::auth::enrollment_code_hash(code),
                        EnrollmentCodeRecord {
                            user_id: user_id.into(),
                            account_origin: "https://relay.test".into(),
                            expires_at: now + 3600,
                            ..Default::default()
                        },
                    );
                }
                seed_filler_machines(store, user_id, FREE_HOSTS - 1, now);
                Ok(())
            })
            .unwrap();

        let first = test_identity("rekey-machine-old");
        let req1 = test_enroll_request(&state, &first, code1);
        let resp1 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req1).unwrap()),
        )
        .await
        .expect("the last Free slot must enroll");
        assert_eq!(resp1.0.enrollment_epoch, "1");
        let used = state.load().expect("load after first enroll");
        assert_eq!(
            machines_used_for_user(&used, user_id),
            FREE_HOSTS,
            "the plan is now full"
        );

        // Same key, new installation id: the store must match the public key and reuse the row
        // instead of demanding a slot the plan no longer has.
        let mut rekeyed = first.clone();
        rekeyed.machine_id = "rekey-machine-new".into();
        let req2 = test_enroll_request(&state, &rekeyed, code2);
        let resp2 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req2).unwrap()),
        )
        .await
        .expect("re-enrolling an existing key must not hit PLAN_LIMIT_REACHED");
        assert_eq!(
            resp2.0.machine_record_id, resp1.0.machine_record_id,
            "the same machine record must be reused"
        );
        assert_eq!(resp2.0.enrollment_epoch, "2", "the epoch must be bumped");

        let store = state.load().unwrap();
        assert_eq!(
            store.machines.len(),
            FREE_HOSTS as usize,
            "no extra machine row may appear"
        );
        let reused = store
            .machines
            .get(&resp2.0.machine_record_id)
            .expect("the reused record must exist");
        assert_eq!(reused.machine_id, "rekey-machine-new");
        assert_eq!(reused.public_key, first.public_key);
        assert_eq!(reused.enrollment_epoch, 2);
    }

    #[tokio::test]
    async fn revoke_survives_a_reload_without_a_foreign_key_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(tmp.path(), "https://relay.test", mailer));
        let user_id = "persist-owner";
        let token = seed_user_with_session(&state, user_id);
        let doomed = test_identity("persist-doomed");
        seed_machine_with_grant(&state, user_id, &doomed, "rec-persist", 1);

        let status = revoke_machine(
            State(state.clone()),
            axum::extract::Path("rec-persist".to_string()),
            bearer_headers(&token),
        )
        .await
        .expect("revoke must persist, not roll back on the grants foreign key");
        assert_eq!(status, StatusCode::NO_CONTENT);

        // A fresh load from SQLite, not the in-memory value the handler mutated.
        let reloaded = state.load().expect("reload after revoke");
        assert!(!reloaded.machines.contains_key("rec-persist"));
        assert!(
            reloaded
                .grants
                .values()
                .all(|grant| grant.machine_record_id != "rec-persist"),
            "no grant may survive referencing a deleted machine row"
        );

        // The store is still writable: a save with an orphan grant would fail here.
        let survivor = test_identity("persist-survivor");
        seed_machine_with_grant(&state, user_id, &survivor, "rec-persist-survivor", 1);
        let after = state.load().unwrap();
        assert_eq!(after.machines.len(), 1);
        assert_eq!(after.grants.len(), 1);
    }

    #[tokio::test]
    async fn stopped_owner_reenroll_is_refused_and_preserves_epoch() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::Commercial),
        );

        let now = now_secs();
        let billing_now = crate::billing::routes::billing_now();
        let user_id = "test-user-stopped-reenroll";
        let code1 = "stopped-reenroll-code-1";
        let code2 = "stopped-reenroll-code-2";

        state
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    UserRecord {
                        user_id: user_id.into(),
                        email: "stopped-reenroll@example.com".into(),
                        created_at: now,
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code1),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code2),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .unwrap();

        let id1 = test_identity("stopped-reenroll-machine");
        let req1 = test_enroll_request(&state, &id1, code1);
        let resp1 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req1).unwrap()),
        )
        .await
        .expect("initial enrollment must succeed");
        assert_eq!(resp1.0.enrollment_epoch, "1");
        let machine_rec_id = resp1.0.machine_record_id.clone();

        // Populate more machines owned by the user so machines_used (FREE_HOSTS + 1) > limit
        // (FREE_HOSTS) creates an active over_limit violation; with grace_started_at > GRACE_SECS
        // in the past, evaluate_owner legitimately computes EntitlementStatus::Stopped.
        state
            .mutate(|store| {
                store.machines.insert(
                    "rec-second-reenroll".into(),
                    MachineRecord {
                        machine_record_id: "rec-second-reenroll".into(),
                        owner_user_id: user_id.into(),
                        machine_id: "second-machine-reenroll".into(),
                        display_name: "Second Machine".into(),
                        public_key: "pubkey-second-reenroll".into(),
                        attach_public_key: "attachkey-second-reenroll".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                seed_filler_machines(
                    store,
                    user_id,
                    crate::billing::entitlement::FREE_HOSTS - 1,
                    now,
                );
                store.billing_states.insert(
                    user_id.into(),
                    crate::store::BillingStateRecord {
                        owner_key: user_id.into(),
                        grace_started_at: Some(
                            billing_now
                                .saturating_sub(crate::billing::entitlement::GRACE_SECS + 1000),
                        ),
                        stopped_at: Some(billing_now.saturating_sub(100)),
                        last_notice: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        // Assert computed status before reenroll is legitimately Stopped
        let eval_before =
            crate::billing::routes::entitlement_for_user(&state, user_id, billing_now)
                .expect("entitlement evaluation");
        assert_eq!(
            eval_before.status,
            crate::billing::entitlement::EntitlementStatus::Stopped,
            "computed status before reenroll must be Stopped"
        );
        assert!(
            !eval_before.remote_allowed,
            "remote access must not be allowed when stopped"
        );

        // Re-enrolling while stopped must be refused with 402 REMOTE_SUSPENDED
        let req2 = test_enroll_request(&state, &id1, code2);
        let err2 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req2).unwrap()),
        )
        .await
        .expect_err("re-enrollment while stopped must fail with 402 REMOTE_SUSPENDED");
        assert_eq!(err2.status, StatusCode::PAYMENT_REQUIRED);
        assert_eq!(err2.code, "REMOTE_SUSPENDED");

        let store_after = state.load().expect("load store after stopped reenroll");
        let stored_machine = store_after
            .machines
            .values()
            .find(|m| m.machine_id == id1.machine_id)
            .expect("machine must exist in store");
        assert_eq!(
            stored_machine.enrollment_epoch, 1,
            "enrollment epoch must NOT advance on stopped refusal"
        );
        assert_eq!(
            stored_machine.machine_record_id, machine_rec_id,
            "machine_record_id must be preserved"
        );
    }

    #[tokio::test]
    async fn stopped_owner_grant_is_402() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::Commercial),
        );

        let now = now_secs();
        let billing_now = crate::billing::routes::billing_now();
        let user_id = "test-user-stopped";
        let session_token = "valid-session-token-stopped";
        let id1 = test_identity("stopped-machine");
        let id2 = test_identity("stopped-machine-2");
        let device_id = test_identity("stopped-device");

        state
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    UserRecord {
                        user_id: user_id.into(),
                        email: "stopped@example.com".into(),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    token_hash(session_token),
                    SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now + 3600,
                    },
                );
                store.machines.insert(
                    "rec-stopped".into(),
                    MachineRecord {
                        machine_record_id: "rec-stopped".into(),
                        owner_user_id: user_id.into(),
                        machine_id: id1.machine_id.clone(),
                        display_name: id1.display_name.clone(),
                        public_key: id1.public_key.clone(),
                        attach_public_key: id1.public_key.clone(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                // More machines owned by the user create an active over_limit violation on Free
                // (FREE_HOSTS + 1 > FREE_HOSTS).
                store.machines.insert(
                    "rec-stopped-2".into(),
                    MachineRecord {
                        machine_record_id: "rec-stopped-2".into(),
                        owner_user_id: user_id.into(),
                        machine_id: id2.machine_id.clone(),
                        display_name: id2.display_name.clone(),
                        public_key: id2.public_key.clone(),
                        attach_public_key: id2.public_key.clone(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                seed_filler_machines(
                    store,
                    user_id,
                    crate::billing::entitlement::FREE_HOSTS - 1,
                    now,
                );
                store.billing_states.insert(
                    user_id.into(),
                    crate::store::BillingStateRecord {
                        owner_key: user_id.into(),
                        grace_started_at: Some(
                            billing_now
                                .saturating_sub(crate::billing::entitlement::GRACE_SECS + 1000),
                        ),
                        stopped_at: Some(billing_now.saturating_sub(100)),
                        last_notice: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        // Assert computed status before grant call is legitimately Stopped
        let eval_before =
            crate::billing::routes::entitlement_for_user(&state, user_id, billing_now)
                .expect("entitlement evaluation");
        assert_eq!(
            eval_before.status,
            crate::billing::entitlement::EntitlementStatus::Stopped,
            "computed status before grant issuance must be Stopped"
        );
        assert!(
            !eval_before.remote_allowed,
            "remote access must not be allowed when stopped"
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {session_token}").parse().unwrap(),
        );

        let grant_req = AccountGrantRequest {
            machine_record_id: "rec-stopped".into(),
            enrollment_epoch: "1".into(),
            device_label: "test-device".into(),
            installation_id: "inst-1".into(),
            grant_scope: AccountGrantScope::Machine,
            attach_public_key: device_id.public_key.clone(),
            requester_machine: None,
        };

        let err = issue_grant(
            State(state.clone()),
            axum::extract::Path("rec-stopped".into()),
            headers,
            Bytes::from(serde_json::to_vec(&grant_req).unwrap()),
        )
        .await
        .expect_err("issue_grant on stopped owner must fail with 402");

        assert_eq!(err.status, StatusCode::PAYMENT_REQUIRED);
        assert_eq!(err.code, "REMOTE_SUSPENDED");
        let details = err.details.expect("REMOTE_SUSPENDED carries details");
        assert_eq!(details["status"], "stopped");
        assert_eq!(details["plan"], "free");
        let expected_stopped_at = state
            .load()
            .expect("load store")
            .billing_states
            .get(user_id)
            .and_then(|b| b.stopped_at)
            .expect("persisted billing state must have stopped_at");
        assert_eq!(details["stoppedAt"], expected_stopped_at);
    }

    #[tokio::test]
    async fn selfhost_never_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::SelfHost),
        );

        let now = now_secs();
        let user_id = "test-user-selfhost";
        let code1 = "selfhost-code-1";
        let code2 = "selfhost-code-2";

        state
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    UserRecord {
                        user_id: user_id.into(),
                        email: "selfhost@example.com".into(),
                        created_at: now,
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code1),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code2),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .unwrap();

        let id1 = test_identity("selfhost-machine-1");
        let req1 = test_enroll_request(&state, &id1, code1);
        let resp1 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req1).unwrap()),
        )
        .await
        .expect("first machine enrollment must succeed in SelfHost mode");
        assert_eq!(resp1.0.account_id, user_id);

        let id2 = test_identity("selfhost-machine-2");
        let req2 = test_enroll_request(&state, &id2, code2);
        let resp2 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req2).unwrap()),
        )
        .await
        .expect("second machine enrollment must succeed in SelfHost mode without limit");
        assert_eq!(resp2.0.account_id, user_id);
    }

    #[tokio::test]
    async fn concurrent_free_enroll_atomic_transaction_race() {
        use crate::billing::entitlement::FREE_HOSTS;
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::Commercial),
        );

        let now = now_secs();
        let user_id = "test-user-race";
        let code1 = "race-code-1";
        let code2 = "race-code-2";

        state
            .mutate(|store| {
                store.users.insert(
                    user_id.into(),
                    UserRecord {
                        user_id: user_id.into(),
                        email: "race@example.com".into(),
                        created_at: now,
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code1),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(code2),
                    EnrollmentCodeRecord {
                        user_id: user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );
                // The account sits one machine below the Free limit, so the two racing
                // enrollments compete for the last slot.
                seed_filler_machines(store, user_id, FREE_HOSTS - 1, now);
                Ok(())
            })
            .unwrap();

        let id1 = test_identity("race-machine-1");
        let req1 = test_enroll_request(&state, &id1, code1);
        let id2 = test_identity("race-machine-2");
        let req2 = test_enroll_request(&state, &id2, code2);

        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let state1 = state.clone();
        let barrier1 = barrier.clone();
        let mut task1 = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), barrier1.wait())
                .await
                .expect("barrier1 wait must not time out");
            enroll(
                State(state1),
                Bytes::from(serde_json::to_vec(&req1).unwrap()),
            )
            .await
        });

        let state2 = state.clone();
        let barrier2 = barrier.clone();
        let mut task2 = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), barrier2.wait())
                .await
                .expect("barrier2 wait must not time out");
            enroll(
                State(state2),
                Bytes::from(serde_json::to_vec(&req2).unwrap()),
            )
            .await
        });

        let joined = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(&mut task1, &mut task2)
        })
        .await;

        let (res1, res2) = match joined {
            Ok((r1, r2)) => (r1.expect("task1 panicked"), r2.expect("task2 panicked")),
            Err(_) => {
                task1.abort();
                task2.abort();
                panic!("concurrent enrollment tasks timed out after 10s");
            }
        };

        let ok_count = (res1.is_ok() as usize) + (res2.is_ok() as usize);
        let limit_err_count = (matches!(&res1, Err(e) if e.status == StatusCode::PAYMENT_REQUIRED && e.code == "PLAN_LIMIT_REACHED")
            as usize)
            + (matches!(&res2, Err(e) if e.status == StatusCode::PAYMENT_REQUIRED && e.code == "PLAN_LIMIT_REACHED")
                as usize);

        assert_eq!(
            ok_count, 1,
            "exactly one concurrent enrollment on Free tier must succeed"
        );
        assert_eq!(
            limit_err_count, 1,
            "the concurrent sibling must be rejected with 402 PLAN_LIMIT_REACHED"
        );

        let err = match res1 {
            Err(err) => err,
            Ok(_) => res2.unwrap_err(),
        };
        assert_eq!(err.status, StatusCode::PAYMENT_REQUIRED);
        assert_eq!(err.code, "PLAN_LIMIT_REACHED");
        let details = err.details.expect("PLAN_LIMIT_REACHED carries details");
        assert_eq!(details["plan"], "free");
        assert_eq!(details["limit"], FREE_HOSTS);
        assert_eq!(details["used"], FREE_HOSTS);

        let store_after = state.load().expect("load store after race");
        assert_eq!(
            store_after.machines.len(),
            FREE_HOSTS as usize,
            "final stored machines must be exactly the Free limit"
        );
        assert_eq!(
            store_after.enrollment_codes.len(),
            1,
            "unconsumed rejected enrollment code must remain in store"
        );
        assert_eq!(
            store_after.grants.len(),
            0,
            "grants state must remain unchanged"
        );
    }

    #[tokio::test]
    async fn team_member_pool_aggregate_capacity_enforced() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path(), "https://relay.test", mailer)
                .with_deployment_mode(DeploymentMode::Commercial),
        );

        let now = now_secs();
        let owner_user_id = "team-owner-user";
        let member_user_id = "team-member-user";
        let org_id = "org-team-pool";
        let member_code_21 = "member-enroll-code-21";

        state
            .mutate(|store| {
                // Insert both users (required by foreign key)
                store.users.insert(
                    owner_user_id.into(),
                    UserRecord {
                        user_id: owner_user_id.into(),
                        email: "owner@team.example".into(),
                        created_at: now,
                    },
                );
                store.users.insert(
                    member_user_id.into(),
                    UserRecord {
                        user_id: member_user_id.into(),
                        email: "member@team.example".into(),
                        created_at: now,
                    },
                );
                // Insert Organization
                store.orgs.insert(
                    org_id.into(),
                    crate::store::OrgRecord {
                        org_id: org_id.into(),
                        owner_user_id: owner_user_id.into(),
                        name: "Team Engineering".into(),
                        created_at: now,
                    },
                );
                // Insert Org Memberships
                store.org_members.insert(
                    format!("{org_id}:{owner_user_id}"),
                    crate::store::OrgMemberRecord {
                        org_id: org_id.into(),
                        user_id: owner_user_id.into(),
                        role: "owner".into(),
                        joined_at: now,
                    },
                );
                store.org_members.insert(
                    format!("{org_id}:{member_user_id}"),
                    crate::store::OrgMemberRecord {
                        org_id: org_id.into(),
                        user_id: member_user_id.into(),
                        role: "member".into(),
                        joined_at: now,
                    },
                );
                // Team subscription: 3 seats (minimum seats = 3), 0 host packs => machineLimit = 30
                store.subscriptions.insert(
                    "sub-team-1".into(),
                    crate::store::SubscriptionRecord {
                        subscription_id: "sub-team-1".into(),
                        owner_user_id: owner_user_id.into(),
                        org_id: Some(org_id.into()),
                        plan_key: "team_monthly".into(),
                        seats: 3,
                        host_packs: 0,
                        kind: "base".into(),
                        status: "active".into(),
                        ends_at: None,
                        ls_customer_id: Some("cust-1".into()),
                        ls_updated_at: now,
                        manage_url: None,
                    },
                );

                // Populate 30 machines in the pool: 15 owned by owner, 15 owned by member
                for i in 0..15 {
                    store.machines.insert(
                        format!("rec-owner-{i}"),
                        MachineRecord {
                            machine_record_id: format!("rec-owner-{i}"),
                            owner_user_id: owner_user_id.into(),
                            machine_id: format!("owner-machine-{i}"),
                            display_name: format!("Owner Machine {i}"),
                            public_key: format!("pubkey-owner-{i}"),
                            attach_public_key: format!("attachkey-owner-{i}"),
                            relay_origin: "https://relay.test".into(),
                            platform: "linux".into(),
                            enrollment_epoch: 1,
                            enrolled_at: now,
                            last_seen_at: now,
                            device_key: None,
                        },
                    );
                }
                for i in 0..15 {
                    store.machines.insert(
                        format!("rec-member-{i}"),
                        MachineRecord {
                            machine_record_id: format!("rec-member-{i}"),
                            owner_user_id: member_user_id.into(),
                            machine_id: format!("member-machine-{i}"),
                            display_name: format!("Member Machine {i}"),
                            public_key: format!("pubkey-member-{i}"),
                            attach_public_key: format!("attachkey-member-{i}"),
                            relay_origin: "https://relay.test".into(),
                            platform: "linux".into(),
                            enrollment_epoch: 1,
                            enrolled_at: now,
                            last_seen_at: now,
                            device_key: None,
                        },
                    );
                }

                // Member gets an enrollment code to enroll the 31st machine
                store.enrollment_codes.insert(
                    ferryx_remote_core::auth::enrollment_code_hash(member_code_21),
                    EnrollmentCodeRecord {
                        user_id: member_user_id.into(),
                        account_origin: "https://relay.test".into(),
                        expires_at: now + 3600,
                        ..Default::default()
                    },
                );

                Ok(())
            })
            .unwrap();

        // Member attempts to enroll machine 31
        let member_id_21 = test_identity("member-machine-31");
        let req21 = test_enroll_request(&state, &member_id_21, member_code_21);

        let err21 = enroll(
            State(state.clone()),
            Bytes::from(serde_json::to_vec(&req21).unwrap()),
        )
        .await
        .expect_err("enrolling 31st machine in 30-machine team pool must fail with 402");

        assert_eq!(err21.status, StatusCode::PAYMENT_REQUIRED);
        assert_eq!(err21.code, "PLAN_LIMIT_REACHED");
        let details = err21.details.expect("PLAN_LIMIT_REACHED carries details");
        assert_eq!(details["plan"], "team_monthly");
        assert_eq!(details["limit"], 30);
        assert_eq!(details["used"], 30);

        let store_after = state.load().expect("load store after refusal");
        assert_eq!(
            store_after.machines.len(),
            30,
            "machine count must remain exactly 30 (rejected machine was not added)"
        );
        assert_eq!(
            store_after.enrollment_codes.len(),
            1,
            "member enrollment code must remain unconsumed"
        );
    }

    #[test]
    fn try_enrolled_machine_by_id_propagates_read_error_on_corrupt_store() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path().join("account"),
            "https://relay.test",
            mailer,
        ));
        let now = now_secs();
        state
            .mutate(|store| {
                store.users.insert(
                    "u-1".into(),
                    UserRecord {
                        user_id: "u-1".into(),
                        email: "u-1-corrupt@example.test".into(),
                        created_at: now,
                    },
                );
                store.machines.insert(
                    "rec-1".into(),
                    MachineRecord {
                        machine_record_id: "rec-1".into(),
                        owner_user_id: "u-1".into(),
                        machine_id: "m-1".into(),
                        display_name: "Machine 1".into(),
                        public_key: "pk-1".into(),
                        attach_public_key: "apk-1".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        // Before corruption: machine found
        let found = try_enrolled_machine_by_id(&state, "m-1").unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().machine_id, "m-1");

        // Before corruption: nonexistent machine returns Ok(None)
        let not_found = try_enrolled_machine_by_id(&state, "nonexistent").unwrap();
        assert!(not_found.is_none());

        // Corrupt SQLite store
        let db_path = tmp
            .path()
            .join("account")
            .join(crate::store::store_sqlite::STORE_SQLITE_FILENAME);
        let wal_path = tmp.path().join("account").join(format!(
            "{}-wal",
            crate::store::store_sqlite::STORE_SQLITE_FILENAME
        ));
        if wal_path.exists() {
            let _ = std::fs::remove_file(&wal_path);
        }
        let shm_path = tmp.path().join("account").join(format!(
            "{}-shm",
            crate::store::store_sqlite::STORE_SQLITE_FILENAME
        ));
        if shm_path.exists() {
            let _ = std::fs::remove_file(&shm_path);
        }
        std::fs::write(&db_path, b"corrupted sqlite header garbage data").unwrap();

        // After corruption: try_enrolled_machine_by_id returns Err
        let err = try_enrolled_machine_by_id(&state, "m-1")
            .expect_err("must return Err when store is corrupted");
        assert_eq!(err.code, "INTERNAL_ERROR");

        // enrolled_machine_by_id returns None (swallows error for non-critical callers)
        assert!(enrolled_machine_by_id(&state, "m-1").is_none());
    }

    /// The grant vouches for its requester only when an enrolled machine of the same owner
    /// signed the requester nonce: a valid proof yields the machine id, no proof yields none
    /// (a phone or the web app), and a forged or foreign proof is refused outright.
    #[test]
    fn a_grant_vouches_for_the_requester_machine_only_with_its_enrolled_key_signature() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path(),
            "https://account.test",
            mailer,
        ));
        let (_session, holder) = setup_test_user_and_machine(&state, "https://relay.test");
        let key = SigningKey::from_bytes(&[42u8; 32]);
        let standby = ferryx_remote_core::auth::MachineIdentity {
            machine_id: "mach-standby".into(),
            display_name: "Standby".into(),
            public_key: STANDARD.encode(key.verifying_key().to_bytes()),
            private_key: STANDARD.encode(key.to_bytes()),
        };
        let now = now_secs();
        state
            .mutate(|store| {
                store.machines.insert(
                    "rec-standby".into(),
                    MachineRecord {
                        machine_record_id: "rec-standby".into(),
                        owner_user_id: holder.owner_user_id.clone(),
                        machine_id: standby.machine_id.clone(),
                        display_name: "Standby".into(),
                        public_key: standby.public_key.clone(),
                        attach_public_key: STANDARD.encode([5u8; 32]),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .unwrap();
        let request = |proof: Option<ferryx_remote_core::account_protocol::GrantRequesterProof>| {
            AccountGrantRequest {
                machine_record_id: holder.machine_record_id.clone(),
                enrollment_epoch: "1".into(),
                device_label: "Standby".into(),
                installation_id: "mach-standby".into(),
                grant_scope: AccountGrantScope::Machine,
                attach_public_key: STANDARD.encode([6u8; 32]),
                requester_machine: proof,
            }
        };
        let vouch = |request: &AccountGrantRequest| {
            state.read(|store| {
                requester_machine_id(
                    store,
                    &holder.owner_user_id,
                    &holder.machine_record_id,
                    request,
                    now,
                )
            })
        };

        let attach = STANDARD.encode([6u8; 32]);
        let sign = |target: &str, attach: &str, at: u64| {
            ferryx_remote_core::account_protocol::requester_proof(&standby, target, attach, at)
                .unwrap()
        };
        let proof = sign(&holder.machine_record_id, &attach, now);
        assert_eq!(
            vouch(&request(Some(proof.clone()))).unwrap().as_deref(),
            Some("mach-standby")
        );
        assert_eq!(
            vouch(&request(None)).unwrap(),
            None,
            "a phone or web request names no machine"
        );

        let mut forged = proof.clone();
        forged.signature = STANDARD.encode([0u8; 64]);
        assert_eq!(
            vouch(&request(Some(forged))).unwrap_err().code,
            "GRANT_REQUESTER_INVALID"
        );
        let other_target = sign("rec-other", &attach, now);
        assert_eq!(
            vouch(&request(Some(other_target))).unwrap_err().code,
            "GRANT_REQUESTER_INVALID"
        );
        let mut wrong_installation = request(Some(proof.clone()));
        wrong_installation.installation_id = "phone-install".into();
        assert_eq!(
            vouch(&wrong_installation).unwrap_err().code,
            "GRANT_REQUESTER_INVALID"
        );

        // F2 MINOR-1: a captured proof replayed with another device key is refused.
        let mut replayed = request(Some(proof));
        replayed.attach_public_key = STANDARD.encode([8u8; 32]);
        assert_eq!(
            vouch(&replayed).unwrap_err().code,
            "GRANT_REQUESTER_INVALID"
        );

        // F2 MINOR-4: a proof signed outside the clock window is refused, on either side.
        let skew = PEER_RECORD_CLOCK_SKEW_SECS;
        let edge = sign(&holder.machine_record_id, &attach, now - skew);
        assert!(
            vouch(&request(Some(edge))).unwrap().is_some(),
            "the window's edge is accepted"
        );
        let stale = sign(&holder.machine_record_id, &attach, now - skew - 1);
        assert_eq!(
            vouch(&request(Some(stale))).unwrap_err().code,
            "GRANT_REQUESTER_INVALID"
        );
        let future = sign(&holder.machine_record_id, &attach, now + skew + 1);
        assert_eq!(
            vouch(&request(Some(future))).unwrap_err().code,
            "GRANT_REQUESTER_INVALID"
        );

        // F2 MINOR-4: the same machine key enrolled under another owner vouches for nothing.
        // The store enforces machines.owner_user_id -> users, so the other owner must exist.
        state
            .mutate(|store| {
                store.users.insert(
                    "someone-else".into(),
                    UserRecord {
                        user_id: "someone-else".into(),
                        email: "someone-else@example.com".into(),
                        created_at: now,
                    },
                );
                store.machines.get_mut("rec-standby").unwrap().owner_user_id =
                    "someone-else".into();
                Ok(())
            })
            .unwrap();
        let foreign = sign(&holder.machine_record_id, &attach, now);
        assert_eq!(
            vouch(&request(Some(foreign))).unwrap_err().code,
            "GRANT_REQUESTER_INVALID"
        );
    }

    #[test]
    fn login_attempts_prunes_expired_keys_and_enforces_cardinality_caps() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = AccountState::new(tmp.path().join("account"), "https://account.test", mailer);

        // Seed an empty key and (when monotonic clock allows) an expired 1h+ key.
        {
            let mut attempts = state.login_attempts.lock();
            attempts.insert("empty@example.test".into(), Vec::new());
            if let Some(expired) = Instant::now().checked_sub(Duration::from_secs(3601)) {
                attempts.insert("expired@example.test".into(), vec![expired]);
            }
        }
        assert!(state.allow_login_request("fresh@example.test"));
        {
            let attempts = state.login_attempts.lock();
            assert!(
                !attempts.contains_key("empty@example.test"),
                "empty keys must be pruned"
            );
            assert!(
                !attempts.contains_key("expired@example.test"),
                "expired keys must be pruned"
            );
            assert!(attempts.contains_key("fresh@example.test"));
        }

        // Verify hard cardinality cap on login_attempts, onboarding_rates, and challenges.
        let now_inst = Instant::now();
        {
            let mut attempts = state.login_attempts.lock();
            attempts.clear();
            for i in 0..RATE_TABLE_MAX_ENTRIES {
                attempts.insert(format!("user-{i}@example.test"), vec![now_inst]);
            }
        }
        assert!(state.allow_login_request("overflow@example.test"));
        assert_eq!(state.login_attempts.lock().len(), RATE_TABLE_MAX_ENTRIES);
        assert!(state
            .login_attempts
            .lock()
            .contains_key("overflow@example.test"));

        {
            let mut rates = state.onboarding_rates.lock();
            for i in 0..RATE_TABLE_MAX_ENTRIES {
                rates.insert(format!("ip-{i}"), vec![now_inst]);
            }
        }
        assert!(state.allow_onboarding_rate("ip-overflow", 5, Duration::from_secs(60)));
        assert_eq!(state.onboarding_rates.lock().len(), RATE_TABLE_MAX_ENTRIES);
        assert!(state.onboarding_rates.lock().contains_key("ip-overflow"));

        let now_ts = now_secs();
        {
            let mut challenges = state.challenges.lock();
            for i in 0..RATE_TABLE_MAX_ENTRIES {
                challenges.insert(
                    format!("n-{i}"),
                    EnrollChallenge {
                        machine_id: format!("mach-{i}"),
                        expires_at: now_ts + 60,
                    },
                );
            }
        }
        let overflow = state.open_challenge("mach-overflow").unwrap();
        assert_eq!(state.challenges.lock().len(), RATE_TABLE_MAX_ENTRIES);
        assert!(state.challenges.lock().contains_key(&overflow.nonce));
    }

    /// Challenges are keyed by nonce: an attempt with a wrong nonce, or with the right nonce for
    /// another machine, consumes nothing, so a stranger who knows a machine id cannot burn the
    /// challenge the machine is about to answer. The right pair consumes it exactly once.
    #[test]
    fn a_wrong_nonce_attempt_does_not_consume_the_real_challenge() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = AccountState::new(tmp.path().join("account"), "https://account.test", mailer);
        let now = now_secs();
        let real = state.open_challenge("mach-1").unwrap();
        // A second challenge for the same machine leaves the first one open.
        let attacker = state.open_challenge("mach-1").unwrap();

        assert!(!state.take_challenge("mach-1", "not-the-nonce", now));
        assert!(!state.take_challenge("mach-2", &real.nonce, now));
        assert!(state.take_challenge("mach-1", &real.nonce, now));
        assert!(
            !state.take_challenge("mach-1", &real.nonce, now),
            "a challenge answers once"
        );
        assert!(state.take_challenge("mach-1", &attacker.nonce, now));
    }

    /// The unauthenticated challenge route is throttled per connecting address, and a rotating
    /// `cf-connecting-ip` does not walk around it unless the deployment trusts that header.
    #[tokio::test]
    async fn enroll_challenge_is_rate_limited_per_address() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path().join("account"),
            "https://account.test",
            mailer,
        ));
        let spoofed = |index: usize| {
            let mut headers = HeaderMap::new();
            let ip = format!("198.51.100.{index}");
            headers.insert("cf-connecting-ip", ip.parse().unwrap());
            headers
        };
        let peer = || peer_at("192.0.2.1");
        let body = |index: usize| Bytes::from(format!(r#"{{"machineId":"mach-{index}"}}"#));
        for index in 0..ENROLL_CHALLENGE_PER_IP_PER_WINDOW {
            let _ = enroll_challenge(State(state.clone()), spoofed(index), peer(), body(index))
                .await
                .expect("within the address budget");
        }
        let past = ENROLL_CHALLENGE_PER_IP_PER_WINDOW;
        let refused = enroll_challenge(State(state.clone()), spoofed(past), peer(), body(past))
            .await
            .expect_err("one address past its budget is refused, whatever header it sends");
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.code, "RATE_LIMITED");
        assert_eq!(
            state.challenges.lock().len(),
            ENROLL_CHALLENGE_PER_IP_PER_WINDOW,
            "a refused call opens no challenge"
        );
    }

    /// Behind a proxy the deployment trusts, the header names the client instead of the proxy.
    #[tokio::test]
    async fn enroll_challenge_keys_on_the_trusted_proxy_header() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(
            AccountState::new(tmp.path().join("account"), "https://account.test", mailer)
                .with_proxy_headers(ProxyHeaders::Cloudflare),
        );
        let proxy = || peer_at("127.0.0.1");
        let from = |ip: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("cf-connecting-ip", ip.parse().unwrap());
            headers
        };
        let body = |index: usize| Bytes::from(format!(r#"{{"machineId":"mach-{index}"}}"#));
        for index in 0..ENROLL_CHALLENGE_PER_IP_PER_WINDOW {
            let _ = enroll_challenge(
                State(state.clone()),
                from("198.51.100.7"),
                proxy(),
                body(index),
            )
            .await
            .expect("within the client's budget");
        }
        let past = ENROLL_CHALLENGE_PER_IP_PER_WINDOW;
        let refused = enroll_challenge(
            State(state.clone()),
            from("198.51.100.7"),
            proxy(),
            body(past),
        )
        .await
        .expect_err("that client is past its budget");
        assert_eq!(refused.code, "RATE_LIMITED");
        let _ = enroll_challenge(
            State(state.clone()),
            from("198.51.100.8"),
            proxy(),
            body(past),
        )
        .await
        .expect("another client behind the same proxy keeps its own budget");
    }

    /// Load aimed at one machine id cannot push out the challenge that machine is answering.
    #[test]
    fn open_challenges_are_capped_per_machine_without_evicting() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = AccountState::new(tmp.path().join("account"), "https://account.test", mailer);
        let real = state.open_challenge("mach-1").unwrap();
        for _ in 1..ENROLL_CHALLENGES_PER_MACHINE {
            state.open_challenge("mach-1").unwrap();
        }
        assert!(state.open_challenge("mach-1").is_none());
        assert!(state.open_challenge("mach-2").is_some());
        assert!(state.take_challenge("mach-1", &real.nonce, now_secs()));
    }

    /// The standalone `ferryx-account` answers preflights and tags responses with the CORS
    /// headers the desktop app needs, as the relay does when it embeds the account router.
    #[tokio::test]
    async fn standalone_router_answers_cors_preflight_and_tags_responses() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = Arc::new(AccountState::new(
            tmp.path().join("account"),
            "https://account.test",
            mailer,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, standalone_router(state)).await;
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        let preflight = client
            .request(
                reqwest::Method::OPTIONS,
                format!("{base}/api/account/v1/login/request"),
            )
            .header("Origin", "tauri://localhost")
            .header("Access-Control-Request-Method", "POST")
            .header("Access-Control-Request-Headers", "content-type")
            .send()
            .await
            .expect("preflight");
        assert_eq!(preflight.status(), reqwest::StatusCode::OK);
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some("*")
        );
        assert!(preflight
            .headers()
            .get("access-control-allow-headers")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("Authorization")));

        let health = client
            .get(format!("{base}/api/account/v1/health"))
            .header("Origin", "tauri://localhost")
            .send()
            .await
            .expect("health");
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        assert_eq!(
            health
                .headers()
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some("*")
        );
        server.abort();
    }

    #[test]
    fn rate_limiters_and_challenges_handle_saturation_and_expiry_parity() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = AccountState::new(tmp.path().join("account"), "https://account.test", mailer)
            .with_limits(2, DEFAULT_MAX_BODY_BYTES);

        // Fill login_attempts to capacity through allow_login_request and verify FIFO cap.
        for i in 0..RATE_TABLE_MAX_ENTRIES {
            assert!(state.allow_login_request(&format!("u-{i}@example.test")));
        }
        assert!(state.allow_login_request("overflow-a@example.test"));
        assert!(state.allow_login_request("overflow-b@example.test"));
        assert_eq!(state.login_attempts.lock().len(), RATE_TABLE_MAX_ENTRIES);
        assert!(state
            .login_attempts
            .lock()
            .contains_key("overflow-b@example.test"));

        // Per-key limit still enforced without sweeping the whole map.
        assert!(state.allow_login_request("overflow-b@example.test"));
        assert!(!state.allow_login_request("overflow-b@example.test"));

        // Expired challenges for a machine must be swept when per-machine cap triggers.
        let past_exp = now_secs().saturating_sub(10);
        {
            let mut challenges = state.challenges.lock();
            for i in 0..ENROLL_CHALLENGES_PER_MACHINE {
                challenges.insert(
                    format!("exp-{i}"),
                    EnrollChallenge {
                        machine_id: "mach-exp".into(),
                        expires_at: past_exp,
                    },
                );
            }
        }
        assert!(state.open_challenge("mach-exp").is_some());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_account_rate_limiters_and_challenges() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(tmp.path().join("mail")));
        let state = AccountState::new(tmp.path().join("account"), "https://account.test", mailer);
        for i in 0..RATE_TABLE_MAX_ENTRIES {
            let _ = state.allow_login_request(&format!("seed-{i}@example.test"));
        }
        let start = Instant::now();
        for i in 0..2000 {
            let _ = state.allow_login_request(&format!("hot-{}@example.test", i % 512));
        }
        let rate_ms = start.elapsed().as_secs_f64() * 1000.0;

        let ch_start = Instant::now();
        for i in 0..500 {
            let mid = format!("bench-m-{i}");
            let ch = state.open_challenge(&mid).expect("open challenge");
            assert!(state.take_challenge(&mid, &ch.nonce, now_secs()));
        }
        let ch_ms = ch_start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH account_rate_limiter_2k_at_4096 ms={rate_ms:.3} challenge_500_roundtrips_ms={ch_ms:.3}"
        );
    }
}
