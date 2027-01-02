//! The node's side of the contract ([`super`]): an [`AccountGateway`] that asks control, remembers
//! grants in memory for as long as D9 allows, and follows control's event stream.
//!
//! A node has no account store and no signing key. What it cannot learn from control it refuses.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use futures_util::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use tokio::sync::Notify;
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest as _, Message};

use super::*;
use crate::account_gateway::*;
use crate::relay_server::{ForwardKey, RelayState, MACHINE_REVOKED_REASON, SUSPENSION_REASON};
use ferryx_account::store::token_hash;
use ferryx_foundation::util::now_secs;
use ferryx_remote_core::relay_protocol::{SupervisorBotAck, SupervisorLeaseAck};
use ferryx_remote_core::tcp_keepalive::connect_relay_websocket;

pub const HOME_RELAY_MOVED: &str = "HOME_RELAY_MOVED";
/// Closes a session whose account session was signed out.
pub const SESSION_REVOKED: &str = "SESSION_REVOKED";

const FRESH: Duration = Duration::from_secs(60);
const OUTAGE_LIMIT: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a caller or a daemon waits for control. They give the node less than control's own
/// requests take: a desktop dial 3 s, a web dial 4 s, an admission 5 s.
const PERMIT_LIMIT: Duration = Duration::from_secs(2);
/// In an outage, how long one failed request answers for the next ones.
const RETRY_AFTER: Duration = Duration::from_secs(5);
const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const LOSS_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// Control sends a frame every 15 s.
const STREAM_SILENCE_LIMIT: Duration = Duration::from_secs(45);
/// How long an admitted daemon's channel may take to appear.
const REGISTRATION_LIMIT: Duration = Duration::from_secs(30);
const MAX_RECONNECT_PAUSE: Duration = Duration::from_secs(15);

pub(super) fn parse_positive_secs(raw: Option<&str>, default: Duration) -> Duration {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(default)
}

pub(super) fn env_duration_secs(name: &str, default: Duration) -> Duration {
    let raw = std::env::var(name).ok();
    parse_positive_secs(raw.as_deref(), default)
}

#[derive(Clone, PartialEq)]
pub struct NodeSettings {
    /// `https`, or `http` when it and this node are on loopback; without a trailing slash.
    pub control_origin: String,
    pub node_id: String,
    pub token: String,
    /// The host daemons sign for. Control has to know the node under the same one.
    pub audience: String,
}

impl std::fmt::Debug for NodeSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeSettings")
            .field("control_origin", &self.control_origin)
            .field("node_id", &self.node_id)
            .field("token", &"[REDACTED]")
            .field("audience", &self.audience)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum GrantKey {
    Session {
        session: String,
        machine_id: String,
    },
    Machine(String),
    Admission {
        machine_id: String,
        public_key: String,
        route_epoch: u64,
    },
}

impl GrantKey {
    fn machine_id(&self) -> &str {
        match self {
            GrantKey::Session { machine_id, .. }
            | GrantKey::Machine(machine_id)
            | GrantKey::Admission { machine_id, .. } => machine_id,
        }
    }
}

#[derive(Clone)]
struct Grant {
    /// When the node asked. Control answered later, so counting from here is never too long.
    asked_at: Instant,
    ends_at: Option<Instant>,
    /// The user of a session, the enrollment of an admission.
    subject: Option<String>,
}

impl Grant {
    fn new(asked_at: Instant, ends_in_secs: Option<u64>, subject: Option<String>) -> Self {
        Self {
            asked_at,
            ends_at: ends_in_secs.map(|secs| asked_at + Duration::from_secs(secs)),
            subject,
        }
    }

    fn holds(&self, now: Instant, limit: Duration) -> bool {
        now.duration_since(self.asked_at) < limit && self.ends_at.is_none_or(|end| now < end)
    }
}

/// A machine control admitted to this node.
struct Admitted {
    enrollment_id: Option<String>,
    route_epoch: u64,
    /// Absent once control was told that the channel is gone.
    channel_generation: Option<u64>,
    admitted_at: Instant,
    registered: bool,
    /// When the node found the channel gone.
    lost_at: Option<Instant>,
}

#[derive(Default)]
struct Memory {
    grants: HashMap<GrantKey, Grant>,
    /// Secondary index from `machine_id` to its grant keys so `apply_standing` and
    /// `evict_machine` run in O(deg(machine)) instead of scanning all grants.
    grants_by_machine: HashMap<String, HashSet<GrantKey>>,
    machines: HashMap<String, Admitted>,
    /// Why control last refused a machine. Answers for control only while it gives no answer.
    refusals: HashMap<String, AccountRefusal>,
    /// Counts evictions, so an answer that crossed one is not believed.
    evictions: u64,
    /// Counts admissions; also the source of channel generations. It starts at the time of day, so
    /// that a restarted node goes on above the generations control may still know.
    admissions: u64,
    /// The channel generations of the admissions that control has not answered yet.
    admitting: BTreeSet<u64>,
    /// Whether the last request got an answer from the node API.
    control_answers: bool,
    failed_at: Option<Instant>,
    stream_open: bool,
}

impl Memory {
    /// D9: both the API and the stream are unreachable.
    fn is_outage(&self) -> bool {
        !self.control_answers && !self.stream_open
    }

    fn insert_grant(&mut self, key: GrantKey, grant: Grant) {
        let machine_id = key.machine_id().to_owned();
        self.grants_by_machine
            .entry(machine_id)
            .or_default()
            .insert(key.clone());
        self.grants.insert(key, grant);
    }

    fn remove_grant(&mut self, key: &GrantKey) -> Option<Grant> {
        let removed = self.grants.remove(key)?;
        if let Some(keys) = self.grants_by_machine.get_mut(key.machine_id()) {
            keys.remove(key);
            if keys.is_empty() {
                self.grants_by_machine.remove(key.machine_id());
            }
        }
        Some(removed)
    }

    fn retain_grants(&mut self, mut keep: impl FnMut(&GrantKey, &mut Grant) -> bool) {
        let grants_by_machine = &mut self.grants_by_machine;
        self.grants.retain(|key, grant| {
            if keep(key, grant) {
                true
            } else {
                let machine_id = key.machine_id();
                if let Some(keys) = grants_by_machine.get_mut(machine_id) {
                    keys.remove(key);
                    if keys.is_empty() {
                        grants_by_machine.remove(machine_id);
                    }
                }
                false
            }
        });
    }

    fn evict(&mut self, gone: impl Fn(&GrantKey) -> bool) {
        self.evictions += 1;
        self.retain_grants(|key, _| !gone(key));
    }

    fn evict_machine(&mut self, machine_id: &str) {
        self.evictions += 1;
        if let Some(keys) = self.grants_by_machine.remove(machine_id) {
            for key in keys {
                self.grants.remove(&key);
            }
        }
    }

    /// Evicts grants for `machine_id` matching `gone` in O(deg(machine)). Only bumps
    /// `evictions` when at least one grant is actually removed.
    fn evict_machine_where(
        &mut self,
        machine_id: &str,
        mut gone: impl FnMut(&GrantKey) -> bool,
    ) -> bool {
        let mut removed = Vec::new();
        if let Some(keys) = self.grants_by_machine.get_mut(machine_id) {
            keys.retain(|key| {
                if gone(key) {
                    removed.push(key.clone());
                    false
                } else {
                    true
                }
            });
            if keys.is_empty() {
                self.grants_by_machine.remove(machine_id);
            }
        }
        if removed.is_empty() {
            return false;
        }
        self.evictions += 1;
        for key in removed {
            self.grants.remove(&key);
        }
        true
    }

    fn renew_machine_admissions(
        &mut self,
        machine_id: &str,
        asked_at: Instant,
        ends_in_secs: Option<u64>,
        enrollment_id: &Option<String>,
    ) {
        if let Some(keys) = self.grants_by_machine.get(machine_id) {
            for key in keys {
                if matches!(key, GrantKey::Admission { .. }) {
                    if let Some(grant) = self.grants.get_mut(key) {
                        *grant = Grant::new(asked_at, ends_in_secs, enrollment_id.clone());
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn assert_grant_index_consistent(&self) {
        let mut indexed = 0usize;
        for (machine_id, keys) in &self.grants_by_machine {
            assert!(
                !keys.is_empty(),
                "grants_by_machine must not retain empty sets for {machine_id}"
            );
            for key in keys {
                assert_eq!(key.machine_id(), machine_id);
                assert!(
                    self.grants.contains_key(key),
                    "indexed key missing from grants for {machine_id}"
                );
                indexed += 1;
            }
        }
        assert_eq!(indexed, self.grants.len());
    }

    fn grant(&self, key: &GrantKey, now: Instant, limit: Duration) -> Option<Grant> {
        self.grants
            .get(key)
            .filter(|grant| grant.holds(now, limit))
            .cloned()
    }

    /// What stands in for an answer control did not give.
    fn without_answer(
        &self,
        key: &GrantKey,
        now: Instant,
        error: AccountGatewayError,
    ) -> Result<Grant, AccountGatewayError> {
        if !self.is_outage() {
            return Err(error);
        }
        if let Some(refusal) = self.refusals.get(key.machine_id()) {
            return Err(AccountGatewayError::Refused(refusal.clone()));
        }
        self.grant(key, now, OUTAGE_LIMIT).ok_or(error)
    }
}

/// What the node does to live connections after control's word.
enum Close {
    Suspended(String),
    Revoked(String),
    AccountSession(String),
}

pub struct RemoteAccountGateway {
    settings: NodeSettings,
    http: reqwest::Client,
    memory: Mutex<Memory>,
    /// Asks for a snapshot now.
    resync: Notify,
    fresh: Duration,
    stream_silence_limit: Duration,
    heartbeat_interval: Duration,
}

fn no_answer(message: impl Into<String>) -> AccountGatewayError {
    AccountGatewayError::unavailable(message.into())
}

/// Whether the node API answered, and if so whether it speaks this node's version.
fn contract(headers: &HeaderMap) -> Option<bool> {
    headers
        .get(NODE_CONTRACT_HEADER)
        .map(|version| *version == HeaderValue::from(NODE_CONTRACT_VERSION))
}

impl RemoteAccountGateway {
    pub fn new(settings: NodeSettings) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| format!("cannot build the control client: {error}"))?;
        Ok(Self {
            settings,
            http,
            memory: Mutex::new(Memory {
                admissions: now_secs() * 1000,
                ..Memory::default()
            }),
            resync: Notify::new(),
            fresh: env_duration_secs("FERRYX_RELAY_NODE_FRESH_SECS", FRESH),
            stream_silence_limit: env_duration_secs(
                "FERRYX_RELAY_NODE_STREAM_SILENCE_SECS",
                STREAM_SILENCE_LIMIT,
            ),
            heartbeat_interval: env_duration_secs(
                "FERRYX_RELAY_NODE_HEARTBEAT_SECS",
                HEARTBEAT_INTERVAL,
            ),
        })
    }

    /// Asks control. Only an answer of the node API within `limit` counts as one; everything else is
    /// an outage.
    async fn ask<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
        limit: Duration,
    ) -> Result<NodeAnswer<T>, AccountGatewayError> {
        let url = format!("{}/internal/node/v1/{path}", self.settings.control_origin);
        let sent = self
            .http
            .post(url)
            .bearer_auth(&self.settings.token)
            .header(NODE_ID_HEADER, &self.settings.node_id)
            .header(NODE_CONTRACT_HEADER, NODE_CONTRACT_VERSION)
            .json(body)
            .timeout(limit)
            .send()
            .await;
        let answered = sent
            .ok()
            .and_then(|response| Some((contract(response.headers())?, response)));
        {
            let mut memory = self.memory.lock();
            memory.control_answers = answered.is_some();
            memory.failed_at = answered.is_none().then(Instant::now);
        }
        let Some((is_ours, response)) = answered else {
            return Err(no_answer("control is unreachable"));
        };
        if !is_ours {
            return Err(no_answer("control speaks another contract version"));
        }
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|_| no_answer("control's answer broke off"))?;
        if status == StatusCode::OK {
            return serde_json::from_slice(&body)
                .map_err(|_| no_answer("control's answer cannot be read"));
        }
        let error: Option<AccountRefusal> = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|mut value| {
                value["status"] = status.as_u16().into();
                serde_json::from_value(value).ok()
            });
        let code = error.map_or_else(|| "none".to_string(), |error| error.code);
        tracing::warn!(%status, %code, path, "control did not decide");
        Err(no_answer(format!("control answered {status} ({code})")))
    }

    /// Gets a grant from memory or from control. `read` turns control's answer into the grant's end
    /// and subject, or into what is returned instead of a grant.
    async fn permit<T: DeserializeOwned, R>(
        &self,
        key: GrantKey,
        path: &str,
        body: &impl Serialize,
        read: impl Fn(T) -> Result<(Option<u64>, Option<String>), R>,
    ) -> Result<Result<Grant, R>, AccountGatewayError> {
        // An admission has to reach control, which then knows the new channel.
        let reuse = !matches!(key, GrantKey::Admission { .. });
        let deadline = Instant::now() + PERMIT_LIMIT;
        for _ in 0..3 {
            let asked_at = Instant::now();
            let evictions = {
                let memory = self.memory.lock();
                if let Some(grant) = memory.grant(&key, asked_at, self.fresh).filter(|_| reuse) {
                    return Ok(Ok(grant));
                }
                if memory.is_outage() {
                    let error = no_answer("control is unreachable");
                    let known = memory.without_answer(&key, asked_at, error);
                    // The heartbeat finds out when control is back. Only a question that memory
                    // cannot answer is worth a request, and not more than one in a while.
                    let is_unknown = matches!(known, Err(AccountGatewayError::Unavailable { .. }));
                    let just_failed = memory
                        .failed_at
                        .is_some_and(|at| asked_at.duration_since(at) < RETRY_AFTER);
                    if just_failed || !is_unknown {
                        return known.map(Ok);
                    }
                }
                memory.evictions
            };
            let limit = deadline.saturating_duration_since(asked_at);
            if limit.is_zero() {
                break;
            }
            let answer = self.ask::<T>(path, body, limit).await;
            let mut memory = self.memory.lock();
            let granted = match answer {
                Err(error) => {
                    return memory.without_answer(&key, Instant::now(), error).map(Ok);
                }
                // Control may have answered before it sent the frame that evicted something.
                Ok(_) if memory.evictions != evictions => continue,
                Ok(NodeAnswer::Refused(refusal)) => {
                    // Other refusals are about the asker, who must not cost others their grants.
                    match refusal.code.as_str() {
                        SUSPENSION_REASON
                        | MACHINE_REVOKED_REASON
                        | HOME_RELAY_MOVED
                        | "ROUTE_WRONG_NODE" => {
                            memory.evict_machine(key.machine_id());
                        }
                        _ => {
                            memory.remove_grant(&key);
                        }
                    }
                    return Err(AccountGatewayError::Refused(refusal));
                }
                Ok(NodeAnswer::Ok(value)) => match read(value) {
                    Ok((ends_in_secs, subject)) => Grant::new(asked_at, ends_in_secs, subject),
                    Err(other) => {
                        memory.remove_grant(&key);
                        return Ok(Err(other));
                    }
                },
            };
            memory.refusals.remove(key.machine_id());
            // Control sends news only about machines it knows are here.
            if !reuse || memory.machines.contains_key(key.machine_id()) {
                memory.insert_grant(key, granted.clone());
            }
            return Ok(Ok(granted));
        }
        Err(no_answer("control's answers keep changing"))
    }

    /// Takes control's word about a machine. `asked_at` is set when a snapshot carried it: only
    /// that renews grants.
    fn apply_standing(
        &self,
        memory: &mut Memory,
        standing: MachineStanding,
        asked_at: Option<Instant>,
    ) -> Option<Close> {
        let id = standing.machine_id;
        let is_here = standing
            .route
            .as_ref()
            .is_some_and(|route| route.node_id == self.settings.node_id);
        match standing.access {
            MachineAccess::Suspended(refusal) => {
                memory.evict_machine(&id);
                memory.refusals.insert(id.clone(), refusal);
                Some(Close::Suspended(id))
            }
            MachineAccess::Revoked => {
                memory.evict_machine(&id);
                memory.machines.remove(&id);
                memory.refusals.remove(&id);
                Some(Close::Revoked(id))
            }
            MachineAccess::Allowed { .. } if !is_here => {
                memory.evict_machine(&id);
                // Given while control gives no answer, so to callers nobody has authorized: it does
                // not name the new home.
                let refusal = AccountRefusal::new(
                    StatusCode::CONFLICT,
                    HOME_RELAY_MOVED,
                    "the machine has moved to another relay",
                );
                memory.refusals.insert(id, refusal);
                None
            }
            MachineAccess::Allowed { ends_in_secs } => {
                memory.refusals.remove(&id);
                let route_epoch = standing.route.map(|route| route.route_epoch);
                // Another epoch is another admission.
                memory.evict_machine_where(&id, |key| {
                    matches!(key, GrantKey::Admission { route_epoch: held, .. }
                        if Some(*held) != route_epoch)
                });
                if let Some(admitted) = memory.machines.get_mut(&id) {
                    admitted.enrollment_id.clone_from(&standing.enrollment_id);
                }
                if let Some(asked_at) = asked_at {
                    let machine = Grant::new(asked_at, ends_in_secs, None);
                    memory.renew_machine_admissions(
                        &id,
                        asked_at,
                        ends_in_secs,
                        &standing.enrollment_id,
                    );
                    memory.insert_grant(GrantKey::Machine(id), machine);
                }
                None
            }
        }
    }

    fn end_session(memory: &mut Memory, ended: String) -> Close {
        memory.evict(|key| matches!(key, GrantKey::Session { session, .. } if *session == ended));
        Close::AccountSession(ended)
    }

    fn close(relay: &RelayState, closes: Vec<Close>) {
        for close in closes {
            match close {
                Close::Suspended(machine_id) => {
                    relay.close_machines(HashSet::from([machine_id]), SUSPENSION_REASON);
                }
                // A node has no key store file, so this does not block.
                Close::Revoked(machine_id) => relay.disconnect_revoked_machine(&machine_id),
                Close::AccountSession(session) => {
                    relay.close_account_session(&session, SESSION_REVOKED);
                }
            }
        }
    }

    fn apply_event(&self, relay: &RelayState, event: NodeEvent) {
        let close = {
            let mut memory = self.memory.lock();
            match event {
                NodeEvent::Machine { standing, .. } => {
                    self.apply_standing(&mut memory, standing, None)
                }
                NodeEvent::SessionRevoked { session, .. } => {
                    Some(Self::end_session(&mut memory, session))
                }
                NodeEvent::NodeState { state, .. } => {
                    tracing::info!(?state, "control changed this node's state");
                    None
                }
                NodeEvent::Hello { .. } | NodeEvent::Alive { .. } => None,
            }
        };
        Self::close(relay, close.into_iter().collect());
    }

    /// Finds channels that went away since the last look.
    fn lost_channels(&self, relay: &RelayState) -> Vec<LostChannel> {
        let now = Instant::now();
        let mut memory = self.memory.lock();
        let mut lost = Vec::new();
        for (machine_id, admitted) in &mut memory.machines {
            let Some(channel_generation) = admitted.channel_generation else {
                continue;
            };
            if relay.has_control_channel(machine_id) {
                admitted.registered = true;
            } else if admitted.registered
                || now.duration_since(admitted.admitted_at) > REGISTRATION_LIMIT
            {
                admitted.lost_at.get_or_insert(now);
                lost.push(LostChannel {
                    machine_id: machine_id.clone(),
                    route_epoch: admitted.route_epoch,
                    channel_generation,
                });
            }
        }
        lost
    }

    async fn heartbeat(
        &self,
        lost: Vec<LostChannel>,
        open_sessions: u64,
    ) -> Result<HeartbeatAnswer, String> {
        let request = HeartbeatRequest {
            lost,
            open_sessions: Some(open_sessions),
        };
        let answer = match self.ask("heartbeat", &request, REQUEST_TIMEOUT).await {
            Ok(NodeAnswer::Ok(answer)) => answer,
            Ok(NodeAnswer::Refused(refusal)) => return Err(refusal.code),
            Err(error) => return Err(error.to_string()),
        };
        let mut memory = self.memory.lock();
        for lost in request.lost {
            if let Some(admitted) = memory
                .machines
                .get_mut(&lost.machine_id)
                .filter(|admitted| admitted.channel_generation == Some(lost.channel_generation))
            {
                admitted.channel_generation = None;
            }
        }
        Ok(answer)
    }

    async fn snapshot(&self, relay: &RelayState) -> Result<FeedCursor, AccountGatewayError> {
        // Control counts a loss from the heartbeat, but this list says it as well.
        let lost: HashSet<String> = self
            .lost_channels(relay)
            .into_iter()
            .map(|lost| lost.machine_id)
            .collect();
        let in_use: HashSet<String> = relay.machines_in_use().into_iter().collect();
        let asked_at = Instant::now();
        let (request, admissions, evictions) = {
            let mut memory = self.memory.lock();
            memory.retain_grants(|_, grant| grant.holds(asked_at, OUTAGE_LIMIT));
            // A machine without a channel can come back during an outage, so for as long as an
            // outage is bridged its grants are kept, and control watches it. One that moved or was
            // suspended has none.
            let may_return = |machine_id: &String, admitted: &Admitted| {
                memory.grants_by_machine.contains_key(machine_id)
                    && admitted
                        .lost_at
                        .is_some_and(|at| asked_at.duration_since(at) < OUTAGE_LIMIT)
            };
            let machines = memory
                .machines
                .iter()
                .filter_map(|(machine_id, admitted)| {
                    let channel_generation = admitted
                        .channel_generation
                        .filter(|_| !lost.contains(machine_id));
                    let is_held = channel_generation.is_some()
                        || in_use.contains(machine_id)
                        || may_return(machine_id, admitted);
                    is_held.then(|| HeldMachine {
                        machine_id: machine_id.clone(),
                        enrollment_id: admitted.enrollment_id.clone(),
                        route_epoch: admitted.route_epoch,
                        channel_generation,
                    })
                })
                .collect();
            let mut sessions: HashSet<String> = relay.account_sessions();
            sessions.extend(memory.grants.keys().filter_map(|key| match key {
                GrantKey::Session { session, .. } => Some(session.clone()),
                _ => None,
            }));
            let request = SnapshotRequest {
                machines,
                sessions: sessions.into_iter().collect(),
                settled: memory
                    .admitting
                    .first()
                    .map_or(Some(memory.admissions), |oldest| oldest.checked_sub(1)),
            };
            (request, memory.admissions, memory.evictions)
        };
        let answer: SnapshotAnswer = match self.ask("snapshot", &request, REQUEST_TIMEOUT).await? {
            NodeAnswer::Ok(answer) => answer,
            NodeAnswer::Refused(refusal) => return Err(AccountGatewayError::Refused(refusal)),
        };
        let cursor = FeedCursor::at(&answer);
        let mut closes = Vec::new();
        {
            let mut memory = self.memory.lock();
            // A refusal learned meanwhile is newer than this answer: it renews nothing.
            let renews = (memory.evictions == evictions).then_some(asked_at);
            for standing in answer.machines {
                closes.extend(self.apply_standing(&mut memory, standing, renews));
            }
            for session in answer.revoked_sessions {
                closes.push(Self::end_session(&mut memory, session));
            }
            // Control watches only the machines it was told about.
            let told: HashSet<&String> = request.machines.iter().map(|m| &m.machine_id).collect();
            let gone: Vec<String> = memory
                .machines
                .iter()
                .filter(|(id, admitted)| !told.contains(id) && admitted.admitted_at <= asked_at)
                .map(|(id, _)| id.clone())
                .collect();
            for machine_id in gone {
                memory.evict_machine(&machine_id);
                memory.machines.remove(&machine_id);
                memory.refusals.remove(&machine_id);
            }
            // A connection that was on its way when its machine was revoked.
            let left_over = in_use
                .into_iter()
                .filter(|machine_id| !memory.machines.contains_key(machine_id));
            closes.extend(left_over.map(Close::Revoked));
            if memory.admissions != admissions {
                self.resync.notify_one();
            }
        }
        Self::close(relay, closes);
        Ok(cursor)
    }

    async fn follow_events(&self, relay: &RelayState) -> Result<(), String> {
        let origin = &self.settings.control_origin;
        // `http` becomes `ws` and `https` becomes `wss`.
        let url = format!(
            "{}/internal/node/v1/events",
            origin.replacen("http", "ws", 1)
        );
        let mut request = url
            .into_client_request()
            .map_err(|error| error.to_string())?;
        for (name, value) in [
            (NODE_ID_HEADER, self.settings.node_id.clone()),
            (NODE_CONTRACT_HEADER, NODE_CONTRACT_VERSION.to_string()),
            ("authorization", format!("Bearer {}", self.settings.token)),
        ] {
            let value = HeaderValue::from_str(&value).map_err(|error| error.to_string())?;
            request.headers_mut().insert(name, value);
        }
        let (mut stream, response, _) =
            timeout(REQUEST_TIMEOUT, connect_relay_websocket(request, None))
                .await
                .map_err(|_| "control did not open the event stream in time".to_string())?
                .map_err(|error| error.to_string())?;
        if contract(response.headers()) != Some(true) {
            return Err("the event stream is not control's".into());
        }
        self.memory.lock().stream_open = true;

        let mut cursor: Option<FeedCursor> = None;
        let mut snapshots = interval(SNAPSHOT_INTERVAL);
        snapshots.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut pings = interval(PING_INTERVAL);
        pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut silent_at = Instant::now() + self.stream_silence_limit;
        loop {
            let message = tokio::select! {
                _ = snapshots.tick() => None,
                _ = self.resync.notified() => None,
                _ = pings.tick() => {
                    let ping = timeout(REQUEST_TIMEOUT, stream.send(Message::Ping(Vec::new().into())));
                    match ping.await {
                        Ok(Ok(())) => continue,
                        _ => return Err("the event stream takes no frames".into()),
                    }
                }
                _ = tokio::time::sleep_until(silent_at) => return Err("control went silent".into()),
                message = stream.next() => Some(message),
            };
            let Some(message) = message else {
                cursor = self.snapshot(relay).await.ok();
                if cursor.is_none() {
                    snapshots.reset_after(RETRY_AFTER);
                }
                continue;
            };
            silent_at = Instant::now() + self.stream_silence_limit;
            let text = match message {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Close(frame))) => {
                    return Err(format!("control closed: {frame:?}"))
                }
                Some(Ok(_)) => continue,
                Some(Err(error)) => return Err(error.to_string()),
                None => return Err("the event stream ended".into()),
            };
            let Ok(event) = serde_json::from_str::<NodeEvent>(&text) else {
                cursor = None;
                self.resync.notify_one();
                continue;
            };
            // Without a cursor a snapshot is on its way and says all of this.
            let Some(position) = cursor.as_mut() else {
                continue;
            };
            match position.step(&event) {
                FeedStep::Apply => self.apply_event(relay, event),
                FeedStep::Covered => {}
                FeedStep::Gap => {
                    cursor = None;
                    self.resync.notify_one();
                }
            }
        }
    }

    async fn keep_events(&self, relay: &RelayState) {
        let mut pause = Duration::from_secs(1);
        loop {
            let opened = Instant::now();
            let ended = self.follow_events(relay).await;
            self.memory.lock().stream_open = false;
            if let Err(reason) = ended {
                tracing::warn!(%reason, "no event stream from control");
            }
            // Live connections still hear of revocations when only the stream is blocked.
            let _ = self.snapshot(relay).await;
            pause = match opened.elapsed() > self.stream_silence_limit {
                true => Duration::from_secs(1),
                false => (pause * 2).min(MAX_RECONNECT_PAUSE),
            };
            tokio::time::sleep(pause).await;
        }
    }

    async fn keep_heartbeat(&self, relay: &RelayState) -> String {
        let mut looks = interval(LOSS_CHECK_INTERVAL);
        looks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut next_beat = Instant::now();
        loop {
            looks.tick().await;
            let lost = self.lost_channels(relay);
            if lost.is_empty() && Instant::now() < next_beat {
                continue;
            }
            match self.heartbeat(lost, relay.open_sessions()).await {
                Ok(answer) => {
                    next_beat = Instant::now() + self.heartbeat_interval;
                    let host = answer.origin.as_deref().and_then(origin_host);
                    if host.is_some_and(|host| host != self.settings.audience) {
                        return format!(
                            "control knows this node as {:?}, but its audience is {:?}",
                            answer.origin, self.settings.audience
                        );
                    }
                }
                Err(error) => {
                    next_beat = Instant::now() + RETRY_AFTER;
                    looks.reset_after(RETRY_AFTER);
                    tracing::warn!(%error, "control did not take the heartbeat");
                }
            }
        }
    }

    /// Follows control for as long as the process runs. Returns only with the reason why this node
    /// must not serve at all.
    pub async fn run(&self, relay: RelayState) -> String {
        tokio::select! {
            reason = self.keep_heartbeat(&relay) => reason,
            () = self.keep_events(&relay) => unreachable!("the event loop never ends"),
        }
    }
}

/// The host of an origin, as an audience names it: without scheme, port and IPv6 brackets.
pub fn origin_host(origin: &str) -> Option<String> {
    let url = url::Url::parse(origin).ok()?;
    let host = url.host_str()?;
    Some(host.trim_matches(['[', ']']).to_string())
}

/// The shape of an account session token, which never goes to a machine (D9).
fn is_account_shaped(bearer: &str) -> bool {
    bearer.len() == 64
        && bearer
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[async_trait::async_trait]
impl AccountGateway for RemoteAccountGateway {
    async fn role(&self) -> Result<AccountRole, AccountGatewayError> {
        Ok(AccountRole::Node)
    }

    fn is_data_node(&self) -> bool {
        true
    }

    fn forward_key(&self) -> Option<ForwardKey> {
        let NodeSettings { node_id, token, .. } = &self.settings;
        Some(ForwardKey::new(node_id.clone(), token_hash(token)))
    }

    async fn authorize_caller_for_machine(
        &self,
        request: AuthorizeCallerRequest,
    ) -> Result<CallerAuthorization, AccountGatewayError> {
        let bearer = request.bearer.as_deref().unwrap_or_default().trim();
        let is_account_shaped = is_account_shaped(bearer);
        let key = GrantKey::Session {
            session: token_hash(bearer),
            machine_id: request.machine_id.clone(),
        };
        let body = AuthorizeRequest::Caller(request);
        let permit = self.permit(key, "authorize", &body, |answer| match answer {
            AuthorizeAnswer::Session {
                user_id,
                ends_in_secs,
            } => Ok((ends_in_secs, Some(user_id))),
            AuthorizeAnswer::NotASession(refusal) => Err(Some(refusal)),
            AuthorizeAnswer::MachineAllowed { .. } => Err(None),
        });
        match permit.await {
            Ok(Ok(Grant {
                subject: Some(user_id),
                ..
            })) => Ok(CallerAuthorization::Session(AuthorizedCaller { user_id })),
            Ok(Err(Some(refusal))) => Ok(CallerAuthorization::NotASession(refusal)),
            Ok(_) => Err(no_answer("control answered another question")),
            // The machine itself judges a device token; the entitlement is asked for after that.
            Err(AccountGatewayError::Unavailable { .. }) if !is_account_shaped => {
                Ok(CallerAuthorization::NotASession(AccountRefusal::new(
                    StatusCode::UNAUTHORIZED,
                    "UNAUTHORIZED",
                    "not an account session",
                )))
            }
            Err(error) => Err(error),
        }
    }

    async fn check_machine_entitlement(
        &self,
        request: MachineEntitlementRequest,
    ) -> Result<(), AccountGatewayError> {
        let key = GrantKey::Machine(request.machine_id.clone());
        let body = AuthorizeRequest::Machine(request);
        self.permit(key, "authorize", &body, |answer| match answer {
            AuthorizeAnswer::MachineAllowed { ends_in_secs } => Ok((ends_in_secs, None)),
            _ => Err(()),
        })
        .await?
        .map(|_| ())
        .map_err(|()| no_answer("control answered another question"))
    }

    async fn authorize_control_admission(
        &self,
        request: ControlAdmissionRequest,
    ) -> Result<ControlAdmissionOutcome, AccountGatewayError> {
        let route_epoch = request
            .route_epoch
            .ok_or_else(|| no_answer("the daemon named no route epoch"))?;
        let channel_generation = {
            let mut memory = self.memory.lock();
            memory.admissions += 1;
            let generation = memory.admissions;
            memory.admitting.insert(generation);
            generation
        };
        let key = GrantKey::Admission {
            machine_id: request.machine_id.clone(),
            public_key: request.public_key.clone(),
            route_epoch,
        };
        let body = AdmitRequest {
            machine_id: request.machine_id.clone(),
            public_key: request.public_key.clone(),
            route_epoch,
            channel_generation,
        };
        let granted = self
            .permit(key, "admit", &body, |answer: AdmitAnswer| {
                match answer.public_key == request.public_key {
                    true => Ok((answer.ends_in_secs, answer.enrollment_id)),
                    false => Err(()),
                }
            })
            .await;
        let mut memory = self.memory.lock();
        memory.admitting.remove(&channel_generation);
        let grant = granted?.map_err(|()| no_answer("control answered for another key"))?;
        // An admission its daemon gave up can end after the next one.
        let is_latest = memory
            .machines
            .get(&request.machine_id)
            .is_none_or(|held| held.channel_generation < Some(channel_generation));
        if is_latest {
            memory.machines.insert(
                request.machine_id,
                Admitted {
                    enrollment_id: grant.subject.clone(),
                    route_epoch,
                    channel_generation: Some(channel_generation),
                    admitted_at: Instant::now(),
                    registered: false,
                    lost_at: None,
                },
            );
        }
        Ok(ControlAdmissionOutcome {
            account_enrolled: grant.subject.is_some(),
            enrollment_id: None,
            backfill_owner_user_id: None,
            binds_key: true,
        })
    }

    async fn touch_machine_last_seen(
        &self,
        request: TouchMachineRequest,
    ) -> Result<(), AccountGatewayError> {
        if self.memory.lock().is_outage() {
            return Err(no_answer("control is unreachable"));
        }
        match self.ask::<()>("touch", &request, REQUEST_TIMEOUT).await? {
            NodeAnswer::Ok(()) => Ok(()),
            NodeAnswer::Refused(refusal) => Err(AccountGatewayError::Refused(refusal)),
        }
    }

    /// The daemon's device key reaches control on its directory channel.
    async fn backfill_machine_device_key(
        &self,
        _request: BackfillDeviceKeyRequest,
    ) -> Result<(), AccountGatewayError> {
        Ok(())
    }

    /// Control finds stopped owners and says so on the event stream.
    async fn suspension_targets(
        &self,
        _request: SuspensionTargetsRequest,
    ) -> Result<SuspensionTargets, AccountGatewayError> {
        Err(no_answer("a relay node does not judge owners"))
    }

    async fn held_access(
        &self,
        _request: HeldAccessRequest,
    ) -> Result<HeldAccess, AccountGatewayError> {
        Err(no_answer("a relay node hears this from control"))
    }

    /// Leases stay on the directory channel (D11), so a node offers none.
    async fn supervisor_lease_capabilities(&self) -> Result<Vec<String>, AccountGatewayError> {
        Ok(Vec::new())
    }

    async fn supervisor_lease(
        &self,
        _request: SupervisorLeaseCall,
    ) -> Result<SupervisorLeaseAck, AccountGatewayError> {
        Err(no_answer("a relay node has no supervisor leases"))
    }

    async fn supervisor_bot(
        &self,
        _request: SupervisorBotCall,
    ) -> Result<SupervisorBotAck, AccountGatewayError> {
        Err(no_answer("a relay node has no supervisor bots"))
    }

    async fn enrolled_machine_owner(
        &self,
        _machine_id: String,
        _public_key: Option<String>,
    ) -> Result<crate::account_gateway::MachineEnrollment, AccountGatewayError> {
        Err(no_answer("a relay node has no push alerts"))
    }
}

#[cfg(test)]
#[path = "node_tests.rs"]
mod tests;
